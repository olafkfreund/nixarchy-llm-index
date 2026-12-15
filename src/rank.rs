//! Eligibility, the words and meaning legs, and reciprocal-rank fusion.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::hash::Hash;
use std::sync::{Arc, LazyLock, Once};

use rusqlite::Connection;

use crate::config::Tier;
use crate::db::{Mode as StoreMode, Store, VectorSearch};
use crate::embed::DIM;
use crate::vecfile;

type Res<T> = Result<T, Box<dyn Error>>;
const RRF_K: f64 = 60.0;
const CANDIDATES: usize = 256;
static CANDIDATE_LIMIT: LazyLock<usize> = LazyLock::new(|| {
    std::env::var("LLM_INDEX_CANDIDATES")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(CANDIDATES)
});

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum SearchMode {
    Hybrid,
    Words,
    Meaning,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Field {
    Any,
    Title,
    Path,
    /// Exact definition lookup in the `symbols` table (#23).
    Symbol,
}

pub struct Query<'a> {
    pub text: &'a str,
    pub mode: SearchMode,
    pub field: Field,
    pub folder: Option<&'a str>,
    pub file_type: Option<&'a str>,
    pub after_ns: Option<i64>,
    pub before_ns: Option<i64>,
    pub limit: usize,
}

/// `src` 0 = public.db, 1 = private.db.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Hit {
    pub src: u8,
    pub file_id: i64,
    pub chunk_id: Option<i64>,
    /// Set by `field: symbol`: the `symbols` row this hit reports.
    pub symbol_id: Option<i64>,
    pub abspath: String,
}

/// Reciprocal-rank fusion; ties keep first appearance.
pub fn rrf<K: Hash + Eq + Clone>(lists: &[Vec<K>]) -> Vec<K> {
    let mut score: HashMap<&K, (f64, usize)> = HashMap::new();
    for list in lists {
        for (rank, k) in list.iter().enumerate() {
            let n = score.len();
            score.entry(k).or_insert((0.0, n)).0 += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    let mut out: Vec<_> = score.into_iter().collect();
    out.sort_by(|a, b| b.1.0.total_cmp(&a.1.0).then(a.1.1.cmp(&b.1.1)));
    out.into_iter().map(|(k, _)| k.clone()).collect()
}

const STOPWORDS: &[&str] = &[
    "a",
    "about",
    "above",
    "after",
    "again",
    "against",
    "all",
    "also",
    "am",
    "an",
    "and",
    "any",
    "are",
    "as",
    "at",
    "be",
    "because",
    "been",
    "before",
    "being",
    "below",
    "between",
    "both",
    "but",
    "by",
    "can",
    "could",
    "did",
    "do",
    "does",
    "doing",
    "down",
    "during",
    "each",
    "else",
    "few",
    "for",
    "from",
    "further",
    "had",
    "has",
    "have",
    "having",
    "he",
    "her",
    "here",
    "hers",
    "herself",
    "him",
    "himself",
    "his",
    "how",
    "i",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "itself",
    "just",
    "may",
    "me",
    "might",
    "more",
    "most",
    "must",
    "my",
    "myself",
    "no",
    "nor",
    "not",
    "now",
    "of",
    "off",
    "on",
    "once",
    "only",
    "or",
    "other",
    "our",
    "ours",
    "ourselves",
    "out",
    "over",
    "own",
    "same",
    "shall",
    "she",
    "should",
    "so",
    "some",
    "such",
    "than",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "themselves",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "through",
    "to",
    "too",
    "under",
    "until",
    "up",
    "very",
    "was",
    "we",
    "were",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "whom",
    "whose",
    "why",
    "will",
    "with",
    "would",
    "you",
    "your",
    "yours",
    "yourself",
    "yourselves",
];

fn is_stopword(word: &str) -> bool {
    // The FTS tokenizer ignores surrounding punctuation, so `for?` is the word `for`.
    let lower = word
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    STOPWORDS.binary_search(&lower.as_str()).is_ok()
}

/// Quoted phrases stay phrases, other words become quoted tokens; returns `(AND, OR)` forms.
/// Unquoted stopwords are dropped unless that would leave no terms at all.
/// Control characters are stripped; an unbalanced quote makes the rest plain words.
fn fts_expr(text: &str) -> Option<(String, String)> {
    let clean: String = text
        .chars()
        .filter(|c| !c.is_control() || c.is_whitespace())
        .collect();
    let parts: Vec<_> = clean.split('"').collect();
    let mut terms: Vec<(String, bool)> = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        if i % 2 == 1 && i + 1 < parts.len() {
            terms.push((part.trim().to_string(), true));
        } else {
            terms.extend(part.split_whitespace().map(|w| (w.to_string(), false)));
        }
    }
    let terms: Vec<_> = terms
        .into_iter()
        .filter(|(t, _)| t.chars().any(char::is_alphanumeric))
        .collect();
    if terms.is_empty() {
        return None;
    }
    let non_stop: Vec<&str> = terms
        .iter()
        .filter(|(t, quoted)| *quoted || !is_stopword(t))
        .map(|(t, _)| t.as_str())
        .collect();
    let kept: Vec<String> = if non_stop.is_empty() {
        terms.iter().map(|(t, _)| format!("\"{t}\"")).collect()
    } else {
        non_stop.iter().map(|t| format!("\"{t}\"")).collect()
    };
    let and_form = kept.join(" AND ");
    let or_form = if kept.len() == 1 {
        and_form.clone()
    } else {
        kept.join(" OR ")
    };
    Some((and_form, or_form))
}

/// The tier test every query on `f.abspath` carries.
pub fn visible_sql(mode: StoreMode) -> &'static str {
    if mode == StoreMode::PublicOnly {
        "f.state = 'ok' AND visible(f.abspath) = 'public'"
    } else {
        "f.state = 'ok' AND visible(f.abspath) IS NOT NULL"
    }
}

// Cheap column filters first; `visible` last. Public server rows must be public.
// `:folder` matches case-sensitively by whole path components.
pub fn eligible(mode: StoreMode) -> String {
    let vis = visible_sql(mode);
    format!(
        "(:folder IS NULL OR f.abspath = :folder
           OR substr(f.abspath, 1, length(:folder) + 1) = :folder || '/')
         AND (:ty IS NULL OR f.type = :ty) AND (:after IS NULL OR f.mtime_ns >= :after)
         AND (:before IS NULL OR f.mtime_ns <= :before) AND {vis}"
    )
}

