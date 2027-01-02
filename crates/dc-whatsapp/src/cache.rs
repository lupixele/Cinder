//! Lightweight persistent JSON + per-chat JSONL cache under `<data_dir>/whatsapp/`.

use crate::ids;
use crate::model::{
    WaChat, WaChatKind, WaContact, WaMessage, WaParticipant, WaReaction, jid_label,
};
use crate::model::{person_name, phone_username};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CacheIndex {
    #[serde(default)]
    pub jid_aliases: HashMap<String, String>,
    pub own_jid: String,
    pub own_name: String,
    #[serde(default)]
    pub own_about: String,
    pub contacts: HashMap<String, WaContact>,
    pub chats: HashMap<String, WaChat>,
    /// Reverse lookup from synthetic Discord channel/guild/user IDs back to WhatsApp JIDs.
    pub id_to_jid: HashMap<u64, String>,
    /// Map from synthetic WhatsApp message ID -> `(chat_jid, wa_msg_id)`.
    pub msg_lookup: HashMap<u64, (String, String)>,
}

pub struct WaCache {
    // The phone can return a requested message after it was revoked locally.
    pub(crate) requested_files: HashMap<(String, String), std::time::Instant>,
    root: PathBuf,
    pending_cleanup: Vec<PathBuf>,
    pub(crate) contacts_pending: bool,
    index_writable: bool,
    pub(crate) group_sync: std::sync::Arc<tokio::sync::Mutex<()>>,
    // A shared group supplies WhatsApp's photo lookup context for non-contacts.
    pub(crate) sender_groups: HashMap<u64, String>,
    pub index: CacheIndex,
}

impl WaCache {
    pub fn open(root: PathBuf) -> Self {
        let _ = fs::create_dir_all(root.join("messages"));
        let _ = fs::create_dir_all(root.join("avatars"));
        let index_path = root.join("index.json");
        // Never replace an unreadable index with an empty one. Preserve malformed
        // JSON before rebuilding, and recover a complete interrupted first save.
        let load = |path: &Path| -> std::io::Result<CacheIndex> {
            Ok(serde_json::from_slice(&fs::read(path)?)?)
        };
        let tmp = root.join("index.json.tmp");
        let (index, index_writable) = match load(&index_path) {
            Ok(index) => (index, true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                (load(&tmp).unwrap_or_default(), true)
            }
            Err(err) => {
                tracing::warn!("Could not open WhatsApp cache index: {err}");
                let preserved = matches!(
                    err.kind(),
                    std::io::ErrorKind::InvalidData | std::io::ErrorKind::UnexpectedEof
                ) && fs::hard_link(&index_path, root.join("index.json.damaged"))
                    .is_ok();
                (load(&tmp).unwrap_or_default(), preserved)
            }
        };
        let mut cache = Self {
            requested_files: HashMap::new(),
            root,
            index,
            index_writable,
            pending_cleanup: vec![],
            contacts_pending: false,
            group_sync: Default::default(),
            sender_groups: HashMap::new(),
        };
        for contact in cache.index.contacts.values_mut() {
            contact.phone = phone_username(&contact.jid);
            if person_name(&contact.jid, &contact.name).is_none() {
                contact.name.clear();
            }
        }
        let keys: Vec<_> = cache
            .index
            .chats
            .keys()
            .chain(cache.index.contacts.keys())
            .cloned()
            .collect();
        for key in keys {
            let target = cache.canonical(&key);
            if key != target {
                cache.merge_peer(&key, &target);
            }
        }
        cache.reconcile_hierarchy();
        cache.restore_read_positions();
        cache
    }

    // Upgrade old caches and locate partial unread boundaries without opening every chat log.
    pub fn restore_read_positions(&mut self) {
        let mut ids = HashMap::<&str, Vec<u64>>::new();
        for (&id, (jid, _)) in &self.index.msg_lookup {
            if let Some(chat) = self.index.chats.get_mut(jid) {
                chat.last_message_id = chat.last_message_id.max(id);
                if chat.unread_count != 0 {
                    ids.entry(jid).or_default().push(id);
                }
            }
        }
        for chat in self.index.chats.values_mut() {
            if chat.unread_count == 0 || chat.last_message_id <= chat.read_through && chat.read_through != 0 {
                chat.mark_read();
            } else if let Some(rows) = ids.get_mut(chat.jid.as_str()) {
                rows.sort_unstable();
                if let Some(index) = rows.len().checked_sub(chat.unread_count as usize + 1) {
                    chat.read_through = chat.read_through.max(rows[index]);
                }
                if chat.read_through > 0 {
                    chat.unread_count = chat.unread_count.min(
                        (rows.len() - rows.partition_point(|id| *id <= chat.read_through)) as u32
                    );
                }
            }
        }
    }

    pub fn apply_self_receipt(&mut self, jid: &str, messages: &[&str]) -> bool {
        let Some(chat) = self.index.chats.get_mut(jid) else { return false };
        let lookup = &self.index.msg_lookup;
        if lookup.get(&chat.last_message_id).is_some_and(|(peer, id)| peer == jid && messages.contains(&id.as_str())) {
            if chat.unread_count == 0 && chat.read_through >= chat.last_message_id {
                return false;
            }
            chat.mark_read();
            return true;
        }
        let pending = messages.iter().copied().collect::<std::collections::HashSet<_>>();
        let Some(read) = lookup.iter().filter_map(|(&id, (peer, key))| {
            (id > chat.read_through && peer == jid && pending.contains(key.as_str())).then_some(id)
        }).max() else { return false };
        chat.read_through = read;
        let remaining = lookup.iter().filter(|(id, (peer, _))| **id > read && peer == jid).count();
        chat.unread_count = chat.unread_count.min(remaining as u32);
        true
    }

    fn bare(raw: &str) -> String {
        use wacore_binary::Jid;
        raw.parse::<Jid>()
            .map(|j| j.to_non_ad().to_string())
            .unwrap_or_else(|_| raw.into())
    }

    pub fn canonical(&self, raw: &str) -> String {
        let bare = Self::bare(raw);
        self.index.jid_aliases.get(&bare).cloned().unwrap_or(bare)
    }

    pub fn link(&mut self, a: &str, b: &str) -> bool {
        let (a, b) = (Self::bare(a), Self::bare(b));
        let (lid, pn) = if a.ends_with("@lid") { (a, b) } else { (b, a) };
        if !lid.ends_with("@lid")
            || !pn.ends_with("@s.whatsapp.net")
            || self.index.jid_aliases.contains_key(&lid)
        {
            return false;
        }
        if !self.merge_peer(&lid, &pn) {
            return false;
        }
        self.index.jid_aliases.insert(lid, pn);
        true
    }

