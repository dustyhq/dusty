//! The shared native Git application. Hosts own terminal lifecycle and opening files/workspaces.
mod commit;
mod conflicts;
mod filter;
mod github;
mod jobs;
mod memo;
mod modal;
mod ops;
mod preview;
mod reflog;
mod refs;
mod render;
mod rewrite;
mod search;
mod selection;
mod shell;
mod sidebar;
mod staging;
mod textbox;
pub use modal::InputMode;
mod tree;
mod tutor;
mod warm;
pub(super) mod words;
pub use warm::enable as enable_warm_cache;

use super::*;
use crate::editor::input::{KeyCode, KeyEvent};
use crate::ui::{Frame, KeyInputKind, PromptKind, PromptState, UiEvent};
use crate::windows::SpatialDirection;
use jobs::{Jobs, Request};
use preview::Preview;
use shell::chrome::{FooterSeverity, ReceiptTone};

const DIFF_REFRESHING: &str = "The diff is refreshing; wait before changing code";
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const READ_PROGRESS_DELAY: Duration = Duration::from_millis(300);
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Eq, PartialEq)]
pub enum ScreenOutcome {
    Continue,
    Close,
    /// No pane in this direction; let the host look for another window.
    Focus(SpatialDirection),
    OpenFile(PathBuf),
    /// Open this file at this line (1-based) in the editor: `e` on a diff line.
    OpenFileAt(PathBuf, usize),
    OpenRepository(PathBuf),
    /// Put this text on the system clipboard (`y` on a commit).
    Copy(String),
}

fn control_direction(key: &KeyEvent) -> Option<SpatialDirection> {
    if !key.modifiers.control || key.modifiers.alt {
        return None;
    }
    match key.code {
        KeyCode::Char('h' | 'H') => Some(SpatialDirection::Left),
        KeyCode::Char('j' | 'J') => Some(SpatialDirection::Down),
        KeyCode::Char('k' | 'K') => Some(SpatialDirection::Up),
        KeyCode::Char('l' | 'L') => Some(SpatialDirection::Right),
        _ => None,
    }
}

/// History's first read, in commits (lazygit's is also 300).
const HISTORY_PAGE: usize = 300;
const LOADING_DELAY: Duration = Duration::from_millis(300);
/// History's `git log` format (`shell::parse_history` reads it).
const HISTORY_FORMAT: &str = "--format=%H%x09%P%x09%an%x09%ad%x09%D%x09%s";

#[derive(Clone)]
struct Row {
    label: String,
    value: PathBuf,
    directory: bool,
    /// Indentation in terminal cells, after compacting directory chains.
    indent: usize,
    /// Position of this commit in the full History, for its graph and decorations.
    history_index: Option<usize>,
}
impl Row {
    fn plain(label: String, value: PathBuf) -> Self {
        Self {
            label,
            value,
            directory: false,
            indent: 0,
            history_index: None,
        }
    }
}

#[derive(Clone)]
enum FormAction {
    Commit,
    Rewrite(Box<super::rewrite::Plan>),
    Branch(Option<String>),
    Stash,
    Worktree,
    CheckoutDetached(String),
    DetachedWorktree(String),
    RemoveWorktree {
        reviewed: crate::GitWorktreeRemoval,
        warning: String,
        note_top: std::cell::Cell<usize>,
    },
    ActionMessage {
        message: String,
        checking_removal: bool,
        note_top: std::cell::Cell<usize>,
    },
    RemovingWorktree,
    SwitchBranch(Box<ops::Checkout>),
    OverwriteIgnored {
        plan: Box<ops::OverwriteIgnored>,
        note_top: std::cell::Cell<usize>,
    },
    Reference(refs::Action),
    Confirm(Vec<OsString>),
    StageAnyway(Box<staging::BulkStage>),
    StageConflict {
        plan: Box<GitChangePlanRequest>,
        path_top: std::cell::Cell<usize>,
    },
    ConfirmStash {
        action: &'static str,
        reference: String,
        id: String,
    },
    Discard(Box<GitResetHunkRequest>),
    /// Changes-pane `d`/`D`: whole files' worktree changes, captured when the sheet opened.
    DiscardFiles(Box<staging::FileDiscard>),
    Github(github::Action),
    Command,
    SourceSearch,
    Conflict(Box<super::conflict::ConflictReview>),
    /// `M` (lazygit's `m`) while an operation is paused: continue, skip or abort it.
    OperationMenu,
    /// Pull, undo, redo, a history rewrite or a tag push (`ops.rs`).
    Run(Box<ops::Op>),
    Operation {
        action: GitOperationAction,
        operation: String,
        head: refs::Target,
        incoming: Vec<git2::Oid>,
        rebase_identity: Option<RebaseIdentity>,
    },
}
#[derive(Clone, Hash, serde::Serialize, serde::Deserialize)]
struct StashEntry {
    reference: String,
    id: String,
    subject: String,
}

impl StashEntry {
    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.splitn(3, '\t');
        let reference = fields.next()?.strip_prefix("refs/")?;
        Some(Self {
            reference: reference.into(),
            id: fields.next()?.into(),
            subject: fields.next()?.into(),
        })
    }
}

/// Split the reflog subject into the branch and message shown in the Stashes pane.
fn stash_parts(subject: &str) -> (&str, &str) {
    subject
        .split_once(": ")
        .map_or(("", subject), |(on, message)| {
            (
                on.trim_start_matches("WIP on ").trim_start_matches("On "),
                message,
            )
        })
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RebaseIdentity {
    backend: &'static str,
    original: Vec<u8>,
    onto: Vec<u8>,
    branch: Vec<u8>,
}

/// Snapshot operation identity while refreshing, never during rendering. Unknown or
/// malformed metadata still identifies the rebase, but cannot supply a branch name.
fn rebase_head_label(repository: &git2::Repository) -> Option<String> {
    if !matches!(
        repository.state(),
        git2::RepositoryState::Rebase
            | git2::RepositoryState::RebaseInteractive
            | git2::RepositoryState::RebaseMerge
    ) {
        return None;
    }
    let recorded = || -> Option<String> {
        use std::io::Read;
        let directories = ["rebase-merge", "rebase-apply"].map(|name| repository.path().join(name));
        let mut directories = directories.iter().filter(|path| path.is_dir());
        let directory = directories.next()?;
        if directories.next().is_some() {
            return None;
        }
        let mut bytes = Vec::new();
        std::fs::File::open(directory.join("head-name"))
            .ok()?
            .take(4097)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.is_empty() || bytes.len() > 4096 {
            return None;
        }
        let text = std::str::from_utf8(&bytes).ok()?;
        let name = text.strip_suffix('\n').unwrap_or(text);
        if name == "detached HEAD" {
            return Some(name.into());
        }
        let branch = name.strip_prefix("refs/heads/")?;
        (git2::Reference::is_valid_name(name) && !branch.is_empty()).then(|| branch.to_owned())
    };
    Some(format!(
        "rebase · {}",
        recorded().unwrap_or_else(|| "HEAD".into())
    ))
}

/// `git commit` prints `[branch abc1234] subject` then a stat line; turn it into
/// the reader's receipt band text.
fn commit_receipt(text: &str) -> Option<(ReceiptTone, String)> {
    let rest = text.trim().strip_prefix('[')?;
    let (head, tail) = rest.split_once("] ")?;
    let hash = head.rsplit(' ').next()?;
    let mut lines = tail.lines();
    let subject = lines.next()?.trim();
    let stats = lines
        .next()
        .map(|line| {
            line.trim()
                .replace(" insertions(+)", "")
                .replace(" insertion(+)", "")
                .replace(" deletions(-)", "")
                .replace(" deletion(-)", "")
        })
        .unwrap_or_default();
    Some((
        ReceiptTone::Ok,
        format!(
            "Committed {hash} · {subject}{}{stats}",
            if stats.is_empty() { "" } else { " · " }
        ),
    ))
}

/// A prepared ref relationship for the existing preview header, independent of
/// body columns and native cursor coordinates. Names come from exact refs, not %d.
struct RefPreviewContext {
    selected: String,
    current: Option<String>,
    head_at_tip: bool,
    selected_is_current: bool,
    tip: git2::Oid,
}

impl RefPreviewContext {
    fn capture(repository: &git2::Repository, reference: &str, tip: git2::Oid) -> Option<Self> {
        // A ref can move while log is running. Do not decorate the old log with
        // an unverified relationship to the newly selected tip.
        if repository
            .find_reference(reference)
            .ok()?
            .peel_to_commit()
            .ok()?
            .id()
            != tip
        {
            return None;
        }
        let head = repository.head().ok()?;
        let head_id = head.peel_to_commit().ok()?.id();
        let raw_head = repository.find_reference("HEAD").ok()?;
        let symbolic = raw_head.symbolic_target();
        let current =
            symbolic.map(|name| name.strip_prefix("refs/heads/").unwrap_or(name).to_owned());
        let selected = ["refs/heads/", "refs/remotes/", "refs/tags/"]
            .into_iter()
            .find_map(|prefix| reference.strip_prefix(prefix))?
            .to_owned();
        Some(Self {
            selected,
            current,
            head_at_tip: head_id == tip,
            selected_is_current: symbolic == Some(reference),
            tip,
        })
    }
}

/// Display-only identity of the actual paused replay, never an operation target.
struct PausedReplay {
    id: git2::Oid,
    subject: String,
}

impl PausedReplay {
    fn capture(repository: &git2::Repository) -> Option<Self> {
        if !matches!(
            repository.state(),
            git2::RepositoryState::Rebase
                | git2::RepositoryState::RebaseInteractive
                | git2::RepositoryState::RebaseMerge
        ) {
            return None;
        }
        let directories = ["rebase-merge", "rebase-apply"].map(|name| repository.path().join(name));
        let mut active = directories
            .iter()
            .enumerate()
            .filter(|(_, path)| path.is_dir());
        let (backend, directory) = active.next()?;
        if active.next().is_some() {
            return None;
        }
        let oid = |name: &str| -> Option<git2::Oid> {
            use std::io::Read;
            let mut bytes = Vec::new();
            std::fs::File::open(directory.join(name))
                .ok()?
                .take(42)
                .read_to_end(&mut bytes)
                .ok()?;
            let text = std::str::from_utf8(&bytes).ok()?;
            let text = text.strip_suffix('\n').unwrap_or(text);
            if text.len() != 40 {
                return None;
            }
            git2::Oid::from_str(text).ok()
        };
        let id = oid(if backend == 0 {
            "stopped-sha"
        } else {
            "original-commit"
        })?;
        match repository.find_reference("REBASE_HEAD") {
            Ok(reference) if reference.target() == Some(id) => {}
            Err(error)
                if backend == 1
                    && error.code() == git2::ErrorCode::NotFound
                    && std::fs::symlink_metadata(repository.path().join("REBASE_HEAD"))
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) => {}
            _ => return None,
        }
        let original = oid("orig-head")?;
        let onto = oid("onto")?;
        let head = repository.head().ok()?.peel_to_commit().ok()?.id();
        // Metadata left over from another replay or an external checkout is not
        // permission to substitute a plausible commit from ordinary history.
        if (original != id && !repository.graph_descendant_of(original, id).ok()?)
            || (head != onto && !repository.graph_descendant_of(head, onto).ok()?)
        {
            return None;
        }
        repository.find_commit(original).ok()?;
        repository.find_commit(onto).ok()?;
        let commit = repository.find_commit(id).ok()?;
        Some(Self {
            id,
            subject: commit.summary().unwrap_or_default().to_owned(),
        })
    }
}

struct Field {
    label: String,
    input: PromptState,
    required: bool,
    multiline: bool,
    choices: Vec<String>,
    custom_choices: bool,
    read_only: bool,
    /// A modal screen's text box: the visual selection (byte range) to paint.
    highlight: Option<std::ops::Range<usize>>,
    /// A modal screen's text box is in Normal or Visual mode: a block cursor.
    block_cursor: bool,
    /// A multi-line box's first shown line, kept between frames so the box scrolls only as
    /// far as the cursor needs (`sheet::viewport`).
    top: std::cell::Cell<usize>,
}
impl Field {
    fn new(label: &str, value: String) -> Self {
        let mut input = PromptState::new(PromptKind::Text);
        input.cursor = value.len();
        input.input = value;
        Self {
            label: label.into(),
            input,
            required: true,
            multiline: false,
            choices: Vec::new(),
            custom_choices: false,
            read_only: false,
            highlight: None,
            block_cursor: false,
            top: std::cell::Cell::new(0),
        }
    }
}
struct Form {
    title: String,
    action: FormAction,
    fields: Vec<Field>,
    selected: usize,
    focus_moved: bool,
}

impl Form {
    fn move_focus(&mut self, selected: usize) {
        self.focus_moved |= self.selected != selected;
        self.selected = selected;
    }

    fn cancel_focused(&self) -> bool {
        self.selected > self.fields.len()
    }

    fn requires_primary_focus(&self) -> bool {
        matches!(
            self.action,
            FormAction::Conflict(_)
                | FormAction::StageAnyway(_)
                | FormAction::StageConflict { .. }
                | FormAction::RemoveWorktree { .. }
                | FormAction::Github(github::Action::ReplaceLog { .. })
        )
    }
}

type HistoryEntries = Vec<(String, String)>;

struct PreparedHistory {
    entries: HistoryEntries,
    info: Vec<shell::HistoryInfo>,
    graph: Vec<shell::graph::GraphRow>,
    rows: Vec<Row>,
    warm: String,
}

impl PreparedHistory {
    fn new(text: &str) -> Self {
        let (entries, info) = shell::parse_history(text);
        let graph = history_graph(&entries, &info);
        let rows = history_rows(&entries);
        let warm = warm::history_head(text);
        Self {
            entries,
            info,
            graph,
            rows,
            warm,
        }
    }
}

fn history_graph(
    history: &[(String, String)],
    info: &[shell::HistoryInfo],
) -> Vec<shell::graph::GraphRow> {
    shell::graph::rows(
        &info
            .iter()
            .zip(history)
            .map(|(info, (id, _))| {
                (
                    id.as_str(),
                    info.parents.iter().map(String::as_str).collect(),
                )
            })
            .collect::<Vec<_>>(),
    )
}

fn history_rows(entries: &[(String, String)]) -> Vec<Row> {
    entries
        .iter()
        .enumerate()
        .map(|(index, (sha, title))| Row {
            history_index: Some(index),
            ..Row::plain(
                format!("{} {}", &sha[..sha.len().min(7)], title),
                sha.into(),
            )
        })
        .collect()
}

/// One controller and renderer, used in the editor and the standalone executable.
pub struct GitScreen {
    root: PathBuf,
    project: String,
    pub(super) icon_mode: crate::config::ExplorerIconMode,
    page: usize,
    /// The surface is too small or waiting for its first frame after a resize.
    input_suspended: bool,
    layout_mode: shell::layout::Mode,
    github: github::Workspace,
    status: GitStatusWorker,
    snapshot: Option<GitStatusSnapshot>,
    operation_bar: Option<GitOperationBar>,
    branches: GitBranchWorker,
    refs: Option<GitBranchList>,
    mutation: GitMutationWorker,
    continue_worker: GitContinueWorker,
    rewrite: super::rewrite::Worker,
    /// The last unacknowledged rewrite failure, independent of refresh notices.
    rewrite_diagnostic: Option<String>,
    hunks: GitHunkWorker,
    hunk_policy: Option<GitHunkPolicy>,
    hunk_snapshot: Option<GitHunkSnapshot>,
    hunk_head: Option<GitHeadExpectation>,
    hunk_error: Option<String>,
    jobs: Jobs,
    /// Shared with `rows_memo`, which knows it by its address.
    history: memo::History,
    /// Parents, author, date and decorations for each `history` row, same order.
    history_info: Vec<shell::HistoryInfo>,
    history_graph: Vec<shell::graph::GraphRow>,
    history_loading: bool,
    history_known: bool,
    /// How many commits History reads (`HISTORY_PAGE` at first, more as the cursor nears
    /// the end, all of them on `End`), and whether the last read stopped at that limit.
    history_limit: usize,
    history_more: bool,
    /// `End` asked for the whole log: the cursor goes to its last row when it lands.
    history_to_end: bool,
    /// `+added −removed` per changed path; `None` for binary files.
    numstat: shell::Numstat,
    untracked_numstat: shell::Numstat,
    untracked_job: Option<std::thread::JoinHandle<shell::Numstat>>,
    untracked_next: Option<Vec<PathBuf>>,
    /// Index against HEAD, for the commit sheet.
    staged_numstat: std::collections::HashMap<PathBuf, Option<(u32, u32)>>,
    staged_patch: String,
    /// The commit sheet's toggles: sign-off, amend, skip hooks.
    pub(super) commit_options: [bool; 3],
    /// Flat list unless toggled with `t` (or more than 40 paths changed).
    changes_tree: bool,
    /// The last action's receipt, shown at the top of the reader until the next action.
    receipt: Option<(ReceiptTone, String)>,
    reflog: Vec<sidebar::ReflogEntry>,
    reflog_known: bool,
    reflog_error: Option<String>,
    /// Keep identity-bound recovery/reference forms until the worker accepts the effect.
    reflog_submitting: bool,
    // The published target labels the visible rows, not the read in flight.
    history_target: Option<(PathBuf, OsString)>,
    history_requested: Option<(PathBuf, OsString)>,
    stashes: Option<Vec<StashEntry>>,
    tags: Option<Vec<String>>,
    remotes: Option<Vec<String>>,
    focus: usize,
    last_list: usize,
    subview: usize,
    files_view: usize,
    history_view: usize,
    selected: [usize; 9],
    filters: [filter::ListFilter; 9],
    offsets: [usize; 4],
    collapsed: BTreeSet<PathBuf>,
    changes_collapsed: bool,
    file_selection: selection::FileSelection,
    preview: Preview,
    preview_args: Option<Vec<OsString>>,
    preview_layer_staged: bool,
    preview_reset: bool,
    preview_wait_shown: bool,
    preview_started: Option<std::time::Instant>,
    file_open_started: Option<std::time::Instant>,
    file_open_wait_shown: bool,
    preview_title: Vec<shell::chrome::Span>,
    commit_requested: Option<String>,
    pending_commit: Option<commit::Commit>,
    ref_preview_target: Option<String>,
    /// `ref_preview_target`'s log as it arrived, one entry per reader row (the reader paints
    /// them as History does); read only while that target is set.
    ref_log: Vec<commit::RefLogEntry>,
    ref_preview: Option<RefPreviewContext>,
    commit: Option<commit::Commit>,
    commit_open: bool,
    preview_offset: usize,
    preview_cursor: Option<usize>,
    preview_anchor: Option<usize>,
    preview_split: bool,
    preview_column: usize,
    split_diff: bool,
    preview_rows: usize,
    preview_visible: usize,
    message_scroll: Option<usize>,
    message_visible: usize,
    staged: bool,
    all_files: bool,
    files_requested: bool,
    files_known: bool,
    files: memo::Files,
    /// `rows(pane)` for Changes and History, kept until what they are built from changes.
    rows_memo: memo::RowsMemo,
    /// A big status waiting for its Changes rows (`memo::changes_rows_later`): the status
    /// without its entries, the view the rows are for, and the thread building them.
    status_rows: Option<(GitStatusSnapshot, u64, memo::RowsLater)>,
    /// History's first lines for the warm cache (`warm.rs`), and what was last written there.
    warm_history: String,
    warm_saved: Option<u64>,
    tutor: Option<tutor::Session>,
    branch: String,
    /// Display-only context; never use the recorded rebase branch as the actual HEAD.
    head_label: String,
    paused_replay: Option<PausedReplay>,
    /// The paused operation's sides and conflict hunk counts (`conflicts.rs`).
    conflict: Option<conflicts::Context>,
    notice: String,
    write_footer: Option<(String, FooterSeverity)>,
    form: Option<Form>,
    help: bool,
    busy: bool,
    branch_mutation: bool,
    removal_started: Option<std::time::Instant>,
    refreshing: bool,
    refs_loading: bool,
    refresh_started: Instant,
    progress_checked: Instant,
    refreshing_after_write: bool,
    /// The embedded host updates this before every input event.
    pub write_refusal: Option<String>,
    /// Vim-style modes (`modal.rs`): on when the editor is modal, as Dusty's editor is.
    modal: bool,
    /// The focused text box on the editor's Vim engine, while a form is open (`textbox.rs`).
    text_box: Option<textbox::TextBox>,
    /// Yanks and deletes carried from one text box to the next.
    box_registers: crate::editor::RegisterStore,
    /// The status chip's words, from the editor's `ui.status_line.mode_labels`.
    mode_labels: [String; 3],
    /// `<leader> e` hid the rail: the reader takes the Git tab's whole width.
    rail_hidden: bool,
    /// Counts and stash collapse state from the first visible four-pane rail.
    rail_sizing: Option<([u16; 4], bool)>,
    /// A modal screen's commit message closed with Esc or `q`: the next `c` starts from it.
    commit_draft: Option<(String, String)>,
    /// `s` (stage only) or `u` (unstage only) for the staging key being handled; `-` toggles.
    stage_intent: Option<bool>,
    stage_notice: Option<String>,
    bulk_stage_worker: Option<staging::BulkStageWorker>,
    /// The confirmed pull, undo, rewrite or tag push still running (`ops.rs`).
    running: Option<ops::Running>,
    checkout_reply: Option<ops::CheckoutReply>,
    /// What the event in hand asks of the host besides drawing (a clipboard copy).
    outcome: Option<ScreenOutcome>,
}

