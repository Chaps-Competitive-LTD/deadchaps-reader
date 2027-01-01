//! The thread that watches the running game. It decides when to run a full
//! pass over the game's memory, when a cheaper read will do (the kept pieces,
//! the players' known addresses, a sweep for players alone), and turns what
//! it reads into the [`MemoryView`]. See the [crate] documentation for what
//! is read and why.

use super::friends_presence;
use super::view::{
    EndedMatch, GameEnd, KEEP_ENDED, MemoryView, Objectives, PARTY_MAX, SPECTATORS, UsLive, load_ended,
    match_leftover, party_shaped, reads_as,
};
use crate::game_process::game_pid;
use super::players::{self, MatchPlayer, Offsets};
use super::process::{GameProcess, Region};
use super::{
    HistoryEntry, MatchEnd, RECORD_SIZE, find_history, find_match_lines,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

/// Memory is read in pieces this big. Each overlaps the last by a player
/// object's size, more than a history record or a console line, so nothing
/// split across two pieces is missed.
const CHUNK: usize = 4 << 20;
const OVERLAP: usize = players::OBJECT_BYTES + 8;
const _: () = assert!(OVERLAP > RECORD_SIZE * 2 + 128);

/// How long an account seen in the lobby stays on the watch list. While it
/// does, a pass that turns down that account's object logs why.
const WATCH_FOR: Duration = Duration::from_secs(3600);
/// A full pass pauses this long after every so many bytes, so it never takes
/// a whole core away from the game.
const THROTTLE_EVERY: usize = 64 << 20;
const THROTTLE_PAUSE: Duration = Duration::from_millis(40);

/// The rest after a read of `THROTTLE_EVERY` bytes that took `work`: the
/// fixed rest `fixed`, or longer on a PC where the read itself is slow, so
/// the reader takes at most three quarters of a core at Balanced and half
/// at Slow whatever the PC (26 Nov 2026). The fixed rests were set on a
/// mid-range PC, where 64 MB takes 20 to 26 ms to sweep and 70 ms to pass,
/// and a third of those is under the fixed rest, so nothing changes there;
/// on a PC short of memory a sweep spent about 300 ms on each, so its 10 ms
/// rest left it on a whole core for 47 s while the game loaded. Fast keeps
/// the fixed rest alone.
fn rest_after(fixed: Duration, work: Duration, speed: crate::protocol::Speed) -> Duration {
    use crate::protocol::Speed;
    fixed.max(match speed {
        Speed::Fast => Duration::ZERO,
        Speed::Balanced => work / 3,
        Speed::Slow => work,
    })
}

/// A full pass's fixed rest at a reading speed.
fn pass_rest_fixed(speed: crate::protocol::Speed) -> Duration {
    use crate::protocol::Speed;
    match speed {
        Speed::Fast => Duration::ZERO,
        Speed::Balanced => THROTTLE_PAUSE,
        Speed::Slow => THROTTLE_PAUSE * 2,
    }
}
/// How often the kept pieces (those that held history, the console or the
/// rich presence) are read again.
const WATCH_EVERY: Duration = Duration::from_secs(20);
/// How often the match's players are read again where the last pass found
/// them. That is a few kilobytes, cheap enough to run every few seconds so a
/// kill shows soon after it happens.
const PLAYERS_EVERY: Duration = Duration::from_secs(5);
/// While our player is in a match, the players are re-read this often
/// between turns, so a kill, death or cast reaches the clips about a second
/// after it happens rather than up to `PLAYERS_EVERY` later, for auto clips'
/// timing. A few kilobytes each.
const QUICK_EVERY: Duration = Duration::from_secs(1);
/// How often the process list is checked while the game is not running or
/// will not open.
const GAME_CHECK_EVERY: Duration = Duration::from_secs(15);
/// How often the friend records the last pass found are read again. Each
/// costs two small reads, and Steam updates the minutes in a friend's rich
/// presence once a minute.
const PRESENCE_EVERY: Duration = Duration::from_secs(20);
/// The most friend records followed. Each friend has one live record; the
/// rest are freed copies.
const MAX_FRIEND_RECORDS: usize = 4096;
/// A full pass reads the whole process (8 to 10 GB, four to seven seconds of
/// CPU), so it runs when something happens rather than on a clock: the game
/// attached, the queue started or stopped, the console named a match, a
/// match ended, the kept pieces lost their records. Between those events it
/// runs this often out of a match, because a match opened in game leaves
/// Valve's reply on the heap and a refetched history list lands somewhere
/// new ...
const IDLE_PASS_EVERY: Duration = Duration::from_secs(600);
/// ... and this often in one, where the kept pieces carry everything.
const MATCH_PASS_EVERY: Duration = Duration::from_secs(1800);
/// Out of a match, each scheduled pass in a row that finds nothing new
/// doubles the wait for the next, up to this (21 Oct 2026). A week of
/// one PC's logs: scheduled passes were 47% of the reader's CPU, and 44 of
/// them ran back to back, 10 GB every 10 minutes for seven hours of a game
/// left open. Anything happening (an event asking for a pass, new history,
/// a replay address, Valve's reply) puts it back to `IDLE_PASS_EVERY`.
const IDLE_PASS_MOST: Duration = Duration::from_secs(3600);

/// The idle schedule after `quiet` scheduled passes in a row found nothing
/// new: 10, 20, 40, then 60 minutes.
fn idle_every(quiet: u32) -> Duration {
    IDLE_PASS_EVERY.saturating_mul(1 << quiet.min(3)).min(IDLE_PASS_MOST)
}

/// The quiet count after a pass: back to none when the pass was asked for or
/// found something new, one more otherwise.
fn next_quiet(quiet: u32, asked: bool, found_new: bool) -> u32 {
    if asked || found_new { 0 } else { quiet.saturating_add(1) }
}
/// A pass something asked for (a match ended, the pieces lost their records)
/// still waits this long after the last one ...
const MIN_PASS_GAP: Duration = Duration::from_secs(30);
/// ... and on a PC where the last pass took longer than `SLOW_PASS`, that
/// long times `PASS_REST_RATIO`, so the reader reads at most a fifth of the
/// time. A pass over 14 GB has taken 40 to 52 s on a PC short of memory, and
/// with only `MIN_PASS_GAP` between them the reader read the game for five
/// minutes almost without a break, which the player felt as the game
/// slowing down.
const SLOW_PASS: Duration = Duration::from_secs(10);
/// The slow pass at the Balanced speed, the default.
const SLOW_PASS_BALANCED: Duration = Duration::from_secs(30);
const PASS_REST_RATIO: u32 = 4;
/// A game read while it is still starting (about 2 MB in 18 regions at
/// launch, with nothing in it) is read again soon rather than after the idle
/// interval. A game that has loaded is many gigabytes.
const STILL_LOADING_BYTES: usize = 1 << 30;
/// The most history entries the view keeps.
const KEEP_ENTRIES: usize = 30;
/// How many history lists the view carries: the local player's, and enough
/// of the others seen to tell them apart.
const KEEP_RUNS: usize = 12;

pub type OnChange = Box<dyn Fn() + Send + 'static>;
/// A replay address found in the game's memory, once each.
pub type OnSalts = Box<dyn Fn(&str) + Send + 'static>;
pub type SteamAccount = Box<dyn Fn() -> Option<String> + Send + 'static>;
/// Whether Valve's CDN has the metadata file at a URL, answered with a HEAD
/// request. It ties one of Valve's replies to its match when the game's
/// history cannot. The program running the reader makes the request, so the
/// reader itself never uses the network.
pub type ValveHas = Box<dyn Fn(&str) -> bool + Send + 'static>;

/// What the reader asks of whoever runs it, and tells them.
pub struct Hooks {
    /// The local player's Steam account id, when known.
    pub steam_account: SteamAccount,
    /// Called whenever the view changed.
    pub on_change: OnChange,
    /// Called with each replay address found, once each.
    pub on_salts: OnSalts,
    /// See `ValveHas`.
    pub valve_has: ValveHas,
    /// Called with each frame rate and ping reading, once a second while the
    /// app asks for them (`GameMemory::set_want_perf`).
    pub on_perf: OnPerf,
    /// Called with our damage totals and each new hit, while the app asks
    /// for them (`GameMemory::set_want_damage`).
    pub on_damage: OnDamage,
    /// Called with both teams' objectives and the match's falls, each time
    /// one changes while the app asks for them
    /// (`GameMemory::set_want_structures`).
    pub on_structures: OnStructures,
    /// Called with the match spectated and the player followed, each time
    /// either changes while the app asks (`GameMemory::set_want_watching`).
    pub on_watching: OnWatching,
}

#[derive(Debug, Clone, Copy)]
struct Control {
    enabled: bool,
    allowed: bool,
    stop: bool,
    generation: u64,
}

struct Shared {
    control: Mutex<Control>,
    wake: Condvar,
    view: Mutex<MemoryView>,
    /// Whether the app wants frame rate and ping readings.
    want_perf: AtomicBool,
    /// Whether the app wants the hits we deal and take.
    want_damage: AtomicBool,
    /// Whether the app wants the objectives that stand and fall.
    want_structures: AtomicBool,
    /// Whether the app shows anything a spectated match can fill.
    want_watching: AtomicBool,
    /// Our Steam account as the main thread last read it, 0 when unknown,
    /// for the spectating thread to tell a seat of ours from a match watched.
    our_account: AtomicU32,
    /// The match being played, for the objectives thread; None out of one.
    playing: Mutex<Option<Playing>>,
    /// The match being spectated, as the objectives thread takes it when no
    /// match is played: the followed player's team and object stand for
    /// ours. Kept by the spectating thread.
    watched: Mutex<Option<Playing>>,
    /// Where the ended matches are kept between runs.
    ended_path: PathBuf,
}

/// What the objectives thread needs of the match being played, kept by the
/// players' thread: with it that thread dates what it reads itself.
#[derive(Debug, Clone, Copy)]
struct Playing {
    /// Where the rules object is.
    rules: usize,
    /// The game time our own player object last gave, and when it first
    /// read so.
    game_time: (f32, Instant),
    /// Our team, and our player object's entity index.
    team: u8,
    us: Option<u16>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn change(&self, apply: impl FnOnce(&mut Control)) {
        let mut control = lock(&self.control);
        apply(&mut control);
        control.generation = control.generation.wrapping_add(1);
        drop(control);
        self.wake.notify_all();
    }

    /// Waits up to `timeout`, or until a setting changes.
    fn wait(&self, timeout: Duration) {
        let guard = lock(&self.control);
        let seen = guard.generation;
        let _unused = self
            .wake
            .wait_timeout_while(guard, timeout, |c| c.generation == seen && !c.stop)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

pub struct GameMemory {
    shared: Arc<Shared>,
}

impl GameMemory {
    pub fn start(
        enabled: bool,
        allowed: bool,
        exe: String,
        ended_path: PathBuf,
        hooks: Hooks,
    ) -> Self {
        let ended = load_ended(&ended_path, unix_now());
        let shared = Arc::new(Shared {
            control: Mutex::new(Control {
                enabled,
                allowed,
                stop: false,
                generation: 0,
            }),
            wake: Condvar::new(),
            view: Mutex::new(MemoryView {
                enabled,
                allowed,
                ended,
                ..MemoryView::default()
            }),
            ended_path,
            want_perf: AtomicBool::new(false),
            want_damage: AtomicBool::new(false),
            want_structures: AtomicBool::new(false),
            want_watching: AtomicBool::new(false),
            our_account: AtomicU32::new(0),
            playing: Mutex::new(None),
            watched: Mutex::new(None),
        });
        {
            let perf = Arc::clone(&shared);
            let exe = exe.clone();
            let on_perf = Arc::clone(&hooks.on_perf);
            if let Err(error) =
                thread::Builder::new().name("perf".to_owned()).spawn(move || perf_watch::run(&perf, &exe, &on_perf))
            {
                warn!("Frame rate: could not start: {error}");
            }
        }
        {
            let damage = Arc::clone(&shared);
            let exe = exe.clone();
            let on_damage = Arc::clone(&hooks.on_damage);
            if let Err(error) = thread::Builder::new()
                .name("damage".to_owned())
                .spawn(move || damage_watch::run(&damage, &exe, &on_damage))
            {
                warn!("Damage: could not start: {error}");
            }
        }
        {
            let structures = Arc::clone(&shared);
            let exe = exe.clone();
            let on_structures = Arc::clone(&hooks.on_structures);
            if let Err(error) = thread::Builder::new()
                .name("objectives".to_owned())
                .spawn(move || structures_watch::run(&structures, &exe, &on_structures))
            {
                warn!("Objectives: could not start: {error}");
            }
        }
        {
            let watching = Arc::clone(&shared);
            let exe = exe.clone();
            let on_watching = Arc::clone(&hooks.on_watching);
            if let Err(error) = thread::Builder::new()
                .name("spectating".to_owned())
                .spawn(move || spectate_watch::run(&watching, &exe, &on_watching))
            {
                warn!("Spectating: could not start: {error}");
            }
        }
        let worker = Arc::clone(&shared);
        if let Err(error) = thread::Builder::new()
            .name("game-memory".to_owned())
            .spawn(move || run(&worker, &exe, &hooks))
        {
            warn!("Game memory: could not start: {error}");
        }
        Self { shared }
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.shared.change(|c| c.enabled = enabled);
    }

    pub fn set_allowed(&self, allowed: bool) {
        self.shared.change(|c| c.allowed = allowed);
    }

    /// The player's reading speed (`Speed`); takes effect at the next read.
    pub fn set_speed(&self, speed: crate::protocol::Speed) {
        info!("Game memory: reading speed {speed:?}");
        set_speed(speed);
        self.shared.change(|_| {});
    }

    /// Whether the app shows the frame rate or ping anywhere; readings are
    /// taken only while it does.
    pub fn set_want_perf(&self, want: bool) {
        self.shared.want_perf.store(want, AtomicOrdering::Relaxed);
        self.shared.change(|_| {});
    }

    /// Whether the app shows the hits we deal and take anywhere. The first
    /// ask in a game starts the reading, which then runs for that game.
    pub fn set_want_damage(&self, want: bool) {
        self.shared.want_damage.store(want, AtomicOrdering::Relaxed);
        self.shared.change(|_| {});
    }

    /// Whether the app shows the objectives that stand and fall anywhere.
    /// The first ask in a match starts the reading, which then runs for
    /// that match.
    pub fn set_want_structures(&self, want: bool) {
        self.shared.want_structures.store(want, AtomicOrdering::Relaxed);
        self.shared.change(|_| {});
    }

    /// Whether the app shows anything a spectated match can fill; the
    /// match watched is looked for only while it does.
    pub fn set_want_watching(&self, want: bool) {
        self.shared.want_watching.store(want, AtomicOrdering::Relaxed);
        self.shared.change(|_| {});
    }

    pub fn stop(&self) {
        self.shared.change(|c| c.stop = true);
    }

    /// Adds a match that ended without an end line in memory, for example
    /// because the game restarted and lost its console, identified instead by
    /// deadlock-api's live lookup. It is listed and saved like any other ended
    /// match. Returns false when it is already listed.
    pub fn add_ended(&self, ended: EndedMatch) -> bool {
        let mut view = lock(&self.shared.view);
        if view.ended.iter().any(|m| m.match_id == ended.match_id) {
            return false;
        }
        view.ended.insert(0, ended);
        view.ended.truncate(KEEP_ENDED);
        crate::store::save(&self.shared.ended_path, &view.ended);
        true
    }

    pub fn view(&self) -> MemoryView {
        lock(&self.shared.view).clone()
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Puts the calling thread below normal priority.
#[cfg(target_os = "linux")]
fn below_normal_priority() {
    // SAFETY: setpriority takes no pointers. With PRIO_PROCESS and 0 it
    // applies to the calling thread, since Linux keeps niceness per thread.
    let ok = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 5) };
    if ok != 0 {
        warn!("Game memory: could not lower the reader's priority");
    }
}

/// CPU this thread has used, from the thread's own CPU clock, so a pass logs
/// what it cost rather than only how long it took.
#[cfg(target_os = "linux")]
fn thread_cpu() -> Duration {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: a valid timespec out-pointer.
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut now) } != 0 {
        return Duration::ZERO;
    }
    Duration::new(u64::try_from(now.tv_sec).unwrap_or(0), u32::try_from(now.tv_nsec).unwrap_or(0))
}

/// Puts the calling thread below normal priority.
#[cfg(windows)]
fn below_normal_priority() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
    // SAFETY: the current thread's pseudo handle needs no closing, and the
    // priority is one of the documented values.
    let ok = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    if ok == 0 {
        warn!("Game memory: could not lower the reader's priority");
    }
}

/// A read of the whole game in Windows' background mode, for as long as the
/// value lives: the thread's disk and memory priority drop as well as its
/// CPU priority. Reading a part of the game that Windows has moved out of
/// memory brings it back from the disk, and in background mode that waits
/// behind the game's own reads.
#[cfg(windows)]
struct Background(bool);

/// The reading speed, set by the app (`GameMemory::set_speed`) and read by
/// every pass and sweep.
static SPEED: AtomicU8 = AtomicU8::new(1);

fn set_speed(speed: crate::protocol::Speed) {
    use crate::protocol::Speed;
    let n = match speed {
        Speed::Fast => 0,
        Speed::Balanced => 1,
        Speed::Slow => 2,
    };
    SPEED.store(n, AtomicOrdering::Relaxed);
}

fn speed() -> crate::protocol::Speed {
    use crate::protocol::Speed;
    match SPEED.load(AtomicOrdering::Relaxed) {
        0 => Speed::Fast,
        2 => Speed::Slow,
        _ => Speed::Balanced,
    }
}

#[cfg(windows)]
impl Background {
    fn begin() -> Self {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
        if speed() == crate::protocol::Speed::Fast {
            return Self(false);
        }
        // SAFETY: the current thread's pseudo handle, and a documented mode
        // that only the thread itself may set.
        Self(unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) } != 0)
    }

    #[cfg(test)]
    fn on(&self) -> bool {
        self.0
    }
}

#[cfg(windows)]
impl Drop for Background {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_END};
        if self.0 {
            // SAFETY: as in `begin`; ending the mode restores the thread's
            // priority as it was before.
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END) };
        }
    }
}

/// On Linux the thread's disk priority drops to the idle class instead, the
/// part of background mode Linux has, and comes back as it was after.
#[cfg(target_os = "linux")]
struct Background(Option<libc::c_long>);

#[cfg(target_os = "linux")]
const IOPRIO_WHO_PROCESS: libc::c_long = 1;

#[cfg(target_os = "linux")]
impl Background {
    fn begin() -> Self {
        const IDLE: libc::c_long = 3 << 13;
        if speed() == crate::protocol::Speed::Fast {
            return Self(None);
        }
        // SAFETY: ioprio_get and ioprio_set take plain integers; who 0 is the
        // calling thread.
        let before = unsafe { libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, 0) };
        let set = unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, IDLE) } == 0;
        Self((set && before >= 0).then_some(before))
    }

    #[cfg(test)]
    fn on(&self) -> bool {
        self.0.is_some()
    }
}

#[cfg(target_os = "linux")]
impl Drop for Background {
    fn drop(&mut self) {
        if let Some(before) = self.0 {
            // SAFETY: as in `begin`.
            unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, before) };
        }
    }
}

