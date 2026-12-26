//! PreMiDBridge pure activity mapping, URL normalization, CORS/host validation,
//! and Discord Rich Presence payload builder (ported from Lencord's `premidBridge.desktop`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use url::Url;

pub(crate) const ID: &str = "PreMiDBridge";
pub(crate) const WEB_PRESENCE_CLIENT_ID: &str = "1366752683628957767";
pub(crate) const MAX_BODY_BYTES: usize = 256 * 1024;
pub(crate) const CLIENT_TIMEOUT_MS: i64 = 30_000;
pub(crate) const STALE_TIMEOUT_MS: i64 = 4_500;
pub(crate) const DEFAULT_PORT: u16 = 3000;
pub(crate) const MAX_ASSET_CACHE: usize = 200;

const TRACKING_PARAMS: &[&str] = &[
    "utm_source",
    "utm_medium",
    "utm_campaign",
    "utm_term",
    "utm_content",
    "fbclid",
    "gclid",
    "si",
    "feature",
    "ref",
    "ref_src",
];

const SITE_LOGOS: &[(&str, &str)] = &[
    (
        "youtube.com",
        "https://cdn.rcd.gg/PreMiD/websites/Y/YouTube/assets/logo.png",
    ),
    (
        "youtu.be",
        "https://cdn.rcd.gg/PreMiD/websites/Y/YouTube/assets/logo.png",
    ),
    (
        "github.com",
        "https://cdn.rcd.gg/PreMiD/websites/G/GitHub/assets/logo.png",
    ),
    (
        "twitch.tv",
        "https://cdn.rcd.gg/PreMiD/websites/T/Twitch/assets/logo.png",
    ),
    (
        "netflix.com",
        "https://cdn.rcd.gg/PreMiD/websites/N/Netflix/assets/logo.png",
    ),
    (
        "crunchyroll.com",
        "https://cdn.rcd.gg/PreMiD/websites/C/Crunchyroll/assets/logo.png",
    ),
    (
        "spotify.com",
        "https://cdn.rcd.gg/PreMiD/websites/S/Spotify/assets/logo.png",
    ),
    (
        "reddit.com",
        "https://cdn.rcd.gg/PreMiD/websites/R/Reddit/assets/logo.png",
    ),
    (
        "anilist.co",
        "https://cdn.rcd.gg/PreMiD/websites/A/AniList/assets/logo.png",
    ),
];

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IncomingButton {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IncomingActivity {
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, rename = "type")]
    pub kind: Option<i64>,
    #[serde(default)]
    pub status_display_type: Option<i64>,
    #[serde(default)]
    pub details: Option<String>,
    #[serde(default)]
    pub details_url: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub start_timestamp: Option<f64>,
    #[serde(default)]
    pub end_timestamp: Option<f64>,
    #[serde(default)]
    pub large_image_key: Option<String>,
    #[serde(default)]
    pub large_image_text: Option<String>,
    #[serde(default)]
    pub large_image_url: Option<String>,
    #[serde(default)]
    pub small_image_key: Option<String>,
    #[serde(default)]
    pub small_image_text: Option<String>,
    #[serde(default)]
    pub small_image_url: Option<String>,
    #[serde(default)]
    pub buttons: Option<Vec<IncomingButton>>,
    #[serde(default)]
    pub url: Option<String>,
}

pub(crate) fn safe_port(raw: f64) -> u16 {
    if raw.is_finite() && raw.fract() == 0.0 && (1024.0..=65535.0).contains(&raw) {
        raw as u16
    } else {
        DEFAULT_PORT
    }
}

pub(crate) fn is_allowed_origin(origin: Option<&str>, port: u16) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    origin.starts_with("chrome-extension://")
        || origin.starts_with("moz-extension://")
        || origin.starts_with("extension://")
        || origin.starts_with("edge-extension://")
        || origin == format!("http://localhost:{port}")
        || origin == format!("http://127.0.0.1:{port}")
}

pub(crate) fn is_allowed_host(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host else {
        return true;
    };
    host.eq_ignore_ascii_case(&format!("localhost:{port}"))
        || host.eq_ignore_ascii_case(&format!("127.0.0.1:{port}"))
}

pub(crate) fn is_valid_http_url(raw: &str) -> bool {
    match Url::parse(raw) {
        Ok(parsed) => matches!(parsed.scheme(), "http" | "https"),
        Err(_) => false,
    }
}

