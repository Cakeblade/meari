//! Contract tests for user exclusion rules and `VaultPathFilter`
//! (`docs/modules/daemon/interface.md` §4, `docs/plans/M7.md` "M7-a 설계" a-01).
//! Written by the lead before implementation; workers must not edit this file.

use std::error::Error;
use std::sync::Arc;

use meari_core::builtin::{
    DefaultPathFilter, ExclusionRule, ExclusionRuleError, MAX_EXCLUSION_PATTERN_BYTES,
    MAX_EXCLUSION_RULES, VaultPathFilter,
};
use meari_core::daemon::{FilterContext, FilterDecision, IgnoreReason, PathFilter};

type TestResult = Result<(), Box<dyn Error>>;

fn eval(
    filter: &dyn PathFilter,
    parent_dir: &str,
    name: &str,
    is_dir: bool,
    marker_files: &[&str],
) -> FilterDecision {
    filter.evaluate(&FilterContext {
        vault_id: "papers",
        parent_dir,
        name,
        is_dir,
        marker_files,
    })
}

#[test]
fn parses_and_normalizes_valid_rules() -> TestResult {
    assert_eq!(MAX_EXCLUSION_PATTERN_BYTES, 512);
    assert_eq!(MAX_EXCLUSION_RULES, 500);

    let cases = [
        ("/project/build_out", "project/build_out"),
        ("project/build_out", "project/build_out"),
        ("/build_out", "/build_out"),
        ("*.log", "*.log"),
        ("logs/*.tmp", "logs/*.tmp"),
        ("*/cache", "*/cache"),
        ("a*b*c", "a*b*c"),
        ("docs/한글 폴더", "docs/한글 폴더"),
    ];
    for (raw, expected) in cases {
        let rule = ExclusionRule::parse(raw)?;
        assert_eq!(rule.as_str(), expected, "raw={raw:?}");
        // Canonical output parses back identically.
        let reparsed = ExclusionRule::parse(rule.as_str())?;
        assert_eq!(reparsed, rule);
    }

    // 513-byte raw input with a dropped leading '/' normalizes to 512 bytes and is accepted.
    let multi_512 = format!("a/{}", "x".repeat(MAX_EXCLUSION_PATTERN_BYTES - 2));
    assert_eq!(multi_512.len(), MAX_EXCLUSION_PATTERN_BYTES);
    let raw_513 = format!("/{multi_512}");
    assert_eq!(raw_513.len(), MAX_EXCLUSION_PATTERN_BYTES + 1);
    let rule = ExclusionRule::parse(&raw_513)?;
    assert_eq!(rule.as_str(), multi_512);
    Ok(())
}

#[test]
fn rejects_invalid_rules() {
    let over_limit = "a".repeat(MAX_EXCLUSION_PATTERN_BYTES + 1);
    let cases = [
        ("", ExclusionRuleError::Empty),
        (over_limit.as_str(), ExclusionRuleError::TooLong),
        (r"a\b", ExclusionRuleError::Backslash),
        (r"\build", ExclusionRuleError::Backslash),
        ("/", ExclusionRuleError::TrailingSlash),
        ("a/", ExclusionRuleError::TrailingSlash),
        ("/build/", ExclusionRuleError::TrailingSlash),
        ("//a", ExclusionRuleError::EmptySegment),
        ("//a/b", ExclusionRuleError::EmptySegment),
        ("a//b", ExclusionRuleError::EmptySegment),
        (".", ExclusionRuleError::DotSegment),
        ("..", ExclusionRuleError::DotSegment),
        ("/.", ExclusionRuleError::DotSegment),
        ("a/./b", ExclusionRuleError::DotSegment),
        ("a/../b", ExclusionRuleError::DotSegment),
        ("a\nb", ExclusionRuleError::ControlCharacter),
        ("a\rb", ExclusionRuleError::ControlCharacter),
        ("a\0b", ExclusionRuleError::ControlCharacter),
        ("a\u{007f}b", ExclusionRuleError::ControlCharacter),
        ("a\u{0085}b", ExclusionRuleError::ControlCharacter),
        ("**", ExclusionRuleError::DoubleStar),
        ("a/**/b", ExclusionRuleError::DoubleStar),
        ("foo**bar", ExclusionRuleError::DoubleStar),
        ("!foo", ExclusionRuleError::Negation),
        ("/!foo", ExclusionRuleError::Negation),
        ("/!dir/file", ExclusionRuleError::Negation),
    ];
    for (raw, expected) in cases {
        assert_eq!(
            ExclusionRule::parse(raw),
            Err(expected),
            "raw={raw:?} should fail with {expected:?}"
        );
    }
}

