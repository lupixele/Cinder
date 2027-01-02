//! Native WhatsApp view and store synchronization.

use super::motion::{self, Ease, Props, Transitions as _};
use super::{Root, color, editor_style, icon};
use crate::editor::{Editor, EditorEvent};
use crate::net::{Request, Update};
pub(super) const ENABLED: &str = "whatsapp-enabled";
use crate::send_policy::{Failure, Outcome};
use dc_state::{Id, PrivateChannel, User};
use dc_whatsapp::ids::{self, is_wa_id};
use dc_whatsapp::model::phone_username;
use dc_whatsapp::{
    LoadKind, WaAuthState, WaChat, WaChatKind, WaCommand, WaEvent, WaParticipant, WaSnapshot,
    to_discord_message_json,
};
use gpui::{
    AnyElement, Context, Entity, FontWeight, IntoElement, SharedString, Subscription, Window, div,
    prelude::*, px,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

pub(in crate::ui) const RELATIONSHIP_WHATSAPP: u64 = 6;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::ui) enum WaViewMode {
    #[default]
    Discord,
    WhatsApp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwitchBadge {
    None,
    /// High-priority unread messages / mentions shown in a red pill.
    Red(u64),
    /// Non-red / muted / low-importance messages shown in a subtle grey pill.
    Muted(u64),
    /// Plain unread activity without mentions.
    Dot,
}

fn render_switch_badge(side: &'static str, badge: SwitchBadge) -> Option<AnyElement> {
    let tag = match badge {
        SwitchBadge::None => return None,
        SwitchBadge::Red(n) => format!("red:{n}"),
        SwitchBadge::Muted(n) => format!("muted:{n}"),
        SwitchBadge::Dot => "dot".to_owned(),
    };
    let anim = motion::value_from(
        motion::key(&("wa-switch-badge", side, tag)),
        if motion::reduced() { 1. } else { 0. },
        1.,
        motion::css(180., Ease::Bezier(0.16, 1., 0.3, 1.)).full_motion(),
    );
    let scale = 0.72 + 0.28 * anim;
    let elem = match badge {
        SwitchBadge::None => return None,
        SwitchBadge::Red(count) => {
            super::unread_badges::number(count, "--background-feedback-notification", None)
                .into_any_element()
        }
        SwitchBadge::Muted(count) => {
            super::unread_badges::number(count, "--background-mod-strong", None).into_any_element()
        }
        SwitchBadge::Dot => div()
            .size(px(7.))
            .flex_none()
            .rounded(px(super::theme_radii().round_or(4.)))
            .bg(color("--interactive-text-active"))
            .into_any_element(),
    };
    Some(
        div()
            .flex_none()
            .flex()
            .items_center()
            .opacity(anim)
            .paint_scale(scale, gpui::point(0.5, 0.5))
            .child(elem)
            .into_any_element(),
    )
}

fn wa_notification_body(message: &dc_whatsapp::model::WaMessage) -> String {
    let content = message.content.trim();
    if !content.is_empty() {
        return content.to_owned();
    }
    if let Some(poll) = &message.poll {
        return format!("Poll: {}", poll.question);
    }
    if let Some(media) = &message.media {
        let name = media.filename.trim();
        if !name.is_empty() {
            return name.to_owned();
        }
        return "[Attachment]".to_owned();
    }
    "New message".to_owned()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JoinState {
    Joining,
    Pending,
    Failed,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(super) struct CustomServer {
    pub id: Id,
    pub name: String,
    pub groups: Vec<Id>,
}

fn server_key(own: &str) -> String {
    format!("whatsapp.servers.{}", ids::user_id(own))
}

fn build_wa_member_list_payload(
    gid: Id,
    participants: &[WaParticipant],
    missing_avatars: &HashSet<Id>,
    is_online: impl Fn(Id) -> bool,
) -> Option<Value> {
    if participants.is_empty() {
        return None;
    }
    let mut admins = Vec::new();
    let mut online_members = Vec::new();
    let mut offline_members = Vec::new();
    let mut online_count = 0usize;
    for p in participants {
        let online = is_online(p.user_id);
        if online {
            online_count += 1;
        }
        let item = json!({
            "member": {
                "user": {
                    "id": p.user_id.to_string(),
                    "username": phone_username(&p.jid),
                    "global_name": p.name,
                    "avatar": (!missing_avatars.contains(&p.user_id)).then_some("wa"),
                },
                "roles": [],
                "presence": {
                    "status": if online { "online" } else { "offline" },
                    "activities": []
                }
            }
        });
        if p.is_admin || p.is_super_admin {
            admins.push(item);
        } else if online {
            online_members.push(item);
        } else {
            offline_members.push(item);
        }
    }
    let mut groups = Vec::new();
    let mut items = Vec::new();
    if !admins.is_empty() {
        groups.push(json!({"id": "admins", "count": admins.len()}));
        items.push(json!({"group": {"id": "admins"}}));
        items.extend(admins);
    }
    if !online_members.is_empty() {
        groups.push(json!({"id": "online", "count": online_members.len()}));
        items.push(json!({"group": {"id": "online"}}));
        items.extend(online_members);
    }
    if !offline_members.is_empty() {
        groups.push(json!({"id": "offline", "count": offline_members.len()}));
        items.push(json!({"group": {"id": "offline"}}));
        items.extend(offline_members);
    }
    Some(json!({
        "guild_id": gid.to_string(),
        "id": "everyone",
        "member_count": participants.len(),
        "online_count": online_count,
        "groups": groups,
        "ops": [{
            "op": "SYNC",
            "range": [0, items.len().saturating_sub(1)],
            "items": items,
        }]
    }))
}

pub(in crate::ui) struct WhatsAppUiState {
    pub(super) servers: Vec<CustomServer>,
    joins: HashMap<Id, JoinState>,
    pub(super) document_requests: HashMap<(Id, Id), std::time::Instant>,
    pub enabled: bool,
    pub mode: WaViewMode,
    pub last_discord_target: (Option<Id>, Option<Id>),
    pub last_wa_target: (Option<Id>, Option<Id>),
    pub auth: WaAuthState,
    watching: Vec<String>,
    online: HashSet<Id>,
    online_users: HashSet<Id>,
    typing: HashMap<Id, HashMap<Id, (std::time::Instant, String)>>,
    pub chats: Vec<WaChat>,
    pub own_jid: String,
    pub own_name: String,
    pub own_about: String,
    pub pair_phone: Option<Entity<Editor>>,
    _pair_sub: Option<Subscription>,
    pub injected_guilds: HashSet<Id>,
    pub injected_dms: HashSet<Id>,
    pub extra_open_dms: HashSet<Id>,
    pub fetched_avatars: HashSet<String>,
    pub missing_avatars: HashSet<Id>,
    pub connect_requested: bool,
}

impl Default for WhatsAppUiState {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            joins: HashMap::new(),
            document_requests: HashMap::new(),
            enabled: crate::storage::get(ENABLED)
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            mode: WaViewMode::Discord,
            last_discord_target: (None, None),
            last_wa_target: (None, None),
            auth: WaAuthState::Disconnected,
            watching: Vec::new(),
            online: HashSet::new(),
            online_users: HashSet::new(),
            typing: HashMap::new(),
            chats: Vec::new(),
            own_jid: String::new(),
            own_name: String::new(),
            own_about: String::new(),
            pair_phone: None,
            _pair_sub: None,
            injected_guilds: HashSet::new(),
            injected_dms: HashSet::new(),
            extra_open_dms: HashSet::new(),
            fetched_avatars: HashSet::new(),
            missing_avatars: HashSet::new(),
            connect_requested: false,
        }
    }
}

impl WhatsAppUiState {
    fn set_account(&mut self, jid: String) {
        if self.own_jid == jid {
            return;
        }
        self.document_requests.clear();
        self.servers = (!jid.is_empty())
            .then(|| crate::storage::get(&server_key(&jid)))
            .flatten()
            .and_then(|v| serde_json::from_value::<Vec<CustomServer>>(v).ok())
            .unwrap_or_default();
        self.servers
            .retain(|s| matches!(ids::kind_of(s.id), Some(ids::WaIdKind::Guild)));
        self.own_jid = jid;
    }

    pub(super) fn custom_server(&self, id: Id) -> Option<&CustomServer> {
        self.servers.iter().find(|s| s.id == id)
    }

    pub(super) fn standalone(&self, chat: &WaChat) -> bool {
        chat.kind == WaChatKind::Group
            && chat.is_private_chat()
            && (chat.joined == Some(true)
                || (chat.joined.is_none()
                    && chat.participants.iter().any(|p| p.jid == self.own_jid)))
    }

    pub(super) fn custom_parent(&self, chat: &WaChat) -> Option<Id> {
        if !self.standalone(chat) {
            return None;
        }
        self.servers
            .iter()
            .find(|s| s.groups.contains(&chat.channel_id))
            .map(|s| s.id)
    }

    pub(super) fn save_servers(&self) {
        crate::storage::set(&server_key(&self.own_jid), json!(self.servers));
    }

    // Loaded messages retain a copy of their author even after the photo lookup finishes.
    pub(super) fn avatar_fallback(&self, user: &User) -> Option<(String, String)> {
        (user.avatar.as_deref() == Some("wa") && self.missing_avatars.contains(&user.id))
            .then(|| super::default_avatar_source(user))
    }

    fn profile_target(&self, id: Id, discord_self: Option<Id>) -> Option<Id> {
        if !self.enabled || self.mode != WaViewMode::WhatsApp {
            return None;
        }
        if Some(id) == discord_self {
            return Some(ids::user_id(&self.own_jid));
        }
        matches!(ids::kind_of(id), Some(ids::WaIdKind::User)).then_some(id)
    }

    fn dm_chats(&self) -> impl Iterator<Item = &WaChat> {
        self.chats.iter().filter(|chat| {
            chat.kind == WaChatKind::Dm
                && chat.is_private_chat()
                && self.injected_dms.contains(&chat.channel_id)
        })
    }
}

fn dedupe_dm(channels: &mut Vec<PrivateChannel>, channel: Id, peer: Id) {
    let mut found = false;
    channels.retain(|pc| {
        if pc.id == channel {
            return !std::mem::replace(&mut found, true);
        }
        !(is_wa_id(pc.id) && pc.kind == 1 && pc.recipients.contains(&peer))
    });
}

#[derive(Clone, Copy, Default, serde::Deserialize, serde::Serialize)]
pub(super) struct CommunityAlerts {
    pub level: u64,
    pub badges: bool,
}

impl CommunityAlerts {
    pub fn label(self) -> &'static str {
        match self.level {
            1 => "Announcements only",
            2 => "Nothing",
            _ => "All messages",
        }
    }

    fn allows(self, announcement: bool) -> bool {
        match self.level {
            1 => announcement,
            2 => false,
            _ => true,
        }
    }
}

impl Root {
    fn wa_alert_key(&self, guild: Id) -> String {
        format!("whatsapp.alerts.{}.{guild}", ids::user_id(&self.whatsapp.own_jid))
    }

    pub(super) fn wa_alerts(&self, guild: Id) -> CommunityAlerts {
        crate::storage::get(&self.wa_alert_key(guild))
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }

    pub(super) fn save_wa_alerts(&self, guild: Id, level: u64, badges: bool) {
        crate::storage::set(&self.wa_alert_key(guild), json!(CommunityAlerts { level, badges }));
    }

    pub(super) fn wa_alert_allowed(&self, channel: Id, author: Option<Id>) -> bool {
        if !is_wa_id(channel) {
            return true;
        }
        if author == self.chat_self_id(channel) {
            return false;
        }
        let Some(chat) = self.whatsapp.chats.iter().find(|chat| chat.channel_id == channel) else {
            return true;
        };
        let guild = chat
            .parent_jid
            .as_deref()
            .map(ids::community_guild_id)
            .or_else(|| self.whatsapp.custom_parent(chat));
        chat.joined != Some(false)
            && guild.is_none_or(|id| self.wa_alerts(id).allows(chat.is_announcement))
    }

