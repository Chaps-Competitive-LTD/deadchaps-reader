//! The game's entity list: every entity the client holds, reached from
//! client.dll in a few reads instead of a look through the game's memory.
//!
//! Measured live on 17 Dec 2026 (read-only probes `examples/entity_root.rs`
//! and `examples/entity_walk.rs`, a spectated match): the entity system holds
//! an array of identity chunks at `CHUNKS_AT`; a chunk is `PER_CHUNK`
//! identities of `IDENTITY_BYTES`, entity index `i` at chunk `i / 512`,
//! place `i % 512`. An identity holds its entity at +0x0, its handle at
//! `HANDLE_AT` (index in the low 15 bits) and its designer name at `NAME_AT`
//! ("worldent", "citadel_player_controller", "player", "observer",
//! "citadel_gamerules"); the entity holds its identity at +0x10. client.dll
//! holds a pointer to the entity system; it is found by that shape, not by
//! where client.dll keeps it, so a patch that moves it changes nothing here.
//! Finding it took 0.3 s, a walk of 6,346 entities 1 ms.

use std::collections::HashMap;

pub const IDENTITY_BYTES: usize = 0x70;
pub const PER_CHUNK: usize = 512;
pub const MAX_CHUNKS: usize = 64;
/// From the entity system: the identity chunks' addresses.
pub const CHUNKS_AT: usize = 0x10;
pub const HANDLE_AT: usize = 0x10;
pub const NAME_AT: usize = 0x20;
/// From an entity: its identity.
pub const ENTITY_IDENTITY_AT: usize = 0x10;
/// Addresses below this are never an object's.
const LOWEST: usize = 0x10000;

/// One entity the walk found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entity {
    pub index: u32,
    pub at: usize,
    /// Where its designer name is; the same name is at the same place for
    /// every entity that has it.
    pub name_at: usize,
}

fn word(bytes: &[u8], at: usize) -> usize {
    bytes.get(at..at + 8).map_or(0, |b| u64::from_le_bytes(b.try_into().unwrap_or([0; 8])) as usize)
}

fn u64_of(read: &impl Fn(usize, &mut [u8]) -> usize, at: usize) -> Option<usize> {
    let mut b = [0_u8; 8];
    (read(at, &mut b) == 8).then(|| u64::from_le_bytes(b) as usize)
}

/// The text at `at`, up to its end or 64 bytes.
pub fn text_at(read: &impl Fn(usize, &mut [u8]) -> usize, at: usize) -> Option<String> {
    let mut b = [0_u8; 64];
    let got = read(at, &mut b);
    let end = b[..got].iter().position(|c| *c == 0)?;
    std::str::from_utf8(&b[..end]).ok().map(str::to_owned)
}

/// Whether `system` is the entity system: its first chunk's first two
/// identities are entities 0 and 1, each pointing back at its identity, and
/// entity 0 is the world. Anything else that points at the first chunk (the
/// world entity itself does) is turned away.
pub fn is_system(read: &impl Fn(usize, &mut [u8]) -> usize, system: usize) -> bool {
    let Some(chunk) = u64_of(read, system + CHUNKS_AT).filter(|&c| c >= LOWEST && c.is_multiple_of(8)) else {
        return false;
    };
    let mut ids = [0_u8; 2 * IDENTITY_BYTES];
    if read(chunk, &mut ids) != ids.len() {
        return false;
    }
    let live = |i: usize| {
        let id = &ids[i * IDENTITY_BYTES..(i + 1) * IDENTITY_BYTES];
        let entity = word(id, 0);
        let index = u32::from_le_bytes(id[HANDLE_AT..HANDLE_AT + 4].try_into().unwrap_or([0; 4])) & 0x7FFF;
        entity >= LOWEST
            && entity != system
            && index as usize == i
            && u64_of(read, entity + ENTITY_IDENTITY_AT) == Some(chunk + i * IDENTITY_BYTES)
    };
    live(0) && live(1) && text_at(read, word(&ids, NAME_AT)).as_deref() == Some("worldent")
}

/// The entity system, from client.dll's image as the game holds it (`base`
/// its address): the first pointer in it that `is_system`.
pub fn find_system(image: &[u8], read: &impl Fn(usize, &mut [u8]) -> usize) -> Option<usize> {
    let mut tried = std::collections::HashSet::new();
    image
        .chunks_exact(8)
        .map(|w| u64::from_le_bytes(w.try_into().unwrap_or([0; 8])) as usize)
        .filter(|&p| p >= LOWEST && p.is_multiple_of(16) && p < 0x7FF0_0000_0000)
        .find(|&p| tried.insert(p) && is_system(read, p))
}

/// Every entity the system holds now, in index order.
pub fn walk(read: &impl Fn(usize, &mut [u8]) -> usize, system: usize) -> Vec<Entity> {
    let mut chunks = [0_u8; MAX_CHUNKS * 8];
    if read(system + CHUNKS_AT, &mut chunks) != chunks.len() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut buf = vec![0_u8; PER_CHUNK * IDENTITY_BYTES];
    for c in 0..MAX_CHUNKS {
        let chunk = word(&chunks, c * 8);
        if chunk < LOWEST || read(chunk, &mut buf) != buf.len() {
            continue;
        }
        for i in 0..PER_CHUNK {
            let id = &buf[i * IDENTITY_BYTES..(i + 1) * IDENTITY_BYTES];
            let at = word(id, 0);
            if at < LOWEST {
                continue;
            }
            let index = u32::from_le_bytes(id[HANDLE_AT..HANDLE_AT + 4].try_into().unwrap_or([0; 4])) & 0x7FFF;
            if index as usize != c * PER_CHUNK + i {
                continue;
            }
            out.push(Entity { index, at, name_at: word(id, NAME_AT) });
        }
    }
    out
}