fn is_http_scheme_prefix(raw: &str) -> bool {
    raw.len() >= 7
        && (raw[..7].eq_ignore_ascii_case("http://")
            || (raw.len() >= 8 && raw[..8].eq_ignore_ascii_case("https://")))
}

fn truncate_chars(raw: &str, max: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= max {
        return trimmed.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let mut out: String = trimmed.chars().take(max - 1).collect();
    out.push('…');
    out
}

fn slice_chars(raw: &str, max: usize) -> String {
    raw.chars().take(max).collect()
}

pub(crate) fn normalize_timestamp(ts: Option<f64>) -> Option<i64> {
    let ts = ts?;
    if !ts.is_finite() || ts <= 0.0 {
        return None;
    }
    // Convert Unix seconds (PreMiD / Web Presence) to milliseconds (Discord)
    if ts < 1e12 {
        Some((ts * 1000.0).floor() as i64)
    } else {
        Some(ts.floor() as i64)
    }
}

fn extract_youtube_video_id(path: &str) -> Option<&str> {
    let rest = path
        .strip_prefix("/vi_webp/")
        .or_else(|| path.strip_prefix("/vi/"))?;
    let id = rest.split('/').next()?;
    if id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Some(id)
    } else {
        None
    }
}

pub(crate) fn clean_image_url(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty()
        || (trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case("data:"))
    {
        return None;
    }
    if !is_http_scheme_prefix(trimmed) {
        return (trimmed.len() < 256).then(|| trimmed.to_owned());
    }

    let mut parsed = Url::parse(trimmed).ok()?;
    if let Some(host) = parsed.host_str()
        && (host.contains("ytimg.com") || host.contains("youtube.com"))
        && let Some(video_id) = extract_youtube_video_id(parsed.path())
    {
        return Some(format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"));
    }

    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| {
            let lower = k.to_ascii_lowercase();
            !TRACKING_PARAMS.contains(&lower.as_str())
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.len() != parsed.query_pairs().count() {
        if kept.is_empty() {
            parsed.set_query(None);
        } else {
            let mut serializer = parsed.query_pairs_mut();
            serializer.clear();
            for (k, v) in kept {
                serializer.append_pair(&k, &v);
            }
        }
    }

    let cleaned = parsed.to_string();
    (cleaned.len() < 256).then_some(cleaned)
}

pub(crate) fn rewrite_asset_key(raw: &str) -> String {
    if let Ok(parsed) = Url::parse(raw)
        && parsed.host_str() == Some("www.google.com")
        && parsed.path() == "/s2/favicons"
        && let Some((_, domain)) = parsed.query_pairs().find(|(k, _)| k == "domain")
        && !domain.is_empty()
    {
        return format!(
            "https://icons.duckduckgo.com/ip3/{}.ico",
            encode_component(&domain)
        );
    }
    raw.to_owned()
}

pub(crate) fn resolve_asset_input(raw: Option<&str>) -> Option<String> {
    clean_image_url(raw).map(|key| rewrite_asset_key(&key))
}

fn encode_component(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

fn favicon_url(host: &str) -> String {
    format!(
        "https://icons.duckduckgo.com/ip3/{}.ico",
        encode_component(host)
    )
}

fn is_bare_domain(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Some((_left, tld)) = trimmed.rsplit_once('.') else {
        return false;
    };
    tld.len() >= 2
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

pub(crate) fn hostname_from_activity(incoming: &IncomingActivity) -> Option<String> {
    let first_button_url = incoming
        .buttons
        .as_ref()
        .and_then(|btns| btns.first())
        .and_then(|b| b.url.as_deref());
    let candidates = [
        incoming.url.as_deref(),
        incoming.details_url.as_deref(),
        incoming.large_image_url.as_deref(),
        first_button_url,
    ];
    for raw in candidates.into_iter().flatten() {
        if let Ok(parsed) = Url::parse(raw)
            && let Some(host) = parsed.host_str()
        {
            let host = host.to_ascii_lowercase();
            return Some(host.strip_prefix("www.").unwrap_or(&host).to_owned());
        }
    }
    if let Some(name) = incoming.name.as_deref()
        && is_bare_domain(name)
    {
        let host = name.trim().to_ascii_lowercase();
        return Some(host.strip_prefix("www.").unwrap_or(&host).to_owned());
    }
    None
}

pub(crate) fn fallback_site_icon(incoming: &IncomingActivity) -> Option<String> {
    let host = hostname_from_activity(incoming)?;
    for (domain, logo) in SITE_LOGOS {
        if host == *domain
            || host
                .strip_suffix(domain)
                .is_some_and(|prefix| prefix.ends_with('.'))
        {
            return Some((*logo).to_owned());
        }
    }
    Some(favicon_url(&host))
}

pub(crate) fn resolved_app_id(incoming: &IncomingActivity) -> &str {
    if let Some(id) = incoming.client_id.as_deref()
        && (17..=20).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_digit())
    {
        return id;
    }
    WEB_PRESENCE_CLIENT_ID
}

pub(crate) fn primary_large_image_key(
    incoming: &IncomingActivity,
    fallback: Option<&str>,
) -> Option<String> {
    match incoming.large_image_key.as_deref() {
        Some(key) if !key.trim().is_empty() && key.trim() != "key-default" => Some(key.to_owned()),
        _ => fallback.map(str::to_owned),
    }
}

fn value_to_trimmed_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string().trim().to_owned(),
    }
}

fn value_to_f64_or_zero(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        Some(Value::Bool(true)) => 1.0,
        _ => 0.0,
    }
}

