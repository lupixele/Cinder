//! WhatsApp media stays behind opaque local IDs. Only the worker sees download keys.
use serde::{Deserialize, Serialize};
use std::path::Path;
use wacore::{
    download::{Downloadable, MediaType},
    proto_helpers::MessageExt,
};
use waproto::whatsapp as wa;
use whatsapp_rust::client::Client;

const LIMIT: u64 = 100 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Media {
    kind: String,
    pub filename: String,
    pub mime: String,
    pub size: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    path: String,
    key: Vec<u8>,
    hash: Vec<u8>,
    encrypted_hash: Vec<u8>,
}

impl std::fmt::Debug for Media {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Media")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl Downloadable for Media {
    fn direct_path(&self) -> Option<&str> {
        Some(&self.path)
    }
    fn media_key(&self) -> Option<&[u8]> {
        Some(&self.key)
    }
    fn file_enc_sha256(&self) -> Option<&[u8]> {
        Some(&self.encrypted_hash)
    }
    fn file_sha256(&self) -> Option<&[u8]> {
        Some(&self.hash)
    }
    fn file_length(&self) -> Option<u64> {
        self.size
    }
    fn app_info(&self) -> MediaType {
        match self.kind.as_str() {
            "image" => MediaType::Image,
            "video" => MediaType::Video,
            "audio" => MediaType::Audio,
            "sticker" => MediaType::Sticker,
            _ => MediaType::Document,
        }
    }
}

impl Media {
    pub(crate) fn can_download(&self) -> bool {
        self.path.starts_with('/')
            && self.key.len() == 32
            && self.hash.len() == 32
            && self.encrypted_hash.len() == 32
    }

    pub fn extract(message: &wa::Message) -> Option<Self> {
        if message.is_view_once() {
            return None;
        }
        let m = message.get_base_message();
        let (data, kind, name, mime, width, height): (&dyn Downloadable, _, _, _, _, _) =
            if let Some(a) = m.image_message.as_option() {
                (
                    a,
                    "image",
                    "image.jpg",
                    a.mimetype.as_deref(),
                    a.width,
                    a.height,
                )
            } else if let Some(a) = m.video_message.as_option() {
                (
                    a,
                    "video",
                    "video.mp4",
                    a.mimetype.as_deref(),
                    a.width,
                    a.height,
                )
            } else if let Some(a) = m.audio_message.as_option() {
                (a, "audio", "audio.ogg", a.mimetype.as_deref(), None, None)
            } else if let Some(a) = m.sticker_message.as_option() {
                (
                    a,
                    "sticker",
                    "sticker.webp",
                    a.mimetype.as_deref(),
                    a.width,
                    a.height,
                )
            } else if let Some(a) = m.document_message.as_option() {
                (
                    a,
                    "document",
                    document_name(a),
                    a.mimetype.as_deref(),
                    None,
                    None,
                )
            } else {
                return None;
            };
        let media = Self {
            kind: kind.into(),
            filename: safe_filename(name),
            mime: mime
                .unwrap_or(match kind {
                    "image" => "image/jpeg",
                    "sticker" => "image/webp",
                    _ => "application/octet-stream",
                })
                .into(),
            width: width
                .filter(|v| *v > 0)
                .or_else(|| matches!(kind, "image" | "sticker").then_some(320)),
            height: height
                .filter(|v| *v > 0)
                .or_else(|| matches!(kind, "image" | "sticker").then_some(240)),
            size: data.file_length(),
            path: data.direct_path().unwrap_or_default().into(),
            key: data.media_key().unwrap_or_default().into(),
            hash: data.file_sha256().unwrap_or_default().into(),
            encrypted_hash: data.file_enc_sha256().unwrap_or_default().into(),
        };
        (kind == "document" || media.can_download()).then_some(media)
    }

