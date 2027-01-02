//! ChannelBadges (`src/equicordplugins/channelBadges`, GPL-3.0-or-later):
//! draws channel type and status badges next to channel and thread rows in the sidebar.

use super::super::profile_editor::colour::PluginColour;
use super::super::tooltip::{Body, Side, Tip};
use super::super::{Root, color};
use crate::plugins::channel_badges::{
    BadgeSpec, LOCKED_BADGE_ID, NSFW_BADGE_ID, RULES_BADGE_ID, ResolvedBadge, UNKNOWN_BADGE_ID,
    parse_hex_color, resolve_badges,
};
use crate::plugins::{Setting, State};
use dc_state::Channel;
use gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    Styled, div, prelude::FluentBuilder as _, px, rgba,
};
use serde_json::Value;

const ID: &str = "ChannelBadges";

fn read_specs_in(state: &State) -> Option<(bool, Vec<BadgeSpec>)> {
    state.is_on(ID).then(|| settings_in(state))
}

/// The settings as they are, with the plugin on or off: the one switch and every badge, in the order of its settings.
fn settings_in(state: &State) -> (bool, Vec<BadgeSpec>) {
    let flag = |k: &str| state.value(ID, k) == Value::Bool(true);
    let text = |k: &str| state.value(ID, k).as_str().unwrap_or_default().to_owned();
    let row = |type_id, enabled, label, badge_color, text_color, default_label| BadgeSpec {
        type_id,
        enabled,
        label,
        color: badge_color,
        text_color,
        default_label,
    };
    let one = flag("oneBadgePerChannel");
    let specs = vec![
        row(
            0,
            flag("showTextBadge"),
            text("textBadgeLabel"),
            text("textBadgeColor"),
            text("textBadgeTextColor"),
            dc_intl::tr("Text"),
        ),
        row(
            2,
            flag("showVoiceBadge"),
            text("voiceBadgeLabel"),
            text("voiceBadgeColor"),
            text("voiceBadgeTextColor"),
            dc_intl::t("0kBmow"),
        ),
        row(
            4,
            flag("showCategoryBadge"),
            text("categoryBadgeLabel"),
            text("categoryBadgeColor"),
            text("categoryBadgeTextColor"),
            dc_intl::tr("Category"),
        ),
        row(
            5,
            flag("showAnnouncementBadge"),
            text("announcementBadgeLabel"),
            text("announcementBadgeColor"),
            text("announcementBadgeTextColor"),
            dc_intl::tr("News"),
        ),
        row(
            10,
            flag("showAnnouncementThreadBadge"),
            text("announcementThreadBadgeLabel"),
            text("announcementThreadBadgeColor"),
            text("announcementThreadBadgeTextColor"),
            dc_intl::tr("News Thread"),
        ),
        row(
            11,
            flag("showPublicThreadBadge"),
            text("publicThreadBadgeLabel"),
            text("publicThreadBadgeColor"),
            text("publicThreadBadgeTextColor"),
            dc_intl::tr("Thread"),
        ),
        row(
            12,
            flag("showPrivateThreadBadge"),
            text("privateThreadBadgeLabel"),
            text("privateThreadBadgeColor"),
            text("privateThreadBadgeTextColor"),
            dc_intl::tr("Private Thread"),
        ),
        row(
            13,
            flag("showStageBadge"),
            text("stageBadgeLabel"),
            text("stageBadgeColor"),
            text("stageBadgeTextColor"),
            dc_intl::t("word.stage"),
        ),
        row(
            14,
            flag("showDirectoryBadge"),
            text("directoryBadgeLabel"),
            text("directoryBadgeColor"),
            text("directoryBadgeTextColor"),
            dc_intl::t("word.directory"),
        ),
        row(
            15,
            flag("showForumBadge"),
            text("forumBadgeLabel"),
            text("forumBadgeColor"),
            text("forumBadgeTextColor"),
            dc_intl::tr("Forum"),
        ),
        row(
            16,
            flag("showMediaBadge"),
            text("mediaBadgeLabel"),
            text("mediaBadgeColor"),
            text("mediaBadgeTextColor"),
            dc_intl::tr("Media"),
        ),
        row(
            NSFW_BADGE_ID,
            flag("showNSFWBadge"),
            text("nsfwBadgeLabel"),
            text("nsfwBadgeColor"),
            text("nsfwBadgeTextColor"),
            dc_intl::tr("NSFW"),
        ),
        row(
            LOCKED_BADGE_ID,
            flag("showLockedBadge"),
            text("lockedBadgeLabel"),
            text("lockedBadgeColor"),
            text("lockedBadgeTextColor"),
            dc_intl::tr("Locked"),
        ),
        row(
            RULES_BADGE_ID,
            flag("showRulesBadge"),
            text("rulesBadgeLabel"),
            text("rulesBadgeColor"),
            text("rulesBadgeTextColor"),
            dc_intl::tr("Rules"),
        ),
        row(
            UNKNOWN_BADGE_ID,
            flag("showUnknownBadge"),
            text("unknownBadgeLabel"),
            text("unknownBadgeColor"),
            text("unknownBadgeTextColor"),
            dc_intl::t("yWkgeO"),
        ),
    ];
    (one, specs)
}

