//! `usage`: summarize MCP query log (`query-log.jsonl`, `.1`, `.2`) without opening any database.

use std::collections::BTreeMap;
use std::error::Error;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config;
use crate::qlog::{LOG_NAME, now_unix_s};

#[derive(Deserialize)]
struct LogEntry {
    t: u64,
    tool: String,
    tier: String,
    #[serde(default)]
    #[allow(dead_code)]
    mode: Option<String>,
    ms: u64,
    bytes: usize,
    #[serde(default)]
    #[allow(dead_code)]
    hits: Option<usize>,
    #[serde(default)]
    err: Option<String>,
}

#[derive(Serialize)]
pub struct UsageReport {
    pub days: u64,
    pub since: u64,
    pub now: u64,
    pub total_calls: usize,
    pub malformed_lines: usize,
    pub groups: Vec<GroupUsage>,
}

#[derive(Serialize)]
pub struct GroupUsage {
    pub tool: String,
    pub tier: String,
    pub calls: usize,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub median_bytes: usize,
    pub total_bytes: u64,
    pub errors: BTreeMap<String, usize>,
}

#[derive(Default)]
struct GroupAcc {
    ms: Vec<u64>,
    bytes: Vec<usize>,
    total_bytes: u64,
    errors: BTreeMap<String, usize>,
}

/// Resolve `state_dir` via `config::load` (never opening any database) and print usage stats.
pub fn run(config_path: &Path, days: u64, json_out: bool) -> Result<(), Box<dyn Error>> {
    let cfg = config::load(config_path)?;
    let report = aggregate(&cfg.state_dir, days, now_unix_s())?;
    let mut out = io::stdout().lock();
    if json_out {
        serde_json::to_writer_pretty(&mut out, &report)?;
        writeln!(out)?;
    } else {
        write_human(&mut out, &report)?;
    }
    Ok(())
}

