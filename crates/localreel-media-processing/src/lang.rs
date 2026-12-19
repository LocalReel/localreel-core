//! Pure track-language normalization shared with the legacy tracks facade.

pub fn normalize_language(raw: &str) -> Option<String> {
    let value = raw.trim().to_ascii_lowercase();
    if value.is_empty() || value == "und" || value == "unknown" {
        return None;
    }
    let normalized = match value.as_str() {
        "chi" | "zho" | "zh" | "zh-cn" | "zh-hans" | "chs" | "cmn" => "zh",
        "cht" | "zh-tw" | "zh-hk" | "zh-hant" => "zh-Hant",
        "eng" | "en" | "en-us" | "en-gb" => "en",
        "jpn" | "ja" | "jp" => "ja",
        "kor" | "ko" => "ko",
        "fre" | "fra" | "fr" => "fr",
        "ger" | "deu" | "de" => "de",
        "spa" | "es" => "es",
        "ita" | "it" => "it",
        "rus" | "ru" => "ru",
        "por" | "pt" | "pt-br" => "pt",
        "hin" | "hi" => "hi",
        "ara" | "ar" => "ar",
        "tha" | "th" => "th",
        "vie" | "vi" => "vi",
        other => return Some(other.to_string()),
    };
    Some(normalized.to_string())
}

pub fn is_chinese(language: Option<&str>) -> bool {
    matches!(language, Some(tag) if tag.starts_with("zh"))
}
