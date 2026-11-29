//! GitHub workspace state. GitHub CLI owns authentication; the existing forge worker
//! owns process limits and cancellation. Every response is keyed to its requested item.
mod accounts;
mod actions;
mod checks;
mod conversation;
mod create;
mod disk;
mod drafts;
mod files;
mod find;
mod forms;
mod fresh;
mod inbox;
mod issue;
pub(super) mod keymap;
mod keys;
mod lanes;
mod lines;
mod logs;
pub(super) mod notifications;
pub(super) mod open;
mod paint;
mod pr;
mod prose;
mod pull_request;
mod review_row;
mod row_checks;
mod runs;
mod sections;
mod states;
mod suggestion;
pub(super) mod tutor;
mod views;
mod workflow;
use super::{Field, Form, FormAction, SpatialDirection, control_direction};
use crate::editor::input::{KeyCode, KeyEvent};
use crate::forge::legacy::Shape;
use crate::forge::model::ItemKind;
use crate::forge::request::{Filter, Page, Read, RunFilter, StateFilter, Write};
use crate::forge::transport::{AccountNamespace, HostKey};
use crate::forge::{ForgeReply, ForgeTarget};
pub(super) use actions::Action;
pub(super) use prose::configure_tables;
pub(super) use pull_request::template_chosen;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
enum Key {
    Repository,
    PullRequestDefaults,
    List(usize, String, String),
    Inbox(String, usize, String, String),
    Item(usize, u64),
    /// Pull/merge request timeline; issues have their own number space on GitLab.
    Timeline(u64),
    IssueTimeline(u64),
    Threads(u64),
    Viewed(u64),
    Diff(u64),
    Commit(String),
    Workflows,
    Workflow(u64, String),
    Runs(u64),
    Run(u64, u32),
    /// The visible Gitea/Forgejo list rows' combined status (`row_checks`).
    RowChecks(Vec<u64>),
    Log(u64),
    Notifications,
    Artifacts(u64),
    ArtifactFiles(u64),
    Write,
    WorktreeWrite(u64),
}
impl Key {
    fn timeline(kind: ItemKind, number: u64) -> Self {
        match kind {
            ItemKind::Issue => Self::IssueTimeline(number),
            ItemKind::PullRequest => Self::Timeline(number),
        }
    }
}
struct Reply {
    text: String,
    value: Value,
}
/// What a queued request asks the forge worker for.
#[allow(clippy::large_enum_variant)]
enum Op {
    Read(ForgeTarget, Read),
    Write(ForgeTarget, Write, Option<AccountNamespace>),
}
struct Request {
    key: Key,
    op: Op,
    read_scope: Option<ReadScope>,
    queued_at: Instant,
}

/// The target is in `Request::op`; these complete its identity at enqueue time.
struct ReadScope {
    epoch: u64,
    account: Option<AccountNamespace>,
}

/// The namespace a cached value belongs to. Lists outlive detail switches.
#[derive(PartialEq, Eq)]
enum CacheScope {
    Detail(lanes::Scope),
    List(ForgeTarget),
    Inbox(String),
}

struct ReaderPreview {
    item: (usize, u64),
    row: Value,
    confirmed_open: Option<bool>,
}

impl ReaderPreview {
    fn update(&mut self, mut row: Value) {
        if let Some(open) = self.confirmed_open {
            row["state"] = if open { "OPEN" } else { "CLOSED" }.into();
        }
        self.row = row;
    }
}
impl Request {
    fn list_limit(&self) -> Option<usize> {
        match &self.op {
            Op::Read(_, Read::List { page, .. } | Read::Search { page, .. }) => {
                Some(page.per_page as usize)
            }
            _ => None,
        }
    }
    #[cfg(test)]
    fn placeholder(key: Key) -> Self {
        Self {
            key,
            op: Op::Read(ForgeTarget::remote(), Read::Repository),
            read_scope: None,
            queued_at: Instant::now(),
        }
    }
}
fn item_kind(page: usize) -> ItemKind {
    if page == 1 {
        ItemKind::Issue
    } else {
        ItemKind::PullRequest
    }
}

/// The gh command output a key's legacy value stands in for (`forge::legacy`).
fn shape(key: &Key) -> Shape {
    match key {
        Key::Repository => Shape::Repository,
        Key::PullRequestDefaults => Shape::RepositoryRest,
        Key::List(page, ..) => Shape::List(item_kind(*page)),
        Key::Inbox(_, page, ..) => Shape::Search(item_kind(*page)),
        Key::Item(..) => Shape::Detail,
        Key::Timeline(_) | Key::IssueTimeline(_) => Shape::Timeline,
        Key::Threads(_) => Shape::Threads,
        Key::Viewed(_) => Shape::Viewed,
        Key::Workflows => Shape::Workflows,
        Key::Runs(_) => Shape::Runs,
        Key::Run(..) => Shape::Run,
        Key::Diff(_)
        | Key::Commit(_)
        | Key::Workflow(..)
        | Key::RowChecks(_)
        | Key::Log(_)
        | Key::Notifications
        | Key::Artifacts(_)
        | Key::ArtifactFiles(_)
        | Key::Write
        | Key::WorktreeWrite(_) => Shape::Text,
    }
}
use std::time::Instant;

const LIST_BATCH: usize = 100;
const LIST_CEILING: usize = 1000;
/// The pull request a deep link left from: Enter on a check opens its run in
/// Actions, and Esc there comes back to the same pull request, tab and line.
pub(super) struct ReturnTarget {
    pub page: usize,
    pub number: u64,
    /// The pull request's reader tab (`pr_tab`), Checks when it came from a check.
    pub tab: usize,
    /// `#18`, or `!18` on GitLab: what the footer's `Esc back to …` names.
    pub label: String,
    opened: Option<(usize, u64)>,
    selected: [usize; 2],
    focus: usize,
    last_list: usize,
    reading: bool,
    detail_cursor: usize,
    detail_scroll: usize,
    /// The reader's rows and reading anchors as they were, so the line comes back by its
    /// identity (the check row), not by an index a first paint would clamp to 0.
    rows: Vec<lines::Line>,
    position: lines::ReadingPosition,
}

enum CloseWithComment {
    Posting(Box<Op>),
    Closing,
}

enum WritingDraft {
    Form(String),
    BrowserPr {
        key: String,
        shortened: bool,
        page: usize,
    },
}

impl WritingDraft {
    fn key(&self) -> &str {
        match self {
            Self::Form(key) | Self::BrowserPr { key, .. } => key,
        }
    }

    fn keep_after_success(&self) -> bool {
        matches!(
            self,
            Self::BrowserPr {
                shortened: true,
                ..
            }
        )
    }
}

pub(super) struct Workspace {
    root: PathBuf,
    /// The reads (and the one write) running now (`lanes.rs`).
    active: lanes::Lanes,
    queue: VecDeque<Request>,
    cache: HashMap<Key, Result<Reply, String>>,
    repo: String,
    /// Canonical routing authority; the Repository payload's URL is only for display.
    host: String,
    inbox: inbox::Inbox,
    scope_epoch: u64,
    account: Option<AccountNamespace>,
    /// Look up the remembered account only once for the current host.
    skip_remembered_account: bool,
    /// The explicit recheck keeps its existing projection until its foreground reads settle.
    account_recheck: Option<u64>,
    page: usize,
    selected: [usize; 2],
    opened: Option<(usize, u64)>,
    /// The opened row's preview, even if a refresh removes it before detail loads.
    reader_row: Option<ReaderPreview>,
    /// Where Esc goes from a run opened off a pull request's check.
    pub(super) return_to: Option<ReturnTarget>,
    /// The highlighted row of the live filter, if it has any matches.
    live_pick: Option<Value>,
    detail_scroll: usize,
    horizontal: usize,
    queries: [String; 2],
    states: [String; 2],
    active_views: [Option<views::SavedView>; 2],
    list_selections: HashMap<Key, (String, usize)>,
    // Successful CLI depths only; the list/search identity never includes a limit.
    list_limits: HashMap<Key, usize>,
    // What the forge counted for a list (its total, or the other state's in the same read).
    list_totals: HashMap<Key, u64>,
    focus: usize,
    last_list: usize,
    detail_cursor: usize,
    /// Rows the reader's body showed when last painted: `Ctrl-d`/`Ctrl-u` move half of it.
    detail_visible: usize,
    /// `m` from the list: the next paint puts the cursor on the merge box.
    /// `n`/`N` jumped to a review thread: the next frame scrolls it to the top of the reader,
    /// so the thread reads whole (its suggestion too), as GitHub's jump does.
    reveal_top: bool,
    reveal_merge: bool,
    /// A reader just opened reads: no row is highlighted until a movement key or a
    /// control key asks for the cursor.
    reading: bool,
    /// Text a key copied (`y` on a run's log): the screen hands it to the clipboard.
    pub(super) copied: Option<String>,
    pub(super) focus_exit: Option<SpatialDirection>,
    detail_rows: Vec<lines::Line>,
    detail_find: find::DetailFind,
    reading_position: lines::ReadingPosition,
    detail_width: usize,
    pr_tab: usize,
    /// Issues reader tab: Overview, Discussion, Activity.
    issue_tab: usize,
    /// The Files diff pans long lines sideways instead of wrapping them (`w`, for
    /// this session).
    diff_nowrap: bool,
    /// `toggle_sidebar` (`keymap.rs`): the left column is hidden on the forge screens.
    hide_list: bool,
    /// The shared key table's preset and leader (`keymap.rs`).
    keys: keymap::Keys,
    /// A pressed leader waiting for the rest of its chord (`keymap.rs`).
    leader_pending: bool,
    /// The icon set the last frame painted with; find rebuilds rows with the same glyphs.
    icons: crate::config::ExplorerIconMode,
    selected_commit: Option<String>,
    /// The merge box's chosen method (`Squash`, `Merge`, `Rebase`), until another item.
    merge_method: Option<&'static str>,
    workflow_selected: usize,
    run_selected: usize,
    run_id: Option<u64>,
    attempt: u32,
    /// Actions: runs page, drilldown, logs and artifacts (`runs.rs`).
    actions: runs::View,
    refreshed_at: std::time::Instant,
    progress_checked: Instant,
    remote_kind: Option<crate::forge::provider::ProviderKind>,
    collapsed: BTreeSet<(u64, String)>,
    selected_files: BTreeMap<u64, String>,
    /// The Checks tab's selected check, by pull request (`checks.rs`).
    checks_selected: BTreeMap<u64, String>,
    reveal_file: bool,
    drafts: BTreeMap<String, Vec<String>>,
    notice: String,
    notice_error: bool,
    /// The notice lasts until the next key (`Added to your review`, r15 prs-07): the file
    /// header badge and the `Review changes` row keep the count.
    notice_transient: bool,
    close_with_comment: Option<CloseWithComment>,
    writing_draft: Option<WritingDraft>,
    /// The local IDs sent by the one confirmed review in the write lane.
    sent_review: Option<drafts::SentReview>,
    pending_pr: bool,
    /// A deep link (`dusty-git --page prs --open 13`) waiting for the repository to resolve.
    deep_link: Option<(usize, u64)>,
    ready_form: Option<Form>,
    /// Reads a refresh (`R`) found already on their way: asked again once they land, so the
    /// refresh shows what changed after the first one left.
    again: HashMap<Key, Request>,
    fresh: fresh::Fresh,
    accounts: accounts::Accounts,
    notify: notifications::Inbox,
    /// Inline comments held for the next review of each pull request: sent
    /// with it, as one batch, when the forge batches reviews.
    inline_drafts: drafts::Drafts,
    /// Where those drafts are saved, and a range's first line (`drafts.rs`).
    review: drafts::Review,
    /// Create pull request from a branch (`create.rs`).
    compose: create::Compose,
    /// A deep link waiting for the repository (`open.rs`).
    link: open::Opening,
}
impl Workspace {
    pub fn new(root: PathBuf) -> Self {
        let hide_list = views::list_hidden_preference(&root);
        let remote_kind = crate::forge::detect::choose_remote(&root)
            .ok()
            .and_then(|remote| Self::forge_kind_for_host(&remote.host.to_string()));
        Self {
            root,
            active: lanes::Lanes::default(),
            queue: VecDeque::new(),
            cache: HashMap::new(),
            repo: String::new(),
            host: String::new(),
            inbox: inbox::Inbox::default(),
            scope_epoch: 0,
            account: None,
            skip_remembered_account: false,
            account_recheck: None,
            page: 0,
            selected: [0; 2],
            opened: None,
            reader_row: None,
            return_to: None,
            live_pick: None,
            detail_scroll: 0,
            horizontal: 0,
            queries: Default::default(),
            states: ["open".into(), "open".into()],
            active_views: Default::default(),
            list_selections: HashMap::new(),
            list_limits: HashMap::new(),
            list_totals: HashMap::new(),
            focus: 0,
            last_list: 0,
            detail_cursor: 0,
            detail_visible: 20,
            reveal_merge: false,
            reveal_top: false,
            reading: false,
            copied: None,
            focus_exit: None,
            detail_rows: Vec::new(),
            detail_find: find::DetailFind::default(),
            reading_position: lines::ReadingPosition::default(),
            detail_width: 100,
            pr_tab: 0,
            issue_tab: 0,
            diff_nowrap: false,
            hide_list,
            keys: keymap::Keys::default(),
            leader_pending: false,
            icons: crate::config::ExplorerIconMode::Unicode,
            selected_commit: None,
            merge_method: None,
            workflow_selected: 0,
            run_selected: 0,
            run_id: None,
            attempt: 0,
            actions: runs::View::default(),
            refreshed_at: std::time::Instant::now(),
            progress_checked: Instant::now(),
            remote_kind,
            collapsed: BTreeSet::new(),
            selected_files: BTreeMap::new(),
            checks_selected: BTreeMap::new(),
            reveal_file: false,
            drafts: BTreeMap::new(),
            notice: String::new(),
            notice_error: false,
            notice_transient: false,
            close_with_comment: None,
            writing_draft: None,
            sent_review: None,
            pending_pr: false,
            deep_link: None,
            ready_form: None,
            again: HashMap::new(),
            fresh: fresh::Fresh::new(),
            accounts: accounts::Accounts::default(),
            notify: notifications::Inbox::default(),
            inline_drafts: BTreeMap::new(),
            review: drafts::Review::default(),
            compose: create::Compose::default(),
            link: open::Opening::default(),
        }
    }
    pub fn writing(&self) -> bool {
        self.active
            .requests()
            .any(|request| matches!(request.key, Key::Write | Key::WorktreeWrite(_)))
            || self
                .queue
                .iter()
                .any(|request| matches!(request.key, Key::Write | Key::WorktreeWrite(_)))
    }
    pub fn page(&mut self, page: usize) {
        if !matches!(page, 1 | 2) && self.inbox.enabled {
            // Workflows and local Git always use the original repository.
            let _ = self.toggle_inbox();
        }
        if self.restore_local_list_repository().is_none() {
            self.remember_list_selection();
        }
        self.drop_ghosts();
        // Changing page by hand ends a deep link's way back.
        self.return_to = None;
        self.notify.back = false;
        self.pending_pr = false;
        self.compose = create::Compose::default();
        self.ready_form = None;
        self.cancel_pending_run_forms();
        self.notice.clear();
        self.notice_error = false;
        self.page = page;
        self.detail_find = find::DetailFind::default();
        if matches!(page, 1 | 2) {
            self.restore_list_selection();
        }
        self.focus = usize::from(page == 3);
        self.last_list = self.focus;
        self.detail_cursor = 0;
        self.detail_scroll = 0;
        self.horizontal = 0;
        self.opened = None;
        self.reader_row = None;
        self.selected_commit = None;
        self.detail_rows.clear();
        self.reveal_file = false;
        self.ensure(false);
    }
    /// Before a deep link leaves a pull request's reader (Enter on a check opens its run),
    /// keep where it was so Esc can come back; anywhere else there is nothing to return to.
    pub(super) fn remember_return(&mut self) {
        let number = self.number();
        if self.page != 2 || number == 0 {
            self.return_to = None;
            return;
        }
        let label = format!("{}{number}", self.sigil(true));
        self.return_to = Some(ReturnTarget {
            page: self.page,
            number,
            tab: self.pr_tab,
            label,
            opened: self.opened,
            selected: self.selected,
            focus: self.focus,
            last_list: self.last_list,
            reading: self.reading,
            detail_cursor: self.detail_cursor,
            detail_scroll: self.detail_scroll,
            // Opening the run replaces the rows anyway; they come back with Esc.
            rows: std::mem::take(&mut self.detail_rows),
            position: self.reading_position.clone(),
        });
    }