/// `Type::name`, `Type.name`, `Type#name` or `name`; only the last word counts, so `fn open`
/// works. Returns (container, name).
pub fn parse_symbol(text: &str) -> (Option<&str>, &str) {
    let word = text.split_whitespace().last().unwrap_or("");
    match ["::", ".", "#"]
        .iter()
        .filter_map(|sep| word.rfind(sep).map(|i| (i, sep.len())))
        .max()
    {
        Some((i, n)) => (Some(&word[..i]).filter(|c| !c.is_empty()), &word[i + n..]),
        None => (None, word),
    }
}

/// Exact-case matches first, then shorter paths (a crate's own `src/` before vendored copies).
fn symbol_list(store: &Store, q: &Query, limit: usize) -> Res<Vec<Hit>> {
    let (container, name) = parse_symbol(q.text);
    if name.is_empty() {
        return Ok(Vec::new());
    }
    let folder = norm_folder(q.folder)?;
    let sql = format!(
        "SELECT f.id, s.id, f.abspath, s.name = :name, s.start FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE s.name = :name COLLATE NOCASE
           AND (:container IS NULL OR s.container = :container COLLATE NOCASE) AND {}
         ORDER BY s.name = :name DESC, length(f.abspath), f.abspath, s.start LIMIT :limit",
        eligible(store.mode)
    );
    let lim = limit as i64;
    let mut rows: Vec<(bool, usize, String, i64, Hit)> = Vec::new();
    let conns = std::iter::once((0, &store.public)).chain(store.private.as_ref().map(|c| (1, c)));
    for (src, conn) in conns {
        let params: [(&str, &dyn rusqlite::ToSql); 7] = [
            (":folder", &folder),
            (":ty", &q.file_type),
            (":after", &q.after_ns),
            (":before", &q.before_ns),
            (":name", &name),
            (":container", &container),
            (":limit", &lim),
        ];
        let mut stmt = match conn.prepare(&sql) {
            Ok(s) => s,
            // a reader opened before the Writer created the table
            Err(e) if e.to_string().contains("no such table: symbols") => {
                return Err(crate::auth::PUBLIC_CHECKING.into());
            }
            Err(e) => return Err(e.into()),
        };
        let found = stmt.query_map(params.as_slice(), |r| {
            let path: String = r.get(2)?;
            Ok((
                !r.get::<_, bool>(3)?,
                path.chars().count(), // SQLite's length() counts characters
                path.clone(),
                r.get::<_, i64>(4)?,
                Hit {
                    src,
                    file_id: r.get(0)?,
                    chunk_id: None,
                    symbol_id: Some(r.get(1)?),
                    abspath: path,
                },
            ))
        })?;
        for row in found {
            rows.push(row?);
        }
    }
    rows.sort_by(|a, b| (a.0, a.1, &a.2, a.3).cmp(&(b.0, b.1, &b.2, b.3)));
    Ok(rows.into_iter().take(limit).map(|r| r.4).collect())
}

const FIRST_CHUNK: &str = "(SELECT id FROM chunks WHERE file_id = f.id ORDER BY ord LIMIT 1)";

fn run(
    conn: &Connection,
    sql: &str,
    q: &Query,
    src: u8,
    extra: &[(&str, &dyn rusqlite::ToSql)],
    pool: usize,
) -> Res<Vec<(Hit, i64)>> {
    let folder = norm_folder(q.folder)?;
    let pool = pool as i64;
    let mut params: Vec<(&str, &dyn rusqlite::ToSql)> = vec![
        (":folder", &folder),
        (":ty", &q.file_type),
        (":after", &q.after_ns),
        (":before", &q.before_ns),
        (":pool", &pool),
    ];
    params.extend_from_slice(extra);
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params.as_slice(), |r| {
        let hit = Hit {
            src,
            file_id: r.get(0)?,
            chunk_id: r.get(1)?,
            symbol_id: None,
            abspath: r.get(2)?,
        };
        Ok((hit, r.get::<_, Option<i64>>(3)?.unwrap_or(0)))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn meaning_sql(mode: StoreMode, mapped: bool) -> String {
    let candidates = if mapped {
        "c.id IN (SELECT value FROM json_each(:ids)) AND "
    } else {
        ""
    };
    format!(
        "SELECT f.id, c.id, f.abspath, dot_i8(c.vec, :v) AS s FROM chunks c JOIN files f ON f.id = c.file_id
         WHERE {candidates}c.vec IS NOT NULL AND {} ORDER BY s DESC LIMIT :pool",
        eligible(mode)
    )
}

fn meaning_leg(
    store: &Store,
    conn: &Connection,
    src: u8,
    q: &Query,
    v: &[u8],
    pool: usize,
) -> Res<Vec<(Hit, i64)>> {
    let tier = if src == 0 {
        Tier::Public
    } else {
        Tier::Private
    };
    let Some(mapped) = store.vectors(tier) else {
        static FALLBACK: Once = Once::new();
        if store.vector_search == VectorSearch::Mapped {
            FALLBACK.call_once(|| {
                eprintln!("meaning search: vector side file unavailable, using SQL scan")
            });
        }
        return run(
            conn,
            &meaning_sql(store.mode, false),
            q,
            src,
            &[(":v", &v)],
            pool,
        );
    };
    let signs = vecfile::sign_bits(v).ok_or("expected a 512-byte query vector")?;
    // The bitset only picks candidates: the final query re-checks eligibility in this
    // snapshot, so a stale cached bitset can cost recall but never return a hidden row.
    // A writer's own commits do not change its `data_version`, so only readers cache.
    let unfiltered = store.mode != StoreMode::Writer
        && q.folder.is_none()
        && q.file_type.is_none()
        && q.after_ns.is_none()
        && q.before_ns.is_none();
    let bitset = if unfiltered {
        let key = (
            conn.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))?,
            store.visibility_epoch(),
        );
        let cached = store.eligible_bits.lock().unwrap()[src as usize]
            .as_ref()
            .filter(|(dv, epoch, _)| (*dv, *epoch) == key)
            .map(|(_, _, bits)| bits.clone());
        match cached {
            Some(bits) => bits,
            None => {
                let bits = Arc::new(eligible_bitset(store, conn, q)?);
                store.eligible_bits.lock().unwrap()[src as usize] =
                    Some((key.0, key.1, bits.clone()));
                bits
            }
        }
    } else {
        Arc::new(eligible_bitset(store, conn, q)?)
    };
    let ids = serde_json::to_string(&mapped.nearest(&signs, &bitset, pool.max(*CANDIDATE_LIMIT)))?;
    run(
        conn,
        &meaning_sql(store.mode, true),
        q,
        src,
        &[(":v", &v), (":ids", &ids)],
        pool,
    )
}

