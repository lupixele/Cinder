//! Deterministic synthetic Discord `Id` (`u64`) mapping for WhatsApp JIDs and messages.
//!
//! Discord snowflakes have bit 63 clear until well past year 2100. Tagging all WhatsApp
//! entities with top nibble `0xE` (`WA_TAG`) guarantees O(1) collision-free routing without
//! touching real Discord servers or DMs.

const WA_MASK: u64 = 0xF000_0000_0000_0000;
const WA_TAG: u64 = 0xE000_0000_0000_0000;

const KIND_MASK: u64 = 0xFF00_0000_0000_0000;
const KIND_USER: u64 = 0xE100_0000_0000_0000;
const KIND_DM: u64 = 0xE200_0000_0000_0000;
const KIND_GROUP_DM: u64 = 0xE300_0000_0000_0000;
const KIND_GUILD: u64 = 0xE400_0000_0000_0000;
const KIND_CHANNEL: u64 = 0xE500_0000_0000_0000;
const KIND_MESSAGE: u64 = 0xE800_0000_0000_0000;

/// Discord epoch (2015-01-01T00:00:00Z) in Unix milliseconds.
const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaIdKind {
    User,
    Dm,
    GroupDm,
    Guild,
    Channel,
    Message,
}

/// Returns `true` if `id` belongs to the synthetic WhatsApp namespace.
#[inline]
pub const fn is_wa_id(id: u64) -> bool {
    (id & WA_MASK) == WA_TAG
}

/// Returns the WhatsApp entity kind for `id`, or `None` for normal Discord IDs.
#[inline]
pub const fn kind_of(id: u64) -> Option<WaIdKind> {
    match id & KIND_MASK {
        KIND_USER => Some(WaIdKind::User),
        KIND_DM => Some(WaIdKind::Dm),
        KIND_GROUP_DM => Some(WaIdKind::GroupDm),
        KIND_GUILD => Some(WaIdKind::Guild),
        KIND_CHANNEL => Some(WaIdKind::Channel),
        KIND_MESSAGE => Some(WaIdKind::Message),
        _ => None,
    }
}

/// 64-bit FNV-1a hash (stable across Rust versions and process restarts).
const fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    hash
}

fn entity_id(kind_tag: u64, key: &str) -> u64 {
    let hash = fnv1a_64(key.as_bytes()) & 0x00FF_FFFF_FFFF_FFFF;
    kind_tag | hash.max(1)
}

pub fn user_id(jid: &str) -> u64 {
    entity_id(KIND_USER, jid)
}

pub fn dm_channel_id(jid: &str) -> u64 {
    entity_id(KIND_DM, jid)
}

pub fn group_dm_channel_id(jid: &str) -> u64 {
    entity_id(KIND_GROUP_DM, jid)
}

pub fn community_guild_id(jid: &str) -> u64 {
    entity_id(KIND_GUILD, jid)
}

pub fn community_channel_id(jid: &str) -> u64 {
    entity_id(KIND_CHANNEL, jid)
}

pub fn message_time_ms(id: u64) -> u64 {
    if kind_of(id) == Some(WaIdKind::Message) {
        ((id >> 14) & ((1u64 << 42) - 1)) + DISCORD_EPOCH_MS
    } else {
        0
    }
}

/// Monotonic synthetic message ID ordered by Unix millisecond timestamp (`ts_ms`),
/// with a 14-bit deterministic tie-breaker derived from `(chat_jid, wa_msg_id)`.
pub fn message_id(chat_jid: &str, wa_msg_id: &str, ts_ms: u64) -> u64 {
    let rel_ms = ts_ms.saturating_sub(DISCORD_EPOCH_MS) & ((1u64 << 42) - 1);
    let mut tie = fnv1a_64(chat_jid.as_bytes());
    for b in wa_msg_id.as_bytes() {
        tie ^= *b as u64;
        tie = tie.wrapping_mul(0x0100_0000_01b3);
    }
    let tie14 = tie & ((1u64 << 14) - 1);
    KIND_MESSAGE | (rel_ms << 14) | tie14
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_tagged_and_distinct_from_discord() {
        assert!(!is_wa_id(1_234_567_890_123_456_789));
        let u = user_id("15551234567@s.whatsapp.net");
        let d = dm_channel_id("15551234567@s.whatsapp.net");
        let g = group_dm_channel_id("120363000000000000@g.us");
        let c = community_guild_id("120363111111111111@g.us");
        let ch = community_channel_id("120363222222222222@g.us");
        assert!(is_wa_id(u) && kind_of(u) == Some(WaIdKind::User));
        assert!(is_wa_id(d) && kind_of(d) == Some(WaIdKind::Dm));
        assert!(is_wa_id(g) && kind_of(g) == Some(WaIdKind::GroupDm));
        assert!(is_wa_id(c) && kind_of(c) == Some(WaIdKind::Guild));
        assert!(is_wa_id(ch) && kind_of(ch) == Some(WaIdKind::Channel));
        assert_ne!(u, d);
    }

    #[test]
    fn message_ids_preserve_chronological_order() {
        let older = message_id("1555@s.whatsapp.net", "AAA", 1_700_000_000_000);
        let newer = message_id("1555@s.whatsapp.net", "BBB", 1_700_000_001_000);
        assert!(is_wa_id(older) && kind_of(older) == Some(WaIdKind::Message));
        assert!(newer > older);
        assert_eq!(message_time_ms(newer), 1_700_000_001_000);
    }
}
