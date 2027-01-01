//! Local organization only. Every channel keeps its original WhatsApp group ID.
use super::*;
use crate::ui::whatsapp::{CustomServer, WhatsAppUiState};
use dc_state::Id;
use dc_whatsapp::{WaChat, ids};

pub(super) struct Draft {
    account: String,
    editing: Option<Id>,
    groups: Vec<Id>,
    confirm_remove: bool,
}

impl Draft {
    pub(super) fn new(account: &str) -> Self {
        Self {
            account: account.into(),
            editing: None,
            groups: vec![],
            confirm_remove: false,
        }
    }

    fn available(&self, state: &WhatsAppUiState, chat: &WaChat) -> bool {
        self.account == state.own_jid
            && !self.account.is_empty()
            && state.standalone(chat)
            && state
                .custom_parent(chat)
                .is_none_or(|id| Some(id) == self.editing)
    }

    fn validate(&self, state: &WhatsAppUiState, name: &str) -> Result<CustomServer, &'static str> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 100 {
            return Err("Enter a server name with 1 to 100 characters.");
        }
        if self.groups.is_empty() {
            return Err("Select at least one group.");
        }
        if self.groups.iter().any(|id| {
            !state
                .chats
                .iter()
                .any(|c| c.channel_id == *id && self.available(state, c))
        }) {
            return Err("Your groups changed. Reopen the editor and try again.");
        }
        let id = self.editing.unwrap_or_else(|| {
            ids::community_guild_id(&format!(
                "local:{}:{}",
                self.account,
                crate::sounds::now_ms()
            ))
        });
        Ok(CustomServer {
            id,
            name: name.into(),
            groups: self.groups.clone(),
        })
    }
}

impl Root {
    pub(in crate::ui) fn edit_custom_server(
        &mut self,
        id: Id,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(server) = self.whatsapp.custom_server(id).cloned() else {
            return;
        };
        if !self.whatsapp_only_view() {
            return;
        }
        self.open_add_server(window, cx);
        if let Some(add) = &mut self.add_server
            && let Some(draft) = &mut add.whatsapp
        {
            draft.editing = Some(id);
            draft.groups = self
                .whatsapp
                .chats
                .iter()
                .filter(|c| self.whatsapp.custom_parent(c) == Some(id))
                .map(|c| c.channel_id)
                .collect();
            add.form.name.update(cx, |editor, cx| {
                editor.set_text(&server.name);
                cx.notify();
            });
        }
        cx.notify();
    }

    pub(super) fn save_custom_server(&mut self, cx: &mut Context<Self>) {
        let Some(add) = &mut self.add_server else {
            return;
        };
        let Some(draft) = &add.whatsapp else { return };
        if draft.confirm_remove
            || self.whatsapp.mode != crate::ui::whatsapp::WaViewMode::WhatsApp
            || !self.whatsapp.enabled
        {
            return;
        }
        let server = match draft.validate(&self.whatsapp, add.form.name.read(cx).text()) {
            Ok(server) => server,
            Err(message) => {
                add.error = Some(message.into());
                cx.notify();
                return;
            }
        };
        let id = server.id;
        let channel = self
            .channel
            .filter(|c| server.groups.contains(c))
            .unwrap_or(server.groups[0]);
        if let Some(old) = self.whatsapp.servers.iter_mut().find(|s| s.id == id) {
            *old = server;
        } else {
            self.whatsapp.servers.push(server);
        }
        self.whatsapp.save_servers();
        self.add_server = None;
        self.apply_whatsapp_snapshot();
        self.select(id, Some(channel));
        cx.notify();
    }

    fn remove_custom_server(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.add_server.as_ref().and_then(|a| a.whatsapp.as_ref()) else {
            return;
        };
        let Some(id) = draft.editing else { return };
        if !draft.confirm_remove
            || !self.whatsapp_only_view()
            || draft.account != self.whatsapp.own_jid
        {
            return;
        }
        self.whatsapp.servers.retain(|s| s.id != id);
        self.whatsapp.save_servers();
        self.add_server = None;
        self.apply_whatsapp_snapshot();
        if self.guild == Some(id) {
            self.select_home(
                self.channel
                    .filter(|c| self.whatsapp.injected_dms.contains(c)),
            );
        }
        cx.notify();
    }

