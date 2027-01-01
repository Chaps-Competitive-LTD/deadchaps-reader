//! The spectating thread (see [`crate::watching`]): the match the player
//! watches without a seat in it, and which player the camera follows, read
//! once a second once the app asks for it.
//!
//! Everything is reached through the game's entity list
//! ([`crate::entities`]): the entity system is found once per game from
//! client.dll (a fraction of a second), and each read walks it (about a
//! millisecond) for the controllers, the observer pawns and the rules entity.
//! So a match is read within a second of the camera reaching it, and nothing
//! looks through the game's memory. The entity list is the world the game
//! has loaded, so it alone says whether we play: nothing is sent while our
//! own player holds a seat among those read (the camera following a
//! teammate then is us dead in our own match). The players' thread is not
//! asked: it can take our leftover hideout object for a seat (seen live on
//! 17 Dec 2026, which kept this thread silent through a spectated match).
//!
//! While a match is watched, the followed player's team and object stand in
//! for ours in the objectives thread (`Shared::watched`), which dates the
//! rift and the buffs by them.

use super::world::World;
use super::{Playing, STATE_IN_PROGRESS, Shared, below_normal_priority, lock, rejuv_claim};
use crate::entities::Entity;
use crate::game_process::game_pid;
use crate::players::{self, MatchPlayer, Offsets};
use crate::process::GameProcess;
use crate::rules;
use crate::view::Objectives;
use crate::watching::{
    self, OBSERVER_OWNER_AT, OBSERVER_PAWN, OBSERVER_SERVICES_AT, TARGET_BYTES, TARGET_FROM, Watching,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::info;

/// Called with the match watched each time it changes, and with None once
/// no match is watched.
pub type OnWatching = Arc<dyn Fn(Option<Watching>) + Send + Sync + 'static>;

const EVERY: Duration = Duration::from_secs(1);

/// One player object as read now, with its hero pawn's handle.
struct Seat {
    at: usize,
    player: MatchPlayer,
    pawn: Option<u32>,
}

struct Watch {
    pid: u32,
    process: GameProcess,
    world: World,
    /// The followed player's game time, and when it first read so.
    game_time: Option<(f32, Instant)>,
    /// The rejuvenator credits held at the last read, and the clock it was
    /// claimed at (`rejuv_claim`).
    rejuv: (Option<u32>, Option<f32>),
    /// The player followed at the last read, for the log.
    followed: Option<u32>,
}

impl Watch {
    fn open(pid: u32) -> Option<Self> {
        let process = GameProcess::open(pid)?;
        Some(Self {
            pid,
            process,
            world: World::new("Spectating"),
            game_time: None,
            rejuv: (None, None),
            followed: None,
        })
    }

    fn read_bytes(&self, at: usize, buf: &mut [u8]) -> usize {
        self.process.read(at, buf)
    }

    fn word(&self, at: usize) -> Option<usize> {
        let mut b = [0_u8; 8];
        (self.read_bytes(at, &mut b) == 8).then(|| usize::try_from(u64::from_le_bytes(b)).ok()).flatten().filter(|&p| p >= 0x10000)
    }

    /// The pawn the spectator's camera follows, of the observer pawns the
    /// one whose observer object follows someone, and the game time. With
    /// the camera following nobody, the game time alone, from any of them.
    fn followed_pawn(&mut self, all: &[Entity]) -> (Option<u32>, Option<f32>) {
        let read = |a: usize, b: &mut [u8]| self.process.read(a, b);
        let observers: Vec<usize> = self.world.names.named(&read, all, OBSERVER_PAWN).iter().map(|e| e.at).collect();
        let mut any_time = None;
        for pawn in observers {
            let Some(services) = self.word(pawn + OBSERVER_SERVICES_AT) else {
                continue;
            };
            let mut words = [0_u8; TARGET_BYTES];
            if self.read_bytes(services + TARGET_FROM, &mut words) != TARGET_BYTES {
                continue;
            }
            let time = self.observer_time(services, pawn);
            if let Some(followed) = watching::followed(&words) {
                return (Some(followed), time);
            }
            any_time = any_time.or(time);
        }
        (None, any_time)
    }

    /// The game time on the observer object's owner, else on its pawn
    /// (`watching::OBSERVER_OWNER_AT`).
    fn observer_time(&self, services: usize, pawn: usize) -> Option<f32> {
        let time_at = |t: usize| {
            let mut b = [0_u8; 4];
            (self.read_bytes(t, &mut b) == 4).then(|| watching::observer_time(b)).flatten()
        };
        self.word(services + OBSERVER_OWNER_AT)
            .and_then(|o| time_at(o + players::GAME_TIME))
            .or_else(|| time_at(pawn + players::GAME_TIME))
    }

    fn seats(&mut self, all: &[Entity], ours: u32) -> Vec<Seat> {
        let read = |a: usize, b: &mut [u8]| self.process.read(a, b);
        self.world
            .players(&read, all, ours)
            .into_iter()
            .map(|(at, player)| Seat { at, pawn: players::hero_pawn_handle(read, at), player })
            .collect()
    }

    /// The rules object of a match in progress, with its rules.
    fn rules_now(&mut self, all: &[Entity]) -> Option<(usize, rules::Rules)> {
        let read = |a: usize, b: &mut [u8]| self.process.read(a, b);
        self.world.rules(&read, all).filter(|(_, r)| r.state == STATE_IN_PROGRESS)
    }

    fn objectives(&mut self, at: usize, r: rules::Rules, game_time: f32) -> Objectives {
        let first = match self.game_time {
            Some((was, since)) if was == game_time => since,
            _ => Instant::now(),
        };
        self.game_time = Some((game_time, first));
        let mut tail = [0_u8; rules::CLOCK_BYTES];
        let clock_now = (self.read_bytes(at + rules::CLOCK_AT, &mut tail) == tail.len()).then(|| rules::parse_clock(&tail)).flatten();
        let now = game_time;
        let (clock, paused) = rules::match_clock(now, r.game_start, clock_now);
        self.rejuv.1 = rejuv_claim(self.rejuv.0, r.rejuv_held(), self.rejuv.1, clock);
        self.rejuv.0 = Some(r.rejuv_held());
        Objectives {
            game_start: r.game_start,
            now,
            clock,
            paused,
            boss_kills: r.boss_kills,
            next_boss: r.next_boss,
            rejuv_claimed: self.rejuv.1,
            read_unix_ms: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            rejuv_credits: r.rejuv,
        }
    }

    /// The match watched now, if one is; also keeps `Shared::watched`.
    fn read(&mut self, shared: &Shared, ours: u32) -> Option<Watching> {
        let all = self.world.entities(&self.process);
        let (pawn, game_time) = self.followed_pawn(&all);
        if pawn.is_none() && self.followed.is_none() {
            return None;
        }
        let seats = self.seats(&all, ours);
        let players_now: Vec<MatchPlayer> = seats.iter().map(|s| s.player.clone()).collect();
        if watching::seated(&players_now) {
            return None;
        }
        let pairs: Vec<(MatchPlayer, Option<u32>)> = seats.iter().map(|s| (s.player.clone(), s.pawn)).collect();
        let followed = watching::read_by(&pairs, pawn, self.followed).cloned()?;
        let read = |a: usize, b: &mut [u8]| self.process.read(a, b);
        let mut seated: Vec<MatchPlayer> = seats
            .iter()
            .filter(|s| matches!(s.player.team, 2 | 3) && !s.player.is_us)
            .map(|s| {
                let mut p = s.player.clone();
                p.entity_index = players::entity_index(read, s.at);
                if p.account_id == followed.account_id {
                    p.statue_buffs = players::statue_buffs(read, s.at + Offsets::CURRENT.player_data);
                }
                p
            })
            .collect();
        // `players::merge_players` keeps only a match with us in it; here
        // none is ours, so one object a player, in seat order.
        seated.sort_by_key(|p| (p.team, p.slot));
        seated.dedup_by_key(|p| p.account_id);
        let rules_now = self.rules_now(&all);
        let objectives = match (rules_now, game_time) {
            (Some((at, r)), Some(t)) => Some(self.objectives(at, r, t)),
            _ => None,
        };
        let entity = seated.iter().find(|p| p.account_id == followed.account_id).and_then(|p| p.entity_index);
        *lock(&shared.watched) = match (rules_now, self.game_time) {
            (Some((at, _)), Some(game_time)) => Some(Playing { rules: at, game_time, team: followed.team, us: entity }),
            _ => None,
        };
        if self.followed != Some(followed.account_id) {
            info!(
                "Spectating: following slot {} (hero {}, team {}), {} players read, rules {}, game time {:?}",
                followed.slot,
                followed.hero_id,
                followed.team,
                seated.len(),
                if rules_now.is_some() { "in progress" } else { "not read" },
                game_time
            );
            self.followed = Some(followed.account_id);
        }
        Some(Watching { account_id: followed.account_id, players: seated, objectives })
    }
}

pub(super) fn run(shared: &Shared, exe: &str, on_watching: &OnWatching) {
    below_normal_priority();
    let mut watch: Option<Watch> = None;
    let mut sent: Option<Watching> = None;
    loop {
        let control = *lock(&shared.control);
        if control.stop {
            return;
        }
        let wanted = control.enabled && control.allowed && shared.want_watching.load(Ordering::Relaxed);
        let pid = if wanted { game_pid(exe) } else { None };
        match pid {
            None => watch = None,
            Some(pid) if watch.as_ref().is_none_or(|w| w.pid != pid) => watch = Watch::open(pid),
            Some(_) => {}
        }
        let ours = shared.our_account.load(Ordering::Relaxed);
        let now = watch.as_mut().and_then(|w| w.read(shared, ours));
        if now.is_none() {
            *lock(&shared.watched) = None;
            if let Some(w) = watch.as_mut()
                && w.followed.take().is_some()
            {
                info!("Spectating: no match watched now");
                w.game_time = None;
                w.rejuv = (None, None);
            }
        }
        // Sent each second while a match is watched (its clock moves), and
        // once when it stops.
        if now.is_some() || sent.is_some() {
            on_watching(now.clone());
        }
        sent = now;
        shared.wait(EVERY);
    }
}
