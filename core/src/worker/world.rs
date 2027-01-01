//! The game's loaded world as its own entity list gives it: every player
//! object and the rules object in about a millisecond, without a search of
//! the game's memory ([`crate::entities`]). The spectating thread reads
//! through it each second, and the players' thread asks it before it sweeps
//! or asks for a pass to find players or the rules.

use super::damage_watch::image;
use crate::entities::{self, Entity, Names};
use crate::players::{self, MatchPlayer, Offsets};
use crate::process::GameProcess;
use crate::rules;
use crate::watching::{CONTROLLER, RULES_AT, RULES_PROXY};
use std::time::{Duration, Instant};
use tracing::info;

/// How long to wait before looking in client.dll for the entity system
/// again when it was not found (the game still starting). A look reads the
/// whole of client.dll, 0.1 to 0.3 s.
const SYSTEM_RETRY: Duration = Duration::from_secs(10);

/// What one look at the world read.
pub(super) struct Listed {
    /// Every player object, by address.
    pub players: Vec<(usize, MatchPlayer)>,
    /// The rules object, when it reads as one.
    pub rules: Option<usize>,
}

/// One game's entity system, kept between reads.
pub(super) struct World {
    /// Who reads, for the log.
    who: &'static str,
    system: Option<usize>,
    /// Where it last was. The game empties it between worlds and fills the
    /// same one again, so it is tried there before client.dll is searched.
    last: Option<usize>,
    looked: Option<Instant>,
    pub names: Names,
}

impl World {
    pub fn new(who: &'static str) -> Self {
        Self { who, system: None, last: None, looked: None, names: Names::default() }
    }

    /// Whether the last read found a world loaded.
    pub fn loaded(&self) -> bool {
        self.system.is_some()
    }

    /// The system as it reads now: kept, found again where it was, or None.
    /// True when client.dll should be searched for it.
    fn settle(&mut self, read: &impl Fn(usize, &mut [u8]) -> usize, now: Instant) -> bool {
        let who = self.who;
        if let Some(system) = self.system
            && !entities::is_system(read, system)
        {
            info!("{who}: the entity system at {system:#x} no longer reads as one; looking for it again");
            self.system = None;
            self.names = Names::default();
            // Searched for at most `SYSTEM_RETRY` from now: meanwhile it is
            // tried where it was.
            self.looked = Some(now);
        }
        if self.system.is_none()
            && let Some(last) = self.last
            && entities::is_system(read, last)
        {
            info!("{who}: the entity system reads again at {last:#x}");
            self.system = Some(last);
        }
        self.system.is_none() && self.looked.is_none_or(|at| now.duration_since(at) >= SYSTEM_RETRY)
    }

    /// The game's entities now; none while no world is loaded.
    pub fn entities(&mut self, process: &GameProcess) -> Vec<Entity> {
        let read = |a: usize, b: &mut [u8]| process.read(a, b);
        if self.settle(&read, Instant::now()) {
            self.looked = Some(Instant::now());
            let started = Instant::now();
            if let Some(client) = process.module("client.dll") {
                self.system = entities::find_system(&image(process, client), &read);
                self.last = self.system.or(self.last);
                match self.system {
                    Some(s) => info!("{}: the entity system found at {s:#x} in {} ms", self.who, started.elapsed().as_millis()),
                    None => info!("{}: no entity system in client.dll yet", self.who),
                }
            }
        }
        self.system.map(|s| entities::walk(&read, s)).unwrap_or_default()
    }

    /// Every player object in the world.
    pub fn players(
        &mut self,
        read: &impl Fn(usize, &mut [u8]) -> usize,
        all: &[Entity],
        ours: u32,
    ) -> Vec<(usize, MatchPlayer)> {
        let mut buf = vec![0_u8; players::OBJECT_BYTES];
        self.names
            .named(read, all, CONTROLLER)
            .iter()
            .filter_map(|e| {
                (read(e.at, &mut buf) == players::OBJECT_BYTES)
                    .then(|| players::player_at(&buf, 0, Offsets::CURRENT, ours))
                    .flatten()
                    .map(|p| (e.at, p))
            })
            .collect()
    }

    /// The rules object, with its rules, whatever state the match is in.
    pub fn rules(&mut self, read: &impl Fn(usize, &mut [u8]) -> usize, all: &[Entity]) -> Option<(usize, rules::Rules)> {
        let mut obj = [0_u8; rules::READ_BYTES];
        self.names.named(read, all, RULES_PROXY).iter().find_map(|proxy| {
            let mut b = [0_u8; 8];
            (read(proxy.at + RULES_AT, &mut b) == 8).then_some(())?;
            let at = usize::try_from(u64::from_le_bytes(b)).ok().filter(|&p| p >= 0x10000)?;
            (read(at, &mut obj) == obj.len()).then(|| rules::parse(&obj)).flatten().map(|r| (at, r))
        })
    }

