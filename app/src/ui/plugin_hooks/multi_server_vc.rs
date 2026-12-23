//! MultiServerVC UI integration: manages extra per-server voice sessions (`Root::extra_calls`),
//! renders per-server voice cards in the user panel stack, and injects "Join Extra VC" into
//! guild voice channel context menus.

use super::super::context_menu::{Act, Entry, Row, Target};
use super::super::voice_panel::{CallStats, rtc_status};
use super::super::voice_view;
use super::super::{Root, color, icon, lottie_icon};
use crate::net::Request;
use crate::plugins::multi_server_vc::{JoinRoute, classify_join, config};
use dc_state::{ChannelKind, Id, permissions};
use dc_voice::RtcState;
use gpui::{AnyElement, Context, FontWeight, IntoElement, SharedString, div, prelude::*, px};
use std::sync::Arc;

pub(in crate::ui) struct ExtraCall {
    pub guild: Id,
    pub channel: Id,
    pub generation: u64,
    pub self_mute: bool,
    pub self_deaf: bool,
    pub connected: bool,
    pub rtc_state: RtcState,
    pub stats: CallStats,
    pub controls: Arc<dc_voice::Controls>,
}

impl ExtraCall {
    fn effective_mute(&self) -> bool {
        self.self_mute || self.self_deaf
    }
}

impl Root {
    /// True if `channel` is currently open in an extra per-server VC session.
    pub(in crate::ui) fn is_in_extra_voice_channel(&self, channel: Id) -> bool {
        self.extra_calls.iter().any(|call| call.channel == channel)
    }

    /// True if `channel` is open in either the primary call or any extra per-server VC.
    pub(in crate::ui) fn is_in_voice_channel(&self, channel: Id) -> bool {
        self.call.as_ref().is_some_and(|call| call.channel == channel)
            || self.is_in_extra_voice_channel(channel)
    }

    /// True when clicking `(guild, channel)` will be routed as an extra VC instead of replacing
    /// the primary call, so the "Switch voice channel?" confirmation dialog should be skipped.
    pub(in crate::ui) fn multi_server_vc_handles_join(&self, guild: Id, channel: Id) -> bool {
        let extra_pairs: Vec<(u64, u64)> = self
            .extra_calls
            .iter()
            .map(|call| (call.guild, call.channel))
            .collect();
        !matches!(
            classify_join(
                self.call.as_ref().map(|call| call.guild),
                &extra_pairs,
                guild,
                channel,
                false,
                config(),
            ),
            JoinRoute::Primary
        )
    }

    /// Routes a voice join into `self.extra_calls` when `MultiServerVC` is active and joining a
    /// different server (or when explicitly triggered via "Join Extra VC"). Returns `true` if handled.
    pub(in crate::ui) fn multi_server_vc_try_join(
        &mut self,
        guild: Id,
        channel: Id,
        show: bool,
        force_extra: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let extra_pairs: Vec<(u64, u64)> = self
            .extra_calls
            .iter()
            .map(|call| (call.guild, call.channel))
            .collect();
        let route = classify_join(
            self.call.as_ref().map(|call| call.guild),
            &extra_pairs,
            guild,
            channel,
            force_extra,
            config(),
        );
        match route {
            JoinRoute::Primary => false,
            JoinRoute::AlreadyExtra => {
                if show {
                    self.select(guild, Some(channel));
                }
                cx.notify();
                true
            }
            JoinRoute::Extra {
                self_mute: default_mute,
                self_deaf: default_deaf,
            } => {
                let stage = self.stores.guild(guild).is_some_and(|g| {
                    g.channels
                        .iter()
                        .any(|ch| ch.id == channel && ch.kind == ChannelKind::Other(13))
                });
                let (self_mute, self_deaf) = if let Some(prev) = self
                    .extra_calls
                    .iter()
                    .find(|call| call.guild == guild)
                {
                    (prev.self_mute, prev.self_deaf)
                } else {
                    (default_mute, default_deaf)
                };
                if let Some(pos) = self.extra_calls.iter().position(|call| call.guild == guild) {
                    let old = self.extra_calls.remove(pos);
                    old.controls.disconnect();
                }
                let controls = Arc::new(dc_voice::Controls::new());
                controls.set_self_mute(self_mute || self_deaf);
                controls.set_self_deaf(self_deaf);
                self.give_call_the_mix(&controls);
                let generation = Root::next_voice_generation();
                self.extra_calls.push(ExtraCall {
                    guild,
                    channel,
                    generation,
                    self_mute,
                    self_deaf,
                    connected: false,
                    rtc_state: RtcState::Connecting,
                    stats: CallStats::default(),
                    controls: controls.clone(),
                });
                let _ = self.requests.send(Request::ExtraVoiceJoin {
                    guild,
                    channel,
                    stage,
                    generation,
                    self_mute: self_mute || self_deaf,
                    self_deaf,
                    controls,
                });
                if show {
                    self.select(guild, Some(channel));
                }
                cx.notify();
                true
            }
        }
    }