#[test]
fn converts_exact_paths_to_rooted_rules() -> TestResult {
    assert_eq!(
        ExclusionRule::from_exact_path("build_out")?.as_str(),
        "/build_out"
    );
    assert_eq!(
        ExclusionRule::from_exact_path("project/build_out")?.as_str(),
        "project/build_out"
    );
    assert_eq!(
        ExclusionRule::from_exact_path("docs/huge.iso")?.as_str(),
        "docs/huge.iso"
    );

    assert_eq!(
        ExclusionRule::from_exact_path(""),
        Err(ExclusionRuleError::Empty)
    );
    assert_eq!(
        ExclusionRule::from_exact_path("/abs"),
        Err(ExclusionRuleError::LeadingSlash)
    );
    assert_eq!(
        ExclusionRule::from_exact_path("docs/a*b"),
        Err(ExclusionRuleError::Wildcard)
    );
    assert_eq!(
        ExclusionRule::from_exact_path("!notes"),
        Err(ExclusionRuleError::Negation)
    );

    // A 512-byte root segment becomes 513 bytes with its leading '/' and must be rejected.
    let single_512 = "a".repeat(MAX_EXCLUSION_PATTERN_BYTES);
    assert_eq!(
        ExclusionRule::from_exact_path(&single_512),
        Err(ExclusionRuleError::TooLong)
    );
    Ok(())
}

#[test]
fn matches_rooted_and_multi_segment_path_rules() -> TestResult {
    let rooted = ExclusionRule::parse("/build_out")?;
    assert!(rooted.matches("", "build_out"));
    assert!(rooted.matches("build_out", "a.o"));
    assert!(rooted.matches("BUILD_OUT/sub", "x.o"));
    assert!(!rooted.matches("src", "build_out"));
    assert!(!rooted.matches("src/build_out", "x.o"));
    assert!(!rooted.matches("", "build_out2"));
    assert!(!rooted.matches("", ""));

    let nested = ExclusionRule::parse("/project/build_out")?;
    assert!(nested.matches("project", "build_out"));
    assert!(nested.matches("Project/Build_Out", "a.o"));
    assert!(nested.matches("project/build_out/deep/sub", "x"));
    assert!(!nested.matches("other/project", "build_out"));
    assert!(!nested.matches("", "project"));

    let wildcard_path = ExclusionRule::parse("*/cache")?;
    assert!(wildcard_path.matches("app", "cache"));
    assert!(wildcard_path.matches("app/CACHE/items", "x.bin"));
    assert!(!wildcard_path.matches("", "cache"));
    assert!(!wildcard_path.matches("a/b", "cache"));

    let logs = ExclusionRule::parse("logs/*.tmp")?;
    assert!(logs.matches("logs", "run.TMP"));
    assert!(logs.matches("LOGS/run.tmp", "nested"));
    assert!(!logs.matches("logs/sub", "run.tmp"));
    Ok(())
}

#[test]
fn matches_name_rules_across_ancestors_and_handles_unicode_and_wildcards() -> TestResult {
    let log_rule = ExclusionRule::parse("*.log")?;
    assert!(log_rule.matches("", "app.log"));
    assert!(log_rule.matches("a/b/c", "APP.LOG"));
    assert!(log_rule.matches("dir.log/sub", "readme.txt"));
    assert!(!log_rule.matches("a/b", "app.log.txt"));

    let target_rule = ExclusionRule::parse("target")?;
    assert!(target_rule.matches("", "target"));
    assert!(target_rule.matches("crates/foo", "TARGET"));
    assert!(target_rule.matches("SRC/TARGET/debug", "bin"));
    assert!(!target_rule.matches("src", "targets"));

    // ASCII case-insensitive, non-ASCII UTF-8 exact byte comparison (matches SQLite COLLATE NOCASE).
    let accent = ExclusionRule::parse("É*.txt")?;
    assert!(accent.matches("", "Éclair.TXT"));
    assert!(!accent.matches("", "éclair.txt"));

    // Repeated '*' segments must finish quickly on long non-matching strings.
    let multi_star = ExclusionRule::parse("a*b*c*d*e*f*g*h")?;
    let long_miss = format!("a{}z", "bcdefg".repeat(40));
    assert!(!multi_star.matches("", &long_miss));
    assert!(multi_star.matches("", "axbxcxdxexfxgxh"));
    Ok(())
}

