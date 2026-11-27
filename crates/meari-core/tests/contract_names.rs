//! Contract tests for name validation (docs/engineering-rules.md §5.3, docs/plans/M2.md K5, E7).

use meari_core::names::{NameProblem, NameRules, check_name, is_valid_vault_id};

#[test]
fn portable_rules_apply_everywhere() {
    for rules in [NameRules::Portable, NameRules::Windows] {
        for (name, problem) in [
            ("", NameProblem::Empty),
            (".", NameProblem::DotOrDotDot),
            ("..", NameProblem::DotOrDotDot),
            ("a/b", NameProblem::Separator),
            (r"a\b", NameProblem::Separator),
            ("a\0b", NameProblem::Nul),
        ] {
            assert_eq!(check_name(name, rules), Err(problem), "{name:?} {rules:?}");
        }
    }
}

#[test]
fn ordinary_names_pass_both_rule_sets() {
    for name in [
        "plan.md",
        ".bashrc",
        "...hidden",
        "a.b.c",
        "논문초안.docx",
        "plan (linux-laptop).md",
        "CONTRACT.txt",
        "console.log",
        "COM10",
        "LPT0.txt",
        "nul-terminated.txt",
    ] {
        for rules in [NameRules::Portable, NameRules::Windows] {
            assert_eq!(check_name(name, rules), Ok(()), "{name:?} {rules:?}");
        }
    }
}

#[test]
fn windows_rules_reject_what_windows_cannot_store() {
    for (name, problem) in [
        ("a<b", NameProblem::ReservedCharacter('<')),
        ("a>b", NameProblem::ReservedCharacter('>')),
        ("12:30.txt", NameProblem::ReservedCharacter(':')),
        ("say \"hi\"", NameProblem::ReservedCharacter('"')),
        ("a|b", NameProblem::ReservedCharacter('|')),
        ("why?", NameProblem::ReservedCharacter('?')),
        ("*.txt", NameProblem::ReservedCharacter('*')),
        ("tab\there", NameProblem::ControlCharacter),
        ("bell\u{7}", NameProblem::ControlCharacter),
        ("draft.", NameProblem::TrailingDotOrSpace),
        ("draft ", NameProblem::TrailingDotOrSpace),
        ("CON", NameProblem::ReservedDeviceName),
        ("con", NameProblem::ReservedDeviceName),
        ("Con.txt", NameProblem::ReservedDeviceName),
        ("nul.tar.gz", NameProblem::ReservedDeviceName),
        ("PRN", NameProblem::ReservedDeviceName),
        ("aux.md", NameProblem::ReservedDeviceName),
        ("COM1", NameProblem::ReservedDeviceName),
        ("com9.log", NameProblem::ReservedDeviceName),
        ("LPT3", NameProblem::ReservedDeviceName),
        ("COM\u{b9}", NameProblem::ReservedDeviceName),
        ("CON .txt", NameProblem::ReservedDeviceName),
    ] {
        assert_eq!(
            check_name(name, NameRules::Windows),
            Err(problem),
            "{name:?}"
        );
        assert_eq!(
            check_name(name, NameRules::Portable),
            Ok(()),
            "{name:?} is fine on Linux"
        );
    }
}

#[test]
fn rules_follow_the_current_os() {
    let expected = if cfg!(windows) {
        NameRules::Windows
    } else {
        NameRules::Portable
    };
    assert_eq!(NameRules::for_this_os(), expected);
}

#[test]
fn vault_ids_are_short_lowercase_object_key_segments() {
    for id in ["papers", "notes-2026", "a", "x_y", &"a".repeat(64)] {
        assert!(is_valid_vault_id(id), "{id:?}");
    }
    for id in [
        "",
        "Papers",
        "my vault",
        "a/b",
        "a.b",
        "논문",
        &"a".repeat(65),
    ] {
        assert!(!is_valid_vault_id(id), "{id:?}");
    }
}