    pub(super) fn wa_badge(&self, channel: Id) -> Option<u64> {
        if !is_wa_id(channel) {
            return None;
        }
        let chat = self.whatsapp.chats.iter().find(|c| c.channel_id == channel && c.is_announcement)?;
        let guild = ids::community_guild_id(chat.parent_jid.as_deref()?);
        Some(if chat.joined != Some(false) && self.wa_alerts(guild).badges {
            u64::from(chat.unread_count)
        } else {
            0
        })
    }

    fn whatsapp_switch_badge(&self) -> SwitchBadge {
        let mut red = 0u64;
        let mut muted = 0u64;
        for chat in &self.whatsapp.chats {
            if chat.archived || chat.unread_count == 0 {
                continue;
            }
            let count = u64::from(chat.unread_count);
            if chat.is_private_chat() {
                let visible = chat.kind == WaChatKind::Group
                    || chat.pinned
                    || chat.last_message_ts_ms > 0
                    || chat.last_message_id != 0;
                if !visible {
                    continue;
                }
                let muted_server = self
                    .whatsapp
                    .custom_parent(chat)
                    .is_some_and(|gid| !self.wa_alerts(gid).allows(false));
                if muted_server {
                    muted = muted.saturating_add(count);
                } else {
                    red = red.saturating_add(count);
                }
            } else if chat.kind == WaChatKind::CommunitySubgroup && chat.joined != Some(false) {
                let guild = chat
                    .parent_jid
                    .as_deref()
                    .map(ids::community_guild_id)
                    .or_else(|| self.whatsapp.custom_parent(chat));
                let prefs = guild.map(|gid| self.wa_alerts(gid)).unwrap_or_default();
                if chat.is_announcement && prefs.allows(true) && prefs.badges {
                    red = red.saturating_add(count);
                } else {
                    muted = muted.saturating_add(count);
                }
            }
        }
        if red > 0 {
            SwitchBadge::Red(red)
        } else if muted > 0 {
            SwitchBadge::Muted(muted)
        } else {
            SwitchBadge::None
        }
    }

    fn discord_switch_badge(&self) -> SwitchBadge {
        let now = chrono::Utc::now();
        let mut mentions = 0u64;
        let mut high_mentions = 0u64;
        let mut unread = false;
        for guild in &self.stores.guilds {
            if is_wa_id(guild.id) {
                continue;
            }
            let counts = dc_state::unread::guild_counts_unseen(&self.stores, guild, now);
            mentions = mentions.saturating_add(counts.mentions);
            high_mentions = high_mentions.saturating_add(counts.high_mentions);
            unread |= counts.unread;
        }
        for channel in &self.stores.private_channels {
            if is_wa_id(channel.id) || channel.is_request() {
                continue;
            }
            let count = self.stores.read_states.mentions(channel.id);
            mentions = mentions.saturating_add(count);
            high_mentions = high_mentions.saturating_add(count);
        }
        let red = high_mentions.saturating_add(self.home_badge_count());
        let low = mentions.saturating_sub(high_mentions);
        if red > 0 {
            SwitchBadge::Red(red)
        } else if low > 0 {
            SwitchBadge::Muted(low)
        } else if unread {
            SwitchBadge::Dot
        } else {
            SwitchBadge::None
        }
    }