pub(super) fn badges_for(
    channel_type: u64,
    is_locked: bool,
    is_nsfw: bool,
    is_rules: bool,
) -> Vec<ResolvedBadge> {
    if crate::plugins::bypassed() {
        return Vec::new();
    }
    let kept = crate::plugins::kept(read_specs_in);
    let Some((one, specs)) = &*kept else {
        return Vec::new();
    };
    resolve_badges(channel_type, is_locked, is_nsfw, is_rules, *one, specs)
}

fn channel_type_number(channel: &Channel) -> u64 {
    match channel.kind {
        dc_state::ChannelKind::Text => 0,
        dc_state::ChannelKind::Voice => 2,
        dc_state::ChannelKind::Category => 4,
        dc_state::ChannelKind::Other(n) => n,
    }
}

/// A badge as the sidebar draws it.
fn chip(badge: &ResolvedBadge) -> Div {
    let packed = |[r, g, b]: [u8; 3]| rgba(u32::from_be_bytes([r, g, b, 0xff]));
    // The fill of a badge without a colour is light in a light theme, where white could not be read.
    let plain = if badge.rgb.is_some() { "--white" } else { "--text-strong" };
    div()
        .px(px(4.))
        .h(px(15.))
        .rounded(px(crate::ui::theme_radius(4.)))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .text_size(px(10.))
        .line_height(px(12.))
        .font_weight(FontWeight(600.))
        .text_color(badge.text_color().map_or_else(|| color(plain), packed))
        .bg(badge.rgb.map_or_else(|| color("--background-mod-strong"), packed))
        .child(badge.label.clone())
}

fn render_badge_pills(
    root: &Root,
    key_prefix: String,
    badges: Vec<ResolvedBadge>,
    cx: &mut Context<Root>,
) -> Option<AnyElement> {
    if badges.is_empty() {
        return None;
    }
    let children = badges.into_iter().map(|badge| {
        let chip = chip(&badge).id(SharedString::from(format!("{key_prefix}-{}", badge.id)));
        root.with_tip(
            format!("{key_prefix}-tip-{}", badge.id),
            Tip::body(Body::Text(badge.tooltip.into()), Side::Top),
            chip,
            cx,
        )
        .into_any_element()
    });
    Some(
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(3.))
            .children(children)
            .into_any_element(),
    )
}

impl Root {
    pub(in crate::ui) fn channel_badges_for_channel(
        &self,
        channel: &Channel,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let is_locked = !self.can_in_channel(channel, dc_state::permissions::VIEW_CHANNEL)
            || (!matches!(
                channel.kind,
                dc_state::ChannelKind::Voice | dc_state::ChannelKind::Other(13)
            ) && !self.can_in_channel(channel, dc_state::permissions::SEND_MESSAGES));
        let is_rules = self
            .current_guild()
            .and_then(|guild| guild.rules_channel_id)
            == Some(channel.id);
        let badges = badges_for(
            channel_type_number(channel),
            is_locked,
            channel.nsfw,
            is_rules,
        );
        render_badge_pills(self, format!("cb-ch-{}", channel.id), badges, cx)
    }

    pub(in crate::ui) fn channel_badges_for_thread(
        &self,
        thread: &dc_state::Thread,
        nsfw: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let is_locked = thread.locked || thread.archived;
        let badges = badges_for(thread.kind, is_locked, nsfw, false);
        render_badge_pills(self, format!("cb-th-{}", thread.id), badges, cx)
    }
}

/// The badges of [`settings_in`], as the names of their settings have them.
const NAMES: [&str; 15] = [
    "text",
    "voice",
    "category",
    "announcement",
    "announcementThread",
    "publicThread",
    "privateThread",
    "stage",
    "directory",
    "forum",
    "media",
    "nsfw",
    "locked",
    "rules",
    "unknown",
];

/// The switch, label, badge colour and text colour of the badge `name`.
fn settings_of(name: &str) -> Option<[&'static Setting; 4]> {
    let def = crate::plugins::def(ID)?;
    let named = |key: String| def.settings.iter().find(|setting| setting.key.eq_ignore_ascii_case(&key));
    Some([
        named(format!("show{name}Badge"))?,
        named(format!("{name}BadgeLabel"))?,
        named(format!("{name}BadgeColor"))?,
        named(format!("{name}BadgeTextColor"))?,
    ])
}

/// The widths of a row's label box and of its two colours, and the gap between them.
const LABEL: f32 = 120.;
const COLOUR: f32 = 112.;
const GAP: f32 = 8.;
/// What the switch, the name and the badge need beside them.
const NAME: f32 = 160.;