    pub(in crate::ui) fn on_extra_voice_event(
        &mut self,
        guild: Id,
        generation: u64,
        event: dc_voice::Event,
        cx: &mut Context<Self>,
    ) {
        let Some(pos) = self
            .extra_calls
            .iter()
            .position(|call| call.guild == guild && call.generation == generation)
        else {
            return;
        };
        let call = &mut self.extra_calls[pos];
        match event {
            dc_voice::Event::Connected => {
                call.connected = true;
                call.rtc_state = RtcState::RtcConnected;
                cx.notify();
            }
            dc_voice::Event::State(state) => {
                call.rtc_state = state;
                if state == RtcState::RtcConnected {
                    call.connected = true;
                }
                cx.notify();
            }
            dc_voice::Event::Ping { ms } => {
                call.stats.ping(ms);
                cx.notify();
            }
            dc_voice::Event::OutboundLoss { percent } => {
                call.stats.set_loss(percent);
            }
            dc_voice::Event::InboundAudioLoss { percent } => {
                call.stats.set_inbound_loss(percent);
            }
            dc_voice::Event::PrivacyCode(code) => {
                call.stats.set_privacy_code(code);
            }
            dc_voice::Event::Disconnected { .. } => {
                let removed = self.extra_calls.remove(pos);
                removed.controls.disconnect();
                let _ = self.requests.send(Request::ExtraVoiceLeave { guild });
                cx.notify();
            }
            dc_voice::Event::SpeakingChanged { .. }
            | dc_voice::Event::InputDetected { .. }
            | dc_voice::Event::Flags { .. }
            | dc_voice::Event::VideoState { .. }
            | dc_voice::Event::CameraFailed { .. }
            | dc_voice::Event::ClientConnected { .. }
            | dc_voice::Event::ClientDisconnected { .. }
            | dc_voice::Event::ProtocolSelected => {}
        }
    }

    pub(in crate::ui) fn on_extra_voice_left(
        &mut self,
        guild: Id,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if let Some(pos) = self
            .extra_calls
            .iter()
            .position(|call| call.guild == guild && call.generation == generation)
        {
            let removed = self.extra_calls.remove(pos);
            removed.controls.disconnect();
            cx.notify();
        }
    }

    pub(in crate::ui) fn toggle_extra_self_mute(&mut self, guild: Id, cx: &mut Context<Self>) {
        let Some(call) = self.extra_calls.iter_mut().find(|c| c.guild == guild) else {
            return;
        };
        if call.self_deaf {
            call.self_deaf = false;
            call.self_mute = false;
        } else {
            call.self_mute = !call.self_mute;
        }
        let eff_mute = call.effective_mute();
        call.controls.set_self_mute(eff_mute);
        call.controls.set_self_deaf(call.self_deaf);
        let _ = self.requests.send(Request::ExtraVoiceState {
            guild,
            channel: call.channel,
            self_mute: eff_mute,
            self_deaf: call.self_deaf,
        });
        cx.notify();
    }

