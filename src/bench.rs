//! `bench`: public-tier search latency and ranking stability benchmark.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::mcp::{Core, FieldArg, ModeArg, SearchArgs};

#[derive(Deserialize)]
struct QueriesFile {
    query: Vec<QuerySpec>,
}

#[derive(Deserialize)]
struct QuerySpec {
    group: String,
    text: String,
}

#[derive(Clone, Copy)]
enum ModeKind {
    Words,
    Meaning,
    Hybrid,
}

impl ModeKind {
    const ALL: [Self; 3] = [Self::Words, Self::Meaning, Self::Hybrid];

    fn as_str(self) -> &'static str {
        match self {
            Self::Words => "words",
            Self::Meaning => "meaning",
            Self::Hybrid => "hybrid",
        }
    }

    fn to_arg(self) -> ModeArg {
        match self {
            Self::Words => ModeArg::Words,
            Self::Meaning => ModeArg::Meaning,
            Self::Hybrid => ModeArg::Hybrid,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct BenchReport {
    host: String,
    version: String,
    index: IndexCounts,
    results: Vec<BenchResult>,
    summary: BenchSummary,
}

#[derive(Serialize, Deserialize)]
struct IndexCounts {
    files: u64,
    chunks: u64,
}

#[derive(Serialize, Deserialize)]
struct BenchResult {
    group: String,
    query: String,
    mode: String,
    ms: f64,
    bytes: usize,
    hits: usize,
    top10: Vec<String>,
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    baseline: Option<BaselineResultDelta>,
}

#[derive(Serialize, Deserialize)]
struct BaselineResultDelta {
    delta_ms: f64,
    top10_identical: bool,
    overlap: usize,
}

#[derive(Serialize, Deserialize)]
struct BenchSummary {
    modes: BTreeMap<String, ModeSummary>,
    total: usize,
    errors: usize,
}

#[derive(Serialize, Deserialize)]
struct ModeSummary {
    count: usize,
    errors: usize,
    p50_ms: f64,
    p95_ms: f64,
    median_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    baseline_delta_p50_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    baseline_delta_p95_ms: Option<f64>,
}

/// Run the public-tier benchmark and write output to stdout/stderr.
pub fn run(
    config_path: &Path,
    queries_path: Option<&Path>,
    repeat: usize,
    json_out: bool,
    baseline_path: Option<&Path>,
    detail: bool,
) -> Result<(), Box<dyn Error>> {
    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr().lock();
    run_to_writers(
        config_path,
        queries_path,
        repeat,
        json_out,
        baseline_path,
        detail,
        &mut out,
        &mut err,
    )
}

#[allow(clippy::too_many_arguments)] // internal: CLI flags plus two writers
fn run_to_writers(
    config_path: &Path,
    queries_path: Option<&Path>,
    repeat: usize,
    json_out: bool,
    baseline_path: Option<&Path>,
    detail: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Box<dyn Error>> {
    if repeat == 0 {
        return Err("--repeat must be at least 1".into());
    }
    // The default set is embedded so an installed binary needs no repo checkout.
    let queries_raw = match queries_path {
        Some(p) => std::fs::read_to_string(p)?,
        None => include_str!("../bench/queries.toml").to_string(),
    };
    let queries: QueriesFile = toml::from_str(&queries_raw)?;
    if queries.query.is_empty() {
        return Err("queries file contains no [[query]] entries".into());
    }
    for q in &queries.query {
        if !matches!(
            q.group.as_str(),
            "identifier" | "phrase" | "question" | "path"
        ) {
            return Err(format!("unknown query group: {}", q.group).into());
        }
    }
    let baseline: Option<BenchReport> = match baseline_path {
        Some(p) => Some(serde_json::from_str(&std::fs::read_to_string(p)?)?),
        None => None,
    };

    let mut core = Core::open_public(config_path);
    let status_raw = core.status().map_err(|e| e.text(true))?;
    let status_val: Value = serde_json::from_str(&status_raw)?;
    let index = emit_diagnostics(&status_val, err)?;

    let mut results = Vec::with_capacity(queries.query.len() * ModeKind::ALL.len());
    for q in &queries.query {
        let is_path = q.group == "path";
        for mode in ModeKind::ALL {
            results.push(bench_one(
                &mut core, &q.group, &q.text, mode, is_path, repeat, detail,
            ));
        }
    }

    if let Some(ref base) = baseline {
        apply_baseline_deltas(&mut results, base);
    }

    let summary = build_summary(&results, baseline.as_ref());
    let report = BenchReport {
        host: hostname(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        index,
        results,
        summary,
    };

    if json_out {
        serde_json::to_writer_pretty(&mut *out, &report)?;
        writeln!(out)?;
    } else {
        write_human(out, &report)?;
    }
    Ok(())
}

fn emit_diagnostics(
    status_val: &Value,
    err: &mut dyn Write,
) -> Result<IndexCounts, Box<dyn Error>> {
    let roots = status_val["roots"]
        .as_array()
        .ok_or("status output missing roots array")?;
    let mut files = 0u64;
    let mut chunks = 0u64;
    let mut queued = 0u64;
    for r in roots {
        let name = r["name"].as_str().unwrap_or("?");
        let state = r["state"].as_str().unwrap_or("?");
        let rf = r["files"].as_u64().unwrap_or(0);
        let rc = r["chunks"].as_u64().unwrap_or(0);
        let rq = r["queued"].as_u64().unwrap_or(0);
        files += rf;
        chunks += rc;
        queued += rq;
        writeln!(
            err,
            "root {name}: {state} (files={rf}, chunks={rc}, queued={rq})"
        )?;
    }
    writeln!(err, "queue: {queued}")?;
    if queued > 0 {
        writeln!(
            err,
            "warning: index queue is not empty ({queued} queued); results may reflect an incomplete index"
        )?;
    }
    Ok(IndexCounts { files, chunks })
}

fn make_args(query: &str, mode: ModeKind, is_path: bool, detail: bool) -> SearchArgs {
    SearchArgs {
        query: query.to_string(),
        mode: Some(mode.to_arg()),
        field: is_path.then_some(FieldArg::Path),
        folder: None,
        file_type: None,
        after: None,
        before: None,
        limit: None,
        detail: detail.then_some(true),
    }
}

fn bench_one(
    core: &mut Core,
    group: &str,
    query: &str,
    mode: ModeKind,
    is_path: bool,
    repeat: usize,
    detail: bool,
) -> BenchResult {
    // 1 warm-up call (not timed).
    let _ = core.search_json(make_args(query, mode, is_path, detail));

    let mut times = Vec::with_capacity(repeat);
    let mut last_ok: Option<(String, usize)> = None;
    let mut first_err: Option<String> = None;

    for _ in 0..repeat {
        let args = make_args(query, mode, is_path, detail);
        let t0 = Instant::now();
        let res = core.search_json(args);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        match res {
            Ok(ok) => {
                times.push(ms);
                last_ok = Some(ok);
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e.text(true));
                }
            }
        }
    }

    if let (None, Some((json_str, hits))) = (&first_err, last_ok) {
        let bytes = json_str.len();
        let top10 = extract_top10(&json_str);
        times.sort_by(f64::total_cmp);
        let ms = round_ms(median_f64(&times));
        BenchResult {
            group: group.to_string(),
            query: query.to_string(),
            mode: mode.as_str().to_string(),
            ms,
            bytes,
            hits,
            top10,
            error: None,
            baseline: None,
        }
    } else {
        BenchResult {
            group: group.to_string(),
            query: query.to_string(),
            mode: mode.as_str().to_string(),
            ms: 0.0,
            bytes: 0,
            hits: 0,
            top10: Vec::new(),
            error: first_err.or_else(|| Some("unknown error".to_string())),
            baseline: None,
        }
    }
}

/// First 16 hex digits of the path's BLAKE3 hash: stable across runs and builds.
fn path_id(path: &str) -> String {
    blake3::hash(path.as_bytes()).to_hex()[..16].to_string()
}

fn extract_top10(json_str: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(json_str) else {
        return Vec::new();
    };
    v["hits"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .take(10)
                // Hashed so a committed baseline never publishes file names (owner decision, #20).
                .filter_map(|h| h["path"].as_str().map(path_id))
                .collect()
        })
        .unwrap_or_default()
}

fn apply_baseline_deltas(results: &mut [BenchResult], baseline: &BenchReport) {
    let map: HashMap<(&str, &str, &str), &BenchResult> = baseline
        .results
        .iter()
        .map(|r| ((r.group.as_str(), r.query.as_str(), r.mode.as_str()), r))
        .collect();
    for r in results {
        if let Some(b) = map.get(&(r.group.as_str(), r.query.as_str(), r.mode.as_str())) {
            // Distinct paths: search returns chunks, so a path can repeat.
            let b_set: HashSet<&str> = b.top10.iter().map(String::as_str).collect();
            let r_set: HashSet<&str> = r.top10.iter().map(String::as_str).collect();
            let overlap = r_set.intersection(&b_set).count();
            r.baseline = Some(BaselineResultDelta {
                delta_ms: round_ms(r.ms - b.ms),
                top10_identical: r.top10 == b.top10,
                overlap,
            });
        }
    }
}

fn build_summary(results: &[BenchResult], baseline: Option<&BenchReport>) -> BenchSummary {
    let mut modes = BTreeMap::new();
    let mut total_errors = 0usize;

    for mode in ModeKind::ALL {
        let key = mode.as_str();
        let mode_results: Vec<&BenchResult> = results.iter().filter(|r| r.mode == key).collect();
        let count = mode_results.len();
        let errors = mode_results.iter().filter(|r| r.error.is_some()).count();
        total_errors += errors;

        let mut ok_ms: Vec<f64> = mode_results
            .iter()
            .filter(|r| r.error.is_none())
            .map(|r| r.ms)
            .collect();
        ok_ms.sort_by(f64::total_cmp);

        let mut ok_bytes: Vec<usize> = mode_results
            .iter()
            .filter(|r| r.error.is_none())
            .map(|r| r.bytes)
            .collect();
        ok_bytes.sort_unstable();

        let p50_ms = round_ms(percentile_f64(&ok_ms, 50.0));
        let p95_ms = round_ms(percentile_f64(&ok_ms, 95.0));
        let median_bytes = if ok_bytes.is_empty() {
            0
        } else {
            ok_bytes[ok_bytes.len() / 2]
        };

        let (baseline_delta_p50_ms, baseline_delta_p95_ms) =
            match baseline.and_then(|b| b.summary.modes.get(key)) {
                Some(bm) => (
                    Some(round_ms(p50_ms - bm.p50_ms)),
                    Some(round_ms(p95_ms - bm.p95_ms)),
                ),
                None => (None, None),
            };

        modes.insert(
            key.to_string(),
            ModeSummary {
                count,
                errors,
                p50_ms,
                p95_ms,
                median_bytes,
                baseline_delta_p50_ms,
                baseline_delta_p95_ms,
            },
        );
    }

    BenchSummary {
        modes,
        total: results.len(),
        errors: total_errors,
    }
}

fn median_f64(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    if n == 0 {
        0.0
    } else if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    }
}

