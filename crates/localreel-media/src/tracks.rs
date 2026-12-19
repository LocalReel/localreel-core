//! Track language helpers re-exported from the 18c processing owner.

pub use localreel_media_processing::{is_chinese, normalize_language};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_letter_codes_become_two_letter_ones() {
        assert_eq!(normalize_language("chi").as_deref(), Some("zh"));
        assert_eq!(normalize_language("zho").as_deref(), Some("zh"));
        assert_eq!(normalize_language("eng").as_deref(), Some("en"));
        assert_eq!(normalize_language("JPN").as_deref(), Some("ja"));
        assert_eq!(normalize_language("ger").as_deref(), Some("de"));
    }

    #[test]
    fn regional_tags_keep_their_script_when_it_matters() {
        assert_eq!(normalize_language("zh-CN").as_deref(), Some("zh"));
        assert_eq!(normalize_language("zh-Hans").as_deref(), Some("zh"));
        assert_eq!(normalize_language("zh-TW").as_deref(), Some("zh-Hant"));
        assert_eq!(normalize_language("zh-Hant").as_deref(), Some("zh-Hant"));
        assert_eq!(normalize_language("en-US").as_deref(), Some("en"));
    }

    #[test]
    fn unknown_and_undefined_languages_are_not_invented() {
        assert_eq!(normalize_language("und"), None);
        assert_eq!(normalize_language("  "), None);
        assert_eq!(normalize_language("tlh").as_deref(), Some("tlh"));
    }

    #[test]
    fn chinese_detection_covers_both_scripts() {
        assert!(is_chinese(Some("zh")));
        assert!(is_chinese(Some("zh-Hant")));
        assert!(!is_chinese(Some("en")));
        assert!(!is_chinese(None));
    }
}