impl GitScreen {
    pub fn open(path: &Path) -> Result<Self, String> {
        let repo = git2::Repository::discover(path).map_err(|e| e.message().to_owned())?;
        let root = native_path(
            repo.workdir()
                .ok_or("Bare repositories do not have a working tree")?,
        );
        let project = git2::Repository::open(repo.commondir())
            .ok()
            .and_then(|main| {
                main.workdir()
                    .and_then(Path::file_name)
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| {
                root.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            });
        let operation_bar = crate::read_operation_state(&root).ok().and_then(|state| {
            let mut bar = GitOperationBar::of(&state)?;
            // Reserve the banner without claiming to know the conflict state.
            bar.phase.clear();
            bar.actions.clear();
            Some(bar)
        });
        let mut screen = Self {
            project,
            icon_mode: crate::config::ExplorerIconMode::Unicode,
            github: github::Workspace::new(root.clone()),
            root,
            page: 0,
            input_suspended: false,
            layout_mode: shell::layout::Mode::Narrow,
            status: GitStatusWorker::default(),
            snapshot: None,
            operation_bar,
            branches: GitBranchWorker::default(),
            refs: None,
            mutation: GitMutationWorker::default(),
            continue_worker: GitContinueWorker::default(),
            rewrite: super::rewrite::Worker::default(),
            rewrite_diagnostic: None,
            hunks: GitHunkWorker::default(),
            hunk_policy: None,
            hunk_snapshot: None,
            hunk_head: None,
            hunk_error: None,
            jobs: Jobs::default(),
            history: Default::default(),
            history_info: Vec::new(),
            history_graph: Vec::new(),
            history_loading: false,
            history_known: false,
            history_limit: HISTORY_PAGE,
            history_more: false,
            history_to_end: false,
            numstat: std::collections::HashMap::new(),
            untracked_numstat: std::collections::HashMap::new(),
            untracked_job: None,
            untracked_next: None,
            staged_numstat: std::collections::HashMap::new(),
            staged_patch: String::new(),
            commit_options: [false; 3],
            changes_tree: false,
            receipt: None,
            reflog: Vec::new(),
            reflog_known: false,
            reflog_error: None,
            reflog_submitting: false,
            history_target: None,
            history_requested: None,
            stashes: None,
            tags: None,
            remotes: None,
            focus: 0,
            last_list: 0,
            subview: 0,
            files_view: 0,
            history_view: 0,
            selected: [0; 9],
            filters: std::array::from_fn(|_| filter::ListFilter::default()),
            offsets: [0; 4],
            collapsed: BTreeSet::new(),
            changes_collapsed: false,
            file_selection: selection::FileSelection::default(),
            preview: Preview::default(),
            preview_args: None,
            preview_layer_staged: false,
            preview_reset: false,
            preview_wait_shown: false,
            preview_started: None,
            file_open_started: None,
            file_open_wait_shown: false,
            preview_title: Vec::new(),
            commit_requested: None,
            pending_commit: None,
            ref_preview_target: None,
            ref_log: Vec::new(),
            ref_preview: None,
            commit: None,
            commit_open: false,
            preview_offset: 0,
            preview_cursor: None,
            preview_anchor: None,
            preview_split: false,
            preview_column: 0,
            split_diff: false,
            preview_rows: 0,
            preview_visible: 0,
            message_scroll: None,
            message_visible: 0,
            staged: false,
            all_files: false,
            files_requested: false,
            files_known: false,
            files: Default::default(),
            rows_memo: Default::default(),
            status_rows: None,
            warm_history: String::new(),
            warm_saved: None,
            tutor: None,
            branch: String::new(),
            head_label: String::new(),
            paused_replay: None,
            conflict: None,
            notice: String::new(),
            write_footer: None,
            form: None,
            help: false,
            busy: false,
            branch_mutation: false,
            removal_started: None,
            refreshing: false,
            refs_loading: false,
            refresh_started: Instant::now(),
            progress_checked: Instant::now(),
            refreshing_after_write: false,
            write_refusal: None,
            modal: false,
            text_box: None,
            box_registers: crate::editor::RegisterStore::default(),
            mode_labels: ["NORMAL".into(), "INSERT".into(), "VISUAL".into()],
            rail_hidden: false,
            rail_sizing: None,
            commit_draft: None,
            stage_intent: None,
            stage_notice: None,
            bulk_stage_worker: None,
            running: None,
            checkout_reply: None,
            outcome: None,
        };
        // The last status, History and branches paint at once; git's answers replace them.
        screen.load_warm(&repo);
        screen.refresh()?;
        Ok(screen)
    }
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Check the discovered worktree, including when the editor is open in a subfolder.
    pub fn is_worktree_at(&self, path: &Path) -> bool {
        if path == self.root {
            return true;
        }
        git2::Repository::discover(path)
            .ok()
            .and_then(|repo| repo.workdir().map(native_path))
            .is_some_and(|root| root == self.root)
    }

    /// Keep Git visible while the host loads the requested file.
    pub fn begin_file_open(&mut self) {
        self.notice.clear();
        self.file_open_started = Some(std::time::Instant::now());
        self.file_open_wait_shown = false;
    }

    /// Clear the pending file notice when the host no longer waits for the file.
    pub fn finish_file_open(&mut self) {
        self.file_open_started = None;
        self.file_open_wait_shown = false;
        if self.notice == "Couldn't open the file" {
            self.notice.clear();
        }
    }

    /// Report a failed handoff without closing the Git screen.
    pub fn file_open_failed(&mut self) {
        self.finish_file_open();
        self.notice = "Couldn't open the file".into();
    }
    pub fn set_icon_mode(&mut self, mode: crate::config::ExplorerIconMode) {
        self.icon_mode = mode;
    }
    /// The forge screens' shared key table (`github/keymap.rs`): the editor's leader
    /// (`input.keymaps.leader`) and a preset (`dusty` or `lazygit`).
    pub fn set_key_preset(&mut self, leader: &str, preset: &str) {
        use github::keymap::{Keys, Preset};
        self.github
            .set_keys(Keys::new(leader, Preset::from_name(preset)));
    }
    /// A deep link: start on a top tab (`git`, `prs`/`mrs`, `issues`, `actions`) and, on
    /// Pull requests or Issues, open item `item` in the reader once the repository resolves.
    pub fn open_target(&mut self, page: &str, item: Option<u64>) {
        let page = match page {
            "prs" | "mrs" => 2,
            "issues" => 1,
            "actions" => 3,
            "notifications" | "todos" => github::notifications::PAGE,
            _ => 0,
        };
        if page == 0 || self.tutor.is_some() {
            return;
        }
        self.clear_file_selection();
        self.page = page;
        self.github.page(page);
        if let Some(item) = item {
            self.github.open_link(page, item);
        }
    }
    /// The rail's panes have their sizes for the session: a
    /// readiness wait for tests that compare pane positions. Sizes are taken while a frame
    /// paints, so a wait on this must paint too.
    pub fn panes_sized(&self) -> bool {
        self.rail_sizing.is_some()
    }
    pub fn busy(&self) -> bool {
        self.busy || self.refreshing_after_write || self.github.writing()
    }
    /// No forge read is queued or in flight (a readiness wait for tests and scripts).
    pub fn forge_quiet(&self) -> bool {
        self.github.quiet()
    }
    /// What this checkout stands on, exactly as the screen must say it: the
    /// paused replay's recorded branch, a detach, or the plain branch name.
    pub(super) fn head_label(&self) -> &str {
        &self.head_label
    }
    /// The checked-out branch's own ahead/behind, taken from the last reference
    /// listing. Zero while that listing is absent or still loading.
    pub(super) fn divergence(&self) -> (u32, u32) {
        self.refs
            .as_ref()
            .and_then(|refs| refs.branches.iter().find(|branch| branch.head))
            .map_or((0, 0), |branch| (branch.ahead, branch.behind))
    }
    fn slot(&self, pane: usize) -> usize {
        match pane {
            0 => [0, 2, 7][self.files_view],
            1 => 1 + self.subview,
            2 if self.history_view == 1 => 8,
            2 => 5,
            _ => 6,
        }
    }
    // A missing result stays unknown even if its read fails. Known rows (including
    // a known empty list) stay on screen while a refresh runs.
    fn rail_read(&self, pane: usize) -> (bool, Option<Instant>) {
        let (known, request) = match pane {
            0 if self.files_view != 0 => {
                return (
                    self.refs.is_some(),
                    self.refs_loading.then_some(self.refresh_started),
                );
            }
            0 => {
                return (
                    self.snapshot.is_some(),
                    self.refreshing.then_some(self.refresh_started),
                );
            }
            1 if self.subview == 2 => (self.remotes.is_some(), Request::Remotes),
            1 if self.subview == 3 => (self.tags.is_some(), Request::Tags),
            1 => {
                return (
                    self.refs.is_some(),
                    self.refs_loading.then_some(self.refresh_started),
                );
            }
            2 if self.history_view == 1 => (self.reflog_known, Request::Reflog),
            2 => (self.history_known, Request::History),
            _ => (self.stashes.is_some(), Request::Stashes),
        };
        (known, self.jobs.read_started(request))
    }
    fn files_progress_started(&self) -> Option<Instant> {
        if !self.files_requested || self.last_list != 0 || self.files_view != 0 {
            return None;
        }
        self.jobs.read_started(Request::Files).or_else(|| {
            (self.snapshot.is_none() && self.refreshing).then_some(self.refresh_started)
        })
    }
    fn poll_rail_progress(&mut self) -> bool {
        let now = Instant::now();
        let previous = std::mem::replace(&mut self.progress_checked, now);
        (0..4)
            .filter_map(|pane| {
                let (known, started) = self.rail_read(pane);
                started.filter(|_| !known)
            })
            .chain(self.files_progress_started())
            .any(|started| {
                let due = started + READ_PROGRESS_DELAY;
                previous < due && due <= now
            })
    }
    /// The rows of rail pane `pane`, built afresh; `rows` keeps them (`memo.rs`).
    fn build_rows(&self, pane: usize) -> Vec<Row> {
        let plain = Row::plain;
        let filter = &self.filters[self.slot(pane)];
        let rows = match pane {
            0 if self.files_view == 1 => self.worktree_rows(),
            0 if self.files_view == 2 => self.submodule_rows(),
            0 => self.snapshot.as_ref().map_or_else(Vec::new, |snapshot| {
                memo::changes_rows(
                    &snapshot.entries,
                    self.all_files.then_some(&*self.files),
                    self.changes_tree,
                    self.changes_collapsed,
                    filter,
                    &self.collapsed,
                )
            }),
            1 => match self.subview {
                0 => self
                    .refs
                    .as_ref()
                    .map(|r| {
                        r.branches
                            .iter()
                            .filter(|branch| !branch.remote)
                            .map(|b| {
                                plain(
                                    format!(
                                        "{}{}",
                                        if b.name == self.branch { "● " } else { "  " },
                                        b.name
                                    ),
                                    b.name.clone().into(),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                2 => self.remote_rows(),
                _ => self
                    .tags
                    .iter()
                    .flatten()
                    .map(|r| plain(r.clone(), r.into()))
                    .collect(),
            },
            2 if self.history_view == 1 => self
                .reflog
                .iter()
                .map(|entry| plain(entry.label.clone(), entry.key.clone()))
                .collect(),
            2 => history_rows(&self.history),
            _ => self
                .stashes
                .iter()
                .flatten()
                .map(|stash| {
                    plain(
                        format!("{}: {}", stash.reference, stash.subject),
                        stash.reference.as_str().into(),
                    )
                })
                .collect(),
        };
        if pane == 0 && self.files_view == 0 {
            rows
        } else {
            filter.rows(rows)
        }
    }
    fn selected_row(&self) -> Option<Row> {
        self.rows(self.last_list)
            .get(self.selected[self.slot(self.last_list)])
            .cloned()
    }
    fn confirm_stash(&mut self, action: &'static str, stash: &StashEntry) {
        self.form(
            &format!(
                "{action} {} \"{}\"?",
                stash.reference,
                stash_parts(&stash.subject).1
            ),
            FormAction::ConfirmStash {
                action,
                reference: format!("refs/{}", stash.reference),
                id: stash.id.clone(),
            },
            Vec::new(),
        );
    }

    fn stash_for_row(&self, row: &Row) -> Option<&StashEntry> {
        self.stashes
            .iter()
            .flatten()
            .find(|stash| row.value == Path::new(&stash.reference))
    }
    fn preview_staged(&self) -> bool {
        self.selected_row()
            .and_then(|row| memo::entry(&self.snapshot.as_ref()?.entries, &row.value))
            .is_some_and(|entry| entry.sources.staged && (self.staged || !entry.sources.unstaged))
    }
    fn run(&mut self, request: Request, args: Vec<OsString>) -> Result<(), String> {
        self.jobs.start(&self.root, request, args)
    }
    fn refresh(&mut self) -> Result<(), String> {
        if self
            .history_requested
            .as_ref()
            .is_some_and(|(root, _)| root != &self.root && !root.is_dir())
        {
            self.history_requested = None;
            self.history_limit = HISTORY_PAGE;
            self.history_to_end = false;
        }
        self.jobs.cancel_reads();
        self.pending_commit = None;
        self.commit_requested = None;
        self.ref_preview = None;
        self.start_status_refresh()?;
        self.reload_refs()?;
        if self.all_files || self.files_requested {
            self.list_files()?;
        }
        self.refresh_head_context();
        // A refresh reads again only as much history as the cursor has reached.
        if !self.history_to_end {
            self.history_limit = self.history_limit.min(
                (self.selected[5] + HISTORY_PAGE)
                    .next_power_of_two()
                    .max(HISTORY_PAGE),
            );
        }
        self.reload_history()?;
        if self.history_view == 1 {
            self.reload_reflog()?;
        }
        self.reload_change_counts()?;
        self.staged_patch.clear();
        self.run(Request::Tags, ["tag", "--list"].map(Into::into).into())?;
        self.run(Request::Remotes, ["remote", "-v"].map(Into::into).into())?;
        self.reload_stashes()
    }

    fn reload_refs(&mut self) -> Result<(), String> {
        let result = self
            .branches
            .start(GitBranchRequest::List(GitBranchListRequest {
                repository: self.root.clone(),
                deadline: Duration::from_secs(10),
            }))
            .map_err(|e| e.to_string());
        self.refs_loading = result.is_ok();
        result.map(|_| ())
    }

    fn start_status_refresh(&mut self) -> Result<(), String> {
        self.refresh_started = Instant::now();
        self.refreshing = true;
        self.status
            .start(GitStatusPolicy {
                root: self.root.clone(),
                root_revision: 0,
                maximum_files: 100_000,
                maximum_path_bytes: 16 * 1024 * 1024,
                deadline: Duration::from_secs(10),
            })
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn refresh_changes(&mut self) -> Result<(), String> {
        for request in [
            Request::Numstat,
            Request::StagedNumstat,
            Request::StagedPatch,
        ] {
            self.jobs.cancel_request(request);
        }
        self.staged_patch.clear();
        self.start_status_refresh()?;
        // An index-only write can change a gitlink without changing any branch.
        // Refresh the pointer inventory in that case, not the whole History pane.
        if self.refs.as_ref().is_some_and(|refs| {
            refs.submodules
                .as_ref()
                .is_ok_and(|modules| !modules.is_empty())
        }) {
            self.reload_refs()?;
        }
        self.reload_change_counts()
    }

    fn reload_change_counts(&mut self) -> Result<(), String> {
        // Before the first commit every change is against nothing: the index's diff.
        let numstat = if self.unborn() {
            vec!["diff", "--numstat", "--no-renames", "--"]
        } else {
            vec!["diff", "--numstat", "--no-renames", "HEAD", "--"]
        };
        for (request, args) in [
            (Request::Numstat, numstat),
            (
                Request::StagedNumstat,
                vec!["diff", "--cached", "--numstat", "--no-renames", "--"],
            ),
        ] {
            self.run(request, args.into_iter().map(Into::into).collect())?;
        }
        Ok(())
    }
    fn reload_stashes(&mut self) -> Result<(), String> {
        self.run(
            Request::Stashes,
            ["stash", "list", "--format=%gD%x09%H%x09%gs"]
                .into_iter()
                .map(Into::into)
                .collect(),
        )
    }
    fn refresh_head_context(&mut self) {
        let repository = git2::Repository::open(&self.root).ok();
        self.branch = repository
            .as_ref()
            .and_then(|repository| {
                repository.find_reference("HEAD").ok().and_then(|head| {
                    head.symbolic_target()
                        .map(|name| name.trim_start_matches("refs/heads/").to_owned())
                })
            })
            .unwrap_or_else(|| "detached HEAD".into());
        self.head_label = repository
            .as_ref()
            .and_then(rebase_head_label)
            .unwrap_or_else(|| self.branch.clone());
        self.paused_replay = repository.as_ref().and_then(PausedReplay::capture);
        if let Some(commit) = &mut self.commit {
            let selected_ref = self
                .history_target
                .as_ref()
                .and_then(|(_, reference)| reference.to_str())
                .map(crate::history::ref_label);
            commit.decorations = repository
                .as_ref()
                .map(|repository| commit::tip_decorations(repository, &commit.id, selected_ref))
                .unwrap_or_default();
        }
    }
    /// History's commits and their graph (warm and empty snapshots).
    fn set_history(&mut self, history: Vec<(String, String)>, info: Vec<shell::HistoryInfo>) {
        self.history_known = true;
        self.history_graph = history_graph(&history, &info);
        self.history = std::sync::Arc::new(history);
        self.history_info = info;
    }
    /// Shows a status git gave, with its Changes rows when they were built on a thread.
    fn install_status(&mut self, snapshot: GitStatusSnapshot, rows: Option<Vec<Row>>) {
        self.snapshot = Some(snapshot);
        if let Some(rows) = rows {
            self.seed_rows(0, rows);
        }
        self.refresh_head_context();
        // The index is loaded only when the status lists a conflict.
        let conflicted = self.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.truncated
                || snapshot
                    .entries
                    .iter()
                    .any(|entry| entry.status == GitFileStatus::Conflicted)
        });
        let state = if conflicted {
            read_conflict_state(&self.root)
        } else {
            crate::read_operation_state(&self.root)
        };
        self.operation_bar = match state {
            Ok(state) => GitOperationBar::of(&state),
            Err(_) => {
                self.notice = "Couldn't read the merge or rebase in progress".into();
                None
            }
        };
        self.refresh_conflicts();
        self.reconcile_file_selection();
        self.untracked_next = self.snapshot.as_ref().map(|snapshot| {
            snapshot
                .entries
                .iter()
                .filter(|entry| entry.status == GitFileStatus::Untracked)
                .take(256)
                .map(|entry| entry.relative_path.clone())
                .collect()
        });
        self.refreshing = false;
        if !self.refs_loading {
            self.refreshing_after_write = false;
        }
    }
    /// Poll existing bounded workers; returns whether the screen needs repainting.
    pub fn poll(&mut self) -> bool {
        let selections = (0..4)
            .map(|pane| {
                self.rows(pane)
                    .get(self.selected[self.slot(pane)])
                    .map(|row| row.value.clone())
            })
            .collect::<Vec<_>>();
        let stash_selection = selections[3].as_ref().and_then(|reference| {
            let selected = self
                .stashes
                .iter()
                .flatten()
                .find(|stash| Path::new(&stash.reference) == reference)?;
            let occurrence = self
                .stashes
                .iter()
                .flatten()
                .rev()
                .filter(|stash| stash.id == selected.id)
                .position(|stash| stash.reference == selected.reference)?;
            Some((selected.id.clone(), occurrence))
        });
        let github_changed = self.github.poll();
        // A deep link's `#n` that turned out to be an issue moves the tab.
        if let Some(page) = self.github.take_link_page() {
            self.page = page;
        }
        let web_pr_error = if self.form.is_none()
            && let Some(form) = self.github.take_form()
        {
            let error = if matches!(
                &form.action,
                FormAction::Github(github::Action::CreatePullRequestWeb)
            ) {
                self.github.take_web_pr_error()
            } else {
                None
            };
            self.form = Some(form);
            error
        } else {
            None
        };
        let mut changed = false;
        let mut reload_preview = false;
        let mut history_selection_reset = false;
        let mut stashes_reloaded = false;
        // A big status's Changes rows are built on a thread; the status shows with them.
        let mut arrived = None;
        match self.status.poll() {
            Ok(Some(snapshot)) => {
                let mut snapshot = snapshot.clone();
                let same = self.snapshot.as_ref().is_some_and(|old| {
                    old.revision == snapshot.revision && old.entries.len() == snapshot.entries.len()
                });
                if !same && self.files_view == 0 && snapshot.entries.len() >= memo::ROWS_LATER {
                    let view = self.changes_view();
                    let building = self.changes_rows_later(std::mem::take(&mut snapshot.entries));
                    self.status_rows = Some((snapshot, view, building));
                } else {
                    self.status_rows = None;
                    arrived = Some((snapshot, None));
                }
            }
            Err(e) => {
                self.notice = e.to_string();
                self.refreshing = false;
                if !self.refs_loading {
                    self.refreshing_after_write = false;
                }
                changed = true;
            }
            _ => {}
        }
        if self
            .status_rows
            .as_ref()
            .is_some_and(|(_, _, building)| building.is_finished())
            && let Some((mut snapshot, view, building)) = self.status_rows.take()
        {
            match building.join() {
                Ok((entries, rows)) => {
                    snapshot.entries = entries;
                    arrived = Some((snapshot, (view == self.changes_view()).then_some(rows)));
                }
                Err(_) => {
                    self.notice = "Cannot list the changes".into();
                    self.refreshing = false;
                    if !self.refs_loading {
                        self.refreshing_after_write = false;
                    }
                    changed = true;
                }
            }
        }
        if let Some((snapshot, rows)) = arrived {
            self.install_status(snapshot, rows);
            reload_preview = self.last_list == 0;
            changed = true;
        }
        let removal_progress = self.form.as_ref().is_some_and(|form| {
            matches!(
                form.action,
                FormAction::ActionMessage {
                    checking_removal: true,
                    ..
                } | FormAction::RemovingWorktree
            )
        });
        let branch_reply = self.branches.poll();
        let reviewing_removal =
            !matches!(&branch_reply, Ok(None)) && self.removal_started.take().is_some();
        if removal_progress && reviewing_removal {
            self.form = None;
        }
        match branch_reply {
            Ok(Some(GitBranchResult::List(list))) => {
                self.refs_loading = false;
                if !self.refreshing {
                    self.refreshing_after_write = false;
                }
                self.refs = Some(list.clone());
                reload_preview |=
                    self.last_list == 1 || self.last_list == 0 && self.files_view != 0;
                changed = true;
            }
            Ok(Some(GitBranchResult::RemovalReview {
                reviewed, change, ..
            })) => {
                let (reviewed, change) = (reviewed.clone(), change.clone());
                self.branch_mutation = false;
                self.busy = false;
                if reviewing_removal && self.form.is_none() {
                    self.confirm_sidebar_worktree_remove(reviewed, change);
                }
                changed = true;
            }
            Err(error @ crate::GitBranchError::RemovalIncomplete(_)) => {
                self.branch_mutation = false;
                self.busy = false;
                let result = self.refresh();
                self.refreshing_after_write = result.is_ok();
                self.report(result);
                self.show_action_message("Worktree removal stopped", error.to_string());
                changed = true;
            }
            Ok(Some(GitBranchResult::Changed)) => {
                self.finish_reflog_form(true);
                self.branch_mutation = false;
                self.busy = false;
                self.notice.clear();
                let result = self.refresh();
                self.refreshing_after_write = result.is_ok();
                self.report(result);
                changed = true;
            }
            Err(e) => {
                self.refs_loading = false;
                if !self.refreshing {
                    self.refreshing_after_write = false;
                }
                if self.branch_mutation {
                    self.finish_reflog_form(false);
                    self.busy = false;
                    self.branch_mutation = false;
                }
                if !(reviewing_removal && e == crate::GitBranchError::Cancelled) {
                    self.notice = e.to_string();
                }
                changed = true;
            }
            _ => {}
        }
        if self
            .removal_started
            .is_some_and(|start| start.elapsed() >= LOADING_DELAY)
        {
            if self.branches.removing_worktree()
                && (self.form.is_none()
                    || removal_progress
                        && self.form.as_ref().is_some_and(|form| {
                            !matches!(form.action, FormAction::RemovingWorktree)
                        }))
            {
                self.show_removing_worktree();
                changed = true;
            } else if self.form.is_none() && self.branches.removal_pending() {
                self.show_removal_check();
                changed = true;
            }
        }
        match self.hunks.poll() {
            Ok(Some(snapshot)) => {
                self.hunk_snapshot = Some(snapshot.clone());
                changed = true;
            }
            Err(error) => {
                self.hunk_error = Some(error.to_string());
                changed = true;
            }
            _ => {}
        }
        match self.mutation.poll() {
            Ok(Some(mutation)) => {
                let discarded = mutation.kind == GitMutationKind::ResetUnstagedHunk;
                self.busy = false;
                self.notice = if discarded {
                    // A reset changes disk, not the index. Do not retain obsolete
                    // source while status and the new diff are being read.
                    self.clear_hunks();
                    self.preview_args = None;
                    self.preview_cursor = None;
                    self.preview_anchor = None;
                    self.preview = Preview::default();
                    "Discarded unstaged changes. Staged changes were kept.".into()
                } else {
                    self.stage_notice.take().unwrap_or_default()
                };
                let result = self.refresh_changes();
                self.refreshing_after_write = result.is_ok();
                self.report(result);
                changed = true;
            }
            Err(e) => {
                self.busy = false;
                self.stage_notice = None;
                self.notice = e.to_string();
                changed = true;
            }
            _ => {}
        }
        changed |= self.op_progress();
        changed |= self.poll_rewrite();
        changed |= self.poll_bulk_stage();
        for jobs::Reply {
            request,
            result,
            mut warning,
            projection,
        } in self.jobs.poll()
        {
            changed = true;
            match (request, result) {
                (Request::Preview, Ok(text)) => {
                    let preview = if let Some(reference) = &self.ref_preview_target {
                        let entries = commit::RefLogEntry::parse(&text);
                        self.ref_preview = entries.first().and_then(|entry| {
                            let repository = git2::Repository::open(&self.root).ok()?;
                            RefPreviewContext::capture(&repository, reference, entry.id)
                        });
                        let preview = commit::RefLogEntry::preview(&entries);
                        self.ref_log = entries;
                        preview
                    } else {
                        self.ref_log.clear();
                        match projection {
                            Some(jobs::Projection::Patch(preview)) => preview,
                            _ => Preview::from(text),
                        }
                    };
                    if let Some(commit) = self.pending_commit.take() {
                        self.commit = Some(commit);
                    } else if self.last_list != 2 {
                        self.commit = None;
                    }
                    self.commit_requested = None;
                    self.publish_git_preview(preview);
                    if self.notice == DIFF_REFRESHING {
                        self.notice.clear();
                    }
                }
                (Request::Preview, Err(_)) => {
                    if let Some(commit) = self.pending_commit.take() {
                        self.commit = Some(commit);
                    } else if self.last_list != 2 {
                        self.commit = None;
                    }
                    self.commit_requested = None;
                    self.ref_log.clear();
                    self.publish_git_preview("Couldn't load the preview".into());
                }
                (Request::CommitInfo, Ok(text)) => {
                    let selected_ref = self
                        .history_target
                        .as_ref()
                        .and_then(|(_, reference)| reference.to_str())
                        .map(crate::history::ref_label);
                    if let Some(commit) = commit::Commit::parse(&text, selected_ref)
                        && self.commit_requested.as_ref() == Some(&commit.id)
                    {
                        if let Some(args) = commit::commit_file_args(&commit) {
                            self.pending_commit = Some(commit);
                            self.load_git_preview(args);
                        } else {
                            self.commit = Some(commit);
                            self.commit_requested = None;
                            self.ref_log.clear();
                            self.preview_reset = true;
                            self.publish_git_preview("This commit has no file changes".into());
                        }
                    } else {
                        self.commit_preview_failed();
                    }
                }
                (Request::CommitInfo, Err(_)) => {
                    self.commit_preview_failed();
                }
                (Request::Write, mut result) => {
                    // A sheet with a second command (an amend's autosquash) runs it now.
                    if self.next_op_step(&mut result, &mut warning) {
                        continue;
                    }
                    let finished = self.finish_op(&result);
                    self.receipt = result.as_ref().ok().and_then(|text| commit_receipt(text));
                    let succeeded = result.is_ok();
                    self.finish_reflog_form(succeeded);
                    let stage_notice = self.stage_notice.take().filter(|_| succeeded);
                    self.busy = false;
                    self.notice = match result {
                        // Silent success: the refreshed panes are the receipt, and a
                        // lingering "completed" line would hide the footer's keys.
                        Ok(text)
                            if text.trim().is_empty()
                                || warning.is_some() && self.receipt.is_some() =>
                        {
                            String::new()
                        }
                        Ok(text) => text.trim().into(),
                        Err(error) => {
                            match error.split_once("\n\n") {
                                // The form still owns the target and input for a retry.
                                Some(_) if self.form.is_some() => error,
                                // A handled stop already has a notice and interactive
                                // conflict controls; a diagnostic sheet would block them.
                                Some((summary, details))
                                    if finished
                                        .as_deref()
                                        .is_none_or(|notice| notice == summary) =>
                                {
                                    self.show_action_message(summary, details.to_owned());
                                    summary.into()
                                }
                                Some((summary, _)) => summary.into(),
                                None => error,
                            }
                        }
                    };
                    if let Some(notice) = finished.or(stage_notice) {
                        self.notice = notice;
                    }
                    self.note_write_capture(warning, succeeded);
                    // A stopped merge can still have updated the index and working files.
                    let result = self.refresh();
                    self.refreshing_after_write = result.is_ok();
                    self.report(result);
                }
                (Request::History, Ok(_)) => {
                    self.history_loading = false;
                    let Some(jobs::Projection::History(prepared)) = projection else {
                        continue;
                    };
                    let history = prepared.entries;
                    self.history_more =
                        self.history_limit != usize::MAX && history.len() >= self.history_limit;
                    let to_end = std::mem::take(&mut self.history_to_end);
                    history_selection_reset =
                        self.history_target != self.history_requested || to_end;
                    if history_selection_reset {
                        self.selected[5] = if to_end {
                            history.len().saturating_sub(1)
                        } else {
                            0
                        };
                        if self.history_view == 0 {
                            self.offsets[2] = 0;
                        }
                    }
                    self.history_target.clone_from(&self.history_requested);
                    if self.history_target.is_none() {
                        self.warm_history = prepared.warm;
                    }
                    self.history_known = true;
                    self.history = std::sync::Arc::new(history);
                    self.history_info = prepared.info;
                    self.history_graph = prepared.graph;
                    if !self.filters[5].active() {
                        self.seed_rows(2, prepared.rows);
                    }
                    reload_preview |= self.last_list == 2 && self.history_view == 0;
                }
                (Request::Reflog, Ok(text)) => {
                    self.reflog_error = None;
                    self.reflog_known = true;
                    self.reflog = sidebar::ReflogEntry::parse(&text);
                    reload_preview |= self.last_list == 2 && self.history_view == 1;
                }
                (Request::Reflog, Err(error)) => {
                    if git_head_id(&self.root).ok() == Some(None) {
                        self.reflog.clear();
                        self.reflog_known = true;
                    } else {
                        self.reflog_error = Some(error.clone());
                        self.notice = error;
                    }
                    reload_preview |= self.last_list == 2 && self.history_view == 1;
                }
                (Request::Numstat, Ok(text)) => {
                    self.numstat = shell::parse_numstat(&text);
                }
                (Request::Numstat, Err(_)) => self.numstat.clear(),
                (Request::StagedNumstat, Ok(text)) => {
                    self.staged_numstat = shell::parse_numstat(&text);
                }
                (Request::StagedNumstat, Err(_)) => self.staged_numstat.clear(),
                (Request::StagedPatch, Ok(text)) => self.staged_patch = text,
                (Request::StagedPatch, Err(_)) => self.staged_patch.clear(),
                (Request::Stashes, Ok(text)) => {
                    self.stashes = Some(text.lines().filter_map(StashEntry::parse).collect());
                    stashes_reloaded = true;
                    reload_preview |= self.last_list == 3;
                }
                (Request::Files, Ok(text)) => {
                    self.files = std::sync::Arc::new(
                        text.split_terminator('\0').map(PathBuf::from).collect(),
                    );
                    self.files_known = true;
                    reload_preview |= self.last_list == 0 && self.all_files;
                }
                (Request::Files, Err(_)) => {
                    self.files_requested = false;
                    self.notice = "Couldn't list files. Press F to try again.".into();
                }
                (Request::Tags, Ok(text)) => {
                    self.tags = Some(text.lines().map(Into::into).collect());
                    reload_preview |= self.last_list == 1 && self.subview == 3;
                }
                (Request::Remotes, Ok(text)) => {
                    self.remotes = Some(text.lines().map(Into::into).collect());
                    reload_preview |= self.last_list == 1 && self.subview == 2;
                }
                (Request::History, Err(_))
                    if self
                        .snapshot
                        .as_ref()
                        .is_some_and(|_| git_head_id(&self.root).ok() == Some(None)) =>
                {
                    self.history_loading = false;
                    self.set_history(Vec::new(), Vec::new());
                    self.history_target.clone_from(&self.history_requested);
                    self.history_to_end = false;
                }
                (Request::History, Err(_)) => {
                    self.history_loading = false;
                    self.history_to_end = false;
                    self.notice = "Couldn't load history".into();
                }
                (_, Err(e)) => self.notice = e,
            }
        }
        if self.files_requested && self.files_known && self.snapshot.is_some() {
            self.files_requested = false;
            if self.page == 0 && self.last_list == 0 && self.files_view == 0 {
                self.set_all_files(true);
                changed = true;
                reload_preview = true;
            }
        }
        if changed {
            for (pane, value) in selections.iter().enumerate() {
                if pane == 2 && history_selection_reset && self.history_view == 0 {
                    continue;
                }
                let value = if pane == 3 && stashes_reloaded {
                    stash_selection.as_ref().and_then(|(id, occurrence)| {
                        let matching = || {
                            self.stashes
                                .iter()
                                .flatten()
                                .rev()
                                .filter(|stash| &stash.id == id)
                        };
                        matching()
                            .nth(*occurrence)
                            .or_else(|| matching().next())
                            .map(|stash| Path::new(&stash.reference))
                    })
                } else {
                    value.as_deref()
                };
                if let Some(value) = value
                    && let Some(index) = self.rows(pane).iter().position(|row| row.value == value)
                {
                    let slot = self.slot(pane);
                    self.selected[slot] = index;
                }
            }
            self.clamp();
        }
        if reload_preview {
            // Rows that arrived after Branches took focus pin History to the selected branch,
            // as moving onto it would (select_history does nothing elsewhere or if unchanged).
            self.select_history();
            self.load_preview();
        }
        changed |= self.poll_untracked_counts();
        let preview_wait_shown = self.preview_delayed();
        changed |= self.preview_wait_shown != preview_wait_shown;
        self.preview_wait_shown = preview_wait_shown;
        if !self.file_open_wait_shown
            && self
                .file_open_started
                .is_some_and(|start| start.elapsed() >= LOADING_DELAY)
        {
            self.file_open_wait_shown = true;
            changed = true;
        }
        changed |= self.poll_checkout();
        changed |= self.poll_conflict_continue();
        self.save_warm();
        // Forge lessons end on forge state too (a page, a reader tab, a confirmed write).
        let tutor_changed = if changed || github_changed || self.tutor_waiting() {
            self.advance_tutor()
        } else {
            false
        };
        self.restore_rewrite_diagnostic();
        let progress_changed = self.poll_rail_progress();
        if let Some(error) = web_pr_error {
            self.notice = error;
            changed = true;
        }
        changed || github_changed || tutor_changed || progress_changed
    }
    fn poll_conflict_continue(&mut self) -> bool {
        let Some(result) = self.continue_worker.poll() else {
            return false;
        };
        self.busy = false;
        self.refreshing_after_write = self.refresh().is_ok();
        let (summary, details) = match result {
            Ok(outcome) => {
                let warning = outcome.continue_warning();
                self.record_replay_stop(GitOperationAction::Continue, &outcome);
                (
                    warning.unwrap_or_default(),
                    outcome.details.unwrap_or_default(),
                )
            }
            Err(error) => (
                error.to_string(),
                error.details().unwrap_or_default().to_owned(),
            ),
        };
        if !details.is_empty() {
            self.show_action_message(&summary, details);
        }
        self.notice = summary;
        true
    }

    fn record_replay_stop(&mut self, action: GitOperationAction, outcome: &GitRecoveryOutcome) {
        self.receipt = outcome.stopped.as_ref().map(|stop| {
            let mut name = outcome.operation.chars();
            let name = name
                .next()
                .map(|first| first.to_uppercase().chain(name).collect::<String>())
                .unwrap_or_default();
            let verb = if action == GitOperationAction::Skip {
                "commit skipped"
            } else {
                "continued"
            };
            (
                ReceiptTone::Notice,
                format!("{name} {verb} · {}", stop.summary()),
            )
        });
    }

    fn clamp(&mut self) {
        for pane in 0..4 {
            let slot = self.slot(pane);
            self.selected[slot] = self.selected[slot].min(self.rows(pane).len().saturating_sub(1));
        }
    }
    fn note_write_capture(&mut self, warning: Option<String>, succeeded: bool) {
        self.write_footer = warning.map(|warning| {
            let mut message = std::mem::take(&mut self.notice);
            if !message.is_empty() {
                message.push_str(" · ");
            }
            message.push_str(&warning);
            let severity = if succeeded {
                FooterSeverity::Warning
            } else {
                FooterSeverity::Error
            };
            (message, severity)
        });
    }

    fn report(&mut self, result: Result<(), String>) {
        if let Err(e) = result {
            self.notice = self.rewrite_diagnostic.clone().unwrap_or(e);
        }
    }
    fn commit_preview_failed(&mut self) {
        self.commit_requested = None;
        self.commit = None;
        self.ref_log.clear();
        self.preview_reset = true;
        self.publish_git_preview("Couldn't load the commit".into());
    }

    fn publish_git_preview(&mut self, preview: Preview) {
        self.preview_layer_staged = self.preview_staged();
        if std::mem::take(&mut self.preview_reset) {
            self.preview_cursor = None;
            self.preview_offset = 0;
            self.preview_column = 0;
        }
        self.update_preview(preview);
        self.preview_anchor = None;
    }

    fn preview_delayed(&self) -> bool {
        self.jobs.preview_loading()
            && self
                .preview_started
                .is_some_and(|start| start.elapsed() >= LOADING_DELAY)
    }

    fn load_git_preview(&mut self, args: Vec<OsString>) {
        if self.commit_requested.is_none() {
            self.preview_started = Some(std::time::Instant::now());
        }
        self.preview_reset |= self.preview_args.as_ref() != Some(&args);
        self.preview_args = Some(args.clone());
        if self.run(Request::Preview, args).is_err() {
            if let Some(commit) = self.pending_commit.take() {
                self.commit = Some(commit);
            } else if self.last_list != 2 {
                self.commit = None;
            }
            self.commit_requested = None;
            self.ref_log.clear();
            self.publish_git_preview("Couldn't load the preview".into());
        }
    }
    fn load_preview(&mut self) {
        self.ref_preview_target = None;
        self.ref_preview = None;
        if !self.file_selection_context() {
            self.clear_file_selection();
        }
        self.clear_hunks();
        self.preview_anchor = None;
        if self.last_list == 2 {
            if let Some(row) = self.selected_row() {
                let id = if self.history_view == 1 {
                    self.reflog
                        .iter()
                        .find(|entry| entry.key == row.value)
                        .map(|entry| entry.id.clone())
                } else {
                    Some(row.value.to_string_lossy().into_owned())
                };
                if let Some(id) = id {
                    self.load_commit(id);
                }
            } else {
                self.commit = None;
                self.commit_requested = None;
                self.pending_commit = None;
                self.jobs.cancel_preview();
                self.preview_args = None;
                self.preview_cursor = None;
                self.preview = if self.history_view == 1 && self.reflog_error.is_some() {
                    "Reflog unavailable"
                } else if !self.rail_read(2).0 {
                    ""
                } else if self.filters[self.slot(2)].active() {
                    "No history matches · / edit filter · Esc clear"
                } else if self.history_view == 1 {
                    "No reflog entries"
                } else if self.unborn() {
                    "No commits yet · c to make the first commit"
                } else {
                    "No commits yet"
                }
                .into();
            }
            return;
        }
        self.commit_requested = None;
        self.pending_commit = None;
        self.jobs.cancel_preview();
        let Some(row) = self.selected_row() else {
            self.commit = None;
            self.preview_args = None;
            self.preview_cursor = None;
            self.preview = if !self.rail_read(self.last_list).0 {
                ""
            } else if self.filters[self.slot(self.last_list)].active() {
                "No matches · / edit filter · Esc clear"
            } else if self.last_list == 0 && self.files_view == 1 {
                "No worktrees"
            } else if self.last_list == 0 && self.files_view == 2 {
                self.refs
                    .as_ref()
                    .and_then(|refs| refs.submodules.as_ref().err())
                    .map(String::as_str)
                    .unwrap_or("No submodules")
            } else if self.last_list == 0 && self.changes_collapsed {
                "Changes folded · l / Enter expand"
            } else if self.last_list == 0 && self.all_files {
                "No files"
            } else if self.last_list == 0 {
                "Working tree clean"
            } else {
                "No entries"
            }
            .into();
            return;
        };
        if self.last_list == 0 && self.files_view == 2 {
            self.commit = None;
            self.preview_args = None;
            self.preview_cursor = None;
            self.submodule_preview(&row.value);
            return;
        }
        if self.last_list == 1 && self.subview == 2 && !self.remote_branch(&row) {
            self.commit = None;
            self.preview_args = None;
            self.preview_cursor = None;
            self.preview = self
                .remotes
                .iter()
                .flatten()
                .filter(|line| {
                    line.split_whitespace()
                        .next()
                        .is_some_and(|name| Path::new(name) == row.value)
                })
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
                .into();
            return;
        }
        if row.directory {
            self.commit = None;
            self.preview_args = None;
            self.preview_cursor = None;
            self.preview = format!(
                "{}\n\ns stages and u unstages the marked files if any, otherwise the changed descendants.\n- toggles: a mixed set is staged; a fully staged set is unstaged.\nEnter expands or collapses this directory.",
                row.value.display()
            )
            .into();
            return;
        }
        self.start_hunks(&row);
        let args: Vec<OsString> = match self.last_list {
            0 if self.files_view == 1 => vec![
                "-C".into(),
                row.value.into_os_string(),
                "log".into(),
                "-40".into(),
                "--format=%h  %ad  %s".into(),
                "--date=short".into(),
            ],
            0 => {
                let entry = self
                    .snapshot
                    .as_ref()
                    .and_then(|s| memo::entry(&s.entries, &row.value));
                let untracked = entry.is_some_and(|e| e.status == GitFileStatus::Untracked);
                let conflicted = entry.is_some_and(|e| e.status == GitFileStatus::Conflicted);
                if self.all_files || (untracked || conflicted) && !self.preview_staged() {
                    self.preview_layer_staged = false;
                    self.commit = None;
                    self.preview_args = None;
                    if !std::fs::symlink_metadata(self.root.join(&row.value))
                        .is_ok_and(|m| m.file_type().is_file())
                    {
                        self.preview = "Preview unavailable for a symlink or special file".into();
                        return;
                    }
                    if conflicted
                        && let Some((preview, first)) = conflicts::reviewed_preview(
                            &self.root,
                            &row.value,
                            self.conflict.as_ref(),
                        )
                    {
                        self.update_preview(preview);
                        if self.preview_cursor.is_none() {
                            self.preview_cursor = first;
                        }
                        return;
                    }
                    match std::fs::File::open(self.root.join(&row.value)) {
                        Ok(file) => {
                            use std::io::Read;
                            let mut text = String::new();
                            let _ = file.take(128 * 1024).read_to_string(&mut text);
                            let mut preview = Preview::source(&row.value, &text);
                            let first =
                                conflicts::decorate(&mut preview, &text, self.conflict.as_ref());
                            self.update_preview(preview);
                            if self.preview_cursor.is_none() && first.is_some() {
                                self.preview_cursor = first;
                            }
                        }
                        Err(e) => self.preview = e.to_string().into(),
                    }
                    return;
                }
                let mut a = vec![
                    "--literal-pathspecs".into(),
                    "diff".into(),
                    "--no-ext-diff".into(),
                    "--no-textconv".into(),
                ];
                if self.preview_staged() {
                    a.push("--cached".into())
                }
                a.push("--".into());
                a.push(row.value.into_os_string());
                a
            }
            1 => {
                let namespace = match self.subview {
                    2 => "remotes",
                    3 => "tags",
                    _ => "heads",
                };
                let reference = format!("refs/{namespace}/{}", row.value.display());
                self.ref_preview_target = Some(reference.clone());
                vec![
                    "log".into(),
                    "-40".into(),
                    "--format=%H%x00%an%x00%as%x00%s".into(),
                    "--no-decorate".into(),
                    "--end-of-options".into(),
                    reference.into(),
                    "--".into(),
                ]
            }

            _ => {
                let Some(stash) = self.stash_for_row(&row) else {
                    return;
                };
                vec![
                    "stash".into(),
                    "show".into(),
                    "--include-untracked".into(),
                    "--no-ext-diff".into(),
                    "--no-textconv".into(),
                    "--patch".into(),
                    stash.id.as_str().into(),
                ]
            }
        };
        self.load_git_preview(args);
    }
    /// HEAD names a branch with no commit yet (`git init`, or an orphan branch): an empty
    /// repository is a normal state, so nothing asks Git about HEAD's commit.
    /// `e` in the reader: the line under the cursor in the editor. The
    /// tutor's practice files stay in the tutor: it only says where.
    pub(super) fn open_line(&mut self) -> Option<ScreenOutcome> {
        if self.jobs.preview_loading() {
            return None;
        }
        self.normalize_preview_cursor();
        match self
            .preview_cursor
            .and_then(|cursor| self.preview.location(cursor))
        {
            Some((path, line)) if self.tutor.is_some() => {
                self.notice = tutor::editor_notice(&path.display().to_string(), line as usize);
                None
            }
            Some((path, line)) => Some(ScreenOutcome::OpenFileAt(
                self.root.join(path),
                line as usize,
            )),
            None => {
                self.notice = "No file line under the cursor".into();
                None
            }
        }
    }

    fn unborn(&self) -> bool {
        git2::Repository::open(&self.root)
            .is_ok_and(|repository| matches!(repository.head(), Err(error) if error.code() == git2::ErrorCode::UnbornBranch))
    }
    /// Whether the repository has a local branch at all (an orphan HEAD can sit beside some).
    fn any_branch(&self) -> bool {
        git2::Repository::open(&self.root).is_ok_and(|repository| {
            repository
                .branches(Some(git2::BranchType::Local))
                .is_ok_and(|mut branches| branches.next().is_some())
        })
    }
    fn reload_history(&mut self) -> Result<(), String> {
        let (root, reference) = self
            .history_requested
            .clone()
            .unwrap_or_else(|| (self.root.clone(), "HEAD".into()));
        // No commits yet: an empty History, not `fatal: bad revision 'HEAD'`.
        let unborn = reference == "HEAD" && root == self.root && self.unborn();
        if unborn && !self.any_branch() {
            self.jobs.cancel_history();
            self.set_history(Vec::new(), Vec::new());
            self.history_target.clone_from(&self.history_requested);
            self.selected[5] = 0;
            self.history_more = false;
            self.history_to_end = false;
            self.history_loading = false;
            return Ok(());
        }
        let result = self.jobs.start(
            &root,
            Request::History,
            vec![
                "log".into(),
                format!("--max-count={}", self.history_limit.min(i32::MAX as usize)).into(),
                "--date-order".into(),
                "--date=short".into(),
                HISTORY_FORMAT.into(),
            ]
            .into_iter()
            // `--branches` is an option, so it must come before `--end-of-options`.
            .chain((reference == "HEAD").then(|| "--branches".into()))
            .chain(["--end-of-options".into()])
            .chain((!unborn).then(|| reference.clone()))
            .chain(["--".into()])
            .collect(),
        );
        self.history_loading = result.is_ok();
        result
    }
    fn select_history(&mut self) {
        let Some(row) = self.selected_row() else {
            return;
        };
        let target = if self.last_list == 0 && self.files_view == 1 {
            (row.value, "HEAD".into())
        } else if self.last_list == 1 {
            if self.subview == 2 && !self.remote_branch(&row) {
                return;
            }
            let prefix = match self.subview {
                0 => "refs/heads",
                2 => "refs/remotes",
                _ => "refs/tags",
            };
            let Some(name) = row.value.to_str() else {
                return;
            };
            (self.root.clone(), format!("{prefix}/{name}").into())
        } else {
            return;
        };
        if self.history_requested.as_ref() == Some(&target)
            && (self.history_loading || self.history_target.as_ref() == Some(&target))
        {
            return;
        }
        self.history_requested = Some(target);
        self.history_limit = HISTORY_PAGE;
        self.history_to_end = false;
        let result = self.reload_history();
        self.report(result);
    }
    fn set_all_files(&mut self, enabled: bool) {
        self.clear_file_selection();
        self.all_files = enabled;
        self.staged = false;
        self.clamp();
    }
    fn list_files(&mut self) -> Result<(), String> {
        self.run(
            Request::Files,
            [
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
            ]
            .into_iter()
            .map(Into::into)
            .collect(),
        )
    }
    fn allow_write(&self) -> Result<(), String> {
        if self.busy || self.refreshing_after_write {
            Err("Wait for the current Git operation to finish".into())
        } else if let Some(reason) = &self.write_refusal
            && self.tutor.is_none()
        {
            Err(reason.clone())
        } else {
            Ok(())
        }
    }
    fn write(&mut self, args: Vec<OsString>) -> Result<(), String> {
        self.allow_write()?;
        self.jobs.start(&self.root, Request::Write, args)?;
        self.busy = true;
        self.notice = "Running Git…".into();
        Ok(())
    }
    fn stage(&mut self) -> Result<(), String> {
        self.allow_write()?;
        if self.focus == 0
            && self.file_selection_context()
            && !self.file_selection.marked.is_empty()
        {
            return self.stage_marked();
        }
        let row = self
            .selected_row()
            .filter(|_| self.last_list == 0)
            .ok_or("Select a changed file or directory")?;
        if self.files_view == 1 {
            return Err("Open the worktree before staging its changes".into());
        }
        if self.files_view == 2
            || self
                .refs
                .as_ref()
                .and_then(|refs| refs.submodules.as_ref().ok())
                .is_some_and(|modules| modules.iter().any(|module| module.path == row.value))
        {
            return self.toggle_submodule(row.value);
        }
        if row.directory {
            return self.stage_directory(&row.value);
        }
        let snapshot = self.snapshot.as_ref().ok_or("Status is loading")?;
        let entry = snapshot
            .entries
            .iter()
            .find(|entry| entry.relative_path == row.value)
            .ok_or("Select a changed file")?;
        // `s` only stages and `u` only unstages; `-` (and lazygit's Space) toggles.
        let unstage = match self.stage_intent {
            Some(false) if entry.sources.staged => true,
            Some(false) => {
                return Err(format!(
                    "Nothing staged in {} · s stages it",
                    row.value.display()
                ));
            }
            Some(true) if entry.sources.staged && !entry.sources.unstaged => {
                return Err(format!(
                    "{} is already staged · u unstages it",
                    row.value.display()
                ));
            }
            Some(true) => false,
            None => entry.sources.staged && !entry.sources.unstaged,
        };
        let (repository_id, status_revision) = (snapshot.repository_id, snapshot.revision);
        let kind = if unstage {
            GitMutationKind::UnstageFile
        } else {
            GitMutationKind::StageFile
        };
        self.stage_file(GitChangePlanRequest {
            kind,
            policy: GitHunkPolicy {
                scope_root: self.root.clone(),
                repository_id,
                status_revision,
                root_revision: 0,
                file: row.value,
                layer: if unstage {
                    GitDiffLayer::Staged
                } else {
                    GitDiffLayer::Unstaged
                },
                maximum_hunks: 10_000,
                maximum_lines: 100_000,
                maximum_bytes: 8 * 1024 * 1024,
                deadline: Duration::from_secs(5),
            },
            hunk_snapshot_revision: 0,
            hunk_id: None,
            selected: None,
            selected_lines: Vec::new(),
            expected_index: None,
            expected_worktree: None,
            expected_head: GitHeadExpectation::Uncaptured,
            expected_document_revision: None,
            unsaved_documents: Vec::new(),
            maximum_patch_bytes: 1024 * 1024,
        })
    }
    /// G-COMMIT: refuses to open with nothing staged.
    fn commit_form(&mut self) {
        let staged = self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.entries.iter().any(|entry| entry.sources.staged));
        if !staged {
            self.notice = "Nothing staged · s stages the selected change".into();
            return;
        }
        self.jobs.cancel_request(Request::StagedPatch);
        self.staged_patch.clear();
        let _ = self.run(
            Request::StagedPatch,
            [
                "diff",
                "--cached",
                "--no-color",
                "--no-ext-diff",
                "--no-renames",
                "-U1",
                "--",
            ]
            .map(Into::into)
            .into(),
        );
        self.commit_options = [false; 3];
        self.form(
            "Commit staged changes",
            FormAction::Commit,
            vec![("Subject", String::new()), ("Body", String::new())],
        );
        let draft = self.commit_draft.take();
        if let Some(form) = &mut self.form {
            form.fields[1].required = false;
            form.fields[1].multiline = true;
            if let Some((subject, body)) = draft {
                for (field, text) in form.fields.iter_mut().zip([subject, body]) {
                    field.input.cursor = text.len();
                    field.input.input = text;
                }
            }
        }
    }
    /// Amending starts from HEAD's message when the sheet is still empty.
    fn prefill_amend_message(&mut self) {
        let Some(form) = &mut self.form else { return };
        if form
            .fields
            .iter()
            .any(|field| !field.input.input.trim().is_empty())
        {
            return;
        }
        let Some(message) = git2::Repository::open(&self.root)
            .ok()
            .and_then(|repository| {
                Some(
                    repository
                        .head()
                        .ok()?
                        .peel_to_commit()
                        .ok()?
                        .message()?
                        .to_owned(),
                )
            })
        else {
            return;
        };
        let (subject, body) = message.split_once('\n').unwrap_or((&message, ""));
        for (field, text) in form.fields.iter_mut().zip([subject.trim(), body.trim()]) {
            field.input.input = text.to_owned();
            field.input.cursor = field.input.input.len();
        }
    }
    fn form(&mut self, title: &str, action: FormAction, fields: Vec<(&str, String)>) {
        // A fresh sheet starts without the previous action's notice; its status line
        // then only ever reports this sheet's own refusals.
        self.notice.clear();
        self.form = Some(Form {
            title: title.into(),
            action,
            fields: fields
                .into_iter()
                .map(|(label, value)| Field::new(label, value))
                .collect(),
            selected: 0,
            focus_moved: false,
        });
    }
    fn show_action_message(&mut self, title: &str, message: String) {
        self.form(
            title,
            FormAction::ActionMessage {
                message,
                checking_removal: false,
                note_top: std::cell::Cell::new(0),
            },
            Vec::new(),
        );
    }

    fn start_removal_check(&mut self) {
        self.busy = true;
        self.branch_mutation = true;
        self.removal_started = Some(std::time::Instant::now());
        self.form = None;
    }

    fn show_removal_check(&mut self) {
        self.form(
            "Checking worktree",
            FormAction::ActionMessage {
                message: "Checking which files would be deleted…".into(),
                checking_removal: true,
                note_top: std::cell::Cell::new(0),
            },
            Vec::new(),
        );
    }

    fn show_removing_worktree(&mut self) {
        self.form(
            "Removing worktree…",
            FormAction::RemovingWorktree,
            Vec::new(),
        );
    }

    fn operation_target(
        &self,
        operation: &str,
    ) -> Result<(refs::Target, Vec<git2::Oid>, Option<RebaseIdentity>), String> {
        let repository = git2::Repository::open(&self.root).map_err(|error| error.to_string())?;
        let head = refs::head_target(&repository)?;
        let incoming = match operation {
            "merge" => super::conflict::recorded_merge_heads(&repository)
                .map_err(|error| error.to_string())?,
            "rebase" => repository
                .refname_to_id("REBASE_HEAD")
                .ok()
                .into_iter()
                .collect(),
            "cherry-pick" => repository
                .refname_to_id("CHERRY_PICK_HEAD")
                .ok()
                .into_iter()
                .collect(),
            "revert" => repository
                .refname_to_id("REVERT_HEAD")
                .ok()
                .into_iter()
                .collect(),
            _ => Vec::new(),
        };
        let rebase_identity = if operation == "rebase" {
            use std::io::Read;
            let rebase_error =
                "Couldn't read the rebase in progress. Run git status to see what's left.";
            let (backend, directory) = ["rebase-merge", "rebase-apply"]
                .into_iter()
                .map(|name| (name, repository.path().join(name)))
                .find(|(_, path)| path.is_dir())
                .ok_or(rebase_error)?;
            let read = |name: &str| -> Result<Vec<u8>, String> {
                let mut bytes = Vec::new();
                std::fs::File::open(directory.join(name))
                    .map_err(|error| format!("{rebase_error}\n\n{name}: {error}"))?
                    .take(4097)
                    .read_to_end(&mut bytes)
                    .map_err(|error| format!("{rebase_error}\n\n{name}: {error}"))?;
                if bytes.is_empty() || bytes.len() > 4096 {
                    return Err(format!(
                        "{rebase_error}\n\n{name} is {}.",
                        if bytes.is_empty() {
                            "empty"
                        } else {
                            "too large"
                        }
                    ));
                }
                Ok(bytes)
            };
            Some(RebaseIdentity {
                backend,
                original: read("orig-head")?,
                onto: read("onto")?,
                branch: read("head-name")?,
            })
        } else {
            None
        };
        Ok((head, incoming, rebase_identity))
    }
    fn operation_form(&mut self, action: GitOperationAction) -> Result<(), String> {
        let state = read_conflict_state(&self.root).map_err(|error| error.to_string())?;
        let bar = GitOperationBar::of(&state).ok_or("No Git operation is paused")?;
        if !bar.offers(action) {
            return Err(
                if action == GitOperationAction::Continue && !bar.blockers.is_empty() {
                    "Resolve and stage the remaining conflicts before continuing".into()
                } else if action == GitOperationAction::Skip && bar.operation == "merge" {
                    "Git has no skip for a merge; X aborts it".into()
                } else {
                    format!("{} for {} is not supported", action.name(), bar.operation)
                },
            );
        }
        let (head, incoming, rebase_identity) = self.operation_target(&bar.operation)?;
        let repository = git2::Repository::open(&self.root).map_err(|error| error.to_string())?;
        let describe = |id: git2::Oid| -> String {
            let subject = repository
                .find_commit(id)
                .ok()
                .and_then(|commit| commit.summary().map(str::to_owned))
                .unwrap_or_default();
            format!("{}  {subject}", &id.to_string()[..8])
        };
        let detached = rebase_identity.as_ref().is_some_and(|identity| {
            String::from_utf8_lossy(&identity.branch).trim() == "detached HEAD"
        }) || (rebase_identity.is_none()
            && repository.head_detached().unwrap_or(false));
        let branch = rebase_identity
            .as_ref()
            .map(|identity| {
                String::from_utf8_lossy(&identity.branch)
                    .trim()
                    .trim_start_matches("refs/heads/")
                    .to_owned()
            })
            .unwrap_or_else(|| head.name.trim_start_matches("refs/heads/").to_owned());
        let (title, mut context) = match action {
            GitOperationAction::Abort => {
                let start = if let Some(identity) = &rebase_identity {
                    git2::Oid::from_str(String::from_utf8_lossy(&identity.original).trim())
                        .map_err(|error| error.to_string())?
                } else if matches!(bar.operation.as_str(), "cherry-pick" | "revert") {
                    // A pick or revert starts where the sequencer recorded, or at HEAD.
                    std::fs::read_to_string(repository.path().join("sequencer").join("head"))
                        .ok()
                        .and_then(|text| git2::Oid::from_str(text.trim()).ok())
                        .or_else(|| repository.head().ok()?.target())
                        .ok_or("Cannot read HEAD")?
                } else {
                    repository
                        .refname_to_id("ORIG_HEAD")
                        .map_err(|error| error.to_string())?
                };
                (
                    format!("Abort {}?", bar.operation),
                    vec![
                        (
                            if detached {
                                "Return to"
                            } else {
                                "Return to branch"
                            },
                            branch,
                        ),
                        ("Restore commit", describe(start)),
                        ("Conflict edits", "Discard".into()),
                    ],
                )
            }
            GitOperationAction::Skip => (
                format!("Skip current {} commit?", bar.operation),
                vec![(
                    "Drop commit",
                    describe(
                        *incoming
                            .first()
                            .ok_or_else(|| format!("No current {} commit", bar.operation))?,
                    ),
                )],
            ),
            GitOperationAction::Continue => (
                format!("Continue resolved {}?", bar.operation),
                vec![
                    (if detached { "Checkout" } else { "Branch" }, branch),
                    (
                        "Record resolution",
                        describe(incoming.first().copied().unwrap_or(head.id)),
                    ),
                ],
            ),
            GitOperationAction::Resolve => return Err("Select a conflicted file to resolve".into()),
        };
        if bar.operation == "rebase" {
            let blockers = super::conflict::rebase_action_blockers(&self.root, action)
                .map_err(|error| error.to_string())?;
            if !blockers.is_empty() {
                context.push(("Unrelated changes", blockers.join(", ")));
            }
        }
        let fields = context
            .into_iter()
            .map(|(label, value)| {
                let mut field = Field::new(label, value);
                field.read_only = true;
                field.input.cursor = 0;
                field
            })
            .collect::<Vec<_>>();
        let blocked = fields
            .iter()
            .any(|field| field.label == "Unrelated changes");
        self.form = Some(Form {
            title,
            action: FormAction::Operation {
                action,
                operation: bar.operation.clone(),
                head,
                incoming,
                rebase_identity,
            },
            selected: fields.len() + usize::from(blocked),
            focus_moved: false,
            fields,
        });
        self.operation_bar = Some(bar);
        self.notice.clear();
        Ok(())
    }

    fn conflict_form(&mut self, path: PathBuf, side: &str) -> Result<(), String> {
        let review = super::conflict::ConflictReview::capture(
            &self.root,
            std::slice::from_ref(&path),
            crate::files::DOCUMENT_BYTE_LIMIT,
        )
        .map_err(|error| error.to_string())?;
        let mut choice = Field::new("Keep side (Up/Down selects)", side.into());
        choice.choices = vec!["ours".into(), "theirs".into()];
        self.notice.clear();
        self.form = Some(Form {
            title: format!("Replace {} with one side; stage separately", path.display()),
            action: FormAction::Conflict(Box::new(review)),
            fields: vec![choice],
            selected: 0,
            focus_moved: false,
        });
        Ok(())
    }
    fn submit(&mut self) -> Result<(), String> {
        self.submit_with_skip(skip_operation)
    }

    fn submit_with_skip(
        &mut self,
        skip: impl FnOnce(&Path) -> Result<GitRecoveryOutcome, super::GitRecoveryRefusal>,
    ) -> Result<(), String> {
        let form = self.form.as_ref().ok_or("No open form")?;
        if matches!(
            &form.action,
            FormAction::ActionMessage { .. } | FormAction::RemovingWorktree
        ) {
            return self.cancel_form();
        }
        // These confirmations require the primary button, even with Ctrl+Enter.
        if form.requires_primary_focus() && form.selected != form.fields.len() {
            return self.cancel_form();
        }
        if !matches!(&form.action, FormAction::Command | FormAction::SourceSearch)
            && !matches!(&form.action, FormAction::Github(action) if !action.writes())
            && !matches!(&form.action, FormAction::Run(op) if !op.writes())
        {
            self.allow_write()?;
        }
        let values = form
            .fields
            .iter()
            .map(|field| field.input.input.clone())
            .collect::<Vec<_>>();
        for field in &form.fields {
            if field.required && field.input.input.trim().is_empty() {
                return Err(format!("{} is required", field.label));
            }
            if !field.custom_choices
                && !field.choices.is_empty()
                && !field.choices.contains(&field.input.input)
            {
                return Err(format!("Choose a valid {} with Up/Down", field.label));
            }
        }
        let keep_form = matches!(
            &form.action,
            FormAction::Branch(Some(_))
                | FormAction::CheckoutDetached(_)
                | FormAction::DetachedWorktree(_)
                | FormAction::Reference(_)
                | FormAction::Rewrite(_)
        ) && !matches!(
            &form.action,
            FormAction::Reference(
                refs::Action::MergeBranch { .. } | refs::Action::RebaseBranch { .. }
            )
        );
        match &form.action {
            FormAction::Rewrite(plan) => {
                self.rewrite
                    .start(plan.as_ref().clone(), values[0].clone())?;
                self.rewrite_diagnostic = None;
                self.busy = true;
            }
            FormAction::ActionMessage { .. } | FormAction::RemovingWorktree => {
                unreachable!("handled above")
            }
            FormAction::SourceSearch => self.find_source(values[0].clone())?,
            FormAction::Commit => {
                let subject = values[0].trim();
                let body = values.get(1).map_or("", |body| body.trim());
                let message = if body.is_empty() {
                    subject.to_owned()
                } else {
                    format!("{subject}\n\n{body}")
                };
                let mut args: Vec<OsString> = vec!["commit".into()];
                let [signoff, amend, skip_hooks] = self.commit_options;
                if signoff {
                    args.push("--signoff".into());
                }
                if amend {
                    args.push("--amend".into());
                }
                if skip_hooks {
                    args.push("--no-verify".into());
                }
                args.extend(["-m".into(), message.into()]);
                self.write(args)?
            }
            FormAction::Branch(target) => {
                let name = &values[0];
                if name.starts_with('-')
                    || !git2::Reference::is_valid_name(&format!("refs/heads/{name}"))
                {
                    return Err("Choose a valid branch name".into());
                }
                let mut args = vec!["branch".into(), "--".into(), name.clone().into()];
                if let Some(id) = target {
                    args.push(id.clone().into());
                }
                self.write(args)?;
            }
            FormAction::CheckoutDetached(id) => {
                return self.submit_checkout(ops::Checkout::detached(id.clone()));
            }
            FormAction::SwitchBranch(checkout) => {
                return self.submit_checkout(checkout.as_ref().clone());
            }
            FormAction::OverwriteIgnored { plan, .. } => {
                if plan.can_replace() && !form.cancel_focused() {
                    self.overwrite_ignored(plan.as_ref().clone())?;
                }
            }
            FormAction::DetachedWorktree(id) => {
                let (path, name) = self.reflog_worktree_path(&values[0])?;
                if let Some(tutor) = &self.tutor {
                    tutor.check_destination(&path)?;
                }
                self.branches
                    .start(GitBranchRequest::CreateDetachedWorktree {
                        repository: self.root.clone(),
                        name,
                        path,
                        revision: id.clone(),
                        deadline: Duration::from_secs(15),
                    })
                    .map_err(|error| error.to_string())?;
                self.busy = true;
                self.branch_mutation = true;
            }
            FormAction::Stash => self.write(vec![
                "stash".into(),
                "push".into(),
                "--include-untracked".into(),
                "-m".into(),
                values[0].clone().into(),
            ])?,
            FormAction::Worktree => {
                if let Some(tutor) = &self.tutor {
                    tutor.check_destination(Path::new(&values[1]))?;
                }
                self.branches
                    .start(GitBranchRequest::CreateWorktree {
                        repository: self.root.clone(),
                        name: Path::new(&values[1])
                            .file_name()
                            .and_then(|name| name.to_str())
                            .ok_or("Choose a worktree destination with a directory name")?
                            .to_owned(),
                        path: PathBuf::from(&values[1]),
                        reference: values[0].clone(),
                        deadline: Duration::from_secs(15),
                    })
                    .map_err(|e| e.to_string())?;
                self.busy = true;
                self.branch_mutation = true;
            }
            FormAction::RemoveWorktree { reviewed, .. } => {
                self.branches
                    .start(GitBranchRequest::RemoveWorktree {
                        repository: self.root.clone(),
                        target: reviewed.target().clone(),
                        reviewed: Some(reviewed.clone()),
                        deadline: GitBranchRequest::REMOVAL_STATUS_TIMEOUT,
                    })
                    .map_err(|error| error.to_string())?;
                self.start_removal_check();
                return Ok(());
            }
            FormAction::Reference(action) => self.submit_reference(action.clone(), &values)?,
            FormAction::Confirm(args) => self.write(args.clone())?,
            FormAction::StageAnyway(plan) => {
                let plan = plan.as_ref().clone();
                self.form = None;
                return self.stage_anyway(plan);
            }
            FormAction::StageConflict { plan, .. } => {
                let plan = plan.as_ref().clone();
                self.form = None;
                return self.apply_stage_file(plan);
            }
            FormAction::ConfirmStash {
                action,
                reference,
                id,
            } => {
                if *action == "apply" {
                    return self.apply_confirmed_stash(id.clone());
                }
                // Drop and pop need the reflog selector, not just the commit. Resolve
                // the fully qualified selector again before any stash write.
                let current = git2::Repository::open(&self.root).and_then(|repo| {
                    repo.revparse_single(reference)
                        .map(|object| object.id().to_string())
                });
                if !current.is_ok_and(|current| current == *id) {
                    self.form = None;
                    let _ = self.reload_stashes();
                    return Err("The stash list changed. Pick the stash again.".into());
                }
                let args = vec!["stash".into(), (*action).into(), reference.into()];
                self.write(args)?;
            }
            FormAction::Run(op) => {
                let reads = !op.writes();
                let checkout = matches!(op.as_ref(), ops::Op::Undo(undo)
                    if matches!(&undo.moved, crate::history::Move::Checkout { .. }));
                self.submit_op(op.as_ref().clone(), &values)?;
                if checkout {
                    return Ok(());
                }
                // A copy is done at once: close the sheet and keep its `Copied …` notice.
                if reads {
                    self.form = None;
                    return Ok(());
                }
            }
            FormAction::Discard(request) => {
                // allow_write above rechecks the host and post-write readiness.
                // Submit the dialog's immutable capture, never the current row.
                self.mutation
                    .start(GitMutationRequest::ResetUnstagedHunk(
                        request.as_ref().clone(),
                    ))
                    .map_err(|error| error.to_string())?;
                self.busy = true;
                self.preview_anchor = None;
            }
            FormAction::DiscardFiles(plan) => {
                // Recheck the captured paths and close the sheet even on drift.
                let plan = plan.as_ref().clone();
                self.form = None;
                self.discard_files(&plan)?;
            }
            FormAction::Github(github::Action::CreatePullRequest) => {
                // The sheet shows only the fields this branch needs; review reads them all.
                let values = self.github.pr_values(&form.fields);
                self.form = Some(self.github.review_pr(values)?);
                self.notice.clear();
                return Ok(());
            }
            FormAction::Github(
                action @ (github::Action::SaveLog(_) | github::Action::ReplaceLog { .. }),
            ) => {
                self.form = self.github.submit_log(action, &values)?;
                self.notice.clear();
                return Ok(());
            }
            FormAction::Github(action) => {
                if let Err(error) = self.github.submit(action.clone(), values) {
                    if self.github.open_outdated_drafts(action, &error) {
                        self.form = None;
                    }
                    return Err(error);
                }
            }
            FormAction::Command => {
                self.tutor_command(values[0].trim())?;
                return Ok(());
            }
            FormAction::OperationMenu => {
                let action = conflicts::menu_action(&values[0]).ok_or("Choose an action")?;
                self.form = None;
                return self.operation_form(action);
            }
            FormAction::Conflict(review) => {
                let choice = GitConflictChoice::parse(&values[0]).ok_or("Choose ours or theirs")?;
                let result = match review.replacements(choice) {
                    Ok(replacements) => review.apply(&replacements).map_err(|error| {
                        let refresh = error.error == GitConflictResolveError::Changed
                            || !error.written.is_empty();
                        let notice = if error.error == GitConflictResolveError::Changed
                            && error.written.is_empty()
                        {
                            error.error.to_string()
                        } else {
                            error.to_string()
                        };
                        (notice, refresh)
                    }),
                    Err(error) => {
                        Err((error.to_string(), error == GitConflictResolveError::Changed))
                    }
                };
                if let Err((notice, refresh)) = result {
                    if refresh {
                        self.form = None;
                        self.load_preview();
                        let _ = self.refresh();
                    }
                    return Err(notice);
                }
                self.refresh()?;
            }
            FormAction::Operation {
                action,
                operation,
                head,
                incoming,
                rebase_identity,
            } => {
                let state = read_conflict_state(&self.root).map_err(|error| error.to_string())?;
                if state.operation.as_ref() != Some(operation)
                    || self.operation_target(operation)?
                        != (head.clone(), incoming.clone(), rebase_identity.clone())
                {
                    return Err(
                        "The paused operation changed; cancel and reopen this action".into(),
                    );
                }
                let action = *action;
                let outcome = match action {
                    GitOperationAction::Continue => {
                        self.continue_worker.start(self.root.clone())?;
                        self.busy = true;
                        self.form = None;
                        self.notice = "Running Git…".into();
                        return Ok(());
                    }
                    GitOperationAction::Abort => abort_operation(&self.root),
                    GitOperationAction::Skip => skip(&self.root),
                    GitOperationAction::Resolve => {
                        return Err("Select a conflicted file to resolve".into());
                    }
                };
                let refreshed = self.refresh();
                let outcome = outcome.map_err(|error| error.to_string())?;
                // The bar describes the repository now, not the step just confirmed.
                self.operation_bar = read_conflict_state(&self.root)
                    .ok()
                    .and_then(|state| GitOperationBar::of(&state));
                self.refresh_conflicts();
                // The confirmed action succeeded. Close the sheet even if Git's
                // capture was incomplete or refreshing the view fails.
                self.record_replay_stop(action, &outcome);
                self.form = None;
                self.notice.clear();
                self.note_write_capture(outcome.continue_warning(), true);
                refreshed?;
            }
        }
        if keep_form {
            self.reflog_submitting = true;
        } else {
            self.form = None;
        }
        self.notice.clear();
        Ok(())
    }
    fn form_key(&mut self, key: &KeyEvent) -> Result<(), String> {
        if self.reflog_submitting {
            return Ok(());
        }
        // A modal screen's text box takes its keys first (`modal.rs`); `q` or Esc in its
        // Normal mode closes the form as Esc does here.
        let escape = KeyEvent::plain(KeyCode::Escape);
        let key = match self.modal_form_key(key) {
            modal::BoxKey::Handled(result) => return result,
            modal::BoxKey::Close => &escape,
            modal::BoxKey::Pass => key,
        };
        if key.code == KeyCode::Escape {
            return self.cancel_form();
        }
        if key.code == KeyCode::Enter {
            let form = self.form.as_ref().expect("checked form");
            if form.cancel_focused() && (!key.modifiers.control || form.focus_moved) {
                return self.cancel_form();
            }
            if key.modifiers.control
                || form.selected == form.fields.len()
                || matches!(
                    form.action,
                    FormAction::Command | FormAction::SourceSearch | FormAction::OperationMenu
                )
                || matches!(&form.action, FormAction::Run(op) if !op.writes())
            {
                return self.submit();
            }
        }
        if let Some(Form {
            action:
                FormAction::StageConflict { path_top, .. }
                | FormAction::Github(github::Action::ReplaceLog { path_top, .. })
                | FormAction::OverwriteIgnored {
                    note_top: path_top, ..
                }
                | FormAction::RemoveWorktree {
                    note_top: path_top, ..
                }
                | FormAction::ActionMessage {
                    note_top: path_top, ..
                },
            ..
        }) = &self.form
        {
            match key.code {
                KeyCode::Up => {
                    path_top.set(path_top.get().saturating_sub(1));
                    return Ok(());
                }
                KeyCode::Down => {
                    path_top.set(path_top.get().saturating_add(1));
                    return Ok(());
                }
                _ => {}
            }
        }
        // The copy menu is a list: j and k move through it as Down and Up do.
        if let Some(form) = self.form.as_ref()
            && matches!(&form.action, FormAction::Run(op) if !op.writes())
            && form.selected < form.fields.len()
            && let KeyCode::Char(letter) = key.code
            && !key.modifiers.control
            && !key.modifiers.alt
        {
            let code = match letter {
                'j' => KeyCode::Down,
                'k' => KeyCode::Up,
                _ => return Ok(()),
            };
            return self.form_key(&KeyEvent::plain(code));
        }
        if key.modifiers.alt
            && let KeyCode::Char(letter @ ('s' | 'a' | 'n')) = key.code
            && self
                .form
                .as_ref()
                .is_some_and(|form| matches!(form.action, FormAction::Commit))
        {
            let index = match letter {
                's' => 0,
                'a' => 1,
                _ => 2,
            };
            self.commit_options[index] = !self.commit_options[index];
            if index == 1 && self.commit_options[1] {
                self.prefill_amend_message();
            }
            return Ok(());
        }
        let form = self.form.as_mut().expect("checked form");
        let count = form.fields.len() + 2;
        if key.code == KeyCode::Tab && matches!(form.action, FormAction::Operation { .. }) {
            let selected = if form.selected == form.fields.len() {
                form.fields.len() + 1
            } else {
                form.fields.len()
            };
            form.move_focus(selected);
            return Ok(());
        }
        if key.code == KeyCode::Tab {
            if matches!(
                &form.action,
                FormAction::ActionMessage { .. } | FormAction::RemovingWorktree
            ) {
                return Ok(());
            }
            let step = if key.modifiers.shift { count - 1 } else { 1 };
            let mut selected = form.selected;
            loop {
                selected = (selected + step) % count;
                if !matches!(form.action, FormAction::Rewrite(_))
                    || selected >= form.fields.len()
                    || !form.fields[selected].read_only
                {
                    break;
                }
            }
            form.move_focus(selected);
            return Ok(());
        }
        if form.selected >= form.fields.len() {
            return Ok(());
        }
        let field = &mut form.fields[form.selected];
        if field.read_only
            && !matches!(
                key.code,
                KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Home
                    | KeyCode::End
            )
        {
            return Ok(());
        }
        if shell::sheet::toggle_key(field, &key.code) {
            return Ok(());
        }
        // A closed choice's options sit in a row: ←/→ move along it as ↑/↓ do.
        let closed = !field.choices.is_empty() && !field.custom_choices;
        if !field.choices.is_empty()
            && (matches!(key.code, KeyCode::Up | KeyCode::Down)
                || (closed && matches!(key.code, KeyCode::Left | KeyCode::Right)))
        {
            let index = field
                .choices
                .iter()
                .position(|value| value == &field.input.input)
                .unwrap_or(0);
            let index = if matches!(key.code, KeyCode::Up | KeyCode::Left) {
                (index + field.choices.len() - 1) % field.choices.len()
            } else {
                (index + 1) % field.choices.len()
            };
            field.input.input = field.choices[index].clone();
            field.input.cursor = field.input.input.len();
            if field.label == "Template" {
                github::template_chosen(&self.github, form);
            }
            return Ok(());
        }
        // Typing into a closed choice picks the first option the typed letters begin
        // (`cl` → closed); a key no option takes keeps the current one, so a stray key never
        // leaves the row with nothing chosen. The cursor marks how much was typed.
        if closed {
            let input = &mut field.input;
            match key.code {
                KeyCode::Char('u') if key.modifiers.control => input.cursor = 0,
                KeyCode::Backspace => {
                    input.cursor = input.input[..input.cursor.min(input.input.len())]
                        .grapheme_indices(true)
                        .next_back()
                        .map_or(0, |(at, _)| at);
                }
                KeyCode::Char(c) if !key.modifiers.control && !key.modifiers.alt => {
                    let typed = input.input.get(..input.cursor).unwrap_or_default();
                    let longer = format!("{typed}{c}");
                    let fresh = c.to_string();
                    let found = pick_choice(&field.choices, &longer)
                        .map(|choice| (choice, longer.len()))
                        .or_else(|| {
                            pick_choice(&field.choices, &fresh).map(|choice| (choice, fresh.len()))
                        });
                    if let Some((choice, typed)) = found {
                        field.input.input = choice.clone();
                        field.input.cursor = typed;
                        if field.label == "Template" {
                            github::template_chosen(&self.github, form);
                        }
                    }
                }
                _ => {}
            }
            return Ok(());
        }
        let input = &mut field.input;
        match key.code {
            KeyCode::Char('a') if key.modifiers.control => {
                input.cursor = input.input[..input.cursor]
                    .rfind('\n')
                    .map_or(0, |at| at + 1);
            }
            KeyCode::Char('e') if key.modifiers.control => {
                input.cursor = input.input[input.cursor..]
                    .find('\n')
                    .map_or(input.input.len(), |at| input.cursor + at);
            }
            KeyCode::Char('u') if key.modifiers.control => {
                let start = input.input[..input.cursor]
                    .rfind('\n')
                    .map_or(0, |at| at + 1);
                input.input.drain(start..input.cursor);
                input.cursor = start;
            }
            KeyCode::Char(c) if !key.modifiers.control && !key.modifiers.alt => {
                input.insert_text(&c.to_string())
            }
            KeyCode::Backspace => input.delete_previous_grapheme(),
            KeyCode::Left => {
                input.cursor = input.input[..input.cursor]
                    .grapheme_indices(true)
                    .next_back()
                    .map_or(0, |(i, _)| i)
            }
            KeyCode::Right => {
                input.cursor += input.input[input.cursor..]
                    .graphemes(true)
                    .next()
                    .map_or(0, str::len)
            }
            KeyCode::Up | KeyCode::Down if field.multiline => {
                input.move_vertical(key.code == KeyCode::Up);
            }
            KeyCode::Home if field.multiline && !key.modifiers.control => {
                input.cursor = input.input[..input.cursor]
                    .rfind('\n')
                    .map_or(0, |at| at + 1);
            }
            KeyCode::End if field.multiline && !key.modifiers.control => {
                input.cursor = input.input[input.cursor..]
                    .find('\n')
                    .map_or(input.input.len(), |at| input.cursor + at);
            }
            KeyCode::Home => input.cursor = 0,
            KeyCode::End => input.cursor = input.input.len(),
            KeyCode::Enter if field.multiline => input.insert_text("\n"),
            KeyCode::Enter => {
                form.move_focus((form.selected + 1) % count);
            }
            _ => {}
        }
        Ok(())
    }
    pub fn event(&mut self, event: UiEvent) -> ScreenOutcome {
        if matches!(event, UiEvent::Resize(_, _)) {
            // The next frame decides visibility from the actual Git viewport, including floats.
            self.input_suspended = true;
            return ScreenOutcome::Continue;
        }
        if self.input_suspended {
            if !matches!(&event, UiEvent::Key { key, kind }
                if *kind != KeyInputKind::Release && key.code == KeyCode::Escape)
            {
                return ScreenOutcome::Continue;
            }
            // Keys can still cover a hidden form. Esc closes the topmost sheet first.
            if self.help {
                self.help = false;
                return ScreenOutcome::Continue;
            }
            if self.form.is_some() {
                let result = self.cancel_form();
                self.report(result);
                self.sync_text_box();
                return ScreenOutcome::Continue;
            }
            if self.tutor.is_some() {
                let result = self.stop_tutor();
                self.input_suspended = true;
                self.report(result);
                return ScreenOutcome::Continue;
            }
            // With nothing hidden to dismiss, Esc still backs out of the active pane.
        }
        match &event {
            UiEvent::Key { kind, .. } if *kind != KeyInputKind::Release => self.write_footer = None,
            UiEvent::Paste(_) | UiEvent::Mouse { .. } => self.write_footer = None,
            _ => {}
        }
        let outcome = self.handle_event(event);
        self.sync_text_box();
        // After every input, including keys a sheet, filter or overlay consumed early.
        self.advance_tutor();
        match self.outcome.take() {
            Some(asked) if outcome == ScreenOutcome::Continue => asked,
            _ => outcome,
        }
    }
    fn handle_event(&mut self, event: UiEvent) -> ScreenOutcome {
        let previous = (self.last_list, self.subview, self.selected, self.staged);
        match event {
            UiEvent::Paste(text) => {
                if self.reflog_submitting {
                    return ScreenOutcome::Continue;
                }
                if self.paste_filter(&text) {
                    return ScreenOutcome::Continue;
                }
                if let Some(form) = &mut self.form
                    && let Some(field) = form.fields.get_mut(form.selected)
                    && !field.read_only
                {
                    if !field.choices.is_empty() && !field.custom_choices {
                        // A closed choice takes a paste the way it takes typing: the option it
                        // names, else nothing.
                        let pasted = text.trim();
                        if let Some(choice) = pick_choice(&field.choices, pasted).cloned() {
                            field.input.cursor = pasted.len().min(choice.len());
                            field.input.input = choice;
                        }
                        return ScreenOutcome::Continue;
                    }
                    let text = if field.multiline {
                        text.replace("\r\n", "\n").replace('\r', "\n")
                    } else {
                        text.replace(['\r', '\n'], " ")
                    };
                    field.input.insert_text(&text);
                }
            }
            UiEvent::Key { key, kind } if kind != KeyInputKind::Release => {
                if key.code == KeyCode::Escape
                    && self.form.is_none()
                    && self.removal_started.is_some()
                {
                    self.branches.cancel_removal_check();
                    return ScreenOutcome::Continue;
                }
                if self.message_key(&key) {
                    return ScreenOutcome::Continue;
                }
                if self.help {
                    if matches!(key.code, KeyCode::Escape | KeyCode::Char('?' | 'q')) {
                        self.help = false;
                    }
                    return ScreenOutcome::Continue;
                }
                // The Git tab's chords from the shared key table (`modal.rs`): the leader and
                // what follows it, and the lazygit preset's Space.
                let Some(key) = self.git_chord(key) else {
                    return ScreenOutcome::Continue;
                };
                if self.form.is_none() && self.file_selection_key(&key) {
                    return ScreenOutcome::Continue;
                }
                if self.form.is_none() && self.filter_key(&key) {
                    return ScreenOutcome::Continue;
                }
                if self.form.is_none() && self.search_key(&key) {
                    return ScreenOutcome::Continue;
                }
                if self.form.is_none() && self.github.actions_typing() {
                    // An Actions find or filter row takes every key, `?` and `:` included.
                    return self.github_key(&key);
                }
                if self.form.is_none() && key.code == KeyCode::Char('?') {
                    self.help = true;
                    return ScreenOutcome::Continue;
                }
                if let Some(form) = &self.form {
                    // Don't let a held key confirm a sheet opened by its first press.
                    if kind == KeyInputKind::Press
                        || !matches!(
                            form.action,
                            FormAction::StageConflict { .. }
                                | FormAction::Github(github::Action::ReplaceLog { .. })
                        )
                    {
                        let result = self.form_key(&key);
                        self.report(result);
                    }
                    return ScreenOutcome::Continue;
                }
                if self.ops_key(&key) {
                    return ScreenOutcome::Continue;
                }
                if self.rewrite_key(&key) {
                    return ScreenOutcome::Continue;
                }
                if self.page == 0
                    && self.last_list == 2
                    && self.commit.is_some()
                    && key.code == KeyCode::Char('m')
                    && !key.modifiers.control
                {
                    self.message_scroll = Some(0);
                    return ScreenOutcome::Continue;
                }
                if self.page == 0
                    && self.focus < 3
                    && !key.modifiers.control
                    && !key.modifiers.alt
                    && matches!(key.code, KeyCode::Char('H' | 'L'))
                {
                    self.switch_sidebar_tab(key.code == KeyCode::Char('L'));
                    return ScreenOutcome::Continue;
                }
                if self.page == 0
                    && (self.focus == 4 || self.commit_open)
                    && !key.modifiers.control
                    && !key.modifiers.alt
                    && matches!(key.code, KeyCode::Char('d' | 'D'))
                {
                    // Historical file navigation consumes all other keys; refuse
                    // discard here too rather than silently ignoring it there.
                    let result = self.discard_diff(key.code == KeyCode::Char('D'));
                    self.report(result);
                    return ScreenOutcome::Continue;
                }
                if self.conflict_key(&key) {
                    return ScreenOutcome::Continue;
                }
                if self.page == 0
                    && !key.modifiers.control
                    && !key.modifiers.alt
                    && matches!(key.code, KeyCode::Char('C' | 'X' | 'S'))
                {
                    let action = match key.code {
                        KeyCode::Char('C') => GitOperationAction::Continue,
                        KeyCode::Char('S') => GitOperationAction::Skip,
                        _ => GitOperationAction::Abort,
                    };
                    let result = self.operation_form(action);
                    self.report(result);
                    return ScreenOutcome::Continue;
                }
                if self.commit_key(&key) {
                    return ScreenOutcome::Continue;
                }
                if !key.modifiers.control && key.code == KeyCode::Char(':') {
                    self.form(
                        "Command",
                        FormAction::Command,
                        vec![("Command", String::new())],
                    );
                    return ScreenOutcome::Continue;
                }
                if self.page == 0
                    && !key.modifiers.control
                    && !key.modifiers.alt
                    && matches!(key.code, KeyCode::Char('[' | ']'))
                {
                    // Sub-tabs of the focused pane; in the reader, Working tree ↔ Staged.
                    if self.focus < 3 {
                        self.switch_sidebar_tab(key.code == KeyCode::Char(']'));
                    } else if self.focus == 4 && self.last_list == 0 && self.files_view == 0 {
                        self.clear_file_selection();
                        self.staged = !self.staged;
                        self.files_requested = false;
                        self.all_files = false;
                        self.load_preview();
                    }
                    return ScreenOutcome::Continue;
                }
                if !key.modifiers.control
                    && matches!(key.code, KeyCode::Char('[' | ']' | '<' | '>'))
                    // On Pull requests and Issues `[`/`]` move between sections and tabs.
                    && !((matches!(self.page, 1 | 2 | github::notifications::PAGE) || self.github.actions_brackets())
                        && matches!(key.code, KeyCode::Char('[' | ']')))
                    && !self.busy()
                {
                    let forward = matches!(key.code, KeyCode::Char(']' | '>'));
                    if self
                        .tutor
                        .as_ref()
                        .is_some_and(|tutor| !tutor.forge_pages())
                    {
                        self.notice = "Use :tutor quit before opening GitHub pages".into();
                        return ScreenOutcome::Continue;
                    }
                    self.notice.clear();
                    self.clear_file_selection();
                    // Top tabs in display order: Git, Pull requests, Issues, Actions, then
                    // Notifications where the forge offers them to this session.
                    let tabs = Self::TAB_PAGES
                        .iter()
                        .copied()
                        .filter(|&page| {
                            page != github::notifications::PAGE
                                || self.github.notifications_available()
                        })
                        .collect::<Vec<_>>();
                    let at = tabs.iter().position(|&page| page == self.page).unwrap_or(0);
                    self.page = tabs[(at + if forward { 1 } else { tabs.len() - 1 }) % tabs.len()];
                    self.github.page(self.page);
                    if self.page == 0 {
                        let result = self.refresh();
                        self.report(result);
                    }
                    return ScreenOutcome::Continue;
                }
                if self.page != 0 {
                    return self.github_key(&key);
                }
                if key.modifiers.control {
                    if key.modifiers.alt && matches!(key.code, KeyCode::Char('l' | 'L')) {
                        self.focus = 4;
                    } else if let Some(direction) = control_direction(&key) {
                        if !self.focus_toward(direction) {
                            return ScreenOutcome::Focus(direction);
                        }
                        // Moving to another Git pane leaves the commit-file view.
                        self.commit_open = false;
                    }
                } else {
                    let unmodified = key.modifiers == Default::default();
                    match key.code {
                        KeyCode::Char('q') => {
                            if self.tutor.is_some() {
                                let result = self.stop_tutor();
                                self.report(result);
                                return ScreenOutcome::Continue;
                            }
                            if !self.busy {
                                return ScreenOutcome::Close;
                            }
                            self.notice =
                                "Wait for the Git operation to finish before closing".into();
                        }
                        KeyCode::Escape => {
                            if self.receipt.take().is_some() {
                                // Dismiss the receipt band first.
                            } else if self.preview_anchor.take().is_some() {
                                self.notice.clear();
                                // Cancel a native diff range before changing focus.
                            } else if !self.file_selection.marked.is_empty() {
                                self.clear_file_selection();
                                self.notice.clear();
                            } else if self.focus == 4 {
                                self.focus = self.last_list
                            } else if self.last_list == 2 {
                                self.focus = 0;
                                self.last_list = 0;
                            } else if self.tutor.is_some() {
                                let result = self.stop_tutor();
                                self.report(result);
                                return ScreenOutcome::Continue;
                            } else if !self.busy {
                                return ScreenOutcome::Close;
                            }
                        }
                        // `e` opens the reader's line in the editor.
                        KeyCode::Char('e') if self.focus == 4 => {
                            if let Some(open) = self.open_line() {
                                return open;
                            }
                        }
                        KeyCode::Char('0') => self.focus = 4,
                        KeyCode::Char(c @ '2'..='5') => self.focus = (c as u8 - b'2') as usize,
                        KeyCode::Char('1') => {
                            self.notice =
                                "Repository switcher: open another repository with :open".into()
                        }
                        KeyCode::Tab => {
                            self.focus = (self.focus + if key.modifiers.shift { 4 } else { 1 }) % 5
                        }
                        KeyCode::Char('j' | 'k') | KeyCode::Down | KeyCode::Up => {
                            let (delta, direction) =
                                if matches!(key.code, KeyCode::Char('j') | KeyCode::Down) {
                                    (1, SpatialDirection::Down)
                                } else {
                                    (-1, SpatialDirection::Up)
                                };
                            if !self.move_selection(delta)
                                && unmodified
                                && !self.focus_toward(direction)
                            {
                                return ScreenOutcome::Focus(direction);
                            }
                        }
                        KeyCode::PageDown | KeyCode::PageUp => {
                            let rows = if self.focus == 4 {
                                self.preview_visible.max(1) as isize
                            } else {
                                15
                            };
                            self.move_selection(if key.code == KeyCode::PageDown {
                                rows
                            } else {
                                -rows
                            });
                        }
                        KeyCode::Home if self.focus == 4 => self.preview_edge(false),
                        KeyCode::End if self.focus == 4 => self.preview_edge(true),
                        KeyCode::Home | KeyCode::End => {
                            self.move_selection(if key.code == KeyCode::Home {
                                isize::MIN
                            } else {
                                isize::MAX
                            });
                        }
                        KeyCode::Char('|') if self.focus == 4 => {
                            self.split_diff = !self.split_diff;
                        }
                        // fugitive's and magit's keys: `s` stages, `u` unstages, `-` toggles.
                        KeyCode::Char('s' | 'u' | '-' | 'a' | 'V')
                            if self.focus == 4 && self.last_list == 0 =>
                        {
                            self.stage_intent = modal::stage_intent(&key.code);
                            let result = if self.jobs.preview_loading() {
                                Err(DIFF_REFRESHING.into())
                            } else if key.code == KeyCode::Char('V') {
                                self.start_line_range()
                            } else {
                                self.stage_diff(key.code == KeyCode::Char('a'))
                            };
                            self.stage_intent = None;
                            self.report(result);
                        }
                        KeyCode::Left | KeyCode::Char('h') if self.focus == 4 => {
                            if self.preview_column == 0 && unmodified {
                                self.focus_toward(SpatialDirection::Left);
                            } else {
                                self.preview.search.leave_match();
                                self.preview.cursor_byte = None;
                                self.preview_column = self.preview_column.saturating_sub(8);
                            }
                        }
                        KeyCode::Right | KeyCode::Char('l') if self.focus == 4 => {
                            use unicode_width::UnicodeWidthStr;
                            let maximum = self
                                .preview
                                .rows
                                .iter()
                                .map(|row| row.text.width())
                                .max()
                                .unwrap_or(0);
                            let last = maximum.saturating_sub(1);
                            if self.preview_column < last {
                                self.preview.search.leave_match();
                                self.preview.cursor_byte = None;
                                self.preview_column =
                                    self.preview_column.saturating_add(8).min(last);
                            }
                        }
                        KeyCode::Left | KeyCode::Right | KeyCode::Char('h' | 'l')
                            if self.focus == 0 && self.files_view == 0 =>
                        {
                            self.finish_file_range();
                            let close = matches!(key.code, KeyCode::Left | KeyCode::Char('h'));
                            let was_collapsed = self.changes_collapsed;
                            if self.filters[0].active() {
                                self.notice = "Matching paths stay expanded; Esc clears the filter before folding".into();
                            } else if self.changes_collapsed {
                                self.changes_collapsed = close;
                            } else if let Some(row) = self.selected_row() {
                                if row.directory && (!close || !self.collapsed.contains(&row.value))
                                {
                                    if close {
                                        self.collapsed.insert(row.value);
                                    } else {
                                        self.collapsed.remove(&row.value);
                                    }
                                } else if close {
                                    if let Some(parent) = tree::parent(&self.rows(0), &row.value) {
                                        self.collapsed.insert(parent.clone());
                                        self.selected[0] = self
                                            .rows(0)
                                            .iter()
                                            .position(|row| row.value == parent)
                                            .unwrap_or(0);
                                    } else {
                                        self.changes_collapsed = true;
                                    }
                                }
                            }
                            // Folding everything away leaves nothing selected; the reader
                            // must not keep the hidden file, and unfolding brings it back.
                            if self.changes_collapsed != was_collapsed {
                                self.load_preview();
                            }
                        }
                        KeyCode::Left | KeyCode::Right | KeyCode::Char('h' | 'l') if unmodified => {
                            let direction =
                                if matches!(key.code, KeyCode::Left | KeyCode::Char('h')) {
                                    SpatialDirection::Left
                                } else {
                                    SpatialDirection::Right
                                };
                            if !self.focus_toward(direction) {
                                return ScreenOutcome::Focus(direction);
                            }
                        }
                        // `v`: stage by lines in the reader; `F` browses every file.
                        KeyCode::Char('v')
                            if self.focus == 0
                                && self.last_list == 0
                                && self.files_view == 0
                                && self.preview.patch =>
                        {
                            self.focus = 4;
                        }
                        KeyCode::Char('t')
                            if self.focus == 0
                                && self.last_list == 0
                                && self.files_view == 0
                                && !self
                                    .selected_row()
                                    .and_then(|row| {
                                        self.snapshot
                                            .as_ref()?
                                            .entries
                                            .iter()
                                            .find(|entry| entry.relative_path == row.value)
                                    })
                                    .is_some_and(|entry| {
                                        entry.status == GitFileStatus::Conflicted
                                    }) =>
                        {
                            self.changes_tree = !self.changes_tree;
                            self.clamp();
                        }
                        KeyCode::Char('F') if self.last_list == 0 && self.files_view == 0 => {
                            if self.all_files {
                                self.set_all_files(false);
                                self.load_preview();
                            } else if self.files_requested {
                                self.files_requested = false;
                            } else if self.files_known && self.snapshot.is_some() {
                                self.set_all_files(true);
                                self.load_preview();
                                let result = self.list_files();
                                self.report(result);
                            } else {
                                let result = self.list_files();
                                self.files_requested = result.is_ok();
                                self.report(result);
                            }
                        }
                        // Toggle the changed files in the current scope.
                        KeyCode::Char('a')
                            if self.focus == 0
                                && self.last_list == 0
                                && self.files_view == 0
                                && !self.all_files =>
                        {
                            let result = self.stage_all();
                            self.report(result);
                        }
                        KeyCode::Char('i') if self.last_list == 0 && self.files_view == 0 => {
                            self.clear_file_selection();
                            self.staged = !self.staged;
                            self.files_requested = false;
                            self.all_files = false;
                        }
                        // On Submodules `u` stays init · update; `-` unstages a pointer there.
                        KeyCode::Char('s' | 'u' | '-')
                            if self.last_list == 0
                                && !(self.files_view == 2 && key.code == KeyCode::Char('u')) =>
                        {
                            self.stage_intent = modal::stage_intent(&key.code);
                            let result = self.stage();
                            self.stage_intent = None;
                            self.report(result);
                        }
                        KeyCode::Char('o' | 't') if self.last_list == 0 && self.files_view == 0 => {
                            if let Some(row) = self.selected_row()
                                && !row.directory
                            {
                                let result = self.conflict_form(
                                    row.value,
                                    if key.code == KeyCode::Char('o') {
                                        "ours"
                                    } else {
                                        "theirs"
                                    },
                                );
                                self.report(result);
                            }
                        }
                        KeyCode::Char('c') => self.commit_form(),
                        KeyCode::Char('n' | 'o' | 'w')
                            if self.focus == 2 && self.history_view == 1 && !key.modifiers.alt =>
                        {
                            self.reflog_form(&key.code);
                        }
                        KeyCode::Char('n') if self.focus == 3 => self.form(
                            "Save stash (includes untracked files)",
                            FormAction::Stash,
                            vec![("Message", String::new())],
                        ),
                        KeyCode::Char('d') if self.focus == 0 && self.files_view == 1 => {
                            self.remove_sidebar_worktree()
                        }
                        KeyCode::Char('u') if self.focus == 0 && self.files_view == 2 => {
                            self.initialize_submodule()
                        }
                        KeyCode::Char('f') if self.focus == 1 && self.subview == 2 => {
                            self.fetch_sidebar_remote()
                        }
                        KeyCode::Char('e' | 'u' | 'd' | 'm' | 'R')
                            if self.focus == 1
                                && (self.subview == 0
                                    || self.subview == 3 && key.code == KeyCode::Char('d')) =>
                        {
                            let result = self.reference_form(&key.code);
                            self.report(result);
                        }
                        KeyCode::Char('o') if self.focus == 1 && self.subview == 0 => {
                            let result = self.branch_pull_request();
                            self.report(result);
                        }
                        KeyCode::Char('n') if self.focus == 1 && self.subview == 0 => self.form(
                            "Create local branch",
                            FormAction::Branch(None),
                            vec![("Name", String::new())],
                        ),
                        KeyCode::Char('n') if self.focus == 0 && self.files_view == 1 => self.form(
                            "Create worktree (existing or new branch)",
                            FormAction::Worktree,
                            vec![
                                ("Branch", String::new()),
                                (
                                    "Path",
                                    self.root
                                        .parent()
                                        .unwrap_or(&self.root)
                                        .join("review")
                                        .display()
                                        .to_string(),
                                ),
                            ],
                        ),
                        KeyCode::Char('a' | 'p' | 'd') if self.focus == 3 => {
                            if let Some(stash) = self
                                .selected_row()
                                .and_then(|row| self.stash_for_row(&row))
                                .cloned()
                            {
                                match key.code {
                                    KeyCode::Char('a') => {
                                        let result = self.review_stash_apply(stash);
                                        self.report(result);
                                    }
                                    KeyCode::Char('p') => self.confirm_stash("pop", &stash),
                                    _ => self.confirm_stash("drop", &stash),
                                }
                            }
                        }
                        KeyCode::Char('P') => {
                            let result = self.push_form();
                            self.report(result);
                        }
                        KeyCode::Char(code @ ('d' | 'D'))
                            if self.focus == 0 && self.files_view == 0 =>
                        {
                            let result = self.discard_files_form(code == 'D');
                            self.report(result);
                        }
                        KeyCode::Char('d' | 'D') => {
                            self.notice = "Discard works on Changes rows, or on an unstaged hunk or diff-line range in the reader".into();
                        }
                        KeyCode::Char('r') if !self.busy => {
                            self.notice.clear();
                            let result = self.refresh();
                            self.report(result);
                        }
                        KeyCode::Enter
                            if self.focus == 0
                                && self.files_view == 0
                                && self.changes_collapsed =>
                        {
                            self.changes_collapsed = false;
                            self.load_preview();
                        }
                        KeyCode::Enter => {
                            if let Some(row) = self.selected_row() {
                                if row.directory {
                                    self.finish_file_range();
                                    if self.filters[0].active() {
                                        self.notice = "Matching paths stay expanded; Esc clears the filter before folding".into();
                                    } else if !self.collapsed.remove(&row.value) {
                                        self.collapsed.insert(row.value);
                                    }
                                } else if self.last_list == 0 && self.files_view != 0 {
                                    return self.open_sidebar_repository(row);
                                } else if self.last_list == 0 {
                                    if self.snapshot.as_ref().is_some_and(|snapshot| {
                                        snapshot.entries.iter().any(|entry| {
                                            entry.relative_path == row.value
                                                && entry.status == GitFileStatus::Conflicted
                                        })
                                    }) {
                                        let result = self.conflict_form(row.value, "ours");
                                        self.report(result);
                                    } else if self.tutor.is_some() {
                                        self.focus = 4;
                                    } else {
                                        return ScreenOutcome::OpenFile(self.root.join(row.value));
                                    }
                                } else if self.last_list == 2 {
                                    self.commit_open = true;
                                    self.focus = 0;
                                } else if self.last_list == 1
                                    && self.subview == 2
                                    && self.remote_branch(&row)
                                {
                                    self.form(
                                        &format!(
                                            "Create a local branch tracking {}?",
                                            row.value.display()
                                        ),
                                        FormAction::SwitchBranch(Box::new(ops::Checkout::branch(
                                            row.value.into_os_string(),
                                            true,
                                        ))),
                                        Vec::new(),
                                    );
                                } else if self.last_list == 1 && self.subview == 0 {
                                    let result = self.switch_local_branch(ops::Checkout::branch(
                                        row.value.into_os_string(),
                                        false,
                                    ));
                                    self.report(result);
                                } else {
                                    self.focus = 4
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if self.focus == 0 && self.last_list == 2 && self.commit.is_some() {
                    self.commit_open = true;
                }
                if self.focus < 4 && !self.commit_open {
                    self.last_list = self.focus;
                    self.clamp();
                }
                if self.focus != 0 {
                    self.finish_file_range();
                }
                if self.last_list != 0 {
                    self.clear_file_selection();
                }
                if previous != (self.last_list, self.subview, self.selected, self.staged) {
                    self.select_history();
                    self.load_preview();
                }
            }
            _ => {}
        }
        ScreenOutcome::Continue
    }
    fn focus_toward(&mut self, direction: SpatialDirection) -> bool {
        use SpatialDirection::{Down, Left, Right, Up};

        // Narrow mode shows a full Stashes pane, even when there are no stashes yet.
        let stashes_collapsed = self.rail_sizing.is_some_and(|(_, empty)| empty)
            && matches!(
                self.layout_mode,
                shell::layout::Mode::Wide | shell::layout::Mode::Medium
            );
        let next = match (self.focus, direction) {
            (4, Left) => self.last_list,
            (0..=3, Right) => 4,
            (0..=2, Down) if self.focus != 2 || !stashes_collapsed => self.focus + 1,
            (1..=3, Up) => self.focus - 1,
            _ => return false,
        };
        if direction == Up {
            let slot = self.slot(next);
            self.selected[slot] = self.rows(next).len().saturating_sub(1);
        }
        self.focus = next;
        true
    }

    /// Whether the pane consumed the movement. Vertical reader navigation stays local.
    fn move_selection(&mut self, delta: isize) -> bool {
        if self.focus == 4 {
            self.move_preview(delta);
            return true;
        }
        let slot = self.slot(self.focus);
        let before = self.selected[slot];
        let row_count = self.rows(self.focus).len();
        self.selected[slot] = before
            .saturating_add_signed(delta)
            .min(row_count.saturating_sub(1));
        if self.focus == 0 && self.file_selection_context() {
            self.extend_file_range();
            if self.file_selection.active() || !self.file_selection.marked.is_empty() {
                return true;
            }
        }
        if self.focus == 2 && self.history_view == 0 {
            self.more_history(delta == isize::MAX);
            if delta > 0 && row_count != 0 && self.history_loading {
                return true;
            }
        }
        row_count != 0 && self.selected[slot] != before
    }
    /// History reads `HISTORY_PAGE` commits, then four times as many each time the cursor
    /// comes within a third of a page of the end, and the whole log on `End`. Each read
    /// starts over from the tip (Git's walk with a commit-graph is cheap; the parse is ours).
    fn more_history(&mut self, to_end: bool) {
        if !self.history_more
            || self.history_limit == usize::MAX
            || self.history_target != self.history_requested
        {
            return;
        }
        if !to_end
            && (self.history_loading || self.selected[5] + HISTORY_PAGE / 3 < self.history.len())
        {
            return;
        }
        self.history_limit = if to_end {
            usize::MAX
        } else {
            self.history_limit.saturating_mul(4)
        };
        self.history_to_end = to_end;
        let result = self.reload_history();
        self.report(result);
    }
    fn cancel_form(&mut self) -> Result<(), String> {
        if self.reflog_submitting {
            return Ok(());
        }
        if let Some(form) = &self.form {
            match form.action {
                FormAction::ActionMessage {
                    checking_removal: true,
                    ..
                } => {
                    if !self.branches.cancel_removal_check() && self.branches.removing_worktree() {
                        self.show_removing_worktree();
                        return Ok(());
                    }
                }
                FormAction::RemovingWorktree => return Ok(()),
                FormAction::Github(github::Action::ConfirmPullRequest(_)) => {
                    self.form = self.github.activate(github::Action::CreatePullRequest)?;
                    return Ok(());
                }
                FormAction::Rewrite(_) => {
                    self.rewrite_diagnostic = None;
                    self.notice.clear();
                }
                _ => {}
            }
        }
        self.save_form_draft();
        self.form = None;
        Ok(())
    }

    fn save_form_draft(&mut self) {
        if self.modal
            && let Some(form) = &self.form
            && matches!(form.action, FormAction::Commit)
            && form.fields.len() >= 2
        {
            let (subject, body) = (&form.fields[0].input.input, &form.fields[1].input.input);
            self.commit_draft =
                (!subject.is_empty() || !body.is_empty()).then(|| (subject.clone(), body.clone()));
        }
        if let Some(form) = &self.form
            && let FormAction::Github(action) = &form.action
            && !matches!(
                action,
                github::Action::ConfirmPullRequest(_) | github::Action::ReplaceLog { .. }
            )
        {
            let values = if matches!(action, github::Action::CreatePullRequest) {
                self.github.pr_values(&form.fields)
            } else {
                form.fields
                    .iter()
                    .map(|field| field.input.input.clone())
                    .collect()
            };
            self.github.save_draft(action, values);
        }
    }
    /// A key for the forge tabs; `open:<path>` from Actions opens a file named in a log.
    fn github_key(&mut self, key: &KeyEvent) -> ScreenOutcome {
        self.notice.clear();
        let result = self.github.event(key, self.write_refusal.as_deref());
        self.page = self.github.current_page();
        if let Some(direction) = self.github.focus_exit.take() {
            return ScreenOutcome::Focus(direction);
        }
        if let Some(text) = self.github.copied.take() {
            return ScreenOutcome::Copy(text);
        }
        match result {
            Ok(Some(form)) => self.form = Some(form),
            Ok(None) => {}
            Err(error) if error == "close" && !self.busy() => {
                // In a forge lesson `q` leaves the tutor, as it does on the Git page.
                if self.tutor.is_some() {
                    let result = self.stop_tutor();
                    self.report(result);
                    return ScreenOutcome::Continue;
                }
                return ScreenOutcome::Close;
            }
            Err(error) if error.starts_with("open:") && self.tutor.is_some() => {
                self.notice = tutor::editor_notice(&error["open:".len()..], 1);
            }
            Err(error) if error.starts_with("open:") => {
                return ScreenOutcome::OpenFile(PathBuf::from(&error["open:".len()..]));
            }
            // `open-at:LINE:PATH`: a reader line, PATH relative to the repository.
            Err(error) if error.starts_with("open-at:") => {
                if let Some((line, path)) = error["open-at:".len()..].split_once(':')
                    && let Ok(line) = line.parse::<usize>()
                {
                    if self.tutor.is_some() {
                        self.notice = tutor::editor_notice(path, line.max(1));
                        return ScreenOutcome::Continue;
                    }
                    return ScreenOutcome::OpenFileAt(self.root.join(path), line.max(1));
                }
                self.notice = error;
            }
            Err(error) => self.notice = error,
        }
        ScreenOutcome::Continue
    }
    pub fn frame(&mut self, width: u16, height: u16) -> Frame {
        let forge_tutor = self
            .tutor
            .as_ref()
            .filter(|tutor| self.page != 0 && tutor.forge_pages());
        let banner = forge_tutor.and_then(|tutor| tutor.banner(height));
        let forge_tutor = forge_tutor.is_some();
        let content_height = if banner.is_some() {
            height - tutor::BANNER_ROWS
        } else {
            height
        };
        self.layout_mode = shell::layout::mode(width, content_height);
        self.input_suspended = self.layout_mode == shell::layout::Mode::TooSmall;
        self.restore_rewrite_diagnostic();
        // A modal screen's footers leave the mode chip its columns (`modal.rs`).
        shell::chrome::set_footer_inset(self.mode_chip_width(width));
        let mut frame = if self.page == 0 {
            shell::frame(self, width, height)
        } else {
            let inner = if self.input_suspended && forge_tutor {
                shell::size_warning(
                    width,
                    content_height,
                    &format!(
                        "The Forge tutor needs {}×{}.",
                        shell::layout::MIN_WIDTH,
                        shell::layout::MIN_HEIGHT + tutor::BANNER_ROWS
                    ),
                )
            } else {
                github::frame(self, width, content_height)
            };
            if let Some(mut banner) = banner {
                // A forge lesson keeps its banner above the footer, as on the Git page.
                banner.instruction = tutor::keyed(&banner.instruction, self.github.key_table());
                tutor::with_banner(inner, banner, width, height)
            } else {
                inner
            }
        };
        if self.page != 0
            && self.form.is_none()
            && !self.help
            && !self.input_suspended
            && (self.file_open_wait_shown || self.notice == "Couldn't open the file")
        {
            let (text, severity) = if self.file_open_wait_shown {
                ("Opening file…", FooterSeverity::Info)
            } else {
                (self.notice.as_str(), FooterSeverity::Error)
            };
            shell::paint_file_open(&mut frame, text, severity);
        }
        if self.message_scroll.is_some() {
            commit::message(&mut frame, self, width, height);
        }
        if self.help && self.page <= 3 {
            shell::help::paint(self, &mut frame, width, height);
        } else if self.help {
            render::help(
                &mut frame,
                width,
                height,
                if self.commit_open {
                    4
                } else if self.page == 0 && self.focus == 2 && self.history_view == 1 {
                    5
                } else if self.page == 0 && self.focus == 1 && self.subview == 0 {
                    6
                } else if self.page == 0 && self.focus == 1 && self.subview == 3 {
                    7
                } else {
                    self.page
                },
            );
        }
        shell::chrome::set_footer_inset(0);
        // The forge pages say a pressed leader's chords in their footer lane (`Space …  e
        // sidebar · Esc cancel`); a box over the panes there only repeated it and drew over
        // their borders. The Git page keeps the which-key box.
        if !matches!(self.page, 1..=4) {
            self.paint_leader_hints(&mut frame);
        }
        self.paint_mode_chip(&mut frame);
        frame
    }

    pub fn window_frame(
        &mut self,
        width: u16,
        height: u16,
        config: &crate::config::GitWindowConfig,
    ) -> (crate::windows::WindowRect, Frame) {
        let (w, h) = if config.placement == crate::config::GitPlacement::Fullscreen {
            (width, height)
        } else {
            (
                ((u32::from(width) * u32::from(config.width_percent) / 100) as u16)
                    .max(shell::layout::MIN_WIDTH)
                    .min(width),
                ((u32::from(height) * u32::from(config.height_percent) / 100) as u16)
                    .max(shell::layout::MIN_HEIGHT)
                    .min(height),
            )
        };
        (
            crate::windows::WindowRect {
                x: (width - w) / 2,
                y: (height - h) / 2,
                width: w,
                height: h,
            },
            self.frame(w, h),
        )
    }

    /// Place the shared surface over the host's frame without hiding the editor around it.
    /// A float's surroundings recede, as behind a sheet: the editor keeps its text in the
    /// border colour, so its status line never reads as a second live footer.
    pub fn compose(background: &mut Frame, rect: crate::windows::WindowRect, foreground: &Frame) {
        let whole =
            shell::layout::Rect::new(0, 0, background.grid.width(), background.grid.height());
        let keep = shell::layout::Rect::new(rect.x, rect.y, rect.width, rect.height);
        if keep != whole {
            shell::chrome::scrim_within(&mut background.grid, keep, whole);
        }
        for y in 0..rect.height {
            for x in 0..rect.width {
                if let Some(cell) = foreground.grid.get(x, y)
                    && !cell.continuation
                {
                    background
                        .grid
                        .set_cell(rect.x + x, rect.y + y, &cell.symbol, cell.style);
                }
            }
        }
        background.cursor = foreground
            .cursor
            .map(|(x, y, style)| (rect.x + x, rect.y + y, style));
    }
}

/// The option of a closed choice that typed or pasted letters name: the one they spell out
/// (ignoring ASCII case), else the first they begin.
/// libgit2 writes Windows paths with `/`; the screen joins and shows native ones, so a
/// default like the review worktree's reads `D:\work\review`, not `D:/work\review`.
fn native_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        path.to_str().map_or_else(
            || path.to_path_buf(),
            |text| PathBuf::from(text.replace('/', "\\")),
        )
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

fn pick_choice<'a>(choices: &'a [String], typed: &str) -> Option<&'a String> {
    if typed.is_empty() {
        return None;
    }
    choices
        .iter()
        .find(|choice| choice.eq_ignore_ascii_case(typed))
        .or_else(|| {
            choices.iter().find(|choice| {
                choice
                    .get(..typed.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(typed))
            })
        })
}

#[cfg(test)]
mod context_tests {
    use super::*;

    #[test]
    fn prepared_ref_context_uses_exact_namespace_actual_head_and_rejects_a_moved_tip() {
        let directory = tempfile::tempdir().unwrap();
        let repository = git2::Repository::init(directory.path()).unwrap();
        let signature = git2::Signature::now("Ref context", "context@example.invalid").unwrap();
        let tree_id = repository.treebuilder(None).unwrap().write().unwrap();
        let tree = repository.find_tree(tree_id).unwrap();
        let tip = repository
            .commit(
                Some("refs/heads/main"),
                &signature,
                &signature,
                "Visible subject",
                &tree,
                &[],
            )
            .unwrap();
        repository.set_head("refs/heads/main").unwrap();
        let selected = "refs/heads/feature/commas,(punctuation)";
        repository
            .reference(selected, tip, false, "selected")
            .unwrap();
        let parent = repository.find_commit(tip).unwrap();
        let other = repository
            .commit(None, &signature, &signature, "Other", &tree, &[&parent])
            .unwrap();
        repository
            .reference(
                "refs/tags/feature/commas,(punctuation)",
                other,
                false,
                "collision",
            )
            .unwrap();
        let shared = RefPreviewContext::capture(&repository, selected, tip).unwrap();
        assert_eq!(shared.selected, "feature/commas,(punctuation)");
        assert_eq!(shared.current.as_deref(), Some("main"));
        assert!(shared.head_at_tip && !shared.selected_is_current);
        assert_eq!(shared.tip, tip);
        repository
            .reference(selected, other, true, "external move")
            .unwrap();
        assert!(RefPreviewContext::capture(&repository, selected, tip).is_none());
        let unshared = RefPreviewContext::capture(&repository, selected, other).unwrap();
        assert!(!unshared.head_at_tip && !unshared.selected_is_current);
        repository.set_head_detached(other).unwrap();
        let detached = RefPreviewContext::capture(&repository, selected, other).unwrap();
        assert!(
            detached.current.is_none() && detached.head_at_tip && !detached.selected_is_current
        );
        repository.set_head(selected).unwrap();
        let current = RefPreviewContext::capture(&repository, selected, other).unwrap();
        assert!(current.selected_is_current && current.head_at_tip);
    }

    #[test]
    fn status_motions_share_focus_at_pane_edges() {
        let directory = tempfile::tempdir().unwrap();
        git2::Repository::init(directory.path()).unwrap();
        let mut screen = GitScreen::open(directory.path()).unwrap();
        let folder = PathBuf::from("src");
        screen.seed_rows(
            0,
            vec![
                Row {
                    directory: true,
                    ..Row::plain("src".into(), folder.clone())
                },
                Row::plain("main.rs".into(), folder.join("main.rs")),
            ],
        );
        let press = |screen: &mut GitScreen, key: &str| {
            screen.event(UiEvent::Key {
                key: key.parse().unwrap(),
                kind: KeyInputKind::Press,
            })
        };

        press(&mut screen, "j");
        assert_eq!((screen.focus, screen.selected[0]), (0, 1));
        press(&mut screen, "j");
        assert_eq!(screen.focus, 1);

        press(&mut screen, "ctrl-l");
        assert_eq!(
            press(&mut screen, "ctrl-j"),
            ScreenOutcome::Focus(SpatialDirection::Down)
        );
        press(&mut screen, "h");
        assert_eq!(screen.focus, 1);

        // Up from an empty Branches pane lands at the end of Changes, not its old row.
        screen.selected[0] = 0;
        press(&mut screen, "k");
        assert_eq!((screen.focus, screen.selected[0]), (0, 1));
        press(&mut screen, "k");
        press(&mut screen, "h");
        assert!(screen.collapsed.contains(&folder));
        assert_eq!(screen.focus, 0);
    }

    fn press_status_key(screen: &mut GitScreen, key: &str) -> ScreenOutcome {
        screen.event(UiEvent::Key {
            key: key.parse().unwrap(),
            kind: KeyInputKind::Press,
        })
    }

    #[test]
    fn changes_boundary_preserves_visual_range_and_finished_marks() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git2::Repository::init(root).unwrap();
        for file in ["a.txt", "b.txt"] {
            std::fs::write(root.join(file), "change\n").unwrap();
        }
        let mut screen = GitScreen::open(root).unwrap();
        let snapshot = crate::status::read_status(
            GitStatusRequestId(1),
            &GitStatusPolicy {
                root: root.into(),
                root_revision: 1,
                maximum_files: 100,
                maximum_path_bytes: 4096,
                deadline: Duration::from_secs(10),
            },
            &[],
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        screen.install_status(snapshot, None);

        for key in ["V", "j", "j"] {
            press_status_key(&mut screen, key);
        }
        let expected = BTreeSet::from([PathBuf::from("a.txt"), PathBuf::from("b.txt")]);
        assert_eq!((screen.focus, screen.selected[0]), (0, 1));
        assert!(screen.file_selection.active());
        assert_eq!(screen.file_selection.marked, expected);

        for key in ["V", "k", "k"] {
            assert_eq!(press_status_key(&mut screen, key), ScreenOutcome::Continue);
        }
        assert_eq!((screen.focus, screen.selected[0]), (0, 0));
        assert!(!screen.file_selection.active());
        assert_eq!(screen.file_selection.marked, expected);
    }

    #[test]
    fn the_first_rail_keeps_its_boundaries_when_stashes_load() {
        let directory = tempfile::tempdir().unwrap();
        git2::Repository::init(directory.path()).unwrap();
        let mut screen = GitScreen::open(directory.path()).unwrap();
        let stash_top = |screen: &mut GitScreen| {
            let frame = screen.frame(190, 100);
            (0..100)
                .find(|&y| frame.grid.row_text(y).contains("Stashes"))
                .unwrap()
        };
        // At this height the unknown stash list has more than the three rows an empty
        // stash list would otherwise get.
        let before = stash_top(&mut screen);
        screen.stashes = Some(Vec::new());
        assert_eq!(stash_top(&mut screen), before);
    }

    #[test]
    fn commit_file_focus_prefers_the_local_rail_and_keeps_the_view_at_an_outer_edge() {
        let directory = tempfile::tempdir().unwrap();
        git2::Repository::init(directory.path()).unwrap();
        let mut screen = GitScreen::open(directory.path()).unwrap();
        screen.frame(120, 36);
        let newest = "1".repeat(40);
        let older = "2".repeat(40);
        let (history, info) = shell::parse_history(&format!(
            "{newest}\t{older}\tAuthor\t2026-01-02\t\tNewest\n{older}\t\tAuthor\t2026-01-01\t\tOlder"
        ));
        screen.set_history(history, info);
        press_status_key(&mut screen, "4");
        press_status_key(&mut screen, "j");
        screen.commit = commit::Commit::parse(
            &format!("{older}\0Author\u{0}2026-01-01\0\0Older\0\n1\t0\ta.txt\0"),
            None,
        );
        press_status_key(&mut screen, "enter");
        assert!(screen.commit_open);
        assert_eq!(screen.focus, 0);

        assert_eq!(
            press_status_key(&mut screen, "ctrl-k"),
            ScreenOutcome::Focus(SpatialDirection::Up)
        );
        assert!(screen.commit_open);
        press_status_key(&mut screen, "esc");
        assert!(!screen.commit_open);
        assert_eq!(
            (screen.focus, screen.last_list, screen.selected[5]),
            (2, 2, 1)
        );
        assert_eq!(screen.selected_row().unwrap().value, PathBuf::from(older));

        press_status_key(&mut screen, "enter");
        assert!(screen.commit_open);
        assert_eq!(
            press_status_key(&mut screen, "ctrl-j"),
            ScreenOutcome::Continue
        );
        assert_eq!((screen.focus, screen.last_list), (1, 1));
        assert!(!screen.commit_open);
    }

    #[test]
    fn status_edges_respect_paging_layout_and_key_modifiers() {
        let directory = tempfile::tempdir().unwrap();
        git2::Repository::init(directory.path()).unwrap();
        let mut screen = GitScreen::open(directory.path()).unwrap();
        screen.window_frame(100, 30, &crate::config::GitWindowConfig::default());

        press_status_key(&mut screen, "3");
        assert_eq!(
            press_status_key(&mut screen, "alt-l"),
            ScreenOutcome::Continue
        );
        assert_eq!(screen.focus, 1);
        press_status_key(&mut screen, "ctrl-alt-l");
        assert_eq!(screen.focus, 4);
        press_status_key(&mut screen, "alt-h");
        assert_eq!(screen.focus, 4);

        let (history, info) = shell::parse_history(
            "1111111111111111111111111111111111111111\t\tAuthor\t2026-01-01\t\tCommit",
        );
        screen.set_history(history, info);
        press_status_key(&mut screen, "4");
        screen.history_loading = true;
        assert_eq!(press_status_key(&mut screen, "j"), ScreenOutcome::Continue);
        assert_eq!((screen.focus, screen.selected[5]), (2, 0));

        screen.history_loading = false;
        press_status_key(&mut screen, "ctrl-j");
        assert_eq!(screen.focus, 3);

        // The wider rail collapses Stashes only if the empty result was
        // already known when its layout was first shown.
        assert!(screen.rail_sizing.is_none());
        screen.stashes = Some(Vec::new());
        screen.frame(100, 30);
        press_status_key(&mut screen, "4");
        assert_eq!(
            press_status_key(&mut screen, "ctrl-j"),
            ScreenOutcome::Focus(SpatialDirection::Down)
        );
        assert_eq!(screen.focus, 2);
    }

    fn discard_fixture() -> (tempfile::TempDir, GitScreen) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let repository = git2::Repository::init(root).unwrap();
        let file = Path::new("tracked.txt");
        std::fs::write(root.join(file), "base\n").unwrap();
        let mut index = repository.index().unwrap();
        index.add_path(file).unwrap();
        index.write().unwrap();
        let tree = repository.find_tree(index.write_tree().unwrap()).unwrap();
        let signature = git2::Signature::now("Discard test", "discard@example.invalid").unwrap();
        repository
            .commit(Some("HEAD"), &signature, &signature, "Base", &tree, &[])
            .unwrap();
        std::fs::write(root.join(file), "unstaged edit\n").unwrap();

        let mut screen = GitScreen::open(root).unwrap();
        let snapshot = crate::status::read_status(
            GitStatusRequestId(1),
            &GitStatusPolicy {
                root: root.into(),
                root_revision: 1,
                maximum_files: 100,
                maximum_path_bytes: 4096,
                deadline: Duration::from_secs(10),
            },
            &[],
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        screen.install_status(snapshot, None);
        screen.set_modal(true);
        (directory, screen)
    }

    fn press_confirmation_key(screen: &mut GitScreen, key: &str) -> ScreenOutcome {
        screen.event(UiEvent::Key {
            key: key.parse().unwrap(),
            kind: KeyInputKind::Press,
        })
    }

    #[test]
    fn hidden_discard_ignores_enter_and_ctrl_enter() {
        let (directory, mut screen) = discard_fixture();
        let file = directory.path().join("tracked.txt");
        screen.frame(100, 30);
        press_confirmation_key(&mut screen, "d");
        assert!(matches!(
            screen.form.as_ref().map(|form| &form.action),
            Some(FormAction::DiscardFiles(_))
        ));
        screen.frame(100, 30);

        screen.event(UiEvent::Resize(63, 19));
        press_confirmation_key(&mut screen, "enter");
        screen.frame(63, 19);
        press_confirmation_key(&mut screen, "enter");
        press_confirmation_key(&mut screen, "ctrl-enter");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "unstaged edit\n");
        assert!(screen.form.is_some(), "the hidden sheet must not submit");
        press_confirmation_key(&mut screen, "esc");
        assert!(screen.form.is_none(), "Esc still closes the hidden sheet");
    }

    #[test]
    fn escape_in_a_shrunken_keys_overlay_preserves_the_branch_form() {
        let (_directory, mut screen) = discard_fixture();
        screen.frame(100, 30);
        press_confirmation_key(&mut screen, "3");
        press_confirmation_key(&mut screen, "n");
        for letter in "topic-name".chars() {
            screen.event(UiEvent::Key {
                key: KeyEvent::character(letter),
                kind: KeyInputKind::Press,
            });
        }
        press_confirmation_key(&mut screen, "esc");
        press_confirmation_key(&mut screen, "?");
        assert!(screen.help, "Keys should be open over the form");

        screen.event(UiEvent::Resize(63, 19));
        screen.frame(63, 19);
        assert_eq!(
            press_confirmation_key(&mut screen, "esc"),
            ScreenOutcome::Continue
        );
        assert!(!screen.help, "Esc should close Keys");
        let form = screen.form.as_ref().expect("the branch form should remain");
        assert!(matches!(form.action, FormAction::Branch(None)));
        assert_eq!(form.fields[0].input.input, "topic-name");
    }

    #[test]
    fn escape_in_a_shrunken_diff_reader_returns_to_the_list() {
        let (_directory, mut screen) = discard_fixture();
        screen.frame(100, 30);
        screen.commit_draft = Some(("Keep this subject".into(), String::new()));
        press_confirmation_key(&mut screen, "0");
        assert_eq!(screen.focus, 4);

        screen.event(UiEvent::Resize(63, 19));
        screen.frame(63, 19);
        assert_eq!(
            press_confirmation_key(&mut screen, "esc"),
            ScreenOutcome::Continue
        );
        assert_eq!(screen.focus, 0);
        assert_eq!(
            screen
                .commit_draft
                .as_ref()
                .map(|(subject, _)| subject.as_str()),
            Some("Keep this subject")
        );
    }

    #[test]
    fn ctrl_enter_on_discard_cancel_leaves_the_file_unchanged() {
        let (directory, mut screen) = discard_fixture();
        screen.frame(100, 30);
        press_confirmation_key(&mut screen, "d");
        press_confirmation_key(&mut screen, "tab");
        assert!(screen.form.as_ref().is_some_and(Form::cancel_focused));
        screen.frame(100, 30);

        press_confirmation_key(&mut screen, "ctrl-enter");
        assert!(screen.form.is_none(), "Cancel must close the sheet");
        assert_eq!(
            std::fs::read_to_string(directory.path().join("tracked.txt")).unwrap(),
            "unstaged edit\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rebase_skip_with_incomplete_output_closes_the_sheet_and_warns() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let command = |args: &[&str]| {
            crate::command::git_output(
                root,
                &args.iter().copied().map(OsString::from).collect::<Vec<_>>(),
                &[],
            )
            .unwrap()
        };
        let git = |args: &[&str]| {
            let output = command(args);
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Rebase test"]);
        git(&["config", "user.email", "rebase@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["config", "core.hooksPath", ".git/hooks"]);
        let commit_file = |path: &str, content: &str, subject: &str| {
            std::fs::write(root.join(path), content).unwrap();
            git(&["add", "--", path]);
            git(&["commit", "-m", subject]);
        };
        commit_file("shared.txt", "base\n", "Base");
        git(&["branch", "upstream"]);
        commit_file("kept.txt", "kept\n", "Keep this commit");
        let original_first = git(&["rev-parse", "HEAD"]);
        commit_file("shared.txt", "main\n", "Conflicting commit");
        let skipped = git(&["rev-parse", "HEAD"]);
        git(&["switch", "upstream"]);
        commit_file("shared.txt", "upstream\n", "Upstream edit");
        let upstream = git(&["rev-parse", "HEAD"]);
        git(&["switch", "main"]);

        let hook = root.join(".git/hooks/post-rewrite");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\nsleep 5 >/dev/null &\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        let started = command(&["-c", "rebase.backend=merge", "rebase", "upstream"]);
        assert!(!started.status.success());
        assert_eq!(git(&["rev-parse", "REBASE_HEAD"]), skipped);
        let rewritten = git(&["rev-parse", "HEAD"]);
        assert_ne!(rewritten, original_first);
        assert_eq!(git(&["rev-parse", "HEAD^"]), upstream);
        assert_eq!(git(&["log", "-1", "--format=%s"]), "Keep this commit");

        let mut screen = GitScreen::open(root).unwrap();
        screen.operation_form(GitOperationAction::Skip).unwrap();
        assert_eq!(
            screen.form.as_ref().unwrap().title,
            "Skip current rebase commit?"
        );
        let result = screen.submit_with_skip(|root| {
            crate::conflict::skip_operation_with_timeout(root, Duration::from_secs(2))
        });
        assert_eq!(git(&["symbolic-ref", "HEAD"]), "refs/heads/main");
        assert_eq!(git(&["rev-parse", "refs/heads/main"]), rewritten);
        assert!(!root.join(".git/rebase-merge").exists());
        result.unwrap();
        assert!(screen.form.is_none());
        assert!(screen.operation_bar.is_none());
        let (message, severity) = screen
            .write_footer
            .as_ref()
            .expect("missing capture warning");
        assert_eq!(message, "Some Git output may be missing (standard error)");
        assert!(matches!(severity, FooterSeverity::Warning));
    }

    fn ignored_switch_git(root: &Path, args: &[&str]) -> String {
        let output = crate::command::git_output(
            root,
            &args.iter().copied().map(OsString::from).collect::<Vec<_>>(),
            &[],
        )
        .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().into()
    }

    fn ignored_switch_fixture(path: &str) -> (tempfile::TempDir, String) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = |args: &[&str]| ignored_switch_git(root, args);
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Checkout test"]);
        git(&["config", "user.email", "checkout@example.invalid"]);
        std::fs::write(root.join(".gitignore"), "*.env\n").unwrap();
        git(&["add", ".gitignore"]);
        git(&["commit", "-m", "Base"]);
        git(&["branch", "same-tree"]);
        git(&["switch", "-c", "topic"]);
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "tracked on topic\n").unwrap();
        std::fs::write(root.join("ordinary.txt"), "tracked on topic\n").unwrap();
        git(&["add", "-f", "--", path, "ordinary.txt"]);
        git(&["commit", "-m", "Track local paths"]);
        let topic = git(&["rev-parse", "HEAD"]);
        git(&["tag", "same-tree"]);
        git(&["switch", "main"]);
        (directory, topic)
    }

    fn drain_ignored_switch(screen: &mut GitScreen) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while screen.busy || screen.refreshing_after_write {
            assert!(std::time::Instant::now() < deadline, "Git did not finish");
            screen.poll();
            std::thread::yield_now();
        }
    }

    fn submit_ignored_switch(screen: &mut GitScreen, target: &str) {
        screen.form(
            &format!("Switch to {target}?"),
            FormAction::SwitchBranch(Box::new(ops::Checkout::branch(target.into(), false))),
            Vec::new(),
        );
        screen.submit().unwrap();
        drain_ignored_switch(screen);
    }

    #[test]
    fn collision_free_switch_uses_native_branch_lookup_with_split_index() {
        let (directory, _) = ignored_switch_fixture(".env");
        let root = directory.path();
        std::fs::write(root.join(".env"), "local only\n").unwrap();
        ignored_switch_git(root, &["update-index", "--split-index"]);
        let mut screen = GitScreen::open(root).unwrap();
        submit_ignored_switch(&mut screen, "same-tree");
        assert!(screen.form.is_none(), "{}", screen.notice);
        assert_eq!(
            ignored_switch_git(root, &["branch", "--show-current"]),
            "same-tree"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".env")).unwrap(),
            "local only\n"
        );
    }

    #[test]
    fn switching_renders_the_full_ignored_path_and_preserves_it_until_confirmed() {
        let path = "config/environments/customer-facing/production/overrides/service-a/local.env";
        let (directory, _) = ignored_switch_fixture(path);
        let root = directory.path();
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "local only\n").unwrap();
        let mut screen = GitScreen::open(root).unwrap();
        submit_ignored_switch(&mut screen, "topic");
        assert!(screen.form.as_ref().is_some_and(Form::cancel_focused));
        let frame = screen.frame(100, 30);
        let rows: Vec<_> = (0..frame.grid.height())
            .map(|row| frame.grid.row_text(row))
            .collect();
        let first = rows
            .iter()
            .position(|row| row.contains("config/environments/"))
            .unwrap();
        let start = rows[first].find("config/environments/").unwrap();
        // Text to the left of the sheet can take a different number of UTF-8
        // bytes on each row. Read the continuation at the same grid column.
        let column = u16::try_from(frame.grid.display_width(&rows[first][..start])).unwrap();
        let head = rows[first][start..].split_whitespace().next().unwrap();
        let tail: String = (column..frame.grid.width())
            .map(|x| {
                frame
                    .grid
                    .get(x, (first + 1) as u16)
                    .unwrap()
                    .symbol
                    .as_str()
            })
            .take_while(|symbol| *symbol != " ")
            .collect();
        assert_eq!(format!("{head}{tail}"), path);
        assert!(rows.iter().any(|row| row.contains("Switching to topic")));
        assert!(rows.iter().any(|row| row.contains("Replace and switch")
            && row.contains("Cancel")
            && row.contains("Enter")));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "local only\n");

        press_confirmation_key(&mut screen, "tab");
        screen.frame(100, 30);
        press_confirmation_key(&mut screen, "enter");
        drain_ignored_switch(&mut screen);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "tracked on topic\n",
            "{}",
            screen.notice
        );
        assert_eq!(
            ignored_switch_git(root, &["show", &format!("stash@{{0}}^3:{path}")]),
            "local only"
        );
    }

    #[test]
    fn ignored_file_is_restored_when_the_replacement_switch_still_fails() {
        let (directory, _) = ignored_switch_fixture(".env");
        let root = directory.path();
        std::fs::write(root.join(".env"), "local only\n").unwrap();
        std::fs::write(root.join("ordinary.txt"), "also local\n").unwrap();
        let mut screen = GitScreen::open(root).unwrap();
        submit_ignored_switch(&mut screen, "topic");
        assert!(matches!(
            screen.form.as_ref().map(|form| &form.action),
            Some(FormAction::OverwriteIgnored { .. })
        ));
        screen.frame(100, 30);
        press_confirmation_key(&mut screen, "tab");
        screen.frame(100, 30);
        press_confirmation_key(&mut screen, "enter");
        drain_ignored_switch(&mut screen);

        assert!(screen.notice.contains("ordinary.txt"), "{}", screen.notice);
        assert_eq!(
            ignored_switch_git(root, &["branch", "--show-current"]),
            "main"
        );
        assert_eq!(
            ignored_switch_git(root, &["show", "stash@{0}^3:.env"]),
            "local only"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".env")).unwrap(),
            "local only\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("ordinary.txt")).unwrap(),
            "also local\n"
        );
    }

    #[cfg(unix)]
    fn install_test_post_checkout(root: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let hooks = root.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("post-checkout");
        std::fs::write(&hook, script).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        ignored_switch_git(root, &["config", "core.hooksPath", hooks.to_str().unwrap()]);
    }

    #[cfg(unix)]
    #[test]
    fn protected_checkout_times_out_a_hung_post_checkout_hook() {
        let (directory, _) = ignored_switch_fixture(".env");
        let root = directory.path();
        install_test_post_checkout(root, "#!/bin/sh\nexec sleep 60\n");
        let mut screen = GitScreen::open(root).unwrap();
        screen
            .submit_checkout(
                ops::Checkout::branch("topic".into(), false).with_timeout(Duration::from_secs(2)),
            )
            .unwrap();
        drain_ignored_switch(&mut screen);
        assert_eq!(screen.notice, "Git took too long");
        // Git updates HEAD before running the hook. The worker must still report its timeout.
        assert_eq!(
            ignored_switch_git(root, &["branch", "--show-current"]),
            "topic"
        );
    }

    #[cfg(unix)]
    #[test]
    fn switch_failure_shows_the_stash_and_git_reason_in_a_wrapped_sheet() {
        let (directory, _) = ignored_switch_fixture(".env");
        let root = directory.path();
        let file = root.join(".env");
        std::fs::write(&file, "local only\n").unwrap();
        install_test_post_checkout(
            root,
            "#!/bin/sh\necho 'The post-checkout hook refused to complete because the local setup is incomplete' >&2\nexit 1\n",
        );
        let mut screen = GitScreen::open(root).unwrap();
        submit_ignored_switch(&mut screen, "topic");
        assert!(screen.form.as_ref().is_some_and(Form::cancel_focused));
        screen.frame(100, 30);
        press_confirmation_key(&mut screen, "tab");
        screen.frame(100, 30);
        press_confirmation_key(&mut screen, "enter");
        drain_ignored_switch(&mut screen);
        assert!(matches!(
            &screen.form.as_ref().unwrap().action,
            FormAction::ActionMessage { .. }
        ));
        let frame = screen.frame(100, 30);
        let rows: Vec<_> = (0..frame.grid.height())
            .map(|row| frame.grid.row_text(row))
            .collect();
        assert!(
            rows.iter().any(|row| row.contains("Stash: stash@{0}.")),
            "{rows:?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("local setup is incomplete")),
            "{rows:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "tracked on topic\n"
        );
        assert_eq!(
            ignored_switch_git(root, &["show", "stash@{0}^3:.env"]),
            "local only"
        );
    }

    #[test]
    fn detached_checkout_names_the_ignored_collision_and_can_be_cancelled() {
        let (directory, topic) = ignored_switch_fixture(".env");
        let root = directory.path();
        std::fs::write(root.join(".env"), "local only\n").unwrap();
        let mut screen = GitScreen::open(root).unwrap();
        screen.form(
            "Detach HEAD?",
            FormAction::CheckoutDetached(topic),
            Vec::new(),
        );
        screen.submit().unwrap();
        drain_ignored_switch(&mut screen);
        let form = screen
            .form
            .as_ref()
            .expect("ignored collision confirmation");
        assert!(matches!(&form.action, FormAction::OverwriteIgnored { .. }));
        assert!(form.cancel_focused());
        let frame = screen.frame(100, 30);
        assert!((0..frame.grid.height()).any(|row| frame.grid.row_text(row).contains(".env")));
        press_confirmation_key(&mut screen, "enter");
        assert!(screen.form.is_none());
        assert_eq!(
            ignored_switch_git(root, &["branch", "--show-current"]),
            "main"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".env")).unwrap(),
            "local only\n"
        );
    }

    #[test]
    fn standalone_clean_and_missing_worktrees_have_distinct_confirmations() {
        let (directory, _) = ignored_switch_fixture(".env");
        let root = directory.path();
        let outside = tempfile::tempdir().unwrap();
        let clean = outside.path().join("clean");
        let missing = outside.path().join("missing");
        for path in [&clean, &missing] {
            ignored_switch_git(
                root,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    path.to_str().unwrap(),
                    "HEAD",
                ],
            );
        }
        std::fs::remove_dir_all(&missing).unwrap();
        let mut screen = GitScreen::open(root).unwrap();
        let repo = git2::Repository::open(root).unwrap();
        for (path, title) in [
            (&clean, "Remove clean, unlocked worktree"),
            (&missing, "Forget missing worktree"),
        ] {
            screen.files_view = 1;
            screen.focus = 0;
            screen.last_list = 0;
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while screen.refs_loading {
                assert!(std::time::Instant::now() < deadline);
                screen.poll();
                std::thread::yield_now();
            }
            let path = crate::files::canonicalize(outside.path())
                .unwrap()
                .join(path.file_name().unwrap());
            let slot = screen.slot(0);
            screen.selected[slot] = screen
                .worktree_rows()
                .iter()
                .position(|row| row.value == path)
                .unwrap();
            screen.remove_sidebar_worktree();
            drain_ignored_switch(&mut screen);
            assert!(screen.form.as_ref().unwrap().title.starts_with(title));
            screen.frame(100, 30);
            press_confirmation_key(&mut screen, "enter");
            drain_ignored_switch(&mut screen);
            assert!(!path.exists());
            assert!(
                repo.find_worktree(path.file_name().unwrap().to_str().unwrap())
                    .is_err()
            );
        }
    }

    #[test]
    fn escape_after_the_removal_check_keeps_the_progress_open() {
        let (directory, _) = ignored_switch_fixture(".env");
        let root = directory.path();
        let outside = tempfile::tempdir().unwrap();
        let linked = outside.path().join("side");
        ignored_switch_git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().unwrap(),
                "HEAD",
            ],
        );
        let mut screen = GitScreen::open(root).unwrap();
        let (deleting, resume) = screen
            .branches
            .start_paused_removal(
                GitBranchRequest::RemoveWorktree {
                    repository: root.to_path_buf(),
                    target: crate::GitWorktreeTarget::capture(root, "side").unwrap(),
                    reviewed: None,
                    deadline: GitBranchRequest::REMOVAL_STATUS_TIMEOUT,
                },
                crate::branches::RemovalCheckpoint::BeforeDelete,
            )
            .unwrap();
        screen.start_removal_check();
        assert!(
            screen.form.is_none(),
            "a pending check does not replace the current pane"
        );
        screen.show_removal_check();
        deleting.recv_timeout(Duration::from_secs(20)).unwrap();

        // Deliver Esc even if the UI has not polled the phase transition yet.
        screen.form_key(&KeyEvent::plain(KeyCode::Escape)).unwrap();
        assert!(matches!(
            screen.form.as_ref().unwrap().action,
            FormAction::RemovingWorktree
        ));
        let frame = screen.frame(100, 30);
        let rows: Vec<_> = (0..frame.grid.height())
            .map(|row| frame.grid.row_text(row))
            .collect();
        assert!(rows.iter().any(|row| row.contains("Removing worktree…")));
        assert!(
            !rows
                .iter()
                .any(|row| row.contains("Cancel check") || row.contains("cancel check"))
        );
        screen.form_key(&KeyEvent::plain(KeyCode::Escape)).unwrap();
        assert!(screen.form.is_some());

        resume.send(()).unwrap();
        drain_ignored_switch(&mut screen);
        assert!(screen.form.is_none());
        assert!(!linked.exists());
    }

    #[test]
    fn stash_drop_confirmation_refuses_a_replaced_stash() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let mut repository = git2::Repository::init(root).unwrap();
        let signature = git2::Signature::now("Stash test", "stash@example.invalid").unwrap();
        let file = root.join("tracked.txt");
        std::fs::write(&file, "base\n").unwrap();
        let mut index = repository.index().unwrap();
        index.add_path(Path::new("tracked.txt")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        {
            let tree = repository.find_tree(tree_id).unwrap();
            repository
                .commit(Some("HEAD"), &signature, &signature, "Base", &tree, &[])
                .unwrap();
        }
        std::fs::write(&file, "original\n").unwrap();
        let a = repository
            .stash_save(&signature, "QA original A", None)
            .unwrap();

        let mut screen = GitScreen::open(root).unwrap();
        let key = |code| UiEvent::Key {
            key: KeyEvent::plain(code),
            kind: KeyInputKind::Press,
        };
        let wait_for_stashes = |screen: &mut GitScreen, count| {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while screen
                .stashes
                .as_ref()
                .is_none_or(|stashes| stashes.len() != count)
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "Stashes did not reload"
                );
                screen.poll();
                std::thread::yield_now();
            }
        };
        wait_for_stashes(&mut screen, 1);
        screen.event(key(KeyCode::Char('5')));
        screen.event(key(KeyCode::Char('d')));
        let title = screen.form.as_ref().unwrap().title.clone();

        std::fs::write(&file, "newer\n").unwrap();
        let b = repository
            .stash_save(&signature, "QA newer B", None)
            .unwrap();

        screen.event(key(KeyCode::Enter));
        assert!(
            !screen.busy,
            "Confirming started a write against the new stash"
        );
        assert!(screen.form.is_none());
        assert_eq!(
            screen.notice,
            "The stash list changed. Pick the stash again."
        );
        let mut remaining = Vec::new();
        repository
            .stash_foreach(|_, _, id| {
                remaining.push(*id);
                true
            })
            .unwrap();
        assert_eq!(remaining, [b, a]);
        wait_for_stashes(&mut screen, 2);
        assert_eq!(title, "drop stash@{0} \"QA original A\"?");
    }

    #[test]
    fn bulk_stage_respects_the_filter_and_protects_conflicts_and_staged_blobs() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(
                    "GIT_CONFIG_GLOBAL",
                    if cfg!(windows) { "NUL" } else { "/dev/null" },
                )
                .args([
                    "-c",
                    "user.name=Stage test",
                    "-c",
                    "user.email=stage@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap()
        };
        let run = |args: &[&str]| {
            let output = git(args);
            assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
        };
        let write = |name, text: &str| std::fs::write(root.join(name), text).unwrap();
        run(&["init", "-b", "main"]);
        write("edit.txt", "base\n");
        write("conflict.txt", "base\n");
        run(&["add", "edit.txt", "conflict.txt"]);
        run(&["commit", "-m", "Base"]);
        run(&["switch", "-c", "topic"]);
        write("conflict.txt", "topic\n");
        run(&["commit", "-am", "Topic"]);
        run(&["switch", "main"]);
        write("conflict.txt", "main\n");
        run(&["commit", "-am", "Main"]);
        assert!(!git(&["merge", "--no-edit", "topic"]).status.success());
        write("edit.txt", "worktree change\n");
        write("new.txt", "new file\n");

        let press = |screen: &mut GitScreen, code| {
            screen.event(UiEvent::Key {
                key: KeyEvent::plain(code),
                kind: KeyInputKind::Press,
            });
        };
        let wait = |screen: &mut GitScreen| {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while screen.busy || screen.refreshing || screen.refreshing_after_write {
                assert!(std::time::Instant::now() < deadline, "Git did not finish");
                screen.poll();
                std::thread::yield_now();
            }
            assert!(screen.snapshot.is_some());
        };
        let bulk = |screen: &mut GitScreen| press(screen, KeyCode::Char('a'));
        let repo = git2::Repository::open(root).unwrap();
        let indexed = |name| {
            let mut index = repo.index().unwrap();
            index.read(true).unwrap();
            index.get_path(Path::new(name), 0).map(|entry| entry.id)
        };
        let unmerged = || {
            let mut index = repo.index().unwrap();
            index.read(true).unwrap();
            index.get_path(Path::new("conflict.txt"), 2).is_some()
        };
        let original_edit = indexed("edit.txt").unwrap();
        let mut screen = GitScreen::open(root).unwrap();
        wait(&mut screen);

        press(&mut screen, KeyCode::Char('/'));
        screen.event(UiEvent::Paste("absent".into()));
        press(&mut screen, KeyCode::Enter);
        bulk(&mut screen);
        assert!(!screen.busy);
        assert_eq!(screen.notice, "No files match the filter");
        assert_eq!(indexed("edit.txt"), Some(original_edit));
        assert!(indexed("new.txt").is_none());
        assert!(unmerged());

        press(&mut screen, KeyCode::Escape);
        press(&mut screen, KeyCode::Char('/'));
        screen.event(UiEvent::Paste("edit.txt".into()));
        press(&mut screen, KeyCode::Enter);
        bulk(&mut screen);
        wait(&mut screen);
        let staged_edit = indexed("edit.txt").unwrap();
        assert_eq!(
            repo.find_blob(staged_edit).unwrap().content(),
            b"worktree change\n"
        );
        assert!(indexed("new.txt").is_none());
        assert!(unmerged());
        bulk(&mut screen);
        wait(&mut screen);
        assert_eq!(indexed("edit.txt"), Some(original_edit));
        assert!(indexed("new.txt").is_none());
        assert!(unmerged());

        press(&mut screen, KeyCode::Escape);
        bulk(&mut screen);
        wait(&mut screen);
        assert_eq!(
            screen.notice,
            "Staged 2 files. 1 file with conflicts was skipped: resolve it, then stage it on its own."
        );
        assert!(unmerged());

        write("edit.txt", "base\n");
        screen.refresh().unwrap();
        wait(&mut screen);
        bulk(&mut screen);
        wait(&mut screen);
        let form = screen.form.as_ref().unwrap();
        assert_eq!(form.title, "Replace staged changes?");
        assert_eq!(form.selected, form.fields.len() + 1);
        assert_eq!(indexed("edit.txt"), Some(staged_edit));
        press(&mut screen, KeyCode::Enter);
        assert!(screen.form.is_none());
        assert_eq!(indexed("edit.txt"), Some(staged_edit));

        // With the worktree back at HEAD, the staged blob is still the only copy.
        bulk(&mut screen);
        wait(&mut screen);
        assert_eq!(
            screen.form.as_ref().unwrap().title,
            "Replace staged changes?"
        );
        screen.frame(100, 30);
        press_confirmation_key(&mut screen, "ctrl-enter");
        wait(&mut screen);
        assert!(screen.form.is_none());
        assert_eq!(indexed("edit.txt"), Some(staged_edit));

        write("edit.txt", "worktree change\nplus more\n");
        screen.refresh().unwrap();
        wait(&mut screen);
        bulk(&mut screen);
        wait(&mut screen);
        assert!(screen.form.is_none());
        let staged_with_more = indexed("edit.txt").unwrap();
        assert_eq!(
            repo.find_blob(staged_with_more).unwrap().content(),
            b"worktree change\nplus more\n"
        );
        assert!(unmerged());

        // A deleted working copy also needs consent before replacing the staged blob.
        std::fs::remove_file(root.join("edit.txt")).unwrap();
        screen.refresh().unwrap();
        wait(&mut screen);
        bulk(&mut screen);
        wait(&mut screen);
        assert!(screen.form.is_some());
        assert!(indexed("edit.txt").is_some());
        press(&mut screen, KeyCode::Tab);
        press(&mut screen, KeyCode::Enter);
        wait(&mut screen);
        assert!(indexed("edit.txt").is_none());
        assert!(unmerged());
    }

    #[test]
    fn stale_rebase_head_without_an_active_rebase_is_not_replay_context() {
        let directory = tempfile::tempdir().unwrap();
        let repository = git2::Repository::init(directory.path()).unwrap();
        std::fs::write(
            repository.path().join("REBASE_HEAD"),
            format!("{}\n", "a".repeat(40)),
        )
        .unwrap();
        assert!(PausedReplay::capture(&repository).is_none());
    }
}