    fn merge_peer(&mut self, old: &str, target: &str) -> bool {
        let dst = ids::dm_channel_id(target);
        if let Some(chat) = self.index.chats.get(old).cloned() {
            if chat.kind != WaChatKind::Dm {
                return false;
            }
            let path = self.chat_file(chat.channel_id);
            let dest = self.chat_file(dst);
            let mut rows = match strict_log(&path) {
                Ok(rows) => rows,
                Err(_) => return false,
            };
            let Ok(existing) = strict_log(&dest) else {
                return false;
            };
            rows.extend(existing);
            let mut by_id = HashMap::new();
            for mut msg in rows {
                msg.channel_id = dst;
                msg.chat_jid = target.into();
                if !msg.from_me {
                    msg.sender_jid = target.into();
                }
                msg.synthetic_id = ids::message_id(target, &msg.wa_id, msg.timestamp_ms);
                by_id.insert(msg.wa_id.clone(), msg);
            }
            let mut rows: Vec<_> = by_id.into_values().collect();
            rows.sort_by_key(|m| (m.timestamp_ms, m.synthetic_id));
            resolve_replies(&mut rows);
            if !rows.is_empty() && !write_jsonl_messages(&dest, &rows) {
                return false;
            }
            self.index
                .msg_lookup
                .retain(|_, (j, _)| j != old && j != target);
            for m in &rows {
                self.index
                    .msg_lookup
                    .insert(m.synthetic_id, (target.into(), m.wa_id.clone()));
            }
            self.index.chats.remove(old);
            self.ensure_chat(target, WaChatKind::Dm, None);
            let merged = self.index.chats.get_mut(target).unwrap();
            merged.pinned |= chat.pinned;
            merged.unread_count = merged.unread_count.max(chat.unread_count);
            merged.read_through = merged.read_through.max(chat.read_through);
            if merged.last_message_ts_ms == 0 {
                merged.archived = chat.archived;
            }
            merged.last_message_ts_ms = merged.last_message_ts_ms.max(chat.last_message_ts_ms);
            if let Some(m) = rows.last() {
                merged.last_message_id = m.synthetic_id;
            }
            if path != dest {
                self.pending_cleanup.push(path);
            }
        }
        if let Some(c) = self.index.contacts.remove(old) {
            let entry = self.upsert_contact(target, None, None, c.last_message_ts_ms);
            self.upsert_contact(
                target,
                entry.name.is_empty().then_some(&c.name),
                entry.push_name.is_empty().then_some(&c.push_name),
                0,
            );
            if self.read_avatar(entry.user_id).is_none()
                && let Some(data) = self.read_avatar(c.user_id)
            {
                self.write_avatar(entry.user_id, &data);
            }
        }
        for jid in self.index.id_to_jid.values_mut() {
            if jid == old {
                *jid = target.into();
            }
        }
        let target_uid = ids::user_id(target);
        for chat in self.index.chats.values_mut() {
            if chat.kind == WaChatKind::Dm {
                continue;
            }
            if chat.participants.iter().any(|p| p.jid == target) {
                chat.participants.retain(|p| p.jid != old);
            } else {
                for p in &mut chat.participants {
                    if p.jid == old {
                        p.jid = target.into();
                        p.user_id = target_uid;
                    }
                }
            }
        }
        true
    }

    pub fn avatar_file_in(root: &Path, synthetic_id: u64) -> PathBuf {
        root.join("avatars")
            .join(format!("{synthetic_id:016x}.bin"))
    }

    pub fn read_avatar_in(root: &Path, synthetic_id: u64) -> Option<Vec<u8>> {
        fs::read(Self::avatar_file_in(root, synthetic_id))
            .ok()
            .filter(|b| !b.is_empty())
    }

    pub fn write_avatar_in(root: &Path, synthetic_id: u64, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let target = Self::avatar_file_in(root, synthetic_id);
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = target.with_extension(format!("{}.{}.tmp", std::process::id(), serial));
        if fs::write(&tmp, bytes)
            .and_then(|_| fs::rename(&tmp, &target))
            .is_err()
        {
            let _ = fs::remove_file(tmp);
        }
    }

    pub(crate) fn has_avatar(&self, id: u64) -> bool {
        fs::metadata(Self::avatar_file_in(&self.root, id)).is_ok_and(|m| m.is_file() && m.len() > 0)
    }

    pub fn read_avatar(&self, synthetic_id: u64) -> Option<Vec<u8>> {
        Self::read_avatar_in(&self.root, synthetic_id)
    }

    pub fn write_avatar(&self, synthetic_id: u64, bytes: &[u8]) {
        Self::write_avatar_in(&self.root, synthetic_id, bytes);
    }

    pub fn media_dir(&self) -> PathBuf {
        self.root.join("media")
    }

    pub fn db_path(&self) -> PathBuf {
        self.root.join("whatsapp.db")
    }

    pub fn save_index(&mut self) {
        if !self.index_writable {
            return;
        }
        let target = self.root.join("index.json");
        let tmp = self.root.join("index.json.tmp");
        let commit = || -> std::io::Result<()> {
            let bytes = serde_json::to_vec(&self.index)?;
            fs::write(&tmp, bytes)?;
            fs::rename(&tmp, &target)
        };
        if let Err(err) = commit() {
            tracing::warn!("Failed to save WhatsApp cache index: {err}");
            return;
        }
        for path in self.pending_cleanup.drain(..) {
            let _ = fs::remove_file(path);
        }
    }

    pub fn clear_all(&mut self) {
        self.contacts_pending = false;
        self.group_sync = Default::default();
        self.sender_groups.clear();
        self.pending_cleanup.clear();
        let _ = fs::remove_dir_all(self.media_dir());
        self.index = CacheIndex::default();
        self.index_writable = true;
        for file in ["index.json", "index.json.tmp", "index.json.damaged"] {
            let _ = fs::remove_file(self.root.join(file));
        }
        let _ = fs::remove_file(self.root.join("whatsapp.db"));
        let _ = fs::remove_dir_all(self.root.join("messages"));
        let _ = fs::remove_dir_all(self.root.join("avatars"));
        let _ = fs::create_dir_all(self.root.join("messages"));
        let _ = fs::create_dir_all(self.root.join("avatars"));
    }

    pub fn upsert_contact(
        &mut self,
        jid: &str,
        name: Option<&str>,
        push_name: Option<&str>,
        ts_ms: u64,
    ) -> WaContact {
        let canonical = self.canonical(jid);
        let jid = canonical.as_str();
        let uid = ids::user_id(jid);
        self.index.id_to_jid.insert(uid, jid.to_owned());
        let entry = self
            .index
            .contacts
            .entry(jid.to_owned())
            .or_insert_with(|| WaContact {
                jid: jid.to_owned(),
                user_id: uid,
                phone: phone_username(jid),
                name: String::new(),
                push_name: String::new(),
                last_message_ts_ms: 0,
                no_avatar: false,
            });
        if let Some(n) = name.and_then(|s| person_name(jid, s)) {
            entry.name = n.to_owned();
        }
        if let Some(p) = push_name.and_then(|s| person_name(jid, s.trim().trim_start_matches('~')))
        {
            entry.push_name = p.to_owned();
        }
        if ts_ms > entry.last_message_ts_ms {
            entry.last_message_ts_ms = ts_ms;
        }
        if let Some(chat) = self.index.chats.get_mut(jid)
            && chat.kind == WaChatKind::Dm
        {
            chat.name = entry.display_name().into();
        }
        entry.clone()
    }

