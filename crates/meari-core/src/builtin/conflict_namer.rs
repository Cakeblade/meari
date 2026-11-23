//! Default [`ConflictNamer`]: `stem (device).ext`, numbered on collision.

use crate::policy::{ConflictNameInput, ConflictNamer};

/// Default conflict copy namer.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultConflictNamer;

impl ConflictNamer for DefaultConflictNamer {
    fn resolve_name(&self, input: ConflictNameInput<'_>) -> String {
        let (stem, extension) = split_extension(input.original_name);
        let sibling_names: Vec<String> = input
            .sibling_names
            .iter()
            .map(|name| name.to_lowercase())
            .collect();
        let mut copy_number = 1;

        loop {
            let candidate = copy_name(stem, extension, input.device_name, copy_number);
            if !sibling_names.contains(&candidate.to_lowercase()) {
                return candidate;
            }
            copy_number += 1;
        }
    }
}

fn split_extension(name: &str) -> (&str, Option<&str>) {
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            (stem, Some(extension))
        }
        _ => (name, None),
    }
}

fn copy_name(stem: &str, extension: Option<&str>, device: &str, copy_number: usize) -> String {
    let mut name = if copy_number == 1 {
        format!("{stem} ({device})")
    } else {
        format!("{stem} ({device} {copy_number})")
    };
    if let Some(extension) = extension {
        name.push('.');
        name.push_str(extension);
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_dot_is_preserved_as_part_of_stem() {
        let name = DefaultConflictNamer.resolve_name(ConflictNameInput {
            original_name: "report.",
            device_name: "dev",
            sibling_names: &[],
        });
        assert_eq!(name, "report. (dev)");
    }

    #[test]
    fn unicode_collisions_use_first_available_number() {
        let name = DefaultConflictNamer.resolve_name(ConflictNameInput {
            original_name: "Über.TXT",
            device_name: "DÉV",
            sibling_names: &[
                "Über.TXT".to_owned(),
                "über (dév).txt".to_owned(),
                "ÜBER (DÉV 3).TXT".to_owned(),
            ],
        });
        assert_eq!(name, "Über (DÉV 2).TXT");
    }
}
