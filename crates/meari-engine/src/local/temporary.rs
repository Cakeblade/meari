pub(super) const PREFIX: &str = ".meari-";
pub(super) const SUFFIX: &str = ".tmp";
pub(super) const RANDOM_LENGTH: usize = 6;

pub(crate) fn is_engine_temporary_name(name: &str) -> bool {
    temporary_name_middle(name).is_some()
}

pub(crate) fn is_generated_temporary_name(name: &str) -> bool {
    temporary_name_middle(name).is_some_and(|middle| {
        middle.len() == RANDOM_LENGTH && middle.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

fn temporary_name_middle(name: &str) -> Option<&str> {
    name.strip_prefix(PREFIX)?.strip_suffix(SUFFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_engine_temporary_names_and_the_generated_shape() {
        assert!(is_engine_temporary_name(".meari-ab12CD.tmp"));
        assert!(is_generated_temporary_name(".meari-ab12CD.tmp"));

        for name in [
            ".meari-ab12C.tmp",
            ".meari-ab12CDE.tmp",
            ".meari-ab-2CD.tmp",
            ".meari-.tmp",
        ] {
            assert!(is_engine_temporary_name(name), "{name}");
            assert!(!is_generated_temporary_name(name), "{name}");
        }

        for name in [
            ".meari-ab12CD.TMP",
            "meari-ab12CD.tmp",
            ".meari-notes.txt",
            ".meari-tmp",
        ] {
            assert!(!is_engine_temporary_name(name), "{name}");
            assert!(!is_generated_temporary_name(name), "{name}");
        }
    }
}
