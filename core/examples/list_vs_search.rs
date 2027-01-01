//! Read-only: whether the game's entity list holds every player object a
//! search of the whole game finds, and the rules object. For `minutes`
//! (default 30): a look at the list every second, a full search for players
//! every 20 s and as soon as the list changes world. Prints counts, teams,
//! slots and costs, no names and no accounts.
//! `cargo run --release --features process --example list_vs_search -- <our account> [minutes]`
use deadchaps_reader::entities::{self, Names};
use deadchaps_reader::game_pid;
use deadchaps_reader::players::{self, MatchPlayer, OBJECT_BYTES, Offsets};
use deadchaps_reader::process::GameProcess;
use deadchaps_reader::rules;
use deadchaps_reader::watching::{CONTROLLER, RULES_AT, RULES_PROXY};
use std::time::{Duration, Instant};

fn line(found: &[(usize, MatchPlayer)]) -> String {
    let mut seats: Vec<String> = found
        .iter()
        .map(|(_, p)| format!("{}.{}{}", p.team, p.slot, if p.is_us { "us" } else { "" }))
        .collect();
    seats.sort();
    seats.join(" ")
}

fn main() {
    let mut args = std::env::args().skip(1);
    let ours: u32 = args.next().and_then(|a| a.parse().ok()).expect("our account id first");
    let minutes: u64 = args.next().and_then(|a| a.parse().ok()).unwrap_or(30);
    let until = Instant::now() + Duration::from_secs(minutes * 60);
    let pid = loop {
        if let Some(pid) = game_pid("deadlock.exe") {
            break pid;
        }
        assert!(Instant::now() < until, "deadlock.exe never started");
        std::thread::sleep(Duration::from_secs(5));
    };
    let game = GameProcess::open(pid).expect("could not open the game to read");
    let read = |a: usize, b: &mut [u8]| game.read(a, b);
    let (mut system, mut looked) = (None::<usize>, None::<Instant>);
    let mut names = Names::default();
    let (mut last_line, mut last_search, mut was_up) = (String::new(), None::<Instant>, false);
    let (mut searches, mut agreed, mut list_short) = (0, 0, 0);
    let started = Instant::now();
    while Instant::now() < until && game_pid("deadlock.exe") == Some(pid) {
        let up = system.is_some_and(|s| entities::is_system(&read, s));
        if !up && looked.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
            looked = Some(Instant::now());
            if let Some(client) = game.module("client.dll") {
                let mut image = vec![0_u8; client.size];
                game.read(client.base, &mut image);
                system = entities::find_system(&image, &read).or(system);
            }
        }
        let up = system.filter(|&s| entities::is_system(&read, s));
        if up.is_some() != was_up {
            println!("{:>7.1}s world {}", started.elapsed().as_secs_f32(), if up.is_some() { "loaded" } else { "gone" });
            was_up = up.is_some();
            names = Names::default();
            last_search = None;
        }
        let look = |names: &mut Names| {
            let t = Instant::now();
            let all = up.map(|s| entities::walk(&read, s)).unwrap_or_default();
            let mut buf = vec![0_u8; OBJECT_BYTES];
            let list: Vec<(usize, MatchPlayer)> = names
                .named(&read, &all, CONTROLLER)
                .iter()
                .filter_map(|e| {
                    (read(e.at, &mut buf) == OBJECT_BYTES)
                        .then(|| players::player_at(&buf, 0, Offsets::CURRENT, ours))
                        .flatten()
                        .map(|p| (e.at, p))
                })
                .collect();
            let rules = names.named(&read, &all, RULES_PROXY).iter().find_map(|e| {
                let mut b = [0_u8; 8];
                (read(e.at + RULES_AT, &mut b) == 8).then_some(())?;
                let mut obj = [0_u8; rules::READ_BYTES];
                (read(u64::from_le_bytes(b) as usize, &mut obj) == obj.len()).then(|| rules::parse(&obj)).flatten()
            });
            (list, rules.map(|r| r.state), t.elapsed())
        };
        let (list, state, took) = look(&mut names);
        let now = format!("list [{}] rules {state:?}", line(&list));
        if now != last_line {
            println!("{:>7.1}s {now} in {took:?}", started.elapsed().as_secs_f32());
            last_line = now;
        }
        if last_search.is_none_or(|t| t.elapsed() > Duration::from_secs(20)) {
            let t = Instant::now();
            let mut found: Vec<(usize, MatchPlayer)> = Vec::new();
            let mut buf = vec![0_u8; 4 << 20];
            let all = game.private_regions();
            for region in game.resident(&all).unwrap_or(all) {
                let mut off = 0;
                while off < region.size {
                    let want = buf.len().min(region.size - off);
                    let got = read(region.base + off, &mut buf[..want]);
                    found.extend(
                        players::find_players(&buf[..got], Offsets::CURRENT, ours)
                            .into_iter()
                            .map(|(at, p)| (region.base + off + at, p)),
                    );
                    if want <= OBJECT_BYTES || off + want >= region.size {
                        break;
                    }
                    off += want - OBJECT_BYTES;
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            found.sort_by_key(|(at, _)| *at);
            found.dedup_by_key(|(at, _)| *at);
            let search_took = t.elapsed();
            // what moved during the search is not the list's miss
            let (after, _, _) = look(&mut names);
            let missing: Vec<(usize, MatchPlayer)> =
                found.iter().filter(|(at, _)| !list.iter().chain(&after).any(|(l, _)| l == at)).cloned().collect();
            let extra = after.iter().filter(|(at, _)| !found.iter().any(|(f, _)| f == at)).count();
            searches += 1;
            agreed += usize::from(missing.is_empty() && extra == 0);
            list_short += usize::from(!missing.is_empty());
            println!(
                "{:>7.1}s search {} objects in {:.1?}; the list has {}; only the search has [{}]; only the list has {extra}",
                started.elapsed().as_secs_f32(),
                found.len(),
                search_took,
                after.len(),
                line(&missing)
            );
            last_search = Some(Instant::now());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    println!("{searches} searches: {agreed} the same as the list, {list_short} with an object the list has not");
}
