//! Repository status reads and accepted snapshots.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::Hash;
use std::hash::Hasher;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::TryRecvError;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use thiserror::Error;

#[derive(
    Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub struct GitStatusRequestId(pub u64);
pub use crate::ui::GitRepositoryId;
#[derive(
    Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub enum GitFileStatus {
    Untracked,
    Added,
    Modified,
    TypeChanged,
    Deleted,
    Renamed,
    Conflicted,
}
/// What a change set is relative to. A caller never has to infer this: the reader that
/// produced the data states it.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum GitChangeSource {
    /// HEAD to index: what a commit would record.
    Staged,
    /// Index to disk: changed but not yet staged.
    Unstaged,
    /// Unsaved editor content relative to the index, at one exact document revision.
    Unsaved { document_revision: u64 },
}
/// Which sources currently differ for one path. A false bit is not a claim that the source
/// matches; it means the reader attributed no change to it.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    serde::Serialize,
    serde::Deserialize,
)]
pub struct GitChangeSources {
    pub staged: bool,
    pub unstaged: bool,
    pub unsaved_document_revision: Option<u64>,
}
impl GitChangeSource {
    /// Plain-text label for this source, for a picker row's secondary text.
    #[must_use]
    pub const fn source_label(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Unstaged => "unstaged",
            Self::Unsaved { .. } => "unsaved",
        }
    }
}
impl GitChangeSources {
    /// Plain-text label naming every source that currently differs for one path. Returned as a
    /// `&'static str` so composing a bounded row allocates nothing, and so a path that is both
    /// staged and further modified is never described as only one of them.
    #[must_use]
    pub const fn source_label(&self) -> &'static str {
        match (
            self.staged,
            self.unstaged,
            self.unsaved_document_revision.is_some(),
        ) {
            (true, true, true) => "staged+unstaged+unsaved",
            (true, true, false) => "staged+unstaged",
            (true, false, true) => "staged+unsaved",
            (false, true, true) => "unstaged+unsaved",
            (true, false, false) => "staged",
            (false, true, false) => "unstaged",
            (false, false, true) => "unsaved",
            (false, false, false) => "unchanged",
        }
    }
    #[must_use]
    pub const fn contains(&self, source: GitChangeSource) -> bool {
        match source {
            GitChangeSource::Staged => self.staged,
            GitChangeSource::Unstaged => self.unstaged,
            GitChangeSource::Unsaved { document_revision } => {
                matches!(self.unsaved_document_revision, Some(held) if held == document_revision)
            }
        }
    }
    #[must_use]
    pub const fn count(&self) -> u8 {
        self.staged as u8 + self.unstaged as u8 + self.unsaved_document_revision.is_some() as u8
    }
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count() == 0
    }
}
/// Unsaved editor content offered to a Git reader as data. The Git owner holds no editor
/// state; a caller supplies the bounded list and the reader only attributes it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitUnsavedDocument {
    pub relative_path: PathBuf,
    pub document_revision: u64,
}
impl GitUnsavedDocument {
    #[must_use]
    pub fn new(relative_path: PathBuf, document_revision: u64) -> Self {
        Self {
            relative_path,
            document_revision,
        }
    }
}
/// Resolve the unsaved revision for one workspace-relative path. The list is expected to be
/// sorted and duplicate-free by the validator; binary search keeps lookup logarithmic.
#[must_use]
pub fn unsaved_document_revision(
    documents: &[GitUnsavedDocument],
    relative_path: &Path,
) -> Option<u64> {
    documents
        .binary_search_by(|document| document.relative_path.as_path().cmp(relative_path))
        .ok()
        .map(|index| documents[index].document_revision)
}
/// Reject an unsaved list that is unsorted, duplicated, revision-zero, or beyond the
/// status policy. The list is bounded by the
/// same file and path-byte limits the caller already accepted.
pub fn validate_unsaved_documents(
    documents: &[GitUnsavedDocument],
    maximum_files: usize,
    maximum_path_bytes: usize,
) -> Result<(), GitStatusError> {
    if documents.len() > maximum_files || documents.len() > 100_000 {
        return Err(GitStatusError::InvalidPolicy);
    }
    let mut bytes = 0usize;
    let mut previous: Option<&Path> = None;
    for document in documents {
        if document.document_revision == 0
            || document.relative_path.is_absolute()
            || document
                .relative_path
                .components()
                .any(|component| !matches!(component, std::path::Component::Normal(_)))
        {
            return Err(GitStatusError::InvalidPolicy);
        }
        if previous.is_some_and(|last| last >= document.relative_path.as_path()) {
            return Err(GitStatusError::InvalidPolicy);
        }
        bytes = bytes.saturating_add(document.relative_path.as_os_str().len());
        previous = Some(document.relative_path.as_path());
    }
    if bytes > maximum_path_bytes {
        return Err(GitStatusError::InvalidPolicy);
    }
    Ok(())
}
/// Lines added and removed in each file that differs from HEAD, staged or not, as
/// `git diff --numstat HEAD` counts them. Keys are absolute paths in the working tree; untracked
/// and binary files are left out, and so is everything past the first `limit` files.
pub fn git_line_counts(path: &Path, limit: usize) -> Option<BTreeMap<PathBuf, (usize, usize)>> {
    let repo = git2::Repository::discover(path).ok()?;
    let workdir = repo.workdir()?.to_path_buf();
    let head = repo.head().ok().and_then(|head| head.peel_to_tree().ok());
    let diff = repo
        .diff_tree_to_workdir_with_index(head.as_ref(), None)
        .ok()?;
    let mut counts = BTreeMap::new();
    for index in 0..diff.deltas().len().min(limit) {
        let Ok(Some(patch)) = git2::Patch::from_diff(&diff, index) else {
            continue;
        };
        let delta = patch.delta();
        let Some(file) = delta.new_file().path().or_else(|| delta.old_file().path()) else {
            continue;
        };
        if delta.flags().is_binary() {
            continue;
        }
        if let Ok((_, added, removed)) = patch.line_stats() {
            counts.insert(workdir.join(file), (added, removed));
        }
    }
    Some(counts)
}
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize)]
pub struct GitStatusEntry {
    pub relative_path: PathBuf,
    /// Repository-relative source of a rename, including sources outside a nested scope.
    pub original_path: Option<PathBuf>,
    pub status: GitFileStatus,
    pub staged_status: Option<GitFileStatus>,
    pub unstaged_status: Option<GitFileStatus>,
    pub sources: GitChangeSources,
}
impl GitStatusEntry {
    #[must_use]
    pub fn change_code(&self) -> String {
        if self.status == GitFileStatus::Conflicted {
            return "UU".into();
        }
        if self.status == GitFileStatus::Untracked {
            return "??".into();
        }
        let letter = |status: &Option<GitFileStatus>| match status {
            Some(GitFileStatus::Added) => 'A',
            Some(GitFileStatus::Modified) => 'M',
            Some(GitFileStatus::TypeChanged) => 'T',
            Some(GitFileStatus::Deleted) => 'D',
            Some(GitFileStatus::Renamed) => 'R',
            Some(GitFileStatus::Conflicted) => 'U',
            Some(GitFileStatus::Untracked) => '?',
            None => ' ',
        };
        format!(
            "{}{}",
            letter(&self.staged_status),
            letter(&self.unstaged_status)
        )
    }
}
/// The line changes counted against HEAD, or lines in an untracked file.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GitLineCounts {
    pub added: usize,
    pub removed: usize,
}

