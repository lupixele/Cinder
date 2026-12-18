//! MultiServerVC: connect to voice channels in multiple different servers simultaneously
//! by pairing each additional server VC with its own lightweight gateway and voice pipeline.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Config {
    pub auto_keep_other_servers: bool,
    pub mute_extra_by_default: bool,
    pub deafen_extra_by_default: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JoinRoute {
    /// Normal single-call behavior (`Root::call`).
    Primary,
    /// Clicking the channel already held by an extra session: focus it without reconnecting.
    AlreadyExtra,
    /// Open or switch an additional server VC session in `Root::extra_calls`.
    Extra { self_mute: bool, self_deaf: bool },
}

pub(crate) fn config() -> Option<Config> {
    if !super::on("MultiServerVC") {
        return None;
    }
    Some(super::with(|s| Config {
        auto_keep_other_servers: s
            .value("MultiServerVC", "autoKeepOtherServers")
            .as_bool()
            .unwrap_or(true),
        mute_extra_by_default: s
            .value("MultiServerVC", "muteExtraByDefault")
            .as_bool()
            .unwrap_or(false),
        deafen_extra_by_default: s
            .value("MultiServerVC", "deafenExtraByDefault")
            .as_bool()
            .unwrap_or(false),
    }))
}

/// Decides whether joining `(target_guild, target_channel)` uses the primary call or an extra session.
pub(crate) fn classify_join(
    primary_guild: Option<u64>,
    extra_channels: &[(u64, u64)],
    target_guild: u64,
    target_channel: u64,
    force_extra: bool,
    cfg: Option<Config>,
) -> JoinRoute {
    let Some(cfg) = cfg else {
        return JoinRoute::Primary;
    };
    if target_guild == 0 {
        return JoinRoute::Primary;
    }
    if extra_channels
        .iter()
        .any(|&(g, ch)| g == target_guild && ch == target_channel)
    {
        return JoinRoute::AlreadyExtra;
    }
    let already_extra_guild = extra_channels.iter().any(|&(g, _)| g == target_guild);
    let has_other_primary = primary_guild.is_some_and(|g| g != target_guild);
    let use_extra = already_extra_guild
        || (force_extra && primary_guild != Some(target_guild))
        || (cfg.auto_keep_other_servers && has_other_primary);
    if use_extra {
        JoinRoute::Extra {
            self_mute: cfg.mute_extra_by_default || cfg.deafen_extra_by_default,
            self_deaf: cfg.deafen_extra_by_default,
        }
    } else {
        JoinRoute::Primary
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CFG: Config = Config {
        auto_keep_other_servers: true,
        mute_extra_by_default: false,
        deafen_extra_by_default: false,
    };

    #[test]
    fn disabled_or_dm_always_routes_to_primary() {
        assert_eq!(
            classify_join(Some(1), &[], 2, 20, false, None),
            JoinRoute::Primary
        );
        assert_eq!(
            classify_join(Some(1), &[], 0, 99, true, Some(CFG)),
            JoinRoute::Primary
        );
    }

    #[test]
    fn other_server_routes_to_extra_when_primary_is_open() {
        assert_eq!(
            classify_join(Some(1), &[], 2, 20, false, Some(CFG)),
            JoinRoute::Extra {
                self_mute: false,
                self_deaf: false,
            }
        );
        assert_eq!(
            classify_join(Some(1), &[], 1, 11, false, Some(CFG)),
            JoinRoute::Primary
        );
    }

    #[test]
    fn manual_auto_off_respects_force_extra_and_existing_extra_guild() {
        let manual = Config {
            auto_keep_other_servers: false,
            mute_extra_by_default: false,
            deafen_extra_by_default: true,
        };
        assert_eq!(
            classify_join(Some(1), &[], 2, 20, false, Some(manual)),
            JoinRoute::Primary
        );
        assert_eq!(
            classify_join(Some(1), &[], 2, 20, true, Some(manual)),
            JoinRoute::Extra {
                self_mute: true,
                self_deaf: true,
            }
        );
        assert_eq!(
            classify_join(Some(1), &[(2, 20)], 2, 20, false, Some(manual)),
            JoinRoute::AlreadyExtra
        );
        assert_eq!(
            classify_join(Some(1), &[(2, 20)], 2, 21, false, Some(manual)),
            JoinRoute::Extra {
                self_mute: true,
                self_deaf: true,
            }
        );
    }
}
