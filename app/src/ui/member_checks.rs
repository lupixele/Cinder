//! Members known from before are asked for again. Nothing tells about somebody who leaves, or is banned, while their
//! server is not the open one, so they stayed a member until the restart, with their roles and nickname in chat and in
//! their profile. The answer names those who are gone (`not_found`).
//!
//! The official client asks like this on its Members page alone (module 579974, whose five minutes these are).

use super::Root;
use crate::net::Request;
use dc_state::Id;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long a member counts as one after the last sign of it.
const FRESH: Duration = Duration::from_secs(300);
/// The same for the person whose profile is opened.
const FRESH_IN_PROFILE: Duration = Duration::from_secs(10);
/// Between two requests for the people in chat: those who come up meanwhile go together.
const APART: Duration = Duration::from_secs(2);
/// One request names at most this many.
const MOST: usize = 100;

#[derive(Default)]
pub(super) struct MemberChecks {
    seen: HashMap<(Id, Id), Instant>,
    /// When those no longer [`FRESH`] last left `seen`.
    swept: Option<Instant>,
    asked: Option<Instant>,
}

impl MemberChecks {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    /// `user` is a member of `guild` just now.
    fn seen(&mut self, guild: Id, user: Id, now: Instant) {
        if now.duration_since(*self.swept.get_or_insert(now)) >= FRESH {
            self.swept = Some(now);
            self.seen.retain(|_, seen| now.duration_since(*seen) < FRESH);
        }
        self.seen.insert((guild, user), now);
    }

    fn is_stale(&self, guild: Id, user: Id, fresh: Duration, now: Instant) -> bool {
        self.seen
            .get(&(guild, user))
            .is_none_or(|seen| now.duration_since(*seen) >= fresh)
    }

    /// Those of `members` to ask about now.
    fn due(&mut self, guild: Id, members: impl Iterator<Item = Id>, now: Instant) -> Vec<Id> {
        if self.asked.is_some_and(|asked| now.duration_since(asked) < APART) {
            return Vec::new();
        }
        let mut due: Vec<Id> = Vec::new();
        for user in members {
            if due.len() == MOST {
                break;
            }
            if self.is_stale(guild, user, FRESH, now) && !due.contains(&user) {
                due.push(user);
            }
        }
        if !due.is_empty() {
            self.asked = Some(now);
            for user in &due {
                self.seen(guild, *user, now);
            }
        }
        due
    }
}

impl Root {
    /// Asks whether the people of `users` known as members of `guild` still are.
    pub(super) fn check_shown_members(&mut self, guild: Id, users: &[Id]) {
        let (members, me) = (&self.stores.members, self.stores.current_user.as_ref());
        let known = users
            .iter()
            .copied()
            .filter(|user| me.is_none_or(|me| me.id != *user) && members.get(guild, *user).is_some());
        let due = self.member_checks.due(guild, known, Instant::now());
        self.ask_for_members(guild, due);
    }

    /// The same for the person whose profile opens, sooner.
    pub(super) fn check_profile_member(&mut self, guild: Id, user: Id) {
        let now = Instant::now();
        if self.stores.current_user.as_ref().is_some_and(|me| me.id == user)
            || self.stores.members.get(guild, user).is_none()
            || !self.member_checks.is_stale(guild, user, FRESH_IN_PROFILE, now)
        {
            return;
        }
        self.member_checks.seen(guild, user, now);
        self.ask_for_members(guild, vec![user]);
    }

    fn ask_for_members(&self, guild: Id, user_ids: Vec<Id>) {
        if !user_ids.is_empty() {
            let _ = self.requests.send(Request::GuildMembers {
                guilds: vec![guild],
                query: String::new(),
                limit: 0,
                user_ids,
            });
        }
    }

    /// Who writes in a server is a member of it.
    pub(super) fn member_checks_event(&mut self, name: &str, data: &serde_json::Value) {
        if name != "MESSAGE_CREATE" || !data["member"].is_object() {
            return;
        }
        let id = |value: &serde_json::Value| value.as_str().and_then(|id| id.parse::<Id>().ok());
        if let (Some(guild), Some(user)) = (id(&data["guild_id"]), id(&data["author"]["id"])) {
            self.member_checks.seen(guild, user, Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_member_is_asked_about_once_in_five_minutes_and_together_with_others() {
        let (mut checks, start) = (MemberChecks::default(), Instant::now());
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        assert_eq!(checks.due(1, [5, 6, 5].into_iter(), at(0)), [5, 6]);
        // Somebody new right after waits for the next round.
        assert!(checks.due(1, [5, 6, 7].into_iter(), at(1)).is_empty());
        assert_eq!(checks.due(1, [5, 6, 7].into_iter(), at(2)), [7]);
        // Who wrote meanwhile is known to be there.
        checks.seen(1, 5, at(200));
        assert_eq!(checks.due(1, [5, 6, 7].into_iter(), at(301)), [6]);
        // The same person in another server is somebody else.
        assert_eq!(checks.due(2, [5].into_iter(), at(304)), [5]);
        assert_eq!(checks.due(3, 0..250, at(310)).len(), MOST);
    }

    #[test]
    fn who_wrote_long_ago_is_forgotten_though_no_channel_opens() {
        let (mut checks, start) = (MemberChecks::default(), Instant::now());
        for second in 0..3600 {
            checks.seen(1, second, start + Duration::from_secs(second));
        }
        assert!(checks.seen.len() as u64 <= 2 * FRESH.as_secs());
        assert!(!checks.is_stale(1, 3599, FRESH, start + Duration::from_secs(3600)));
    }
}

#[cfg(all(test, feature = "capture"))]
mod window_tests {
    use super::super::jump::first_page_tests::{CHAT, GUILD, root, with_window};
    use super::*;
    use crate::net::Update;
    use serde_json::json;

    const MEMBER: Id = 40;

    /// Banned while another server was open: nothing said so, and their profile asks.
    #[test]
    fn a_profile_asks_whether_its_person_is_still_a_member() {
        with_window(|cx| {
            let (root, mut queue, cx) = root(cx);
            root.update(cx, |root, cx| {
                root.stores.dispatch(
                    "GUILD_MEMBER_ADD",
                    &json!({"guild_id": GUILD.to_string(), "roles": [], "nick": "Nick",
                            "user": {"id": MEMBER.to_string(), "username": "someone"}}),
                );
                root.select(GUILD, Some(CHAT));
                cx.notify();
            });
            cx.run_until_parked();
            let mut asked = || {
                std::iter::from_fn(|| queue.try_recv())
                    .filter(|request| {
                        matches!(request, Request::GuildMembers { guilds, user_ids, .. }
                            if *guilds == [GUILD] && *user_ids == [MEMBER])
                    })
                    .count()
            };
            root.update(cx, |root, cx| {
                asked();
                root.open_profile(MEMBER, gpui::Bounds::default(), false, cx);
                assert_eq!(asked(), 1);
                // Pressed again at once: one question is enough.
                root.open_profile(MEMBER, gpui::Bounds::default(), false, cx);
                assert_eq!(asked(), 0);
                root.update(
                    Update::Dispatch {
                        name: "GUILD_MEMBERS_CHUNK".to_owned(),
                        data: json!({"guild_id": GUILD.to_string(), "members": [],
                                     "chunk_index": 0, "chunk_count": 1,
                                     "not_found": [MEMBER.to_string()]}),
                    },
                    cx,
                );
                assert!(root.stores.members.get(GUILD, MEMBER).is_none());
            });
        });
    }
}
