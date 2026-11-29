//! Conflict provenance, read from the repository on demand.
//!
//! Conflict views show base/ours/theirs/result; choosing a side edits the result buffer through
//! ordinary transactions. Saving and staging are separate steps.
//!
//! Conflict state is read from the repository. A write keeps the reviewed state so it can
//! refuse to replace a file that changed after it was shown.
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use thiserror::Error;

use crate::files::{self, VfsError, WriteExpectation};

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum GitConflictError {
    #[error("repository could not be opened")]
    NotRepository,
    #[error("conflict state could not be read")]
    Backend,
}

/// One side of a conflict, as the index really holds it: a blob and its mode. `None` at the
/// `Option` level means the side DOES NOT EXIST for this path, which is different from an empty
/// blob and is why absence is a type-level fact rather than a zero OID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GitConflictSide {
    pub oid: git2::Oid,
    pub mode: u32,
}

impl GitConflictSide {
    fn from_entry(entry: &git2::IndexEntry) -> Self {
        Self {
            oid: entry.id,
            mode: entry.mode,
        }
    }

    #[must_use]
    pub fn short(&self) -> String {
        self.oid.to_string()[..8].to_owned()
    }
}

/// The three sides of one conflicted path. `ours` is this branch, `theirs` is what is being
/// merged in, and `base` is the merge base the contract asks for ON DEMAND.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitConflictEntry {
    pub path: PathBuf,
    pub base: Option<GitConflictSide>,
    pub ours: Option<GitConflictSide>,
    pub theirs: Option<GitConflictSide>,
}

impl GitConflictEntry {
    /// What each side contributes, for a surface that must not show a missing side as content.
    #[must_use]
    pub fn summary(&self) -> String {
        fn name(side: &Option<GitConflictSide>) -> String {
            match side {
                Some(side) => side.short(),
                None => "absent".to_owned(),
            }
        }
        format!(
            "base {} · ours {} · theirs {}",
            name(&self.base),
            name(&self.ours),
            name(&self.theirs)
        )
    }
}

/// The repository's paused operation and its conflicts. `operation` is `None` when no operation
/// with a lifecycle is active; a state the model cannot name is reported as the repository's own
/// name for it rather than as completion.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitConflictState {
    pub operation: Option<String>,
    pub conflicts: Vec<GitConflictEntry>,
}

impl GitConflictState {
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.operation.is_some()
    }

    /// The operation bar's phase line: what is happening, and how much of it is unresolved.
    #[must_use]
    pub fn phase(&self) -> String {
        match (&self.operation, self.conflicts.len()) {
            (Some(operation), 0) => format!("{operation}: no textual conflicts remain"),
            (Some(operation), count) => format!("{operation}: {count} conflicted path(s)"),
            (None, count) => format!("no operation in progress; {count} conflicted path(s)"),
        }
    }
}

/// An action the bar may offer. Only the actions VALID in the current state are ever listed, so
/// a surface cannot invite the user to do something the repository would refuse.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum GitOperationAction {
    /// Resolve the remaining conflicts. Valid while any conflict remains.
    Resolve,
    /// Finish the operation. Valid only when nothing is left conflicted.
    Continue,
    /// Drop the current replayed commit and resume a rebase.
    Skip,
    /// Abandon the operation. Always valid while an operation is paused.
    Abort,
}

impl GitOperationAction {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Resolve => "resolve",
            Self::Continue => "continue",
            Self::Skip => "skip",
            Self::Abort => "abort",
        }
    }
}

/// The operation bar: what is happening, what is in the way, and what may be done about it.
///
/// `ui.md` requires the bar to name the operation, its phase, its blockers and ONLY the actions
/// valid in that state, to appear even when a paused operation has no textual conflict, and never
/// to present an unknown state as completion.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitOperationBar {
    pub operation: String,
    pub phase: String,
    pub blockers: Vec<String>,
    pub actions: Vec<GitOperationAction>,
}

impl GitOperationBar {
    /// Build the bar from the repository's REAL state. Nothing here is invented: the blockers are
    /// the conflicted paths actually in the index and the valid actions follow from whether any
    /// remain.
    #[must_use]
    pub fn of(state: &GitConflictState) -> Option<Self> {
        let operation = state.operation.clone()?;
        let blockers = state
            .conflicts
            .iter()
            .map(|conflict| conflict.path.display().to_string())
            .collect::<Vec<_>>();
        let mut actions = Vec::new();
        if blockers.is_empty() {
            if continues(&operation) {
                actions.push(GitOperationAction::Continue);
            }
        } else {
            actions.push(GitOperationAction::Resolve);
        }
        // Git skips a replayed commit; a merge has no commit to skip.
        if skips(&operation) {
            actions.push(GitOperationAction::Skip);
        }
        actions.push(GitOperationAction::Abort);
        Some(Self {
            operation,
            phase: state.phase(),
            blockers,
            actions,
        })
    }

    #[must_use]
    pub fn offers(&self, action: GitOperationAction) -> bool {
        self.actions.contains(&action)
    }
}

/// Whether Git can continue `operation` once nothing is conflicted.
#[must_use]
pub fn continues(operation: &str) -> bool {
    matches!(operation, "merge" | "rebase" | "cherry-pick" | "revert")
}

/// Whether Git can skip the commit `operation` is applying: every replay, never a merge.
#[must_use]
pub fn skips(operation: &str) -> bool {
    matches!(operation, "rebase" | "cherry-pick" | "revert")
}

/// Read the paused operation and every conflicted path from the repository, on demand.
/// `read_conflict_state` for a repository whose status lists no conflicted path: the operation
/// in progress only, without loading the index (tens of milliseconds on a big repository).
pub fn read_operation_state(repository: &Path) -> Result<GitConflictState, GitConflictError> {
    let repo = git2::Repository::open(repository).map_err(|_| GitConflictError::NotRepository)?;
    Ok(GitConflictState {
        operation: operation_name(repo.state()),
        conflicts: Vec::new(),
    })
}

pub fn read_conflict_state(repository: &Path) -> Result<GitConflictState, GitConflictError> {
    let repo = git2::Repository::open(repository).map_err(|_| GitConflictError::NotRepository)?;
    let operation = operation_name(repo.state());
    let index = repo.index().map_err(|_| GitConflictError::Backend)?;
    let conflicts = index.conflicts().map_err(|_| GitConflictError::Backend)?;
    let mut entries = Vec::new();
    for conflict in conflicts {
        let conflict = conflict.map_err(|_| GitConflictError::Backend)?;
        // The path is whichever side the index actually carries: a conflict can lack a base,
        // and a delete/modify conflict can lack one of the others.
        let path = conflict
            .ancestor
            .as_ref()
            .or(conflict.our.as_ref())
            .or(conflict.their.as_ref())
            .map(|entry| git_path(&entry.path).ok_or(GitConflictError::Backend))
            .transpose()?;
        let Some(path) = path else {
            continue;
        };
        entries.push(GitConflictEntry {
            path,
            base: conflict.ancestor.as_ref().map(GitConflictSide::from_entry),
            ours: conflict.our.as_ref().map(GitConflictSide::from_entry),
            theirs: conflict.their.as_ref().map(GitConflictSide::from_entry),
        });
    }
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(GitConflictState {
        operation,
        conflicts: entries,
    })
}

