//! Read-only: the reader's own look for the connection status over the open
//! game, with no match needed (24 Dec 2026). Scans the private regions in RAM
//! with `perf::find_status`, then reads the finds once a second through
//! `perf::StatusWatch` and prints the ping. In a match it should find one
//! record and follow it within a few seconds; many finds mean the shape no
//! longer tells the connection apart.
//! `cargo run --release --features process --example ping_live`
use deadchaps_reader::game_pid;
use deadchaps_reader::perf::{self, STATUS_BYTES};
use deadchaps_reader::process::GameProcess;
use std::time::{Duration, Instant};

fn main() {
    let pid = game_pid("deadlock.exe").expect("deadlock.exe not running");
    let process = GameProcess::open(pid).expect("open");
    let all = process.private_regions();
    let regions = process.resident(&all).unwrap_or(all);
    let t0 = Instant::now();
    let mut buf = vec![0_u8; 4 << 20];
    let mut found = Vec::new();
    let mut total = 0_usize;
    for r in &regions {
        let mut off = 0;
        while off < r.size {
            let want = buf.len().min(r.size - off);
            let got = process.read(r.base + off, &mut buf[..want]);
            total += got;
            for at in perf::find_status(&buf[..got], r.base + off) {
                if !found.contains(&(r.base + off + at)) {
                    found.push(r.base + off + at);
                }
            }
            if off + want >= r.size {
                break;
            }
            off += want - STATUS_BYTES;
            std::thread::sleep(Duration::from_micros(500));
        }
    }
    println!("scan: {} MB, {} found in {:.0} s: {:x?}", total >> 20, found.len(), t0.elapsed().as_secs_f32(), found);
    let mut watch = perf::StatusWatch::new(&found);
    for second in 0..20 {
        let ping = watch.step(|at| {
            let mut r = [0_u8; STATUS_BYTES];
            (process.read(at, &mut r) == STATUS_BYTES).then_some(r)
        });
        println!("second {second}: ping {ping:?}, live at {:x?}, watching {}", watch.live_at(), if watch.is_empty() { "none" } else { "some" });
        std::thread::sleep(Duration::from_secs(1));
    }
}