#[derive(Debug)]
struct CustomDefaultFilter;

impl PathFilter for CustomDefaultFilter {
    fn evaluate(&self, ctx: &FilterContext<'_>) -> FilterDecision {
        if ctx.name == "custom.ignore" {
            FilterDecision::Ignore(IgnoreReason::OsMetadata)
        } else {
            FilterDecision::Allow
        }
    }
}

#[test]
fn vault_path_filter_applies_user_rules_then_optional_default_filter() -> TestResult {
    let rules = vec![
        ExclusionRule::parse("*.log")?,
        ExclusionRule::parse("/build_out")?,
        ExclusionRule::parse("Thumbs.db")?,
    ];

    let with_default = VaultPathFilter::new(true, rules.clone());
    let cloned = with_default.clone();
    assert_ne!(format!("{cloned:?}"), "");

    // User rules win over default filter when both match.
    assert_eq!(
        eval(&with_default, "docs", "Thumbs.db", false, &[]),
        FilterDecision::Ignore(IgnoreReason::UserExcluded)
    );
    assert_eq!(
        eval(&with_default, "build_out", "app.exe", false, &[]),
        FilterDecision::Ignore(IgnoreReason::UserExcluded)
    );
    // Built-in default filter still runs when enabled.
    assert_eq!(
        eval(&with_default, "src", "node_modules", true, &[]),
        FilterDecision::Ignore(IgnoreReason::DevArtifactMarker)
    );
    assert_eq!(
        eval(&with_default, "src", "env", true, &["pyvenv.cfg"]),
        FilterDecision::Ignore(IgnoreReason::DevArtifactMarker)
    );
    assert_eq!(
        eval(&with_default, "src", "main.rs", false, &[]),
        FilterDecision::Allow
    );

    // Default filter disabled: user rules apply, built-in rules do not.
    let no_default = VaultPathFilter::new(false, rules);
    assert_eq!(
        eval(&no_default, "docs", "app.log", false, &[]),
        FilterDecision::Ignore(IgnoreReason::UserExcluded)
    );
    assert_eq!(
        eval(&no_default, "src", "node_modules", true, &[]),
        FilterDecision::Allow
    );
    assert_eq!(
        eval(&no_default, "src", "env", true, &["pyvenv.cfg"]),
        FilterDecision::Allow
    );
    assert_eq!(
        eval(&no_default, "docs", "desktop.ini", false, &[]),
        FilterDecision::Allow
    );

    // Custom Arc<dyn PathFilter> default filter (same type SyncEngine holds).
    let default_arc: Arc<dyn PathFilter> = Arc::new(CustomDefaultFilter);
    let custom_on = VaultPathFilter::with_default(true, Vec::new(), Arc::clone(&default_arc));
    assert_eq!(
        eval(&custom_on, "", "custom.ignore", false, &[]),
        FilterDecision::Ignore(IgnoreReason::OsMetadata)
    );
    let custom_off = VaultPathFilter::with_default(false, Vec::new(), default_arc);
    assert_eq!(
        eval(&custom_off, "", "custom.ignore", false, &[]),
        FilterDecision::Allow
    );

    // Built-in DefaultPathFilter can also be wrapped as Arc<dyn PathFilter>.
    let builtin_arc: Arc<dyn PathFilter> = Arc::new(DefaultPathFilter);
    let wrapped = VaultPathFilter::with_default(true, Vec::new(), builtin_arc);
    assert_eq!(
        eval(&wrapped, "", ".git", true, &[]),
        FilterDecision::Ignore(IgnoreReason::DevArtifactMarker)
    );
    Ok(())
}
