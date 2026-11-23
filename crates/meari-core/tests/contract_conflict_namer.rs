//! Contract tests for `DefaultConflictNamer`
//! (docs/modules/sync-policy/interface.md §3, docs/plans/M1.md D4).

use meari_core::builtin::DefaultConflictNamer;
use meari_core::policy::{ConflictNameInput, ConflictNamer};

fn resolve(original_name: &str, device_name: &str, siblings: &[&str]) -> String {
    let sibling_names: Vec<String> = siblings.iter().map(|name| (*name).to_owned()).collect();
    DefaultConflictNamer.resolve_name(ConflictNameInput {
        original_name,
        device_name,
        sibling_names: &sibling_names,
    })
}

#[test]
fn inserts_device_name_before_last_extension() {
    assert_eq!(
        resolve("report.final.docx", "win-desktop", &["report.final.docx"]),
        "report.final (win-desktop).docx"
    );
    assert_eq!(
        resolve("논문초안.docx", "win-desktop", &[]),
        "논문초안 (win-desktop).docx"
    );
}

#[test]
fn names_without_extension_get_suffix() {
    assert_eq!(resolve("README", "dev", &[]), "README (dev)");
    // A leading dot is not an extension separator.
    assert_eq!(resolve(".bashrc", "dev", &[]), ".bashrc (dev)");
    assert_eq!(resolve(".config.json", "dev", &[]), ".config (dev).json");
}

#[test]
fn numbers_copies_when_name_is_taken() {
    assert_eq!(
        resolve("a.txt", "dev", &["a.txt", "a (dev).txt"]),
        "a (dev 2).txt"
    );
    assert_eq!(
        resolve("a.txt", "dev", &["a (dev).txt", "a (dev 2).txt"]),
        "a (dev 3).txt"
    );
}

#[test]
fn sibling_comparison_ignores_case() {
    assert_eq!(resolve("a.txt", "dev", &["A (DEV).TXT"]), "a (dev 2).txt");
}
