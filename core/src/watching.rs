//! Spectating: the match the player watches without a seat in it, and which
//! player the camera follows.
//!
//! Measured live on 17 Dec 2026 over two spectated matches (read-only probes,
//! `examples/spectate_*.rs`). A spectated match holds all twelve player
//! objects, read whole by [`crate::players::find_players`]; ours is not among
//! them. The camera's player is held by `CCitadelPlayer_ObserverServices`:
//! the followed hero's pawn handle at +0x4C and again at +0x68, both moving
//! with each switch of player (grug, Rem, AidanBY in turn). The game keeps
//! three such objects; only the spectator's had +0x68 set, the other two held
//! 0xFFFFFFFF there and their own pawn at +0x4C. The pawn handle is the one
//! a player object holds as `m_hHeroPawn` ([`crate::players::hero_pawn_handle`]).
//!
//! All of it is reached through the entity list ([`crate::entities`],
//! measured the same day): the controllers are the entities named
//! `CONTROLLER`, each spectator's camera an entity named `OBSERVER_PAWN`
//! holding its observer object at `OBSERVER_SERVICES_AT`, and the rules
//! object hangs off the entity named `RULES_PROXY` at `RULES_AT`.

use crate::players::MatchPlayer;
use crate::view::Objectives;
use serde::{Deserialize, Serialize};

/// The observer services class, as its type information spells it.
pub const OBSERVER_CLASS: &[u8] = b".?AVCCitadelPlayer_ObserverServices@@\0";
/// Where an observer object's two copies of the followed pawn sit, read in
/// one go from `TARGET_FROM`.
pub const TARGET_FROM: usize = 0x4C;
const TARGET_AT: usize = 0x4C - TARGET_FROM;
const FOLLOWED_AT: usize = 0x68 - TARGET_FROM;
pub const TARGET_BYTES: usize = FOLLOWED_AT + 4;
const NO_HANDLE: u32 = 0xFFFF_FFFF;
/// Designer names in the entity list.
pub const CONTROLLER: &str = "citadel_player_controller";
pub const OBSERVER_PAWN: &str = "observer";
pub const RULES_PROXY: &str = "citadel_gamerules";
/// On an observer pawn: its observer object. Six observer pawns in a
/// spectated match, one an observer object following someone: ours.
pub const OBSERVER_SERVICES_AT: usize = 0xE98;
/// On the rules entity: the rules object `crate::rules` reads.
pub const RULES_AT: usize = 0x5F0;
/// The game time, rising a second a second. The players' objects of a
/// spectated match all hold 0 where ours holds it (`players::GAME_TIME`, the
/// entity's simulation time, sent for the local player only). Measured live
/// on 17 Dec 2026: the object an observer object points to at
/// `OBSERVER_OWNER_AT` (its observer pawn) holds it at `players::GAME_TIME`.
pub const OBSERVER_OWNER_AT: usize = 0x8;
/// Game times past this are not a match's (as `players::MAX_GAME_TIME`).
const MOST_TIME: f32 = 4.0 * 3600.0;

/// The game time an observer object holds, from its four bytes.
pub fn observer_time(bytes: [u8; 4]) -> Option<f32> {
    Some(f32::from_le_bytes(bytes)).filter(|t| t.is_finite() && (0.0..MOST_TIME).contains(t) && *t > 0.0)
}

/// The match being watched, sent by the reader each time it changes; None
/// once no match is watched.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Watching {
    /// The player the camera follows.
    pub account_id: u32,
    /// Everyone seated in the match, the followed player with their statue
    /// buffs. None of them is marked as ours.
    pub players: Vec<MatchPlayer>,
    /// The match timers, while the rules read a match in progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objectives: Option<Objectives>,
}

