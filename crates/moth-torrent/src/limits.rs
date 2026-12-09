//! Speed-limit conversion.
//!
//! Mirrors the TypeScript `transmissionLimit` helper: `null`, `undefined` and
//! non-positive values mean unlimited, anything below 1 KiB/s is rejected, and
//! a limit is floored to whole KiB/s before being applied.

use std::num::NonZeroU32;

use crate::error::TorrentError;

/// Smallest accepted non-zero limit, matching the original app's 1 KiB/s floor.
pub const MIN_LIMIT_BYTES_PER_SECOND: u64 = 1024;

/// Convert a bytes-per-second limit into the engine's `NonZeroU32` shape.
///
/// `None` and `Some(0)` are unlimited. A positive value below 1 KiB/s is an
/// error, and larger values are floored to a whole KiB/s, exactly like the
/// Transmission RPC path did.
pub fn limit_from_bytes_per_second(
    limit: Option<u64>,
    label: &'static str,
) -> Result<Option<NonZeroU32>, TorrentError> {
    match limit {
        None | Some(0) => Ok(None),
        Some(bps) if bps < MIN_LIMIT_BYTES_PER_SECOND => Err(TorrentError::LimitTooSmall(label)),
        Some(bps) => {
            let kib = bps / MIN_LIMIT_BYTES_PER_SECOND;
            // Stay a whole KiB and inside u32.
            let capped = kib.min((u32::MAX / 1024) as u64) * 1024;
            Ok(NonZeroU32::new(capped as u32))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlimited_values_map_to_none() {
        assert_eq!(limit_from_bytes_per_second(None, "download").unwrap(), None);
        assert_eq!(
            limit_from_bytes_per_second(Some(0), "download").unwrap(),
            None
        );
    }

    #[test]
    fn rejects_sub_kib_limits() {
        assert!(matches!(
            limit_from_bytes_per_second(Some(1023), "upload"),
            Err(TorrentError::LimitTooSmall("upload"))
        ));
    }

    #[test]
    fn floors_to_whole_kib() {
        assert_eq!(
            limit_from_bytes_per_second(Some(1024), "download")
                .unwrap()
                .map(NonZeroU32::get),
            Some(1024)
        );
        assert_eq!(
            limit_from_bytes_per_second(Some(2048 + 512), "download")
                .unwrap()
                .map(NonZeroU32::get),
            Some(2048)
        );
    }

    #[test]
    fn caps_at_u32() {
        let value = limit_from_bytes_per_second(Some(u64::MAX), "download")
            .unwrap()
            .unwrap()
            .get();
        assert!(value > u32::MAX - 1024);
        assert_eq!(value % 1024, 0);
    }
}
