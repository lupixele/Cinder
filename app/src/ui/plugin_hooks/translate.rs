//! Translate (`src/plugins/translate/index.tsx`, GPL-3.0-or-later):
//! multi-provider message translation (Google, DeepL, Kagi), language selector modal,
//! and composer auto-translate before sending.

use super::super::Root;
use super::super::thread_side::SideSend;
use super::super::tooltip::{Body, Side, Tip};
use super::super::{color, icon};
use super::{action_chip, plugin_modal};
use crate::net::Request;
use crate::plugins::translate_ext::{LANGUAGES, TranslateService, resolve_lang_code};
use crate::plugins::{self, State};
use dc_state::{Id, Message};
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::HashMap;

const ID: &str = "Translate";
const RX_PREFIX: &str = "plugin-vctrans-rx:";
const TX_PREFIX: &str = "plugin-vctrans-tx:";
const MAX_SHOWN_RX: usize = 256;

struct PendingTx {
    content: String,
    side: Option<(Id, SideSend)>,
}

#[derive(Clone, Debug)]
struct Cfg {
    received_input: String,
    received_output: String,
    sent_input: String,
    sent_output: String,
    service: TranslateService,
    deepl_key: String,
    kagi_session: String,
    auto_translate: bool,
    show_tooltip: bool,
}

#[derive(Default)]
struct TransState {
    next_tx: u64,
    pending_tx: HashMap<u64, PendingTx>,
    shown_rx: HashMap<Id, (String, String)>,
    modal_open: bool,
    picking_field: Option<&'static str>,
    auto_notice: Option<String>,
}

thread_local! {
    static STATE: RefCell<TransState> = RefCell::new(TransState::default());
}

fn read_in(state: &State) -> Option<Cfg> {
    if !state.is_on(ID) {
        return None;
    }
    let flag = |k: &str| state.value(ID, k) == Value::Bool(true);
    let received_input = state
        .value(ID, "receivedInput")
        .as_str()
        .unwrap_or("auto")
        .to_owned();
    let received_output = state
        .value(ID, "receivedOutput")
        .as_str()
        .unwrap_or("en")
        .to_owned();
    let sent_input = state
        .value(ID, "sentInput")
        .as_str()
        .unwrap_or("auto")
        .to_owned();
    let sent_output = state
        .value(ID, "sentOutput")
        .as_str()
        .unwrap_or("en")
        .to_owned();
    let svc = state
        .value(ID, "service")
        .as_str()
        .unwrap_or("google")
        .to_owned();
    let deepl_key = state
        .value(ID, "deeplApiKey")
        .as_str()
        .unwrap_or("")
        .to_owned();
    let kagi_session = state
        .value(ID, "kagiSession")
        .as_str()
        .unwrap_or("")
        .to_owned();
    Some(Cfg {
        received_input,
        received_output,
        sent_input,
        sent_output,
        service: TranslateService::parse(&svc),
        deepl_key,
        kagi_session,
        auto_translate: flag("autoTranslate"),
        show_tooltip: flag("showAutoTranslateTooltip"),
    })
}

pub(in crate::ui) fn on() -> bool {
    !plugins::bypassed() && plugins::with(read_in).is_some()
}

pub(in crate::ui) fn offers_translate(content: &str) -> bool {
    !content.is_empty() && on()
}

pub(in crate::ui) fn close_modal() -> bool {
    STATE.with(|c| {
        let mut st = c.borrow_mut();
        st.picking_field = None;
        if st.modal_open {
            st.modal_open = false;
            true
        } else {
            false
        }
    })
}

fn secret_for(cfg: &Cfg) -> String {
    match cfg.service {
        TranslateService::DeeplFree | TranslateService::DeeplPro => cfg.deepl_key.clone(),
        TranslateService::Kagi => cfg.kagi_session.clone(),
        TranslateService::Google => String::new(),
    }
}

fn lang_name(code: &str) -> &str {
    LANGUAGES
        .iter()
        .find(|(c, _)| c.eq_ignore_ascii_case(code))
        .map_or(code, |(_, name)| *name)
}

fn resolved_pair(input: &str, output: &str) -> (String, String) {
    let src = resolve_lang_code(input);
    let tgt = resolve_lang_code(output);
    (
        if src.is_empty() { "auto".to_owned() } else { src },
        if tgt.is_empty() { "en".to_owned() } else { tgt },
    )
}