/// CPU this thread has used, user and kernel time together, so a pass logs
/// what it cost rather than only how long it took.
#[cfg(windows)]
fn thread_cpu() -> Duration {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: four valid FILETIME out-pointers; the current thread's handle
    // needs no closing.
    let ok = unsafe {
        GetThreadTimes(
            GetCurrentThread(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    if ok == 0 {
        return Duration::ZERO;
    }
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    // FILETIME counts 100-nanosecond ticks.
    Duration::from_nanos(
        ticks(kernel)
            .saturating_add(ticks(user))
            .saturating_mul(100),
    )
}

/// What one read of a set of pieces found.
#[derive(Default)]
struct Found {
    entries: Vec<HistoryEntry>,
    ends: Vec<MatchEnd>,
    starts: Vec<MatchEnd>,
    /// The pieces that held any of it (the kept pieces), to read again next
    /// time.
    hot: Vec<Region>,
    /// The whole regions those pieces sat in, logged to show where the game
    /// keeps them.
    hit_regions: Vec<Region>,
    bytes: usize,
    /// Time spent copying memory out of the game; `search_time` is the time
    /// spent searching the copies.
    read_time: Duration,
    search_time: Duration,
    /// The match's players and where each one sat, so the next read goes
    /// straight to them instead of over the whole game again.
    players: Vec<(usize, MatchPlayer)>,
    /// Objects for watched accounts that failed the limits, and why.
    rejected: Vec<players::Rejected>,
    /// The text around the game's `steam_display` rich presence keys.
    presence: Vec<String>,
    /// Replay addresses, whole, once each.
    salts_urls: Vec<String>,
    /// Valve's replies to the client asking for a match's metadata.
    replies: Vec<super::salts_probe::Reply>,
    /// The lobby object for the match the console named.
    lobby_hits: Vec<super::salts_probe::LobbyHit>,
    /// The game's summaries of matches that started when an unkeyed reply
    /// says, a second way to key it (`Watching::reply_starts`).
    summaries: Vec<super::salts_probe::Summary>,
    /// Each history list found, kept apart: the game holds other players'
    /// histories too, and only a comparison with the account's known history
    /// can tell which list is this account's.
    runs: Vec<Vec<HistoryEntry>>,
    /// Where the game's rules object sits, for the objective timers.
    rules: Vec<usize>,
    /// Why the places holding the minimap bounds were not the rules object,
    /// a few of them, for the log when a pass finds none.
    rules_misses: Vec<String>,
    /// The game's Steam friend records (a full pass only).
    friend_records: Vec<usize>,
}

/// What a full pass looks for besides the history, the console and the
/// players: the accounts whose objects are worth a log line when turned
/// away, the lobby (lobby id, match id) whose modes are still unknown, and
/// the start times of Valve's replies the history did not key last pass,
/// whose match summaries can key them instead.
#[derive(Default)]
struct Watching<'a> {
    accounts: &'a [u32],
    lobby: Option<(u64, u64)>,
    reply_starts: &'a [u32],
}

/// Reads `regions` piece by piece and searches each piece for everything
/// [`Found`] holds. `throttle` marks a full pass: it pauses every
/// `THROTTLE_EVERY` bytes and also runs the searches only a full pass makes
/// (the rules object, friend records, Valve's replies, the lobby object).
fn read_pieces(
    game: &GameProcess,
    regions: &[Region],
    throttle: bool,
    our_account: Option<u32>,
    watching: &Watching<'_>,
    found: &mut Found,
) {
    let watch = watching.accounts;
    let watch_lobby = watching.lobby;
    let now = u32::try_from(unix_now()).unwrap_or(u32::MAX);
    let mut buf = vec![0_u8; CHUNK];
    let mut since_pause = 0_usize;
    let mut block_from = Instant::now();
    for region in regions {
        let mut off = 0_usize;
        while off < region.size {
            let want = CHUNK.min(region.size - off);
            let reading = Instant::now();
            let got = game.read(region.base + off, &mut buf[..want]);
            found.read_time += reading.elapsed();
            if got >= RECORD_SIZE {
                let piece = &buf[..got];
                let searching = Instant::now();
                let history = find_history(piece, now);
                let (ends, starts) = find_match_lines(piece);
                // The match's players, when the local account is known.
                let here = our_account.map_or_else(Vec::new, |account| {
                    players::find_players_watching(
                        piece,
                        Offsets::CURRENT,
                        account,
                        watch,
                        &mut found.rejected,
                    )
                });
                let presence_here = super::presence_probe::has_presence(piece);
                if presence_here && found.presence.len() < super::presence_probe::AT_MOST {
                    found
                        .presence
                        .extend(super::presence_probe::snippets(piece, our_account));
                }
                for url in super::salts_probe::urls(piece) {
                    if !found.salts_urls.contains(&url) {
                        found.salts_urls.push(url);
                    }
                }
                if throttle && found.rules.len() < 4 {
                    let (hits, misses) = super::rules::scan(piece, region.base + off);
                    if hits.is_empty() && found.rules_misses.len() < 4 {
                        found.rules_misses.extend(misses.into_iter().take(4));
                    }
                    found.rules.extend(hits);
                }
                if throttle && found.friend_records.len() < MAX_FRIEND_RECORDS {
                    found.friend_records.extend(
                        friends_presence::find_records(piece, region.base + off)
                            .into_iter()
                            .map(|(at, _)| at),
                    );
                }
                if throttle {
                    // Valve's replies can sit anywhere on the heap, so only
                    // a full pass looks for them.
                    for reply in super::salts_probe::replies(piece, region.base + off) {
                        if !found.replies.contains(&reply) {
                            found.replies.push(reply);
                        }
                    }
                    for summary in super::salts_probe::summaries(piece, region.base + off, watching.reply_starts) {
                        if !found.summaries.contains(&summary) {
                            found.summaries.push(summary);
                        }
                    }
                    if let Some((lobby_id, match_id)) = watch_lobby
                        && found.lobby_hits.len() < 3
                    {
                        found.lobby_hits.extend(super::salts_probe::find_lobby(
                            piece,
                            region.base + off,
                            lobby_id,
                            match_id,
                        ));
                    }
                }
                found.search_time += searching.elapsed();
                found.players.extend(
                    here.into_iter()
                        .map(|(at, player)| (region.base + off + at, player)),
                );
                if !history.is_empty()
                    || !ends.is_empty()
                    || presence_here
                {
                    if !found.hit_regions.contains(region) {
                        found.hit_regions.push(*region);
                    }
                    found.hot.push(Region {
                        base: region.base + off,
                        size: got,
                    });
                }
                // Records back to back form one player's history list. A run
                // needs at least two records to say whose it is.
                found.runs.extend(
                    super::runs_of(&history)
                        .into_iter()
                        .filter(|run| run.len() >= 2),
                );
                found.entries.extend(history.into_iter().map(|(_, e)| e));
                found.ends.extend(ends);
                found.starts.extend(starts);
            }
            found.bytes += got;
            since_pause += got;
            if throttle && since_pause >= THROTTLE_EVERY {
                since_pause = 0;
                let speed = speed();
                let rest = rest_after(pass_rest_fixed(speed), block_from.elapsed(), speed);
                if !rest.is_zero() {
                    thread::sleep(rest);
                }
                block_from = Instant::now();
            }
            if want <= OVERLAP || off + want >= region.size {
                break;
            }
            off += want - OVERLAP;
        }
    }
}

/// Newest first, one entry per match, at most `KEEP_ENTRIES`.
fn merge_entries(entries: Vec<HistoryEntry>) -> Vec<HistoryEntry> {
    let mut by_match: HashMap<u64, HistoryEntry> = HashMap::new();
    for entry in entries {
        by_match.entry(entry.match_id).or_insert(entry);
    }
    let mut out: Vec<HistoryEntry> = by_match.into_values().collect();
    out.sort_by(|a, b| {
        b.start_time
            .cmp(&a.start_time)
            .then(b.match_id.cmp(&a.match_id))
    });
    out.truncate(KEEP_ENTRIES);
    out
}

/// Whether the quick re-read of the kept pieces asks for a full pass: only
/// when those pieces held the match history or an end line at the last pass
/// and hold neither now, which means the game freed or moved them. Pieces
/// kept for other text (the rich presence, a replay address) never held
/// either, so finding nothing in them means nothing; treating it as a loss
/// runs a full pass about every 40 s, 8 GB and 5 s of CPU each, and stops
/// the player re-reads for the 10 s each pass takes.
///
/// Never in a match: the game rewrites the buffer the history sits in while
/// one is played, so every re-read finds it gone. Asking then runs a full
/// pass about every 48 s for the whole match, 11 to 18 s of CPU each, which
/// players feel as the game freezing. The history cannot change until the
/// match ends, and the end asks for a pass of its own.
fn watch_wants_pass(held_history: bool, entries_now: usize, ends_now: usize, in_match: bool) -> bool {
    !in_match && held_history && entries_now == 0 && ends_now == 0
}

/// How long after the game is attached the reader keeps looking for the
/// local player, until it finds them once.
const SETTLE_FOR: Duration = Duration::from_secs(600);

/// How many passes in one match may look for the rules object (the source
/// of the match timers) when the last one did not find it, a pass every
/// `MIN_PASS_GAP` ...
const RULES_TRIES: u32 = 4;
/// The first pass asked for only to find the rules object waits until the
/// lobby has been seated this long (21 Oct 2026). Across a week of logged
/// matches, passes 5 to 6 s after seating missed it about as often as they
/// found it, and most passes from 24 s on found it; a miss costs another
/// whole-game pass. Seating comes during the draft, before the match clock
/// runs, so the timers lose nothing by it. Passes asked for anything else
/// still look for it.
const RULES_FIRST_AFTER: Duration = Duration::from_secs(25);
/// ... and after those, one pass this often for as long as the match lasts
/// without it. The four tries have missed in a match that followed a replay
/// watched in the same game session, which left the timers gone for the rest
/// of the match.
const RULES_RETRY_EVERY: Duration = Duration::from_secs(300);

/// Whether a pass is wanted to find the rules object: seated in a match
/// without it, and not yet out of tries. Only a full pass finds the object.
/// A match's first pass can come before the object exists, or the object
/// can move, and in a match the scheduled passes are 30 minutes apart, so
/// without these tries the timers could be missing for most of the match.
///
/// Not while the entity list answers and has given the rules object before
/// (`by_list`): then no object in the list is no match on (a party's hideout
/// seats its players too), and a pass finds none either.
fn rules_pass_wanted(
    seated_for: Option<Duration>,
    held: bool,
    tries: u32,
    since_pass: Option<Duration>,
    by_list: bool,
) -> bool {
    !by_list
        && seated_for.is_some_and(|s| s >= RULES_FIRST_AFTER)
        && !held
        && (tries < RULES_TRIES || since_pass.is_none_or(|gap| gap >= RULES_RETRY_EVERY))
}

/// How many passes in one match may look for players missing from the
/// lobby, a pass every `MIN_PASS_GAP`.
const SHORT_TRIES: u32 = 4;
/// What a full pass costs, counted in sweeps. A measured pass over about
/// 9 GB took about 10 s of CPU; a sweep of the same memory costs about 2.7 s,
/// the pass's 2.2 s of reading plus about 54 ms a gigabyte of searching for
/// players. The budget for finding missing players is `SHORT_TRIES` full
/// passes, and each sweep spends a quarter of one.
const SWEEPS_PER_PASS: u32 = 4;

/// The tries spent on missing players, `spent` counted in sweeps; a pass
/// partly paid for by sweeps counts whole, so the budget is never exceeded.
fn short_tries(spent: u32) -> u32 {
    spent.div_ceil(SWEEPS_PER_PASS)
}

/// How many seats of the running match were not read. Seats say the mode:
/// a 6v6 seats team 2 in 1 to 6 and team 3 in 7 to 12, Street Brawl seats
/// them in 1 to 4 and 5 to 8 (as read from the live game). While the seats
/// read could belong to either mode, both modes have a seat missing, so the
/// 6v6 count is given.
fn missing_seats(players: &[MatchPlayer]) -> usize {
    let mut seats: Vec<(u8, u8)> = players.iter().filter(|p| p.slot > 0).map(|p| (p.team, p.slot)).collect();
    if seats.is_empty() {
        return 0;
    }
    seats.sort_unstable();
    seats.dedup();
    let full: usize = if brawl_seated(&seats) { 8 } else { 12 };
    full.saturating_sub(seats.len())
}

/// Whether a pass is wanted for players missing from the lobby: seated with
/// seats unread, and not yet out of tries. Players are only found by reading
/// the whole game and are then re-read where they were found, so a pass that
/// comes while the match is still loading them would otherwise leave the
/// lobby short for the whole match. A player who left keeps the seat empty
/// for good, so the tries are capped.
fn short_pass_wanted(seated: bool, missing: usize, tries: u32) -> bool {
    seated && missing > 0 && tries < SHORT_TRIES
}

/// Whether a pass is wanted because the game was attached and the local
/// player has not been read yet. The first pass often runs at the main menu
/// a few seconds after launch, with about 1.7 GB mapped and no players. That
/// counts as loaded, so without this the next pass would be the idle one ten
/// minutes later, and the hideout, the party and the queue that follow
/// within a minute would go unseen.
fn settling_pass_wanted(attached_for: Duration, seen_us: bool) -> bool {
    !seen_us && attached_for < SETTLE_FOR
}

/// Whether a full pass asked for to find players (`wanted`) is still wanted
/// after a turn: not once that turn's own sweep (`swept`) read our player
/// (`us_read`) with no seat unread, the very thing the pass was for, unless a
/// pass is owed because the last one read a game still starting
/// (`loading_owed`), whose history and friends a sweep does not read. Only a
/// sweep's find counts: while the queue pops the hideout party is still read
/// without one, and the pass asked for then must keep waiting. Without this a
/// sweep that found the player was followed four seconds later by the pass
/// that had been asked for before it: 8 GB and 34 s of CPU on a slow PC for
/// nothing (log 21, 26 Nov 2026).
fn players_pass_still_wanted(wanted: bool, loading_owed: bool, swept: bool, us_read: bool, missing: usize) -> bool {
    wanted && (loading_owed || !(swept && us_read && missing == 0))
}

/// Whether the game's entity list ([`world`]) answers for the players, so
/// nothing is swept and no pass is asked for to find them: it has read our
/// player in this game (`read_us`), or a match is being watched, which seats
/// us nowhere. A world still loading holds no player object at all, so the
/// list is believed while it reads nothing too. Until it has read our player
/// once the sweeps and passes run as they always did, so a game update that
/// moves what the list reads costs searches, never the players.
///
/// Eight minutes of a player's log on 31 Dec 2026, going from match to match
/// as a spectator: 33 sweeps of about 5 GB, 66 s of CPU, most of them
/// reading twelve players and looking on for a seat of ours. Across that log
/// and a week of another PC's, one sweep read an account not seen before
/// while the list was down, as the next world was loading.
fn list_answers(read_us: bool, watching: bool) -> bool {
    read_us || watching
}

/// Whether the players' thread asks the entity list this turn: a lobby not
/// fully read, a pass wanted for players, or no rules object held. In a
/// fully read match the objects are re-read where they are.
fn list_wanted(full_match: bool, want_for_players: bool, rules_held: bool) -> bool {
    !full_match || want_for_players || !rules_held
}

/// How soon the next turn comes while the list answers and a lobby is about
/// to be seated with nobody read yet: a look costs about a millisecond, so
/// it need not wait a loop.
const LIST_EVERY: Duration = Duration::from_secs(1);

/// How long after the last sign of players coming the reader keeps sweeping
/// for them (see `seating_sweeps`).
const SEATING_FOR: Duration = Duration::from_secs(240);
/// For this long after a sign the sweeps come one loop apart, then every
/// `SWEEP_SLOW_GAP`. Across a week of logged matches, the first players of
/// every match except a custom lobby still filling were readable within 51 s
/// of the sign (the queue popping, the game attaching).
const SWEEP_FAST_FOR: Duration = Duration::from_secs(90);
/// The least time from the end of one read of the whole game (a sweep or a
/// full pass) to the start of a sweep: one turn of the loop.
const SWEEP_GAP: Duration = Duration::from_secs(4);
/// The same after the first `SWEEP_FAST_FOR`.
const SWEEP_SLOW_GAP: Duration = Duration::from_secs(25);
/// A sweep pauses this long after every `THROTTLE_EVERY` bytes. A measured
/// full pass over 9.1 GB spent 2.2 s reading and 7.8 s searching, about
/// 70 ms of work per 64 MB, and with its 40 ms rest it takes about 64% of a
/// core while it runs. A sweep searches for players alone, 3.4 ms per 64 MB
/// against the pass's 54 (measured on a synthetic heap shaped like the
/// game's, where all the searches together came within about 1% of the real
/// pass), so it works about 19 ms per 64 MB, and a 10 ms rest keeps it at
/// the same share of a core.
const SWEEP_PAUSE: Duration = Duration::from_millis(10);

/// Whether the reader sweeps for players: a sign came `since` ago that a
/// lobby is about to be seated, and nobody is read, or (in the first
/// `SWEEP_FAST_FOR`) a match is seated with seats unread. The signs are the
/// lobby emptying, the queue stopping, the console naming a match and the
/// game attaching (see `run`).
///
/// Players are only found by reading the whole game, and they become
/// readable at a moment no event marks: the hideout party leaves memory as
/// the queue pops, and the match's players appear some seconds later. A full
/// pass takes 15 to 20 s and waits `MIN_PASS_GAP` after the last, so a match
/// not yet loaded at the first pass would wait out the gap and a second
/// pass, often 45 to 55 s in all. A sweep looks for players alone at a
/// quarter of the cost, so sweeps can run a loop apart until the players
/// turn up. The same holds after a match ends, when the hideout is read
/// again.
fn seating_sweeps(since: Option<Duration>, players_now: usize, seated_short: bool) -> bool {
    since.is_some_and(|gap| {
        gap < SEATING_FOR && (players_now == 0 || (seated_short && gap < SWEEP_FAST_FOR))
    })
}

/// Whether a sweep runs now: sweeping (`seating_sweeps`), and the last read
/// of the whole game, a sweep or a full pass, ended `since_read` ago, at
/// least `SWEEP_GAP` in the first `SWEEP_FAST_FOR` after the sign and
/// `SWEEP_SLOW_GAP` after that. On a slow PC, where the last sweep took
/// (`took`) more than `SLOW_SWEEP`, never sooner than that times
/// `SWEEP_FAST_RATIO` or `SWEEP_SLOW_RATIO`.
///
/// A sweep reads the whole game, about 9.5 GB, in about 6 s on a mid-range
/// PC, so sweeps a fixed 4 s apart keep the reader busy 60% of the time
/// after every match, and on a slow PC, where a sweep takes 15 s or more,
/// almost all of the time, competing with the game. Spaced by what the last
/// sweep took, the reader is busy at most half the time while the next
/// lobby is coming and a fifth of it after. A PC that sweeps within
/// `SLOW_SWEEP` keeps the fixed spacing: replaying a week of logged matches
/// (`seating_replay`) with the proportional spacing everywhere read lobbies
/// up to 7.6 s later.
fn sweep_due(
    since: Option<Duration>,
    players_now: usize,
    seated_short: bool,
    since_read: Option<Duration>,
    took: Option<Duration>,
) -> bool {
    let fast = since.is_some_and(|s| s < SWEEP_FAST_FOR);
    let (floor, ratio) = if fast {
        (SWEEP_GAP, SWEEP_FAST_RATIO)
    } else {
        (SWEEP_SLOW_GAP, SWEEP_SLOW_RATIO)
    };
    let gap = match took {
        Some(took) if took > SLOW_SWEEP => floor.max(took * ratio),
        _ => floor,
    };
    seating_sweeps(since, players_now, seated_short) && since_read.is_none_or(|read| read >= gap)
}

/// The rest after a read of the whole game, as a multiple of how long it
/// took: 1 keeps the reader busy at most half the time, 4 a fifth.
const SWEEP_FAST_RATIO: u32 = 1;
const SWEEP_SLOW_RATIO: u32 = 4;
/// A sweep slower than this marks a slow PC. On a mid-range PC a sweep
/// takes about 6 s.
const SLOW_SWEEP: Duration = Duration::from_secs(8);

/// A sweep at the sign itself stops this long after the sign, so it is over
/// before the sweep a loop after the sign (`follow_up_due`), with half a
/// second spare for the turn's other reads.
const AT_ONCE_BY: Duration = Duration::from_millis(4500);

/// Whether the turn after a sign comes at once and sweeps, instead of a loop
/// later, so the Lobby's players show up sooner. Across 16 lobbies in our
/// test PC's logs the first sweep began exactly
/// one loop (5.0 s) after the sign and read the lobby every time, a median
/// 9.0 s after it, so up to that loop was spent waiting. Not when players
/// are read, nor after a turn that read the whole game (`read_now`: a sweep
/// or a full pass), nor when the last sweep took
/// longer than `AT_ONCE_BY`: a sweep right after a sign took up to 2.7 times
/// the one before it in those logs (the game grows as the match loads), and
/// one that cannot finish by the deadline is cut there, so a PC that sweeps
/// that slowly keeps the old timing until a sweep is quick again.
fn sweep_at_once(sign_now: bool, players_now: usize, read_now: bool, last_took: Option<Duration>) -> bool {
    sign_now && players_now == 0 && !read_now && last_took.is_none_or(|t| t <= AT_ONCE_BY)
}

/// Whether the sweep a loop after a sign runs, even though a sweep at the
/// sign ended less than `SWEEP_GAP` before it: it is the sweep the reader
/// ran a loop after every sign before it swept at once, so no lobby is read
/// later than it was. `due_at` is a loop after the last sign.
fn follow_up_due(due_at: Option<Instant>, now: Instant, sweeping: bool) -> bool {
    sweeping && due_at.is_some_and(|at| now >= at)
}

/// How long the loop rests before its next turn: none when that turn sweeps
/// at the sign, else `PLAYERS_EVERY`, or less to start the turn at
/// `follow_up_at`, a loop after the sign, as it started before a sweep at
/// the sign took up part of the loop.
fn next_turn_in(at_once: bool, follow_up_at: Option<Instant>, now: Instant) -> Duration {
    if at_once {
        return Duration::ZERO;
    }
    follow_up_at.map_or(PLAYERS_EVERY, |at| at.saturating_duration_since(now).min(PLAYERS_EVERY))
}

/// Whether a full pass asked for only to find players waits: the sweeps are
/// looking (`sweeping`), and it is still the first `SWEEP_FAST_FOR` after
/// the sign. Such a pass takes 15 to 20 s and the sweeps stop for it, so a
/// pass that starts just as the match becomes readable holds the lobby back
/// by several seconds (eight, in a replayed log of a game attached while it
/// was still starting). After the quick sweeps it runs, so a game left at a
/// menu still has its history and friends read within a couple of minutes.
fn player_pass_waits(since: Option<Duration>, sweeping: bool) -> bool {
    sweeping && since.is_some_and(|s| s < SWEEP_FAST_FOR)
}

/// Whether the queue just stopped: it ran at the last read and does not now.
/// A popped queue loads a match; a cancelled one leaves the party, which is
/// read and ends the sweeps.
fn queue_stopped(was: bool, now: bool) -> bool {
    was && !now
}

/// Finds every player object in `regions` and nothing else: the search a
/// full pass makes for players, without the history, the console, the
/// rules, Valve's replies or the friend records. `read` takes an address
/// and a buffer and returns the bytes read; outside tests it reads the
/// game. Pieces overlap as a full pass's do, so an object across two is
/// read whole. `pause` runs after every `THROTTLE_EVERY` bytes with how long
/// those bytes took to read and search, and returns whether to carry on: a
/// sweep with a deadline stops there, having read only part of the game.
/// Returns the bytes read.
fn sweep_players(
    read: impl Fn(usize, &mut [u8]) -> usize,
    regions: &[Region],
    our_account: u32,
    mut pause: impl FnMut(Duration) -> bool,
    found: &mut Vec<(usize, MatchPlayer)>,
) -> usize {
    let mut buf = vec![0_u8; CHUNK];
    let mut bytes = 0_usize;
    let mut since_pause = 0_usize;
    let mut block_from = Instant::now();
    'regions: for region in regions {
        let mut off = 0_usize;
        while off < region.size {
            let want = CHUNK.min(region.size - off);
            let got = read(region.base + off, &mut buf[..want]);
            found.extend(
                players::find_players(&buf[..got], Offsets::CURRENT, our_account)
                    .into_iter()
                    .map(|(at, player)| (region.base + off + at, player)),
            );
            bytes += got;
            since_pause += got;
            if since_pause >= THROTTLE_EVERY {
                since_pause = 0;
                if !pause(block_from.elapsed()) {
                    break 'regions;
                }
                block_from = Instant::now();
            }
            if want <= OVERLAP || off + want >= region.size {
                break;
            }
            off += want - OVERLAP;
        }
    }
    // Overlapping pieces find an object twice.
    found.sort_by_key(|(at, _)| *at);
    found.dedup_by_key(|(at, _)| *at);
    bytes
}

/// Logs where the player objects a read of the whole game found sat, and how
/// many of those regions held players at the last read that found any. That
/// shows whether reading only those regions while a match loads would be
/// enough to find the new lobby. `before` is replaced by the regions found
/// now.
fn note_player_regions(how: &str, regions: &[Region], spots: &[usize], before: &mut Vec<Region>) {
    let now = regions_holding(regions, spots);
    if now.is_empty() {
        return;
    }
    let again = now
        .iter()
        .filter(|r| before.iter().any(|b| b.base == r.base))
        .count();
    let sizes: Vec<String> = now.iter().map(|r| format!("{} KB", r.size >> 10)).collect();
    info!(
        "Game memory: {how} found {} player objects in {} regions ({}), {again} of them holding players at the last read that found any",
        spots.len(),
        now.len(),
        sizes.join(", ")
    );
    *before = now;
}

/// The regions holding `spots`, once each, by base. `regions` is sorted by
/// base, as the process lists them.
fn regions_holding(regions: &[Region], spots: &[usize]) -> Vec<Region> {
    let mut out: Vec<Region> = Vec::new();
    for &spot in spots {
        let i = regions.partition_point(|r| r.base <= spot);
        if let Some(r) = i.checked_sub(1).map(|i| regions[i])
            && spot < r.base + r.size
            && !out.contains(&r)
        {
            out.push(r);
        }
    }
    out.sort_by_key(|r| r.base);
    out
}

/// How long after a match ends the reader keeps looking for Valve's reply
/// for it (the metadata salt), a pass every `MIN_PASS_GAP`.
const REPLY_FOR: Duration = Duration::from_secs(300);

/// How long after a match ends the first pass for its reply waits. The game
/// holds Valve's reply 11 to 13 s after the end (28 Nov and 5 Dec 2026). A
/// pass begun at once can read the reply's memory before it arrives, and on a
/// PC short of memory that pass takes a minute: on 11 Dec 2026 one began 6 s
/// after match 152322122 ended, read for 67 s and found no reply.
const REPLY_FIRST_LOOK: Duration = Duration::from_secs(12);

/// Valve's replies a pass read but could not key, kept with the matches
/// offered as their key, so Valve can be asked again without the game.
///
/// A reply is keyed to a match that just ended only once Valve's CDN has the
/// match's file under the reply's salt, and the file appears 70 to 85 s after
/// the end. The asking used to happen only inside a pass, so a player who
/// closed the game within a minute of the end lost the salts: on 28 Nov 2026
/// the pass 11 s after match 145309994 ended held its reply, Valve answered
/// 404, the game closed 19 s later, and the same address answered 200 within
/// the minute. The reply is a few numbers already read, so the asking needs
/// no game and no reading: it goes on at `kept_ask_gap` for `REPLY_FOR` after
/// the last pass that held the reply, within `KEPT_ASKS_PER_PAIR`.
///
/// The asking was every `MIN_PASS_GAP` with the game closed and left to the
/// passes with it open, so a match's salts went out up to a pass late: on
/// 5 Dec 2026 match 148889389's file was asked for 13 s after the end (404)
/// and next 50 s later (200), and nine matches on one PC sent their salts 47
/// to 93 s after the end. Asked every turn of the loop, the salts go out
/// within seconds of Valve publishing the file, and while a reply is held
/// for the match being waited on no pass is run for it (`reply_pass_wanted`).
struct KeptReplies {
    replies: Vec<super::salts_probe::Reply>,
    endings: Vec<super::salts_probe::Ending>,
    /// When the last pass that held them ran.
    kept: Instant,
    /// When Valve was last asked about them.
    asked: Instant,
    /// When a pass first held one of these replies (`carried_from`).
    since: Instant,
    /// How long Valve took to answer the last asking.
    took: Duration,
}

/// How long after Valve was last asked about the kept replies it is asked
/// again: under `PLAYERS_EVERY`, so every turn of the loop asks.
const KEPT_ASK_GAP: Duration = Duration::from_secs(4);
/// The gap once the replies have been held for `KEPT_ASK_QUICK_FOR`, or when
/// Valve took over `KEPT_ASK_SLOW_ANSWER` to answer: the loop waits on the
/// answer, and the players are read on the same loop.
const KEPT_ASK_SLOW_GAP: Duration = Duration::from_secs(15);
/// Valve publishes a match's file within two minutes of its end as a rule
/// (12 to 48 s on 5 Dec 2026, 70 to 85 s on 28 Nov, up to 165 s on 21 Sep).
const KEPT_ASK_QUICK_FOR: Duration = Duration::from_secs(120);
const KEPT_ASK_SLOW_ANSWER: Duration = Duration::from_secs(2);
/// The most askings about one kept (match, reply) pair, the passes' own
/// included: two minutes at the quick gap and the rest of the time a reply
/// is kept at the slow one.
const KEPT_ASKS_PER_PAIR: usize = 60;
/// How long after a match is over a reply held for it spares the passes that
/// look for one. Past this Valve is late with the file and the passes run as
/// they did, should the reply held not be the match's after all.
const KEPT_SPARES_PASSES_FOR: Duration = Duration::from_secs(120);

impl KeptReplies {
    /// What a pass leaves to keep: the replies it could not key that carry a
    /// metadata salt, less those `keyed` just now (match, metadata salt), and
    /// the matches offered that are still without a reply. None when either
    /// is empty.
    fn after_a_pass(
        unkeyed: &[super::salts_probe::Reply],
        endings: &[super::salts_probe::Ending],
        keyed: &[(u64, u32)],
    ) -> Option<Self> {
        let replies: Vec<_> = unkeyed
            .iter()
            .filter(|r| r.metadata_salt != 0 && !keyed.iter().any(|(_, salt)| *salt == r.metadata_salt))
            .copied()
            .collect();
        let endings: Vec<_> = endings
            .iter()
            .filter(|e| !keyed.iter().any(|(id, _)| *id == e.match_id))
            .copied()
            .collect();
        let now = Instant::now();
        (!replies.is_empty() && !endings.is_empty()).then_some(Self {
            replies,
            endings,
            kept: now,
            asked: now,
            since: now,
            took: Duration::ZERO,
        })
    }

    /// Keeps the time a reply was first held when the pass before held one of
    /// the same replies: each pass keeps anew, and the quick asking is for
    /// the first minutes after the first.
    fn carried_from(mut self, before: Option<&Self>) -> Self {
        if let Some(before) = before
            && before.replies.iter().any(|b| self.replies.iter().any(|r| r.metadata_salt == b.metadata_salt))
        {
            self.since = before.since;
        }
        self
    }

    /// Whether a reply is held whose own end is `match_id`'s: the match's
    /// reply, read already and only waiting on Valve's file.
    fn holds_reply_for(&self, match_id: u64) -> bool {
        self.endings
            .iter()
            .filter(|e| e.match_id == match_id)
            .any(|e| self.replies.iter().any(|r| e.is_end_of(r)))
    }

    /// Drops the matches that have their reply by now (`replied`), however
    /// they got it.
    fn forget(&mut self, replied: &[u64]) {
        self.endings.retain(|e| !replied.contains(&e.match_id));
    }

    fn is_empty(&self) -> bool {
        self.replies.is_empty() || self.endings.is_empty()
    }

    /// Asks Valve once more. What it agrees to is returned and no longer
    /// kept: the match, and every copy of the reply (memory often holds two).
    fn ask(
        &mut self,
        tried: &mut Vec<(u64, u32)>,
        has: &dyn Fn(&str) -> bool,
    ) -> Vec<(u64, super::salts_probe::Reply)> {
        let from = Instant::now();
        let keyed = super::salts_probe::key_by_endings_within(
            &self.replies,
            &self.endings,
            tried,
            KEPT_ASKS_PER_PAIR,
            has,
        );
        self.took = from.elapsed();
        for (match_id, reply) in &keyed {
            self.replies.retain(|r| r.metadata_salt != reply.metadata_salt);
            self.endings.retain(|e| e.match_id != *match_id);
        }
        keyed
    }
}

/// How long after Valve was last asked about the kept replies it is asked
/// again, the game open or closed: every turn of the loop for the first
/// minutes a reply is `held`, then every `KEPT_ASK_SLOW_GAP`, and at that gap
/// whenever Valve `took` long to answer the last asking.
fn kept_ask_gap(held: Duration, took: Duration) -> Duration {
    if held >= KEPT_ASK_QUICK_FOR || took > KEPT_ASK_SLOW_ANSWER { KEPT_ASK_SLOW_GAP } else { KEPT_ASK_GAP }
}

/// How long the loop waits for the game to start: a turn sooner while
/// replies are kept, so Valve is asked as often with the game closed as open.
fn game_check_in(replies_kept: bool) -> Duration {
    if replies_kept { PLAYERS_EVERY } else { GAME_CHECK_EVERY }
}

/// One turn of the asking about the kept replies: drops what is settled or
/// too old, asks Valve when it is time, and hands on the addresses of what
/// Valve agreed to (`on_salts`), once each, as a pass does.
fn ask_about_kept(
    kept_replies: &mut Option<KeptReplies>,
    replied: &mut Vec<u64>,
    tried: &mut Vec<(u64, u32)>,
    salts_sent: &mut Vec<String>,
    has: &dyn Fn(&str) -> bool,
    on_salts: &dyn Fn(&str),
) {
    let Some(kept) = kept_replies.as_mut() else {
        return;
    };
    kept.forget(replied);
    if kept.is_empty() {
        *kept_replies = None;
        return;
    }
    if kept.kept.elapsed() >= REPLY_FOR {
        info!(
            "Game memory: Valve never had the file for the {} kept (matches offered: {:?})",
            plural(kept.replies.len(), "reply", "replies"),
            kept.endings.iter().map(|e| e.match_id).collect::<Vec<_>>()
        );
        *kept_replies = None;
        return;
    }
    if kept.asked.elapsed() < kept_ask_gap(kept.since.elapsed(), kept.took) {
        return;
    }
    kept.asked = Instant::now();
    for (match_id, reply) in kept.ask(tried, has) {
        if !replied.contains(&match_id) {
            replied.push(match_id);
        }
        info!(
            "Game memory: Valve's reply for match {match_id}, kept from the last pass, keyed now that Valve has its file: cluster {}, metadata salt {}, replay salt {}",
            reply.cluster, reply.metadata_salt, reply.replay_salt
        );
        let metadata = super::salts_probe::url(match_id, reply.cluster, reply.metadata_salt);
        let replay =
            (reply.replay_salt != 0).then(|| super::salts_probe::dem_url(match_id, reply.cluster, reply.replay_salt));
        for url in std::iter::once(metadata).chain(replay) {
            if !salts_sent.contains(&url) {
                info!("Game memory: replay address from a kept reply: {url}");
                on_salts(&url);
                salts_sent.push(url);
            }
        }
    }
    if kept.is_empty() {
        *kept_replies = None;
    }
}

/// "1 reply", "2 replies".
fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Whether the console's match marker asks for a full pass: only for a match
/// id not seen before, whose players and lobby object are new on the heap.
/// Losing the marker and finding the same one again is the game rewriting
/// its console buffer mid-match, not news; treating it as news runs a full
/// pass about every 50 s through the first minutes of a match, 13 to 22 s
/// of CPU each. A match's end asks for its own pass.
/// The newest match known to be over, by its end line or the game ending it.
fn match_over_id(view: &MemoryView) -> Option<u64> {
    view.last_match_end
        .map(|e| e.match_id)
        .max(view.game_end.map(|g| g.match_id))
}

/// The lobby whose object the full pass looks for, for the match's modes:
/// the match the console names now, or failing that the last it named while
/// that match is not over, and only while the modes are not known.
fn lobby_to_watch(
    named: Option<MatchEnd>,
    last: Option<MatchEnd>,
    modes_known: bool,
    over: Option<u64>,
) -> Option<(u64, u64)> {
    if modes_known {
        return None;
    }
    named
        .or(last.filter(|s| over < Some(s.match_id)))
        .map(|s| (s.lobby_id, s.match_id))
}

/// Whether modes read for `modes_for` still describe the match the game is
/// in (`current`): kept while the console's name comes and goes, dropped
/// once another match is named or this one is over.
fn modes_belong(modes_for: Option<u64>, current: Option<u64>) -> bool {
    modes_for.is_some() && modes_for == current
}

fn console_names_new_match(now: Option<u64>, seen: Option<u64>) -> bool {
    now.is_some_and(|id| seen.is_none_or(|seen| id > seen))
}

/// The match that is ending as the lobby empties: the newest the worker
/// knows of. Match ids only rise. The last end line alone is not enough:
/// once this match's start line has left memory, the last end line names
/// the match before it.
fn ending_match(started: Option<u64>, last_started: Option<u64>, last_end: Option<u64>) -> Option<u64> {
    [started, last_started, last_end].into_iter().flatten().max()
}

/// Whether a match is being played: the rules object reads "in progress"
/// (7) for the match the console last named, and no end line has closed it.
/// A rules object with no match named (a replay) is not one.
fn match_running(rules_state: Option<u32>, named: Option<u64>, last_end: Option<u64>) -> bool {
    rules_state == Some(STATE_IN_PROGRESS) && named.is_some_and(|m| last_end.is_none_or(|e| e < m))
}

/// The regions a read of the whole game takes: only the parts in RAM when
/// `in_ram` (sweeps, and passes while a match is on), or all of them when
/// Windows will not say or out of a match, where the history and Valve's
/// replies can sit in memory the game has not touched for a while. Logs the
/// split the first time and whenever it moves by a gigabyte.
fn regions_to_read(process: &GameProcess, in_ram: bool, logged: &mut Option<usize>) -> (Vec<Region>, bool) {
    let all = process.private_regions();
    if !in_ram {
        return (all, false);
    }
    let asking = Instant::now();
    let Some(resident) = process.resident(&all) else {
        return (all, false);
    };
    let total: usize = all.iter().map(|r| r.size).sum();
    let kept: usize = resident.iter().map(|r| r.size).sum();
    if logged.is_none_or(|before| before.abs_diff(kept) >= 1 << 30) {
        *logged = Some(kept);
        info!(
            "Game memory: reading only what is in RAM, {} of {} MB ({} ms to ask)",
            kept >> 20,
            total >> 20,
            asking.elapsed().as_millis()
        );
    }
    (resident, true)
}

/// Whether our player is playing a match the console has not named yet:
/// in a seat only a match uses (`in_play_seat`), and moving since the last
/// read (`last`). A finished match leaves our object frozen in its seat for
/// minutes, which is not this. Without it a Street Brawl read with five of its players,
/// before the console's line or the rules object turned up, counted as a
/// party in the hideout: the timers were not looked for, the reads were not
/// a match's, and Discord said the hideout.
fn playing_unnamed(us: Option<&MatchPlayer>, last: Option<&MatchPlayer>) -> bool {
    us.zip(last).is_some_and(|(us, last)| {
        in_play_seat(us) && us.account_id == last.account_id && !reads_as(us, last)
    })
}

/// A seat only a match uses: team 3 past any seat a party uses (6v6 seats
/// team 3 in 7 to 12, Street Brawl in 5 to 8), or any team but the
/// spectators' with a lane, which the game gives only in a match. Team 2
/// seats 1 to 6 are also the hideout's, so there the lane is what tells: a
/// private lobby of our own, with nobody queueing and no bot to name it,
/// sat on team 2 slot 1 with lane 6 and was read as the hideout all match,
/// so its console line was never looked for (28 Oct 2026).
fn in_play_seat(us: &MatchPlayer) -> bool {
    (us.team == 3 && usize::from(us.slot) > PARTY_MAX) || (us.team != SPECTATORS && us.lane.is_some())
}

/// Whether the match timers show: our player seated, the rules object
/// reading "in progress", and, when the console has named the match, that
/// match not closed by an end line. The console's name is not required: a
/// player's log had a whole match read with its rules and
/// players but the console line never found, and the timers never showed.
/// A replay seats nobody, and a finished match's rules object no longer
/// reads in progress, so neither needs the name to be told apart.
///
/// Never in Street Brawl (`brawl`): it has no bridge buffs and no mid boss.
fn timers_on(seated: bool, rules_state: Option<u32>, named: Option<u64>, running: bool, brawl: bool) -> bool {
    !brawl && seated && rules_state == Some(STATE_IN_PROGRESS) && (running || named.is_none())
}

/// The game mode the lobby object gives Street Brawl (ECitadelGameMode).
const GAME_MODE_STREET_BRAWL: u32 = 4;

/// Whether the seats read are Street Brawl's: it seats team 3 from slot 5,
/// a 6v6 from slot 7 (as read from the live game).
fn brawl_seated(seats: &[(u8, u8)]) -> bool {
    seats.iter().any(|&(team, slot)| team == 3 && (1..=6).contains(&slot))
}

/// Whether the match is Street Brawl: the lobby's game mode when known,
/// else its seats.
fn street_brawl(modes: Option<(u32, u32)>, players: &[MatchPlayer]) -> bool {
    modes.is_some_and(|(_, game)| game == GAME_MODE_STREET_BRAWL)
        || brawl_seated(&players.iter().map(|p| (p.team, p.slot)).collect::<Vec<_>>())
}

/// Whether the local player is seated in a match, which drives the passes
/// for missing players and for the rules object, and the timers. Our object
/// off slot 0 is not enough: since the City Never Sleeps update the hideout
/// seats a party from slot 1, and a party of three would otherwise count as
/// a match with nine seats missing. Nor is a player count: a match read down
/// to our object alone is still a match while the rules object says one is
/// running.
fn seated_in_match(players: &[MatchPlayer], match_named: bool, running: bool) -> bool {
    players.iter().any(|p| p.is_us && p.slot > 0)
        && !party_shaped(players, match_named, running)
        && (running || players.len() > 2)
}

/// How long a match's players may be unreadable before the match counts as
/// over without an end line. Mid match the players can stop reading for
/// about a minute and then be found again by a pass (one gap measured
/// 67 s); dropping them at once would report the match as over.
const HOLD_LOBBY_FOR: Duration = Duration::from_secs(120);
/// The rules object's state while a match is played.
const STATE_IN_PROGRESS: u32 = 7;

/// Whether the last read players are kept although none read now. Only in
/// a match (the hideout party leaving memory means the queue popped, see
/// `seating_sweeps`), only while no end line names this match, never
/// once the rules object says the match is not being played, and for at
/// most `HOLD_LOBBY_FOR`: an end whose line is never read still ends.
fn hold_lobby(
    in_match: bool,
    current: Option<u64>,
    last_end: Option<u64>,
    rules_state: Option<u32>,
    gone_for: Duration,
) -> bool {
    in_match
        && current.is_some_and(|c| last_end.is_none_or(|e| e < c))
        && rules_state.is_none_or(|s| s == STATE_IN_PROGRESS)
        && gone_for < HOLD_LOBBY_FOR
}

/// What a player object read as, to tell when it last changed.
type Reading = (u32, u8, u8, u32, u32, u32, u32, u32, u32, Option<u32>);

fn reading_of(p: &MatchPlayer) -> Reading {
    (
        p.account_id,
        p.team,
        p.slot,
        p.hero_id,
        p.level,
        p.net_worth,
        p.kills,
        p.deaths,
        p.assists,
        p.game_time.map(f32::to_bits),
    )
}

/// An object's last reading, when that reading began, and when it was last
/// read at all, by address.
type Seen = HashMap<usize, (Reading, Instant, Instant)>;

/// How long an object no read has found is remembered.
const SEEN_FOR: Duration = Duration::from_secs(600);

/// Notes each object's reading, keeping when it last changed.
fn note_readings(seen: &mut Seen, found: &[(usize, MatchPlayer)], now: Instant) {
    for (at, p) in found {
        let r = reading_of(p);
        match seen.get_mut(at) {
            Some((old, _, last)) if *old == r => *last = now,
            Some(entry) => *entry = (r, now, now),
            None => {
                seen.insert(*at, (r, now, now));
            }
        }
    }
    seen.retain(|_, (_, _, last)| now.duration_since(*last) < SEEN_FOR);
}

/// A lobby this size is a match, where every seat holds one player.
const SEAT_LOBBY_MIN: usize = 10;

/// Two objects in one seat (team and slot) of a match: one is a player, the
/// other an object an earlier match left behind, frozen at its final
/// numbers. The one whose reading changed last is the player.
/// `match_leftover` cannot catch this case: it only knows the roster of the
/// match the console last named, and only once that match's end line is
/// read, so an earlier match's object sitting in a seat of the live match
/// passes it. Without this a seat can show two players for a whole match.
/// Only in a lobby of `SEAT_LOBBY_MIN` or more; a tie (both first read
/// together) keeps both until one moves. Returns how many were dropped.
fn drop_seat_doubles(found: &mut Vec<(usize, MatchPlayer)>, changed: impl Fn(usize) -> Option<Instant>) -> usize {
    if found.len() < SEAT_LOBBY_MIN {
        return 0;
    }
    let mut drop: Vec<usize> = Vec::new();
    for (at, p) in found.iter() {
        if p.slot == 0 {
            continue;
        }
        let mine = changed(*at);
        let newer = found.iter().any(|(other, q)| {
            other != at && q.team == p.team && q.slot == p.slot && changed(*other) > mine
        });
        if newer {
            drop.push(*at);
        }
    }
    found.retain(|(at, _)| !drop.contains(at));
    drop.len()
}

/// Whether the one player read is our own object left behind by a match
/// that is over. When a match ends the other players' objects can leave
/// memory while ours stays, frozen at its final numbers, so the lobby never
/// empties: no end is noticed, no reply looked for, and the hideout party
/// is never read. In a match the game time on our object moves on every
/// read, pauses included (see `rules`), so a lone object whose game time
/// has not moved is a leftover.
fn stale_lone_us(players: &[MatchPlayer], had_match: bool, last_time: Option<f32>) -> bool {
    match players {
        [us] => {
            had_match
                && us.is_us
                && us.game_time.is_some()
                && us.game_time == last_time
        }
        _ => false,
    }
}

/// Each player's (team, slot, lane, entity index, badge) as a log line: the
/// fields that place a player on the game's top bar.
fn top_bar_line(players: &[MatchPlayer]) -> String {
    format!(
        "Game memory: top bar (team, slot, lane, index, badge) {:?}",
        players
            .iter()
            .map(|p| (p.team, p.slot, p.lane, p.entity_index, p.rank_badge))
            .collect::<Vec<_>>()
    )
}

/// When the rejuvenator's credits were banked, on the match clock: the clock
/// at the read where the credits both teams hold left zero, kept while any
/// are held, dropped at zero. Either team's: the game's top bar shows the
/// timer to everyone. A buff already on at the first read has no known start
/// and gets no timer.
fn rejuv_claim(before: Option<u32>, now: u32, at: Option<f32>, clock: f32) -> Option<f32> {
    match (before, now) {
        (_, 0) => None,
        (Some(0), _) => Some(clock),
        _ => at,
    }
}

/// The game's own end of a match: its state goes from 7 (being played) to 8
/// with a winning team set, and the match is known. Anything else, including
/// a first read that finds a match already over, is not an end seen.
fn game_end_of(before: Option<u32>, state: u32, winner: Option<u8>, match_id: Option<u64>) -> Option<GameEnd> {
    match (before, state, winner, match_id) {
        (Some(7), 8, Some(winner), Some(match_id)) => Some(GameEnd { match_id, winner }),
        _ => None,
    }
}

/// The rules object's own match id (`m_unMatchID`) at `at`, when it reads as
/// one.
fn read_match_id(game: &GameProcess, at: usize) -> Option<u64> {
    let mut b = [0_u8; super::rules::MATCH_ID_BYTES];
    (game.read(at + super::rules::MATCH_ID_AT, &mut b) == b.len())
        .then(|| super::rules::parse_match_id(&b))
        .flatten()
}

/// The match the rules object names, from its id as just `read`: only while
/// the rules say a match is being played (`state` 7), and never an id below
/// the newest the console named. Match ids only rise, so a lower one is an
/// old object's.
fn rules_match(state: u32, read: Option<u64>, console: Option<u64>) -> Option<u64> {
    read.filter(|id| state == STATE_IN_PROGRESS && console.is_none_or(|named| *id >= named))
}

/// The rules object's match once it is being played or over: its id as read
/// now (`fresh`), unless that is below the console's last name, else the id
/// it gave while in progress (`named`). The fresh read comes first because
/// the object in front of us can be another match's than the one last seen in
/// progress, when the rules were lost for a while in between.
fn rules_match_now(fresh: Option<u64>, named: Option<u64>, console: Option<u64>) -> Option<u64> {
    fresh.filter(|id| console.is_none_or(|c| *id >= c)).or(named)
}

/// The match a game end belongs to, and whether that is sure enough to list
/// it. The rules object's own id is the match (`rules`, read while it was
/// played). Without it the console's last name stands in, as before, but the
/// console names only some matches: its last name is this match only when it
/// is newer than every match already seen over (`over`). On 27 Nov 2026 a
/// player's log ended match 144601893, which the console never named, as
/// 144579658, the match before.
fn ending_by_rules(rules: Option<u64>, console: Option<u64>, over: Option<u64>) -> Option<(u64, bool)> {
    rules
        .map(|id| (id, true))
        .or(console.map(|id| (id, over < Some(id))))
}

/// The row for a match the game itself just ended (`end`), when our player
/// was playing it: on one of the two teams, in a seat. `us` is our player as
/// read at the end. The winner is the rules object's, so the row says whether
/// we won, which an end line's row cannot.
fn ended_by_game(
    end: GameEnd,
    us: Option<&MatchPlayer>,
    now: u64,
    account_id: Option<u32>,
    modes: Option<(u32, u32)>,
) -> Option<EndedMatch> {
    let us = us.filter(|p| p.slot > 0 && matches!(p.team, 2 | 3))?;
    Some(EndedMatch {
        won: Some(us.team == end.winner),
        ..ended_match(MatchEnd { lobby_id: 0, match_id: end.match_id }, Some(us), now, account_id, modes)
    })
}

/// The ban list at the rules object `at`, when it reads as one.
fn read_bans(game: &GameProcess, at: usize) -> Option<Vec<u32>> {
    let mut head = [0_u8; super::rules::BANS_BYTES];
    if game.read(at + super::rules::BANS_AT, &mut head) != head.len() {
        return None;
    }
    let (count, elements) = super::rules::parse_bans_header(&head)?;
    if count == 0 {
        return Some(Vec::new());
    }
    let mut ids = vec![0_u8; count * 4];
    (game.read(elements, &mut ids) == ids.len())
        .then(|| super::rules::parse_ban_ids(&ids, count))
        .flatten()
}

/// Whether a pass is wanted to catch Valve's reply for the match that just
/// ended: `waiting` holds that match's id and how long ago it ended, and no
/// reply for it has been read. The reply can arrive up to a minute or so
/// after the end (53 s in one measured match), so a single pass soon after
/// the end can miss it, and the game frees it again before the next
/// scheduled pass ten minutes on. Without its metadata salt, neither
/// DeadChaps nor deadlock-api can fetch the match's metadata from Valve
/// quickly. Never while the next match is on (`match_on`): a lobby that
/// empties and fills again within the window (a dodged or watched match)
/// would otherwise have the reader read the whole game every half minute
/// through the new match's lane phase. Nor while the match's reply is `held`
/// already and only Valve's file is waited on (`KeptReplies`), for the first
/// `KEPT_SPARES_PASSES_FOR`: the asking needs no pass, and each pass reads
/// the whole game for 6 to 9 s.
fn reply_pass_wanted(waiting: Option<(u64, Duration)>, replied: &[u64], match_on: bool, held: bool) -> bool {
    !match_on
        && waiting.is_some_and(|(match_id, gap)| {
            (REPLY_FIRST_LOOK..REPLY_FOR).contains(&gap)
                && !replied.contains(&match_id)
                && !(held && gap < KEPT_SPARES_PASSES_FOR)
        })
}

/// The least time between the passes that look for Valve's reply after a
/// match (`reply_pass_wanted`): `pass_rest`, but never longer than the last
/// pass took, or `MIN_PASS_GAP`. The longer rest keeps a slow PC's game
/// smooth while a match is played; these passes run only with no match on.
/// At 4 times a 67 s pass it put the next pass 264 s on, past `REPLY_FOR`
/// for a pass begun at the end, and the reply was never read (11 Dec 2026).
fn reply_pass_rest(took: Option<Duration>) -> Duration {
    reply_pass_rest_at(took, speed())
}

fn reply_pass_rest_at(took: Option<Duration>, speed: crate::protocol::Speed) -> Duration {
    pass_rest_at(took, speed).min(MIN_PASS_GAP.max(took.unwrap_or_default()))
}

/// Whether a full pass runs now: the first for a game, then one every
/// `idle` (`idle_every`), or `MATCH_PASS_EVERY` in a fully read match, or
/// sooner when asked, but never within `pass_rest` of the last, which took
/// `took`.
fn pass_due(
    since_last: Option<Duration>,
    asked: bool,
    in_match: bool,
    took: Option<Duration>,
    idle: Duration,
) -> bool {
    let every = if in_match { MATCH_PASS_EVERY } else { idle };
    since_last.is_none_or(|gap| gap >= every || (asked && gap >= pass_rest(took)))
}

/// The least time between a pass and the next one asked for, after a pass
/// that took `took` (see `SLOW_PASS`).
fn pass_rest(took: Option<Duration>) -> Duration {
    pass_rest_at(took, speed())
}

/// `pass_rest` at a reading speed: Fast never rests longer than
/// `MIN_PASS_GAP`, Balanced only after a pass over `SLOW_PASS_BALANCED`,
/// Slow after one over `SLOW_PASS`. A 23 s pass on a high-end PC counted as
/// slow under the one threshold every PC had, and the passes after a match
/// came 90 s apart instead of 30, so its salts went out later.
fn pass_rest_at(took: Option<Duration>, speed: crate::protocol::Speed) -> Duration {
    use crate::protocol::Speed;
    let slow = match speed {
        Speed::Fast => return MIN_PASS_GAP,
        Speed::Balanced => SLOW_PASS_BALANCED,
        Speed::Slow => SLOW_PASS,
    };
    match took {
        Some(took) if took > slow => MIN_PASS_GAP.max(took * PASS_REST_RATIO),
        _ => MIN_PASS_GAP,
    }
}

/// The local player from the last read, to keep the lobby up when our object
/// is gone but the others' are not. The hideout's `kingme` command (souls
/// and max level) leaves the game with no recognisable object for the local
/// player until the hero is swapped, while the party members' objects stay
/// exactly where they were. So while every object still read belongs to the
/// lobby as last shown, ours is kept as it was; a lobby of new faces, or
/// none, is not held.
fn hold_us(
    raw: &[MatchPlayer],
    last_us: Option<&MatchPlayer>,
    previous: &[u32],
) -> Option<MatchPlayer> {
    if raw.is_empty() || raw.iter().any(|p| p.is_us) {
        return None;
    }
    let us = last_us?;
    if !previous.contains(&us.account_id) {
        return None;
    }
    raw.iter()
        .all(|p| previous.contains(&p.account_id))
        .then(|| us.clone())
}

/// Whether the hideout the local player stood in is gone: our object no
/// longer reads, and every object that still does sits on the spectators'
/// team. Joining a friend's party moves the player to another hideout, with
/// new objects for both; alone before, nothing of the old one is left and
/// the lobby reads empty, which starts the sweeps that find the new one.
/// A watcher's object outlives the move. `hold_us` took it for the lobby
/// staying and kept our old read, so no sweep ran and the party was never
/// read: logged 23 Nov 2026, eight minutes in a party of two shown as a
/// player alone, until the match's own pass. A watcher is not the party
/// (`MemoryView::party` leaves the spectators' team out), so it cannot stand
/// for it here either.
///
/// Only in the hideout, and only for a party's worth of objects: a match
/// that is loading puts all twelve players on the spectators' team for a
/// few seconds, and that lobby is held as before.
fn hideout_left(
    raw: &[MatchPlayer],
    last_us: Option<&MatchPlayer>,
    previous: &[u32],
    in_hideout: bool,
) -> bool {
    in_hideout
        && !raw.is_empty()
        && raw.len() <= PARTY_MAX
        && last_us.is_some_and(|us| previous.contains(&us.account_id))
        && raw.iter().all(|p| !p.is_us && p.team == SPECTATORS)
}

/// How many of the players read are ones a sweep looks for: ours, and anyone
/// off the spectators' team. A sweep stops once players are read, and a
/// watcher's object alone must not stop it: the party's are still to come.
fn sought(players: &[MatchPlayer]) -> usize {
    players.iter().filter(|p| p.is_us || p.team != SPECTATORS).count()
}

/// Our player and the match they are playing, when this read is one: seated
/// in a match (`seated_in_match`), named by the console or by the rules
/// object, and not read past its end (a rules object past in progress). A
/// watched match never seats us, and the hideout is never seated, so neither
/// gives a read here. On 18 Dec 2026 a watched match was listed as played
/// with our hero from the hideout, read half an hour before.
fn playing_now(
    seated: bool,
    players: &[MatchPlayer],
    named: Option<u64>,
    rules_named: Option<u64>,
    rules_state: Option<u32>,
) -> Option<(u64, MatchPlayer)> {
    if !seated || rules_state.is_some_and(|s| s != STATE_IN_PROGRESS) {
        return None;
    }
    let id = named.or(rules_named.filter(|_| rules_state == Some(STATE_IN_PROGRESS)))?;
    let us = players.iter().find(|p| p.is_us && p.slot > 0 && matches!(p.team, 2 | 3))?;
    Some((id, us.clone()))
}

/// Our player as read playing `match_id`, when they were read playing it.
/// None for a match watched, or one ours was never read in: an end line's
/// match is then not listed, and the site lists it once Valve has it.
fn played_for(played: Option<&(u64, MatchPlayer)>, match_id: u64) -> Option<&MatchPlayer> {
    played.filter(|(id, _)| *id == match_id).map(|(_, us)| us)
}

/// The ended match as a row: the id from the end line, the numbers from our
/// player as last seen. Without a player (the reader attached after the
/// match) the row still carries the id, which is enough to look the match
/// up.
fn ended_match(
    end: MatchEnd,
    us: Option<&MatchPlayer>,
    now: u64,
    account_id: Option<u32>,
    modes: Option<(u32, u32)>,
) -> EndedMatch {
    EndedMatch {
        match_id: end.match_id,
        ended_unix: now,
        hero_id: us.map_or(0, |p| p.hero_id),
        kills: us.map_or(0, |p| p.kills),
        deaths: us.map_or(0, |p| p.deaths),
        assists: us.map_or(0, |p| p.assists),
        net_worth: us.map_or(0, |p| p.net_worth),
        level: us.map_or(0, |p| p.level),
        damage: us.and_then(|p| p.hero_damage),
        won: None,
        account_id,
        modes,
    }
}

/// The build last read for our player, when `us` is still the same seat with
/// the same hero: what a failed read of the build falls back on.
fn kept_build(us: &MatchPlayer, last: Option<&MatchPlayer>) -> Option<u32> {
    last.filter(|l| (l.team, l.slot, l.hero_id) == (us.team, us.slot, us.hero_id))
        .and_then(|l| l.hero_build)
}

fn newest_end(ends: &[MatchEnd]) -> Option<MatchEnd> {
    ends.iter().copied().max_by_key(|e| e.match_id)
}

/// Re-reads the match's players where a pass found them, so their souls and
/// K/D/A keep up between passes for a few kilobytes rather than another pass
/// over the whole game. A player no longer there is dropped, which is how the
/// end of a match empties the lobby. `read` takes an address and a buffer
/// and returns the bytes read; outside tests it reads the game.
fn reread_players(
    read: impl Fn(usize, &mut [u8]) -> usize,
    spots: &[usize],
    our_account: Option<u32>,
) -> Vec<(usize, MatchPlayer)> {
    let Some(account) = our_account else {
        return Vec::new();
    };
    let mut buf = vec![0_u8; players::OBJECT_BYTES];
    let mut out = Vec::new();
    for spot in spots {
        if read(*spot, &mut buf) < players::OBJECT_BYTES {
            continue;
        }
        if let Some(player) = players::player_at(&buf, 0, Offsets::CURRENT, account) {
            out.push((*spot, player));
        }
    }
    out
}

/// Reads each friend record at `spots` and the text it points at, and hands
/// what it found to the tracker: a record gone or no longer shaped like one is
/// handed as gone.
fn read_friend_records(
    read: impl Fn(usize, &mut [u8]) -> usize,
    spots: &[usize],
    tracker: &mut friends_presence::Tracker,
    now: Instant,
    now_unix: u64,
) {
    let mut record = [0_u8; friends_presence::RECORD_BYTES];
    let mut text = [0_u8; friends_presence::TEXT_BYTES];
    for &at in spots {
        let found = (read(at, &mut record) == record.len())
            .then(|| friends_presence::record_at(&record))
            .flatten()
            .and_then(|r| {
                if r.text_at == 0 {
                    return Some((r, String::new()));
                }
                let mut got = read(r.text_at, &mut text);
                if got < text.len() {
                    // A short text at the end of a page with nothing readable
                    // after it: read to the page's end.
                    let to_page = (0x1000 - r.text_at % 0x1000).min(text.len());
                    got = read(r.text_at, &mut text[..to_page]);
                }
                friends_presence::text_of(&text[..got]).map(|t| (r, t.to_owned()))
            });
        tracker.observe(at, found, now, now_unix);
    }
}

/// The match's players on a read that did not read the whole game: every
/// spot the last pass found, read again, plus any player the kept pieces
/// hold somewhere else. The kept pieces are the 4 MB around the history, the
/// console and the rich presence, re-read every `WATCH_EVERY`, and our own
/// object can sit in one of them. A player found there adds to the spots
/// rather than replacing them; otherwise, `WATCH_EVERY` after each pass, the
/// lobby would fall to our object alone until the next pass.
fn players_between_passes(
    read: impl Fn(usize, &mut [u8]) -> usize,
    spots: &[usize],
    in_pieces: Vec<(usize, MatchPlayer)>,
    our_account: Option<u32>,
) -> Vec<(usize, MatchPlayer)> {
    let mut out = reread_players(read, spots, our_account);
    for (at, player) in in_pieces {
        if !out.iter().any(|(spot, _)| *spot == at) {
            out.push((at, player));
        }
    }
    out
}

/// The worker thread's loop, one turn every `PLAYERS_EVERY` or sooner when a
/// setting changes. Each turn finds and opens the game, runs a full pass, a
/// re-read of the kept pieces or a sweep when one is due, re-reads the
/// players, the friend records and the rules object, and publishes what
/// changed.
fn run(
    shared: &Shared,
    exe: &str,
    hooks: &Hooks,
) {
    let Hooks { steam_account, on_change, on_salts, valve_has, .. } = hooks;
    // Below the game: the reader's whole-game reads take seconds of CPU, and
    // on a PC with few cores they must wait for the game, not the game for
    // them, or the game stutters.
    below_normal_priority();
    // Replay addresses handed on this run, so each goes once.
    let mut salts_sent: Vec<String> = Vec::new();
    // Matches whose reply object was found, and the salt hits already logged.
    let mut replied: Vec<u64> = Vec::new();
    let mut hits_logged: Vec<usize> = Vec::new();
    let ended_path: &Path = &shared.ended_path;
    let mut game: Option<(u32, GameProcess)> = None;
    let mut hot: Vec<Region> = Vec::new();
    let mut want_pass = true;
    // A pass asked for only to find players (the game still starting, the
    // queue stopping, our player not read yet): it waits while the sweeps
    // look, which do that for a quarter of the cost, and runs once they stop.
    let mut want_for_players = false;
    // The last pass read a game still starting, so a pass is owed for its
    // history and friends, which a sweep finding the players does not read.
    let mut loading_owed = false;
    // Why the next pass runs, for its log line.
    let mut pass_reason = "the game attached";
    // Whether the last pass kept pieces holding history or an end line.
    let mut hot_held_history = false;
    let mut last_pass: Option<Instant> = None;
    // Scheduled passes in a row that found nothing new (`idle_every`).
    let mut quiet_passes = 0_u32;
    // Since when the lobby is seated in a match (`RULES_FIRST_AFTER`).
    let mut seated_since: Option<Instant> = None;
    // The in-RAM share last logged (`regions_to_read`), and whether a pass
    // that read only RAM this match missed the rules object, so the next
    // reads everything.
    let mut ram_logged: Option<usize> = None;
    let mut ram_missed = false;
    // How long the last full pass took, which spaces the next (`pass_rest`).
    let mut last_pass_took: Option<Duration> = None;
    let mut last_watch: Option<Instant> = None;
    // Where the last pass found the match's players.
    let mut player_spots: Vec<usize> = Vec::new();
    // The local player as last read, kept after the lobby goes, so the match
    // that just ended can carry their numbers.
    let mut last_us: Option<MatchPlayer> = None;
    // Our lowest health lately, for the auto clips' score.
    let mut low_health = super::vitals::LowHealth::default();
    // Our player as last read seated in a match being played, with that
    // match's id: the only read that may stand in for us when a match ends
    // (`played_for`). `last_us` can be the hideout, which since game build
    // 25611908 seats us at team 2 slot 1 too.
    let mut played_us: Option<(u64, MatchPlayer)> = None;
    // Where our hero pawn was found, for reading the build we play
    // (`players::hero_build`) without walking the game's entity list each time.
    let mut our_pawn: Option<players::PawnSeen> = None;
    let mut build_logged: Option<u32> = None;
    // Our player seen playing a match the console has not named
    // (`playing_unnamed`), until the lobby empties or the game ends it.
    let mut playing_seen = false;
    // The other accounts seen in the lobby lately, and when.
    let mut watched: HashMap<u32, Instant> = HashMap::new();
    // Whether our player is being held from the last read (see `hold_us`).
    let mut holding = false;
    // The last sign that a lobby is about to be seated, when the last sweep
    // ended, and whether the last read was a match with seats unread (see
    // `seating_sweeps`).
    let mut seating_from: Option<Instant> = None;
    let mut last_sweep: Option<Instant> = None;
    // How long the last sweep took, which spaces the next on a slow PC
    // (`sweep_due`).
    let mut last_whole_took: Option<Duration> = None;
    // Whether this turn sweeps at the sign (`sweep_at_once`), and when the
    // sweep a loop after the last sign falls due (`follow_up_due`).
    let mut at_once = false;
    let mut follow_up_at: Option<Instant> = None;
    let mut seated_short = false;
    // The regions the players last found sat in, so the log can say whether
    // the next lobby's objects land in the same ones.
    let mut player_regions: Vec<Region> = Vec::new();
    // When a match's players stopped reading while nothing said it ended
    // (see `hold_lobby`).
    let mut players_gone_at: Option<Instant> = None;
    // The rejuvenator credits as last read (team 2's, team 3's), and the
    // match clock the first of them was banked at.
    let mut rejuv_seen: Option<[u32; 2]> = None;
    // The game state and winner as last logged.
    let mut game_state_seen: Option<(u32, Option<u8>)> = None;
    let mut rejuv_at: Option<f32> = None;
    // Whether the lobby last read full was a match (more than a party), for
    // `stale_lone_us`.
    let mut had_match = false;
    // Objects a match left behind, by address and the game time frozen on
    // them: skipped while they still read that way, so a new object at the
    // same address is read as usual.
    let mut leftovers: Vec<(usize, f32)> = Vec::new();
    // The players of the match the console last named, as last read while
    // seated in it, with its id (see `match_leftover`), and how many of
    // them the last read left out, for the log.
    let mut match_roster: Option<(u64, Vec<MatchPlayer>)> = None;
    let mut left_out = 0_usize;
    // Each object's reading and when it changed (see `drop_seat_doubles`),
    // and how many the last read dropped, for the log.
    let mut seen: Seen = HashMap::new();
    let mut seat_doubles = 0_usize;
    // When this game was attached, and whether our player has been read in
    // it since (see `settling_pass_wanted`).
    let mut attached_at = Instant::now();
    let mut seen_us = false;
    // The game's entity list, and whether it has read our player in this
    // game (`list_answers`).
    let mut world = world::World::new("Game memory");
    let mut list_read_us = false;
    // Whether it has ever given the rules object, in this game or one before.
    let mut list_read_rules = false;
    // The game's rules object, from the last pass that found one.
    let mut rules_at: Option<usize> = None;
    // Passes this match that looked for the rules object and missed it.
    let mut rules_tries = 0_u32;
    // What this match has spent looking for missing players, in sweeps
    // (see `SWEEPS_PER_PASS`).
    let mut short_spent = 0_u32;
    let mut last_players_line = String::new();
    // The top bar fields (`top_bar_line`) as last logged.
    let mut last_bar_line = String::new();
    // How many players the kept pieces held between passes, and whether ours
    // was one, as last logged since the last pass.
    let mut last_in_pieces = (0_usize, false);
    // The match that just ended and when, until its reply is read (see
    // `reply_pass_wanted`).
    let mut awaiting_reply: Option<(u64, Instant)> = None;
    // Whether the pass wanted is one for that reply (`reply_pass_rest`).
    let mut reply_hunt = false;
    // The (match, metadata salt) pairs put to Valve when keying a reply the
    // game's history could not key, once per asking (see `key_by_endings`).
    let mut valve_asked: Vec<(u64, u32)> = Vec::new();
    // Valve's replies the last pass could not key, asked about again after
    // the pass, the game running or not (`KeptReplies`).
    let mut kept_replies: Option<KeptReplies> = None;
    // The start times of the replies the game's history did not key on the
    // last full pass; the next one looks for those matches' summaries.
    let mut reply_starts: Vec<u32> = Vec::new();
    // The last match the console named as begun. `match_started` is read
    // afresh every cycle and goes when the console line leaves memory, often
    // mid match; the match that then ends is still this one.
    let mut last_started: Option<u64> = None;
    // The same, with its lobby id: the full pass looks for that lobby's
    // object (`watch_lobby`) whether or not the view still names the match.
    let mut last_start: Option<MatchEnd> = None;
    // The match the rules object itself named when last read in progress
    // (`rules_match`). The console names only some matches, and a match it
    // never names used to end with no id: not listed, not told to the site,
    // its reply from Valve not looked for (a player's log, 28 Nov 2026: two
    // matches played, neither in the app).
    let mut rules_named: Option<u64> = None;
    // The match the published modes were read for. A quick read drops the
    // console's name from the view (the console piece is not kept), and that
    // used to wipe the modes with it, so the Companion never had the match's
    // id and its private-lobby mode at once and never reported a lobby to the
    // site for pairing (28 Oct 2026: not one pairing since it shipped).
    let mut modes_match: Option<u64> = None;
    // The game's friend records, what each read said, and when they were
    // last read; the counts as last logged.
    let mut friends = friends_presence::Tracker::default();
    let mut friends_read: Option<Instant> = None;
    let mut friends_logged = (0_usize, 0_usize);
    // Whether the wait for the game was logged, and whether it needed the
    // player's permission.
    let mut waiting_logged: Option<bool> = None;
    // The game process that last would not open, logged once.
    let mut open_failed_for: Option<u32> = None;

    let publish = |update: &dyn Fn(&mut MemoryView)| {
        let mut view = lock(&shared.view);
        let before = view.clone();
        update(&mut view);
        let changed = *view != before;
        drop(view);
        if changed {
            on_change();
        }
    };

    loop {
        let control = *lock(&shared.control);
        if control.stop {
            return;
        }
        publish(&|v| {
            v.enabled = control.enabled;
            v.allowed = control.allowed;
        });
        if !(control.enabled && control.allowed) {
            if game.take().is_some() {
                info!("Game memory: off, handle closed");
            }
            hot.clear();
            friends.clear();
            want_pass = true;
            pass_reason = "reader switched off";
            publish(&|v| {
                v.attached = false;
                v.entries.clear();
                v.last_match_end = None;
                v.friends_presence.clear();
            });
            shared.wait(Duration::from_secs(3600));
            continue;
        }

        // The replies kept from the last pass, put to Valve again: with the
        // game closed there is no pass left to ask, and the reply needs none,
        // it is already read.
        ask_about_kept(
            &mut kept_replies,
            &mut replied,
            &mut valve_asked,
            &mut salts_sent,
            &**valve_has,
            &**on_salts,
        );

        let Some(pid) = game_pid(exe) else {
            if game.take().is_some() {
                info!("Game memory: {exe} exited");
            }
            hot.clear();
            friends.clear();
            want_pass = true;
            // Linux: whether the game's memory will open once it runs, so
            // the player can be asked for access before the game starts
            // (`process::granted`).
            let needed = !super::process::granted();
            if waiting_logged != Some(needed) {
                waiting_logged = Some(needed);
                if needed {
                    info!("Game memory: waiting for {exe}; reading it will need the player's OK (Allow)");
                } else {
                    info!("Game memory: waiting for {exe}");
                }
            }
            // Without the game nothing read from it is current; the
            // Companion falls back to deadlock-api.
            publish(&|v| {
                v.attached = false;
                v.access_needed = needed;
                v.friends_presence.clear();
            });
            pass_reason = "the game exited";
            shared.wait(game_check_in(kept_replies.is_some()));
            continue;
        };
        if game.as_ref().is_none_or(|(open, _)| *open != pid) {
            match GameProcess::open(pid) {
                Some(process) => {
                    info!("Game memory: attached to {exe} (read-only)");
                    #[cfg(target_os = "linux")]
                    info!("Game memory: the game's memory: {}", process.layout());
                    waiting_logged = None;
                    open_failed_for = None;
                    publish(&|v| v.access_needed = false);
                    game = Some((pid, process));
                    hot.clear();
                    friends.clear();
                    // A new game: its first pass runs now, and the passes
                    // after it come quickly until our player is read.
                    last_pass = None;
                    attached_at = Instant::now();
                    seen_us = false;
                    world = world::World::new("Game memory");
                    list_read_us = false;
                    rules_at = None;
                    // A game opened mid match, or still starting: its
                    // players are swept for until they turn up.
                    seating_from = Some(Instant::now());
                    last_sweep = None;
                }
                None => {
                    // Linux: the game runs but its memory would not open;
                    // the view says so, so the player can be asked to grant
                    // access.
                    let needed = super::process::access_needed();
                    if open_failed_for != Some(pid) {
                        open_failed_for = Some(pid);
                        info!("Game memory: {exe} is running but would not open (the player's OK needed: {needed})");
                    }
                    publish(&|v| {
                        v.attached = false;
                        v.access_needed = needed;
                    });
                    shared.wait(GAME_CHECK_EVERY);
                    continue;
                }
            }
        }
        let Some((_, process)) = game.as_ref() else {
            continue;
        };
        publish(&|v| v.attached = true);

        // Which account is ours, so the match's players can be told apart.
        let our_account = steam_account().and_then(|id| id.parse::<u32>().ok());
        shared.our_account.store(our_account.unwrap_or(0), AtomicOrdering::Relaxed);
        // A sign given during this turn sets `seating_from` anew.
        let sign_before = seating_from;
        let mut found = Found::default();
        let mut pass_ran = false;
        // A match read short (players gone from memory) keeps the shorter
        // idle cadence: the long one is only for a lobby that is fully read.
        let (in_match, full_match) = {
            let v = lock(&shared.view);
            let in_match = !v.match_players.is_empty() && !v.in_hideout();
            (in_match, in_match && missing_seats(&v.match_players) == 0)
        };
        let players_before = sought(&lock(&shared.view).match_players);
        // The game's own list first: what it answers needs no search.
        let listed = our_account
            .filter(|_| list_wanted(full_match, want_for_players, rules_at.is_some()))
            .and_then(|account| world.look(process, account));
        let watching_now = lock(&shared.watched).is_some();
        let us_listed = listed.as_ref().is_some_and(|l| l.players.iter().any(|(_, p)| p.is_us));
        if us_listed && !list_read_us {
            list_read_us = true;
            info!("Game memory: our player read through the game's entity list: no more sweeps for players in this game");
        }
        let by_list = list_answers(list_read_us, watching_now);
        // The world's own rules object, over one held from an earlier world
        // that still reads.
        if let Some(at) = listed.as_ref().and_then(|l| l.rules)
            && rules_at != Some(at)
        {
            info!("Game memory: rules object found through the entity list (the timers' source)");
            rules_at = Some(at);
            list_read_rules = true;
        }
        if by_list && !loading_owed {
            want_for_players = false;
        }
        let sweeping = our_account.is_some()
            && !by_list
            && seating_sweeps(seating_from.map(|at| at.elapsed()), players_before, seated_short);
        // A pass for players that no longer waits does the looking itself:
        // no sweep runs beside it.
        let players_pass_asked =
            want_for_players && !player_pass_waits(seating_from.map(|at| at.elapsed()), sweeping);
        let asked = want_pass || players_pass_asked;
        let due = if reply_hunt {
            last_pass.is_none_or(|at| at.elapsed() >= reply_pass_rest(last_pass_took))
        } else {
            pass_due(
                last_pass.map(|at| at.elapsed()),
                asked,
                full_match,
                last_pass_took,
                idle_every(quiet_passes),
            )
        };
        if due {
            let reason_now = if asked { pass_reason } else { "the schedule" };
            let quiet = Background::begin();
            let started = Instant::now();
            let cpu_before = thread_cpu();
            let in_match_now = !lock(&shared.view).match_players.is_empty() && !lock(&shared.view).in_hideout();
            let (regions, ram_only) = regions_to_read(process, in_match_now && !ram_missed, &mut ram_logged);
            // Accounts seen in the lobby lately, ours among them: an object
            // of theirs turned away by the limits is logged with why.
            let mut watch: Vec<u32> = watched.keys().copied().collect();
            if let Some(account) = our_account
                && !watch.contains(&account)
            {
                watch.push(account);
            }
            // The lobby object for the match the console named, for its
            // modes, until they are known.
            let watch_lobby = {
                let view = lock(&shared.view);
                lobby_to_watch(view.match_started, last_start, view.match_modes.is_some(), match_over_id(&view))
            };
            read_pieces(
                process,
                &regions,
                true,
                our_account,
                &Watching {
                    accounts: &watch,
                    lobby: watch_lobby,
                    reply_starts: &reply_starts,
                },
                &mut found,
            );
            let spots: Vec<usize> = found.players.iter().map(|(at, _)| *at).collect();
            note_player_regions("the full pass", &regions, &spots, &mut player_regions);
            for hit in found.lobby_hits.drain(..) {
                if !hits_logged.contains(&hit.at) {
                    hits_logged.push(hit.at);
                    info!(
                        "Game memory: lobby object at {:#x}: match mode {:?}, game mode {:?}, words {:?}",
                        hit.at, hit.match_mode, hit.game_mode, hit.words
                    );
                }
                if let (Some(mm), Some(gm)) = (hit.match_mode, hit.game_mode) {
                    publish(&|v| v.match_modes = Some((mm, gm)));
                    modes_match = watch_lobby.map(|(_, match_id)| match_id);
                }
            }
            // Valve's replies, tied to their matches through the game's
            // history by start time. The salts are handed on as replay
            // addresses (`on_salts`), the same form a Steam cache file gives.
            // A reply the history does not key may still be keyed by the
            // summary the game keeps of its match, looked for by the reply's
            // start time on the next full pass.
            reply_starts.clear();
            if !found.replies.is_empty() {
                let known: Vec<HistoryEntry> = {
                    let view = lock(&shared.view);
                    found
                        .entries
                        .iter()
                        .chain(view.entries.iter())
                        .copied()
                        .collect()
                };
                let summarised: Vec<HistoryEntry> = known
                    .iter()
                    .copied()
                    .chain(found.summaries.iter().map(super::salts_probe::Summary::as_entry))
                    .collect();
                let mut keyed: Vec<(u64, super::salts_probe::Reply, &str)> = Vec::new();
                let mut unkeyed: Vec<super::salts_probe::Reply> = Vec::new();
                for reply in found.replies.drain(..) {
                    if let Some(match_id) = super::salts_probe::match_of(&reply, &known) {
                        keyed.push((match_id, reply, "the game's history"));
                        continue;
                    }
                    if !reply_starts.contains(&reply.start_time) {
                        reply_starts.push(reply.start_time);
                    }
                    match super::salts_probe::match_of(&reply, &summarised) {
                        Some(match_id) => keyed.push((match_id, reply, "the match's summary")),
                        None => unkeyed.push(reply),
                    }
                }
                // A reply no history record ties to a match is logged, and
                // the matches that ended lately are offered as its key, each
                // checked against Valve's CDN (`valve_has`). Dropped, it would
                // leave the match with its replay salt alone.
                if !unkeyed.is_empty() {
                    info!(
                        "Game memory: {} of Valve's replies match no history record ({})",
                        unkeyed.len(),
                        unkeyed
                            .iter()
                            .map(|r| format!(
                                "{:#x} started {}, metadata salt {}",
                                r.at, r.start_time, r.metadata_salt
                            ))
                            .collect::<Vec<_>>()
                            .join("; ")
                    );
                    // Every match that ended lately, not only the one being
                    // waited on, which can turn out to be the match before.
                    let now = unix_now();
                    let rest: Vec<super::salts_probe::Ending> = {
                        let view = lock(&shared.view);
                        view.ended
                            .iter()
                            .map(|m| (m.match_id, m.ended_unix))
                            .chain(newest_end(&found.ends).map(|e| (e.match_id, now)))
                            .chain(last_started.map(|id| (id, now)))
                            .chain(rules_named.map(|id| (id, now)))
                            .map(|(match_id, ended_unix)| super::salts_probe::Ending { match_id, ended_unix })
                            .collect()
                    };
                    let first = awaiting_reply.map(|(match_id, at)| super::salts_probe::Ending {
                        match_id,
                        ended_unix: now.saturating_sub(at.elapsed().as_secs()),
                    });
                    let done: Vec<u64> = replied
                        .iter()
                        .copied()
                        .chain(keyed.iter().map(|(id, _, _)| *id))
                        .collect();
                    let endings = super::salts_probe::endings_to_offer(first, &rest, &done);
                    for (match_id, reply) in
                        super::salts_probe::key_by_endings(&unkeyed, &endings, &mut valve_asked, &**valve_has)
                    {
                        keyed.push((match_id, reply, "a match that just ended, Valve agreeing"));
                    }
                    // What Valve did not agree to yet is kept, with the
                    // matches offered: its file takes over a minute to
                    // appear, and the game may be closed before then
                    // (`KeptReplies`).
                    let done: Vec<(u64, u32)> = keyed.iter().map(|(id, r, _)| (*id, r.metadata_salt)).collect();
                    kept_replies = KeptReplies::after_a_pass(&unkeyed, &endings, &done)
                        .map(|kept| kept.carried_from(kept_replies.as_ref()));
                }
                // The newest first: the match that just ended started last.
                reply_starts.sort_unstable_by(|a, b| b.cmp(a));
                reply_starts.truncate(super::salts_probe::SUMMARY_STARTS_AT_MOST);
                for (match_id, reply, how) in keyed {
                    if !replied.contains(&match_id) {
                        replied.push(match_id);
                    }
                    let url = super::salts_probe::url(match_id, reply.cluster, reply.metadata_salt);
                    if !salts_sent.contains(&url) && !found.salts_urls.contains(&url) {
                        info!(
                            "Game memory: Valve's reply for match {match_id} at {:#x}, keyed by {how}: cluster {}, metadata salt {}, replay salt {}",
                            reply.at, reply.cluster, reply.metadata_salt, reply.replay_salt
                        );
                        found.salts_urls.push(url);
                        // The replay salt is handed on too: replay salts are
                        // rarely available from any other source.
                        if reply.replay_salt != 0 {
                            let dem = super::salts_probe::dem_url(
                                match_id,
                                reply.cluster,
                                reply.replay_salt,
                            );
                            if !salts_sent.contains(&dem) && !found.salts_urls.contains(&dem) {
                                found.salts_urls.push(dem);
                            }
                        }
                    }
                }
            }
            drop(quiet);
            last_pass = Some(Instant::now());
            last_pass_took = Some(started.elapsed());
            pass_ran = true;
            hot_held_history = !found.entries.is_empty() || !found.ends.is_empty();
            let found_new = {
                let view = lock(&shared.view);
                found.entries.iter().any(|e| !view.entries.iter().any(|k| k.match_id == e.match_id))
            } || found.salts_urls.iter().any(|url| !salts_sent.contains(url));
            let quiet_before = quiet_passes;
            quiet_passes = next_quiet(quiet_passes, asked, found_new);
            if quiet_passes > quiet_before && idle_every(quiet_passes) > idle_every(quiet_before) {
                info!(
                    "Game memory: {quiet_passes} scheduled passes in a row found nothing new; the next out of a match in {} min unless something happens",
                    idle_every(quiet_passes).as_secs() / 60
                );
            }
            if let Some(at) = found.rules.first() {
                if rules_at.is_none() {
                    info!("Game memory: rules object found (the timers' source)");
                }
                // A search can come first on a finished match's.
                rules_at = rules_at.filter(|_| by_list).or(Some(*at));
            } else if in_match && !(by_list && rules_at.is_some()) {
                if ram_only && !ram_missed {
                    ram_missed = true;
                    info!("Game memory: a pass of only what is in RAM missed the rules object; this match's next passes read everything");
                }
                rules_tries += 1;
                let big: Vec<_> = process.too_big().into_iter().map(|r| r.size >> 20).collect();
                info!(
                    "Game memory: no rules object in this pass ({}); the bounds sat in {} place(s){}; regions too big to read: {}",
                    if rules_tries <= RULES_TRIES {
                        format!("{rules_tries} of {RULES_TRIES}")
                    } else {
                        format!("a retry, every {} s after {RULES_TRIES} tries", RULES_RETRY_EVERY.as_secs())
                    },
                    found.rules_misses.len(),
                    if found.rules_misses.is_empty() {
                        String::new()
                    } else {
                        format!(", turned away for: {}", found.rules_misses.join(" | "))
                    },
                    if big.is_empty() {
                        "none".to_owned()
                    } else {
                        big.iter().map(|mb| format!("{mb} MB")).collect::<Vec<_>>().join(", ")
                    }
                );
            }
            // A process still starting has nothing in it yet: look again
            // soon, not in ten minutes.
            want_pass = false;
            want_for_players = found.bytes < STILL_LOADING_BYTES;
            loading_owed = want_for_players;
            pass_reason = if want_for_players { "the game still loading" } else { "the schedule" };
            // What became of the accounts seen lately that this pass did not
            // list: an object turned away says why, or there was none.
            for account in &watch {
                if found.players.iter().any(|(_, p)| p.account_id == *account) {
                    continue;
                }
                // An id also sits in strings and the friends list; only an
                // object with a name in it is worth a line.
                if let Some(r) = found
                    .rejected
                    .iter()
                    .find(|r| r.account_id == *account && !r.why.contains("name "))
                {
                    tracing::debug!(
                        "Game memory: player object for {account} turned away: {}",
                        r.why
                    );
                }
            }
            // Linux only: when the local player is not read, log how many
            // places held our Steam id and why each was turned away, names
            // included, so a reader that finds the rules and the match end
            // but no players says why.
            if cfg!(target_os = "linux")
                && let Some(ours) = our_account
                && !found.players.iter().any(|(_, p)| p.account_id == ours)
            {
                let mine: Vec<&str> = found
                    .rejected
                    .iter()
                    .filter(|r| r.account_id == ours)
                    .map(|r| r.why.as_str())
                    .collect();
                info!(
                    "Game memory: our player not read: our Steam id in {} place(s) turned away{}",
                    mine.len(),
                    if mine.is_empty() { String::new() } else { format!(", first: {}", mine.iter().take(3).copied().collect::<Vec<_>>().join(" | ")) }
                );
            }
            found.rejected.clear();
            // The rich presence, when it reads differently from last time.
            found.presence.truncate(super::presence_probe::AT_MOST);
            let queueing = super::presence_probe::queueing(&found.presence);
            let now_unix = unix_now();
            let was_queueing = lock(&shared.view).queueing;
            publish(&|v| {
                v.queueing = queueing;
                if queueing {
                    v.queue_seen_unix = Some(now_unix);
                }
            });
            if was_queueing != queueing {
                // A queue popping means players and a lobby object to find
                // (the sweeps look first); one starting, a hideout to read
                // again. The entity list answers for both where it reads.
                want_for_players = true;
                pass_reason = "the queue changed";
                info!("Game memory: queueing {queueing} (Steam rich presence)");
            }
            if queue_stopped(was_queueing, queueing) {
                seating_from = Some(Instant::now());
            }
            found.presence.clear();
            // Replay addresses found: handed on (`on_salts`), once each.
            for url in std::mem::take(&mut found.salts_urls) {
                if !salts_sent.contains(&url) {
                    info!("Game memory: replay address in memory: {url}");
                    on_salts(&url);
                    salts_sent.push(url);
                }
            }
            let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let mb = (found.bytes >> 20) as u64;
            info!(
                "Game memory: full pass read {mb} MB in {} regions in {ms} ms, {} ms CPU ({} ms reading, {} ms searching), {} history records, {} match ends, {} pieces kept; asked by: {}",
                regions.len(),
                thread_cpu().saturating_sub(cpu_before).as_millis(),
                found.read_time.as_millis(),
                found.search_time.as_millis(),
                found.entries.len(),
                found.ends.len(),
                found.hot.len(),
                reason_now
            );
            if !found.hit_regions.is_empty() {
                let sizes: Vec<String> = found
                    .hit_regions
                    .iter()
                    .map(|r| format!("{} KB", r.size >> 10))
                    .collect();
                let mut all: Vec<usize> = regions.iter().map(|r| r.size).collect();
                all.sort_unstable();
                let median = all.get(all.len() / 2).copied().unwrap_or(0);
                info!(
                    "Game memory: finds sat in regions of {}; the pass read {} regions, median {} KB, largest {} MB",
                    sizes.join(", "),
                    regions.len(),
                    median >> 10,
                    all.last().copied().unwrap_or(0) >> 20
                );
            }
            publish(&|v| {
                v.last_pass_unix = Some(unix_now());
                v.last_pass_ms = Some(ms);
                v.last_pass_mb = Some(mb);
            });
            hot = std::mem::take(&mut found.hot);
            last_watch = Some(Instant::now());
        } else if !hot.is_empty() && last_watch.is_none_or(|at| at.elapsed() >= WATCH_EVERY) {
            read_pieces(
                process,
                &hot,
                false,
                our_account,
                &Watching::default(),
                &mut found,
            );
            last_watch = Some(Instant::now());
            if watch_wants_pass(hot_held_history, found.entries.len(), found.ends.len(), in_match) {
                // The game freed or moved what was read before.
                want_pass = true;
                pass_reason = "the kept history went";
                hot_held_history = false;
            }
            // The queue flag, at most `WATCH_EVERY` behind rather than
            // waiting for a pass: the presence pieces are re-read with the
            // rest.
            if !found.presence.is_empty() {
                found.presence.truncate(super::presence_probe::AT_MOST);
                let queueing = super::presence_probe::queueing(&found.presence);
                let now_unix = unix_now();
                let was_queueing = lock(&shared.view).queueing;
                publish(&|v| {
                    v.queueing = queueing;
                    if queueing {
                        v.queue_seen_unix = Some(now_unix);
                    }
                });
                if was_queueing != queueing {
                    want_for_players = true;
                    pass_reason = "the queue changed";
                    // Logged here too: the kept pieces usually see the queue
                    // pop before a pass does.
                    info!("Game memory: queueing {queueing} (Steam rich presence, kept pieces)");
                }
                if queue_stopped(was_queueing, queueing) {
                    seating_from = Some(Instant::now());
                }
            }
            found.presence.clear();
        }

        // While a lobby is about to be seated, the players alone are looked
        // for over the whole game. A sweep costs a quarter of a full pass's
        // CPU at the same share of a core while it runs (see `SWEEP_PAUSE`),
        // so it can run far more often (`sweep_due`).
        let mut sweep_ran = false;
        let turn_at = Instant::now();
        let follow_up = follow_up_due(follow_up_at, turn_at, sweeping);
        if !pass_ran
            && !players_pass_asked
            && !by_list
            && let Some(account) = our_account
            && (follow_up
                || sweep_due(
                    seating_from.map(|at| at.elapsed()),
                    players_before,
                    seated_short,
                    last_pass.max(last_sweep).map(|at| at.elapsed()),
                    last_whole_took,
                ))
        {
            let _quiet = Background::begin();
            let started = Instant::now();
            let cpu_before = thread_cpu();
            let (regions, _) = regions_to_read(process, true, &mut ram_logged);
            let mut swept = Vec::new();
            let deadline = if at_once { seating_from.map(|at| at + AT_ONCE_BY) } else { None };
            let cut = std::cell::Cell::new(false);
            let bytes = sweep_players(
                |a, b| process.read(a, b),
                &regions,
                account,
                |work| {
                    thread::sleep(rest_after(SWEEP_PAUSE, work, speed()));
                    cut.set(deadline.is_some_and(|by| Instant::now() >= by));
                    !cut.get()
                },
                &mut swept,
            );
            let how = match (at_once, cut.get()) {
                (true, true) => ", swept at the sign, stopped at its deadline",
                (true, false) => ", swept at the sign",
                _ => "",
            };
            info!(
                "Game memory: seating sweep read {} MB in {} regions in {} ms, {} ms CPU, {} player objects, {} s after the sign{how}",
                bytes >> 20,
                regions.len(),
                started.elapsed().as_millis(),
                thread_cpu().saturating_sub(cpu_before).as_millis(),
                swept.len(),
                seating_from.map_or(0, |at| at.elapsed().as_secs())
            );
            // A sweep stopped at its deadline read only part of the game, so
            // what it found is not every object there is.
            if !cut.get() {
                let spots: Vec<usize> = swept.iter().map(|(at, _)| *at).collect();
                note_player_regions("the sweep", &regions, &spots, &mut player_regions);
                // The sweep read every object there is, those in the kept
                // pieces among them.
                found.players = swept;
            }
            last_whole_took = Some(started.elapsed());
            last_sweep = Some(Instant::now());
            sweep_ran = true;
            if players_before > 0 {
                short_spent += 1;
            }
        }
        if follow_up_at.is_some_and(|at| turn_at >= at) {
            follow_up_at = None;
        }
        // The list read every player object of the world the game has loaded,
        // and nothing else, so its players stand over a pass's finds as well:
        // memory also holds records shaped like players that are in no world.
        // On 1 Jan 2027, nine of them, ours among them at team 1 with no
        // hero, were read as the hideout for as long as the game ran, and the
        // match that followed was never looked for. While no world is loaded
        // only the spots the list gave are read, as between passes. A match
        // watched is the spectating thread's: ours is no seat in it.
        let mut from_list = false;
        if by_list {
            let now = if pass_ran { our_account.and_then(|a| world.look(process, a)) } else { listed };
            from_list = watching_now || now.is_some();
            found.players = now.filter(|_| !watching_now).map(|l| l.players).unwrap_or_default();
        }

        // Friends' rich presence: the records a pass found, read again every
        // `PRESENCE_EVERY`. Only a record seen changing is believed.
        if pass_ran {
            let mut spots = std::mem::take(&mut found.friend_records);
            spots.sort_unstable();
            spots.dedup();
            spots.truncate(MAX_FRIEND_RECORDS);
            friends.keep_only(&spots);
            read_friend_records(|a, b| process.read(a, b), &spots, &mut friends, Instant::now(), unix_now());
            friends_read = Some(Instant::now());
        } else if friends_read.is_none_or(|at| at.elapsed() >= PRESENCE_EVERY) {
            let spots = friends.spots();
            read_friend_records(|a, b| process.read(a, b), &spots, &mut friends, Instant::now(), unix_now());
            friends_read = Some(Instant::now());
        }
        let friends_now = friends.live(Instant::now());
        // Counts only: logs can be shared for support, and what friends are
        // playing is their own business.
        let counts = (friends.counts(Instant::now()).0, friends_now.len());
        if counts != friends_logged && (pass_ran || counts.1 != friends_logged.1) {
            info!(
                "Game memory: {} friend records followed, {} friends' presence live",
                counts.0, counts.1
            );
            friends_logged = counts;
        }
        publish(&|v| v.friends_presence.clone_from(&friends_now));

        let entries = merge_entries(std::mem::take(&mut found.entries));
        // A full pass or a sweep read every object there is, so its finds
        // stand alone unless it found none. Any other read starts from the
        // pass's spots.
        if pass_ran {
            last_in_pieces = (0, false);
        }
        if !from_list && (!(pass_ran || sweep_ran) || found.players.is_empty()) {
            let in_pieces = std::mem::take(&mut found.players);
            // Logged when it changes, at most once between passes.
            let held = (in_pieces.len(), in_pieces.iter().any(|(_, p)| p.is_us));
            if held.0 > 0 && held != last_in_pieces {
                info!(
                    "Game memory: the kept pieces hold {} player objects (ours among them: {}), the {} spots from the pass read as well",
                    held.0,
                    held.1,
                    player_spots.len()
                );
                last_in_pieces = held;
            }
            found.players =
                players_between_passes(|a, b| process.read(a, b), &player_spots, in_pieces, our_account);
        }
        // Which of a lane's two players the game's top bar shows first.
        for (at, player) in &mut found.players {
            player.entity_index = players::entity_index(|a, b| process.read(a, b), *at);
            // our own statue buffs, behind a pointer like the index; never
            // another player's
            if player.is_us {
                player.statue_buffs = players::statue_buffs(
                    |a, b| process.read(a, b),
                    *at + Offsets::CURRENT.player_data,
                );
            }
        }
        found.players.retain(|(at, p)| {
            !leftovers.iter().any(|(gone, time)| gone == at && p.game_time == Some(*time))
        });
        // A finished match's objects, still in memory at their final numbers,
        // once the console's end line says it is over: dropped here, before
        // the merge, so a friend's live hideout object is not swapped for
        // their match self. Not on the game's own end (rules state 7 to 8):
        // the end screen still reads the lobby, frozen, and
        // `MemoryView::party` covers the hideout read before the end line.
        let ended_now = newest_end(&found.ends)
            .map(|e| e.match_id)
            .max(lock(&shared.view).last_match_end.map(|e| e.match_id));
        let read_before = found.players.len();
        found
            .players
            .retain(|(_, p)| !match_leftover(p, match_roster.as_ref(), ended_now));
        let left_now = read_before - found.players.len();
        if left_now != left_out {
            if left_now > 0
                && let Some((id, _)) = &match_roster
            {
                info!("Game memory: {left_now} objects left over from match {id} not read as players");
            }
            left_out = left_now;
        }
        note_readings(&mut seen, &found.players, Instant::now());
        let doubles = drop_seat_doubles(&mut found.players, |at| seen.get(&at).map(|s| s.1));
        if doubles != seat_doubles {
            if doubles > 0 {
                info!("Game memory: {doubles} objects share a seat with a newer one, frozen since an earlier match: not read as players");
            }
            seat_doubles = doubles;
        }
        // The build we play, on our player only, once the leftovers and
        // seat doubles are gone. A read that fails keeps the
        // build last read in the same seat, so one missed read does not tell
        // the site we dropped it.
        if let Some((at, us)) = found.players.iter_mut().find(|(_, p)| p.is_us) {
            let read = players::hero_build(|a, b| process.read(a, b), *at, &mut our_pawn);
            us.hero_build = match read {
                Some(build) => Some(build).filter(|b| *b > 0),
                None => kept_build(us, last_us.as_ref()),
            };
            if us.hero_build != build_logged {
                info!("Game memory: our build reads {:?} (hero {})", us.hero_build, us.hero_id);
                build_logged = us.hero_build;
            }
        }
        player_spots = found.players.iter().map(|(at, _)| *at).collect();
        let previous: Vec<u32> = lock(&shared.view)
            .match_players
            .iter()
            .map(|p| p.account_id)
            .collect();
        let mut raw: Vec<MatchPlayer> = found.players.iter().map(|(_, p)| p.clone()).collect();
        let was_hideout = lock(&shared.view).in_hideout();
        let left = hideout_left(&raw, last_us.as_ref(), &previous, was_hideout);
        if left {
            info!(
                "Game memory: our object is gone and only watchers are left: the hideout changed, sweeping for the next players for up to {} s",
                SEATING_FOR.as_secs()
            );
            seating_from = Some(Instant::now());
        }
        if let Some(us) = hold_us(&raw, last_us.as_ref(), &previous).filter(|_| !left) {
            if !holding {
                info!(
                    "Game memory: our object is gone while the lobby stays (kingme?), keeping our last read"
                );
            }
            holding = true;
            raw.push(us);
        } else {
            holding = false;
        }
        let mut match_players = players::merge_players(raw);
        if stale_lone_us(&match_players, had_match, last_us.as_ref().and_then(|u| u.game_time)) {
            info!("Game memory: only our own object is left and its clock has stopped: the match is over");
            if let (Some((at, _)), Some(time)) =
                (found.players.iter().find(|(_, p)| p.is_us), match_players[0].game_time)
            {
                leftovers.push((*at, time));
                if leftovers.len() > 8 {
                    leftovers.remove(0);
                }
            }
            match_players.clear();
        }
        if match_players.len() > 2 {
            had_match = true;
        } else if match_players.is_empty() {
            had_match = false;
            ram_missed = false;
            rules_tries = 0;
            short_spent = 0;
        }
        let rules_now = rules_at.and_then(|at| {
            let mut b = vec![0_u8; super::rules::READ_BYTES];
            (process.read(at, &mut b) == super::rules::READ_BYTES)
                .then(|| super::rules::parse(&b))
                .flatten()
        });
        if rules_at.is_some() && rules_now.is_none() {
            // Freed or moved: the next pass finds it again.
            rules_at = None;
        }
        // The match the rules name, re-read (8 bytes) while they say it is
        // being played. Logged with the console's last name when it changes,
        // so a log shows the two agree.
        if let (Some(at), Some(r)) = (rules_at, rules_now)
            && r.state == STATE_IN_PROGRESS
        {
            let named = rules_match(r.state, read_match_id(process, at), last_started);
            if named != rules_named {
                info!("Game memory: the rules object names match {named:?} (the console's last: {last_started:?})");
                rules_named = named;
            }
        }
        // The draft's bans, read with the rules (a few bytes) and kept per
        // match.
        if let Some(bans) = rules_at.filter(|_| rules_now.is_some()).and_then(|at| read_bans(process, at))
            && !bans.is_empty()
        {
            let (match_id, held) = {
                let view = lock(&shared.view);
                // The rules' own match once it is being played and after (the
                // id was read from this object in progress); before that, and
                // without it, the console's, as before.
                let rules = rules_named.filter(|_| rules_now.is_some_and(|r| r.state >= STATE_IN_PROGRESS));
                (
                    rules.or(view.match_started.map(|m| m.match_id)).or(last_started),
                    view.match_bans.clone(),
                )
            };
            if let Some(match_id) = match_id
                && held.as_ref() != Some(&(match_id, bans.clone()))
            {
                info!("Game memory: bans {bans:?} (match {match_id})");
                publish(&|v| v.match_bans = Some((match_id, bans.clone())));
            }
        }
        if !previous.is_empty() && match_players.is_empty() {
            let (in_match, current, ended) = {
                let view = lock(&shared.view);
                (
                    !view.in_hideout(),
                    view.match_started.map(|m| m.match_id).or(last_started),
                    view.last_match_end.map(|m| m.match_id),
                )
            };
            let first = players_gone_at.is_none();
            let gone_for = players_gone_at.get_or_insert_with(Instant::now).elapsed();
            if hold_lobby(in_match, current, ended, rules_now.map(|r| r.state), gone_for) {
                if first {
                    info!(
                        "Game memory: the players stopped reading mid match (rules state {:?}), keeping the last read for up to {} s",
                        rules_now.map(|r| r.state),
                        HOLD_LOBBY_FOR.as_secs()
                    );
                }
                match_players = lock(&shared.view).match_players.clone();
                want_pass = true;
                pass_reason = "players went";
            }
        } else {
            players_gone_at = None;
        }
        if !previous.is_empty() && match_players.is_empty() {
            players_gone_at = None;
            info!(
                "Game memory: the lobby emptied, sweeping for the next players for up to {} s",
                SEATING_FOR.as_secs()
            );
            seating_from = Some(Instant::now());
            // A match's lobby emptying is that match ending: its reply comes
            // in the next minute or so, and is freed again before long.
            let ended = {
                let view = lock(&shared.view);
                (!view.in_hideout())
                    .then(|| {
                        ending_match(
                            view.match_started.map(|m| m.match_id),
                            // or the match the rules named, when the console did not
                            last_started.max(rules_named),
                            view.last_match_end.map(|m| m.match_id),
                        )
                    })
                    .flatten()
            };
            if let Some(match_id) = ended
                && !replied.contains(&match_id)
            {
                info!(
                    "Game memory: match {match_id} is over, looking for Valve's reply every {} s for {} s",
                    MIN_PASS_GAP.as_secs(),
                    REPLY_FOR.as_secs()
                );
                awaiting_reply = Some((match_id, Instant::now()));
            }
        }
        if match_players.iter().any(|p| p.is_us) {
            seen_us = true;
        }
        // The timers: the rules re-read (a few hundred bytes) with the
        // players, and our controller's game time, while a match is played.
        let (named, running) = {
            let view = lock(&shared.view);
            (
                view.match_started.map(|m| m.match_id),
                match_running(
                    rules_now.map(|r| r.state),
                    view.match_started.map(|m| m.match_id).or(last_started),
                    view.last_match_end.map(|m| m.match_id),
                ),
            )
        };
        let us_now = match_players.iter().find(|p| p.is_us);
        let us_elsewhere = us_now.is_some_and(|us| !in_play_seat(us));
        if match_players.is_empty() || us_elsewhere || rules_now.is_some_and(|r| r.state > STATE_IN_PROGRESS) {
            playing_seen = false;
        } else if !playing_seen && playing_unnamed(us_now, last_us.as_ref()) {
            playing_seen = true;
            info!("Game memory: our player is playing in a match seat the console has not named yet: read as a match");
        }
        // Read as running for the hideout test and the seating, not for the
        // timers (which need the rules in progress, see `timers_on`).
        let running_or_playing = running || playing_seen;
        let match_named = named.is_some();
        let seated = seated_in_match(&match_players, match_named, running_or_playing);
        if seated {
            if seated_since.is_none() {
                // A new seating is a new match: a pass that missed the rules
                // object in the last one says nothing about this one. On 24
                // Dec 2026 a start that fell through set `ram_missed`, the
                // party stayed in the lobby, and the real match's first pass
                // read everything: 40 s against the usual 7 to 9, and the
                // timers came a minute after seating.
                ram_missed = false;
                rules_tries = 0;
            }
            seated_since.get_or_insert_with(Instant::now);
        } else {
            seated_since = None;
        }
        // Only once the console names the match: a loading match is seated
        // before that, and `last_started` then still names the last one.
        if seated && let Some(id) = named {
            match_roster = Some((id, match_players.clone()));
        }
        if let Some(played) = playing_now(
            seated,
            &match_players,
            named,
            rules_named,
            rules_now.map(|r| r.state),
        ) {
            played_us = Some(played);
        }
        let waiting = awaiting_reply.map(|(id, at)| (id, at.elapsed()));
        // The next match is on while the rules read in progress, or while we
        // are seated and no rules object says otherwise; the end screen
        // (rules past in progress) is not a match on, and the reply comes then.
        let match_on = rules_now.map_or(seated, |r| r.state == STATE_IN_PROGRESS);
        let held = awaiting_reply
            .is_some_and(|(id, _)| kept_replies.as_ref().is_some_and(|kept| kept.holds_reply_for(id)));
        reply_hunt = reply_pass_wanted(waiting, &replied, match_on, held);
        if reply_hunt {
            want_pass = true;
            pass_reason = "waiting on Valve's reply";
        } else if waiting.is_some_and(|(_, gap)| gap >= REPLY_FOR)
            && let Some((match_id, _)) = awaiting_reply.take()
            && !replied.contains(&match_id)
        {
            info!("Game memory: no reply for match {match_id} read in {} s", REPLY_FOR.as_secs());
        }
        if rules_pass_wanted(
            seated_since.map(|at| at.elapsed()),
            rules_at.is_some(),
            rules_tries,
            last_pass.map(|at| at.elapsed()),
            by_list && list_read_rules,
        ) {
            want_pass = true;
            pass_reason = "the timers' rules object not found yet";
        }
        let missing = missing_seats(&match_players);
        if (pass_ran || sweep_ran) && seated && missing > 0 {
            if pass_ran {
                short_spent += SWEEPS_PER_PASS;
            }
            info!(
                "Game memory: {missing} seats unread after this {} ({} of {SHORT_TRIES} tries spent)",
                if pass_ran { "pass" } else { "sweep" },
                short_tries(short_spent)
            );
        }
        if !by_list && short_pass_wanted(seated, missing, short_tries(short_spent)) {
            // A pass for players: the sweeps go first while they run.
            want_for_players = true;
            pass_reason = "players missing from the lobby";
        }
        seated_short = seated && missing > 0 && short_spent < SHORT_TRIES * SWEEPS_PER_PASS;
        if !by_list && settling_pass_wanted(attached_at.elapsed(), seen_us) {
            want_for_players = true;
            pass_reason = "our player not found yet";
        }
        let us_read = match_players.iter().any(|p| p.is_us);
        if want_for_players && !players_pass_still_wanted(true, loading_owed, sweep_ran, us_read, missing) {
            want_for_players = false;
            info!("Game memory: the sweep read our player and every seat, so the pass asked for to find them is dropped");
        }
        // The game's own end signal, logged and published whether the local
        // player is seated or watching from a spectator slot, so a
        // spectator's reader sees matches end too.
        if let Some(r) = rules_now {
            let now = (r.state, r.winner);
            if game_state_seen != Some(now) {
                // The match: the rules' own once it is being played and
                // after, else the console's last name, which is only surely
                // this match when newer than every match already over.
                let rules_id = (r.state >= STATE_IN_PROGRESS)
                    .then(|| rules_match_now(rules_at.and_then(|at| read_match_id(process, at)), rules_named, last_started))
                    .flatten();
                let (match_id, sure, us, modes) = {
                    let view = lock(&shared.view);
                    let ending = ending_by_rules(
                        rules_id,
                        view.match_started.map(|m| m.match_id).or(last_started),
                        match_over_id(&view),
                    );
                    (
                        ending.map(|(id, _)| id),
                        ending.is_some_and(|(_, sure)| sure),
                        match_players.iter().find(|p| p.is_us).map(|p| (p.team, p.slot)),
                        view.match_modes,
                    )
                };
                info!(
                    "Game memory: game state {:?} -> {} winner {:?} (match {match_id:?}, us {}, game start {:.1})",
                    game_state_seen.map(|s| s.0),
                    r.state,
                    r.winner,
                    us.map_or("not seated".to_owned(), |(team, slot)| format!("team {team} slot {slot}")),
                    r.game_start
                );
                if let Some(end) = game_end_of(game_state_seen.map(|s| s.0), r.state, r.winner, match_id) {
                    info!("Game memory: the game ended match {} (winner team {})", end.match_id, end.winner);
                    // Listed at once when our player was playing it: the
                    // console's end line is often never read, and a player
                    // who closes the game with the end screen up had no row
                    // until the site listed the match, a quarter of an hour
                    // later or never.
                    let row = sure
                        .then(|| {
                            ended_by_game(
                                end,
                                played_for(played_us.as_ref(), end.match_id),
                                unix_now(),
                                our_account,
                                modes.filter(|_| modes_match == Some(end.match_id)),
                            )
                        })
                        .flatten()
                        .filter(|row| !lock(&shared.view).ended.iter().any(|m| m.match_id == row.match_id));
                    publish(&|v| {
                        v.game_end = Some(end);
                        if let Some(row) = row
                            && !v.ended.iter().any(|m| m.match_id == row.match_id)
                        {
                            v.ended.insert(0, row);
                            v.ended.truncate(KEEP_ENDED);
                            crate::store::save(ended_path, &v.ended);
                        }
                    });
                    if row.is_some() {
                        info!("Game memory: match {} listed as played, from the game's own end", end.match_id);
                    }
                    // Valve's reply for the match comes in the next minute
                    // or so: look for it from `REPLY_FIRST_LOOK` on, not when
                    // the lobby empties or the schedule comes round (that
                    // took 2 minutes), and not at once, before the game has
                    // it (`reply_pass_wanted`).
                    if !replied.contains(&end.match_id) && awaiting_reply.is_none_or(|(id, _)| id != end.match_id) {
                        awaiting_reply = Some((end.match_id, Instant::now()));
                    }
                }
                game_state_seen = Some(now);
            }
        }
        let our_time = match_players.iter().find(|p| p.is_us).and_then(|p| p.game_time);
        let clock_now = rules_at.filter(|_| rules_now.is_some()).and_then(|at| {
            let mut b = [0_u8; super::rules::CLOCK_BYTES];
            (process.read(at + super::rules::CLOCK_AT, &mut b) == b.len())
                .then(|| super::rules::parse_clock(&b))
                .flatten()
        });
        {
            let us = match_players.iter().find(|p| p.is_us);
            let mut playing = lock(&shared.playing);
            *playing = match (rules_at.filter(|_| rules_now.is_some()), us, our_time) {
                (Some(rules), Some(us), Some(now)) => {
                    // a time read again unchanged is as old as its first reading
                    let game_time = playing.map(|p| p.game_time).filter(|(was, _)| *was == now).unwrap_or((now, Instant::now()));
                    Some(Playing { rules, game_time, team: us.team, us: us.entity_index })
                }
                _ => None,
            };
        }
        if let (true, Some(r), Some(now)) = (seated, rules_now, our_time) {
            let clock = super::rules::match_clock(now, r.game_start, clock_now).0;
            if rejuv_seen != Some(r.rejuv) {
                let team = match_players.iter().find(|p| p.is_us).map(|p| p.team);
                info!(
                    "Game memory: rejuvenator credits (amber, sapphire) {:?} -> {:?} at match clock {clock:.1} (boss kills {}, our team {team:?})",
                    rejuv_seen, r.rejuv, r.boss_kills
                );
            }
            let held_before = rejuv_seen.map(|seen| seen.iter().sum());
            rejuv_at = rejuv_claim(held_before, r.rejuv_held(), rejuv_at, clock);
            rejuv_seen = Some(r.rejuv);
        }
        // A read that misses the rules keeps the rejuvenator timer: the next
        // read that finds them says whether the buff is still on.
        // The timers only while the game says the match is being played: a
        // finished match's rules object stands still at its last clock, and
        // the timers would stay frozen after the match.
        let brawl = street_brawl(lock(&shared.view).match_modes, &match_players);
        let objectives = match (timers_on(seated, rules_now.map(|r| r.state), named, running, brawl), rules_now, our_time) {
            (true, Some(r), Some(now)) => Some(Objectives {
                clock: super::rules::match_clock(now, r.game_start, clock_now).0,
                paused: super::rules::match_clock(now, r.game_start, clock_now).1,
                game_start: r.game_start,
                now,
                boss_kills: r.boss_kills,
                next_boss: r.next_boss,
                rejuv_claimed: rejuv_at,
                rejuv_credits: r.rejuv,
                read_unix_ms: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            }),
            _ => None,
        };
        for p in match_players.iter().filter(|p| !p.is_us) {
            watched.insert(p.account_id, Instant::now());
        }
        watched.retain(|_, seen| seen.elapsed() < WATCH_FOR);
        // Longest first: a player's own history is the longest list the game
        // holds, and the Companion keeps whichever run matches the account's
        // known history.
        let mut runs = std::mem::take(&mut found.runs);
        runs.sort_by_key(|run| std::cmp::Reverse(run.len()));
        runs.truncate(KEEP_RUNS);
        for run in &mut runs {
            run.truncate(KEEP_ENTRIES);
        }
        if let Some(us) = match_players.iter().find(|p| p.is_us) {
            last_us = Some(us.clone());
        }
        let end = newest_end(&found.ends);
        let start = newest_end(&found.starts);
        let previous_end = lock(&shared.view).last_match_end;
        let mut just_ended: Option<EndedMatch> = None;
        if end.is_some_and(|e| previous_end.is_none_or(|p| e.match_id > p.match_id)) {
            if let Some(e) = end {
                info!("Game memory: match {} ended", e.match_id);
                // The modes as the lobby object held them: the publish below
                // forgets them with the match, so they are read first.
                let modes = lock(&shared.view).match_modes;
                if lock(&shared.view).ended.iter().any(|m| m.match_id == e.match_id) {
                    // Already listed from the game's own end, with our
                    // player as read then: by now they may be back in the
                    // hideout, which read as a match watched.
                } else if let Some(us) = played_for(played_us.as_ref(), e.match_id) {
                    just_ended = Some(ended_match(e, Some(us), unix_now(), our_account, modes));
                } else if last_us.is_none() {
                    // The reader attached after the match: listed by its id.
                    just_ended = Some(ended_match(e, None, unix_now(), our_account, modes));
                } else {
                    info!("Game memory: match {} was watched, not played: not listed", e.match_id);
                }
            }
            // A match that just ended may land in a history list the game
            // builds afterwards, so look again soon.
            want_pass = true;
            pass_reason = "a match ended";
            // Its end line names it for certain, so wait on its reply
            // whatever was being waited on: the lobby emptying can name no
            // match, or the wrong one, and a reply not looked for soon is
            // only found by a later scheduled pass, if at all.
            if let Some(e) = end
                && !replied.contains(&e.match_id)
                && awaiting_reply.is_none_or(|(id, _)| id != e.match_id)
            {
                awaiting_reply = Some((e.match_id, Instant::now()));
            }
        }
        // What the lobby holds, for telling the hideout from a match. Logged
        // when the line itself changes: the players compare unequal on every
        // read (their game time moves), which would log the same line every
        // 5 s.
        let players_line = {
            let us = match_players.iter().find(|p| p.is_us);
            format!(
                "Game memory: {} players read, (team, slot, account, level) {:?}, ours {}",
                match_players.len(),
                match_players
                    .iter()
                    .map(|p| (p.team, p.slot, p.account_id, p.level))
                    .collect::<Vec<_>>(),
                us.map_or("absent".to_owned(), |p| format!(
                    "team {} slot {} hero {} level {} {}/{}/{}",
                    p.team, p.slot, p.hero_id, p.level, p.kills, p.deaths, p.assists
                )),
            )
        };
        if players_line != last_players_line {
            info!("{players_line}");
            last_players_line = players_line;
        }
        // The top bar fields, logged when any of them changes, so a match's
        // log shows which one a game update broke.
        let bar_line = top_bar_line(&match_players);
        if bar_line != last_bar_line {
            info!("{bar_line}");
            last_bar_line = bar_line;
        }
        let steam_id = steam_account();
        let quick = quick_looks_wanted(match_on, seated, us_read, player_spots.len());
        let us = match_players.iter().find(|p| p.is_us);
        let lowest = low_health.look(us, Instant::now());
        let us_live = us.filter(|_| running_or_playing).map(|us| UsLive {
            low_health: lowest,
            up: super::vitals::up(&match_players),
            ..UsLive::of(us, if quick { QUICK_EVERY } else { PLAYERS_EVERY })
        });
        publish(&|v| {
            v.us_live = us_live;
            v.objectives = objectives;
            v.match_running = running_or_playing;
            if !entries.is_empty() {
                // Keep what was already known about older matches when a
                // smaller list is read.
                let mut merged = entries.clone();
                merged.extend(v.entries.iter().copied());
                v.entries = merge_entries(merged);
            }
            if let Some(e) = end
                && v.last_match_end.is_none_or(|p| e.match_id > p.match_id)
            {
                v.last_match_end = Some(e);
            }
            // The newest match begun and not yet destroyed is the one the
            // game is in; after the end line it is over.
            let started =
                start.filter(|s| v.last_match_end.is_none_or(|e| s.match_id > e.match_id));
            v.match_started = started;
            if v.steam_id != steam_id {
                // A different Steam account: what was read belongs to the last one.
                v.entries = entries.clone();
                v.steam_id.clone_from(&steam_id);
            }
            v.match_players.clone_from(&match_players);
            v.match_roster.clone_from(&match_roster);
            if !runs.is_empty() {
                v.runs.clone_from(&runs);
            }
            if let Some(ended) = just_ended
                && !v.ended.iter().any(|m| m.match_id == ended.match_id)
            {
                v.ended.insert(0, ended);
                v.ended.truncate(KEEP_ENDED);
                crate::store::save(ended_path, &v.ended);
            }
            // The modes belong to the match the game is in: the one named
            // now, or the last named while it is not over and we are not
            // back in the hideout (a match left with no end read must not
            // lend its modes to the next).
            let current = started
                .map(|s| s.match_id)
                .or(last_started)
                .filter(|id| match_over_id(v) < Some(*id) && !v.in_hideout());
            if !modes_belong(modes_match, current) {
                v.match_modes = None;
            }
        });
        let started_now = lock(&shared.view).match_started.map(|s| s.match_id);
        if console_names_new_match(started_now, last_started) {
            want_pass = true;
            pass_reason = "the console named a match";
            // Its players are being seated, if they are not read yet.
            seating_from = Some(Instant::now());
        }
        if let Some(id) = started_now {
            last_started = Some(id);
            last_start = lock(&shared.view).match_started;
        }
        if lock(&shared.view).match_modes.is_none() {
            modes_match = None;
        }
        // A sign this turn: the next turn sweeps at once where it can, and
        // the sweep a loop after the sign stays due either way.
        let sign_now = seating_from != sign_before;
        if sign_now {
            follow_up_at = seating_from.map(|at| at + PLAYERS_EVERY);
        }
        let players_now = lock(&shared.view).match_players.len();
        at_once = our_account.is_some()
            && sweep_at_once(sign_now, players_now, sweep_ran || pass_ran, last_whole_took);
        let mut rest = next_turn_in(at_once, follow_up_at, Instant::now());
        if by_list && players_now == 0 && !watching_now && seating_from.is_some_and(|at| at.elapsed() < SEATING_FOR) {
            rest = rest.min(LIST_EVERY);
        }
        if !quick {
            shared.wait(rest);
            continue;
        }
        // The rest spent in quick looks: our counters every second, sent on
        // only when a kill, death, assist or cast changed. Anything else a
        // turn does (who is seated, the sweeps, the passes) waits for the
        // turn, as before.
        let turn_at = Instant::now() + rest;
        let generation = lock(&shared.control).generation;
        loop {
            let left = turn_at.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            shared.wait(left.min(QUICK_EVERY));
            let control = *lock(&shared.control);
            if control.stop || control.generation != generation || Instant::now() >= turn_at {
                break;
            }
            let fresh = reread_players(|a, b| process.read(a, b), &player_spots, our_account);
            // Kept from every look, sent with the next view: a quiet second
            // still sends nothing.
            let lowest = low_health.look(fresh.iter().map(|(_, p)| p).find(|p| p.is_us), Instant::now());
            let published = lock(&shared.view).match_players.clone();
            if let Some(players) = quick_counters(&published, &fresh) {
                let live = players.iter().find(|p| p.is_us).map(|us| UsLive {
                    low_health: lowest,
                    up: super::vitals::up(&players),
                    ..UsLive::of(us, QUICK_EVERY)
                });
                publish(&|v| {
                    v.match_players.clone_from(&players);
                    v.us_live = live;
                });
            }
        }
    }
}

mod damage_watch;
mod perf_watch;
mod spectate_watch;
mod structures_watch;
mod world;
pub use damage_watch::OnDamage;
pub use perf_watch::OnPerf;
pub use spectate_watch::OnWatching;
pub use structures_watch::OnStructures;

/// Whether a turn's rest is spent in quick looks (`QUICK_EVERY`): a match
/// being played, our player seated in it and read, and spots to read.
fn quick_looks_wanted(match_on: bool, seated: bool, us_read: bool, spots: usize) -> bool {
    match_on && seated && us_read && spots > 0
}

/// The published players with what a quick look read (`fresh`) laid on, each
/// matched by account, team, slot and hero. None when no kill, death, assist
/// or cast of ours changed, so a quiet second sends the app nothing. A count
/// that went down is a misread (a freed object, a seat reused) and is never
/// laid on.
fn quick_counters(published: &[MatchPlayer], fresh: &[(usize, MatchPlayer)]) -> Option<Vec<MatchPlayer>> {
    let mut out = published.to_vec();
    let mut moved = false;
    for p in &mut out {
        let Some((_, f)) = fresh
            .iter()
            .find(|(_, f)| f.account_id == p.account_id && f.team == p.team && f.slot == p.slot && f.hero_id == p.hero_id)
        else {
            continue;
        };
        if f.kills < p.kills || f.deaths < p.deaths || f.assists < p.assists {
            continue;
        }
        let cast = p.is_us && f.ult.is_some() && f.ult != p.ult;
        moved |= f.kills != p.kills || f.deaths != p.deaths || f.assists != p.assists || cast;
        p.kills = f.kills;
        p.deaths = f.deaths;
        p.assists = f.assists;
        p.net_worth = f.net_worth;
        p.health = f.health;
        if p.is_us {
            p.ult = f.ult.or(p.ult);
            p.hero_damage = f.hero_damage.or(p.hero_damage);
            p.game_time = f.game_time.or(p.game_time);
        }
    }
    moved.then_some(out)
}

#[cfg(test)]
mod seating_replay;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::KEEP_ENDED_FOR;

    /// 11 Dec 2026, a PC short of memory: the pass after match 152322122
    /// ended took 67 s, and the next began 264 s later, past `REPLY_FOR`.
    /// While the reply is looked for, the rest is at most the last pass's
    /// length, so a 67 s pass begun 12 s after the end has the next begin
    /// 146 s after it, with time for a third.
    #[test]
    fn a_slow_pc_looks_for_the_reply_more_than_once() {
        use crate::protocol::Speed;
        let secs = Duration::from_secs;
        assert_eq!(pass_rest_at(Some(secs(67)), Speed::Balanced), secs(268), "in a match");
        assert_eq!(reply_pass_rest_at(Some(secs(67)), Speed::Balanced), secs(67));
        assert_eq!(reply_pass_rest_at(Some(secs(130)), Speed::Slow), secs(130));
        assert_eq!(reply_pass_rest_at(Some(secs(8)), Speed::Balanced), MIN_PASS_GAP, "a quick PC as before");
        assert_eq!(reply_pass_rest_at(Some(secs(23)), Speed::Fast), MIN_PASS_GAP);
        assert_eq!(reply_pass_rest_at(None, Speed::Slow), MIN_PASS_GAP);
        let first = REPLY_FIRST_LOOK + secs(67);
        let second = first + reply_pass_rest_at(Some(secs(67)), Speed::Balanced);
        assert!(second < REPLY_FOR, "a second look inside the window: {second:?}");
        assert!(reply_pass_wanted(Some((152_322_122, second)), &[], false, false));
    }

    #[test]
    fn the_list_answers_once_it_has_read_us_or_a_match_is_watched() {
        assert!(!list_answers(false, false), "a list that never read us is not believed: the sweeps run");
        assert!(list_answers(true, false));
        assert!(list_answers(false, true), "a match watched seats us nowhere");
        // asked while anything is missing, never in a match fully read
        assert!(!list_wanted(true, false, true));
        assert!(list_wanted(false, false, true));
        assert!(list_wanted(true, true, true));
        assert!(list_wanted(true, false, false));
    }

    #[test]
    fn a_failed_build_read_keeps_the_build_of_the_same_seat_only() {
        let mut last = seated(1_000_001, 2, 6, true);
        last.hero_id = 13;
        last.hero_build = Some(778_543);
        let mut us = last.clone();
        us.hero_build = None;
        assert_eq!(kept_build(&us, Some(&last)), Some(778_543));
        assert_eq!(kept_build(&us, None), None);
        for other in [
            MatchPlayer { hero_id: 7, ..us.clone() },
            MatchPlayer { slot: 2, ..us.clone() },
            MatchPlayer { team: 3, ..us.clone() },
        ] {
            assert_eq!(kept_build(&other, Some(&last)), None, "another seat or hero starts with no build");
        }
    }

    #[test]
    fn a_seat_read_twice_keeps_the_object_that_moved() {
        // Slot 4 of team 2 holds the last match's player, frozen at level 31,
        // and the new one, whose reading last changed minutes later.
        let t0 = Instant::now();
        let new_at = t0 + Duration::from_secs(260);
        let mut found: Vec<(usize, MatchPlayer)> = (1..=12)
            .map(|s| (0x1000 + s as usize, seated(100 + u32::from(s), if s <= 6 { 2 } else { 3 }, s, s == 12)))
            .collect();
        let mut stale = seated(259_753_003, 2, 4, false);
        stale.level = 31;
        found.push((0x9000, stale));
        let changed = |at: usize| Some(if at == 0x9000 { t0 } else { new_at });
        assert_eq!(drop_seat_doubles(&mut found, changed), 1);
        assert_eq!(found.len(), 12);
        assert!(found.iter().all(|(at, _)| *at != 0x9000), "the frozen one goes");
        assert!(found.iter().any(|(_, p)| p.account_id == 104 && p.slot == 4), "the new one stays");

        // Both first read together: neither known to be older, both kept.
        let mut tie = found.clone();
        tie.push((0x9000, seated(259_753_003, 2, 4, false)));
        assert_eq!(drop_seat_doubles(&mut tie, |_| Some(t0)), 0);
        assert_eq!(tie.len(), 13);

        // A small lobby (a party, a custom filling): never judged.
        let mut party = vec![(1, seated(1, 2, 1, true)), (2, seated(2, 2, 1, false))];
        assert_eq!(drop_seat_doubles(&mut party, |at| Some(if at == 1 { new_at } else { t0 })), 0);

        // Slot 0 (still loading) is no seat.
        let mut loading = found.clone();
        loading.push((0x9100, seated(7, 2, 0, false)));
        loading.push((0x9200, seated(8, 2, 0, false)));
        assert_eq!(drop_seat_doubles(&mut loading, |at| Some(if at == 0x9100 { t0 } else { new_at })), 0);
    }

    #[test]
    fn a_reading_keeps_the_time_it_last_changed() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(5);
        let t2 = t0 + Duration::from_secs(10);
        let mut seen: Seen = HashMap::new();
        let mut p = seated(1, 2, 4, false);
        note_readings(&mut seen, &[(0x10, p.clone())], t0);
        note_readings(&mut seen, &[(0x10, p.clone())], t1);
        assert_eq!(seen[&0x10].1, t0, "unchanged: still changed at t0");
        p.net_worth = 50;
        note_readings(&mut seen, &[(0x10, p.clone())], t2);
        assert_eq!(seen[&0x10].1, t2, "moved: changed now");
        // Forgotten once no read has found it for SEEN_FOR.
        note_readings(&mut seen, &[], t2 + SEEN_FOR);
        assert!(seen.is_empty());
    }

    fn ended(match_id: u64, ended_unix: u64) -> EndedMatch {
        EndedMatch {
            match_id,
            ended_unix,
            hero_id: 52,
            kills: 8,
            deaths: 4,
            assists: 6,
            net_worth: 48_000,
            level: 20,
            damage: None,
            won: None,
            account_id: None,
            modes: None,
        }
    }

    /// Saved by one run, read by the next: the recent matches are still
    /// listed, the stale one is not, and the newest is first.
    #[test]
    fn ended_matches_outlive_the_app() {
        let dir = std::env::temp_dir().join(format!("ended-{}", std::process::id()));
        let path = dir.join("ended.json");
        let now = 1_789_300_000;
        let saved = vec![
            ended(105_306_480, now - 3600),
            ended(105_323_120, now - 600),
            ended(100_000_000, now - KEEP_ENDED_FOR - 1),
        ];
        crate::store::save(&path, &saved);
        let loaded = load_ended(&path, now);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            loaded.iter().map(|m| m.match_id).collect::<Vec<_>>(),
            vec![105_323_120, 105_306_480]
        );
        assert_eq!(loaded[1], saved[0]);
        assert!(load_ended(&dir.join("missing.json"), now).is_empty());
    }

    fn entry(match_id: u64, start_time: u32) -> HistoryEntry {
        HistoryEntry {
            match_id,
            hero_id: 7,
            duration_s: 1000,
            start_time,
            winning_team: 0,
            player_team: 0,
            kills: 1,
            deaths: 1,
            assists: 1,
            last_hits: 1,
            denies: 0,
            hero_level: 10,
            net_worth: 1000,
            match_mode: 1,
            game_mode: 1,
            outcome: 1,
        }
    }

    #[test]
    fn copies_of_the_history_merge_newest_first() {
        let merged = merge_entries(vec![
            entry(2, 200),
            entry(3, 300),
            entry(2, 200),
            entry(1, 100),
            entry(3, 300),
        ]);
        assert_eq!(
            merged.iter().map(|e| e.match_id).collect::<Vec<_>>(),
            [3, 2, 1]
        );
        let many: Vec<_> = (0..100).map(|i| entry(i, 1000 + i as u32)).collect();
        assert_eq!(merge_entries(many).len(), KEEP_ENTRIES);
    }

    #[test]
    fn one_look_at_the_process_list_answers_only_for_its_own_name() {
        let me = std::env::current_exe().expect("the test's own exe");
        let mut name = me.file_name().and_then(|n| n.to_str()).expect("a name").to_owned();
        // Linux names a process by its first 15 characters (comm); the
        // game's names, deadlock.exe and project8.exe, are 12.
        if cfg!(target_os = "linux") {
            name.truncate(15);
        }
        assert_eq!(game_pid("no-such-game-here.exe"), None);
        assert_eq!(
            game_pid(&name),
            Some(std::process::id()),
            "another name straight after is looked up, not answered from the last look"
        );
        let started = Instant::now();
        for _ in 0..50 {
            assert_eq!(game_pid(&name), Some(std::process::id()));
        }
        assert!(started.elapsed() < Duration::from_millis(50), "asked again within the window, the list is not walked again");
    }

    #[test]
    fn short_lobbies_are_read_again() {
        let lobby = |seats: &[(u8, u8)]| -> Vec<MatchPlayer> {
            seats.iter().enumerate().map(|(i, &(team, slot))| seated(100 + i as u32, team, slot, i == 0)).collect()
        };
        // A 6v6 read while loading: slots 9 and 12 unread.
        let ten = lobby(&[(2, 1), (2, 2), (2, 3), (2, 4), (2, 5), (2, 6), (3, 7), (3, 8), (3, 10), (3, 11)]);
        assert_eq!(missing_seats(&ten), 2);
        let twelve: Vec<(u8, u8)> = (1..=12).map(|s| (if s <= 6 { 2 } else { 3 }, s)).collect();
        assert_eq!(missing_seats(&lobby(&twelve)), 0);
        // Street Brawl in full, then with slot 2 unread.
        let brawl: Vec<(u8, u8)> = (1..=8).map(|s| (if s <= 4 { 2 } else { 3 }, s)).collect();
        assert_eq!(missing_seats(&lobby(&brawl)), 0, "8 is a full Street Brawl");
        assert_eq!(missing_seats(&lobby(&[(2, 1), (2, 3), (2, 4), (3, 5), (3, 6), (3, 7), (3, 8)])), 1);
        // Seats that fit either mode are short in both.
        assert!(missing_seats(&lobby(&[(2, 1), (2, 2), (2, 3), (2, 4), (3, 7), (3, 8)])) > 0);
        assert_eq!(missing_seats(&lobby(&[(2, 0), (2, 0)])), 0, "the hideout seats nobody");
        assert!(short_pass_wanted(true, 2, 0));
        assert!(short_pass_wanted(true, 2, SHORT_TRIES - 1), "one try left");
        assert!(!short_pass_wanted(true, 2, SHORT_TRIES), "a player who left: no storm");
        assert!(!short_pass_wanted(true, 0, 0), "a full lobby");
        assert!(!short_pass_wanted(false, 2, 0), "not seated");
    }

    #[test]
    fn a_full_pass_runs_first_then_on_events_or_seldom() {
        let secs = Duration::from_secs;
        assert!(pass_due(None, false, false, None, IDLE_PASS_EVERY), "a new game's first pass");
        assert!(reply_pass_wanted(Some((105_808_982, secs(20))), &[], false, false), "the match just ended");
        assert!(!reply_pass_wanted(Some((152_322_122, secs(6))), &[], false, false), "before the game holds the reply");
        assert!(reply_pass_wanted(Some((152_322_122, secs(12))), &[], false, false), "the first look");
        assert!(!reply_pass_wanted(Some((105_808_982, secs(20))), &[105_808_982], false, false), "its reply is read");
        assert!(!reply_pass_wanted(Some((105_808_982, secs(300))), &[], false, false), "gave up after five minutes");
        assert!(!reply_pass_wanted(None, &[], false, false), "no match ended");
        assert!(
            !reply_pass_wanted(Some((117_534_730, secs(225))), &[], true, false),
            "the next match is on: its lane phase is not read through"
        );
        // The match's reply is held and only Valve's file is waited on: no
        // pass for two minutes, then the passes as before.
        assert!(!reply_pass_wanted(Some((148_889_389, secs(20))), &[], false, true), "held, Valve is asked without a pass");
        assert!(!reply_pass_wanted(Some((148_889_389, secs(119))), &[], false, true));
        assert!(reply_pass_wanted(Some((148_889_389, secs(120))), &[], false, true), "Valve is late: read again");
        assert!(!reply_pass_wanted(Some((148_889_389, secs(300))), &[], false, true), "gave up all the same");
        assert!(!reply_pass_wanted(Some((148_889_389, secs(150))), &[148_889_389], false, true), "keyed meanwhile");
        // Players gone mid match, rules in progress, no end line: held while
        // they are gone (67 s in this case)...
        let s = |n: u64| Duration::from_secs(n);
        assert!(hold_lobby(true, Some(106_959_309), Some(106_953_803), Some(7), s(0)));
        assert!(hold_lobby(true, Some(106_959_309), Some(106_953_803), None, s(67)));
        // ...but not past the cap, not once its end line is read, not when
        // the rules say the match is not being played, not in the hideout,
        // and not with no match known.
        assert!(!hold_lobby(true, Some(106_959_309), Some(106_953_803), Some(7), s(120)));
        assert!(!hold_lobby(true, Some(106_959_309), Some(106_959_309), Some(7), s(0)));
        assert!(!hold_lobby(true, Some(106_959_309), None, Some(8), s(0)));
        assert!(!hold_lobby(false, Some(106_959_309), None, Some(7), s(0)));
        assert!(!hold_lobby(true, None, Some(106_953_803), Some(7), s(0)));
        // The match's start line has left memory by its end, and the last
        // end line is the match before.
        assert_eq!(ending_match(None, Some(106_926_374), Some(106_921_001)), Some(106_926_374));
        assert_eq!(ending_match(Some(7), Some(7), Some(5)), Some(7));
        assert_eq!(ending_match(None, None, None), None);
        let last = Some(secs(40));
        const SEATED: Duration = Duration::from_secs(60);
        assert!(rules_pass_wanted(Some(SEATED), false, 0, last, false), "seated, no timers yet");
        assert!(rules_pass_wanted(Some(SEATED), false, RULES_TRIES - 1, last, false), "one try left");
        assert!(!rules_pass_wanted(Some(SEATED), false, RULES_TRIES, last, false), "out of quick tries: no storm if it never turns up");
        assert!(
            rules_pass_wanted(Some(SEATED), false, RULES_TRIES + 3, Some(RULES_RETRY_EVERY), false),
            "but looked for again every five minutes for the rest of the match"
        );
        assert!(!rules_pass_wanted(Some(SEATED), true, 0, last, false), "already held");
        assert!(!rules_pass_wanted(Some(SEATED), false, 0, last, true), "the list would give it: no match on");
        assert!(!rules_pass_wanted(None, false, 0, last, false), "not seated: the hideout or a menu");
        assert!(!rules_pass_wanted(Some(secs(6)), false, 0, last, false), "seated 6 s: too soon, it is often not there yet");
        assert!(rules_pass_wanted(Some(RULES_FIRST_AFTER), false, 0, last, false), "seated 25 s");
        assert!(settling_pass_wanted(secs(8), false), "the main menu, nobody read yet");
        assert!(settling_pass_wanted(secs(599), false), "still looking");
        assert!(!settling_pass_wanted(secs(600), false), "gave up: the idle passes take over");
        assert!(!settling_pass_wanted(secs(30), true), "our player was read");
        assert!(
            !pass_due(Some(secs(120)), false, false, None, IDLE_PASS_EVERY),
            "two minutes is not a reason"
        );
        assert!(
            pass_due(Some(secs(600)), false, false, None, IDLE_PASS_EVERY),
            "ten minutes out of a match"
        );
        assert!(
            !pass_due(Some(secs(600)), false, true, None, IDLE_PASS_EVERY),
            "in a match the hot pieces carry it"
        );
        assert!(pass_due(Some(secs(1800)), false, true, None, IDLE_PASS_EVERY));
        assert!(!pass_due(Some(secs(29)), true, true, None, IDLE_PASS_EVERY), "asked, but too soon");
        assert!(
            pass_due(Some(secs(30)), true, true, None, IDLE_PASS_EVERY),
            "asked: a queue, a match named, a match ended"
        );
        // A mid-range PC's pass (15 to 20 s) keeps the 30 s rest ...
        assert!(pass_due(Some(secs(30)), true, true, Some(secs(18)), IDLE_PASS_EVERY));
        // ... and a PC short of memory, where a pass took 41 s, rests 164 s.
        assert_eq!(pass_rest_at(Some(secs(41)), crate::protocol::Speed::Slow), secs(164));
        // Balanced, the default: a high-end PC's 23 s pass keeps the 30 s
        // rest; a 52 s pass rests four times as long.
        assert_eq!(pass_rest_at(Some(secs(23)), crate::protocol::Speed::Balanced), secs(30));
        assert_eq!(pass_rest_at(Some(secs(41)), crate::protocol::Speed::Balanced), secs(164), "the lane-phase PC still rests");
        // Fast never rests longer; Slow from 10 s.
        assert_eq!(pass_rest_at(Some(secs(300)), crate::protocol::Speed::Fast), secs(30));
        assert_eq!(pass_rest_at(Some(secs(15)), crate::protocol::Speed::Slow), secs(60));
        assert!(!pass_due(Some(secs(31)), true, true, Some(secs(41)), IDLE_PASS_EVERY), "the next pass of the lane phase storm");
        assert!(pass_due(Some(secs(164)), true, true, Some(secs(41)), IDLE_PASS_EVERY));
        // The schedule is untouched by the rest.
        assert!(pass_due(Some(secs(1800)), false, true, Some(secs(52)), IDLE_PASS_EVERY));
    }

    #[test]
    fn sweeps_rest_as_long_as_they_take() {
        let secs = Duration::from_secs;
        // a mid-range PC: a sweep of 9.5 GB takes about 6 s, spaced by the floors
        assert!(sweep_due(Some(secs(20)), 0, false, Some(secs(4)), Some(secs(6))));
        assert!(sweep_due(Some(secs(120)), 0, false, Some(secs(25)), Some(secs(6))));
        // a slow PC: 15 s a sweep, so 15 s apart while the lobby comes...
        assert!(!sweep_due(Some(secs(30)), 0, false, Some(secs(14)), Some(secs(15))));
        assert!(sweep_due(Some(secs(30)), 0, false, Some(secs(15)), Some(secs(15))));
        // ...and a minute apart after: busy a fifth of the time at most
        assert!(!sweep_due(Some(secs(120)), 0, false, Some(secs(59)), Some(secs(15))));
        assert!(sweep_due(Some(secs(120)), 0, false, Some(secs(60)), Some(secs(15))));
        // a quick read keeps the floors
        assert!(!sweep_due(Some(secs(20)), 0, false, Some(secs(3)), Some(secs(1))));
        assert!(!sweep_due(Some(secs(120)), 0, false, Some(secs(24)), Some(secs(1))));
    }

    /// Out of a match, scheduled passes that find nothing new space out to
    /// an hour, and anything happening brings them back to ten minutes; in
    /// a match nothing changes.
    #[test]
    fn idle_passes_back_off_while_nothing_new_turns_up() {
        let secs = Duration::from_secs;
        let waits: Vec<u64> = (0..6).map(|q| idle_every(q).as_secs()).collect();
        assert_eq!(waits, vec![600, 1200, 2400, 3600, 3600, 3600]);
        assert_eq!(next_quiet(0, false, false), 1, "a scheduled pass that found nothing");
        assert_eq!(next_quiet(3, false, false), 4);
        assert_eq!(next_quiet(3, true, false), 0, "an event asked for it");
        assert_eq!(next_quiet(3, false, true), 0, "it found new history or a replay address");
        // Three quiet passes: the next comes at 60 min, not 10 ...
        assert!(!pass_due(Some(secs(600)), false, false, None, idle_every(3)));
        assert!(!pass_due(Some(secs(3599)), false, false, None, idle_every(3)));
        assert!(pass_due(Some(secs(3600)), false, false, None, idle_every(3)));
        // ... while an asked pass still runs after the usual rest ...
        assert!(pass_due(Some(secs(30)), true, false, None, idle_every(3)));
        // ... and a match keeps its own cadence.
        assert!(pass_due(Some(secs(1800)), false, true, None, idle_every(3)));
        assert!(!pass_due(Some(secs(1799)), false, true, None, idle_every(0)));
    }

    #[test]
    fn a_lobby_about_to_be_seated_is_swept_for_quickly_then_seldom_then_not() {
        let secs = Duration::from_secs;
        assert!(seating_sweeps(Some(secs(0)), 0, false), "the lobby just emptied");
        assert!(seating_sweeps(Some(secs(239)), 0, false), "still seating");
        assert!(!seating_sweeps(Some(secs(240)), 0, false), "gave up: no match came");
        assert!(!seating_sweeps(Some(secs(10)), 12, false), "the match is seated");
        assert!(!seating_sweeps(Some(secs(10)), 2, false), "a party in the hideout: the queue was cancelled");
        assert!(!seating_sweeps(None, 0, false), "no sign");
        assert!(seating_sweeps(Some(secs(30)), 8, true), "1 Oct 00:02: eight of twelve read while loading");
        assert!(!seating_sweeps(Some(secs(90)), 8, true), "seats still unread after the quick sweeps: the short passes have it");
        // One loop apart at first: a sweep ends, the loop waits 5 s.
        assert!(sweep_due(Some(secs(5)), 0, false, None, None), "the first sweep");
        assert!(sweep_due(Some(secs(20)), 0, false, Some(secs(5)), Some(secs(1))), "a loop after the last");
        assert!(!sweep_due(Some(secs(20)), 0, false, Some(secs(3)), None), "a full pass just ended");
        assert!(!sweep_due(Some(secs(100)), 0, false, Some(secs(5)), None), "after the quick ones, seldom");
        assert!(sweep_due(Some(secs(100)), 0, false, Some(secs(25)), Some(secs(1))));
        assert!(!sweep_due(Some(secs(240)), 0, false, Some(secs(600)), None), "the window is over");
        assert!(queue_stopped(true, false), "popped or cancelled");
        assert!(!queue_stopped(false, false));
        assert!(!queue_stopped(false, true), "a queue starting is not a match coming");
    }

    /// A lobby empty for longer than `SEATING_FOR` (the end screen, the
    /// menus), then a queue that pops: the queue stopping is a sign of its
    /// own, so the sweeps start again rather than waiting for the idle pass.
    #[test]
    fn a_queue_popping_after_the_window_is_swept_for_again() {
        let secs = Duration::from_secs;
        // Emptied 400 s ago, nobody read since: the window is over.
        assert!(!seating_sweeps(Some(secs(400)), 0, false));
        // The queue stops: the sign is now, and the next loop sweeps.
        assert!(queue_stopped(true, false));
        assert!(sweep_due(Some(secs(5)), 0, false, Some(secs(400)), None));
        // The console naming a match nobody is read for does the same.
        assert!(console_names_new_match(Some(112_099_586), Some(112_068_594)));
        assert!(sweep_due(Some(secs(0)), 0, false, Some(secs(100)), None));
    }

    /// Objects found across the 4 MB pieces, in two regions, the pause taken
    /// every 64 MB, and nothing but players returned.
    #[test]
    fn a_sweep_finds_every_player_and_rests_as_a_pass_does() {
        const US: u32 = 1_161_088_555;
        let big = CHUNK * 20 + 4096;
        let small = 64 << 10;
        let mut a = vec![0_u8; big];
        let mut b = vec![0_u8; small];
        // One straddling a piece boundary, one at a region's end, one in the
        // small region, one of them ours.
        let spots_a = [CHUNK - 0x500, CHUNK * 7 + 0x40, big - players::OBJECT_BYTES];
        for (i, &at) in spots_a.iter().enumerate() {
            let o = players::test_object(100 + i as u32, "p", 2, 1 + i as u8, 7, 80);
            a[at..at + o.len()].copy_from_slice(&o);
        }
        let ours = players::test_object(US, "us", 3, 7, 7, 80);
        b[0x100..0x100 + ours.len()].copy_from_slice(&ours);
        let base_a = 0x3100_0000_0000_usize;
        let base_b = 0x3200_0000_0000_usize;
        let regions = [Region { base: base_a, size: big }, Region { base: base_b, size: small }];
        let read = |addr: usize, buf: &mut [u8]| -> usize {
            let (mem, base) = if addr >= base_b { (&b, base_b) } else { (&a, base_a) };
            let off = addr - base;
            let n = buf.len().min(mem.len().saturating_sub(off));
            buf[..n].copy_from_slice(&mem[off..off + n]);
            n
        };
        let mut pauses = 0;
        let mut found = Vec::new();
        let bytes = sweep_players(read, &regions, US, |_| { pauses += 1; true }, &mut found);
        let at: Vec<usize> = found.iter().map(|(at, _)| *at).collect();
        let mut want: Vec<usize> = spots_a.iter().map(|s| base_a + s).collect();
        want.push(base_b + 0x100);
        assert_eq!(at, want, "each object once, where it sits");
        assert!(found.iter().any(|(_, p)| p.is_us && p.team == 3 && p.slot == 7));
        assert!(bytes >= big + small, "every byte read, the overlaps again");
        assert_eq!(pauses, bytes / THROTTLE_EVERY, "a rest every 64 MB");
        // And where they sat, for the log.
        let spots: Vec<usize> = found.iter().map(|(at, _)| *at).collect();
        assert_eq!(regions_holding(&regions, &spots), regions.to_vec());
        assert_eq!(regions_holding(&regions, &[base_b + small]), Vec::new(), "past the end of the last");
        assert_eq!(regions_holding(&regions, &[base_a - 1]), Vec::new(), "before the first");

        // A rest that says stop ends the sweep there: the first 64 MB read,
        // the objects past it and the second region not.
        let mut cut = Vec::new();
        let bytes = sweep_players(read, &regions, US, |_| false, &mut cut);
        assert!((THROTTLE_EVERY..THROTTLE_EVERY + CHUNK).contains(&bytes), "stopped at the first rest: {bytes}");
        let at: Vec<usize> = cut.iter().map(|(at, _)| *at).collect();
        assert_eq!(at, vec![base_a + spots_a[0], base_a + spots_a[1]]);
    }

    /// The sweep at a sign, so the Lobby's players show up sooner:
    /// when the next turn comes at once, and when it keeps the old timing.
    #[test]
    fn a_sign_sweeps_at_once_unless_it_cannot_be_quick() {
        let ms = Duration::from_millis;
        assert!(sweep_at_once(true, 0, false, None), "no sweep yet this run");
        assert!(sweep_at_once(true, 0, false, Some(ms(2600))), "the median sweep");
        assert!(sweep_at_once(true, 0, false, Some(AT_ONCE_BY)));
        assert!(!sweep_at_once(true, 0, false, Some(ms(4501))), "too slow for the deadline");
        assert!(!sweep_at_once(false, 0, false, Some(ms(2600))), "no sign");
        assert!(!sweep_at_once(true, 2, false, Some(ms(2600))), "players read: nobody to look for");
        assert!(!sweep_at_once(true, 0, true, Some(ms(2600))), "the game was just read");

        let now = Instant::now();
        assert_eq!(next_turn_in(true, Some(now + PLAYERS_EVERY), now), Duration::ZERO);
        assert_eq!(next_turn_in(false, None, now), PLAYERS_EVERY, "no sign: a loop as ever");
        assert_eq!(next_turn_in(false, Some(now + ms(1200)), now), ms(1200), "the turn starts a loop after the sign");
        assert_eq!(next_turn_in(false, Some(now + ms(9000)), now), PLAYERS_EVERY, "never longer than a loop");
        assert_eq!(next_turn_in(false, Some(now - ms(10)), now), Duration::ZERO, "due already");

        assert!(follow_up_due(Some(now), now, true));
        assert!(!follow_up_due(Some(now + ms(1)), now, true), "not yet");
        assert!(!follow_up_due(Some(now), now, false), "nobody to look for");
        assert!(!follow_up_due(None, now, true));
        assert!(AT_ONCE_BY < PLAYERS_EVERY, "the sweep at the sign is over before the one a loop after");
    }

    pub(super) fn seated(account_id: u32, team: u8, slot: u8, is_us: bool) -> MatchPlayer {
        MatchPlayer {
            account_id,
            name: format!("p{account_id}"),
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
            health: None,
            hero_build: None,
        }
    }

    #[test]
    fn background_mode_is_entered_and_left() {
        let quiet = Background::begin();
        assert!(quiet.on(), "the mode was refused");
        drop(quiet);
        // Windows refuses to enter the mode from inside it, so entering again
        // shows it was left.
        let again = Background::begin();
        assert!(again.on(), "the mode was not left");
    }

    #[test]
    fn our_player_moving_in_a_team_3_seat_is_a_match_not_a_party() {
        // As logged: five of a Street Brawl's eight, us on team 3 slot 7,
        // levelling between reads, no console line and no rules object yet.
        let mut before = seated(1_538_671_312, 3, 7, true);
        before.level = 20;
        let mut now = before.clone();
        now.level = 26;
        assert!(playing_unnamed(Some(&now), Some(&before)));
        let read = vec![
            seated(257_194_608, 2, 2, false),
            seated(8_979_650, 2, 4, false),
            seated(1_696_858_106, 3, 6, false),
            now.clone(),
            seated(57_489_880, 3, 8, false),
        ];
        assert!(!seated_in_match(&read, false, false), "without it: a party of five");
        assert!(seated_in_match(&read, false, true), "with it: seated, so the timers' passes run");
        // A finished match's object, frozen: not moving, not this.
        assert!(!playing_unnamed(Some(&before), Some(&before)));
        // Team 2, or a party seat, with no lane: the hideout's seats, never this.
        let mut team2 = now.clone();
        team2.team = 2;
        assert!(!playing_unnamed(Some(&team2), Some(&before)));
        let mut low = now.clone();
        low.slot = 5;
        assert!(!playing_unnamed(Some(&low), Some(&before)));
        // A spectator is watching, lane or not.
        let mut watching = now.clone();
        watching.team = SPECTATORS;
        watching.lane = Some(6);
        assert!(!playing_unnamed(Some(&watching), Some(&before)));
        // Our own private lobby with bots, as logged 28 Oct 2026: alone on
        // team 2 slot 1, lane 6, levelling, no queue and no console line read.
        let mut lobby_before = seated(106_448_300, 2, 1, true);
        lobby_before.lane = Some(6);
        lobby_before.level = 2;
        let mut lobby_now = lobby_before.clone();
        lobby_now.level = 3;
        assert!(playing_unnamed(Some(&lobby_now), Some(&lobby_before)));
        let alone = vec![lobby_now.clone()];
        assert!(!seated_in_match(&alone, false, false), "without it: the hideout");
        assert!(seated_in_match(&alone, false, true), "with it: seated, so the passes that find the console line run");
        // The hideout seats us there too, with no lane.
        let mut hideout = lobby_now.clone();
        hideout.lane = None;
        assert!(!playing_unnamed(Some(&hideout), Some(&lobby_before)));
        // Nothing to compare with yet.
        assert!(!playing_unnamed(Some(&now), None));
    }

    #[test]
    fn a_private_lobbys_modes_are_looked_for_and_kept_while_the_name_comes_and_goes() {
        // As read live 28 Oct 2026: the console named 126468204 in lobby
        // 174199178237604155 on one full pass, and the next quick read could
        // not see the line. The lobby object was there all along.
        let start = MatchEnd { lobby_id: 174_199_178_237_604_155, match_id: 126_468_204 };
        // The view no longer names it: the pass still looks for its lobby.
        assert_eq!(lobby_to_watch(None, Some(start), false, None), Some((start.lobby_id, start.match_id)));
        assert_eq!(lobby_to_watch(Some(start), None, false, None), Some((start.lobby_id, start.match_id)));
        // Not once the modes are known, nor once that match is over.
        assert_eq!(lobby_to_watch(None, Some(start), true, None), None);
        assert_eq!(lobby_to_watch(None, Some(start), false, Some(126_468_204)), None);
        assert_eq!(lobby_to_watch(None, Some(start), false, Some(126_500_000)), None);
        // An older match's end does not stop it.
        assert_eq!(lobby_to_watch(None, Some(start), false, Some(126_451_403)), Some((start.lobby_id, start.match_id)));
        // The modes stay while the console's name drops out (the worker
        // falls back to the last named match), and go for another match.
        assert!(modes_belong(Some(126_468_204), Some(126_468_204)));
        assert!(!modes_belong(Some(126_468_204), Some(126_470_000)));
        assert!(!modes_belong(Some(126_468_204), None));
        assert!(!modes_belong(None, Some(126_468_204)));
    }

    #[test]
    fn the_timers_show_without_the_consoles_match_name() {
        // A match read with its rules in progress but no console line found.
        assert!(timers_on(true, Some(STATE_IN_PROGRESS), None, false, false));
        // Named and running.
        assert!(timers_on(true, Some(STATE_IN_PROGRESS), Some(117_929_803), true, false));
        // Named, but that match's end line is read: over.
        assert!(!timers_on(true, Some(STATE_IN_PROGRESS), Some(117_929_803), false, false));
        // A finished match's object, the hideout or a replay.
        assert!(!timers_on(true, Some(8), None, false, false));
        assert!(!timers_on(true, Some(11), None, false, false));
        assert!(!timers_on(false, Some(STATE_IN_PROGRESS), None, false, false));
        assert!(!timers_on(true, None, None, false, false));
        // Street Brawl: no bridge buffs, no mid boss.
        assert!(!timers_on(true, Some(STATE_IN_PROGRESS), None, true, true));
        let brawl = vec![seated(1, 2, 1, true), seated(2, 3, 5, false), seated(3, 3, 8, false)];
        assert!(street_brawl(None, &brawl), "team 3 from slot 5");
        let six = vec![seated(1, 2, 1, true), seated(2, 3, 7, false), seated(3, 3, 12, false)];
        assert!(!street_brawl(None, &six), "team 3 from slot 7");
        assert!(street_brawl(Some((1, GAME_MODE_STREET_BRAWL)), &six), "the lobby's mode says so");
        assert!(!street_brawl(Some((1, 1)), &six));
        let squared = vec![seated(1, 2, 1, true), seated(2, 3, 0, false)];
        assert!(!street_brawl(None, &squared), "slot 0 is nobody's seat");
    }

    #[test]
    fn no_reply_hunt_through_the_next_matchs_lane_phase() {
        // As read from a player's game: a lobby emptied (its match taken as
        // ended, the console still naming it), then the next match seated
        // 13 objects, a spectator on slot 0 and us on team 2 slot 4, the
        // rules in progress. The reply hunt for the match before ran a full
        // pass of 13 to 14.5 GB every 30 s from here for five minutes.
        let mut lobby = vec![seated(320_370_657, 1, 0, false)];
        for slot in 1..=12_u8 {
            let team = if slot <= 6 { 2 } else { 3 };
            lobby.push(seated(1_000 + u32::from(slot), team, slot, slot == 4));
        }
        let running = match_running(Some(STATE_IN_PROGRESS), Some(117_534_730), Some(117_534_730));
        assert!(!running, "its end line was read, so it does not count as running");
        let seated_now = seated_in_match(&lobby, true, running);
        assert!(seated_now, "seated all the same");
        let waiting = Some((117_534_730, Duration::from_secs(225)));
        assert!(!reply_pass_wanted(waiting, &[], seated_now || running, false));
        // Back in the hideout, a hunt still in its window goes on.
        let party = vec![seated(318_657_394, 2, 1, true)];
        let seated_after = seated_in_match(&party, false, false);
        assert!(!seated_after);
        assert!(reply_pass_wanted(Some((117_534_730, Duration::from_secs(60))), &[], seated_after, false));
    }

    #[test]
    fn only_a_match_seen_going_from_played_to_over_with_a_winner_is_an_end() {
        // As read from the live game: the state goes from 7 to 8 and the
        // winner from -1 to 3 in one read.
        assert_eq!(game_end_of(Some(7), 8, Some(3), Some(106_916_922)), Some(GameEnd { match_id: 106_916_922, winner: 3 }));
        assert_eq!(game_end_of(None, 8, Some(3), Some(1)), None, "already over when first read");
        assert_eq!(game_end_of(Some(8), 8, Some(3), Some(1)), None, "no change");
        assert_eq!(game_end_of(Some(7), 8, None, Some(1)), None, "no winner");
        assert_eq!(game_end_of(Some(7), 8, Some(2), None), None, "no match id");
        assert_eq!(game_end_of(Some(6), 7, None, Some(1)), None, "a match starting");
    }

    /// 28 Nov 2026, match 145309994: the pass 11 s after the end held Valve's
    /// reply twice, Valve did not have the file yet, and the game closed 19 s
    /// later. The file was there within the minute.
    #[test]
    fn a_reply_valve_has_no_file_for_yet_is_kept_and_asked_about_without_the_game() {
        use crate::salts_probe::{Ending, Reply, url};
        let reply = Reply {
            at: 0x0245_2c57_2210,
            replay_salt: 0,
            metadata_salt: 789_028_448,
            cluster: 429,
            start_time: 1_795_894_461,
            end_time: 1_795_895_640,
        };
        let copy = Reply { at: 0x0245_d01c_8a80, ..reply };
        let no_salt = Reply { at: 0x1000, metadata_salt: 0, ..reply };
        let endings = [Ending { match_id: 145_309_994, ended_unix: 1_795_895_646 }];
        // The pass keyed nothing: both copies are kept, the saltless one is not.
        let mut kept = KeptReplies::after_a_pass(&[reply, copy, no_salt], &endings, &[]).expect("kept");
        assert_eq!(kept.replies, vec![reply, copy]);
        // The pass itself asked once (404); now Valve is asked again, once a
        // call however many copies there are, and still has no file.
        let mut tried = vec![(145_309_994_u64, 789_028_448_u32)];
        let asked = std::cell::RefCell::new(Vec::new());
        let not_yet = |u: &str| {
            asked.borrow_mut().push(u.to_owned());
            false
        };
        assert_eq!(kept.ask(&mut tried, &not_yet), vec![]);
        assert_eq!(*asked.borrow(), vec![url(145_309_994, 429, 789_028_448)]);
        assert!(!kept.is_empty(), "still kept");
        // The file is there: keyed, and nothing is left to ask about.
        let there = |u: &str| u == "http://replay429.valve.net/1422450/145309994_789028448.meta.bz2";
        assert_eq!(kept.ask(&mut tried, &there), vec![(145_309_994, reply)]);
        assert!(kept.is_empty() && kept.replies.is_empty() && kept.endings.is_empty());
        assert_eq!(tried.len(), 3, "one asking a call");

        // A match that got its reply some other way is no longer asked about.
        let mut other = KeptReplies::after_a_pass(&[reply], &endings, &[]).expect("kept");
        other.forget(&[145_309_994]);
        assert!(other.is_empty());
        let never = |_: &str| panic!("asked about a match that has its reply");
        assert_eq!(other.ask(&mut Vec::new(), &never), vec![]);

        // Nothing to keep: everything keyed in the pass, or no match to offer.
        assert!(KeptReplies::after_a_pass(&[reply, copy], &endings, &[(145_309_994, 789_028_448)]).is_none());
        assert!(KeptReplies::after_a_pass(&[reply], &[], &[]).is_none());
        assert!(KeptReplies::after_a_pass(&[no_salt], &endings, &[]).is_none());
        assert_eq!((plural(1, "reply", "replies"), plural(2, "reply", "replies")), ("1 reply".to_owned(), "2 replies".to_owned()));
    }

    /// 5 Dec 2026, match 148889389: the pass 13 s after the end held the
    /// reply and Valve answered 404; Valve was next asked 50 s later, when it
    /// had the file. Asked every turn of the loop, the salts go out within a
    /// turn of the file appearing, and no pass is run meanwhile.
    #[test]
    fn a_kept_reply_is_asked_about_every_turn_and_spares_the_passes() {
        use crate::salts_probe::{Ending, Reply};
        let secs = Duration::from_secs;
        // Every turn of the loop for two minutes, the game open or closed,
        // then every 15 s; and at 15 s whenever Valve was slow to answer.
        assert!(KEPT_ASK_GAP < PLAYERS_EVERY, "a turn of the loop is never too soon to ask");
        assert_eq!(kept_ask_gap(secs(0), secs(0)), secs(4));
        assert_eq!(kept_ask_gap(secs(119), Duration::from_millis(2000)), secs(4));
        assert_eq!(kept_ask_gap(secs(120), secs(0)), secs(15));
        assert_eq!(kept_ask_gap(secs(10), Duration::from_millis(2001)), secs(15), "Valve is slow: the loop is not held up");
        // With the game closed the loop turns as often as with it open while
        // a reply is kept, and every 15 s as before otherwise.
        assert_eq!((game_check_in(true), game_check_in(false)), (PLAYERS_EVERY, GAME_CHECK_EVERY));
        // Two minutes of quick askings and the rest of a kept reply's time
        // at the slow gap fit the most askings a pair gets.
        let quick = KEPT_ASK_QUICK_FOR.as_secs() / KEPT_ASK_GAP.as_secs();
        let slow = (REPLY_FOR - KEPT_ASK_QUICK_FOR).as_secs() / KEPT_ASK_SLOW_GAP.as_secs();
        assert_eq!((quick, slow), (30, 12));
        assert!(usize::try_from(quick + slow).unwrap() < KEPT_ASKS_PER_PAIR);

        let reply = Reply {
            at: 0x05b1_6d7e_9c00,
            replay_salt: 182_871_109,
            metadata_salt: 1_988_774_384,
            cluster: 433,
            start_time: 1_796_444_190,
            end_time: 1_796_444_860,
        };
        let ended = Ending { match_id: 148_889_389, ended_unix: 1_796_444_873 };
        let before = Ending { match_id: 148_204_947, ended_unix: 1_796_339_726 };
        let kept = KeptReplies::after_a_pass(&[reply], &[ended, before], &[]).expect("kept");
        // The reply's own end is the match's: it is that match's reply, and
        // only that match's passes are spared.
        assert!(kept.holds_reply_for(148_889_389));
        assert!(!kept.holds_reply_for(148_204_947), "ended a day before the reply's end");
        assert!(!kept.holds_reply_for(148_896_806), "not a match offered");
        // A reply with no end of its own is still put to Valve, but spares
        // no pass: nothing says it is this match's.
        let endless = KeptReplies::after_a_pass(&[Reply { end_time: 0, ..reply }], &[ended], &[]).expect("kept");
        assert!(!endless.holds_reply_for(148_889_389));

        // The next pass keeps the same reply anew: the time it was first
        // held stays, so the quick asking does not start over each pass.
        let ago = |s: u64| Instant::now().checked_sub(secs(s)).expect("the PC has been up that long");
        let mut first = KeptReplies::after_a_pass(&[reply], &[ended], &[]).expect("kept");
        first.since = ago(100);
        let again = KeptReplies::after_a_pass(&[reply], &[ended], &[]).expect("kept").carried_from(Some(&first));
        assert_eq!(again.since, first.since);
        let other = Reply { metadata_salt: 691_509_740, ..reply };
        let fresh = KeptReplies::after_a_pass(&[other], &[ended], &[]).expect("kept").carried_from(Some(&first));
        assert!(fresh.since > first.since, "another reply starts its own time");
        let alone = KeptReplies::after_a_pass(&[reply], &[ended], &[]).expect("kept").carried_from(None);
        assert!(alone.since > first.since);

        // A pass stops asking about a pair after eight askings; the kept
        // reply is asked about up to sixty times, the passes' askings counted.
        let asks = std::cell::Cell::new(0_usize);
        let not_yet = |_: &str| {
            asks.set(asks.get() + 1);
            false
        };
        let mut kept = KeptReplies::after_a_pass(&[reply], &[ended], &[]).expect("kept");
        let mut tried = vec![(148_889_389_u64, 1_988_774_384_u32)];
        for _ in 0..KEPT_ASKS_PER_PAIR + 5 {
            assert_eq!(kept.ask(&mut tried, &not_yet), vec![]);
        }
        assert_eq!((asks.get(), tried.len()), (KEPT_ASKS_PER_PAIR - 1, KEPT_ASKS_PER_PAIR));
        assert_eq!(
            crate::salts_probe::key_by_endings(&[reply], &[ended], &mut tried, &not_yet),
            vec![],
            "a pass asks no more either"
        );
        assert_eq!(asks.get(), KEPT_ASKS_PER_PAIR - 1);
    }

    /// The whole turn, as the loop runs it with the game closed: nothing
    /// until it is time, then Valve is asked, and what it agrees to is handed
    /// on once, the replay's address with the metadata's.
    #[test]
    fn the_kept_replies_are_handed_on_once_valve_has_the_file() {
        use crate::salts_probe::{Ending, Reply};
        let reply = Reply {
            at: 0x1000,
            replay_salt: 378_167_767,
            metadata_salt: 789_028_448,
            cluster: 429,
            start_time: 1_795_894_461,
            end_time: 1_795_895_640,
        };
        let endings = [Ending { match_id: 145_309_994, ended_unix: 1_795_895_646 }];
        let ago = |s: u64| Instant::now().checked_sub(Duration::from_secs(s)).expect("the PC has been up that long");
        let sent = std::cell::RefCell::new(Vec::new());
        let on_salts = |u: &str| sent.borrow_mut().push(u.to_owned());
        let asks = std::cell::Cell::new(0);
        let has = |_: &str| {
            asks.set(asks.get() + 1);
            asks.get() >= 2
        };
        let (mut replied, mut tried, mut salts_sent) = (Vec::new(), vec![(145_309_994_u64, 789_028_448_u32)], Vec::new());
        let mut kept = KeptReplies::after_a_pass(&[reply], &endings, &[]);

        // Just kept by a pass, which asked as it ran: not asked about yet.
        ask_about_kept(&mut kept, &mut replied, &mut tried, &mut salts_sent, &has, &on_salts);
        assert_eq!(asks.get(), 0);
        kept.as_mut().unwrap().asked = ago(3);
        ask_about_kept(&mut kept, &mut replied, &mut tried, &mut salts_sent, &has, &on_salts);
        assert_eq!(asks.get(), 0, "under a turn of the loop since the last asking");
        // A turn of the loop on: asked, and Valve has no file.
        kept.as_mut().unwrap().asked = ago(5);
        ask_about_kept(&mut kept, &mut replied, &mut tried, &mut salts_sent, &has, &on_salts);
        assert_eq!((asks.get(), sent.borrow().len(), kept.is_some()), (1, 0, true));
        // Asked just now: the next turn's time has not come.
        ask_about_kept(&mut kept, &mut replied, &mut tried, &mut salts_sent, &has, &on_salts);
        assert_eq!(asks.get(), 1);
        // Held for over two minutes: a turn of the loop is too soon by then.
        kept.as_mut().unwrap().asked = ago(5);
        kept.as_mut().unwrap().since = ago(121);
        ask_about_kept(&mut kept, &mut replied, &mut tried, &mut salts_sent, &has, &on_salts);
        assert_eq!(asks.get(), 1);
        // Valve took long over the last answer: the same.
        kept.as_mut().unwrap().since = ago(20);
        kept.as_mut().unwrap().took = Duration::from_secs(6);
        ask_about_kept(&mut kept, &mut replied, &mut tried, &mut salts_sent, &has, &on_salts);
        assert_eq!(asks.get(), 1);
        // The next turn after a quick answer: the file is there, and both
        // addresses go on.
        kept.as_mut().unwrap().took = Duration::ZERO;
        ask_about_kept(&mut kept, &mut replied, &mut tried, &mut salts_sent, &has, &on_salts);
        assert_eq!(
            *sent.borrow(),
            vec![
                "http://replay429.valve.net/1422450/145309994_789028448.meta.bz2".to_owned(),
                "http://replay429.valve.net/1422450/145309994_378167767.dem.bz2".to_owned(),
            ]
        );
        assert_eq!(replied, vec![145_309_994]);
        assert_eq!(salts_sent, *sent.borrow());
        assert!(kept.is_none(), "nothing left to ask about");

        // Five minutes after the last pass that held it, a reply is let go
        // without another asking.
        let mut old = KeptReplies::after_a_pass(&[reply], &endings, &[]);
        old.as_mut().unwrap().kept = ago(REPLY_FOR.as_secs() + 1);
        old.as_mut().unwrap().asked = ago(REPLY_FOR.as_secs() + 1);
        let never = |_: &str| panic!("asked about a reply past its time");
        ask_about_kept(&mut old, &mut Vec::new(), &mut Vec::new(), &mut Vec::new(), &never, &on_salts);
        assert!(old.is_none());
        assert_eq!(sent.borrow().len(), 2, "nothing more handed on");
    }

    /// A player's log, 28 Nov 2026: two matches played and neither in the
    /// app. The console never named the first, and named the second without
    /// its end line ever being read.
    #[test]
    fn the_rules_object_names_the_match_the_console_did_not() {
        // While the match is played, whatever the console says or does not.
        assert_eq!(rules_match(STATE_IN_PROGRESS, Some(145_106_100), None), Some(145_106_100));
        assert_eq!(rules_match(STATE_IN_PROGRESS, Some(145_267_764), Some(145_267_764)), Some(145_267_764));
        assert_eq!(rules_match(STATE_IN_PROGRESS, Some(145_267_764), Some(145_106_100)), Some(145_267_764));
        // Not before it starts or once it is over, not unread, and never an
        // id below one the console has named: that is an old object's.
        assert_eq!(rules_match(6, Some(145_106_100), None), None);
        assert_eq!(rules_match(8, Some(145_106_100), None), None);
        assert_eq!(rules_match(STATE_IN_PROGRESS, None, Some(145_106_100)), None);
        assert_eq!(rules_match(STATE_IN_PROGRESS, Some(145_106_100), Some(145_267_764)), None);
        // At the end the id as read then comes first: the object can be
        // another match's than the one last seen in progress. An id below the
        // console's, or none, leaves the one read in progress.
        assert_eq!(rules_match_now(Some(145_267_764), Some(145_106_100), None), Some(145_267_764));
        assert_eq!(rules_match_now(Some(145_267_764), None, Some(145_267_764)), Some(145_267_764));
        assert_eq!(rules_match_now(None, Some(145_106_100), None), Some(145_106_100));
        assert_eq!(rules_match_now(Some(144_000_000), Some(145_106_100), Some(145_106_100)), Some(145_106_100));
        assert_eq!(rules_match_now(None, None, Some(145_106_100)), None);
    }

    #[test]
    fn a_game_end_is_only_listed_under_an_id_that_is_surely_its_own() {
        // The rules' own id is the match, whatever the console last named.
        assert_eq!(ending_by_rules(Some(145_106_100), None, None), Some((145_106_100, true)));
        assert_eq!(ending_by_rules(Some(144_601_893), Some(144_579_658), Some(144_579_658)), Some((144_601_893, true)));
        // Without it the console's last name, sure only when newer than every
        // match already over: the second match of the log, named at 18:22.
        assert_eq!(ending_by_rules(None, Some(145_267_764), None), Some((145_267_764, true)));
        assert_eq!(ending_by_rules(None, Some(145_267_764), Some(144_643_448)), Some((145_267_764, true)));
        // 27 Nov, 16:40: the console's last name was the match before, already
        // over. Still the end's id, as before, but not a row.
        assert_eq!(ending_by_rules(None, Some(144_579_658), Some(144_579_658)), Some((144_579_658, false)));
        assert_eq!(ending_by_rules(None, None, Some(144_579_658)), None);
    }

    #[test]
    fn the_games_own_end_lists_the_match_our_player_played() {
        let end = GameEnd { match_id: 145_267_764, winner: 2 };
        let mut us = seated(1_000_001, 2, 6, true);
        (us.hero_id, us.level, us.kills, us.deaths, us.assists, us.net_worth) = (76, 39, 6, 9, 14, 41_250);
        us.hero_damage = Some(31_000);
        assert_eq!(
            ended_by_game(end, Some(&us), 1_795_892_586, Some(1_000_001), Some((4, 1))),
            Some(EndedMatch {
                match_id: 145_267_764,
                ended_unix: 1_795_892_586,
                hero_id: 76,
                kills: 6,
                deaths: 9,
                assists: 14,
                net_worth: 41_250,
                level: 39,
                damage: Some(31_000),
                won: Some(true),
                account_id: Some(1_000_001),
                modes: Some((4, 1)),
            })
        );
        // The other team won.
        let lost = ended_by_game(GameEnd { winner: 3, ..end }, Some(&us), 1, None, None).expect("played");
        assert_eq!(lost.won, Some(false));
        // Watched from the spectators' team, back in the hideout's seat, or
        // not read at all: not ours to list.
        assert_eq!(ended_by_game(end, Some(&seated(1_000_001, SPECTATORS, 0, true)), 1, None, None), None);
        assert_eq!(ended_by_game(end, Some(&seated(1_000_001, 2, 0, true)), 1, None, None), None);
        assert_eq!(ended_by_game(end, None, 1, None, None), None);
    }

    /// Team 2's credits alone start the timer as team 3's do; credits split
    /// between the teams keep it running until both are spent.
    #[test]
    fn the_rejuvenator_is_timed_whichever_team_banks_it() {
        let held = |credits: [u32; 2]| -> u32 { credits.iter().sum() };
        let mut at = None;
        let mut seen: Option<u32> = None;
        for (credits, clock) in [([0, 0], 1050.0), ([3, 0], 1063.0), ([2, 0], 1120.0), ([0, 0], 1170.0)] {
            at = rejuv_claim(seen, held(credits), at, clock);
            seen = Some(held(credits));
            if (1060.0..1150.0).contains(&clock) {
                assert_eq!(at, Some(1063.0), "Amber's credits time it, at {clock}");
            }
        }
        assert_eq!(at, None, "spent");
        let mut at = None;
        let mut seen: Option<u32> = Some(0);
        for (credits, clock) in [([1, 0], 1400.0), ([1, 2], 1401.0), ([0, 2], 1450.0), ([0, 0], 1580.4)] {
            at = rejuv_claim(seen, held(credits), at, clock);
            seen = Some(held(credits));
            if clock < 1580.0 {
                assert_eq!(at, Some(1400.0), "from the first credit, at {clock}");
            }
        }
        assert_eq!(at, None);
    }

    #[test]
    fn the_rejuvenator_is_timed_from_the_read_it_is_claimed_at() {
        // A first kill as read from the live game: 0, then 1 at 1072.2, 3, 2,
        // and 0 at 1252.3.
        let mut at = None;
        let mut seen = None;
        for (state, clock) in [(0, 1066.2), (1, 1072.2), (3, 1073.2), (2, 1171.2), (0, 1252.3)] {
            at = rejuv_claim(seen, state, at, clock);
            seen = Some(state);
            match clock {
                c if c < 1070.0 => assert_eq!(at, None),
                c if c < 1250.0 => assert_eq!(at, Some(1072.2), "kept through 3 and 2"),
                _ => assert_eq!(at, None, "over"),
            }
        }
        // Already on when first read: no start known, no timer.
        assert_eq!(rejuv_claim(None, 3, None, 500.0), None);
        assert_eq!(rejuv_claim(Some(3), 3, None, 505.0), None);
    }

    #[test]
    fn our_object_left_behind_by_a_match_is_not_a_lobby() {
        let mut us = seated(1_161_088_555, 3, 11, true);
        us.game_time = Some(2204.5);
        // After the others went, ours reads again unchanged.
        assert!(stale_lone_us(std::slice::from_ref(&us), true, Some(2204.5)));
        // Still moving: a real read (others merely moved in memory).
        assert!(!stale_lone_us(std::slice::from_ref(&us), true, Some(2199.5)));
        // The first read after the others went: not yet known.
        assert!(!stale_lone_us(std::slice::from_ref(&us), true, None));
        // Alone in the hideout with no match before: a party of one.
        assert!(!stale_lone_us(std::slice::from_ref(&us), false, Some(2204.5)));
        // No clock on it: never judged.
        us.game_time = None;
        assert!(!stale_lone_us(std::slice::from_ref(&us), true, None));
        // More than one player: never.
        let mut other = seated(2, 2, 1, false);
        other.game_time = Some(2204.5);
        us.game_time = Some(2204.5);
        assert!(!stale_lone_us(&[us, other], true, Some(2204.5)));
    }

    #[test]
    fn kept_pieces_ask_for_a_pass_only_when_they_lose_the_history() {
        assert!(console_names_new_match(Some(107_317_992), None), "the first match this run");
        assert!(console_names_new_match(Some(107_324_229), Some(107_317_992)), "the next match");
        assert!(!console_names_new_match(Some(107_317_992), Some(107_317_992)), "the same marker found again");
        assert!(!console_names_new_match(None, Some(107_317_992)), "the marker lost mid-match");
        assert!(!console_names_new_match(Some(107_000_000), Some(107_317_992)), "an older match's line");
        assert!(watch_wants_pass(true, 0, 0, false), "the history went");
        assert!(!watch_wants_pass(true, 12, 0, false), "still there");
        assert!(!watch_wants_pass(true, 0, 1, false), "an end line is still there");
        assert!(
            !watch_wants_pass(true, 0, 0, true),
            "in a match the buffer is rewritten, not freed: no pass every 48 s"
        );
        assert!(
            !watch_wants_pass(false, 0, 0, false),
            "pieces that never held any (16 Sep 2026: a pass every 40 s)"
        );
    }

    /// Hideout reads as seen in the live game, and a match's seating.
    #[test]
    fn the_hideout_is_everyone_on_one_team_at_slot_zero() {
        let mut view = MemoryView::default();
        assert!(!view.in_hideout(), "nothing read");
        view.match_players = vec![seated(106_448_300, 2, 0, true)];
        assert!(view.in_hideout(), "alone");
        view.match_players = vec![
            seated(1_161_088_555, 2, 0, false),
            seated(106_448_300, 2, 0, true),
        ];
        assert!(view.in_hideout(), "a friend in the party");
        // Duelling the party in the hideout moves ours to team 3 at slot 0;
        // that is still the hideout.
        view.match_players = vec![
            seated(123_762_552, 2, 0, false),
            seated(1_000_000_222, 2, 0, false),
            seated(1_161_088_555, 3, 0, true),
        ];
        assert!(view.in_hideout(), "a duel in the hideout is not a match");
        view.match_players = vec![
            seated(1_161_088_555, 2, 0, false),
            seated(106_448_300, 2, 0, true),
        ];
        assert_eq!(
            view.party()
                .iter()
                .map(|p| p.account_id)
                .collect::<Vec<_>>(),
            vec![106_448_300, 1_161_088_555],
            "ours first"
        );
        view.match_players = (0..12u32)
            .map(|i| {
                seated(
                    1000 + i,
                    1 + u8::try_from(i / 6).unwrap(),
                    u8::try_from(i % 6).unwrap(),
                    i == 3,
                )
            })
            .collect();
        assert!(
            !view.in_hideout(),
            "a match seats players in slots on two teams"
        );
        assert!(view.party().is_empty());
        view.match_players = vec![seated(1_161_088_555, 2, 0, false)];
        assert!(!view.in_hideout(), "someone else's lobby is not ours");
        let mut levelled = seated(106_448_300, 2, 0, true);
        levelled.level = 27;
        view.match_players = vec![levelled];
        assert!(
            view.in_hideout() && !view.in_sandbox(),
            "the level says nothing about the Sandbox (14:37 on 13 Sep: level 27, in the hideout)"
        );
    }

    fn at(account_id: u32, team: u8, slot: u8, level: u32, is_us: bool) -> MatchPlayer {
        MatchPlayer {
            level,
            ..seated(account_id, team, slot, is_us)
        }
    }

    /// The game adds its end-of-match numbers after the last seated read, so
    /// a comparison of exact numbers misses these objects and the hideout
    /// reads as a match short of players, its timers frozen.
    #[test]
    fn a_finished_matchs_objects_with_end_numbers_are_leftovers_too() {
        const US: u32 = 1_161_088_555;
        const FRIEND: u32 = 123_762_552;
        let last_seated = vec![
            at(355_076_822, 2, 1, 34, false),
            at(105_977_830, 2, 2, 34, false),
            at(104_421_621, 2, 6, 34, false),
            at(FRIEND, 3, 10, 39, false),
            at(US, 3, 8, 41, true),
        ];
        let roster = (114_227_425_u64, last_seated);
        let mut after_end = vec![
            at(355_076_822, 2, 1, 35, false),
            at(105_977_830, 2, 2, 35, false),
            at(104_421_621, 2, 6, 35, false),
            at(US, 3, 8, 42, true),
        ];
        for p in &mut after_end {
            p.net_worth += 1_200;
        }
        let hideout = [at(FRIEND, 2, 3, 1, false), at(US, 2, 4, 1, true)];
        let read: Vec<MatchPlayer> = after_end.iter().chain(hideout.iter()).cloned().collect();
        let kept: Vec<(u32, u8)> = read
            .iter()
            .filter(|p| !match_leftover(p, Some(&roster), Some(114_227_425)))
            .map(|p| (p.account_id, p.slot))
            .collect();
        assert_eq!(kept, vec![(FRIEND, 3), (US, 4)], "only the hideout party is read");
        // before the end line nothing is dropped: a live match keeps every seat
        assert!(read.iter().all(|p| !match_leftover(p, Some(&roster), None)));
        // and the next match's objects start at level 1, so they never match
        assert!(!match_leftover(&at(355_076_822, 2, 1, 1, false), Some(&roster), Some(114_227_425)));
    }

    /// A finished match as the reader logged it: the last seated read (eight
    /// left, the game over), then, with the end line, six read in the
    /// hideout. Only ours is new; the other five are the match's objects,
    /// one of them a friend who played the match with us, and are not the
    /// party.
    #[test]
    fn a_finished_matchs_objects_are_not_the_party() {
        const US: u32 = 106_448_300;
        let last_seated = vec![
            at(480_212_775, 2, 2, 31, false),
            at(209_326_337, 2, 3, 31, false),
            at(1_851_333_336, 2, 4, 30, false),
            at(32_957_432, 2, 6, 30, false),
            at(1_478_654_968, 3, 7, 33, false),
            at(923_322_541, 3, 8, 32, false),
            at(1_000_000_222, 3, 10, 39, false),
            at(US, 3, 11, 32, true),
        ];
        let roster = (108_967_377_u64, last_seated);
        let hideout = vec![
            at(480_212_775, 2, 2, 31, false),
            at(209_326_337, 2, 3, 31, false),
            at(US, 2, 4, 1, true),
            at(32_957_432, 2, 6, 30, false),
            at(1_478_654_968, 3, 7, 33, false),
            at(1_000_000_222, 3, 10, 39, false),
        ];
        let kept: Vec<u32> = hideout
            .iter()
            .filter(|p| !match_leftover(p, Some(&roster), Some(108_967_377)))
            .map(|p| p.account_id)
            .collect();
        assert_eq!(kept, vec![US], "only our new object is read");
        // Later, the friend's own hideout object: level 1, a new seat.
        let friend_back = at(1_000_000_222, 2, 3, 1, false);
        assert!(!match_leftover(&friend_back, Some(&roster), Some(108_967_377)));
        // Before the end line names the match over, nothing is left out: the
        // end screen still shows the lobby, and a player who has not moved
        // between two reads of a live match is not a leftover.
        assert!(
            hideout
                .iter()
                .all(|p| !match_leftover(p, Some(&roster), Some(108_900_000)))
        );
        assert!(hideout.iter().all(|p| !match_leftover(p, Some(&roster), None)));
        assert!(hideout.iter().all(|p| !match_leftover(p, None, Some(108_967_377))));
        // One number off in the same seat after the end line is still the
        // finished match's object (its end numbers); before the end line it
        // is the live match and stays.
        let mut moved = at(1_478_654_968, 3, 7, 33, false);
        moved.kills = 1;
        assert!(match_leftover(&moved, Some(&roster), Some(108_967_377)));
        assert!(!match_leftover(&moved, Some(&roster), None));
        // The party the leftovers would have been: six, though five were gone.
        let mut view = MemoryView {
            match_players: players::merge_players(hideout),
            ..MemoryView::default()
        };
        assert!(view.in_hideout());
        // Six before 1.0.9; the two past a party's seats (3/7, 3/10) are
        // left out now even with no end line known (`in_a_match_seat`).
        assert_eq!(view.party().len(), 4, "the card showed six");
        view.match_players = players::merge_players(
            vec![at(US, 2, 4, 1, true)],
        );
        assert_eq!(view.party().len(), 1);
    }

    /// The game ends a match, and seconds later five of its objects, ours
    /// among them, read in the hideout's shape before any end line. The
    /// game's own end is enough to tell them from a party.
    #[test]
    fn the_game_ending_a_match_is_enough_for_the_party() {
        const US: u32 = 1_161_088_555;
        let last_seated = vec![
            at(476_842_053, 2, 1, 35, false),
            at(441_298_411, 2, 5, 34, false),
            at(164_926_713, 3, 7, 32, false),
            at(US, 3, 9, 35, true),
            at(1_024_054_686, 3, 11, 34, false),
            at(165_193_962, 2, 2, 34, false),
        ];
        let mut view = MemoryView {
            match_players: last_seated[..5].to_vec(),
            match_roster: Some((109_128_693, last_seated.clone())),
            ..MemoryView::default()
        };
        assert!(view.in_hideout(), "what the reader made of it");
        // Five before 1.0.9; 3/7 and 3/11 sit past a party's seats.
        assert_eq!(view.party().len(), 3, "no end known: the seats tell part of it");
        view.game_end = Some(GameEnd { match_id: 109_128_693, winner: 2 });
        assert!(view.party().is_empty(), "the game ended it: these are its objects");
        // Later: ours back at level 1, two leftovers still read.
        view.match_players = vec![
            at(US, 2, 1, 1, true),
            at(164_926_713, 3, 7, 32, false),
            at(1_024_054_686, 3, 11, 34, false),
        ];
        assert_eq!(view.party().iter().map(|p| p.account_id).collect::<Vec<_>>(), vec![US]);
        // An older match's end says nothing about this one, but 3/7 and
        // 3/11 sit past a party's seats (three before 1.0.9).
        view.game_end = Some(GameEnd { match_id: 109_000_000, winner: 2 });
        assert_eq!(view.party().len(), 1);
        view.last_match_end = Some(MatchEnd { lobby_id: 0, match_id: 109_128_693 });
        assert_eq!(view.party().len(), 1, "the end line does it too");
    }

    /// A match cancelled after the hero vote: no end line, no game end, and
    /// (after a restart of the app) no roster, so only the seats tell. As
    /// reported: alone in the hideout, the Lobby listed four of the cancelled
    /// lobby as the party, one of them from the other team.
    #[test]
    fn a_cancelled_matchs_players_are_not_the_party() {
        let laned = |account_id, team, slot, lane| MatchPlayer { lane: Some(lane), ..at(account_id, team, slot, 1, false) };
        let us = seated(1_161_088_555, 2, 1, true);
        let view = MemoryView {
            match_players: vec![
                us.clone(),
                laned(441_298_411, 2, 4, 6),
                laned(164_926_713, 3, 8, 1),
                laned(1_024_054_686, 2, 5, 4),
                laned(165_193_962, 2, 6, 1),
            ],
            ..MemoryView::default()
        };
        assert!(view.in_hideout(), "five read, no match named: the hideout's shape");
        assert_eq!(view.party().iter().map(|p| p.account_id).collect::<Vec<_>>(), vec![us.account_id]);
        // Past a party's seats with no lane read: still a match seat.
        let far = MemoryView {
            match_players: vec![us.clone(), at(164_926_713, 3, 9, 1, false)],
            ..MemoryView::default()
        };
        assert_eq!(far.party().len(), 1);
        // A real party in the hideout, as logged on 16 Oct 2026 (team 2,
        // slots 0 to 5, no lane), is kept whole, and the leftovers read
        // beside it after a match (with lanes) are not.
        let party = MemoryView {
            match_players: vec![
                at(1, 2, 0, 1, false),
                at(2, 2, 3, 1, false),
                at(3, 2, 4, 1, false),
                MatchPlayer { lane: None, ..seated(1_161_088_555, 2, 5, true) },
                laned(5, 2, 1, 6),
                laned(6, 2, 6, 4),
            ],
            ..MemoryView::default()
        };
        assert_eq!(party.party().len(), 4);
    }

    /// A party of three in the hideout, and two spectators of a custom match
    /// played before it still read on team 1.
    #[test]
    fn spectators_are_not_in_the_party() {
        let view = MemoryView {
            match_players: vec![
                at(870_547_025, 1, 0, 0, false),
                at(1_000_000_333, 1, 0, 0, false),
                at(106_448_300, 2, 3, 1, true),
                at(123_762_552, 2, 4, 1, false),
                at(1_000_000_222, 2, 5, 1, false),
            ],
            ..MemoryView::default()
        };
        assert!(view.in_hideout());
        assert_eq!(
            view.party().iter().map(|p| p.account_id).collect::<Vec<_>>(),
            vec![106_448_300, 123_762_552, 1_000_000_222]
        );
        // Ours is kept whatever team the game has us on while it loads.
        let loading = MemoryView {
            match_players: vec![at(106_448_300, 1, 0, 0, true), at(1_855_716_403, 1, 0, 0, false)],
            ..MemoryView::default()
        };
        assert_eq!(
            loading.party().iter().map(|p| p.account_id).collect::<Vec<_>>(),
            vec![106_448_300]
        );
    }

    /// Since the City Never Sleeps update the hideout seats us at slot 1, so
    /// it is told from a match by the console.
    #[test]
    fn the_hideout_after_the_patch_is_told_by_the_console() {
        let mut view = MemoryView {
            match_players: vec![seated(106_448_300, 2, 1, true)],
            ..MemoryView::default()
        };
        assert!(view.in_hideout(), "alone at slot 1, no match begun");
        view.match_players = vec![
            seated(1_161_088_555, 2, 1, false),
            seated(106_448_300, 2, 2, true),
        ];
        assert!(view.in_hideout(), "a party, no match begun");
        view.match_started = Some(MatchEnd {
            lobby_id: 1,
            match_id: 108_639_637,
        });
        assert!(!view.in_hideout(), "the console named a match: it is one, however few are read");
        view.match_started = None;
        view.match_players = (0..12u32)
            .map(|i| seated(1000 + i, 2 + u8::try_from(i / 6).unwrap(), 1 + u8::try_from(i).unwrap(), i == 3))
            .collect();
        assert!(!view.in_hideout(), "twelve seats are never a party");
        view.match_players = vec![seated(1_161_088_555, 2, 1, false)];
        assert!(!view.in_hideout(), "someone else's lobby is still not ours");
    }

    #[test]
    fn an_ended_match_carries_our_player_as_last_seen() {
        let us = MatchPlayer {
            account_id: 106_448_300,
            name: "Player".to_owned(),
            team: 1,
            slot: 3,
            hero_id: 7,
            level: 22,
            net_worth: 48_000,
            kills: 6,
            deaths: 1,
            assists: 11,
            rank_badge: None,
            lane: None,
            entity_index: None,
            game_time: None,
            is_us: true,
            ult: None,
            hero_damage: None,
            own: None,
            statue_buffs: None,
            health: None,
            hero_build: None,
        };
        let end = MatchEnd {
            lobby_id: 1,
            match_id: 105_292_189,
        };
        let row = ended_match(end, Some(&us), 1_789_245_816, Some(106_448_300), Some((4, 1)));
        assert_eq!(
            row.account_id,
            Some(106_448_300),
            "the row names its account"
        );
        assert_eq!(
            (
                row.match_id,
                row.hero_id,
                row.kills,
                row.deaths,
                row.assists
            ),
            (105_292_189, 7, 6, 1, 11)
        );
        assert_eq!(row.won, None);
        assert_eq!(row.modes, Some((4, 1)), "the row carries the lobby's modes");
        let bare = ended_match(end, None, 1, None, None);
        assert_eq!((bare.match_id, bare.hero_id), (105_292_189, 0));
        assert_eq!(bare.modes, None);
    }

    #[test]
    fn only_a_read_playing_the_match_stands_in_for_us_at_its_end() {
        // A match: twelve seated, ours on team 2 slot 3, the rules in progress.
        let mut lobby: Vec<MatchPlayer> = (1..=12_u8)
            .map(|slot| seated(u32::from(slot), if slot <= 6 { 2 } else { 3 }, slot, false))
            .collect();
        lobby[2].is_us = true;
        let read = playing_now(true, &lobby, None, Some(500), Some(STATE_IN_PROGRESS)).expect("playing");
        assert_eq!((read.0, read.1.slot), (500, 3), "named by the rules object");
        let console = playing_now(true, &lobby, Some(501), Some(500), Some(STATE_IN_PROGRESS)).expect("playing");
        assert_eq!(console.0, 501, "the console's name comes first");
        assert_eq!(playing_now(true, &lobby, Some(501), None, None).map(|r| r.0), Some(501));
        // Not seated, not named, or read past the end: no read.
        assert_eq!(playing_now(false, &lobby, Some(501), Some(500), Some(STATE_IN_PROGRESS)), None);
        assert_eq!(playing_now(true, &lobby, None, None, Some(STATE_IN_PROGRESS)), None);
        assert_eq!(playing_now(true, &lobby, None, Some(500), None), None, "the rules' old name, no rules now");
        assert_eq!(playing_now(true, &lobby, Some(501), Some(500), Some(8)), None, "the end screen");
        let mut watching = lobby.clone();
        watching[2] = seated(3, SPECTATORS, 0, true);
        assert_eq!(playing_now(true, &watching, Some(501), None, Some(STATE_IN_PROGRESS)), None);

        let played = Some((500, lobby[2].clone()));
        assert_eq!(played_for(played.as_ref(), 500).map(|us| us.slot), Some(3));
        assert_eq!(played_for(played.as_ref(), 600), None, "another match");
        assert_eq!(played_for(None, 500), None);
    }

    #[test]
    fn a_watched_match_after_the_hideout_is_not_listed() {
        // Logged 18 Dec 2026: the hideout seats us at team 2 slot 1 with our
        // hero (build 25611908), then a watched match reads to its end with
        // us in no seat. The hideout read is not a read playing the match.
        let hideout = vec![seated(892_150_590, 2, 1, true)];
        let hideout_seated = seated_in_match(&hideout, false, false);
        assert!(!hideout_seated, "the hideout is not a match seat");
        assert_eq!(playing_now(hideout_seated, &hideout, None, None, None), None);
        let end = GameEnd { match_id: 156_476_752, winner: 3 };
        assert_eq!(ended_by_game(end, played_for(None, end.match_id), 1, None, None), None);
        // A read playing an earlier match does not stand in for this one.
        let earlier = Some((156_302_718, seated(892_150_590, 2, 4, true)));
        assert_eq!(ended_by_game(end, played_for(earlier.as_ref(), end.match_id), 1, None, None), None);
        // A read playing this match does.
        let this = Some((156_476_752, seated(892_150_590, 2, 4, true)));
        let row = ended_by_game(end, played_for(this.as_ref(), end.match_id), 1, None, None).expect("played");
        assert_eq!((row.match_id, row.won), (156_476_752, Some(false)));
    }

    #[test]
    fn the_newest_match_end_is_the_highest_id() {
        let ends = [
            MatchEnd {
                lobby_id: 1,
                match_id: 10,
            },
            MatchEnd {
                lobby_id: 2,
                match_id: 30,
            },
            MatchEnd {
                lobby_id: 3,
                match_id: 20,
            },
        ];
        assert_eq!(newest_end(&ends).map(|e| e.match_id), Some(30));
        assert_eq!(newest_end(&[]), None);
    }

    /// The `kingme` case: our object gone, the party member's still there.
    #[test]
    fn our_player_is_held_while_the_lobby_stays() {
        let us = seated(106_448_300, 2, 0, true);
        let other_player = seated(1_000_000_222, 2, 0, false);
        let previous = [106_448_300, 1_000_000_222];
        assert_eq!(
            hold_us(std::slice::from_ref(&other_player), Some(&us), &previous).map(|p| p.account_id),
            Some(106_448_300)
        );
        assert_eq!(
            hold_us(std::slice::from_ref(&other_player), None, &previous),
            None,
            "nothing to hold"
        );
        assert_eq!(
            hold_us(&[], Some(&us), &previous),
            None,
            "an empty read is not a lobby"
        );
        assert_eq!(
            hold_us(&[other_player.clone(), us.clone()], Some(&us), &previous),
            None,
            "we are there"
        );
        assert_eq!(
            hold_us(&[seated(9, 2, 0, false)], Some(&us), &previous),
            None,
            "a new face is a new lobby"
        );
        assert_eq!(hold_us(&[other_player], Some(&us), &[]), None, "no lobby before");
    }

    /// As logged 23 Nov 2026: alone in the hideout at team 2 slot 1 with a
    /// watcher's object on the spectators' team, then our object gone as the
    /// player joined a friend's party hideout, the watcher's still reading.
    #[test]
    fn a_watcher_alone_is_not_the_hideout_staying() {
        let us = seated(106_448_300, 2, 1, true);
        let watcher = seated(1_000_000_333, SPECTATORS, 0, false);
        let previous = [1_000_000_333, 106_448_300];
        let left = std::slice::from_ref(&watcher);
        assert!(hideout_left(left, Some(&us), &previous, true));
        // the old rule held our last read here, which is what hid the party
        assert_eq!(hold_us(left, Some(&us), &previous).map(|p| p.account_id), Some(106_448_300));

        assert!(!hideout_left(left, Some(&us), &previous, false), "not in a match");
        assert!(!hideout_left(&[], Some(&us), &previous, true), "an empty read empties the lobby by itself");
        assert!(!hideout_left(left, None, &previous, true), "we were never read");
        assert!(!hideout_left(left, Some(&us), &[1_000_000_333], true), "we were not in the last read: said once");
        assert!(!hideout_left(&[watcher.clone(), us.clone()], Some(&us), &previous, true), "we are there");
        // the `kingme` case keeps its hold: a party member's object stays
        let friend = seated(1_000_000_222, 2, 4, false);
        assert!(!hideout_left(&[watcher.clone(), friend], Some(&us), &previous, true));
        // a loading match: everyone on the spectators' team, more than a party
        let loading: Vec<MatchPlayer> = (1..=11).map(|n| seated(n, SPECTATORS, 0, false)).collect();
        assert!(!hideout_left(&loading, Some(&us), &previous, true));
    }

    #[test]
    fn a_sweep_looks_past_watchers() {
        let us = seated(106_448_300, 2, 1, true);
        let watcher = seated(1_000_000_333, SPECTATORS, 0, false);
        assert_eq!(sought(&[]), 0);
        assert_eq!(sought(std::slice::from_ref(&watcher)), 0);
        assert_eq!(sought(&[watcher.clone(), us]), 1);
        // spectating a match ourselves, or a match still loading us in
        let us_watching = seated(106_448_300, SPECTATORS, 0, true);
        assert_eq!(sought(&[us_watching, watcher.clone()]), 1);
        assert_eq!(sought(&[watcher, seated(9, 3, 7, false)]), 1);
        // with only a watcher read the sweeps go on, as with nobody read
        assert!(seating_sweeps(Some(Duration::from_secs(5)), 0, false));
        assert!(!seating_sweeps(Some(Duration::from_secs(5)), 1, false));
    }

    /// Twelve players read, then only our own object (team 3 slot 11) for
    /// ten minutes with the console line gone, while the rules object reads
    /// 7, in progress. That lone read is still a seated match, not the
    /// hideout, so the other eleven are looked for.
    #[test]
    fn a_match_whose_other_players_stopped_reading_is_still_a_match() {
        let lone = vec![seated(1_161_088_555, 3, 11, true)];
        let running = match_running(Some(STATE_IN_PROGRESS), Some(109_106_618), Some(109_089_347));
        assert!(running, "rules in progress, the named match not ended");
        let mut view = MemoryView {
            match_players: lone.clone(),
            match_running: running,
            ..MemoryView::default()
        };
        assert!(!view.in_hideout(), "mid match with only our object read is not the hideout");
        assert!(
            seated_in_match(&lone, false, running),
            "seated, so the players missing from the lobby are looked for"
        );
        assert!(short_pass_wanted(seated_in_match(&lone, false, running), missing_seats(&lone), 0));
        // The match over (state 8, then 11 after the end line): the same lone
        // read is the hideout again.
        view.match_running = match_running(Some(8), Some(109_106_618), Some(109_106_618));
        assert!(!view.match_running);
        assert!(view.in_hideout());
    }

    /// Back in the hideout after a match, with the party (ours at slot 3, a
    /// friend at slot 4) and one object the match left behind (level 37),
    /// the end line read. This is not a seated match, so it asks for no
    /// passes to find nine missing seats.
    #[test]
    fn the_hideout_after_a_match_asks_for_no_passes() {
        let mut leftover = seated(76_346_822, 2, 6, false);
        leftover.level = 37;
        let hideout = vec![
            seated(1_161_088_555, 2, 3, true),
            seated(123_762_552, 2, 4, false),
            leftover,
        ];
        let running = match_running(Some(11), None, Some(110_560_287));
        assert!(!seated_in_match(&hideout, false, running), "not seated in a match");
        let view = MemoryView {
            match_players: hideout,
            match_running: running,
            ..MemoryView::default()
        };
        assert!(view.in_hideout());
    }

    /// A match laid out in made-up memory: twelve player objects on the heap,
    /// ours inside a piece the pass kept for the history beside it. The bytes
    /// prove the reader's logic only, not where the game puts its objects.
    #[test]
    fn a_kept_piece_holding_our_object_does_not_lose_the_other_eleven() {
        const BASE: usize = 0x2_0000_0000;
        const GAP: usize = 0x3000;
        let us = 1_161_088_555_u32;
        let mut heap = vec![0_u8; GAP * 14];
        fn put(heap: &mut [u8], at: usize, bytes: &[u8]) {
            heap[at..at + bytes.len()].copy_from_slice(bytes);
        }
        for seat in 1..=12_u8 {
            let account = if seat == 11 { us } else { 1000 + u32::from(seat) };
            let team = if seat <= 6 { 2 } else { 3 };
            put(&mut heap, usize::from(seat) * GAP, &players::test_object(account, "P", team, seat, 7, 70));
        }
        let read = |heap: &[u8], addr: usize, buf: &mut [u8]| -> usize {
            let Some(at) = addr.checked_sub(BASE) else { return 0 };
            let Some(src) = heap.get(at..at + buf.len()) else { return 0 };
            buf.copy_from_slice(src);
            buf.len()
        };

        // The full pass: every object, at its address in the game.
        let pass: Vec<(usize, MatchPlayer)> = players::find_players(&heap, Offsets::CURRENT, us)
            .into_iter()
            .map(|(at, p)| (BASE + at, p))
            .collect();
        assert_eq!(pass.len(), 12);
        let spots: Vec<usize> = pass.iter().map(|(at, _)| *at).collect();

        // 20 s on: the kept piece is read again, and holds our object alone.
        let piece = 11 * GAP - 0x800..12 * GAP;
        let in_pieces: Vec<(usize, MatchPlayer)> =
            players::find_players(&heap[piece.clone()], Offsets::CURRENT, us)
                .into_iter()
                .map(|(at, p)| (BASE + piece.start + at, p))
                .collect();
        assert_eq!(
            in_pieces.iter().map(|(_, p)| p.account_id).collect::<Vec<_>>(),
            [us],
            "the piece holds ours alone: before the fix this was the whole read"
        );
        let read_now =
            players_between_passes(|a, b| read(&heap, a, b), &spots, in_pieces.clone(), Some(us));
        assert_eq!(read_now.len(), 12, "all twelve read, ours once although found both ways");
        assert_eq!(players::merge_players(read_now.iter().map(|(_, p)| p.clone()).collect()).len(), 12);
        // The spots carry on to the next read, all twelve.
        let next: Vec<usize> = read_now.iter().map(|(at, _)| *at).collect();
        assert_eq!(next.len(), 12);

        // The game moves on: an enemy levels up, and one object is freed.
        let mut later = heap.clone();
        // The level is the first field the player data block holds after
        // its header, 0x08 in.
        let level = 8 * GAP + Offsets::CURRENT.player_data + 0x08;
        later[level..level + 4].copy_from_slice(&15_u32.to_le_bytes());
        later[3 * GAP..4 * GAP].fill(0);
        // And a player the pass did not find turns up in the kept piece,
        // after our object.
        put(&mut later, 11 * GAP + 0xE00, &players::test_object(2000, "Late", 2, 3, 9, 70));
        let piece_later: Vec<(usize, MatchPlayer)> =
            players::find_players(&later[piece.clone()], Offsets::CURRENT, us)
                .into_iter()
                .map(|(at, p)| (BASE + piece.start + at, p))
                .collect();
        let read_later = players_between_passes(|a, b| read(&later, a, b), &next, piece_later, Some(us));
        let accounts: Vec<u32> = read_later.iter().map(|(_, p)| p.account_id).collect();
        assert_eq!(read_later.len(), 12, "eleven spots still read, and the newcomer");
        assert!(!accounts.contains(&1003), "a freed object is dropped");
        assert!(accounts.contains(&2000), "a player in a kept piece joins");
        assert_eq!(read_later.iter().find(|(_, p)| p.account_id == 1008).map(|(_, p)| p.level), Some(15));

        // Without our account nothing is read.
        assert!(players_between_passes(|a, b| read(&heap, a, b), &spots, Vec::new(), None).is_empty());
    }

    /// A match loading: twelve seats before the console names it or the
    /// rules object is found. A match all along.
    #[test]
    fn a_loading_match_is_seated_before_anything_names_it() {
        let lobby: Vec<MatchPlayer> = (1..=12u8)
            .map(|slot| seated(1000 + u32::from(slot), if slot <= 6 { 2 } else { 3 }, slot, slot == 4))
            .collect();
        assert!(seated_in_match(&lobby, false, false));
        assert!(!match_running(None, None, None));
        // A rules object in progress for a match no console line named (a
        // replay) is not a match being played.
        assert!(!match_running(Some(STATE_IN_PROGRESS), None, None));
    }

    /// The records found by a pass, read again through the same read the
    /// game's memory takes: a minute's tick on the live record shows; a
    /// record freed and overwritten drops out. The heap is made up, so this
    /// proves the reading only.
    #[test]
    fn friend_records_are_read_again_and_only_a_ticking_one_is_live() {
        use std::cell::RefCell;
        const BASE: usize = 0x5_0000_0000;
        let heap = RefCell::new(vec![0_u8; 0x3000]);
        let put = |at: usize, bytes: &[u8]| heap.borrow_mut()[at..at + bytes.len()].copy_from_slice(bytes);
        let record = |account: u32, text_at: usize| {
            let mut b = vec![0_u8; friends_presence::RECORD_BYTES];
            b[0..4].copy_from_slice(&account.to_le_bytes());
            b[4..8].copy_from_slice(&0x0110_0001_u32.to_le_bytes());
            b[8..12].copy_from_slice(&3_u32.to_le_bytes());
            b[0x10..0x18].copy_from_slice(&((BASE + 0x2800) as u64).to_le_bytes());
            b[0x20..0x28].copy_from_slice(&(text_at as u64).to_le_bytes());
            b
        };
        // The live record at 0x100, a freed copy of another friend's at 0x200.
        put(0x100, &record(104_859_703, BASE + 0x1000));
        put(0x200, &record(1_000_000_222, BASE + 0x1100));
        put(0x1000, b"Deadlock: Wraith (20 min) ");
        put(0x1100, b"Deadlock: Rem (14 min) ");
        // The last text sits at a page's end with nothing readable after it.
        let read = |at: usize, buf: &mut [u8]| {
            let h = heap.borrow();
            let Some(off) = at.checked_sub(BASE) else { return 0 };
            if off >= h.len() || off + buf.len() > h.len() {
                return 0;
            }
            buf.copy_from_slice(&h[off..off + buf.len()]);
            buf.len()
        };
        let spots = [BASE + 0x100, BASE + 0x200];
        let mut tracker = friends_presence::Tracker::default();
        let t0 = Instant::now();
        read_friend_records(read, &spots, &mut tracker, t0, 5000);
        assert!(tracker.live(t0).is_empty(), "a first read proves nothing");
        put(0x1000, b"Deadlock: Wraith (21 min) ");
        // The copy's memory is reused for something else.
        put(0x200, &[0xAA; 8]);
        read_friend_records(read, &spots, &mut tracker, t0 + Duration::from_secs(60), 5060);
        let live = tracker.live(t0 + Duration::from_secs(60));
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].account_id, 104_859_703);
        assert_eq!(live[0].presence.minutes, Some(21));
        assert_eq!(tracker.spots(), vec![BASE + 0x100], "the overwritten record is dropped");
        // A text in the heap's last bytes, where a 64-byte read fails.
        let end = 0x3000 - 20;
        put(end, b"In a Party Hideout ");
        put(0x100, &record(104_859_703, BASE + end));
        read_friend_records(read, &spots[..1], &mut tracker, t0 + Duration::from_secs(80), 5080);
        let live = tracker.live(t0 + Duration::from_secs(80));
        assert_eq!(live[0].presence.state, "hideout");
    }

    /// READ-ONLY, against the running game: the full pass's record search and
    /// the quick re-read, as the worker runs them, four reads 25 s apart.
    /// Prints what it finds to the terminal running it, never to a log.
    /// `cargo test --release --lib live_friend_records -- --ignored --nocapture`
    #[test]
    #[ignore = "reads the running game"]
    fn live_friend_records() {
        let pid = game_pid("deadlock.exe").expect("the game is running");
        let game = GameProcess::open(pid).expect("opened read-only");
        let started = Instant::now();
        let mut spots = Vec::new();
        let mut buf = vec![0_u8; CHUNK];
        for region in game.private_regions() {
            let mut off = 0;
            while off < region.size {
                let want = CHUNK.min(region.size - off);
                let got = game.read(region.base + off, &mut buf[..want]);
                spots.extend(
                    friends_presence::find_records(&buf[..got], region.base + off)
                        .into_iter()
                        .map(|(at, _)| at),
                );
                if want <= OVERLAP || off + want >= region.size {
                    break;
                }
                off += want - OVERLAP;
            }
        }
        spots.sort_unstable();
        spots.dedup();
        println!("pass: {} friend records in {:?}", spots.len(), started.elapsed());
        let mut tracker = friends_presence::Tracker::default();
        for round in 0..4 {
            if round > 0 {
                thread::sleep(Duration::from_secs(25));
            }
            read_friend_records(|a, b| game.read(a, b), &spots, &mut tracker, Instant::now(), unix_now());
            let (followed, live) = tracker.counts(Instant::now());
            println!("read {round}: {followed} followed, {live} live records");
            for p in tracker.live(Instant::now()) {
                println!("  {} {:?}", p.account_id, p.presence);
            }
        }
    }
}