    pub async fn download(&self, client: Option<&Client>, root: &Path, preview_limit: Option<u64>) -> Result<Vec<u8>, String> {
        let limit = preview_limit.unwrap_or(LIMIT).min(LIMIT);
        if !self.can_download() {
            return Err("WhatsApp did not supply the attachment download details".into());
        }
        if self.size.is_some_and(|size| size > limit) {
            return Err("Oversized attachment".into());
        }
        let name: String = self.hash.iter().map(|b| format!("{b:02x}")).collect();
        let path = root.join(name);
        if let Ok(metadata) = tokio::fs::metadata(&path).await
            && metadata.len() <= limit
            && self.size.is_none_or(|size| metadata.len() == size)
            && let Ok(bytes) = tokio::fs::read(&path).await
            && bytes.len() as u64 == metadata.len()
        {
            return Ok(bytes);
        }
        let bytes = client.ok_or("WhatsApp disconnected")?
            .download(
                self,
                whatsapp_rust::download::DownloadLimits::new(limit + 64, limit),
            )
            .await
            .map_err(|e| e.to_string())?;
        if preview_limit.is_none() && tokio::fs::create_dir_all(root).await.is_ok() {
            let tmp = path.with_extension("part");
            if let Ok(mut file) = std::fs::File::create_new(&tmp) {
                use std::io::Write;
                let ok = file.write_all(&bytes).is_ok() && file.sync_all().is_ok();
                drop(file);
                if ok {
                    let _ = tokio::fs::rename(&tmp, &path).await;
                } else {
                    let _ = tokio::fs::remove_file(&tmp).await;
                }
            }
        }
        Ok(bytes)
    }
}

pub(crate) fn document_name(document: &wa::message::DocumentMessage) -> &str {
    document
        .file_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .or(document.title.as_deref())
        .unwrap_or("file")
}

pub(crate) fn safe_filename(name: &str) -> String {
    name.rsplit(['/', '\\'])
        .next()
        .map(str::trim)
        .filter(|name| !matches!(*name, "" | "." | ".."))
        .unwrap_or("file")
        .replace(':', "_")
}

pub async fn upload(
    client: &Client,
    path: &Path,
    name: &str,
    caption: &str,
) -> Result<wa::Message, String> {
    let name = if name.is_empty() {
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    } else {
        name
    };
    let (kind, mime) = match name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => (MediaType::Image, "image/jpeg"),
        "png" => (MediaType::Image, "image/png"),
        "mp4" => (MediaType::Video, "video/mp4"),
        "mp3" if caption.is_empty() => (MediaType::Audio, "audio/mpeg"),
        "ogg" if caption.is_empty() => (MediaType::Audio, "audio/ogg"),
        "pdf" => (MediaType::Document, "application/pdf"),
        _ => (MediaType::Document, "application/octet-stream"),
    };
    let metadata = tokio::fs::metadata(path).await.map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() > LIMIT {
        return Err("Choose a file up to 100 MiB".into());
    }
    let bytes = tokio::fs::read(path).await.map_err(|e| e.to_string())?;
    let up = client
        .upload(bytes, kind, Default::default())
        .await
        .map_err(|e| e.to_string())?;
    let mut msg = wa::Message::default();
    macro_rules! fill {
        ($a:expr) => {{
            let a = $a.get_or_insert_default();
            a.url = Some(up.url.into());
            a.direct_path = Some(up.direct_path.into());
            a.media_key = Some(up.media_key.to_vec().into());
            a.file_sha256 = Some(up.file_sha256.to_vec().into());
            a.file_enc_sha256 = Some(up.file_enc_sha256.to_vec().into());
            a.file_length = Some(up.file_length);
            a.media_key_timestamp = Some(up.media_key_timestamp);
            a.mimetype = Some(mime.into());
            a
        }};
    }
    match kind {
        MediaType::Image => fill!(msg.image_message).caption = Some(caption.into()),
        MediaType::Video => fill!(msg.video_message).caption = Some(caption.into()),
        MediaType::Audio => {
            fill!(msg.audio_message);
        }
        _ => {
            let doc = fill!(msg.document_message);
            doc.file_name = Some(name.into());
            doc.caption = Some(caption.into());
        }
    }
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn media_metadata_round_trip_excludes_view_once() {
        let mut msg = wa::Message::default();
        let a = msg.image_message.get_or_insert_default();
        a.file_length = Some(10);
        a.direct_path = Some("/test".into());
        a.media_key = Some(vec![1; 32].into());
        a.file_sha256 = Some(vec![2; 32].into());
        a.file_enc_sha256 = Some(vec![3; 32].into());
        a.mimetype = Some("image/jpeg".into());
        let media = Media::extract(&msg).unwrap();
        assert_eq!(media.size, Some(10));
        assert_eq!(
            serde_json::from_slice::<Media>(&serde_json::to_vec(&media).unwrap()).unwrap(),
            media
        );
        msg.image_message.get_or_insert_default().view_once = Some(true);
        assert!(Media::extract(&msg).is_none());
    }
}
