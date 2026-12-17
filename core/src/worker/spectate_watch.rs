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

use super::damage_watch::image;
use super::{Playing, STATE_IN_PROGRESS, Shared, below_normal_priority, lock, rejuv_claim};
use crate::entities::{self, Entity, Names};
use crate::game_process::game_pid;
use crate::players::{self, MatchPlayer, Offsets};
use crate::process::GameProcess;
use crate::rules;
use crate::view::Objectives;
use crate::watching::{
    self, CONTROLLER, OBSERVER_OWNER_AT, OBSERVER_PAWN, OBSERVER_SERVICES_AT, RULES_AT, RULES_PROXY, TARGET_BYTES, TARGET_FROM,
    Watching,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::info;

/// Called with the match watched each time it changes, and with None once
/// no match is watched.
pub type OnWatching = Arc<dyn Fn(Option<Watching>) + Send + Sync + 'static>;

const EVERY: Duration = Duration::from_secs(1);
/// How long to wait before looking in client.dll for the entity system
/// again when it was not found (the game still starting).
const SYSTEM_RETRY: Duration = Duration::from_secs(10);

/// One player object as read now, with its hero pawn's handle.
struct Seat {
    at: usize,
    player: MatchPlayer,
    pawn: Option<u32>,
}

struct Watch {
    pid: u32,
    process: GameProcess,
    system: Option<usize>,
    system_looked: Option<Instant>,
    names: Names,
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
            system: None,
            system_looked: None,
            names: Names::default(),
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

    /// The game's entities now, the entity system found again when it no
    /// longer reads as one.
    fn entities(&mut self) -> Vec<Entity> {
        let read = |a: usize, b: &mut [u8]| self.process.read(a, b);
        if let Some(system) = self.system
            && !entities::is_system(&read, system)
        {
            info!("Spectating: the entity system at {system:#x} no longer reads as one; looking for it again");
            self.system = None;
            self.names = Names::default();
        }
        if self.system.is_none() && self.system_looked.is_none_or(|at| at.elapsed() >= SYSTEM_RETRY) {
            self.system_looked = Some(Instant::now());
            let started = Instant::now();
            if let Some(client) = self.process.module("client.dll") {
                let img = image(&self.process, client);
                let read = |a: usize, b: &mut [u8]| self.process.read(a, b);
                self.system = entities::find_system(&img, &read);
                match self.system {
                    Some(s) => info!("Spectating: the entity system found at {s:#x} in {} ms", started.elapsed().as_millis()),
                    None => info!("Spectating: no entity system in client.dll yet"),
                }
            }
        }
        let read = |a: usize, b: &mut [u8]| self.process.read(a, b);
        self.system.map(|s| entities::walk(&read, s)).unwrap_or_default()
    }

    /// The pawn the spectator's camera follows, and the game time: of the
    /// observer pawns, the one whose observer object follows someone.
    fn followed_pawn(&mut self, all: &[Entity]) -> Option<(u32, Option<f32>)> {
        let read = |a: usize, b: &mut [u8]| self.process.read(a, b);
        let observers: Vec<usize> = self.names.named(&read, all, OBSERVER_PAWN).iter().map(|e| e.at).collect();
        observers.into_iter().find_map(|pawn| {
            let services = self.word(pawn + OBSERVER_SERVICES_AT)?;
            let mut words = [0_u8; TARGET_BYTES];
            (self.read_bytes(services + TARGET_FROM, &mut words) == TARGET_BYTES).then_some(())?;
            let followed = watching::followed(&words)?;
            Some((followed, self.observer_time(services, pawn)))
        })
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
        let controllers: Vec<usize> = self.names.named(&read, all, CONTROLLER).iter().map(|e| e.at).collect();
        let mut buf = vec![0_u8; players::OBJECT_BYTES];
        controllers
            .into_iter()
            .filter_map(|at| {
                if self.read_bytes(at, &mut buf) < players::OBJECT_BYTES {
                    return None;
                }
                let player = players::player_at(&buf, 0, Offsets::CURRENT, ours)?;
                Some(Seat { at, pawn: players::hero_pawn_handle(read, at), player })
            })
            .collect()
    }

    /// The rules object of a match in progress, with its rules.
    fn rules_now(&mut self, all: &[Entity]) -> Option<(usize, rules::Rules)> {
        let read = |a: usize, b: &mut [u8]| self.process.read(a, b);
        let proxies: Vec<usize> = self.names.named(&read, all, RULES_PROXY).iter().map(|e| e.at).collect();
        let mut obj = [0_u8; rules::READ_BYTES];
        proxies.into_iter().find_map(|proxy| {
            let at = self.word(proxy + RULES_AT)?;
            (self.read_bytes(at, &mut obj) == obj.len())
                .then(|| rules::parse(&obj))
                .flatten()
                .filter(|r| r.state == STATE_IN_PROGRESS)
                .map(|r| (at, r))
        })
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
        let all = self.entities();
        let (pawn, game_time) = self.followed_pawn(&all)?;
        let seats = self.seats(&all, ours);
        let players_now: Vec<MatchPlayer> = seats.iter().map(|s| s.player.clone()).collect();
        if watching::seated(&players_now) {
            return None;
        }
        let pairs: Vec<(MatchPlayer, Option<u32>)> = seats.iter().map(|s| (s.player.clone(), s.pawn)).collect();
        let followed = watching::watched(&pairs, pawn).cloned()?;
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