/// The repository's own name for an operation with a lifecycle. A state this model cannot name
/// is reported by libgit2's own spelling rather than being folded into "clean".
fn operation_name(state: git2::RepositoryState) -> Option<String> {
    match state {
        git2::RepositoryState::Clean => None,
        git2::RepositoryState::Merge => Some("merge".into()),
        git2::RepositoryState::Revert | git2::RepositoryState::RevertSequence => {
            Some("revert".into())
        }
        git2::RepositoryState::CherryPick | git2::RepositoryState::CherryPickSequence => {
            Some("cherry-pick".into())
        }
        git2::RepositoryState::Bisect => Some("bisect".into()),
        git2::RepositoryState::Rebase
        | git2::RepositoryState::RebaseInteractive
        | git2::RepositoryState::RebaseMerge => Some("rebase".into()),
        git2::RepositoryState::ApplyMailbox | git2::RepositoryState::ApplyMailboxOrRebase => {
            Some("apply-mailbox".into())
        }
    }
}

/// Which side of a conflict the user is accepting. The contract's "explicit accepted source
/// versions": a choice names one of the three sides, never a merged guess.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GitConflictChoice {
    Base,
    Ours,
    Theirs,
}

impl GitConflictChoice {
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "base" | "ancestor" => Some(Self::Base),
            "ours" | "our" | "local" => Some(Self::Ours),
            "theirs" | "their" | "remote" => Some(Self::Theirs),
            _ => None,
        }
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Ours => "ours",
            Self::Theirs => "theirs",
        }
    }
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum GitConflictResolveError {
    #[error("repository could not be opened")]
    NotRepository,
    #[error("conflict state could not be read: {0}")]
    Backend(String),
    #[error("`{0}` is not a conflicted path")]
    NoConflict(String),
    #[error("`{path}` has no {side} side")]
    SideAbsent { path: String, side: &'static str },
    #[error("`{0}` is not text this editor can edit")]
    NotText(String),
    #[error("Changed since you reviewed it. Refresh and try again.")]
    Changed,
    #[error("Couldn't save the file.")]
    SaveFailed,
    #[error("Couldn't save the file{0}.")]
    SaveIo(String),
    #[error("Couldn't check which Git operation is in progress.")]
    OperationUnknown,
    #[error("Replaced {}, but it changed during the write. The newer draft was kept at {}.", path.display(), draft.display())]
    ReplacedWithDraft { path: PathBuf, draft: PathBuf },
    #[error("Replaced {}, but couldn't sync its folder{reason}.", path.display())]
    PublishedSyncFailed { path: PathBuf, reason: String },
}

impl GitConflictResolveError {
    pub(super) fn published(&self) -> bool {
        matches!(
            self,
            Self::ReplacedWithDraft { .. } | Self::PublishedSyncFailed { .. }
        )
    }
}

/// Read ONE side of a conflicted path from the index, on demand, and return its content.
///
/// Refusals come before any content is produced: a path that is not conflicted, a side that
/// genuinely does not exist for this path, and a side that is not text are each refused rather
/// than turned into an empty string or a fabricated merge.
pub fn read_side_content(
    repository: &Path,
    path: &Path,
    choice: GitConflictChoice,
) -> Result<String, GitConflictResolveError> {
    read_side(repository, path, choice).map(|(content, _)| content)
}

fn read_side(
    repository: &Path,
    path: &Path,
    choice: GitConflictChoice,
) -> Result<(String, u32), GitConflictResolveError> {
    let repo =
        git2::Repository::open(repository).map_err(|_| GitConflictResolveError::NotRepository)?;
    let wanted = conflict_relative_path(&repo, path)?;
    let index = repo
        .index()
        .map_err(|error| GitConflictResolveError::Backend(error.message().to_owned()))?;
    read_reviewed_side(&repo, &conflict_entries(&index, &wanted)?, choice)
}

fn conflict_entries(
    index: &git2::Index,
    path: &Path,
) -> Result<GitConflictEntry, GitConflictResolveError> {
    let no_conflict = || GitConflictResolveError::NoConflict(path.display().to_string());
    // git2's get_path assumes a valid, nonempty index path.
    if !matches!(
        path.components().next(),
        Some(std::path::Component::Normal(_))
    ) || path.as_os_str().as_encoded_bytes().contains(&0)
        || cfg!(windows) && path.to_str().is_none()
    {
        return Err(no_conflict());
    }
    let side = |stage| {
        exact_index_entry(index, path, stage)
            .as_ref()
            .map(GitConflictSide::from_entry)
    };
    let entry = GitConflictEntry {
        path: path.to_path_buf(),
        base: side(1),
        ours: side(2),
        theirs: side(3),
    };
    if entry.base.is_none() && entry.ours.is_none() && entry.theirs.is_none() {
        return Err(no_conflict());
    }
    Ok(entry)
}

fn exact_index_entry(index: &git2::Index, path: &Path, stage: i32) -> Option<git2::IndexEntry> {
    // libgit2 can do a case-insensitive lookup even on a case-sensitive worktree.
    index
        .get_path(path, stage)
        .filter(|entry| git_path(&entry.path).as_deref() == Some(path))
}

fn read_reviewed_side(
    repo: &git2::Repository,
    entry: &GitConflictEntry,
    choice: GitConflictChoice,
) -> Result<(String, u32), GitConflictResolveError> {
    let side = match choice {
        GitConflictChoice::Base => entry.base,
        GitConflictChoice::Ours => entry.ours,
        GitConflictChoice::Theirs => entry.theirs,
    };
    let Some(side) = side else {
        return Err(GitConflictResolveError::SideAbsent {
            path: entry.path.display().to_string(),
            side: choice.name(),
        });
    };
    if !matches!(side.mode, 0o100644 | 0o100755) {
        return Err(GitConflictResolveError::NotText(
            entry.path.display().to_string(),
        ));
    }
    let blob = repo
        .find_blob(side.oid)
        .map_err(|error| GitConflictResolveError::Backend(error.message().to_owned()))?;
    String::from_utf8(blob.content().to_vec())
        .map(|content| (content, side.mode))
        .map_err(|_| GitConflictResolveError::NotText(entry.path.display().to_string()))
}

pub(super) fn git_path(bytes: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(std::ffi::OsString::from_vec(bytes.to_vec()).into())
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes).ok().map(PathBuf::from)
    }
}

// Index names are lexical worktree-relative paths, not the targets of worktree symlinks.
fn conflict_relative_path(
    repo: &git2::Repository,
    path: &Path,
) -> Result<PathBuf, GitConflictResolveError> {
    let workdir = repo
        .workdir()
        .ok_or(GitConflictResolveError::NotRepository)?;
    let relative = if path.is_absolute() {
        path.strip_prefix(workdir)
            .map_err(|_| GitConflictResolveError::NoConflict(path.display().to_string()))?
    } else {
        path
    };
    let mut normalized = PathBuf::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(name) => normalized.push(name),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir if normalized.pop() => {}
            _ => {
                return Err(GitConflictResolveError::NoConflict(
                    path.display().to_string(),
                ));
            }
        }
    }
    Ok(normalized)
}

/// Why a recovery action was refused or failed.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum GitRecoveryRefusal {
    #[error("repository could not be opened")]
    NotRepository,
    #[error("no operation is paused, so there is nothing to {0}")]
    NotPaused(&'static str),
    #[error("{0} conflicted path(s) remain; resolve and stage them first")]
    ConflictsRemain(usize),
    #[error("would discard unrelated changes: {0}")]
    WouldDiscard(String),
    #[error("the operation's recorded starting point could not be read")]
    NoRecordedStart,
    #[error("the recovery action failed: {0}")]
    Backend(String),
    #[error("{summary}")]
    MergeCommit {
        summary: &'static str,
        details: String,
    },
}

impl GitRecoveryRefusal {
    /// Native Git output, kept separate from the user-facing summary.
    pub fn details(&self) -> Option<&str> {
        match self {
            Self::MergeCommit { details, .. } => Some(details),
            _ => None,
        }
    }
}