fn percentile_f64(sorted: &[f64], p: f64) -> f64 {
    let n = sorted.len();
    if n == 0 {
        return 0.0;
    }
    let idx = ((p / 100.0) * (n as f64)).ceil() as usize;
    sorted[idx.saturating_sub(1).min(n - 1)]
}

fn round_ms(ms: f64) -> f64 {
    (ms * 1000.0).round() / 1000.0
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "unknown".to_string())
}

fn write_human(out: &mut dyn Write, report: &BenchReport) -> Result<(), Box<dyn Error>> {
    writeln!(
        out,
        "llm-index {} on {} (files={}, chunks={})",
        report.version, report.host, report.index.files, report.index.chunks
    )?;
    writeln!(
        out,
        "{:<10} {:<8} {:>9} {:>7} {:>5}  query",
        "group", "mode", "ms", "bytes", "hits"
    )?;
    for r in &report.results {
        if let Some(ref e) = r.error {
            writeln!(
                out,
                "{:<10} {:<8} {:>9} {:>7} {:>5}  {}  [err: {}]",
                r.group, r.mode, "-", "-", "-", r.query, e
            )?;
        } else {
            let delta = match r.baseline {
                Some(ref b) => format!(
                    "  [delta={:+.3}ms, top10_eq={}, overlap={}]",
                    b.delta_ms, b.top10_identical, b.overlap
                ),
                None => String::new(),
            };
            writeln!(
                out,
                "{:<10} {:<8} {:>9.3} {:>7} {:>5}  {}{}",
                r.group, r.mode, r.ms, r.bytes, r.hits, r.query, delta
            )?;
        }
    }
    writeln!(out, "\nsummary:")?;
    for (mode, m) in &report.summary.modes {
        let delta = match (m.baseline_delta_p50_ms, m.baseline_delta_p95_ms) {
            (Some(d50), Some(d95)) => format!("  delta_p50={d50:+.3}ms delta_p95={d95:+.3}ms"),
            _ => String::new(),
        };
        writeln!(
            out,
            "  {:<8} count={} errors={} p50={:.3}ms p95={:.3}ms median_bytes={}{}",
            mode, m.count, m.errors, m.p50_ms, m.p95_ms, m.median_bytes, delta
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::path_hash;
    use crate::db::{Mode, Store};
    use crate::embed::DIM;

    fn make_bench_fixture(
        name: &str,
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("llm-index-bench-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = dir.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let cfg = dir.join("config.toml");
        std::fs::write(
            &cfg,
            format!(
                "state_dir = {:?}\n[[root]]\nname = \"docs\"\npath = \"/home/x/docs\"\ntier = \"public\"\n",
                state.display().to_string()
            ),
        )
        .unwrap();

        {
            let writer = Store::open(&state, Mode::Writer).unwrap();
            let h = path_hash(Path::new("/home/x/docs")).unwrap();
            writer
                .public
                .execute(
                    "INSERT INTO validated VALUES(?, 0)",
                    [h.as_bytes().as_slice()],
                )
                .unwrap();
            writer
                .public
                .execute(
                    "INSERT INTO roots(name, path, state, last_scan, queued, done, skipped_symlinks) VALUES('docs', '/home/x/docs', 'ok', 5, 0, 2, 0)",
                    [],
                )
                .unwrap();

            let zero_vec = vec![0u8; DIM];
            for (idx, (path, title, sym, text)) in [
                (
                    "/home/x/docs/alpha.rs",
                    "alpha.rs",
                    Some("adopt_uuid"),
                    "pub fn adopt_uuid() { /* linked git worktree */ }",
                ),
                (
                    "/home/x/docs/beta.md",
                    "beta.md",
                    None,
                    "How does the scanner skip linked git worktrees in public tier.",
                ),
            ]
            .into_iter()
            .enumerate()
            {
                let id = (idx + 1) as i64;
                writer
                    .public
                    .execute(
                        "INSERT INTO files(id, root_id, relpath, abspath, title, type, mtime_ns, state) VALUES(?1, 'docs', ?2, ?2, ?3, 'rust', 1700000000000000000, 'ok')",
                        rusqlite::params![id, path, title],
                    )
                    .unwrap();
                writer
                    .public
                    .execute(
                        "INSERT INTO files_fts(rowid, title, path) VALUES(?1, ?2, ?3)",
                        rusqlite::params![id, title, path],
                    )
                    .unwrap();
                writer
                    .public
                    .execute(
                        "INSERT INTO chunks(id, file_id, ord, kind, start, end, heading_or_symbol, text, vec) VALUES(?1, ?1, 0, 'section', 1, 1, ?2, ?3, ?4)",
                        rusqlite::params![id, sym, text, zero_vec],
                    )
                    .unwrap();
                writer
                    .public
                    .execute(
                        "INSERT INTO chunks_fts(rowid, text) VALUES(?1, ?2)",
                        rusqlite::params![id, text],
                    )
                    .unwrap();
            }
        }

        // Remove private.db so the fixture starts without one; bench must never create or open it.
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(state.join(format!("private.db{suffix}")));
        }

        let queries_path = dir.join("queries.toml");
        std::fs::write(
            &queries_path,
            r#"
[[query]]
group = "identifier"
text = "adopt_uuid"

[[query]]
group = "phrase"
text = "linked git worktree"

[[query]]
group = "question"
text = "how does the scanner skip linked git worktrees"

[[query]]
group = "path"
text = "alpha.rs"
"#,
        )
        .unwrap();

        (cfg, queries_path, state)
    }

    #[test]
    fn bench_json_baseline_diagnostics_and_no_private_db() {
        let (cfg, queries_path, state) = make_bench_fixture("fixture");
        assert!(!state.join("private.db").exists());

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        run_to_writers(
            &cfg,
            Some(&queries_path),
            2,
            true,
            None,
            false,
            &mut stdout,
            &mut stderr,
        )
        .unwrap();

        assert!(
            !state.join("private.db").exists(),
            "bench must never create private.db"
        );

        let err_str = String::from_utf8(stderr).unwrap();
        assert!(err_str.contains("root docs: ok"), "{err_str}");
        assert!(err_str.contains("queue: 0"), "{err_str}");

        let out_str = String::from_utf8(stdout).unwrap();
        let v: Value = serde_json::from_str(&out_str).unwrap();

        assert!(v["host"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(v["index"]["files"], 2);
        assert_eq!(v["index"]["chunks"], 2);

        let results = v["results"].as_array().unwrap();
        assert_eq!(results.len(), 12);
        for r in results {
            assert!(r["group"].is_string());
            assert!(r["query"].is_string());
            assert!(r["mode"].is_string());
            assert!(r["ms"].is_f64());
            assert!(r["bytes"].is_u64());
            assert!(r["hits"].is_u64());
            assert!(r["top10"].is_array());
            for id in r["top10"].as_array().unwrap() {
                let id = id.as_str().unwrap();
                assert!(
                    id.len() == 16 && id.bytes().all(|c| c.is_ascii_hexdigit()),
                    "top10 must hold path hashes, not paths: {id}"
                );
            }
            assert!(r.get("error").is_some());
        }

        assert_eq!(v["summary"]["total"], 12);
        assert!(v["summary"]["errors"].is_u64());
        for m in ["words", "meaning", "hybrid"] {
            let ms = &v["summary"]["modes"][m];
            assert_eq!(ms["count"], 4);
            assert!(ms["errors"].is_u64());
            assert!(ms["p50_ms"].is_f64());
            assert!(ms["p95_ms"].is_f64());
            assert!(ms["median_bytes"].is_u64());
        }

        // Run again with --baseline and verify top10_identical, overlap, and deltas.
        let baseline_path = cfg.parent().unwrap().join("baseline.json");
        std::fs::write(&baseline_path, &out_str).unwrap();

        let mut stdout2 = Vec::new();
        let mut stderr2 = Vec::new();
        run_to_writers(
            &cfg,
            Some(&queries_path),
            2,
            true,
            Some(&baseline_path),
            true, // detail run vs compact baseline: same ordered top-10 (#21 G2)
            &mut stdout2,
            &mut stderr2,
        )
        .unwrap();

        assert!(!state.join("private.db").exists());
        let v2: Value = serde_json::from_slice(&stdout2).unwrap();
        for r in v2["results"].as_array().unwrap() {
            let top10_len = r["top10"].as_array().unwrap().len();
            assert_eq!(r["baseline"]["top10_identical"], true, "{r}");
            assert_eq!(r["baseline"]["overlap"], top10_len, "{r}");
            assert!(r["baseline"]["delta_ms"].is_f64(), "{r}");
        }
        for m in ["words", "meaning", "hybrid"] {
            assert!(v2["summary"]["modes"][m]["baseline_delta_p50_ms"].is_f64());
            assert!(v2["summary"]["modes"][m]["baseline_delta_p95_ms"].is_f64());
        }
    }
}