    pub(super) fn wa_join_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let channel = self.channel?;
        if !self.whatsapp_only_view() || !is_wa_id(channel) {
            return None;
        }
        self.whatsapp.chats.iter().find(|chat| chat.channel_id == channel)?.join_target()?;
        let online = matches!(self.whatsapp.auth, WaAuthState::Connected { .. });
        let (label, active) = match self.whatsapp.joins.get(&channel) {
            Some(JoinState::Joining) => ("Joining…", false),
            Some(JoinState::Pending) => ("Request sent", false),
            Some(JoinState::Failed) => ("Retry join", online),
            None => ("Join", online),
        };
        Some(div()
            .id("wa-join-subgroup")
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .h(px(32.))
            .px(px(16.))
            .mr(px(8.))
            .mt(px(6.))
            .text_size(px(14.))
            .font_weight(FontWeight(600.))
            .bg(color("--control-primary-background-default"))
            .text_color(color("--white"))
            .when(!active, |d| d.opacity(0.65))
            .when(active, |d| d.cursor_pointer()
                .hover(|s| s.bg(color("--control-primary-background-hover")))
                .transition(
                    Props::BACKGROUND_COLOR,
                    motion::css(150., Ease::EaseOut).full_motion(),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if this.channel != Some(channel)
                        || matches!(this.whatsapp.joins.get(&channel), Some(JoinState::Joining | JoinState::Pending))
                    {
                        return;
                    }
                    let state = if this.requests.send(Request::WhatsApp(WaCommand::JoinSubgroup { channel_id: channel })).is_ok() {
                        JoinState::Joining
                    } else {
                        JoinState::Failed
                    };
                    this.whatsapp.joins.insert(channel, state);
                    cx.notify();
                })))
            .child(label)
            .into_any_element())
    }

    pub(super) fn wa_posting_restriction(&self, channel: Id) -> Option<&'static str> {
        if !matches!(ids::kind_of(channel), Some(ids::WaIdKind::GroupDm | ids::WaIdKind::Channel)) {
            return None;
        }
        let Some(chat) = self.whatsapp.chats.iter().find(|chat| chat.channel_id == channel) else {
            return Some("Checking group membership...");
        };
        chat.posting_restriction(&self.whatsapp.own_jid)
    }

    pub(super) fn chat_self_id(&self, channel: Id) -> Option<Id> {
        if is_wa_id(channel) {
            Some(ids::user_id(&self.whatsapp.own_jid))
        } else {
            self.stores.current_user.as_ref().map(|user| user.id)
        }
    }

    fn whatsapp_message(
        &self,
        message: &dc_whatsapp::model::WaMessage,
        nonce: Option<&str>,
    ) -> Value {
        to_discord_message_json(
            message,
            Some(&self.whatsapp.own_jid),
            Some(&self.whatsapp.own_name),
            nonce,
        )
    }

    pub(super) fn request_wa_document(&mut self, channel: Id, message: Id, cx: &mut Context<Self>) {
        let key = (channel, message);
        if !self.whatsapp_only_view() || self.whatsapp.document_requests.contains_key(&key) {
            return;
        }
        let (result, response) = tokio::sync::oneshot::channel();
        let command = WaCommand::RecoverDocument {
            channel_id: channel,
            message_id: message,
            result,
        };
        if self.requests.send(Request::WhatsApp(command)).is_err() {
            self.put_app_toast("Connect to WhatsApp and try again.".into(), false, cx);
            return;
        }
        let started = std::time::Instant::now();
        self.whatsapp.document_requests.insert(key, started);
        cx.notify();
        cx.spawn(async move |this, cx| {
            // MessageEdited completes a successful request, even if the phone
            // replies before the request acknowledgement gets back here.
            let reason = match response.await {
                Ok(Ok(())) => {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(30))
                        .await;
                    "Your phone didn’t return the file. Open WhatsApp on your phone and retry."
                }
                Ok(Err(reason)) => reason,
                Err(_) => "WhatsApp disconnected. Reconnect and try again.",
            };
            let _ = this.update(cx, |this, cx| {
                if this.whatsapp.document_requests.get(&key) == Some(&started) {
                    this.whatsapp.document_requests.remove(&key);
                    this.put_app_toast(reason.to_owned(), false, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn ensure_wa_connected(&mut self) {
        if self.whatsapp.enabled && !self.whatsapp.connect_requested {
            self.whatsapp.connect_requested = true;
            let _ = self.requests.send(Request::WhatsApp(WaCommand::Connect));
        }
    }

    pub(in crate::ui) fn whatsapp_only_view(&self) -> bool {
        self.whatsapp.enabled && self.whatsapp.mode == WaViewMode::WhatsApp
    }

    pub(in crate::ui) fn whatsapp_hides_guild(&self, guild_id: Id) -> bool {
        self.whatsapp_only_view() && !is_wa_id(guild_id)
    }

    pub(in crate::ui) fn whatsapp_hides_folder(&self, folder: &dc_state::folders::Folder) -> bool {
        self.whatsapp_only_view() && folder.guilds.iter().all(|id| !is_wa_id(*id))
    }

    pub(in crate::ui) fn set_whatsapp_view_mode(
        &mut self,
        mode: WaViewMode,
        cx: &mut Context<Self>,
    ) {
        if self.whatsapp.mode == mode || (mode == WaViewMode::WhatsApp && !self.whatsapp.enabled) {
            return;
        }
        match self.whatsapp.mode {
            WaViewMode::Discord => {
                if !self.guild.is_some_and(is_wa_id) && !self.channel.is_some_and(is_wa_id) {
                    self.whatsapp.last_discord_target = (self.guild, self.channel);
                }
            }
            WaViewMode::WhatsApp => {
                self.whatsapp.last_wa_target = (self.guild, self.channel);
                self.whatsapp.document_requests.clear();
            }
        }

        self.profile = None;
        self.status_popout = None;
        if self.full_profile.is_some() {
            self.close_full_profile(cx);
        }
        self.add_server = None;
        self.whatsapp.mode = mode;
        super::set_whatsapp_accent(self.whatsapp_only_view());
        self.hovered_dm = None;
        self.apply_whatsapp_snapshot();

        let (guild, channel) = match mode {
            WaViewMode::WhatsApp => {
                self.ensure_wa_connected();
                self.select_friends_tab(super::friends::FriendsTab::WhatsApp, cx);
                let _ = self.requests.send(Request::WhatsApp(WaCommand::SyncSnapshot));
                self.whatsapp.last_wa_target
            }
            WaViewMode::Discord => {
                if self.friends_tab == super::friends::FriendsTab::WhatsApp {
                    self.select_friends_tab(super::friends::FriendsTab::Online, cx);
                }
                self.whatsapp.last_discord_target
            }
        };
        // Use the normal navigation path so drafts, unread state and initial history all switch together.
        let whatsapp = mode == WaViewMode::WhatsApp;
        if let Some(gid) = guild.filter(|id| is_wa_id(*id) == whatsapp)
            && let Some(known) = self.stores.guild(gid)
        {
            let target = channel.filter(|id| known.channels.iter().any(|c| c.id == *id)
                || known.threads.iter().any(|t| t.id == *id));
            self.select(gid, target);
        } else {
            self.select_home(channel.filter(|id| is_wa_id(*id) == whatsapp
                && self.stores.private_channels.iter().any(|c| c.id == *id)));
        }
        cx.notify();
    }

    pub(in crate::ui) fn whatsapp_titlebar_switch(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.whatsapp.enabled {
            return None;
        }
        let in_wa = self.whatsapp.mode == WaViewMode::WhatsApp;
        let t = if motion::reduced() {
            if in_wa { 1. } else { 0. }
        } else {
            motion::spring_value(
                motion::key("wa-mode-switch:pill"),
                if in_wa { 1. } else { 0. },
                motion::SpringConfig::new(440., 34.),
            )
            .clamp(0., 1.)
        };
        thread_local! {
            static SEG_WIDTHS: std::cell::Cell<(f32, f32)> = const { std::cell::Cell::new((0., 0.)) };
        }
        let (w0, w1) = SEG_WIDTHS.with(std::cell::Cell::get);
        let measured = w0 > 0. && w1 > 0.;
        let pill_x = 3. + (w0 + 2.) * t;
        let pill_w = w0 + (w1 - w0) * t;
        let text_subtle = color("--text-subtle");
        let text_strong = color("--text-strong");
        let discord_color = motion::mix(text_strong, text_subtle, t);
        let wa_color = motion::mix(text_subtle, text_strong, t);
        let probe = |ix: usize| {
            gpui::canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let width = f32::from(bounds.size.width);
                    if width > 0. {
                        let changed = SEG_WIDTHS.with(|cell| {
                            let (mut a, mut b) = cell.get();
                            let prev = if ix == 0 { a } else { b };
                            if ix == 0 {
                                a = width;
                            } else {
                                b = width;
                            }
                            cell.set((a, b));
                            (prev - width).abs() > 0.5
                        });
                        if changed {
                            window.refresh();
                        }
                    }
                },
            )
            .absolute()
            .inset_0()
        };
        let compact = self.viewport.0 < 820.;
        let seg_px = if compact { 7. } else { 12. };
        let seg_text = if compact { 12. } else { 13. };
        let segment = |id: &'static str, ix: usize, active: bool, fg: gpui::Rgba| {
            div()
                .id(id)
                .relative()
                .flex_none()
                .h(px(24.))
                .px(px(seg_px))
                .rounded(px(super::theme_radius(6.)))
                .when(!measured, |s| {
                    s.border_1()
                        .border_color(if active {
                            color("--border-subtle")
                        } else {
                            gpui::rgba(0)
                        })
                        .when(active, |s| s.bg(color("--background-surface-highest")))
                })
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_size(px(seg_text))
                .line_height(px(16.))
                .font_weight(FontWeight(500.))
                .text_color(fg)
                .when(!active, |s| {
                    s.hover(|h| h.text_color(text_strong)).transition(
                        Props::BACKGROUND_COLOR,
                        motion::css(140., Ease::EaseOut).full_motion(),
                    )
                })
                .child(probe(ix))
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
        };
        let discord_badge = in_wa
            .then(|| render_switch_badge("discord", self.discord_switch_badge()))
            .flatten();
        let wa_badge = (!in_wa)
            .then(|| render_switch_badge("whatsapp", self.whatsapp_switch_badge()))
            .flatten();
        let pill = measured.then(|| {
            div()
                .absolute()
                .left(px(pill_x))
                .top(px(3.))
                .w(px(pill_w))
                .h(px(24.))
                .rounded(px(super::theme_radius(6.)))
                .border_1()
                .border_color(color("--border-subtle"))
                .bg(color("--background-surface-highest"))
        });
        let switch = div()
            .id("wa-mode-switch")
            .relative()
            .occlude()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(2.))
            .p(px(3.))
            .rounded(px(super::theme_radius(8.)))
            .border_1()
            .border_color(color("--border-subtle"))
            .bg(super::settings::client_theme::solid("--background-base-lowest"))
            .children(pill)
            .child(
                segment("wa-mode-discord", 0, !in_wa, discord_color)
                    .when(discord_badge.is_some(), |item| item.gap(px(5.)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_whatsapp_view_mode(WaViewMode::Discord, cx);
                    }))
                    .child("Discord")
                    .children(discord_badge),
            )
            .child(
                segment("wa-mode-whatsapp", 1, in_wa, wa_color)
                    .when(wa_badge.is_some(), |item| item.gap(px(5.)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_whatsapp_view_mode(WaViewMode::WhatsApp, cx);
                    }))
                    .child("WhatsApp")
                    .children(wa_badge),
            );
        Some(
            self.with_tip(
                "title-whatsapp-switch",
                super::tooltip::Tip::text(
                    "Switch between Discord and WhatsApp views",
                    super::tooltip::Side::Bottom,
                ),
                switch,
                cx,
            )
            .occlude()
            .mr(px(if compact { 4. } else { 10. }))
            .into_any_element(),
        )
    }

    pub(super) fn whatsapp_profile_line(&self) -> String {
        if !self.whatsapp.own_about.is_empty() {
            self.whatsapp.own_about.clone()
        } else if matches!(self.whatsapp.auth, WaAuthState::Connected { .. }) {
            "WhatsApp".into()
        } else {
            "WhatsApp disconnected".into()
        }
    }

    pub(super) fn account_display_user(&self) -> User {
        if !self.whatsapp_only_view() {
            return self.stores.current_user.clone().unwrap_or_default();
        }
        self.whatsapp_account()
    }

    pub(super) fn whatsapp_account(&self) -> User {
        let id = ids::user_id(&self.whatsapp.own_jid);
        User {
            id,
            username: phone_username(&self.whatsapp.own_jid),
            global_name: Some(if self.whatsapp.own_name.is_empty() {
                "WhatsApp".into()
            } else {
                self.whatsapp.own_name.clone()
            }),
            avatar: (!self.whatsapp.own_jid.is_empty()
                && !self.whatsapp.missing_avatars.contains(&id))
            .then(|| "wa".into()),
            ..User::default()
        }
    }

    pub(super) fn whatsapp_profile_target(&self, id: Id) -> Option<Id> {
        self.whatsapp
            .profile_target(id, self.stores.current_user.as_ref().map(|me| me.id))
    }

    pub(super) fn open_whatsapp_profile(&mut self, user: Id, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.whatsapp_profile_target(user) else {
            return false;
        };
        self.open_full_profile_modal(id, cx);
        true
    }

    pub(super) fn enable_whatsapp(&mut self, enabled: bool, cx: &mut Context<Self>) {
        crate::storage::set(ENABLED, json!(enabled));
        if !enabled {
            self.set_whatsapp_view_mode(WaViewMode::Discord, cx);
            super::set_whatsapp_accent(false);
            let _ = self.requests.send(Request::WhatsApp(WaCommand::Disconnect));
            self.clear_whatsapp_from_stores();
            self.whatsapp = WhatsAppUiState::default();
        }
        self.whatsapp.enabled = enabled;
        if enabled {
            self.ensure_wa_connected();
        }
        cx.notify();
    }

    pub(super) fn whatsapp_on_ready(&mut self, cx: &mut Context<Self>) {
        if self.whatsapp_only_view() {
            self.ensure_wa_connected();
            self.apply_whatsapp_snapshot();
            let _ = self
                .requests
                .send(Request::WhatsApp(WaCommand::SyncSnapshot));
            cx.notify();
        }
    }

    pub(in crate::ui) fn whatsapp_channel_opened(&mut self, channel: Id) {
        if !is_wa_id(channel) || !self.whatsapp.enabled {
            return;
        }
        if let Some(chat) = self
            .whatsapp
            .chats
            .iter()
            .find(|c| c.channel_id == channel)
            .cloned()
        {
            if chat.joined != Some(false)
                && matches!(chat.kind, WaChatKind::Group | WaChatKind::CommunitySubgroup)
            {
                let _ = self
                    .requests
                    .send(Request::WhatsApp(WaCommand::FetchGroupMembers {
                        channel_id: channel,
                    }));
            }
            let image_key = match chat.kind {
                WaChatKind::Dm => format!("avatar:{}:wa", ids::user_id(&chat.jid)),
                WaChatKind::Community => format!("guild:{}", ids::community_guild_id(&chat.jid)),
                WaChatKind::Group | WaChatKind::CommunitySubgroup => format!("wa:group:{channel}"),
            };
            if !self.whatsapp.fetched_avatars.contains(&image_key) {
                self.whatsapp.fetched_avatars.insert(image_key.clone());
                let _ = self
                    .requests
                    .send(Request::WhatsApp(WaCommand::FetchAvatar {
                        jid: chat.jid,
                        is_community: chat.kind == WaChatKind::Community,
                        image_key,
                    }));
            }
        }
        self.sync_whatsapp_presence();
    }

    pub(in crate::ui) fn whatsapp_event(&mut self, event: WaEvent, cx: &mut Context<Self>) {
        if !self.whatsapp.enabled {
            return;
        }
        if !self.whatsapp_only_view()
            && !matches!(
                &event,
                WaEvent::Auth(_)
                    | WaEvent::Snapshot(_)
                    | WaEvent::NewMessage { .. }
                    | WaEvent::ChatRead { .. }
                    | WaEvent::SendResult { .. }
                    | WaEvent::JoinResult { .. }
                    | WaEvent::PollVoteResult { .. }
            )
        {
            return;
        }
        match event {
            WaEvent::Presence {
                channel_id,
                user_id,
                online,
            } => {
                let mut changed = false;
                if let Some(cid) = channel_id
                    && self.whatsapp.injected_dms.contains(&cid)
                {
                    if online {
                        changed |= self.whatsapp.online.insert(cid);
                    } else {
                        changed |= self.whatsapp.online.remove(&cid);
                        if self.whatsapp.typing.remove(&cid).is_some() {
                            changed = true;
                        }
                    }
                } else if !online {
                    let matching: Vec<Id> = self
                        .whatsapp
                        .dm_chats()
                        .filter(|c| ids::user_id(&c.jid) == user_id)
                        .map(|c| c.channel_id)
                        .collect();
                    for cid in matching {
                        changed |= self.whatsapp.online.remove(&cid);
                        if self.whatsapp.typing.remove(&cid).is_some() {
                            changed = true;
                        }
                    }
                }
                changed |= if online {
                    self.whatsapp.online_users.insert(user_id)
                } else {
                    self.whatsapp.online_users.remove(&user_id)
                };
                if !changed {
                    return;
                }
                self.stores.dispatch(
                    "PRESENCE_UPDATE",
                    &json!({
                        "user": { "id": user_id.to_string() },
                        "status": if online { "online" } else { "offline" },
                        "activities": [],
                    }),
                );
                if let (Some(gid), Some(cid)) = (self.guild, self.channel)
                    && is_wa_id(gid)
                    && let Some(idx) = self
                        .whatsapp
                        .chats
                        .iter()
                        .position(|c| c.channel_id == cid && c.participants.iter().any(|p| p.user_id == user_id))
                {
                    self.rebuild_wa_group_member_list_for_chat(gid, idx);
                }
                cx.notify();
            }
            WaEvent::Typing {
                channel_id,
                sender,
                name,
                activity,
            } => {
                if !self.whatsapp.injected_dms.contains(&channel_id)
                    && !self
                        .stores
                        .guild_of_channel(channel_id)
                        .is_some_and(|g| is_wa_id(g.id))
                {
                    return;
                }
                if let Some(action) = activity {
                    let group = matches!(ids::kind_of(channel_id), Some(ids::WaIdKind::GroupDm));
                    let label = if group {
                        format!("{name} is {action}")
                    } else {
                        action.to_owned()
                    };
                    let now = std::time::Instant::now();
                    self.whatsapp
                        .typing
                        .entry(channel_id)
                        .or_default()
                        .insert(sender, (now, label));
                    cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(std::time::Duration::from_secs(8))
                            .await;
                        let _ = this.update(cx, |this, cx| {
                            if let Some(users) = this.whatsapp.typing.get_mut(&channel_id)
                                && users.get(&sender).is_some_and(|(last, _)| *last == now)
                            {
                                users.remove(&sender);
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                } else if let Some(users) = self.whatsapp.typing.get_mut(&channel_id) {
                    users.remove(&sender);
                }
                cx.notify();
            }
            WaEvent::Auth(state) => {
                let connected = matches!(state, WaAuthState::Connected { .. });
                if let WaAuthState::Connected {
                    ref own_jid,
                    ref own_name,
                } = state
                {
                    self.whatsapp.set_account(own_jid.clone());
                    self.whatsapp.own_name = own_name.clone();
                }
                if matches!(state, WaAuthState::LoggedOut(_)) {
                    self.whatsapp.joins.clear();
                    self.whatsapp.set_account(String::new());
                    if self.whatsapp_only_view() {
                        self.add_server = None;
                    }
                    self.whatsapp.own_name.clear();
                    self.whatsapp.own_about.clear();
                    self.whatsapp.connect_requested = false;
                    self.whatsapp.fetched_avatars.clear();
                    self.whatsapp.missing_avatars.clear();
                    self.whatsapp.extra_open_dms.clear();
                    self.whatsapp.chats.clear();
                    self.whatsapp.last_wa_target = (None, None);
                    self.clear_whatsapp_from_stores();
                }
                if !connected {
                    self.whatsapp.joins.retain(|_, status| *status == JoinState::Pending);
                }
                self.whatsapp.auth = state;
                self.sync_whatsapp_presence();
                if connected {
                    let _ = self
                        .requests
                        .send(Request::WhatsApp(WaCommand::RefreshContacts));
                    // The worker already refreshes groups when the connection opens.
                }
                cx.notify();
            }
            WaEvent::Snapshot(WaSnapshot {
                chats,
                own_jid,
                own_name,
                own_about,
                aliases,
            }) => {
                let redirect = self.channel.and_then(|id| aliases.get(&id).copied());
                if let Some(id) = redirect {
                    self.whatsapp.extra_open_dms.insert(id);
                }
                if let Some(id) = self
                    .whatsapp
                    .last_wa_target
                    .1
                    .and_then(|id| aliases.get(&id).copied())
                {
                    self.whatsapp.last_wa_target.1 = Some(id);
                }
                for (old, new) in aliases {
                    if self.whatsapp.extra_open_dms.remove(&old) {
                        self.whatsapp.extra_open_dms.insert(new);
                    }
                }
                self.whatsapp.own_about = own_about;
                self.whatsapp.joins.retain(|channel, _| {
                    chats.iter().any(|c| c.channel_id == *channel && c.join_target().is_some())
                });
                self.whatsapp.chats = chats;
                self.whatsapp.set_account(own_jid);
                self.whatsapp.own_name = own_name;
                self.apply_whatsapp_snapshot();
                if let Some(id) = redirect
                    && self.whatsapp_only_view()
                {
                    self.select_home(Some(id));
                }
                cx.notify();
            }
            WaEvent::MessagesPage {
                channel_id,
                kind,
                messages,
                started_ms,
            } => {
                for message in &messages {
                    self.prepare_wa_group_author(message);
                }
                let items: Vec<Value> = messages
                    .iter()
                    .map(|m| self.whatsapp_message(m, None))
                    .collect();
                let page = Value::Array(items);
                match kind {
                    LoadKind::Initial => {
                        self.apply_update(
                            Update::Messages {
                                channel: channel_id,
                                page,
                                started_ms,
                            },
                            cx,
                        );
                    }
                    LoadKind::Before(before) => {
                        let spec = dc_state::message_window::FetchSpec {
                            channel: channel_id,
                            before: Some(before),
                            limit: messages.len().max(1) as u32,
                            started_ms,
                            ..dc_state::message_window::FetchSpec::default()
                        };
                        self.apply_update(Update::MessagesLoaded { spec, page }, cx);
                    }
                }
            }
            WaEvent::NewMessage { message, chat } => {
                if !self.whatsapp.enabled {
                    return;
                }
                if let Some(existing) = self.whatsapp.chats.iter_mut().find(|c| c.jid == chat.jid) {
                    *existing = chat.clone();
                } else {
                    self.whatsapp.chats.push(chat.clone());
                }
                if !self.whatsapp_only_view() {
                    let sender_id = ids::user_id(&message.sender_jid);
                    if !message.from_me
                        && !chat.archived
                        && self.wa_alert_allowed(chat.channel_id, Some(sender_id))
                    {
                        let sender = if !message.sender_name.trim().is_empty() {
                            message.sender_name.trim()
                        } else if !chat.name.trim().is_empty() {
                            chat.name.trim()
                        } else {
                            "WhatsApp"
                        };
                        let title = if chat.kind == WaChatKind::Dm {
                            sender.to_owned()
                        } else {
                            format!("\u{2068}{sender}\u{2069} (\u{2068}{}\u{2069})", chat.name)
                        };
                        let body = wa_notification_body(&message);
                        self.notify_wa_background(
                            chat.channel_id,
                            message.synthetic_id,
                            sender_id,
                            title,
                            body,
                            cx,
                        );
                    }
                    cx.notify();
                    return;
                }
                self.prepare_wa_group_author(&message);
                if let Some(users) = self.whatsapp.typing.get_mut(&chat.channel_id) {
                    users.remove(&ids::user_id(&message.sender_jid));
                }
                if chat.is_private_chat()
                    && !chat.archived
                    && self.whatsapp.custom_parent(&chat).is_none()
                {
                    let new_chat = !self.whatsapp.injected_dms.contains(&chat.channel_id);
                    self.ensure_chat_in_stores(&chat);
                    if new_chat {
                        self.sync_whatsapp_presence();
                    }
                }
                let json = self.whatsapp_message(&message, None);
                self.apply_update(
                    Update::Dispatch {
                        name: "MESSAGE_CREATE".to_owned(),
                        data: json,
                    },
                    cx,
                );
                self.apply_wa_read_position(
                    chat.channel_id,
                    chat.last_message_id,
                    chat.read_through,
                    chat.unread_count,
                    chat.is_private_chat(),
                    false,
                    false,
                );
            }
            WaEvent::ReactionsUpdated { channel_id, message_id, reactions } => {
                let summary = dc_whatsapp::model::reaction_summary(&reactions, Some(&self.whatsapp.own_jid));
                self.apply_update(Update::Dispatch {
                    name: "MESSAGE_UPDATE".to_owned(),
                    data: serde_json::json!({
                        "channel_id": channel_id.to_string(),
                        "id": message_id.to_string(),
                        "reactions": summary,
                    }),
                }, cx);
            }
            WaEvent::ReactionFailed => {
                if self.whatsapp_only_view() {
                    self.put_app_toast("Could not update WhatsApp reaction.".to_owned(), false, cx);
                }
            }
            WaEvent::PollVoteResult {
                channel_id,
                message_id,
                ok,
                error,
                message,
            } => {
                let key = format!("{}{channel_id}:{message_id}", super::poll::VOTE_KEY);
                let body = if ok {
                    json!({ "ok": true })
                } else {
                    json!({
                        "ok": false,
                        "body": { "message": error.unwrap_or_else(|| "Could not submit WhatsApp poll vote.".to_owned()) }
                    })
                };
                self.poll_vote_answered(&key, &body, cx);
                if ok
                    && let Some(msg) = message
                {
                    let payload = self.whatsapp_message(&msg, None);
                    self.apply_update(
                        Update::Dispatch {
                            name: "MESSAGE_UPDATE".to_owned(),
                            data: payload,
                        },
                        cx,
                    );
                }
            }
            WaEvent::PollCreateFailed(reason) => {
                if self.whatsapp_only_view() {
                    self.put_app_toast(reason, false, cx);
                }
            }
            WaEvent::MessageEdited(message) => {
                if !self.whatsapp.enabled {
                    return;
                }
                let json = self.whatsapp_message(&message, None);
                let key = (message.channel_id, message.synthetic_id);
                let download = self
                    .whatsapp
                    .document_requests
                    .contains_key(&key)
                    .then(|| dc_state::Attachment::from_value(&json["attachments"][0]))
                    .flatten()
                    .filter(|file| {
                        file.url.starts_with("wa://media/") && !file.url.ends_with("/preview")
                    });
                self.apply_update(
                    Update::Dispatch {
                        name: "MESSAGE_UPDATE".to_owned(),
                        data: json,
                    },
                    cx,
                );
                if let Some(file) = download {
                    self.whatsapp.document_requests.remove(&key);
                    self.download_attachment(&file, cx);
                }
            }
            WaEvent::MessageDeleted {
                channel_id,
                message_id,
            } => {
                self.whatsapp
                    .document_requests
                    .remove(&(channel_id, message_id));
                if !self.whatsapp.enabled {
                    return;
                }
                self.apply_update(
                    Update::Dispatch {
                        name: "MESSAGE_DELETE".to_owned(),
                        data: json!({
                            "id": message_id.to_string(),
                            "channel_id": channel_id.to_string(),
                        }),
                    },
                    cx,
                );
            }
            WaEvent::SendResult {
                channel_id,
                nonce,
                result,
            } => {
                let outcome = match result {
                    Ok(msg) => Outcome::Sent(self.whatsapp_message(&msg, Some(&nonce))),
                    Err(reason) => Outcome::Failed(Failure {
                        status: None,
                        code: None,
                        message: Some(reason),
                        retry_after: None,
                    }),
                };
                self.send_finished(channel_id, &nonce, outcome, cx);
            }
            WaEvent::ChatRead {
                channel_id,
                message_id,
                unread_count,
                manual,
            } => {
                let Some(chat) = self
                    .whatsapp
                    .chats
                    .iter_mut()
                    .find(|c| c.channel_id == channel_id)
                else {
                    return;
                };
                if manual
                    || message_id > chat.read_through
                    || (message_id == chat.read_through && unread_count != chat.unread_count)
                {
                    chat.read_through = message_id;
                    chat.unread_count = unread_count;
                    let latest = chat.last_message_id;
                    let is_private_chat = chat.is_private_chat();
                    if self.whatsapp_only_view() {
                        self.apply_wa_read_position(
                            channel_id,
                            latest,
                            message_id,
                            unread_count,
                            is_private_chat,
                            manual,
                            manual,
                        );
                    }
                    cx.notify();
                }
            }
            WaEvent::JoinResult { channel_id, result } => {
                match result {
                    dc_whatsapp::JoinResult::Joined => {
                        self.whatsapp.joins.remove(&channel_id);
                    }
                    dc_whatsapp::JoinResult::PendingApproval => {
                        self.whatsapp.joins.insert(channel_id, JoinState::Pending);
                    }
                    dc_whatsapp::JoinResult::Failed => {
                        self.whatsapp.joins.insert(channel_id, JoinState::Failed);
                    }
                }
                cx.notify();
            }
            WaEvent::GroupsSynced => {
                if let Some(channel) = self.channel {
                    self.whatsapp_channel_opened(channel);
                }
            }
            WaEvent::GroupMembers {
                admins_only,
                channel_id,
                is_community_channel,
                guild_id,
                participants,
            } => {
                if let Some(chat) = self.whatsapp.chats.iter_mut().find(|c| c.channel_id == channel_id) {
                    chat.admins_only = Some(admins_only);
                }
                let local = self
                    .stores
                    .guild_of_channel(channel_id)
                    .and_then(|g| self.whatsapp.custom_server(g.id))
                    .map(|s| s.id);
                self.apply_wa_group_members(
                    channel_id,
                    is_community_channel || local.is_some(),
                    local.or(guild_id),
                    &participants,
                    cx,
                );
            }
            WaEvent::AvatarUrl { .. } | WaEvent::AvatarBytes { .. } => {}
            WaEvent::AvatarMissing { synthetic_id, .. } => {
                self.whatsapp.missing_avatars.insert(synthetic_id);
                if matches!(ids::kind_of(synthetic_id), Some(ids::WaIdKind::User)) {
                    let fallback = if let Some(user) = self.stores.users.get_mut(&synthetic_id) {
                        user.avatar = None;
                        super::default_avatar_source(user)
                    } else {
                        super::default_avatar_source(&User {
                            id: synthetic_id,
                            ..User::default()
                        })
                    };
                    self.request_image(fallback.0, fallback.1);
                }
                if let Some(pc) = self
                    .stores
                    .private_channels
                    .iter_mut()
                    .find(|pc| pc.id == synthetic_id)
                    && pc.icon.as_deref() == Some("wa")
                {
                    pc.icon = None;
                }
                if let Some(guild) = self.stores.guilds.iter_mut().find(|g| g.id == synthetic_id)
                    && guild.icon.as_deref() == Some("wa")
                {
                    guild.icon = None;
                }
                cx.notify();
            }
        }
    }

    pub(in crate::ui) fn whatsapp_avatar_arrived(&mut self, key: &str) {
        if let Some(rest) = key.strip_prefix("avatar:")
            && let Some((id_str, tag)) = rest.split_once(':')
            && tag == "wa"
            && let Ok(uid) = id_str.parse::<Id>()
        {
            self.whatsapp.missing_avatars.remove(&uid);
            if let Some(user) = self.stores.users.get_mut(&uid) {
                user.avatar = Some("wa".to_owned());
            }
        } else if let Some(id_str) = key.strip_prefix("wa:group:")
            && let Ok(cid) = id_str.parse::<Id>()
        {
            self.whatsapp.missing_avatars.remove(&cid);
            if let Some(pc) = self
                .stores
                .private_channels
                .iter_mut()
                .find(|pc| pc.id == cid)
            {
                pc.icon = Some("wa".to_owned());
            }
        } else if let Some(id_str) = key.strip_prefix("guild:")
            && let Ok(gid) = id_str.parse::<Id>()
            && is_wa_id(gid)
        {
            self.whatsapp.missing_avatars.remove(&gid);
            if let Some(guild) = self.stores.guilds.iter_mut().find(|g| g.id == gid) {
                guild.icon = Some("wa".to_owned());
            }
        }
    }

    fn clear_whatsapp_from_stores(&mut self) {
        self.whatsapp.document_requests.clear();
        self.whatsapp.online.clear();
        self.whatsapp.online_users.clear();
        self.whatsapp.typing.clear();
        if !self.whatsapp.watching.is_empty() {
            self.whatsapp.watching.clear();
            let _ = self
                .requests
                .send(Request::WhatsApp(WaCommand::WatchPresence(Vec::new())));
        }
        let guilds: Vec<Id> = self.whatsapp.injected_guilds.drain().collect();
        for gid in guilds {
            self.stores
                .dispatch("GUILD_DELETE", &json!({"id": gid.to_string()}));
        }
        let dms: Vec<Id> = self.whatsapp.injected_dms.drain().collect();
        for cid in dms {
            self.stores
                .dispatch("CHANNEL_DELETE", &json!({"id": cid.to_string(), "type": 1}));
        }
        self.stores.private_channels.retain(|pc| !is_wa_id(pc.id));
        self.stores.users.retain(|id, _| !is_wa_id(*id));
        self.stores.read_states.states.retain(|id, _| !is_wa_id(*id));
        self.stores.read_states.latest.retain(|id, _| !is_wa_id(*id));
        self.stores.read_states.opened.retain(|id| !is_wa_id(*id));
        self.stores
            .read_states
            .ack_at_select
            .retain(|id, _| !is_wa_id(*id));
        if self.guild.is_some_and(is_wa_id) {
            self.guild = None;
        }
        if self.channel.is_some_and(is_wa_id) {
            self.channel = None;
        }
    }

    fn prepare_wa_group_author(&mut self, message: &dc_whatsapp::model::WaMessage) {
        if message.from_me
            || !message.chat_jid.ends_with("@g.us")
            || message.sender_jid.ends_with("@g.us")
        {
            return;
        }
        let uid = ids::user_id(&message.sender_jid);
        self.upsert_wa_user(uid, &message.sender_jid, &message.sender_name);
        if let Some(user) = self.stores.users.get(&uid) {
            let (key, url) = super::avatar_source(user);
            self.request_image(key, url);
        }
    }

    fn upsert_wa_user(&mut self, uid: Id, jid: &str, display_name: &str) {
        if uid == ids::user_id(&self.whatsapp.own_jid) {
            self.stores.users.insert(uid, self.whatsapp_account());
            return;
        }
        let missing = self.whatsapp.missing_avatars.contains(&uid);
        let avatar = (!missing).then(|| "wa".to_owned());
        self.stores.users.insert(
            uid,
            User {
                id: uid,
                username: phone_username(jid),
                global_name: Some(display_name.to_owned()),
                avatar,
                discriminator: "0".to_owned(),
                ..User::default()
            },
        );
    }

    fn ensure_chat_in_stores(&mut self, chat: &WaChat) {
        if !chat.is_private_chat() {
            return;
        }
        match chat.kind {
            WaChatKind::Dm => {
                let peer_uid = ids::user_id(&chat.jid);
                dedupe_dm(&mut self.stores.private_channels, chat.channel_id, peer_uid);
                self.upsert_wa_user(peer_uid, &chat.jid, &chat.name);
                let last_id = chat.last_message_id;
                if let Some(existing) = self
                    .stores
                    .private_channels
                    .iter_mut()
                    .find(|pc| pc.id == chat.channel_id)
                {
                    existing.last_message_id = existing.last_message_id.max(last_id);
                } else {
                    self.stores.private_channels.push(PrivateChannel {
                        id: chat.channel_id,
                        kind: 1,
                        recipients: vec![peer_uid],
                        last_message_id: last_id,
                        name: None,
                        icon: None,
                        application_id: None,
                        owner_id: None,
                        flags: 0,
                        message_request: false,
                        spam: false,
                        request_timestamp: None,
                        blocked_user_warning_dismissed: false,
                    });
                }
                self.whatsapp.injected_dms.insert(chat.channel_id);
            }
            WaChatKind::Group if chat.parent_jid.is_none() => {
                let mut recipients = Vec::new();
                let mut owner_id = None;
                for p in &chat.participants {
                    self.upsert_wa_user(p.user_id, &p.jid, &p.name);
                    if p.is_super_admin && owner_id.is_none() {
                        owner_id = Some(p.user_id);
                    }
                    recipients.push(p.user_id);
                }
                let icon = (!chat.no_avatar
                    && !self.whatsapp.missing_avatars.contains(&chat.channel_id))
                .then(|| "wa".to_owned());
                if let Some(existing) = self
                    .stores
                    .private_channels
                    .iter_mut()
                    .find(|pc| pc.id == chat.channel_id)
                {
                    existing.name = Some(chat.name.clone());
                    existing.icon = icon;
                    existing.last_message_id = existing.last_message_id.max(chat.last_message_id);
                    if !recipients.is_empty() {
                        existing.recipients = recipients;
                    }
                    if owner_id.is_some() {
                        existing.owner_id = owner_id;
                    }
                } else {
                    self.stores.private_channels.push(PrivateChannel {
                        id: chat.channel_id,
                        kind: 3,
                        recipients,
                        last_message_id: chat.last_message_id,
                        name: Some(chat.name.clone()),
                        icon,
                        application_id: None,
                        owner_id,
                        flags: 0,
                        message_request: false,
                        spam: false,
                        request_timestamp: None,
                        blocked_user_warning_dismissed: false,
                    });
                }
                self.whatsapp.injected_dms.insert(chat.channel_id);
            }
            _ => {}
        }
    }

    // A WhatsApp read update is already confirmed. Never send it back as a Discord ack.
    #[allow(clippy::too_many_arguments)]
    fn apply_wa_read_position(
        &mut self,
        channel: Id,
        latest: Id,
        through: Id,
        unread_count: u32,
        is_private_chat: bool,
        allow_rewind: bool,
        manual: bool,
    ) {
        if latest == 0 {
            return;
        }
        let reads = &mut self.stores.read_states;
        reads.latest.insert(channel, latest);
        let before = reads.states.get(&channel).copied();
        if !allow_rewind && before.is_some_and(|state| state.acked > through) {
            return;
        }
        let unread = unread_count > 0 && through < latest;
        let mention_count = if is_private_chat && unread {
            u64::from(unread_count)
        } else {
            0
        };
        let keep_manual = manual || (unread && before.is_some_and(|state| state.manual));
        let desired = dc_state::read_state::ReadState {
            acked: through,
            mention_count,
            low_importance: false,
            manual: keep_manual,
        };
        if before != Some(desired) {
            if through > 0 && !keep_manual {
                reads.opened.insert(channel);
            }
            reads.states.insert(channel, desired);
            if !keep_manual && through >= latest {
                super::plugin_hooks::unread_count_badge::on_local_ack(channel, through);
            }
            self.data_revision += 1;
        }
        if self.channel == Some(channel) {
            if !unread && through >= latest {
                self.unread_from = None;
                self.unread_stale = false;
                self.keys.pending_live_read = None;
                self.keys.read_waits_at = None;
            } else if manual {
                self.unread_from = Some((channel, through));
                self.unread_stale = false;
                self.keys.pending_live_read = None;
                self.keys.read_waits_at = None;
            } else if self
                .unread_from
                .is_some_and(|(id, ack)| id == channel && ack < through)
            {
                self.unread_from = Some((channel, through));
            }
        }
    }

    pub(super) fn apply_whatsapp_snapshot(&mut self) {
        super::set_whatsapp_accent(self.whatsapp_only_view());
        if !self.whatsapp_only_view() {
            self.clear_whatsapp_from_stores();
            return;
        };

        let account = self.whatsapp_account();
        self.stores.users.insert(account.id, account);
        let mut keep_dms = HashSet::new();
        let mut local_channels: HashMap<Id, Vec<WaChat>> = HashMap::new();
        for chat in self.whatsapp.chats.clone() {
            if let Some(parent) = self.whatsapp.custom_parent(&chat) {
                local_channels.entry(parent).or_default().push(chat);
                continue;
            }
            if !chat.is_private_chat() {
                continue;
            }
            let opened = self.whatsapp.extra_open_dms.contains(&chat.channel_id)
                || self.channel == Some(chat.channel_id);
            let active = !chat.archived
                && (chat.kind == WaChatKind::Group
                    || chat.pinned
                    || chat.unread_count > 0
                    || chat.last_message_ts_ms > 0
                    || chat.last_message_id != 0);
            if !active && !opened {
                continue;
            }
            if chat.no_avatar {
                self.whatsapp
                    .missing_avatars
                    .insert(if chat.kind == WaChatKind::Dm {
                        ids::user_id(&chat.jid)
                    } else {
                        chat.channel_id
                    });
            }
            keep_dms.insert(chat.channel_id);
            self.ensure_chat_in_stores(&chat);
        }

        // A live message can precede the snapshot that identifies its community.
        self.stores
            .private_channels
            .retain(|pc| !is_wa_id(pc.id) || keep_dms.contains(&pc.id));
        self.whatsapp.injected_dms = keep_dms;
        self.sync_whatsapp_presence();

        // Map WhatsApp Communities onto the server rail as Guilds.
        let mut keep_guilds: HashSet<Id> = HashSet::new();
        {
            let mut subgroups_by_parent: HashMap<String, Vec<WaChat>> = HashMap::new();
            for chat in &self.whatsapp.chats {
                if let Some(ref parent) = chat.parent_jid
                    && matches!(chat.kind, WaChatKind::CommunitySubgroup | WaChatKind::Group)
                {
                    subgroups_by_parent
                        .entry(parent.clone())
                        .or_default()
                        .push(chat.clone());
                }
            }

            let me = self.whatsapp_account();
            let me_id_str = me.id.to_string();

            let mut servers = Vec::new();
            for comm in &self.whatsapp.chats {
                if comm.kind != WaChatKind::Community {
                    continue;
                }
                let guild_id = ids::community_guild_id(&comm.jid);
                if comm.no_avatar {
                    self.whatsapp.missing_avatars.insert(guild_id);
                }
                let channels = subgroups_by_parent.remove(&comm.jid).unwrap_or_default();
                let icon = !comm.no_avatar && !self.whatsapp.missing_avatars.contains(&guild_id);
                servers.push((guild_id, &comm.name, icon, channels));
            }
            for server in &self.whatsapp.servers {
                if let Some(channels) = local_channels.remove(&server.id) {
                    servers.push((server.id, &server.name, false, channels));
                }
            }
            for (guild_id, name, icon, mut channels) in servers {
                keep_guilds.insert(guild_id);
                channels.sort_by(|a, b| {
                    b.is_announcement
                        .cmp(&a.is_announcement)
                        .then_with(|| a.name.cmp(&b.name))
                });
                let channels_json: Vec<Value> = channels
                    .iter()
                    .enumerate()
                    .map(|(idx, sg)| {
                        json!({
                            "id": sg.channel_id.to_string(),
                            "type": if sg.is_announcement { 5 } else { 0 },
                            "name": sg.name,
                            "position": idx as i64,
                            "last_message_id": (sg.last_message_id > 0).then(|| sg.last_message_id.to_string()),
                        })
                    })
                    .collect();

                let icon_val = icon.then_some("wa");
                let guild_json = json!({
                    "id": guild_id.to_string(),
                    "properties": {
                        "name": name,
                        "default_message_notifications": 0,
                        "owner_id": me_id_str,
                        "icon": icon_val,
                    },
                    "roles": [{
                        "id": guild_id.to_string(),
                        "name": "@everyone",
                        "permissions": "68672"
                    }],
                    "channels": channels_json,
                    "members": [{
                        "user": {
                            "id": me_id_str,
                            "username": me.username,
                            "global_name": me.global_name,
                            "avatar": me.avatar
                        },
                        "roles": []
                    }]
                });
                self.stores.dispatch("GUILD_CREATE", &guild_json);
                self.whatsapp.injected_guilds.insert(guild_id);
            }
        }

        let drop_guilds: Vec<Id> = self
            .whatsapp
            .injected_guilds
            .difference(&keep_guilds)
            .copied()
            .collect();
        for gid in drop_guilds {
            self.whatsapp.injected_guilds.remove(&gid);
            self.stores
                .dispatch("GUILD_DELETE", &json!({"id": gid.to_string()}));
        }
        for i in 0..self.whatsapp.chats.len() {
            let chat = &self.whatsapp.chats[i];
            self.apply_wa_read_position(
                chat.channel_id,
                chat.last_message_id,
                chat.read_through,
                chat.unread_count,
                chat.is_private_chat(),
                false,
                false,
            );
        }
    }

    fn apply_wa_group_members(
        &mut self,
        channel_id: Id,
        is_community_channel: bool,
        guild_id: Option<Id>,
        participants: &[WaParticipant],
        cx: &mut Context<Self>,
    ) {
        let mut recipient_ids = Vec::with_capacity(participants.len());
        let mut owner_id = None;
        for p in participants {
            self.upsert_wa_user(p.user_id, &p.jid, &p.name);
            if p.is_super_admin && owner_id.is_none() {
                owner_id = Some(p.user_id);
            }
            recipient_ids.push(p.user_id);
        }

        if let Some(chat) = self
            .whatsapp
            .chats
            .iter_mut()
            .find(|c| c.channel_id == channel_id)
        {
            chat.participants = participants.to_vec();
        }

        if !is_community_channel {
            if let Some(dm) = self
                .stores
                .private_channels
                .iter_mut()
                .find(|pc| pc.id == channel_id)
            {
                dm.recipients = recipient_ids;
                if owner_id.is_some() {
                    dm.owner_id = owner_id;
                }
            }
        } else if let Some(gid) = guild_id
            && self.channel == Some(channel_id)
            && self.guild == Some(gid)
        {
            if let Some(idx) = self
                .whatsapp
                .chats
                .iter()
                .position(|c| c.channel_id == channel_id)
            {
                self.rebuild_wa_group_member_list_for_chat(gid, idx);
            } else {
                self.dispatch_wa_member_list(gid, participants);
            }
        }
        if self.channel == Some(channel_id) {
            self.sync_whatsapp_presence();
        }
        cx.notify();
    }

    fn rebuild_wa_group_member_list_for_chat(&mut self, gid: Id, chat_idx: usize) {
        let Some(chat) = self.whatsapp.chats.get(chat_idx) else {
            return;
        };
        let wa_only = self.whatsapp_only_view();
        let own_id =
            (!self.whatsapp.own_jid.is_empty()).then(|| ids::user_id(&self.whatsapp.own_jid));
        let online_users = &self.whatsapp.online_users;
        let missing_avatars = &self.whatsapp.missing_avatars;
        let payload = build_wa_member_list_payload(gid, &chat.participants, missing_avatars, |id| {
            wa_only && (own_id == Some(id) || online_users.contains(&id))
        });
        if let Some(payload) = payload {
            self.stores.dispatch("GUILD_MEMBER_LIST_UPDATE", &payload);
        }
    }

    fn dispatch_wa_member_list(&mut self, gid: Id, participants: &[WaParticipant]) {
        let wa_only = self.whatsapp_only_view();
        let own_id =
            (!self.whatsapp.own_jid.is_empty()).then(|| ids::user_id(&self.whatsapp.own_jid));
        let online_users = &self.whatsapp.online_users;
        let missing_avatars = &self.whatsapp.missing_avatars;
        let payload = build_wa_member_list_payload(gid, participants, missing_avatars, |id| {
            wa_only && (own_id == Some(id) || online_users.contains(&id))
        });
        if let Some(payload) = payload {
            self.stores.dispatch("GUILD_MEMBER_LIST_UPDATE", &payload);
        }
    }

    fn sync_whatsapp_presence(&mut self) {
        // Cap per-group presence subscriptions so opening a large community does not spam WhatsApp.
        const MAX_GROUP_PRESENCE_PEERS: usize = 64;
        let connected = self.whatsapp_only_view()
            && matches!(self.whatsapp.auth, WaAuthState::Connected { .. });
        let mut peers: Vec<_> = if connected {
            let mut list: Vec<_> = self
                .whatsapp
                .chats
                .iter()
                .filter(|c| {
                    c.kind == WaChatKind::Dm
                        && c.jid != self.whatsapp.own_jid
                        && self.whatsapp.injected_dms.contains(&c.channel_id)
                })
                .map(|c| c.jid.clone())
                .collect();
            if let Some(open_channel) = self.channel
                && is_wa_id(open_channel)
                && let Some(chat) = self
                    .whatsapp
                    .chats
                    .iter()
                    .find(|c| c.channel_id == open_channel)
                && matches!(chat.kind, WaChatKind::Group | WaChatKind::CommunitySubgroup)
            {
                let mut participants: Vec<_> = chat
                    .participants
                    .iter()
                    .filter(|p| !p.jid.is_empty() && p.jid != self.whatsapp.own_jid)
                    .collect();
                participants.sort_by_key(|p| !(p.is_admin || p.is_super_admin));
                for p in participants.into_iter().take(MAX_GROUP_PRESENCE_PEERS) {
                    list.push(p.jid.clone());
                }
            }
            list
        } else {
            self.whatsapp.online.clear();
            self.whatsapp.online_users.clear();
            self.whatsapp.typing.clear();
            Vec::new()
        };
        // Chats reorder on every message. Resubscribe only when membership changes.
        peers.sort_unstable();
        peers.dedup();
        if peers != self.whatsapp.watching {
            // Unsubscribed peers stop sending Unavailable updates, so drop their stale online state.
            let watched_users: HashSet<Id> = peers.iter().map(|jid| ids::user_id(jid)).collect();
            let watched_dms: HashSet<Id> = peers.iter().map(|jid| ids::dm_channel_id(jid)).collect();
            self.whatsapp.online_users.retain(|uid| watched_users.contains(uid));
            self.whatsapp.online.retain(|cid| watched_dms.contains(cid));
            self.whatsapp.watching = peers.clone();
            let _ = self
                .requests
                .send(Request::WhatsApp(WaCommand::WatchPresence(peers)));
        }
    }

    pub(super) fn wa_typing_label(&self, channel: Id) -> Option<&str> {
        if !self.whatsapp_only_view() {
            return None;
        }
        self.whatsapp
            .typing
            .get(&channel)?
            .values()
            .max_by_key(|(at, _)| *at)
            .map(|(_, name)| name.as_str())
    }

    pub(super) fn wa_online(&self, channel: Id) -> bool {
        self.whatsapp_only_view() && self.whatsapp.online.contains(&channel)
    }

    pub(super) fn wa_user_online(&self, user: Id) -> bool {
        if !self.whatsapp_only_view() {
            return false;
        }
        if !self.whatsapp.own_jid.is_empty() && user == ids::user_id(&self.whatsapp.own_jid) {
            return true;
        }
        self.whatsapp.online_users.contains(&user)
    }

    pub(in crate::ui) fn open_whatsapp_dm_user(&mut self, user_id: Id, cx: &mut Context<Self>) {
        let channel = self
            .whatsapp
            .dm_chats()
            .find(|chat| ids::user_id(&chat.jid) == user_id)
            .map(|c| c.channel_id);
        if self.whatsapp_only_view()
            && let Some(chat) = channel
        {
            self.select_home(Some(chat));
            cx.notify();
        }
    }

    pub(in crate::ui) fn whatsapp_people_rows(&self, query: &str) -> (String, Vec<(&User, u64)>) {
        let q = query.trim().to_lowercase();
        let digits: String = if q.chars().any(char::is_alphabetic) {
            String::new()
        } else {
            q.chars().filter(char::is_ascii_digit).collect()
        };
        let rows: Vec<_> = self
            .whatsapp
            .dm_chats()
            .filter_map(|chat| self.stores.users.get(&ids::user_id(&chat.jid)))
            .filter(|user| {
                q.is_empty()
                    || user.display_name().to_lowercase().contains(&q)
                    || (!digits.is_empty() && user.username.contains(&digits))
            })
            .map(|user| (user, RELATIONSHIP_WHATSAPP))
            .collect();
        (format!("DIRECT MESSAGES — {}", rows.len()), rows)
    }

    fn ensure_pair_phone_editor(&mut self, cx: &mut Context<Self>) -> Entity<Editor> {
        if let Some(ref editor) = self.whatsapp.pair_phone {
            return editor.clone();
        }
        let editor = cx.new(|cx| {
            let mut ed = Editor::new(editor_style(), cx);
            ed.set_scrolling_single_line();
            ed.set_placeholder_message("Phone with country code (e.g. 15551234567)");
            ed
        });
        let sub = cx.subscribe(&editor, |this, ed, event: &EditorEvent, cx| {
            if let EditorEvent::Submit(text) = event {
                let phone = text.trim().to_owned();
                ed.update(cx, |ed, _| ed.set_text(&phone));
                if !phone.is_empty() {
                    let _ = this
                        .requests
                        .send(Request::WhatsApp(WaCommand::RequestPairCode { phone }));
                }
            }
        });
        self.whatsapp.pair_phone = Some(editor.clone());
        self.whatsapp._pair_sub = Some(sub);
        editor
    }

    pub(in crate::ui) fn whatsapp_status_banner(
        &mut self,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_wa_connected();
        let auth = self.whatsapp.auth.clone();
        let connected = matches!(auth, WaAuthState::Connected { .. });
        let phone_editor = (!connected).then(|| self.ensure_pair_phone_editor(cx));

        let button = |id: &'static str, label: &'static str, primary: bool| {
            div()
                .id(SharedString::from(id))
                .h(px(32.))
                .px(px(12.))
                .rounded(px(super::theme_radii().sm_or(6.)))
                .cursor_pointer()
                .flex()
                .items_center()
                .text_size(px(13.))
                .font_weight(FontWeight(500.))
                .when(primary, |d| {
                    d.bg(color("--control-primary-background-default"))
                        .text_color(color("--white"))
                        .hover(|s| s.bg(color("--control-primary-background-hover")))
                })
                .when(!primary, |d| {
                    d.border_1()
                        .border_color(color("--border-subtle"))
                        .bg(color("--background-base-lower"))
                        .text_color(color("--text-default"))
                        .hover(|s| s.bg(color("--background-mod-subtle")))
                })
                .child(label)
        };

        let status_line = match &auth {
            WaAuthState::Disconnected => "WhatsApp disconnected".to_owned(),
            WaAuthState::Connecting => "Connecting to WhatsApp Multi-Device…".to_owned(),
            WaAuthState::QrCode(_) => {
                "Scan with WhatsApp → Linked Devices → Link a Device".to_owned()
            }
            WaAuthState::PairCode(code) => format!("Enter pair code on your phone: {code}"),
            WaAuthState::PairError(err) => format!("Pairing error: {err}"),
            WaAuthState::Connected { own_name, own_jid } => {
                let who = if own_name.trim().is_empty() {
                    own_jid.as_str()
                } else {
                    own_name.as_str()
                };
                format!(
                    "Connected as {who} ({} chats synced)",
                    self.whatsapp.chats.len()
                )
            }
            WaAuthState::LoggedOut(reason) => format!("Logged out ({reason})"),
        };

        let qr_element = match &auth {
            WaAuthState::QrCode(payload) => super::login::qr_code_card(payload, 176., 8., 6.),
            _ => None,
        };

        div()
            .flex_none()
            .when(!self.whatsapp_settings_open(), |banner| banner.mx(px(24.)).mt(px(14.)))
            .p(px(14.))
            .rounded(px(super::theme_radii().sm_or(8.)))
            .border_1()
            .border_color(color("--border-subtle"))
            .bg(super::settings::client_theme::solid("--background-base-lower"))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(icon("chat_bubble", 16., "--text-strong"))
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight(600.))
                                    .text_color(color("--text-strong"))
                                    .child(status_line),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .when(connected, |row| {
                                row.child(
                                    button("wa-sync", "Sync", false).on_click(cx.listener(
                                        |this, _, _, _| {
                                            let _=this.requests.send(Request::WhatsApp(WaCommand::RefreshContacts));
                                            let _ = this.requests.send(Request::WhatsApp(
                                                WaCommand::SyncSnapshot,
                                            ));
                                        },
                                    )),
                                )
                                .child(
                                    button("wa-logout", "Log Out", false).on_click(cx.listener(
                                        |this, _, _, cx| {
                                            let _ = this
                                                .requests
                                                .send(Request::WhatsApp(WaCommand::Logout));
                                            this.whatsapp.chats.clear();
                                            this.apply_whatsapp_snapshot();
                                            cx.notify();
                                        },
                                    )),
                                )
                            })
                            .when(!connected, |row| {
                                row.child(
                                    button("wa-connect", "Reconnect", true).on_click(cx.listener(
                                        |this, _, _, cx| {
                                            let _=this.requests.send(Request::WhatsApp(WaCommand::Disconnect));
                                            this.whatsapp.connect_requested = false;
                                            this.ensure_wa_connected();
                                            cx.notify();
                                        },
                                    )),
                                )
                            }),
                    ),
            )
            .children(qr_element.map(|qr| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(16.))
                    .child(qr)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight(600.))
                                    .text_color(color("--text-strong"))
                                    .child("Link your WhatsApp account"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(color("--text-muted"))
                                    .child("1. Open WhatsApp on your phone\n2. Tap Linked Devices → Link a Device\n3. Scan this QR code (or enter your phone number below)"),
                            ),
                    )
            }))
            .children(phone_editor.map(|editor| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .h(px(34.))
                            .px(px(10.))
                            .rounded(px(super::theme_radii().sm_or(6.)))
                            .border_1()
                            .border_color(color("--input-border-default"))
                            .bg(color("--input-background-default"))
                            .flex()
                            .items_center()
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                Editor::focus_on_padding(&editor, cx),
                            )
                            .child(editor.clone()),
                    )
                    .child(
                        button("wa-pair-code", "Get Pair Code", false).on_click(cx.listener(
                            move |this, _, _, cx| {
                                let phone = editor.read(cx).text().trim().to_owned();
                                if !phone.is_empty() {
                                    let _ = this.requests.send(Request::WhatsApp(
                                        WaCommand::RequestPairCode { phone },
                                    ));
                                }
                            },
                        )),
                    )
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whatsapp_profile_routes_self_and_peers_without_replacing_discord() {
        let mut state = WhatsAppUiState {
            own_jid: "15551231234@s.whatsapp.net".into(),
            enabled: true,
            mode: WaViewMode::WhatsApp,
            ..Default::default()
        };
        let own = ids::user_id(&state.own_jid);
        let peer = ids::user_id("456@lid");
        assert_eq!(state.profile_target(42, Some(42)), Some(own));
        assert_eq!(state.profile_target(own, Some(42)), Some(own));
        assert_eq!(state.profile_target(peer, Some(42)), Some(peer));
        assert_eq!(state.profile_target(43, Some(42)), None);
        state.mode = WaViewMode::Discord;
        assert_eq!(state.profile_target(42, Some(42)), None);
        state.mode = WaViewMode::WhatsApp;
        state.enabled = false;
        assert_eq!(state.profile_target(42, Some(42)), None);
    }

    #[test]
    fn cached_whatsapp_author_uses_discord_default_only_while_photo_is_missing() {
        let mut state = WhatsAppUiState::default();
        let mut user = User {
            id: ids::user_id("123@lid"),
            avatar: Some("wa".into()),
            ..User::default()
        };
        assert_eq!(state.avatar_fallback(&user), None);
        state.missing_avatars.insert(user.id);
        let fallback = state.avatar_fallback(&user).unwrap();
        user.avatar = None;
        assert_eq!(fallback, super::super::default_avatar_source(&user));
        assert!(fallback.0.starts_with("avatar:default:"));
        user.avatar = Some("wa".into());
        state.missing_avatars.remove(&user.id);
        assert_eq!(state.avatar_fallback(&user), None);
    }

    #[test]
    fn snapshot_keeps_one_dm_and_leaves_discord_and_groups_alone() {
        let peer = ids::user_id("123@s.whatsapp.net");
        let channel = ids::dm_channel_id("123@s.whatsapp.net");
        let old = ids::dm_channel_id("789@lid");
        let group = ids::group_dm_channel_id("456@g.us");
        let row = |id, kind| PrivateChannel {
            id,
            kind,
            recipients: vec![peer],
            last_message_id: 1,
            name: None,
            icon: None,
            application_id: None,
            owner_id: None,
            flags: 0,
            message_request: false,
            spam: false,
            request_timestamp: None,
            blocked_user_warning_dismissed: false,
        };
        let mut channels = vec![
            row(12, 1),
            row(old, 1),
            row(channel, 1),
            row(group, 3),
            row(channel, 1),
        ];
        dedupe_dm(&mut channels, channel, peer);
        assert_eq!(
            channels.iter().map(|pc| pc.id).collect::<Vec<_>>(),
            vec![12, channel, group]
        );
    }
}