    /// Back to the pull request [`Self::remember_return`] kept: same page, item, tab, line
    /// and focus. False when there is nowhere to go back to.
    pub(super) fn go_back(&mut self) -> bool {
        let Some(target) = self.return_to.take() else {
            return false;
        };
        self.drop_ghosts();
        self.ready_form = None;
        self.cancel_pending_run_forms();
        self.notice.clear();
        self.notice_error = false;
        self.page = target.page;
        self.opened = if target.focus == 2 {
            target.opened.or(Some((target.page, target.number)))
        } else {
            None
        };
        self.selected = target.selected;
        self.focus = target.focus;
        self.last_list = target.last_list;
        self.reading = target.reading;
        self.pr_tab = target.tab;
        self.detail_find = find::DetailFind::default();
        self.detail_cursor = target.detail_cursor;
        self.detail_scroll = target.detail_scroll;
        self.horizontal = 0;
        self.selected_commit = None;
        // The rows and anchors the pull request was read with: the next paint finds the
        // same line in the rebuilt rows (an empty `detail_rows` would restart at row 0).
        self.detail_rows = target.rows;
        self.reading_position = target.position;
        self.reveal_file = false;
        self.ensure(false);
        true
    }

    /// What this workspace's forge calls things: the kind the worker detected
    /// for the host, else a well-known host's, else GitHub's words.
    /// No forge read is queued or in flight: what tests wait on instead of a fixed pause.
    pub fn quiet(&self) -> bool {
        self.queue.is_empty() && self.active.idle()
    }

    fn display_kind(&self) -> Option<crate::forge::provider::ProviderKind> {
        if self.host.is_empty() {
            self.remote_kind
        } else {
            self.forge_kind()
        }
    }

