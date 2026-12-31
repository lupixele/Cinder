//! Domain models and Discord-payload converters for the WhatsApp bridge.

use crate::ids;
use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use wacore::proto_helpers::MessageExt;
use waproto::whatsapp as wa;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WaAuthState {
    Disconnected,
    Connecting,
    QrCode(String),
    PairCode(String),
    PairError(String),
    Connected { own_jid: String, own_name: String },
    LoggedOut(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WaChatKind {
    Dm,
    Group,
    Community,
    CommunitySubgroup,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaContact {
    pub jid: String,
    pub user_id: u64,
    pub phone: String,
    pub name: String,
    pub push_name: String,
    pub last_message_ts_ms: u64,
    #[serde(default)]
    pub no_avatar: bool,
}

impl WaContact {
    pub fn display_name(&self) -> &str {
        self.preferred_name().unwrap_or_else(|| {
            if self.phone.is_empty() {
                "WhatsApp user"
            } else {
                &self.phone
            }
        })
    }

    pub fn preferred_name(&self) -> Option<&str> {
        person_name(&self.jid, &self.name)
            .or_else(|| person_name(&self.jid, self.push_name.trim().trim_start_matches('~')))
    }
}

/// Chat sync sometimes supplies a formatted phone number in the name field.
pub fn person_name<'a>(jid: &str, value: &'a str) -> Option<&'a str> {
    let value = value.trim();
    if value.is_empty()
        || value == "WhatsApp user"
        || value == jid
        || value.ends_with("@lid")
        || value.ends_with("@s.whatsapp.net")
    {
        return None;
    }
    let number = jid.split(['@', ':']).next().unwrap_or_default();
    if value
        .chars()
        .all(|c| c.is_ascii_digit() || c.is_whitespace() || "+-().".contains(c))
        && value
            .chars()
            .filter(char::is_ascii_digit)
            .eq(number.chars())
    {
        return None;
    }
    Some(value)
}

pub fn phone_username(jid: &str) -> String {
    if let Some((local, "s.whatsapp.net" | "c.us")) = jid.split_once('@') {
        let phone = local
            .split(':')
            .next()
            .unwrap_or_default()
            .trim_start_matches('+');
        if !phone.is_empty() && phone.bytes().all(|c| c.is_ascii_digit()) {
            return format!("+{phone}");
        }
    }
    // A private WhatsApp LID is not a telephone number.
    String::new()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaParticipant {
    pub jid: String,
    pub user_id: u64,
    pub name: String,
    pub is_admin: bool,
    pub is_super_admin: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaChat {
    pub jid: String,
    pub channel_id: u64,
    pub kind: WaChatKind,
    pub name: String,
    pub parent_jid: Option<String>,
    pub is_announcement: bool,
    /// Membership comes from participating groups, never the community directory.
    #[serde(default)]
    pub joined: Option<bool>,
    /// Posting policy is independent of the community subgroup hierarchy.
    #[serde(default)]
    pub admins_only: Option<bool>,
    pub pinned: bool,
    pub archived: bool,
    pub unread_count: u32,
    /// Last confirmed read position in Cinder's ordered WhatsApp message IDs.
    #[serde(default)]
    pub read_through: u64,
    pub last_message_ts_ms: u64,
    pub last_message_id: u64,
    pub participants: Vec<WaParticipant>,
    #[serde(default)]
    pub no_avatar: bool,
}

impl WaChat {
    pub fn join_target(&self) -> Option<(&str, &str)> {
        if self.kind != WaChatKind::CommunitySubgroup || self.joined != Some(false) {
            return None;
        }
        Some((self.parent_jid.as_deref()?, &self.jid))
    }

    pub fn mark_read(&mut self) {
        self.read_through = self.read_through.max(self.last_message_id);
        self.unread_count = 0;
    }

    pub fn history_unread(&mut self, count: Option<u32>, newest: u64) {
        if let Some(count) = count
            && newest >= self.last_message_id
            && (count == 0 || newest > self.read_through)
        {
            self.unread_count = count;
        }
    }

    pub fn posting_restriction(&self, own_jid: &str) -> Option<&'static str> {
        if self.kind == WaChatKind::Dm {
            return None;
        }
        if self.kind == WaChatKind::Community || self.joined == Some(false) {
            return Some("You're not a member of this group.");
        }
        let me = self.participants.iter().find(|p| p.jid == own_jid);
        if self.joined.is_none() && me.is_none() {
            return Some("Group membership hasn't been verified.");
        }
        if self.is_announcement || self.admins_only == Some(true) {
            return (!me.is_some_and(|p| p.is_admin || p.is_super_admin))
                .then_some("Only admins can send messages in this group.");
        }
        self.admins_only.is_none().then_some("Group permissions haven't been verified.")
    }

    pub fn is_private_chat(&self) -> bool {
        if self.parent_jid.is_some() || self.is_announcement {
            return false;
        }
        match self.kind {
            WaChatKind::Dm => {
                self.jid.ends_with("@s.whatsapp.net")
                    || self.jid.ends_with("@lid")
                    || self.jid.ends_with("@c.us")
            }
            WaChatKind::Group => self.jid.ends_with("@g.us"),
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaReaction {
    pub emoji: String,
    pub sender_jid: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preview {
    pub link: Option<String>,
    title: Option<String>,
    description: Option<String>,
    pub jpeg: Vec<u8>,
    width: u32,
    height: u32,
}

impl Preview {
    pub fn extract(msg: &wa::Message) -> Option<Self> {
        if msg.is_view_once() {
            return None;
        }
        let base = msg.get_base_message();
        let jpeg = |data: &Option<Vec<u8>>| data.as_ref()
            .filter(|v| v.starts_with(&[255, 216]) && v.len() <= 128 * 1024)
            .cloned().unwrap_or_default();
        if let Some(image) = base.image_message.as_option() {
            let bytes = jpeg(&image.jpeg_thumbnail);
            return (!bytes.is_empty() && image.view_once != Some(true)).then(|| Self {
                link: None, title: None, description: None, jpeg: bytes,
                width: image.width.unwrap_or(320).clamp(1, 16384),
                height: image.height.unwrap_or(240).clamp(1, 16384),
            });
        }
        let text = base.extended_text_message.as_option()?;
        let raw = text.matched_text.as_deref()?.trim();
        if text.view_once == Some(true) || raw.is_empty() || !text.text.as_deref()?.contains(raw) {
            return None;
        }
        let url = url::Url::parse(raw).or_else(|_| url::Url::parse(&format!("https://{raw}"))).ok()?;
        if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() || url.password().is_some() {
            return None;
        }
        let clean = |s: &Option<String>, n| s.as_deref().map(str::trim)
            .filter(|v| !v.is_empty()).map(|v| v.chars().take(n).collect::<String>());
        let title = clean(&text.title, 256);
        let description = clean(&text.description, 1024);
        let bytes = jpeg(&text.jpeg_thumbnail);
        if title.is_none() && description.is_none() && bytes.is_empty() {
            return None;
        }
        Some(Self {
            title: title.or_else(|| url.host_str().map(str::to_owned)),
            description, link: Some(url.into()), jpeg: bytes,
            width: text.thumbnail_width.unwrap_or(96).clamp(1, 4096),
            height: text.thumbnail_height.unwrap_or(96).clamp(1, 4096),
        })
    }
}

impl WaMessage {
    pub fn needs_history_media(&self) -> bool {
        if let Some(media) = &self.media {
            return !media.can_download();
        }
        self.legacy_document_name().is_some()
            || self.content.starts_with("[Document] ")
            || self.preview.is_none()
                && (self.content == "[Image]"
                    || self.content.starts_with("[Image] ")
                    || self.content.contains("https://")
                    || self.content.contains("http://"))
    }

    fn legacy_document_name(&self) -> Option<&str> {
        let name = self
            .content
            .strip_prefix("[Document: ")?
            .strip_suffix(']')?;
        (!name.trim().is_empty()).then_some(name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Preview>,
    #[serde(default)]
    pub media: Option<crate::media::Media>,
    pub wa_id: String,
    pub synthetic_id: u64,
    pub chat_jid: String,
    pub channel_id: u64,
    pub sender_jid: String,
    pub sender_name: String,
    pub from_me: bool,
    pub timestamp_ms: u64,
    pub content: String,
    pub edited: bool,
    pub edited_at_ms: Option<u64>,
    pub reply_to_wa_id: Option<String>,
    pub reply_to_synthetic_id: Option<u64>,
    pub reactions: Vec<WaReaction>,
}

/// Converts Unix milliseconds into an RFC-3339 timestamp string for `dc-state`.
pub fn format_rfc3339(ts_ms: u64) -> String {
    let millis = i64::try_from(ts_ms).unwrap_or(0);
    let dt: DateTime<Utc> = Utc
        .timestamp_millis_opt(millis)
        .single()
        .unwrap_or_else(Utc::now);
    dt.to_rfc3339()
}

/// Extracts displayable text (or descriptive media label) from a `wa::Message`.
pub fn extract_message_content(msg: &wa::Message) -> Option<String> {
    if let Some(text) = msg.text_content() {
        let trimmed = text.trim_end();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    let base = msg.get_base_message();
    if let Some(caption) = base.get_caption().filter(|c| !c.trim().is_empty()) {
        let prefix = if base.image_message.as_option().is_some() {
            "[Image]"
        } else if base.video_message.as_option().is_some() {
            "[Video]"
        } else if base.document_message.as_option().is_some() {
            "[Document]"
        } else {
            "[Media]"
        };
        return Some(format!("{prefix} {caption}"));
    }
    if base.image_message.as_option().is_some() {
        return Some("[Image]".to_owned());
    }
    if let Some(video) = base.video_message.as_option() {
        return Some(if video.gif_playback == Some(true) {
            "[GIF]".to_owned()
        } else {
            "[Video]".to_owned()
        });
    }
    if let Some(audio) = base.audio_message.as_option() {
        return Some(if audio.ptt == Some(true) {
            "[Voice Message]".to_owned()
        } else {
            "[Audio]".to_owned()
        });
    }
    if base.sticker_message.as_option().is_some() {
        return Some("[Sticker]".to_owned());
    }
    if let Some(doc) = base.document_message.as_option() {
        let name = crate::media::safe_filename(crate::media::document_name(doc));
        return Some(format!("[Document: {name}]"));
    }
    if base.contact_message.as_option().is_some()
        || base.contacts_array_message.as_option().is_some()
    {
        return Some("[Contact]".to_owned());
    }
    if base.location_message.as_option().is_some()
        || base.live_location_message.as_option().is_some()
    {
        return Some("[Location]".to_owned());
    }
    if let Some(poll) = base
        .poll_creation_message
        .as_option()
        .or(base.poll_creation_message_v2.as_option())
        .or(base.poll_creation_message_v3.as_option())
    {
        let title = poll.name.as_deref().unwrap_or("Poll");
        return Some(format!("[Poll: {title}]"));
    }
    if let Some(call) = base.call.as_option() {
        let _ = call;
        return Some("[Call]".to_owned());
    }
    None
}

fn plain_web_link(content: &str) -> Option<url::Url> {
    content.split_whitespace().find_map(|part| {
        let raw = part.trim_end_matches(['.', ',', '!', ';']);
        if !raw.starts_with("https://") && !raw.starts_with("http://") {
            return None;
        }
        let url = url::Url::parse(raw).ok()?;
        (url.host_str().is_some() && url.username().is_empty() && url.password().is_none())
            .then_some(url)
    })
}

// Older logs include generated labels in the message text. Suppress them
// only when the corresponding file card supplies the missing context.
fn attachment_caption<'a>(text: &'a str, filename: Option<&str>) -> &'a str {
    let Some(filename) = filename else { return text };
    let (prefix, last) = text.trim_end().rsplit_once('\n').unwrap_or(("", text.trim_end()));
    let last = last.trim();
    if last == filename {
        return prefix.trim_end();
    }
    for (marker, named) in [("[Document]", "[Document: "), ("[Image]", "[Image: ")] {
        let named_file = last.strip_prefix(named).and_then(|s| s.strip_suffix(']'));
        if last == marker
            || named_file.is_some_and(|name| crate::media::safe_filename(name) == filename)
            || last.strip_prefix(marker).map(str::trim) == Some(filename)
        {
            return prefix.trim_end();
        }
        if let Some(caption) = text.strip_prefix(marker)
            && caption.starts_with(char::is_whitespace)
        {
            return caption.trim_start();
        }
    }
    text
}

/// A stable order keeps reaction pills in place on updates from linked devices.
pub fn reaction_summary(reactions: &[WaReaction], own_jid: Option<&str>) -> Vec<Value> {
    let mut reaction_counts: BTreeMap<&str, (usize, bool)> = BTreeMap::new();
    for r in reactions {
        let entry = reaction_counts
            .entry(r.emoji.as_str())
            .or_insert((0, false));
        entry.0 += 1;
        if r.sender_jid == "me" || own_jid == Some(r.sender_jid.as_str()) {
            entry.1 = true;
        }
    }
    reaction_counts
        .into_iter()
        .map(|(emoji, (count, me))| {
            json!({
                "count": count,
                "me": me,
                "emoji": { "id": Value::Null, "name": emoji }
            })
        })
        .collect()
}

#[test]
fn linked_reactions_keep_counts_and_identity_in_stable_order() {
    let make = |sender: &str, emoji: &str| WaReaction {
        sender_jid: sender.to_owned(), emoji: emoji.to_owned(),
    };
    let mut entries = vec![make("peer", "z"), make("self", "z"), make("other", "a")];
    let summary = reaction_summary(&entries, Some("self"));
    entries.reverse();
    assert_eq!(summary, reaction_summary(&entries, Some("self")));
    assert_eq!(summary[1]["count"], 2);
    assert_eq!(summary[1]["me"], true);
    assert_eq!(summary[0]["me"], false);
    assert!(reaction_summary(&[], Some("self")).is_empty());
}

/// Converts a WhatsApp message into a Discord REST/Gateway message JSON object.
pub fn to_discord_message_json(
    msg: &WaMessage,
    own_jid: Option<&str>,
    own_name: Option<&str>,
    nonce: Option<&str>,
) -> Value {
    let (author_id, username, global_name) = if msg.from_me {
        // Even cached "me" rows and linked-device echoes use the WhatsApp account.
        let jid = own_jid
            .filter(|id| !id.is_empty())
            .unwrap_or(&msg.sender_jid);
        let display = own_name
            .and_then(|name| person_name(jid, name))
            .or_else(|| person_name(jid, &msg.sender_name))
            .unwrap_or("You");
        (ids::user_id(jid), phone_username(jid), display.to_owned())
    } else {
        let uid = ids::user_id(&msg.sender_jid);
        let phone = phone_username(&msg.sender_jid);
        let display = person_name(&msg.sender_jid, &msg.sender_name)
            .unwrap_or_else(|| {
                if phone.is_empty() {
                    "WhatsApp user"
                } else {
                    &phone
                }
            })
            .to_owned();
        (uid, phone, display)
    };

    let preview_url = format!("wa://media/{}/{}/preview", msg.channel_id, msg.synthetic_id);
    let mut embeds = Vec::new();
    let mut attachments = Vec::new();
    if let Some(media) = &msg.media {
        let url = if media.can_download() {
            format!("wa://media/{}/{}", msg.channel_id, msg.synthetic_id)
        } else {
            String::new()
        };
        attachments.push(json!({
            "id": msg.synthetic_id.to_string(), "filename": media.filename, "size": media.size,
            "content_type": media.mime, "url": url, "proxy_url": url,
            "width": media.width, "height": media.height,
        }));
    } else if let Some(name) = msg.legacy_document_name() {
        attachments.push(json!({
            "id": msg.synthetic_id.to_string(), "filename": crate::media::safe_filename(name),
            "url": "", "proxy_url": "",
        }));
    }
    if let Some(preview) = &msg.preview {
        if let Some(link) = &preview.link {
            let mut card = json!({"type":"link", "url":link, "title":preview.title, "description":preview.description});
            if !preview.jpeg.is_empty() {
                card["thumbnail"] = json!({"url":preview_url, "proxy_url":preview_url,
                    "width":preview.width,"height":preview.height});
            }
            embeds.push(card);
        } else if attachments.is_empty() && !preview.jpeg.is_empty() {
            attachments.push(json!({"id":msg.synthetic_id.to_string(),"filename":"preview.jpg",
                "size":preview.jpeg.len(),"content_type":"image/jpeg","url":preview_url,
                "proxy_url":preview_url,"width":preview.width,"height":preview.height}));
        }
    }
    // Plain links (including our own sends) have no publisher metadata.
    // Render the destination locally without contacting sites in private chats.
    if embeds.is_empty() && attachments.is_empty()
        && let Some(url) = plain_web_link(&msg.content)
    {
        embeds.push(json!({"type":"link", "url":url.as_str(), "title":url.host_str()}));
    }
    let content = attachment_caption(
        &msg.content,
        attachments.first().and_then(|file| file["filename"].as_str()),
    );
    let mut out = json!({
        "id": msg.synthetic_id.to_string(),
        "channel_id": msg.channel_id.to_string(),
        "content": content,
        "timestamp": format_rfc3339(msg.timestamp_ms),
        "edited_timestamp": msg.edited_at_ms.map(format_rfc3339),
        "tts": false,
        "mention_everyone": false,
        "mentions": [],
        "mention_roles": [],
        "attachments": attachments,
        "embeds": embeds,
        "reactions": reaction_summary(&msg.reactions, own_jid),
        "pinned": false,
        "type": if msg.reply_to_synthetic_id.is_some() { 19 } else { 0 },
        "author": {
            "id": author_id.to_string(),
            "username": username,
            "global_name": global_name,
            "discriminator": "0",
            "avatar": if ids::is_wa_id(author_id) { Value::from("wa") } else { Value::Null },
        }
    });

    if let Some(reply_id) = msg.reply_to_synthetic_id {
        out["message_reference"] = json!({
            "channel_id": msg.channel_id.to_string(),
            "message_id": reply_id.to_string(),
        });
    }
    if let Some(nonce) = nonce {
        out["nonce"] = json!(nonce);
    }
    out
}

/// Converts a WhatsApp JID's user part into a readable phone/handle string.
pub fn jid_label(jid: &str) -> String {
    if jid.ends_with("@lid") {
        return "WhatsApp user".into();
    }
    let bare = jid.split('@').next().unwrap_or(jid);
    if bare.chars().all(|c| c.is_ascii_digit()) && !bare.is_empty() {
        format!("+{bare}")
    } else {
        bare.to_owned()
    }
}


#[cfg(test)]
mod preview_tests {
    use super::*;

    #[test]
    fn file_cards_replace_only_generated_labels_and_duplicate_names() {
        let file = Some("student-guide.pdf");
        for text in ["[Document] student-guide.pdf", "[Document: student-guide.pdf]", "student-guide.pdf"] {
            assert_eq!(attachment_caption(text, file), "");
            assert_eq!(attachment_caption(text, None), text);
        }
        assert_eq!(attachment_caption("[Document] Read page 3", file), "Read page 3");
        assert_eq!(attachment_caption("Please reply.\n[Document] student-guide.pdf", file), "Please reply.");
        assert_eq!(attachment_caption("See student-guide.pdf", file), "See student-guide.pdf");
        let photo = Some("photo.jpg");
        for text in ["[Image]", "[Image] photo.jpg", "[Image: photo.jpg]", "photo.jpg"] {
            assert_eq!(attachment_caption(text, photo), "");
            assert_eq!(attachment_caption(text, None), text);
        }
        assert_eq!(attachment_caption("[Image] Campus", photo), "Campus");
        assert_eq!(attachment_caption("Campus\n[Image]", photo), "Campus");
    }

    #[test]
    fn bare_links_keep_the_actual_destination_and_respect_suppression() {
        let link = plain_web_link("see https://example.org/sample.").unwrap();
        assert_eq!(link.as_str(), "https://example.org/sample");
        for text in ["<https://example.org>", "file:///example", "https://me@example.org"] {
            assert!(plain_web_link(text).is_none());
        }
    }

    #[test]
    fn preview_needs_a_visible_web_link_and_excludes_view_once_media() {
        let mut msg = wa::Message::default();
        let mut text = wa::message::ExtendedTextMessage::default();
        text.text = Some("See https://example.org/a".into());
        text.title = Some("Example".into());
        text.matched_text = Some("https://example.org/a".into());
        msg.extended_text_message = waproto::protobuf::MessageField::some(text.clone());
        let card = Preview::extract(&msg).unwrap();
        assert_eq!(card.title.as_deref(), Some("Example"));
        assert_eq!(card.link.as_deref(), Some("https://example.org/a"));
        text.matched_text = Some("https://other.example".into());
        msg.extended_text_message = waproto::protobuf::MessageField::some(text);
        assert!(Preview::extract(&msg).is_none());

        let mut img = wa::message::ImageMessage::default();
        img.view_once = Some(true);
        img.jpeg_thumbnail = Some(vec![255,216,255,217]);
        msg.image_message = waproto::protobuf::MessageField::some(img);
        assert!(Preview::extract(&msg).is_none());
    }
}