    pub fn ensure_chat(&mut self, jid: &str, kind: WaChatKind, name: Option<&str>) -> WaChat {
        let canonical = self.canonical(jid);
        let jid = canonical.as_str();
        let channel_id = match kind {
            WaChatKind::Dm => ids::dm_channel_id(jid),
            WaChatKind::Group => ids::group_dm_channel_id(jid),
            WaChatKind::Community => ids::community_guild_id(jid),
            WaChatKind::CommunitySubgroup => ids::community_channel_id(jid),
        };
        self.index.id_to_jid.insert(channel_id, jid.to_owned());

        let fallback_name = if kind == WaChatKind::Dm {
            self.index
                .contacts
                .get(jid)
                .map(|c| c.display_name().to_owned())
                .unwrap_or_else(|| jid_label(jid))
        } else {
            jid_label(jid)
        };

        let old_channel_id = self.index.chats.get(jid).map(|c| c.channel_id);
        let chat = self
            .index
            .chats
            .entry(jid.to_owned())
            .or_insert_with(|| WaChat {
                jid: jid.to_owned(),
                channel_id,
                kind,
                name: fallback_name.clone(),
                parent_jid: None,
                is_announcement: false,
                joined: None,
                admins_only: None,
                pinned: false,
                archived: false,
                unread_count: 0,
                read_through: 0,
                last_message_ts_ms: 0,
                last_message_id: 0,
                participants: Vec::new(),
                no_avatar: false,
            });

        // Never downgrade a Community or CommunitySubgroup back to a plain Group when
        // sparse HistorySync entries lack community hierarchy metadata.
        if kind_rank(kind) > kind_rank(chat.kind) {
            chat.kind = kind;
            chat.channel_id = channel_id;
        }
        let target_channel_id = chat.channel_id;
        if let Some(n) = name.filter(|s| !s.trim().is_empty()) {
            chat.name = n.trim().to_owned();
        } else if chat.name.is_empty() {
            chat.name = fallback_name;
        }
        let out = chat.clone();
        if let Some(prev_id) = old_channel_id
            && prev_id != target_channel_id
        {
            self.migrate_chat_messages(prev_id, target_channel_id);
        }
        self.index
            .id_to_jid
            .insert(target_channel_id, jid.to_owned());
        out
    }

    /// Ensures any group linked to a parent community is classified as `CommunitySubgroup`
    /// with its community-channel ID rather than leaking into standalone Groups.
    pub fn reconcile_hierarchy(&mut self) {
        let mut upgrades: Vec<(String, u64, u64)> = Vec::new();
        for (jid, chat) in &mut self.index.chats {
            if chat.parent_jid.is_some() && chat.kind == WaChatKind::Group {
                let old_id = chat.channel_id;
                let new_id = ids::community_channel_id(jid);
                chat.kind = WaChatKind::CommunitySubgroup;
                chat.channel_id = new_id;
                if old_id != new_id {
                    upgrades.push((jid.clone(), old_id, new_id));
                }
            }
            self.index.id_to_jid.insert(chat.channel_id, jid.clone());
        }
        for (_, old_id, new_id) in upgrades {
            self.migrate_chat_messages(old_id, new_id);
        }
    }

    fn migrate_chat_messages(&mut self, old_channel_id: u64, new_channel_id: u64) {
        let old_path = self.chat_file(old_channel_id);
        let new_path = self.chat_file(new_channel_id);
        let Some(mut old_msgs) = log_for_update(&old_path) else {
            return;
        };
        if old_msgs.is_empty() {
            return;
        }
        for msg in &mut old_msgs {
            msg.channel_id = new_channel_id;
        }
        let Some(existing) = log_for_update(&new_path) else {
            return;
        };
        let mut merged: HashMap<String, WaMessage> =
            existing.into_iter().map(|m| (m.wa_id.clone(), m)).collect();
        for msg in old_msgs {
            merged.entry(msg.wa_id.clone()).or_insert(msg);
        }
        let mut list: Vec<WaMessage> = merged.into_values().collect();
        list.sort_by_key(|m| (m.timestamp_ms, m.synthetic_id));
        resolve_replies(&mut list);
        if write_jsonl_messages(&new_path, &list) {
            self.pending_cleanup.push(old_path);
        }
    }

    pub fn set_no_avatar(&mut self, synthetic_id: u64, missing: bool) {
        if let Some(jid) = self.index.id_to_jid.get(&synthetic_id).cloned() {
            if let Some(c) = self.index.contacts.get_mut(&jid) {
                c.no_avatar = missing;
            }
            if let Some(chat) = self.index.chats.get_mut(&jid) {
                chat.no_avatar = missing;
            }
        }
    }

    pub fn is_no_avatar(&self, synthetic_id: u64) -> bool {
        self.index.id_to_jid.get(&synthetic_id).is_some_and(|jid| {
            self.index.chats.get(jid).is_some_and(|c| c.no_avatar)
                || self.index.contacts.get(jid).is_some_and(|c| c.no_avatar)
        })
    }

    pub fn contact_name_for(&self, jid: &str) -> String {
        if jid == "me" || (!self.index.own_jid.is_empty() && jid == self.index.own_jid) {
            if !self.index.own_name.is_empty() {
                return self.index.own_name.clone();
            }
            return "You".to_owned();
        }
        self.index
            .contacts
            .get(jid)
            .map(|c| c.display_name().to_owned())
            .unwrap_or_else(|| jid_label(jid))
    }

    pub(crate) fn lookup_media(path: &Path, message: u64) -> Option<WaMessage> {
        let file = File::open(path).ok()?;
        let key = format!("\"synthetic_id\":{message}");
        BufReader::new(file).lines().map_while(Result::ok)
            .filter(|line| line.contains(&key))
            .filter_map(|line| serde_json::from_str::<WaMessage>(&line).ok())
            .filter(|m| m.synthetic_id == message)
            .last()
    }

    pub(crate) fn chat_file(&self, channel_id: u64) -> PathBuf {
        self.root
            .join("messages")
            .join(format!("{channel_id:016x}.jsonl"))
    }

    /// Reads all stored messages for `channel_id`, deduplicated and sorted oldest-to-newest.
    pub fn read_chat_messages(&self, channel_id: u64) -> Vec<WaMessage> {
        read_jsonl_messages(&self.chat_file(channel_id))
    }

    fn index_group_sender(&mut self, msg: &WaMessage) {
        if msg.from_me || !msg.chat_jid.ends_with("@g.us") || msg.sender_jid.ends_with("@g.us") {
            return;
        }
        let jid = self.canonical(&msg.sender_jid);
        if !(jid.ends_with("@lid") || jid.ends_with("@s.whatsapp.net")) {
            return;
        }
        let uid = ids::user_id(&jid);
        self.index.id_to_jid.insert(uid, jid.clone());
        self.sender_groups.insert(uid, msg.chat_jid.clone());
        if !self
            .index
            .contacts
            .get(&jid)
            .is_some_and(|c| c.preferred_name().is_some())
            && let Some(name) = person_name(&msg.sender_jid, &msg.sender_name)
            && person_name(&jid, name).is_some()
        {
            self.upsert_contact(&jid, None, Some(name), 0);
        }
    }

