//! Tokio background worker driving `whatsapp_rust::Bot` and bridging commands/events.

use crate::cache::WaCache;
use crate::ids;
use crate::model::{
    WaAuthState, WaChat, WaChatKind, WaMessage, WaParticipant, extract_message_content, jid_label,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};
use tracing::{debug, info, warn};
use wacore::proto_helpers::MessageBuilderExt;
use wacore::types::events::Event;
use wacore::types::message::{MessageInfo, MessageSource};
use wacore_binary::{Jid, JidExt};
use waproto::whatsapp as wa;
use whatsapp_rust::bot::{Bot, BotHandle};
use whatsapp_rust::pair_code::PairCodeOptions;
use whatsapp_rust::prelude::*;
use whatsapp_rust::store::SqliteStore;
use whatsapp_rust::{
    GroupHierarchy, ParticipantType, PictureType, ProfilePictureLookup, ProfilePictureRequest,
    ProfilePictureTarget, ProfilePictureType, SubgroupKind,
};

#[derive(Clone, Debug)]
pub enum LoadKind {
    Initial,
    Before(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinResult {
    Joined,
    PendingApproval,
    Failed,
}

#[derive(Debug)]
pub enum WaCommand {
    Connect,
    RequestPairCode {
        phone: String,
    },
    Disconnect,
    Logout,
    SyncSnapshot,
    LoadMessages {
        channel_id: u64,
        kind: LoadKind,
        limit: usize,
    },
    Activity {
        channel_id: u64,
        read: Option<u64>,
    },
    MarkUnread {
        channel_id: u64,
        before_id: u64,
    },
    RefreshContacts,
    RecoverDocument {
        channel_id: u64,
        message_id: u64,
        result: tokio::sync::oneshot::Sender<Result<(), &'static str>>,
    },
    Media {
        preview: bool,
        allow_fallback: bool,
        pdf_limit: Option<u64>,
        channel_id: u64,
        message_id: u64,
        result: tokio::sync::oneshot::Sender<Result<Vec<u8>, String>>,
    },
    SendMessage {
        files: Vec<(PathBuf, String)>,
        channel_id: u64,
        nonce: String,
        content: String,
        reply_to_msg_id: Option<u64>,
    },
    EditMessage {
        channel_id: u64,
        message_id: u64,
        new_content: String,
    },
    DeleteMessage {
        channel_id: u64,
        message_id: u64,
    },
    React {
        channel_id: u64,
        message_id: u64,
        emoji: String,
        add: bool,
    },
    VotePoll {
        channel_id: u64,
        message_id: u64,
        answer_ids: Vec<u64>,
    },
    CreatePoll {
        channel_id: u64,
        question: String,
        options: Vec<String>,
        multiselect: bool,
    },
    JoinSubgroup { channel_id: u64 },
    FetchGroupMembers {
        channel_id: u64,
    },
    FetchAvatar {
        jid: String,
        is_community: bool,
        image_key: String,
    },
    FetchAvatarById {
        synthetic_id: u64,
        is_community: bool,
        image_key: String,
    },
    WatchPresence(Vec<String>),
}

#[derive(Clone, Debug)]
pub struct WaSnapshot {
    pub chats: Vec<WaChat>,
    pub own_jid: String,
    pub own_name: String,
    pub own_about: String,
    pub aliases: HashMap<u64, u64>,
}

#[derive(Clone, Debug)]
pub enum WaEvent {
    Presence {
        channel_id: Option<u64>,
        user_id: u64,
        online: bool,
    },
    Typing {
        channel_id: u64,
        sender: u64,
        name: String,
        activity: Option<&'static str>,
    },
    Auth(WaAuthState),
    Snapshot(WaSnapshot),
    MessagesPage {
        channel_id: u64,
        kind: LoadKind,
        messages: Vec<WaMessage>,
        started_ms: u64,
    },
    NewMessage {
        message: WaMessage,
        chat: WaChat,
    },
    MessageEdited(WaMessage),
    ReactionFailed,
    ReactionsUpdated { channel_id: u64, message_id: u64, reactions: Vec<crate::model::WaReaction> },
    PollVoteResult {
        channel_id: u64,
        message_id: u64,
        ok: bool,
        error: Option<String>,
        message: Option<WaMessage>,
    },
    PollCreateFailed(String),
    MessageDeleted {
        channel_id: u64,
        message_id: u64,
    },
    SendResult {
        channel_id: u64,
        nonce: String,
        result: Result<WaMessage, String>,
    },
    ChatRead {
        channel_id: u64,
        message_id: u64,
        unread_count: u32,
        manual: bool,
    },
    JoinResult { channel_id: u64, result: JoinResult },
    GroupsSynced,
    GroupMembers {
        admins_only: bool,
        channel_id: u64,
        is_community_channel: bool,
        guild_id: Option<u64>,
        participants: Vec<WaParticipant>,
    },
    AvatarUrl {
        synthetic_id: u64,
        image_key: String,
        url: String,
    },
    AvatarBytes {
        image_key: String,
        bytes: Vec<u8>,
    },
    AvatarMissing {
        synthetic_id: u64,
        image_key: String,
    },
}

struct WorkerState {
    cache: Arc<Mutex<WaCache>>,
    client: Option<Arc<Client>>,
    bot_handle: Option<BotHandle>,
}

/// Spawns the background WhatsApp worker and returns `(cmd_tx, event_rx)`.
pub fn spawn(
    data_dir: PathBuf,
) -> (
    mpsc::UnboundedSender<WaCommand>,
    mpsc::UnboundedReceiver<WaEvent>,
) {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (evt_tx, evt_rx) = mpsc::unbounded_channel();

    tokio::spawn(async move {
        let cache = Arc::new(Mutex::new(WaCache::open(data_dir)));
        let mut state = WorkerState {
            cache,
            client: None,
            bot_handle: None,
        };

        let mut history_requests = std::collections::HashSet::new();
        let mut watches: Option<tokio::sync::watch::Sender<Vec<String>>> = None;

        // Emit cached snapshot immediately so known chats render even before reconnect completes.
        emit_snapshot(&state.cache, &evt_tx).await;

        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                WaCommand::Connect => {
                    if state.client.is_some() {
                        emit_snapshot(&state.cache, &evt_tx).await;
                        continue;
                    }
                    let _ = evt_tx.send(WaEvent::Auth(WaAuthState::Connecting));
                    match start_bot(Arc::clone(&state.cache), evt_tx.clone()).await {
                        Ok((client, handle)) => {
                            state.client = Some(client);
                            state.bot_handle = Some(handle);
                        }
                        Err(err) => {
                            warn!("WhatsApp connect error: {err}");
                            let _ = evt_tx.send(WaEvent::Auth(WaAuthState::PairError(err)));
                        }
                    }
                }
                WaCommand::RequestPairCode { phone } => {
                    if state.client.is_none() {
                        let _ = evt_tx.send(WaEvent::Auth(WaAuthState::Connecting));
                        match start_bot(Arc::clone(&state.cache), evt_tx.clone()).await {
                            Ok((client, handle)) => {
                                state.client = Some(client);
                                state.bot_handle = Some(handle);
                            }
                            Err(err) => {
                                let _ = evt_tx.send(WaEvent::Auth(WaAuthState::PairError(err)));
                                continue;
                            }
                        }
                    }
                    if let Some(client) = state.client.clone() {
                        let tx = evt_tx.clone();
                        let digits: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
                        tokio::spawn(async move {
                            let opts = PairCodeOptions {
                                phone_number: digits,
                                ..Default::default()
                            };
                            match client.pair_with_code(opts).await {
                                Ok(code) => {
                                    let _ = tx.send(WaEvent::Auth(WaAuthState::PairCode(code)));
                                }
                                Err(err) => {
                                    let _ = tx.send(WaEvent::Auth(WaAuthState::PairError(
                                        err.to_string(),
                                    )));
                                }
                            }
                        });
                    }
                }
                WaCommand::Disconnect => {
                    watches = None;
                    if let Some(handle) = state.bot_handle.take() {
                        let _ = handle.shutdown().await;
                    }
                    state.client = None;
                    let _ = evt_tx.send(WaEvent::Auth(WaAuthState::Disconnected));
                }
                WaCommand::Logout => {
                    watches = None;
                    if let Some(client) = state.client.take() {
                        let _ = client.logout().await;
                    }
                    if let Some(handle) = state.bot_handle.take() {
                        let _ = handle.shutdown().await;
                    }
                    state.cache.lock().await.clear_all();
                    let _ = evt_tx.send(WaEvent::Auth(WaAuthState::LoggedOut(
                        "Logged out of WhatsApp".to_owned(),
                    )));
                    emit_snapshot(&state.cache, &evt_tx).await;
                }
                WaCommand::SyncSnapshot => {
                    if let Some(client) = state.client.clone() {
                        let cache = Arc::clone(&state.cache);
                        let tx = evt_tx.clone();
                        tokio::spawn(async move {
                            sync_groups_and_communities(&client, &cache, &tx).await;
                        });
                    } else {
                        emit_snapshot(&state.cache, &evt_tx).await;
                    }
                }
                WaCommand::LoadMessages {
                    channel_id,
                    kind,
                    limit,
                } => {
                    let started_ms = now_ms();
                    let before_id = match kind {
                        LoadKind::Initial => None,
                        LoadKind::Before(id) => Some(id),
                    };
                    let (cursor, messages) = state
                        .cache
                        .lock()
                        .await
                        .load_page(channel_id, before_id, limit);
                    // History precedes the anchor. A pagination cursor is newer than
                    // the entire page, so the first file on that page can recover too.
                    let (anchor, eligible) = if let Some(cursor) = cursor.as_ref() {
                        (Some(cursor), messages.as_slice())
                    } else if let Some((first, rest)) = messages.split_first() {
                        (Some(first), rest)
                    } else {
                        (None, messages.as_slice())
                    };
                    // Limit recovery to pages actually opened, once per anchor per session.
                    if let (Some(client), Some(anchor)) = (state.client.clone(), anchor)
                        && eligible.iter().any(WaMessage::needs_history_media)
                        && let Ok(jid) = anchor.chat_jid.parse::<Jid>()
                        && history_requests.insert((channel_id, anchor.synthetic_id))
                    {
                        let (id, mine, ts) = (anchor.wa_id.clone(), anchor.from_me, anchor.timestamp_ms);
                        let count = messages.len().min(100) as i32;
                        tokio::spawn(async move {
                            if client
                                .fetch_message_history(&jid, &id, mine, ts as i64, count)
                                .await
                                .is_err()
                            {
                                debug!("WhatsApp media history unavailable");
                            }
                        });
                    }
                    let _ = evt_tx.send(WaEvent::MessagesPage {
                        channel_id,
                        kind,
                        messages,
                        started_ms,
                    });
                }
                WaCommand::RefreshContacts => {
                    if let Some(client) = state.client.clone() {
                        let cache = state.cache.clone();
                        let tx = evt_tx.clone();
                        tokio::spawn(async move {
                            use wacore::appstate::patch_decode::WAPatchName;
                            if let Err(e) = client
                                .resync_app_state_collection(WAPatchName::CriticalUnblockLow)
                                .await
                            {
                                warn!("WhatsApp contact refresh failed: {e}");
                            }
                            cache.lock().await.save_index();
                            emit_snapshot(&cache, &tx).await;
                        });
                    }
                }
                WaCommand::Activity { channel_id, read } => {
                    let mut guard = state.cache.lock().await;
                    let Some(raw) = guard.index.id_to_jid.get(&channel_id).cloned() else {
                        continue;
                    };
                    let Ok(jid) = raw.parse::<Jid>() else {
                        continue;
                    };
                    if let Some(id) = read {
                        let (prev_through, target_id, unread_count, is_full_read) = {
                            let Some(chat) = guard.index.chats.get_mut(&raw) else {
                                continue;
                            };
                            let prev = chat.read_through;
                            let last = chat.last_message_id;
                            let full = last > 0 && id >= last;
                            let target = if full {
                                chat.mark_read();
                                last
                            } else if id > chat.read_through {
                                let clamped = id.min(last);
                                chat.read_through = clamped;
                                clamped
                            } else {
                                chat.read_through
                            };
                            (prev, target, chat.unread_count, full)
                        };
                        let remaining = if is_full_read {
                            0
                        } else {
                            let count = guard
                                .index
                                .msg_lookup
                                .iter()
                                .filter(|(mid, (peer, _))| peer == &raw && **mid > target_id)
                                .count() as u32;
                            if let Some(chat) = guard.index.chats.get_mut(&raw) {
                                chat.unread_count = count;
                            }
                            count
                        };
                        if target_id != prev_through || remaining != unread_count {
                            guard.save_index();
                        }
                        let _ = evt_tx.send(WaEvent::ChatRead {
                            channel_id,
                            message_id: target_id,
                            unread_count: remaining,
                            manual: false,
                        });
                        let Some(client) = state.client.clone() else {
                            continue;
                        };
                        let is_group = raw.ends_with("@g.us");
                        let mut by_sender: HashMap<Option<String>, Vec<String>> = HashMap::new();
                        for msg in guard.read_chat_messages(channel_id) {
                            if !msg.from_me
                                && msg.synthetic_id > prev_through
                                && msg.synthetic_id <= target_id
                            {
                                let key = is_group.then_some(msg.sender_jid);
                                by_sender.entry(key).or_default().push(msg.wa_id);
                            }
                        }
                        if !by_sender.is_empty() || is_full_read {
                            tokio::spawn(async move {
                                for (sender_str, ids) in by_sender {
                                    let sender = sender_str.and_then(|s| s.parse::<Jid>().ok());
                                    let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
                                    if let Err(err) = client
                                        .mark_as_read(&jid, sender.as_ref(), &id_refs)
                                        .await
                                    {
                                        debug!(peer = %raw, error = ?err, "WhatsApp mark_as_read failed");
                                    }
                                }
                                if is_full_read
                                    && let Err(err) = client
                                        .chat_actions()
                                        .mark_chat_as_read(&jid, true, None)
                                        .await
                                {
                                    debug!(peer = %raw, error = ?err, "WhatsApp mark_chat_as_read(true) failed");
                                }
                            });
                        }
                    } else if let Some(client) = state.client.clone() {
                        tokio::spawn(async move {
                            let _ = client.chatstate().send_composing(&jid).await;
                        });
                    }
                }
                WaCommand::MarkUnread {
                    channel_id,
                    before_id,
                } => {
                    let mut guard = state.cache.lock().await;
                    let Some(raw) = guard.index.id_to_jid.get(&channel_id).cloned() else {
                        continue;
                    };
                    let Ok(jid) = raw.parse::<Jid>() else {
                        continue;
                    };
                    let Some(last) = guard.index.chats.get(&raw).map(|c| c.last_message_id) else {
                        continue;
                    };
                    let through = before_id.min(last.saturating_sub(1));
                    let unread = guard
                        .index
                        .msg_lookup
                        .iter()
                        .filter(|(mid, (peer, _))| peer == &raw && **mid > through)
                        .count()
                        .max(usize::from(last > 0)) as u32;
                    if let Some(chat) = guard.index.chats.get_mut(&raw) {
                        chat.read_through = through;
                        chat.unread_count = unread;
                    }
                    guard.save_index();
                    let _ = evt_tx.send(WaEvent::ChatRead {
                        channel_id,
                        message_id: through,
                        unread_count: unread,
                        manual: true,
                    });
                    if let Some(client) = state.client.clone() {
                        tokio::spawn(async move {
                            if let Err(err) = client
                                .chat_actions()
                                .mark_chat_as_read(&jid, false, None)
                                .await
                            {
                                debug!(peer = %raw, error = ?err, "WhatsApp mark_chat_as_read(false) failed");
                            }
                        });
                    }
                }
                WaCommand::RecoverDocument {
                    channel_id,
                    message_id,
                    result,
                } => {
                    let Some(client) = state.client.clone() else {
                        let _ = result.send(Err("Connect to WhatsApp and try again."));
                        continue;
                    };
                    let cache = state.cache.clone();
                    let tx = evt_tx.clone();
                    tokio::spawn(async move {
                        let request =
                            request_document(&client, &cache, &tx, channel_id, message_id);
                        let sent =
                            tokio::time::timeout(std::time::Duration::from_secs(15), request)
                                .await
                                .unwrap_or(Err("Could not reach WhatsApp. Try again."));
                        let _ = result.send(sent);
                    });
                }
                WaCommand::Media { channel_id, message_id, preview, allow_fallback, pdf_limit, result } => {
                    let guard = state.cache.lock().await;
                    let root = guard.media_dir();
                    let log = guard.chat_file(channel_id);
                    drop(guard);
                    let client = state.client.clone();
                    tokio::spawn(async move {
                        let row = tokio::task::spawn_blocking(move || {
                            WaCache::lookup_media(&log, message_id)
                        }).await.ok().flatten();
                        let Some(row) = row else {
                            let _ = result.send(Err("WhatsApp attachment not found".into()));
                            return;
                        };
                        let thumbnail = row.preview.map(|p| p.jpeg).filter(|b| !b.is_empty());
                        let bytes = if preview {
                            thumbnail.ok_or_else(|| "WhatsApp thumbnail unavailable".to_owned())
                        } else if let Some(media) = row.media {
                            let response = media.download(client.as_deref(), &root, pdf_limit).await;
                            if allow_fallback && response.is_err() && let Some(bytes) = thumbnail {
                                Ok(bytes)
                            } else {
                                response
                            }
                        } else {
                            Err("WhatsApp media unavailable".into())
                        };
                        let _ = result.send(bytes);
                    });
                }
                WaCommand::SendMessage {
                    files,
                    channel_id,
                    nonce,
                    content,
                    reply_to_msg_id,
                } => {
                    let Some(client) = state.client.clone() else {
                        let _ = evt_tx.send(WaEvent::SendResult {
                            channel_id,
                            nonce,
                            result: Err("WhatsApp is not connected".to_owned()),
                        });
                        continue;
                    };
                    let cache = Arc::clone(&state.cache);
                    let tx = evt_tx.clone();
                    tokio::spawn(async move {
                        let mut files = files.iter().peekable();
                        let mut first = true;
                        let result = loop {
                            let file = files.next();
                            let result = send_message(
                                &client,
                                &cache,
                                channel_id,
                                if first { &content } else { "" },
                                if first { reply_to_msg_id } else { None },
                                file,
                            )
                            .await;
                            let Ok(ref msg) = result else { break result };
                            let mut guard = cache.lock().await;
                            guard.upsert_message(msg);
                            if let Some(chat) = guard.index.chats.get_mut(&msg.chat_jid)
                                && chat.last_message_id == msg.synthetic_id
                            {
                                chat.mark_read();
                            }
                            guard.save_index();
                            if files.peek().is_none() {
                                break result;
                            }
                            if let Some(chat) = guard.index.chats.get(&msg.chat_jid) {
                                let _ = tx.send(WaEvent::NewMessage {
                                    chat: chat.clone(),
                                    message: msg.clone(),
                                });
                            }
                            first = false;
                        };
                        let _ = tx.send(WaEvent::SendResult {
                            channel_id,
                            nonce,
                            result,
                        });
                    });
                }
                WaCommand::EditMessage {
                    channel_id,
                    message_id,
                    new_content,
                } => {
                    let Some(client) = state.client.clone() else {
                        continue;
                    };
                    let cache = Arc::clone(&state.cache);
                    let tx = evt_tx.clone();
                    tokio::spawn(async move {
                        let lookup = {
                            let guard = cache.lock().await;
                            guard.index.msg_lookup.get(&message_id).cloned()
                        };
                        let Some((chat_jid_str, wa_id)) = lookup else {
                            return;
                        };
                        let Ok(to_jid) = chat_jid_str.parse::<Jid>() else {
                            return;
                        };
                        let mut edit_proto = wa::Message::default();
                        edit_proto.conversation = Some(new_content.clone());
                        if client
                            .edit_message_raw(to_jid, wa_id.clone(), edit_proto, Default::default())
                            .await
                            .is_ok()
                        {
                            let mut guard = cache.lock().await;
                            if let Some(updated) =
                                guard.apply_edit(&chat_jid_str, &wa_id, new_content, now_ms())
                            {
                                let _ = tx.send(WaEvent::MessageEdited(updated));
                            }
                        }
                        let _ = channel_id;
                    });
                }
                WaCommand::DeleteMessage {
                    channel_id,
                    message_id,
                } => {
                    let Some(client) = state.client.clone() else {
                        continue;
                    };
                    let cache = Arc::clone(&state.cache);
                    let tx = evt_tx.clone();
                    tokio::spawn(async move {
                        let lookup = {
                            let guard = cache.lock().await;
                            guard.index.msg_lookup.get(&message_id).cloned()
                        };
                        let Some((chat_jid_str, wa_id)) = lookup else {
                            return;
                        };
                        let Ok(to_jid) = chat_jid_str.parse::<Jid>() else {
                            return;
                        };
                        if client
                            .revoke_message_raw(
                                to_jid,
                                wa_id.clone(),
                                whatsapp_rust::send::RevokeType::Sender,
                            )
                            .await
                            .is_ok()
                        {
                            let mut guard = cache.lock().await;
                            if let Some(removed_id) = guard.apply_revoke(&chat_jid_str, &wa_id) {
                                guard.save_index();
                                let _ = tx.send(WaEvent::MessageDeleted {
                                    channel_id,
                                    message_id: removed_id,
                                });
                            }
                        }
                    });
                }
                WaCommand::React { channel_id, message_id, emoji, add } => {
                let Some(client) = state.client.clone() else {
                    let _ = evt_tx.send(WaEvent::ReactionFailed);
                    continue;
                };
                let cache = Arc::clone(&state.cache);
                let tx = evt_tx.clone();
                tokio::spawn(async move {
                    let text = if add { emoji.as_str() } else { "" };
                    let event = match send_reaction(&client, &cache, channel_id, message_id, text).await {
                        Some(updated) => WaEvent::ReactionsUpdated {
                            channel_id, message_id, reactions: updated.reactions,
                        },
                        None => WaEvent::ReactionFailed,
                    };
                    let _ = tx.send(event);
                });
            }
            WaCommand::VotePoll {
                channel_id,
                message_id,
                answer_ids,
            } => {
                let Some(client) = state.client.clone() else {
                    let _ = evt_tx.send(WaEvent::PollVoteResult {
                        channel_id,
                        message_id,
                        ok: false,
                        error: Some("WhatsApp is not connected.".to_owned()),
                        message: None,
                    });
                    continue;
                };
                let cache = Arc::clone(&state.cache);
                let tx = evt_tx.clone();
                tokio::spawn(async move {
                    let event = match vote_wa_poll(&client, &cache, channel_id, message_id, &answer_ids).await {
                        Ok(updated) => WaEvent::PollVoteResult {
                            channel_id,
                            message_id,
                            ok: true,
                            error: None,
                            message: updated,
                        },
                        Err(err) => WaEvent::PollVoteResult {
                            channel_id,
                            message_id,
                            ok: false,
                            error: Some(err),
                            message: None,
                        },
                    };
                    let _ = tx.send(event);
                });
            }
            WaCommand::CreatePoll {
                channel_id,
                question,
                options,
                multiselect,
            } => {
                let Some(client) = state.client.clone() else {
                    let _ = evt_tx.send(WaEvent::PollCreateFailed(
                        "WhatsApp is not connected.".to_owned(),
                    ));
                    continue;
                };
                let cache = Arc::clone(&state.cache);
                let tx = evt_tx.clone();
                tokio::spawn(async move {
                    match create_wa_poll(&client, &cache, channel_id, &question, &options, multiselect).await {
                        Ok(msg) => {
                            let mut guard = cache.lock().await;
                            let chat_jid = msg.chat_jid.clone();
                            guard.upsert_message(&msg);
                            let chat = guard.index.chats.get(&chat_jid).cloned();
                            guard.save_index();
                            drop(guard);
                            if let Some(chat) = chat {
                                let _ = tx.send(WaEvent::NewMessage { message: msg, chat });
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(WaEvent::PollCreateFailed(err));
                        }
                    }
                });
            }
            WaCommand::JoinSubgroup { channel_id } => {
                    let client = state.client.clone();
                    let cache = Arc::clone(&state.cache);
                    let tx = evt_tx.clone();
                    tokio::spawn(async move {
                        let result = match client.as_ref() {
                            Some(client) => join_subgroup(client, &cache, channel_id).await,
                            None => JoinResult::Failed,
                        };
                        let _ = tx.send(WaEvent::JoinResult { channel_id, result });
                        if result == JoinResult::Joined && let Some(client) = client {
                            emit_snapshot(&cache, &tx).await;
                            fetch_group_members(&client, &cache, &tx, channel_id).await;
                        }
                    });
                }
                WaCommand::FetchGroupMembers { channel_id } => {
                    let Some(client) = state.client.clone() else {
                        continue;
                    };
                    let cache = Arc::clone(&state.cache);
                    let tx = evt_tx.clone();
                    tokio::spawn(async move {
                        fetch_group_members(&client, &cache, &tx, channel_id).await;
                    });
                }
                WaCommand::FetchAvatar {
                    jid,
                    is_community,
                    image_key,
                } => {
                    let Some(client) = state.client.clone() else {
                        continue;
                    };
                    let cache = Arc::clone(&state.cache);
                    let tx = evt_tx.clone();
                    tokio::spawn(async move {
                        let synthetic_id = if is_community {
                            ids::community_guild_id(&jid)
                        } else if jid.ends_with("@g.us") {
                            ids::group_dm_channel_id(&jid)
                        } else {
                            ids::user_id(&jid)
                        };
                        fetch_and_emit_avatar(
                            &client,
                            &cache,
                            &tx,
                            synthetic_id,
                            &jid,
                            is_community,
                            image_key,
                        )
                        .await;
                    });
                }
                WaCommand::FetchAvatarById {
                    synthetic_id,
                    is_community,
                    image_key,
                } => {
                    let cache = Arc::clone(&state.cache);
                    if let Some(bytes) = cache.lock().await.read_avatar(synthetic_id) {
                        let _ = evt_tx.send(WaEvent::AvatarBytes { image_key, bytes });
                        continue;
                    }
                    let (jid, known_community, no_avatar) = {
                        let guard = cache.lock().await;
                        let jid = guard.index.id_to_jid.get(&synthetic_id).cloned();
                        let comm = jid.as_deref().is_some_and(|j| {
                            guard
                                .index
                                .chats
                                .get(j)
                                .is_some_and(|c| c.kind == WaChatKind::Community)
                        });
                        (
                            jid,
                            is_community || comm,
                            guard.is_no_avatar(synthetic_id)
                                && !guard.sender_groups.contains_key(&synthetic_id),
                        )
                    };
                    if no_avatar {
                        let _ = evt_tx.send(WaEvent::AvatarMissing {
                            synthetic_id,
                            image_key,
                        });
                        continue;
                    }
                    let Some(jid) = jid else {
                        let _ = evt_tx.send(WaEvent::AvatarMissing {
                            synthetic_id,
                            image_key,
                        });
                        continue;
                    };
                    let Some(client) = state.client.clone() else {
                        continue;
                    };
                    let tx = evt_tx.clone();
                    tokio::spawn(async move {
                        fetch_and_emit_avatar(
                            &client,
                            &cache,
                            &tx,
                            synthetic_id,
                            &jid,
                            known_community,
                            image_key,
                        )
                        .await;
                    });
                }
                WaCommand::WatchPresence(peers) => {
                    let Some(client) = state.client.clone() else {
                        continue;
                    };
                    if let Some(sender) = &watches {
                        sender.send_replace(peers);
                    } else if !peers.is_empty() {
                        let (sender, receiver) = tokio::sync::watch::channel(peers);
                        watches = Some(sender);
                        tokio::spawn(watch_presence(
                            client,
                            Arc::clone(&state.cache),
                            evt_tx.clone(),
                            receiver,
                        ));
                    }
                }
            }
        }
        if let Some(handle) = state.bot_handle.take() {
            let _ = handle.shutdown().await;
        }
    });

    (cmd_tx, evt_rx)
}

async fn resolve_canonical_jid(
    client: &Client,
    cache: &Arc<Mutex<WaCache>>,
    tx: &mpsc::UnboundedSender<WaEvent>,
    raw_jid: &Jid,
) -> (String, Option<u64>) {
    let mapping = client.get_lid_pn_entry(raw_jid).await.ok().flatten();
    let raw = raw_jid.to_string();
    let (canonical, dm_channel_id, changed) = {
        let mut guard = cache.lock().await;
        let mut changed = false;
        if let Some(pair) = mapping {
            changed |= guard.link(
                &format!("{}@lid", pair.lid),
                &format!("{}@s.whatsapp.net", pair.phone_number),
            );
        }
        let canonical = guard.canonical(&raw);
        let dm_channel_id = guard
            .index
            .chats
            .get(&canonical)
            .filter(|chat| chat.kind == WaChatKind::Dm)
            .map(|chat| chat.channel_id);
        if changed {
            guard.save_index();
        }
        (canonical, dm_channel_id, changed)
    };
    if changed {
        emit_snapshot(cache, tx).await;
    }
    (canonical, dm_channel_id)
}

// Subscribe only to the chats currently shown, covering both PN and LID namespaces
// because WhatsApp delivers presence updates under either addressing key.
async fn watch_presence(
    client: Arc<Client>,
    cache: Arc<Mutex<WaCache>>,
    tx: mpsc::UnboundedSender<WaEvent>,
    mut peers: tokio::sync::watch::Receiver<Vec<String>>,
) {
    const SUBSCRIBE_CHUNK: usize = 8;
    let mut active = std::collections::HashSet::<String>::new();
    loop {
        let wanted = peers.borrow_and_update().clone();
        let cached_lids = {
            let guard = cache.lock().await;
            let mut by_pn: std::collections::HashMap<String, Vec<String>> =
                std::collections::HashMap::new();
            for (lid, pn) in &guard.index.jid_aliases {
                by_pn.entry(pn.clone()).or_default().push(lid.clone());
            }
            by_pn
        };
        let mut newly_linked = Vec::new();
        let mut desired_list = Vec::new();
        let mut desired_set = std::collections::HashSet::new();
        let mut push_jid = |jid: Jid| {
            let bare = jid.to_non_ad();
            let key = bare.to_string();
            if desired_set.insert(key.clone()) {
                desired_list.push((key, bare));
            }
        };
        for peer in &wanted {
            if peers.has_changed().unwrap_or(true) {
                break;
            }
            let Ok(parsed) = peer.parse::<Jid>() else {
                continue;
            };
            push_jid(parsed.clone());
            if let Some(lids) = cached_lids.get(peer) {
                for lid in lids {
                    if let Ok(lid_jid) = lid.parse::<Jid>() {
                        push_jid(lid_jid);
                    }
                }
            }
            if let Ok(Some(pair)) = client.get_lid_pn_entry(&parsed).await {
                let lid_str = format!("{}@lid", pair.lid);
                let pn_str = format!("{}@s.whatsapp.net", pair.phone_number);
                if let Ok(lid_jid) = lid_str.parse::<Jid>() {
                    push_jid(lid_jid);
                }
                if let Ok(pn_jid) = pn_str.parse::<Jid>() {
                    push_jid(pn_jid);
                }
                newly_linked.push((lid_str, pn_str));
            }
        }
        if !newly_linked.is_empty() {
            let changed = {
                let mut guard = cache.lock().await;
                let mut changed = false;
                for (lid, pn) in newly_linked {
                    changed |= guard.link(&lid, &pn);
                }
                if changed {
                    guard.save_index();
                }
                changed
            };
            if changed {
                emit_snapshot(&cache, &tx).await;
            }
        }
        if peers.has_changed().unwrap_or(true) {
            continue;
        }
        let remove: Vec<_> = active
            .iter()
            .filter(|jid| !desired_set.contains(*jid))
            .cloned()
            .collect();
        for peer in remove {
            if let Ok(jid) = peer.parse::<Jid>()
                && let Err(err) = client.presence().unsubscribe(&jid).await
            {
                tracing::debug!(peer = %peer, error = ?err, "WhatsApp presence unsubscribe failed");
            }
            active.remove(&peer);
        }
        let pending: Vec<_> = desired_list
            .into_iter()
            .filter(|(key, _)| !active.contains(key))
            .collect();
        let mut chunks = pending.chunks(SUBSCRIBE_CHUNK).peekable();
        while let Some(chunk) = chunks.next() {
            if peers.has_changed().unwrap_or(true) {
                break;
            }
            let mut tasks = Vec::with_capacity(chunk.len());
            for (key, jid) in chunk {
                let client = Arc::clone(&client);
                let key = key.clone();
                let jid = jid.clone();
                tasks.push(tokio::spawn(async move {
                    let res = client.presence().subscribe(jid).await;
                    (key, res)
                }));
            }
            for task in tasks {
                if let Ok((key, res)) = task.await {
                    match res {
                        Ok(()) => {
                            active.insert(key);
                        }
                        Err(err) => {
                            tracing::debug!(peer = %key, error = ?err, "WhatsApp presence subscribe failed");
                        }
                    }
                }
            }
            if chunks.peek().is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            }
        }
        if peers.has_changed().unwrap_or(true) {
            continue;
        }
        if peers.changed().await.is_err() {
            break;
        }
    }
}

