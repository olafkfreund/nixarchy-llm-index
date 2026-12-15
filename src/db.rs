//! SQLite storage: `public.db` and `private.db` with one schema, plus the `dot_i8` and
//! `visible` scalar functions. A public-only store never opens or can attach `private.db`.

use std::collections::HashMap;
use std::error::Error;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::functions::FunctionFlags;
use rusqlite::limits::Limit;
use rusqlite::{Connection, OpenFlags};

use crate::auth::{self, RootState, RootStates, Validated};
use crate::config::{Config, Tier};
use crate::vecfile::Mapped;

type Res<T> = Result<T, Box<dyn Error>>;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS roots(name TEXT PRIMARY KEY, path TEXT, kind TEXT, share_id TEXT,
  state TEXT, reason TEXT, last_scan INTEGER, queued INTEGER, done INTEGER, skipped_symlinks INTEGER);
CREATE TABLE IF NOT EXISTS files(id INTEGER PRIMARY KEY, root_id TEXT NOT NULL, relpath TEXT NOT NULL,
  abspath TEXT NOT NULL, title TEXT, type TEXT, size INTEGER, mtime_ns INTEGER, blake3 BLOB,
  state TEXT, reason TEXT, reextract INTEGER, UNIQUE(root_id, relpath));
CREATE TABLE IF NOT EXISTS chunks(id INTEGER PRIMARY KEY, file_id INTEGER NOT NULL, ord INTEGER,
  kind TEXT, start INTEGER, end INTEGER, decl_start INTEGER, decl_end INTEGER,
  heading_or_symbol TEXT, text TEXT, vec BLOB);
CREATE INDEX IF NOT EXISTS chunks_file ON chunks(file_id, ord);
CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(text, tokenize='unicode61 remove_diacritics 2');
CREATE VIRTUAL TABLE IF NOT EXISTS files_fts USING fts5(title, path, tokenize='unicode61 remove_diacritics 2');
CREATE TABLE IF NOT EXISTS validated(path_blake3 BLOB PRIMARY KEY, config_error INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS meta(model_rev TEXT, schema_version INTEGER);
CREATE TABLE IF NOT EXISTS symbols(id INTEGER PRIMARY KEY, file_id INTEGER NOT NULL,
  name TEXT NOT NULL, container TEXT, start INTEGER, end INTEGER, signature TEXT);
CREATE INDEX IF NOT EXISTS symbols_name ON symbols(name COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS symbols_file ON symbols(file_id);
CREATE TRIGGER IF NOT EXISTS symbols_follow_files AFTER DELETE ON files
  BEGIN DELETE FROM symbols WHERE file_id = old.id; END;
";
const PRIVATE_ONLY: &str =
    "CREATE TABLE IF NOT EXISTS config_errors(path TEXT PRIMARY KEY, reason TEXT);";

/// `Writer` (the indexer) creates files 0600, sets WAL and the schema. Readers open
/// read-only with `query_only` and never run DDL.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Mode {
    PublicOnly,
    Both,
    Writer,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum VectorSearch {
    Mapped,
    MappedQuiet,
    Exact,
}

fn open(path: &Path, mode: Mode, private: bool) -> Res<Connection> {
    let conn = if mode == Mode::Writer {
        // 0600 on creation; the state dir itself is 0700.
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        let conn = Connection::open_with_flags(path, OpenFlags::default())?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "journal_size_limit", 67_108_864)?; // WAL shrinks back after big writes
        conn.execute_batch(SCHEMA)?;
        let has_uuid: i64 = conn.query_row(
            "SELECT count(*) FROM pragma_table_info('roots') WHERE name = 'fs_uuid'",
            [],
            |r| r.get(0),
        )?;
        if has_uuid == 0 {
            conn.execute_batch("ALTER TABLE roots ADD COLUMN fs_uuid TEXT")?;
        }
        let has_reextract: i64 = conn.query_row(
            "SELECT count(*) FROM pragma_table_info('files') WHERE name = 'reextract'",
            [],
            |r| r.get(0),
        )?;
        if has_reextract == 0 {
            conn.execute_batch("ALTER TABLE files ADD COLUMN reextract INTEGER")?;
        }
        conn.execute_batch("DROP TABLE IF EXISTS embed_cache")?; // vectors now live in chunks
        if private {
            conn.execute_batch(PRIVATE_ONLY)?;
        }
        conn
    } else {
        // A symlinked database file is refused (O_NOFOLLOW); sqlite then opens the same path.
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        conn.pragma_update(None, "query_only", 1)?;
        if mode == Mode::PublicOnly {
            let n: i64 = conn.query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'config_errors'",
                [],
                |r| r.get(0),
            )?;
            if n > 0 {
                return Err("public.db must not contain config_errors".into());
            }
        }
        conn
    };
    conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?; // no ATTACH, ever
    conn.create_scalar_function(
        "dot_i8",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let (a, b) = (ctx.get_raw(0), ctx.get_raw(1));
            let (Ok(a), Ok(b)) = (a.as_blob(), b.as_blob()) else {
                return Ok(None);
            };
            if a.len() != crate::embed::DIM || b.len() != crate::embed::DIM {
                return Err(rusqlite::Error::UserFunctionError(
                    "dot_i8 needs two 512-byte blobs".into(),
                ));
            }
            let sum: i32 = a
                .iter()
                .zip(b)
                .map(|(&x, &y)| (x as i8 as i32) * (y as i8 as i32))
                .sum();
            Ok(Some(sum as i64))
        },
    )?;
    Ok(conn)
}

