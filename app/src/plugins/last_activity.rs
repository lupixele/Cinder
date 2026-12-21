//! LastActivity persistent store, timestamp helpers, and formatting.
//!
//! Tracks when each user was last seen online/active and when they last sent a message,
//! persisting across restarts under `data_dir()/last_activity.json`.

use dc_state::Id;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_USERS: usize = 4000;
const SAVE_INTERVAL_SECS: i64 = 15;
const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UserActivity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_online_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message_channel: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message_id: Option<Id>,
}

impl UserActivity {
    pub(crate) fn latest_touch(&self) -> i64 {
        self.last_online_at
            .unwrap_or(0)
            .max(self.last_message_at.unwrap_or(0))
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct ActivityStore {
    #[serde(default)]
    pub entries: HashMap<Id, UserActivity>,
    #[serde(skip)]
    loaded: bool,
    #[serde(skip)]
    last_saved_at: i64,
    #[serde(skip)]
    dirty: bool,
}

static STORE: OnceLock<Mutex<ActivityStore>> = OnceLock::new();

fn store() -> &'static Mutex<ActivityStore> {
    STORE.get_or_init(|| Mutex::new(ActivityStore::default()))
}

pub(crate) fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs() as i64
}

pub(crate) fn snowflake_unix_secs(id: Id) -> i64 {
    let ms = ((id >> 22) as i64) + DISCORD_EPOCH_MS;
    ms / 1000
}

fn store_path() -> Option<PathBuf> {
    if cfg!(test) || crate::storage::is_capture_run() || crate::storage::settings_writes_blocked() {
        return None;
    }
    crate::storage::data_dir().map(|dir| dir.join("last_activity.json"))
}

fn load_from_disk(state: &mut ActivityStore) {
    if state.loaded {
        return;
    }
    state.loaded = true;
    let Some(path) = store_path() else {
        return;
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return;
    };
    if let Ok(parsed) = serde_json::from_str::<HashMap<Id, UserActivity>>(&raw) {
        state.entries = parsed;
        state.evict_excess();
    }
}

fn persist_if_due(state: &mut ActivityStore, now_secs: i64, force: bool) {
    if !state.dirty {
        return;
    }
    if !force && now_secs.saturating_sub(state.last_saved_at) < SAVE_INTERVAL_SECS {
        return;
    }
    let Some(path) = store_path() else {
        state.dirty = false;
        state.last_saved_at = now_secs;
        return;
    };
    let Ok(json) = serde_json::to_string(&state.entries) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    if let Ok(mut file) = std::fs::File::create(&tmp)
        && file.write_all(json.as_bytes()).is_ok()
        && file.sync_all().is_ok()
        && std::fs::rename(&tmp, &path).is_ok()
    {
        state.dirty = false;
        state.last_saved_at = now_secs;
    }
}

impl ActivityStore {
    fn evict_excess(&mut self) {
        if self.entries.len() <= MAX_USERS {
            return;
        }
        let mut by_age: Vec<(Id, i64)> = self
            .entries
            .iter()
            .map(|(uid, entry)| (*uid, entry.latest_touch()))
            .collect();
        by_age.sort_by_key(|(_, ts)| *ts);
        let remove_count = self.entries.len() - MAX_USERS;
        for (uid, _) in by_age.into_iter().take(remove_count) {
            self.entries.remove(&uid);
        }
    }

    pub(crate) fn observe_presence(&mut self, user_id: Id, status: &str, now_secs: i64) -> bool {
        if user_id == 0 || status.is_empty() {
            return false;
        }
        let normalized = status.to_ascii_lowercase();
        let active = normalized != "offline" && normalized != "invisible";
        let entry = self.entries.entry(user_id).or_default();
        if active {
            let changed = entry.last_status.as_deref() != Some(normalized.as_str())
                || entry
                    .last_online_at
                    .is_none_or(|prev| now_secs.saturating_sub(prev) >= 30);
            entry.last_online_at = Some(now_secs);
            entry.last_status = Some(normalized);
            if changed {
                self.dirty = true;
            }
            self.evict_excess();
            return changed;
        }
        // Transitioning from online/idle/dnd to offline captures exact go-offline timestamp.
        let was_active = entry
            .last_status
            .as_deref()
            .is_some_and(|prev| prev != "offline" && prev != "invisible");
        if was_active {
            entry.last_online_at = Some(now_secs);
            entry.last_status = Some("offline".to_owned());
            self.dirty = true;
            return true;
        }
        false
    }

    pub(crate) fn record_message(
        &mut self,
        user_id: Id,
        timestamp_secs: i64,
        channel_id: Id,
        message_id: Id,
    ) -> bool {
        if user_id == 0 || channel_id == 0 || message_id == 0 {
            return false;
        }
        let entry = self.entries.entry(user_id).or_default();
        let newer = match (entry.last_message_at, entry.last_message_id) {
            (Some(prev_ts), Some(prev_id)) => {
                timestamp_secs > prev_ts || (timestamp_secs == prev_ts && message_id > prev_id)
            }
            (Some(prev_ts), None) => timestamp_secs >= prev_ts,
            _ => true,
        };
        if !newer {
            return false;
        }
        entry.last_message_at = Some(timestamp_secs);
        entry.last_message_channel = Some(channel_id);
        entry.last_message_id = Some(message_id);
        self.dirty = true;
        self.evict_excess();
        true
    }
}

