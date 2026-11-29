//! Disk cache reads off the UI thread: while `j`/`k` pass over rows, the
//! details they show are read from disk by a worker and painted when they land, so a slow disk
//! (a cold page cache, a busy machine) never holds up a key.

use super::Key;
use crate::forge::cache::{Cache, CacheKey, Envelope};
use crate::forge::request::Payload;
use crate::forge::request::Read;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

/// What the disk holds for a key.
pub(super) enum Found {
    Payload(Envelope<Payload>),
    /// A "not found" the forge gave last time.
    Missing(Envelope<String>),
    Nothing,
}

/// Read `key`'s entry, or its "not found" marker where one is kept.
pub(super) fn read(cache: &Cache, key: &Key, cache_key: &CacheKey) -> Found {
    if let Some(envelope) = cache.get::<Payload>(cache_key) {
        return Found::Payload(envelope);
    }
    // A 404 for the repository, a list or the inbox means the scope is wrong: asked again.
    if matches!(
        key,
        Key::Repository | Key::List(..) | Key::Inbox(..) | Key::RowChecks(_)
    ) {
        return Found::Nothing;
    }
    match cache.get::<String>(&cache_key.missing()) {
        Some(envelope) => Found::Missing(envelope),
        None => Found::Nothing,
    }
}

pub(super) struct Loaded {
    pub key: Key,
    pub read: Read,
    pub epoch: u64,
    pub cache_key: CacheKey,
    pub found: Found,
}

type Job = Box<dyn FnOnce(&Cache, &Sender<Loaded>) + Send>;

#[derive(Default)]
pub(super) struct Disk {
    jobs: Option<Sender<Job>>,
    replies: Option<Receiver<Loaded>>,
    /// Keys asked of the disk and not answered yet.
    pub(super) loading: HashMap<Key, Instant>,
    /// Answers that landed while `wait` waited for another key.
    early: Vec<Loaded>,
}

impl Disk {
    /// Ask the worker for `key`'s entry; the answer comes back through `replies`.
    pub(super) fn load(
        &mut self,
        cache: &Arc<Cache>,
        key: Key,
        what: Read,
        cache_key: CacheKey,
        epoch: u64,
    ) {
        if self.loading.contains_key(&key) {
            return;
        }
        if self.start(cache)
            && let Some(jobs) = &self.jobs
        {
            let requested = key.clone();
            let job: Job = Box::new(move |cache, sender| {
                let found = read(cache, &requested, &cache_key);
                let _ = sender.send(Loaded {
                    key: requested,
                    read: what,
                    epoch,
                    cache_key,
                    found,
                });
            });
            if jobs.send(job).is_ok() {
                self.loading.insert(key, Instant::now());
            }
        }
    }

    pub(super) fn scan_lists(
        &mut self,
        cache: &Arc<Cache>,
        scan: impl FnOnce(&Cache) + Send + 'static,
    ) -> bool {
        self.start(cache)
            && self
                .jobs
                .as_ref()
                .is_some_and(|jobs| jobs.send(Box::new(move |cache, _| scan(cache))).is_ok())
    }

    fn start(&mut self, cache: &Arc<Cache>) -> bool {
        if self.jobs.is_none() {
            let (jobs, inbox) = mpsc::channel::<Job>();
            let (sender, replies) = mpsc::channel();
            let cache = cache.clone();
            let spawned = std::thread::Builder::new()
                .name("dusty-forge-disk".into())
                .spawn(move || {
                    while let Ok(job) = inbox.recv() {
                        job(&cache, &sender);
                    }
                });
            if spawned.is_err() {
                return false;
            }
            self.jobs = Some(jobs);
            self.replies = Some(replies);
        }
        true
    }

    /// `key`'s answer, if it lands before `until`. Others that land meanwhile are kept for
    /// `replies`.
    pub(super) fn wait(&mut self, key: &Key, until: Instant) -> Option<Loaded> {
        let replies = self.replies.as_ref()?;
        loop {
            let left = until.checked_duration_since(Instant::now())?;
            let answer = replies.recv_timeout(left).ok()?;
            self.loading.remove(&answer.key);
            if answer.key == *key {
                return Some(answer);
            }
            self.early.push(answer);
        }
    }

    /// Answers that landed since the last call.
    pub(super) fn replies(&mut self) -> Vec<Loaded> {
        let Some(replies) = &self.replies else {
            return Vec::new();
        };
        let mut loaded = std::mem::take(&mut self.early);
        let landed = loaded.len();
        loaded.extend(replies.try_iter());
        for answer in &loaded[landed..] {
            self.loading.remove(&answer.key);
        }
        loaded
    }
}