#[cfg(all(test, feature = "capture"))]
#[test]
fn wa_group_members_track_online_users_and_split_online_offline() {
    let mut app = gpui::TestAppContext::single();
    let (requests, _rx) = crate::net::request_channel();
    let (updates, _) = tokio::sync::mpsc::unbounded_channel();
    let (root, cx) = app.add_window_view(|_, cx| Root::new(requests, updates, cx));
    let gid = ids::community_guild_id("120363000@g.us");
    let cid = ids::community_channel_id("120363001@g.us");
    let admin = WaParticipant {
        jid: "111@s.whatsapp.net".into(),
        user_id: ids::user_id("111@s.whatsapp.net"),
        name: "Admin".into(),
        is_admin: true,
        is_super_admin: false,
    };
    let peer = WaParticipant {
        jid: "222@s.whatsapp.net".into(),
        user_id: ids::user_id("222@s.whatsapp.net"),
        name: "Peer".into(),
        is_admin: false,
        is_super_admin: false,
    };
    root.update(cx, |root, cx| {
        root.whatsapp.enabled = true;
        root.whatsapp.mode = WaViewMode::WhatsApp;
        root.whatsapp.auth = WaAuthState::Connected {
            own_jid: "999@s.whatsapp.net".into(),
            own_name: "Me".into(),
        };
        root.whatsapp.own_jid = "999@s.whatsapp.net".into();
        let me = WaParticipant {
            jid: "999@s.whatsapp.net".into(),
            user_id: ids::user_id("999@s.whatsapp.net"),
            name: "Me".into(),
            is_admin: false,
            is_super_admin: false,
        };
        root.guild = Some(gid);
        root.channel = Some(cid);
        root.whatsapp.chats.push(WaChat {
            jid: "120363001@g.us".into(),
            channel_id: cid,
            kind: WaChatKind::CommunitySubgroup,
            name: "General".into(),
            parent_jid: Some("120363000@g.us".into()),
            is_announcement: false,
            joined: Some(true),
            admins_only: Some(false),
            pinned: false,
            archived: false,
            unread_count: 0,
            read_through: 0,
            last_message_ts_ms: 0,
            last_message_id: 0,
            participants: vec![me.clone(), admin.clone(), peer.clone()],
            no_avatar: false,
        });
        assert!(root.wa_user_online(me.user_id));
        root.sync_whatsapp_presence();
        root.rebuild_wa_group_member_list_for_chat(gid, 0);
        let list = root
            .stores
            .member_lists
            .list(gid, "everyone")
            .expect("member list");
        assert_eq!(
            list.groups,
            vec![
                ("admins".to_owned(), 1),
                ("online".to_owned(), 1),
                ("offline".to_owned(), 1),
            ]
        );
        root.whatsapp_event(
            WaEvent::Presence {
                channel_id: None,
                user_id: peer.user_id,
                online: true,
            },
            cx,
        );
        // Duplicate Available update is a no-op.
        root.whatsapp_event(
            WaEvent::Presence {
                channel_id: None,
                user_id: peer.user_id,
                online: true,
            },
            cx,
        );
        assert!(root.wa_user_online(peer.user_id));
        assert_eq!(root.stores.status(peer.user_id), "online");
        let list = root
            .stores
            .member_lists
            .list(gid, "everyone")
            .expect("member list");
        assert_eq!(
            list.groups,
            vec![("admins".to_owned(), 1), ("online".to_owned(), 2)]
        );
        // Unavailable with channel_id: None also clears DM online state when a DM exists.
        let dm_cid = ids::dm_channel_id(&peer.jid);
        root.whatsapp.chats.push(WaChat {
            jid: peer.jid.clone(),
            channel_id: dm_cid,
            kind: WaChatKind::Dm,
            name: "Peer".into(),
            parent_jid: None,
            is_announcement: false,
            joined: None,
            admins_only: None,
            pinned: false,
            archived: false,
            unread_count: 0,
            read_through: 0,
            last_message_ts_ms: 1,
            last_message_id: 1,
            participants: Vec::new(),
            no_avatar: false,
        });
        root.whatsapp.injected_dms.insert(dm_cid);
        root.whatsapp.online.insert(dm_cid);
        root.whatsapp_event(
            WaEvent::Presence {
                channel_id: None,
                user_id: peer.user_id,
                online: false,
            },
            cx,
        );
        assert!(!root.wa_user_online(peer.user_id));
        assert!(!root.wa_online(dm_cid));
        // Re-mark online so the channel-switch cleanup check below still exercises peer pruning.
        root.whatsapp_event(
            WaEvent::Presence {
                channel_id: Some(dm_cid),
                user_id: peer.user_id,
                online: true,
            },
            cx,
        );
        assert!(root.wa_user_online(peer.user_id));
        assert!(root.wa_online(dm_cid));
        // Switching away unsubscribes peers not in DMs and clears stale online status.
        root.whatsapp.injected_dms.remove(&dm_cid);
        root.channel = None;
        root.sync_whatsapp_presence();
        assert!(!root.wa_user_online(peer.user_id));
        assert!(!root.wa_online(dm_cid));
        assert!(root.wa_user_online(me.user_id));
    });
}