async fn start_bot(
    cache: Arc<Mutex<WaCache>>,
    evt_tx: mpsc::UnboundedSender<WaEvent>,
) -> Result<(Arc<Client>, BotHandle), String> {
    let db_path = cache.lock().await.db_path();
    let db_str = db_path.to_string_lossy().into_owned();
    let store = SqliteStore::open(&db_str)
        .await
        .map_err(|e| format!("failed to open WhatsApp SQLite store: {e}"))?;

    let ev_cache = Arc::clone(&cache);
    let ev_tx = evt_tx.clone();

    let bot = Bot::builder()
        .with_backend(store)
        .on_event(move |event, client| {
            let cache = Arc::clone(&ev_cache);
            let tx = ev_tx.clone();
            async move {
                handle_wa_event(event, client, cache, tx).await;
            }
        })
        .build()
        .await
        .map_err(|e| format!("failed to initialize WhatsApp client: {e}"))?;

    let client = bot.client();
    let handle = bot.spawn();
    Ok((client, handle))
}

async fn handle_wa_event(
    event: Arc<Event>,
    client: Arc<Client>,
    cache: Arc<Mutex<WaCache>>,
    tx: mpsc::UnboundedSender<WaEvent>,
) {
    match &*event {
        Event::PairingQrCode(qr) => {
            let _ = tx.send(WaEvent::Auth(WaAuthState::QrCode(qr.code.clone())));
        }
        Event::PairingCode(pc) => {
            let _ = tx.send(WaEvent::Auth(WaAuthState::PairCode(pc.code.clone())));
        }
        Event::PairingCodeError(err) => {
            let _ = tx.send(WaEvent::Auth(WaAuthState::PairError(format!("{err:?}"))));
        }
        Event::Connected(_) => {
            let own_jid = client
                .pn()
                .or_else(|| client.lid())
                .map(|j| j.to_non_ad().to_string())
                .unwrap_or_default();
            let own_name = client.push_name();
            {
                let mut guard = cache.lock().await;
                if let Some(lid) = client.lid() {
                    guard.link(&own_jid, &lid.to_string());
                }
                guard.upsert_contact(&own_jid, None, Some(&own_name), 0);
                guard.index.own_jid = own_jid.clone();
                guard.index.own_name = own_name.clone();
                guard.save_index();
            }
            if let Ok(jid) = own_jid.parse::<Jid>() {
                let client = client.clone();
                let cache = cache.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    if let Ok(info) = client
                        .contacts()
                        .get_user_info(std::slice::from_ref(&jid))
                        .await
                        && let Some(profile) = info.values().next()
                    {
                        let mut guard = cache.lock().await;
                        if guard.index.own_jid != jid.to_string() {
                            return;
                        }
                        guard.index.own_about = profile.status.clone().unwrap_or_default();
                        guard.save_index();
                        drop(guard);
                        emit_snapshot(&cache, &tx).await;
                    }
                });
            }
            let _ = tx.send(WaEvent::Auth(WaAuthState::Connected { own_jid, own_name }));
            sync_groups_and_communities(&client, &cache, &tx).await;
        }
        Event::Disconnected(_) => {
            let _ = tx.send(WaEvent::Auth(WaAuthState::Disconnected));
        }
        Event::LoggedOut(info) => {
            cache.lock().await.clear_all();
            let _ = tx.send(WaEvent::Auth(WaAuthState::LoggedOut(format!(
                "{:?}",
                info.reason
            ))));
            emit_snapshot(&cache, &tx).await;
        }
        Event::HistorySync(lazy) => {
            if let Some(sync) = lazy.get() {
                ingest_history_sync(sync, &cache, &tx).await;
                emit_snapshot(&cache, &tx).await;
            }
        }
        Event::Messages(batch) => {
            ingest_message_batch(&client, batch.messages.as_ref(), &cache, &tx).await;
        }
        Event::Presence(update) => {
            let (jid, channel_id) = resolve_canonical_jid(&client, &cache, &tx, &update.from).await;
            let online = matches!(
                update.status,
                wacore::types::presence::PresenceStatus::Available
            );
            tracing::debug!(
                from = %update.from,
                canonical = %jid,
                online,
                last_seen = ?update.last_seen,
                "WhatsApp presence update"
            );
            let _ = tx.send(WaEvent::Presence {
                channel_id,
                user_id: ids::user_id(&jid),
                online,
            });
        }
        Event::ChatPresence(update) if !update.source.is_from_me => {
            use wacore::types::presence::ChatActivity;
            let (sender, dm_channel_id) =
                resolve_canonical_jid(&client, &cache, &tx, &update.source.sender).await;
            let activity = match update.state {
                ChatActivity::Typing => Some("typing…"),
                ChatActivity::RecordingAudio => Some("recording audio…"),
                _ => None,
            };
            if activity.is_some() {
                let _ = tx.send(WaEvent::Presence {
                    channel_id: dm_channel_id,
                    user_id: ids::user_id(&sender),
                    online: true,
                });
            }
            let guard = cache.lock().await;
            let chat = guard.canonical(&update.source.chat.to_string());
            if let Some(chat) = guard.index.chats.get(&chat)
                && chat.is_private_chat()
            {
                let _ = tx.send(WaEvent::Typing {
                    channel_id: chat.channel_id,
                    sender: ids::user_id(&sender),
                    name: guard.contact_name_for(&sender),
                    activity,
                });
            }
        }
        Event::SelfPushNameUpdated(change) => {
            let mut guard = cache.lock().await;
            guard.index.own_name = change.new_name.clone();
            guard.save_index();
            drop(guard);
            emit_snapshot(&cache, &tx).await;
        }
        Event::Receipt(receipt) if matches!(receipt.r#type, wacore::types::presence::ReceiptType::ReadSelf) => {
            let mut guard = cache.lock().await;
            let jid = guard.canonical(&receipt.source.chat.to_string());
            let messages: Vec<_> = receipt.message_ids.iter().map(|id| id.as_str()).collect();
            if guard.apply_self_receipt(&jid, &messages) {
                guard.save_index();
                let chat = &guard.index.chats[&jid];
                let _ = tx.send(WaEvent::ChatRead {
                    channel_id: chat.channel_id,
                    message_id: chat.read_through,
                    unread_count: chat.unread_count,
                    manual: false,
                });
            }
        }
        Event::MarkChatAsReadUpdate(update) => {
            let (raw, read) = (update.jid.to_string(), update.action.read);
            let mut guard = cache.lock().await;
            let jid = guard.canonical(&raw);
            let mut emitted = None;
            if let Some(chat) = guard.index.chats.get_mut(&jid)
                && let Some(read) = read
            {
                if read {
                    chat.mark_read();
                } else if chat.unread_count == 0 {
                    chat.unread_count = 1;
                    chat.read_through = chat.last_message_id.saturating_sub(1);
                }
                if chat.last_message_id > 0 {
                    emitted = Some((
                        chat.channel_id,
                        chat.read_through,
                        chat.unread_count,
                        !read,
                    ));
                }
            }
            guard.save_index();
            drop(guard);
            if let Some((channel_id, message_id, unread_count, manual)) = emitted {
                let _ = tx.send(WaEvent::ChatRead {
                    channel_id,
                    message_id,
                    unread_count,
                    manual,
                });
            }
            emit_snapshot(&cache, &tx).await;
        }
        Event::ContactUpdate(cu) => {
            let mapping = client.get_lid_pn_entry(&cu.jid).await.ok().flatten();
            let mut guard = cache.lock().await;
            if let Some(pair) = mapping {
                guard.link(
                    &format!("{}@lid", pair.lid),
                    &format!("{}@s.whatsapp.net", pair.phone_number),
                );
            }
            let raw = cu.jid.to_string();
            for alt in [cu.action.lid_jid.as_deref(), cu.action.pn_jid.as_deref()]
                .into_iter()
                .flatten()
            {
                guard.link(&raw, alt);
            }
            let jid = guard.canonical(&raw);
            let full = cu.action.full_name.as_deref();
            let first = cu.action.first_name.as_deref();
            let name = full.filter(|n| !n.trim().is_empty()).or(first);
            guard.upsert_contact(&jid, name, None, 0);
            // Coalesce imported contacts, including the last partial batch.
            if !guard.contacts_pending {
                guard.contacts_pending = true;
                let cache = cache.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    let mut guard = cache.lock().await;
                    guard.contacts_pending = false;
                    guard.save_index();
                    drop(guard);
                    emit_snapshot(&cache, &tx).await;
                });
            }
        }
        Event::PinUpdate(pin) => {
            let jid = cache.lock().await.canonical(&pin.jid.to_string());
            let mut guard = cache.lock().await;
            if let Some(chat) = guard.index.chats.get_mut(&jid) {
                chat.pinned = pin.action.pinned.unwrap_or(false);
            }
            guard.save_index();
            drop(guard);
            emit_snapshot(&cache, &tx).await;
        }
        Event::ArchiveUpdate(arch) => {
            let jid = cache.lock().await.canonical(&arch.jid.to_string());
            let mut guard = cache.lock().await;
            if let Some(chat) = guard.index.chats.get_mut(&jid) {
                chat.archived = arch.action.archived.unwrap_or(false);
            }
            guard.save_index();
            drop(guard);
            emit_snapshot(&cache, &tx).await;
        }
        Event::GroupUpdate(_) => {
            sync_groups_and_communities(&client, &cache, &tx).await;
        }
        _ => {}
    }
}

