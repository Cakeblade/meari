//! User-configured per-vault exclusion rules and [`VaultPathFilter`].

use std::fmt;
use std::sync::Arc;

use thiserror::Error;

use crate::builtin::DefaultPathFilter;
use crate::daemon::{FilterContext, FilterDecision, IgnoreReason, PathFilter};

/// Maximum byte length of one canonical exclusion rule.
pub const MAX_EXCLUSION_PATTERN_BYTES: usize = 512;

/// Maximum number of user exclusion rules per vault.
pub const MAX_EXCLUSION_RULES: usize = 500;

/// Validation error returned when parsing or constructing an [`ExclusionRule`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum ExclusionRuleError {
    /// Rule string is empty.
    #[error("exclusion rule cannot be empty")]
    Empty,
    /// Canonical rule exceeds [`MAX_EXCLUSION_PATTERN_BYTES`].
    #[error("exclusion rule is longer than {MAX_EXCLUSION_PATTERN_BYTES} bytes")]
    TooLong,
    /// Rule contains a backslash (`\`); only forward slashes (`/`) are allowed.
    #[error("exclusion rule cannot contain a backslash ('\\'); use '/'")]
    Backslash,
    /// Rule ends with a trailing `/`.
    #[error("exclusion rule cannot end with '/'")]
    TrailingSlash,
    /// Rule contains an empty path segment such as `//`.
    #[error("exclusion rule contains an empty path segment")]
    EmptySegment,
    /// Rule contains `.` or `..` segments.
    #[error("exclusion rule cannot contain '.' or '..' segments")]
    DotSegment,
    /// Rule contains a Unicode control character.
    #[error("exclusion rule cannot contain control characters")]
    ControlCharacter,
    /// Rule uses unsupported `**` glob syntax.
    #[error("exclusion rule cannot use '**'")]
    DoubleStar,
    /// Rule starts with `!` negation syntax, which is not supported.
    #[error("exclusion rule cannot start with '!'")]
    Negation,
    /// Exact path rule contains a `*` wildcard.
    #[error("exact exclusion path cannot contain '*'")]
    Wildcard,
    /// Exact path rule starts with `/`.
    #[error("exact exclusion path cannot start with '/'")]
    LeadingSlash,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RuleKind {
    Path,
    Name,
}

/// Validated, canonically normalized user exclusion rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExclusionRule {
    pattern: String,
    kind: RuleKind,
}

impl ExclusionRule {
    /// Validates and normalizes `raw`.
    ///
    /// Rejects backslash, empty, trailing '/', empty segments (including `//a`),
    /// '.'/'..', control chars (`char::is_control`), '**', and leading '!' both
    /// before and after normalization. Multi-segment paths drop a single leading
    /// '/' (`/a/b` -> `a/b`); single-segment rooted rules keep it (`/build_out`).
    /// Length (`MAX_EXCLUSION_PATTERN_BYTES`) is checked against the canonical form.
    pub fn parse(raw: &str) -> Result<Self, ExclusionRuleError> {
        if raw.is_empty() {
            return Err(ExclusionRuleError::Empty);
        }
        if raw.chars().any(char::is_control) {
            return Err(ExclusionRuleError::ControlCharacter);
        }
        if raw.contains('\\') {
            return Err(ExclusionRuleError::Backslash);
        }
        if raw.contains("**") {
            return Err(ExclusionRuleError::DoubleStar);
        }
        if raw.starts_with('!') {
            return Err(ExclusionRuleError::Negation);
        }
        if raw.ends_with('/') {
            return Err(ExclusionRuleError::TrailingSlash);
        }

        let had_leading_slash = raw.starts_with('/');
        let body = raw.strip_prefix('/').unwrap_or(raw);
        for segment in body.split('/') {
            if segment.is_empty() {
                return Err(ExclusionRuleError::EmptySegment);
            }
            if segment == "." || segment == ".." {
                return Err(ExclusionRuleError::DotSegment);
            }
        }
        if body.starts_with('!') {
            return Err(ExclusionRuleError::Negation);
        }

        let (pattern, kind) = if body.contains('/') {
            (body.to_owned(), RuleKind::Path)
        } else if had_leading_slash {
            (format!("/{body}"), RuleKind::Path)
        } else {
            (body.to_owned(), RuleKind::Name)
        };

        if pattern.len() > MAX_EXCLUSION_PATTERN_BYTES {
            return Err(ExclusionRuleError::TooLong);
        }

        Ok(Self { pattern, kind })
    }

