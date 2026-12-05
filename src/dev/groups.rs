//! The process groups `opngw dev` started (every component's command runs in a group of its own,
//! so a restart stops its whole tree). They are listed in `<state>/processes`; every stop kills
//! them, and a run after a crash (or `kill -9`) of an earlier one kills the groups it left.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;

/// The file of the started groups in the state directory.
pub(crate) const FILE: &str = "processes";

/// The groups of one run.
#[derive(Debug)]
pub(crate) struct Groups {
    file: PathBuf,
    set: Mutex<BTreeSet<u32>>,
}

impl Groups {
    pub(crate) fn new(state: &Path) -> Self {
        Self {
            file: state.join(FILE),
            set: Mutex::new(BTreeSet::new()),
        }
    }

    fn write(&self, set: &BTreeSet<u32>) {
        let text = set.iter().fold(String::new(), |mut out, p| {
            out.push_str(&p.to_string());
            out.push('\n');
            out
        });
        let _ = std::fs::write(&self.file, text);
    }

    pub(crate) fn add(&self, pgid: u32) {
        let mut set = self
            .set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set.insert(pgid);
        self.write(&set);
    }

    pub(crate) fn remove(&self, pgid: u32) {
        let mut set = self
            .set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set.remove(&pgid);
        self.write(&set);
    }

    /// Kills every group still listed (the last step of a stop).
    pub(crate) fn kill_all(&self) {
        let mut set = self
            .set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for pgid in set.iter() {
            kill_group(*pgid, "KILL");
        }
        set.clear();
        let _ = std::fs::remove_file(&self.file);
    }
}

/// Sends `signal` to a process group.
pub(crate) fn kill_group(pgid: u32, signal: &str) {
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args([format!("-{signal}"), format!("-{pgid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = signal;
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pgid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// The groups of `listed` that are orphaned trees: they still have members, and every member's
/// parent is `init` (1) or another member (their `opngw dev` is gone). A group whose number was
/// reused by anything else has a member with a living parent outside it and is left alone.
pub(crate) fn orphaned(listed: &BTreeSet<u32>, table: &str) -> Vec<u32> {
    let rows: Vec<(u32, u32, u32)> = table
        .lines()
        .filter_map(|line| {
            let mut f = line.split_whitespace().map(str::parse::<u32>);
            Some((f.next()?.ok()?, f.next()?.ok()?, f.next()?.ok()?))
        })
        .collect();
    listed
        .iter()
        .copied()
        .filter(|pgid| {
            let members: Vec<&(u32, u32, u32)> = rows.iter().filter(|r| r.2 == *pgid).collect();
            !members.is_empty()
                && members
                    .iter()
                    .all(|(_, ppid, _)| *ppid == 1 || members.iter().any(|(pid, _, _)| pid == ppid))
        })
        .collect()
}

/// Kills the orphaned groups an earlier run left (`<state>/processes`); returns how many.
pub(crate) fn reap(state: &Path) -> usize {
    let file = state.join(FILE);
    let Ok(text) = std::fs::read_to_string(&file) else {
        return 0;
    };
    let listed: BTreeSet<u32> = text.lines().filter_map(|l| l.trim().parse().ok()).collect();
    let mut killed = 0;
    #[cfg(not(unix))]
    let _ = &listed;
    #[cfg(unix)]
    if let Ok(out) = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid="])
        .stderr(Stdio::null())
        .output()
    {
        for pgid in orphaned(&listed, &String::from_utf8_lossy(&out.stdout)) {
            kill_group(pgid, "KILL");
            killed += 1;
        }
    }
    let _ = std::fs::remove_file(&file);
    killed
}