    pub fn terms(&self) -> &'static crate::forge::capability::Terms {
        crate::forge::capability::terms_for(self.display_kind())
    }

    pub(super) fn tab_names(&self) -> (&'static str, &'static str, &'static str) {
        if self.display_kind().is_none() {
            ("Reviews", "CI", "Notifications")
        } else {
            let terms = self.terms();
            (terms.pr_plural, terms.actions_tab, terms.notifications_tab)
        }
    }

    /// How this forge names a pull request's CI: (tab, field, the things counted). GitLab
    /// runs a pipeline of jobs; GitHub and Gitea/Forgejo report checks.
    pub(super) fn ci_words(&self) -> (&'static str, &'static str, &'static str) {
        match self.display_kind() {
            Some(crate::forge::provider::ProviderKind::GitLab) => ("Pipelines", "Pipeline", "jobs"),
            _ => ("Checks", "Checks", "checks"),
        }
    }

    /// A requested review in this forge's words, (long, short): GitLab shows a reviewer
    /// as awaiting review; GitHub and Gitea/Forgejo request one.
    /// One word for a pending review request on every forge: the state is the
    /// same thing whether GitLab calls the person a reviewer or GitHub a requested one.
    pub(super) fn requested_words(&self) -> (&'static str, &'static str) {
        ("Review requested", "Requested")
    }

    /// The number's sigil: GitLab's merge requests are `!13`, everything else `#13`.
    pub(super) fn sigil(&self, pull: bool) -> &'static str {
        if pull { self.terms().pr_glyph } else { "#" }
    }

    pub(super) fn forge_kind(&self) -> Option<crate::forge::provider::ProviderKind> {
        Self::forge_kind_for_host(&self.host)
    }

    fn forge_kind_for_host(host: &str) -> Option<crate::forge::provider::ProviderKind> {
        let host = crate::forge::transport::HostKey::new(host);
        crate::forge::host_state::account(&host)
            .and_then(|account| account.kind)
            .or_else(|| crate::forge::detect::known_host(&host))
    }

    /// The forge's display name (`GitHub`, `GitLab`, `Gitea`, `Forgejo`) for words in forms.
    pub(super) fn forge_name(&self) -> &'static str {
        self.forge_kind()
            .unwrap_or(crate::forge::provider::ProviderKind::GitHub)
            .name()
    }

    /// Repository-supplied browser address, never used to choose a request target.
    fn advertised_repository_url(&self) -> Option<reqwest::Url> {
        let mut url = reqwest::Url::parse(string(self.value(&Key::Repository)?, "url")).ok()?;
        if !matches!(url.scheme(), "https" | "http")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.host_str().is_none()
        {
            return None;
        }
        url.set_query(None);
        url.set_fragment(None);
        Some(url)
    }

    fn advertised_web_host(&self) -> Option<HostKey> {
        HostKey::from_url(&self.advertised_repository_url()?)
    }

    fn advertised_repository_base(&self, repo: &str) -> Option<String> {
        let url = self.advertised_repository_url()?;
        let metadata = self.value(&Key::Repository)?;
        let name = string(metadata, "nameWithOwner");
        let name = if name.is_empty() {
            self.list_repository()
        } else {
            name
        };
        if name.eq_ignore_ascii_case(repo) {
            return Some(url.as_str().trim_end_matches('/').into());
        }
        // Inbox items and notifications can refer to other repositories on the same site.
        Some(format!("{}/{repo}", Self::site_base(&url, name)))
    }

    fn site_base(url: &reqwest::Url, repo: &str) -> String {
        // Keep any installation path before the advertised repository's owner/name.
        let path = url.path().trim_end_matches('/');
        let prefix = path
            .get(..path.len().saturating_sub(repo.len()))
            .filter(|prefix| {
                prefix.ends_with('/') && path[prefix.len()..].eq_ignore_ascii_case(repo)
            })
            .unwrap_or("/");
        format!(
            "{}{}",
            url.origin().ascii_serialization(),
            prefix.trim_end_matches('/')
        )
    }

    fn advertised_site_base(&self) -> Option<String> {
        let url = self.advertised_repository_url()?;
        let name = string(self.value(&Key::Repository)?, "nameWithOwner");
        Some(Self::site_base(&url, name))
    }

    /// The loaded web address can replace a Git browser base only for the same repository.
    pub(super) fn advertised_checkout_base(&self, remote: &str) -> Option<(String, bool)> {
        let url = crate::forge::matching_remote_url(remote, &self.host, None)?;
        let repo = string(self.value(&Key::Repository)?, "nameWithOwner");
        if !url.path().trim_matches('/').eq_ignore_ascii_case(repo) {
            return None;
        }
        let gitlab = self.forge_kind().map_or_else(
            || url.host_str().is_some_and(|host| host.contains("gitlab")),
            |kind| kind == crate::forge::provider::ProviderKind::GitLab,
        );
        Some((self.advertised_repository_base(repo)?, gitlab))
    }

    fn repository_browser_base(&self, repo: &str) -> String {
        self.advertised_repository_base(repo)
            .unwrap_or_else(|| format!("https://{}/{repo}", self.host))
    }

    fn apply_repository(&mut self, value: &Value, routing_host: Option<&HostKey>) -> bool {
        let name = string(value, "nameWithOwner");
        if name.is_empty() {
            return false;
        }
        let host = if self.host.is_empty() {
            let Some(host) = routing_host else {
                return false;
            };
            host.to_string()
        } else {
            self.host.clone()
        };
        self.change_repository(name.to_owned(), host);
        true
    }

    fn change_repository(&mut self, repo: String, host: String) {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        if self.repo.eq_ignore_ascii_case(&repo) && self.host == host {
            return;
        }
        if !self.host.is_empty() && self.host != host {
            self.skip_remembered_account = false;
            self.retire_account(None);
        }
        self.repo = repo;
        self.host = host;
        self.clear_projections();
    }

    fn advance_scope(&mut self) {
        self.scope_epoch = self
            .scope_epoch
            .checked_add(1)
            .expect("GitHub scope generation exhausted");
        self.discard_stale_reads();
    }

    fn clear_projections(&mut self) {
        self.advance_scope();
        self.again.clear();
        self.inbox = inbox::Inbox::default();
        self.detail_find = find::DetailFind::default();
        self.notice.clear();
        self.notice_error = false;
        self.cache.clear();
        self.fresh.forget();
        self.queue
            .retain(|request| matches!(request.key, Key::Write | Key::WorktreeWrite(_)));
        self.queries = Default::default();
        self.states = ["open".into(), "open".into()];
        self.active_views = Default::default();
        self.list_selections.clear();
        self.list_limits.clear();
        self.list_totals.clear();
        self.selected = [0; 2];
        self.opened = None;
        self.reader_row = None;
        self.selected_commit = None;
        self.detail_rows.clear();
        self.detail_cursor = 0;
        self.detail_scroll = 0;
        self.horizontal = 0;
        self.selected_files.clear();
        self.pr_tab = 0;
        self.reveal_file = false;
        self.workflow_selected = 0;
        self.run_selected = 0;
        self.run_id = None;
        self.attempt = 0;
        self.actions = runs::View::default();
        self.collapsed.clear();
        self.ready_form = None;
        self.pending_pr = false;
        if let Err(error) = views::load(&self.root) {
            self.notice = error;
            self.notice_error = true;
        }
        if let Some((page, id)) = self.deep_link.take() {
            self.open_link(page, id);
        }
    }

    fn retire_account(&mut self, account: Option<AccountNamespace>) {
        self.retire_review_drafts();
        self.account = account;
        self.notify = notifications::Inbox::default();
        self.accounts = accounts::Accounts::default();
        self.drafts.clear();
        self.writing_draft = None;
        self.close_with_comment = None;
    }

    fn recheck_account(&mut self) {
        // Return from a foreign detail without throwing away the checkout's list.
        if self.foreign_item() {
            if self.inbox.enabled {
                let _ = self.toggle_inbox();
            } else {
                self.return_to_list();
            }
        }
        self.accounts = accounts::Accounts::default();
        self.notice.clear();
        self.notice_error = false;
        self.advance_scope();
        self.account_recheck = Some(self.scope_epoch);
        self.again.clear();
        self.queue.clear(); // The Accounts popover refuses re-checks while writing.
        self.fresh.abandon_checks();
        let running: Vec<_> = self
            .active
            .requests()
            .map(|request| request.key.clone())
            .collect();
        for key in running {
            self.active.cancel(&key);
        }

        // Keep rows and parked forms tied to their present account until a new login
        // is verified. A refresh error is displayed over the existing rows.
        if !self.repo.is_empty() && self.repo.eq_ignore_ascii_case(self.list_repository()) {
            self.enqueue(Key::Repository, self.read(Read::Repository), true);
        }
        self.ensure(true);
    }

    fn reset_account(&mut self, account: Option<AccountNamespace>) {
        self.retire_account(account);
        self.restore_checkout_for_account_reset();
        self.clear_projections();
    }

    fn has_read_projection(&self) -> bool {
        self.cache.values().any(Result::is_ok)
    }

    fn protects_read(&self, key: &Key) -> bool {
        self.cache.get(key).is_some_and(Result::is_ok)
            || self.account_recheck == Some(self.scope_epoch) && self.has_read_projection()
    }

    fn validation_account(&self, key: &Key) -> Option<AccountNamespace> {
        self.account
            .as_ref()
            .filter(|_| self.protects_read(key))
            .cloned()
    }

    /// Accept only the account reported by this read's own connection. If it changed,
    /// retire the old projections before scheduling the new account's reads.
    fn accept_read_account(
        &mut self,
        connected: bool,
        account: Option<AccountNamespace>,
        error: Option<&crate::forge::request::ForgeError>,
        protect_projection: bool,
    ) -> bool {
        if !connected || self.account == account {
            return true;
        }
        if self
            .account
            .as_ref()
            .and_then(AccountNamespace::login)
            .is_some()
            && account.as_ref().and_then(AccountNamespace::login).is_none()
        {
            // Errors keep painted rows. A miss may instead start a separate scope, but
            // never merge the reply into this account or load its remembered cache again.
            if error.is_some() || protect_projection {
                return error.is_some();
            }
            self.skip_remembered_account = true;
        }
        if account.is_none() && error.is_some() {
            return true;
        }
        if self.account.is_none()
            && self.cache.is_empty()
            && self.drafts.is_empty()
            && self.inline_drafts.is_empty()
            && self.fresh.meta.is_empty()
        {
            // Initial discovery: there is no old data to retire.
            self.discover_account(account);
            return true;
        }
        self.reset_account(account);
        self.ensure(false);
        false
    }

    fn discover_account(&mut self, account: Option<AccountNamespace>) {
        if self.account != account {
            self.account = account;
            self.discard_stale_reads();
        }
    }

    /// Opens item `id` on page 1 (issues) or 2 (pull requests) as Enter on its row would,
    /// once the repository is known; until then the link waits.
    pub(in crate::screen) fn open_link(&mut self, page: usize, id: u64) {
        if !matches!(page, 1 | 2) || id == 0 {
            return;
        }
        if self.repo.is_empty() {
            self.deep_link = Some((page, id));
            return;
        }
        if let Err(error) = self.activate(Action::OpenItem(page, id)) {
            self.notice = error;
            self.notice_error = true;
        }
    }
    fn pending(&self, key: &Key) -> bool {
        self.active.contains(key) || self.queue.iter().any(|request| &request.key == key)
    }
    fn target(&self) -> ForgeTarget {
        ForgeTarget::repository(&self.host, &self.repo)
    }

    fn is_current_repository(&self, target: &ForgeTarget) -> bool {
        target.host.as_deref() == Some(self.host.as_str())
            && target
                .repo
                .as_deref()
                .is_some_and(|repo| repo.eq_ignore_ascii_case(&self.repo))
    }
    fn list_target(&self) -> ForgeTarget {
        ForgeTarget::repository(&self.host, self.list_repository())
    }

    fn read(&self, read: Read) -> Op {
        let target = if matches!(read, Read::List { .. }) {
            self.list_target()
        } else {
            self.target()
        };
        Op::Read(target, read)
    }
    fn is_repository_read(key: &Key, read: &Read) -> bool {
        !matches!(key, Key::Repository | Key::Inbox(..))
            && !matches!(
                read,
                Read::Search { .. } | Read::Viewer | Read::Notifications { .. }
            )
    }

    fn read_repository(&self, key: &Key) -> &str {
        if matches!(key, Key::List(..) | Key::RowChecks(_)) {
            self.list_repository()
        } else {
            &self.repo
        }
    }

    fn read_target_is_current(&self, key: &Key, target: &ForgeTarget) -> bool {
        target.host.as_deref() == Some(self.host.as_str())
            && target
                .repo
                .as_deref()
                .is_some_and(|repo| repo.eq_ignore_ascii_case(self.read_repository(key)))
    }

    fn request(&self, key: Key, op: Op) -> Request {
        let read_scope = match &op {
            Op::Read(_, read) if Self::is_repository_read(&key, read) => Some(ReadScope {
                epoch: self.scope_epoch,
                account: self.account.clone(),
            }),
            _ => None,
        };
        Request {
            key,
            op,
            read_scope,
            queued_at: Instant::now(),
        }
    }

    fn request_is_current(&self, request: &Request) -> bool {
        let Some(scope) = &request.read_scope else {
            return true;
        };
        let Op::Read(target, _) = &request.op else {
            return false;
        };
        scope.epoch == self.scope_epoch
            && scope.account == self.account
            && self.read_target_is_current(&request.key, target)
    }

    /// Remove stale reads before they can hold a key needed by this repository or account.
    fn discard_stale_reads(&mut self) {
        let mut queue = std::mem::take(&mut self.queue);
        queue.retain(|request| {
            if self.request_is_current(request) {
                return true;
            }
            self.fresh.uncheck(&request.key);
            false
        });
        self.queue = queue;
        let abandoned: Vec<_> = self
            .active
            .requests()
            .filter(|request| !self.request_is_current(request))
            .map(|request| request.key.clone())
            .collect();
        for key in abandoned {
            self.active.cancel(&key);
            self.fresh.uncheck(&key);
        }
    }

    fn enqueue(&mut self, key: Key, op: Op, refresh: bool) {
        // A memory miss is filled from disk and painted at once; stale entries are
        // revalidated in the background while they stay on screen. The disk is read by a
        // worker: a key or a poll waits for it at most `DISK_BUDGET` in all, and a read that
        // takes longer (or one for a row the cursor is passing over) paints when it lands.
        if !refresh {
            // Still on its way: `ensure` runs again when it lands (`poll_disk`).
            let answer = if self.fresh.holding {
                self.load_disk_later(&key, &op)
            } else {
                self.load_disk_soon(&key, &op)
            };
            if answer.is_none() {
                return;
            }
        }
        // A row the cursor is passing over: its details come from the cache only.
        if self.fresh.holding
            && matches!(
                key,
                Key::Item(..)
                    | Key::Timeline(_)
                    | Key::IssueTimeline(_)
                    | Key::Threads(_)
                    | Key::Diff(_)
                    | Key::Viewed(_)
                    | Key::Commit(_)
            )
        {
            return;
        }
        if self.cache.contains_key(&key) && !refresh {
            if self.needs_check(&key) {
                let op = if key == Key::Repository && !self.host.is_empty() {
                    // The disk may have just resolved the initial remote target.
                    self.read(Read::Repository)
                } else {
                    op
                };
                self.revalidate(key, op);
            }
            return;
        }
        let request = self.request(key, op);
        if !self.request_is_current(&request) {
            return;
        }
        self.fresh.implicit.remove(&request.key);
        // Already on its way, it may answer with what was there before the refresh.
        if refresh
            && matches!(request.op, Op::Read(..))
            && (self.active.contains(&request.key) || self.warm_pending(&request.key))
        {
            self.again.insert(request.key.clone(), request);
            return;
        }
        self.enqueue_request(request);
    }
    /// The read a refresh joined has landed: ask for it once more (`again`).
    fn ask_again(&mut self, key: &Key) {
        if let Some(request) = self.again.remove(key) {
            self.enqueue_request(request);
        }
    }
    fn write_op(&self, target: ForgeTarget, write: Write) -> Op {
        let account = self.account.as_ref().filter(|account| {
            target
                .host
                .as_deref()
                .is_some_and(|host| HostKey::new(host) == *account.host())
        });
        Op::Write(target, write, account.cloned())
    }

    fn enqueue_write(&mut self, op: Op) {
        let Op::Write(target, write, _) = &op else {
            unreachable!("only a confirmed write goes on the write queue");
        };
        self.cache.remove(&Key::Write);
        if self.is_current_repository(target) {
            self.optimistic(write);
        }
        self.enqueue(Key::Write, op, false);
    }
    fn enqueue_refresh(&mut self, key: Key, op: Op) {
        self.enqueue_request(self.request(key, op));
    }

    fn enqueue_request(&mut self, request: Request) {
        if !self.request_is_current(&request) || self.warm_pending(&request.key) {
            return;
        }
        self.fresh.drop_warm(&request.key);
        if !self.pending(&request.key) {
            self.queue.push_back(request);
        }
    }
    fn read_starts(&self) -> impl Iterator<Item = (&Key, Instant)> {
        self.active
            .requests()
            .chain(&self.queue)
            .filter(|request| matches!(request.op, Op::Read(..)))
            .map(|request| (&request.key, request.queued_at))
            .chain(self.warm_read_starts())
    }

    fn read_progress(&self, key: &Key) -> bool {
        self.read_starts().any(|(pending, started)| {
            pending == key && started.elapsed() >= super::READ_PROGRESS_DELAY
        })
    }

    fn value(&self, key: &Key) -> Option<&Value> {
        self.cache.get(key)?.as_ref().ok().map(|reply| &reply.value)
    }
    fn raw(&self, key: &Key) -> Option<&str> {
        self.cache
            .get(key)?
            .as_ref()
            .ok()
            .map(|reply| reply.text.as_str())
    }
    fn list_key(&self) -> Key {
        let index = self.page.saturating_sub(1).min(1);
        if self.inbox.enabled {
            return Key::Inbox(
                self.host.clone(),
                self.page,
                self.states[index].clone(),
                self.queries[index].clone(),
            );
        }
        Key::List(
            self.page,
            self.states[index].clone(),
            self.queries[index].clone(),
        )
    }
    fn list_limit(&self) -> usize {
        self.list_limits
            .get(&self.list_key())
            .copied()
            .unwrap_or(LIST_BATCH)
    }
    fn list_may_have_more(&self) -> bool {
        matches!(self.page, 1 | 2)
            && self.list_limits.get(&self.list_key()).is_some_and(|limit| {
                self.value(&self.list_key())
                    .and_then(Value::as_array)
                    .is_some_and(|items| items.len() >= *limit)
            })
    }
    fn loading_more(&self) -> bool {
        let key = self.list_key();
        self.active
            .requests()
            .chain(self.queue.iter())
            .any(|request| {
                request.key == key
                    && request
                        .list_limit()
                        .is_some_and(|limit| limit > self.list_limit())
            })
    }
    fn list_read(&self, limit: usize) -> Op {
        let at = self.page - 1;
        self.list_read_for(&self.states[at], &self.queries[at], limit)
    }
    /// The read behind one list (the shown one, or a section counted in the background).
    fn list_read_for(&self, state: &str, query: &str, limit: usize) -> Op {
        let kind = if self.page == 1 {
            ItemKind::Issue
        } else {
            ItemKind::PullRequest
        };
        let filter = Filter {
            state: StateFilter::parse(state),
            query: query.to_owned(),
        };
        let page = Page::first(limit.min(LIST_CEILING) as u32);
        if self.inbox.enabled {
            return Op::Read(
                ForgeTarget::host(&self.host),
                Read::Search { kind, filter, page },
            );
        }
        self.read(Read::List { kind, filter, page })
    }
    fn load_more(&mut self) {
        let key = self.list_key();
        if self.pending(&key) || !self.list_may_have_more() {
            return;
        }
        if self.list_limit() >= LIST_CEILING {
            self.notice = "1000-result limit · / refine filter; more may exist".into();
            self.notice_error = false;
            return;
        }
        self.notice.clear();
        self.notice_error = false;
        self.enqueue_refresh(
            key,
            self.list_read((self.list_limit() + LIST_BATCH).min(LIST_CEILING)),
        );
        self.reconcile_reads();
    }
    fn items(&self) -> Vec<&Value> {
        self.value(&self.list_key())
            .and_then(Value::as_array)
            .map(|items| items.iter().collect())
            .unwrap_or_default()
    }
    fn workflows(&self) -> Vec<&Value> {
        self.value(&Key::Workflows)
            .and_then(|value| value["workflows"].as_array())
            .map(|items| items.iter().collect())
            .unwrap_or_default()
    }
    fn workflow_id(&self) -> u64 {
        self.workflow_selected
            .checked_sub(1)
            .and_then(|index| self.workflows().get(index).map(|value| number(value, "id")))
            .unwrap_or(0)
    }
    fn runs(&self) -> Vec<&Value> {
        self.value(&Key::Runs(self.workflow_id()))
            .and_then(Value::as_array)
            .map(|items| items.iter().collect())
            .unwrap_or_default()
    }
    pub fn current_page(&self) -> usize {
        self.page
    }
    fn live_filter(&self) -> bool {
        self.fresh
            .live
            .as_ref()
            .is_some_and(|live| live.page == self.page)
    }
    fn list_row(&self) -> Option<&Value> {
        if !matches!(self.page, 1 | 2) {
            return None;
        }
        if self.live_filter() {
            return self.live_pick.as_ref();
        }
        let rows = self.value(&self.list_key())?.as_array()?;
        rows.get(visible_index(rows.len(), self.selected[self.page - 1])?)
    }
    fn opened_number(&self) -> Option<u64> {
        self.opened
            .filter(|(page, _)| *page == self.page && !self.live_filter())
            .map(|(_, number)| number)
    }
    fn number(&self) -> u64 {
        self.opened_number()
            .or_else(|| self.list_row().map(|row| number(row, "number")))
            .unwrap_or(0)
    }
    /// The reader has an explicit target; a list action belongs to its selected row.
    fn selected_item_target(&self) -> Option<inbox::Target> {
        let page = self.page;
        let (repo, number) = if let Some(number) = self.opened_number() {
            (&*self.repo, number)
        } else {
            let row = self.list_row()?;
            if self.inbox.enabled {
                let mut target = self.inbox_row_target(row, page).ok()?;
                if let Some(repo) = self.known_repository_spelling(&target.repo) {
                    target.repo = repo.to_owned();
                }
                return Some(target);
            }
            (self.list_repository(), number(row, "number"))
        };
        (number != 0 && matches!(page, 1 | 2)).then(|| inbox::Target {
            host: self.host.clone(),
            repo: repo.to_owned(),
            page,
            number,
        })
    }

    fn item(&self) -> Option<&Value> {
        match self.number() {
            0 => None,
            id => self.value(&Key::Item(self.page, id)),
        }
    }
    fn row_belongs_to_repository(&self, row: &Value) -> bool {
        if self.inbox.enabled {
            self.inbox_row_target(row, self.page)
                .is_ok_and(|target| target.repo.eq_ignore_ascii_case(&self.repo))
        } else {
            self.repo.eq_ignore_ascii_case(self.list_repository())
        }
    }

    fn matching_list_item(&self, id: u64) -> Option<&Value> {
        self.value(&self.list_key())?
            .as_array()?
            .iter()
            .find(|row| number(row, "number") == id && self.row_belongs_to_repository(row))
    }

    // A list description is readable prose, not loaded metadata.
    fn list_item(&self) -> Option<&Value> {
        let Some(id) = self.opened_number() else {
            return self
                .list_row()
                .filter(|row| self.row_belongs_to_repository(row));
        };
        let current = self.matching_list_item(id);
        let preview = self
            .reader_row
            .as_ref()
            .filter(|preview| preview.item == (self.page, id));
        if preview.is_some_and(|preview| preview.confirmed_open.is_some()) {
            // A list can still report the previous state after a successful close/reopen.
            preview.map(|preview| &preview.row)
        } else {
            current.or_else(|| preview.map(|preview| &preview.row))
        }
    }

    fn refresh_reader_preview(&mut self) {
        if let Some(id) = self.opened_number()
            && self
                .reader_row
                .as_ref()
                .is_some_and(|preview| preview.item == (self.page, id))
            && let Some(row) = self.matching_list_item(id).cloned()
            && let Some(preview) = &mut self.reader_row
        {
            preview.update(row);
        }
    }
    fn file_viewed(&self, id: u64, path: &str) -> Option<bool> {
        let value = self.value(&Key::Viewed(id))?;
        let pages = value
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(value));
        pages
            .iter()
            .find_map(|page| {
                array(&page["data"]["repository"]["pullRequest"]["files"], "nodes")
                    .iter()
                    .find(|file| string(file, "path") == path)
                    .map(|file| string(file, "viewerViewedState") == "VIEWED")
            })
            // Gitea, Forgejo and GitLab keep viewed files on this computer and list only the
            // viewed ones: a file not listed is not viewed yet.
            .or_else(|| (!self.read_only()).then_some(false))
    }
    fn review_threads(&self, id: u64) -> Vec<&Value> {
        let Some(value) = self.value(&Key::Threads(id)) else {
            return Vec::new();
        };
        let pages = value
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(value));
        pages
            .iter()
            .flat_map(|page| {
                array(
                    &page["data"]["repository"]["pullRequest"]["reviewThreads"],
                    "nodes",
                )
            })
            .collect()
    }
    fn selected_file<'a>(&'a self, id: u64, item: &'a Value) -> &'a str {
        self.selected_files
            .get(&id)
            .map(String::as_str)
            .filter(|path| {
                array(item, "files")
                    .iter()
                    .any(|file| string(file, "path") == *path)
            })
            .unwrap_or_else(|| {
                array(item, "files")
                    .first()
                    .map(|file| string(file, "path"))
                    .unwrap_or("")
            })
    }
    // Reconcile only pending reads. The active request may finish into its keyed
    // cache, and navigation must never cancel or discard a confirmed write.
    /// Whether the screen still shows what a read is for.
    fn wanted(&self, key: &Key) -> bool {
        match key {
            Key::Write | Key::WorktreeWrite(_) | Key::Repository | Key::PullRequestDefaults => true,
            // The unread badge is read behind every forge page.
            Key::Notifications => self.page != 0,
            Key::List(..) | Key::Inbox(..) => {
                matches!(self.page, 1 | 2)
                    && (*key == self.list_key()
                        || self.fresh.live_key.as_ref() == Some(key)
                        || self.section_keys().contains(key))
            }
            Key::Item(page, id) => *page == self.page && *id == self.number(),
            Key::Timeline(id) => {
                self.page == 2 && *id == self.number() && matches!(self.pr_tab, 0 | 4)
            }
            Key::IssueTimeline(id) => self.page == 1 && *id == self.number(),
            Key::Threads(id) => {
                self.page == 2 && *id == self.number() && matches!(self.pr_tab, 0 | 3 | 4 | 5)
            }
            Key::Viewed(id) => self.page == 2 && self.pr_tab == pr::FILES && *id == self.number(),
            Key::Diff(id) => {
                self.page == 2
                    && *id == self.number()
                    && (self.pr_tab == pr::FILES || self.wants_suggestion_patch(*id))
            }
            Key::Commit(sha) => {
                self.page == 2 && self.pr_tab == 1 && self.selected_commit.as_ref() == Some(sha)
            }
            Key::Workflows => self.page == 3,
            // Notifications reads the newest runs for its check-suite rows.
            Key::Runs(id) => {
                self.page == 3 && *id == self.workflow_id() || *id == 0 && self.notify_wants_runs()
            }
            Key::Run(id, attempt) => {
                self.page == 3
                    && Some(*id) == self.run_id
                    && (*attempt == self.attempt || self.wanted_attempts().contains(attempt))
                    || self.check_wants(key)
            }
            Key::Workflow(id, revision) => {
                self.page == 3
                    && revision.is_empty()
                    && (*id == self.workflow_id() || self.pending_dispatch() == Some(*id))
            }
            Key::Log(id) => self.wanted_logs().contains(id) || self.check_wants(key),
            Key::Artifacts(id) => self.wanted_artifacts() == Some(*id),
            Key::ArtifactFiles(id) => self.wanted_artifact_files() == Some(*id),
            // The warm worker's; never queued here.
            Key::RowChecks(_) => false,
        }
    }
    fn wanted_read(&self, request: &Request) -> bool {
        self.request_is_current(request) && self.wanted(&request.key)
    }

    fn reconcile_reads(&mut self) {
        let mut queue = std::mem::take(&mut self.queue);
        let dropped = queue
            .iter()
            .filter(|request| !self.wanted_read(request))
            .map(|request| request.key.clone())
            .collect::<Vec<_>>();
        for key in dropped {
            // A dropped background check is asked again when the screen comes back to it.
            self.fresh.uncheck(&key);
        }
        queue.retain(|request| self.wanted_read(request));
        // A detail read for a row the cursor has left is abandoned: its lane takes the
        // next read as soon as its worker stops instead of after a stale answer.
        let abandoned = self
            .active
            .requests()
            .filter(|request| {
                matches!(
                    request.key,
                    Key::Item(..)
                        | Key::Timeline(_)
                        | Key::IssueTimeline(_)
                        | Key::Threads(_)
                        | Key::Diff(_)
                        | Key::Viewed(_)
                        | Key::Commit(_)
                ) && !self.wanted_read(request)
            })
            .map(|request| request.key.clone())
            .collect::<Vec<_>>();
        for key in abandoned {
            self.active.cancel(&key);
            self.fresh.uncheck(&key);
        }
        // Stable ordering keeps writes safe and lets the visible body/source win
        // over list refreshes, activity, threads and viewed-state annotations.
        // A read somebody waits for goes ahead of every cached entry's check.
        queue.make_contiguous().sort_by_key(|request| {
            let rank = match request.key {
                Key::Write | Key::WorktreeWrite(_) | Key::Repository => 0,
                _ if self.fresh.live_key.as_ref() == Some(&request.key) => 0,
                Key::PullRequestDefaults => 1,
                Key::Item(..) | Key::Diff(_) | Key::Commit(_) | Key::Run(..) | Key::Log(_) => 2,
                Key::Workflow(_, _) if self.run_id.is_none() => 2,
                Key::List(..) | Key::Inbox(..) if request.key != self.list_key() => 5,
                Key::List(..) | Key::Inbox(..) | Key::Workflows | Key::Runs(_) => 3,
                Key::Notifications if self.page != notifications::PAGE => 6,
                _ => 4,
            };
            (self.fresh.implicit.contains(&request.key), rank)
        });
        self.queue = queue;
    }
    fn ensure(&mut self, refresh: bool) {
        // While `j`/`k` move through the list the reader paints what the cache holds; the
        // forge is asked once the cursor dwells on a row.
        self.fresh.holding = !refresh && self.cursor_moving();
        self.ensure_reads(refresh);
        self.fresh.holding = false;
        self.reconcile_reads();
    }
    fn ensure_reads(&mut self, refresh: bool) {
        self.sync_inbox_repository();
        if self.page == 0 {
            return;
        }
        // A cached repository still goes through `enqueue`, which checks it once it is stale: a
        // disk hit that landed after a poll's budget fills the key without its check being sent.
        let cached = !self.repo.is_empty() && self.cache.contains_key(&Key::Repository);
        let target = if self.repo.is_empty() {
            ForgeTarget::remote()
        } else {
            self.target()
        };
        if self.repo.eq_ignore_ascii_case(self.list_repository()) {
            self.enqueue(
                Key::Repository,
                Op::Read(target, Read::Repository),
                refresh && !cached,
            );
        }
        if self.repo.is_empty() || !self.cache.contains_key(&Key::Repository) {
            return;
        }
        self.badge_read();
        self.actions_badge_read();
        match self.page {
            notifications::PAGE => self.notification_reads(refresh),
            1 | 2 => {
                self.enqueue(self.list_key(), self.list_read(self.list_limit()), refresh);
                // Every inbox section tab shows a count: the ones the shown list
                // cannot answer locally (`@me`) are read behind it. In a repository the
                // budget is one list read per visit, so a section's count comes from its
                // own cache once it has been opened (and from the open list otherwise).
                if self.inbox.enabled && self.value(&self.list_key()).is_some() {
                    for (key, op) in self.section_reads() {
                        self.enqueue(key, op, false);
                    }
                }
                let id = self.number();
                if id == 0
                    || self.inbox.enabled && self.opened.is_none() && self.list_item().is_none()
                {
                    return;
                }
                let kind = item_kind(self.page);
                let item = match kind {
                    ItemKind::Issue => Read::Issue(id),
                    ItemKind::PullRequest => Read::PullRequest(id),
                };
                self.enqueue(Key::Item(self.page, id), self.read(item), refresh);
                if self.page == 1 || matches!(self.pr_tab, 0 | 4) {
                    self.enqueue(
                        Key::timeline(kind, id),
                        self.read(Read::Timeline { kind, number: id }),
                        refresh,
                    );
                }
                if self.page == 2 {
                    if self.pr_tab == 1
                        && let Some(sha) = self.selected_commit.clone()
                    {
                        let read = self.read(Read::CommitDiff(sha.clone()));
                        self.enqueue(Key::Commit(sha), read, refresh);
                    }
                    if self.pr_tab == pr::FILES || self.wants_suggestion_patch(id) {
                        self.enqueue(Key::Diff(id), self.read(Read::Diff(id)), refresh);
                    }
                    if self.pr_tab == pr::FILES {
                        self.enqueue(Key::Viewed(id), self.read(Read::Viewed(id)), refresh);
                    }
                    if self.pr_tab == pr::CHECKS {
                        self.check_reads(refresh);
                    }
                    if !matches!(self.pr_tab, 0 | 3 | 4 | 5) {
                        return;
                    }
                    self.enqueue(Key::Threads(id), self.read(Read::Threads(id)), refresh);
                }
            }
            3 => {
                self.enqueue(Key::Workflows, self.read(Read::Workflows), refresh);
                let workflow = self.workflow_id();
                // A workflow's definition is read when `d` asks for it, not each time the
                // Workflows panel passes over it.
                if let Some(source) = self.pending_dispatch() {
                    self.enqueue(
                        Key::Workflow(source, String::new()),
                        self.read(Read::WorkflowSource {
                            id: source.into(),
                            reference: None,
                        }),
                        refresh,
                    );
                }
                self.enqueue(Key::Runs(workflow), self.runs_read(workflow), refresh);
                if let Some(id) = self.run_id {
                    self.enqueue(Key::Run(id, self.attempt), self.run_read(id), refresh);
                    for attempt in self.wanted_attempts() {
                        let read = self.read(Read::Run {
                            id: id.into(),
                            attempt: Some(attempt),
                        });
                        self.enqueue(Key::Run(id, attempt), read, refresh);
                    }
                    for job in self.wanted_logs() {
                        self.enqueue(Key::Log(job), self.read(Read::JobLog(job.into())), refresh);
                    }
                    if let Some(run) = self.wanted_artifacts() {
                        self.enqueue(
                            Key::Artifacts(run),
                            self.read(Read::Artifacts(run.into())),
                            refresh,
                        );
                    }
                    if let Some(artifact) = self.wanted_artifact_files() {
                        self.enqueue(
                            Key::ArtifactFiles(artifact),
                            self.read(Read::ArtifactFiles(artifact.into())),
                            refresh,
                        );
                    }
                }
            }
            _ => {}
        }
    }
    fn runs_read(&self, workflow: u64) -> Op {
        self.read(Read::Runs {
            filter: RunFilter {
                workflow: (workflow != 0).then(|| workflow.into()),
                ..RunFilter::default()
            },
            page: Page::first(100),
        })
    }
    fn run_read(&self, id: u64) -> Op {
        self.read(Read::Run {
            id: id.into(),
            attempt: (self.attempt > 0).then_some(self.attempt),
        })
    }
    pub fn poll(&mut self) -> bool {
        self.fresh.disk_until = None;
        // Actions re-reads running work every 8 s; `DUSTY_FORGE_ACTIONS_POLL_SECS` stretches
        // it (a read-only smoke against a real forge sets an hour).
        static POLL: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
        let every = *POLL.get_or_init(|| {
            std::env::var("DUSTY_FORGE_ACTIONS_POLL_SECS")
                .ok()
                .and_then(|seconds| seconds.parse().ok())
                .map_or(
                    std::time::Duration::from_secs(8),
                    std::time::Duration::from_secs,
                )
        });
        if self.page == 3
            && self.refreshed_at.elapsed() >= every
            && self.active.idle()
            && self.queue.is_empty()
        {
            self.refreshed_at = std::time::Instant::now();
            if let Some(id) = self.run_id
                && self
                    .value(&Key::Run(id, self.attempt))
                    .is_some_and(|run| string(run, "status") != "completed")
            {
                self.enqueue_refresh(Key::Run(id, self.attempt), self.run_read(id));
            }
            for job in self.live_logs() {
                self.enqueue_refresh(Key::Log(job), self.read(Read::JobLog(job.into())));
            }
            let workflow = self.workflow_id();
            self.enqueue_refresh(Key::Runs(workflow), self.runs_read(workflow));
        }
        let mut changed = false;
        for (running, reply) in self.active.replies() {
            let request = running.request;
            if !self.accept_scope(&request.key, &running.scope) {
                changed = true;
                self.ensure(false);
                continue;
            }
            let refresh = matches!(request.key, Key::Write | Key::WorktreeWrite(_));
            match reply {
                ForgeReply::Written(write, result) => {
                    changed = true;
                    let Op::Write(target, _, account) = &request.op else {
                        unreachable!("a write receipt belongs to a write request");
                    };
                    if (!write.porcelain()
                        || matches!(write, Write::Develop { .. } | Write::SetProjects { .. }))
                        && account != &self.account
                    {
                        let sent = self.sent_review.take();
                        if let (Ok(_), Write::SubmitReview { number, .. }, Some(sent)) =
                            (&result, &write, sent)
                            && self
                                .clear_sent_review_drafts(target, *number, &sent)
                                .is_err()
                        {
                            self.notice =
                                "Review sent. Couldn't update saved review drafts.".into();
                            self.notice_error = true;
                        }
                        if let Err(error) = result {
                            self.notice = self.explain(&error.to_string()).line();
                            self.notice_error = true;
                        }
                        self.ensure(false);
                        continue;
                    }
                    let same_target = self.is_current_repository(target);
                    if let Some(host) = &target.host {
                        self.accounts.observe(host, result.as_ref().err());
                    }
                    if let Ok(receipt) = &result
                        && same_target
                    {
                        for read in &receipt.invalidates {
                            if let Read::Timeline { kind, number } = read {
                                let key = Key::timeline(*kind, *number);
                                // The visible reader refreshes below. An off-screen reader's
                                // cached conversation must not outlive a write to that item.
                                if !self.wanted(&key) {
                                    self.cache.remove(&key);
                                    self.fresh.meta.remove(&key);
                                }
                            }
                        }
                    }
                    self.written(&write, result.map_err(|error| error.to_string()), target);
                    self.ensure(refresh);
                }
                ForgeReply::Fetched(_, routing_host, result, account) => {
                    changed = true;
                    self.apply(request, routing_host, result, account, false);
                }
                _ => {}
            }
        }
        self.reconcile_reads();
        changed |= self.start_reads();
        changed |= self.poll_fresh();
        self.poll_pr_form();
        changed |= self.poll_features();
        if self.page == 3 {
            self.poll_actions();
        }
        // Repaint once as work crosses the delay, even if no key or reply arrives.
        let now = Instant::now();
        let previous = std::mem::replace(&mut self.progress_checked, now);
        changed
            || self.read_starts().any(|(_, started)| {
                let due = started + super::READ_PROGRESS_DELAY;
                previous < due && due <= now
            })
    }
    /// Start what the queue holds on the free lanes, in its order.
    ///
    /// - A write runs alone: it waits for every lane to empty, and nothing behind it starts
    ///   until it is answered, so writes never overlap each other or a read of what they change.
    /// - A background check (`fresh.implicit`) never takes the last free lane: the read the user
    ///   is waiting for always finds one.
    fn start_reads(&mut self) -> bool {
        let mut changed = false;
        let mut at = 0;
        while at < self.queue.len() && !self.active.writing() {
            let free = self.active.free();
            if free == 0 {
                break;
            }
            let request = &self.queue[at];
            if !self.request_is_current(request) {
                let request = self.queue.remove(at).expect("in range");
                self.fresh.uncheck(&request.key);
                changed = true;
                continue;
            }
            if matches!(request.op, Op::Write(..)) {
                if !self.active.idle() || free < self.active.count() {
                    break;
                }
            } else if self.fresh.implicit.contains(&request.key) && free <= self.active.reserve() {
                at += 1;
                continue;
            }
            let request = self.queue.remove(at).expect("in range");
            let conditional = match &request.op {
                Op::Read(_, read) => self.conditional(&request.key, read),
                Op::Write(..) => Default::default(),
            };
            let scope = (self.host.clone(), self.repo.clone(), self.scope_epoch);
            let background = self.fresh.implicit.contains(&request.key);
            let account = self.validation_account(&request.key);
            if let Err((request, error)) = self.active.start(
                self.root.clone(),
                request,
                (account, conditional),
                scope,
                background,
            ) {
                if let Op::Write(target, write, _) = &request.op {
                    // A write that never started still has to settle its draft and cache state.
                    self.written(write, Err(error), target);
                } else if self.cache.get(&request.key).is_some_and(Result::is_ok) {
                    let age = self
                        .fresh
                        .meta
                        .get(&request.key)
                        .and_then(|meta| meta.fetched.elapsed().ok());
                    self.notice = self.stale_notice(&error, age);
                } else {
                    self.notice = self.explain(&error).line();
                    self.cache.insert(request.key, Err(error));
                }
                self.notice_error = true;
            }
            changed = true;
        }
        if self.queue.is_empty() && self.active.idle() {
            self.account_recheck = None;
        }
        if changed && self.page == 3 {
            self.invalidate_run_tree();
        }
        changed
    }
    /// A confirmed write finished: notice, draft and queue bookkeeping.
    fn written(
        &mut self,
        write: &Write,
        result: Result<crate::forge::request::Receipt, String>,
        target: &ForgeTarget,
    ) {
        let same_target = self.is_current_repository(target);
        let close_step = self.close_with_comment.take();
        let sent = self.sent_review.take();
        match result {
            Ok(receipt) => {
                self.actions_written(write, &receipt.summary, same_target);
                self.settle(true);
                self.notice_error = false;
                if let Write::CreatePullRequest(pr) = write {
                    self.change_repository(pr.base_repository.clone(), self.host.clone());
                    self.cache.clear();
                    if let Some((ItemKind::PullRequest, number)) = receipt.created_item {
                        self.opened = Some((2, number));
                        self.focus = 2;
                        self.detail_cursor = 0;
                    }
                    self.notice = receipt.web_url.unwrap_or_default();
                } else {
                    self.notice = if matches!(write, Write::OpenInBrowser { .. }) {
                        "Opened in browser".into()
                    } else if target.host.as_deref() == Some(self.host.as_str())
                        && let Some(receipt) = self.notification_written(write)
                    {
                        receipt
                    } else if matches!(write, Write::DownloadArtifact { .. } | Write::CancelRun(_))
                    {
                        // Nothing was saved on the forge: the run header says it (the
                        // receipt, `Cancellation requested`).
                        String::new()
                    } else if let Write::SetState {
                        kind, number, open, ..
                    } = write
                    {
                        let page = if *kind == ItemKind::Issue { 1 } else { 2 };
                        if same_target {
                            if self.page == page && self.focus == 2 && self.number() == *number {
                                // The next list read may remove this row, but not the open reader.
                                self.opened = Some((page, *number));
                                if let Some(row) = self.list_item().cloned() {
                                    let mut preview = ReaderPreview {
                                        item: (page, *number),
                                        row: Value::Null,
                                        confirmed_open: Some(*open),
                                    };
                                    preview.update(row);
                                    self.reader_row = Some(preview);
                                }
                            }
                            if let Some(Ok(reply)) = self.cache.get_mut(&Key::Item(page, *number)) {
                                reply.value["state"] = if *open { "OPEN" } else { "CLOSED" }.into();
                                reply.text = reply.value.to_string();
                            }
                        }
                        let verb = if *open { "Reopened" } else { "Closed" };
                        if same_target {
                            format!("{verb} {}{number}", self.sigil(page == 2))
                        } else {
                            let repo = target.repo.as_deref().unwrap_or_default();
                            let kind = target.host.as_deref().and_then(Self::forge_kind_for_host);
                            let sigil = if page == 2 {
                                crate::forge::capability::terms_for(kind).pr_glyph
                            } else {
                                "#"
                            };
                            format!("{verb} {repo}{sigil}{number}")
                        }
                    } else if let Write::SubmitReview { number, drafts, .. } = write
                        && !drafts.is_empty()
                    {
                        if let Some(sent) = sent
                            && self
                                .clear_sent_review_drafts(target, *number, &sent)
                                .is_err()
                        {
                            self.notice_error = true;
                            "Review sent. Couldn't update saved review drafts.".into()
                        } else {
                            format!(
                                "Review sent with {} inline comment{}",
                                drafts.len(),
                                if drafts.len() == 1 { "" } else { "s" }
                            )
                        }
                    } else {
                        let kind = self.forge_kind();
                        format!(
                            "Saved on {}",
                            kind.unwrap_or(crate::forge::provider::ProviderKind::GitHub)
                                .name()
                        )
                    };
                }
                self.queue.retain(|request| {
                    matches!(
                        request.key,
                        Key::Write
                            | Key::WorktreeWrite(_)
                            | Key::Repository
                            | Key::PullRequestDefaults
                    )
                });
                if let Some(CloseWithComment::Posting(close)) = close_step {
                    self.close_with_comment = Some(CloseWithComment::Closing);
                    self.enqueue_write(*close);
                    self.notice = "Comment posted. Closing issue…".into();
                } else if let Some(draft) = self.writing_draft.take()
                    && !draft.keep_after_success()
                {
                    self.drafts.remove(draft.key());
                }
            }
            Err(error) => {
                self.settle(false);
                self.notice_error = true;
                let draft = self.writing_draft.take();
                if matches!(close_step, Some(CloseWithComment::Closing)) {
                    // A retry must not send the comment that already reached the forge.
                    if let Some(comment) = draft
                        .as_ref()
                        .and_then(|draft| self.drafts.get_mut(draft.key()))
                        .and_then(|values| values.last_mut())
                    {
                        comment.clear();
                    }
                    self.notice = format!(
                        "Comment posted. Couldn't confirm the close. {}",
                        self.explain(&error).headline,
                    );
                    return;
                }
                let has_draft = draft
                    .as_ref()
                    .and_then(|draft| self.drafts.get(draft.key()))
                    .is_some_and(|values| values.iter().any(|value| !value.trim().is_empty()));
                self.notice = if let Some(notice) = self.notification_write_error(write, &error) {
                    notice
                } else if matches!(write, Write::OpenInBrowser { .. })
                    && !crate::forge::sandbox::active()
                {
                    // Real opener errors need plain wording. In practice, keep the
                    // specific explanation that the forge has no web pages.
                    if has_draft {
                        "Couldn't open the browser. Your draft is kept.".into()
                    } else {
                        "Couldn't open the browser.".into()
                    }
                } else {
                    let headline = self.explain(&error).headline;
                    if has_draft {
                        format!("{headline} · your draft is kept")
                    } else {
                        headline
                    }
                };
                if let Some(WritingDraft::BrowserPr { page, .. }) = draft
                    && has_draft
                    && same_target
                    && self.page == page
                    && self.ready_form.is_none()
                    && let Ok(Some(form)) = self.web_pr_form()
                {
                    self.compose.web_pr_error = Some(self.notice.clone());
                    self.ready_form = Some(form);
                }
            }
        }
    }
    fn draft_key(&self, action: &Action) -> String {
        if let Action::Scoped {
            host, repo, action, ..
        } = action
        {
            return format!("{host}/{repo}/0/{action:?}");
        }
        let page = if matches!(
            action,
            Action::Filter | Action::Views | Action::SaveView(..) | Action::DeleteView(_)
        ) {
            self.page
        } else {
            0
        };
        let (host, repo) = match action {
            Action::Reply { host, repo, .. } => (host.as_str(), repo.as_str()),
            _ if self.inbox.enabled
                && matches!(
                    action,
                    Action::Filter | Action::Views | Action::SaveView(..) | Action::DeleteView(_)
                ) =>
            {
                (self.host.as_str(), "*")
            }
            _ => (self.host.as_str(), self.repo.as_str()),
        };
        let query = if matches!(action, Action::SaveView(..)) {
            format!("/{:?}", self.list_key())
        } else {
            String::new()
        };
        format!("{host}/{repo}/{page}/{action:?}{query}")
    }
    pub fn save_draft(&mut self, action: &Action, values: Vec<String>) {
        if !matches!(
            action,
            Action::ConfirmPullRequest(_) | Action::Views | Action::Facets | Action::DeleteView(_)
        ) {
            self.drafts.insert(self.draft_key(action), values);
        }
    }
    fn form(&self, title: &str, action: Action, mut fields: Vec<Field>) -> Form {
        if let Some(draft) = self.drafts.get(&self.draft_key(&action)) {
            for (field, value) in fields.iter_mut().zip(draft) {
                if !field.read_only {
                    field.input.input = value.clone();
                    field.input.cursor = value.len();
                }
            }
        }
        let context = if self.inbox.enabled {
            if action.item_scoped() {
                format!(
                    "{}/{} · {} #{}",
                    self.host,
                    self.repo,
                    if self.page == 1 { "Issue" } else { "PR" },
                    self.number()
                )
            } else {
                format!("{} · inbox", self.host)
            }
        } else if matches!(
            action,
            Action::CreatePullRequest | Action::ConfirmPullRequest(_)
        ) {
            self.host.clone()
        } else if matches!(
            action,
            Action::Cancel(_) | Action::Rerun(_) | Action::Approve(_) | Action::Dispatch(_)
        ) {
            // A run sheet names the run as its header does; the repository is above it.
            String::new()
        } else {
            self.repo.clone()
        };
        let run_write = matches!(
            action,
            Action::Cancel(_)
                | Action::Rerun(_)
                | Action::Approve(_)
                | Action::Dispatch(_)
                | Action::Download(..)
        );
        let scope = if run_write {
            Some(inbox::Target {
                host: self.host.clone(),
                repo: self.repo.clone(),
                page: self.page,
                number: self.number(),
            })
        } else if action.item_scoped() {
            self.selected_item_target()
        } else {
            None
        };
        let action = if let Some(inbox::Target {
            host,
            repo,
            page,
            number,
        }) = scope
        {
            Action::Scoped {
                host,
                repo,
                page,
                number,
                action: Box::new(action),
            }
        } else {
            action
        };
        Form {
            title: if context.is_empty() {
                title.to_owned()
            } else {
                format!("{title} · {context}")
            },
            action: FormAction::Github(action),
            fields,
            selected: 0,
            focus_moved: false,
        }
    }
    pub fn event(
        &mut self,
        key: &KeyEvent,
        write_refusal: Option<&str>,
    ) -> Result<Option<Form>, String> {
        let page = self.page;
        let was_reading = self.focus == 2;
        let result = self.handle_key(key, write_refusal);
        if was_reading && self.page == page && self.focus != 2 && self.opened.is_some() {
            self.return_to_list();
        } else if !was_reading
            && self.page == page
            && self.focus == 2
            && self.opened.is_none()
            && let Some(row) = self.list_item()
        {
            let target = (page, number(row, "number"));
            self.reader_row = Some(ReaderPreview {
                item: target,
                row: row.clone(),
                confirmed_open: None,
            });
            self.opened = Some(target);
        }
        result
    }

    fn handle_key(
        &mut self,
        key: &KeyEvent,
        write_refusal: Option<&str>,
    ) -> Result<Option<Form>, String> {
        self.fresh.disk_until = None;
        if std::mem::take(&mut self.notice_transient) {
            self.notice.clear();
        }
        if key.code == KeyCode::Escape && self.pending_pr {
            self.pending_pr = false;
            self.notice.clear();
            return Ok(None);
        }
        // In a run's drilldown (or typing a find) `a` is attempts, not accounts.
        let actions_first = !self.accounts.open
            && (self.actions_typing()
                || self.page == 3 && (self.actions_drilled() || self.leader_pending));
        if !actions_first && let Some(handled) = self.accounts_key(key) {
            return handled;
        }
        if self.page == notifications::PAGE {
            return self.notification_key(key);
        }
        if self.page == 3
            && let Some(handled) = self.actions_key(key, write_refusal)
        {
            return handled;
        }
        if actions_first && let Some(handled) = self.accounts_key(key) {
            return handled;
        }
        // The shared key table (`keymap.rs`): `Space e` hides the list beside the pull
        // request and issue readers (the reader takes the width) and brings it back.
        if matches!(self.page, 1 | 2) {
            match self.chord_key(key) {
                keymap::Step::Wait | keymap::Step::Cancel => return Ok(None),
                keymap::Step::Run(keymap::Named::ToggleSidebar) => {
                    self.toggle_sidebar();
                    if self.sidebar_hidden() && self.focus != 2 {
                        self.last_list = self.focus;
                        self.focus = 2;
                    }
                    return Ok(None);
                }
                // lazygit's Space: what Enter does here.
                keymap::Step::Run(keymap::Named::Toggle) => {
                    return self.event(&KeyEvent::plain(KeyCode::Enter), write_refusal);
                }
                keymap::Step::Pass => {}
            }
        }
        if self.focus == 2 && self.reading && !key.modifiers.control {
            match key.code {
                // The first step shows the cursor where reading left it.
                KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k') => {
                    self.reading = false;
                    return Ok(None);
                }
                // Nothing is selected, so there is nothing to activate yet.
                KeyCode::Enter => return Ok(None),
                KeyCode::Tab
                | KeyCode::Home
                | KeyCode::End
                | KeyCode::PageUp
                | KeyCode::PageDown => {
                    self.reading = false;
                }
                _ => {}
            }
        }
        if self.focus == 2 && key.modifiers.control && key.code == KeyCode::Char('l') {
            self.reading = false;
        }
        if let Some(form) = self.detail_find_key(key) {
            return Ok(Some(form));
        }
        if self.step_or_clear_detail_find(key) {
            return Ok(None);
        }
        if self.focus == 2
            && !key.modifiers.control
            && matches!(
                key.code,
                KeyCode::Home
                    | KeyCode::End
                    | KeyCode::PageDown
                    | KeyCode::PageUp
                    | KeyCode::Tab
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Char('h' | 'j' | 'k' | 'l')
            )
        {
            // Moving leaves the find match: its highlight and caret.
            self.detail_find.leave_match();
        }
        if matches!(self.page, 1 | 2)
            && self.number() == 0
            && !key.modifiers.control
            && (matches!(
                key.code,
                KeyCode::Char('C' | 'c' | 'e' | 'o' | 'x' | 'X' | 'l' | 'a' | 'm' | 'M')
            ) || self.page == 2
                && (matches!(key.code, KeyCode::Char('r' | 'w' | 'd' | 'f'))
                    || self.focus == 2 && key.code == KeyCode::Char('v')))
        {
            return Ok(None);
        }
        if let Some(result) = self.conversation_key(key) {
            return result;
        }
        if key.modifiers.control {
            match key.code {
                KeyCode::Char('h' | 'H') if self.focus == 2 && !key.modifiers.alt => {
                    self.focus = self.last_list;
                }
                KeyCode::Char('l' | 'L') if self.focus < 2 && !key.modifiers.alt => {
                    self.focus = 2;
                }
                KeyCode::Char('n') if !key.modifiers.alt && matches!(self.page, 1 | 2) => {
                    self.load_more();
                }
                _ if matches!(self.page, 1 | 2) => {
                    self.focus_exit = control_direction(key);
                }
                _ => {}
            }
        } else {
            if matches!(self.page, 1 | 2)
                && !key.modifiers.alt
                && let Some(result) = self.forge_key(key, write_refusal)
            {
                return result;
            }
            match key.code {
                KeyCode::Char('q') => return Err("close".into()),
                // A reader opened from Notifications goes back there.
                KeyCode::Escape if self.focus == 2 && self.notify.back => {
                    self.back_to_notifications()
                }
                KeyCode::Escape if self.focus == 2 => {
                    self.focus = self.last_list;
                }
                KeyCode::Char('i') if matches!(self.page, 1 | 2) => self.toggle_inbox()?,
                KeyCode::Char('o') if matches!(self.page, 1 | 2) => {
                    return self.activate(Action::Browser(self.page, self.number()));
                }
                KeyCode::Char('r') => {
                    if self.writing() {
                        return Err("Wait for the confirmed operation before refreshing".into());
                    }
                    self.notice.clear();
                    self.notice_error = false;
                    self.ensure(true);
                }
                KeyCode::Char('/') => return self.activate(Action::Filter),
                KeyCode::Char('v') if self.page < 3 => return self.activate(Action::Views),
                // GitHub's list header: the Open/Closed toggle and the filter menus.
                KeyCode::Char('s') if self.page < 3 && self.focus != 2 => self.toggle_state()?,
                KeyCode::Char('F') if self.page < 3 => return self.activate(Action::Facets),
                KeyCode::Char('S') if self.page < 3 => return self.save_view_form().map(Some),
                KeyCode::Char('D') if self.page < 3 => return self.delete_view_form().map(Some),
                KeyCode::Char(',' | '.') if self.page < 3 => {
                    self.cycle_view(key.code == KeyCode::Char('.'))?;
                }
                KeyCode::Char('n') if self.page == 1 => return self.activate(Action::CreateIssue),
                KeyCode::Char('n') if self.page == 2 => {
                    return self.activate(Action::CreatePullRequest);
                }
                KeyCode::Home if self.focus == 2 => self.detail_cursor = 0,
                KeyCode::End if self.focus == 2 => {
                    self.detail_cursor = self.detail_rows.len().saturating_sub(1)
                }
                KeyCode::PageDown if self.focus == 2 => {
                    self.detail_cursor = self
                        .detail_cursor
                        .saturating_add(20)
                        .min(self.detail_rows.len().saturating_sub(1))
                }
                KeyCode::PageUp if self.focus == 2 => {
                    self.detail_cursor = self.detail_cursor.saturating_sub(20)
                }
                KeyCode::Char('c') if self.page < 3 => {
                    let action = if self.focus == 2 {
                        self.detail_rows
                            .get(self.detail_cursor)
                            .and_then(|row| {
                                row.reply.as_ref().or_else(|| {
                                    row.action
                                        .as_ref()
                                        .filter(|action| matches!(action, Action::Inline { .. }))
                                })
                            })
                            .cloned()
                    } else {
                        None
                    };
                    return self
                        .activate(action.unwrap_or(Action::Comment(self.page, self.number())));
                }
                KeyCode::Char('f') if self.page == 2 && self.pr_tab == 3 => {
                    return self.activate(Action::Files(self.number()));
                }
                KeyCode::Char('e') if self.page < 3 => {
                    return self.activate(Action::Edit(self.page, self.number()));
                }
                KeyCode::Char('H' | 'L') if self.page == 2 => {
                    let tab =
                        (self.pr_tab + if key.code == KeyCode::Char('L') { 1 } else { 3 }) % 4;
                    return self.activate(Action::PrTab(tab));
                }
                KeyCode::Char('h') | KeyCode::Left if self.focus == 2 => {
                    self.horizontal = self.horizontal.saturating_sub(8)
                }
                KeyCode::Char('l') | KeyCode::Right if self.focus == 2 => {
                    self.horizontal = self.horizontal.saturating_add(8).min(4096)
                }
                KeyCode::Char('1') => self.focus = 0,
                KeyCode::Char('2') if self.page == 3 => self.focus = 1,
                KeyCode::Tab => {
                    if self.focus != 2 {
                        self.last_list = self.focus;
                        self.focus = 2;
                    }
                    let actions = self
                        .detail_rows
                        .iter()
                        .enumerate()
                        .filter_map(|(i, row)| row.action.as_ref().map(|_| i))
                        .collect::<Vec<_>>();
                    if !actions.is_empty() {
                        self.detail_cursor = if key.modifiers.shift {
                            *actions
                                .iter()
                                .rev()
                                .find(|&&i| i < self.detail_cursor)
                                .unwrap_or(actions.last().unwrap())
                        } else {
                            *actions
                                .iter()
                                .find(|&&i| i > self.detail_cursor)
                                .unwrap_or(&actions[0])
                        };
                    }
                }
                KeyCode::Char('j')
                | KeyCode::Down
                | KeyCode::Char('k')
                | KeyCode::Up
                | KeyCode::Home
                | KeyCode::End
                | KeyCode::PageDown
                | KeyCode::PageUp => {
                    let delta = match key.code {
                        KeyCode::Home => isize::MIN,
                        KeyCode::End => isize::MAX,
                        KeyCode::PageDown => 20,
                        KeyCode::PageUp => -20,
                        KeyCode::Char('j') | KeyCode::Down => 1,
                        _ => -1,
                    };
                    if self.focus == 2 {
                        // A wrapped diff line is one stop: `j` steps past its rows.
                        let from = if delta > 0 {
                            files::line_end(&self.detail_rows, self.detail_cursor)
                        } else {
                            self.detail_cursor
                        };
                        let to = from
                            .saturating_add_signed(delta)
                            .min(self.detail_rows.len().saturating_sub(1));
                        self.detail_cursor = files::line_start(&self.detail_rows, to);
                    } else if self.page < 3 {
                        self.opened = None;
                        self.selected_commit = None;
                        let max = self.items().len().saturating_sub(1);
                        let at = self.page - 1;
                        self.selected[at] = self.selected[at].saturating_add_signed(delta).min(max);
                        self.detail_cursor = 0;
                        self.detail_scroll = 0;
                        self.horizontal = 0;
                        self.detail_rows.clear();
                        self.reveal_file = self.page == 2 && self.pr_tab == 3;
                        self.ensure(false);
                    } else if self.focus == 0 {
                        self.workflow_selected = self
                            .workflow_selected
                            .saturating_add_signed(delta)
                            .min(self.workflows().len());
                        self.run_selected = 0;
                        self.run_id = None;
                        self.detail_cursor = 0;
                        self.ensure(false);
                    } else {
                        self.run_selected = self
                            .run_selected
                            .saturating_add_signed(delta)
                            .min(self.runs().len().saturating_sub(1));
                        self.run_id = self
                            .runs()
                            .get(self.run_selected)
                            .map(|run| number(run, "databaseId"));
                        self.attempt = 0;
                        self.detail_cursor = 0;
                        self.ensure(false);
                    }
                }
                KeyCode::Enter => {
                    if self.focus == 2 {
                        if let Some(action) = self
                            .detail_rows
                            .get(self.detail_cursor)
                            .and_then(|row| row.action.clone())
                        {
                            if matches!(action, Action::Viewed(..))
                                && let Some(reason) = write_refusal
                            {
                                return Err(reason.into());
                            }
                            return self.activate(action);
                        }
                    } else {
                        if matches!(self.page, 1 | 2) && self.list_row().is_none() {
                            return Ok(None);
                        }
                        if self.page == 3 && self.focus == 1 {
                            self.run_id = self
                                .runs()
                                .get(self.run_selected)
                                .map(|run| number(run, "databaseId"));
                            self.attempt = 0;
                            self.ensure(false);
                        }
                        self.last_list = self.focus;
                        self.focus = 2;
                        if self.page != 1 {
                            self.detail_cursor = 0;
                        }
                        // A reader opened from its top reads; one the user already moved
                        // through comes back with its cursor where it was.
                        self.reading = self.page < 3 && self.detail_cursor == 0;
                    }
                }
                _ => {}
            }
        }
        if self.focus < 2 {
            self.last_list = self.focus;
        }
        Ok(None)
    }
}
/// Pull requests and Issues paint on the shell (`paint.rs`); Actions on `runs.rs`.
pub(in crate::screen) fn frame(
    app: &mut super::GitScreen,
    width: u16,
    height: u16,
) -> crate::ui::Frame {
    if matches!(app.github.page, 1 | 2) {
        paint::frame(app, width, height)
    } else if app.github.page == notifications::PAGE {
        notifications::frame(app, width, height)
    } else {
        runs::frame(app, width, height)
    }
}
fn string<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}
/// Clamp a cursor to the visible list, without inventing a row when it is empty.
fn visible_index(len: usize, index: usize) -> Option<usize> {
    Some(index.min(len.checked_sub(1)?))
}