async fn ingest_history_sync(sync: &wa::HistorySync, cache: &Arc<Mutex<WaCache>>, tx: &mpsc::UnboundedSender<WaEvent>) {
    let mut guard = cache.lock().await;

    for mapping in &sync.phone_number_to_lid_mappings {
        if let (Some(a), Some(b)) = (&mapping.lid_jid, &mapping.pn_jid) {
            guard.link(a, b);
        }
    }
    for conv in &sync.conversations {
        for alt in [conv.lid_jid.as_deref(), conv.pn_jid.as_deref()]
            .into_iter()
            .flatten()
        {
            guard.link(&conv.id, alt);
        }
    }
    for pn in &sync.pushnames {
        if let Some(id) = pn.id.as_deref() {
            guard.upsert_contact(id, None, pn.pushname.as_deref(), 0);
        }
    }

    for conv in &sync.conversations {
        let jid = guard.canonical(&conv.id);
        if jid == "status@broadcast" || jid.ends_with("@newsletter") || jid.ends_with("@broadcast")
        {
            continue;
        }
        let is_group = jid.ends_with("@g.us");
        let kind = if conv.is_parent_group == Some(true) {
            WaChatKind::Community
        } else if conv.parent_group_id.is_some() {
            WaChatKind::CommunitySubgroup
        } else if is_group {
            WaChatKind::Group
        } else {
            WaChatKind::Dm
        };

        let name = conv
            .name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                conv.display_name
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
            });

        if kind == WaChatKind::Dm {
            let existing = guard
                .index
                .contacts
                .get(&jid)
                .is_some_and(|c| !c.name.is_empty());
            let saved = if existing { None } else { conv.name.as_deref() };
            let fallback = conv.display_name.as_deref().filter(|_| {
                !guard
                    .index
                    .contacts
                    .get(&jid)
                    .is_some_and(|c| !c.push_name.is_empty())
            });
            guard.upsert_contact(&jid, saved, fallback, 0);
        }

        let chat = guard.ensure_chat(&jid, kind, if kind == WaChatKind::Dm { None } else { name });
        let channel_id = chat.channel_id;
        if let Some(stored) = guard.index.chats.get_mut(&jid) {
            if let Some(parent) = conv.parent_group_id.as_deref() {
                stored.parent_jid = Some(parent.to_owned());
            }
            if conv.is_default_subgroup == Some(true) {
                stored.is_announcement = true;
            }
            if let Some(pinned) = conv.pinned {
                stored.pinned = pinned > 0;
            }
            if let Some(archived) = conv.archived {
                stored.archived = archived;
            }
            if let Some(ts_sec) = conv.conversation_timestamp.or(conv.last_msg_timestamp) {
                let ts_ms = ts_sec.saturating_mul(1000);
                if ts_ms > stored.last_message_ts_ms {
                    stored.last_message_ts_ms = ts_ms;
                }
            }
        }

        let mut parsed_msgs = Vec::new();
        for item in &conv.messages {
            let Some(web_msg) = item.message.as_option() else {
                continue;
            };
            let Some(wa_id) = web_msg.key.id.as_deref() else {
                continue;
            };
            let Some(proto) = web_msg.message.as_option() else {
                continue;
            };
            let Some(content) = extract_message_content(proto) else {
                continue;
            };
            let from_me = web_msg.key.from_me.unwrap_or(false);
            let sender_jid = if from_me {
                if guard.index.own_jid.is_empty() {
                    "me".to_owned()
                } else {
                    guard.index.own_jid.clone()
                }
            } else {
                web_msg
                    .participant
                    .clone()
                    .filter(|id| !id.is_empty())
                    .or_else(|| web_msg.key.participant.clone().filter(|id| !id.is_empty()))
                    .unwrap_or_else(|| jid.clone())
            };
            let sender_jid = guard.canonical(&sender_jid);
            if !from_me {
                guard.upsert_contact(&sender_jid, None, web_msg.push_name.as_deref(), 0);
            }
            let sender_name = guard.contact_name_for(&sender_jid);
            let ts_ms = web_msg.message_timestamp.unwrap_or(0).saturating_mul(1000);
            let synthetic_id = ids::message_id(&jid, wa_id, ts_ms);

            let reply_to_wa_id = proto.context_info().and_then(|c| c.stanza_id.clone());
            let mut poll = crate::model::WaPoll::extract(proto);
            if let Some(ref mut poll) = poll {
                for update in &web_msg.poll_updates {
                    let Some(vote) = update.vote.as_option() else {
                        continue;
                    };
                    let update_key = update.poll_update_message_key.as_option();
                    let voter_from_me = update_key.and_then(|k| k.from_me).unwrap_or(false);
                    let voter_jid = if voter_from_me {
                        "me".to_owned()
                    } else {
                        update_key
                            .and_then(|k| k.participant.as_deref())
                            .filter(|s| !s.is_empty())
                            .or_else(|| update_key.and_then(|k| k.remote_jid.as_deref()))
                            .map(|s| guard.canonical(s))
                            .unwrap_or_else(|| jid.clone())
                    };
                    let voter_key = guard.sender_key(&voter_jid);
                    let vote_ts_ms = update
                        .sender_timestamp_ms
                        .or(update.server_timestamp_ms)
                        .filter(|t| *t > 0)
                        .map(|t| {
                            let raw = t as u64;
                            if raw > 10_000_000_000 { raw } else { raw.saturating_mul(1000) }
                        })
                        .unwrap_or(0);
                    poll.apply_vote_hashes(voter_key, &vote.selected_options, vote_ts_ms);
                }
            }

            parsed_msgs.push(WaMessage {
                preview: crate::model::Preview::extract(proto),
                media: crate::media::Media::extract(proto),
                poll,
                wa_id: wa_id.to_owned(),
                synthetic_id,
                chat_jid: jid.clone(),
                channel_id,
                sender_jid,
                sender_name,
                from_me,
                timestamp_ms: ts_ms,
                content,
                edited: false,
                edited_at_ms: None,
                reply_to_wa_id,
                reply_to_synthetic_id: None,
                reactions: Vec::new(),
            });
        }

        // Resolve reply synthetic IDs within the batch where possible.
        let id_map: HashMap<String, u64> = parsed_msgs
            .iter()
            .map(|m| (m.wa_id.clone(), m.synthetic_id))
            .collect();
        for msg in &mut parsed_msgs {
            if let Some(ref wa_ref) = msg.reply_to_wa_id {
                msg.reply_to_synthetic_id = id_map.get(wa_ref).copied();
            }
        }
        let newest = parsed_msgs.iter().map(|m| m.synthetic_id).max().unwrap_or_default();
        if let Some(stored) = guard.index.chats.get_mut(&jid) {
            stored.history_unread(conv.unread_count, newest);
        }
        for restored in guard.merge_history_messages(channel_id, parsed_msgs) {
            let _ = tx.send(WaEvent::MessageEdited(restored));
        }
    }

    guard.reconcile_hierarchy();
    guard.restore_read_positions();
    guard.save_index();
    info!(
        "Ingested WhatsApp HistorySync: {} contacts, {} chats",
        guard.index.contacts.len(),
        guard.index.chats.len()
    );
}