#[cfg(all(test, feature = "capture"))]
#[test]
fn wa_unread_tracks_dm_counts_background_messages_and_manual_rewind() {
    let mut app = gpui::TestAppContext::single();
    let (requests, _rx) = crate::net::request_channel();
    let (updates, _) = tokio::sync::mpsc::unbounded_channel();
    let (root, cx) = app.add_window_view(|_, cx| Root::new(requests, updates, cx));
    let dm_jid = "5550001111@s.whatsapp.net";
    let dm_id = ids::dm_channel_id(dm_jid);
    let msg1 = ids::message_id(dm_jid, "m1", 1_700_000_001_000);
    let msg2 = ids::message_id(dm_jid, "m2", 1_700_000_002_000);
    let dm_chat = WaChat {
        jid: dm_jid.into(),
        channel_id: dm_id,
        kind: WaChatKind::Dm,
        name: "Alice".into(),
        parent_jid: None,
        is_announcement: false,
        joined: None,
        admins_only: None,
        pinned: false,
        archived: false,
        unread_count: 2,
        read_through: 0,
        last_message_ts_ms: 1_700_000_002_000,
        last_message_id: msg2,
        participants: Vec::new(),
        no_avatar: false,
    };
    root.update(cx, |root, cx| {
        root.whatsapp.enabled = true;
        root.whatsapp.mode = WaViewMode::WhatsApp;
        root.whatsapp.own_jid = "999@s.whatsapp.net".into();
        root.whatsapp.chats.push(dm_chat.clone());
        root.apply_whatsapp_snapshot();
        assert!(root.stores.is_unread(dm_id));
        assert_eq!(root.stores.read_states.mentions(dm_id), 2);
        assert_eq!(root.whatsapp_switch_badge(), SwitchBadge::Red(2));
        assert_eq!(
            dc_state::private_channels::unread_channels(&root.stores)
                .iter()
                .map(|c| c.id)
                .collect::<Vec<_>>(),
            vec![dm_id]
        );

        // Read through msg2 clears pill, badge, and unread flag.
        root.whatsapp_event(
            WaEvent::ChatRead {
                channel_id: dm_id,
                message_id: msg2,
                unread_count: 0,
                manual: false,
            },
            cx,
        );
        assert!(!root.stores.is_unread(dm_id));
        assert_eq!(root.stores.read_states.mentions(dm_id), 0);
        assert_eq!(root.whatsapp_switch_badge(), SwitchBadge::None);

        // Manual mark-unread rewinds even past the previous ack.
        root.whatsapp_event(
            WaEvent::ChatRead {
                channel_id: dm_id,
                message_id: msg1,
                unread_count: 1,
                manual: true,
            },
            cx,
        );
        assert!(root.stores.is_unread(dm_id));
        assert_eq!(root.stores.read_states.mentions(dm_id), 1);
        assert!(root.stores.read_states.states[&dm_id].manual);

        // Switching to Discord clears WA read states from Discord stores while keeping the toggle badge count.
        root.set_whatsapp_view_mode(WaViewMode::Discord, cx);
        assert!(!root.stores.read_states.states.contains_key(&dm_id));
        assert_eq!(root.whatsapp_switch_badge(), SwitchBadge::Red(1));

        // Incoming message while in Discord view updates WhatsApp unread state without leaking into Discord stores.
        let mut updated_chat = dm_chat.clone();
        let msg3 = ids::message_id(dm_jid, "m3", 1_700_000_003_000);
        updated_chat.read_through = msg1;
        updated_chat.last_message_id = msg3;
        updated_chat.unread_count = 2;
        root.whatsapp_event(
            WaEvent::NewMessage {
                chat: updated_chat,
                message: dc_whatsapp::WaMessage {
                    preview: None,
                    media: None,
                    poll: None,
                    wa_id: "m3".into(),
                    synthetic_id: msg3,
                    chat_jid: dm_jid.into(),
                    channel_id: dm_id,
                    sender_jid: dm_jid.into(),
                    sender_name: "Alice".into(),
                    from_me: false,
                    timestamp_ms: 1_700_000_003_000,
                    content: "ping".into(),
                    edited: false,
                    edited_at_ms: None,
                    reply_to_wa_id: None,
                    reply_to_synthetic_id: None,
                    reactions: Vec::new(),
                },
            },
            cx,
        );
        assert!(!root.stores.read_states.states.contains_key(&dm_id));
        assert_eq!(root.whatsapp.chats[0].unread_count, 2);
        root.set_whatsapp_view_mode(WaViewMode::WhatsApp, cx);
        assert_eq!(root.stores.read_states.mentions(dm_id), 2);
        root.set_whatsapp_view_mode(WaViewMode::Discord, cx);
    });
}