fn number(value: &Value, key: &str) -> u64 {
    value[key].as_u64().unwrap_or(0)
}
fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map(Vec::as_slice).unwrap_or_default()
}
fn login(value: &Value) -> &str {
    value["author"]["login"]
        .as_str()
        .or_else(|| value["user"]["login"].as_str())
        .or_else(|| value["actor"]["login"].as_str())
        .unwrap_or("unknown")
}

#[cfg(test)]
mod list_tests {
    use super::*;
    use crate::screen::GitScreen;

    #[test]
    fn gitlab_tab_names_are_set_before_repository_discovery() {
        let directory = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(directory.path()).unwrap();
        repo.remote("origin", "git@gitlab.com:group/repo.git")
            .unwrap();

        let workspace = Workspace::new(directory.path().to_path_buf());
        assert!(workspace.host.is_empty());
        assert_eq!(
            workspace.tab_names(),
            ("Merge requests", "Pipelines", "To-dos")
        );
    }

    #[test]
    fn advertised_commit_base_keeps_the_gitlab_fallback_before_detection() {
        let mut workspace = Workspace::new(PathBuf::new());
        workspace.host = "gitlab.cached-forge.example".into();
        workspace.repo = "o/r".into();
        workspace.cache.insert(
            Key::Repository,
            Ok(Reply {
                text: String::new(),
                value: serde_json::json!({
                    "nameWithOwner": "o/r",
                    "url": "https://forge.example/o/r",
                }),
            }),
        );
        assert_eq!(workspace.forge_kind(), None);
        assert_eq!(
            workspace.advertised_checkout_base("https://gitlab.cached-forge.example/o/r"),
            Some(("https://forge.example/o/r".into(), true))
        );
    }