async fn ingest_message_batch(
    client: &Client,
    messages: &[wacore::types::events::InboundMessage],
    cache: &Arc<Mutex<WaCache>>,
    tx: &mpsc::UnboundedSender<WaEvent>,
) {
    for inbound in messages {
        let source = &inbound.info.source;
        let raw = source.chat.to_string();
        let alt = if source.is_from_me {
            &source.recipient_alt
        } else {
            &source.sender_alt
        };
        let mapping = client.get_lid_pn_entry(&source.chat).await.ok().flatten();
        let mut guard = cache.lock().await;
        let mut changed = false;
        if let Some(pair) = mapping {
            changed |= guard.link(
                &format!("{}@lid", pair.lid),
                &format!("{}@s.whatsapp.net", pair.phone_number),
            );
        }
        if let Some(other) = alt {
            changed |= guard.link(&raw, &other.to_string());
        }
        if let Some(alt) = &source.sender_alt {
            changed |= guard.link(&source.sender.to_string(), &alt.to_string());
        }
        let chat_jid = guard.canonical(&raw);
        let sender_jid = guard.canonical(&source.sender.to_string());
        if changed {
            guard.save_index();
        }
        drop(guard);
        if changed {
            emit_snapshot(cache, tx).await;
        }
        if chat_jid == "status@broadcast" || chat_jid.ends_with("@newsletter") {
            continue;
        }

        let from_me = inbound.info.source.is_from_me;
        let ts_ms = u64::try_from(inbound.info.timestamp.as_millis()).unwrap_or_else(|_| now_ms());
        let push = inbound.info.push_name.as_str();

        let base = inbound.message.get_base_message();
        // Handle protocol edit / revoke / reaction messages first.
        if let Some(proto_msg) = base.protocol_message.as_option() {
            use wa::message::protocol_message::Type;
            let target_id = proto_msg.key.as_option().and_then(|k| k.id.as_deref());
            match proto_msg.r#type.and_then(|t| Type::try_from(t).ok()) {
                Some(Type::Revoke) => {
                    if let Some(wa_id) = target_id {
                        let mut guard = cache.lock().await;
                        if let Some(channel_id) =
                            guard.index.chats.get(&chat_jid).map(|c| c.channel_id)
                            && let Some(removed_id) = guard.apply_revoke(&chat_jid, wa_id)
                        {
                            guard.save_index();
                            let _ = tx.send(WaEvent::MessageDeleted {
                                channel_id,
                                message_id: removed_id,
                            });
                        }
                    }
                    continue;
                }
                Some(Type::MessageEdit) => {
                    if let Some(wa_id) = target_id
                        && let Some(edited_body) = proto_msg
                            .edited_message
                            .as_option()
                            .and_then(extract_message_content)
                    {
                        let mut guard = cache.lock().await;
                        if let Some(updated) =
                            guard.apply_edit(&chat_jid, wa_id, edited_body, ts_ms)
                        {
                            let _ = tx.send(WaEvent::MessageEdited(updated));
                        }
                    }
                    continue;
                }
                _ => {}
            }
        }

        if let Some(reaction) = base.reaction_message.as_option() {
            if let Some(target_id) = reaction.key.as_option().and_then(|k| k.id.as_deref()) {
                let emoji = reaction.text.as_deref().unwrap_or("");
                let mut guard = cache.lock().await;
                if let Some(updated) =
                    guard.apply_reaction(&chat_jid, target_id, if from_me { "me" } else { &sender_jid }, emoji)
                {
                    let _ = tx.send(WaEvent::ReactionsUpdated {
                        channel_id: updated.channel_id,
                        message_id: updated.synthetic_id,
                        reactions: updated.reactions,
                    });
                }
            }
            continue;
        }

        if let Some(poll_update) = base.poll_update_message.as_option() {
            if let Some(target_key) = poll_update.poll_creation_message_key.as_option()
                && let Some(target_id) = target_key.id.as_deref()
                && let Some(enc) = poll_update.vote.as_option()
                && let (Some(enc_payload), Some(enc_iv)) =
                    (enc.enc_payload.as_deref(), enc.enc_iv.as_deref())
            {
                let vote_ts_ms = poll_update
                    .sender_timestamp_ms
                    .filter(|t| *t > 0)
                    .map(|t| {
                        let raw = t as u64;
                        if raw > 10_000_000_000 { raw } else { raw.saturating_mul(1000) }
                    })
                    .unwrap_or(ts_ms);
                let target_info = {
                    let guard = cache.lock().await;
                    let chat_opt = guard.index.chats.get(&chat_jid);
                    chat_opt.and_then(|chat| {
                        guard
                            .read_chat_messages(chat.channel_id)
                            .into_iter()
                            .find(|m| m.wa_id == target_id)
                            .and_then(|m| {
                                let secret = m.poll.as_ref()?.message_secret.clone()?;
                                Some((m.from_me, m.sender_jid, secret))
                            })
                    })
                };
                if let Some((parent_from_me, parent_sender, secret)) = target_info {
                    let creator_str = target_key
                        .participant
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or_else(|| {
                            if parent_from_me {
                                client.pn().or_else(|| client.lid()).map(|j| j.to_non_ad().to_string())
                            } else if !parent_sender.is_empty() && parent_sender != "me" {
                                Some(parent_sender)
                            } else {
                                Some(chat_jid.clone())
                            }
                        });
                    if let Some(creator_str) = creator_str
                        && let Ok(creator_jid) = creator_str.parse::<Jid>()
                    {
                        let voter_jid = source.sender.to_non_ad();
                        let cipher = whatsapp_rust::PollVoteCiphertext {
                            enc_payload,
                            enc_iv,
                        };
                        if let Ok(hashes) = client
                            .polls()
                            .decrypt_vote_raw(cipher, &secret, target_id, &creator_jid, &voter_jid)
                            .await
                        {
                            let voter_key = if from_me { "me" } else { &sender_jid };
                            let mut guard = cache.lock().await;
                            if let Some(updated) = guard.apply_poll_vote_hashes(
                                &chat_jid,
                                target_id,
                                voter_key,
                                &hashes,
                                vote_ts_ms,
                            ) {
                                let _ = tx.send(WaEvent::MessageEdited(updated));
                            }
                        } else {
                            debug!("Failed to decrypt WhatsApp poll vote for {target_id}");
                        }
                    }
                }
            }
            continue;
        }

        let Some(content) = extract_message_content(&inbound.message) else {
            continue;
        };

        let mut guard = cache.lock().await;
        if !from_me {
            guard.upsert_contact(&sender_jid, None, Some(push), ts_ms);
        }
        let kind = if chat_jid.ends_with("@g.us") {
            guard
                .index
                .chats
                .get(&chat_jid)
                .map(|c| c.kind)
                .unwrap_or(WaChatKind::Group)
        } else {
            WaChatKind::Dm
        };
        let chat_before = guard.ensure_chat(&chat_jid, kind, None);
        let channel_id = chat_before.channel_id;
        let sender_name = guard.contact_name_for(&sender_jid);
        let wa_id = inbound.info.id.clone();
        let synthetic_id = ids::message_id(&chat_jid, &wa_id, ts_ms);
        let reply_to_wa_id = inbound
            .message
            .context_info()
            .and_then(|c| c.stanza_id.clone());
        let reply_to_synthetic_id = reply_to_wa_id.as_deref().and_then(|ref_id| {
            guard
                .read_chat_messages(channel_id)
                .into_iter()
                .find(|m| m.wa_id == ref_id)
                .map(|m| m.synthetic_id)
        });

        let wa_msg = WaMessage {
            preview: crate::model::Preview::extract(&inbound.message),
            media: crate::media::Media::extract(&inbound.message),
            poll: crate::model::WaPoll::extract(&inbound.message),
            wa_id: wa_id.to_string(),
            synthetic_id,
            chat_jid: chat_jid.clone(),
            channel_id,
            sender_jid,
            sender_name,
            from_me,
            timestamp_ms: ts_ms,
            content,
            edited: false,
            edited_at_ms: None,
            reply_to_wa_id,
            reply_to_synthetic_id,
            reactions: Vec::new(),
        };
        let seen = guard
            .index
            .msg_lookup
            .get(&synthetic_id)
            .is_some_and(|(chat, id)| chat == &chat_jid && id == &wa_msg.wa_id);
        let requested = inbound.info.unavailable_request_id.is_some()
            && guard
                .requested_files
                .contains_key(&(chat_jid.clone(), wa_msg.wa_id.clone()));
        if seen || requested {
            // Phone resends arrive as ordinary messages. Enrich the cached row
            // without incrementing unread counts or replacing edits and reactions.
            if let Some(restored) = guard.restore_media(wa_msg) {
                let _ = tx.send(WaEvent::MessageEdited(restored));
            }
            continue;
        }
        guard.upsert_message(&wa_msg);
        if let Some(c) = guard.index.chats.get_mut(&chat_jid) {
            if from_me && synthetic_id == c.last_message_id {
                c.mark_read();
            } else if !from_me && synthetic_id > c.read_through {
                c.unread_count = c.unread_count.saturating_add(1);
            }
        }
        let chat = guard
            .index
            .chats
            .get(&chat_jid)
            .cloned()
            .unwrap_or(chat_before);
        guard.save_index();
        drop(guard);

        let _ = tx.send(WaEvent::NewMessage {
            message: wa_msg,
            chat,
        });
    }
}

