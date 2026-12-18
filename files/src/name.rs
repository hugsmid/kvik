//! Local names of compacted files, shared by the writer and the backup (`format-compacted.md` B.1 Name; backup-81d 3.6).

/// The directory under the store holding compacted files.
pub const DATA_DIR: &str = "data";

/// The file name of compacted file `(generation, file_id)`.
pub fn compacted(generation: u32, file_id: u64) -> String {
    format!("{generation:08x}-{file_id:016x}.kvc")
}

/// The `(generation, file_id)` a compacted file name gives, if it is one.
pub fn parse_compacted(name: &str) -> Option<(u32, u64)> {
    let (g, id) = name.strip_suffix(".kvc")?.split_once('-')?;
    let parsed = (
        u32::from_str_radix(g, 16).ok()?,
        u64::from_str_radix(id, 16).ok()?,
    );
    // Only the one name `compacted` writes: fixed width, lower case, no sign.
    (compacted(parsed.0, parsed.1) == name).then_some(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_compacted_name_is_fixed_width_hex_and_parses_back() {
        assert_eq!(compacted(1, 0x2a), "00000001-000000000000002a.kvc");
        assert_eq!(
            compacted(u32::MAX, u64::MAX),
            "ffffffff-ffffffffffffffff.kvc"
        );
        for (g, id) in [(0, 0), (1, 0x2a), (u32::MAX, u64::MAX)] {
            assert_eq!(parse_compacted(&compacted(g, id)), Some((g, id)));
        }
    }

    #[test]
    fn other_names_do_not_parse_as_compacted() {
        for n in [
            "00000001-000000000000002a.kvc.tmp",
            "00000001-000000000000002a.kvl",
            "0000001-000000000000002a.kvc",
            "00000001-00000000000002a.kvc",
            "00000001_000000000000002a.kvc",
            "+0000001-000000000000002a.kvc",
            "00000001-+00000000000002a.kvc",
            "00000001-000000000000002A.kvc",
        ] {
            assert_eq!(parse_compacted(n), None, "{n}");
        }
    }
}
