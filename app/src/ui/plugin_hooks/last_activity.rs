//! LastActivity UI hooks: listens to gateway presence & message events and draws a
//! "Last Activity" card/section on profile popouts, DM sidebars, and the full profile modal.

use super::super::{Root, color, icon};
use crate::plugins::last_activity::{
    UserActivity, format_timestamp, get_user, now_unix_secs, observe_presence, record_message,
    snowflake_unix_secs, status_label,
};
use crate::plugins::{self, State};
use dc_state::Id;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};
use serde_json::Value;

const ID: &str = "LastActivity";

#[derive(Clone, Debug)]
struct Cfg {
    show_last_online: bool,
    show_last_message: bool,
    show_in_popout: bool,
    show_in_modal: bool,
    relative_time: bool,
}

fn read_in(state: &State) -> Option<Cfg> {
    if !state.is_on(ID) {
        return None;
    }
    let flag = |k: &str| state.value(ID, k) != Value::Bool(false);
    Some(Cfg {
        show_last_online: flag("showLastOnline"),
        show_last_message: flag("showLastMessage"),
        show_in_popout: flag("showInPopout"),
        show_in_modal: flag("showInModal"),
        relative_time: flag("relativeTime"),
    })
}

pub(in crate::ui) fn on() -> bool {
    !plugins::bypassed() && plugins::with(read_in).is_some()
}

fn parse_id(val: &Value) -> Option<Id> {
    val.as_str()
        .and_then(|s| s.parse::<Id>().ok())
        .or_else(|| val.as_u64())
}

fn observe_presence_entry(presence: &Value, force_save: bool) {
    let Some(uid) = parse_id(&presence["user"]["id"]) else {
        return;
    };
    let Some(status) = presence["status"].as_str() else {
        return;
    };
    observe_presence(uid, status, force_save);
}

fn status_token(status: &str) -> &'static str {
    match status {
        "online" => "--status-positive",
        "idle" => "--status-warning",
        "dnd" => "--status-danger",
        _ => "--text-muted",
    }
}

