use std::ops::Range;
use std::path::Path;

use meari_storage::s3::S3Config;
use toml::Spanned;
use toml::de::{DeTable, DeValue};

use crate::CommandResult;

use super::super::files::{ConfigFile, RemoteFile, parse_toml, toml_error};
use super::super::resolve::DEFAULT_REGION;
use super::toml_string;

const EXAMPLES: &str = r#"
# [daemon]
# http_port = 47700
# poll_interval = 15
# debounce = 2
# log_file = "daemon.log"
# log_max_size = "10MiB"

# [trash]
# retention = "30d"
# limit_entries = 1000
# limit_size = "1GiB"

# [gc]
# interval = "24h"
# grace = "7d"

# [safety]
# max_batch_create_count = 2000
# max_batch_upload_bytes = "2GiB"
# max_batch_delete_count = 200
"#;

pub(crate) fn expected(
    mut config: ConfigFile,
    device_name: String,
    remote: &S3Config,
) -> ConfigFile {
    config.device_name = Some(device_name);
    config.remote = RemoteFile {
        endpoint: Some(remote.endpoint.clone()),
        bucket: Some(remote.bucket.clone()),
        region: (config.remote.region.is_some() || remote.region != DEFAULT_REGION)
            .then(|| remote.region.clone()),
        allow_http: (config.remote.allow_http.is_some() || remote.allow_http)
            .then_some(remote.allow_http),
    };
    config
}

pub(crate) fn render(
    path: &Path,
    original: Option<&str>,
    expected: &ConfigFile,
) -> CommandResult<String> {
    let mut text = edit(path, original.unwrap_or_default(), expected)?;
    if original.is_none() {
        if expected.remote.region.is_none() {
            text.push_str("# region = \"auto\"\n");
        }
        if expected.remote.allow_http.is_none() {
            text.push_str("# allow_http = false\n");
        }
        text.push_str(EXAMPLES);
    }
    let parsed: ConfigFile = parse_toml(path, &text)?;
    if parsed.device_name != expected.device_name
        || parsed.remote != expected.remote
        || parsed.daemon != expected.daemon
        || parsed.trash != expected.trash
        || parsed.gc != expected.gc
        || parsed.safety != expected.safety
    {
        return Err(edit_error(path, "could not verify the edited settings"));
    }
    Ok(text)
}

struct Edit {
    range: Range<usize>,
    text: String,
}

fn edit(path: &Path, original: &str, expected: &ConfigFile) -> CommandResult<String> {
    let parsed = DeTable::parse(original).map_err(|error| toml_error(path, original, &error))?;
    let root = parsed.get_ref();
    let newline = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut edits = Vec::new();
    let mut device_line = String::new();
    edit_string(
        &mut edits,
        &mut device_line,
        "device_name",
        root.get("device_name"),
        expected.device_name.as_deref(),
        newline,
    )?;
    if !device_line.is_empty() {
        let position = first_header(root, original);
        edits.push(Edit {
            range: position..position,
            text: device_line,
        });
    }
    edit_remote(path, original, root, &expected.remote, newline, &mut edits)?;
    apply_edits(original, newline, &mut edits)
        .ok_or_else(|| edit_error(path, "invalid setting positions"))
}

fn first_header(root: &DeTable<'_>, original: &str) -> usize {
    root.values()
        .filter_map(|value| header_span(value, original))
        .map(|span| span.start)
        .min()
        .map_or(original.len(), |start| {
            original
                .get(..start)
                .and_then(|before| before.rfind('\n'))
                .map_or(0, |newline| newline + 1)
        })
}

fn header_span(value: &Spanned<DeValue<'_>>, original: &str) -> Option<Range<usize>> {
    // A standard table's value span covers its header. Inline tables start with a brace,
    // and the span of an implicit table is the first key segment that created it.
    let span = value.span();
    (value.get_ref().as_table().is_some() && original.get(span.clone())?.starts_with('['))
        .then_some(span)
}

fn edit_remote(
    path: &Path,
    original: &str,
    root: &DeTable<'_>,
    remote: &RemoteFile,
    newline: &str,
    edits: &mut Vec<Edit>,
) -> CommandResult<()> {
    let existing = root.get("remote");
    let mut missing = String::new();
    for (key, value) in [
        ("endpoint", remote.endpoint.as_deref()),
        ("bucket", remote.bucket.as_deref()),
        ("region", remote.region.as_deref()),
    ] {
        let old = existing.and_then(|table| table.get_ref().get(key));
        edit_string(edits, &mut missing, key, old, value, newline)?;
    }
    if let Some(value) = remote.allow_http {
        let old = existing.and_then(|table| table.get_ref().get("allow_http"));
        if old.and_then(|old| old.get_ref().as_bool()) != Some(value) {
            record_edit(
                edits,
                &mut missing,
                "allow_http",
                old,
                &value.to_string(),
                newline,
            );
        }
    }

    if missing.is_empty() {
        return Ok(());
    }
    let (position, text) = if let Some(table) = existing {
        let position = remote_insert_position(table, original)
            .ok_or_else(|| edit_error(path, "add the missing keys to remote manually"))?;
        (position, missing)
    } else {
        (
            original.len(),
            format!("{newline}[remote]{newline}{missing}"),
        )
    };
    edits.push(Edit {
        range: position..position,
        text,
    });
    Ok(())
}

fn edit_string(
    edits: &mut Vec<Edit>,
    missing: &mut String,
    key: &str,
    old: Option<&Spanned<DeValue<'_>>>,
    value: Option<&str>,
    newline: &str,
) -> CommandResult<()> {
    if let Some(value) = value
        && old.and_then(|old| old.get_ref().as_str()) != Some(value)
    {
        record_edit(edits, missing, key, old, &toml_string(value)?, newline);
    }
    Ok(())
}

fn record_edit(
    edits: &mut Vec<Edit>,
    missing: &mut String,
    key: &str,
    old: Option<&Spanned<DeValue<'_>>>,
    literal: &str,
    newline: &str,
) {
    if let Some(old) = old {
        edits.push(Edit {
            range: old.span(),
            text: literal.to_owned(),
        });
    } else {
        missing.push_str(key);
        missing.push_str(" = ");
        missing.push_str(literal);
        missing.push_str(newline);
    }
}

fn remote_insert_position(table: &Spanned<DeValue<'_>>, original: &str) -> Option<usize> {
    let header_end = header_span(table, original)?.end;
    let last_value_end = table
        .get_ref()
        .as_table()?
        .values()
        .map(|value| value.span().end)
        .max()
        .unwrap_or(header_end);
    let remaining = original.get(last_value_end..)?;
    Some(
        remaining
            .find('\n')
            .map_or(original.len(), |newline| last_value_end + newline + 1),
    )
}

fn apply_edits(original: &str, newline: &str, edits: &mut [Edit]) -> Option<String> {
    // Keep insertion order when device_name and a new remote table both belong at EOF.
    edits.sort_by_key(|edit| edit.range.start);
    let mut text = String::with_capacity(original.len());
    let mut cursor = 0;
    for edit in edits {
        text.push_str(original.get(cursor..edit.range.start)?);
        if edit.range.is_empty() && !text.is_empty() && !text.ends_with('\n') {
            text.push_str(newline);
        }
        text.push_str(&edit.text);
        cursor = edit.range.end;
    }
    text.push_str(original.get(cursor..)?);
    Some(text)
}

fn edit_error(path: &Path, reason: &str) -> String {
    format!("could not edit {}: {reason}", path.display())
}