async fn sync_groups_and_communities(
    client: &Arc<Client>,
    cache: &Arc<Mutex<WaCache>>,
    tx: &mpsc::UnboundedSender<WaEvent>,
) {
    // Connection, manual refresh and group events can all request the same sync.
    let session = cache.lock().await.group_sync.clone();
    let Ok(_sync) = session.try_lock() else {
        return;
    };
    let groups_res = client.groups().list_participating().await;
    let comms_res = client.community().list_participating().await;
    if groups_res.is_err() && comms_res.is_err() {
        debug!("WhatsApp list_participating skipped/failed");
        emit_snapshot(cache, tx).await;
        return;
    }

    let participating = groups_res.as_ref().ok().map(|groups| {
        groups.iter().map(|group| group.id.to_string()).collect::<std::collections::HashSet<_>>()
    });
    let mut community_jids = Vec::new();
    let mut seen_comm_jids = std::collections::HashSet::new();
    {
        let mut guard = cache.lock().await;
        if !Arc::ptr_eq(&session, &guard.group_sync) {
            return;
        }
        if let Ok(overviews) = groups_res {
            for ov in &overviews {
                let jid_str = ov.id.to_string();
                let subj = ov.subject.as_deref();
                match &ov.hierarchy {
                    GroupHierarchy::Standalone => {
                        guard.ensure_chat(&jid_str, WaChatKind::Group, subj);
                    }
                    GroupHierarchy::Community => {
                        guard.ensure_chat(&jid_str, WaChatKind::Community, subj);
                        if seen_comm_jids.insert(jid_str) {
                            community_jids.push(ov.id.clone());
                        }
                    }
                    GroupHierarchy::Subgroup { parent, kind } => {
                        let chat = guard.ensure_chat(&jid_str, WaChatKind::CommunitySubgroup, subj);
                        if let Some(stored) = guard.index.chats.get_mut(&chat.jid) {
                            stored.parent_jid = Some(parent.to_string());
                            stored.is_announcement = matches!(kind, SubgroupKind::Announcement);
                        }
                    }
                    _ => {
                        guard.ensure_chat(&jid_str, WaChatKind::Group, subj);
                    }
                }
            }
        }
        if let Ok(comm_overviews) = comms_res {
            for ov in &comm_overviews {
                let jid_str = ov.id.to_string();
                let subj = ov.subject.as_deref();
                guard.ensure_chat(&jid_str, WaChatKind::Community, subj);
                if seen_comm_jids.insert(jid_str) {
                    community_jids.push(ov.id.clone());
                }
            }
        }
        guard.reconcile_hierarchy();
        guard.save_index();
    }

    for comm_jid in &community_jids {
        if let Ok(subgroups) = client.community().get_subgroups(comm_jid).await {
            let mut guard = cache.lock().await;
            if !Arc::ptr_eq(&session, &guard.group_sync) {
                return;
            }
            let parent_str = comm_jid.to_string();
            for sg in subgroups {
                let sg_jid = sg.id.to_string();
                let chat = guard.ensure_chat(
                    &sg_jid,
                    WaChatKind::CommunitySubgroup,
                    Some(sg.subject.as_str()),
                );
                if let Some(stored) = guard.index.chats.get_mut(&chat.jid) {
                    stored.kind = WaChatKind::CommunitySubgroup;
                    stored.channel_id = ids::community_channel_id(&sg_jid);
                    stored.parent_jid = Some(parent_str.clone());
                    stored.is_announcement = sg.is_default_sub_group;
                }
            }
        }
    }
    {
        let mut guard = cache.lock().await;
        if !Arc::ptr_eq(&session, &guard.group_sync) {
            return;
        }
        guard.reconcile_hierarchy();
        if let Some(joined) = participating {
            for chat in guard.index.chats.values_mut() {
                if matches!(chat.kind, WaChatKind::Group | WaChatKind::CommunitySubgroup) {
                    let member = joined.contains(&chat.jid);
                    if chat.joined != Some(member) {
                        chat.admins_only = None;
                    }
                    chat.joined = Some(member);
                }
            }
        }
        guard.save_index();
    }
    emit_snapshot(cache, tx).await;
    let _ = tx.send(WaEvent::GroupsSynced);

    // Proactively prefetch avatars for Communities, unlinked Groups, and active DM peers.
    let client_bg = Arc::clone(client);
    let cache_bg = Arc::clone(cache);
    let tx_bg = tx.clone();
    tokio::spawn(async move {
        prefetch_chat_avatars(&client_bg, &cache_bg, &tx_bg).await;
    });
}