    fn cached_workspace() -> Workspace {
        let mut workspace = Workspace::new(PathBuf::new());
        workspace.page = 1;
        workspace.host = "github.com".into();
        workspace.repo = "example/demo".into();
        workspace.cache.insert(
            Key::Repository,
            Ok(Reply {
                text: String::new(),
                value: Value::Null,
            }),
        );
        let key = workspace.list_key();
        workspace.cache.insert(
            key.clone(),
            Ok(Reply {
                text: String::new(),
                value: Value::Array(
                    (1..=100)
                        .map(|id| serde_json::json!({"number":id}))
                        .collect(),
                ),
            }),
        );
        workspace.list_limits.insert(key, 100);
        workspace
    }

    fn press(app: &mut GitScreen, key: KeyEvent) {
        app.event(crate::ui::UiEvent::Key {
            key,
            kind: crate::ui::KeyInputKind::Press,
        });
    }

    fn item_screen(page: usize) -> (tempfile::TempDir, GitScreen) {
        let root = tempfile::tempdir().unwrap();
        git2::Repository::init(root.path()).unwrap();
        let mut app = GitScreen::open(root.path()).unwrap();
        app.page = page;
        app.github = cached_workspace();
        app.github.root = root.path().into();
        app.github.active = lanes::Lanes::dry();
        app.github.fresh = fresh::Fresh::with(Some(std::sync::Arc::new(
            crate::forge::cache::Cache::at(root.path().join("forge-cache")),
        )));
        app.github.page = page;
        let item =
            |number, title| serde_json::json!({"number": number, "title": title, "state": "OPEN"});
        let first = item(16, "Issue being read");
        let second = item(14, "Unrelated issue");
        for (key, value) in [
            (app.github.list_key(), serde_json::json!([first, second])),
            (Key::Item(page, 16), first),
            (Key::Item(page, 14), second),
        ] {
            app.github.cache.insert(
                key,
                Ok(Reply {
                    text: value.to_string(),
                    value,
                }),
            );
        }
        (root, app)
    }

