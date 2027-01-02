//! Pure-Rust WhatsApp Multi-Device bridge crate backed by `whatsapp-rust`.

pub mod cache;
pub mod ids;
pub mod media;
pub mod model;
pub mod worker;

pub use cache::WaCache;
pub use model::{
    WaAuthState, WaChat, WaChatKind, WaContact, WaMessage, WaParticipant, WaPoll, WaReaction,
    to_discord_message_json,
};
pub use worker::{JoinResult, LoadKind, WaCommand, WaEvent, WaSnapshot, spawn};