/// What a recovered operation left behind, so the caller can report the real revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitRecoveryOutcome {
    pub operation: String,
    pub commit: Option<git2::Oid>,
    pub restored_to: Option<git2::Oid>,
    pub cleanup_warning: Option<String>,
    /// Native Git output from a command that failed after publishing the merge.
    pub details: Option<String>,
    /// Set when the operation advanced but paused again instead of finishing.
    pub stopped: Option<GitOperationStop>,
}

impl GitRecoveryOutcome {
    pub fn continue_warning(&self) -> Option<String> {
        self.cleanup_warning.clone().or_else(|| {
            let oid = self.commit?;
            self.details.as_ref()?;
            Some(format!(
                "Created commit {oid}, but Git reported an error afterward."
            ))
        })
    }
}

/// Where a resumed replay paused again. Git exits non-zero when a continued or skipped
/// rebase stops on the next conflicting commit, but the step the user confirmed DID happen,
/// so this is progress to report, not a failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitOperationStop {
    /// The commit now being replayed, when Git records one.
    pub current: Option<git2::Oid>,
    /// Paths conflicted at the new stop, sorted; empty for an `edit` or `break` stop.
    pub conflicts: Vec<PathBuf>,
    /// `(step, total)` of the replay, when Git records it.
    pub progress: Option<(usize, usize)>,
}

impl GitOperationStop {
    /// `stopped on conflict in a.txt (3/5)`: what a receipt says after the action's verb.
    #[must_use]
    pub fn summary(&self) -> String {
        let progress = self
            .progress
            .map(|(step, total)| format!(" ({step}/{total})"))
            .unwrap_or_default();
        match self.conflicts.as_slice() {
            [] => match self.current {
                Some(current) => format!("paused at {}{progress}", &current.to_string()[..8]),
                None => format!("paused{progress}"),
            },
            [path] => format!("stopped on conflict in {}{progress}", path.display()),
            [first, rest @ ..] => format!(
                "stopped on conflicts in {} and {} more{progress}",
                first.display(),
                rest.len()
            ),
        }
    }
}

/// Finish a merge or resume a rebase. The optional message is used for merge commits.
///
/// Refuses while ANY conflict remains: a half-resolved tree is not a merge, and committing one
/// would record a state the user never chose.
pub fn continue_operation(
    repository: &Path,
    message: &str,
) -> Result<GitRecoveryOutcome, GitRecoveryRefusal> {
    continue_operation_with_timeout(repository, message, OPERATION_TIMEOUT)
}

const OPERATION_TIMEOUT: Duration = Duration::from_secs(30);

fn continue_operation_with_timeout(
    repository: &Path,
    message: &str,
    timeout: Duration,
) -> Result<GitRecoveryOutcome, GitRecoveryRefusal> {
    let repo = git2::Repository::open(repository).map_err(|_| GitRecoveryRefusal::NotRepository)?;
    let operation =
        operation_name(repo.state()).ok_or(GitRecoveryRefusal::NotPaused("continue"))?;
    if !continues(&operation) {
        return Err(GitRecoveryRefusal::Backend(format!(
            "continuing {operation} is not supported"
        )));
    }
    let remaining = conflict_count(&repo)?;
    if remaining > 0 {
        return Err(GitRecoveryRefusal::ConflictsRemain(remaining));
    }
    if matches!(operation.as_str(), "cherry-pick" | "revert") {
        // Git commits the whole index: unrelated staged changes would ride along.
        let start = pick_start(&repo).ok_or(GitRecoveryRefusal::NoRecordedStart)?;
        let touched = operation_touched_paths(&repo, start, &operation, None)?;
        let risky = risky_changes(&repo, &touched, true)?;
        if !risky.is_empty() {
            return Err(GitRecoveryRefusal::WouldDiscard(risky.join(", ")));
        }
        let before = replay_position(&repo);
        let result = run_operation_git(&repo, &[&operation, "--continue"], timeout);
        return replay_outcome(repository, operation, before, result);
    }
    if operation == "rebase" {
        let (original, current) = rebase_info(&repo)?;
        let touched = operation_touched_paths(&repo, original, &operation, current)?;
        let risky = risky_changes(&repo, &touched, true)?;
        if !risky.is_empty() {
            return Err(GitRecoveryRefusal::WouldDiscard(risky.join(", ")));
        }
        let before = replay_position(&repo);
        let result = run_operation_git(&repo, &["rebase", "--continue"], timeout);
        return replay_outcome(repository, operation, before, result);
    }
    let head = repo
        .head()
        .and_then(|head| head.peel_to_commit())
        .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
    let merge_heads = recorded_merge_heads(&repo)?;
    // A previous attempt may have committed successfully but failed to remove MERGE_HEAD.
    // In that case retry only cleanup, never create another merge commit.
    let already_committed = head.parent_count() == merge_heads.len() + 1
        && repo.refname_to_id("ORIG_HEAD").ok() == head.parent_id(0).ok()
        && merge_heads
            .iter()
            .enumerate()
            .all(|(index, parent)| head.parent_id(index + 1).ok() == Some(*parent));
    if already_committed {
        let oid = head.id();
        let cleanup = repo.cleanup_state();
        return Ok(GitRecoveryOutcome {
            operation,
            commit: Some(oid),
            restored_to: None,
            cleanup_warning: (repo.state() == git2::RepositoryState::Merge)
                .then(|| merge_cleanup_warning(oid)),
            details: cleanup.err().map(|error| error.message().to_owned()),
            stopped: None,
        });
    }

    // Native Git owns hooks, signing, and merge cleanup. A command can still
    // report failure after publishing the commit (e.g. a timed-out post-commit).
    let result = if message.trim().is_empty() {
        run_operation_git(&repo, &["commit", "--no-edit"], timeout)
    } else {
        run_operation_git(&repo, &["commit", "-m", message], timeout)
    };
    merge_commit_outcome(repository, head.id(), &merge_heads, result)
}

fn merge_cleanup_warning(oid: git2::Oid) -> String {
    format!("Created commit {oid}, but the merge is still marked in progress.")
}

fn merge_commit_outcome(
    repository: &Path,
    before: git2::Oid,
    merge_heads: &[git2::Oid],
    result: Result<Option<String>, GitRecoveryRefusal>,
) -> Result<GitRecoveryOutcome, GitRecoveryRefusal> {
    let (capture_warning, details) = match result {
        Ok(warning) => (warning, None),
        Err(GitRecoveryRefusal::Backend(output)) => (None, Some(output)),
        Err(error) => (None, Some(error.to_string())),
    };
    let unknown = || GitRecoveryRefusal::MergeCommit {
        summary: "Couldn't tell whether Git created the merge commit. Check Git before retrying.",
        details: details.clone().unwrap_or_default(),
    };
    let repo = git2::Repository::open(repository).map_err(|_| unknown())?;
    let head = repo
        .head()
        .and_then(|head| head.peel_to_commit())
        .map_err(|_| unknown())?;
    let still_merging = repo.state() == git2::RepositoryState::Merge;
    let oid = head.id();
    let published = head.parent_id(0).ok() == Some(before)
        && head.parent_count() > 1
        && head
            .parent_ids()
            .skip(1)
            .all(|parent| merge_heads.contains(&parent));
    if !published {
        if oid == before
            && still_merging
            && recorded_merge_heads(&repo).is_ok_and(|heads| heads.as_slice() == merge_heads)
        {
            return Err(GitRecoveryRefusal::MergeCommit {
                summary: "Git didn't create a commit. You can retry the merge.",
                details: details.unwrap_or_default(),
            });
        }
        return Err(unknown());
    }
    Ok(GitRecoveryOutcome {
        operation: "merge".into(),
        commit: Some(oid),
        restored_to: None,
        cleanup_warning: still_merging
            .then(|| merge_cleanup_warning(oid))
            .or(capture_warning),
        details,
        stopped: None,
    })
}