    /// The players and the rules now; None while no world is loaded.
    pub fn look(&mut self, process: &GameProcess, ours: u32) -> Option<Listed> {
        let all = self.entities(process);
        self.loaded().then(|| {
            let read = |a: usize, b: &mut [u8]| process.read(a, b);
            Listed { players: self.players(&read, &all, ours), rules: self.rules(&read, &all).map(|(at, _)| at) }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entities::{CHUNKS_AT, ENTITY_IDENTITY_AT, HANDLE_AT, IDENTITY_BYTES, MAX_CHUNKS, NAME_AT, PER_CHUNK};
    use std::collections::BTreeMap;

    const SYSTEM: usize = 0x10_0000;
    const CHUNK: usize = 0x20_0000;
    const NAMES: usize = 0x30_0000;
    const RULES: usize = 0x80_0000;

    #[derive(Default)]
    struct Memory(BTreeMap<usize, Vec<u8>>);

    impl Memory {
        fn read(&self, at: usize, buf: &mut [u8]) -> usize {
            match self.0.range(..=at).next_back() {
                Some((base, bytes)) if at - base + buf.len() <= bytes.len() => {
                    buf.copy_from_slice(&bytes[at - base..at - base + buf.len()]);
                    buf.len()
                }
                _ => 0,
            }
        }
    }

    /// A loaded world: the world entity, a controller for each account and
    /// the rules entity.
    fn game(accounts: &[u32]) -> Memory {
        let mut m = Memory::default();
        let mut sys = vec![0_u8; CHUNKS_AT + MAX_CHUNKS * 8];
        sys[CHUNKS_AT..CHUNKS_AT + 8].copy_from_slice(&(CHUNK as u64).to_le_bytes());
        m.0.insert(SYSTEM, sys);
        let mut names = vec![0_u8; 0x200];
        for (i, n) in ["worldent", CONTROLLER, RULES_PROXY].iter().enumerate() {
            names[i * 0x40..i * 0x40 + n.len()].copy_from_slice(n.as_bytes());
        }
        m.0.insert(NAMES, names);
        let mut chunk = vec![0_u8; PER_CHUNK * IDENTITY_BYTES];
        let kinds = std::iter::once(0).chain(accounts.iter().map(|_| 1)).chain(std::iter::once(2));
        for (i, kind) in kinds.enumerate() {
            let at = 0x40_0000 + i * 0x1_0000;
            let id = i * IDENTITY_BYTES;
            chunk[id..id + 8].copy_from_slice(&(at as u64).to_le_bytes());
            chunk[id + HANDLE_AT..id + HANDLE_AT + 4].copy_from_slice(&(i as u32).to_le_bytes());
            chunk[id + NAME_AT..id + NAME_AT + 8].copy_from_slice(&((NAMES + kind * 0x40) as u64).to_le_bytes());
            let mut obj = match kind {
                1 => players::test_object(accounts[i - 1], "Player", 2, i as u8, 13, 0),
                _ => Vec::new(),
            };
            let size = obj.len().max(players::OBJECT_BYTES);
            obj.resize(size, 0);
            obj[ENTITY_IDENTITY_AT..ENTITY_IDENTITY_AT + 8].copy_from_slice(&((CHUNK + id) as u64).to_le_bytes());
            if kind == 2 {
                obj[RULES_AT..RULES_AT + 8].copy_from_slice(&(RULES as u64).to_le_bytes());
            }
            m.0.insert(at, obj);
        }
        m.0.insert(CHUNK, chunk);
        m
    }

    #[test]
    fn the_list_reads_every_player_a_search_of_the_same_memory_finds() {
        let m = game(&[7, 8, 9]);
        let read = |a: usize, b: &mut [u8]| m.read(a, b);
        let mut world = World::new("test");
        let all = entities::walk(&read, SYSTEM);
        let listed = world.players(&read, &all, 8);
        let searched: Vec<(usize, MatchPlayer)> = m
            .0
            .iter()
            .flat_map(|(base, bytes)| {
                players::find_players(bytes, Offsets::CURRENT, 8).into_iter().map(move |(at, p)| (base + at, p))
            })
            .collect();
        assert_eq!(listed, searched);
        assert_eq!(listed.iter().map(|(_, p)| (p.account_id, p.is_us)).collect::<Vec<_>>(), [(7, false), (8, true), (9, false)]);
    }

    /// 1 Jan 2027: nine records shaped like players, ours among them at team
    /// 1 with no hero, sat in memory outside the world for a whole game.
    #[test]
    fn a_record_shaped_like_a_player_outside_the_world_is_not_listed() {
        let mut m = game(&[7, 8]);
        m.0.insert(0x90_0000, players::test_object(7, "Player", 1, 0, 0, 0));
        let read = |a: usize, b: &mut [u8]| m.read(a, b);
        assert_eq!(players::find_players(&m.0[&0x90_0000], Offsets::CURRENT, 7).len(), 1, "a search reads it");
        let all = entities::walk(&read, SYSTEM);
        let listed = World::new("test").players(&read, &all, 7);
        assert_eq!(listed.iter().map(|(_, p)| (p.account_id, p.team, p.hero_id)).collect::<Vec<_>>(), [(7, 2, 13), (8, 2, 13)]);
    }

    #[test]
    fn a_world_loaded_again_is_read_where_it_was_without_a_search() {
        let t0 = Instant::now();
        let full = game(&[7]);
        let empty = Memory::default();
        let mut world = World::new("test");
        assert!(world.settle(&|a, b: &mut [u8]| full.read(a, b), t0), "never found: search client.dll");
        world.system = Some(SYSTEM);
        world.last = Some(SYSTEM);
        // the match ends and its world is emptied
        assert!(!world.settle(&|a, b: &mut [u8]| empty.read(a, b), t0), "tried where it was first");
        assert!(!world.loaded());
        // the next one is there a second later
        assert!(!world.settle(&|a, b: &mut [u8]| full.read(a, b), t0 + Duration::from_secs(1)));
        assert!(world.loaded());
        // one that never comes back there is searched for
        world.settle(&|a, b: &mut [u8]| empty.read(a, b), t0);
        assert!(world.settle(&|a, b: &mut [u8]| empty.read(a, b), t0 + SYSTEM_RETRY));
    }
}
