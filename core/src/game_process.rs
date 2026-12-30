//! Telling the game apart in the process list.
//!
//! Windows names a process after its program, so `deadlock.exe` is enough.
//! On Linux the name the kernel keeps is the main thread's: Source 2 names
//! its threads, and Wine hands a thread's name on to Linux, so under Proton
//! the game need not be called `deadlock.exe` at all. On Linux the program
//! Proton started (`Z:\...\deadlock.exe`, the first argument) counts too.
//! The list holds processes only, never their threads (see [`crate::procs`]):
//! a list with threads would match a different one of the game's threads on
//! each look, and the reader would open the game afresh every few seconds.

use crate::procs::{self, Proc};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Whether `process` is the program `exe`.
pub fn is(process: &Proc, exe: &str) -> bool {
    process.name.eq_ignore_ascii_case(exe) || process.program.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(exe))
}

/// Whether any of `exes` is running: one look at the list. When the system
/// gives no list (out of memory), the last answer for the same `exes`
/// stands, so a refused look never reads as the game closing.
pub fn any_running(exes: &[&str]) -> bool {
    static LAST: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());
    let key = exes.join("|").to_ascii_lowercase();
    let listed = procs::try_list().map(|list| list.iter().any(|p| exes.iter().any(|exe| is(p, exe))));
    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    let known = last.iter().find(|(k, _)| *k == key).map(|(_, running)| *running);
    let answer = held(listed, known);
    if listed.is_none() {
        refused();
    } else if let Some(slot) = last.iter_mut().find(|(k, _)| *k == key) {
        slot.1 = answer;
    } else {
        last.push((key, answer));
    }
    answer
}

/// The answer from a look that gave `listed` (None when no list came) after
/// the last answer `known`: a missing list keeps the last answer, and false
/// when there was none.
fn held(listed: Option<bool>, known: Option<bool>) -> bool {
    listed.or(known).unwrap_or(false)
}

/// Logs a refused process list, at most once a minute.
fn refused() {
    static LOGGED: Mutex<Option<Instant>> = Mutex::new(None);
    let mut at = LOGGED.lock().unwrap_or_else(PoisonError::into_inner);
    if at.is_none_or(|at| at.elapsed() >= Duration::from_secs(60)) {
        *at = Some(Instant::now());
        tracing::warn!("Processes: the system gave no process list (low on memory?), keeping the last answer");
    }
}

/// Processes that look like the game but did not match, as "name (program)"
/// with no paths, for the log when the game is not found.
pub fn lookalikes(list: &[Proc]) -> Vec<String> {
    let looks = |s: &str| {
        let s = s.to_ascii_lowercase();
        s.contains("deadlock") || s.contains("project8")
    };
    list.iter()
        .filter(|p| looks(&p.name) || p.program.as_deref().is_some_and(looks))
        .map(|p| format!("{} ({})", p.name, p.program.as_deref().unwrap_or("")))
        .take(8)
        .collect()
}

/// How long one look at the process list answers for. Each look walks
/// every process on the PC, and the callers between them ask about twice a
/// second while the game is closed. Unshared, those looks cost about 2.7% of
/// a core with the game not running.
const PID_FRESH_FOR: Duration = Duration::from_secs(2);
static PID_SEEN: Mutex<Option<(Instant, String, Option<u32>)>> = Mutex::new(None);

/// The running game's process id, when it is running: one look at the
/// process list shared by every caller for `PID_FRESH_FOR`.
pub fn game_pid(exe: &str) -> Option<u32> {
    let mut seen = PID_SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((at, name, pid)) = seen.as_ref()
        && at.elapsed() < PID_FRESH_FOR
        && name.eq_ignore_ascii_case(exe)
    {
        return *pid;
    }
    // No list: the last answer stands and is not refreshed, so the next call
    // looks again.
    let Some(list) = procs::try_list() else {
        refused();
        return seen.as_ref().filter(|(_, name, _)| name.eq_ignore_ascii_case(exe)).and_then(|(_, _, pid)| *pid);
    };
    let pid = list.iter().find(|p| is(p, exe)).map(|p| p.pid);
    // Linux: log, once a run, anything that looks like the game but did not
    // match, so the log shows what the game is called on that PC.
    #[cfg(target_os = "linux")]
    if pid.is_none() {
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let like = lookalikes(&list);
        if !like.is_empty() && !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!("Game memory: no {exe} running, but these look like it: {}", like.join(", "));
        }
    }
    *seen = Some((Instant::now(), exe.to_owned(), pid));
    pid
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(name: &str, program: Option<&str>) -> Proc {
        Proc { pid: 1, parent: None, name: name.to_owned(), program: program.map(str::to_owned) }
    }

    #[test]
    fn the_game_by_its_name_or_by_the_program_proton_started() {
        let exe = "deadlock.exe";
        assert!(is(&proc("deadlock.exe", None), exe));
        assert!(is(&proc("Deadlock.exe", None), exe));
        // Linux: the main thread renamed itself, but the first argument still names the game
        assert!(is(&proc("MainThrd", Some("deadlock.exe")), exe));
        assert!(!is(&proc("MainThrd", Some("deadlock.exe.bak")), exe));
        assert!(!is(&proc("python3", Some("python3")), exe));
    }

    #[test]
    fn lookalikes_name_what_might_be_the_game() {
        let list = [proc("MainThrd", Some("Deadlock.exe")), proc("steam", Some("steam")), proc("project8.exe", None)];
        assert_eq!(lookalikes(&list), vec!["MainThrd (Deadlock.exe)".to_owned(), "project8.exe ()".to_owned()]);
    }

    #[test]
    fn a_look_with_no_list_keeps_the_last_answer() {
        assert!(held(None, Some(true)), "running before, and no list: still running");
        assert!(!held(None, Some(false)));
        assert!(!held(None, None), "never seen: not running");
        assert!(!held(Some(false), Some(true)), "a list that lacks it: it stopped");
        assert!(held(Some(true), Some(false)));
    }

    #[test]
    fn the_system_lists_at_least_this_process() {
        let list = procs::try_list().expect("a process list");
        assert!(list.iter().any(|p| p.pid == std::process::id()), "this test's own process is listed");
    }

    #[test]
    fn no_such_program_is_not_running() {
        assert_eq!(game_pid("no-such-game-here.exe"), None);
        assert!(!any_running(&["no-such-game-here.exe"]));
    }
}