    /// Appends or updates a message in the chat log and updates `last_message_*` metadata.
    pub fn upsert_message(&mut self, msg: &WaMessage) {
        let append = || -> std::io::Result<()> {
            let mut line = serde_json::to_vec(msg)?;
            line.push(b'\n');
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.chat_file(msg.channel_id))?
                .write_all(&line)
        };
        if let Err(err) = append() {
            tracing::warn!("Failed to append WhatsApp message: {err}");
            return;
        }
        self.index_group_sender(msg);
        self.index_message(msg);
    }

    fn index_message(&mut self, msg: &WaMessage) {
        self.index
            .msg_lookup
            .insert(msg.synthetic_id, (msg.chat_jid.clone(), msg.wa_id.clone()));
        if let Some(chat) = self.index.chats.get_mut(&msg.chat_jid) {
            chat.last_message_ts_ms = chat.last_message_ts_ms.max(msg.timestamp_ms);
            chat.last_message_id = chat.last_message_id.max(msg.synthetic_id);
        }
    }

    /// Reconcile a resend in place. Never insert a new message or replace local edits.
    pub(crate) fn restore_media(&self, incoming: WaMessage) -> Option<WaMessage> {
        let media = incoming.media.filter(|media| media.can_download())?;
        let path = self.chat_file(incoming.channel_id);
        let mut list = log_for_update(&path)?;
        let old = list.iter_mut().find(|row| {
            row.wa_id == incoming.wa_id
                && row.chat_jid == incoming.chat_jid
                && row.channel_id == incoming.channel_id
                && row.from_me == incoming.from_me
                && (row.from_me
                    || self.canonical(&row.sender_jid) == self.canonical(&incoming.sender_jid))
        })?;
        if !old.needs_history_media() {
            return None;
        }
        old.media = Some(media);
        let mut updated = old.clone();
        self.refresh_author(&mut updated);
        write_jsonl_messages(&path, &list).then_some(updated)
    }

    /// Bulk-imports historical messages for a chat without quadratic file rewrites.
    pub fn merge_history_messages(&mut self, channel_id: u64, incoming: Vec<WaMessage>) -> Vec<WaMessage> {
        if incoming.is_empty() {
            return vec![];
        }
        let path = self.chat_file(channel_id);
        let Ok(existing) = strict_log(&path) else {
            tracing::warn!("Skipping WhatsApp history merge after read failure");
            return vec![];
        };
        let mut by_id: HashMap<_, _> = existing.into_iter().map(|m| (m.wa_id.clone(), m)).collect();
        let before = by_id.len();
        let mut restored = Vec::new();
        for m in incoming {
            if let Some(old) = by_id.get_mut(&m.wa_id) {
                let media = m.media.as_ref().is_some_and(|incoming| {
                    old.media
                        .as_ref()
                        .is_none_or(|existing| !existing.can_download() && incoming.can_download())
                });
                let preview = old.preview.is_none() && m.preview.is_some() && !old.edited;
                let poll = match (&mut old.poll, m.poll) {
                    (None, Some(incoming_poll)) => {
                        old.poll = Some(incoming_poll);
                        true
                    }
                    (Some(existing_poll), Some(incoming_poll)) => {
                        existing_poll.merge_from(incoming_poll)
                    }
                    _ => false,
                };
                if media { old.media = m.media; }
                if preview { old.preview = m.preview; }
                if media || preview || poll {
                    restored.push(old.clone());
                }
            } else {
                by_id.insert(m.wa_id.clone(), m);
            }
        }
        if by_id.len() == before && restored.is_empty() {
            for row in by_id.values() {
                if !self.index.msg_lookup.contains_key(&row.synthetic_id) {
                    self.index_message(row);
                }
            }
            return vec![];
        }
        let mut list: Vec<WaMessage> = by_id.into_values().collect();
        list.sort_by_key(|m| (m.timestamp_ms, m.synthetic_id));
        resolve_replies(&mut list);
        if !write_jsonl_messages(&path, &list) {
            return vec![];
        }
        for row in &list {
            self.index_message(row);
        }
        restored
    }

    /// Applies an edit to a stored message by WhatsApp stanza ID, returning the updated copy.
    pub fn apply_edit(
        &mut self,
        chat_jid: &str,
        wa_id: &str,
        new_content: String,
        edited_at_ms: u64,
    ) -> Option<WaMessage> {
        let chat = self.index.chats.get(chat_jid)?;
        let channel_id = chat.channel_id;
        let path = self.chat_file(channel_id);
        let mut list = log_for_update(&path)?;
        let target = list.iter_mut().find(|m| m.wa_id == wa_id)?;
        if target.preview.as_ref().is_some_and(|p| p.link.is_some()) {
            target.preview = None;
        }
        target.content = new_content;
        target.edited = true;
        target.edited_at_ms = Some(edited_at_ms);
        let mut updated = target.clone();
        self.refresh_author(&mut updated);
        write_jsonl_messages(&path, &list).then_some(updated)
    }

    /// Applies a reaction toggle (`emoji` empty removes sender's reaction).
    pub fn apply_reaction(
        &mut self,
        chat_jid: &str,
        target_wa_id: &str,
        sender_jid: &str,
        emoji: &str,
    ) -> Option<WaMessage> {
        let chat = self.index.chats.get(chat_jid)?;
        let path = self.chat_file(chat.channel_id);
        let mut list = log_for_update(&path)?;
        let target = list.iter_mut().find(|m| m.wa_id == target_wa_id)?;
        let sender = self.sender_key(sender_jid);
        target.reactions.retain(|r| self.sender_key(&r.sender_jid) != sender);
        if !emoji.is_empty() {
            target.reactions.push(WaReaction {
                emoji: emoji.to_owned(),
                sender_jid: sender,
            });
        }
        let mut updated = target.clone();
        self.refresh_author(&mut updated);
        write_jsonl_messages(&path, &list).then_some(updated)
    }

    pub fn sender_key(&self, jid: &str) -> String {
        // A linked device's echo may use the phone JID or LID for the same account.
        let own = self.canonical(&self.index.own_jid);
        let canonical = self.canonical(jid);
        if jid == "me" || (!own.is_empty() && canonical == own) {
            "me".to_owned()
        } else {
            canonical
        }
    }

    /// Applies decrypted WhatsApp poll vote option hashes to a stored poll message.
    pub fn apply_poll_vote_hashes(
        &mut self,
        chat_jid: &str,
        target_wa_id: &str,
        voter_jid: &str,
        hashes: &[Vec<u8>],
        ts_ms: u64,
    ) -> Option<WaMessage> {
        let chat = self.index.chats.get(chat_jid)?;
        let path = self.chat_file(chat.channel_id);
        let mut list = log_for_update(&path)?;
        let target = list.iter_mut().find(|m| m.wa_id == target_wa_id)?;
        let poll = target.poll.as_mut()?;
        let voter = self.sender_key(voter_jid);
        if !poll.apply_vote_hashes(voter, hashes, ts_ms) {
            return None;
        }
        let mut updated = target.clone();
        self.refresh_author(&mut updated);
        write_jsonl_messages(&path, &list).then_some(updated)
    }

    /// Applies selected 0-based poll option indices for a local vote send.
    pub fn apply_poll_vote_indices(
        &mut self,
        chat_jid: &str,
        target_wa_id: &str,
        voter_jid: &str,
        indices: Vec<usize>,
        ts_ms: u64,
    ) -> Option<WaMessage> {
        let chat = self.index.chats.get(chat_jid)?;
        let path = self.chat_file(chat.channel_id);
        let mut list = log_for_update(&path)?;
        let target = list.iter_mut().find(|m| m.wa_id == target_wa_id)?;
        let poll = target.poll.as_mut()?;
        let voter = self.sender_key(voter_jid);
        if !poll.apply_vote_indices(voter, indices, ts_ms) {
            return None;
        }
        let mut updated = target.clone();
        self.refresh_author(&mut updated);
        write_jsonl_messages(&path, &list).then_some(updated)
    }

    /// Removes a revoked message by WhatsApp stanza ID, returning its synthetic ID.
    pub fn apply_revoke(&mut self, chat_jid: &str, wa_id: &str) -> Option<u64> {
        let chat = self.index.chats.get(chat_jid)?;
        let path = self.chat_file(chat.channel_id);
        let mut list = log_for_update(&path)?;
        let pos = list.iter().position(|m| m.wa_id == wa_id)?;
        let removed = list.remove(pos);
        if !write_jsonl_messages(&path, &list) {
            return None;
        }
        self.index.msg_lookup.remove(&removed.synthetic_id);
        if let Some(chat) = self.index.chats.get_mut(chat_jid)
            && chat.last_message_id == removed.synthetic_id
        {
            chat.last_message_id = list.last().map_or(0, |m| m.synthetic_id);
            chat.last_message_ts_ms = list.last().map_or(0, |m| m.timestamp_ms);
        }
        Some(removed.synthetic_id)
    }

    /// Returns the pagination anchor and a page of older messages in newest-first order.
    pub fn load_page(
        &mut self,
        channel_id: u64,
        before_id: Option<u64>,
        limit: usize,
    ) -> (Option<WaMessage>, Vec<WaMessage>) {
        let mut msgs = self.read_chat_messages(channel_id);
        let mut anchor = None;
        if let Some(before) = before_id {
            anchor = msgs
                .iter()
                .find(|message| message.synthetic_id == before)
                .cloned();
            msgs.retain(|m| m.synthetic_id < before);
        }
        msgs.reverse();
        msgs.truncate(limit);
        for message in &msgs {
            self.index_group_sender(message);
        }
        for message in &mut msgs {
            self.refresh_author(message);
        }
        (anchor, msgs)
    }

    fn refresh_author(&self, message: &mut WaMessage) {
        if message.from_me {
            return;
        }
        message.sender_jid = self.canonical(&message.sender_jid);
        let jid = &message.sender_jid;
        message.sender_name = self
            .index
            .contacts
            .get(jid)
            .and_then(WaContact::preferred_name)
            .or_else(|| person_name(jid, message.sender_name.trim_start_matches('~')))
            .map(str::to_owned)
            .unwrap_or_else(|| jid_label(jid));
    }

    pub fn set_participants(&mut self, group_jid: &str, participants: Vec<WaParticipant>) {
        if let Some(chat) = self.index.chats.get_mut(group_jid) {
            chat.participants = participants;
        }
    }
}