enum Outgoing {
    PassThrough(Option<SideSend>),
    Queued,
}

fn should_intercept_outgoing(cfg: Option<&Cfg>, bypassed: bool, content: &str) -> bool {
    !bypassed
        && !content.trim().is_empty()
        && cfg.is_some_and(|c| c.auto_translate)
}

impl Root {
    pub(in crate::ui) fn translate_start_message(&mut self, message: Id, content: String) {
        if plugins::bypassed() {
            return;
        }
        let Some(cfg) = plugins::with(read_in) else {
            return;
        };
        if content.trim().is_empty() {
            return;
        }
        let (source, target) = resolved_pair(&cfg.received_input, &cfg.received_output);
        let _ = self.requests.send(Request::PluginTranslateExt {
            key: format!("{RX_PREFIX}{message}"),
            service: cfg.service,
            secret: secret_for(&cfg),
            source,
            target,
            text: content,
        });
    }

    pub(in crate::ui) fn translate_intercept_outgoing(
        &mut self,
        content: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        matches!(self.queue_outgoing_translation(content, None, cx), Outgoing::Queued)
    }

    pub(in crate::ui) fn translate_intercept_side_outgoing(
        &mut self,
        channel: Id,
        content: &str,
        send: SideSend,
        cx: &mut Context<Self>,
    ) -> Option<SideSend> {
        match self.queue_outgoing_translation(content, Some((channel, send)), cx) {
            Outgoing::PassThrough(send) => send,
            Outgoing::Queued => None,
        }
    }

    /// Returns `Outgoing::Queued` when outgoing translation was queued, or `Outgoing::PassThrough`
    /// with the original `SideSend` (if any) so the caller sends the message immediately.
    fn queue_outgoing_translation(
        &mut self,
        content: &str,
        side: Option<(Id, SideSend)>,
        cx: &mut Context<Self>,
    ) -> Outgoing {
        let bypassed = plugins::bypassed();
        let cfg = (!bypassed).then(|| plugins::with(read_in)).flatten();
        if !should_intercept_outgoing(cfg.as_ref(), bypassed, content) {
            return Outgoing::PassThrough(side.map(|(_, send)| send));
        }
        let cfg = cfg.expect("checked by should_intercept_outgoing");
        let seq = STATE.with(|c| {
            let mut st = c.borrow_mut();
            st.next_tx += 1;
            let seq = st.next_tx;
            st.pending_tx.insert(
                seq,
                PendingTx {
                    content: content.to_owned(),
                    side,
                },
            );
            seq
        });
        let (source, target) = resolved_pair(&cfg.sent_input, &cfg.sent_output);
        let _ = self.requests.send(Request::PluginTranslateExt {
            key: format!("{TX_PREFIX}{seq}"),
            service: cfg.service,
            secret: secret_for(&cfg),
            source,
            target,
            text: content.to_owned(),
        });
        if cfg.show_tooltip {
            STATE.with(|c| {
                c.borrow_mut().auto_notice = Some("Auto-translating outgoing message...".into());
            });
        }
        cx.notify();
        Outgoing::Queued
    }

    pub(in crate::ui) fn translate_fetched(
        &mut self,
        key: &str,
        body: &Value,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(msg_str) = key.strip_prefix(RX_PREFIX) {
            if let (Ok(id), Some(true), Some(text)) = (
                msg_str.parse::<Id>(),
                body["ok"].as_bool(),
                body["text"].as_str(),
            ) {
                let src = body["src"].as_str().unwrap_or("auto").to_owned();
                STATE.with(|c| {
                    let mut st = c.borrow_mut();
                    if st.shown_rx.len() >= MAX_SHOWN_RX
                        && !st.shown_rx.contains_key(&id)
                        && let Some(evict) = st.shown_rx.keys().next().copied()
                    {
                        st.shown_rx.remove(&evict);
                    }
                    st.shown_rx.insert(id, (src, text.to_owned()));
                });
            } else if let Some(err) = body["error"].as_str() {
                self.put_app_toast(err.to_owned(), true, cx);
            }
            cx.notify();
            return true;
        }
        if let Some(seq_str) = key.strip_prefix(TX_PREFIX) {
            let seq = seq_str.parse::<u64>().unwrap_or(0);
            let pending = STATE.with(|c| c.borrow_mut().pending_tx.remove(&seq));
            STATE.with(|c| c.borrow_mut().auto_notice = None);
            let translated = if body["ok"].as_bool() == Some(true) {
                body["text"].as_str().map(str::to_owned)
            } else {
                if let Some(err) = body["error"].as_str() {
                    self.put_app_toast(err.to_owned(), true, cx);
                }
                None
            };
            if let Some(pending) = pending {
                let text = translated.unwrap_or(pending.content);
                match pending.side {
                    Some((channel, send)) => {
                        self.start_local_send(channel, text, send.files, send.reply, Vec::new());
                    }
                    None => self.send_bypass_warning(text),
                }
            }
            cx.notify();
            return true;
        }
        false
    }