async fn prefetch_chat_avatars(
    client: &Client,
    cache: &Arc<Mutex<WaCache>>,
    tx: &mpsc::UnboundedSender<WaEvent>,
) {
    let (communities, plain_groups, dm_peers) = {
        let guard = cache.lock().await;
        let mut communities = Vec::new();
        let mut plain_groups = Vec::new();
        let mut dm_peers = Vec::new();
        for chat in guard.index.chats.values() {
            match chat.kind {
                WaChatKind::Community => {
                    let gid = ids::community_guild_id(&chat.jid);
                    if !guard.has_avatar(gid) && !chat.no_avatar {
                        communities.push((gid, chat.jid.clone(), format!("guild:{gid}")));
                    }
                }
                WaChatKind::Group if chat.parent_jid.is_none() => {
                    if !guard.has_avatar(chat.channel_id) && !chat.no_avatar {
                        plain_groups.push((
                            chat.channel_id,
                            chat.jid.clone(),
                            format!("wa:group:{}", chat.channel_id),
                        ));
                    }
                }
                WaChatKind::Dm if !chat.archived => {
                    let uid = ids::user_id(&chat.jid);
                    if !guard.has_avatar(uid) && !guard.is_no_avatar(uid) {
                        dm_peers.push((uid, chat.jid.clone(), format!("avatar:{uid}:wa")));
                    }
                }
                _ => {}
            }
        }
        (communities, plain_groups, dm_peers)
    };

    // Batch fetch unlinked group photos via one IQ.
    let group_jids: Vec<Jid> = plain_groups
        .iter()
        .filter_map(|(_, jid, _)| jid.parse::<Jid>().ok())
        .collect();
    let group_map: HashMap<String, (u64, String)> = plain_groups
        .into_iter()
        .map(|(cid, jid, key)| (jid, (cid, key)))
        .collect();
    if !group_jids.is_empty()
        && let Ok(pics) = client
            .groups()
            .get_profile_pictures(group_jids, PictureType::Preview)
            .await
    {
        for pic in pics {
            let jid_str = pic.group_jid.to_string();
            if let Some((cid, key)) = group_map.get(&jid_str) {
                if let Some(url) = pic.url {
                    let _ = tx.send(WaEvent::AvatarUrl {
                        synthetic_id: *cid,
                        image_key: key.clone(),
                        url,
                    });
                } else if pic.status == Some(204) || pic.status == Some(404) {
                    let mut guard = cache.lock().await;
                    guard.set_no_avatar(*cid, true);
                    let _ = tx.send(WaEvent::AvatarMissing {
                        synthetic_id: *cid,
                        image_key: key.clone(),
                    });
                }
            }
        }
    }

    for (gid, jid, key) in communities {
        fetch_and_emit_avatar(client, cache, tx, gid, &jid, true, key).await;
    }

    for (uid, jid, key) in dm_peers.into_iter().take(40) {
        fetch_and_emit_avatar(client, cache, tx, uid, &jid, false, key).await;
    }
}

async fn fetch_and_emit_avatar(
    client: &Client,
    cache: &Arc<Mutex<WaCache>>,
    tx: &mpsc::UnboundedSender<WaEvent>,
    synthetic_id: u64,
    jid: &str,
    is_community: bool,
    image_key: String,
) {
    if let Some(bytes) = cache.lock().await.read_avatar(synthetic_id) {
        let _ = tx.send(WaEvent::AvatarBytes { image_key, bytes });
        return;
    }
    let Ok(parsed) = jid.parse::<Jid>() else {
        return;
    };

    let targets: Vec<ProfilePictureTarget<'_>> = if is_community {
        vec![
            ProfilePictureTarget::Community(&parsed),
            ProfilePictureTarget::Group(&parsed),
        ]
    } else if parsed.is_group() {
        vec![ProfilePictureTarget::Group(&parsed)]
    } else {
        vec![ProfilePictureTarget::Contact(&parsed)]
    };

    let common_group = cache
        .lock()
        .await
        .sender_groups
        .get(&synthetic_id)
        .and_then(|group| group.parse::<Jid>().ok());
    let mut saw_missing = false;
    for target in targets {
        for pic_type in [ProfilePictureType::Preview, ProfilePictureType::Full] {
            let req =
                ProfilePictureRequest::new(target, pic_type).common_gid(common_group.as_ref());
            match client.pictures().lookup(req).await {
                Ok(ProfilePictureLookup::Found(pic)) => {
                    if common_group.is_some() {
                        cache.lock().await.set_no_avatar(synthetic_id, false);
                    }
                    let _ = tx.send(WaEvent::AvatarUrl {
                        synthetic_id,
                        image_key,
                        url: pic.url,
                    });
                    return;
                }
                Ok(ProfilePictureLookup::NotFound | ProfilePictureLookup::NotAuthorized) => {
                    saw_missing = true;
                }
                _ => {}
            }
        }
    }

    if saw_missing {
        let mut guard = cache.lock().await;
        if common_group.is_none() {
            guard.set_no_avatar(synthetic_id, true);
        }
        let _ = tx.send(WaEvent::AvatarMissing {
            synthetic_id,
            image_key,
        });
    }
}

