//! Read-only: finds the game's entity system from a live player object, to
//! learn how the reader can reach every entity without looking through the
//! game's memory. Finds live controllers (their identity points back), works
//! out the identity size and the first identity chunk, then lists what in
//! memory points at that chunk, and what in client.dll points at those.
//! `cargo run --release --example entity_root -- <our account id>`
use deadchaps_reader::game_pid;
use deadchaps_reader::players::{self, Offsets};
use deadchaps_reader::process::GameProcess;
use std::time::Instant;

const CHUNK: usize = 4 << 20;
const OVERLAP: usize = 0x2000;

fn u64_at(game: &GameProcess, at: usize) -> u64 {
    let mut b = [0_u8; 8];
    game.read(at, &mut b);
    u64::from_le_bytes(b)
}

fn u32_at(game: &GameProcess, at: usize) -> u32 {
    let mut b = [0_u8; 4];
    game.read(at, &mut b);
    u32::from_le_bytes(b)
}

fn text_at(game: &GameProcess, at: usize) -> String {
    let mut b = [0_u8; 48];
    game.read(at, &mut b);
    let end = b.iter().position(|c| *c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

fn main() {
    let ours: u32 = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(0);
    let pid = game_pid("deadlock.exe").expect("deadlock.exe is not running");
    let game = GameProcess::open(pid).expect("could not open the game to read");
    let all = game.private_regions();
    let regions = game.resident(&all).unwrap_or(all);
    let t = Instant::now();
    // live controllers: (identity, index)
    let mut ids: Vec<(usize, u32)> = Vec::new();
    let mut buf = vec![0_u8; CHUNK + OVERLAP];
    'scan: for r in &regions {
        let mut at = 0;
        while at < r.size {
            let want = (r.size - at).min(CHUNK + OVERLAP);
            let got = game.read(r.base + at, &mut buf[..want]);
            for (off, _) in players::find_players(&buf[..got], Offsets::CURRENT, ours) {
                let addr = r.base + at + off;
                if players::identity_points_back(|a, b| game.read(a, b), addr) {
                    let id = u64_at(&game, addr + 0x10) as usize;
                    let index = u32_at(&game, id + 0x10) & 0x7FFF;
                    if !ids.iter().any(|(i, _)| *i == id) {
                        ids.push((id, index));
                    }
                }
            }
            if ids.len() >= 4 {
                break 'scan;
            }
            at += CHUNK;
        }
    }
    println!("{} live controllers in {:?}: {:x?}", ids.len(), t.elapsed(), ids);
    if ids.len() < 2 {
        return;
    }
    let (a0, i0) = ids[0];
    let (a1, i1) = ids[1];
    let size = (a1 as i64 - a0 as i64) / (i1 as i64 - i0 as i64);
    println!("identity size {size:#x}");
    let size = size as usize;
    let chunk0 = a0 - (i0 as usize % 512) * size;
    println!("chunk 0 at {chunk0:#x}");
    for i in 0..6 {
        let id = chunk0 + i * size;
        let entity = u64_at(&game, id) as usize;
        let handle = u32_at(&game, id + 0x10);
        let back = u64_at(&game, entity + 0x10) as usize == id;
        let names: Vec<String> = [0x18, 0x20, 0x28].iter().map(|o| text_at(&game, u64_at(&game, id + o) as usize)).collect();
        println!("  identity {i}: entity {entity:#x} handle {handle:#x} points back {back} names {names:?} prev {:#x} next {:#x}", u64_at(&game, id + 0x50), u64_at(&game, id + 0x58));
    }
    // what points at chunk 0
    let t = Instant::now();
    let mut holders = Vec::new();
    for r in &regions {
        let mut at = 0;
        while at < r.size {
            let want = (r.size - at).min(CHUNK);
            let got = game.read(r.base + at, &mut buf[..want]);
            for (k, w) in buf[..got].chunks_exact(8).enumerate() {
                if u64::from_le_bytes(w.try_into().unwrap()) == chunk0 as u64 {
                    holders.push(r.base + at + k * 8);
                }
            }
            at += CHUNK;
        }
    }
    println!("{} places hold chunk 0 ({:?}): {:x?}", holders.len(), t.elapsed(), &holders[..holders.len().min(20)]);
    let client = game.module("client.dll").expect("no client.dll");
    let mut image = vec![0_u8; client.size];
    game.read(client.base, &mut image);
    for &h in holders.iter().take(20) {
        for k in (0..0x80).step_by(8) {
            let system = (h - k) as u64;
            for (n, w) in image.chunks_exact(8).enumerate() {
                if u64::from_le_bytes(w.try_into().unwrap()) == system {
                    println!("  client.dll+{:#x} points at {system:#x} = holder {h:#x} - {k:#x}", n * 8);
                }
            }
        }
    }
}
