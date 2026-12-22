//! The sizes that volumes can have. Controller and agent both follow this rule: the controller refuses a request
//! that no such size fulfils before the agent creates anything.

const MEBIBYTE: u64 = 1 << 20;
const SMALLEST_VOLUME: u64 = 16 * MEBIBYTE;

/// The size that a volume gets for a requested size: whole MiB, at least 16 MiB. `None` if no number can
/// hold it.
pub fn rounded_size(requested_bytes: u64) -> Option<u64> {
    requested_bytes
        .max(SMALLEST_VOLUME)
        .checked_next_multiple_of(MEBIBYTE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_rounded_up_to_whole_mebibytes() {
        for (requested, rounded) in [
            (0, Some(16 * MEBIBYTE)),
            (16 * MEBIBYTE, Some(16 * MEBIBYTE)),
            (16 * MEBIBYTE + 1, Some(17 * MEBIBYTE)),
            (1_000_000_000, Some(954 * MEBIBYTE)),
            (u64::MAX, None),
        ] {
            assert_eq!(rounded_size(requested), rounded, "{requested}");
        }
    }
}