fn document_request_info(row: &WaMessage, index: &crate::cache::CacheIndex) -> Option<MessageInfo> {
    let chat = row.chat_jid.parse::<Jid>().ok()?;
    let sender = if row.from_me {
        &index.own_jid
    } else {
        &row.sender_jid
    };
    if sender.is_empty() || sender.ends_with("@g.us") || row.wa_id.is_empty() {
        return None;
    }
    let alternate = |jid: &str| {
        index
            .jid_aliases
            .get(jid)
            .or_else(|| {
                index
                    .jid_aliases
                    .iter()
                    .find(|(_, phone)| *phone == jid)
                    .map(|(lid, _)| lid)
            })
            .and_then(|alias| alias.parse::<Jid>().ok())
    };
    Some(MessageInfo {
        id: row.wa_id.as_str().into(),
        timestamp: wacore::time::from_millis(row.timestamp_ms.try_into().ok()?)?,
        source: MessageSource {
            is_group: chat.is_group(),
            is_from_me: row.from_me,
            sender: sender.parse().ok()?,
            sender_alt: alternate(sender),
            recipient_alt: if row.from_me && !chat.is_group() {
                alternate(&row.chat_jid)
            } else {
                None
            },
            chat,
            ..Default::default()
        },
        ..Default::default()
    })
}