const VISIBLE_CACHE_MAX: usize = 200_000;

#[derive(Default)]
struct State {
    config: Option<Config>,
    states: RootStates,
    validated: Validated,
    cache: HashMap<Box<str>, Option<Tier>>,
    /// Bumped whenever an input of `visible()` changes; keys the eligible-file bitsets.
    epoch: u64,
}

/// Eligible file ids of one tier for an unfiltered search: `(data_version, epoch, bits)`.
pub(crate) type EligibleBits = Option<(i64, u64, Arc<Vec<u64>>)>;

pub struct Store {
    pub mode: Mode,
    pub public: Connection,
    pub private: Option<Connection>,
    pub(crate) vector_search: VectorSearch,
    state: Arc<Mutex<State>>,
    state_dir: PathBuf,
    vecs: Mutex<[Option<Arc<Mapped>>; 2]>,
    pub(crate) eligible_bits: Mutex<[EligibleBits; 2]>,
}

/// One read transaction per connection; ends when dropped.
pub struct Snapshot<'a>(&'a Store);

impl Drop for Snapshot<'_> {
    fn drop(&mut self) {
        for conn in self.0.conns() {
            let _ = conn.execute_batch("COMMIT");
        }
    }
}

impl Store {
    /// `PublicOnly` opens `public.db` only; nothing here can reach `private.db`.
    pub fn open(dir: &Path, mode: Mode) -> Res<Self> {
        let state = Arc::new(Mutex::new(State::default()));
        let open_db = |name: &str, private| -> Res<Connection> {
            let conn = open(&dir.join(name), mode, private)?;
            let st = state.clone();
            // Without a config, nothing is visible. Never SQLITE_DETERMINISTIC: inputs
            // (config, root states) change between calls on the same connection.
            conn.create_scalar_function("visible", 1, FunctionFlags::SQLITE_UTF8, move |ctx| {
                let raw = ctx.get_raw(0);
                let path = raw.as_str()?;
                let mut guard = st.lock().unwrap();
                let tier = if let Some(&tier) = guard.cache.get(path) {
                    tier
                } else {
                    let tier = guard
                        .config
                        .as_ref()
                        .and_then(|c| auth::visible(path, c, &guard.states, &guard.validated));
                    if guard.cache.len() >= VISIBLE_CACHE_MAX {
                        guard.cache.clear();
                    }
                    guard.cache.insert(path.into(), tier);
                    tier
                };
                Ok(tier.map(|t| {
                    if t == Tier::Public {
                        "public"
                    } else {
                        "private"
                    }
                }))
            })?;
            Ok(conn)
        };
        let public = open_db("public.db", false)?;
        let private = if mode == Mode::PublicOnly {
            None
        } else {
            Some(open_db("private.db", true)?)
        };
        Ok(Self {
            mode,
            public,
            private,
            vector_search: VectorSearch::Mapped,
            state,
            state_dir: dir.to_owned(),
            vecs: Mutex::default(),
            eligible_bits: Mutex::default(),
        })
    }