/// Eligible file ids of one database as a bitset indexed by file id.
fn eligible_bitset(store: &Store, conn: &Connection, q: &Query) -> Res<Vec<u64>> {
    let mut bitset = Vec::new();
    let mut stmt = conn.prepare(&format!(
        "SELECT f.id FROM files f WHERE {}",
        eligible(store.mode)
    ))?;
    let mut rows = stmt.query(rusqlite::named_params! {
        ":folder": norm_folder(q.folder)?, ":ty": q.file_type,
        ":after": q.after_ns, ":before": q.before_ns,
    })?;
    while let Some(row) = rows.next()? {
        let Ok(id) = usize::try_from(row.get::<_, i64>(0)?) else {
            continue;
        };
        let word = id / 64;
        if word >= bitset.len() {
            bitset.try_reserve(word + 1 - bitset.len())?;
            bitset.resize(word + 1, 0);
        }
        bitset[word] |= 1 << (id % 64);
    }
    Ok(bitset)
}

/// `fast` ranks inside the full-text index first and filters only its top rows; when that
/// leaves fewer than `pool` rows, `full` (filter, then rank) runs instead, so an eligible
/// row is never lost to ineligible ones ranked above it.
fn ranked(
    conn: &Connection,
    (fast, full): (&str, Option<&str>),
    q: &Query,
    src: u8,
    m: &str,
    pool: usize,
) -> Res<Vec<(Hit, i64)>> {
    let rows = run(conn, fast, q, src, &[(":m", &m)], pool)?;
    match full {
        Some(full) if rows.len() < pool => run(conn, full, q, src, &[(":m", &m)], pool),
        _ => Ok(rows),
    }
}

fn run_leg<K: Eq + Hash>(
    conn: &Connection,
    sql: (&str, Option<&str>),
    q: &Query,
    src: u8,
    (and_m, or_m): (&str, &str),
    pool: usize,
    key: fn(&Hit) -> K,
) -> Res<Vec<Hit>> {
    let mut rows: Vec<Hit> = ranked(conn, sql, q, src, and_m, pool)?
        .into_iter()
        .map(|(h, _)| h)
        .collect();
    // Any-word matching only when all words find fewer rows than the caller asked for
    // (`pool` is the limit × 4); ranking ~30k any-word matches is the costly part.
    if rows.len() < pool.div_ceil(4) && and_m != or_m {
        let mut seen: HashSet<K> = rows.iter().map(key).collect();
        for (hit, _) in ranked(conn, sql, q, src, or_m, pool)? {
            if rows.len() >= pool {
                break;
            }
            if seen.insert(key(&hit)) {
                rows.push(hit);
            }
        }
    }
    Ok(rows)
}

/// One fused words list for one DB: `chunks_fts` and `files_fts` hits deduplicated by chunk
/// (a title/path hit maps to the file's first chunk). With `field` title/path only
/// `files_fts` runs.
fn words_list(store: &Store, conn: &Connection, src: u8, q: &Query, pool: usize) -> Res<Vec<Hit>> {
    let Some((and_expr, or_expr)) = fts_expr(q.text) else {
        return Ok(vec![]);
    };
    let elig = eligible(store.mode);
    let mut lists = Vec::new();
    if q.field == Field::Any {
        // Ranking ~30k OR matches is cheap; joining and filtering all of them is not.
        let fast = format!(
            "SELECT f.id, c.id, f.abspath, 0 FROM (SELECT rowid, bm25(chunks_fts) AS r
             FROM chunks_fts WHERE chunks_fts MATCH :m ORDER BY r LIMIT :pool * 8) t
             JOIN chunks c ON c.id = t.rowid JOIN files f ON f.id = c.file_id
             WHERE {elig} ORDER BY t.r LIMIT :pool"
        );
        let full = format!(
            "SELECT f.id, c.id, f.abspath, 0 FROM chunks_fts JOIN chunks c ON c.id = chunks_fts.rowid
             JOIN files f ON f.id = c.file_id WHERE chunks_fts MATCH :m AND {elig}
             ORDER BY bm25(chunks_fts) LIMIT :pool"
        );
        lists.push(run_leg(
            conn,
            (&fast, Some(&full)),
            q,
            src,
            (&and_expr, &or_expr),
            pool,
            |h| h.chunk_id,
        )?);
    }
    let col = match q.field {
        Field::Any => "",
        Field::Title => "title : ",
        Field::Path => "path : ",
        Field::Symbol => unreachable!("symbol lookups return before the words leg"),
    };
    let and_m = format!("{col}({and_expr})");
    let or_m = format!("{col}({or_expr})");
    let sql = format!(
        "SELECT f.id, {FIRST_CHUNK}, f.abspath, 0 FROM files_fts JOIN files f ON f.id = files_fts.rowid
         WHERE files_fts MATCH :m AND {elig} ORDER BY bm25(files_fts) LIMIT :pool"
    );
    lists.push(run_leg(
        conn,
        (&sql, None),
        q,
        src,
        (&and_m, &or_m),
        pool,
        |h| h.file_id,
    )?);
    let mut fused = rrf(&lists);
    fused.truncate(pool);
    Ok(fused)
}

/// `qvec` feeds the meaning leg; `None` (no usable query token) skips it, leaving words only.
/// `mode=Meaning` with `field` title/path cannot use vectors, so it runs words over
/// `files_fts` only. `mode=Meaning` with `field=Any` runs the meaning leg alone.
/// One snapshot per call; the public store re-checks its gate here.
pub fn search(store: &Store, q: &Query, qvec: Option<&[i8; DIM]>) -> Res<Vec<Hit>> {
    let _snapshot = store.begin()?;
    search_in_snapshot(store, q, qvec)
}

