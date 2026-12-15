//! Scheduler: pool, per-share rule, timeouts, abandonment, solo retry, watcher lifecycle.
//! Pure state machine: time, process control and storage are injected, so it never does I/O.
use std::collections::hash_map::Entry as Slot;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::shares::{Derived, ShareBook, Time, Verdict, WorkerId, derive, is_network, verdict};
use super::watchers::{DEGRADED_POLL, WatchState};
use super::{Entry, Event, ExtractedFile, Role, ScanResult, Sink, Spawner, StoredUuid};
use crate::config::Kind;
use crate::proto::{Job, Message, MountIdentity, Share, ValidationResult};
use crate::worker::scan::ReadSeek;

pub const PROGRESS_TIMEOUT: Duration = Duration::from_secs(30);
pub const EXTRACT_TIMEOUT: Duration = Duration::from_secs(30);
pub const SCAN_TIMEOUT: Duration = Duration::from_secs(600);
pub const RETRY: Duration = Duration::from_secs(60);
pub const TOUCH_DELAY: Duration = Duration::from_secs(5);
/// Time a retiring worker gets to exit after `Shutdown` before SIGKILL.
pub const GRACE: Duration = Duration::from_secs(5);
/// An extract worker serves at most this many files / this long while others wait.
const MAX_FILES: u32 = 64;
const MAX_RUN: Duration = Duration::from_secs(60);

/// Current-config check `(root name, relpath) -> may be extracted`, applied right before dispatch.
pub type Allow = Box<dyn Fn(&str, &str) -> bool>;

#[derive(Debug, PartialEq)]
pub struct RootSpec {
    pub name: String,
    pub path: PathBuf,
    pub kind: Kind,
    pub interval: Duration,
    pub share: Option<String>,
    pub adopt_uuid: Option<String>,
}

#[derive(Debug, PartialEq)]
pub struct Params {
    pub workers: usize,
    pub backoff_max: Duration,
}

struct ExtractJob {
    rel: String,
    size: u64,
    mtime: i64,
    started: Time,
    /// Another worker was live at some point while this one ran.
    overlap: bool,
}

#[derive(Default)]
struct ScanBuf {
    entries: Vec<Entry>,
    skipped: Vec<(String, String)>,
}

struct Worker {
    root: usize,
    role: Role,
    abandoned: bool,
    /// Started under an older config: Shutdown sent, output ignored, still counts until reaped.
    retired: bool,
    /// Retired by a config reload: nothing new starts until it is reaped.
    blocks: bool,
    /// Sent a byte/entry Progress during its job; silence from one that never did means stuck I/O.
    progressed: bool,
    /// Shutdown was sent at this time; SIGKILL after `GRACE` if still not reaped.
    closing: Option<Time>,
    served: u32,
    /// Validate jobs: paths not yet answered.
    vleft: usize,
    network: bool,
    solo: bool,
    started: Time,
    last_seen: Time,
    job: Option<ExtractJob>,
    scan: Option<ScanBuf>,
}

struct RootRt {
    spec: RootSpec,
    derived: Derived,
    expected: Option<Share>,
    rejected: Option<Derived>,
    /// A local mount changed under the running service: hold extract and watch until a
    /// scan of the new mount is accepted.
    unconfirmed: bool,
    state: String,
    reason: String,
    scan_due: Time,
    rescan: bool,
    /// No new jobs for this root before this time (root error, identity mismatch).
    hold: Time,
    validate_paths: Vec<String>,
    validate_due: bool,
    validate_at: Time,
    /// Order of `queued`: one entry per file, size and mtime live in the map.
    queue: VecDeque<String>,
    queued: HashMap<String, (u64, i64)>,
    failed: HashMap<String, (u64, i64)>,
    /// Folders the last accepted scan skipped as `worktree` or `cache`.
    skipped_dirs: HashSet<String>,
    retried: HashMap<String, (u64, i64)>,
    busy: Option<(WorkerId, Role)>,
    watch: WatchState,
}

impl RootRt {
    fn under_skipped(&self, rel: &str) -> bool {
        // same prefix rule as store::under_any, without building a set per call
        self.skipped_dirs.contains(rel)
            || rel
                .match_indices('/')
                .any(|(i, _)| self.skipped_dirs.contains(&rel[..i]))
    }

    /// Put a job back at the front; a file already queued is newer (a watch event), so it stays.
    fn requeue(&mut self, rel: String, size: u64, mtime: i64) {
        if let Slot::Vacant(v) = self.queued.entry(rel.clone()) {
            v.insert((size, mtime));
            self.queue.push_front(rel);
        }
    }

    /// Transient and store failures yield to files already waiting.
    fn requeue_back(&mut self, rel: String, size: u64, mtime: i64) {
        if let Slot::Vacant(v) = self.queued.entry(rel.clone()) {
            v.insert((size, mtime));
            self.queue.push_back(rel);
        }
    }
}

pub struct Sched<S, K> {
    pub spawner: S,
    pub sink: K,
    params: Params,
    roots: Vec<RootRt>,
    workers: HashMap<WorkerId, Worker>,
    shares: ShareBook,
    solo: VecDeque<(usize, String, u64, i64)>,
    solo_running: Option<WorkerId>,
    cursor: usize,
    allow: Allow,
}

impl<S: Spawner, K: Sink> Sched<S, K> {
    pub fn new(
        params: Params,
        specs: Vec<RootSpec>,
        mountinfo: &mut impl ReadSeek,
        spawner: S,
        sink: K,
        allow: Allow,
    ) -> Self {
        let roots = specs
            .into_iter()
            .map(|spec| RootRt {
                derived: derive(mountinfo, &spec.path),
                expected: sink.expected_identity(&spec.name),
                rejected: None,
                unconfirmed: false,
                spec,
                state: String::new(),
                reason: String::new(),
                scan_due: Time::ZERO,
                rescan: false,
                hold: Time::ZERO,
                validate_paths: Vec::new(),
                validate_due: true,
                validate_at: Time::ZERO,
                queue: VecDeque::new(),
                queued: HashMap::new(),
                failed: HashMap::new(),
                skipped_dirs: HashSet::new(),
                retried: HashMap::new(),
                busy: None,
                watch: WatchState::default(),
            })
            .collect();
        Self {
            spawner,
            sink,
            params,
            roots,
            workers: HashMap::new(),
            shares: ShareBook::default(),
            solo: VecDeque::new(),
            solo_running: None,
            cursor: 0,
            allow,
        }
    }

    fn network(&self, i: usize) -> bool {
        match self.roots[i].spec.kind {
            Kind::Network => true,
            Kind::Local => false,
            // A root recorded on a network share stays network when the share is unmounted
            // and its path falls through to a local mount.
            Kind::Auto => {
                is_network(&self.roots[i].derived.share.fstype)
                    || self.roots[i]
                        .expected
                        .as_ref()
                        .is_some_and(|e| is_network(&e.fstype))
            }
        }
    }

    fn pool_live(&self) -> usize {
        self.workers
            .values()
            .filter(|w| w.role != Role::Watch && !w.abandoned)
            .count()
    }

    fn set_state(&mut self, i: usize, state: &str, reason: &str) {
        let r = &mut self.roots[i];
        if r.state != state || r.reason != reason {
            r.state = state.into();
            r.reason = reason.into();
            self.sink.root_state(&r.spec.name, state, reason);
        }
    }

    /// Re-derive identities from a changed mountinfo; a live worker is charged against old and new.
    pub fn rederive(&mut self, mountinfo: &mut impl ReadSeek, now: Time) {
        for i in 0..self.roots.len() {
            let d = derive(mountinfo, &self.roots[i].spec.path);
            if d == self.roots[i].derived {
                continue;
            }
            for (id, w) in &self.workers {
                if w.root == i
                    && w.role != Role::Watch
                    && (w.network || is_network(&d.share.fstype))
                {
                    self.shares.charge(&d.share, *id);
                }
            }
            let local = !is_network(&d.share.fstype);
            self.roots[i].derived = d;
            self.roots[i].rejected = None;
            self.roots[i].unconfirmed |= local;
            // a mount that is no longer trusted stops extract and watch now, not at their next job
            if matches!(self.verdict_of(i), Verdict::Mismatch | Verdict::Confirm) {
                self.untrust(i, now);
            }
            // a new mount may end what the hold waited out (mismatch, offline): scan at once
            self.roots[i].hold = now;
            self.request_scan(i, now, Duration::ZERO);
        }
    }

