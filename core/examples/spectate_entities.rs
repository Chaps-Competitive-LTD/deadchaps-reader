//! Read-only: what the spectating thread sees through the entity list now:
//! the entity system, the count of each spectating name, each observer
//! pawn's observer object and the pawn it follows, and the rules.
//! `cargo run --release --example spectate_entities`
use deadchaps_reader::entities::{self, Names};
use deadchaps_reader::game_pid;
use deadchaps_reader::process::GameProcess;
use deadchaps_reader::watching::{self, CONTROLLER, OBSERVER_PAWN, OBSERVER_SERVICES_AT, RULES_AT, RULES_PROXY, TARGET_BYTES, TARGET_FROM};
use std::collections::BTreeMap;
use std::time::Instant;

fn main() {
    let pid = game_pid("deadlock.exe").expect("deadlock.exe is not running");
    let game = GameProcess::open(pid).expect("could not open the game to read");
    let read = |a: usize, b: &mut [u8]| game.read(a, b);
    let word = |a: usize| {
        let mut b = [0_u8; 8];
        game.read(a, &mut b);
        u64::from_le_bytes(b) as usize
    };
    let t = Instant::now();
    let client = game.module("client.dll").expect("no client.dll");
    let mut image = vec![0_u8; client.size];
    game.read(client.base, &mut image);
    let system = entities::find_system(&image, &read).expect("no entity system");
    println!("entity system {system:#x} in {:?}", t.elapsed());
    let t = Instant::now();
    let all = entities::walk(&read, system);
    println!("{} entities in {:?}", all.len(), t.elapsed());
    let mut names = Names::default();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for e in &all {
        let n = names.of(&read, e).unwrap_or("?").to_owned();
        if n.contains("observer") || n.contains("player") || n.contains("rules") || n.contains("spectat") {
            *counts.entry(n).or_default() += 1;
        }
    }
    println!("{counts:?}");
    for e in names.named(&read, &all, OBSERVER_PAWN) {
        let services = word(e.at + OBSERVER_SERVICES_AT);
        let mut w = [0_u8; TARGET_BYTES];
        game.read(services + TARGET_FROM, &mut w);
        println!(
            "observer index {} at {:#x}: services {services:#x} words {:x?} followed {:?}",
            e.index,
            e.at,
            w.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect::<Vec<_>>(),
            watching::followed(&w)
        );
    }
    println!("controllers {}", names.named(&read, &all, CONTROLLER).len());
    for e in names.named(&read, &all, RULES_PROXY) {
        println!("rules entity {:#x} -> {:#x}", e.at, word(e.at + RULES_AT));
    }
}