impl Root {
    /// A row for each badge: its switch, its name over the badge itself, its label and its two colours.
    pub(in crate::ui) fn channel_badges_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let (_, specs) = crate::plugins::with(settings_in);
        // The card's rows are 34px narrower than the page's: 16px of padding and a border on each side.
        let width = super::super::settings::panel_inner_width(self.viewport.0) - 34.;
        let one_line = width >= NAME + LABEL + 2. * COLOUR + 3. * GAP;
        let small = |text: &'static str| {
            div()
                .text_size(px(12.))
                .line_height(px(16.))
                .text_color(color("--text-muted"))
                .child(text)
        };
        let heads = div()
            .flex()
            .items_end()
            .gap(px(GAP))
            .child(div().flex_1())
            .child(small(dc_intl::tr("Label")).w(px(LABEL)))
            .child(small(dc_intl::tr("Badge color")).w(px(COLOUR)))
            .child(small(dc_intl::tr("Text color")).w(px(COLOUR)));
        let rows: Vec<_> = NAMES
            .iter()
            .zip(&specs)
            .filter_map(|(name, spec)| self.channel_badge_row(settings_of(name)?, spec, cx))
            .collect();
        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(small(dc_intl::tr("Without a text color, the text is white or dark to suit the badge.")))
            // In a narrow window the boxes go under the name, and their tooltips say which is which.
            .children(one_line.then_some(heads))
            .children(rows)
            .into_any_element()
    }

    fn channel_badge_row(
        &self,
        [show, label, badge_color, text_color]: [&'static Setting; 4],
        spec: &BadgeSpec,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let switch = self.plugin_setting_switch(ID, show.key, spec.enabled, cx);
        let preview = chip(&spec.resolve(spec.type_id, String::new()));
        let label_box = self.plugin_text_box(ID, label.key, cx)?;
        let label_box = label_box.h(px(32.)).px(px(8.)).py(px(5.));
        let mut boxes = vec![self.channel_badge_box(label, dc_intl::tr("Label"), label_box, LABEL, cx)];
        for (setting, value, head) in [
            (badge_color, &spec.color, dc_intl::tr("Badge color")),
            (text_color, &spec.text_color, dc_intl::tr("Text color")),
        ] {
            let at = PluginColour { id: ID, key: setting.key, row: None };
            let rgb = parse_hex_color(value).map(|[r, g, b]| u32::from_be_bytes([0, r, g, b]));
            let swatch = self.plugin_colour_swatch(at, rgb, 24., crate::plugins::word(setting.label), cx);
            let code = self.plugin_text_box(ID, setting.key, cx)?;
            let both = div()
                .flex()
                .items_center()
                .gap(px(4.))
                .child(swatch)
                .child(code.flex_1().min_w_0().h(px(32.)).px(px(6.)).py(px(5.)));
            boxes.push(self.channel_badge_box(setting, head, both, COLOUR, cx));
        }
        Some(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(GAP))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(NAME))
                        .flex()
                        .items_center()
                        .gap(px(GAP))
                        .child(switch)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .items_start()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(14.))
                                        .line_height(px(18.))
                                        .font_weight(FontWeight(500.))
                                        .text_color(color("--text-strong"))
                                        .child(spec.default_label),
                                )
                                .child(
                                    div()
                                        .max_w_full()
                                        .overflow_hidden()
                                        .when(!spec.enabled, |badge| badge.opacity(0.4))
                                        .child(preview),
                                ),
                        ),
                )
                .children(boxes)
                .into_any_element(),
        )
    }

    /// One box of a row, `head` in its tooltip.
    fn channel_badge_box(
        &self,
        setting: &'static Setting,
        head: &'static str,
        content: Div,
        width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.with_tip(
            format!("channel-badges-{}", setting.key),
            Tip::body(Body::Text(head.into()), Side::Top),
            content.w(px(width)),
            cx,
        )
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_state_and_settings_follow_channel_badges() {
        assert!(read_specs_in(&State::default()).is_none());
        let mut state = State::default();
        state.set_enabled(ID, true);
        let (one, specs) = read_specs_in(&state).expect("specs when enabled");
        assert!(!one);
        assert_eq!(specs.len(), 15);
        assert_eq!(resolve_badges(0, false, false, false, one, &specs).len(), 1);
    }

    /// Each row of the card shows the settings of the badge beside it.
    #[test]
    fn a_row_has_the_settings_of_its_badge() {
        for (index, name) in NAMES.iter().enumerate() {
            let [show, label, badge_color, text_color] = settings_of(name).expect("its settings");
            let mut state = State::default();
            let (_, before) = settings_in(&state);
            assert!(before[index].enabled && before[index].color.is_empty());
            assert!(before[index].text_color.is_empty(), "the text is white or dark until a colour is chosen");
            state.set_value(ID, show.key, &Value::Bool(false));
            for (setting, text) in [(label, "label"), (badge_color, "#010203"), (text_color, "#040506")] {
                state.set_value(ID, setting.key, &text.into());
            }
            let (_, after) = settings_in(&state);
            let mine = &after[index];
            assert!(!mine.enabled, "{name}");
            assert_eq!([&mine.label, &mine.color, &mine.text_color], ["label", "#010203", "#040506"]);
            for other in (0..specs_len()).filter(|other| *other != index) {
                assert_eq!(after[other], before[other], "{name}");
            }
        }
    }

    fn specs_len() -> usize {
        settings_in(&State::default()).1.len()
    }
}