/// Reading on a slow PC (log 21, 26 Nov 2026): the rest follows what each
/// 64 MB took, and a pass asked for to find players is dropped once a sweep
/// has found them.
#[cfg(test)]
mod slow_pc_tests {
    use super::*;
    use crate::protocol::Speed;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    #[test]
    fn a_slow_read_rests_in_proportion_and_a_quick_one_as_before() {
        // A mid-range PC: a sweep's 64 MB in 20 to 26 ms (the recorded
        // seatings), a pass's in 70 ms, keep the fixed rests they always had.
        assert_eq!(rest_after(SWEEP_PAUSE, MS(19), Speed::Balanced), SWEEP_PAUSE);
        assert_eq!(rest_after(SWEEP_PAUSE, MS(26), Speed::Balanced), SWEEP_PAUSE);
        assert_eq!(rest_after(pass_rest_fixed(Speed::Balanced), MS(70), Speed::Balanced), THROTTLE_PAUSE);
        assert_eq!(rest_after(pass_rest_fixed(Speed::Slow), MS(70), Speed::Slow), THROTTLE_PAUSE * 2);
        // Log 21's PC: about 300 ms a block. Balanced rests a third of it, so
        // the reader takes three quarters of a core, Slow all of it, half.
        assert_eq!(rest_after(SWEEP_PAUSE, MS(300), Speed::Balanced), MS(100));
        assert_eq!(rest_after(SWEEP_PAUSE, MS(300), Speed::Slow), MS(300));
        assert_eq!(rest_after(pass_rest_fixed(Speed::Balanced), MS(270), Speed::Balanced), MS(90));
        // Fast keeps the fixed rest alone: none in a pass, the sweep's 10 ms.
        assert_eq!(rest_after(pass_rest_fixed(Speed::Fast), MS(300), Speed::Fast), Duration::ZERO);
        assert_eq!(rest_after(SWEEP_PAUSE, MS(300), Speed::Fast), SWEEP_PAUSE);
        for work in [1, 20, 100, 300, 2000] {
            let (w, r) = (MS(work), rest_after(SWEEP_PAUSE, MS(work), Speed::Balanced));
            assert!(w.as_secs_f64() / (w + r).as_secs_f64() <= 0.75 + 1e-6, "{work} ms busy over three quarters");
        }
    }