fn kind_rank(kind: WaChatKind) -> u8 {
    match kind {
        WaChatKind::Dm => 0,
        WaChatKind::Group => 1,
        WaChatKind::CommunitySubgroup => 2,
        WaChatKind::Community => 3,
    }
}

fn read_jsonl_messages(path: &Path) -> Vec<WaMessage> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let mut by_id: HashMap<String, WaMessage> = HashMap::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if let Ok(msg) = serde_json::from_str::<WaMessage>(&line) {
            by_id.insert(msg.wa_id.clone(), msg);
        }
    }
    let mut out: Vec<WaMessage> = by_id.into_values().collect();
    out.sort_by_key(|m| (m.timestamp_ms, m.synthetic_id));
    out
}

fn resolve_replies(rows: &mut [WaMessage]) {
    let ids: HashMap<_, _> = rows
        .iter()
        .map(|m| (m.wa_id.clone(), m.synthetic_id))
        .collect();
    for m in rows {
        if let Some(id) = &m.reply_to_wa_id {
            m.reply_to_synthetic_id = ids.get(id).copied();
        }
    }
}

// Display can tolerate a damaged row. Rewriting a partial read would lose data.
fn log_for_update(path: &Path) -> Option<Vec<WaMessage>> {
    let rows = strict_log(path)
        .map_err(|err| {
            tracing::warn!("Skipping WhatsApp history rewrite after read failure: {err}");
        })
        .ok()?;
    let unique: HashMap<_, _> = rows.into_iter().map(|m| (m.wa_id.clone(), m)).collect();
    let mut rows: Vec<_> = unique.into_values().collect();
    rows.sort_by_key(|m| (m.timestamp_ms, m.synthetic_id));
    Some(rows)
}

fn strict_log(path: &Path) -> std::io::Result<Vec<WaMessage>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e),
    };
    BufReader::new(file)
        .lines()
        .map(|line| Ok(serde_json::from_str(&line?)?))
        .collect()
}

