//! Maps the model's BCP 47 `language` tag to the values SearchApi accepts.
//!
//! SearchApi validates `hl` against a fixed list and fails the whole search on
//! any other value (`en-GB` and `he` included), so the tag is resolved here
//! instead of being forwarded. Both lists come from SearchApi's published
//! schema, <https://www.searchapi.io/openapi/google.yaml>.

/// Accepted `hl` (interface language) values, sorted for binary search. The
/// schema's novelty locales (`xx-pirate` and the like) are left out.
const HL_VALUES: [&str; 149] = [
    "ach", "af", "ak", "am", "ar", "az", "be", "bem", "bg", "bh", "bn", "br", "bs", "ca", "chr", "ckb", "co", "crs",
    "cs", "cy", "da", "de", "ee", "el", "en", "eo", "es", "es-419", "et", "eu", "fa", "fi", "fo", "fr", "fy", "ga",
    "gaa", "gd", "gl", "gn", "gu", "ha", "haw", "hi", "hr", "ht", "hu", "hy", "ia", "id", "ig", "is", "it", "iw", "ja",
    "jw", "ka", "kg", "kk", "kl", "km", "kn", "ko", "kri", "ku", "ky", "la", "lg", "ln", "lo", "loz", "lt", "lua",
    "lv", "mfe", "mg", "mi", "mk", "ml", "mn", "mo", "mr", "ms", "mt", "mv", "my", "ne", "nl", "nn", "no", "nso", "ny",
    "nyn", "oc", "om", "or", "pa", "pcm", "pl", "ps", "pt", "pt-br", "pt-pt", "qu", "rm", "rn", "ro", "ru", "rw", "sd",
    "sh", "si", "sk", "sl", "sn", "so", "sq", "sr", "sr-me", "st", "su", "sv", "sw", "ta", "te", "tg", "th", "ti",
    "tk", "tl", "tn", "to", "tr", "tt", "tum", "tw", "ug", "uk", "ur", "uz", "vi", "vu", "wo", "xh", "yi", "yo",
    "zh-cn", "zh-tw", "zu",
];

/// Accepted `lr` (result language) values as `(hl primary subtag, lr value)`,
/// sorted for binary search. Chinese is split by script in [`searchapi_lr`].
const LR_VALUES: [(&str, &str); 40] = [
    ("ar", "lang_ar"),
    ("bg", "lang_bg"),
    ("ca", "lang_ca"),
    ("cs", "lang_cs"),
    ("da", "lang_da"),
    ("de", "lang_de"),
    ("el", "lang_el"),
    ("en", "lang_en"),
    ("es", "lang_es"),
    ("et", "lang_et"),
    ("fa", "lang_fa"),
    ("fi", "lang_fi"),
    ("fr", "lang_fr"),
    ("hi", "lang_hi"),
    ("hr", "lang_hr"),
    ("hu", "lang_hu"),
    ("hy", "lang_hy"),
    ("id", "lang_id"),
    ("is", "lang_is"),
    ("it", "lang_it"),
    ("iw", "lang_iw"),
    ("ja", "lang_ja"),
    ("ko", "lang_ko"),
    ("lt", "lang_lt"),
    ("lv", "lang_lv"),
    ("nl", "lang_nl"),
    ("no", "lang_no"),
    ("pl", "lang_pl"),
    ("pt", "lang_pt"),
    ("ro", "lang_ro"),
    ("ru", "lang_ru"),
    ("sk", "lang_sk"),
    ("sl", "lang_sl"),
    ("sr", "lang_sr"),
    ("sv", "lang_sv"),
    ("th", "lang_th"),
    ("tl", "lang_tl"),
    ("tr", "lang_tr"),
    ("uk", "lang_uk"),
    ("vi", "lang_vi"),
];

/// A language tag reduced to the codes Google uses.
struct GoogleLanguage {
    /// The whole tag in lowercase with `-` separators, such as `pt-br`.
    tag: String,
    /// The primary subtag, with codes Google names differently replaced.
    primary: String,
}