    pub(in crate::ui) fn toggle_extra_self_deaf(&mut self, guild: Id, cx: &mut Context<Self>) {
        let Some(call) = self.extra_calls.iter_mut().find(|c| c.guild == guild) else {
            return;
        };
        call.self_deaf = !call.self_deaf;
        let eff_mute = call.effective_mute();
        call.controls.set_self_mute(eff_mute);
        call.controls.set_self_deaf(call.self_deaf);
        let _ = self.requests.send(Request::ExtraVoiceState {
            guild,
            channel: call.channel,
            self_mute: eff_mute,
            self_deaf: call.self_deaf,
        });
        cx.notify();
    }

    pub(in crate::ui) fn disconnect_extra_call(&mut self, guild: Id, cx: &mut Context<Self>) {
        if let Some(pos) = self.extra_calls.iter().position(|c| c.guild == guild) {
            let removed = self.extra_calls.remove(pos);
            removed.controls.disconnect();
            let _ = self.requests.send(Request::ExtraVoiceLeave { guild });
            cx.notify();
        }
    }

    pub(in crate::ui) fn clear_extra_calls(&mut self, cx: &mut Context<Self>) {
        if self.extra_calls.is_empty() {
            return;
        }
        for call in self.extra_calls.drain(..) {
            call.controls.disconnect();
        }
        let _ = self.requests.send(Request::ExtraVoiceClear);
        cx.notify();
    }

    pub(in crate::ui) fn with_multi_server_vc_row(
        &self,
        mut items: Vec<Entry>,
        target: Target,
    ) -> Vec<Entry> {
        if config().is_none() {
            return items;
        }
        let Target::Channel(channel_id) = target else {
            return items;
        };
        let Some(guild_id) = self.guild_of_channel(channel_id) else {
            return items;
        };
        if guild_id == 0 {
            return items;
        }
        let Some(ch) = self
            .stores
            .guild(guild_id)
            .and_then(|g| g.channels.iter().find(|ch| ch.id == channel_id))
            .cloned()
        else {
            return items;
        };
        if !matches!(ch.kind, ChannelKind::Voice | ChannelKind::Other(13)) {
            return items;
        }
        if !self.my_permission(guild_id, Some(&ch), permissions::CONNECT) {
            return items;
        }
        let already_in_extra_channel = self
            .extra_calls
            .iter()
            .any(|call| call.channel == channel_id);
        let primary_same_guild = self
            .call
            .as_ref()
            .is_some_and(|call| call.guild == guild_id);
        if !already_in_extra_channel && primary_same_guild {
            return items;
        }
        let same_extra_guild = self
            .extra_calls
            .iter()
            .any(|call| call.guild == guild_id && call.channel != channel_id);
        let label = if already_in_extra_channel {
            "Leave Extra VC"
        } else if same_extra_guild {
            "Move Extra VC Here"
        } else {
            "Join Extra VC"
        };
        items.push(Entry::Separator);
        items.push(Entry::Row(Row::new(Act::PluginMultiServerVcJoin, label)));
        items
    }

    pub(in crate::ui) fn multi_server_vc_menu_toggle(
        &mut self,
        channel_id: Id,
        cx: &mut Context<Self>,
    ) {
        let Some(guild_id) = self.guild_of_channel(channel_id) else {
            return;
        };
        if self
            .extra_calls
            .iter()
            .any(|call| call.guild == guild_id && call.channel == channel_id)
        {
            self.disconnect_extra_call(guild_id, cx);
        } else {
            self.multi_server_vc_try_join(guild_id, channel_id, false, true, cx);
        }
    }