async fn request_document(
    client: &Arc<Client>,
    cache: &Arc<Mutex<WaCache>>,
    tx: &mpsc::UnboundedSender<WaEvent>,
    channel: u64,
    message: u64,
) -> Result<(), &'static str> {
    let path = cache.lock().await.chat_file(channel);
    let row = tokio::task::spawn_blocking(move || WaCache::lookup_media(&path, message))
        .await
        .ok()
        .flatten()
        .filter(|row| row.channel_id == channel)
        .ok_or("This message is no longer available.")?;
    let mut guard = cache.lock().await;
    if !guard
        .index
        .msg_lookup
        .get(&message)
        .is_some_and(|(chat, id)| chat == &row.chat_jid && id == &row.wa_id)
    {
        return Err("Reopen the chat and try again.");
    }
    // A history response may have completed while the card was on screen.
    if row.media.as_ref().is_some_and(|media| media.can_download()) {
        let _ = tx.send(WaEvent::MessageEdited(row));
        return Ok(());
    }
    let info = document_request_info(&row, &guard.index)
        .ok_or("WhatsApp is missing the original sender for this file.")?;
    guard
        .requested_files
        .retain(|_, started| started.elapsed().as_secs() < 600);
    guard
        .requested_files
        .insert((row.chat_jid, row.wa_id), std::time::Instant::now());
    drop(guard);
    // Page history excludes its anchor. A targeted request to our own
    // primary device also covers the newest (or only) message in the chat.
    client
        .retry_pdo_placeholder_resend_request(&Arc::new(info))
        .await
        .map(|_| ())
        .map_err(|_| "Could not request the file. Check your WhatsApp connection.")
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn phone_resend_restores_only_the_original_group_file() {
        let dir =
            std::env::temp_dir().join(format!("wa-resend-{}-{}", std::process::id(), now_ms()));
        let mut cache = WaCache::open(dir.clone());
        cache.index.own_jid = "111@s.whatsapp.net".into();
        cache
            .index
            .jid_aliases
            .insert("222@lid".into(), "333@s.whatsapp.net".into());
        let jid = "123456@g.us";
        let chat = cache.ensure_chat(jid, WaChatKind::Group, Some("Group"));
        let time = 1_700_000_000_000;
        let row = WaMessage {
            preview: None,
            media: None,
            poll: None,
            wa_id: "file".into(),
            synthetic_id: ids::message_id(jid, "file", time),
            chat_jid: jid.into(),
            channel_id: chat.channel_id,
            sender_jid: "222@lid".into(),
            sender_name: "Test".into(),
            from_me: false,
            timestamp_ms: time,
            content: "[Document: workbook.xlsx]".into(),
            edited: true,
            edited_at_ms: Some(time + 1),
            reply_to_wa_id: Some("earlier".into()),
            reply_to_synthetic_id: None,
            reactions: vec![crate::model::WaReaction {
                emoji: "👍".into(),
                sender_jid: "me".into(),
            }],
        };
        cache.upsert_message(&row);
        let info = document_request_info(&row, &cache.index).unwrap();
        assert!(info.source.is_group && !info.source.is_from_me);
        assert_eq!(info.source.chat.to_string(), jid);
        assert_eq!(info.source.sender.to_string(), row.sender_jid);
        assert_eq!(
            info.source.sender_alt.unwrap().to_string(),
            "333@s.whatsapp.net"
        );
        assert_eq!(info.timestamp.as_millis() as u64, time);
        assert_eq!(info.id.to_string(), "file");
        let mut resend = row.clone();
        resend.sender_jid.clear();
        assert!(document_request_info(&resend, &cache.index).is_none());
        resend.from_me = true;
        let own = document_request_info(&resend, &cache.index).unwrap();
        assert!(own.source.is_from_me);
        assert_eq!(own.source.sender.to_string(), cache.index.own_jid);
        let mut message = wa::Message::default();
        let file = message.document_message.get_or_insert_default();
        file.file_name = Some("workbook.xlsx".into());
        file.direct_path = Some("/file".into());
        file.media_key = Some(vec![1; 32].into());
        file.file_sha256 = Some(vec![2; 32].into());
        file.file_enc_sha256 = Some(vec![3; 32].into());
        resend.media = crate::media::Media::extract(&message);
        resend.reactions.clear();
        resend.synthetic_id += 1;
        resend.edited = false;
        assert!(cache.restore_media(resend.clone()).is_none());
        resend.from_me = false;
        resend.sender_jid = "444@lid".into();
        assert!(cache.restore_media(resend.clone()).is_none());
        resend.sender_jid = "333@s.whatsapp.net".into();
        let restored = cache.restore_media(resend.clone()).unwrap();
        assert!(!restored.needs_history_media());
        assert_eq!(restored.synthetic_id, row.synthetic_id);
        assert_eq!(restored.reactions, row.reactions);
        assert!(restored.edited);
        assert!(cache.restore_media(resend.clone()).is_none());
        assert_eq!(cache.read_chat_messages(chat.channel_id).len(), 1);
        cache.apply_revoke(jid, "file").unwrap();
        assert!(cache.restore_media(resend).is_none());
        assert!(cache.read_chat_messages(chat.channel_id).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn reaction_key(chat: &str, stanza: &str, from_me: bool, sender: &str) -> wa::MessageKey {
    let mut key = wa::MessageKey::default();
    key.remote_jid = Some(chat.to_owned());
    key.id = Some(stanza.to_owned());
    key.from_me = Some(from_me);
    if chat.ends_with("@g.us") && !sender.is_empty() && sender != "me" {
        key.participant = Some(sender.to_owned());
    }
    key
}

async fn vote_wa_poll(
    client: &Client,
    cache: &Arc<Mutex<WaCache>>,
    channel: u64,
    message: u64,
    answer_ids: &[u64],
) -> Result<Option<WaMessage>, String> {
    let path = cache.lock().await.chat_file(channel);
    let target = tokio::task::spawn_blocking(move || WaCache::lookup_media(&path, message))
        .await
        .map_err(|_| "Failed to read WhatsApp poll cache.".to_owned())?
        .ok_or_else(|| "Poll message not found.".to_owned())?;
    if target.channel_id != channel {
        return Err("Poll belongs to a different chat.".to_owned());
    }
    let poll = target
        .poll
        .as_ref()
        .ok_or_else(|| "This message is not a WhatsApp poll.".to_owned())?;
    let secret = poll
        .message_secret
        .as_deref()
        .filter(|s| s.len() == 32)
        .ok_or_else(|| "Poll secret is unavailable for voting.".to_owned())?;
    let mut indices = Vec::with_capacity(answer_ids.len());
    let mut names = Vec::with_capacity(answer_ids.len());
    for &id in answer_ids {
        let Some(idx) = id.checked_sub(1).and_then(|v| usize::try_from(v).ok()) else {
            continue;
        };
        if let Some(opt) = poll.options.get(idx)
            && !indices.contains(&idx)
        {
            indices.push(idx);
            names.push(opt.clone());
        }
    }
    let chat_jid = target.chat_jid.parse::<Jid>().map_err(|e| format!("Invalid chat JID: {e}"))?;
    let creator_str = if target.from_me {
        client
            .pn()
            .or_else(|| client.lid())
            .map(|j| j.to_non_ad().to_string())
            .ok_or_else(|| "Not logged in to WhatsApp.".to_owned())?
    } else if !target.sender_jid.is_empty() && target.sender_jid != "me" {
        target.sender_jid.clone()
    } else {
        target.chat_jid.clone()
    };
    let creator_jid = creator_str
        .parse::<Jid>()
        .map_err(|e| format!("Invalid poll creator JID: {e}"))?;
    client
        .polls()
        .vote_raw(chat_jid, &target.wa_id, &creator_jid, secret, &names)
        .await
        .map_err(|e| format!("Could not submit WhatsApp poll vote: {e}"))?;
    let updated = cache
        .lock()
        .await
        .apply_poll_vote_indices(&target.chat_jid, &target.wa_id, "me", indices, now_ms());
    Ok(updated)
}

async fn create_wa_poll(
    client: &Client,
    cache: &Arc<Mutex<WaCache>>,
    channel_id: u64,
    question: &str,
    options: &[String],
    multiselect: bool,
) -> Result<WaMessage, String> {
    let question = question.trim();
    if question.is_empty() {
        return Err("Please enter a poll question.".to_owned());
    }
    let mut cleaned = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for opt in options {
        let trimmed = opt.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
            cleaned.push(trimmed.to_owned());
        }
    }
    if cleaned.len() < 2 {
        return Err("WhatsApp polls require at least 2 unique options.".to_owned());
    }
    if cleaned.len() > 12 {
        cleaned.truncate(12);
    }
    let (chat_jid_str, own_jid, own_name) = {
        let guard = cache.lock().await;
        let chat_jid = guard
            .index
            .id_to_jid
            .get(&channel_id)
            .cloned()
            .ok_or_else(|| "Unknown WhatsApp chat.".to_owned())?;
        let chat = guard
            .index
            .chats
            .get(&chat_jid)
            .ok_or_else(|| "Unknown WhatsApp chat.".to_owned())?;
        if let Some(reason) = chat.posting_restriction(&guard.index.own_jid) {
            return Err(reason.to_owned());
        }
        let own_jid = if guard.index.own_jid.is_empty() {
            "me".to_owned()
        } else {
            guard.index.own_jid.clone()
        };
        let own_name = if guard.index.own_name.is_empty() {
            "You".to_owned()
        } else {
            guard.index.own_name.clone()
        };
        (chat_jid, own_jid, own_name)
    };
    let to = chat_jid_str
        .parse::<Jid>()
        .map_err(|e| format!("Invalid WhatsApp JID: {e}"))?;
    let selectable = if multiselect { cleaned.len() as u32 } else { 1 };
    let created = client
        .polls()
        .create(to, question, &cleaned, selectable)
        .await
        .map_err(|e| format!("Could not create WhatsApp poll: {e}"))?;
    let ts_ms = now_ms();
    let wa_id = created.send_result().message_id.to_string();
    let synthetic_id = ids::message_id(&chat_jid_str, &wa_id, ts_ms);
    let poll = crate::model::WaPoll {
        question: question.to_owned(),
        options: cleaned,
        multiselect,
        end_time_ms: None,
        message_secret: Some(created.secret().as_bytes().to_vec()),
        votes: std::collections::BTreeMap::new(),
        vote_ts_ms: std::collections::BTreeMap::new(),
    };
    Ok(WaMessage {
        preview: None,
        media: None,
        poll: Some(poll),
        wa_id,
        synthetic_id,
        chat_jid: chat_jid_str,
        channel_id,
        sender_jid: own_jid,
        sender_name: own_name,
        from_me: true,
        timestamp_ms: ts_ms,
        content: format!("[Poll: {question}]"),
        edited: false,
        edited_at_ms: None,
        reply_to_wa_id: None,
        reply_to_synthetic_id: None,
        reactions: Vec::new(),
    })
}

async fn send_reaction(
    client: &Client,
    cache: &Arc<Mutex<WaCache>>,
    channel: u64,
    message: u64,
    text: &str,
) -> Option<WaMessage> {
    let path = cache.lock().await.chat_file(channel);
    let target = tokio::task::spawn_blocking(move || WaCache::lookup_media(&path, message))
        .await.ok()??;
    if target.channel_id != channel {
        return None;
    }
    let chat = target.chat_jid;
    let to = chat.parse::<Jid>().ok()?;
    let key = reaction_key(&chat, &target.wa_id, target.from_me, &target.sender_jid);
    let payload = wacore::proto_helpers::build_reaction_message(
        key, text, i64::try_from(now_ms()).unwrap_or(0),
    );
    client.send_message(to, payload).await.ok()?;
    cache.lock().await.apply_reaction(&chat, &target.wa_id, "me", text)
}

#[test]
fn reaction_keys_identify_the_original_author() {
    let sender = "123@s.whatsapp.net";
    let own = reaction_key(sender, "a", true, "me");
    assert_eq!(own.from_me, Some(true));
    assert!(own.participant.is_none());
    let group = reaction_key("123@g.us", "b", false, sender);
    assert_eq!(group.from_me, Some(false));
    assert_eq!(group.participant.as_deref(), Some(sender));
    assert_eq!(group.id.as_deref(), Some("b"));
}

async fn join_subgroup(client: &Client, cache: &Arc<Mutex<WaCache>>, channel: u64) -> JoinResult {
    let (parent, group, session) = {
        let guard = cache.lock().await;
        let Some((parent, group)) = guard.index.id_to_jid.get(&channel)
            .and_then(|jid| guard.index.chats.get(jid))
            .and_then(WaChat::join_target) else { return JoinResult::Failed };
        let (Ok(parent), Ok(group)) = (parent.parse::<Jid>(), group.parse::<Jid>()) else {
            return JoinResult::Failed;
        };
        (parent, group, Arc::clone(&guard.group_sync))
    };
    // A participating-groups list fetched before joining must not overwrite the result.
    let _sync = session.lock().await;
    if !Arc::ptr_eq(&session, &cache.lock().await.group_sync) {
        return JoinResult::Failed;
    }
    let result = client.community().join_subgroup(parent, group.clone()).await;
    let mut guard = cache.lock().await;
    if !Arc::ptr_eq(&session, &guard.group_sync) {
        return JoinResult::Failed;
    }
    match result {
        Ok(meta) => {
            let Some(chat) = guard.index.chats.get_mut(&group.to_string()) else {
                return JoinResult::Failed;
            };
            chat.joined = Some(true);
            chat.admins_only = Some(meta.is_announcement);
            guard.save_index();
            JoinResult::Joined
        }
        Err(whatsapp_rust::CommunityError::MembershipApprovalRequired(_)) => JoinResult::PendingApproval,
        Err(_) => JoinResult::Failed,
    }
}

async fn fetch_group_members(
    client: &Client,
    cache: &Arc<Mutex<WaCache>>,
    tx: &mpsc::UnboundedSender<WaEvent>,
    channel_id: u64,
) {
    let (jid_str, kind, parent_jid) = {
        let guard = cache.lock().await;
        let Some(jid) = guard.index.id_to_jid.get(&channel_id).cloned() else {
            return;
        };
        let chat = guard.index.chats.get(&jid);
        (
            jid,
            chat.map(|c| c.kind).unwrap_or(WaChatKind::Group),
            chat.and_then(|c| c.parent_jid.clone()),
        )
    };

    let Ok(jid) = jid_str.parse::<Jid>() else {
        return;
    };
    let Ok(mut meta) = client.groups().fetch_metadata(&jid).await else {
        return;
    };
    client
        .groups()
        .resolve_participant_addresses(&mut meta)
        .await;

    let mut participants = Vec::with_capacity(meta.participants.len());
    {
        let mut guard = cache.lock().await;
        for p in &meta.participants {
            if let Some(phone) = &p.phone_number {
                guard.link(&p.jid.to_string(), &phone.to_string());
            }
            let p_jid = guard.canonical(&p.phone_number.as_ref().unwrap_or(&p.jid).to_string());
            let uid = ids::user_id(&p_jid);
            let name = guard.contact_name_for(&p_jid);
            guard.upsert_contact(&p_jid, None, None, 0);
            participants.push(WaParticipant {
                jid: p_jid,
                user_id: uid,
                name,
                is_admin: matches!(
                    p.participant_type,
                    ParticipantType::Admin | ParticipantType::SuperAdmin
                ),
                is_super_admin: matches!(p.participant_type, ParticipantType::SuperAdmin),
            });
        }
        if let Some(chat) = guard.index.chats.get_mut(&jid_str) {
            chat.admins_only = Some(meta.is_announcement);
        }
        guard.set_participants(&jid_str, participants.clone());
        guard.save_index();
    }

    let is_community_channel = kind == WaChatKind::CommunitySubgroup;
    let guild_id = parent_jid.as_deref().map(ids::community_guild_id);
    let _ = tx.send(WaEvent::GroupMembers {
        admins_only: meta.is_announcement,
        channel_id,
        is_community_channel,
        guild_id,
        participants,
    });
}

async fn send_message(
    client: &Client,
    cache: &Arc<Mutex<WaCache>>,
    channel_id: u64,
    content: &str,
    reply_to_msg_id: Option<u64>,
    file: Option<&(PathBuf, String)>,
) -> Result<WaMessage, String> {
    let (chat_jid_str, own_jid, own_name, reply_wa_id, reply_sender) = {
        let guard = cache.lock().await;
        let chat_jid = guard
            .index
            .id_to_jid
            .get(&channel_id)
            .cloned()
            .ok_or_else(|| "unknown WhatsApp chat".to_owned())?;
        let chat = guard.index.chats.get(&chat_jid).ok_or("unknown WhatsApp chat")?;
        if let Some(reason) = chat.posting_restriction(&guard.index.own_jid) {
            return Err(reason.to_owned());
        }
        let own_jid = if guard.index.own_jid.is_empty() {
            "me".to_owned()
        } else {
            guard.index.own_jid.clone()
        };
        let own_name = if guard.index.own_name.is_empty() {
            "You".to_owned()
        } else {
            guard.index.own_name.clone()
        };
        let (reply_wa_id, reply_sender) = if let Some(rid) = reply_to_msg_id {
            if let Some((_, wa_id)) = guard.index.msg_lookup.get(&rid) {
                let sender = guard
                    .read_chat_messages(channel_id)
                    .into_iter()
                    .find(|m| m.wa_id == *wa_id)
                    .map(|m| m.sender_jid);
                (Some(wa_id.clone()), sender)
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };
        (chat_jid, own_jid, own_name, reply_wa_id, reply_sender)
    };

    let channel_id = cache
        .lock()
        .await
        .index
        .chats
        .get(&chat_jid_str)
        .map_or(channel_id, |chat| chat.channel_id);
    let to_jid: Jid = chat_jid_str
        .parse()
        .map_err(|e| format!("invalid WhatsApp JID '{chat_jid_str}': {e}"))?;

    let mut proto = if let Some((path, name)) = file {
        crate::media::upload(client, path, name, content).await?
    } else {
        wa::Message::text(content.to_owned())
    };
    if let Some(ref stanza_id) = reply_wa_id {
        let mut ctx = wa::ContextInfo::default();
        ctx.stanza_id = Some(stanza_id.clone());
        if let Some(participant) = reply_sender {
            ctx.participant = Some(participant);
        }
        if file.is_some() {
            proto.set_context_info(ctx);
        } else {
            proto = wa::Message::text_with_context(content.to_owned(), ctx);
        }
    }
    let media = crate::media::Media::extract(&proto);
    let preview = crate::model::Preview::extract(&proto);

    let res = client
        .send_message(to_jid, proto)
        .await
        .map_err(|e| e.to_string())?;

    let ts_ms = now_ms();
    let wa_id = res.message_id.to_string();
    let synthetic_id = ids::message_id(&chat_jid_str, &wa_id, ts_ms);

    Ok(WaMessage {
        preview,
        media,
        poll: None,
        wa_id,
        synthetic_id,
        chat_jid: chat_jid_str,
        channel_id,
        sender_jid: own_jid,
        sender_name: own_name,
        from_me: true,
        timestamp_ms: ts_ms,
        content: content.to_owned(),
        edited: false,
        edited_at_ms: None,
        reply_to_wa_id: reply_wa_id,
        reply_to_synthetic_id: reply_to_msg_id,
        reactions: Vec::new(),
    })
}

async fn emit_snapshot(cache: &Arc<Mutex<WaCache>>, tx: &mpsc::UnboundedSender<WaEvent>) {
    let guard = cache.lock().await;
    let mut chats: Vec<WaChat> = guard.index.chats.values().cloned().collect();
    for chat in &mut chats {
        if chat.kind == WaChatKind::Dm
            && let Some(contact) = guard.index.contacts.get(&chat.jid)
        {
            chat.name = guard.contact_name_for(&chat.jid);
            chat.no_avatar = contact.no_avatar;
        }
        for member in &mut chat.participants {
            member.jid = guard.canonical(&member.jid);
            member.user_id = ids::user_id(&member.jid);
            if guard.index.contacts.contains_key(&member.jid) {
                member.name = guard.contact_name_for(&member.jid);
            }
        }
    }
    chats.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| b.last_message_ts_ms.cmp(&a.last_message_ts_ms))
            .then_with(|| a.name.cmp(&b.name))
    });
    let _ = tx.send(WaEvent::Snapshot(WaSnapshot {
        chats,
        own_jid: guard.index.own_jid.clone(),
        own_name: guard.index.own_name.clone(),
        own_about: guard.index.own_about.clone(),
        aliases: guard
            .index
            .jid_aliases
            .iter()
            .map(|(lid, pn)| (ids::dm_channel_id(lid), ids::dm_channel_id(pn)))
            .collect(),
    }));
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[allow(dead_code)]
fn _jid_label_used(s: &str) -> String {
    jid_label(s)
}
