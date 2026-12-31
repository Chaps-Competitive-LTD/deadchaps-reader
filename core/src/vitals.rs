//! What the app's auto clips learn of health: our own lowest lately, and how
//! many of each team are up. Nobody's health leaves the reader but ours, and
//! who is down is on the game's own top bar.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::players::MatchPlayer;

/// How far back our lowest health reaches: past the rest between two turns
/// (5 s), so a turn's view covers every quick look since the last.
pub const LOW_FOR: Duration = Duration::from_secs(6);

/// Our health at each look of the last `LOW_FOR`.
#[derive(Default)]
pub struct LowHealth(VecDeque<(Instant, u8)>);

impl LowHealth {
    /// One look at our player. Dead, or health that did not read, starts it
    /// again: the health before a death says nothing of the life after.
    pub fn look(&mut self, us: Option<&MatchPlayer>, now: Instant) -> Option<u8> {
        match us.and_then(|p| p.health) {
            Some((health, most)) if health > 0 && most > 0 => {
                let percent = (u64::from(health) * 100 / u64::from(most)).min(100);
                self.0.push_back((now, u8::try_from(percent).unwrap_or(100)));
            }
            _ => self.0.clear(),
        }
        while self.0.front().is_some_and(|(at, _)| now.saturating_duration_since(*at) > LOW_FOR) {
            self.0.pop_front();
        }
        self.0.iter().map(|(_, percent)| *percent).min()
    }
}

/// How many of our team, us included, and of theirs are up. None unless we
/// are seated and every seat's health was read: a seat missed is not a
/// player down.
pub fn up(players: &[MatchPlayer]) -> Option<(u8, u8)> {
    let ours = players.iter().find(|p| p.is_us)?.team;
    let mut up = (0_u8, 0_u8);
    for p in players.iter().filter(|p| p.team == 2 || p.team == 3) {
        let alive = u8::from(p.health?.0 > 0);
        if p.team == ours { up.0 += alive } else { up.1 += alive }
    }
    Some(up)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn with(team: u8, slot: u8, is_us: bool, health: Option<(u32, u32)>) -> MatchPlayer {
        MatchPlayer {
            account_id: 100 + u32::from(slot),
            name: format!("p{slot}"),
            team,
            slot,
            hero_id: 7,
            level: 1,
            net_worth: 0,
            kills: 0,
            deaths: 0,
            assists: 0,
            rank_badge: None,
            lane: None,
            entity_index: None,
            game_time: None,
            is_us,
            ult: None,
            hero_damage: None,
            own: None,
            statue_buffs: None,
            health,
            hero_build: None,
        }
    }

    #[test]
    fn our_lowest_health_is_kept_a_few_seconds_and_never_past_a_death() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let us = |health| with(2, 1, true, Some((health, 2_000)));
        let mut low = LowHealth::default();
        assert_eq!(low.look(Some(&us(2_000)), at(0)), Some(100));
        assert_eq!(low.look(Some(&us(300)), at(1)), Some(15));
        assert_eq!(low.look(Some(&us(1_800)), at(6)), Some(15), "healed, and still seen by the next turn");
        assert_eq!(low.look(Some(&us(1_800)), at(8)), Some(90), "past the window");
        assert_eq!(low.look(Some(&us(100)), at(9)), Some(5));
        assert_eq!(low.look(Some(&us(0)), at(10)), None, "dead");
        assert_eq!(low.look(Some(&us(2_000)), at(11)), Some(100), "the last life is forgotten");
        assert_eq!(low.look(None, at(12)), None);
    }

    #[test]
    fn who_is_up_needs_every_seat_read() {
        let mut players: Vec<MatchPlayer> = (1..=12).map(|s| with(if s <= 6 { 2 } else { 3 }, s, s == 1, Some((900, 1_000)))).collect();
        assert_eq!(up(&players), Some((6, 6)));
        players[2].health = Some((0, 1_000));
        players[3].health = Some((0, 1_000));
        players[7].health = Some((0, 1_000));
        assert_eq!(up(&players), Some((4, 5)));
        // A caster beside the match is no player.
        players.push(with(1, 0, false, None));
        assert_eq!(up(&players), Some((4, 5)));
        players[8].health = None;
        assert_eq!(up(&players), None, "one seat not read");
        assert_eq!(up(&players[1..2]), None, "we are not seated");
    }
}