    pub fn conns(&self) -> impl Iterator<Item = &Connection> {
        std::iter::once(&self.public).chain(self.private.as_ref())
    }

    pub(crate) fn vectors(&self, tier: Tier) -> Option<Arc<Mapped>> {
        if self.vector_search == VectorSearch::Exact {
            return None;
        }
        let name = match tier {
            Tier::Private if self.mode == Mode::PublicOnly => return None,
            Tier::Private => "vec1-private.bin",
            Tier::Public => "vec1-public.bin",
        };
        let path = self.state_dir.join(name);
        let mut vecs = self.vecs.lock().unwrap();
        let slot = &mut vecs[tier as usize];
        let Ok(meta) = path.symlink_metadata() else {
            *slot = None;
            return None;
        };
        if !meta.is_file() {
            *slot = None;
            return None;
        }
        if slot
            .as_ref()
            .is_none_or(|map| map.id() != (meta.dev(), meta.ino()))
        {
            *slot = Mapped::open(&path).map(Arc::new);
        }
        slot.clone()
    }

    /// The caller's in-memory config; root states and `validated` come from the DBs per call.
    pub fn set_config(&self, config: Config) {
        let mut st = self.state.lock().unwrap();
        st.config = Some(config);
        st.cache.clear();
        st.epoch += 1;
    }

    pub(crate) fn visibility_epoch(&self) -> u64 {
        self.state.lock().unwrap().epoch
    }

    pub fn with_config<R>(&self, f: impl FnOnce(&Config) -> R) -> Option<R> {
        self.state.lock().unwrap().config.as_ref().map(f)
    }

    /// Config became missing or invalid: nothing is visible and the public gate stays closed.
    pub fn clear_config(&self) {
        let mut st = self.state.lock().unwrap();
        st.config = None;
        st.cache.clear();
        st.epoch += 1;
    }