fn js_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0 && !v.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

fn setting_not_false(settings: Option<&Map<String, Value>>, key: &str) -> bool {
    settings.and_then(|s| s.get(key)) != Some(&Value::Bool(false))
}

fn setting_truthy(settings: Option<&Map<String, Value>>, key: &str) -> bool {
    js_truthy(settings.and_then(|s| s.get(key)))
}

/// Convert a KanashiiDev/web-presence `POST /update-rpc` `data` object into [`IncomingActivity`].
pub(crate) fn build_from_web_presence(data: &Value, now_ms: i64) -> IncomingActivity {
    let data_title = value_to_trimmed_string(data.get("title"));
    let raw_artist = value_to_trimmed_string(data.get("artist"));
    let artist_intentionally_empty = raw_artist.is_empty() || raw_artist == "-1";
    let mut data_artist = if artist_intentionally_empty {
        String::new()
    } else {
        raw_artist
    };
    let data_image = value_to_trimmed_string(data.get("image"));
    let data_source = value_to_trimmed_string(data.get("source"));
    let data_link = value_to_trimmed_string(data.get("link"));

    if data_artist.is_empty() && !data_source.is_empty() {
        data_artist = data_source.clone();
    }

    let s = data.get("settings").and_then(Value::as_object);
    let show_artist = setting_not_false(s, "showArtist");
    let show_source = setting_not_false(s, "showSource");
    let show_cover = setting_not_false(s, "showCover");
    let show_buttons = setting_not_false(s, "showButtons");
    let show_time_left = setting_truthy(s, "showTimeLeft");

    let mode = data.get("mode").and_then(Value::as_str).unwrap_or("");
    let is_play = mode == "play";
    let is_watch = mode == "watch";

    let raw_display_type = value_to_f64_or_zero(s.and_then(|m| m.get("statusDisplayType"))) as i64;
    let status_display_type = match raw_display_type {
        0 | 1 | 2 => raw_display_type,
        _ => 1,
    };

    let link_hostname = if !data_link.is_empty() {
        Url::parse(&data_link)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .map(|h| {
                let lower = h.to_ascii_lowercase();
                lower.strip_prefix("www.").unwrap_or(&lower).to_owned()
            })
            .unwrap_or_default()
    } else {
        String::new()
    };

    let default_large = if !link_hostname.is_empty() {
        favicon_url(&link_hostname)
    } else {
        "key-default".to_owned()
    };

    let custom_cover = setting_truthy(s, "customCover");
    let custom_cover_url = value_to_trimmed_string(s.and_then(|m| m.get("customCoverUrl")));
    let custom_placeholder = setting_truthy(s, "customPlaceholder");
    let custom_placeholder_url =
        value_to_trimmed_string(s.and_then(|m| m.get("customPlaceholderUrl")));

    let mut large_image_key = if custom_cover && !custom_cover_url.is_empty() {
        custom_cover_url
    } else if show_cover
        && !data_image.is_empty()
        && !(data_image.len() >= 5 && data_image[..5].eq_ignore_ascii_case("data:"))
    {
        data_image
    } else if custom_placeholder && !custom_placeholder_url.is_empty() {
        custom_placeholder_url
    } else {
        default_large.clone()
    };
    if large_image_key.len() > 299 {
        large_image_key = default_large;
    }

    let mut small_image_key = None;
    let mut small_image_text = None;
    let mut large_image_text = None;
    if !artist_intentionally_empty && show_source && show_artist && !data_source.is_empty() {
        large_image_text = Some(data_source.clone());
    }
    if !artist_intentionally_empty && setting_truthy(s, "showFavIcon") && !link_hostname.is_empty()
    {
        small_image_key = Some(favicon_url(&link_hostname));
        small_image_text = Some(if !data_source.is_empty() {
            data_source.clone()
        } else {
            link_hostname.clone()
        });
        large_image_text = None;
    }

    let existing_buttons: Vec<(String, String)> = data
        .get("buttons")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|b| {
                    let text = value_to_trimmed_string(b.get("text"));
                    let link = value_to_trimmed_string(b.get("link"));
                    (!text.is_empty() && is_valid_http_url(&link)).then_some((text, link))
                })
                .collect()
        })
        .unwrap_or_default();

    let parse_custom = |flag_key: &str, text_key: &str, link_key: &str| -> Option<(String, String)> {
        if !setting_truthy(s, flag_key) {
            return None;
        }
        let text = value_to_trimmed_string(s.and_then(|m| m.get(text_key)));
        let link = value_to_trimmed_string(s.and_then(|m| m.get(link_key)));
        (!text.is_empty() && is_valid_http_url(&link)).then_some((text, link))
    };
    let custom1 = parse_custom("customButton1", "customButton1Text", "customButton1Link");
    let custom2 = parse_custom("customButton2", "customButton2Text", "customButton2Link");

    let merged_buttons: Vec<(String, String)> = if existing_buttons.is_empty() {
        [custom1, custom2].into_iter().flatten().collect()
    } else if existing_buttons.len() == 1 {
        let first_custom = custom1.or(custom2);
        match first_custom {
            Some(c) => vec![existing_buttons[0].clone(), c],
            None => vec![existing_buttons[0].clone()],
        }
    } else {
        vec![
            custom1.unwrap_or_else(|| existing_buttons[0].clone()),
            custom2.unwrap_or_else(|| existing_buttons[1].clone()),
        ]
    };

    let mut buttons = None;
    let mut details_url = None;
    let mut large_image_url = None;
    let mut small_image_url = None;

    if show_buttons {
        let valid_buttons: Vec<IncomingButton> = merged_buttons
            .into_iter()
            .take(2)
            .map(|(text, link)| IncomingButton {
                label: Some(truncate_chars(&text, 32)),
                url: Some(link),
            })
            .collect();

        let source_button = is_valid_http_url(&data_link).then(|| IncomingButton {
            label: Some(truncate_chars(
                &format!(
                    "Open on {}",
                    if data_source.is_empty() {
                        "Source"
                    } else {
                        &data_source
                    }
                ),
                32,
            )),
            url: Some(data_link.clone()),
        });

        buttons = match (valid_buttons.len(), source_button) {
            (2, _) => Some(valid_buttons),
            (1, Some(src)) => Some(vec![valid_buttons[0].clone(), src]),
            (1, None) => Some(valid_buttons),
            (_, Some(src)) => Some(vec![src]),
            _ => None,
        };

        if is_valid_http_url(&data_link) {
            details_url = Some(data_link.clone());
            large_image_url = Some(data_link.clone());
            small_image_url = Some(data_link);
        }
    }

    let position = value_to_f64_or_zero(data.get("position"));
    let duration = value_to_f64_or_zero(data.get("duration"));
    let (start_timestamp, end_timestamp) = if duration > 0.0 {
        let now_seconds = (now_ms as f64 / 1000.0).floor();
        let start = (now_seconds - position) * 1000.0;
        let end = show_time_left.then(|| (now_seconds + (duration - position)) * 1000.0);
        (Some(start), end)
    } else {
        (None, None)
    };

    let name = if show_source && !data_source.is_empty() {
        data_source.clone()
    } else if show_artist && !data_artist.is_empty() {
        data_artist.clone()
    } else {
        "Web Presence".to_owned()
    };

    let state_raw = if show_artist { data_artist } else { data_source };

    IncomingActivity {
        client_id: Some(WEB_PRESENCE_CLIENT_ID.to_owned()),
        name: Some(name),
        kind: Some(if is_play {
            0
        } else if is_watch {
            3
        } else {
            2
        }),
        status_display_type: Some(status_display_type),
        details: (!data_title.is_empty()).then_some(data_title),
        details_url,
        state: (!state_raw.is_empty()).then_some(state_raw),
        start_timestamp,
        end_timestamp,
        large_image_key: Some(large_image_key),
        large_image_text,
        large_image_url,
        small_image_key,
        small_image_text,
        small_image_url,
        buttons,
        url: None,
    }
}

