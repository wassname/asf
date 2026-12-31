//! The saved session list. Searches show it at once instead of waiting for a walk of every
//! store, and a one-shot background process rewrites it. -- PI/Claude

use crate::metadata::{cache_dir, write_private};
use crate::sessions::Row;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

/// How long a listing waits for new sessions before it shows the saved ones without them.
pub const WAIT: Duration = Duration::from_millis(300);

/// Every session, subagents included, newest first, and when the scan behind it began.
/// None means a full scan is needed: there is no list yet, or --fresh was given.
pub fn load() -> Option<(Vec<Row>, SystemTime)> {
    if std::env::var_os("ASF_FRESH").is_some() {
        return None;
    }
    let path = cache_dir().join("sessions.json");
    let began = path.metadata().ok()?.modified().ok()?;
    let rows = serde_json::from_slice(&std::fs::read(&path).ok()?)
        .expect("invalid asf session list; remove ~/.cache/asf/sessions.json to rebuild it");
    Some((rows, began))
}

/// The file is dated to when the scan began, so a session made during the scan still counts as new.
pub fn save(rows: &[Row], began: SystemTime) -> std::io::Result<()> {
    std::fs::create_dir_all(cache_dir())?;
    let temporary = cache_dir().join(format!("sessions.{}.tmp", std::process::id()));
    write_private(&temporary, &serde_json::to_vec(rows)?)?;
    std::fs::File::open(&temporary)?.set_modified(began)?;
    std::fs::rename(temporary, cache_dir().join("sessions.json"))
}

/// Many agents run asf at once, so only one background refresh runs at a time.
pub fn lock() -> Option<std::fs::File> {
    std::fs::create_dir_all(cache_dir()).ok()?;
    let file = std::fs::File::create(cache_dir().join("refresh.lock")).ok()?;
    let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    locked.then_some(file)
}

pub fn refresh_in_background() {
    let spawned = std::env::current_exe().and_then(|me| {
        Command::new(me)
            .args(["--refresh", "--background"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
    });
    if let Err(error) = spawned {
        eprintln!("asf: cannot refresh the session list: {error}");
    }
}