    /// The real sweep over a read that takes 5 ms a 4 MB piece, 80 ms a block:
    /// the rest is told what each block took.
    #[test]
    fn the_sweep_tells_the_rest_how_long_each_block_took() {
        let regions = [Region { base: 0x4000_0000_0000, size: 192 << 20 }];
        let read = |_addr: usize, buf: &mut [u8]| -> usize {
            thread::sleep(MS(5));
            buf.len()
        };
        let mut works = Vec::new();
        let mut found = Vec::new();
        let started = Instant::now();
        sweep_players(read, &regions, 7, |work| { works.push(work); true }, &mut found);
        let whole = started.elapsed();
        assert!(works.len() >= 2, "{works:?}");
        for w in &works {
            // 16 pieces of 5 ms each make a block, so never under 80 ms less
            // the timer's grain. No upper limit on one block: a sleep runs
            // long on a busy PC (533 ms measured with ten cores taken), and
            // a limit in wall time failed the release for it.
            assert!(*w >= MS(75), "block took {w:?}");
            assert!(rest_after(SWEEP_PAUSE, *w, Speed::Balanced) >= MS(25), "{w:?}");
        }
        // What the blocks are said to have taken is time the sweep spent:
        // together never more than the whole sweep.
        assert!(works.iter().sum::<Duration>() <= whole, "{works:?} in {whole:?}");
    }