    pub(in crate::ui) fn translate_accessory(
        &self,
        message: &Message,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        use crate::inline::{BoxStyle, Piece};
        if !on() {
            STATE.with(|c| c.borrow_mut().shown_rx.clear());
            return None;
        }
        let (src, text) = STATE.with(|c| c.borrow().shown_rx.get(&message.id).cloned())?;
        let size = self.chat_font_size();
        let line = (size * 1.375).round();
        let emoji = (22. * size / 16.).round();
        let muted: gpui::Hsla = color("--text-muted").into();
        let plain = |text: String| dc_markdown::Span {
            text,
            style: dc_markdown::Style {
                italic: true,
                ..dc_markdown::Style::default()
            },
            kind: dc_markdown::Kind::Text,
        };
        let mut spans: Vec<dc_markdown::Span> = Vec::new();
        for (index, block) in dc_markdown::parse(&text).iter().enumerate() {
            if index > 0 {
                spans.push(plain("\n".to_owned()));
            }
            match block {
                dc_markdown::Block::Code { text, .. } => spans.push(plain(text.clone())),
                other => spans.extend(super::super::block_spans(other).iter().cloned().map(
                    |mut span| {
                        span.style.italic = true;
                        span
                    },
                )),
            }
        }
        let links = super::super::link_runs(&spans);
        let mut pieces: Vec<Piece> = Vec::with_capacity(spans.len() + 4);
        let mut badge = self.piece(&plain(String::new()), muted, size, 400., emoji);
        badge.boxed = Some(BoxStyle {
            picture: None,
            icon: Some((
                "icons/plugin_translate.svg".into(),
                px(16.),
                px(16. + size / 4.),
            )),
            padding_x: px(0.),
            height: px(16.),
            top: px((line - 16.) / 2. - 1.),
            background: gpui::Hsla::transparent_black(),
            border: gpui::Hsla::transparent_black(),
            radius: px(0.),
            text_line_height: px(line),
            text_top: px(0.),
            ..BoxStyle::default()
        });
        pieces.push(badge);
        pieces.extend(
            spans
                .iter()
                .map(|span| self.piece(span, muted, size, 400., emoji)),
        );
        pieces.push(self.piece(
            &plain(format!(" (translated from {} — ", lang_name(&src))),
            muted,
            size,
            400.,
            emoji,
        ));
        let dismiss_at = pieces.len();
        let mut dismiss = self.piece(
            &plain("Dismiss".to_owned()),
            color("--text-link").into(),
            size,
            400.,
            emoji,
        );
        dismiss.hover_underline = true;
        pieces.push(dismiss);
        pieces.push(self.piece(&plain(")".to_owned()), muted, size, 400., emoji));
        let id = message.id;
        let root = cx.weak_entity();
        Some(
            div()
                .id(SharedString::from(format!("vc-trans-acc-{id}")))
                .mt(px(size / 2.))
                .min_w(px(0.))
                .child(
                    crate::inline::inline(pieces, px(line))
                        .direction(crate::inline::Direction::AutoLeft)
                        .on_piece_click(move |piece, _, cx| {
                            if piece == dismiss_at {
                                STATE.with(|c| c.borrow_mut().shown_rx.remove(&id));
                                let _ = root.update(cx, |_, cx| cx.notify());
                            } else if let Some(Some((url, label))) =
                                piece.checked_sub(1).and_then(|at| links.get(at)).cloned()
                            {
                                let _ = root.update(cx, |this, cx| this.follow_link(&url, &label, cx));
                            }
                        }),
                )
                .into_any_element(),
        )
    }