    /// Start of every tool call: open a read transaction on each DB, then load `roots`
    /// states and `validated` inside it, so every leg sees one snapshot.
    pub fn begin(&self) -> Res<Snapshot<'_>> {
        let snap = Snapshot(self);
        for conn in self.conns() {
            conn.execute_batch("BEGIN DEFERRED")?;
        }
        let (mut states, mut validated) = (RootStates::new(), Validated::default());
        for conn in self.conns() {
            let mut stmt = conn.prepare("SELECT name, state FROM roots")?;
            for row in stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })? {
                let (name, st) = row?;
                if st.as_deref() == Some("config_error") {
                    states.insert(name, RootState::ConfigError);
                }
            }
            let mut stmt = conn.prepare("SELECT path_blake3, config_error FROM validated")?;
            for row in stmt.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)))? {
                let (hash, err) = row?;
                let hash =
                    blake3::Hash::from_bytes(hash.try_into().map_err(|_| "bad validated hash")?);
                if err == 0 {
                    validated.ok.insert(hash)
                } else {
                    validated.errors.insert(hash)
                };
            }
        }
        let mut st = self.state.lock().unwrap();
        if st.states != states {
            st.cache.clear();
            st.epoch += 1;
        }
        st.states = states;
        st.validated = validated;
        Ok(snap)
    }

    /// Public server: once per tool call, after `begin`. The private server needs none.
    pub fn gate(&self) -> Result<(), &'static str> {
        if self.mode != Mode::PublicOnly {
            return Ok(());
        }
        let st = self.state.lock().unwrap();
        match st.config.as_ref() {
            Some(c) => auth::public_gate(c, &st.states, &st.validated),
            None => Err(auth::PUBLIC_CHECKING),
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("llm-index-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn public_only_cannot_reach_private() {
        let dir = tmp("attach");
        drop(Store::open(&dir, Mode::Writer).unwrap()); // both files now exist
        let s = Store::open(&dir, Mode::PublicOnly).unwrap();
        assert!(s.private.is_none());
        let attach = format!("ATTACH '{}' AS p", dir.join("private.db").display());
        assert!(s.public.execute_batch(&attach).is_err());
        let tables: i64 = s
            .public
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name='config_errors'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
    }

    #[test]
    fn readers_are_read_only_and_writer_makes_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp("ro");
        assert!(Store::open(&dir, Mode::PublicOnly).is_err()); // a reader never creates files
        drop(Store::open(&dir, Mode::Writer).unwrap());
        let mode = std::fs::metadata(dir.join("public.db"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        for m in [Mode::PublicOnly, Mode::Both] {
            let s = Store::open(&dir, m).unwrap();
            for c in s.conns() {
                assert!(c.execute_batch("INSERT INTO meta VALUES('x', 1)").is_err());
                assert!(c.execute_batch("CREATE TABLE t(a)").is_err());
            }
        }
    }

    #[test]
    fn writer_adds_the_fs_uuid_column_to_an_old_database() {
        let dir = tmp("migrate");
        let old = "CREATE TABLE roots(name TEXT PRIMARY KEY, path TEXT, kind TEXT, share_id TEXT,
          state TEXT, reason TEXT, last_scan INTEGER, queued INTEGER, done INTEGER, skipped_symlinks INTEGER);
          INSERT INTO roots(name, share_id) VALUES('r', 'x')";
        for f in ["public.db", "private.db"] {
            Connection::open(dir.join(f))
                .unwrap()
                .execute_batch(old)
                .unwrap();
        }
        for _ in 0..2 {
            // the second open finds the column and leaves it alone
            let s = Store::open(&dir, Mode::Writer).unwrap();
            let v: Option<String> = s
                .public
                .query_row("SELECT fs_uuid FROM roots WHERE name = 'r'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(v, None);
        }
        // a reader of a database without the column does not write
        let dir = tmp("migrate-ro");
        for f in ["public.db", "private.db"] {
            Connection::open(dir.join(f))
                .unwrap()
                .execute_batch(old)
                .unwrap();
        }
        let s = Store::open(&dir, Mode::Both).unwrap();
        assert!(s.public.prepare("SELECT fs_uuid FROM roots").is_err());
    }

    #[test]
    fn dot_product() {
        let dir = tmp("dot");
        drop(Store::open(&dir, Mode::Writer).unwrap());
        let s = Store::open(&dir, Mode::PublicOnly).unwrap();
        let (a, b) = (vec![2u8; 512], vec![(-3i8) as u8; 512]);
        let d: i64 = s
            .public
            .query_row("SELECT dot_i8(?, ?)", [&a, &b], |r| r.get(0))
            .unwrap();
        assert_eq!(d, -3072);
    }

    fn cfg_with_root() -> Config {
        toml::from_str(
            "state_dir = \"/state\"\n[[root]]\nname = \"h\"\npath = \"/home/x\"\ntier = \"public\"\n",
        )
        .unwrap()
    }

    fn cfg_without_root() -> Config {
        toml::from_str(
            "state_dir = \"/state\"\n[[root]]\nname = \"other\"\npath = \"/other\"\ntier = \"public\"\n",
        )
        .unwrap()
    }

    #[test]
    fn visibility_cache_follows_inputs() {
        let dir = tmp("vis-cache");
        let w = Store::open(&dir, Mode::Writer).unwrap();
        let file = "/home/x/doc.txt";
        let root_hash = auth::path_hash(Path::new("/home/x")).unwrap();
        w.public
            .execute(
                "INSERT INTO roots(name, path, kind, state, last_scan, queued, done, skipped_symlinks) \
                 VALUES('h', '/home/x', 'local', 'ok', 1, 0, 1, 0)",
                [],
            )
            .unwrap();
        w.public
            .execute(
                "INSERT INTO validated(path_blake3, config_error) VALUES(?, 0)",
                [root_hash.as_bytes().as_slice()],
            )
            .unwrap();
        w.public
            .execute(
                "INSERT INTO files(root_id, relpath, abspath, title, type, mtime_ns, state) \
                 VALUES('h', 'doc.txt', ?, 'doc', 'text', 1, 'ok')",
                [file],
            )
            .unwrap();

        let s = Store::open(&dir, Mode::PublicOnly).unwrap();
        let query_file = |s: &Store| -> Option<String> {
            s.public
                .query_row(
                    "SELECT abspath FROM files WHERE visible(abspath) = 'public'",
                    [],
                    |r| r.get(0),
                )
                .ok()
        };
        let sql_visible = |s: &Store, path: &str| -> Option<String> {
            s.public
                .query_row("SELECT visible(?)", [path], |r| r.get(0))
                .unwrap()
        };
        let prime_cached_positive = |s: &Store| {
            let _snap = s.begin().unwrap();
            assert!(s.gate().is_ok());
            assert_eq!(query_file(s).as_deref(), Some(file));
            assert_eq!(
                s.state.lock().unwrap().cache.get(file).copied(),
                Some(Some(Tier::Public))
            );
        };

        // Cached positive -> config without the file's root -> SQL visible() returns NULL.
        s.set_config(cfg_with_root());
        prime_cached_positive(&s);
        s.set_config(cfg_without_root());
        {
            let _snap = s.begin().unwrap();
            assert_eq!(sql_visible(&s, file), None);
            assert_eq!(query_file(&s), None);
        }

        // Back to a valid config -> visible again.
        s.set_config(cfg_with_root());
        prime_cached_positive(&s);

        // Cached positive -> clear_config -> SQL visible() returns NULL and gate closes.
        s.clear_config();
        {
            let _snap = s.begin().unwrap();
            assert_eq!(sql_visible(&s, file), None);
            assert_eq!(s.gate(), Err(auth::PUBLIC_CHECKING));
        }

        // Cached positive -> roots row set to config_error -> not public.
        s.set_config(cfg_with_root());
        prime_cached_positive(&s);
        w.public
            .execute(
                "UPDATE roots SET state = 'config_error' WHERE name = 'h'",
                [],
            )
            .unwrap();
        {
            let _snap = s.begin().unwrap();
            assert_eq!(sql_visible(&s, file), None);
            assert_eq!(query_file(&s), None);
            assert_eq!(s.gate(), Err(auth::PUBLIC_CHECKING));
        }

        // Back to a valid root state -> visible again.
        w.public
            .execute("UPDATE roots SET state = 'ok' WHERE name = 'h'", [])
            .unwrap();
        prime_cached_positive(&s);

        // Cached positive -> validated error row -> gate() errors for the public store,
        // while SQL visible() is unchanged (as today).
        w.public
            .execute(
                "UPDATE validated SET config_error = 1 WHERE path_blake3 = ?",
                [root_hash.as_bytes().as_slice()],
            )
            .unwrap();
        {
            let _snap = s.begin().unwrap();
            assert_eq!(s.gate(), Err(auth::PUBLIC_CHECKING));
            assert_eq!(sql_visible(&s, file).as_deref(), Some("public"));
            assert_eq!(query_file(&s).as_deref(), Some(file));
            assert_eq!(
                sql_visible(&s, "/home/x/uncached.txt").as_deref(),
                Some("public")
            );
        }
    }

    #[test]
    fn cache_is_bounded() {
        let dir = tmp("vis-bound");
        drop(Store::open(&dir, Mode::Writer).unwrap());
        let s = Store::open(&dir, Mode::PublicOnly).unwrap();
        s.set_config(cfg_with_root());
        let _snap = s.begin().unwrap();
        let mut stmt = s.public.prepare("SELECT visible(?)").unwrap();
        for i in 0..=VISIBLE_CACHE_MAX {
            let path = format!("/home/x/f/{i}");
            let tier: Option<String> = stmt.query_row([&path], |r| r.get(0)).unwrap();
            assert_eq!(tier.as_deref(), Some("public"));
        }
        let len = s.state.lock().unwrap().cache.len();
        assert!(
            len <= VISIBLE_CACHE_MAX,
            "cache grew to {len}, expected <= {VISIBLE_CACHE_MAX}"
        );
        assert!(len > 0);
    }
}