    #[test]
    fn a_players_pass_is_dropped_once_a_sweep_reads_them() {
        // Log 21: the sweep at 18:42:17 read our player in the sandbox, every
        // seat there is; the pass asked for before it was not needed.
        assert!(!players_pass_still_wanted(true, false, true, true, 0));
        // Not dropped: a seat still unread, our player not read, nothing
        // swept this turn (the queue popping with the hideout party still
        // read), or a pass owed for a game read while still starting.
        assert!(players_pass_still_wanted(true, false, true, true, 3), "seats unread");
        assert!(players_pass_still_wanted(true, false, true, false, 0), "our player not read");
        assert!(players_pass_still_wanted(true, false, false, true, 0), "no sweep this turn");
        assert!(players_pass_still_wanted(true, true, true, true, 0), "the history still owed");
        assert!(!players_pass_still_wanted(false, true, false, false, 5), "nothing asked");
    }

    #[test]
    fn a_quick_look_sends_a_kill_and_nothing_else() {
        let mut us = super::tests::seated(1, 2, 0, true);
        us.ult = Some(players::Ult { trained: true, start_ms: 100_000, end_ms: 190_000 });
        us.hero_damage = Some(5_000);
        let foe = super::tests::seated(9, 3, 0, false);
        let published = vec![us.clone(), foe.clone()];
        // Damage and souls moved, nobody died: nothing to send.
        let mut quiet = us.clone();
        quiet.hero_damage = Some(5_400);
        quiet.net_worth = 300;
        assert_eq!(quick_counters(&published, &[(10, quiet), (20, foe.clone())]), None);
        // Our kill, and the enemy's death: sent, with our damage now.
        let mut killed = us.clone();
        killed.kills = 1;
        killed.hero_damage = Some(5_900);
        let mut died = foe.clone();
        died.deaths = 1;
        let sent = quick_counters(&published, &[(10, killed), (20, died)]).expect("a kill is sent");
        assert_eq!((sent[0].kills, sent[0].hero_damage, sent[1].deaths), (1, Some(5_900), 1));
        // A cast of our ultimate on its own is sent.
        let mut cast = us.clone();
        cast.ult = Some(players::Ult { trained: true, start_ms: 200_000, end_ms: 290_000 });
        assert!(quick_counters(&published, &[(10, cast)]).is_some());
    }

    #[test]
    fn a_quick_look_never_lays_on_a_misread() {
        let mut us = super::tests::seated(1, 2, 0, true);
        us.kills = 4;
        let published = vec![us.clone()];
        // Fewer kills than published: a freed object or a reused seat.
        let mut fewer = us.clone();
        fewer.kills = 0;
        fewer.deaths = 3;
        assert_eq!(quick_counters(&published, &[(10, fewer)]), None);
        // Another hero in the seat is another player.
        let mut other = us.clone();
        other.hero_id = 8;
        other.kills = 9;
        assert_eq!(quick_counters(&published, &[(10, other)]), None);
    }

    #[test]
    fn quick_looks_only_in_a_match_with_us_read() {
        assert!(quick_looks_wanted(true, true, true, 12));
        assert!(!quick_looks_wanted(false, true, true, 12), "the end screen");
        assert!(!quick_looks_wanted(true, false, true, 12), "not seated");
        assert!(!quick_looks_wanted(true, true, false, 12), "our player not read");
        assert!(!quick_looks_wanted(true, true, true, 0), "no spots");
        assert!(QUICK_EVERY < PLAYERS_EVERY);
    }
}