    pub(in crate::ui) fn translate_composer_button(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let cfg = (!plugins::bypassed())
            .then(|| plugins::with(read_in))
            .flatten()?;
        let tip = STATE
            .with(|c| c.borrow().auto_notice.clone())
            .unwrap_or_else(|| {
                if cfg.auto_translate {
                    "Translate (Auto-Translate ON — Shift+Click or Right-Click to toggle)".into()
                } else {
                    "Translate Settings (Shift+Click or Right-Click to toggle Auto-Translate)"
                        .into()
                }
            });
        let btn = div()
            .id("vc-translate-composer-btn")
            .size(px(32.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.))
            .cursor_pointer()
            .hover(|s| s.bg(color("--background-mod-subtle")))
            .child(icon(
                "plugin_translate",
                18.,
                if cfg.auto_translate {
                    "--text-brand"
                } else {
                    "--interactive-icon-default"
                },
            ))
            .on_mouse_up(
                gpui::MouseButton::Right,
                cx.listener(|_, _, _, cx| {
                    plugins::update(|s| {
                        let cur = s.value(ID, "autoTranslate") == Value::Bool(true);
                        s.set_value(ID, "autoTranslate", &Value::Bool(!cur));
                    });
                    cx.notify();
                }),
            )
            .on_click(cx.listener(|this, ev: &gpui::ClickEvent, _, cx| {
                this.tip = None;
                if ev.modifiers().shift {
                    plugins::update(|s| {
                        let cur = s.value(ID, "autoTranslate") == Value::Bool(true);
                        s.set_value(ID, "autoTranslate", &Value::Bool(!cur));
                    });
                } else {
                    STATE.with(|c| c.borrow_mut().modal_open = true);
                }
                cx.notify();
            }));
        Some(
            self.with_tip(
                "vc-translate-composer-tip",
                Tip::body(Body::Text(tip.into()), Side::Top),
                btn,
                cx,
            )
            .into_any_element(),
        )
    }

