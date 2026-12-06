use meari_core::model::TrashEntry;

pub(crate) fn dir(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    relative_path(value)
}

pub(crate) fn relative_path(value: &str) -> Result<String, String> {
    if value.contains('\\') {
        return Err("use '/' to separate path components".to_owned());
    }
    if value
        .split('/')
        .any(|component| matches!(component, "" | "." | ".."))
    {
        return Err("use a vault-relative path without empty, '.' or '..' components".to_owned());
    }
    Ok(value.to_owned())
}

pub(crate) struct TrashSelection<'a> {
    pub(crate) total_count: usize,
    pub(crate) exact_total_bytes: u128,
    pub(crate) matched_count: usize,
    pub(crate) items: Vec<&'a TrashEntry>,
}

impl TrashSelection<'_> {
    pub(crate) fn total_bytes(&self) -> u64 {
        u64::try_from(self.exact_total_bytes).unwrap_or(u64::MAX)
    }
}

pub(crate) fn select<'a>(entries: &'a [TrashEntry], dir: &str, limit: usize) -> TrashSelection<'a> {
    let prefix = format!("{dir}/");
    let mut selection = TrashSelection {
        total_count: entries.len(),
        exact_total_bytes: 0,
        matched_count: 0,
        items: Vec::new(),
    };
    for entry in entries {
        selection.exact_total_bytes += u128::from(entry.size);
        if dir.is_empty()
            || entry.original_parent == dir
            || entry.original_parent.starts_with(&prefix)
        {
            selection.matched_count += 1;
            if selection.items.len() < limit {
                selection.items.push(entry);
            }
        }
    }
    selection
}
