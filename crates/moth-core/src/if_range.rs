//! `If-Range` validator selection.
//!
//! A weak ETag is deliberately not converted into a strong validator. When a
//! weak ETag is present it blocks Last-Modified fallback, matching the HTTP
//! client's established source-identity policy: stripping `W/` would assert
//! byte identity we do not have, so weak means absent.

/// Result of [`select_if_range_validator`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IfRangeSelection {
    /// Value to send in the `If-Range` header, if any.
    pub value: Option<String>,
    /// Whether a weak ETag was present and deliberately dropped.
    pub dropped_weak_etag: bool,
}

/// Selects a validator suitable for HTTP `If-Range`: a strong ETag, or
/// Last-Modified when there is no ETag at all.
///
/// A weak ETag yields no validator and is reported through
/// [`IfRangeSelection::dropped_weak_etag`]; it never falls back to
/// Last-Modified.
pub fn select_if_range_validator(
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> IfRangeSelection {
    let tag = etag.map(str::trim).unwrap_or("");
    if !tag.is_empty() {
        let weak = tag
            .get(..2)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("w/"));
        if weak {
            return IfRangeSelection {
                value: None,
                dropped_weak_etag: true,
            };
        }
        return IfRangeSelection {
            value: Some(tag.to_string()),
            dropped_weak_etag: false,
        };
    }
    let stamp = last_modified.map(str::trim).unwrap_or("");
    if !stamp.is_empty() {
        return IfRangeSelection {
            value: Some(stamp.to_string()),
            dropped_weak_etag: false,
        };
    }
    IfRangeSelection {
        value: None,
        dropped_weak_etag: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAST_MODIFIED: &str = "Wed, 01 Nov 2023 00:00:00 GMT";

    fn selection(value: Option<&str>, dropped_weak_etag: bool) -> IfRangeSelection {
        IfRangeSelection {
            value: value.map(str::to_string),
            dropped_weak_etag,
        }
    }

    #[test]
    fn prefers_a_strong_etag_over_last_modified() {
        assert_eq!(
            select_if_range_validator(Some("\"abc123\""), Some(LAST_MODIFIED)),
            selection(Some("\"abc123\""), false)
        );
    }

    #[test]
    fn falls_back_to_last_modified_when_no_etag_exists() {
        assert_eq!(
            select_if_range_validator(None, Some(LAST_MODIFIED)),
            selection(Some(LAST_MODIFIED), false)
        );
    }

    #[test]
    fn drops_weak_etags_instead_of_forwarding_them() {
        assert_eq!(
            select_if_range_validator(Some("W/\"abc123\""), Some(LAST_MODIFIED)),
            selection(None, true)
        );
        // Case-insensitive: dropping is always the safe direction.
        assert_eq!(
            select_if_range_validator(Some("w/\"abc123\""), None),
            selection(None, true)
        );
    }

    #[test]
    fn reports_no_usable_validator_when_both_are_absent() {
        assert_eq!(
            select_if_range_validator(None, None),
            selection(None, false)
        );
        assert_eq!(
            select_if_range_validator(Some(""), Some("")),
            selection(None, false)
        );
    }

    #[test]
    fn treats_a_blank_etag_as_absent_and_falls_back() {
        assert_eq!(
            select_if_range_validator(Some("   "), Some(LAST_MODIFIED)),
            selection(Some(LAST_MODIFIED), false)
        );
        assert_eq!(
            select_if_range_validator(Some("   "), Some("  ")),
            selection(None, false)
        );
    }

    #[test]
    fn trims_the_selected_validator() {
        assert_eq!(
            select_if_range_validator(Some("  \"abc\"  "), None),
            selection(Some("\"abc\""), false)
        );
        assert_eq!(
            select_if_range_validator(None, Some("  Wed, 01 Nov 2023 00:00:00 GMT  ")),
            selection(Some(LAST_MODIFIED), false)
        );
    }

    #[test]
    fn a_weak_etag_blocks_last_modified_fallback_even_when_blank() {
        assert_eq!(
            select_if_range_validator(Some("W/"), Some(LAST_MODIFIED)),
            selection(None, true)
        );
    }

    #[test]
    fn handles_a_non_ascii_tag_without_panicking() {
        // Not a weak ETag; forwarded trimmed as-is.
        assert_eq!(
            select_if_range_validator(Some("é-tag"), None),
            selection(Some("é-tag"), false)
        );
    }
}
