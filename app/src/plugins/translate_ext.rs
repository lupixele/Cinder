//! Pure helpers for Translate (`src/plugins/translate`) and MessageTranslate (`src/equicordplugins/messageTranslate`, GPL-3.0-or-later):
//! supported service configuration, language tables, CSV exclusion lists, and Google/DeepL/Kagi payload builders.

use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TranslateService {
    Google,
    DeeplFree,
    DeeplPro,
    Kagi,
}

impl TranslateService {
    pub(crate) fn parse(raw: &str) -> Self {
        match raw {
            "deepl" => Self::DeeplFree,
            "deepl-pro" => Self::DeeplPro,
            "kagi" => Self::Kagi,
            _ => Self::Google,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ShowOriginalMode {
    NoOrig,
    OrigInSubtext,
    TransInSubtext,
}

impl ShowOriginalMode {
    pub(crate) fn parse(raw: &str) -> Self {
        match raw {
            "orig-in-subtext" => Self::OrigInSubtext,
            "trans-in-subtext" => Self::TransInSubtext,
            _ => Self::NoOrig,
        }
    }
}

pub(crate) const LANGUAGES: &[(&str, &str)] = &[
    ("auto", "Detect language"),
    ("en", "English"),
    ("es", "Spanish"),
    ("fr", "French"),
    ("de", "German"),
    ("it", "Italian"),
    ("pt", "Portuguese"),
    ("ru", "Russian"),
    ("ja", "Japanese"),
    ("ko", "Korean"),
    ("zh-CN", "Chinese (Simplified)"),
    ("zh-TW", "Chinese (Traditional)"),
    ("ar", "Arabic"),
    ("hi", "Hindi"),
    ("tr", "Turkish"),
    ("pl", "Polish"),
    ("nl", "Dutch"),
    ("uk", "Ukrainian"),
    ("vi", "Vietnamese"),
    ("id", "Indonesian"),
    ("th", "Thai"),
    ("sv", "Swedish"),
    ("da", "Danish"),
    ("fi", "Finnish"),
    ("no", "Norwegian"),
    ("cs", "Czech"),
    ("el", "Greek"),
    ("ro", "Romanian"),
    ("hu", "Hungarian"),
    ("he", "Hebrew"),
];

pub(crate) fn parse_csv_set(raw: &str) -> HashSet<String> {
    raw.split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Resolves either a language code (`"es"`, `"zh-CN"`, `"auto"`) or a human-readable
/// English language name (`"Spanish"`, `"Japanese"`, `"Automatic"`) to a canonical code.
pub(crate) fn resolve_lang_code(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    for (code, name) in LANGUAGES {
        if code.eq_ignore_ascii_case(trimmed) || name.eq_ignore_ascii_case(trimmed) {
            return (*code).to_owned();
        }
    }
    match lower.as_str() {
        "automatic" | "detect" | "auto detect" | "auto-detect" => return "auto".to_owned(),
        "chinese" | "simplified chinese" | "mandarin" => return "zh-CN".to_owned(),
        "traditional chinese" => return "zh-TW".to_owned(),
        _ => {}
    }
    for (code, name) in LANGUAGES {
        if let Some(base) = name.split('(').next().map(str::trim)
            && !base.is_empty()
            && base.eq_ignore_ascii_case(trimmed)
        {
            return (*code).to_owned();
        }
    }
    trimmed.to_owned()
}

fn encode_lang_pair(source: &str, target: &str) -> (String, String) {
    let src_resolved = resolve_lang_code(source);
    let tgt_resolved = resolve_lang_code(target);
    let sl = if src_resolved.is_empty() {
        "auto"
    } else {
        src_resolved.as_str()
    };
    let tl = if tgt_resolved.is_empty() {
        "en"
    } else {
        tgt_resolved.as_str()
    };
    (
        crate::plugins::encode_query_component(sl),
        crate::plugins::encode_query_component(tl),
    )
}

/// Official Vencord Google Translate endpoint (`translate-pa.googleapis.com/v1/translate`).
/// Uses the same public browser client key as `Vendicated/Vencord/src/plugins/translate/utils.ts`.
pub(crate) fn google_pa_url(source: &str, target: &str, text: &str) -> String {
    let (sl, tl) = encode_lang_pair(source, target);
    format!(
        "https://translate-pa.googleapis.com/v1/translate?params.client=gtx&dataTypes=TRANSLATION&key=AIzaSyDLEeFI5OtFBwYBIoK_jj5m32rZK5CkCXA&query.sourceLanguage={sl}&query.targetLanguage={tl}&query.text={}",
        crate::plugins::encode_query_component(text)
    )
}

pub(crate) fn parse_google_pa_answer(body: &Value) -> Option<(String, String, f64)> {
    let translated = body["translation"].as_str()?;
    if translated.is_empty() {
        return None;
    }
    let src = body["sourceLanguage"]
        .as_str()
        .or_else(|| body["detectedLanguages"]["srclangs"][0].as_str())
        .unwrap_or("en")
        .to_owned();
    let confidence = body["detectedLanguages"]["srclangsConfidences"][0]
        .as_f64()
        .unwrap_or(1.0);
    Some((src, translated.to_owned(), confidence))
}

pub(crate) fn google_translate_url(source: &str, target: &str, text: &str) -> String {
    let (sl, tl) = encode_lang_pair(source, target);
    format!(
        "https://translate.googleapis.com/translate_a/single?client=gtx&sl={sl}&tl={tl}&dt=t&q={}",
        crate::plugins::encode_query_component(text)
    )
}

/// Alternate Google Translate endpoint (`dict-chrome-ex`), used when `translate.googleapis.com` rate-limits (`429`).
pub(crate) fn google_chrome_ex_url(source: &str, target: &str, text: &str) -> String {
    let (sl, tl) = encode_lang_pair(source, target);
    format!(
        "https://clients5.google.com/translate_a/t?client=dict-chrome-ex&sl={sl}&tl={tl}&q={}",
        crate::plugins::encode_query_component(text)
    )
}

pub(crate) fn parse_google_chrome_ex_answer(
    body: &Value,
    fallback_source: &str,
) -> Option<(String, String)> {
    let items = body.as_array()?;
    let mut out = String::new();
    let mut detected: Option<String> = None;
    for item in items {
        if let Some(pair) = item.as_array() {
            if let Some(text) = pair.first().and_then(Value::as_str) {
                out.push_str(text);
            }
            if detected.is_none()
                && let Some(src) = pair.get(1).and_then(Value::as_str)
                && !src.is_empty()
            {
                detected = Some(src.to_owned());
            }
        } else if let Some(text) = item.as_str() {
            out.push_str(text);
        }
    }
    if out.is_empty() {
        return None;
    }
    let fallback = if fallback_source.trim().is_empty() || fallback_source.eq_ignore_ascii_case("auto") {
        "en"
    } else {
        fallback_source.trim()
    };
    Some((detected.unwrap_or_else(|| fallback.to_owned()), out))
}

pub(crate) fn parse_google_gtx_answer(body: &Value) -> Option<(String, String, f64)> {
    let translated: String = body[0]
        .as_array()?
        .iter()
        .filter_map(|part| part[0].as_str())
        .collect();
    if translated.is_empty() {
        return None;
    }
    let src = body[2]
        .as_str()
        .or_else(|| body[8][0][0].as_str())
        .unwrap_or("en")
        .to_owned();
    let confidence = body[6].as_f64().unwrap_or(1.0);
    Some((src, translated, confidence))
}

pub(crate) fn deepl_request(
    pro: bool,
    source: &str,
    target: &str,
    text: &str,
) -> (&'static str, Value) {
    let url = if pro {
        "https://api.deepl.com/v2/translate"
    } else {
        "https://api-free.deepl.com/v2/translate"
    };
    let tgt = resolve_lang_code(target);
    let tgt = if tgt.is_empty() { "EN".to_owned() } else { tgt.to_ascii_uppercase() };
    let mut obj = serde_json::Map::new();
    obj.insert("text".into(), json!([text]));
    obj.insert("target_lang".into(), json!(tgt));
    let src_resolved = resolve_lang_code(source);
    let src_clean = src_resolved.split('-').next().unwrap_or("").trim();
    if !src_clean.is_empty() && !src_clean.eq_ignore_ascii_case("auto") {
        obj.insert("source_lang".into(), json!(src_clean.to_ascii_uppercase()));
    }
    (url, Value::Object(obj))
}

pub(crate) fn parse_deepl_answer(body: &Value) -> Option<(String, String)> {
    let entry = body["translations"].as_array()?.first()?;
    let text = entry["text"].as_str()?.to_owned();
    let src = entry["detected_source_language"]
        .as_str()
        .unwrap_or("en")
        .to_ascii_lowercase();
    Some((src, text))
}

pub(crate) fn kagi_request(source: &str, target: &str, text: &str) -> (&'static str, Value) {
    let src_resolved = resolve_lang_code(source);
    let tgt_resolved = resolve_lang_code(target);
    let from = if src_resolved.is_empty() {
        "auto".to_owned()
    } else {
        src_resolved
    };
    let to = if tgt_resolved.is_empty() {
        "en".to_owned()
    } else {
        tgt_resolved
    };
    (
        "https://translate.kagi.com/api/translate",
        json!({
            "text": text,
            "from": from,
            "to": to,
        }),
    )
}

pub(crate) fn parse_kagi_answer(body: &Value) -> Option<(String, String)> {
    let text = body["translation"].as_str()?.to_owned();
    let src = body["detected_language"]["label"]
        .as_str()
        .or_else(|| body["detected_language"].as_str())
        .unwrap_or("Detected")
        .to_owned();
    Some((src, text))
}

pub(crate) fn normalize_lang(code: &str) -> String {
    let lower = code.trim().to_ascii_lowercase();
    lower.split(['-', '_']).next().unwrap_or(&lower).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_parses_google_deepl_kagi_payloads() {
        let url = google_translate_url("auto", "es", "hello world");
        assert!(url.contains("sl=auto"));
        assert!(url.contains("tl=es"));
        let g = parse_google_gtx_answer(&json!([
            [["hola mundo", "hello world"]],
            null,
            "en",
            null,
            null,
            null,
            0.96
        ]))
        .unwrap();
        assert_eq!(g.0, "en");
        assert_eq!(g.1, "hola mundo");

        let (dl_url, dl_body) = deepl_request(false, "auto", "de", "hi");
        assert_eq!(dl_url, "https://api-free.deepl.com/v2/translate");
        assert_eq!(dl_body["target_lang"], "DE");
        assert!(dl_body.get("source_lang").is_none());

        let parsed = parse_deepl_answer(
            &json!({"translations": [{"detected_source_language": "EN", "text": "Hallo"}]}),
        )
        .unwrap();
        assert_eq!(parsed, ("en".to_owned(), "Hallo".to_owned()));
        assert_eq!(normalize_lang("en-US"), "en");

        let cx_url = google_chrome_ex_url("auto", "en", "hola");
        assert!(cx_url.starts_with("https://clients5.google.com/translate_a/t?client=dict-chrome-ex"));
        assert_eq!(
            parse_google_chrome_ex_answer(&json!([["hello\ngoodbye", "es"]]), "auto"),
            Some(("es".to_owned(), "hello\ngoodbye".to_owned()))
        );
        assert_eq!(
            parse_google_chrome_ex_answer(&json!(["hello"]), "fr"),
            Some(("fr".to_owned(), "hello".to_owned()))
        );

        let pa_url = google_pa_url("auto", "en", "hola mundo");
        assert!(pa_url.starts_with("https://translate-pa.googleapis.com/v1/translate?"));
        assert!(pa_url.contains("query.sourceLanguage=auto"));
        assert!(pa_url.contains("query.targetLanguage=en"));
        assert_eq!(
            parse_google_pa_answer(&json!({
                "translation": "hello world",
                "sourceLanguage": "es",
                "detectedLanguages": {
                    "srclangs": ["es"],
                    "srclangsConfidences": [0.98]
                }
            })),
            Some(("es".to_owned(), "hello world".to_owned(), 0.98))
        );
    }

    #[test]
    fn resolves_language_names_and_codes() {
        assert_eq!(resolve_lang_code(" Spanish "), "es");
        assert_eq!(resolve_lang_code("JA"), "ja");
        assert_eq!(resolve_lang_code("Chinese"), "zh-CN");
        assert_eq!(resolve_lang_code("Traditional Chinese"), "zh-TW");
        assert_eq!(resolve_lang_code("Automatic"), "auto");
        let name_url = google_translate_url("Automatic", "Japanese", "hello");
        assert!(name_url.contains("sl=auto"));
        assert!(name_url.contains("tl=ja"));
    }
}