/// Designer names by where they are, read once each.
#[derive(Debug, Default)]
pub struct Names {
    known: HashMap<usize, Option<String>>,
}

impl Names {
    pub fn of(&mut self, read: &impl Fn(usize, &mut [u8]) -> usize, entity: &Entity) -> Option<&str> {
        self.known.entry(entity.name_at).or_insert_with(|| text_at(read, entity.name_at)).as_deref()
    }

    /// The entities named `name`.
    pub fn named<'a>(&mut self, read: &impl Fn(usize, &mut [u8]) -> usize, all: &'a [Entity], name: &str) -> Vec<&'a Entity> {
        all.iter().filter(|e| self.of(read, e) == Some(name)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A game's memory as a few blocks.
    struct Memory(BTreeMap<usize, Vec<u8>>);

    impl Memory {
        fn put(&mut self, at: usize, bytes: &[u8]) {
            self.0.insert(at, bytes.to_vec());
        }
        fn read(&self, at: usize, buf: &mut [u8]) -> usize {
            // reads within one block only, as the tests lay them out
            for (&base, bytes) in self.0.range(..=at).rev().take(1) {
                if at - base + buf.len() <= bytes.len() {
                    buf.copy_from_slice(&bytes[at - base..at - base + buf.len()]);
                    return buf.len();
                }
            }
            0
        }
    }

    const SYSTEM: usize = 0x10_0000;
    const CHUNK0: usize = 0x20_0000;
    const NAMES: usize = 0x30_0000;

    /// An entity system with the world, two controllers and a rules entity.
    fn game() -> Memory {
        let mut m = Memory(BTreeMap::new());
        let mut chunks = vec![0_u8; MAX_CHUNKS * 8];
        chunks[..8].copy_from_slice(&(CHUNK0 as u64).to_le_bytes());
        let mut sys = vec![0_u8; CHUNKS_AT];
        sys.extend_from_slice(&chunks);
        m.put(SYSTEM, &sys);
        let mut chunk = vec![0_u8; PER_CHUNK * IDENTITY_BYTES];
        let names = ["worldent", "citadel_player_controller", "citadel_player_controller", "citadel_gamerules"];
        let mut text = vec![0_u8; 0x400];
        for (i, name) in names.iter().enumerate() {
            text[i * 0x40..i * 0x40 + name.len()].copy_from_slice(name.as_bytes());
        }
        m.put(NAMES, &text);
        for (i, _) in names.iter().enumerate() {
            let entity = 0x40_0000 + i * 0x1000;
            let id = i * IDENTITY_BYTES;
            chunk[id..id + 8].copy_from_slice(&(entity as u64).to_le_bytes());
            chunk[id + HANDLE_AT..id + HANDLE_AT + 4].copy_from_slice(&(0x0123_0000_u32 | i as u32).to_le_bytes());
            chunk[id + NAME_AT..id + NAME_AT + 8].copy_from_slice(&((NAMES + i * 0x40) as u64).to_le_bytes());
            let mut obj = vec![0_u8; 0x20];
            obj[ENTITY_IDENTITY_AT..ENTITY_IDENTITY_AT + 8].copy_from_slice(&((CHUNK0 + id) as u64).to_le_bytes());
            m.put(entity, &obj);
        }
        m.put(CHUNK0, &chunk);
        m
    }

    #[test]
    fn the_system_is_found_by_its_shape_and_walked() {
        let m = game();
        let read = |a: usize, b: &mut [u8]| m.read(a, b);
        assert!(is_system(&read, SYSTEM));
        // the world entity points at the first chunk too, and is turned away
        let mut image = Vec::new();
        for p in [0x1234_usize, 0x40_0000, SYSTEM] {
            image.extend_from_slice(&(p as u64).to_le_bytes());
        }
        assert!(!is_system(&read, 0x40_0000));
        assert_eq!(find_system(&image, &read), Some(SYSTEM));
        let all = walk(&read, SYSTEM);
        assert_eq!(all.iter().map(|e| e.index).collect::<Vec<_>>(), vec![0, 1, 2, 3]);
        let mut names = Names::default();
        let controllers = names.named(&read, &all, "citadel_player_controller");
        assert_eq!(controllers.iter().map(|e| e.at).collect::<Vec<_>>(), vec![0x40_1000, 0x40_2000]);
        assert_eq!(names.named(&read, &all, "citadel_gamerules")[0].index, 3);
    }

    #[test]
    fn a_system_whose_world_is_not_the_world_is_not_the_system() {
        let mut m = game();
        m.put(NAMES, b"somethingelse\0");
        let read = |a: usize, b: &mut [u8]| m.read(a, b);
        assert!(!is_system(&read, SYSTEM));
    }
}