impl GoogleLanguage {
    fn parse(language: &str) -> Self {
        let tag = language.trim().replace('_', "-").to_ascii_lowercase();
        let mut subtags = tag.split('-');
        let primary = subtags.next().unwrap_or_default();
        if primary == "zh" {
            let traditional = subtags.any(|subtag| matches!(subtag, "tw" | "hk" | "mo" | "hant"));
            let tag = if traditional { "zh-tw" } else { "zh-cn" };
            return Self {
                tag: tag.to_owned(),
                primary: primary.to_owned(),
            };
        }
        let primary = match primary {
            "he" => "iw",
            "nb" => "no",
            "jv" => "jw",
            "fil" => "tl",
            other => other,
        }
        .to_owned();
        Self { tag, primary }
    }
}

/// Resolves a language tag to SearchApi's `hl`: the regional value where one
/// exists (`pt-BR` is `pt-br`), otherwise the language (`en-GB` is `en`, `he` is
/// `iw`). An unknown language sends no `hl`, which keeps SearchApi's default.
pub(super) fn searchapi_hl(language: &str) -> Option<&'static str> {
    let GoogleLanguage { tag, primary } = GoogleLanguage::parse(language);
    let hl = [tag, primary]
        .iter()
        .find_map(|code| HL_VALUES.binary_search(&code.as_str()).ok())
        .map(|index| HL_VALUES[index]);
    if hl.is_none() {
        tracing::debug!(language, "web_search language has no SearchApi hl value; sending none");
    }
    hl
}

/// Resolves a language tag to SearchApi's `lr`, so `language: "ja"` returns
/// Japanese pages rather than only a Japanese interface. A language Google
/// cannot restrict results to sends no `lr`.
pub(super) fn searchapi_lr(language: &str) -> Option<&'static str> {
    let GoogleLanguage { tag, primary } = GoogleLanguage::parse(language);
    match (tag.as_str(), primary.as_str()) {
        ("zh-tw", _) => Some("lang_zh-TW"),
        ("zh-cn", _) => Some("lang_zh-CN"),
        // Google restricts results to Norwegian as a whole, not to Nynorsk.
        (_, "nn") => Some("lang_no"),
        (_, primary) => LR_VALUES
            .binary_search_by_key(&primary, |(code, _)| *code)
            .ok()
            .map(|index| LR_VALUES[index].1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_lists_are_sorted_for_binary_search() {
        assert!(HL_VALUES.is_sorted());
        assert!(LR_VALUES.is_sorted());
        for (code, _) in LR_VALUES {
            assert!(HL_VALUES.contains(&code), "{code} must be an hl value");
        }
    }

    #[test]
    fn tags_resolve_to_supported_values() {
        for (language, hl, lr) in [
            ("ja", Some("ja"), Some("lang_ja")),
            ("en-GB", Some("en"), Some("lang_en")),
            (" PT_br ", Some("pt-br"), Some("lang_pt")),
            ("pt-AO", Some("pt"), Some("lang_pt")),
            ("es-419", Some("es-419"), Some("lang_es")),
            ("es-MX", Some("es"), Some("lang_es")),
            ("he", Some("iw"), Some("lang_iw")),
            ("he-IL", Some("iw"), Some("lang_iw")),
            ("iw", Some("iw"), Some("lang_iw")),
            ("nb-NO", Some("no"), Some("lang_no")),
            ("nn", Some("nn"), Some("lang_no")),
            ("jv", Some("jw"), None),
            ("fil-PH", Some("tl"), Some("lang_tl")),
            ("sr-Latn-RS", Some("sr"), Some("lang_sr")),
            ("vi", Some("vi"), Some("lang_vi")),
            ("sw", Some("sw"), None),
            ("zh", Some("zh-cn"), Some("lang_zh-CN")),
            ("zh-Hans-CN", Some("zh-cn"), Some("lang_zh-CN")),
            ("zh-TW", Some("zh-tw"), Some("lang_zh-TW")),
            ("zh-Hant", Some("zh-tw"), Some("lang_zh-TW")),
            ("zh_hk", Some("zh-tw"), Some("lang_zh-TW")),
            ("tlh", None, None),
            ("", None, None),
        ] {
            assert_eq!(searchapi_hl(language), hl, "hl for {language:?}");
            assert_eq!(searchapi_lr(language), lr, "lr for {language:?}");
        }
    }
}
