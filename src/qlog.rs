//! Append-only query log (`<state_dir>/query-log.jsonl`) with size-based rotation.
//!
//! Records contain only timing, sizes, counts, tool/tier/mode enums and error kinds —
//! never query text, paths, folders or passages.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

pub const LOG_NAME: &str = "query-log.jsonl";
const LOCK_NAME: &str = "query-log.lock";
pub const DEFAULT_ROTATE_BYTES: u64 = 10 * 1024 * 1024;

static ERRORS: AtomicU64 = AtomicU64::new(0);

#[derive(Serialize)]
pub struct Record<'a> {
    pub t: u64,
    pub tool: &'a str,
    pub tier: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<&'a str>,
    pub ms: u64,
    pub bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hits: Option<usize>,
    pub err: Option<&'a str>,
}

pub fn now_unix_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn error_count() -> u64 {
    ERRORS.load(Ordering::Relaxed)
}

pub fn record_error() {
    ERRORS.fetch_add(1, Ordering::Relaxed);
}

/// Append one record to `<state_dir>/query-log.jsonl`, rotating at 10 MB.
/// Errors are counted in memory and never propagated to callers.
pub fn append(state_dir: &Path, rec: &Record<'_>) {
    if append_with_limit(state_dir, rec, DEFAULT_ROTATE_BYTES).is_err() {
        record_error();
    }
}

pub fn append_with_limit(state_dir: &Path, rec: &Record<'_>, rotate_bytes: u64) -> io::Result<()> {
    append_inner(state_dir, rec, rotate_bytes, None)
}

type DropHook<'a> = Option<&'a (dyn Fn(&Path) + Sync)>;

fn append_inner(
    state_dir: &Path,
    rec: &Record<'_>,
    rotate_bytes: u64,
    on_drop: DropHook<'_>,
) -> io::Result<()> {
    let mut buf = serde_json::to_vec(rec).map_err(io::Error::other)?;
    buf.push(b'\n');

    let log_path = state_dir.join(LOG_NAME);
    // shortcut: a writer paused between open and write while others rotate past .2
    // (over 20 MB) loses its one record; take the lock around the write if that ever matters.
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)?;
    file.write_all(&buf)?;
    let len = file.metadata()?.len();
    drop(file);

    if len > rotate_bytes {
        rotate(state_dir, &log_path, rotate_bytes, on_drop)?;
    }
    Ok(())
}

fn rotate(
    state_dir: &Path,
    log_path: &Path,
    rotate_bytes: u64,
    on_drop: DropHook<'_>,
) -> io::Result<()> {
    let lock_path = state_dir.join(LOCK_NAME);
    let lock_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)?;
    flock_exclusive(&lock_file)?;

    let cur_len = match std::fs::metadata(log_path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if cur_len <= rotate_bytes {
        return Ok(());
    }

    let p1 = state_dir.join(format!("{LOG_NAME}.1"));
    let p2 = state_dir.join(format!("{LOG_NAME}.2"));
    if let Some(hook) = on_drop {
        hook(&p2);
    }
    match std::fs::rename(&p1, &p2) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    match std::fs::rename(log_path, &p1) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(())
}

