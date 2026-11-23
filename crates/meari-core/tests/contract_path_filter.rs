//! Contract tests for `DefaultPathFilter`
//! (docs/modules/daemon/overview.md §3, docs/plans/M1.md D6).

use meari_core::builtin::DefaultPathFilter;
use meari_core::daemon::{FilterContext, FilterDecision, IgnoreReason, PathFilter};

fn evaluate(name: &str, is_dir: bool, marker_files: &[&str]) -> FilterDecision {
    let ctx = FilterContext {
        vault_id: "vault",
        parent_dir: "docs",
        name,
        is_dir,
        marker_files,
    };
    DefaultPathFilter.evaluate(&ctx)
}

#[test]
fn ignores_temp_and_lock_files() {
    for name in [
        "~$report.docx",
        "draft.swp",
        "movie.part",
        "setup.crdownload",
        "cache.tmp",
        "REPORT.TMP",
    ] {
        assert_eq!(
            evaluate(name, false, &[]),
            FilterDecision::Ignore(IgnoreReason::TempOrLockFile),
            "{name}"
        );
    }
}

#[test]
fn ignores_os_metadata_files() {
    for name in ["Thumbs.db", ".DS_Store", "desktop.ini", "THUMBS.DB"] {
        assert_eq!(
            evaluate(name, false, &[]),
            FilterDecision::Ignore(IgnoreReason::OsMetadata),
            "{name}"
        );
    }
}

#[test]
fn ignores_dev_artifact_dirs_by_name_or_marker() {
    for name in ["node_modules", "__pycache__", ".git", "Node_Modules"] {
        assert_eq!(
            evaluate(name, true, &[]),
            FilterDecision::Ignore(IgnoreReason::DevArtifactMarker),
            "{name}"
        );
    }
    assert_eq!(
        evaluate("my-env", true, &["bin", "pyvenv.cfg"]),
        FilterDecision::Ignore(IgnoreReason::DevArtifactMarker)
    );
    assert_eq!(
        evaluate("out", true, &["CACHEDIR.TAG"]),
        FilterDecision::Ignore(IgnoreReason::DevArtifactMarker)
    );
}

#[test]
fn allows_regular_entries() {
    assert_eq!(evaluate("report.docx", false, &[]), FilterDecision::Allow);
    assert_eq!(evaluate("notes.tmp.txt", false, &[]), FilterDecision::Allow);
    assert_eq!(evaluate("src", true, &["README.md"]), FilterDecision::Allow);
    // Dev artifact names apply to directories only.
    assert_eq!(evaluate("node_modules", false, &[]), FilterDecision::Allow);
}