/// A polled worker for Continue in either Git UI. The worker owns the bounded native Git
/// job so a hook or signer cannot block the UI thread.
#[derive(Default)]
pub struct GitContinueWorker {
    reply: Option<std::sync::mpsc::Receiver<Result<GitRecoveryOutcome, GitRecoveryRefusal>>>,
}

impl GitContinueWorker {
    pub fn start(&mut self, repository: PathBuf) -> Result<(), &'static str> {
        self.start_with(move || continue_operation(&repository, ""))
    }

    /// Abort on the same serialized worker used to continue an operation.
    pub fn start_abort(&mut self, repository: PathBuf) -> Result<(), &'static str> {
        self.start_with(move || abort_operation(&repository))
    }

    fn start_with(
        &mut self,
        run: impl FnOnce() -> Result<GitRecoveryOutcome, GitRecoveryRefusal> + Send + 'static,
    ) -> Result<(), &'static str> {
        if self.is_running() {
            return Err("Git is already continuing the operation.");
        }
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("dusty-git-continue".into())
            .spawn(move || {
                let _ = send.send(run());
            })
            .map_err(|_| "Couldn't start Git. You can retry the operation.")?;
        self.reply = Some(receive);
        Ok(())
    }

    pub fn is_running(&self) -> bool {
        self.reply.is_some()
    }

    pub fn poll(&mut self) -> Option<Result<GitRecoveryOutcome, GitRecoveryRefusal>> {
        use std::sync::mpsc::TryRecvError;
        let result = match self.reply.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(GitRecoveryRefusal::MergeCommit {
                summary: "Couldn't tell whether Git finished. Check Git before retrying.",
                details: String::new(),
            }),
        };
        self.reply = None;
        Some(result)
    }
}

/// Abort a paused operation without discarding unrelated user work.
///
/// Git's merge abort preserves working drafts, but can delete unrelated newly staged files.
/// Refuse those staged changes first. Other operations keep their conservative working-change check.
pub fn abort_operation(repository: &Path) -> Result<GitRecoveryOutcome, GitRecoveryRefusal> {
    let repo = git2::Repository::open(repository).map_err(|_| GitRecoveryRefusal::NotRepository)?;
    let operation = operation_name(repo.state()).ok_or(GitRecoveryRefusal::NotPaused("abort"))?;
    let rebase = if operation == "rebase" {
        Some(rebase_info(&repo)?)
    } else {
        None
    };
    let recorded = match operation.as_str() {
        "merge" => repo.refname_to_id("ORIG_HEAD").ok(),
        "cherry-pick" | "revert" => pick_start(&repo),
        "rebase" => rebase.as_ref().map(|(original, _)| *original),
        _ => {
            return Err(GitRecoveryRefusal::Backend(format!(
                "aborting {operation} is not supported"
            )));
        }
    }
    .ok_or(GitRecoveryRefusal::NoRecordedStart)?;
    let rebase_current = rebase.and_then(|(_, current)| current);
    let touched = operation_touched_paths(&repo, recorded, &operation, rebase_current)?;
    let risky = risky_changes(&repo, &touched, operation == "merge")?;
    if !risky.is_empty() {
        return Err(GitRecoveryRefusal::WouldDiscard(risky.join(", ")));
    }
    if matches!(operation.as_str(), "merge" | "rebase") {
        let capture_warning =
            run_operation_git(&repo, &[&operation, "--abort"], OPERATION_TIMEOUT)?;
        return Ok(GitRecoveryOutcome {
            operation,
            commit: None,
            restored_to: repo
                .head()
                .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?
                .target(),
            cleanup_warning: capture_warning,
            details: None,
            stopped: None,
        });
    }
    let object = repo
        .find_object(recorded, None)
        .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
    let mut checkout = git2::build::CheckoutBuilder::new();
    checkout.force();
    repo.checkout_tree(&object, Some(&mut checkout))
        .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
    let mut head = repo
        .find_reference("HEAD")
        .and_then(|reference| reference.resolve())
        .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
    head.set_target(recorded, "dusty: abort the paused operation")
        .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
    let mut index = repo
        .index()
        .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
    // ORIG_HEAD is a COMMIT, so its tree is reached through the commit rather than directly.
    let recorded_tree = repo
        .find_commit(recorded)
        .and_then(|commit| commit.tree())
        .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
    index
        .read_tree(&recorded_tree)
        .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
    index
        .write()
        .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
    repo.cleanup_state()
        .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
    Ok(GitRecoveryOutcome {
        operation,
        commit: None,
        restored_to: Some(recorded),
        cleanup_warning: None,
        details: None,
        stopped: None,
    })
}

/// Where a cherry-pick or revert started. Single picks and reverts leave HEAD at their
/// starting commit; sequences record it.
fn pick_start(repo: &git2::Repository) -> Option<git2::Oid> {
    if repo.path().join("sequencer").exists() {
        std::fs::read_to_string(repo.path().join("sequencer/head"))
            .ok()
            .and_then(|head| git2::Oid::from_str(head.trim()).ok())
    } else {
        repo.head().ok().and_then(|head| head.target())
    }
}

/// Read-only snapshot of unrelated paths that prevent a rebase action.
/// Submission always recomputes these checks before invoking Git.
pub(super) fn rebase_action_blockers(
    repository: &Path,
    action: GitOperationAction,
) -> Result<Vec<String>, GitRecoveryRefusal> {
    let repo = git2::Repository::open(repository).map_err(|_| GitRecoveryRefusal::NotRepository)?;
    if operation_name(repo.state()).as_deref() != Some("rebase") {
        return Ok(Vec::new());
    }
    let (original, current) = rebase_info(&repo)?;
    let touched = operation_touched_paths(&repo, original, "rebase", current)?;
    risky_changes(&repo, &touched, action == GitOperationAction::Continue)
}

/// Drop the commit a rebase, cherry-pick or revert is applying, never unrelated changes.
pub fn skip_operation(repository: &Path) -> Result<GitRecoveryOutcome, GitRecoveryRefusal> {
    skip_operation_with_timeout(repository, OPERATION_TIMEOUT)
}

pub(super) fn skip_operation_with_timeout(
    repository: &Path,
    timeout: Duration,
) -> Result<GitRecoveryOutcome, GitRecoveryRefusal> {
    let repo = git2::Repository::open(repository).map_err(|_| GitRecoveryRefusal::NotRepository)?;
    let operation = operation_name(repo.state()).ok_or(GitRecoveryRefusal::NotPaused("skip"))?;
    if !skips(&operation) {
        return Err(GitRecoveryRefusal::Backend(format!(
            "skipping {operation} is not supported"
        )));
    }
    let (start, current) = if operation == "rebase" {
        rebase_info(&repo)?
    } else {
        (
            pick_start(&repo).ok_or(GitRecoveryRefusal::NoRecordedStart)?,
            None,
        )
    };
    let touched = operation_touched_paths(&repo, start, &operation, current)?;
    let risky = risky_changes(&repo, &touched, false)?;
    if !risky.is_empty() {
        return Err(GitRecoveryRefusal::WouldDiscard(risky.join(", ")));
    }
    let before = replay_position(&repo);
    let result = run_operation_git(&repo, &[&operation, "--skip"], timeout);
    replay_outcome(repository, operation, before, result)
}