    /// Retire the root's live extract and watch workers and apply the identity verdict.
    fn untrust(&mut self, i: usize, now: Time) {
        let live: Vec<_> = self
            .workers
            .iter()
            .filter(|(_, w)| {
                w.root == i
                    && !w.abandoned
                    && !w.retired
                    && matches!(w.role, Role::Extract | Role::Watch)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in live {
            self.retire(id, now);
        }
        self.check_identity(i, now);
    }

    /// The config changed: swap the policy, retire every worker started under the old one
    /// (Shutdown now, SIGKILL after `GRACE`) and dispatch nothing until they are reaped.
    pub fn reload(&mut self, allow: Allow, now: Time) {
        self.allow = allow;
        let ids: Vec<_> = self
            .workers
            .iter()
            .filter(|(_, w)| !w.abandoned && !w.retired)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.retire(id, now);
            self.workers.get_mut(&id).expect("listed").blocks = true;
        }
    }

    /// Stop a worker for good: its later messages are ignored, its work is handed back,
    /// and it is shut down (SIGKILL after `GRACE`).
    fn retire(&mut self, id: WorkerId, now: Time) {
        {
            let w = self.workers.get_mut(&id).expect("live worker");
            w.retired = true;
            let i = w.root;
            if matches!(self.roots[i].busy, Some((b, _)) if b == id) {
                self.roots[i].busy = None;
            }
            match w.role {
                Role::Extract => {
                    if let Some(j) = w.job.take() {
                        self.roots[i].requeue(j.rel, j.size, j.mtime);
                    }
                }
                Role::Scan => {
                    w.scan = None;
                    self.roots[i].scan_due = now;
                }
                Role::Validate => {
                    w.vleft = 0;
                    self.roots[i].validate_due = true;
                    self.roots[i].validate_at = now;
                }
                Role::Watch => {
                    let r = &mut self.roots[i].watch;
                    r.ready = false;
                    r.degraded = false;
                    r.retry_at = now;
                }
            }
        }
        self.shutdown(id, now);
    }

    /// Per root: its path and the exclusions under it, to be validated now and after changes.
    pub fn set_validate_paths(&mut self, paths: Vec<Vec<String>>) {
        for (r, p) in self.roots.iter_mut().zip(paths) {
            r.validate_paths = p;
            r.validate_due = true;
            r.validate_at = Time::ZERO;
        }
    }

    fn shutdown(&mut self, id: WorkerId, now: Time) {
        if let Some(w) = self.workers.get_mut(&id) {
            w.closing.get_or_insert(now);
        }
        let _ = self.spawner.send(id, &Job::Shutdown);
    }

    /// No new work on a root while one of its workers is abandoned and not yet reaped.
    fn root_blocked(&self, i: usize) -> bool {
        self.workers.values().any(|w| w.root == i && w.abandoned)
    }

    /// Pop the next queued file that the current config still allows; drop the rest.
    fn next_allowed(&mut self, i: usize) -> Option<(String, u64, i64)> {
        loop {
            let r = &mut self.roots[i];
            let rel = r.queue.pop_front()?;
            let (size, mtime) = r.queued.remove(&rel)?;
            let (name, cur) = (&r.spec.name, (size, mtime));
            if (self.allow)(name, &rel)
                && self.sink.known(name, &rel) != Some(cur)
                && r.failed.get(&rel) != Some(&cur)
            {
                return Some((rel, size, mtime));
            }
        }
    }

    fn has_allowed(&mut self, i: usize) -> bool {
        match self.next_allowed(i) {
            Some((rel, size, mtime)) => {
                self.roots[i].requeue(rel, size, mtime);
                true
            }
            None => false,
        }
    }

    fn request_scan(&mut self, i: usize, now: Time, delay: Duration) {
        let r = &mut self.roots[i];
        if matches!(r.busy, Some((_, Role::Scan))) {
            r.rescan = true;
        } else {
            r.scan_due = r.scan_due.min(now.saturating_add(delay));
        }
    }

    fn scan_finished(&mut self, i: usize, now: Time, next: Duration) {
        let r = &mut self.roots[i];
        let d = if r.rescan {
            TOUCH_DELAY.min(next)
        } else {
            next
        };
        r.rescan = false;
        r.scan_due = now.saturating_add(d);
    }

    fn interval_for(&self, i: usize) -> Duration {
        if self.network(i) {
            self.roots[i].spec.interval
        } else {
            self.roots[i].watch.local_interval()
        }
    }

    pub fn handle(&mut self, id: WorkerId, ev: Event, now: Time) {
        match ev {
            Event::Exit => self.reap(id, now),
            Event::WriteStalled => self.abandon(id, "stdin blocked", true, now),
            Event::Msg(m) => self.message(id, m, now),
        }
    }

    fn message(&mut self, id: WorkerId, m: Message, now: Time) {
        let Some(w) = self.workers.get_mut(&id) else {
            return;
        };
        if w.abandoned || w.retired {
            return;
        }
        w.last_seen = now;
        if matches!(m, Message::Progress { .. }) {
            w.progressed = true;
        }
        let (i, role) = (w.root, w.role);
        match m {
            Message::Entry {
                relpath,
                size,
                mtime_ns,
                is_dir,
            } => {
                if let Some(b) = &mut w.scan {
                    b.entries.push(Entry {
                        relpath,
                        size,
                        mtime_ns,
                        is_dir,
                    });
                }
            }
            Message::Skipped { relpath, reason } => {
                if let Some(b) = &mut w.scan {
                    b.skipped.push((relpath, reason));
                }
            }
            Message::ScanDone {
                complete,
                identity_before,
                identity_after,
            } => self.scan_done(id, complete, identity_before, identity_after, now),
            Message::Extracted {
                relpath,
                title,
                r#type,
                blake3,
                chunks,
                symbols,
            } => {
                if let Some(job) = take_job(w, &relpath) {
                    let file = ExtractedFile {
                        relpath,
                        title,
                        r#type,
                        blake3,
                        chunks,
                        symbols,
                        size: job.size,
                        mtime_ns: job.mtime,
                    };
                    if !self.roots[i].under_skipped(&file.relpath)
                        && let Err(e) = self.sink.extracted(&self.roots[i].spec.name, file)
                    {
                        self.store_error(i, &job, &e, now);
                    }
                    self.send_next(id, now);
                }
            }
            Message::Failed { relpath, reason } => {
                if let Some(job) = take_job(w, &relpath) {
                    if reason == "changed" {
                        // the file moved under the worker: keep the row, a scan finds the new state,
                        // but not sooner than RETRY, even if a scan was already due
                        let r = &mut self.roots[i];
                        if matches!(r.busy, Some((_, Role::Scan))) {
                            r.rescan = true;
                        } else {
                            r.scan_due = now.saturating_add(RETRY);
                        }
                    } else if transient(&reason) {
                        // keep the indexed row; try again later, not in a tight loop
                        let r = &mut self.roots[i];
                        r.hold = now + RETRY;
                        r.requeue_back(job.rel, job.size, job.mtime);
                    } else {
                        self.fail(i, &job, &reason, now);
                    }
                    self.send_next(id, now);
                }
            }
            Message::RootError { state, reason } if role != Role::Watch => {
                // protocol: only these two states exist; anything else counts as offline
                let state = if matches!(state.as_str(), "config_error" | "offline") {
                    state
                } else {
                    eprintln!("sched: bad RootError state {state:?} from worker {id:?}");
                    "offline".into()
                };
                w.scan = None;
                let requeue = w.job.take();
                if let Some(j) = requeue {
                    self.roots[i].requeue(j.rel, j.size, j.mtime);
                }
                let r = &mut self.roots[i];
                r.hold = now + RETRY;
                r.scan_due = now + RETRY;
                self.set_state(i, &state, &reason);
                if state == "offline" && self.network(i) {
                    self.share_offline(id, now);
                }
                self.shutdown(id, now);
            }
            Message::Validated { path, result } if role == Role::Validate => {
                w.vleft = w.vleft.saturating_sub(1);
                let done = w.vleft == 0;
                let r = &mut self.roots[i];
                if result == ValidationResult::Pending {
                    r.validate_due = true;
                    r.validate_at = now + RETRY;
                }
                let is_root = Path::new(&path) == r.spec.path;
                self.sink.validated(&path, result);
                if is_root && result == ValidationResult::Eloop {
                    self.set_state(i, "config_error", "symlink in path");
                }
                if done {
                    self.shutdown(id, now);
                }
            }
            Message::WatchReady if role == Role::Watch => {
                self.roots[i].watch.ready = true;
                self.roots[i].watch.degraded = false;
                if self.roots[i].state == "degraded" {
                    self.set_state(i, "ok", "");
                }
            }
            Message::WatchEvent {
                relpath,
                size,
                mtime_ns,
                ..
            } if role == Role::Watch => match (size, mtime_ns) {
                (Some(size), Some(mtime)) => self.queue_one(i, relpath, size, mtime),
                // gone or not a regular file: a deletion is only seen by a scan
                _ => self.request_scan(i, now, TOUCH_DELAY),
            },
            Message::WatchDegraded { reason } if role == Role::Watch => {
                self.mark_degraded(i, &reason, now);
            }
            _ => {}
        }
    }

    fn mark_degraded(&mut self, i: usize, reason: &str, now: Time) {
        self.roots[i].watch.degrade(now);
        self.request_scan(i, now, Duration::ZERO);
        if self.roots[i].state == "ok" || self.roots[i].state.is_empty() {
            self.set_state(i, "degraded", reason);
        }
    }

    /// Record a permanent failure; only a stored one is remembered, a store error retries.
    fn fail(&mut self, i: usize, job: &ExtractJob, reason: &str, now: Time) {
        let r = &mut self.roots[i];
        match self
            .sink
            .failed(&r.spec.name, &job.rel, job.size, job.mtime, reason)
        {
            Ok(()) => {
                r.failed.insert(job.rel.clone(), (job.size, job.mtime));
            }
            Err(e) => self.store_error(i, job, &e, now),
        }
    }

    /// The store refused a result: requeue the job and hold the root, logging once per hold.
    fn store_error(&mut self, i: usize, job: &ExtractJob, error: &str, now: Time) {
        let r = &mut self.roots[i];
        if now >= r.hold {
            eprintln!("sched: store error on {}: {error}", r.spec.name);
        }
        r.hold = now + RETRY;
        r.requeue_back(job.rel.clone(), job.size, job.mtime);
    }

    /// Feed the extract worker its next file, or let it exit.
    fn send_next(&mut self, id: WorkerId, now: Time) {
        let Some(w) = self.workers.get(&id) else {
            return;
        };
        let i = w.root;
        let capped = w.served >= MAX_FILES || now.saturating_sub(w.started) >= MAX_RUN;
        let stop = w.solo
            || now < self.roots[i].hold
            || self.solo.front().is_some_and(|s| !self.solo_held(s.0, now))
            || (capped && self.others_waiting(i, now))
            || !self.may_extract(i, now);
        let next = if stop { None } else { self.next_allowed(i) };
        let Some((rel, size, mtime)) = next else {
            self.shutdown(id, now);
            return;
        };
        let w = self.workers.get_mut(&id).expect("checked");
        w.served += 1;
        w.progressed = false;
        w.last_seen = now;
        w.job = Some(ExtractJob {
            rel: rel.clone(),
            size,
            mtime,
            started: now,
            overlap: false,
        });
        let _ = self.spawner.send(
            id,
            &Job::Extract {
                relpath: rel,
                expected_size: size,
                expected_mtime_ns: mtime,
            },
        );
        self.mark_overlap(id);
    }

    fn others_waiting(&self, i: usize, now: Time) -> bool {
        self.roots.iter().enumerate().any(|(j, r)| {
            j != i
                && r.busy.is_none()
                && (!r.queue.is_empty() || r.scan_due <= now || r.validate_due)
        })
    }

    fn mark_overlap(&mut self, id: WorkerId) {
        let others = self
            .workers
            .iter()
            .any(|(k, w)| *k != id && w.role != Role::Watch && !w.abandoned);
        if others && let Some(j) = self.workers.get_mut(&id).and_then(|w| w.job.as_mut()) {
            j.overlap = true;
        }
    }

    fn verdict_of(&self, i: usize) -> Verdict {
        let r = &self.roots[i];
        if r.rejected.as_ref() == Some(&r.derived) {
            return Verdict::Mismatch;
        }
        let v = verdict(
            r.expected.as_ref(),
            r.spec.share.as_deref(),
            &r.derived.share,
            self.sink.indexed_files(&r.spec.name),
        );
        if v == Verdict::Ok && r.unconfirmed {
            Verdict::Confirm
        } else {
            v
        }
    }

    /// `verdict_of` plus the Mismatch consequences: queue dropped, root held and offline.
    fn check_identity(&mut self, i: usize, now: Time) -> Verdict {
        let v = self.verdict_of(i);
        if matches!(v, Verdict::Mismatch | Verdict::Confirm)
            && let Some(id) = self.roots[i].watch.worker
            && !self.workers.get(&id).is_some_and(|w| w.retired)
        {
            self.workers.get_mut(&id).expect("watch worker").retired = true;
            self.roots[i].watch.ready = false;
            self.shutdown(id, now);
        }
        if v == Verdict::Mismatch {
            let r = &mut self.roots[i];
            r.queue.clear();
            r.queued.clear();
            r.hold = now + RETRY;
            self.solo.retain(|s| s.0 != i);
            self.set_state(i, "offline", "identity mismatch");
        } else if v == Verdict::Confirm {
            self.set_state(i, "offline", "identity check");
        }
        v
    }

    /// Extraction and watchers need a confirmed identity; scanning only needs it not to mismatch.
    fn may_extract(&mut self, i: usize, now: Time) -> bool {
        matches!(self.check_identity(i, now), Verdict::Ok | Verdict::Adopt)
    }

    /// The solo retry of root `i` cannot start now; other work must not wait for it.
    fn solo_held(&self, i: usize, now: Time) -> bool {
        now < self.roots[i].hold
            || self.root_blocked(i)
            || !matches!(self.verdict_of(i), Verdict::Ok | Verdict::Adopt)
            || self.shares.backing_off(&self.roots[i].derived.share, now)
    }

    fn scan_done(
        &mut self,
        id: WorkerId,
        complete: bool,
        before: Option<MountIdentity>,
        after: Option<MountIdentity>,
        now: Time,
    ) {
        let Some(w) = self.workers.get_mut(&id) else {
            return;
        };
        let Some(buf) = w.scan.take() else {
            return;
        };
        let i = w.root;
        self.shutdown(id, now);
        let name = self.roots[i].spec.name.clone();
        // An identity the worker could not confirm is unknown, not a mismatch.
        if before.is_none() || after.is_none() {
            self.scan_finished(i, now, RETRY);
            return;
        }
        // a scan of a mount that has since been replaced says nothing about the current one
        if let Some(b) = &before
            && (b.share != self.roots[i].derived.share
                || b.mount_id != self.roots[i].derived.mount_id)
        {
            self.scan_finished(i, now, RETRY);
            return;
        }
        let changed = matches!((&before, &after), (Some(b), Some(a)) if b != a);
        let v = before.as_ref().map(|b| {
            let r = &self.roots[i];
            verdict(
                r.expected.as_ref(),
                r.spec.share.as_deref(),
                &b.share,
                self.sink.indexed_files(&name),
            )
        });
        if changed
            || v == Some(Verdict::Mismatch)
            || self.roots[i].rejected.as_ref() == Some(&self.roots[i].derived)
        {
            // result discarded entirely
            if changed && !self.network(i) {
                self.roots[i].unconfirmed = true;
                self.untrust(i, now);
            }
            self.set_state(i, "offline", "identity mismatch");
            self.scan_finished(i, now, RETRY);
            return;
        }
        if v == Some(Verdict::Probe) {
            self.scan_finished(i, now, RETRY);
            return;
        }
        let accepted = complete && before == after;
        let b = before.as_ref().expect("checked above");
        let stored = self.sink.expected_fs_uuid(&name);
        let evidence = || {
            if !complete {
                return false;
            }
            let Ok(meta) = self.sink.indexed_meta(&name) else {
                return false;
            };
            let protected: HashSet<&str> = buf
                .skipped
                .iter()
                .filter(|(_, why)| {
                    super::store::protects(why) || matches!(why.as_str(), "worktree" | "cache")
                })
                .map(|(rel, _)| rel.as_str())
                .collect();
            let files: HashMap<&str, (u64, i64)> = buf
                .entries
                .iter()
                .filter(|e| !e.is_dir)
                .map(|e| (e.relpath.as_str(), (e.size, e.mtime_ns)))
                .collect();
            let mut total = 0usize;
            let mut matches = 0usize;
            for (rel, size, mtime) in meta {
                if super::store::under_any(&rel, &protected) {
                    continue;
                }
                total += 1;
                matches += usize::from(files.get(rel.as_str()) == Some(&(size, mtime)));
            }
            total > 0 && matches.saturating_mul(10) >= total.saturating_mul(9)
        };
        let uuid = match (
            &stored,
            self.roots[i].spec.adopt_uuid.as_deref(),
            v.as_ref(),
        ) {
            (StoredUuid::Unreadable, _, _) => None,
            (_, Some(a), _) if complete && b.fs_uuid.as_deref() == Some(a) => Some(Some(a)),
            (_, Some(_), _) => None,
            (_, None, Some(Verdict::Adopt)) => Some(b.fs_uuid.as_deref()),
            (StoredUuid::Known(u), None, _) if b.fs_uuid.as_deref() == Some(u) => {
                Some(Some(u.as_str()))
            }
            (StoredUuid::Known(_), None, _) => None,
            (StoredUuid::Absent, None, Some(Verdict::Ok)) => {
                Some(if b.fs_uuid.is_some() && evidence() {
                    b.fs_uuid.as_deref()
                } else {
                    None
                })
            }
            (StoredUuid::Absent, None, Some(Verdict::Confirm))
                if b.fs_uuid.is_some() && evidence() =>
            {
                Some(b.fs_uuid.as_deref())
            }
            _ => None,
        };
        let Some(uuid) = uuid.map(|u| u.map(str::to_owned)) else {
            self.roots[i].rejected = Some(self.roots[i].derived.clone());
            self.check_identity(i, now);
            self.scan_finished(i, now, RETRY);
            return;
        };
        self.roots[i].expected = Some(b.share.clone());
        self.roots[i].unconfirmed = false;
        self.sink
            .set_expected_identity(&name, &b.share, uuid.as_deref());
        if accepted {
            let r = &mut self.roots[i];
            r.skipped_dirs = buf
                .skipped
                .iter()
                .filter(|(_, why)| matches!(why.as_str(), "worktree" | "cache"))
                .map(|(rel, _)| rel.clone())
                .collect();
            let set: HashSet<&str> = r.skipped_dirs.iter().map(String::as_str).collect();
            r.queue.retain(|rel| !super::store::under_any(rel, &set));
            r.queued
                .retain(|rel, _| !super::store::under_any(rel, &set));
        }
        self.queue_extracts(i, &buf.entries);
        self.sink.scan_done(
            &name,
            ScanResult {
                complete: accepted,
                entries: buf.entries,
                skipped: buf.skipped,
            },
        );
        if accepted {
            self.roots[i].validate_due = true;
            self.roots[i].validate_at = now;
            let share = self.roots[i].derived.share.clone();
            self.shares.healthy(&share);
            if self.roots[i].watch.degraded {
                self.set_state(i, "degraded", "watch degraded");
            } else {
                self.set_state(i, "ok", "");
            }
        }
        let next = if accepted {
            self.interval_for(i)
        } else {
            RETRY
        };
        self.scan_finished(i, now, next);
    }

    fn queue_extracts(&mut self, i: usize, entries: &[Entry]) {
        for e in entries.iter().filter(|e| !e.is_dir) {
            self.queue_one(i, e.relpath.clone(), e.size, e.mtime_ns);
        }
    }

    fn queue_one(&mut self, i: usize, rel: String, size: u64, mtime: i64) {
        let r = &mut self.roots[i];
        let cur = (size, mtime);
        if r.under_skipped(&rel) {
            return;
        }
        if self.sink.known(&r.spec.name, &rel) == Some(cur) || r.failed.get(&rel) == Some(&cur) {
            return;
        }
        match r.queued.entry(rel.clone()) {
            Slot::Vacant(v) => {
                v.insert(cur);
                r.queue.push_back(rel);
            }
            Slot::Occupied(mut o) => {
                o.insert(cur);
            }
        }
    }

    fn reap(&mut self, id: WorkerId, now: Time) {
        let Some(w) = self.workers.remove(&id) else {
            return;
        };
        self.shares.release(id);
        if self.solo_running == Some(id) {
            self.solo_running = None;
        }
        let i = w.root;
        if matches!(self.roots[i].busy, Some((b, _)) if b == id) {
            self.roots[i].busy = None;
        }
        match w.role {
            Role::Watch => {
                self.roots[i].watch.worker = None;
                if !self.roots[i].watch.degraded && !w.abandoned && !w.retired {
                    self.mark_degraded(i, "watcher exited", now);
                }
            }
            Role::Scan => {
                if w.scan.is_some() {
                    self.scan_finished(i, now, RETRY);
                }
            }
            Role::Extract => {
                if let Some(job) = w.job {
                    self.extract_died(i, job, now);
                }
            }
            Role::Validate => {
                if w.vleft > 0 {
                    self.roots[i].validate_due = true;
                    self.roots[i].validate_at = now + RETRY;
                }
            }
        }
    }

    /// Died or was OOM-killed mid-extract: one solo retry if it had company, else failed.
    fn extract_died(&mut self, i: usize, job: ExtractJob, now: Time) {
        let cur = (job.size, job.mtime);
        if job.overlap && self.roots[i].retried.get(&job.rel) != Some(&cur) {
            self.roots[i].retried.insert(job.rel.clone(), cur);
            self.solo.push_back((i, job.rel, job.size, job.mtime));
        } else {
            self.fail(i, &job, "worker died", now);
        }
    }

    fn share_offline(&mut self, id: WorkerId, now: Time) {
        for s in self.shares.charged(id) {
            self.shares.offline(&s, now, self.params.backoff_max);
        }
    }

    /// `silent`: no message for `PROGRESS_TIMEOUT` (as opposed to a deadline hit while progressing).
    fn abandon(&mut self, id: WorkerId, why: &str, silent: bool, now: Time) {
        self.spawner.kill(id);
        let Some(w) = self.workers.get_mut(&id) else {
            return;
        };
        if w.abandoned {
            return;
        }
        w.abandoned = true;
        let (i, role) = (w.root, w.role);
        let (network, progressed) = (w.network, w.progressed);
        let job = w.job.take();
        let was_scanning = w.scan.take().is_some();
        let validating = std::mem::take(&mut w.vleft) > 0;
        if self.solo_running == Some(id) {
            self.solo_running = None;
        }
        if matches!(self.roots[i].busy, Some((b, _)) if b == id) {
            self.roots[i].busy = None;
        }
        if role == Role::Watch {
            self.mark_degraded(i, why, now);
            return;
        }
        // Only a network share that stopped answering goes offline; a slow or crashing
        // extract (it made progress) only fails its file, and local roots never go offline.
        let stuck = network && silent && (role != Role::Extract || !progressed);
        if validating {
            self.roots[i].validate_due = true;
            self.roots[i].validate_at = now + RETRY;
        }
        if let Some(job) = job {
            if stuck {
                self.roots[i].requeue(job.rel, job.size, job.mtime);
            } else {
                self.fail(i, &job, why, now);
            }
        } else if was_scanning {
            self.scan_finished(i, now, RETRY);
        }
        if stuck {
            let shares = self.shares.charged(id);
            self.share_offline(id, now);
            for j in 0..self.roots.len() {
                if shares.contains(&self.roots[j].derived.share) {
                    self.set_state(j, "offline", why);
                }
            }
        }
    }

    pub fn tick(&mut self, now: Time) {
        let stalled: Vec<_> = self
            .workers
            .iter()
            .filter(|(_, w)| !w.abandoned && w.closing.is_none())
            .filter_map(|(id, w)| {
                let silent = now.saturating_sub(w.last_seen) >= PROGRESS_TIMEOUT;
                match w.role {
                    Role::Scan if w.scan.is_some() && silent => Some((*id, "no progress", true)),
                    Role::Scan
                        if w.scan.is_some() && now.saturating_sub(w.started) >= SCAN_TIMEOUT =>
                    {
                        Some((*id, "scan timeout", false))
                    }
                    Role::Validate if w.vleft > 0 && silent => Some((*id, "no progress", true)),
                    Role::Extract if w.job.is_some() && silent => {
                        Some((*id, "extract timeout", true))
                    }
                    Role::Extract
                        if w.job
                            .as_ref()
                            .is_some_and(|j| now.saturating_sub(j.started) >= EXTRACT_TIMEOUT) =>
                    {
                        Some((*id, "extract timeout", false))
                    }
                    Role::Watch if silent && !self.roots[w.root].watch.ready => {
                        Some((*id, "watch setup stalled", true))
                    }
                    _ => None,
                }
            })
            .collect();
        for (id, why, silent) in stalled {
            self.abandon(id, why, silent, now);
        }
        // Shutdown sent but not exited within the grace: SIGKILL (still counts until reaped).
        let overdue: Vec<_> = self
            .workers
            .iter()
            .filter(|(_, w)| !w.abandoned && w.closing.is_some_and(|t| now >= t + GRACE))
            .map(|(id, w)| (*id, w.root))
            .collect();
        for (id, i) in overdue {
            self.spawner.kill(id);
            self.workers.get_mut(&id).expect("listed").abandoned = true;
            if matches!(self.roots[i].busy, Some((b, _)) if b == id) {
                self.roots[i].busy = None;
            }
            if self.solo_running == Some(id) {
                self.solo_running = None;
            }
        }
        for i in 0..self.roots.len() {
            if !self.network(i)
                && self.roots[i].watch.should_spawn(now)
                && !self.root_blocked(i)
                && self.may_extract(i, now)
            {
                self.start_watcher(i, now);
            }
        }
        self.dispatch(now);
    }

    fn start_watcher(&mut self, i: usize, now: Time) {
        let name = self.roots[i].spec.name.clone();
        match self.spawner.spawn(Role::Watch, &name) {
            Ok(id) => {
                let _ = self.spawner.send(id, &Job::Watch);
                self.workers
                    .insert(id, new_worker(i, Role::Watch, false, now));
                self.roots[i].watch.worker = Some(id);
                self.roots[i].watch.ready = false;
            }
            Err(e) => {
                eprintln!("watcher spawn {name}: {e}");
                self.roots[i].watch.retry_at = now + DEGRADED_POLL;
            }
        }
    }

    fn dispatch(&mut self, now: Time) {
        if self.solo_running.is_some() || self.workers.values().any(|w| w.blocks && !w.abandoned) {
            return;
        }
        while let Some((i, rel, size, mtime)) = self.solo.front().cloned() {
            let (name, cur) = (&self.roots[i].spec.name, (size, mtime));
            if !(self.allow)(name, &rel)
                || self.sink.known(name, &rel) == Some(cur)
                || self.roots[i].failed.get(&rel) == Some(&cur)
            {
                self.solo.pop_front();
                continue;
            }
            if now >= self.roots[i].hold {
                match self.check_identity(i, now) {
                    Verdict::Mismatch => continue, // mismatch evicted this root
                    Verdict::Confirm => {
                        self.solo.pop_front();
                        continue;
                    }
                    _ => {}
                }
            }
            break;
        }
        if let Some(&(i, ..)) = self.solo.front()
            && !self.solo_held(i, now)
        {
            let share = self.roots[i].derived.share.clone();
            if self.pool_live() == 0 {
                if !self.network(i) || self.shares.free(&share, now) {
                    let (_, rel, size, mtime) = self.solo.pop_front().expect("front");
                    self.start(i, Role::Extract, Some((rel, size, mtime)), now);
                    return;
                }
            } else {
                return; // drain while a live worker may release the share
            }
        }
        let n = self.roots.len();
        for k in 0..n {
            self.try_root((self.cursor + k) % n, now);
        }
        if n > 0 {
            self.cursor = (self.cursor + 1) % n;
        }
    }

    fn try_root(&mut self, i: usize, now: Time) {
        let r = &self.roots[i];
        if r.busy.is_some() || now < r.hold || self.root_blocked(i) {
            return;
        }
        let role = if self.roots[i].validate_due
            && now >= self.roots[i].validate_at
            && !self.roots[i].validate_paths.is_empty()
        {
            Role::Validate
        } else if self.has_allowed(i) && self.may_extract(i, now) {
            Role::Extract
        } else if self.roots[i].scan_due <= now {
            Role::Scan
        } else {
            return;
        };
        if role == Role::Scan && self.check_identity(i, now) == Verdict::Mismatch {
            return;
        }
        if self.network(i) && !self.shares.free(&self.roots[i].derived.share, now) {
            return;
        }
        let pool = self.params.workers;
        if self.pool_live() >= pool {
            return;
        }
        if self.network(i) {
            let net = self
                .workers
                .values()
                .filter(|w| w.network && !w.abandoned && w.role != Role::Watch)
                .count();
            if net >= pool - 1 {
                return;
            }
        }
        self.start(i, role, None, now);
    }

    fn start(&mut self, i: usize, role: Role, solo: Option<(String, u64, i64)>, now: Time) {
        let name = self.roots[i].spec.name.clone();
        let id = match self.spawner.spawn(role, &name) {
            Ok(id) => id,
            Err(e) => {
                eprintln!("spawn {name}: {e}");
                self.roots[i].hold = now + RETRY;
                if let Some((rel, size, mtime)) = solo {
                    self.solo.push_front((i, rel, size, mtime));
                }
                return;
            }
        };
        let share = self.roots[i].derived.share.clone();
        if self.network(i) {
            self.shares.charge(&share, id);
        }
        let overlap = self.pool_live() > 0;
        for w in self.workers.values_mut() {
            if let Some(j) = &mut w.job {
                j.overlap = true;
            }
        }
        let mut w = new_worker(i, role, self.network(i), now);
        self.roots[i].busy = Some((id, role));
        if role == Role::Validate {
            let paths = self.roots[i].validate_paths.clone();
            w.vleft = paths.len();
            self.roots[i].validate_due = false;
            let _ = self.spawner.send(id, &Job::Validate { paths });
            self.workers.insert(id, w);
            return;
        }
        if role == Role::Scan {
            w.scan = Some(ScanBuf::default());
            let _ = self.spawner.send(id, &Job::Scan);
            self.workers.insert(id, w);
            return;
        }
        let item = solo.clone().or_else(|| self.next_allowed(i));
        w.solo = solo.is_some();
        w.served = 1;
        if w.solo {
            self.solo_running = Some(id);
        }
        let (rel, size, mtime) = item.expect("extract start needs a file");
        w.job = Some(ExtractJob {
            rel: rel.clone(),
            size,
            mtime,
            started: now,
            overlap,
        });
        let _ = self.spawner.send(
            id,
            &Job::Extract {
                relpath: rel,
                expected_size: size,
                expected_mtime_ns: mtime,
            },
        );
        self.workers.insert(id, w);
    }

    #[cfg(test)]
    pub fn max_live_per_share(&self) -> usize {
        self.shares.max_live()
    }
}

fn new_worker(root: usize, role: Role, network: bool, now: Time) -> Worker {
    Worker {
        root,
        role,
        abandoned: false,
        retired: false,
        blocks: false,
        progressed: false,
        closing: None,
        served: 0,
        vleft: 0,
        network,
        solo: false,
        started: now,
        last_seen: now,
        job: None,
        scan: None,
    }
}

/// An extract failure caused by the share, not by the file: keep the old row. A deadline
/// timeout is the file's fault and stays permanent, or it would retry forever.
fn transient(reason: &str) -> bool {
    matches!(
        reason,
        "EIO" | "ESTALE" | "ENOTCONN" | "ETIMEDOUT" | "EHOSTDOWN" | "ENETDOWN" | "ENETUNREACH"
    )
}

fn take_job(w: &mut Worker, rel: &str) -> Option<ExtractJob> {
    if w.job.as_ref().is_some_and(|j| j.rel == rel) {
        w.job.take()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::StoredUuid;
    use std::cell::RefCell;
    use std::io::Cursor;
    use std::process::Command;

    #[derive(Default)]
    struct Fake {
        spawned: Vec<(WorkerId, Role, String)>,
        sent: Vec<(WorkerId, String)>,
        killed: Vec<WorkerId>,
    }
    impl Spawner for Fake {
        fn spawn(&mut self, role: Role, root: &str) -> std::io::Result<WorkerId> {
            let id = self.spawned.len() as WorkerId + 1;
            self.spawned.push((id, role, root.into()));
            Ok(id)
        }
        fn send(&mut self, id: WorkerId, job: &Job) -> std::io::Result<()> {
            self.sent.push((id, serde_json::to_string(job).unwrap()));
            Ok(())
        }
        fn kill(&mut self, id: WorkerId) {
            self.killed.push(id);
        }
    }

    #[derive(Default)]
    struct Mem {
        indexed: usize,
        expected: HashMap<String, Share>,
        uuids: HashMap<String, Option<String>>,
        unreadable_uuid: bool,
        meta: Vec<(String, u64, i64)>,
        meta_err: bool,
        scans: Vec<(String, bool)>,
        failed: Vec<String>,
        extracted: Vec<String>,
        /// The store refuses results while set.
        store_err: bool,
        validated: Vec<(String, ValidationResult)>,
        states: RefCell<Vec<(String, String, String)>>,
    }
    impl Sink for Mem {
        fn expected_identity(&self, root: &str) -> Option<Share> {
            self.expected.get(root).cloned()
        }
        fn expected_fs_uuid(&self, root: &str) -> StoredUuid {
            if self.unreadable_uuid {
                return StoredUuid::Unreadable;
            }
            match self.uuids.get(root) {
                Some(Some(u)) => StoredUuid::Known(u.clone()),
                _ => StoredUuid::Absent,
            }
        }
        fn set_expected_identity(&mut self, root: &str, share: &Share, fs_uuid: Option<&str>) {
            self.expected.insert(root.into(), share.clone());
            self.uuids.insert(root.into(), fs_uuid.map(Into::into));
        }
        fn indexed_meta(&self, _: &str) -> Result<Vec<(String, u64, i64)>, String> {
            if self.meta_err {
                Err("read failed".into())
            } else {
                Ok(self.meta.clone())
            }
        }
        fn indexed_files(&self, _: &str) -> usize {
            self.indexed
        }
        fn known(&self, _: &str, _: &str) -> Option<(u64, i64)> {
            None
        }
        fn scan_done(&mut self, root: &str, scan: ScanResult) {
            self.scans.push((root.into(), scan.complete));
        }
        fn extracted(&mut self, _: &str, f: ExtractedFile) -> Result<(), String> {
            if self.store_err {
                return Err("disk full".into());
            }
            self.extracted.push(f.relpath);
            Ok(())
        }
        fn failed(
            &mut self,
            _: &str,
            relpath: &str,
            _: u64,
            _: i64,
            _: &str,
        ) -> Result<(), String> {
            if self.store_err {
                return Err("disk full".into());
            }
            self.failed.push(relpath.into());
            Ok(())
        }
        fn validated(&mut self, path: &str, result: ValidationResult) {
            self.validated.push((path.into(), result));
        }
        fn root_state(&mut self, root: &str, state: &str, reason: &str) {
            self.states
                .borrow_mut()
                .push((root.into(), state.into(), reason.into()));
        }
    }

    type T = Sched<Fake, Mem>;

    fn secs(n: u64) -> Time {
        Duration::from_secs(n)
    }
    fn mi(lines: &[&str]) -> Cursor<String> {
        Cursor::new(lines.join("\n"))
    }
    fn nfs(id: u32, point: &str, src: &str) -> String {
        format!("{id} 1 0:{id} / {point} rw - nfs {src} rw")
    }
    fn ext4(id: u32, point: &str) -> String {
        format!("{id} 1 8:{id} / {point} rw - ext4 /dev/d{id} rw")
    }
    fn spec(name: &str, path: &str) -> RootSpec {
        RootSpec {
            name: name.into(),
            path: path.into(),
            kind: Kind::Auto,
            interval: Duration::from_secs(900),
            share: None,
            adopt_uuid: None,
        }
    }
    fn sched(workers: usize, roots: &[(&str, &str)], mount: &[String]) -> T {
        let lines: Vec<&str> = mount.iter().map(String::as_str).collect();
        Sched::new(
            Params {
                workers,
                backoff_max: secs(3600),
            },
            roots.iter().map(|(n, p)| spec(n, p)).collect(),
            &mut mi(&lines),
            Fake::default(),
            Mem::default(),
            Box::new(|_, _| true),
        )
    }
    fn ident(point: &str, src: &str, fstype: &str, id: u64) -> MountIdentity {
        MountIdentity {
            share: Share {
                fstype: fstype.into(),
                source: src.into(),
                mount_root: "/".into(),
                mount_point: point.into(),
            },
            mount_id: id,
            submounts: vec![],
            fs_uuid: None,
        }
    }
    fn scans(s: &T) -> Vec<(WorkerId, String)> {
        s.spawner
            .spawned
            .iter()
            .filter(|(_, r, _)| *r == Role::Scan)
            .map(|(i, _, n)| (*i, n.clone()))
            .collect()
    }
    fn roles(s: &T, role: Role) -> usize {
        s.spawner
            .spawned
            .iter()
            .filter(|(_, r, _)| *r == role)
            .count()
    }
    fn finish_scan(
        s: &mut T,
        id: WorkerId,
        who: MountIdentity,
        files: &[(&str, u64, i64)],
        now: Time,
    ) {
        for (rel, size, mtime) in files {
            s.handle(
                id,
                Event::Msg(Message::Entry {
                    relpath: (*rel).into(),
                    size: *size,
                    mtime_ns: *mtime,
                    is_dir: false,
                }),
                now,
            );
        }
        s.handle(
            id,
            Event::Msg(Message::ScanDone {
                complete: true,
                identity_before: Some(who.clone()),
                identity_after: Some(who),
            }),
            now,
        );
    }

    /// A finished scan is told to shut down and then exits, as a real worker does.
    fn done_scan(
        s: &mut T,
        id: WorkerId,
        who: MountIdentity,
        files: &[(&str, u64, i64)],
        now: Time,
    ) {
        finish_scan(s, id, who, files, now);
        assert!(
            s.spawner
                .sent
                .iter()
                .any(|(w, j)| *w == id && j.contains("Shutdown"))
        );
        s.handle(id, Event::Exit, now);
    }

    fn identity_case(stored: StoredUuid, adopt: Option<&str>, confirm: bool) -> (T, MountIdentity) {
        let mut s = sched(
            2,
            &[("r", "/mnt/nas")],
            &[ext4(1, "/"), ext4(2, "/mnt/nas")],
        );
        let mut who = ident("/mnt/nas", "/dev/d2", "ext4", 2);
        who.fs_uuid = Some("aabb".into());
        s.roots[0].expected = Some(if confirm {
            Share {
                source: "/dev/old".into(),
                ..who.share.clone()
            }
        } else {
            who.share.clone()
        });
        s.roots[0].spec.adopt_uuid = adopt.map(Into::into);
        match stored {
            StoredUuid::Known(u) => {
                s.sink.uuids.insert("r".into(), Some(u));
            }
            StoredUuid::Unreadable => s.sink.unreadable_uuid = true,
            StoredUuid::Absent => {}
        }
        s.sink.meta = vec![("f".into(), 1, 2)];
        (s, who)
    }

    fn identity_scan(
        s: &mut T,
        who: MountIdentity,
        complete: bool,
        files: &[(&str, u64, i64)],
        skipped: &[(&str, &str)],
    ) {
        s.start(0, Role::Scan, None, secs(0));
        let id = scans(s).last().unwrap().0;
        for (rel, size, mtime) in files {
            s.handle(
                id,
                Event::Msg(Message::Entry {
                    relpath: (*rel).into(),
                    size: *size,
                    mtime_ns: *mtime,
                    is_dir: false,
                }),
                secs(1),
            );
        }
        for (rel, reason) in skipped {
            s.handle(
                id,
                Event::Msg(Message::Skipped {
                    relpath: (*rel).into(),
                    reason: (*reason).into(),
                }),
                secs(1),
            );
        }
        s.handle(
            id,
            Event::Msg(Message::ScanDone {
                complete,
                identity_before: Some(who.clone()),
                identity_after: Some(who),
            }),
            secs(1),
        );
    }

    #[test]
    fn uuid_precedence_rows_and_negatives() {
        // Row 1 wins even over an explicit adoption.
        let (mut s, who) = identity_case(StoredUuid::Unreadable, Some("aabb"), false);
        identity_scan(&mut s, who, true, &[("f", 1, 2)], &[]);
        assert!(s.sink.scans.is_empty());
        assert_eq!(s.roots[0].rejected, Some(s.roots[0].derived.clone()));

        // Row 2 accepts only the requested UUID and a complete scan.
        for (uuid, complete, accepted) in [
            ("aabb", true, true),
            ("ccdd", true, false),
            ("aabb", false, false),
        ] {
            let (mut s, mut who) =
                identity_case(StoredUuid::Known("ccdd".into()), Some("aabb"), false);
            who.fs_uuid = Some(uuid.into());
            identity_scan(&mut s, who, complete, &[], &[]);
            assert_eq!(!s.sink.scans.is_empty(), accepted);
            if accepted {
                assert_eq!(s.sink.uuids["r"], Some("aabb".into()));
            }
        }

        // Row 3 adopts even with an incomplete scan, including an unavailable UUID.
        for uuid in [Some("aabb"), None] {
            let (mut s, mut who) = identity_case(StoredUuid::Absent, None, false);
            s.roots[0].expected = None;
            who.fs_uuid = uuid.map(Into::into);
            identity_scan(&mut s, who, false, &[], &[]);
            assert_eq!(s.sink.scans, [("r".into(), false)]);
            assert_eq!(s.sink.uuids["r"], uuid.map(Into::into));
        }

        // Row 4 pins the stored UUID; a missing or different worker UUID rejects.
        for (uuid, accepted) in [(Some("aabb"), true), (Some("ccdd"), false), (None, false)] {
            let (mut s, mut who) = identity_case(StoredUuid::Known("aabb".into()), None, false);
            who.fs_uuid = uuid.map(Into::into);
            identity_scan(&mut s, who, true, &[], &[]);
            assert_eq!(!s.sink.scans.is_empty(), accepted);
        }

        // Row 5 applies scans regardless of evidence; enrolment requires UUID and E.
        for (uuid, files, enrolled) in [
            (Some("aabb"), vec![("f", 1, 2)], true),
            (Some("aabb"), vec![], false),
            (None, vec![("f", 1, 2)], false),
        ] {
            let (mut s, mut who) = identity_case(StoredUuid::Absent, None, false);
            who.fs_uuid = uuid.map(Into::into);
            identity_scan(&mut s, who, true, &files, &[]);
            assert_eq!(s.sink.scans.len(), 1);
            assert_eq!(s.sink.uuids["r"].is_some(), enrolled);
        }

        // Row 6 requires all three: worker UUID, complete scan, and evidence.
        for (uuid, complete, files, accepted) in [
            (Some("aabb"), true, vec![("f", 1, 2)], true),
            (None, true, vec![("f", 1, 2)], false),
            (Some("aabb"), false, vec![("f", 1, 2)], false),
            (Some("aabb"), true, vec![], false),
        ] {
            let (mut s, mut who) = identity_case(StoredUuid::Absent, None, true);
            who.fs_uuid = uuid.map(Into::into);
            identity_scan(&mut s, who, complete, &files, &[]);
            assert_eq!(!s.sink.scans.is_empty(), accepted);
        }
    }

    #[test]
    fn evidence_requires_complete_scan_and_ninety_percent_of_unprotected_metadata() {
        for (denominator, matches, expected) in [
            (0, 0, false),
            (1, 1, true),
            (100, 89, false),
            (100, 90, true),
        ] {
            let (mut s, who) = identity_case(StoredUuid::Absent, None, false);
            s.sink.meta = (0..denominator).map(|n| (format!("f{n}"), 1, 2)).collect();
            let files: Vec<_> = (0..matches).map(|n| (format!("f{n}"), 1, 2)).collect();
            let borrowed: Vec<_> = files
                .iter()
                .map(|(r, size, time)| (r.as_str(), *size, *time))
                .collect();
            identity_scan(&mut s, who, true, &borrowed, &[]);
            assert_eq!(s.sink.uuids["r"].is_some(), expected);
        }
        let (mut s, who) = identity_case(StoredUuid::Absent, None, false);
        identity_scan(&mut s, who, false, &[("f", 1, 2)], &[]);
        assert_eq!(s.sink.scans, [("r".into(), false)]);
        assert_eq!(s.sink.uuids["r"], None);
        let (mut s, who) = identity_case(StoredUuid::Absent, None, false);
        s.sink.meta_err = true;
        identity_scan(&mut s, who, true, &[("f", 1, 2)], &[]);
        assert_eq!(s.sink.uuids["r"], None);
        let (mut s, who) = identity_case(StoredUuid::Absent, None, true);
        s.sink.meta = vec![
            ("public".into(), 1, 2),
            ("private".into(), 1, 2),
            ("sub/gone".into(), 1, 2),
        ];
        identity_scan(
            &mut s,
            who,
            true,
            &[("public", 1, 2), ("private", 1, 2)],
            &[("sub", "mount")],
        );
        assert_eq!(s.sink.uuids["r"], Some("aabb".into()));
    }

    #[test]
    fn confirm_and_rejection_gate_stop_work_and_rederive_clears_gate() {
        let (mut s, who) = identity_case(StoredUuid::Absent, None, true);
        s.queue_one(0, "queued".into(), 1, 2);
        s.solo.push_back((0, "solo".into(), 1, 2));
        s.start_watcher(0, secs(0));
        let watch = s.roots[0].watch.worker.unwrap();
        assert!(!s.may_extract(0, secs(0)));
        assert_eq!(s.roots[0].reason, "identity check");
        assert!(s.workers[&watch].retired);
        assert!(s.workers[&watch].closing.is_some());
        assert!(!s.roots[0].watch.ready);
        assert!(s.solo_held(0, secs(0)));
        s.handle(watch, Event::Exit, secs(0));
        s.dispatch(secs(0));
        assert!(s.solo.is_empty());
        assert_eq!(roles(&s, Role::Extract), 0);
        s.tick(secs(0));
        assert_eq!(roles(&s, Role::Watch), 1);
        assert_eq!(roles(&s, Role::Scan), 1);
        let scan = scans(&s)[0].0;
        s.handle(
            scan,
            Event::Msg(Message::ScanDone {
                complete: true,
                identity_before: Some(who.clone()),
                identity_after: Some(who),
            }),
            secs(1),
        );
        assert_eq!(s.verdict_of(0), Verdict::Mismatch);
        assert_eq!(s.roots[0].reason, "identity mismatch");
        assert!(s.roots[0].queue.is_empty());
        assert!(s.solo.is_empty());
        assert!(s.sink.scans.is_empty());
        s.queue_one(0, "blocked".into(), 1, 2);
        assert!(!s.may_extract(0, secs(62)));
        assert!(s.roots[0].queue.is_empty());
        s.rederive(&mut mi(&[&ext4(1, "/"), &ext4(3, "/mnt/nas")]), secs(63));
        assert!(s.roots[0].rejected.is_none());
        assert_eq!(s.verdict_of(0), Verdict::Confirm);
    }

    #[test]
    fn reason_only_state_change_is_written() {
        let (mut s, _) = identity_case(StoredUuid::Absent, None, true);
        s.set_state(0, "offline", "identity check");
        s.set_state(0, "offline", "identity mismatch");
        s.set_state(0, "offline", "identity mismatch");
        assert_eq!(s.sink.states.borrow().len(), 2);
        assert_eq!(s.sink.states.borrow()[1].2, "identity mismatch");
    }

    #[test]
    fn adopt_uuid_does_not_confirm_mount_point_or_root_changes() {
        let (mut s, who) = identity_case(StoredUuid::Absent, Some("aabb"), true);
        for changed in [
            Share {
                mount_point: "/other".into(),
                ..who.share.clone()
            },
            Share {
                mount_root: "/sub".into(),
                ..who.share.clone()
            },
        ] {
            s.roots[0].derived.share = changed;
            assert_eq!(s.verdict_of(0), Verdict::Mismatch);
        }
    }

    #[test]
    fn send_next_stops_extract_under_confirm_and_gate() {
        for gated in [false, true] {
            let (mut s, _) = identity_case(StoredUuid::Absent, None, true);
            s.queue_one(0, "first".into(), 1, 2);
            s.start(0, Role::Extract, None, secs(0));
            let id = s.spawner.spawned.last().unwrap().0;
            s.queue_one(0, "second".into(), 1, 2);
            if gated {
                s.roots[0].rejected = Some(s.roots[0].derived.clone());
            }
            s.send_next(id, secs(1));
            assert!(
                s.spawner
                    .sent
                    .iter()
                    .any(|(w, j)| *w == id && j.contains("Shutdown"))
            );
            assert!(
                !s.spawner
                    .sent
                    .iter()
                    .any(|(w, j)| *w == id && j.contains("second"))
            );
        }
    }

    #[test]
    fn a_live_device_rename_retires_extract_and_watch_and_drops_their_results() {
        let (mut s, _) = identity_case(StoredUuid::Absent, None, false);
        assert_eq!(s.verdict_of(0), Verdict::Ok);
        s.queue_one(0, "first".into(), 1, 2);
        s.start(0, Role::Extract, None, secs(0));
        let extract = s.spawner.spawned.last().unwrap().0;
        s.start_watcher(0, secs(0));
        let watch = s.roots[0].watch.worker.unwrap();
        // the same mount point now comes from another device
        s.rederive(&mut mi(&[&ext4(1, "/"), &ext4(3, "/mnt/nas")]), secs(5));
        assert_eq!(s.verdict_of(0), Verdict::Confirm);
        assert!(s.workers[&extract].retired && s.workers[&extract].closing.is_some());
        assert!(s.workers[&watch].retired && s.workers[&watch].closing.is_some());
        assert_eq!(s.roots[0].reason, "identity check");
        s.handle(extract, extracted_msg("first"), secs(6));
        s.tick(secs(6));
        assert!(
            s.sink.extracted.is_empty(),
            "a retired extractor's result was stored"
        );
    }

    #[test]
    fn a_live_remount_under_the_same_device_name_holds_until_a_scan_confirms_it() {
        let (mut s, mut who) = identity_case(StoredUuid::Known("aabb".into()), None, false);
        s.start_watcher(0, secs(0));
        let watch = s.roots[0].watch.worker.unwrap();
        // same /dev/d2 at the same place, but a new mount (id 2 -> 9)
        s.rederive(
            &mut mi(&[&ext4(1, "/"), "9 1 8:2 / /mnt/nas rw - ext4 /dev/d2 rw"]),
            secs(5),
        );
        assert_eq!(s.verdict_of(0), Verdict::Confirm);
        assert!(s.workers[&watch].retired);
        assert!(!s.may_extract(0, secs(5)));
        // a scan of the new mount with the enrolled UUID lifts the hold
        who.mount_id = 9;
        identity_scan(&mut s, who, true, &[("f", 1, 2)], &[]);
        assert_eq!(s.verdict_of(0), Verdict::Ok);
        assert!(s.may_extract(0, secs(70)));
    }

    #[test]
    fn a_scan_of_a_replaced_mount_neither_accepts_nor_locks_out_the_new_one() {
        // the scan saw the old mount (id 2); the root now sits on mount 9
        let (mut s, who) = identity_case(StoredUuid::Known("aabb".into()), None, false);
        s.rederive(
            &mut mi(&[&ext4(1, "/"), "9 1 8:2 / /mnt/nas rw - ext4 /dev/d2 rw"]),
            secs(5),
        );
        let mut wrong = who;
        wrong.fs_uuid = Some("ccdd".into()); // would be rejected if it counted
        identity_scan(&mut s, wrong, true, &[], &[]);
        assert!(
            s.roots[0].rejected.is_none(),
            "a stale scan locked out the new mount"
        );
        assert_eq!(s.verdict_of(0), Verdict::Confirm);
        assert!(s.sink.scans.is_empty(), "a stale scan was applied");
    }

    #[test]
    fn uuid_rejection_shuts_down_an_existing_watcher() {
        let (mut s, mut who) = identity_case(StoredUuid::Known("aabb".into()), None, false);
        s.start_watcher(0, secs(0));
        let watch = s.roots[0].watch.worker.unwrap();
        who.fs_uuid = Some("ccdd".into());
        identity_scan(&mut s, who, true, &[], &[]);
        assert!(s.workers[&watch].retired);
        assert!(s.workers[&watch].closing.is_some());
        assert!(!s.roots[0].watch.ready);
        assert!(s.solo_held(0, secs(62)));
        assert!(!s.may_extract(0, secs(62)));
        s.handle(watch, Event::Exit, secs(62));
        s.tick(secs(62));
        assert_eq!(roles(&s, Role::Watch), 1);
    }

    #[test]
    fn never_two_live_workers_per_share_across_outages_and_autofs() {
        let mut s = sched(
            2,
            &[("a", "/mnt/a")],
            &[ext4(1, "/"), nfs(2, "/mnt/a", "nas:/a")],
        );
        // three outage cycles on a: hang, abandon, reap, wait out the doubling backoff
        let mut t = secs(0);
        let mut killed_at = secs(0);
        for cycle in 0..3u32 {
            let before = scans(&s).iter().filter(|(_, n)| n == "a").count();
            loop {
                s.tick(t);
                assert!(s.max_live_per_share() <= 1);
                if scans(&s).iter().filter(|(_, n)| n == "a").count() > before {
                    break;
                }
                t += secs(5);
                assert!(t < secs(10_000));
            }
            if cycle > 0 {
                assert!(t >= killed_at + secs(60 * 2u64.pow(cycle - 1)));
            }
            let id = scans(&s).last().unwrap().0;
            t += secs(30);
            s.tick(t);
            assert_eq!(s.spawner.killed.last(), Some(&id));
            killed_at = t;
            t += secs(5);
            s.tick(t); // abandoned but unreaped: nothing new on the share
            assert_eq!(scans(&s).last().unwrap().0, id);
            assert!(s.max_live_per_share() <= 1);
            s.handle(id, Event::Exit, t);
        }
    }

    #[test]
    fn autofs_rederive_charges_old_and_new_identity() {
        let mut s = sched(
            2,
            &[("x", "/mnt/x/one"), ("y", "/mnt/x/two")],
            &[
                ext4(1, "/"),
                "3 1 0:3 / /mnt/x rw - autofs /etc/auto.x rw".into(),
            ],
        );
        let mut t = secs(0);
        s.tick(t);
        let x = scans(&s)[0].clone();
        assert_eq!(scans(&s).len(), 1);
        let nfs_line = nfs(4, "/mnt/x", "nas:/x");
        s.rederive(
            &mut mi(&[
                &ext4(1, "/"),
                "3 1 0:3 / /mnt/x rw - autofs /etc/auto.x rw",
                &nfs_line,
            ]),
            t,
        );
        s.tick(t);
        assert_eq!(scans(&s).len(), 1);
        assert!(s.max_live_per_share() <= 1);
        done_scan(&mut s, x.0, ident("/mnt/x", "nas:/x", "nfs", 4), &[], t);
        t += secs(1);
        s.tick(t);
        assert_eq!(scans(&s).len(), 2);
        assert!(s.max_live_per_share() <= 1);
    }

    #[test]
    fn sibling_roots_on_a_dead_share_get_one_probe() {
        let mut s = sched(
            2,
            &[("one", "/mnt/a/one"), ("two", "/mnt/a/two")],
            &[ext4(1, "/"), nfs(2, "/mnt/a", "nas:/a")],
        );
        s.tick(secs(0));
        assert_eq!(scans(&s).len(), 1);
        let id = scans(&s)[0].0;
        s.handle(
            id,
            Event::Msg(Message::RootError {
                state: "offline".into(),
                reason: "EIO".into(),
            }),
            secs(1),
        );
        s.handle(id, Event::Exit, secs(1));
        s.tick(secs(59));
        assert_eq!(scans(&s).len(), 1);
        s.tick(secs(61));
        assert_eq!(scans(&s).len(), 2);
        assert!(s.max_live_per_share() <= 1);
    }

    #[test]
    fn local_keeps_a_slot_and_healthy_share_is_scanned() {
        let mut s = sched(
            2,
            &[
                ("a", "/mnt/a"),
                ("b", "/mnt/b"),
                ("c", "/mnt/c"),
                ("l", "/home/l"),
            ],
            &[
                ext4(1, "/"),
                nfs(2, "/mnt/a", "nas:/a"),
                nfs(3, "/mnt/b", "nas:/b"),
                nfs(4, "/mnt/c", "nas:/c"),
                ext4(5, "/home"),
            ],
        );
        s.tick(secs(0));
        let w = s
            .spawner
            .spawned
            .iter()
            .find(|x| x.1 == Role::Watch)
            .unwrap()
            .0;
        s.handle(w, Event::Msg(Message::WatchReady), secs(0));
        // network jobs use at most workers-1 = 1 slot; the local root takes the other
        let names: Vec<_> = scans(&s).into_iter().map(|(_, n)| n).collect();
        assert_eq!(names, ["a", "l"]);
        let l = scans(&s)[1].0;
        done_scan(
            &mut s,
            l,
            ident("/home", "/dev/d5", "ext4", 5),
            &[],
            secs(1),
        );
        s.tick(secs(30));
        let a = scans(&s)[0].0;
        assert!(s.spawner.killed.contains(&a));
        assert_eq!(scans(&s).last().unwrap().1, "b");
        s.tick(secs(60));
        assert!(s.spawner.killed.contains(&scans(&s)[2].0));
        // a and b hang unreaped; the healthy third share is still scanned
        assert_eq!(scans(&s).last().unwrap().1, "c");
        // and a local job still gets a slot
        s.rederive(
            &mut mi(&[
                &ext4(1, "/"),
                &nfs(2, "/mnt/a", "nas:/a"),
                &nfs(3, "/mnt/b", "nas:/b"),
                &nfs(4, "/mnt/c", "nas:/c"),
                "6 1 8:5 / /home rw - ext4 /dev/d5 rw",
            ]),
            secs(61),
        );
        // c is still live when the local root starts
        let c = scans(&s).iter().find(|(_, n)| n == "c").unwrap().0;
        assert!(!s.spawner.killed.contains(&c));
        s.tick(secs(61));
        assert_eq!(scans(&s).last().unwrap().1, "l");
        assert_eq!(s.pool_live(), 2);
    }

    fn mem_sched(sink: Mem, kind: Kind, mount: &[String]) -> T {
        let lines: Vec<&str> = mount.iter().map(String::as_str).collect();
        let mut spec = spec("r", "/mnt/nas");
        spec.kind = kind;
        Sched::new(
            Params {
                workers: 2,
                backoff_max: secs(3600),
            },
            vec![spec],
            &mut mi(&lines),
            Fake::default(),
            sink,
            Box::new(|_, _| true),
        )
    }

    #[test]
    fn a_share_mounted_later_is_scanned_at_once() {
        let mut sink = Mem {
            indexed: 10_000,
            ..Mem::default()
        };
        sink.expected
            .insert("r".into(), ident("/mnt/nas", "nas:/a", "nfs", 2).share);
        let mut s = mem_sched(sink, Kind::Auto, &[ext4(1, "/")]);
        s.tick(secs(0));
        s.tick(secs(30)); // mismatch: the root is held
        assert!(s.spawner.spawned.is_empty());
        s.rederive(
            &mut mi(&[&ext4(1, "/"), &nfs(2, "/mnt/nas", "nas:/a")]),
            secs(31),
        );
        s.tick(secs(31));
        assert!(
            s.spawner.spawned.iter().any(|w| w.1 == Role::Scan),
            "{:?}",
            s.spawner.spawned
        );
    }

    #[test]
    fn restart_with_indexed_files_and_unmounted_share_never_scans() {
        let mut sink = Mem {
            indexed: 10_000,
            ..Mem::default()
        };
        sink.expected
            .insert("r".into(), ident("/mnt/nas", "nas:/a", "nfs", 2).share);
        // share not mounted: /mnt/nas falls through to the local root fs
        let mut s = mem_sched(sink, Kind::Auto, &[ext4(1, "/")]);
        for t in [0, 70, 200, 4000] {
            s.tick(secs(t));
        }
        assert!(s.spawner.spawned.is_empty()); // no scan, no watcher: nothing to delete with
        assert!(s.sink.scans.is_empty());
        let states = s.sink.states.borrow();
        assert_eq!(states.last().unwrap().1, "offline");
        assert_eq!(states.last().unwrap().2, "identity mismatch");
    }

    #[test]
    fn unrecorded_identity_with_indexed_files_is_a_mismatch() {
        let sink = Mem {
            indexed: 3,
            ..Mem::default()
        };
        let mut s = mem_sched(
            sink,
            Kind::Auto,
            &[ext4(1, "/"), nfs(2, "/mnt/nas", "nas:/a")],
        );
        s.tick(secs(0));
        assert!(scans(&s).is_empty());
    }

    #[test]
    fn expected_identity_is_persisted_on_first_scan() {
        let mut s = mem_sched(Mem::default(), Kind::Auto, &[nfs(2, "/mnt/nas", "nas:/a")]);
        s.tick(secs(0));
        let id = scans(&s)[0].0;
        done_scan(
            &mut s,
            id,
            ident("/mnt/nas", "nas:/a", "nfs", 2),
            &[],
            secs(1),
        );
        assert_eq!(s.sink.expected["r"].source, "nas:/a");
    }

    #[test]
    fn repeated_hangs_on_a_local_root_leave_one_unreaped_worker() {
        let mut s = sched(2, &[("l", "/home/l")], &[ext4(1, "/")]);
        for t in (0..2000).step_by(10) {
            s.tick(secs(t));
        }
        // one scan and one watcher hung and unreaped: nothing else ever starts on the root
        assert_eq!(roles(&s, Role::Scan), 1);
        assert_eq!(roles(&s, Role::Watch), 1);
        assert_eq!(roles(&s, Role::Extract), 0);
    }

    #[test]
    fn finished_scan_is_not_later_declared_hung() {
        let mut s = sched(
            2,
            &[("a", "/mnt/a")],
            &[ext4(1, "/"), nfs(2, "/mnt/a", "nas:/a")],
        );
        s.tick(secs(0));
        let id = scans(&s)[0].0;
        // the worker is slow to exit after ScanDone (no Exit event)
        finish_scan(
            &mut s,
            id,
            ident("/mnt/a", "nas:/a", "nfs", 2),
            &[],
            secs(1),
        );
        assert!(
            s.spawner
                .sent
                .iter()
                .any(|(w, j)| *w == id && j.contains("Shutdown"))
        );
        s.tick(secs(33));
        let states = s.sink.states.borrow();
        assert_eq!(states.last().unwrap().1, "ok");
        assert!(!states.iter().any(|x| x.1 == "offline"));
        drop(states);
        let share = s.roots[0].derived.share.clone();
        s.handle(id, Event::Exit, secs(34));
        assert!(s.shares.free(&share, secs(34)));
    }

    #[test]
    fn progress_resets_per_job_so_a_later_silent_file_takes_the_share_offline() {
        let mut s = sched(
            2,
            &[("a", "/mnt/a")],
            &[ext4(1, "/"), nfs(2, "/mnt/a", "nas:/a")],
        );
        s.tick(secs(0));
        let id = scans(&s)[0].0;
        done_scan(
            &mut s,
            id,
            ident("/mnt/a", "nas:/a", "nfs", 2),
            &[("f", 1, 1), ("g", 1, 1)],
            secs(1),
        );
        s.tick(secs(1));
        let e = s.spawner.spawned.last().unwrap().0;
        s.handle(
            e,
            Event::Msg(Message::Progress {
                entries: None,
                bytes: Some(5),
            }),
            secs(2),
        );
        s.handle(
            e,
            Event::Msg(Message::Extracted {
                relpath: "f".into(),
                title: "t".into(),
                r#type: "text".into(),
                blake3: "h".into(),
                chunks: vec![],
                symbols: vec![],
            }),
            secs(3),
        );
        assert!(extracts(&s)[1].1.contains("\"g\""));
        s.tick(secs(40)); // g never reports anything: stuck in I/O
        let share = s.roots[0].derived.share.clone();
        s.handle(e, Event::Exit, secs(41));
        assert!(!s.shares.free(&share, secs(42)));
        assert!(s.sink.failed.is_empty()); // g is retried later, not failed
        assert!(s.roots[0].queue.iter().any(|q| q == "g"));
    }

    #[test]
    fn scan_deadline_while_progressing_does_not_take_the_share_offline() {
        let mut s = sched(
            2,
            &[("a", "/mnt/a")],
            &[ext4(1, "/"), nfs(2, "/mnt/a", "nas:/a")],
        );
        s.tick(secs(0));
        let id = scans(&s)[0].0;
        for t in (20..=600).step_by(20) {
            s.handle(
                id,
                Event::Msg(Message::Progress {
                    entries: Some(t),
                    bytes: None,
                }),
                secs(t),
            );
            s.tick(secs(t));
        }
        assert!(s.spawner.killed.contains(&id));
        s.handle(id, Event::Exit, secs(601));
        let share = s.roots[0].derived.share.clone();
        assert!(s.shares.free(&share, secs(601)));
        assert!(!s.sink.states.borrow().iter().any(|x| x.1 == "offline"));
    }

    #[test]
    fn empty_root_adopts_deeper_mount_indexed_root_mismatches() {
        for indexed in [0, 5] {
            let mut s = sched(
                2,
                &[("r", "/mnt/a/sub/docs")],
                &[ext4(1, "/"), nfs(2, "/mnt/a", "nas:/a")],
            );
            s.tick(secs(0));
            let id = scans(&s)[0].0;
            done_scan(
                &mut s,
                id,
                ident("/mnt/a", "nas:/a", "nfs", 2),
                &[],
                secs(1),
            );
            assert_eq!(s.sink.scans, [("r".to_string(), true)]);
            s.sink.indexed = indexed;
            s.rederive(
                &mut mi(&[
                    &ext4(1, "/"),
                    &nfs(2, "/mnt/a", "nas:/a"),
                    &nfs(3, "/mnt/a/sub", "nas:/b"),
                ]),
                secs(2),
            );
            s.tick(secs(3));
            if indexed == 0 {
                assert_eq!(scans(&s).len(), 2);
                let id = scans(&s)[1].0;
                done_scan(
                    &mut s,
                    id,
                    ident("/mnt/a/sub", "nas:/b", "nfs", 3),
                    &[],
                    secs(4),
                );
                assert_eq!(s.sink.scans.len(), 2);
                assert!(s.sink.scans[1].1);
            } else {
                assert_eq!(scans(&s).len(), 1);
                let states = s.sink.states.borrow();
                assert_eq!(states.last().unwrap().1, "offline");
                assert_eq!(states.last().unwrap().2, "identity mismatch");
            }
        }
    }

    #[test]
    fn mismatched_scan_result_is_discarded() {
        let mut s = sched(
            2,
            &[("r", "/mnt/a")],
            &[ext4(1, "/"), nfs(2, "/mnt/a", "nas:/a")],
        );
        s.tick(secs(0));
        let id = scans(&s)[0].0;
        done_scan(
            &mut s,
            id,
            ident("/mnt/a", "nas:/a", "nfs", 2),
            &[],
            secs(1),
        );
        s.tick(secs(1000));
        let id = scans(&s)[1].0;
        done_scan(
            &mut s,
            id,
            ident("/mnt/a", "other:/z", "nfs", 2),
            &[],
            secs(1001),
        );
        assert_eq!(s.sink.scans.len(), 1);
    }

    #[test]
    fn oom_killed_worker_gets_one_solo_retry_then_fails() {
        let mut s = sched(
            2,
            &[("a", "/mnt/la"), ("b", "/mnt/lb")],
            &[ext4(1, "/"), ext4(2, "/mnt/la"), ext4(3, "/mnt/lb")],
        );
        s.tick(secs(0));
        watchers_ready(&mut s, secs(0));
        let (a, b) = (scans(&s)[0].0, scans(&s)[1].0);
        done_scan(
            &mut s,
            a,
            ident("/mnt/la", "/dev/d2", "ext4", 2),
            &[("f", 10, 5)],
            secs(1),
        );
        s.tick(secs(1)); // b still scanning: a's extract has company
        let e1 = s.spawner.spawned.last().unwrap().0;
        assert_eq!(s.spawner.spawned.last().unwrap().1, Role::Extract);
        s.handle(e1, Event::Exit, secs(2)); // OOM-killed: no Failed message
        assert!(s.sink.failed.is_empty());
        s.tick(secs(2)); // b still live: the pool drains, nothing new starts
        let spawned = s.spawner.spawned.len();
        s.tick(secs(3));
        assert_eq!(s.spawner.spawned.len(), spawned);
        done_scan(
            &mut s,
            b,
            ident("/mnt/lb", "/dev/d3", "ext4", 3),
            &[],
            secs(4),
        );
        s.tick(secs(4));
        let solo = s.spawner.spawned.last().unwrap().clone();
        assert_eq!(solo.1, Role::Extract);
        assert_ne!(solo.0, e1);
        s.tick(secs(5)); // the pool is the solo worker's alone
        assert_eq!(s.pool_live(), 1);
        s.handle(solo.0, Event::Exit, secs(6));
        assert_eq!(s.sink.failed, ["f"]);
        // not retried on an unchanged rescan, retried when mtime changes
        let w = watch_id(&s);
        let touch = |s: &mut T, t: u64| {
            let gone = Message::WatchEvent {
                relpath: "x".into(),
                kind: "x".into(),
                size: None,
                mtime_ns: None,
            };
            s.handle(w, Event::Msg(gone), secs(t));
            s.tick(secs(t + 6));
        };
        touch(&mut s, 200);
        let a2 = *scans(&s)
            .iter()
            .filter(|(_, n)| n == "a")
            .map(|(i, _)| i)
            .next_back()
            .unwrap();
        done_scan(
            &mut s,
            a2,
            ident("/mnt/la", "/dev/d2", "ext4", 2),
            &[("f", 10, 5)],
            secs(207),
        );
        s.tick(secs(207));
        assert_eq!(roles(&s, Role::Extract), 2);
        touch(&mut s, 300);
        let a3 = *scans(&s)
            .iter()
            .filter(|(_, n)| n == "a")
            .map(|(i, _)| i)
            .next_back()
            .unwrap();
        done_scan(
            &mut s,
            a3,
            ident("/mnt/la", "/dev/d2", "ext4", 2),
            &[("f", 10, 6)],
            secs(307),
        );
        s.tick(secs(307));
        assert_eq!(roles(&s, Role::Extract), 3);
    }

    #[test]
    fn watcher_setup_stall_degrades_and_polls() {
        let mut s = sched(2, &[("l", "/home/l")], &[ext4(1, "/")]);
        s.tick(secs(0));
        let w = s
            .spawner
            .spawned
            .iter()
            .find(|x| x.1 == Role::Watch)
            .unwrap()
            .0;
        s.tick(secs(30));
        assert!(s.spawner.killed.contains(&w));
        assert_eq!(roles(&s, Role::Watch), 1); // not respawned before reaped
        s.tick(secs(100));
        assert_eq!(roles(&s, Role::Watch), 1);
        s.handle(w, Event::Exit, secs(100));
        s.handle(scans(&s)[0].0, Event::Exit, secs(100)); // the silent scan is abandoned too
        s.tick(secs(100));
        assert_eq!(roles(&s, Role::Watch), 1); // retry only after the poll interval
        let rescan = scans(&s).last().unwrap().0;
        s.handle(
            rescan,
            Event::Msg(Message::Progress {
                entries: Some(1),
                bytes: None,
            }),
            secs(140),
        );
        s.tick(secs(150));
        assert_eq!(roles(&s, Role::Watch), 2);
    }

    fn extracts(s: &T) -> Vec<(WorkerId, String)> {
        s.spawner
            .sent
            .iter()
            .filter(|(_, j)| j.contains("Extract"))
            .cloned()
            .collect()
    }

    #[test]
    fn config_change_retires_workers_and_rechecks_queued_extracts() {
        let mut s = sched(2, &[("a", "/mnt/la")], &[ext4(1, "/"), ext4(2, "/mnt/la")]);
        s.tick(secs(0));
        watchers_ready(&mut s, secs(0));
        let id = scans(&s)[0].0;
        done_scan(
            &mut s,
            id,
            ident("/mnt/la", "/dev/d2", "ext4", 2),
            &[("f", 10, 5), ("g", 10, 5)],
            secs(1),
        );
        s.tick(secs(1));
        let old = s.spawner.spawned.last().unwrap().0;
        assert_eq!(extracts(&s).len(), 1);
        assert!(extracts(&s)[0].1.contains("\"f\""));
        // config now excludes g; a result from the old worker must not be used
        s.reload(Box::new(|_, rel| rel != "g"), secs(2));
        s.handle(
            old,
            Event::Msg(Message::Failed {
                relpath: "f".into(),
                reason: "x".into(),
            }),
            secs(2),
        );
        assert!(s.sink.failed.is_empty());
        assert!(s.spawner.sent.last().unwrap().1.contains("Shutdown"));
        let spawned = s.spawner.spawned.len();
        s.tick(secs(5)); // old worker still live: nothing dispatched
        assert_eq!(s.spawner.spawned.len(), spawned);
        assert_eq!(extracts(&s).len(), 1);
        s.tick(secs(12)); // grace over: SIGKILL, abandoned, share still held until reaped
        assert!(s.spawner.killed.contains(&old));
        s.handle(old, Event::Exit, secs(13));
        s.handle(watch_id(&s), Event::Exit, secs(13));
        s.tick(secs(13));
        let sent = extracts(&s);
        assert_eq!(sent.len(), 2);
        assert_ne!(sent[1].0, old);
        assert!(sent[1].1.contains("\"f\""));
        assert!(sent.iter().all(|(_, j)| !j.contains("\"g\"")));
    }

    #[test]
    fn excluded_file_is_never_sent_to_any_worker() {
        let mut s = sched(2, &[("a", "/mnt/la")], &[ext4(1, "/"), ext4(2, "/mnt/la")]);
        s.tick(secs(0));
        let id = scans(&s)[0].0;
        done_scan(
            &mut s,
            id,
            ident("/mnt/la", "/dev/d2", "ext4", 2),
            &[("g", 10, 5)],
            secs(1),
        );
        s.reload(Box::new(|_, _| false), secs(1));
        s.tick(secs(2));
        assert!(extracts(&s).is_empty());
        assert_eq!(roles(&s, Role::Extract), 0);
    }

    #[test]
    fn aborting_worker_fails_the_file_without_taking_the_share_offline() {
        let mut s = sched(2, &[("a", "/mnt/la")], &[ext4(1, "/"), ext4(2, "/mnt/la")]);
        s.tick(secs(0));
        let id = scans(&s)[0].0;
        done_scan(
            &mut s,
            id,
            ident("/mnt/la", "/dev/d2", "ext4", 2),
            &[("f", 10, 5)],
            secs(1),
        );
        s.tick(secs(1));
        let e = s.spawner.spawned.last().unwrap().0;
        s.handle(e, Event::Exit, secs(2)); // SIGABRT: EOF and exit, no reply
        assert_eq!(s.sink.failed, ["f"]);
        let share = s.roots[0].derived.share.clone();
        assert!(s.shares.free(&share, secs(2)));
        assert!(s.solo.is_empty());
    }

    #[test]
    fn transient_extract_failure_keeps_the_row_and_requeues() {
        let mut s = sched(2, &[("a", "/mnt/la")], &[ext4(1, "/"), ext4(2, "/mnt/la")]);
        s.tick(secs(0));
        watchers_ready(&mut s, secs(0));
        let id = scans(&s)[0].0;
        done_scan(
            &mut s,
            id,
            ident("/mnt/la", "/dev/d2", "ext4", 2),
            &[("f", 10, 5)],
            secs(1),
        );
        s.tick(secs(1));
        let e = s.spawner.spawned.last().unwrap().0;
        s.handle(
            e,
            Event::Msg(Message::Failed {
                relpath: "f".into(),
                reason: "EIO".into(),
            }),
            secs(2),
        );
        assert!(s.sink.failed.is_empty());
        assert!(s.roots[0].failed.is_empty());
        assert_eq!(s.roots[0].queue.len(), 1);
        s.handle(e, Event::Exit, secs(2));
        s.tick(secs(10)); // held
        assert_eq!(extracts(&s).len(), 1);
        s.tick(secs(70));
        assert_eq!(extracts(&s).len(), 2);
    }

    #[test]
    fn unknown_root_error_state_is_treated_as_offline() {
        let mut s = sched(2, &[("a", "/mnt/la")], &[ext4(1, "/"), ext4(2, "/mnt/la")]);
        s.tick(secs(0));
        let id = scans(&s)[0].0;
        s.handle(
            id,
            Event::Msg(Message::RootError {
                state: "ok".into(),
                reason: "x".into(),
            }),
            secs(1),
        );
        assert_eq!(s.roots[0].state, "offline");
    }

    /// Healthy local watchers: every spawned watcher reports its initial watches in place.
    fn watchers_ready(s: &mut T, now: Time) {
        let ids: Vec<_> = s
            .spawner
            .spawned
            .iter()
            .filter(|x| x.1 == Role::Watch)
            .map(|x| x.0)
            .collect();
        for id in ids {
            s.handle(id, Event::Msg(Message::WatchReady), now);
        }
    }

    fn watch_id(s: &T) -> WorkerId {
        s.spawner
            .spawned
            .iter()
            .find(|x| x.1 == Role::Watch)
            .unwrap()
            .0
    }

    #[test]
    fn watch_event_queues_extract_directly_or_requests_rescan() {
        let mut s = sched(2, &[("a", "/mnt/la")], &[ext4(1, "/"), ext4(2, "/mnt/la")]);
        s.tick(secs(0));
        let id = scans(&s)[0].0;
        done_scan(
            &mut s,
            id,
            ident("/mnt/la", "/dev/d2", "ext4", 2),
            &[],
            secs(1),
        );
        let w = watch_id(&s);
        s.handle(w, Event::Msg(Message::WatchReady), secs(1));
        let ev = |size, m| {
            Event::Msg(Message::WatchEvent {
                relpath: "n.md".into(),
                kind: "x".into(),
                size,
                mtime_ns: m,
            })
        };
        s.handle(w, ev(Some(3), Some(9)), secs(2));
        s.tick(secs(2));
        assert_eq!(extracts(&s).len(), 1);
        assert!(extracts(&s)[0].1.contains("n.md"));
        assert_eq!(scans(&s).len(), 1); // no rescan for a present file
        let e = extracts(&s)[0].0;
        s.handle(
            e,
            Event::Msg(Message::Failed {
                relpath: "n.md".into(),
                reason: "x".into(),
            }),
            secs(3),
        );
        s.handle(e, Event::Exit, secs(3));
        s.handle(w, ev(None, None), secs(3));
        s.tick(secs(8));
        assert_eq!(scans(&s).len(), 2);
    }

    #[test]
    fn local_roots_on_one_filesystem_run_in_parallel() {
        let mut s = sched(2, &[("a", "/home/a"), ("b", "/home/b")], &[ext4(1, "/")]);
        s.tick(secs(0));
        assert_eq!(scans(&s).len(), 2);
    }

    #[test]
    fn extract_timeout_fails_the_file_but_only_silent_network_extracts_take_the_share_offline() {
        for (net, progress, offline) in [
            (false, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            let (root, mounts) = if net {
                ("/mnt/a", vec![ext4(1, "/"), nfs(2, "/mnt/a", "nas:/a")])
            } else {
                ("/mnt/a", vec![ext4(1, "/"), ext4(2, "/mnt/a")])
            };
            let mut s = sched(2, &[("a", root)], &mounts);
            s.tick(secs(0));
            let id = scans(&s)[0].0;
            let who = if net {
                ident("/mnt/a", "nas:/a", "nfs", 2)
            } else {
                ident("/mnt/a", "/dev/d2", "ext4", 2)
            };
            done_scan(&mut s, id, who, &[("f", 1, 1)], secs(1));
            s.tick(secs(1));
            let e = s.spawner.spawned.last().unwrap().0;
            if progress {
                s.handle(
                    e,
                    Event::Msg(Message::Progress {
                        entries: None,
                        bytes: Some(5),
                    }),
                    secs(2),
                );
            }
            s.tick(secs(40));
            // a stuck network extract goes back in the queue; otherwise only the file fails
            assert_eq!(s.sink.failed.is_empty(), offline);
            let share = s.roots[0].derived.share.clone();
            s.handle(e, Event::Exit, secs(41));
            assert_eq!(!s.shares.free(&share, secs(42)), offline);
        }
    }

    #[test]
    fn validation_runs_first_reports_results_and_retries_pending() {
        let mut s = sched(2, &[("a", "/mnt/la")], &[ext4(1, "/"), ext4(2, "/mnt/la")]);
        s.set_validate_paths(vec![vec!["/mnt/la".into(), "/mnt/la/x".into()]]);
        s.tick(secs(0));
        watchers_ready(&mut s, secs(0));
        let v = s
            .spawner
            .spawned
            .iter()
            .find(|x| x.1 == Role::Validate)
            .unwrap()
            .0;
        assert_eq!(roles(&s, Role::Scan), 0, "validation goes before the scan");
        assert!(
            s.spawner
                .sent
                .iter()
                .any(|(w, j)| *w == v && j.contains("Validate"))
        );
        let msg = |p: &str, r| {
            Event::Msg(Message::Validated {
                path: p.into(),
                result: r,
            })
        };
        s.handle(v, msg("/mnt/la/x", ValidationResult::Pending), secs(1));
        assert!(
            !s.spawner
                .sent
                .iter()
                .any(|(w, j)| *w == v && j.contains("Shutdown"))
        );
        s.handle(v, msg("/mnt/la", ValidationResult::Eloop), secs(1));
        assert!(
            s.spawner
                .sent
                .iter()
                .any(|(w, j)| *w == v && j.contains("Shutdown"))
        );
        assert_eq!(s.sink.validated.len(), 2);
        assert_eq!(s.sink.states.borrow().last().unwrap().1, "config_error");
        s.handle(v, Event::Exit, secs(2));
        s.tick(secs(30));
        assert_eq!(
            roles(&s, Role::Validate),
            1,
            "pending path waits for the retry delay"
        );
        s.handle(scans(&s)[0].0, Event::Exit, secs(40)); // the scan that ran meanwhile ends
        s.tick(secs(62));
        assert_eq!(roles(&s, Role::Validate), 2);
    }

    fn done_msg(
        complete: bool,
        before: Option<MountIdentity>,
        after: Option<MountIdentity>,
    ) -> Event {
        Event::Msg(Message::ScanDone {
            complete,
            identity_before: before,
            identity_after: after,
        })
    }

    fn entry(rel: &str) -> Event {
        Event::Msg(Message::Entry {
            relpath: rel.into(),
            size: 10,
            mtime_ns: 5,
            is_dir: false,
        })
    }

    #[test]
    fn incomplete_stable_first_scan_adopts_and_indexing_continues() {
        let mut s = mem_sched(Mem::default(), Kind::Auto, &[nfs(2, "/mnt/nas", "nas:/a")]);
        s.tick(secs(0));
        let id = scans(&s)[0].0;
        let who = ident("/mnt/nas", "nas:/a", "nfs", 2);
        s.handle(id, entry("f"), secs(1));
        s.handle(id, done_msg(false, Some(who.clone()), Some(who)), secs(1));
        assert_eq!(s.sink.expected["r"].source, "nas:/a");
        assert_eq!(s.sink.scans, [("r".to_string(), false)]); // no deletions
        s.handle(id, Event::Exit, secs(1));
        s.tick(secs(2));
        assert_eq!(extracts(&s).len(), 1);
    }

    #[test]
    fn legacy_root_with_files_and_no_identity_stays_offline() {
        let sink = Mem {
            indexed: 3,
            ..Mem::default()
        };
        let mut s = mem_sched(sink, Kind::Auto, &[nfs(2, "/mnt/nas", "nas:/a")]);
        for t in [0, 70, 4000] {
            s.tick(secs(t));
        }
        assert!(s.spawner.spawned.is_empty());
        assert_eq!(
            s.sink.states.borrow().last().unwrap().2,
            "identity mismatch"
        );
    }

    #[test]
    fn unconfirmed_scan_identity_discards_the_scan_without_a_state_change() {
        let who = ident("/mnt/nas", "nas:/a", "nfs", 2);
        for (before, after) in [
            (Some(who.clone()), None),
            (None, Some(who.clone())),
            (None, None),
        ] {
            let mut s = mem_sched(Mem::default(), Kind::Auto, &[nfs(2, "/mnt/nas", "nas:/a")]);
            s.tick(secs(0));
            let id = scans(&s)[0].0;
            s.handle(id, entry("f"), secs(1));
            s.handle(id, done_msg(true, before, after), secs(1));
            assert!(s.sink.scans.is_empty());
            assert!(s.roots[0].queue.is_empty() && s.roots[0].queued.is_empty());
            assert!(s.sink.states.borrow().is_empty());
            assert_eq!(s.roots[0].scan_due, secs(1) + RETRY);
        }
        let mut sink = Mem::default();
        sink.expected.insert("r".into(), who.share);
        let mut s = mem_sched(sink, Kind::Auto, &[nfs(2, "/mnt/nas", "nas:/a")]);
        s.tick(secs(0));
        let id = scans(&s)[0].0;
        s.handle(id, entry("f"), secs(1));
        s.handle(
            id,
            done_msg(true, Some(ident("/mnt/nas", "wrong:/a", "nfs", 2)), None),
            secs(1),
        );
        assert!(s.sink.states.borrow().is_empty());
        assert!(s.sink.scans.is_empty());
    }

    #[test]
    fn probe_root_with_queued_files_scans_and_local_autofs_has_no_watcher() {
        let autofs = "3 1 0:3 / /mnt/nas rw - autofs /etc/auto.x rw".to_string();
        let mut s = mem_sched(Mem::default(), Kind::Auto, &[ext4(1, "/"), autofs.clone()]);
        s.queue_one(0, "f".into(), 1, 1);
        s.tick(secs(0));
        assert_eq!(roles(&s, Role::Extract), 0);
        assert_eq!(roles(&s, Role::Scan), 1);
        let mut s = mem_sched(Mem::default(), Kind::Local, &[ext4(1, "/"), autofs]);
        s.tick(secs(0));
        assert_eq!(roles(&s, Role::Watch), 0);
    }

    /// One local root `a` with files f and g, the first extract of f in flight (worker `e`).
    fn extracting(files: &[(&str, u64, i64)]) -> (T, WorkerId) {
        let mut s = sched(2, &[("a", "/mnt/la")], &[ext4(1, "/"), ext4(2, "/mnt/la")]);
        s.tick(secs(0));
        watchers_ready(&mut s, secs(0));
        let id = scans(&s)[0].0;
        done_scan(
            &mut s,
            id,
            ident("/mnt/la", "/dev/d2", "ext4", 2),
            files,
            secs(1),
        );
        s.tick(secs(1));
        let e = s.spawner.spawned.last().unwrap().0;
        assert!(extracts(&s)[0].1.contains("\"f\""));
        (s, e)
    }

    fn failed_msg(rel: &str, reason: &str) -> Event {
        Event::Msg(Message::Failed {
            relpath: rel.into(),
            reason: reason.into(),
        })
    }

    #[test]
    fn transient_failure_holds_the_root_before_the_next_file_is_sent() {
        let (mut s, e) = extracting(&[("f", 10, 5), ("g", 10, 5), ("h", 10, 5)]);
        s.handle(e, failed_msg("f", "EIO"), secs(2));
        assert_eq!(extracts(&s).len(), 1, "g must not follow within RETRY");
        s.handle(e, Event::Exit, secs(2));
        s.tick(secs(30));
        assert_eq!(extracts(&s).len(), 1);
        s.tick(secs(70));
        assert_eq!(extracts(&s).len(), 2);
        assert!(extracts(&s)[1].1.contains("\"g\""));
    }

    #[test]
    fn scan_deadline_saturates_at_duration_max() {
        let mut s = sched(2, &[("a", "/mnt/la")], &[ext4(1, "/"), ext4(2, "/mnt/la")]);
        s.scan_finished(0, Time::MAX, RETRY);
        assert_eq!(s.roots[0].scan_due, Time::MAX);
        s.request_scan(0, Time::MAX, RETRY);
        assert_eq!(s.roots[0].scan_due, Time::MAX);
    }

    #[test]
    fn store_error_yields_to_files_already_queued() {
        let (mut s, e) = extracting(&[("f", 10, 5), ("g", 10, 5), ("h", 10, 5)]);
        s.sink.store_err = true;
        s.handle(e, extracted_msg("f"), secs(2));
        s.handle(e, Event::Exit, secs(2));
        s.sink.store_err = false;
        s.tick(secs(70));
        assert!(extracts(&s)[1].1.contains("\"g\""));
    }

    #[test]
    fn changed_keeps_the_row_drops_the_request_and_makes_a_scan_due() {
        let (mut s, e) = extracting(&[("f", 10, 5)]);
        s.handle(e, failed_msg("f", "changed"), secs(2));
        assert!(s.sink.failed.is_empty() && s.roots[0].failed.is_empty());
        assert!(s.roots[0].queue.is_empty());
        assert_eq!(s.roots[0].scan_due, secs(2) + RETRY);
        // a network root too
        let mut s = mem_sched(Mem::default(), Kind::Auto, &[nfs(2, "/mnt/nas", "nas:/a")]);
        s.tick(secs(0));
        let id = scans(&s)[0].0;
        done_scan(
            &mut s,
            id,
            ident("/mnt/nas", "nas:/a", "nfs", 2),
            &[("f", 10, 5)],
            secs(1),
        );
        s.tick(secs(1));
        let e = s.spawner.spawned.last().unwrap().0;
        assert_eq!(s.roots[0].scan_due, secs(1) + s.roots[0].spec.interval);
        s.handle(e, failed_msg("f", "changed"), secs(2));
        assert!(s.sink.failed.is_empty() && s.roots[0].failed.is_empty());
        assert!(s.roots[0].queue.is_empty());
        assert_eq!(s.roots[0].scan_due, secs(2) + RETRY);
        // an overdue scan is pushed back too: a changing file never rescans at once
        let (mut s, e) = extracting(&[("f", 10, 5)]);
        s.roots[0].scan_due = secs(1);
        s.handle(e, failed_msg("f", "changed"), secs(3));
        assert_eq!(s.roots[0].scan_due, secs(3) + RETRY);
    }

    #[test]
    fn held_solo_does_not_stop_other_workers() {
        for held in [true, false] {
            let mut s = sched(
                2,
                &[("a", "/mnt/la"), ("b", "/mnt/lb")],
                &[ext4(1, "/"), ext4(2, "/mnt/la"), ext4(3, "/mnt/lb")],
            );
            s.tick(secs(0));
            let a = scans(&s)[0].0;
            done_scan(
                &mut s,
                a,
                ident("/mnt/la", "/dev/d2", "ext4", 2),
                &[("f", 10, 5), ("g", 10, 5)],
                secs(1),
            );
            s.tick(secs(1));
            let e = s.spawner.spawned.last().unwrap().0;
            assert!(extracts(&s)[0].1.contains("\"f\""));
            // a solo retry waits on root b
            s.solo.push_back((1, "x".into(), 1, 1));
            if held {
                s.roots[1].hold = secs(1000);
            }
            s.handle(e, extracted_msg("f"), secs(2));
            // held: worker e carries on with g; not held: the pool drains for the solo retry
            assert_eq!(extracts(&s).len(), if held { 2 } else { 1 });
        }
    }

    #[test]
    fn blocked_solo_share_does_not_stop_another_root() {
        let mut s = sched(
            2,
            &[("a", "/mnt/a"), ("b", "/mnt/b"), ("c", "/local")],
            &[ext4(1, "/"), nfs(2, "/mnt", "nas:/a")],
        );
        let share = s.roots[0].derived.share.clone();
        s.roots[0].expected = Some(share.clone());
        s.shares.charge(&share, 99);
        let mut worker = new_worker(1, Role::Scan, true, secs(0));
        worker.abandoned = true;
        s.workers.insert(99, worker);
        s.solo.push_back((0, "f".into(), 1, 1));
        s.roots[2].scan_due = secs(0);
        s.dispatch(secs(1));
        assert!(scans(&s).iter().any(|(_, name)| name == "c"));
    }

    #[test]
    fn solo_front_is_filtered_again_after_identity_eviction() {
        let mut s = sched(
            2,
            &[("a", "/mnt/a"), ("b", "/mnt/b")],
            &[ext4(1, "/"), ext4(2, "/mnt/a"), ext4(3, "/mnt/b")],
        );
        s.roots[0].expected = Some(ident("/mnt/a", "wrong", "ext4", 2).share);
        s.roots[1].expected = Some(s.roots[1].derived.share.clone());
        s.solo.push_back((0, "bad".into(), 1, 1));
        s.solo.push_back((1, "excluded".into(), 1, 1));
        s.solo.push_back((1, "allowed".into(), 1, 1));
        s.allow = Box::new(|_, rel| rel != "excluded");
        s.dispatch(secs(1));
        let sent = extracts(&s);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].1.contains("allowed"));
    }

    fn extracted_msg(rel: &str) -> Event {
        Event::Msg(Message::Extracted {
            relpath: rel.into(),
            title: "t".into(),
            r#type: "text".into(),
            blake3: "h".into(),
            chunks: vec![],
            symbols: vec![],
        })
    }

    #[test]
    fn a_failing_store_requeues_extracted_and_failed_and_the_retry_succeeds() {
        for permanent in [false, true] {
            let (mut s, e) = extracting(&[("f", 10, 5)]);
            s.sink.store_err = true;
            let reply = if permanent {
                failed_msg("f", "x")
            } else {
                extracted_msg("f")
            };
            s.handle(e, reply, secs(2));
            assert!(s.roots[0].failed.is_empty(), "not remembered as failed");
            assert_eq!(s.roots[0].queue, ["f"]);
            assert_eq!(s.roots[0].hold, secs(2) + RETRY);
            s.handle(e, Event::Exit, secs(2));
            s.sink.store_err = false;
            s.tick(secs(30));
            assert_eq!(extracts(&s).len(), 1);
            s.tick(secs(70));
            assert_eq!(extracts(&s).len(), 2);
            let e2 = extracts(&s)[1].0;
            let reply = if permanent {
                failed_msg("f", "x")
            } else {
                extracted_msg("f")
            };
            s.handle(e2, reply, secs(71));
            if permanent {
                assert_eq!(s.sink.failed, ["f"]);
                assert!(s.roots[0].failed.contains_key("f"));
            } else {
                assert_eq!(s.sink.extracted, ["f"]);
            }
        }
    }

    #[test]
    fn requeue_never_overwrites_a_newer_queued_entry() {
        for route in ["reload", "root_error", "abandon", "transient", "store"] {
            let mut s = mem_sched(Mem::default(), Kind::Auto, &[nfs(2, "/mnt/nas", "nas:/a")]);
            s.tick(secs(0));
            let id = scans(&s)[0].0;
            let who = ident("/mnt/nas", "nas:/a", "nfs", 2);
            done_scan(&mut s, id, who, &[("f", 10, 5)], secs(1));
            s.tick(secs(1));
            let e = s.spawner.spawned.last().unwrap().0;
            assert!(extracts(&s)[0].1.contains("\"f\""));
            // a newer version arrives while the old job is in flight
            s.queue_one(0, "f".into(), 11, 6);
            match route {
                "reload" => s.reload(Box::new(|_, _| true), secs(3)),
                "root_error" => s.handle(
                    e,
                    Event::Msg(Message::RootError {
                        state: "offline".into(),
                        reason: "x".into(),
                    }),
                    secs(3),
                ),
                "abandon" => s.tick(secs(40)),
                "transient" => s.handle(e, failed_msg("f", "EIO"), secs(3)),
                _ => {
                    s.sink.store_err = true;
                    s.handle(e, extracted_msg("f"), secs(3));
                }
            }
            let r = &s.roots[0];
            assert_eq!(r.queue, ["f"], "{route}");
            assert_eq!(r.queued.len(), 1, "{route}");
            assert_eq!(r.queued["f"], (11, 6), "{route}");
        }
    }

    /// Runs in a child process under a Landlock ruleset that cannot read the fixture roots.
    #[test]
    fn coordinator_never_opens_a_root_child() {
        let Some(base) = std::env::var_os("LLM_INDEX_NOROOT_BASE") else {
            return;
        };
        use landlock::*;
        let abi = ABI::V6;
        let mut rules = Ruleset::default()
            .handle_access(AccessFs::from_read(abi))
            .unwrap()
            .create()
            .unwrap();
        for p in ["/nix/store", "/proc"] {
            rules = rules
                .add_rule(PathBeneath::new(
                    PathFd::new(p).unwrap(),
                    AccessFs::from_read(abi),
                ))
                .unwrap();
        }
        let status = rules.restrict_self().unwrap();
        assert_eq!(status.ruleset, RulesetStatus::FullyEnforced);
        let root = std::path::Path::new(&base).join("root");
        assert!(std::fs::File::open(&root).is_err());
        let mut mount = std::fs::File::open("/proc/self/mountinfo").unwrap();
        let mut s = Sched::new(
            Params {
                workers: 2,
                backoff_max: secs(3600),
            },
            vec![spec("r", root.to_str().unwrap())],
            &mut mount,
            Fake::default(),
            Mem::default(),
            Box::new(|_, _| true),
        );
        s.tick(secs(0));
        let id = scans(&s)[0].0;
        let who = derive_for(&mut mount, &root);
        done_scan(&mut s, id, who, &[("f", 1, 1)], secs(1));
        s.rederive(&mut mount, secs(2));
        s.tick(secs(3));
        assert_eq!(s.sink.scans, [("r".to_string(), true)]);
    }

    fn derive_for(mount: &mut std::fs::File, root: &std::path::Path) -> MountIdentity {
        crate::worker::scan::mount_identity(mount, root)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn coordinator_never_opens_a_root() {
        let base = std::env::temp_dir().join(format!("llm-index-noroot-{}", std::process::id()));
        std::fs::create_dir_all(base.join("root")).unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "index::sched::tests::coordinator_never_opens_a_root_child",
                "--nocapture",
            ])
            .env("LLM_INDEX_NOROOT_BASE", &base)
            .output()
            .unwrap();
        std::fs::remove_dir_all(&base).unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && text.contains("1 passed"),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn wt_case(skipped: &[(&str, &str)], files: &[(&str, u64, i64)]) -> T {
        let (mut s, who) = identity_case(StoredUuid::Absent, None, false);
        s.queue_one(0, "wt/f.md".into(), 1, 2);
        identity_scan(&mut s, who, true, files, skipped);
        s
    }

    #[test]
    fn accepted_scan_drops_queued_work_under_a_worktree_and_ignores_its_results() {
        let mut s = wt_case(&[("wt", "worktree")], &[("f", 1, 2)]);
        assert!(s.roots[0].skipped_dirs.contains("wt"));
        assert!(!s.roots[0].queue.contains(&"wt/f.md".to_string()));
        assert!(!s.roots[0].queued.contains_key("wt/f.md"));
        s.queue_one(0, "wt/g.md".into(), 1, 2);
        assert!(!s.roots[0].queued.contains_key("wt/g.md"));
        // an in-flight result for a skipped path is dropped, the worker moves on
        let (mut s, e) = extracting(&[("f", 10, 5), ("g", 1, 1)]);
        s.roots[0].skipped_dirs.insert("f".into());
        s.handle(e, extracted_msg("f"), secs(2));
        assert!(s.sink.extracted.is_empty());
        assert!(extracts(&s).iter().any(|(_, j)| j.contains("\"g\"")));
    }

    #[test]
    fn next_accepted_scan_without_the_skip_queues_the_path_again() {
        let mut s = wt_case(&[("wt", "worktree")], &[("f", 1, 2)]);
        let mut who = ident("/mnt/nas", "/dev/d2", "ext4", 2);
        who.fs_uuid = Some("aabb".into());
        identity_scan(&mut s, who, true, &[("f", 1, 2), ("wt/f.md", 1, 2)], &[]);
        assert!(s.roots[0].skipped_dirs.is_empty());
        assert!(s.roots[0].queued.contains_key("wt/f.md"));
    }

    #[test]
    fn partial_scan_leaves_skipped_dirs_alone() {
        let (mut s, who) = identity_case(StoredUuid::Absent, None, false);
        s.roots[0].skipped_dirs.insert("old".into());
        identity_scan(&mut s, who, false, &[("f", 1, 2)], &[("wt", "worktree")]);
        assert_eq!(s.roots[0].skipped_dirs, HashSet::from(["old".to_string()]));
    }

    #[test]
    fn evidence_leaves_out_worktree_and_cache_but_not_other_skips() {
        // meta: 2 files under the skip, 2 outside; half of the total is skipped
        for (reason, expected) in [("worktree", true), ("cache", true), ("ignored", false)] {
            let (mut s, who) = identity_case(StoredUuid::Absent, None, false);
            s.sink.meta = vec![
                ("wt/a".into(), 1, 2),
                ("wt/b".into(), 1, 2),
                ("c".into(), 1, 2),
                ("d".into(), 1, 2),
            ];
            identity_scan(
                &mut s,
                who,
                true,
                &[("c", 1, 2), ("d", 1, 2)],
                &[("wt", reason)],
            );
            assert_eq!(s.sink.uuids["r"].is_some(), expected, "{reason}");
        }
        // every indexed row is under the skip: total == 0, rejected
        let (mut s, who) = identity_case(StoredUuid::Absent, None, false);
        s.sink.meta = vec![("wt/a".into(), 1, 2), ("wt/b".into(), 1, 2)];
        identity_scan(&mut s, who, true, &[], &[("wt", "worktree")]);
        assert_eq!(s.sink.uuids["r"], None);
    }
}