fn write_jsonl_messages(path: &Path, list: &[WaMessage]) -> bool {
    let tmp = path.with_extension("jsonl.tmp");
    let write = || -> std::io::Result<()> {
        let mut file = std::io::BufWriter::new(File::create(&tmp)?);
        for msg in list {
            serde_json::to_writer(&mut file, msg)?;
            writeln!(file)?;
        }
        file.flush()?;
        file.get_ref().sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    };
    if let Err(err) = write() {
        tracing::warn!("Failed to persist WhatsApp messages: {err}");
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::to_discord_message_json;

    #[test]
    fn phone_username_and_name_priority_survive_cached_messages() {
        let dir = std::env::temp_dir().join(format!("wa-names-{}", std::process::id()));
        let mut cache = WaCache::open(dir.clone());
        let jid = "15550001234@s.whatsapp.net";
        let chat = cache.ensure_chat(jid, WaChatKind::Dm, None);
        let contact = cache.upsert_contact(jid, Some("+1 (555) 000-1234"), Some("~Santosh"), 0);
        assert_eq!(contact.phone, "+15550001234");
        assert_eq!(contact.display_name(), "Santosh");
        assert_eq!(cache.index.chats[jid].name, "Santosh");
        let hidden = cache.upsert_contact("987654@lid", None, Some("~Robin"), 0);
        assert!(hidden.phone.is_empty());
        assert_eq!(hidden.display_name(), "Robin");
        cache.upsert_message(&WaMessage {
            wa_id: "m".into(),
            synthetic_id: 42,
            chat_jid: jid.into(),
            channel_id: chat.channel_id,
            sender_jid: jid.into(),
            sender_name: "Old name".into(),
            from_me: false,
            timestamp_ms: 1234,
            content: "Hi".into(),
            preview: None,
            media: None,
            poll: None,
            edited: false,
            edited_at_ms: None,
            reply_to_wa_id: None,
            reply_to_synthetic_id: None,
            reactions: vec![],
        });
        cache.upsert_contact(jid, Some("Saved contact"), Some("Other name"), 0);
        cache.save_index();
        let mut cache = WaCache::open(dir.clone());
        let msg = cache.load_page(chat.channel_id, None, 1).1.pop().unwrap();
        let json = to_discord_message_json(&msg, None, None, None);
        assert_eq!(json["author"]["username"], "+15550001234");
        assert_eq!(json["author"]["global_name"], "Saved contact");
        for kind in [WaChatKind::Group, WaChatKind::CommunitySubgroup] {
            let group = if kind == WaChatKind::Group {
                "123@g.us"
            } else {
                "456@g.us"
            };
            let channel = cache.ensure_chat(group, kind, None).channel_id;
            let sender = format!("{channel}@lid");
            let uid = ids::user_id(&sender);
            let mut row = msg.clone();
            row.channel_id = channel;
            row.chat_jid = group.into();
            row.sender_jid = sender.clone();
            row.sender_name = "~Taylor".into();
            cache.merge_history_messages(channel, vec![row]);
            let loaded = cache.load_page(channel, None, 1).1.pop().unwrap();
            assert_eq!(cache.sender_groups[&uid], group);
            assert_eq!(cache.index.id_to_jid[&uid], sender);
            assert_eq!(loaded.sender_name, "Taylor");
            assert!(!cache.index.chats.contains_key(&sender));
            assert_eq!(
                to_discord_message_json(&loaded, None, None, None)["author"]["avatar"],
                "wa"
            );
        }
        assert_eq!(cache.index.chats[jid].name, "Saved contact");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn private_chat_list_rejects_community_chats_and_non_people() {
        let dir = std::env::temp_dir().join(format!("wa-private-{}", std::process::id()));
        let mut cache = WaCache::open(dir.clone());
        assert!(
            cache
                .ensure_chat("123@s.whatsapp.net", WaChatKind::Dm, None)
                .is_private_chat()
        );
        assert!(
            !cache
                .ensure_chat("123@newsletter", WaChatKind::Dm, None)
                .is_private_chat()
        );
        let mut group = cache.ensure_chat("123@g.us", WaChatKind::Group, None);
        assert!(group.is_private_chat());
        group.parent_jid = Some("456@g.us".into());
        assert!(!group.is_private_chat());
        assert!(
            !cache
                .ensure_chat("456@g.us", WaChatKind::Community, None)
                .is_private_chat()
        );
        assert!(
            !cache
                .ensure_chat("123@g.us", WaChatKind::CommunitySubgroup, None)
                .is_private_chat()
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn device_ids_and_lids_converge_without_losing_replies() {
        let dir = std::env::temp_dir().join(format!("wa-alias-{}", std::process::id()));
        let mut cache = WaCache::open(dir.clone());
        let pn = "15550001234@s.whatsapp.net";
        let lid = "123456789@lid";
        let contact = cache.upsert_contact("123456789:8@lid", Some("Saved"), None, 9);
        assert_eq!(contact.jid, lid);
        let old = cache.ensure_chat(lid, WaChatKind::Dm, None);
        let new = cache.ensure_chat("15550001234:3@s.whatsapp.net", WaChatKind::Dm, None);
        assert_eq!(new.jid, pn);
        for (chat, id, ts, reply) in [
            (&old, "one", 1000, None),
            (&new, "two", 2000, Some("one")),
            (&new, "shared", 3000, None),
            (&old, "shared", 3000, None),
        ] {
            cache.upsert_message(&WaMessage {
                synthetic_id: ids::message_id(&chat.jid, id, ts),
                wa_id: id.into(),
                chat_jid: chat.jid.clone(),
                channel_id: chat.channel_id,
                sender_jid: chat.jid.clone(),
                sender_name: "Alice".into(),
                from_me: false,
                timestamp_ms: ts,
                content: id.into(),
                edited: false,
                edited_at_ms: None,
                reply_to_wa_id: reply.map(str::to_owned),
                reply_to_synthetic_id: None,
                reactions: vec![],
                preview: None,
            media: None,
            poll: None,
            });
        }
        assert!(!cache.link("55@g.us", pn));
        assert!(cache.link(pn, lid));
        assert!(!cache.link(lid, pn));
        assert!(cache.chat_file(old.channel_id).exists());
        cache.save_index();
        assert!(!cache.chat_file(old.channel_id).exists());
        let mut reloaded = WaCache::open(dir.clone());
        assert_eq!(
            reloaded
                .ensure_chat("123456789:5@lid", WaChatKind::Dm, None)
                .channel_id,
            new.channel_id
        );
        assert_eq!(reloaded.index.chats.len(), 1);
        assert_eq!(reloaded.index.contacts[pn].name, "Saved");
        let rows = reloaded.read_chat_messages(new.channel_id);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].reply_to_synthetic_id, Some(rows[0].synthetic_id));
        assert!(
            rows.iter()
                .all(|m| m.chat_jid == pn && m.sender_jid == pn && m.channel_id == new.channel_id)
        );
        assert_eq!(reloaded.index.msg_lookup.len(), 3);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn interrupted_index_recovers_and_logout_clears_recovery_files() {
        let dir = std::env::temp_dir().join(format!("wa-interrupted-{}", std::process::id()));
        let mut cache = WaCache::open(dir.clone());
        cache.index.own_name = "First".into();
        cache.save_index();
        let index = dir.join("index.json");
        let tmp = dir.join("index.json.tmp");
        fs::rename(&index, &tmp).unwrap();
        let mut recovered = WaCache::open(dir.clone());
        assert_eq!(recovered.index.own_name, "First");
        recovered.save_index();
        fs::write(&index, b"{partial").unwrap();
        let mut fresh = WaCache::open(dir.clone());
        fresh.save_index();
        assert_eq!(
            fs::read(dir.join("index.json.damaged")).unwrap(),
            b"{partial"
        );
        fs::write(&tmp, b"pending").unwrap();
        fresh.clear_all();
        assert!(!tmp.exists() && !index.exists() && !dir.join("index.json.damaged").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_source_does_not_get_deleted_on_merge() {
        let dir = std::env::temp_dir().join(format!("wa-damaged-{}", std::process::id()));
        let mut cache = WaCache::open(dir.clone());
        let chat = cache.ensure_chat("100@lid", WaChatKind::Dm, None);
        let path = cache.chat_file(chat.channel_id);
        fs::write(&path, b"{truncated").unwrap();
        assert!(!cache.link("100@lid", "200@s.whatsapp.net"));
        cache.save_index();
        assert_eq!(fs::read(path).unwrap(), b"{truncated");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cache_round_trip_dedupes_edits_and_revokes() {
        let dir = std::env::temp_dir().join(format!(
            "dc-whatsapp-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut cache = WaCache::open(dir.clone());
        let jid = "15551234567@s.whatsapp.net";
        let chat = cache.ensure_chat(jid, WaChatKind::Dm, Some("Alice"));
        let m1 = WaMessage {
            preview: None,
            media: None,
            poll: None,
            wa_id: "w1".into(),
            synthetic_id: ids::message_id(jid, "w1", 1_700_000_001_000),
            chat_jid: jid.into(),
            channel_id: chat.channel_id,
            sender_jid: jid.into(),
            sender_name: "Alice".into(),
            from_me: false,
            timestamp_ms: 1_700_000_001_000,
            content: "first".into(),
            edited: false,
            edited_at_ms: None,
            reply_to_wa_id: None,
            reply_to_synthetic_id: None,
            reactions: Vec::new(),
        };
        let m2 = WaMessage {
            preview: None,
            media: None,
            poll: None,
            wa_id: "w2".into(),
            synthetic_id: ids::message_id(jid, "w2", 1_700_000_002_000),
            chat_jid: jid.into(),
            channel_id: chat.channel_id,
            sender_jid: "me".into(),
            sender_name: "Me".into(),
            from_me: true,
            timestamp_ms: 1_700_000_002_000,
            content: "[Document: workbook.xlsx]".into(),
            edited: false,
            edited_at_ms: None,
            reply_to_wa_id: Some("w1".into()),
            reply_to_synthetic_id: Some(m1.synthetic_id),
            reactions: Vec::new(),
        };
        cache.merge_history_messages(chat.channel_id, vec![m2.clone(), m1.clone()]);
        assert!(m2.needs_history_media());
        let json = to_discord_message_json(&m2, None, None, None);
        assert_eq!(json["attachments"][0]["filename"], "workbook.xlsx");
        assert_eq!(json["attachments"][0]["url"], "");
        assert_eq!(json["content"], "");

        let mut document = waproto::whatsapp::Message::default();
        let doc = document.document_message.get_or_insert_default();
        doc.file_name = Some("workbook.xlsx".into());
        doc.file_length = Some(15_000);
        let mut replay = m2.clone();
        replay.media = crate::media::Media::extract(&document);
        assert!(replay.media.is_some());
        assert!(replay.needs_history_media());
        assert_eq!(
            cache
                .merge_history_messages(chat.channel_id, vec![replay.clone()])
                .len(),
            1
        );

        let doc = document.document_message.get_or_insert_default();
        doc.file_length = None;
        doc.direct_path = Some("/test".into());
        doc.media_key = Some(vec![1; 32].into());
        doc.file_sha256 = Some(vec![2; 32].into());
        doc.file_enc_sha256 = Some(vec![3; 32].into());
        replay.media = crate::media::Media::extract(&document);
        let restored = cache.merge_history_messages(chat.channel_id, vec![replay]);
        assert_eq!(restored.len(), 1);
        assert!(!restored[0].needs_history_media());
        let json = to_discord_message_json(&restored[0], None, None, None);
        assert_eq!(json["attachments"][0]["filename"], "workbook.xlsx");
        assert_eq!(
            json["attachments"][0]["url"],
            format!("wa://media/{}/{}", chat.channel_id, m2.synthetic_id)
        );
        assert_eq!(json["content"], "");

        let mut proto = waproto::whatsapp::Message::default();
        let mut image = waproto::whatsapp::message::ImageMessage::default();
        image.jpeg_thumbnail = Some(vec![255, 216, 255, 217]);
        proto.image_message = waproto::protobuf::MessageField::some(image);
        let mut replay = m1.clone();
        replay.preview = crate::model::Preview::extract(&proto);
        let recovered = cache.merge_history_messages(chat.channel_id, vec![replay.clone()]);
        assert_eq!(recovered.len(), 1);
        assert!(cache.merge_history_messages(chat.channel_id, vec![replay]).is_empty());
        let loaded = WaCache::lookup_media(&cache.chat_file(chat.channel_id), m1.synthetic_id).unwrap();
        let json = to_discord_message_json(&loaded, None, None, None);
        assert!(json["attachments"][0]["url"].as_str().unwrap().ends_with("/preview"));
        cache.save_index();

        let (anchor, page) = cache.load_page(chat.channel_id, None, 10);
        assert!(anchor.is_none());
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].wa_id, "w2");
        assert_eq!(page[1].wa_id, "w1");
        let (anchor, page) = cache.load_page(chat.channel_id, Some(m2.synthetic_id), 10);
        assert_eq!(anchor.unwrap().synthetic_id, m2.synthetic_id);
        assert_eq!(page[0].synthetic_id, m1.synthetic_id);

        let edited = cache
            .apply_edit(jid, "w2", "second edited".into(), 1_700_000_003_000)
            .unwrap();
        assert_eq!(edited.content, "second edited");
        assert!(edited.edited);

        let reacted = cache.apply_reaction(jid, "w1", "me", "👍").unwrap();
        assert_eq!(reacted.reactions.len(), 1);
        cache.index.own_jid = "15550009999@s.whatsapp.net".into();
        let changed = cache.apply_reaction(jid, "w1", "15550009999@s.whatsapp.net", "new").unwrap();
        assert_eq!(changed.reactions.len(), 1);
        assert_eq!(changed.reactions[0].emoji, "new");
        assert!(cache.apply_reaction(jid, "w1", "me", "").unwrap().reactions.is_empty());

        let own = "15550009999@s.whatsapp.net";
        let json = to_discord_message_json(&edited, Some(own), Some("Linked name"), Some("n1"));
        assert_eq!(json["author"]["id"], ids::user_id(own).to_string());
        assert_eq!(json["author"]["username"], "+15550009999");
        assert_eq!(json["author"]["global_name"], "Linked name");
        assert_eq!(json["author"]["avatar"], "wa");
        assert_eq!(json["nonce"], "n1");
        let peer = to_discord_message_json(&reacted, Some(own), Some("Linked name"), None);
        assert_ne!(peer["author"]["id"], json["author"]["id"]);
        assert_eq!(
            json["message_reference"]["message_id"],
            m1.synthetic_id.to_string()
        );

        let path = cache.chat_file(chat.channel_id);
        let original = fs::read(&path).unwrap();
        let damaged = [original.as_slice(), b"{partial"].concat();
        fs::write(&path, &damaged).unwrap();
        assert!(cache.apply_edit(jid, "w2", "bad".into(), 42).is_none());
        assert!(cache.apply_reaction(jid, "w1", "me", "").is_none());
        cache.merge_history_messages(chat.channel_id, vec![m1.clone()]);
        assert!(cache.apply_revoke(jid, "w2").is_none());
        assert_eq!(fs::read(&path).unwrap(), damaged);
        fs::write(&path, &original).unwrap();
        let blocker = path.with_extension("jsonl.tmp");
        fs::create_dir(&blocker).unwrap();
        assert!(cache.apply_revoke(jid, "w2").is_none());
        assert!(cache.index.msg_lookup.contains_key(&m2.synthetic_id));
        assert_eq!(fs::read(&path).unwrap(), original);
        fs::remove_dir(blocker).unwrap();
        assert_eq!(cache.apply_revoke(jid, "w2"), Some(m2.synthetic_id));
        assert_eq!(cache.index.chats[jid].last_message_id, m1.synthetic_id);
        cache.merge_history_messages(chat.channel_id, vec![m2.clone()]);
        assert_eq!(cache.apply_revoke(jid, "w1"), Some(m1.synthetic_id));
        assert_eq!(cache.read_chat_messages(chat.channel_id).len(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn read_positions_survive_restarts_and_history_replays() {
        let dir = std::env::temp_dir().join(format!("wa-reads-{}", std::process::id()));
        let mut cache = WaCache::open(dir.clone());
        let jid = "111@g.us";
        cache.ensure_chat(jid, WaChatKind::Group, None);
        for id in 1..=4 {
            cache.index.msg_lookup.insert(id, (jid.into(), format!("m{id}")));
        }
        cache.index.chats.get_mut(jid).unwrap().unread_count = 3;
        cache.restore_read_positions();
        assert_eq!(cache.index.chats[jid].read_through, 1);
        assert!(cache.apply_self_receipt(jid, &["m3"]));
        assert_eq!(cache.index.chats[jid].unread_count, 1);
        assert!(!cache.apply_self_receipt(jid, &["m2"]));
        assert!(cache.apply_self_receipt(jid, &["m4"]));
        cache.save_index();
        let mut reopened = WaCache::open(dir.clone());
        let chat = reopened.index.chats.get_mut(jid).unwrap();
        chat.history_unread(Some(3), 4);
        assert_eq!((chat.read_through, chat.unread_count), (4, 0));
        chat.history_unread(Some(1), 5);
        chat.last_message_id = 5;
        chat.history_unread(Some(0), 4);
        assert_eq!(chat.unread_count, 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn posting_requires_membership_and_respects_admin_only_groups() {
        let mut cache = WaCache::open(std::env::temp_dir().join("dc-whatsapp-test-posting"));
        let mut chat = cache.ensure_chat("42@g.us", WaChatKind::CommunitySubgroup, None);
        let own = "123@s.whatsapp.net";
        assert!(chat.posting_restriction(own).is_some());
        chat.joined = Some(true);
        chat.admins_only = Some(false);
        assert_eq!(chat.posting_restriction(own), None);
        chat.admins_only = Some(true);
        assert!(chat.posting_restriction(own).is_some());
        chat.participants.push(crate::model::WaParticipant {
            jid: own.into(), user_id: ids::user_id(own), name: "Me".into(),
            is_admin: true, is_super_admin: false,
        });
        assert_eq!(chat.posting_restriction(own), None);
        chat.joined = Some(false);
        assert!(chat.posting_restriction(own).unwrap().contains("member"));
        assert!(chat.join_target().is_none());
        chat.parent_jid = Some("1@g.us".into());
        assert_eq!(chat.join_target(), Some(("1@g.us", "42@g.us")));
        chat.joined = Some(true);
        assert!(chat.join_target().is_none());
        chat.kind = WaChatKind::Dm;
        assert_eq!(chat.posting_restriction(own), None);
    }

    #[test]
    fn community_and_subgroups_resist_downgrade_and_cache_avatars() {
        let dir = std::env::temp_dir().join(format!(
            "dc-whatsapp-hierarchy-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut cache = WaCache::open(dir.clone());
        let comm_jid = "120363000000000001@g.us";
        let sub_jid = "120363000000000002@g.us";
        let plain_jid = "120363000000000003@g.us";

        cache.ensure_chat(comm_jid, WaChatKind::Community, Some("My Community"));
        // Simulate a later HistorySync entry without is_parent_group trying to open as Group.
        let comm_after = cache.ensure_chat(comm_jid, WaChatKind::Group, None);
        assert_eq!(comm_after.kind, WaChatKind::Community);
        assert_eq!(comm_after.channel_id, ids::community_guild_id(comm_jid));

        // Simulate a subgroup initially seen as Group receiving its parent_jid, then reconciled.
        let sub_initial = cache.ensure_chat(sub_jid, WaChatKind::Group, Some("Announcements"));
        cache.index.chats.get_mut(sub_jid).unwrap().parent_jid = Some(comm_jid.to_owned());
        cache.upsert_message(&WaMessage {
            preview: None,
            media: None,
            poll: None,
            wa_id: "s1".into(),
            synthetic_id: ids::message_id(sub_jid, "s1", 1_700_000_004_000),
            chat_jid: sub_jid.into(),
            channel_id: sub_initial.channel_id,
            sender_jid: comm_jid.into(),
            sender_name: "Admin".into(),
            from_me: false,
            timestamp_ms: 1_700_000_004_000,
            content: "Welcome".into(),
            edited: false,
            edited_at_ms: None,
            reply_to_wa_id: None,
            reply_to_synthetic_id: None,
            reactions: Vec::new(),
        });
        for contact in cache.index.contacts.values_mut() {
            contact.phone = phone_username(&contact.jid);
            if person_name(&contact.jid, &contact.name).is_none() {
                contact.name.clear();
            }
        }
        let keys: Vec<_> = cache
            .index
            .chats
            .keys()
            .chain(cache.index.contacts.keys())
            .cloned()
            .collect();
        for key in keys {
            let target = cache.canonical(&key);
            if key != target {
                cache.merge_peer(&key, &target);
            }
        }
        cache.reconcile_hierarchy();
        let sub_reconciled = cache.index.chats.get(sub_jid).unwrap();
        assert_eq!(sub_reconciled.kind, WaChatKind::CommunitySubgroup);
        assert_eq!(
            sub_reconciled.channel_id,
            ids::community_channel_id(sub_jid)
        );
        assert_eq!(cache.read_chat_messages(sub_reconciled.channel_id).len(), 1);

        // Plain unlinked group remains Group with parent_jid == None.
        let plain = cache.ensure_chat(plain_jid, WaChatKind::Group, Some("Friends Chat"));
        assert_eq!(plain.kind, WaChatKind::Group);
        assert!(plain.parent_jid.is_none());

        // Avatar disk cache round-trip.
        cache.write_avatar(comm_after.channel_id, b"\x89PNGfake");
        assert_eq!(
            cache.read_avatar(comm_after.channel_id).as_deref(),
            Some(&b"\x89PNGfake"[..])
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn linking_lid_to_pn_canonicalizes_presence_and_migrates_group_participants() {
        let dir = std::env::temp_dir().join(format!(
            "cinder-wa-presence-lid-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut cache = WaCache::open(dir.clone());
        let group_jid = "120363000000000099@g.us";
        let lid = "123456789@lid";
        let pn = "919876543210@s.whatsapp.net";
        cache.ensure_chat(group_jid, WaChatKind::Group, Some("Presence Group"));
        cache.set_participants(
            group_jid,
            vec![WaParticipant {
                jid: lid.into(),
                user_id: ids::user_id(lid),
                name: "Peer".into(),
                is_admin: false,
                is_super_admin: false,
            }],
        );
        assert!(cache.link(lid, pn));
        assert_eq!(cache.canonical(lid), pn);
        assert_eq!(cache.canonical("123456789:2@lid"), pn);
        assert_eq!(ids::user_id(&cache.canonical(lid)), ids::user_id(pn));
        let participants = &cache.index.chats[group_jid].participants;
        assert_eq!(participants.len(), 1);
        assert_eq!(participants[0].jid, pn);
        assert_eq!(participants[0].user_id, ids::user_id(pn));

        let _ = fs::remove_dir_all(dir);
    }
}
