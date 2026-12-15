//! `bench`: search latency and ranking stability benchmark.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::VectorSearch;
use crate::mcp::{Core, FieldArg, ModeArg, SearchArgs};

#[derive(clap::Args)]
pub struct Args {
    /// Query file. Defaults to the built-in bench/queries.toml.
    #[arg(long)]
    queries: Option<PathBuf>,
    #[arg(long, default_value_t = 3)]
    repeat: usize,
    #[arg(long)]
    json: bool,
    /// Compare ranking stability against earlier JSON output.
    #[arg(long)]
    baseline: Option<PathBuf>,
    /// Search with `detail: true` (full passages and titles).
    #[arg(long)]
    detail: bool,
    /// Use the exact SQL scan for meaning search.
    #[arg(long)]
    exact: bool,
    /// Measure recall against earlier JSON output.
    #[arg(long)]
    reference: Option<PathBuf>,
    /// Include the private tier and report only timings and counts. Owner only, run locally.
    #[arg(long, conflicts_with_all = ["baseline", "reference"])]
    private: bool,
    /// Also time each query as a separate `llm-index search` process.
    #[arg(long, conflicts_with_all = ["private", "exact"])]
    cli: bool,
}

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
    recall: Option<f64>,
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
    #[serde(default)]
    first_query_ms: f64,
    rss_anon_kb: Option<u64>,
    /// `field: symbol` lookups of the embedded set (public runs only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    symbol: Option<SymbolSummary>,
    /// `--cli`: every `llm-index search` child process, per mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cli: Option<BTreeMap<String, CliModeSummary>>,
}

#[derive(Serialize, Deserialize)]
struct CliModeSummary {
    count: usize,
    errors: usize,
    p50_ms: f64,
    p95_ms: f64,
}

#[derive(Serialize, Deserialize)]
struct SymbolSummary {
    count: usize,
    skipped: usize,
    errors: usize,
    top1: usize,
    p50_ms: f64,
    p95_ms: f64,
    median_bytes: usize,
    max_bytes: usize,
}

#[derive(Deserialize)]
struct SymbolsFile {
    symbol: Vec<SymbolSpec>,
}

#[derive(Deserialize)]
struct SymbolSpec {
    repo: String,
    query: String,
    expect: String,
}

#[derive(Serialize, Deserialize)]
struct ModeSummary {
    count: usize,
    errors: usize,
    p50_ms: f64,
    p95_ms: f64,
    median_bytes: usize,
    // Public reports retain null for modes without a reference. Private reports omit the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    recall: Option<Option<f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    baseline_delta_p50_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    baseline_delta_p95_ms: Option<f64>,
}

/// Run the benchmark and write output to stdout/stderr.
pub fn run(config_path: &Path, args: Args) -> Result<(), Box<dyn Error>> {
    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr().lock();
    run_to_writers(config_path, &args, &mut out, &mut err).map_err(|error| {
        if args.private {
            "private benchmark failed".into()
        } else {
            error
        }
    })
}