impl Root {
    /// Records last seen online status and last message timestamps from gateway dispatches.
    pub(in crate::ui) fn last_activity_dispatch(&self, name: &str, data: &Value) {
        if !on() {
            return;
        }
        match name {
            "PRESENCE_UPDATE" => observe_presence_entry(data, false),
            "PRESENCES_REPLACE" => {
                for presence in data.as_array().into_iter().flatten() {
                    observe_presence_entry(presence, false);
                }
            }
            "READY" => {
                for presence in data["presences"].as_array().into_iter().flatten() {
                    observe_presence_entry(presence, false);
                }
                if let Some(uid) = parse_id(&data["user"]["id"]) {
                    let own = data["sessions"]
                        .as_array()
                        .and_then(|s| s.first())
                        .and_then(|s| s["status"].as_str())
                        .unwrap_or("online");
                    observe_presence(uid, own, false);
                }
            }
            "READY_SUPPLEMENTAL" => {
                for presence in data["merged_presences"]["friends"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    observe_presence_entry(presence, false);
                }
                for group in data["merged_presences"]["guilds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    for presence in group.as_array().into_iter().flatten() {
                        observe_presence_entry(presence, false);
                    }
                }
            }
            "GUILD_CREATE" | "GUILD_MEMBERS_CHUNK" => {
                for presence in data["presences"].as_array().into_iter().flatten() {
                    observe_presence_entry(presence, false);
                }
            }
            "GUILD_MEMBER_LIST_UPDATE" => {
                for op in data["ops"].as_array().into_iter().flatten() {
                    for item in op["items"].as_array().into_iter().flatten() {
                        if item["member"]["presence"].is_object() {
                            observe_presence_entry(&item["member"]["presence"], false);
                        }
                    }
                }
            }
            "MESSAGE_CREATE" => {
                let Some(author_id) = parse_id(&data["author"]["id"]) else {
                    return;
                };
                let Some(channel_id) = parse_id(&data["channel_id"]) else {
                    return;
                };
                let Some(msg_id) = parse_id(&data["id"]) else {
                    return;
                };
                let ts = data["timestamp"]
                    .as_str()
                    .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
                    .map(|dt| dt.timestamp())
                    .unwrap_or_else(|| snowflake_unix_secs(msg_id));
                record_message(author_id, ts, channel_id, msg_id);
            }
            _ => {}
        }
    }

    fn channel_label_for_activity(&self, channel_id: Id) -> String {
        for guild in &self.stores.guilds {
            if let Some(ch) = guild.channels.iter().find(|c| c.id == channel_id) {
                return format!("#{}", ch.name);
            }
            if let Some(th) = guild.threads.iter().find(|t| t.id == channel_id) {
                return format!("#{}", th.name);
            }
        }
        if let Some(dm) = self
            .stores
            .private_channels
            .iter()
            .find(|d| d.id == channel_id)
        {
            if let Some(name) = dm.name.as_deref().filter(|n| !n.is_empty()) {
                return name.to_owned();
            }
            if let Some(user) = self.stores.dm_recipient(dm) {
                return format!("@{}", self.dm_display_name(user));
            }
            return "DM".to_owned();
        }
        "channel".to_owned()
    }

    fn resolved_user_activity(&self, user_id: Id) -> UserActivity {
        let mut entry = get_user(user_id).unwrap_or_default();
        let live_status = self.stores.status(user_id);
        let now = now_unix_secs();
        if live_status != "offline" {
            entry.last_status = Some(live_status.to_owned());
            entry.last_online_at = Some(now);
            observe_presence(user_id, live_status, false);
        }
        // Scan loaded channel caches so already-fetched messages show even if sent before enabling.
        for (&ch_id, messages) in &self.stores.messages {
            for msg in messages.iter().rev() {
                if msg.author.id == user_id {
                    let ts = snowflake_unix_secs(msg.id);
                    let newer = match (entry.last_message_at, entry.last_message_id) {
                        (Some(prev_ts), Some(prev_id)) => {
                            ts > prev_ts || (ts == prev_ts && msg.id > prev_id)
                        }
                        _ => true,
                    };
                    if newer {
                        entry.last_message_at = Some(ts);
                        entry.last_message_channel = Some(ch_id);
                        entry.last_message_id = Some(msg.id);
                    }
                    break;
                }
            }
        }
        entry
    }

    /// Renders Last Activity for profile popouts (`surface == "popout"`), DM sidebar, and full profile modal.
    pub(in crate::ui) fn last_activity_profile_section(
        &self,
        user_id: Id,
        is_popout: bool,
        sidebar: bool,
        strong: Hsla,
        text: Hsla,
        subtle: Hsla,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if plugins::bypassed() {
            return None;
        }
        let cfg = plugins::with(read_in)?;
        if (is_popout && !cfg.show_in_popout) || (!is_popout && !cfg.show_in_modal) {
            return None;
        }
        if !cfg.show_last_online && !cfg.show_last_message {
            return None;
        }

        let activity = self.resolved_user_activity(user_id);
        let live_status = self.stores.status(user_id);
        let now = now_unix_secs();

        let online_text = if cfg.show_last_online {
            if live_status != "offline" {
                Some((status_token(live_status), status_label(live_status).to_owned()))
            } else if let Some(seen) = activity.last_online_at {
                Some((
                    "--text-muted",
                    format_timestamp(seen, cfg.relative_time, now),
                ))
            } else {
                Some(("--text-muted", "Not seen online yet".to_owned()))
            }
        } else {
            None
        };

        let message_info = if cfg.show_last_message {
            activity.last_message_at.map(|ts| {
                let formatted = format_timestamp(ts, cfg.relative_time, now);
                let place = activity
                    .last_message_channel
                    .map(|ch| self.channel_label_for_activity(ch));
                let target = activity.last_message_channel.zip(activity.last_message_id);
                (formatted, place, target)
            })
        } else {
            None
        };

        let online_row = online_text.map(|(dot_tok, label)| {
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(div().flex_none().size(px(8.)).rounded(px(crate::ui::theme_radius(9999.))).bg(color(dot_tok)))
                .child(
                    div()
                        .min_w(px(0.))
                        .text_size(px(if is_popout { 12. } else { 13. }))
                        .line_height(px(if is_popout { 16. } else { 18. }))
                        .text_color(text)
                        .child(if live_status != "offline" {
                            label
                        } else {
                            format!("Last online: {label}")
                        }),
                )
                .into_any_element()
        });

        let message_row = match message_info {
            Some((when, place, target)) => {
                let text_line = match place {
                    Some(place) => format!("Last message: {when} ({place})"),
                    None => format!("Last message: {when}"),
                };
                let row = div()
                    .id(SharedString::from(format!("last-activity-msg-{user_id}")))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(icon("plugin_history", 14., "--interactive-icon-default"))
                    .child(
                        div()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(px(if is_popout { 12. } else { 13. }))
                            .line_height(px(if is_popout { 16. } else { 18. }))
                            .text_color(if target.is_some() {
                                color("--text-link").into()
                            } else {
                                text
                            })
                            .when(target.is_some(), |d| d.hover(|s| s.underline()))
                            .child(text_line),
                    );
                Some(if let Some((channel_id, msg_id)) = target {
                    row.cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.profile = None;
                            this.full_profile = None;
                            this.open_notification_channel(channel_id, cx);
                            this.jump_to_message_id(channel_id, msg_id, true, None);
                            cx.notify();
                        }))
                        .into_any_element()
                } else {
                    row.into_any_element()
                })
            }
            None if cfg.show_last_message => Some(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(icon("plugin_history", 14., "--text-muted"))
                    .child(
                        div()
                            .text_size(px(if is_popout { 12. } else { 13. }))
                            .line_height(px(if is_popout { 16. } else { 18. }))
                            .text_color(subtle)
                            .child("Last message: No messages seen yet"),
                    )
                    .into_any_element(),
            ),
            None => None,
        };

        if online_row.is_none() && message_row.is_none() {
            return None;
        }

        if is_popout {
            Some(
                div()
                    .id(SharedString::from(format!("last-activity-popout-{user_id}")))
                    .mt(px(8.))
                    .p(px(10.))
                    .rounded(px(crate::ui::theme_radius(8.)))
                    .bg(color("--background-surface-higher"))
                    .border_1()
                    .border_color(color("--border-subtle"))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight(600.))
                            .text_color(strong)
                            .child("Last Activity"),
                    )
                    .children(online_row)
                    .children(message_row)
                    .into_any_element(),
            )
        } else {
            Some(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(if sidebar { 6. } else { 4. }))
                    .child(
                        div()
                            .h(px(16.))
                            .text_size(px(12.))
                            .line_height(px(16.))
                            .font_weight(FontWeight(if sidebar { 600. } else { 500. }))
                            .text_color(if sidebar { strong } else { text })
                            .child("Last Activity"),
                    )
                    .children(online_row)
                    .children(message_row)
                    .into_any_element(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_defaults_are_enabled() {
        let mut state = State::default();
        assert!(read_in(&state).is_none());
        state.set_enabled(ID, true);
        let cfg = read_in(&state).expect("enabled");
        assert!(cfg.show_last_online);
        assert!(cfg.show_last_message);
        assert!(cfg.show_in_popout);
        assert!(cfg.show_in_modal);
        assert!(cfg.relative_time);
    }
}