    #[test]
    fn zero_issue_or_pr_filter_replaces_the_previous_preview() {
        for (page, empty) in [
            (1, "No issues match this filter"),
            (2, "No pull requests match this filter"),
        ] {
            let (_root, mut app) = item_screen(page);
            assert!(
                app.frame(120, 30)
                    .grid
                    .row_text(2)
                    .contains("Issue being read")
            );
            press(&mut app, KeyEvent::character('/'));
            app.event(crate::ui::UiEvent::Paste("zzz-no-match".into()));
            let editing = app.frame(120, 30);
            assert!(editing.grid.row_text(2).contains(empty));
            assert_eq!(app.github.number(), 0);
            let mut apply = KeyEvent::plain(KeyCode::Enter);
            apply.modifiers.control = true;
            press(&mut app, apply);
            assert!(app.form.is_none(), "{}", app.notice);
            // The forge's answer to the applied query.
            app.github.cache.insert(
                app.github.list_key(),
                Ok(Reply {
                    text: "[]".into(),
                    value: serde_json::json!([]),
                }),
            );
            let applied = app.frame(120, 30);
            assert!(applied.grid.row_text(2).contains(empty));
            assert_eq!(app.github.number(), 0);
            assert!(!applied.grid.row_text(29).contains("Enter open"));
            press(&mut app, KeyEvent::character('x'));
            assert!(app.form.is_none() && app.notice.is_empty());
        }
    }