fn run_to_writers(
    config_path: &Path,
    args: &Args,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Box<dyn Error>> {
    if args.repeat == 0 {
        return Err("--repeat must be at least 1".into());
    }
    // The default set is embedded so an installed binary needs no repo checkout.
    let queries_raw = match &args.queries {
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
    let load_report = |path: &Path| -> Result<BenchReport, Box<dyn Error>> {
        Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?)
    };
    let baseline = args.baseline.as_deref().map(load_report).transpose()?;
    let reference = args.reference.as_deref().map(load_report).transpose()?;

    let mut core = Core::new(config_path, !args.private);
    core.vector_search = match (args.exact, args.private) {
        (true, _) => VectorSearch::Exact,
        (false, true) => VectorSearch::MappedQuiet,
        (false, false) => VectorSearch::Mapped,
    };
    let first = &queries.query[0];
    let first_args = make_args(
        &first.text,
        ModeKind::Hybrid,
        first.group == "path",
        args.detail,
    );
    let start = Instant::now();
    let _ = core.search_json(first_args);
    let first_query_ms = round_ms(start.elapsed().as_secs_f64() * 1000.0);
    let status_raw = core.status().map_err(|e| e.text(true))?;
    let status_val: Value = serde_json::from_str(&status_raw)?;
    let index = emit_diagnostics(&status_val, err, args.private)?;

    let mut results = Vec::with_capacity(queries.query.len() * ModeKind::ALL.len());
    for q in &queries.query {
        for mode in ModeKind::ALL {
            results.push(bench_one(&mut core, q, mode, args));
        }
    }

    if let Some(ref base) = baseline {
        apply_baseline_deltas(&mut results, base);
    }
    if let Some(ref reference) = reference {
        apply_recall(&mut results, reference);
    }

    let mut summary = build_summary(&results, baseline.as_ref(), args.private, first_query_ms);
    if !args.private {
        let roots = public_roots(config_path);
        summary.symbol = Some(bench_symbols(&mut core, &roots, args.repeat)?);
    }
    if args.cli {
        summary.cli = Some(bench_cli(
            config_path,
            &queries.query,
            args.repeat,
            args.detail,
        ));
    }
    let report = BenchReport {
        host: hostname(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        index,
        results,
        summary,
    };

    write_report(out, &report, args)
}

fn write_report(
    out: &mut dyn Write,
    report: &BenchReport,
    args: &Args,
) -> Result<(), Box<dyn Error>> {
    if args.json {
        if args.private {
            let counts = serde_json::json!({ "index": report.index, "summary": report.summary });
            serde_json::to_writer_pretty(&mut *out, &counts)?;
        } else {
            serde_json::to_writer_pretty(&mut *out, report)?;
        }
        writeln!(out)?;
    } else {
        write_human(out, report, args.private)?;
    }
    Ok(())
}

fn emit_diagnostics(
    status_val: &Value,
    err: &mut dyn Write,
    private: bool,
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
        if !private {
            writeln!(
                err,
                "root {name}: {state} (files={rf}, chunks={rc}, queued={rq})"
            )?;
        }
    }
    writeln!(err, "queue: {queued}")?;
    if queued > 0 && !private {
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

fn bench_one(core: &mut Core, query: &QuerySpec, mode: ModeKind, args: &Args) -> BenchResult {
    let search_args = || make_args(&query.text, mode, query.group == "path", args.detail);
    // 1 warm-up call (not timed).
    let _ = core.search_json(search_args());

    let mut times = Vec::with_capacity(args.repeat);
    let mut last_ok: Option<(String, usize)> = None;
    let mut first_err: Option<String> = None;

    for _ in 0..args.repeat {
        let args = search_args();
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
        let top10 = if args.private {
            Vec::new()
        } else {
            extract_top10(&json_str)
        };
        times.sort_by(f64::total_cmp);
        let ms = round_ms(median_f64(&times));
        BenchResult {
            group: query.group.clone(),
            query: query.text.clone(),
            mode: mode.as_str().to_string(),
            ms,
            bytes,
            hits,
            top10,
            error: None,
            recall: None,
            baseline: None,
        }
    } else {
        BenchResult {
            group: query.group.clone(),
            query: query.text.clone(),
            mode: mode.as_str().to_string(),
            ms: 0.0,
            bytes: 0,
            hits: 0,
            top10: Vec::new(),
            error: first_err.or_else(|| Some("unknown error".to_string())),
            recall: None,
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
            let (overlap, _) = distinct_overlap(&r.top10, &b.top10);
            r.baseline = Some(BaselineResultDelta {
                delta_ms: round_ms(r.ms - b.ms),
                top10_identical: r.top10 == b.top10,
                overlap,
            });
        }
    }
}

fn distinct_overlap(paths: &[String], reference: &[String]) -> (usize, usize) {
    // Search returns chunks, so a path can repeat.
    let paths: HashSet<_> = paths.iter().collect();
    let reference: HashSet<_> = reference.iter().collect();
    (paths.intersection(&reference).count(), reference.len())
}

fn apply_recall(results: &mut [BenchResult], reference: &BenchReport) {
    let lists: HashMap<_, _> = reference
        .results
        .iter()
        .map(|r| ((r.query.as_str(), r.mode.as_str()), &r.top10))
        .collect();
    for result in results {
        if let Some(paths) = lists.get(&(result.query.as_str(), result.mode.as_str())) {
            let (shared, distinct) = distinct_overlap(&result.top10, paths);
            if distinct > 0 {
                result.recall = Some(shared as f64 / distinct as f64);
            }
        }
    }
}

fn build_summary(
    results: &[BenchResult],
    baseline: Option<&BenchReport>,
    private: bool,
    first_query_ms: f64,
) -> BenchSummary {
    let mut modes = BTreeMap::new();
    let mut total_errors = 0usize;

    for mode in ModeKind::ALL {
        let key = mode.as_str();
        let mode_results: Vec<&BenchResult> = results.iter().filter(|r| r.mode == key).collect();
        let count = mode_results.len();
        let errors = mode_results.iter().filter(|r| r.error.is_some()).count();
        total_errors += errors;
        let recall = (!private).then(|| {
            let (sum, count) = mode_results
                .iter()
                .filter_map(|r| r.recall)
                .fold((0.0, 0), |(sum, count), value| (sum + value, count + 1));
            (count > 0).then(|| sum / count as f64)
        });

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
                recall,
                baseline_delta_p50_ms,
                baseline_delta_p95_ms,
            },
        );
    }

    BenchSummary {
        modes,
        total: results.len(),
        errors: total_errors,
        first_query_ms,
        rss_anon_kb: rss_anon_kb(),
        symbol: None,
        cli: None,
    }
}

fn public_roots(config_path: &Path) -> Vec<PathBuf> {
    crate::config::load(config_path)
        .map(|c| {
            c.roots
                .into_iter()
                .filter(|r| r.tier == crate::config::Tier::Public)
                .map(|r| r.path)
                .collect()
        })
        .unwrap_or_default()
}

/// The directory of `repo` under a public root: the root itself, `<root>/<repo>` or
/// `<root>/<child>/<repo>`.
fn repo_dir(roots: &[PathBuf], repo: &str) -> Option<PathBuf> {
    roots.iter().find_map(|root| {
        if root.file_name().is_some_and(|n| n == repo) {
            return Some(root.clone());
        }
        if root.join(repo).is_dir() {
            return Some(root.join(repo));
        }
        std::fs::read_dir(root)
            .ok()?
            .flatten()
            .map(|e| e.path().join(repo))
            .find(|p| p.is_dir())
    })
}

/// A hit counts when it is in the expected file and its first line, read from the checkout,
/// names the symbol. Lines are not pinned in the set: they drift with every commit.
fn symbol_hit_ok(hit: &Value, dir: &Path, spec: &SymbolSpec) -> bool {
    let path = hit["path"].as_str().unwrap_or_default();
    if !path.ends_with(&format!("/{}/{}", spec.repo, spec.expect)) {
        return false;
    }
    let name = crate::rank::parse_symbol(&spec.query).1;
    let line = hit["lines"][0].as_u64().unwrap_or(0) as usize;
    std::fs::read_to_string(dir.join(&spec.expect))
        .is_ok_and(|text| line > 0 && text.lines().nth(line - 1).is_some_and(|l| l.contains(name)))
}

fn bench_symbols(
    core: &mut Core,
    roots: &[PathBuf],
    repeat: usize,
) -> Result<SymbolSummary, Box<dyn Error>> {
    let set: SymbolsFile = toml::from_str(include_str!("../bench/symbols.toml"))?;
    let (mut skipped, mut errors, mut top1) = (0, 0, 0);
    let mut ms = Vec::new();
    let mut bytes = Vec::new();
    for spec in &set.symbol {
        let Some(dir) = repo_dir(roots, &spec.repo) else {
            skipped += 1;
            continue;
        };
        let args = || SearchArgs {
            query: spec.query.clone(),
            mode: None,
            field: Some(FieldArg::Symbol),
            folder: Some(dir.display().to_string()),
            file_type: None,
            after: None,
            before: None,
            limit: Some(5),
            detail: None,
        };
        let _ = core.search_json(args());
        let mut last = None;
        let mut failed = false;
        let mut times = Vec::new();
        for _ in 0..repeat {
            let t0 = Instant::now();
            let r = core.search_json(args());
            times.push(t0.elapsed().as_secs_f64() * 1000.0);
            failed |= r.is_err();
            last = r.ok();
        }
        let (Some((json, _)), false) = (last, failed) else {
            errors += 1;
            continue;
        };
        times.sort_by(f64::total_cmp);
        ms.push(median_f64(&times));
        let v: Value = serde_json::from_str(&json)?;
        let hits = v["hits"].as_array().cloned().unwrap_or_default();
        bytes.extend(hits.iter().map(|h| h.to_string().len()));
        top1 += usize::from(hits.first().is_some_and(|h| symbol_hit_ok(h, &dir, spec)));
    }
    ms.sort_by(f64::total_cmp);
    bytes.sort_unstable();
    Ok(SymbolSummary {
        count: set.symbol.len(),
        skipped,
        errors,
        top1,
        p50_ms: round_ms(percentile_f64(&ms, 50.0)),
        p95_ms: round_ms(percentile_f64(&ms, 95.0)),
        median_bytes: bytes.get(bytes.len() / 2).copied().unwrap_or(0),
        max_bytes: bytes.last().copied().unwrap_or(0),
    })
}

/// Every query and mode as `llm-index search --json` child processes: one untimed warm-up,
/// then `repeat` timed calls, each from spawn to exit.
fn bench_cli(
    config_path: &Path,
    queries: &[QuerySpec],
    repeat: usize,
    detail: bool,
) -> BTreeMap<String, CliModeSummary> {
    let mut out = BTreeMap::new();
    for mode in ModeKind::ALL {
        let mut times = Vec::with_capacity(queries.len() * repeat);
        for q in queries {
            let _ = cli_call(config_path, q, mode, detail);
            times.extend((0..repeat).map(|_| cli_call(config_path, q, mode, detail)));
        }
        out.insert(mode.as_str().to_string(), cli_summary(&times));
    }
    out
}

/// Wall time of one successful child, `None` when it could not run or exited non-zero.
fn cli_call(config_path: &Path, query: &QuerySpec, mode: ModeKind, detail: bool) -> Option<f64> {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(std::env::current_exe().ok()?);
    cmd.arg("--config")
        .arg(config_path)
        .args(["search", "--json", "--mode", mode.as_str()]);
    if query.group == "path" {
        cmd.args(["--field", "path"]);
    }
    if detail {
        cmd.arg("--detail");
    }
    cmd.arg("--")
        .arg(&query.text)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let t0 = Instant::now();
    let out = cmd.spawn().ok()?.wait_with_output().ok()?;
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    out.status.success().then_some(ms)
}

/// Percentiles over every successful call, not per-query medians; failures count as errors.
fn cli_summary(times: &[Option<f64>]) -> CliModeSummary {
    let mut ok: Vec<f64> = times.iter().flatten().copied().collect();
    ok.sort_by(f64::total_cmp);
    CliModeSummary {
        count: times.len(),
        errors: times.len() - ok.len(),
        p50_ms: round_ms(percentile_f64(&ok, 50.0)),
        p95_ms: round_ms(percentile_f64(&ok, 95.0)),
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

fn rss_anon_kb() -> Option<u64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn write_rows(out: &mut dyn Write, report: &BenchReport) -> Result<(), Box<dyn Error>> {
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
            let recall = r
                .recall
                .map_or_else(String::new, |r| format!("  recall={r:.3}"));
            writeln!(
                out,
                "{:<10} {:<8} {:>9.3} {:>7} {:>5}  {}{delta}{recall}",
                r.group, r.mode, r.ms, r.bytes, r.hits, r.query
            )?;
        }
    }
    Ok(())
}

fn write_human(
    out: &mut dyn Write,
    report: &BenchReport,
    private: bool,
) -> Result<(), Box<dyn Error>> {
    if private {
        writeln!(
            out,
            "files={} chunks={}",
            report.index.files, report.index.chunks
        )?;
    } else {
        write_rows(out, report)?;
    }
    writeln!(out, "\nsummary:")?;
    writeln!(out, "  first_query={:.3}ms", report.summary.first_query_ms)?;
    if let Some(rss) = report.summary.rss_anon_kb {
        writeln!(out, "  rss_anon_kb={rss}")?;
    }
    for (mode, m) in &report.summary.modes {
        let delta = match (m.baseline_delta_p50_ms, m.baseline_delta_p95_ms) {
            (Some(d50), Some(d95)) => format!("  delta_p50={d50:+.3}ms delta_p95={d95:+.3}ms"),
            _ => String::new(),
        };
        let recall = m
            .recall
            .flatten()
            .map_or_else(String::new, |r| format!("  recall={r:.3}"));
        writeln!(
            out,
            "  {:<8} count={} errors={} p50={:.3}ms p95={:.3}ms median_bytes={}{delta}{recall}",
            mode, m.count, m.errors, m.p50_ms, m.p95_ms, m.median_bytes
        )?;
    }
    if let Some(s) = &report.summary.symbol {
        writeln!(
            out,
            "  symbol   count={} skipped={} errors={} top1={} p50={:.3}ms p95={:.3}ms \
             median_bytes={} max_bytes={}",
            s.count, s.skipped, s.errors, s.top1, s.p50_ms, s.p95_ms, s.median_bytes, s.max_bytes
        )?;
    }
    for (mode, c) in report.summary.cli.iter().flatten() {
        writeln!(
            out,
            "  cli {:<8} count={} errors={} p50={:.3}ms p95={:.3}ms",
            mode, c.count, c.errors, c.p50_ms, c.p95_ms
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

    fn json_args() -> Args {
        Args {
            queries: None,
            repeat: 2,
            json: true,
            baseline: None,
            detail: false,
            exact: false,
            reference: None,
            private: false,
            cli: false,
        }
    }

    #[test]
    fn cli_flag_conflicts_with_private_and_exact() {
        use clap::Parser;
        #[derive(Parser)]
        struct T {
            #[command(flatten)]
            a: Args,
        }
        assert!(T::try_parse_from(["t", "--cli"]).is_ok());
        assert!(T::try_parse_from(["t", "--cli", "--private"]).is_err());
        assert!(T::try_parse_from(["t", "--cli", "--exact"]).is_err());
    }

    #[test]
    fn cli_summary_uses_every_call() {
        let s = cli_summary(&[Some(40.0), Some(40.0), Some(150.0)]);
        assert_eq!((s.count, s.errors, s.p50_ms, s.p95_ms), (3, 0, 40.0, 150.0));
        let s = cli_summary(&[Some(40.0), None]);
        assert_eq!((s.count, s.errors), (2, 1));
    }

    fn test_result(query: &str, mode: &str, paths: &[&str]) -> BenchResult {
        BenchResult {
            group: "path".into(),
            query: query.into(),
            mode: mode.into(),
            ms: 1.0,
            bytes: 100,
            hits: paths.len(),
            top10: paths.iter().map(|path| path_id(path)).collect(),
            error: None,
            baseline: None,
            recall: None,
        }
    }

    fn test_report(results: Vec<BenchResult>, private: bool) -> BenchReport {
        BenchReport {
            host: "fixture".into(),
            version: "fixture".into(),
            index: IndexCounts {
                files: 2,
                chunks: 3,
            },
            summary: build_summary(&results, None, private, 10.0),
            results,
        }
    }

    #[test]
    fn bench_recall_matches_query_and_mode_and_counts_distinct_paths() {
        let reference = test_report(
            vec![
                test_result("cat", "meaning", &["a", "a", "b"]),
                test_result("cat", "hybrid", &["b"]),
                test_result("dog", "meaning", &["c"]),
                test_result("fish", "meaning", &[]),
            ],
            false,
        );
        let mut results = vec![
            test_result("cat", "meaning", &["a", "a", "c"]),
            test_result("cat", "hybrid", &["a"]),
            test_result("dog", "meaning", &["c"]),
            test_result("fish", "meaning", &["d"]),
            test_result("bird", "meaning", &["e"]),
        ];
        results[0].group = "question".into();
        apply_recall(&mut results, &reference);
        assert_eq!(
            results.iter().map(|r| r.recall).collect::<Vec<_>>(),
            [Some(0.5), Some(0.0), Some(1.0), None, None]
        );
        let summary = build_summary(&results, None, false, 10.0);
        assert_eq!(summary.modes["meaning"].recall, Some(Some(0.75)));
        assert_eq!(summary.modes["hybrid"].recall, Some(Some(0.0)));
        assert_eq!(summary.modes["words"].recall, Some(None));
        let json = serde_json::to_value(&results).unwrap();
        assert!(json[3].get("recall").is_some_and(Value::is_null));
        assert!(json[4].get("recall").is_some_and(Value::is_null));
    }

    #[test]
    fn bench_private_output_omits_paths_hashes_and_recall() {
        let path = "/fixture/private/document.md";
        let hash = path_id(path);
        let mut result = test_result(path, "hybrid", &[path]);
        result.error = Some(format!("cannot read {path} ({hash})"));
        result.recall = Some(1.0);
        let report = test_report(vec![result], true);
        let mut args = json_args();
        args.private = true;
        for json in [true, false] {
            args.json = json;
            let mut out = Vec::new();
            let mut err = Vec::new();
            write_report(&mut out, &report, &args).unwrap();
            let status = serde_json::json!({
                "roots": [{"name": path, "state": hash, "files": 2, "chunks": 3, "queued": 1}]
            });
            emit_diagnostics(&status, &mut err, args.private).unwrap();
            let stdout = String::from_utf8(out).unwrap();
            let stderr = String::from_utf8(err).unwrap();
            for output in [&stdout, &stderr] {
                for hidden in [path, &hash, "top10", "path", "hash", "recall"] {
                    assert!(!output.contains(hidden), "{output}");
                }
            }
            if json {
                let value: Value = serde_json::from_str(&stdout).unwrap();
                assert_eq!(value["index"]["files"], 2);
                assert_eq!(value["summary"]["modes"]["hybrid"]["errors"], 1);
                assert_eq!(value["summary"]["first_query_ms"], 10.0);
            } else {
                assert!(stdout.contains("p95="));
            }
            assert_eq!(stderr, "queue: 1\n");
        }
    }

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
        let mut args = json_args();
        args.queries = Some(queries_path);
        run_to_writers(&cfg, &args, &mut stdout, &mut stderr).unwrap();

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
        assert!(v["summary"]["first_query_ms"].is_f64());
        let rss = &v["summary"]["rss_anon_kb"];
        assert!(rss.is_u64() || rss.is_null());
        for m in ["words", "meaning", "hybrid"] {
            let ms = &v["summary"]["modes"][m];
            assert_eq!(ms["count"], 4);
            assert!(ms["errors"].is_u64());
            assert!(ms["p50_ms"].is_f64());
            assert!(ms["p95_ms"].is_f64());
            assert!(ms["median_bytes"].is_u64());
        }

        // Use the same report for the baseline and recall reference.
        let baseline_path = cfg.parent().unwrap().join("baseline.json");
        std::fs::write(&baseline_path, &out_str).unwrap();

        let mut stdout2 = Vec::new();
        let mut stderr2 = Vec::new();
        args.baseline = Some(baseline_path.clone());
        args.reference = Some(baseline_path);
        args.detail = true; // detail run vs compact baseline: same ordered top-10 (#21 G2)
        run_to_writers(&cfg, &args, &mut stdout2, &mut stderr2).unwrap();

        assert!(!state.join("private.db").exists());
        let v2: Value = serde_json::from_slice(&stdout2).unwrap();
        for r in v2["results"].as_array().unwrap() {
            let top10_len = r["top10"].as_array().unwrap().len();
            assert_eq!(r["baseline"]["top10_identical"], true, "{r}");
            assert_eq!(r["baseline"]["overlap"], top10_len, "{r}");
            assert!(r["baseline"]["delta_ms"].is_f64(), "{r}");
            if top10_len > 0 {
                assert_eq!(r["recall"], 1.0, "{r}");
            } else {
                assert!(r["recall"].is_null(), "{r}");
            }
        }
        for m in ["words", "meaning", "hybrid"] {
            assert!(v2["summary"]["modes"][m]["baseline_delta_p50_ms"].is_f64());
            assert!(v2["summary"]["modes"][m]["baseline_delta_p95_ms"].is_f64());
        }
    }

    #[test]
    fn symbol_set_has_six_per_repository() {
        let set: SymbolsFile = toml::from_str(include_str!("../bench/symbols.toml")).unwrap();
        assert_eq!(set.symbol.len(), 30);
        let mut per: BTreeMap<&str, usize> = BTreeMap::new();
        for s in &set.symbol {
            *per.entry(s.repo.as_str()).or_default() += 1;
            assert!(
                !s.expect.starts_with('/'),
                "relative paths only: {}",
                s.expect
            );
        }
        assert_eq!(per.len(), 5);
        assert!(per.values().all(|&n| n == 6), "{per:?}");
    }

    #[test]
    fn symbol_hit_checks_file_and_definition_line() {
        let base = std::env::temp_dir().join(format!("llm-index-bench-hit-{}", std::process::id()));
        let dir = base.join("agent-mcp");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("src/runs.ts"),
            "// x\nclass RunManager {\n  advise() {}\n}\n",
        )
        .unwrap();
        let spec = SymbolSpec {
            repo: "agent-mcp".into(),
            query: "RunManager.advise".into(),
            expect: "src/runs.ts".into(),
        };
        let hit = |path: &str, line: u64| serde_json::json!({"path": path, "lines": [line, line]});
        let p = format!("{}/src/runs.ts", dir.display());
        assert!(symbol_hit_ok(&hit(&p, 3), &dir, &spec));
        assert!(!symbol_hit_ok(&hit(&p, 2), &dir, &spec), "wrong definition");
        assert!(!symbol_hit_ok(&hit(&p, 0), &dir, &spec));
        assert!(!symbol_hit_ok(
            &hit("/x/agent-mcp-2/src/runs.ts", 3),
            &dir,
            &spec
        ));
        assert!(!symbol_hit_ok(
            &hit("/x/agent-mcp/lib/runs.ts", 3),
            &dir,
            &spec
        ));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn repo_dir_finds_root_child_or_grandchild() {
        let base =
            std::env::temp_dir().join(format!("llm-index-bench-repo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("GitHub/alpha")).unwrap();
        std::fs::create_dir_all(base.join("beta")).unwrap();
        let roots = vec![base.clone()];
        assert_eq!(repo_dir(&roots, "alpha"), Some(base.join("GitHub/alpha")));
        assert_eq!(repo_dir(&roots, "beta"), Some(base.join("beta")));
        assert_eq!(
            repo_dir(&[base.join("beta")], "beta"),
            Some(base.join("beta"))
        );
        assert_eq!(repo_dir(&roots, "gamma"), None); // counted as skipped
        let _ = std::fs::remove_dir_all(&base);
    }
}