    pub(super) fn custom_server_editor(
        &self,
        add: &AddServer,
        draft: &Draft,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let editing = draft.editing.is_some();
        if draft.confirm_remove {
            let header = Self::add_header(
                "Remove Custom Server?",
                Self::subtitle(
                    "This removes the server from Cinder. Your groups and messages stay on WhatsApp.",
                    15.,
                    20.,
                ),
                12.,
                cx,
            );
            let footer = div()
                .flex()
                .items_center()
                .justify_between()
                .p(px(20.))
                .child(Self::add_text_button(
                    "wa-back",
                    "Cancel",
                    16.,
                    "--text-default",
                    cx,
                    |this, _, cx| {
                        if let Some(draft) =
                            this.add_server.as_mut().and_then(|a| a.whatsapp.as_mut())
                        {
                            draft.confirm_remove = false;
                        }
                        cx.notify();
                    },
                ))
                .child(Self::add_primary(
                    "wa-remove",
                    "Remove Server",
                    136.,
                    cx,
                    |this, _, cx| this.remove_custom_server(cx),
                ));
            return Self::add_server_shell(
                header,
                div().into_any_element(),
                footer.into_any_element(),
                cx,
            );
        }
        let header = Self::add_header(
            if editing {
                "Edit Custom Server"
            } else {
                "Create Custom Server"
            },
            Self::subtitle(
                "Each selected WhatsApp group moves from DMs to a channel on this device.",
                15.,
                20.,
            ),
            16.,
            cx,
        );
        let query = add.topic.read(cx).text().trim().to_lowercase();
        let mut groups = self
            .whatsapp
            .chats
            .iter()
            .filter(|c| {
                draft.available(&self.whatsapp, c)
                    && (query.is_empty() || c.name.to_lowercase().contains(&query))
            })
            .collect::<Vec<_>>();
        groups.sort_by_cached_key(|c| c.name.to_lowercase());
        let mut list = div()
            .id("wa-server-groups")
            .h(px(
                (f32::from(window.viewport_size().height) - 356.).clamp(80., 240.)
            ))
            .overflow_y_scroll()
            .track_scroll(&add.scroll)
            .flex()
            .flex_col()
            .gap(px(2.));
        if groups.is_empty() {
            list = list.child(div().p(px(12.)).text_color(color("--text-muted")).child(if !query.is_empty() {
                "No matching groups."
            } else if self.whatsapp.own_jid.is_empty() {
                "Connect to WhatsApp to see your groups."
            } else {
                "No available groups. Only joined groups outside communities and other custom servers appear here."
            }));
        }
        for chat in groups {
            let id = chat.channel_id;
            let selected = draft.groups.contains(&id);
            let check = div()
                .flex_none()
                .size(px(20.))
                .rounded(px(crate::ui::theme_radius(5.)))
                .border_1()
                .border_color(color("--border-strong"))
                .flex()
                .items_center()
                .justify_center()
                .when(selected, |mark| {
                    mark.bg(color("--control-primary-background-default"))
                        .child(icon("select_check", 14., "--control-primary-text-default"))
                });
            list = list.child(
                div()
                    .id(("wa-server-group", id))
                    .flex_none()
                    .h(px(40.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(10.))
                    .rounded(px(crate::ui::theme_radius(6.)))
                    .cursor_pointer()
                    .when(selected, |row| row.bg(color("--background-mod-subtle")))
                    .hover(|row| row.bg(color("--interactive-background-hover")))
                    .child(check)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(chat.name.clone()),
                    )
                    .when(chat.archived, |row| {
                        row.child(
                            div()
                                .text_size(px(12.))
                                .text_color(color("--text-muted"))
                                .child("Archived"),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(add) = &mut this.add_server
                            && let Some(draft) = &mut add.whatsapp
                        {
                            if draft.groups.contains(&id) {
                                draft.groups.retain(|g| *g != id);
                            } else {
                                draft.groups.push(id);
                            }
                            add.error = None;
                        }
                        cx.notify();
                    })),
            );
        }
        let body = div()
            .px(px(20.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .text_size(px(14.))
            .text_color(color("--text-default"))
            .child("Server Name")
            .child(self.field(add.form.name.clone(), false, window, cx))
            .child(
                div()
                    .mt(px(4.))
                    .child(format!("Groups · {} selected", draft.groups.len())),
            )
            .child(self.field(add.topic.clone(), false, window, cx))
            .child(list)
            .children(add.error.clone().map(|text| {
                div()
                    .text_color(color("--text-feedback-critical"))
                    .child(text)
            }));
        let footer = div()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .p(px(20.))
            .child(Self::add_text_button(
                "wa-cancel",
                if editing { "Remove Server" } else { "Cancel" },
                16.,
                if editing { "--text-feedback-critical" } else { "--text-default" },
                cx,
                move |this, _, cx| {
                    if editing {
                        if let Some(draft) =
                            this.add_server.as_mut().and_then(|a| a.whatsapp.as_mut())
                        {
                            draft.confirm_remove = true;
                        }
                    } else {
                        this.add_server = None;
                    }
                    cx.notify();
                },
            ))
            .child(Self::add_primary(
                "wa-save",
                if editing {
                    "Save Changes"
                } else {
                    "Create Server"
                },
                136.,
                cx,
                |this, _, cx| this.save_custom_server(cx),
            ));
        Self::add_server_shell(
            header,
            body.into_any_element(),
            footer.into_any_element(),
            cx,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(jid: &str) -> WaChat {
        WaChat {
            jid: jid.into(),
            channel_id: ids::group_dm_channel_id(jid),
            kind: dc_whatsapp::WaChatKind::Group,
            name: "Study".into(),
            parent_jid: None,
            is_announcement: false,
            joined: Some(true),
            admins_only: Some(true),
            pinned: false,
            archived: false,
            unread_count: 3,
            read_through: 19,
            last_message_id: 22,
            last_message_ts_ms: 123,
            participants: vec![],
            no_avatar: false,
        }
    }

    #[test]
    fn custom_channels_keep_identity_and_can_be_reassigned_after_removal() {
        let mut state = WhatsAppUiState::default();
        state.own_jid = "111@lid".into();
        state.chats = vec![group("123@g.us"), group("456@g.us")];
        let mut draft = Draft::new(&state.own_jid);
        assert!(draft.validate(&state, "Study").is_err());
        draft.groups = state.chats.iter().map(|c| c.channel_id).collect();
        assert!(draft.validate(&state, "   ").is_err());
        let server = draft.validate(&state, " Study ").unwrap();
        assert_eq!(server.name, "Study");
        assert!(matches!(
            ids::kind_of(server.id),
            Some(ids::WaIdKind::Guild)
        ));
        state.servers = serde_json::from_value(json!([server])).unwrap();
        for chat in &state.chats {
            assert_eq!(state.custom_parent(chat), Some(server.id));
            assert!(!draft.available(&state, chat));
            assert!(chat.posting_restriction(&state.own_jid).is_some());
        }
        draft.editing = Some(server.id);
        draft.groups.pop();
        state.servers[0] = draft.validate(&state, "School").unwrap();
        assert_eq!(state.custom_parent(&state.chats[0]), Some(server.id));
        assert_eq!(state.custom_parent(&state.chats[1]), None);
        state.servers.clear();
        assert_eq!(state.custom_parent(&state.chats[0]), None);
    }

    #[test]
    fn custom_server_rechecks_group_eligibility_and_account_on_save() {
        let mut state = WhatsAppUiState::default();
        state.own_jid = "111@lid".into();
        let chat = group("123@g.us");
        let mut draft = Draft::new(&state.own_jid);
        draft.groups.push(chat.channel_id);
        state.chats.push(chat);
        state.chats[0].joined = Some(false);
        assert!(draft.validate(&state, "Server").is_err());
        state.chats[0].joined = Some(true);
        state.chats[0].parent_jid = Some("999@g.us".into());
        assert!(draft.validate(&state, "Server").is_err());
        state.chats[0].parent_jid = None;
        state.chats[0].kind = dc_whatsapp::WaChatKind::Dm;
        assert!(draft.validate(&state, "Server").is_err());
        state.chats[0].kind = dc_whatsapp::WaChatKind::Group;
        state.own_jid = "222@lid".into();
        assert!(draft.validate(&state, "Server").is_err());
    }
}