/// Pure aggregation over `query-log.jsonl`, `.1`, and `.2` in `state_dir` for `t >= now - days * 86400`.
pub fn aggregate(state_dir: &Path, days: u64, now: u64) -> io::Result<UsageReport> {
    let since = now.saturating_sub(days.saturating_mul(86_400));
    let mut accs: BTreeMap<(String, String), GroupAcc> = BTreeMap::new();
    let mut total_calls = 0usize;
    let mut malformed_lines = 0usize;

    let files = [
        state_dir.join(format!("{LOG_NAME}.2")),
        state_dir.join(format!("{LOG_NAME}.1")),
        state_dir.join(LOG_NAME),
    ];

    // Open every generation before reading any, so a rotation mid-read cannot skip one.
    let mut opened = Vec::new();
    for path in files {
        match File::open(&path) {
            Ok(f) => opened.push(f),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    for file in opened {
        let reader = BufReader::new(file);
        // Split on raw bytes so a torn, non-UTF-8 line counts as malformed instead of aborting.
        for line in reader.split(b'\n') {
            let line = line?;
            if line.is_empty() {
                continue;
            }
            let Ok(entry) = serde_json::from_slice::<LogEntry>(&line) else {
                malformed_lines += 1;
                continue;
            };
            if entry.t < since {
                continue;
            }
            total_calls += 1;
            let acc = accs.entry((entry.tool, entry.tier)).or_default();
            acc.ms.push(entry.ms);
            acc.bytes.push(entry.bytes);
            acc.total_bytes += entry.bytes as u64;
            if let Some(kind) = entry.err {
                *acc.errors.entry(kind).or_insert(0) += 1;
            }
        }
    }

    let groups = accs
        .into_iter()
        .map(|((tool, tier), mut acc)| {
            acc.ms.sort_unstable();
            acc.bytes.sort_unstable();
            let calls = acc.ms.len();
            GroupUsage {
                tool,
                tier,
                calls,
                p50_ms: percentile_u64(&acc.ms, 50.0),
                p95_ms: percentile_u64(&acc.ms, 95.0),
                median_bytes: median_usize(&acc.bytes),
                total_bytes: acc.total_bytes,
                errors: acc.errors,
            }
        })
        .collect();

    Ok(UsageReport {
        days,
        since,
        now,
        total_calls,
        malformed_lines,
        groups,
    })
}

fn percentile_u64(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((p / 100.0) * (sorted.len() as f64)).ceil() as usize;
    sorted[idx.saturating_sub(1).min(sorted.len() - 1)]
}

fn median_usize(sorted: &[usize]) -> usize {
    if sorted.is_empty() {
        return 0;
    }
    sorted[sorted.len() / 2]
}

fn write_human(out: &mut dyn Write, report: &UsageReport) -> io::Result<()> {
    writeln!(
        out,
        "usage: last {} days ({} calls, {} malformed lines)",
        report.days, report.total_calls, report.malformed_lines
    )?;
    if report.groups.is_empty() {
        writeln!(out, "(no matching records)")?;
        return Ok(());
    }
    writeln!(
        out,
        "{:<8} {:<8} {:>6} {:>8} {:>8} {:>10} {:>12}  errors",
        "tool", "tier", "calls", "p50_ms", "p95_ms", "med_bytes", "total_bytes"
    )?;
    for g in &report.groups {
        let errs = if g.errors.is_empty() {
            "-".to_string()
        } else {
            g.errors
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        writeln!(
            out,
            "{:<8} {:<8} {:>6} {:>8} {:>8} {:>10} {:>12}  {}",
            g.tool, g.tier, g.calls, g.p50_ms, g.p95_ms, g.median_bytes, g.total_bytes, errs
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("llm-index-usage-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn aggregate_reads_rotations_skips_malformed_and_old_with_no_db() {
        let dir = temp_dir("fixture");
        let now = 1_700_000_000u64;
        let in_win = now - 100;
        let too_old = now - 31 * 86_400;

        // .2: one valid search/public, one too-old record
        std::fs::write(
            dir.join(format!("{LOG_NAME}.2")),
            format!(
                "{{\"t\":{in_win},\"tool\":\"search\",\"tier\":\"public\",\"mode\":\"words\",\"ms\":10,\"bytes\":100,\"hits\":2,\"err\":null}}\n\
                 {{\"t\":{too_old},\"tool\":\"search\",\"tier\":\"public\",\"mode\":\"words\",\"ms\":999,\"bytes\":999,\"hits\":1,\"err\":null}}\n"
            ),
        )
        .unwrap();

        // .1: one valid search/public, one malformed line
        std::fs::write(
            dir.join(format!("{LOG_NAME}.1")),
            format!(
                "{{\"t\":{in_win},\"tool\":\"search\",\"tier\":\"public\",\"mode\":\"hybrid\",\"ms\":20,\"bytes\":300,\"hits\":4,\"err\":null}}\n\
                 {{not valid json\n"
            ),
        )
        .unwrap();

        // A torn, non-UTF-8 line is malformed too, not fatal.
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(dir.join(format!("{LOG_NAME}.1")))
                .unwrap();
            f.write_all(b"\xff\xfe{\"t\n").unwrap();
        }

        // current: two more search/public (one arg err), plus one get/private (internal err)
        std::fs::write(
            dir.join(LOG_NAME),
            format!(
                "{{\"t\":{in_win},\"tool\":\"search\",\"tier\":\"public\",\"mode\":\"words\",\"ms\":30,\"bytes\":200,\"hits\":1,\"err\":null}}\n\
                 {{\"t\":{in_win},\"tool\":\"search\",\"tier\":\"public\",\"mode\":\"words\",\"ms\":40,\"bytes\":0,\"err\":\"arg\"}}\n\
                 {{\"t\":{in_win},\"tool\":\"get\",\"tier\":\"private\",\"ms\":15,\"bytes\":0,\"err\":\"internal\"}}\n"
            ),
        )
        .unwrap();

        // Ensure no database files exist.
        assert!(!dir.join("public.db").exists());
        assert!(!dir.join("private.db").exists());

        let report = aggregate(&dir, 30, now).unwrap();
        assert_eq!(report.days, 30);
        assert_eq!(report.now, now);
        assert_eq!(report.since, now - 30 * 86_400);
        assert_eq!(report.total_calls, 5);
        assert_eq!(report.malformed_lines, 2);
        assert_eq!(report.groups.len(), 2);

        // Groups sorted by (tool, tier): ("get", "private") then ("search", "public").
        let g0 = &report.groups[0];
        assert_eq!(g0.tool, "get");
        assert_eq!(g0.tier, "private");
        assert_eq!(g0.calls, 1);
        assert_eq!(g0.p50_ms, 15);
        assert_eq!(g0.p95_ms, 15);
        assert_eq!(g0.median_bytes, 0);
        assert_eq!(g0.total_bytes, 0);
        assert_eq!(g0.errors.get("internal"), Some(&1));

        let g1 = &report.groups[1];
        assert_eq!(g1.tool, "search");
        assert_eq!(g1.tier, "public");
        assert_eq!(g1.calls, 4);
        // ms sorted: [10, 20, 30, 40] -> p50 = idx ceil(2.0)-1 = 1 -> 20; p95 = idx ceil(3.8)-1 = 3 -> 40
        assert_eq!(g1.p50_ms, 20);
        assert_eq!(g1.p95_ms, 40);
        // bytes sorted: [0, 100, 200, 300] -> len/2 = 2 -> 200
        assert_eq!(g1.median_bytes, 200);
        assert_eq!(g1.total_bytes, 600);
        assert_eq!(g1.errors.get("arg"), Some(&1));

        // Still no database files created.
        assert!(!dir.join("public.db").exists());
        assert!(!dir.join("private.db").exists());
    }

    #[test]
    fn missing_log_files_count_as_empty() {
        let dir = temp_dir("empty");
        let report = aggregate(&dir, 30, 1_700_000_000).unwrap();
        assert_eq!(report.total_calls, 0);
        assert_eq!(report.malformed_lines, 0);
        assert!(report.groups.is_empty());
    }
}