#[cfg(all(test, feature = "capture"))]
#[test]
fn switch_badges_cover_red_muted_dot_and_background_wa_notifications() {
    let mut app = gpui::TestAppContext::single();
    let (requests, _rx) = crate::net::request_channel();
    let (updates, _) = tokio::sync::mpsc::unbounded_channel();
    let (root, cx) = app.add_window_view(|_, cx| Root::new(requests, updates, cx));
    root.update(cx, |root, cx| {
        root.whatsapp.enabled = true;
        root.whatsapp.mode = WaViewMode::Discord;
        root.whatsapp.own_jid = "999@s.whatsapp.net".into();

        // Discord badges: plain unread -> Dot, low mention -> Muted, high mention -> Red.
        root.stores.dispatch(
            "READY",
            &json!({
                "user": {"id": "1", "username": "me"},
                "guilds": [{
                    "id": "10",
                    "properties": {
                        "name": "Server",
                        "owner_id": "1",
                    },
                    "roles": [{
                        "id": "10",
                        "name": "@everyone",
                        "permissions": "68672",
                    }],
                    "channels": [{"id": "20", "type": 0, "name": "general"}],
                }],
                "private_channels": [],
            }),
        );
        assert_eq!(root.discord_switch_badge(), SwitchBadge::None);
        root.stores.dispatch(
            "MESSAGE_CREATE",
            &json!({
                "id": "100",
                "channel_id": "20",
                "guild_id": "10",
                "author": {"id": "2", "username": "other"},
                "content": "hello",
                "timestamp": "2027-01-01T00:00:00Z",
            }),
        );
        assert_eq!(root.discord_switch_badge(), SwitchBadge::Dot);
        root.stores.dispatch(
            "MESSAGE_ACK",
            &json!({
                "channel_id": "20",
                "message_id": "50",
                "mention_count": 2,
                "flags": 4,
                "manual": true,
            }),
        );
        assert_eq!(root.discord_switch_badge(), SwitchBadge::Muted(2));
        root.stores.dispatch(
            "MESSAGE_ACK",
            &json!({
                "channel_id": "20",
                "message_id": "50",
                "mention_count": 2,
                "flags": 0,
                "manual": true,
            }),
        );
        assert_eq!(root.discord_switch_badge(), SwitchBadge::Red(2));

        // WhatsApp badges: regular community subgroup -> Muted(count), DM -> Red(count).
        let comm_jid = "120363000000000001@g.us";
        let sub_jid = "120363000000000002@g.us";
        root.whatsapp.chats.push(WaChat {
            jid: sub_jid.into(),
            channel_id: ids::community_channel_id(sub_jid),
            kind: WaChatKind::CommunitySubgroup,
            name: "Chat".into(),
            parent_jid: Some(comm_jid.into()),
            is_announcement: false,
            joined: Some(true),
            admins_only: Some(false),
            pinned: false,
            archived: false,
            unread_count: 4,
            read_through: 0,
            last_message_ts_ms: 1_700_000_001_000,
            last_message_id: ids::message_id(sub_jid, "s1", 1_700_000_001_000),
            participants: Vec::new(),
            no_avatar: false,
        });
        assert_eq!(root.whatsapp_switch_badge(), SwitchBadge::Muted(4));

        // Incoming WA DM while on Discord updates unread count and queues OS notification icon fetch.
        let dm_jid = "5551234567@s.whatsapp.net";
        let dm_id = ids::dm_channel_id(dm_jid);
        let msg_id = ids::message_id(dm_jid, "m1", 1_700_000_002_000);
        let prev_desktop = crate::notifications::switch_value("desktop_notifications", Some(1));
        crate::notifications::set_switch("desktop_notifications", true, Some(1));
        root.whatsapp_event(
            WaEvent::NewMessage {
                chat: WaChat {
                    jid: dm_jid.into(),
                    channel_id: dm_id,
                    kind: WaChatKind::Dm,
                    name: "Bob".into(),
                    parent_jid: None,
                    is_announcement: false,
                    joined: None,
                    admins_only: None,
                    pinned: false,
                    archived: false,
                    unread_count: 1,
                    read_through: 0,
                    last_message_ts_ms: 1_700_000_002_000,
                    last_message_id: msg_id,
                    participants: Vec::new(),
                    no_avatar: false,
                },
                message: dc_whatsapp::WaMessage {
                    preview: None,
                    media: None,
                    poll: None,
                    wa_id: "m1".into(),
                    synthetic_id: msg_id,
                    chat_jid: dm_jid.into(),
                    channel_id: dm_id,
                    sender_jid: dm_jid.into(),
                    sender_name: "Bob".into(),
                    from_me: false,
                    timestamp_ms: 1_700_000_002_000,
                    content: "hey from wa".into(),
                    edited: false,
                    edited_at_ms: None,
                    reply_to_wa_id: None,
                    reply_to_synthetic_id: None,
                    reactions: Vec::new(),
                },
            },
            cx,
        );
        assert_eq!(root.whatsapp_switch_badge(), SwitchBadge::Red(1));
        assert!(root.notify_icons.contains_key(&format!(
            "{}{msg_id}",
            super::notifications::ICON_PREFIX
        )));
        if let Some(prev) = prev_desktop {
            crate::notifications::set_switch("desktop_notifications", prev, Some(1));
        }
    });
}

