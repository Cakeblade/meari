//! Built-in zero-config [`PathFilter`]: temp/lock files, OS metadata, and dev artifact folders.

use crate::daemon::{FilterContext, FilterDecision, IgnoreReason, PathFilter};

const TEMP_OR_LOCK_PREFIXES: [&str; 1] = ["~$"];
const TEMP_OR_LOCK_EXTENSIONS: [&str; 4] = ["swp", "part", "crdownload", "tmp"];
const OS_METADATA_NAMES: [&str; 3] = ["Thumbs.db", ".DS_Store", "desktop.ini"];
const DEV_ARTIFACT_NAMES: [&str; 3] = ["node_modules", "__pycache__", ".git"];
const DEV_ARTIFACT_MARKERS: [&str; 2] = ["pyvenv.cfg", "CACHEDIR.TAG"];

/// Default built-in path filter (rules in `docs/modules/daemon/overview.md` §3).
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultPathFilter;

impl PathFilter for DefaultPathFilter {
    fn evaluate(&self, ctx: &FilterContext<'_>) -> FilterDecision {
        if ctx.is_dir {
            evaluate_directory(ctx)
        } else {
            evaluate_file(ctx.name)
        }
    }
}

fn evaluate_directory(ctx: &FilterContext<'_>) -> FilterDecision {
    let matches_name = DEV_ARTIFACT_NAMES
        .iter()
        .any(|name| ctx.name.eq_ignore_ascii_case(name));
    let has_marker = ctx.marker_files.iter().any(|marker| {
        DEV_ARTIFACT_MARKERS
            .iter()
            .any(|name| marker.eq_ignore_ascii_case(name))
    });

    if matches_name || has_marker {
        FilterDecision::Ignore(IgnoreReason::DevArtifactMarker)
    } else {
        FilterDecision::Allow
    }
}

fn evaluate_file(name: &str) -> FilterDecision {
    if is_temp_or_lock_file(name) {
        return FilterDecision::Ignore(IgnoreReason::TempOrLockFile);
    }
    if OS_METADATA_NAMES
        .iter()
        .any(|metadata_name| name.eq_ignore_ascii_case(metadata_name))
    {
        return FilterDecision::Ignore(IgnoreReason::OsMetadata);
    }
    FilterDecision::Allow
}

fn is_temp_or_lock_file(name: &str) -> bool {
    if TEMP_OR_LOCK_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
    {
        return true;
    }
    let Some((_, extension)) = name.rsplit_once('.') else {
        return false;
    };
    TEMP_OR_LOCK_EXTENSIONS
        .iter()
        .any(|temp_extension| extension.eq_ignore_ascii_case(temp_extension))
}
