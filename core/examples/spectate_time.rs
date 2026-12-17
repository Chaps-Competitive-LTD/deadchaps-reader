//! Read-only: looks for a running game time in a spectated match. Snapshots
//! every player object and rules object, waits two seconds, snapshots again,
//! and prints each f32 that sits in the match's game-time range and rose by
//! about the time waited.
//! `cargo run --release --example spectate_time -- <our account id>`
use deadchaps_reader::damage;
use deadchaps_reader::game_pid;
use deadchaps_reader::watching::OBSERVER_CLASS;
use deadchaps_reader::players::{self, Offsets};
use deadchaps_reader::process::GameProcess;
use deadchaps_reader::rules;
use std::time::{Duration, Instant};

const CHUNK: usize = 4 << 20;
const OVERLAP: usize = 0x2000;
const SPAN: usize = 0x1800;

fn main() {
    let ours: u32 = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(0);
    let pid = game_pid("deadlock.exe").expect("deadlock.exe is not running");
    let game = GameProcess::open(pid).expect("could not open the game to read");
    let all = game.private_regions();
    let regions = game.resident(&all).unwrap_or(all);
    let client = game.module("client.dll").expect("no client.dll");
    let mut image = vec![0_u8; client.size];
    let mut o = 0;
    while o < client.size {
        let n = (client.size - o).min(CHUNK);
        game.read(client.base + o, &mut image[o..o + n]);
        o += n;
    }
    let observer = damage::class_table_of(&image, client.base, OBSERVER_CLASS).expect("no observer class");
    let mut observers: Vec<usize> = Vec::new();
    let mut objects: Vec<(String, usize)> = Vec::new();
    let mut buf = vec![0_u8; CHUNK + OVERLAP];
    for r in &regions {
        let mut at = 0;
        while at < r.size {
            let want = (r.size - at).min(CHUNK + OVERLAP);
            let got = game.read(r.base + at, &mut buf[..want]);
            for (off, p) in players::find_players(&buf[..got], Offsets::CURRENT, ours) {
                let addr = r.base + at + off;
                if !objects.iter().any(|(_, a)| *a == addr) {
                    objects.push((format!("player {} t{} s{}", p.name, p.team, p.slot), addr));
                }
            }
            for p in damage::find_panels(&buf[..got], r.base + at, observer) {
                if !observers.contains(&p) {
                    observers.push(p);
                }
            }
            for addr in rules::find(&buf[..got], r.base + at) {
                if !objects.iter().any(|(_, a)| *a == addr) {
                    objects.push(("rules".to_owned(), addr));
                }
            }
            at += CHUNK;
        }
    }
    // each observer object, and every object it points at in its first 0x80 bytes
    for &ob in &observers {
        objects.push((format!("observer {ob:#x}"), ob));
        let mut head = [0_u8; 0x80];
        game.read(ob, &mut head);
        for w in (8..0x80).step_by(8) {
            let ptr = u64::from_le_bytes(head[w..w + 8].try_into().unwrap()) as usize;
            if ptr > 0x10000 && ptr < 0x7ff0_0000_0000 && ptr.is_multiple_of(8) {
                objects.push((format!("observer {ob:#x} +{w:#x} -> object"), ptr));
            }
        }
    }
    let mut game_start = 0.0_f32;
    for (name, addr) in &objects {
        if name == "rules" {
            let mut obj = [0_u8; rules::READ_BYTES];
            if game.read(*addr, &mut obj) == obj.len()
                && let Some(r) = rules::parse(&obj)
                && r.state == 7
            {
                game_start = r.game_start;
            }
        }
    }
    println!("{} objects, game start {game_start}", objects.len());
    let snap = |addr: usize| {
        let mut b = vec![0_u8; SPAN];
        let got = game.read(addr, &mut b);
        b.truncate(got);
        b
    };
    let before: Vec<Vec<u8>> = objects.iter().map(|(_, a)| snap(*a)).collect();
    let t0 = Instant::now();
    std::thread::sleep(Duration::from_secs(2));
    let after: Vec<Vec<u8>> = objects.iter().map(|(_, a)| snap(*a)).collect();
    let waited = t0.elapsed().as_secs_f32();
    for (i, (name, addr)) in objects.iter().enumerate() {
        let (a, b) = (&before[i], &after[i]);
        let n = a.len().min(b.len());
        for off in (0..n.saturating_sub(3)).step_by(4) {
            let x = f32::from_le_bytes(a[off..off + 4].try_into().unwrap());
            let y = f32::from_le_bytes(b[off..off + 4].try_into().unwrap());
            if x.is_finite() && y.is_finite() && x > game_start && x < game_start + 7200.0 && y > x {
                let rose = y - x;
                let mark = if (rose - waited).abs() < 0.6 { "  <== about the time waited" } else { "" };
                println!("{name} {addr:#x} +{off:#x}: {x} -> {y} (rose {rose:.3} in {waited:.3}){mark}");
            }
        }
    }
}