    /// Converts a vault-relative path (such as a hold issue's `target_path`) into
    /// a rooted exact exclusion rule.
    ///
    /// Fails with [`ExclusionRuleError::Wildcard`] when `*` is present or
    /// [`ExclusionRuleError::LeadingSlash`] when it starts with `/`.
    pub fn from_exact_path(path: &str) -> Result<Self, ExclusionRuleError> {
        if path.is_empty() {
            return Err(ExclusionRuleError::Empty);
        }
        if path.starts_with('/') {
            return Err(ExclusionRuleError::LeadingSlash);
        }
        if path.contains('*') {
            return Err(ExclusionRuleError::Wildcard);
        }

        if path.contains('/') {
            Self::parse(path)
        } else {
            Self::parse(&format!("/{path}"))
        }
    }

    /// Canonical string stored in `vault_exclusions.pattern` and returned by APIs.
    pub fn as_str(&self) -> &str {
        &self.pattern
    }

    /// Matches a vault-relative `(parent_dir, name)` regardless of `is_dir`,
    /// ASCII case-insensitively. Returns `false` when `name` is empty.
    pub fn matches(&self, parent_dir: &str, name: &str) -> bool {
        if name.is_empty() {
            return false;
        }

        match self.kind {
            RuleKind::Path => self.matches_path(parent_dir, name),
            RuleKind::Name => self.matches_name(parent_dir, name),
        }
    }

    fn matches_path(&self, parent_dir: &str, name: &str) -> bool {
        let rule_path = self.pattern.strip_prefix('/').unwrap_or(&self.pattern);
        let mut rule_segments = rule_path.split('/');
        let parent_segments = (!parent_dir.is_empty())
            .then(|| parent_dir.split('/'))
            .into_iter()
            .flatten();
        let mut path_segments = parent_segments.chain(std::iter::once(name));

        for rule_seg in &mut rule_segments {
            let Some(path_seg) = path_segments.next() else {
                return false;
            };
            if !wildcard_match_ascii_nocase(rule_seg, path_seg) {
                return false;
            }
        }
        true
    }

    fn matches_name(&self, parent_dir: &str, name: &str) -> bool {
        if wildcard_match_ascii_nocase(&self.pattern, name) {
            return true;
        }
        if parent_dir.is_empty() {
            return false;
        }
        parent_dir
            .split('/')
            .any(|segment| wildcard_match_ascii_nocase(&self.pattern, segment))
    }
}

fn wildcard_match_ascii_nocase(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut match_ti = 0usize;

    while ti < t.len() {
        if let (Some(&pb), Some(&tb)) = (p.get(pi), t.get(ti)) {
            if pb == b'*' {
                star_pi = Some(pi);
                match_ti = ti;
                pi += 1;
                continue;
            }
            if pb.eq_ignore_ascii_case(&tb) {
                pi += 1;
                ti += 1;
                continue;
            }
        }
        if let Some(sp) = star_pi {
            pi = sp + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }

    while let Some(&pb) = p.get(pi) {
        if pb != b'*' {
            return false;
        }
        pi += 1;
    }

    true
}

/// Evaluates user rules first ([`IgnoreReason::UserExcluded`]), then delegates to
/// `default_filter` when `use_default_filter` is true.
#[derive(Clone)]
pub struct VaultPathFilter {
    use_default_filter: bool,
    rules: Vec<ExclusionRule>,
    default_filter: Arc<dyn PathFilter>,
}

impl VaultPathFilter {
    /// Creates a [`VaultPathFilter`] wrapping [`DefaultPathFilter`].
    pub fn new(use_default_filter: bool, rules: Vec<ExclusionRule>) -> Self {
        Self {
            use_default_filter,
            rules,
            default_filter: Arc::new(DefaultPathFilter),
        }
    }

    /// Creates a [`VaultPathFilter`] delegating to a custom `default_filter`.
    pub fn with_default(
        use_default_filter: bool,
        rules: Vec<ExclusionRule>,
        default_filter: Arc<dyn PathFilter>,
    ) -> Self {
        Self {
            use_default_filter,
            rules,
            default_filter,
        }
    }
}

impl fmt::Debug for VaultPathFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultPathFilter")
            .field("use_default_filter", &self.use_default_filter)
            .field("rules", &self.rules)
            .finish_non_exhaustive()
    }
}

impl PathFilter for VaultPathFilter {
    fn evaluate(&self, ctx: &FilterContext<'_>) -> FilterDecision {
        if self
            .rules
            .iter()
            .any(|rule| rule.matches(ctx.parent_dir, ctx.name))
        {
            return FilterDecision::Ignore(IgnoreReason::UserExcluded);
        }
        if self.use_default_filter {
            self.default_filter.evaluate(ctx)
        } else {
            FilterDecision::Allow
        }
    }
}