    pub(in crate::ui) fn translate_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let cfg = (!plugins::bypassed())
            .then(|| plugins::with(read_in))
            .flatten()?;
        let (open, picking) = STATE.with(|c| {
            let st = c.borrow();
            (st.modal_open, st.picking_field)
        });
        if !open {
            return None;
        }
        let rows: [(&'static str, &'static str, &str); 4] = [
            (
                "receivedInput",
                "Incoming Source Language",
                &cfg.received_input,
            ),
            (
                "receivedOutput",
                "Incoming Target Language",
                &cfg.received_output,
            ),
            ("sentInput", "Outgoing Source Language", &cfg.sent_input),
            ("sentOutput", "Outgoing Target Language", &cfg.sent_output),
        ];
        let mut body = div().px(px(20.)).pb(px(16.)).flex().flex_col().gap(px(10.));
        if let Some(field_key) = picking {
            let allow_auto = field_key.ends_with("Input");
            body = body
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight(600.))
                        .text_color(color("--text-muted"))
                        .child(format!("Choose language for {field_key}:")),
                )
                .child(
                    div()
                        .id("vc-trans-lang-list")
                        .h(px(240.))
                        .max_h(px(240.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .children(
                            LANGUAGES
                                .iter()
                                .filter(|(code, _)| allow_auto || *code != "auto")
                                .map(|(code, label)| {
                                    let code_str = *code;
                                    div()
                                        .id(SharedString::from(format!("tr-lang-{code_str}")))
                                        .h(px(28.))
                                        .px(px(10.))
                                        .rounded(px(6.))
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .hover(|s| s.bg(color("--interactive-background-hover")))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            plugins::update(|s| {
                                                s.set_value(ID, field_key, &Value::from(code_str));
                                            });
                                            this.sync_plugin_text_field(
                                                ID,
                                                field_key,
                                                code_str,
                                                cx,
                                            );
                                            STATE.with(|c| c.borrow_mut().picking_field = None);
                                            cx.notify();
                                        }))
                                        .child(
                                            div()
                                                .text_size(px(13.))
                                                .text_color(color("--text-strong"))
                                                .child(*label),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(color("--text-muted"))
                                                .child(*code),
                                        )
                                }),
                        ),
                );
        } else {
            for (k, label, cur) in rows {
                body = body.child(
                    div()
                        .id(SharedString::from(format!("tr-row-{k}")))
                        .p(px(10.))
                        .rounded(px(8.))
                        .bg(color("--background-surface-higher"))
                        .border_1()
                        .border_color(color("--border-subtle"))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_between()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            STATE.with(|c| c.borrow_mut().picking_field = Some(k));
                            cx.notify();
                        }))
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(color("--text-strong"))
                                .child(label),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight(600.))
                                .text_color(color("--text-link"))
                                .child({
                                    let code = resolve_lang_code(cur);
                                    format!("{} ({code})", lang_name(&code))
                                }),
                        ),
                );
            }
            body = body.child(
                div()
                    .id("tr-auto-toggle")
                    .mt(px(4.))
                    .p(px(10.))
                    .rounded(px(8.))
                    .bg(color("--background-surface-higher"))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .on_click(cx.listener(|_, _, _, cx| {
                        plugins::update(|s| {
                            let cur = s.value(ID, "autoTranslate") == Value::Bool(true);
                            s.set_value(ID, "autoTranslate", &Value::Bool(!cur));
                        });
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(color("--text-strong"))
                            .child("Auto-Translate Outgoing Messages"),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight(700.))
                            .text_color(color(if cfg.auto_translate {
                                "--text-feedback-positive"
                            } else {
                                "--text-muted"
                            }))
                            .child(if cfg.auto_translate { "ON" } else { "OFF" }),
                    ),
            );
        }
        let card = plugin_modal::shell("translate-modal", 400.)
            .child(plugin_modal::header(
                "Translate",
                Some("Configure translation languages & auto-translate".into()),
                cx.listener(|_, _, _, cx| {
                    close_modal();
                    cx.notify();
                }),
            ))
            .child(body)
            .child(plugin_modal::footer(vec![plugin_modal::primary_button(
                "tr-done",
                if picking.is_some() { "Back" } else { "Done" },
                cx.listener(move |_, _, _, cx| {
                    if picking.is_some() {
                        STATE.with(|c| c.borrow_mut().picking_field = None);
                    } else {
                        close_modal();
                    }
                    cx.notify();
                }),
            )]));
        Some(plugin_modal::backdrop(
            "tr-modal-backdrop",
            card,
            cx.listener(|_, _, _, cx| {
                close_modal();
                cx.notify();
            }),
        ))
    }

    pub(in crate::ui) fn translate_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .child(
                action_chip(
                    "tr-open-modal",
                    "Customize Languages & Auto-Translate",
                    true,
                    false,
                )
                .on_click(cx.listener(|_, _, _, cx| {
                    STATE.with(|c| c.borrow_mut().modal_open = true);
                    cx.notify();
                })),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_by_default_and_reads_all_settings() {
        let mut state = State::default();
        assert!(read_in(&state).is_none());
        state.set_enabled(ID, true);
        let cfg = read_in(&state).expect("enabled");
        assert_eq!(cfg.received_input, "auto");
        assert_eq!(cfg.received_output, "en");
        assert_eq!(cfg.sent_input, "auto");
        assert_eq!(cfg.sent_output, "en");
        assert_eq!(cfg.service, TranslateService::Google);
        assert!(cfg.deepl_key.is_empty());
        assert!(cfg.kagi_session.is_empty());
        assert!(!cfg.auto_translate);
        assert!(cfg.show_tooltip);
    }

    #[test]
    fn outgoing_intercepts_only_when_auto_translate_is_on() {
        let mut state = State::default();
        state.set_enabled(ID, true);
        let off = read_in(&state).expect("enabled");
        assert!(!should_intercept_outgoing(None, false, "hello"));
        assert!(!should_intercept_outgoing(Some(&off), false, "hello"));
        assert!(!should_intercept_outgoing(Some(&off), true, "hello"));
        assert!(!should_intercept_outgoing(Some(&off), false, "   "));
        let mut on = off;
        on.auto_translate = true;
        assert!(should_intercept_outgoing(Some(&on), false, "hello"));
        assert!(!should_intercept_outgoing(Some(&on), true, "hello"));
        assert!(!should_intercept_outgoing(Some(&on), false, ""));
    }
}