fn u32_at(buf: &[u8], at: usize) -> Option<u32> {
    buf.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// The pawn an observer object follows, from its `TARGET_BYTES` at
/// `TARGET_FROM`: set, and the same in both copies. None for an observer
/// that follows no one (the other players' own).
pub fn followed(words: &[u8]) -> Option<u32> {
    let followed = u32_at(words, FOLLOWED_AT)?;
    (followed != NO_HANDLE && followed != 0 && u32_at(words, TARGET_AT)? == followed).then_some(followed)
}

/// Whether our own player is seated in the match read: then the camera
/// following someone is us dead and watching a teammate, not spectating.
/// Our object left over from the hideout sits in no lane.
pub fn seated(players: &[MatchPlayer]) -> bool {
    players.iter().any(|p| p.is_us && p.slot > 0 && p.lane.is_some_and(|l| l > 0))
}

/// The followed player among `players`, each with its hero pawn's handle.
pub fn watched(players: &[(MatchPlayer, Option<u32>)], pawn: u32) -> Option<&MatchPlayer> {
    players.iter().find(|(p, h)| *h == Some(pawn) && !p.is_us).map(|(p, _)| p)
}

/// The player a spectated match is read by: the one the camera follows, or,
/// while it follows nobody (flying free, or between two players), the one it
/// followed `last`, for as long as they are seated in the world loaded. A
/// camera free for one read used to end the match watched, which emptied the
/// overlay and began its graphs again (31 Dec 2026).
pub fn read_by(players: &[(MatchPlayer, Option<u32>)], pawn: Option<u32>, last: Option<u32>) -> Option<&MatchPlayer> {
    match pawn {
        Some(pawn) => watched(players, pawn),
        None => players.iter().map(|(p, _)| p).find(|p| Some(p.account_id) == last && !p.is_us),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(target: u32, followed: u32) -> Vec<u8> {
        let mut w = vec![0_u8; TARGET_BYTES];
        w[TARGET_AT..TARGET_AT + 4].copy_from_slice(&target.to_le_bytes());
        w[FOLLOWED_AT..FOLLOWED_AT + 4].copy_from_slice(&followed.to_le_bytes());
        w
    }

    fn player(account_id: u32, is_us: bool, slot: u8, lane: Option<u8>) -> MatchPlayer {
        MatchPlayer {
            account_id,
            name: String::new(),
            team: 2,
            slot,
            hero_id: 7,
            level: 1,
            net_worth: 0,
            kills: 0,
            deaths: 0,
            assists: 0,
            rank_badge: None,
            lane,
            entity_index: None,
            game_time: None,
            is_us,
            ult: None,
            hero_damage: None,
            own: None,
            statue_buffs: None,
            health: None,
            hero_build: None,
        }
    }

    #[test]
    fn only_an_observer_following_someone_in_both_copies_counts() {
        // the spectator's, as read live: AidanBY's pawn in both
        assert_eq!(followed(&words(0x00ba_0053, 0x00ba_0053)), Some(0x00ba_0053));
        // the other two: their own pawn, nobody followed
        assert_eq!(followed(&words(0x0107_004b, NO_HANDLE)), None);
        assert_eq!(followed(&words(0x0107_004b, 0)), None);
        // the copies disagree mid switch: wait for the next read
        assert_eq!(followed(&words(0x00ba_0053, 0x013d_8052)), None);
        assert_eq!(followed(&[0_u8; 4]), None, "too short to read");
    }

    #[test]
    fn our_hideout_leftover_is_no_seat_but_a_lane_is() {
        assert!(!seated(&[player(1, true, 1, None), player(2, false, 3, Some(4))]));
        assert!(!seated(&[player(1, true, 1, Some(0))]));
        assert!(seated(&[player(1, true, 1, Some(4))]));
        assert!(!seated(&[player(2, false, 1, Some(4))]), "someone else's seat");
    }

    #[test]
    fn the_followed_player_is_found_by_pawn_and_never_ours() {
        let players = vec![
            (player(1, true, 1, None), Some(0x10)),
            (player(2, false, 3, Some(4)), Some(0x20)),
            (player(3, false, 9, Some(6)), None),
        ];
        assert_eq!(watched(&players, 0x20).map(|p| p.account_id), Some(2));
        assert_eq!(watched(&players, 0x10), None);
        assert_eq!(watched(&players, 0x30), None);
    }

    #[test]
    fn a_free_camera_keeps_the_player_it_last_followed() {
        let players = vec![(player(2, false, 3, Some(4)), Some(0x20)), (player(3, false, 9, Some(6)), Some(0x30))];
        let by = |pawn, last| read_by(&players, pawn, last).map(|p| p.account_id);
        assert_eq!(by(Some(0x30), Some(2)), Some(3), "the camera's own player first");
        assert_eq!(by(None, Some(2)), Some(2));
        assert_eq!(by(None, None), None, "nobody followed yet");
        assert_eq!(by(None, Some(9)), None, "not in the world loaded now");
        assert_eq!(read_by(&[], None, Some(2)), None, "no world loaded");
        assert_eq!(read_by(&[(player(2, true, 3, None), None)], None, Some(2)), None, "never ours");
    }

    #[test]
    fn an_observer_time_is_a_running_game_time() {
        assert_eq!(observer_time(1342.375_f32.to_le_bytes()), Some(1342.375));
        // the players' objects of a spectated match hold 0
        assert_eq!(observer_time(0.0_f32.to_le_bytes()), None);
        assert_eq!(observer_time(f32::NAN.to_le_bytes()), None);
        assert_eq!(observer_time((5.0 * 3600.0_f32).to_le_bytes()), None);
    }
}