/// Whether to collect line counts in addition to the ordinary status.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GitStatusLineCounts {
    #[default]
    Omit,
    Include,
}

/// The on-disk state used to tell whether a status snapshot needs a refresh.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GitDiskStamp {
    modified: [Option<std::time::SystemTime>; 2],
    head: Option<crate::GitHeadId>,
}

impl GitDiskStamp {
    /// Read the index and HEAD from disk. Call this on a worker.
    #[must_use]
    pub fn read(repository: &Path, git_dir: &Path) -> Option<Self> {
        let head = crate::git_head_id(repository).ok()?;
        let modified = ["index", "HEAD"].map(|name| {
            std::fs::metadata(git_dir.join(name))
                .and_then(|file| file.modified())
                .ok()
        });
        Some(Self { modified, head })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GitStatusSnapshot {
    pub request_id: GitStatusRequestId,
    pub root_revision: u64,
    pub repository: PathBuf,
    /// The folder holding this checkout's index and HEAD.
    pub git_dir: PathBuf,
    /// Timestamp and HEAD observed when the worker began this status read.
    #[serde(skip)]
    pub disk_stamp: Option<GitDiskStamp>,
    /// The paused operation and its conflicted index entries from the same refresh.
    #[serde(skip)]
    pub conflict_state:
        Option<std::sync::Arc<Result<crate::GitConflictState, crate::GitConflictError>>>,
    /// The parent repository's name when the scope is a linked worktree.
    pub worktree_repository: Option<String>,
    pub scope_root: PathBuf,
    pub repository_id: GitRepositoryId,
    /// Entries sorted by their scope-relative paths.
    pub entries: Vec<GitStatusEntry>,
    /// Counts keyed by absolute path, including totals for ancestor directories.
    #[serde(default)]
    pub line_counts: BTreeMap<PathBuf, GitLineCounts>,
    pub truncated: bool,
    pub revision: u64,
}
impl GitStatusSnapshot {
    /// Find the file's index and worktree status by absolute path.
    #[must_use]
    pub fn entry(&self, absolute_path: &Path) -> Option<&GitStatusEntry> {
        let relative = absolute_path.strip_prefix(&self.scope_root).ok()?;
        let index = self
            .entries
            .binary_search_by(|entry| entry.relative_path.as_path().cmp(relative))
            .ok()?;
        self.entries.get(index)
    }

    /// Update editor-only changes without re-reading or changing the disk status revision.
    pub fn reconcile_unsaved_documents(
        &mut self,
        documents: &[GitUnsavedDocument],
        maximum_files: usize,
        maximum_path_bytes: usize,
    ) {
        self.entries
            .retain(|entry| entry.sources.staged || entry.sources.unstaged);
        for entry in &mut self.entries {
            entry.sources.unsaved_document_revision = None;
        }
        let mut bytes: usize = self
            .entries
            .iter()
            .map(|entry| entry.relative_path.as_os_str().len())
            .sum();
        for document in documents {
            let position = match self.entries.binary_search_by(|entry| {
                entry.relative_path.as_path().cmp(&document.relative_path)
            }) {
                Ok(position) => {
                    self.entries[position].sources.unsaved_document_revision =
                        Some(document.document_revision);
                    continue;
                }
                Err(position) => position,
            };
            let cost = document.relative_path.as_os_str().len();
            if self.entries.len() >= maximum_files
                || bytes.saturating_add(cost) > maximum_path_bytes
            {
                self.truncated = true;
                continue;
            }
            bytes += cost;
            self.entries.insert(
                position,
                GitStatusEntry {
                    relative_path: document.relative_path.clone(),
                    original_path: None,
                    status: GitFileStatus::Modified,
                    staged_status: None,
                    unstaged_status: None,
                    sources: GitChangeSources {
                        staged: false,
                        unstaged: false,
                        unsaved_document_revision: Some(document.document_revision),
                    },
                },
            );
        }
    }
}
#[derive(Clone, Debug)]
pub struct GitStatusPolicy {
    pub root: PathBuf,
    pub root_revision: u64,
    pub maximum_files: usize,
    pub maximum_path_bytes: usize,
    pub deadline: Duration,
}
#[derive(Debug, Error)]
pub enum GitStatusError {
    #[error("invalid git status policy")]
    InvalidPolicy,
    #[error("not a Git repository")]
    NotRepository,
    #[error("Git repository is outside workspace scope")]
    OutsideScope,
    #[error("bare Git repositories are unsupported")]
    BareUnsupported,
    #[error("Git status deadline exceeded")]
    Deadline,
    #[error("Git status was cancelled")]
    Cancelled,
    #[error("Git status worker stopped")]
    Stopped,
    #[error("Git backend failed: {0}")]
    Backend(String),
}
#[derive(Debug)]
pub(super) enum Event {
    Complete(Result<GitStatusSnapshot, GitStatusError>),
}
#[derive(Default)]
pub struct GitStatusWorker {
    next: u64,
    cancel: Option<Arc<AtomicBool>>,
    receiver: Option<Receiver<Event>>,
    accepted: Option<GitStatusSnapshot>,
    active_request_id: Option<GitStatusRequestId>,
    revision: u64,
    worker: Option<thread::JoinHandle<()>>,
    pending: Option<StatusRequest>,
}

struct StatusRequest {
    id: GitStatusRequestId,
    policy: GitStatusPolicy,
    unsaved: Vec<GitUnsavedDocument>,
    line_counts: GitStatusLineCounts,
}
impl GitStatusWorker {
    pub fn start(&mut self, policy: GitStatusPolicy) -> Result<GitStatusRequestId, GitStatusError> {
        self.start_with_unsaved(policy, Vec::new())
    }

    /// Start a status read that also attributes unsaved editor content. The list is bounded
    /// by the policy's own file and path-byte limits and must be sorted by path.
    pub fn start_with_unsaved(
        &mut self,
        policy: GitStatusPolicy,
        unsaved: Vec<GitUnsavedDocument>,
    ) -> Result<GitStatusRequestId, GitStatusError> {
        self.start_with_details(policy, unsaved, GitStatusLineCounts::Omit)
    }

    /// Start the same bounded status refresh, with optional worktree line counts.
    pub fn start_with_details(
        &mut self,
        policy: GitStatusPolicy,
        unsaved: Vec<GitUnsavedDocument>,
        line_counts: GitStatusLineCounts,
    ) -> Result<GitStatusRequestId, GitStatusError> {
        if policy.maximum_files == 0
            || policy.maximum_files > 100_000
            || policy.maximum_path_bytes == 0
            || policy.maximum_path_bytes > 16 * 1024 * 1024
            || policy.deadline.is_zero()
            || policy.deadline > Duration::from_secs(30)
        {
            return Err(GitStatusError::InvalidPolicy);
        }
        validate_unsaved_documents(&unsaved, policy.maximum_files, policy.maximum_path_bytes)?;
        self.cancel();
        self.next = self.next.saturating_add(1);
        let request_id = GitStatusRequestId(self.next);
        self.active_request_id = Some(request_id);
        self.pending = Some(StatusRequest {
            id: request_id,
            policy,
            unsaved,
            line_counts,
        });
        self.launch_pending()?;
        Ok(request_id)
    }
    fn launch_pending(&mut self) -> Result<(), GitStatusError> {
        // Wait off the UI thread for cancellation to finish before launching another scan.
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            return Ok(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let Some(StatusRequest {
            id: request_id,
            policy,
            unsaved,
            line_counts,
        }) = self.pending.take()
        else {
            return Ok(());
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let worker = Arc::clone(&cancel);
        let (tx, rx) = mpsc::sync_channel(1);
        self.worker = Some(
            thread::Builder::new()
                .name(format!("dusty-git-status-{}", request_id.0))
                .spawn(move || {
                    let result = read_status_with_details(
                        request_id,
                        &policy,
                        &unsaved,
                        line_counts,
                        &worker,
                    );
                    let _ = tx.send(Event::Complete(result));
                })
                .map_err(|_| GitStatusError::Stopped)?,
        );
        self.cancel = Some(cancel);
        self.receiver = Some(rx);
        Ok(())
    }
    pub fn cancel(&mut self) {
        if let Some(c) = self.cancel.take() {
            c.store(true, Ordering::Release)
        }
        self.receiver = None;
        self.pending = None;
        self.active_request_id = None
    }
    pub fn poll(&mut self) -> Result<Option<&GitStatusSnapshot>, GitStatusError> {
        self.launch_pending()?;
        let Some(rx) = &self.receiver else {
            return Ok(None);
        };
        match rx.try_recv() {
            Ok(Event::Complete(result)) => {
                let mut snapshot = result?;
                if self.active_request_id != Some(snapshot.request_id) {
                    return Ok(None);
                }
                let changed = self.accepted.as_ref().is_none_or(|old| {
                    old.repository != snapshot.repository
                        || old.scope_root != snapshot.scope_root
                        || old.entries != snapshot.entries
                        || old.line_counts != snapshot.line_counts
                        || old.truncated != snapshot.truncated
                        || old.root_revision != snapshot.root_revision
                });
                if changed {
                    self.revision = self.revision.saturating_add(1)
                }
                snapshot.revision = self.revision;
                self.accepted = Some(snapshot);
                self.receiver = None;
                self.active_request_id = None;
                Ok(self.accepted.as_ref())
            }
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(GitStatusError::Stopped),
        }
    }
    pub const fn request_id(&self) -> u64 {
        self.next
    }
    pub fn snapshot_if_changed(&self, last: u64) -> Option<&GitStatusSnapshot> {
        self.accepted.as_ref().filter(|s| s.revision != last)
    }
}
impl Drop for GitStatusWorker {
    fn drop(&mut self) {
        self.cancel()
    }
}
pub(super) fn backend(message: &str) -> GitStatusError {
    GitStatusError::Backend(message.chars().take(1024).collect())
}
pub(super) fn git_status_precedence(status: &GitFileStatus) -> u8 {
    match status {
        GitFileStatus::Untracked => 0,
        GitFileStatus::Added => 1,
        GitFileStatus::Modified | GitFileStatus::TypeChanged => 2,
        GitFileStatus::Renamed => 3,
        GitFileStatus::Deleted => 4,
        GitFileStatus::Conflicted => 5,
    }
}

fn folder_status_precedence(status: &GitFileStatus) -> u8 {
    match status {
        GitFileStatus::Renamed => 0,
        GitFileStatus::Untracked => 1,
        GitFileStatus::Added => 2,
        GitFileStatus::Modified | GitFileStatus::TypeChanged | GitFileStatus::Deleted => 3,
        GitFileStatus::Conflicted => 4,
    }
}

/// Keep each file's merged status and roll the most serious change from either
/// Git column into its ancestor directories. Deletions count as modifications there.
#[must_use]
pub fn aggregate_git_status(
    scope_root: &Path,
    entries: &[GitStatusEntry],
) -> std::collections::BTreeMap<PathBuf, GitFileStatus> {
    let mut result = std::collections::BTreeMap::new();
    for entry in entries {
        if entry.relative_path.is_absolute()
            || entry
                .relative_path
                .components()
                .any(|component| !matches!(component, std::path::Component::Normal(_)))
        {
            continue;
        }
        let absolute = scope_root.join(&entry.relative_path);
        if !absolute.starts_with(scope_root) {
            continue;
        }
        let folder_status = entry
            .staged_status
            .iter()
            .chain(&entry.unstaged_status)
            .chain(std::iter::once(&entry.status))
            .max_by_key(|status| folder_status_precedence(status))
            .unwrap_or(&entry.status);
        let folder_status = if *folder_status == GitFileStatus::Deleted {
            &GitFileStatus::Modified
        } else {
            folder_status
        };
        let mut current = Some(absolute.as_path());
        while let Some(path) = current.filter(|path| path.starts_with(scope_root)) {
            let status = if path == absolute.as_path() && path != scope_root {
                &entry.status
            } else {
                folder_status
            };
            let replace = result.get(path).is_none_or(|existing| {
                folder_status_precedence(status) > folder_status_precedence(existing)
            });
            if replace {
                result.insert(path.to_path_buf(), status.clone());
            }
            if path == scope_root {
                break;
            }
            current = path.parent();
        }
    }
    result
}

fn check_status_deadline(
    policy: &GitStatusPolicy,
    started: Instant,
    cancel: &AtomicBool,
) -> Result<(), GitStatusError> {
    if cancel.load(Ordering::Acquire) {
        Err(GitStatusError::Cancelled)
    } else if started.elapsed() >= policy.deadline {
        Err(GitStatusError::Deadline)
    } else {
        Ok(())
    }
}

/// Run Git under the existing job supervisor so a stalled scan can be killed and reaped.
pub(super) fn status_command(
    workdir: &Path,
    arguments: &[&str],
    policy: &GitStatusPolicy,
    started: Instant,
    cancel: &AtomicBool,
) -> Result<(Vec<u8>, bool), GitStatusError> {
    use crate::process::JobEvent;
    use crate::process::JobPolicy;
    use crate::process::JobRequest;
    use crate::process::JobStream;
    use crate::process::JobSupervisor;
    check_status_deadline(policy, started, cancel)?;
    let program = crate::process::discover_executable("git")
        .ok_or_else(|| backend("git executable not found"))?;
    let maximum_output_bytes = policy
        .maximum_path_bytes
        .saturating_mul(2)
        .saturating_add(policy.maximum_files.saturating_mul(128))
        .clamp(1024, 64 * 1024 * 1024);
    let mut environment = super::command::environment();
    environment.insert("GIT_OPTIONAL_LOCKS".into(), "0".into());
    let mut jobs = JobSupervisor::new(16);
    let job = jobs
        .start(JobRequest {
            program,
            argv0: None,
            // The user's `core.fsmonitor` stays on: on a big worktree it spares `git diff` an
            // lstat of every file. `diff.autoRefreshIndex` stays on too: without it a file
            // whose stat data alone changed would list as modified.
            arguments: ["-c", "color.ui=false"]
                .into_iter()
                .chain(arguments.iter().copied())
                .map(Into::into)
                .collect(),
            cwd: workdir.to_path_buf(),
            environment,
            root_revision: policy.root_revision,
            stdin: None,
            policy: JobPolicy {
                maximum_output_bytes,
                maximum_line_bytes: maximum_output_bytes.min(16 * 1024 * 1024),
                timeout: policy
                    .deadline
                    .saturating_sub(started.elapsed())
                    .max(Duration::from_nanos(1)),
                ..JobPolicy::default()
            },
        })
        .map_err(|error| backend(&error.to_string()))?;
    let mut output = Vec::new();
    let mut stderr = Vec::new();
    let mut truncated = false;
    let mut failure = None;
    loop {
        if failure.is_none() {
            failure = check_status_deadline(policy, started, cancel).err();
            if failure.is_some() {
                let _ = jobs.cancel(job);
            }
        }
        for event in jobs.poll() {
            match event {
                JobEvent::Output {
                    stream: JobStream::Stdout,
                    bytes,
                    truncated: clipped,
                    abandoned,
                    ..
                } => {
                    if abandoned {
                        return Err(backend("Git status standard output is incomplete"));
                    }
                    if !truncated {
                        output.extend(bytes);
                    }
                    if clipped && !truncated {
                        truncated = true;
                        let _ = jobs.cancel(job);
                    }
                }
                JobEvent::Output {
                    stream: JobStream::Stderr,
                    bytes,
                    ..
                } => {
                    stderr.extend(
                        bytes
                            .into_iter()
                            .take(1024usize.saturating_sub(stderr.len())),
                    );
                }
                JobEvent::Exited {
                    code, timed_out, ..
                } => {
                    if let Some(error) = failure {
                        return Err(error);
                    }
                    if timed_out {
                        return Err(GitStatusError::Deadline);
                    }
                    if code != Some(0) && !truncated {
                        return Err(backend(&String::from_utf8_lossy(&stderr)));
                    }
                    return Ok((output, truncated));
                }
                JobEvent::Failed { message, .. } => {
                    return Err(failure.unwrap_or_else(|| backend(&message)));
                }
                JobEvent::Started { .. } => {}
            }
        }
        thread::sleep(Duration::from_millis(2));
    }
}

fn parse_numstat(output: &[u8]) -> impl Iterator<Item = (PathBuf, GitLineCounts)> {
    let mut fields = output
        .split_inclusive(|byte| *byte == 0)
        .filter_map(|field| field.strip_suffix(&[0]));
    std::iter::from_fn(move || {
        while let Some(field) = fields.next() {
            let mut parts = field.splitn(3, |byte| *byte == b'\t');
            let (Some(added), Some(removed), Some(path)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let path = if path.is_empty() {
                // In -z output, renames/copies have a NUL before the old and new paths.
                fields.next()?;
                fields.next()?
            } else {
                path
            };
            let parse = |number| std::str::from_utf8(number).ok()?.parse::<usize>().ok();
            // A binary record has "-" for both counts, including when it was renamed.
            if let (Some(added), Some(removed), Some(path)) = (
                parse(added),
                parse(removed),
                crate::conflict::git_path(path),
            ) {
                return Some((path, GitLineCounts { added, removed }));
            }
        }
        None
    })
}

fn aggregate_line_counts(
    root: &Path,
    files: impl IntoIterator<Item = (PathBuf, GitLineCounts)>,
) -> BTreeMap<PathBuf, GitLineCounts> {
    let mut result = BTreeMap::<PathBuf, GitLineCounts>::new();
    for (path, counts) in files {
        if counts.added == 0 && counts.removed == 0 {
            continue;
        }
        for ancestor in path.ancestors().take_while(|path| path.starts_with(root)) {
            let total = result
                .entry(ancestor.to_path_buf())
                .or_insert(GitLineCounts {
                    added: 0,
                    removed: 0,
                });
            total.added = total.added.saturating_add(counts.added);
            total.removed = total.removed.saturating_add(counts.removed);
        }
    }
    result
}

fn count_untracked_lines(path: &Path) -> Option<GitLineCounts> {
    const MAXIMUM_BYTES: u64 = 1024 * 1024;
    let bytes = crate::files::read_file_bounded(path, MAXIMUM_BYTES).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    let added = bytes.iter().filter(|&&byte| byte == b'\n').count()
        + usize::from(bytes.last().is_some_and(|&last| last != b'\n'));
    Some(GitLineCounts { added, removed: 0 })
}

#[cfg(test)]
pub(super) fn read_status(
    request_id: GitStatusRequestId,
    policy: &GitStatusPolicy,
    unsaved: &[GitUnsavedDocument],
    cancel: &AtomicBool,
) -> Result<GitStatusSnapshot, GitStatusError> {
    read_status_with_details(
        request_id,
        policy,
        unsaved,
        GitStatusLineCounts::Omit,
        cancel,
    )
}

fn read_status_with_details(
    request_id: GitStatusRequestId,
    p: &GitStatusPolicy,
    unsaved: &[GitUnsavedDocument],
    line_counts: GitStatusLineCounts,
    cancel: &AtomicBool,
) -> Result<GitStatusSnapshot, GitStatusError> {
    let root = crate::files::canonicalize(&p.root).map_err(|e| backend(&e.to_string()))?;
    let repo = git2::Repository::discover(&root).map_err(|_| GitStatusError::NotRepository)?;
    let workdir = repo.workdir().ok_or(GitStatusError::BareUnsupported)?;
    let workdir = crate::files::canonicalize(workdir).map_err(|e| backend(&e.to_string()))?;
    if !root.starts_with(&workdir) && !workdir.starts_with(&root) {
        return Err(GitStatusError::OutsideScope);
    }
    let started = Instant::now();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    workdir.hash(&mut hasher);
    let repository_id = GitRepositoryId(hasher.finish());
    let disk_stamp = GitDiskStamp::read(&workdir, repo.path());
    let mut entries = BTreeMap::<PathBuf, GitStatusEntry>::new();
    let mut bytes = 0usize;
    let mut truncated = false;
    let mut add = |repo_path: PathBuf,
                   original_path: Option<PathBuf>,
                   mut status: GitFileStatus,
                   source: GitChangeSource| {
        let absolute = workdir.join(&repo_path);
        let path = match absolute.strip_prefix(&root) {
            Ok(path) => path.to_path_buf(),
            Err(_) => {
                // A rename out of a nested workspace is still a removal inside it.
                let Some(path) = original_path.as_ref().and_then(|old| {
                    workdir
                        .join(old)
                        .strip_prefix(&root)
                        .ok()
                        .map(Path::to_path_buf)
                }) else {
                    return true;
                };
                status = GitFileStatus::Deleted;
                path
            }
        };
        let existing = entries.get(&path);
        let original_cost = original_path
            .as_ref()
            .map_or(0, |path| path.as_os_str().len());
        let old_original_cost = existing
            .and_then(|entry| entry.original_path.as_ref())
            .map_or(0, |path| path.as_os_str().len());
        let cost = if existing.is_none() {
            path.as_os_str().len()
        } else {
            0
        } + original_cost.saturating_sub(old_original_cost);
        if (existing.is_none() && entries.len() >= p.maximum_files)
            || bytes.saturating_add(cost) > p.maximum_path_bytes
        {
            truncated = true;
            return false;
        }
        bytes += cost;
        let entry = entries
            .entry(path.clone())
            .or_insert_with(|| GitStatusEntry {
                relative_path: path.clone(),
                original_path: None,
                status: status.clone(),
                staged_status: None,
                unstaged_status: None,
                sources: GitChangeSources {
                    unsaved_document_revision: unsaved_document_revision(unsaved, &path),
                    ..GitChangeSources::default()
                },
            });
        if original_path.is_some() {
            entry.original_path = original_path;
        }
        if git_status_precedence(&status) > git_status_precedence(&entry.status) {
            entry.status = status.clone();
        }
        match source {
            GitChangeSource::Staged => {
                entry.sources.staged = true;
                if entry.staged_status != Some(GitFileStatus::Conflicted) {
                    entry.staged_status = Some(status);
                }
            }
            GitChangeSource::Unstaged => {
                entry.sources.unstaged = true;
                if entry.unstaged_status != Some(GitFileStatus::Conflicted) {
                    entry.unstaged_status = Some(status);
                }
            }
            GitChangeSource::Unsaved { .. } => {}
        }
        if entry.status == GitFileStatus::Conflicted {
            entry.sources.staged = true;
            entry.sources.unstaged = true;
        }
        true
    };
    // Read the two comparisons independently: a staged rename's destination is not
    // necessarily the destination of a later worktree rename.
    let commands = [
        (
            vec![
                "diff",
                "--cached",
                "--raw",
                "-z",
                "--no-abbrev",
                "--no-ext-diff",
                "--no-textconv",
                "--find-renames",
                "--",
            ],
            GitChangeSource::Staged,
        ),
        (
            vec![
                "diff",
                "--raw",
                "-z",
                "--no-abbrev",
                "--no-ext-diff",
                "--no-textconv",
                "--find-renames",
                "--",
            ],
            GitChangeSource::Unstaged,
        ),
        (
            vec!["ls-files", "--others", "--exclude-standard", "-z", "--"],
            GitChangeSource::Unstaged,
        ),
    ];
    // The three run at once (each walks the index or the worktree; none writes it): on a big
    // repository the snapshot waits for the slowest instead of the sum.
    let outputs = thread::scope(|scope| {
        let workdir = workdir.as_path();
        let running = commands
            .iter()
            .map(|(arguments, _)| {
                let arguments = arguments.as_slice();
                scope.spawn(move || status_command(workdir, arguments, p, started, cancel))
            })
            .collect::<Vec<_>>();
        running
            .into_iter()
            .map(|command| command.join().unwrap_or(Err(GitStatusError::Stopped)))
            .collect::<Vec<_>>()
    });
    let mut output_truncated = false;
    let mut submodules = BTreeSet::new();
    for ((arguments, source), output) in commands.into_iter().zip(outputs) {
        let (output, clipped) = output?;
        output_truncated |= clipped;
        // The final split item is incomplete when output was bounded; never use it as a path.
        let mut fields = output
            .split_inclusive(|byte| *byte == 0)
            .filter_map(|field| field.strip_suffix(&[0]));
        while let Some(field) = fields.next() {
            check_status_deadline(p, started, cancel)?;
            let (path, original, status) = if arguments[0] == "ls-files" {
                (field, None, GitFileStatus::Untracked)
            } else {
                let kind = field
                    .rsplit(|byte| *byte == b' ')
                    .next()
                    .and_then(|kind| kind.first())
                    .copied();
                let Some(first) = fields.next() else {
                    break;
                };
                let (path, original) = if matches!(kind, Some(b'R' | b'C')) {
                    let Some(destination) = fields.next() else {
                        break;
                    };
                    (destination, crate::conflict::git_path(first))
                } else {
                    (first, None)
                };
                let status = match kind {
                    Some(b'A') => GitFileStatus::Added,
                    Some(b'D') => GitFileStatus::Deleted,
                    Some(b'T') => GitFileStatus::TypeChanged,
                    Some(b'R' | b'C') => GitFileStatus::Renamed,
                    Some(b'U') => GitFileStatus::Conflicted,
                    _ => GitFileStatus::Modified,
                };
                (path, original, status)
            };
            let path = crate::conflict::git_path(path)
                .ok_or_else(|| backend("unsupported Git path encoding"))?;
            if line_counts == GitStatusLineCounts::Include
                && field.first() == Some(&b':')
                && arguments[0] == "diff"
                && field[1..]
                    .split(|byte| *byte == b' ')
                    .take(2)
                    .any(|mode| mode == b"160000")
            {
                submodules.insert(workdir.join(&path));
                if let Some(original) = &original {
                    submodules.insert(workdir.join(original));
                }
            }
            if !add(path, original, status, source) {
                break;
            }
        }
    }
    truncated |= output_truncated;
    // Merge unsaved-only paths without repeatedly inserting into a sorted vector.
    for document in unsaved {
        check_status_deadline(p, started, cancel)?;
        if entries.contains_key(&document.relative_path) {
            continue;
        }
        let cost = document.relative_path.as_os_str().len();
        if entries.len() >= p.maximum_files || bytes.saturating_add(cost) > p.maximum_path_bytes {
            truncated = true;
            break;
        }
        bytes += cost;
        entries.insert(
            document.relative_path.clone(),
            GitStatusEntry {
                relative_path: document.relative_path.clone(),
                original_path: None,
                status: GitFileStatus::Modified,
                staged_status: None,
                unstaged_status: None,
                sources: GitChangeSources {
                    unsaved_document_revision: Some(document.document_revision),
                    ..GitChangeSources::default()
                },
            },
        );
    }
    let line_counts = if line_counts == GitStatusLineCounts::Include {
        let mut files = BTreeMap::new();
        // On an unborn branch HEAD does not exist. Still count untracked text files.
        if let Ok((output, false)) = status_command(
            &workdir,
            &[
                "diff",
                "HEAD",
                "--numstat",
                "-z",
                "--find-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--",
            ],
            p,
            started,
            cancel,
        ) {
            for (path, counts) in parse_numstat(&output) {
                let absolute = workdir.join(path);
                if !submodules.contains(&absolute)
                    && absolute
                        .strip_prefix(&root)
                        .ok()
                        .and_then(|path| entries.get(path))
                        .is_some_and(|entry| {
                            !matches!(
                                entry.status,
                                GitFileStatus::Conflicted | GitFileStatus::Untracked
                            )
                        })
                {
                    files.insert(absolute, counts);
                }
            }
        }
        for entry in entries
            .values()
            .filter(|entry| entry.status == GitFileStatus::Untracked)
        {
            if check_status_deadline(p, started, cancel).is_err() {
                break;
            }
            let absolute = root.join(&entry.relative_path);
            if !submodules.contains(&absolute)
                && let Some(counts) = count_untracked_lines(&absolute)
            {
                files.insert(absolute, counts);
            }
        }
        aggregate_line_counts(&root, files)
    } else {
        BTreeMap::new()
    };
    let read_conflicts = truncated
        || root != workdir
        || entries
            .values()
            .any(|entry| entry.status == GitFileStatus::Conflicted);
    let operation = crate::read_operation_state(&workdir);
    let conflict_state = if read_conflicts
        || operation
            .as_ref()
            .is_ok_and(crate::GitConflictState::is_paused)
    {
        crate::read_conflict_state(&workdir)
    } else {
        operation
    };
    let entries = entries.into_values().collect();
    let mut snapshot = GitStatusSnapshot {
        request_id,
        root_revision: p.root_revision,
        repository: workdir,
        git_dir: repo.path().to_path_buf(),
        disk_stamp,
        conflict_state: Some(std::sync::Arc::new(conflict_state)),
        worktree_repository: crate::files::linked_worktree_repository(&root),
        scope_root: root,
        repository_id,
        entries,
        line_counts,
        truncated,
        revision: 0,
    };
    snapshot.reconcile_unsaved_documents(unsaved, p.maximum_files, p.maximum_path_bytes);
    Ok(snapshot)
}

#[cfg(test)]
mod line_count_tests {
    use super::*;

    #[test]
    fn numstat_uses_nul_paths_and_the_rename_destination() {
        let output = b"12\t3\tpath with spaces\x00\
            4\t0\t\x00old name\x00new\tname\x00\
            -\t-\tbinary file\x00\
            -\t-\t\x00old binary\x00new binary\x00\
            0\t2\tlast name\x00";
        assert_eq!(
            parse_numstat(output).collect::<Vec<_>>(),
            vec![
                (
                    PathBuf::from("path with spaces"),
                    GitLineCounts {
                        added: 12,
                        removed: 3
                    }
                ),
                (
                    PathBuf::from("new\tname"),
                    GitLineCounts {
                        added: 4,
                        removed: 0
                    }
                ),
                (
                    PathBuf::from("last name"),
                    GitLineCounts {
                        added: 0,
                        removed: 2
                    }
                ),
            ]
        );
    }

    #[test]
    fn untracked_counts_are_bounded_and_text_only() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("untracked.txt");
        std::fs::write(&path, b"one\ntwo\nthree").unwrap();
        assert_eq!(
            count_untracked_lines(&path),
            Some(GitLineCounts {
                added: 3,
                removed: 0
            })
        );
        std::fs::write(&path, b"binary\x00data").unwrap();
        assert_eq!(count_untracked_lines(&path), None);
        std::fs::File::create(&path)
            .unwrap()
            .set_len(1024 * 1024 + 1)
            .unwrap();
        assert_eq!(count_untracked_lines(&path), None);
    }

    #[test]
    fn folder_totals_include_all_descendants() {
        let root = Path::new("workspace");
        let counts = aggregate_line_counts(
            root,
            [
                (
                    root.join("src/main.rs"),
                    GitLineCounts {
                        added: 5,
                        removed: 2,
                    },
                ),
                (
                    root.join("src/folded/inner.rs"),
                    GitLineCounts {
                        added: 1,
                        removed: 3,
                    },
                ),
                (
                    root.join("other/readme"),
                    GitLineCounts {
                        added: 2,
                        removed: 0,
                    },
                ),
            ],
        );
        assert_eq!(
            counts[&root.join("src/folded")],
            GitLineCounts {
                added: 1,
                removed: 3
            }
        );
        assert_eq!(
            counts[&root.join("src")],
            GitLineCounts {
                added: 6,
                removed: 5
            }
        );
        assert_eq!(
            counts[root],
            GitLineCounts {
                added: 8,
                removed: 5
            }
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use crate::status::*;

    fn policy(root: &Path) -> GitStatusPolicy {
        GitStatusPolicy {
            root: root.into(),
            root_revision: 1,
            maximum_files: 100,
            maximum_path_bytes: 4096,
            deadline: Duration::from_secs(2),
        }
    }

    /// A user's fsmonitor hook is consulted (the status gets its speed-up), and a file whose
    /// stat data alone changed is not listed.
    #[test]
    fn status_honours_the_users_fsmonitor() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |arguments: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(root)
                .args(arguments)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {arguments:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q", "--template="]);
        git(&["config", "user.name", "Status"]);
        git(&["config", "user.email", "status@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        // A protocol-2 hook that reports every path as possibly changed, and leaves a mark.
        let outside = tempfile::tempdir().unwrap();
        let hook = outside.path().join("fsmonitor-hook");
        let marker = outside.path().join("hook-ran");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\ntouch '{}'\nprintf 'token\\0/\\0'\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        git(&["config", "core.fsmonitor", hook.to_str().unwrap()]);
        // The index the user's own git wrote carries the fsmonitor token.
        std::fs::write(root.join("tracked.txt"), "one\n").unwrap();
        std::fs::write(root.join("edited.txt"), "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "fixture"]);
        let _ = std::fs::remove_file(&marker);
        // Stat-dirty but content-clean, and one real edit.
        let file = root.join("tracked.txt");
        let modified =
            std::fs::metadata(&file).unwrap().modified().unwrap() + Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        std::fs::write(root.join("edited.txt"), "two\n").unwrap();
        let snapshot = read_status(
            GitStatusRequestId(1),
            &policy(root),
            &[],
            &AtomicBool::new(false),
        )
        .unwrap();
        let paths = snapshot
            .entries
            .iter()
            .map(|entry| entry.relative_path.clone())
            .collect::<Vec<_>>();
        assert_eq!(paths, [PathBuf::from("edited.txt")]);
        assert!(
            marker.exists(),
            "the user's fsmonitor hook was not consulted"
        );
    }

    #[test]
    fn status_commands_enforce_deadlines_and_drain_cancelled_processes() {
        let dir = tempfile::tempdir().unwrap();
        let arguments = ["-c", "alias.dusty-stall=!sleep 30", "dusty-stall"];
        let mut policy = policy(dir.path());
        policy.deadline = Duration::from_millis(100);
        let started = Instant::now();
        assert!(matches!(
            status_command(
                dir.path(),
                &arguments,
                &policy,
                started,
                &AtomicBool::new(false)
            ),
            Err(GitStatusError::Deadline)
        ));
        assert!(started.elapsed() < Duration::from_secs(3));

        policy.deadline = Duration::from_secs(10);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            worker_cancel.store(true, Ordering::Release);
        });
        let started = Instant::now();
        assert!(matches!(
            status_command(dir.path(), &arguments, &policy, started, &cancel),
            Err(GitStatusError::Cancelled)
        ));
        worker.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn status_refresh_waits_for_previous_worker_and_keeps_only_latest_request() {
        let dir = tempfile::tempdir().unwrap();
        git2::Repository::init(dir.path()).unwrap();
        std::fs::write(dir.path().join("new"), "content").unwrap();
        let (release, wait) = mpsc::channel();
        let mut service = GitStatusWorker::default();
        service.worker = Some(thread::spawn(move || {
            let _ = wait.recv();
        }));
        let mut latest = GitStatusRequestId(0);
        for _ in 0..10 {
            latest = service.start(policy(dir.path())).unwrap();
            assert!(
                service.receiver.is_none(),
                "a second scan must not start while the old worker is alive"
            );
        }
        assert_eq!(service.pending.as_ref().unwrap().id, latest);
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(snapshot) = service.poll().unwrap() {
                assert_eq!(snapshot.request_id, latest);
                assert_eq!(snapshot.entries.len(), 1);
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
    }
}
