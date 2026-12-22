//! Worker-side banlist and watchlist alert evaluation for party events.

use std::collections::{HashMap, HashSet};

use realmhound_core::settings::{BanlistWarningMode, PartySettings, WatchlistWarningMode};
use realmhound_core::watchlist::{PlayerStatus, Watchlist};
use realmhound_core::GameEvent;

use super::contract::{LiveEventView, PartyView};

/// Tracks players already warned in the current party stay for "Only once" mode.
#[derive(Default)]
pub(crate) struct PartyAlertTracker {
    pub(crate) last_party_rev: u64,
    party_id: Option<i32>,
    member_names: HashMap<i16, String>,
    alerted_banned: HashSet<String>,
    alerted_watched: HashSet<String>,
}

impl PartyAlertTracker {
    pub(crate) fn clear(&mut self) {
        self.party_id = None;
        self.member_names.clear();
        self.alerted_banned.clear();
        self.alerted_watched.clear();
    }

    pub(crate) fn on_member_left_by_id(&mut self, player_id: i16) {
        if let Some(name) = self.member_names.remove(&player_id) {
            self.alerted_banned.remove(&name);
            self.alerted_watched.remove(&name);
        }
    }

    pub(crate) fn sync_party(&mut self, party: &PartyView) {
        self.last_party_rev = party.rev;
        if party.members.is_empty() && party.party_id == 0 {
            self.clear();
            return;
        }
        if party.party_id != 0 && self.party_id != Some(party.party_id) {
            self.party_id = Some(party.party_id);
            self.member_names.clear();
            self.alerted_banned.clear();
            self.alerted_watched.clear();
        }
        self.member_names.clear();
        for m in &party.members {
            self.member_names.insert(m.player_id, m.name.clone());
        }
        let current: HashSet<&str> = party.members.iter().map(|m| m.name.as_str()).collect();
        self.alerted_banned.retain(|n| current.contains(n.as_str()));
        self.alerted_watched
            .retain(|n| current.contains(n.as_str()));
    }
}

#[derive(Default)]
pub(crate) struct PartyAlertOutcome {
    pub(crate) alerts: Vec<LiveEventView>,
    pub(crate) banlist_alerted: bool,
    pub(crate) watchlist_alerted: bool,
}

/// Banlist and watchlist alerts carried by a party event.
pub(crate) fn party_alerts(
    watchlist: &Watchlist,
    party_settings: &PartySettings,
    tracker: &mut PartyAlertTracker,
    event: &GameEvent,
    local_leader: bool,
) -> PartyAlertOutcome {
    let mut outcome = PartyAlertOutcome::default();
    if !party_settings.mod_tools {
        return outcome;
    }

    let check_member =
        |name: &str, tracker: &mut PartyAlertTracker, out: &mut PartyAlertOutcome| match watchlist
            .check_player(name)
        {
            PlayerStatus::Banned => match party_settings.banlist_warning {
                BanlistWarningMode::Off => {}
                BanlistWarningMode::OnEveryPortalChange => {
                    tracker.alerted_banned.insert(name.to_string());
                    out.alerts.push(LiveEventView::KickAlert {
                        name: name.to_string(),
                    });
                    out.banlist_alerted = true;
                }
                BanlistWarningMode::OnlyOnce => {
                    if tracker.alerted_banned.insert(name.to_string()) {
                        out.alerts.push(LiveEventView::KickAlert {
                            name: name.to_string(),
                        });
                        out.banlist_alerted = true;
                    }
                }
            },
            PlayerStatus::Watched => match party_settings.watchlist_warning {
                WatchlistWarningMode::Off => {}
                WatchlistWarningMode::OnlyOnce => {
                    if tracker.alerted_watched.insert(name.to_string()) {
                        out.alerts.push(LiveEventView::WatchAlert {
                            name: name.to_string(),
                        });
                        out.watchlist_alerted = true;
                    }
                }
            },
            PlayerStatus::Normal => {}
        };

    match event {
        GameEvent::PartyListReceived(info) => {
            if info.party_id != 0 && tracker.party_id != Some(info.party_id) {
                tracker.party_id = Some(info.party_id);
                tracker.member_names.clear();
                tracker.alerted_banned.clear();
                tracker.alerted_watched.clear();
            }
            tracker.member_names.clear();
            for p in &info.party_players {
                tracker.member_names.insert(p.id, p.name.clone());
            }
            let current: HashSet<&str> =
                info.party_players.iter().map(|p| p.name.as_str()).collect();
            tracker
                .alerted_banned
                .retain(|n| current.contains(n.as_str()));
            tracker
                .alerted_watched
                .retain(|n| current.contains(n.as_str()));
            for player in &info.party_players {
                check_member(&player.name, tracker, &mut outcome);
            }
        }
        GameEvent::PartyMemberJoined(member) => {
            tracker
                .member_names
                .insert(member.player_id, member.name.clone());
            check_member(&member.name, tracker, &mut outcome);
        }
        GameEvent::PartyJoinRequestResponse(response) if local_leader && response.state == 1 => {
            match watchlist.check_player(&response.player_name) {
                PlayerStatus::Banned if party_settings.banlist_warning.is_enabled() => {
                    outcome.alerts.push(LiveEventView::JoinRequestAlert {
                        name: response.player_name.clone(),
                    });
                    outcome.banlist_alerted = true;
                }
                PlayerStatus::Watched if party_settings.watchlist_warning.is_enabled() => {
                    outcome.alerts.push(LiveEventView::WatchJoinRequestAlert {
                        name: response.player_name.clone(),
                    });
                    outcome.watchlist_alerted = true;
                }
                _ => {}
            }
        }
        _ => {}
    }
    outcome
}