pub(crate) fn observe_presence(user_id: Id, status: &str, force_save: bool) {
    let now = now_unix_secs();
    if let Ok(mut guard) = store().lock() {
        load_from_disk(&mut guard);
        if guard.observe_presence(user_id, status, now) {
            persist_if_due(&mut guard, now, force_save);
        }
    }
}

pub(crate) fn record_message(user_id: Id, timestamp_secs: i64, channel_id: Id, message_id: Id) {
    let now = now_unix_secs();
    if let Ok(mut guard) = store().lock() {
        load_from_disk(&mut guard);
        if guard.record_message(user_id, timestamp_secs, channel_id, message_id) {
            persist_if_due(&mut guard, now, false);
        }
    }
}

pub(crate) fn get_user(user_id: Id) -> Option<UserActivity> {
    let mut guard = store().lock().ok()?;
    load_from_disk(&mut guard);
    guard.entries.get(&user_id).cloned()
}

pub(crate) fn format_relative(now_secs: i64, then_secs: i64) -> String {
    let diff = now_secs.saturating_sub(then_secs);
    if diff < 60 {
        "Just now".to_owned()
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86_400 {
        format!("{}h ago", diff / 3600)
    } else if diff < 86_400 * 7 {
        format!("{}d ago", diff / 86_400)
    } else {
        format!("{}w ago", diff / (86_400 * 7))
    }
}

pub(crate) fn format_timestamp(then_secs: i64, show_relative: bool, now_secs: i64) -> String {
    let Some(utc) = chrono::DateTime::from_timestamp(then_secs, 0) else {
        return format_relative(now_secs, then_secs);
    };
    let local = utc.with_timezone(&chrono::Local);
    let today = chrono::Local::now().date_naive();
    let date = local.date_naive();
    let exact = if date == today {
        local.format("Today at %-I:%M %p").to_string()
    } else if date.succ_opt() == Some(today) {
        local.format("Yesterday at %-I:%M %p").to_string()
    } else {
        local.format("%b %-d, %Y %-I:%M %p").to_string()
    };
    if show_relative {
        format!("{} \u{2022} {exact}", format_relative(now_secs, then_secs))
    } else {
        exact
    }
}

pub(crate) fn status_label(status: &str) -> &'static str {
    match status {
        "online" => "Online now",
        "idle" => "Idle now",
        "dnd" => "Do Not Disturb",
        _ => "Offline",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence_and_message_tracking_update_and_preserve_last_online() {
        let mut s = ActivityStore::default();
        assert!(s.observe_presence(42, "online", 1_000));
        assert_eq!(s.entries[&42].last_online_at, Some(1_000));
        assert_eq!(s.entries[&42].last_status.as_deref(), Some("online"));

        // Throttled repeats within 30s when status unchanged don't rewrite unnecessarily.
        assert!(!s.observe_presence(42, "online", 1_010));
        assert!(s.observe_presence(42, "idle", 1_020));
        assert_eq!(s.entries[&42].last_online_at, Some(1_020));

        // Transitioning offline captures exact go-offline time; repeating offline leaves it intact.
        assert!(s.observe_presence(42, "offline", 1_500));
        assert_eq!(s.entries[&42].last_online_at, Some(1_500));
        assert!(!s.observe_presence(42, "offline", 2_000));
        assert_eq!(s.entries[&42].last_online_at, Some(1_500));

        // Newer messages replace older ones; stale ones are ignored.
        assert!(s.record_message(42, 1_400, 10, 500));
        assert!(!s.record_message(42, 1_300, 11, 400));
        assert!(s.record_message(42, 1_600, 12, 600));
        let entry = &s.entries[&42];
        assert_eq!(entry.last_message_at, Some(1_600));
        assert_eq!(entry.last_message_channel, Some(12));
        assert_eq!(entry.last_message_id, Some(600));
    }

    #[test]
    fn snowflake_and_relative_formatting_work() {
        // Snowflake 175928847299117063 -> Discord epoch + (175928847299117063 >> 22) ms = ~2016-04-30
        let ts = snowflake_unix_secs(175_928_847_299_117_063);
        assert_eq!(ts, 1_462_015_105);
        assert_eq!(format_relative(1_030, 1_000), "Just now");
        assert_eq!(format_relative(1_300, 1_000), "5m ago");
        assert_eq!(format_relative(8_200, 1_000), "2h ago");
        assert_eq!(format_relative(173_800, 1_000), "2d ago");
        assert_eq!(status_label("dnd"), "Do Not Disturb");
    }

    #[test]
    fn eviction_caps_at_max_users() {
        let mut s = ActivityStore::default();
        for i in 1..=(MAX_USERS as u64 + 25) {
            s.observe_presence(i, "online", 10_000 + i as i64);
        }
        assert_eq!(s.entries.len(), MAX_USERS);
        assert!(!s.entries.contains_key(&1));
        assert!(s.entries.contains_key(&(MAX_USERS as u64 + 25)));
    }
}