/// The folder argument as the SQL expects it: absolute, no trailing `/`.
pub fn norm_folder(folder: Option<&str>) -> Res<Option<&str>> {
    match folder {
        Some(f) if !f.starts_with('/') => Err("folder must be an absolute path".into()),
        f => Ok(f.map(|f| f.trim_end_matches('/'))),
    }
}

/// `search` inside a snapshot the caller holds (`Store::begin`), so the caller can read
/// hit details from the same snapshot.
pub fn search_in_snapshot(store: &Store, q: &Query, qvec: Option<&[i8; DIM]>) -> Res<Vec<Hit>> {
    store.gate()?;
    norm_folder(q.folder)?;
    let limit = q.limit.clamp(1, 50);
    if q.field == Field::Symbol {
        return symbol_list(store, q, limit);
    }
    let pool = limit.saturating_mul(4);
    let conns: Vec<(u8, &Connection)> = std::iter::once((0, &store.public))
        .chain(store.private.as_ref().map(|c| (1, c)))
        .collect();
    let mut lists: Vec<Vec<Hit>> = Vec::new();
    if q.mode != SearchMode::Meaning || q.field != Field::Any {
        for &(src, conn) in &conns {
            lists.push(words_list(store, conn, src, q, pool)?);
        }
    }
    if let (true, Some(qvec)) = (q.mode != SearchMode::Words && q.field == Field::Any, qvec) {
        let v: Vec<u8> = qvec.iter().map(|&x| x as u8).collect();
        let mut all = Vec::new();
        for &(src, conn) in &conns {
            all.extend(meaning_leg(store, conn, src, q, &v, pool)?);
        }
        all.sort_by_key(|a| std::cmp::Reverse(a.1)); // stable: public first on ties
        all.truncate(pool);
        lists.push(all.into_iter().map(|(h, _)| h).collect());
    }
    let by_key: HashMap<&Hit, &Hit> = lists.iter().flatten().map(|h| (h, h)).collect();
    let mut hits: Vec<Hit> = rrf(&lists)
        .into_iter()
        .map(|h| by_key[&h].clone())
        .collect();
    hits.truncate(limit);
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::path_hash;
    use crate::config::Config;
    use crate::db::tests::tmp;
    use std::path::{Path, PathBuf};

    fn vec_of(hot: usize) -> Vec<u8> {
        let mut v = vec![0u8; DIM];
        v[hot] = 100;
        v[(hot + 1) % DIM] = 20;
        v
    }

    struct Fx {
        dir: PathBuf,
        w: Store,
    }

    impl Fx {
        fn new(name: &str) -> Fx {
            let dir = tmp(name);
            let w = Store::open(&dir, StoreMode::Writer).unwrap();
            for p in ["/home/x", "/home/x/priv"] {
                let h = path_hash(Path::new(p)).unwrap();
                w.public
                    .execute(
                        "INSERT INTO validated VALUES(?, 0)",
                        [h.as_bytes().as_slice()],
                    )
                    .unwrap();
            }
            Fx { dir, w }
        }

        fn store(&self, mode: StoreMode) -> Store {
            let s = Store::open(&self.dir, mode).unwrap();
            let cfg: Config = toml::from_str(
                "state_dir = \"/state\"\n[[root]]\nname=\"h\"\npath=\"/home/x\"\ntier=\"public\"\n\
                 [[root]]\nname=\"p\"\npath=\"/home/x/priv\"\ntier=\"private\"\n",
            )
            .unwrap();
            s.set_config(cfg);
            s
        }

        fn search(&self, mode: StoreMode, q: &Query, v: Option<&[i8; DIM]>) -> Res<Vec<Hit>> {
            search(&self.store(mode), q, v)
        }
    }

    fn add_titled(conn: &Connection, abspath: &str, title: &str, text: &str, hot: usize) {
        conn.execute(
            "INSERT INTO files(root_id, relpath, abspath, title, type, mtime_ns, state) VALUES('h', ?1, ?1, ?2, 'text', 1, 'ok')",
            [abspath, title],
        )
        .unwrap();
        let fid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO chunks(file_id, ord, text, vec) VALUES(?1, 0, ?2, ?3)",
            rusqlite::params![fid, text, vec_of(hot)],
        )
        .unwrap();
        let cid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO chunks_fts(rowid, text) VALUES(?1, ?2)",
            rusqlite::params![cid, text],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO files_fts(rowid, title, path) VALUES(?1, ?2, ?3)",
            rusqlite::params![fid, title, abspath],
        )
        .unwrap();
    }

    fn add(conn: &Connection, abspath: &str, text: &str, hot: usize) {
        add_titled(conn, abspath, abspath, text, hot);
    }

    fn q<'a>(text: &'a str, mode: SearchMode) -> Query<'a> {
        Query {
            text,
            mode,
            field: Field::Any,
            folder: None,
            file_type: None,
            after_ns: None,
            before_ns: None,
            limit: 1,
        }
    }

    fn qv(hot: usize) -> [i8; DIM] {
        vec_of(hot)
            .iter()
            .map(|&x| x as i8)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap()
    }

    const PUB: StoreMode = StoreMode::PublicOnly;

    fn publish(dir: &Path, conn: &Connection, tier: &str) {
        let mut stmt = conn
            .prepare("SELECT id, file_id, vec FROM chunks ORDER BY id")
            .unwrap();
        let rows = stmt
            .query_map([], |r| {
                let v: Vec<u8> = r.get(2)?;
                Ok((r.get(0)?, r.get(1)?, crate::vecfile::sign_bits(&v).unwrap()))
            })
            .unwrap();
        crate::vecfile::write(
            &dir.join(format!("vec1-{tier}.bin")),
            rows.map(Result::unwrap),
        )
        .unwrap();
    }

    #[test]
    fn mapped_rerank_uses_chunk_primary_key() {
        let fx = Fx::new("mapped-plan");
        let sql = format!("EXPLAIN QUERY PLAN {}", meaning_sql(PUB, true));
        let mut stmt = fx.w.public.prepare(&sql).unwrap();
        let mut rows = stmt.raw_query();
        let mut details = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            details.push(row.get::<_, String>(3).unwrap());
        }
        eprintln!("{}", details.join("\n"));
        assert!(
            details
                .iter()
                .any(|d| d.contains("SEARCH c USING INTEGER PRIMARY KEY"))
        );
    }

    #[test]
    fn fallback_when_missing() {
        let fx = Fx::new("fallback-missing");
        add(&fx.w.public, "/home/x/far", "", 4);
        add(&fx.w.public, "/home/x/near", "", 5);
        let store = fx.store(PUB);
        let _snapshot = store.begin().unwrap();
        let query = q("", SearchMode::Meaning);
        let v = vec_of(5);
        let path = fx.dir.join("vec1-public.bin");
        crate::vecfile::write(&path, std::iter::empty()).unwrap();
        assert!(
            meaning_leg(&store, &store.public, 0, &query, &v, 4)
                .unwrap()
                .is_empty()
        );
        let sql = format!("SELECT f.id, c.id, f.abspath, dot_i8(c.vec,:v) AS s FROM chunks c JOIN files f ON f.id=c.file_id
                           WHERE c.vec IS NOT NULL AND {} ORDER BY s DESC LIMIT :pool", eligible(PUB));
        let expected = run(&store.public, &sql, &query, 0, &[(":v", &v)], 4).unwrap();
        assert_eq!(expected.len(), 2);
        let mut exact = fx.store(PUB);
        exact.vector_search = VectorSearch::Exact;
        let _exact_snapshot = exact.begin().unwrap();
        assert_eq!(
            meaning_leg(&exact, &exact.public, 0, &query, &v, 4).unwrap(),
            expected
        );
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            meaning_leg(&store, &store.public, 0, &query, &v, 4).unwrap(),
            expected
        );
    }

    #[test]
    fn public_never_opens_private() {
        let fx = Fx::new("public-side-only");
        add(&fx.w.public, "/home/x/a", "", 5);
        let private = fx.dir.join("vec1-private.bin");
        crate::vecfile::write(&private, std::iter::empty()).unwrap();
        let store = fx.store(PUB);
        assert!(store.vectors(crate::config::Tier::Private).is_none());
        let hits = || search(&store, &q("", SearchMode::Meaning), Some(&qv(5))).unwrap();
        assert_eq!(hits()[0].abspath, "/home/x/a");
        std::os::unix::fs::symlink(private, fx.dir.join("vec1-public.bin")).unwrap();
        assert_eq!(hits()[0].abspath, "/home/x/a");
    }

    #[test]
    fn mapped_leg_skips_ineligible() {
        for (case, path, folder, ty) in [
            ("hidden", "/home/x/.env", None, None),
            ("tier", "/home/x/priv/a", None, None),
            ("folder", "/home/x/out/a", Some("/home/x/in"), None),
            ("type", "/home/x/in/wrong", None, Some("pdf")),
        ] {
            let fx = Fx::new(&format!("mapped-{case}"));
            let c = &fx.w.public;
            add(c, path, "", 5);
            c.execute_batch(
                "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<299)
                INSERT INTO chunks(file_id, vec) SELECT file_id, vec FROM chunks, n WHERE id=1",
            )
            .unwrap();
            add(c, "/home/x/in/keep", "", 4);
            c.execute("UPDATE files SET type='pdf' WHERE id=2", [])
                .unwrap();
            publish(&fx.dir, c, "public");
            let mut query = q("", SearchMode::Meaning);
            query.folder = folder;
            query.file_type = ty;
            let hits = fx.search(PUB, &query, Some(&qv(5))).unwrap();
            assert_eq!(hits[0].abspath, "/home/x/in/keep", "{case}");
        }
    }

    #[test]
    fn eligible_bits_cache_follows_writes_and_config() {
        let fx = Fx::new("bits-cache");
        add(&fx.w.public, "/home/x/a", "", 5);
        publish(&fx.dir, &fx.w.public, "public");
        let reader = fx.store(PUB);
        let paths = |r: &Store| -> Vec<String> {
            let mut query = q("", SearchMode::Meaning);
            query.limit = 10;
            search(r, &query, Some(&qv(5)))
                .unwrap()
                .into_iter()
                .map(|h| h.abspath)
                .collect()
        };
        assert_eq!(paths(&reader), ["/home/x/a"]);
        // A file added by another connection is found: data_version refreshes the bitset.
        add(&fx.w.public, "/home/x/b", "", 5);
        publish(&fx.dir, &fx.w.public, "public");
        assert_eq!(paths(&reader).len(), 2);
        // A config change without any write refreshes it too.
        reader.set_config(
            toml::from_str("state_dir = \"/state\"\n[[root]]\nname=\"p\"\npath=\"/home/x/priv\"\ntier=\"private\"\n")
                .unwrap(),
        );
        assert!(paths(&reader).is_empty());
        // A write while hidden caches an empty bitset; widening the config again, with no
        // further write, must not reuse it.
        add(&fx.w.public, "/home/x/c", "", 5);
        publish(&fx.dir, &fx.w.public, "public");
        assert!(paths(&reader).is_empty());
        let original = toml::from_str(
            "state_dir = \"/state\"\n[[root]]\nname=\"h\"\npath=\"/home/x\"\ntier=\"public\"\n",
        );
        reader.set_config(original.unwrap());
        assert_eq!(paths(&reader).len(), 3);
    }

    #[test]
    fn writer_store_never_reuses_a_bitset() {
        let fx = Fx::new("bits-writer");
        add(&fx.w.public, "/home/x/a", "", 5);
        publish(&fx.dir, &fx.w.public, "public");
        let w = Store::open(&fx.dir, StoreMode::Writer).unwrap();
        w.set_config(
            toml::from_str(
                "state_dir = \"/state\"\n[[root]]\nname=\"h\"\npath=\"/home/x\"\ntier=\"public\"\n",
            )
            .unwrap(),
        );
        let mut query = q("", SearchMode::Meaning);
        query.limit = 10;
        assert_eq!(search(&w, &query, Some(&qv(5))).unwrap().len(), 1);
        add(&w.public, "/home/x/b", "", 5); // a commit on the searching connection itself
        publish(&fx.dir, &w.public, "public");
        assert_eq!(search(&w, &query, Some(&qv(5))).unwrap().len(), 2);
    }

    #[test]
    fn reader_during_rewrite() {
        let fx = Fx::new("snapshot-rewrite");
        let c = &fx.w.public;
        add(c, "/home/x/ok", "", 5);
        add(c, "/home/x/.env", "", 5);
        add(c, "/home/x/stable", "", 5);
        publish(&fx.dir, c, "public");
        let reader = fx.store(PUB);
        let (request, next) = std::sync::mpsc::channel();
        let (done, published) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            for i in 0..50 {
                next.recv().unwrap();
                let tx = fx.w.public.unchecked_transaction().unwrap();
                tx.execute("UPDATE chunks SET file_id=CASE file_id WHEN 1 THEN 2 WHEN 2 THEN 1 ELSE 3 END, vec=?",
                    [vec_of(4 + i % 2)]).unwrap();
                tx.commit().unwrap();
                publish(&fx.dir, &fx.w.public, "public");
                done.send(()).unwrap();
            }
        });
        let mut query = q("", SearchMode::Meaning);
        query.limit = 4;
        let sql = format!(
            "SELECT dot_i8(c.vec, :v) FROM chunks c JOIN files f ON f.id=c.file_id
                           WHERE c.id=:cid AND f.id=:fid AND f.abspath=:path AND {}",
            eligible(PUB)
        );
        for _ in 0..50 {
            let _snapshot = reader.begin().unwrap();
            request.send(()).unwrap();
            published.recv().unwrap();
            let hits = search_in_snapshot(&reader, &query, Some(&qv(5))).unwrap();
            let scored = meaning_leg(&reader, &reader.public, 0, &query, &vec_of(5), 16).unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].abspath, "/home/x/stable");
            assert_eq!(scored.len(), hits.len());
            for (hit, score) in scored {
                assert!(hits.contains(&hit));
                let expected: i64 = reader.public.query_row(&sql, rusqlite::named_params! {
                    ":cid": hit.chunk_id, ":fid": hit.file_id, ":path": hit.abspath, ":v": vec_of(5),
                    ":folder": query.folder, ":ty": query.file_type, ":after": query.after_ns, ":before": query.before_ns,
                }, |r| r.get(0)).unwrap();
                assert_eq!(score, expected);
            }
        }
        writer.join().unwrap();
    }

    #[test]
    fn nearest_first_and_filter_before_limit() {
        let fx = Fx::new("meaning");
        // Query qv(5): hot-5 rows score 10400, hot-4 scores 2000, hot-200 scores 0.
        // The 20 ineligible rows are the globally nearest; filtering after LIMIT finds nothing.
        for i in 0..20 {
            add(&fx.w.public, &format!("/home/x/near/{i}.txt"), "zzz", 5);
        }
        add(&fx.w.public, "/home/x/far/a.txt", "zzz", 4);
        add(&fx.w.public, "/home/x/far/b.txt", "zzz", 200);
        let mut query = q("", SearchMode::Meaning);
        let unfiltered = fx.search(PUB, &query, Some(&qv(5))).unwrap();
        assert!(unfiltered[0].abspath.starts_with("/home/x/near/"));
        query.folder = Some("/home/x/far");
        let hits = fx.search(PUB, &query, Some(&qv(5))).unwrap();
        assert_eq!(hits[0].abspath, "/home/x/far/a.txt");
        query.folder = Some("/home/x/fa"); // component-wise prefix
        assert!(fx.search(PUB, &query, Some(&qv(5))).unwrap().is_empty());
        query.folder = Some("/home/x/FAR"); // case-sensitive
        assert!(fx.search(PUB, &query, Some(&qv(5))).unwrap().is_empty());
        for bad in ["", "far"] {
            query.folder = Some(bad);
            assert!(fx.search(PUB, &query, Some(&qv(5))).is_err());
        }
    }

    #[test]
    fn hidden_rows_never_returned() {
        let fx = Fx::new("hidden");
        add(&fx.w.public, "/home/x/.env", "needle", 5);
        add(&fx.w.public, "/home/x/priv/n.txt", "needle", 5); // private tier in public DB
        add(&fx.w.public, "/elsewhere/n.txt", "needle", 5);
        for mode in [SearchMode::Words, SearchMode::Meaning, SearchMode::Hybrid] {
            assert!(
                fx.search(PUB, &q("needle", mode), Some(&qv(5)))
                    .unwrap()
                    .is_empty()
            );
        }
        add(&fx.w.public, "/home/x/ok.txt", "needle", 5);
        assert_eq!(
            fx.search(PUB, &q("needle", SearchMode::Hybrid), Some(&qv(5)))
                .unwrap()[0]
                .abspath,
            "/home/x/ok.txt"
        );
    }

    #[test]
    fn failed_rows_are_not_searchable() {
        let fx = Fx::new("failedrows");
        add(&fx.w.public, "/home/x/f.txt", "needle", 5);
        fx.w.public
            .execute("UPDATE files SET state = 'failed'", [])
            .unwrap();
        for mode in [SearchMode::Words, SearchMode::Meaning, SearchMode::Hybrid] {
            assert!(
                fx.search(PUB, &q("needle", mode), Some(&qv(5)))
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn words_are_whole_tokens_and_meaning_title_runs_words() {
        let fx = Fx::new("words");
        add(&fx.w.public, "/home/x/a.txt", "running fast", 1);
        assert!(
            fx.search(PUB, &q("run", SearchMode::Words), None)
                .unwrap()
                .is_empty()
        );
        let phrase = q("\"running fast\"", SearchMode::Words);
        assert_eq!(fx.search(PUB, &phrase, None).unwrap().len(), 1);
        let mut t = q("a.txt", SearchMode::Words);
        t.field = Field::Title;
        assert_eq!(fx.search(PUB, &t, None).unwrap().len(), 1);
        t.mode = SearchMode::Meaning; // title field: words over files_fts, no vectors
        assert_eq!(fx.search(PUB, &t, Some(&qv(1))).unwrap().len(), 1);
        // meaning with field=any and no query vector: nothing, and no words fallback
        assert!(
            fx.search(PUB, &q("running", SearchMode::Meaning), None)
                .unwrap()
                .is_empty()
        );
        // hybrid without a vector is words only
        assert_eq!(
            fx.search(PUB, &q("running", SearchMode::Hybrid), None)
                .unwrap()
                .len(),
            1
        );
        // limit 0 clamps to 1, huge limit to 50
        let mut l = q("running", SearchMode::Words);
        l.limit = 0;
        assert_eq!(fx.search(PUB, &l, None).unwrap().len(), 1);
        l.limit = usize::MAX;
        assert_eq!(fx.search(PUB, &l, None).unwrap().len(), 1);
    }

    #[test]
    fn query_text_is_sanitised() {
        assert_eq!(
            fts_expr("a\0b \u{7}c"),
            Some(("\"ab\" AND \"c\"".into(), "\"ab\" OR \"c\"".into()))
        );
        assert_eq!(
            fts_expr("x \"y z"),
            Some((
                "\"x\" AND \"y\" AND \"z\"".into(),
                "\"x\" OR \"y\" OR \"z\"".into()
            ))
        );
        assert_eq!(
            fts_expr("x \"y z\" w"),
            Some((
                "\"x\" AND \"y z\" AND \"w\"".into(),
                "\"x\" OR \"y z\" OR \"w\"".into()
            ))
        );
        assert_eq!(fts_expr("\0\""), None);
    }

    #[test]
    fn stopwords_sorted_for_binary_search() {
        assert!(STOPWORDS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn stopwords_with_punctuation_dropped() {
        let (and, _) = fts_expr("nginx for?").unwrap();
        assert_eq!(and, "\"nginx\"");
    }

    #[test]
    fn stopwords_dropped() {
        assert_eq!(
            fts_expr("how to configure nginx"),
            Some((
                "\"configure\" AND \"nginx\"".into(),
                "\"configure\" OR \"nginx\"".into()
            ))
        );
    }

    #[test]
    fn all_stopwords_kept() {
        assert_eq!(
            fts_expr("the who"),
            Some(("\"the\" AND \"who\"".into(), "\"the\" OR \"who\"".into()))
        );
    }

    #[test]
    fn quoted_phrase_with_stopwords() {
        assert_eq!(
            fts_expr("\"the who\" and the"),
            Some(("\"the who\"".into(), "\"the who\"".into()))
        );
    }

    #[test]
    fn phrase_unchanged() {
        assert_eq!(
            fts_expr("\"how to configure\""),
            Some(("\"how to configure\"".into(), "\"how to configure\"".into()))
        );
    }

    #[test]
    fn ranked_first_never_loses_an_eligible_row() {
        // limit 1 -> pool 4 -> the fast query sees the top 32 matches only; 40 stronger
        // matches outside the folder must not hide the one inside it.
        let fx = Fx::new("rank_first");
        for i in 0..40 {
            add(
                &fx.w.public,
                &format!("/home/x/a/{i}.txt"),
                "gamma gamma gamma",
                1,
            );
        }
        add(
            &fx.w.public,
            "/home/x/b/weak.txt",
            "gamma and many other words here",
            1,
        );
        let mut query = q("gamma", SearchMode::Words);
        query.limit = 1;
        query.folder = Some("/home/x/b");
        let hits = fx.search(PUB, &query, None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].abspath, "/home/x/b/weak.txt");
    }

    #[test]
    fn and_matches_rank_first() {
        let fx = Fx::new("and_first");
        for i in 0..8 {
            add(&fx.w.public, &format!("/home/x/c{i}.txt"), "alpha", 1);
        }
        add(&fx.w.public, "/home/x/both.txt", "alpha beta", 1);
        add(&fx.w.public, "/home/x/rare.txt", "beta beta beta", 1);
        let mut query = q("alpha beta", SearchMode::Words);
        query.limit = 10;
        let hits = fx.search(PUB, &query, None).unwrap();
        assert_eq!(hits[0].abspath, "/home/x/both.txt");
        assert!(hits.iter().any(|h| h.abspath == "/home/x/rare.txt"));
    }

    #[test]
    fn rrf_orders_and_merges_two_words_lists() {
        assert_eq!(
            rrf(&[vec!["a", "b", "c"], vec!["b", "c", "a"]]),
            vec!["b", "a", "c"]
        );
        let out = rrf(&[vec!["p1", "p2"], vec!["v1", "v2"], vec!["v1", "p1"]]);
        assert_eq!(out, vec!["v1", "p1", "p2", "v2"]);
    }

    #[test]
    fn one_words_list_per_db_decides_fusion() {
        // Public A matches chunk text and title; private B chunk text only; merged meaning
        // order is [B, A]. Two words lists for A would push it above B; one list does not.
        let fx = Fx::new("ab");
        add_titled(&fx.w.public, "/home/x/a.txt", "alpha doc", "alpha", 4);
        add_titled(
            fx.w.private.as_ref().unwrap(),
            "/home/x/priv/b.txt",
            "other",
            "alpha",
            5,
        );
        let mut query = q("alpha", SearchMode::Hybrid);
        query.limit = 10;
        let hits = fx.search(StoreMode::Both, &query, Some(&qv(5))).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].abspath, "/home/x/priv/b.txt");
        assert_eq!(hits[1].abspath, "/home/x/a.txt");
    }

    #[test]
    fn both_mode_merges_and_hides_rows_outside_roots() {
        let fx = Fx::new("both");
        add(&fx.w.public, "/home/x/pub.txt", "shared", 5);
        let p = fx.w.private.as_ref().unwrap();
        add(p, "/home/x/priv/sec.txt", "shared", 6);
        add(p, "/elsewhere/leak.txt", "shared", 6);
        let mut query = q("shared", SearchMode::Hybrid);
        query.limit = 10;
        let hits = fx.search(StoreMode::Both, &query, Some(&qv(6))).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].src, 1);
        assert!(hits.iter().all(|h| h.abspath != "/elsewhere/leak.txt"));
    }

    #[test]
    fn public_search_checks_the_gate_itself() {
        let fx = Fx::new("gate");
        add(&fx.w.public, "/home/x/a.txt", "needle", 5);
        let query = q("needle", SearchMode::Words);
        assert_eq!(fx.search(PUB, &query, None).unwrap().len(), 1);
        fx.w.public.execute("DELETE FROM validated", []).unwrap(); // unvalidated paths
        let err = fx.search(PUB, &query, None).unwrap_err();
        assert_eq!(err.to_string(), crate::auth::PUBLIC_CHECKING);
        assert_eq!(fx.search(StoreMode::Both, &query, None).unwrap().len(), 1); // private never closes
        // a config_error root recorded in the DB closes the public tools too
        let h = path_hash(Path::new("/home/x")).unwrap();
        let hp = path_hash(Path::new("/home/x/priv")).unwrap();
        for x in [h, hp] {
            fx.w.public
                .execute(
                    "INSERT INTO validated VALUES(?, 0)",
                    [x.as_bytes().as_slice()],
                )
                .unwrap();
        }
        assert_eq!(fx.search(PUB, &query, None).unwrap().len(), 1);
        fx.w.public
            .execute(
                "INSERT INTO roots(name, state) VALUES('h', 'config_error')",
                [],
            )
            .unwrap();
        assert!(fx.search(PUB, &query, None).is_err());
    }

    fn add_sym(conn: &Connection, abspath: &str, ty: &str, name: &str, container: Option<&str>) {
        conn.execute(
            "INSERT INTO files(root_id, relpath, abspath, title, type, mtime_ns, state)
             VALUES('h', ?1, ?1, ?1, ?2, 1, 'ok')",
            [abspath, ty],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO symbols(file_id, name, container, start, end, signature)
             VALUES(?1, ?2, ?3, 3, 9, 'fn x()')",
            rusqlite::params![conn.last_insert_rowid(), name, container],
        )
        .unwrap();
    }

    fn sq(text: &str) -> Query<'_> {
        Query {
            field: Field::Symbol,
            limit: 10,
            ..q(text, SearchMode::Hybrid)
        }
    }

    fn paths(hits: &[Hit]) -> Vec<&str> {
        hits.iter().map(|h| h.abspath.as_str()).collect()
    }

    #[test]
    fn parse_symbol_forms() {
        assert_eq!(parse_symbol("open"), (None, "open"));
        assert_eq!(parse_symbol("Store::open"), (Some("Store"), "open"));
        assert_eq!(parse_symbol("Store.open"), (Some("Store"), "open"));
        assert_eq!(parse_symbol("Store#open"), (Some("Store"), "open"));
        assert_eq!(parse_symbol("fn open"), (None, "open"));
        assert_eq!(parse_symbol("a::b.c"), (Some("a::b"), "c"));
        assert_eq!(parse_symbol("Store::"), (Some("Store"), ""));
        assert_eq!(parse_symbol("  "), (None, ""));
    }

    #[test]
    fn symbol_exact_case_first_then_shorter_path() {
        let fx = Fx::new("sym-order");
        add_sym(&fx.w.public, "/home/x/a/long/m.rs", "code", "Open", None);
        add_sym(&fx.w.public, "/home/x/aaa/c.rs", "code", "open", None);
        add_sym(&fx.w.public, "/home/x/b.rs", "code", "open", None);
        add_sym(&fx.w.public, "/home/x/z.rs", "code", "opener", None);
        let hits = fx.search(PUB, &sq("open"), None).unwrap();
        assert_eq!(
            paths(&hits),
            ["/home/x/b.rs", "/home/x/aaa/c.rs", "/home/x/a/long/m.rs"]
        );
        assert!(
            hits.iter()
                .all(|h| h.symbol_id.is_some() && h.chunk_id.is_none())
        );
        assert!(fx.search(PUB, &sq("Store::"), None).unwrap().is_empty());
    }

    #[test]
    fn symbol_qualified_and_filtered() {
        let fx = Fx::new("sym-filter");
        add_sym(&fx.w.public, "/home/x/s.rs", "code", "open", Some("Store"));
        add_sym(&fx.w.public, "/home/x/o.rs", "code", "open", Some("Other"));
        add_sym(&fx.w.public, "/home/x/sub/t.txt", "text", "open", None);
        let p = |text| paths(&fx.search(PUB, &sq(text), None).unwrap()).join(",");
        assert_eq!(p("Store::open"), "/home/x/s.rs");
        assert_eq!(p("store.open"), "/home/x/s.rs");
        assert_eq!(p("fn open"), "/home/x/o.rs,/home/x/s.rs,/home/x/sub/t.txt");
        let typed = Query {
            file_type: Some("text"),
            ..sq("open")
        };
        assert_eq!(
            paths(&fx.search(PUB, &typed, None).unwrap()),
            ["/home/x/sub/t.txt"]
        );
        let folder = Query {
            folder: Some("/home/x/sub"),
            ..sq("open")
        };
        assert_eq!(
            paths(&fx.search(PUB, &folder, None).unwrap()),
            ["/home/x/sub/t.txt"]
        );
    }

    #[test]
    fn symbol_ineligible_rows_never_ranked() {
        let fx = Fx::new("sym-hidden");
        add_sym(&fx.w.public, "/home/x/priv/p.rs", "code", "secret_fn", None); // now private
        add_sym(&fx.w.public, "/home/x/.env", "code", "secret_fn", None); // denied
        add_sym(&fx.w.public, "/elsewhere/e.rs", "code", "secret_fn", None); // no root
        assert!(fx.search(PUB, &sq("secret_fn"), None).unwrap().is_empty());
        add_sym(&fx.w.public, "/home/x/ok.rs", "code", "secret_fn", None);
        assert_eq!(
            paths(&fx.search(PUB, &sq("secret_fn"), None).unwrap()),
            ["/home/x/ok.rs"]
        );
    }

    #[test]
    fn symbol_merges_tiers_by_rank() {
        let fx = Fx::new("sym-tiers");
        add_sym(&fx.w.public, "/home/x/long/path/a.rs", "code", "run", None);
        add_sym(
            fx.w.private.as_ref().unwrap(),
            "/home/x/priv/b.rs",
            "code",
            "run",
            None,
        );
        let hits = fx.search(StoreMode::Both, &sq("run"), None).unwrap();
        assert_eq!(
            paths(&hits),
            ["/home/x/priv/b.rs", "/home/x/long/path/a.rs"]
        );
        assert_eq!(hits[0].src, 1);
        assert_eq!(
            paths(&fx.search(PUB, &sq("run"), None).unwrap()),
            ["/home/x/long/path/a.rs"]
        );
    }
}
