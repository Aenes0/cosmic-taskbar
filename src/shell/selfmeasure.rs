//! The shell measures itself: every 15 minutes (and once at the start) one `medicao` line with the
//! shell's and the compositor's memory (PSS), open files and threads, plus the lost-event and
//! restart counters, so a slow leak shows up in the log long before it shows up on screen.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::shell::supervisor::Stop;

/// How often the service writes a line (besides the one at the start).
pub const EVERY: Duration = Duration::from_secs(15 * 60);
/// How often the wait between two lines looks at the stop flag.
const SLICE: Duration = Duration::from_millis(250);
/// The compositor process the shell also measures.
const COMPOSITOR: &str = "cosmic-comp";

/// Events lost and service restarts, as the owner of those numbers last told us.
static LOST: AtomicU64 = AtomicU64::new(0);
static RESTARTS: AtomicU32 = AtomicU32::new(0);

/// Publishes the counters the next lines carry (called from wherever they are known).
pub fn set_counts(lost: u64, restarts: u32) {
    LOST.store(lost, Ordering::Relaxed);
    RESTARTS.store(restarts, Ordering::Relaxed);
}

/// The kB value of the first line that starts with `key` (e.g. "Pss:"), `None` if absent or not a number.
fn field(text: &str, key: &str) -> Option<u64> {
    let rest = text.lines().find_map(|l| l.strip_prefix(key))?;
    rest.split_whitespace().next()?.parse().ok()
}

/// The `Pss:` line of `/proc/<pid>/smaps_rollup`, in kB.
pub fn parse_pss_kb(smaps_rollup: &str) -> Option<u64> {
    field(smaps_rollup, "Pss:")
}

/// The `Threads:` line of `/proc/<pid>/status`.
pub fn parse_threads(status: &str) -> Option<u32> {
    u32::try_from(field(status, "Threads:")?).ok()
}

#[derive(Debug, PartialEq)]
pub struct Sample {
    pub pss_kb: u64,
    pub fds: u32,
    pub threads: u32,
}

/// Memory, open files and threads of `pid`; any unreadable source (the process left, or is not ours) → `None`.
pub fn sample(pid: u32) -> Option<Sample> {
    let pss_kb = parse_pss_kb(&fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?)?;
    let threads = parse_threads(&fs::read_to_string(format!("/proc/{pid}/status")).ok()?)?;
    let fds = u32::try_from(fs::read_dir(format!("/proc/{pid}/fd")).ok()?.count()).ok()?;
    Some(Sample {
        pss_kb,
        fds,
        threads,
    })
}

/// The `cosmic-comp` process of this user, if there is one.
pub fn compositor_pid() -> Option<u32> {
    let me = fs::metadata("/proc/self").ok()?.uid();
    fs::read_dir("/proc").ok()?.flatten().find_map(|entry| {
        let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
        let comm = fs::read_to_string(entry.path().join("comm")).ok()?;
        let mine = entry.metadata().ok()?.uid() == me;
        (mine && comm.trim_end() == COMPOSITOR).then_some(pid)
    })
}

/// `medicao shell_pss_kb=… … reinicios=…`; the `comp_` fields are `-` when the compositor was not found.
pub fn line(shell: &Sample, comp: Option<&Sample>, lost: u64, restarts: u32) -> String {
    let (cp, cf, ct) = match comp {
        Some(c) => (
            c.pss_kb.to_string(),
            c.fds.to_string(),
            c.threads.to_string(),
        ),
        None => ("-".to_owned(), "-".to_owned(), "-".to_owned()),
    };
    format!(
        "medicao shell_pss_kb={} shell_fds={} shell_threads={} comp_pss_kb={cp} comp_fds={cf} \
         comp_threads={ct} perdidos={lost} reinicios={restarts}",
        shell.pss_kb, shell.fds, shell.threads
    )
}

/// Supervised service: one line at the start and one every [`EVERY`] until a stop is requested.
pub fn service(stop: Stop) -> Result<(), String> {
    loop {
        match sample(std::process::id()) {
            Some(shell) => {
                let comp = compositor_pid().and_then(sample);
                tracing::info!(
                    "{}",
                    line(
                        &shell,
                        comp.as_ref(),
                        LOST.load(Ordering::Relaxed),
                        RESTARTS.load(Ordering::Relaxed)
                    )
                );
            }
            None => tracing::warn!("medicao: could not read /proc/self"),
        }
        let next = Instant::now() + EVERY;
        while Instant::now() < next {
            if stop.requested() {
                return Ok(());
            }
            std::thread::sleep(SLICE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pss_line_is_found() {
        assert_eq!(parse_pss_kb("Rss: 10 kB\nPss: 1234 kB\n"), Some(1234));
        assert_eq!(
            parse_threads("Name:\tx\nThreads:\t7\nVmRSS: 1 kB\n"),
            Some(7)
        );
    }

    #[test]
    fn a_file_without_it_is_none() {
        assert_eq!(parse_pss_kb("Rss: 10 kB\nShared_Clean: 4 kB\n"), None);
        assert_eq!(parse_pss_kb("Pss: lots kB\n"), None);
        assert_eq!(parse_threads("Name:\tx\n"), None);
    }

    #[test]
    fn the_line_has_every_field_and_dashes_without_compositor() {
        let shell = Sample {
            pss_kb: 1234,
            fds: 21,
            threads: 9,
        };
        assert_eq!(
            line(&shell, None, 3, 2),
            "medicao shell_pss_kb=1234 shell_fds=21 shell_threads=9 \
             comp_pss_kb=- comp_fds=- comp_threads=- perdidos=3 reinicios=2"
        );
        let comp = Sample {
            pss_kb: 99000,
            fds: 140,
            threads: 31,
        };
        assert_eq!(
            line(&shell, Some(&comp), 0, 0),
            "medicao shell_pss_kb=1234 shell_fds=21 shell_threads=9 \
             comp_pss_kb=99000 comp_fds=140 comp_threads=31 perdidos=0 reinicios=0"
        );
    }
}