/// Build the Discord `LOCAL_ACTIVITY_UPDATE` activity JSON object.
pub(crate) fn build_discord_activity(
    incoming: &IncomingActivity,
    large_image: Option<&str>,
    small_image: Option<&str>,
    show_buttons: bool,
) -> Value {
    let app_id = resolved_app_id(incoming);
    let mut assets = Map::new();
    if let Some(large) = large_image
        && !large.is_empty()
    {
        assets.insert("large_image".to_owned(), Value::from(large));
        if let Some(text) = incoming.large_image_text.as_deref()
            && !text.is_empty()
        {
            assets.insert("large_text".to_owned(), Value::from(slice_chars(text, 128)));
        }
        if let Some(url) = incoming.large_image_url.as_deref()
            && is_http_scheme_prefix(url)
        {
            assets.insert("large_url".to_owned(), Value::from(url));
        }
    }
    if let Some(small) = small_image
        && !small.is_empty()
    {
        assets.insert("small_image".to_owned(), Value::from(small));
        if let Some(text) = incoming.small_image_text.as_deref()
            && !text.is_empty()
        {
            assets.insert("small_text".to_owned(), Value::from(slice_chars(text, 128)));
        }
        if let Some(url) = incoming.small_image_url.as_deref()
            && is_http_scheme_prefix(url)
        {
            assets.insert("small_url".to_owned(), Value::from(url));
        }
    }

    let valid_buttons: Vec<(String, String)> = if show_buttons {
        incoming
            .buttons
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(|b| {
                let label = b.label.as_deref()?;
                let url = b.url.as_deref()?;
                is_http_scheme_prefix(url).then(|| (slice_chars(label, 32), url.to_owned()))
            })
            .take(2)
            .collect()
    } else {
        Vec::new()
    };

    let start = normalize_timestamp(incoming.start_timestamp);
    let end = normalize_timestamp(incoming.end_timestamp);

    let name = incoming
        .name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("Web Presence");

    let mut activity = Map::new();
    activity.insert("application_id".to_owned(), Value::from(app_id));
    activity.insert("name".to_owned(), Value::from(slice_chars(name, 128)));
    activity.insert(
        "type".to_owned(),
        Value::from(incoming.kind.unwrap_or(3)), // ActivityType::WATCHING
    );
    activity.insert("flags".to_owned(), Value::from(1));

    if let Some(details) = incoming.details.as_deref()
        && !details.is_empty()
    {
        activity.insert("details".to_owned(), Value::from(slice_chars(details, 128)));
    }
    if let Some(details_url) = incoming.details_url.as_deref()
        && is_http_scheme_prefix(details_url)
    {
        activity.insert("details_url".to_owned(), Value::from(details_url));
    }
    if let Some(state) = incoming.state.as_deref()
        && !state.is_empty()
    {
        activity.insert("state".to_owned(), Value::from(slice_chars(state, 128)));
    }
    if let Some(url) = incoming.url.as_deref()
        && is_http_scheme_prefix(url)
    {
        activity.insert("url".to_owned(), Value::from(url));
    }
    if let Some(display_type) = incoming.status_display_type {
        activity.insert("status_display_type".to_owned(), Value::from(display_type));
    }
    if start.is_some() || end.is_some() {
        let mut ts = Map::new();
        if let Some(s) = start {
            ts.insert("start".to_owned(), Value::from(s));
        }
        if let Some(e) = end {
            ts.insert("end".to_owned(), Value::from(e));
        }
        activity.insert("timestamps".to_owned(), Value::Object(ts));
    }
    if !assets.is_empty() {
        activity.insert("assets".to_owned(), Value::Object(assets));
    }
    if !valid_buttons.is_empty() {
        let labels: Vec<Value> = valid_buttons
            .iter()
            .map(|(label, _)| Value::from(label.as_str()))
            .collect();
        let urls: Vec<Value> = valid_buttons
            .iter()
            .map(|(_, url)| Value::from(url.as_str()))
            .collect();
        activity.insert("buttons".to_owned(), Value::Array(labels));
        activity.insert("metadata".to_owned(), json!({ "button_urls": urls }));
    }

    Value::Object(activity)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_seconds_and_milliseconds() {
        assert_eq!(normalize_timestamp(None), None);
        assert_eq!(normalize_timestamp(Some(0.0)), None);
        assert_eq!(normalize_timestamp(Some(-5.0)), None);
        assert_eq!(normalize_timestamp(Some(f64::NAN)), None);
        assert_eq!(
            normalize_timestamp(Some(1_700_000_000.9)),
            Some(1_700_000_000_900)
        );
        assert_eq!(
            normalize_timestamp(Some(1_700_000_000_123.7)),
            Some(1_700_000_000_123)
        );
    }

    #[test]
    fn cleans_urls_rewrites_youtube_and_strips_tracking() {
        assert_eq!(clean_image_url(Some("data:image/png;base64,abc")), None);
        assert_eq!(clean_image_url(Some("  key-default  ")), Some("key-default".to_owned()));
        assert_eq!(
            clean_image_url(Some(
                "https://i.ytimg.com/vi_webp/dQw4w9WgXcQ/maxresdefault.webp?sqp=123"
            )),
            Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg".to_owned())
        );
        assert_eq!(
            clean_image_url(Some(
                "https://example.com/art.png?utm_source=x&fbclid=y&keep=1&si=z"
            )),
            Some("https://example.com/art.png?keep=1".to_owned())
        );
        assert_eq!(
            clean_image_url(Some(&format!("https://example.com/{}", "a".repeat(260)))),
            None
        );
    }

    #[test]
    fn rewrites_google_s2_favicons_to_duckduckgo() {
        assert_eq!(
            resolve_asset_input(Some(
                "https://www.google.com/s2/favicons?domain=example.org&sz=64"
            )),
            Some("https://icons.duckduckgo.com/ip3/example%2Eorg.ico".to_owned())
        );
        assert_eq!(
            rewrite_asset_key("key-default"),
            "key-default".to_owned()
        );
    }

    #[test]
    fn resolves_site_logos_and_duckduckgo_fallback() {
        let yt = IncomingActivity {
            details_url: Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            fallback_site_icon(&yt).as_deref(),
            Some("https://cdn.rcd.gg/PreMiD/websites/Y/YouTube/assets/logo.png")
        );

        let sub = IncomingActivity {
            url: Some("https://music.youtube.com/watch?v=abc".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            fallback_site_icon(&sub).as_deref(),
            Some("https://cdn.rcd.gg/PreMiD/websites/Y/YouTube/assets/logo.png")
        );

        let unknown = IncomingActivity {
            name: Some("www.example.io".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            fallback_site_icon(&unknown).as_deref(),
            Some("https://icons.duckduckgo.com/ip3/example%2Eio.ico")
        );
    }

    #[test]
    fn builds_from_web_presence_payload() {
        let data = json!({
            "status": true,
            "mode": "watch",
            "title": "Episode 1",
            "artist": "Studio Foo",
            "source": "ExampleTV",
            "image": "https://cdn.example.com/cover.jpg",
            "link": "https://www.example.com/watch/1",
            "position": 30,
            "duration": 120,
            "buttons": [
                { "text": "Watch", "link": "https://www.example.com/watch/1" }
            ],
            "settings": {
                "showTimeLeft": true,
                "showFavIcon": true,
                "statusDisplayType": 2,
                "customButton1": true,
                "customButton1Text": "Custom",
                "customButton1Link": "https://example.org/c"
            }
        });

        let act = build_from_web_presence(&data, 1_700_000_000_500);
        assert_eq!(act.client_id.as_deref(), Some(WEB_PRESENCE_CLIENT_ID));
        assert_eq!(act.name.as_deref(), Some("ExampleTV"));
        assert_eq!(act.kind, Some(3));
        assert_eq!(act.status_display_type, Some(2));
        assert_eq!(act.details.as_deref(), Some("Episode 1"));
        assert_eq!(act.state.as_deref(), Some("Studio Foo"));
        assert_eq!(act.start_timestamp, Some(1_699_999_970_000.0));
        assert_eq!(act.end_timestamp, Some(1_700_000_090_000.0));
        assert_eq!(
            act.large_image_key.as_deref(),
            Some("https://cdn.example.com/cover.jpg")
        );
        assert_eq!(
            act.small_image_key.as_deref(),
            Some("https://icons.duckduckgo.com/ip3/example%2Ecom.ico")
        );
        assert_eq!(act.large_image_text, None);
        let btns = act.buttons.unwrap();
        assert_eq!(btns.len(), 2);
        assert_eq!(btns[0].label.as_deref(), Some("Watch"));
        assert_eq!(btns[1].label.as_deref(), Some("Custom"));
    }

    #[test]
    fn builds_from_web_presence_empty_artist_and_play_mode() {
        let data = json!({
            "mode": "play",
            "title": "Lobby",
            "artist": "-1",
            "source": "WebGame",
            "link": "https://game.example.com",
            "settings": { "showFavIcon": true }
        });
        let act = build_from_web_presence(&data, 1_700_000_000_000);
        assert_eq!(act.kind, Some(0));
        assert_eq!(act.state.as_deref(), Some("WebGame"));
        assert_eq!(act.small_image_key, None);
        assert_eq!(act.large_image_text, None);
        assert_eq!(
            act.buttons.as_ref().and_then(|b| b.first()).and_then(|b| b.label.as_deref()),
            Some("Open on WebGame")
        );
    }

    #[test]
    fn builds_discord_activity_with_truncation_and_button_toggle() {
        let incoming = IncomingActivity {
            client_id: Some("123456789012345678".to_owned()),
            name: Some("A".repeat(140)),
            kind: Some(2),
            status_display_type: Some(1),
            details: Some("B".repeat(150)),
            details_url: Some("https://example.com/d".to_owned()),
            state: Some("C".repeat(150)),
            start_timestamp: Some(1_700_000_000.0),
            large_image_text: Some("L".repeat(140)),
            large_image_url: Some("https://example.com/l".to_owned()),
            buttons: Some(vec![
                IncomingButton {
                    label: Some("1".repeat(40)),
                    url: Some("https://example.com/1".to_owned()),
                },
                IncomingButton {
                    label: Some("Two".to_owned()),
                    url: Some("javascript:alert(1)".to_owned()),
                },
                IncomingButton {
                    label: Some("Three".to_owned()),
                    url: Some("https://example.com/3".to_owned()),
                },
            ]),
            ..Default::default()
        };

        let shown = build_discord_activity(&incoming, Some("mp:big"), None, true);
        assert_eq!(shown["application_id"], "123456789012345678");
        assert_eq!(shown["name"].as_str().unwrap().len(), 128);
        assert_eq!(shown["details"].as_str().unwrap().len(), 128);
        assert_eq!(shown["state"].as_str().unwrap().len(), 128);
        assert_eq!(shown["flags"], 1);
        assert_eq!(shown["type"], 2);
        assert_eq!(shown["timestamps"]["start"], 1_700_000_000_000_i64);
        assert_eq!(shown["assets"]["large_image"], "mp:big");
        assert_eq!(shown["buttons"].as_array().unwrap().len(), 2);
        assert_eq!(
            shown["buttons"][0].as_str().unwrap().len(),
            32
        );
        assert_eq!(
            shown["metadata"]["button_urls"],
            json!(["https://example.com/1", "https://example.com/3"])
        );

        let hidden = build_discord_activity(&incoming, Some("mp:big"), None, false);
        assert!(hidden.get("buttons").is_none());
        assert!(hidden.get("metadata").is_none());
    }

    #[test]
    fn validates_origin_and_host() {
        assert!(is_allowed_origin(None, 3000));
        assert!(is_allowed_origin(Some("chrome-extension://abcdef"), 3000));
        assert!(is_allowed_origin(Some("moz-extension://abcdef"), 3000));
        assert!(is_allowed_origin(Some("edge-extension://abcdef"), 3000));
        assert!(is_allowed_origin(Some("http://127.0.0.1:3000"), 3000));
        assert!(!is_allowed_origin(Some("https://evil.example"), 3000));
        assert!(!is_allowed_origin(Some("http://127.0.0.1:3001"), 3000));

        assert!(is_allowed_host(None, 3000));
        assert!(is_allowed_host(Some("127.0.0.1:3000"), 3000));
        assert!(is_allowed_host(Some("localhost:3000"), 3000));
        assert!(!is_allowed_host(Some("evil.example:3000"), 3000));
    }
}