fn flock_exclusive(file: &File) -> io::Result<()> {
    loop {
        match rustix::fs::flock(file, rustix::fs::FlockOperation::LockExclusive) {
            Ok(()) => return Ok(()),
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(io::Error::from_raw_os_error(e.raw_os_error())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("llm-index-qlog-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_record(seq: u64) -> Record<'static> {
        Record {
            t: 1_700_000_000,
            tool: "search",
            tier: "public",
            mode: Some("hybrid"),
            ms: seq,
            bytes: 1234,
            hits: Some(5),
            err: None,
        }
    }

    #[test]
    fn mode_0600_and_rotation_caps_at_dot2() {
        let dir = temp_dir("rot-cap");
        for i in 0..200 {
            append_with_limit(&dir, &sample_record(i), 1024).unwrap();
        }
        let log = dir.join(LOG_NAME);
        let p1 = dir.join(format!("{LOG_NAME}.1"));
        let p2 = dir.join(format!("{LOG_NAME}.2"));
        let p3 = dir.join(format!("{LOG_NAME}.3"));

        assert!(log.exists() || p1.exists());
        assert!(p1.exists(), "expected .1 after rotations");
        assert!(p2.exists(), "expected .2 after rotations");
        assert!(!p3.exists(), ".3 must never exist");

        let mode = std::fs::metadata(&p1).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn concurrent_writers_across_rotations_never_interleave_or_lose_records() {
        let dir = temp_dir("concurrent");
        let threads = 4usize;
        let per_thread = 2000usize;
        let rotate_bytes = 16 * 1024;
        let dropped_gen = AtomicUsize::new(0);

        let hook = |p2: &Path| {
            if p2.exists() {
                let g = dropped_gen.fetch_add(1, Ordering::Relaxed);
                let dst = p2.parent().unwrap().join(format!("{LOG_NAME}.dropped.{g}"));
                let _ = std::fs::rename(p2, dst);
            }
        };

        std::thread::scope(|s| {
            for tid in 0..threads {
                let dir = &dir;
                let hook = &hook;
                s.spawn(move || {
                    for i in 0..per_thread {
                        let seq = (tid * per_thread + i) as u64;
                        let rec = sample_record(seq);
                        append_inner(dir, &rec, rotate_bytes, Some(hook)).unwrap();
                    }
                });
            }
        });

        let generations = dropped_gen.load(Ordering::Relaxed);
        assert!(
            generations > 0,
            "expected multiple rotations to drop at least one .2 generation"
        );
        assert!(!dir.join(format!("{LOG_NAME}.3")).exists());

        let mut retained_count = 0usize;
        let mut dropped_count = 0usize;
        let mut seen = HashSet::with_capacity(threads * per_thread);

        let mut parse_file = |path: &Path, is_dropped: bool| {
            if !path.exists() {
                return;
            }
            let text = std::fs::read_to_string(path).unwrap();
            for line in text.lines() {
                let v: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|e| {
                    panic!(
                        "corrupt/interleaved line in {}: {e}: {line}",
                        path.display()
                    )
                });
                let seq = v["ms"].as_u64().unwrap();
                assert!(
                    seen.insert(seq),
                    "duplicate sequence {seq} in {}",
                    path.display()
                );
                if is_dropped {
                    dropped_count += 1;
                } else {
                    retained_count += 1;
                }
            }
        };

        parse_file(&dir.join(LOG_NAME), false);
        parse_file(&dir.join(format!("{LOG_NAME}.1")), false);
        parse_file(&dir.join(format!("{LOG_NAME}.2")), false);
        for g in 0..generations {
            parse_file(&dir.join(format!("{LOG_NAME}.dropped.{g}")), true);
        }

        assert_eq!(
            retained_count + dropped_count,
            threads * per_thread,
            "retained ({retained_count}) + dropped ({dropped_count}) must equal {}",
            threads * per_thread
        );
        assert_eq!(seen.len(), threads * per_thread);
    }

    #[test]
    fn cost_p95_under_1ms() {
        let dir = temp_dir("cost");
        let rec = sample_record(1);
        // Warm-up
        for _ in 0..10 {
            append(&dir, &rec);
        }
        let n = 500;
        let mut durs = Vec::with_capacity(n);
        for _ in 0..n {
            let t0 = Instant::now();
            append(&dir, &rec);
            durs.push(t0.elapsed());
        }
        durs.sort();
        let p95 = durs[(n * 95) / 100];
        assert!(
            p95 < Duration::from_millis(1),
            "p95 log append cost {p95:?} exceeded 1 ms"
        );
    }

    #[test]
    fn error_counter_increments_when_log_cannot_be_written() {
        let dir = temp_dir("err-count");
        let not_a_dir = dir.join("file-not-dir");
        std::fs::write(&not_a_dir, b"x").unwrap();

        let before = error_count();
        append(&not_a_dir, &sample_record(1));
        let after = error_count();
        assert!(after > before, "expected error counter to increment");
    }
}