    #[test]
    fn confirmed_close_keeps_the_reader_when_a_refresh_removes_its_issue() {
        use crate::forge::{
            model::ItemRow,
            provider::Fetched,
            request::{PageOf, Payload},
        };

        let (_root, mut app) = item_screen(1);
        app.github.host = "gitlab.com".into();
        app.github.fresh = fresh::Fresh::with(None);
        let list = app.github.cache.remove(&app.github.list_key()).unwrap();
        app.github.queries[0] = "label:bug".into();
        app.github.cache.insert(app.github.list_key(), list);
        app.github.cache.remove(&Key::Item(1, 16));
        press(&mut app, KeyEvent::plain(KeyCode::Enter));
        press(&mut app, KeyEvent::character('R'));
        press(&mut app, KeyEvent::character('x'));
        assert!(matches!(
            app.form.as_ref().map(|form| &form.action),
            Some(FormAction::Github(action)) if matches!(action.unscoped(), Action::State(1, 16, true))
        ));
        let mut confirm = KeyEvent::plain(KeyCode::Enter);
        confirm.modifiers.control = true;
        press(&mut app, confirm);
        // The forge answers: the request leaves the queue, then its receipt arrives.
        let at = app
            .github
            .queue
            .iter()
            .position(|request| matches!(&request.op, Op::Write(_, Write::SetState { .. }, _)))
            .expect("confirmed close");
        let write_request = app.github.queue.remove(at).unwrap();
        let scope = (
            app.github.host.clone(),
            app.github.repo.clone(),
            app.github.scope_epoch,
        );
        let key = app.github.list_key();
        let op = app.github.list_read(LIST_BATCH);
        let Op::Read(_, read) = &op else {
            unreachable!()
        };
        let read = read.clone();
        let rows = PageOf {
            items: vec![ItemRow {
                number: 14,
                title: "Unrelated issue".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let list_request = app.github.request(key, op);
        app.github.active.answer_for_test(
            list_request,
            scope.clone(),
            ForgeReply::Fetched(read, None, Ok(Fetched::payload(Payload::Rows(rows))), None),
        );
        assert!(app.github.poll());
        assert_eq!(
            app.github.number(),
            16,
            "a pending close stays on its issue"
        );
        let Op::Write(_, write, _) = &write_request.op else {
            unreachable!()
        };
        let result = ForgeReply::Written(write.clone(), Ok(Default::default()));
        app.github
            .active
            .answer_for_test(write_request, scope, result);
        assert!(app.github.poll());
        let closed = app.frame(120, 30);
        assert!(closed.grid.row_text(2).contains("#16 Issue being read"));
        assert!(closed.grid.row_text(3).contains("Closed"));
        assert!(closed.grid.row_text(29).contains("Closed #16"));
        press(&mut app, KeyEvent::plain(KeyCode::Escape));
        assert!(
            app.frame(120, 30)
                .grid
                .row_text(2)
                .contains("#14 Unrelated issue")
        );
    }

    #[test]
    fn pr_tab_shortcuts_use_the_same_native_detail_entry_as_tab_actions() {
        fn pr_workspace() -> Workspace {
            let mut workspace = cached_workspace();
            workspace.page = 2;
            workspace.opened = Some((2, 3));
            workspace.focus = 0;
            workspace.last_list = 0;
            workspace.drafts.insert(
                "unrelated scoped draft".into(),
                vec!["retain exactly".into()],
            );
            workspace
        }
        let mut keyboard = pr_workspace();
        let mut action = pr_workspace();
        let before = keyboard
            .cache
            .get(&Key::Repository)
            .unwrap()
            .as_ref()
            .unwrap()
            .value
            .clone();
        for (key, expected) in [('L', 1), ('L', 2), ('L', 3), ('H', 2), ('H', 1), ('H', 0)] {
            keyboard.focus = 0; // The shortcut deliberately enters the chosen detail tab.
            keyboard.detail_cursor = 17;
            keyboard.detail_scroll = 9;
            keyboard.horizontal = 32;
            action.focus = 0;
            action.detail_cursor = 17;
            action.detail_scroll = 9;
            action.horizontal = 32;
            assert!(
                keyboard
                    .event(&KeyEvent::plain(KeyCode::Char(key)), None)
                    .unwrap()
                    .is_none()
            );
            assert!(action.activate(Action::PrTab(expected)).unwrap().is_none());
            assert_eq!(keyboard.pr_tab, expected);
            assert_eq!(keyboard.focus, 2);
            assert_eq!(keyboard.last_list, 0);
            assert_eq!(
                (
                    keyboard.detail_cursor,
                    keyboard.detail_scroll,
                    keyboard.horizontal
                ),
                (0, 0, 0)
            );
            // Files reveals its file; Checks its selected job (F-PRCHECKS).
            assert_eq!(
                keyboard.reveal_file,
                expected == pr::FILES || expected == pr::CHECKS
            );
            assert_eq!(keyboard.drafts, action.drafts);
            assert_eq!(keyboard.opened, action.opened);
            assert_eq!(keyboard.number(), action.number());
            assert_eq!(
                keyboard
                    .queue
                    .iter()
                    .map(|request| &request.key)
                    .collect::<Vec<_>>(),
                action
                    .queue
                    .iter()
                    .map(|request| &request.key)
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                keyboard
                    .cache
                    .get(&Key::Repository)
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .value,
                before
            );
            // Back in the list, the reader follows the highlighted row again.
            let back = KeyEvent {
                code: KeyCode::Char('h'),
                modifiers: crate::editor::input::Modifiers {
                    control: true,
                    ..Default::default()
                },
            };
            for workspace in [&mut keyboard, &mut action] {
                assert!(workspace.event(&back, None).unwrap().is_none());
                assert_eq!(workspace.focus, 0);
                assert_eq!(workspace.opened, None);
            }
            assert_eq!(keyboard.pr_tab, expected);
        }
    }

    #[test]
    fn queued_more_is_coalesced_and_pruning_does_not_advance_the_successful_depth() {
        let mut workspace = cached_workspace();
        let key = workspace.list_key();
        for _ in 0..20 {
            workspace.load_more();
        }
        assert_eq!(workspace.queue.len(), 1);
        assert_eq!(workspace.queue[0].list_limit(), Some(200));
        assert_eq!(workspace.list_limit(), 100);
        assert!(workspace.loading_more());
        workspace
            .apply_view("author:@me".into(), "open".into(), None)
            .unwrap();
        assert!(!workspace.pending(&key));
        assert_eq!(workspace.list_limit(), 100);
        let list = workspace
            .queue
            .iter()
            .find(|request| request.key == workspace.list_key())
            .unwrap();
        assert_eq!(list.list_limit(), Some(100));
        workspace
            .apply_view(String::new(), "open".into(), None)
            .unwrap();
        assert_eq!(workspace.list_limit(), 100);
        let list = workspace
            .queue
            .iter()
            .find(|request| request.key == key)
            .unwrap();
        assert_eq!(list.list_limit(), Some(100));
        assert!(!workspace.loading_more());
        assert!(
            workspace
                .cache
                .keys()
                .all(|key| !matches!(key, Key::Item(..)))
        );
    }

    #[test]
    fn list_depth_is_repository_host_scoped_like_the_existing_cache() {
        for (repo, host) in [
            ("other/demo", "github.com"),
            ("example/demo", "git.example.test"),
        ] {
            let mut workspace = cached_workspace();
            workspace.list_limits.insert(workspace.list_key(), 700);
            assert_eq!(workspace.list_limit(), 700);
            workspace.change_repository(repo.into(), host.into());
            assert!(workspace.list_limits.is_empty());
            assert!(workspace.cache.is_empty());
            assert_eq!(workspace.list_limit(), 100);
            assert!(!workspace.list_may_have_more());
        }
    }
}