    pub(in crate::ui) fn extra_voice_panels(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        self.extra_calls
            .iter()
            .filter_map(|call| {
                let guild = self.stores.guild(call.guild)?;
                let channel_name = guild
                    .channels
                    .iter()
                    .find(|ch| ch.id == call.channel)
                    .map(|ch| ch.name.clone())
                    .unwrap_or_default();
                let state = if call.connected {
                    RtcState::RtcConnected
                } else {
                    call.rtc_state
                };
                let (status_key, status_color) = rtc_status(state, false);
                let status = dc_intl::t(status_key);
                let quality = call.stats.quality(call.connected);
                let ping_label = call.stats.last().map(|ms| format!("{ms:.0}ms"));
                let guild_id = call.guild;
                let channel_id = call.channel;
                let eff_mute = call.effective_mute();
                let deafened = call.self_deaf;
                let mute_lottie = format!("extra-vc-mute-{guild_id}");
                let deaf_lottie = format!("extra-vc-deaf-{guild_id}");
                let disc_lottie = format!("extra-vc-disc-{guild_id}");

                let btn_base = |id: String| {
                    div()
                        .id(SharedString::from(id))
                        .size(px(26.))
                        .rounded(px(crate::ui::theme_radius(6.)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                };

                let mute_btn = btn_base(format!("extra-vc-mute-btn-{guild_id}"))
                    .when(eff_mute, |this| {
                        this.bg(color("--background-voice-muted"))
                            .hover(|s| s.bg(color("--opacity-red-24")))
                    })
                    .when(!eff_mute, |this| {
                        this.hover(|s| s.bg(color("--interactive-background-hover")))
                    })
                    .on_hover(voice_view::lottie_hover(mute_lottie.clone(), cx))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_extra_self_mute(guild_id, cx);
                    }))
                    .child(lottie_icon::icon(
                        &mute_lottie,
                        lottie_icon::Anim::Microphone,
                        Some(if eff_mute { "unmute" } else { "mute" }),
                        16.,
                        color(if eff_mute {
                            "--icon-voice-muted"
                        } else {
                            "--interactive-text-default"
                        }),
                    ));

                let deaf_btn = btn_base(format!("extra-vc-deaf-btn-{guild_id}"))
                    .when(deafened, |this| {
                        this.bg(color("--background-voice-muted"))
                            .hover(|s| s.bg(color("--opacity-red-24")))
                    })
                    .when(!deafened, |this| {
                        this.hover(|s| s.bg(color("--interactive-background-hover")))
                    })
                    .on_hover(voice_view::lottie_hover(deaf_lottie.clone(), cx))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_extra_self_deaf(guild_id, cx);
                    }))
                    .child(lottie_icon::icon(
                        &deaf_lottie,
                        lottie_icon::Anim::Deafen,
                        Some(if deafened { "undeafen" } else { "deafen" }),
                        16.,
                        color(if deafened {
                            "--icon-voice-muted"
                        } else {
                            "--interactive-text-default"
                        }),
                    ));

                let disc_btn = btn_base(format!("extra-vc-disc-btn-{guild_id}"))
                    .hover(|s| s.bg(color("--interactive-background-hover")))
                    .on_hover(voice_view::lottie_hover(disc_lottie.clone(), cx))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.disconnect_extra_call(guild_id, cx);
                    }))
                    .child(lottie_icon::icon(
                        &disc_lottie,
                        lottie_icon::Anim::Disconnect,
                        None,
                        16.,
                        color("--text-subtle"),
                    ));

                Some(
                    div()
                        .id(SharedString::from(format!("extra-voice-panel-{guild_id}")))
                        .ml(px(-1.))
                        .px(px(10.))
                        .py(px(8.))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .border_b_1()
                        .border_color(color("--background-mod-subtle"))
                        .child(
                            div()
                                .size(px(22.))
                                .rounded(px(crate::ui::theme_radius(6.)))
                                .bg(color(quality.background()))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon(quality.glyph(), 14., quality.text())),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("extra-vc-jump-{guild_id}")))
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select(guild_id, Some(channel_id));
                                    cx.notify();
                                }))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(px(12.))
                                                .line_height(px(15.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(color(status_color))
                                                .child(if let Some(ping) = ping_label {
                                                    format!("Extra VC • {ping}")
                                                } else {
                                                    status.to_owned()
                                                }),
                                        ),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(11.))
                                        .line_height(px(14.))
                                        .text_color(color("--text-subtle"))
                                        .hover(|s| s.underline())
                                        .child(format!("{channel_name} / {}", guild.name)),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(2.))
                                .child(mute_btn)
                                .child(deaf_btn)
                                .child(disc_btn),
                        )
                        .into_any_element(),
                )
            })
            .collect()
    }
}
