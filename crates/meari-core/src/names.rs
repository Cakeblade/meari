//! Validation of names that travel between devices (docs/engineering-rules.md §5.3).

/// Which filesystem rules a name must satisfy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameRules {
    /// Rules every supported OS shares.
    Portable,
    /// Portable rules plus the Windows restrictions.
    Windows,
}

impl NameRules {
    /// The rules of the OS this binary runs on.
    pub fn for_this_os() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Portable
        }
    }
}

/// Why a single path component cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameProblem {
    /// Name is empty (`""`).
    Empty,
    /// Name is `.` or `..`.
    DotOrDotDot,
    /// Name contains a path separator (`/` or `\`).
    Separator,
    /// Name contains a NUL byte (`\0`).
    Nul,
    /// One of `< > : " | ? *` (Windows).
    ReservedCharacter(char),
    /// A character below U+0020 (Windows).
    ControlCharacter,
    /// `CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`, even with an extension (Windows).
    ReservedDeviceName,
    /// Windows silently drops a trailing `.` or space.
    TrailingDotOrSpace,
}

const WINDOWS_RESERVED_CHARACTERS: [char; 7] = ['<', '>', ':', '"', '|', '?', '*'];
const WINDOWS_DEVICE_NAMES: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];
const WINDOWS_NUMBERED_DEVICES: [&str; 2] = ["COM", "LPT"];
const WINDOWS_DEVICE_DIGITS: [&str; 12] = [
    "1", "2", "3", "4", "5", "6", "7", "8", "9", "\u{b9}", "\u{b2}", "\u{b3}",
];

/// Checks one path component (a file or folder name, never a path).
pub fn check_name(name: &str, rules: NameRules) -> Result<(), NameProblem> {
    check_portable(name)?;
    match rules {
        NameRules::Portable => Ok(()),
        NameRules::Windows => check_windows(name),
    }
}

/// Vault ids become part of object keys: 1 to 64 characters of `a-z`, `0-9`, `_`, `-`.
pub fn is_valid_vault_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .chars()
            .all(|character| matches!(character, 'a'..='z' | '0'..='9' | '_' | '-'))
}

fn check_portable(name: &str) -> Result<(), NameProblem> {
    if name.is_empty() {
        return Err(NameProblem::Empty);
    }
    if name == "." || name == ".." {
        return Err(NameProblem::DotOrDotDot);
    }
    if name.contains('\0') {
        return Err(NameProblem::Nul);
    }
    if name.contains(['/', '\\']) {
        return Err(NameProblem::Separator);
    }
    Ok(())
}

fn check_windows(name: &str) -> Result<(), NameProblem> {
    if let Some(character) = name
        .chars()
        .find(|character| WINDOWS_RESERVED_CHARACTERS.contains(character))
    {
        return Err(NameProblem::ReservedCharacter(character));
    }
    if name.chars().any(|character| character < ' ') {
        return Err(NameProblem::ControlCharacter);
    }
    if name.ends_with(['.', ' ']) {
        return Err(NameProblem::TrailingDotOrSpace);
    }
    if is_device_name(name) {
        return Err(NameProblem::ReservedDeviceName);
    }
    Ok(())
}

/// Windows reserves device names regardless of extension and trailing spaces: `con.txt`,
/// `COM1 .log`.
fn is_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    if WINDOWS_DEVICE_NAMES.contains(&upper.as_str()) {
        return true;
    }
    WINDOWS_NUMBERED_DEVICES.iter().any(|prefix| {
        upper
            .strip_prefix(prefix)
            .is_some_and(|digit| WINDOWS_DEVICE_DIGITS.contains(&digit))
    })
}