/// The replayed commit and step a rebase (or the commit a cherry-pick or revert) is paused
/// at, to tell whether Git moved on.
fn replay_position(repo: &git2::Repository) -> (Option<git2::Oid>, Option<(usize, usize)>) {
    match operation_name(repo.state()).as_deref() {
        Some("cherry-pick") => (repo.refname_to_id("CHERRY_PICK_HEAD").ok(), None),
        Some("revert") => (repo.refname_to_id("REVERT_HEAD").ok(), None),
        _ => (
            rebase_info(repo).ok().and_then(|(_, current)| current),
            rebase_progress(repo),
        ),
    }
}

/// `(step, total)` from the rebase's own bookkeeping: `msgnum`/`end` for the merge backend,
/// `next`/`last` for the apply backend.
pub(super) fn rebase_progress(repo: &git2::Repository) -> Option<(usize, usize)> {
    let read = |path: PathBuf| -> Option<usize> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    };
    let merge = repo.path().join("rebase-merge");
    if merge.is_dir() {
        return Some((read(merge.join("msgnum"))?, read(merge.join("end"))?));
    }
    let apply = repo.path().join("rebase-apply");
    Some((read(apply.join("next"))?, read(apply.join("last"))?))
}

/// Turn the result of `rebase --continue`/`--skip` into an outcome. A non-zero exit that left
/// the rebase paused on a DIFFERENT step with fresh conflicts means the confirmed step
/// happened and Git stopped on the next conflict: that is reported as an outcome with
/// `stopped`, never as a failure, so the caller can close its confirmation.
fn replay_outcome(
    repository: &Path,
    operation: String,
    before: (Option<git2::Oid>, Option<(usize, usize)>),
    result: Result<Option<String>, GitRecoveryRefusal>,
) -> Result<GitRecoveryOutcome, GitRecoveryRefusal> {
    // Git changed the repository behind this process; read it afresh.
    let repo = git2::Repository::open(repository).map_err(|_| GitRecoveryRefusal::NotRepository)?;
    let stopped = if operation_name(repo.state()).as_deref() == Some(operation.as_str()) {
        let (current, progress) = replay_position(&repo);
        let conflicts = read_conflict_state(repository)
            .map(|state| {
                state
                    .conflicts
                    .into_iter()
                    .map(|conflict| conflict.path)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let advanced = current != before.0
            || matches!((progress, before.1), (Some((now, _)), Some((then, _))) if now > then);
        Some((
            GitOperationStop {
                current,
                conflicts,
                progress,
            },
            advanced,
        ))
    } else {
        None
    };
    let (stopped, capture_warning) = match (result, stopped) {
        (Ok(warning), stopped) => (stopped.map(|(stop, _)| stop), warning),
        (Err(_), Some((stop, true))) if !stop.conflicts.is_empty() => (Some(stop), None),
        (Err(error), _) => return Err(error),
    };
    Ok(GitRecoveryOutcome {
        operation,
        commit: repo
            .head()
            .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?
            .target(),
        restored_to: None,
        cleanup_warning: capture_warning,
        details: None,
        stopped,
    })
}

fn rebase_info(
    repo: &git2::Repository,
) -> Result<(git2::Oid, Option<git2::Oid>), GitRecoveryRefusal> {
    let directory = ["rebase-merge", "rebase-apply"]
        .into_iter()
        .map(|name| repo.path().join(name))
        .find(|path| path.is_dir())
        .ok_or(GitRecoveryRefusal::NoRecordedStart)?;
    let original = std::fs::read_to_string(directory.join("orig-head"))
        .ok()
        .and_then(|id| git2::Oid::from_str(id.trim()).ok())
        .ok_or(GitRecoveryRefusal::NoRecordedStart)?;
    // Git records REBASE_HEAD; libgit2 exposes its current pick through the rebase API.
    let current = repo.refname_to_id("REBASE_HEAD").ok().or_else(|| {
        let mut rebase = repo.open_rebase(None).ok()?;
        rebase
            .operation_current()
            .and_then(|index| rebase.nth(index))
            .map(|operation| operation.id())
    });
    Ok((original, current))
}

fn run_operation_git(
    repo: &git2::Repository,
    arguments: &[&str],
    timeout: Duration,
) -> Result<Option<String>, GitRecoveryRefusal> {
    use crate::process::{AbandonedStreams, JobEvent, JobPolicy, JobRequest, JobSupervisor};

    let workdir = repo.workdir().ok_or(GitRecoveryRefusal::NotRepository)?;
    let merge_commit = arguments.first() == Some(&"commit");
    let program = crate::process::discover_executable("git")
        .ok_or_else(|| GitRecoveryRefusal::Backend("Git is not installed or not on PATH".into()))?;
    let mut environment = super::command::environment();
    environment.insert("GIT_EDITOR".into(), "true".into());
    let mut jobs = JobSupervisor::try_new(16)
        .map_err(|error| GitRecoveryRefusal::Backend(error.to_string()))?;
    jobs.start(JobRequest {
        program,
        argv0: None,
        arguments: arguments
            .iter()
            .map(|argument| (*argument).into())
            .collect(),
        cwd: workdir.to_path_buf(),
        environment,
        root_revision: 0,
        stdin: None,
        policy: JobPolicy {
            maximum_output_bytes: 64 * 1024,
            maximum_line_bytes: 64 * 1024,
            timeout,
            ..JobPolicy::default()
        },
    })
    .map_err(|error| GitRecoveryRefusal::Backend(error.to_string()))?;
    let mut message = Vec::new();
    let mut abandoned = AbandonedStreams::default();
    loop {
        for event in jobs.poll() {
            match event {
                JobEvent::Output {
                    bytes,
                    stream,
                    abandoned: was_abandoned,
                    ..
                } => {
                    if was_abandoned {
                        abandoned.insert(stream);
                    }
                    message.extend(
                        bytes
                            .into_iter()
                            .take(4096usize.saturating_sub(message.len())),
                    );
                }
                JobEvent::Exited {
                    code, timed_out, ..
                } => {
                    if code == Some(0) {
                        // A helper retaining a pipe did not undo the completed Git write.
                        return Ok(if timed_out {
                            crate::rewrite::capture_warning(false, abandoned)
                                .or_else(|| Some("Some Git output may be missing".into()))
                        } else {
                            None
                        });
                    }
                    if timed_out {
                        return Err(GitRecoveryRefusal::Backend(if merge_commit {
                            let output = String::from_utf8_lossy(&message);
                            format!("Git took too long.\n{}", output.trim())
                                .trim_end()
                                .to_owned()
                        } else {
                            format!("Git {} timed out", arguments.join(" "))
                        }));
                    }
                    let message = String::from_utf8_lossy(&message).trim().to_owned();
                    return Err(GitRecoveryRefusal::Backend(if message.is_empty() {
                        if merge_commit {
                            format!("Git commit failed (exit {code:?}).")
                        } else {
                            format!("Git {} failed (exit {code:?})", arguments.join(" "))
                        }
                    } else {
                        message
                    }));
                }
                JobEvent::Failed { message, .. } => {
                    return Err(GitRecoveryRefusal::Backend(message));
                }
                JobEvent::Started { .. } => {}
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn conflict_count(repo: &git2::Repository) -> Result<usize, GitRecoveryRefusal> {
    let index = repo
        .index()
        .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
    let conflicts = index
        .conflicts()
        .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
    Ok(conflicts.count())
}

pub(super) fn recorded_merge_heads(
    repo: &git2::Repository,
) -> Result<Vec<git2::Oid>, GitRecoveryRefusal> {
    let contents = std::fs::read_to_string(repo.path().join("MERGE_HEAD"))
        .map_err(|_| GitRecoveryRefusal::NoRecordedStart)?;
    let heads = contents
        .lines()
        .map(|line| {
            git2::Oid::from_str(line.trim()).map_err(|_| GitRecoveryRefusal::NoRecordedStart)
        })
        .collect::<Result<Vec<_>, _>>()?;
    if heads.is_empty() {
        return Err(GitRecoveryRefusal::NoRecordedStart);
    }
    Ok(heads)
}

/// Determine operation paths from its commits, never from arbitrary user-staged changes.
fn operation_touched_paths(
    repo: &git2::Repository,
    recorded: git2::Oid,
    operation: &str,
    rebase_current: Option<git2::Oid>,
) -> Result<std::collections::BTreeSet<PathBuf>, GitRecoveryRefusal> {
    let mut touched = std::collections::BTreeSet::new();
    let index = repo
        .index()
        .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
    let mut conflicts = index
        .conflicts()
        .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
    for conflict in conflicts.by_ref() {
        let conflict =
            conflict.map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
        if let Some(entry) = conflict
            .ancestor
            .as_ref()
            .or(conflict.our.as_ref())
            .or(conflict.their.as_ref())
        {
            touched.insert(git_path(&entry.path).ok_or_else(|| {
                GitRecoveryRefusal::Backend("unsupported index path encoding".into())
            })?);
        }
    }
    drop(conflicts);
    let incoming = match operation {
        "merge" => recorded_merge_heads(repo)?,
        "cherry-pick" => vec![
            repo.refname_to_id("CHERRY_PICK_HEAD")
                .map_err(|_| GitRecoveryRefusal::NoRecordedStart)?,
        ],
        "revert" => vec![
            repo.refname_to_id("REVERT_HEAD")
                .map_err(|_| GitRecoveryRefusal::NoRecordedStart)?,
        ],
        "rebase" => rebase_current.into_iter().collect(),
        _ => Vec::new(),
    };
    for incoming in incoming {
        let commit = repo
            .find_commit(incoming)
            .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
        let recorded_commit = repo
            .find_commit(recorded)
            .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
        // Recompute the merge rather than treating every incoming path as changed: a change
        // already present on our branch is not permission to discard later user edits there.
        let merged = if operation == "merge" {
            Some(
                repo.merge_commits(&recorded_commit, &commit, None)
                    .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?,
            )
        } else {
            None
        };
        let base = if operation == "merge" {
            Some(recorded)
        } else if commit.parent_count() > 0 {
            Some(
                commit
                    .parent_id(0)
                    .map_err(|_| GitRecoveryRefusal::NoRecordedStart)?,
            )
        } else {
            None
        };
        let base_tree = base
            .map(|base| repo.find_commit(base).and_then(|commit| commit.tree()))
            .transpose()
            .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
        let incoming_tree = commit
            .tree()
            .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
        let diff = if let Some(merged) = &merged {
            repo.diff_tree_to_index(base_tree.as_ref(), Some(merged), None)
        } else {
            repo.diff_tree_to_tree(base_tree.as_ref(), Some(&incoming_tree), None)
        }
        .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
        for delta in diff.deltas() {
            for path in [delta.old_file().path(), delta.new_file().path()]
                .into_iter()
                .flatten()
            {
                touched.insert(path.to_path_buf());
            }
        }
    }
    Ok(touched)
}

/// Unrelated changes an abort would overwrite. Git's merge abort preserves working-only changes.
fn risky_changes(
    repo: &git2::Repository,
    touched: &std::collections::BTreeSet<PathBuf>,
    index_only: bool,
) -> Result<Vec<String>, GitRecoveryRefusal> {
    let mut options = git2::StatusOptions::new();
    options.include_untracked(true).recurse_untracked_dirs(true);
    let statuses = repo
        .statuses(Some(&mut options))
        .map_err(|error| GitRecoveryRefusal::Backend(error.message().to_owned()))?;
    let mut risky = Vec::new();
    for entry in statuses.iter() {
        let path = git_path(entry.path_bytes()).ok_or_else(|| {
            GitRecoveryRefusal::Backend("unsupported status path encoding".into())
        })?;
        let status = entry.status();
        // A conflicted entry belongs to the operation; so does a change the operation made.
        if status.contains(git2::Status::CONFLICTED) || touched.contains(&path) {
            continue;
        }
        if index_only
            && !status.intersects(
                git2::Status::INDEX_NEW
                    | git2::Status::INDEX_MODIFIED
                    | git2::Status::INDEX_DELETED
                    | git2::Status::INDEX_RENAMED
                    | git2::Status::INDEX_TYPECHANGE,
            )
        {
            continue;
        }
        risky.push(path.display().to_string());
    }
    risky.sort();
    Ok(risky)
}

/// The paused step, including the starting HEAD and Git's recorded incoming commit(s).
#[derive(Clone, Debug, Eq, PartialEq)]
struct ReviewedOperation {
    state: git2::RepositoryState,
    head: Option<git2::Oid>,
    markers: Vec<Option<Vec<u8>>>,
}

impl ReviewedOperation {
    fn read(repo: &git2::Repository) -> Result<Self, GitConflictResolveError> {
        use git2::RepositoryState::{
            CherryPick, CherryPickSequence, Merge, Revert, RevertSequence,
        };

        let state = repo.state();
        let names: &[&str] = match state {
            Merge => &["MERGE_HEAD"],
            CherryPick | CherryPickSequence => &["CHERRY_PICK_HEAD", "sequencer/head"],
            Revert | RevertSequence => &["REVERT_HEAD", "sequencer/head"],
            _ if operation_name(state).as_deref() == Some("rebase") => &[
                "REBASE_HEAD",
                "rebase-merge/orig-head",
                "rebase-merge/onto",
                "rebase-merge/head-name",
                "rebase-merge/stopped-sha",
                "rebase-merge/msgnum",
                "rebase-apply/orig-head",
                "rebase-apply/onto",
                "rebase-apply/head-name",
                "rebase-apply/original-commit",
                "rebase-apply/next",
            ],
            _ => &[],
        };
        let markers = std::iter::once("HEAD")
            .chain(names.iter().copied())
            .map(|name| match std::fs::read(repo.path().join(name)) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(_) => Err(GitConflictResolveError::OperationUnknown),
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            state,
            head: repo.head().ok().and_then(|head| head.target()),
            markers,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ReviewedConflictFile {
    pub(super) path: PathBuf,
    entries: GitConflictEntry,
    pub(super) expectation: WriteExpectation,
}

impl ReviewedConflictFile {
    pub(super) fn relative(&self) -> &Path {
        &self.entries.path
    }

    pub(super) fn text(&self) -> Option<&str> {
        let WriteExpectation::Exact(bytes) = &self.expectation else {
            return None;
        };
        let text = std::str::from_utf8(bytes).ok()?;
        (!text.contains('\0')).then_some(text)
    }

    fn validate(
        &self,
        index: &git2::Index,
        workdir: &Path,
        expected: &WriteExpectation,
    ) -> Result<(), GitConflictResolveError> {
        let changed = GitConflictResolveError::Changed;
        if conflict_entries(index, self.relative()).as_ref() != Ok(&self.entries) {
            return Err(changed);
        }
        // Read at most the expected length. A newly larger file cannot match.
        let maximum = match expected {
            WriteExpectation::Exact(bytes) => bytes.len() as u64,
            _ => 0,
        };
        match worktree_expectation(workdir, &self.path, maximum) {
            Ok(actual) if &actual == expected => Ok(()),
            _ => Err(changed),
        }
    }

    pub(super) fn write(
        &self,
        bytes: &[u8],
        executable: bool,
    ) -> Result<(), GitConflictResolveError> {
        files::checked_atomic_write_with_executable(
            &self.path,
            bytes,
            executable,
            &self.expectation,
        )
        .map_err(|error| match error {
            VfsError::ExternalModification(_) | VfsError::DestinationExists(_) => {
                GitConflictResolveError::Changed
            }
            VfsError::ReplacedWithDraft { path, draft } => {
                GitConflictResolveError::ReplacedWithDraft { path, draft }
            }
            VfsError::PublishedSyncFailed { path, source } => {
                GitConflictResolveError::PublishedSyncFailed {
                    path,
                    reason: crate::screen::words::io_reason(&source),
                }
            }
            VfsError::Io { source, .. } | VfsError::RootIo { source, .. } => {
                let reason = crate::screen::words::io_reason(&source);
                if reason.is_empty() {
                    GitConflictResolveError::SaveFailed
                } else {
                    GitConflictResolveError::SaveIo(reason)
                }
            }
            _ => GitConflictResolveError::SaveFailed,
        })
    }
}

/// The operation and exact bytes shown or authorized by a conflict review.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ConflictReview {
    workdir: PathBuf,
    git_dir: PathBuf,
    operation: ReviewedOperation,
    pub(super) files: Vec<ReviewedConflictFile>,
}

impl ConflictReview {
    pub(super) fn capture(
        repository: &Path,
        paths: &[PathBuf],
        maximum_bytes: u64,
    ) -> Result<Self, GitConflictResolveError> {
        if paths.is_empty() {
            return Err(GitConflictResolveError::NoConflict(
                "(no paths given)".into(),
            ));
        }
        let repo = git2::Repository::open(repository)
            .map_err(|_| GitConflictResolveError::NotRepository)?;
        let workdir = repo
            .workdir()
            .ok_or(GitConflictResolveError::NotRepository)?;
        let operation = ReviewedOperation::read(&repo)?;
        let index = repo
            .index()
            .map_err(|error| GitConflictResolveError::Backend(error.message().to_owned()))?;
        let mut reviewed = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for path in paths {
            let relative = conflict_relative_path(&repo, path)?;
            if !seen.insert(relative.clone()) {
                continue;
            }
            let entries = conflict_entries(&index, &relative)?;
            let path = workdir.join(relative);
            let expectation = worktree_expectation(workdir, &path, maximum_bytes)?;
            reviewed.push(ReviewedConflictFile {
                path,
                entries,
                expectation,
            });
        }
        Ok(Self {
            workdir: workdir.to_path_buf(),
            git_dir: repo.path().to_path_buf(),
            operation,
            files: reviewed,
        })
    }

    fn current_repository(&self) -> Result<git2::Repository, GitConflictResolveError> {
        let changed = GitConflictResolveError::Changed;
        let repo = git2::Repository::open(&self.workdir).map_err(|_| changed.clone())?;
        if repo.workdir() != Some(self.workdir.as_path())
            || repo.path() != self.git_dir.as_path()
            || ReviewedOperation::read(&repo).as_ref() != Ok(&self.operation)
        {
            return Err(changed);
        }
        Ok(repo)
    }

    pub(super) fn validate_file(
        &self,
        file: &ReviewedConflictFile,
        expected: &WriteExpectation,
    ) -> Result<(), GitConflictResolveError> {
        let index = self
            .current_repository()?
            .index()
            .map_err(|_| GitConflictResolveError::Changed)?;
        file.validate(&index, &self.workdir, expected)
    }

    /// Check the just-written resolution before letting Git stage it with its normal rules.
    pub(super) fn stage_resolution(
        &self,
        file: &ReviewedConflictFile,
        resolved: Vec<u8>,
    ) -> Result<(), GitConflictResolveError> {
        let args = [
            "--literal-pathspecs".into(),
            "add".into(),
            "--".into(),
            file.relative().as_os_str().to_owned(),
        ];
        // Git reopens the file, so a write after this check can still race with add.
        self.validate_file(file, &WriteExpectation::Exact(resolved.into()))?;
        match super::command::supervised_git_status(&self.workdir, &args, OPERATION_TIMEOUT) {
            Ok(true) => Ok(()),
            _ => Err(GitConflictResolveError::SaveFailed),
        }
    }

    pub(super) fn replacements(
        &self,
        choice: GitConflictChoice,
    ) -> Result<Vec<(PathBuf, String, u32)>, GitConflictResolveError> {
        let repo = self.current_repository()?;
        self.files
            .iter()
            .map(|file| {
                let (content, mode) = read_reviewed_side(&repo, &file.entries, choice)?;
                Ok((file.path.clone(), content, mode))
            })
            .collect()
    }

    pub(super) fn apply(
        &self,
        replacements: &[(PathBuf, String, u32)],
    ) -> Result<Vec<PathBuf>, GitReplacementError> {
        let index = self
            .current_repository()
            .and_then(|repo| repo.index().map_err(|_| GitConflictResolveError::Changed))
            .map_err(|error| GitReplacementError {
                path: self.files[0].path.clone(),
                written: Vec::new(),
                error,
            })?;
        for file in &self.files {
            file.validate(&index, &self.workdir, &file.expectation)
                .map_err(|error| GitReplacementError {
                    path: file.path.clone(),
                    written: Vec::new(),
                    error,
                })?;
        }

        let mut written = Vec::new();
        for (file, (_, content, mode)) in self.files.iter().zip(replacements) {
            record_replacement(
                &mut written,
                &file.path,
                file.write(content.as_bytes(), *mode == 0o100755),
            )?;
        }
        Ok(written)
    }
}

fn worktree_expectation(
    workdir: &Path,
    path: &Path,
    maximum_bytes: u64,
) -> Result<WriteExpectation, GitConflictResolveError> {
    // Do not replace an alias or follow a new link in a parent directory.
    let not_text = || GitConflictResolveError::NotText(path.display().to_string());
    let mut entry = path;
    while entry != workdir {
        match std::fs::symlink_metadata(entry) {
            Ok(metadata) if entry == path && metadata.is_file() => {}
            Ok(metadata) if entry != path && metadata.is_dir() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(not_text()),
        }
        entry = entry.parent().ok_or_else(not_text)?;
    }
    match files::read_file_bounded(path, maximum_bytes) {
        Ok(bytes) => Ok(WriteExpectation::Exact(bytes.into())),
        Err(VfsError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            Ok(WriteExpectation::Missing)
        }
        Err(_) => Err(not_text()),
    }
}

/// What a whole-file replacement WOULD do, computed before anything is written.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitReplacementPlan {
    review: ConflictReview,
    choice: GitConflictChoice,
    files: Vec<(PathBuf, String, u32)>,
}

impl GitReplacementPlan {
    /// The checkout the confirmation was opened for.
    #[must_use]
    pub fn repository(&self) -> &Path {
        &self.review.workdir
    }

    /// Every path the replacement would write, with its content and Git file mode.
    #[must_use]
    pub fn files(&self) -> &[(PathBuf, String, u32)] {
        &self.files
    }

    /// The list a confirmation must show: the files and the side they would take.
    #[must_use]
    pub fn preview(&self) -> String {
        let paths = self
            .files
            .iter()
            .map(|(path, _, _)| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "replace {} file(s) with the {} side: {paths}",
            self.files.len(),
            self.choice.name()
        )
    }
}

/// Build a replacement plan for the given paths. Nothing is written: every side's content and
/// the bytes to be replaced are read first.
pub fn plan_replacement(
    repository: &Path,
    paths: &[PathBuf],
    choice: GitConflictChoice,
) -> Result<GitReplacementPlan, GitConflictResolveError> {
    let review = ConflictReview::capture(repository, paths, files::DOCUMENT_BYTE_LIMIT)?;
    let files = review.replacements(choice)?;
    Ok(GitReplacementPlan {
        review,
        choice,
        files,
    })
}

#[derive(Debug, Error)]
#[error("{}", self.summary())]
pub struct GitReplacementError {
    pub path: PathBuf,
    pub written: Vec<PathBuf>,
    pub error: GitConflictResolveError,
}

impl GitReplacementError {
    fn summary(&self) -> String {
        let published = self.error.published();
        let mut summary = if published {
            self.error.to_string()
        } else {
            format!("Couldn't replace {}: {}", self.path.display(), self.error)
        };
        let prior = super::command::display_paths(
            self.written
                .iter()
                .map(PathBuf::as_path)
                .filter(|path| !published || *path != self.path.as_path()),
        );
        if !prior.is_empty() {
            summary.push_str(&format!(" Already replaced: {prior}."));
        }
        summary
    }
}

fn record_replacement(
    written: &mut Vec<PathBuf>,
    path: &Path,
    result: Result<(), GitConflictResolveError>,
) -> Result<(), GitReplacementError> {
    if let Err(error) = result {
        if error.published() {
            written.push(path.to_path_buf());
        }
        return Err(GitReplacementError {
            path: path.to_path_buf(),
            written: std::mem::take(written),
            error,
        });
    }
    written.push(path.to_path_buf());
    Ok(())
}

/// Apply a previewed plan, reporting the paths already written if a later write fails.
pub fn apply_replacement(plan: &GitReplacementPlan) -> Result<Vec<PathBuf>, GitReplacementError> {
    plan.review.apply(&plan.files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuing_git_can_be_polled_while_the_job_is_blocked() {
        use std::sync::mpsc::sync_channel;
        use std::time::{Duration, Instant};

        let limit = Duration::from_secs(5);
        let (entered, started) = sync_channel(1);
        let (release, blocked) = sync_channel(1);
        let mut worker = GitContinueWorker::default();
        worker
            .start_with(move || {
                entered.send(()).unwrap();
                blocked.recv_timeout(limit).unwrap();
                Err(GitRecoveryRefusal::NotPaused("continue"))
            })
            .unwrap();
        started.recv_timeout(limit).unwrap();
        assert!(worker.is_running());
        assert!(worker.poll().is_none());
        release.send(()).unwrap();
        let deadline = Instant::now() + limit;
        loop {
            if let Some(result) = worker.poll() {
                assert_eq!(result, Err(GitRecoveryRefusal::NotPaused("continue")));
                assert!(!worker.is_running());
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }

    #[cfg(unix)]
    #[test]
    fn rebase_continue_reports_success_when_post_rewrite_holds_stderr_open() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let (before, upstream) = crate::tests::conflicted_fixture(dir.path());
        let repo = git2::Repository::open(dir.path()).unwrap();
        repo.cleanup_state().unwrap();
        repo.reset(
            &repo.find_object(before, None).unwrap(),
            git2::ResetType::Hard,
            None,
        )
        .unwrap();
        let branch = repo.head().unwrap().name().unwrap().to_owned();
        let hooks = dir.path().join("test-hooks");
        std::fs::create_dir(&hooks).unwrap();
        let mut config = repo.config().unwrap();
        config
            .set_str("core.hooksPath", hooks.to_str().unwrap())
            .unwrap();
        config.set_bool("commit.gpgsign", false).unwrap();
        let hook = hooks.join("post-rewrite");
        std::fs::write(&hook, "#!/bin/sh\nsleep 4 >/dev/null &\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        let start = run_operation_git(&repo, &["rebase", &upstream.to_string()], OPERATION_TIMEOUT);
        assert!(matches!(start, Err(GitRecoveryRefusal::Backend(_))));
        // Native Git wrote the conflict stages behind libgit2's cached index.
        let repo = git2::Repository::open(dir.path()).unwrap();
        assert!(repo.index().unwrap().has_conflicts(), "{start:?}");
        let path = Path::new("shared.txt");
        std::fs::write(dir.path().join(path), "resolved\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(path).unwrap();
        index.write().unwrap();

        let outcome =
            continue_operation_with_timeout(dir.path(), "", Duration::from_secs(1)).unwrap();
        let repo = git2::Repository::open(dir.path()).unwrap();
        let head = repo.head().unwrap();
        let commit = head.peel_to_commit().unwrap();
        assert_eq!(head.name(), Some(branch.as_str()));
        assert_eq!(commit.parent_id(0).unwrap(), upstream);
        assert_eq!(outcome.commit, Some(commit.id()));
        assert!(outcome.stopped.is_none());
        assert_eq!(
            outcome.continue_warning().as_deref(),
            Some("Some Git output may be missing (standard error)"),
        );
        assert!(matches!(
            run_operation_git(&repo, &["rebase", "--continue"], OPERATION_TIMEOUT),
            Err(GitRecoveryRefusal::Backend(_)),
        ));
    }

    #[test]
    fn merge_job_failure_after_publication_reports_the_created_commit() {
        let dir = tempfile::tempdir().unwrap();
        let (before, incoming) = crate::tests::conflicted_fixture(dir.path());
        let repo = git2::Repository::open(dir.path()).unwrap();
        let path = Path::new("shared.txt");
        std::fs::write(dir.path().join(path), "resolved\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(path).unwrap();
        index.write().unwrap();
        run_operation_git(
            &repo,
            &["commit", "-m", "resolved merge"],
            OPERATION_TIMEOUT,
        )
        .unwrap();
        let created = repo.head().unwrap().target().unwrap();

        // Model a post-commit timeout after the native command has published the merge.
        let output = "Git took too long.\npost-commit output";
        let outcome = merge_commit_outcome(
            dir.path(),
            before,
            &[incoming],
            Err(GitRecoveryRefusal::Backend(output.into())),
        )
        .unwrap();
        assert_eq!(outcome.commit, Some(created));
        assert!(!repo.path().join("MERGE_HEAD").exists());
        assert!(outcome.cleanup_warning.is_none());
        assert_eq!(
            outcome.continue_warning().as_deref(),
            Some(
                format!("Created commit {created}, but Git reported an error afterward.").as_str()
            )
        );
        assert_eq!(outcome.details.as_deref(), Some(output));
    }

    #[test]
    fn final_hunk_leaves_a_newer_save_unstaged() {
        let dir = tempfile::tempdir().unwrap();
        crate::tests::conflicted_fixture(dir.path());
        let relative = PathBuf::from("shared.txt");
        let review =
            ConflictReview::capture(dir.path(), std::slice::from_ref(&relative), 1024).unwrap();
        let file = &review.files[0];
        let resolved = b"reviewed result\n";
        file.write(resolved, false).unwrap();
        std::fs::write(&file.path, b"newer draft\n").unwrap();

        assert_eq!(
            review.stage_resolution(file, resolved.to_vec()),
            Err(GitConflictResolveError::Changed)
        );
        let repo = git2::Repository::open(dir.path()).unwrap();
        let index = repo.index().unwrap();
        assert!(index.get_path(&relative, 0).is_none());
        assert_eq!(conflict_entries(&index, &relative).unwrap(), file.entries);
        assert_eq!(std::fs::read(&file.path).unwrap(), b"newer draft\n");
    }

    #[test]
    fn draft_preservation_counts_the_published_replacement() {
        let first = PathBuf::from("first.txt");
        let path = PathBuf::from("second.txt");
        let draft = PathBuf::from(".kept-draft");
        let error = record_replacement(
            &mut vec![first.clone()],
            &path,
            Err(GitConflictResolveError::ReplacedWithDraft {
                path: path.clone(),
                draft,
            }),
        )
        .unwrap_err();
        assert_eq!(error.written, vec![first, path]);
        assert_eq!(
            error.to_string(),
            "Replaced second.txt, but it changed during the write. The newer draft was kept at .kept-draft. Already replaced: first.txt."
        );
    }
}