#[cfg(all(test, feature = "capture"))]
#[test]
fn whatsapp_accent_switches_to_official_green_and_reverts() {
    let mut app = gpui::TestAppContext::single();
    let (requests, _rx) = crate::net::request_channel();
    let (updates, _) = tokio::sync::mpsc::unbounded_channel();
    let (root, cx) = app.add_window_view(|_, cx| Root::new(requests, updates, cx));
    root.update(cx, |root, cx| {
        let discord_hover = super::system24::layout().shell.border_hover;
        let discord_accent = super::native_color("--accent-2");
        assert!(!super::whatsapp_accent());
        assert_ne!(discord_accent, Some(0x25d366ff));

        root.whatsapp.enabled = true;
        root.set_whatsapp_view_mode(WaViewMode::WhatsApp, cx);
        assert!(super::whatsapp_accent());
        assert_eq!(super::native_color("--accent-2"), Some(0x25d366ff));
        assert_eq!(
            super::system24::layout().shell.border_hover,
            Some(0x25d366ff)
        );
        assert_eq!(super::native_color("--brand-600"), Some(0x128c7eff));

        root.set_whatsapp_view_mode(WaViewMode::Discord, cx);
        assert!(!super::whatsapp_accent());
        assert_eq!(super::native_color("--accent-2"), discord_accent);
        assert_eq!(
            super::system24::layout().shell.border_hover,
            discord_hover
        );
    });
}

#[test]
fn announcement_alerts_and_badges_are_independent() {
    for badges in [true, false] {
        for (level, regular, announcement) in [(0, true, true), (1, false, true), (2, false, false)] {
            let prefs = CommunityAlerts { level, badges };
            assert_eq!(prefs.allows(false), regular);
            assert_eq!(prefs.allows(true), announcement);
        }
    }
}
