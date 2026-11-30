//! Saved editor records and atomic state-file writes.

#![forbid(unsafe_code)]

use serde::Deserialize;

use serde::Serialize;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::SyncSender;
use std::sync::mpsc::TryRecvError;
use std::sync::mpsc::TrySendError;
use std::thread;
use thiserror::Error;

pub const STATE_VERSION: u32 = 2;
const MAXIMUM_SCROLL_COLUMN: usize = 1_000_000_000;
const MAXIMUM_DESCRIPTOR_ID_BYTES: usize = 128;
const MAXIMUM_PROVIDER_ID_BYTES: usize = 256;
const MAXIMUM_VIRTUAL_KEY_BYTES: usize = 1024;
#[derive(Clone, Debug)]
pub struct PersistencePolicy {
    pub maximum_file_bytes: usize,
    pub maximum_entries: usize,
}
impl Default for PersistencePolicy {
    fn default() -> Self {
        Self {
            maximum_file_bytes: 4 * 1024 * 1024,
            maximum_entries: 10_000,
        }
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedLocation {
    #[serde(with = "crate::files::path_encoding")]
    pub path: PathBuf,
    pub byte: usize,
    /// Zero-based display hint; navigation still uses the saved byte offset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    pub anchor: usize,
    pub scroll_line: usize,
    pub scroll_column: usize,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedPane {
    #[serde(with = "crate::files::path_encoding")]
    pub path: PathBuf,
    pub cursor: usize,
    pub anchor: usize,
    pub scroll_line: usize,
    pub scroll_column: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_wrap_byte: Option<usize>,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PersistedLayout {
    Pane {
        pane: PersistedPane,
    },
    Split {
        axis: String,
        ratio: u16,
        first: Box<PersistedLayout>,
        second: Box<PersistedLayout>,
    },
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedTab {
    pub layout: PersistedLayout,
    #[serde(default, with = "crate::files::path_encoding::optional")]
    pub focused_path: Option<PathBuf>,
    #[serde(default)]
    pub focused_pane: Option<usize>,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PersistedWindowPlacement {
    Tiled,
    Docked {
        edge: String,
        size: u16,
    },
    Floating {
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    },
    Fullscreen,
    Hidden,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedWindowRule {
    /// Stable content-type identity, never a runtime ContentId/ViewId/WindowId.
    pub content_type: String,
    pub placement: PersistedWindowPlacement,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedContentDescriptor {
    /// Inert location in the persisted semantic layout, never a runtime ID.
    pub semantic_id: String,
    pub content_type: String,
    pub adapter: String,
    #[serde(default, with = "crate::files::path_encoding::optional")]
    pub path: Option<PathBuf>,
    pub provider: Option<String>,
    pub source: Option<String>,
    pub key: Option<String>,
    pub desired_placement: PersistedWindowPlacement,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedSession {
    #[serde(with = "crate::files::path_encoding::list")]
    pub roots: Vec<PathBuf>,
    pub tabs: Vec<PersistedTab>,
    pub active_tab: usize,
    /// Semantic placement defaults reconstructed with fresh runtime IDs.
    pub window_rules: Vec<PersistedWindowRule>,
    /// This backward-compatible schema-2 extension is absent from older files.
    #[serde(default)]
    pub content_descriptors: Vec<PersistedContentDescriptor>,
    /// Absent from files written before pins were saved.
    #[serde(default)]
    #[serde(with = "crate::files::path_encoding::list")]
    pub pinned: Vec<PathBuf>,
}
impl PersistedSession {
    /// Ignore the retired native Problems dock; it has no restorable content.
    pub fn discard_legacy_problems_panel(&mut self) {
        const PANEL: &str = "builtin.problems.panel";
        self.window_rules.retain(|rule| rule.content_type != PANEL);
        self.content_descriptors
            .retain(|descriptor| descriptor.content_type != PANEL);
    }

    #[must_use]
    pub fn unavailable_virtual_descriptors(&self) -> BTreeSet<String> {
        self.content_descriptors
            .iter()
            .filter(|descriptor| descriptor.adapter == "virtual-document")
            .filter_map(|descriptor| {
                Some(format!(
                    "{}:{}:{}",
                    descriptor.provider.as_deref()?,
                    descriptor.source.as_deref()?,
                    descriptor.key.as_deref()?
                ))
            })
            .collect()
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedMark {
    pub name: String,
    pub location: PersistedLocation,
}
/// Identity shared by editor instances even when the breakpoint's settings or anchor change.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct PersistedBreakpointId([u64; 2]);

impl PersistedBreakpointId {
    #[must_use]
    pub fn fresh() -> Self {
        use std::hash::{BuildHasher, RandomState};

        let random = RandomState::new();
        Self([random.hash_one(0_u8), random.hash_one(1_u8)])
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedBreakpoint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<PersistedBreakpointId>,
    #[serde(with = "crate::files::path_encoding")]
    pub path: PathBuf,
    pub line: u64,
    #[serde(default)]
    pub disabled: bool,
    pub column: Option<u64>,
    pub condition: Option<String>,
    pub hit_condition: Option<String>,
    pub log_message: Option<String>,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedWatch {
    pub expression: String,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedLargeFileOverride {
    #[serde(with = "crate::files::path_encoding")]
    pub path: PathBuf,
    pub mode: String,
}
/// A file from the recent list and when it was last opened, in seconds since the Unix epoch.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(from = "SavedRecentFile", into = "SavedRecentFile")]
pub struct RecentFile {
    pub path: PathBuf,
    /// `None` for files saved before the time was kept.
    pub opened_at: Option<u64>,
}
/// How a recent file is written: a bare path, as older state files have it, or a path with
/// the time it was opened.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum SavedRecentFile {
    Opened {
        #[serde(with = "crate::files::path_encoding")]
        path: PathBuf,
        opened_at: u64,
    },
    Path(#[serde(with = "crate::files::path_encoding")] PathBuf),
}
impl From<SavedRecentFile> for RecentFile {
    fn from(saved: SavedRecentFile) -> Self {
        match saved {
            SavedRecentFile::Opened { path, opened_at } => Self {
                path,
                opened_at: Some(opened_at),
            },
            SavedRecentFile::Path(path) => Self {
                path,
                opened_at: None,
            },
        }
    }
}
impl From<RecentFile> for SavedRecentFile {
    fn from(file: RecentFile) -> Self {
        match file.opened_at {
            Some(opened_at) => Self::Opened {
                path: file.path,
                opened_at,
            },
            None => Self::Path(file.path),
        }
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedState {
    pub version: u32,
    /// The layout saved last. A worker set to a folder reads and writes that folder's layout here.
    pub session: Option<PersistedSession>,
    /// The saved layouts of other project folders, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_sessions: Vec<PersistedSession>,
    pub recent_files: Vec<RecentFile>,
    pub marks: Vec<PersistedMark>,
    pub jumps: Vec<PersistedLocation>,
    pub changes: Vec<PersistedLocation>,
    pub command_history: Vec<String>,
    pub search_history: Vec<String>,
    #[serde(default)]
    pub breakpoints: Vec<PersistedBreakpoint>,
    #[serde(default)]
    pub watches: Vec<PersistedWatch>,
    #[serde(default)]
    pub large_file_overrides: Vec<PersistedLargeFileOverride>,
    pub metadata: BTreeMap<String, String>,
}
impl Default for PersistedState {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            session: None,
            other_sessions: Vec::new(),
            recent_files: Vec::new(),
            marks: Vec::new(),
            jumps: Vec::new(),
            changes: Vec::new(),
            command_history: Vec::new(),
            search_history: Vec::new(),
            breakpoints: Vec::new(),
            watches: Vec::new(),
            large_file_overrides: Vec::new(),
            metadata: BTreeMap::new(),
        }
    }
}
impl PersistedState {
    pub fn validate(&self, policy: &PersistencePolicy) -> Result<(), PersistenceError> {
        if self.version != STATE_VERSION {
            return Err(PersistenceError::UnsupportedVersion(self.version));
        }
        for length in [
            self.recent_files.len(),
            self.marks.len(),
            self.jumps.len(),
            self.changes.len(),
            self.command_history.len(),
            self.search_history.len(),
            self.breakpoints.len(),
            self.watches.len(),
            self.large_file_overrides.len(),
        ]
        .into_iter()
        .chain(self.sessions().flat_map(|s| {
            [
                s.roots.len(),
                s.tabs.len(),
                s.window_rules.len(),
                s.content_descriptors.len(),
            ]
        })) {
            if length > policy.maximum_entries {
                return Err(PersistenceError::TooManyEntries);
            }
        }
        if self.other_sessions.len() > FOLDER_SESSION_LIMIT {
            return Err(PersistenceError::TooManyEntries);
        }
        if self
            .command_history
            .iter()
            .chain(&self.search_history)
            .chain(self.watches.iter().map(|watch| &watch.expression))
            .any(|entry| entry.len() > 64 * 1024)
            || self.large_file_overrides.iter().any(|entry| {
                !entry.path.is_absolute() || !matches!(entry.mode.as_str(), "auto" | "on" | "off")
            })
            || self
                .marks
                .iter()
                .map(|mark| &mark.location)
                .chain(&self.jumps)
                .chain(&self.changes)
                .any(|location| location.scroll_column > MAXIMUM_SCROLL_COLUMN)
            || self.sessions().any(|session| {
                session
                    .tabs
                    .iter()
                    .any(|tab| layout_has_oversized_scroll_column(&tab.layout))
            })
            || self.breakpoints.iter().any(|breakpoint| {
                breakpoint.line == 0
                    || [
                        breakpoint.condition.as_ref(),
                        breakpoint.hit_condition.as_ref(),
                        breakpoint.log_message.as_ref(),
                    ]
                    .into_iter()
                    .flatten()
                    .any(|value| value.len() > 64 * 1024)
            })
        {
            return Err(PersistenceError::EntryTooLarge);
        }
        for session in self.sessions() {
            validate_window_rules(&session.window_rules)?;
            validate_content_descriptors(session, policy.maximum_entries)?;
        }
        Ok(())
    }

    fn sessions(&self) -> impl Iterator<Item = &PersistedSession> {
        self.session.iter().chain(&self.other_sessions)
    }

    /// The saved layout of the project folder with these roots. A layout belongs to its first
    /// root, the folder Dusty was started in, so folders added later don't hide it.
    #[must_use]
    pub fn session_for(&self, roots: &[PathBuf]) -> Option<&PersistedSession> {
        self.sessions()
            .find(|session| same_roots(&session.roots, roots))
    }

    /// Saves a folder's layout, or forgets the layout of the folder with these roots for `None`.
    /// Other folders keep theirs, up to `FOLDER_SESSION_LIMIT`.
    pub fn set_session_for(&mut self, roots: &[PathBuf], session: Option<PersistedSession>) {
        let roots = session
            .as_ref()
            .map_or_else(|| roots.to_vec(), |session| session.roots.clone());
        let mut others = self
            .session
            .take()
            .into_iter()
            .chain(std::mem::take(&mut self.other_sessions))
            .filter(|saved| !same_roots(&saved.roots, &roots))
            .collect::<Vec<_>>();
        self.session = match session {
            Some(session) => Some(session),
            None if others.is_empty() => None,
            None => Some(others.remove(0)),
        };
        others.truncate(FOLDER_SESSION_LIMIT);
        self.other_sessions = others;
    }
}

/// Saved layouts kept for folders other than the one saved last.
pub const FOLDER_SESSION_LIMIT: usize = 32;

fn same_roots(left: &[PathBuf], right: &[PathBuf]) -> bool {
    left.first() == right.first()
}

pub fn validate_content_descriptors(
    session: &PersistedSession,
    maximum_entries: usize,
) -> Result<(), PersistenceError> {
    if (session.tabs.is_empty() && session.active_tab != 0)
        || (!session.tabs.is_empty() && session.active_tab >= session.tabs.len())
        || session
            .roots
            .iter()
            .any(|root| !valid_descriptor_path(root))
    {
        return Err(PersistenceError::InvalidSession);
    }
    let mut identities = BTreeSet::new();
    let mut virtual_identities = BTreeSet::new();
    let mut text = BTreeMap::new();
    for descriptor in &session.content_descriptors {
        if descriptor.semantic_id.is_empty()
            || descriptor.semantic_id.len() > MAXIMUM_DESCRIPTOR_ID_BYTES
            || descriptor.semantic_id.chars().any(char::is_control)
            || !identities.insert(descriptor.semantic_id.as_str())
            || descriptor.adapter.is_empty()
            || descriptor.adapter.len() > 64
            || descriptor.adapter.chars().any(char::is_control)
            || !valid_content_type(&descriptor.content_type)
            || !valid_persisted_window_placement(&descriptor.desired_placement)
        {
            return Err(PersistenceError::InvalidContentDescriptor);
        }
        match descriptor.adapter.as_str() {
            "text-buffer" => {
                if descriptor.content_type != "builtin.text-buffer" {
                    return Err(PersistenceError::InvalidContentDescriptor);
                }
                let (tab, pane) = parse_text_semantic_id(&descriptor.semantic_id)
                    .ok_or(PersistenceError::InvalidContentDescriptor)?;
                let path = descriptor
                    .path
                    .as_ref()
                    .ok_or(PersistenceError::InvalidContentDescriptor)?;
                if descriptor.provider.is_some()
                    || descriptor.source.is_some()
                    || descriptor.key.is_some()
                    || !valid_descriptor_path(path)
                {
                    return Err(PersistenceError::InvalidContentDescriptor);
                }
                if descriptor.semantic_id != format!("text:{tab}:{pane}")
                    || text.insert((tab, pane), path).is_some()
                {
                    return Err(PersistenceError::InvalidContentDescriptor);
                }
            }
            "virtual-document" => {
                if descriptor.content_type != "builtin.virtual-document"
                    || descriptor.path.is_some()
                    || !valid_descriptor_part(
                        descriptor.provider.as_deref(),
                        MAXIMUM_PROVIDER_ID_BYTES,
                    )
                    || !valid_descriptor_part(
                        descriptor.source.as_deref(),
                        MAXIMUM_PROVIDER_ID_BYTES,
                    )
                    || !valid_descriptor_part(descriptor.key.as_deref(), MAXIMUM_VIRTUAL_KEY_BYTES)
                {
                    return Err(PersistenceError::InvalidContentDescriptor);
                }
                let index = descriptor
                    .semantic_id
                    .strip_prefix("virtual:")
                    .and_then(|value| value.parse::<usize>().ok())
                    .ok_or(PersistenceError::InvalidContentDescriptor)?;
                if descriptor.semantic_id != format!("virtual:{index}")
                    || !virtual_identities.insert(index)
                {
                    return Err(PersistenceError::InvalidContentDescriptor);
                }
            }
            "terminal-session" | "external-tui" | "declarative-ui" | "private-cell-surface" => {
                return Err(PersistenceError::ForbiddenContentDescriptor);
            }
            _ => return Err(PersistenceError::UnknownContentDescriptor),
        }
    }

    let mut pane_count = 0usize;
    for (tab_index, tab) in session.tabs.iter().enumerate() {
        let mut panes = Vec::new();
        collect_layout_paths(&tab.layout, &mut panes, maximum_entries)?;
        if tab.focused_pane.is_some_and(|index| index >= panes.len()) {
            return Err(PersistenceError::StaleContentDescriptor);
        }
        if tab
            .focused_path
            .as_ref()
            .is_some_and(|focused| !valid_descriptor_path(focused) || !panes.contains(&focused))
        {
            return Err(PersistenceError::StaleContentDescriptor);
        }
        for (pane_index, path) in panes.into_iter().enumerate() {
            pane_count = pane_count
                .checked_add(1)
                .ok_or(PersistenceError::TooManyEntries)?;
            if !session.content_descriptors.is_empty()
                && text.get(&(tab_index, pane_index)).copied() != Some(path)
            {
                return Err(PersistenceError::StaleContentDescriptor);
            }
        }
    }
    if pane_count > maximum_entries {
        return Err(PersistenceError::TooManyEntries);
    }
    // An empty list denotes a legacy schema-2 session. New descriptor-bearing
    // sessions must describe every and only persisted text pane.
    if !session.content_descriptors.is_empty() && text.len() != pane_count {
        return Err(PersistenceError::StaleContentDescriptor);
    }
    if session.tabs.is_empty()
        && !session
            .content_descriptors
            .iter()
            .any(|descriptor| descriptor.adapter == "virtual-document")
    {
        return Err(PersistenceError::InvalidContentDescriptor);
    }
    Ok(())
}

fn parse_text_semantic_id(value: &str) -> Option<(usize, usize)> {
    let mut parts = value.split(':');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("text"), Some(tab), Some(pane), None) => {
            Some((tab.parse().ok()?, pane.parse().ok()?))
        }
        _ => None,
    }
}

fn valid_descriptor_part(value: Option<&str>, maximum: usize) -> bool {
    value.is_some_and(|value| {
        !value.is_empty() && value.len() <= maximum && !value.chars().any(char::is_control)
    })
}

fn collect_layout_paths<'a>(
    layout: &'a PersistedLayout,
    panes: &mut Vec<&'a PathBuf>,
    maximum: usize,
) -> Result<(), PersistenceError> {
    if panes.len() >= maximum {
        return Err(PersistenceError::TooManyEntries);
    }
    match layout {
        PersistedLayout::Pane { pane } => {
            if !valid_descriptor_path(&pane.path) {
                return Err(PersistenceError::InvalidContentDescriptor);
            }
            panes.push(&pane.path);
        }
        PersistedLayout::Split {
            axis,
            ratio,
            first,
            second,
        } => {
            if !matches!(axis.as_str(), "horizontal" | "vertical") || !(100..=900).contains(ratio) {
                return Err(PersistenceError::InvalidContentDescriptor);
            }
            collect_layout_paths(first, panes, maximum)?;
            collect_layout_paths(second, panes, maximum)?;
        }
    }
    Ok(())
}

fn valid_descriptor_path(path: &Path) -> bool {
    path.is_absolute()
        && path.as_os_str().as_encoded_bytes().len() <= 4096
        && !path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
}

pub fn validate_window_rules(rules: &[PersistedWindowRule]) -> Result<(), PersistenceError> {
    let mut content_types = BTreeSet::new();
    let fullscreen = rules
        .iter()
        .filter(|rule| matches!(rule.placement, PersistedWindowPlacement::Fullscreen))
        .count();
    if rules.len() > 2
        || fullscreen > 1
        || rules.iter().any(|rule| {
            !valid_content_type(&rule.content_type)
                || !matches!(
                    rule.content_type.as_str(),
                    "builtin.explorer" | "builtin.terminal"
                )
                || !content_types.insert(rule.content_type.as_str())
                || matches!(rule.placement, PersistedWindowPlacement::Tiled)
                || !valid_persisted_window_placement(&rule.placement)
        })
    {
        return Err(PersistenceError::InvalidWindowRule);
    }
    Ok(())
}

fn valid_content_type(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.split('.').count() >= 2
        && value.split('.').all(|segment| {
            let mut characters = segment.chars();
            characters
                .next()
                .is_some_and(|first| first.is_ascii_lowercase())
                && characters.all(|character| {
                    character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
                })
        })
}

fn valid_persisted_window_placement(placement: &PersistedWindowPlacement) -> bool {
    match placement {
        PersistedWindowPlacement::Docked { edge, size } => {
            *size > 0 && matches!(edge.as_str(), "left" | "right" | "top" | "bottom")
        }
        PersistedWindowPlacement::Floating { width, height, .. } => *width > 0 && *height > 0,
        PersistedWindowPlacement::Tiled
        | PersistedWindowPlacement::Fullscreen
        | PersistedWindowPlacement::Hidden => true,
    }
}

fn layout_has_oversized_scroll_column(layout: &PersistedLayout) -> bool {
    match layout {
        PersistedLayout::Pane { pane } => pane.scroll_column > MAXIMUM_SCROLL_COLUMN,
        PersistedLayout::Split { first, second, .. } => {
            layout_has_oversized_scroll_column(first) || layout_has_oversized_scroll_column(second)
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PersistenceId(pub u64);
/// Number of entries retained per prompt history, on disk and in recall.
pub const HISTORY_LIMIT: usize = 100;

/// Whether a state write preserves the layout or replaces it with the new snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionWrite {
    Keep,
    Replace,
}

/// How the history entries in a write relate to the histories already on disk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HistoryWrite {
    /// The entries are snapshots; merge changes relative to this worker's previous state.
    Merge,
    /// The entries are newly recorded, in oldest-to-newest order.
    Append,
}

#[derive(Debug)]
enum StateEdit {
    ClearHistory,
    CheckpointLayout(Option<Box<PersistedSession>>),
}

enum Request {
    Tutor(Box<dyn FnOnce() + Send>),
    Read {
        request_id: PersistenceId,
        path: PathBuf,
        policy: PersistencePolicy,
        folder: Option<Vec<PathBuf>>,
    },
    Write {
        request_id: PersistenceId,
        path: PathBuf,
        state: Box<PersistedState>,
        policy: PersistencePolicy,
        session_write: SessionWrite,
        ignored_read: Option<PersistenceId>,
        history_write: HistoryWrite,
        folder: Option<Vec<PathBuf>>,
    },
    Edit {
        request_id: PersistenceId,
        path: PathBuf,
        policy: PersistencePolicy,
        edit: StateEdit,
        folder: Option<Vec<PathBuf>>,
    },
}
#[derive(Debug)]
pub enum PersistenceEvent {
    Loaded {
        request_id: PersistenceId,
        state: Box<PersistedState>,
    },
    Saved {
        request_id: PersistenceId,
    },
    Edited {
        request_id: PersistenceId,
    },
    Failed {
        request_id: PersistenceId,
        error: PersistenceError,
    },
}
pub struct PersistenceWorker {
    /// The roots of the project folder whose layout this worker reads and writes; unset, it
    /// uses whichever layout was saved last.
    folder: Option<Vec<PathBuf>>,
    last_id: Option<u64>,
    ids: Arc<dyn crate::clock::IdSource>,
    sender: SyncSender<Request>,
    receiver: Receiver<PersistenceEvent>,
}
impl PersistenceWorker {
    pub fn start(capacity: usize) -> Self {
        Self::start_with_ids(capacity, Arc::new(crate::clock::AtomicIds::new(1)))
    }
    pub fn start_with_ids(capacity: usize, ids: Arc<dyn crate::clock::IdSource>) -> Self {
        Self::start_gated(capacity, ids, None)
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn gated_for_test(capacity: usize) -> (Self, mpsc::Sender<()>) {
        let (send, receive) = mpsc::channel();
        (
            Self::start_gated(
                capacity,
                Arc::new(crate::clock::AtomicIds::new(1)),
                Some(receive),
            ),
            send,
        )
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn stopped_for_test() -> Self {
        let (sender, _) = mpsc::sync_channel(1);
        let (_, receiver) = mpsc::sync_channel(1);
        Self {
            folder: None,
            ids: Arc::new(crate::clock::AtomicIds::new(1)),
            last_id: None,
            sender,
            receiver,
        }
    }
    fn start_gated(
        capacity: usize,
        ids: Arc<dyn crate::clock::IdSource>,
        gate: Option<Receiver<()>>,
    ) -> Self {
        let (tx, rx) = mpsc::sync_channel::<Request>(capacity.clamp(1, 64));
        let (etx, erx) = mpsc::sync_channel(capacity.clamp(1, 64));
        thread::Builder::new()
            .name("dusty-persistence".into())
            .spawn(move || {
                if let Some(gate) = gate {
                    let _ = gate.recv();
                }
                let mut previous = BTreeMap::new();
                let mut observed_layouts = BTreeMap::new();
                while let Ok(request) = rx.recv() {
                    let event = match request {
                        Request::Tutor(run) => {
                            run();
                            continue;
                        }
                        Request::Read {
                            request_id,
                            path,
                            policy,
                            folder,
                        } => match read_state(&path, &policy) {
                            Ok(mut state) => {
                                if let Some(roots) = &folder {
                                    state.session = state.session_for(roots).cloned();
                                    state.other_sessions.clear();
                                }
                                observed_layouts.insert(path.clone(), state.session.clone());
                                previous.insert(path, (request_id, state.clone()));
                                PersistenceEvent::Loaded {
                                    request_id,
                                    state: Box::new(state),
                                }
                            }
                            Err(error) => PersistenceEvent::Failed { request_id, error },
                        },
                        Request::Write {
                            request_id,
                            path,
                            state,
                            policy,
                            session_write,
                            ignored_read,
                            history_write,
                            folder,
                        } => match write_state(
                            &path,
                            &state,
                            previous.get(&path).and_then(|(id, state)| {
                                (Some(*id) != ignored_read).then_some(state)
                            }),
                            &policy,
                            session_write,
                            history_write,
                            folder.as_deref(),
                        ) {
                            Ok(()) => {
                                if session_write == SessionWrite::Replace {
                                    observed_layouts.insert(path.clone(), state.session.clone());
                                }
                                previous.insert(path, (request_id, *state));
                                PersistenceEvent::Saved { request_id }
                            }
                            Err(error) => PersistenceEvent::Failed { request_id, error },
                        },
                        Request::Edit {
                            request_id,
                            path,
                            policy,
                            edit,
                            folder,
                        } => {
                            let observed = observed_layouts.get(&path).and_then(Option::as_ref);
                            match edit_state(&path, &policy, &edit, observed, folder.as_deref()) {
                                Ok(changed) => {
                                    match edit {
                                        StateEdit::CheckpointLayout(layout) if changed => {
                                            observed_layouts
                                                .insert(path, layout.map(|layout| *layout));
                                        }
                                        StateEdit::ClearHistory => {
                                            if let Some((_, state)) = previous.get_mut(&path) {
                                                state.command_history.clear();
                                                state.search_history.clear();
                                            }
                                        }
                                        StateEdit::CheckpointLayout(_) => {}
                                    }
                                    PersistenceEvent::Edited { request_id }
                                }
                                Err(error) => PersistenceEvent::Failed { request_id, error },
                            }
                        }
                    };
                    if etx.send(event).is_err() {
                        break;
                    }
                }
            })
            .expect("persistence worker");
        Self {
            folder: None,
            last_id: None,
            ids,
            sender: tx,
            receiver: erx,
        }
    }
    /// Run a Tutor filesystem operation in order with other persistence requests.
    pub fn run_tutor(&self, run: impl FnOnce() + Send + 'static) -> Result<(), PersistenceError> {
        self.sender
            .try_send(Request::Tutor(Box::new(run)))
            .map_err(queue_error)
    }
    /// Read and write the layout of the project folder with these roots from now on, leaving
    /// other folders' layouts in the file alone.
    pub fn set_folder(&mut self, roots: Vec<PathBuf>) {
        self.folder = Some(roots);
    }
    fn id(&mut self) -> Result<PersistenceId, PersistenceError> {
        let id = self.ids.next();
        if self.last_id.is_some_and(|last| id <= last) {
            return Err(PersistenceError::Io(io::Error::other(
                "persistence request identity exhausted or reused",
            )));
        }
        self.last_id = Some(id);
        Ok(PersistenceId(id))
    }
    pub fn read(
        &mut self,
        path: PathBuf,
        policy: PersistencePolicy,
    ) -> Result<PersistenceId, PersistenceError> {
        let request_id = self.id()?;
        self.sender
            .try_send(Request::Read {
                request_id,
                path,
                policy,
                folder: self.folder.clone(),
            })
            .map_err(queue_error)?;
        Ok(request_id)
    }
    pub fn write(
        &mut self,
        path: PathBuf,
        state: PersistedState,
        policy: PersistencePolicy,
    ) -> Result<PersistenceId, PersistenceError> {
        self.write_with_session_policy(
            path,
            state,
            policy,
            SessionWrite::Replace,
            None,
            HistoryWrite::Merge,
        )
    }
    /// Save shared state, choosing separately whether to write the layout. A read the caller
    /// did not apply cannot serve as the baseline for detecting deletions.
    pub fn write_with_session_policy(
        &mut self,
        path: PathBuf,
        mut state: PersistedState,
        policy: PersistencePolicy,
        session_write: SessionWrite,
        ignored_read: Option<PersistenceId>,
        history_write: HistoryWrite,
    ) -> Result<PersistenceId, PersistenceError> {
        if session_write == SessionWrite::Keep {
            state.session = None;
        }
        state.validate(&policy)?;
        let request_id = self.id()?;
        self.sender
            .try_send(Request::Write {
                request_id,
                path,
                state: Box::new(state),
                policy,
                session_write,
                ignored_read,
                history_write,
                folder: self.folder.clone(),
            })
            .map_err(queue_error)?;
        Ok(request_id)
    }
    /// Clear both histories in worker order without writing the layout or other state.
    pub fn clear_history(
        &mut self,
        path: PathBuf,
        policy: PersistencePolicy,
    ) -> Result<PersistenceId, PersistenceError> {
        self.edit(path, policy, StateEdit::ClearHistory)
    }

    /// Save the captured home layout only if the disk layout is still the one we observed.
    /// If no layout has been observed, this only fills an empty layout.
    pub fn checkpoint_layout(
        &mut self,
        path: PathBuf,
        policy: PersistencePolicy,
        layout: Option<PersistedSession>,
    ) -> Result<PersistenceId, PersistenceError> {
        self.edit(
            path,
            policy,
            StateEdit::CheckpointLayout(layout.map(Box::new)),
        )
    }

    fn edit(
        &mut self,
        path: PathBuf,
        policy: PersistencePolicy,
        edit: StateEdit,
    ) -> Result<PersistenceId, PersistenceError> {
        let request_id = self.id()?;
        self.sender
            .try_send(Request::Edit {
                request_id,
                path,
                policy,
                edit,
                folder: self.folder.clone(),
            })
            .map_err(queue_error)?;
        Ok(request_id)
    }

    pub fn try_event(&self) -> Result<Option<PersistenceEvent>, PersistenceError> {
        match self.receiver.try_recv() {
            Ok(event) => Ok(Some(event)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(PersistenceError::Stopped),
        }
    }
}
fn queue_error(error: TrySendError<Request>) -> PersistenceError {
    match error {
        TrySendError::Full(_) => PersistenceError::QueueFull,
        TrySendError::Disconnected(_) => PersistenceError::Stopped,
    }
}
fn read_state(path: &Path, policy: &PersistencePolicy) -> Result<PersistedState, PersistenceError> {
    let metadata = fs::symlink_metadata(path).map_err(PersistenceError::Io)?;
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err(PersistenceError::InvalidFileType);
    }
    if metadata.len() > policy.maximum_file_bytes as u64 {
        return Err(PersistenceError::TooLarge);
    }
    let file = fs::File::open(path).map_err(PersistenceError::Io)?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(policy.maximum_file_bytes.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .map_err(PersistenceError::Io)?;
    if bytes.len() > policy.maximum_file_bytes {
        return Err(PersistenceError::TooLarge);
    }
    let mut state: PersistedState =
        serde_json::from_slice(&bytes).map_err(PersistenceError::Json)?;
    for session in state.session.iter_mut().chain(&mut state.other_sessions) {
        session.discard_legacy_problems_panel();
    }
    state.validate(policy)?;
    // Two instances reading the same legacy snapshot must derive the same IDs.
    // Include an occurrence number so even identical legacy rows have distinct identities.
    let mut occurrences = BTreeMap::<u64, u64>::new();
    for row in state.breakpoints.iter_mut().filter(|row| row.id.is_none()) {
        use std::hash::{DefaultHasher, Hash, Hasher};

        let mut hash = DefaultHasher::new();
        row.hash(&mut hash);
        let fingerprint = hash.finish();
        let occurrence = occurrences.entry(fingerprint).or_default();
        row.id = Some(PersistedBreakpointId([fingerprint, *occurrence]));
        *occurrence += 1;
    }
    Ok(state)
}
fn write_state(
    path: &Path,
    state: &PersistedState,
    previous: Option<&PersistedState>,
    policy: &PersistencePolicy,
    session_write: SessionWrite,
    history_write: HistoryWrite,
    folder: Option<&[PathBuf]>,
) -> Result<(), PersistenceError> {
    update_state(path, policy, |current| {
        let mut merged = state.clone();
        merged.other_sessions.clear();
        if let Some(current) = &current {
            merge_shared_state(
                &mut merged,
                current,
                previous,
                policy.maximum_entries,
                history_write,
            );
            let layout = std::mem::replace(&mut merged.session, current.session.clone());
            merged.other_sessions.clone_from(&current.other_sessions);
            if session_write == SessionWrite::Replace {
                replace_layout(&mut merged, folder, layout);
            }
        }
        limit_history(&mut merged, policy);
        if session_write == SessionWrite::Keep && current.as_ref() == Some(&merged) {
            None
        } else {
            Some(merged)
        }
    })
    .map(|_| ())
}

/// Put `layout` in place of the folder's saved layout; with no folder, of the one saved last.
fn replace_layout(
    state: &mut PersistedState,
    folder: Option<&[PathBuf]>,
    layout: Option<PersistedSession>,
) {
    match folder {
        Some(roots) => state.set_session_for(roots, layout),
        None => state.session = layout,
    }
}

fn edit_state(
    path: &Path,
    policy: &PersistencePolicy,
    edit: &StateEdit,
    observed_layout: Option<&PersistedSession>,
    folder: Option<&[PathBuf]>,
) -> Result<bool, PersistenceError> {
    update_state(path, policy, |current| {
        let mut state = current.unwrap_or_default();
        match edit {
            StateEdit::ClearHistory => {
                if state.command_history.is_empty() && state.search_history.is_empty() {
                    return None;
                }
                state.command_history.clear();
                state.search_history.clear();
            }
            StateEdit::CheckpointLayout(layout) => {
                let saved = match folder {
                    Some(roots) => state.session_for(roots),
                    None => state.session.as_ref(),
                };
                if saved != observed_layout || saved == layout.as_deref() {
                    return None;
                }
                replace_layout(&mut state, folder, layout.as_deref().cloned());
            }
        }
        limit_history(&mut state, policy);
        Some(state)
    })
}

fn limit_history(state: &mut PersistedState, policy: &PersistencePolicy) {
    let maximum = HISTORY_LIMIT.min(policy.maximum_entries);
    for history in [&mut state.command_history, &mut state.search_history] {
        history.drain(..history.len().saturating_sub(maximum));
    }
}

fn update_state(
    path: &Path,
    policy: &PersistencePolicy,
    update: impl FnOnce(Option<PersistedState>) -> Option<PersistedState>,
) -> Result<bool, PersistenceError> {
    let parent = path.parent().ok_or(PersistenceError::InvalidPath)?;
    fs::create_dir_all(parent).map_err(PersistenceError::Io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
            .map_err(PersistenceError::Io)?;
    }
    let _lock =
        crate::files::lock_file(&path.with_extension("json.lock")).map_err(PersistenceError::Io)?;
    let current = match read_state(path, policy) {
        Ok(state) => Some(state),
        Err(PersistenceError::Io(error)) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let Some(mut state) = update(current) else {
        return Ok(false);
    };
    state.validate(policy)?;
    let bytes = encode_state(&mut state, policy.maximum_file_bytes)?;
    if let Ok(metadata) = fs::symlink_metadata(path)
        && (!metadata.file_type().is_file() || metadata.file_type().is_symlink())
    {
        return Err(PersistenceError::InvalidFileType);
    }
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(PersistenceError::Io)?;
    file.write_all(&bytes).map_err(PersistenceError::Io)?;
    file.as_file().sync_all().map_err(PersistenceError::Io)?;
    file.persist(path)
        .map_err(|error| PersistenceError::Io(error.error))?;
    crate::files::sync_directory(parent).map_err(PersistenceError::Io)?;
    Ok(true)
}

fn encode_state(state: &mut PersistedState, maximum: usize) -> Result<Vec<u8>, PersistenceError> {
    let bytes = serde_json::to_vec(state).map_err(PersistenceError::Json)?;
    if bytes.len() <= maximum {
        return Ok(bytes);
    }

    // The layout just saved matters most, then recall: older folders' layouts go first,
    // oldest first, then the oldest history entries.
    let mut excess = bytes.len() - maximum;
    while excess != 0 {
        let Some(oldest) = state.other_sessions.pop() else {
            break;
        };
        let bytes = serde_json::to_vec(&oldest).map_err(PersistenceError::Json)?;
        excess = excess.saturating_sub(bytes.len() + 1);
    }
    for history in [&mut state.command_history, &mut state.search_history] {
        let mut remove = 0;
        while excess != 0 && remove < history.len() {
            let bytes = serde_json::to_vec(&history[remove]).map_err(PersistenceError::Json)?;
            remove += 1;
            let comma = usize::from(remove < history.len());
            excess = excess.saturating_sub(bytes.len() + comma);
        }
        history.drain(..remove);
    }
    let bytes = serde_json::to_vec(state).map_err(PersistenceError::Json)?;
    if excess != 0 || bytes.len() > maximum {
        return Err(PersistenceError::TooLarge);
    }
    Ok(bytes)
}

fn merge_shared_state(
    state: &mut PersistedState,
    current: &PersistedState,
    previous: Option<&PersistedState>,
    maximum: usize,
    history_write: HistoryWrite,
) {
    let empty = PersistedState::default();
    let previous = previous.unwrap_or(&empty);
    // Keep locally opened files first, then the disk's newest-first order. The
    // unchanged suffix may omit entries evicted by the local history limit.
    let mut previous_order = previous.recent_files.iter().rev();
    let unchanged = state
        .recent_files
        .iter()
        .rev()
        .take_while(|file| previous_order.by_ref().any(|old| old.path == file.path))
        .count();
    let mut recent_files = state.recent_files[..state.recent_files.len() - unchanged].to_vec();
    let listed = |files: &[RecentFile], path: &Path| files.iter().any(|file| file.path == path);
    for file in &current.recent_files {
        if !listed(&recent_files, &file.path)
            && (listed(&state.recent_files, &file.path)
                || !listed(&previous.recent_files, &file.path))
        {
            recent_files.push(file.clone());
        }
    }
    recent_files.truncate(maximum);
    state.recent_files = recent_files;
    merge_entries(
        &mut state.marks,
        &current.marks,
        &previous.marks,
        maximum,
        |mark| mark.name.clone(),
    );
    merge_entries(
        &mut state.jumps,
        &current.jumps,
        &previous.jumps,
        maximum,
        |location| (location.path.clone(), location.byte),
    );
    merge_entries(
        &mut state.changes,
        &current.changes,
        &previous.changes,
        maximum,
        |location| (location.path.clone(), location.byte),
    );
    merge_history(
        &mut state.command_history,
        &current.command_history,
        &previous.command_history,
        history_write,
    );
    merge_history(
        &mut state.search_history,
        &current.search_history,
        &previous.search_history,
        history_write,
    );
    merge_entries(
        &mut state.breakpoints,
        &current.breakpoints,
        &previous.breakpoints,
        maximum,
        |breakpoint| breakpoint.id,
    );
    merge_entries(
        &mut state.watches,
        &current.watches,
        &previous.watches,
        maximum,
        |watch| watch.expression.clone(),
    );
    merge_entries(
        &mut state.large_file_overrides,
        &current.large_file_overrides,
        &previous.large_file_overrides,
        maximum,
        |entry| entry.path.clone(),
    );
    for (key, value) in &current.metadata {
        if state.metadata.get(key) == previous.metadata.get(key) {
            state.metadata.insert(key.clone(), value.clone());
        }
    }
    for key in previous.metadata.keys() {
        if !current.metadata.contains_key(key)
            && state.metadata.get(key) == previous.metadata.get(key)
        {
            state.metadata.remove(key);
        }
    }
}

fn merge_history(
    local: &mut Vec<String>,
    disk: &[String],
    previous: &[String],
    write: HistoryWrite,
) {
    let mut history = disk.to_vec();
    let mut retained = 0;
    if write == HistoryWrite::Merge {
        // A snapshot can delete entries anywhere, then append new entries.
        // Find the longest prefix still present, preferring its newest occurrences.
        for entry in previous {
            if local.get(retained) == Some(entry) {
                retained += 1;
            }
        }
        let mut keep = local[..retained].iter().rev().peekable();
        let mut occurrences = BTreeMap::<&str, Vec<bool>>::new();
        for entry in previous.iter().rev() {
            let retained = keep.peek().is_some_and(|next| *next == entry);
            if retained {
                keep.next();
            }
            occurrences
                .entry(entry.as_str())
                .or_default()
                .push(retained);
        }
        history.retain(|entry| {
            occurrences
                .get_mut(entry.as_str())
                .and_then(Vec::pop)
                .unwrap_or(true)
        });
    }
    history.extend(local.drain(retained..));
    *local = history;
}

fn merge_entries<T: Clone + PartialEq, K: Eq>(
    entries: &mut Vec<T>,
    current: &[T],
    previous: &[T],
    maximum: usize,
    key: impl Fn(&T) -> K,
) {
    *entries = entries
        .iter()
        .filter_map(|entry| {
            let old = previous.iter().find(|old| key(old) == key(entry));
            if old == Some(entry) {
                current.iter().find(|item| key(item) == key(entry)).cloned()
            } else {
                Some(entry.clone())
            }
        })
        .collect();
    for entry in current {
        if !previous.iter().any(|old| key(old) == key(entry))
            && !entries.iter().any(|item| key(item) == key(entry))
        {
            entries.push(entry.clone());
        }
    }
    entries.truncate(maximum);
}

#[derive(Debug, Error)]
pub enum PersistenceError {
    #[error("couldn't read or write the session file: {0}")]
    Io(#[source] io::Error),
    #[error("the session file is damaged: {0}")]
    Json(#[source] serde_json::Error),
    #[error("the session file is from a different Dusty version ({0})")]
    UnsupportedVersion(u32),
    #[error("the session file is too big")]
    TooLarge,
    #[error("the session file has too many entries")]
    TooManyEntries,
    #[error("a saved window placement is broken or repeated")]
    InvalidWindowRule,
    #[error("the saved session is damaged")]
    InvalidSession,
    #[error("a saved view is broken or repeated")]
    InvalidContentDescriptor,
    #[error("a saved view has a type Dusty doesn't know")]
    UnknownContentDescriptor,
    #[error("a saved view has a type that can't be reopened")]
    ForbiddenContentDescriptor,
    #[error("a saved view doesn't match the saved layout")]
    StaleContentDescriptor,
    #[error("an entry in the session file is too big")]
    EntryTooLarge,
    #[error("the session file has no folder")]
    InvalidPath,
    #[error("the session file isn't a regular file")]
    InvalidFileType,
    #[error("too many session saves are waiting")]
    QueueFull,
    #[error("the session saver stopped")]
    Stopped,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::PathBuf;

    use tempfile::tempdir;

    use crate::persistence::FOLDER_SESSION_LIMIT;
    use crate::persistence::HistoryWrite;
    use crate::persistence::MAXIMUM_DESCRIPTOR_ID_BYTES;
    use crate::persistence::SessionWrite;

    use crate::persistence::MAXIMUM_VIRTUAL_KEY_BYTES;

    use crate::persistence::PersistedContentDescriptor;

    use crate::persistence::PersistedLayout;

    use crate::persistence::PersistedLocation;

    use crate::persistence::PersistedPane;

    use crate::persistence::PersistedSession;

    use crate::persistence::PersistedState;

    use crate::persistence::PersistedTab;

    use crate::persistence::PersistedWindowPlacement;

    use crate::persistence::PersistedWindowRule;

    use crate::persistence::PersistenceError;

    use crate::persistence::PersistencePolicy;

    use crate::persistence::RecentFile;

    use crate::persistence::STATE_VERSION;

    use crate::persistence::read_state;

    use crate::persistence::write_state;

    #[test]
    fn non_utf8_paths_round_trip_in_every_persisted_location() {
        #[cfg(unix)]
        let name = {
            use std::os::unix::ffi::OsStringExt;
            std::ffi::OsString::from_vec(b"file-\xff".to_vec())
        };
        #[cfg(windows)]
        let name = {
            use std::os::windows::ffi::OsStringExt;
            std::ffi::OsString::from_wide(&[b'f' as u16, 0xd800])
        };
        let directory = tempdir().unwrap();
        let path = directory.path().join(name);
        let location = PersistedLocation {
            path: path.clone(),
            byte: 1,
            line: None,
            anchor: 1,
            scroll_line: 0,
            scroll_column: 0,
        };
        let mut state = state_with_horizontal_offsets();
        let session = state.session.as_mut().unwrap();
        session.roots = vec![directory.path().to_path_buf()];
        session.pinned = vec![path.clone()];
        session.tabs[0].focused_path = Some(path.clone());
        let PersistedLayout::Pane { pane } = &mut session.tabs[0].layout else {
            panic!("pane")
        };
        pane.path = path.clone();
        session.content_descriptors = vec![PersistedContentDescriptor {
            semantic_id: "text:0:0".into(),
            content_type: "builtin.text-buffer".into(),
            adapter: "text-buffer".into(),
            path: Some(path.clone()),
            provider: None,
            source: None,
            key: None,
            desired_placement: PersistedWindowPlacement::Tiled,
        }];
        state.recent_files = vec![RecentFile {
            path: path.clone(),
            opened_at: Some(1_700_000_000),
        }];
        state.marks = vec![crate::persistence::PersistedMark {
            name: "A".into(),
            location: location.clone(),
        }];
        state.jumps = vec![location.clone()];
        state.changes = vec![location];
        state.breakpoints = vec![crate::persistence::PersistedBreakpoint {
            id: Some(super::PersistedBreakpointId::fresh()),
            path: path.clone(),
            line: 1,
            disabled: false,
            column: None,
            condition: None,
            hit_condition: None,
            log_message: None,
        }];
        state.large_file_overrides = vec![crate::persistence::PersistedLargeFileOverride {
            path: path.clone(),
            mode: "on".into(),
        }];
        let policy = PersistencePolicy::default();
        let saved = directory.path().join("state.json");
        write_state(
            &saved,
            &state,
            None,
            &policy,
            SessionWrite::Replace,
            HistoryWrite::Merge,
            None,
        )
        .unwrap();
        let loaded = read_state(&saved, &policy).unwrap();
        assert_eq!(
            serde_json::to_value(&state).unwrap(),
            serde_json::to_value(&loaded).unwrap()
        );
        assert_eq!(loaded.recent_files[0].path, path);
        let session = loaded.session.unwrap();
        assert_eq!(session.content_descriptors[0].path, Some(path.clone()));
        assert_eq!(session.tabs[0].focused_path, Some(path));
    }

    // This fixture uses POSIX file-size limits and SIGXFSZ to force a write failure.
    #[cfg(unix)]
    #[test]
    fn failed_writes_remove_temporary_files_and_preserve_saved_state() {
        const CHILD: &str = "DUSTY_TEST_PERSISTENCE_FILE_LIMIT";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new("sh")
                .args(["-c", "ulimit -f 1; trap '' XFSZ; exec \"$@\"", "sh"])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "persistence::tests::failed_writes_remove_temporary_files_and_preserve_saved_state", "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.json");
        let policy = PersistencePolicy::default();
        let mut state = PersistedState::default();
        write_state(
            &path,
            &state,
            None,
            &policy,
            SessionWrite::Replace,
            HistoryWrite::Merge,
            None,
        )
        .unwrap();
        let original = fs::read(&path).unwrap();
        state.command_history.push("x".repeat(8192));
        assert!(matches!(
            write_state(
                &path,
                &state,
                None,
                &policy,
                SessionWrite::Replace,
                HistoryWrite::Merge,
                None,
            ),
            Err(PersistenceError::Io(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), original);
        let mut files = fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        files.sort();
        assert_eq!(files, ["state.json", "state.json.lock"]);
    }

    #[test]
    fn recent_files_saved_without_an_open_time_still_load() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.json");
        let mut saved = serde_json::to_value(PersistedState::default()).unwrap();
        saved["recent_files"] =
            serde_json::json!(["/old.rs", { "path": "/new.rs", "opened_at": 1_700_000_000 }]);
        fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        let loaded = read_state(&path, &PersistencePolicy::default()).unwrap();
        assert_eq!(
            loaded.recent_files,
            [
                RecentFile {
                    path: PathBuf::from("/old.rs"),
                    opened_at: None,
                },
                RecentFile {
                    path: PathBuf::from("/new.rs"),
                    opened_at: Some(1_700_000_000),
                },
            ]
        );
        // A file without a time is written back the old way.
        let written = serde_json::to_value(&loaded).unwrap();
        assert_eq!(written["recent_files"][0], "/old.rs");
    }

    #[test]
    fn recent_file_merges_keep_newest_first_and_apply_the_limit_after_merging() {
        let paths = |names: &[&str]| {
            names
                .iter()
                .map(|name| RecentFile {
                    path: PathBuf::from(name),
                    opened_at: None,
                })
                .collect::<Vec<_>>()
        };
        let previous = PersistedState {
            recent_files: paths(&["/a", "/b"]),
            ..PersistedState::default()
        };
        let current = PersistedState {
            recent_files: paths(&["/c", "/d", "/a", "/b"]),
            ..previous.clone()
        };
        let mut state = previous.clone();
        crate::persistence::merge_shared_state(
            &mut state,
            &current,
            Some(&previous),
            3,
            HistoryWrite::Merge,
        );
        assert_eq!(state.recent_files, paths(&["/c", "/d", "/a"]));

        // Local opens stay ahead of external opens, while local deletions stay deleted.
        state.recent_files = paths(&["/e", "/a"]);
        crate::persistence::merge_shared_state(
            &mut state,
            &current,
            Some(&previous),
            3,
            HistoryWrite::Merge,
        );
        assert_eq!(state.recent_files, paths(&["/e", "/c", "/d"]));

        let reordered = PersistedState {
            recent_files: paths(&["/b", "/a"]),
            ..previous.clone()
        };
        state = previous.clone();
        crate::persistence::merge_shared_state(
            &mut state,
            &reordered,
            Some(&previous),
            3,
            HistoryWrite::Merge,
        );
        assert_eq!(state.recent_files, reordered.recent_files);
        state = reordered.clone();
        crate::persistence::merge_shared_state(
            &mut state,
            &current,
            Some(&previous),
            3,
            HistoryWrite::Merge,
        );
        assert_eq!(state.recent_files, paths(&["/b", "/c", "/d"]));
    }

    #[test]
    fn concurrent_saves_merge_histories_marks_and_metadata_without_reviving_deletions() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.json");
        let policy = PersistencePolicy::default();
        let mut original = PersistedState::default();
        original.command_history.push("old".into());
        original.metadata.insert("old".into(), "old".into());
        write_state(
            &path,
            &original,
            None,
            &policy,
            SessionWrite::Replace,
            HistoryWrite::Merge,
            None,
        )
        .unwrap();
        let mut first = original.clone();
        first.recent_files.push(RecentFile {
            path: crate::files::absolute_test_path("/first"),
            opened_at: Some(1),
        });
        first.command_history.clear();
        first.command_history.push("first".into());
        first.metadata.clear();
        first.metadata.insert("first".into(), "first".into());
        first.marks.push(crate::persistence::PersistedMark {
            name: "A".into(),
            location: PersistedLocation {
                path: crate::files::absolute_test_path("/first"),
                byte: 0,
                line: None,
                anchor: 0,
                scroll_line: 0,
                scroll_column: 0,
            },
        });
        let mut second = original.clone();
        second.recent_files.push(RecentFile {
            path: crate::files::absolute_test_path("/second"),
            opened_at: Some(1),
        });
        second.command_history.push("second".into());
        second.metadata.insert("second".into(), "second".into());
        second.marks.push(crate::persistence::PersistedMark {
            name: "B".into(),
            location: PersistedLocation {
                path: crate::files::absolute_test_path("/second"),
                byte: 0,
                line: None,
                anchor: 0,
                scroll_line: 0,
                scroll_column: 0,
            },
        });
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for state in [&first, &second] {
                let barrier = &barrier;
                let path = &path;
                let original = &original;
                let policy = &policy;
                scope.spawn(move || {
                    barrier.wait();
                    write_state(
                        path,
                        state,
                        Some(original),
                        policy,
                        SessionWrite::Replace,
                        HistoryWrite::Merge,
                        None,
                    )
                    .unwrap();
                });
            }
        });
        let saved = read_state(&path, &policy).unwrap();
        assert!(
            saved
                .recent_files
                .iter()
                .any(|file| file.path == crate::files::absolute_test_path("/first"))
        );
        assert!(
            saved
                .recent_files
                .iter()
                .any(|file| file.path == crate::files::absolute_test_path("/second"))
        );
        assert!(saved.command_history.contains(&"first".into()));
        assert!(saved.command_history.contains(&"second".into()));
        assert!(!saved.command_history.contains(&"old".into()));
        assert_eq!(saved.marks.len(), 2);
        assert!(saved.metadata.contains_key("first"));
        assert!(saved.metadata.contains_key("second"));
        assert!(!saved.metadata.contains_key("old"));
        write_state(
            &path,
            &second,
            Some(&second),
            &policy,
            SessionWrite::Replace,
            HistoryWrite::Merge,
            None,
        )
        .unwrap();
        assert_eq!(read_state(&path, &policy).unwrap().marks.len(), 2);
    }

    #[test]
    fn snapshot_history_removes_middle_entries_without_reordering_the_disk() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.json");
        let policy = PersistencePolicy::default();
        let previous = PersistedState {
            command_history: ["a", "b", "c"].map(String::from).to_vec(),
            ..PersistedState::default()
        };
        let mut disk = previous.clone();
        disk.command_history.push("d".into());
        write_state(
            &path,
            &disk,
            None,
            &policy,
            SessionWrite::Replace,
            HistoryWrite::Merge,
            None,
        )
        .unwrap();
        let mut edited = previous.clone();
        edited.command_history.remove(1);
        write_state(
            &path,
            &edited,
            Some(&previous),
            &policy,
            SessionWrite::Keep,
            HistoryWrite::Merge,
            None,
        )
        .unwrap();
        assert_eq!(
            read_state(&path, &policy).unwrap().command_history,
            ["a", "c", "d"]
        );
    }

    #[test]
    fn history_retention_bounds_count_and_makes_room_for_the_layout() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.json");
        let mut state = state_with_horizontal_offsets();
        state.command_history = (0..super::HISTORY_LIMIT + 5)
            .map(|n| format!("{n}:{}", "x".repeat(200)))
            .collect();
        let policy = PersistencePolicy::default();
        write_state(
            &path,
            &state,
            None,
            &policy,
            SessionWrite::Replace,
            HistoryWrite::Append,
            None,
        )
        .unwrap();
        let saved = read_state(&path, &policy).unwrap();
        assert_eq!(saved.command_history, state.command_history[5..]);

        let smaller_path = directory.path().join("smaller.json");
        let small = PersistencePolicy {
            maximum_file_bytes: 4096,
            ..policy
        };
        write_state(
            &smaller_path,
            &state,
            None,
            &small,
            SessionWrite::Replace,
            HistoryWrite::Append,
            None,
        )
        .unwrap();
        let saved = read_state(&smaller_path, &small).unwrap();
        assert_eq!(saved.session, state.session);
        assert!(!saved.command_history.is_empty());
        assert!(saved.command_history.len() < super::HISTORY_LIMIT);
        assert!(state.command_history.ends_with(&saved.command_history));
    }

    #[test]
    fn co_located_breakpoint_deletions_survive_a_stale_save_and_restart() {
        use super::{
            PersistedBreakpoint, PersistedBreakpointId, PersistenceEvent, PersistenceWorker,
        };
        use std::time::{Duration, Instant};

        for legacy in [false, true] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("state.json");
            let policy = PersistencePolicy::default();
            let plain = PersistedBreakpoint {
                id: (!legacy).then(PersistedBreakpointId::fresh),
                path: directory.path().join("source.rs"),
                line: 2,
                disabled: false,
                column: None,
                condition: None,
                hit_condition: None,
                log_message: None,
            };
            let logpoint = PersistedBreakpoint {
                id: (!legacy).then(PersistedBreakpointId::fresh),
                log_message: Some("trace".into()),
                ..plain.clone()
            };
            let initial = PersistedState {
                breakpoints: vec![plain, logpoint],
                ..PersistedState::default()
            };
            fs::write(&path, serde_json::to_vec(&initial).unwrap()).unwrap();

            let wait = |worker: &PersistenceWorker| {
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    if let Some(event) = worker.try_event().unwrap() {
                        return event;
                    }
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(2));
                }
            };
            let load = |worker: &mut PersistenceWorker| {
                let id = worker.read(path.clone(), policy.clone()).unwrap();
                let PersistenceEvent::Loaded { request_id, state } = wait(worker) else {
                    panic!("expected persistence load");
                };
                assert_eq!(request_id, id);
                *state
            };
            let save = |worker: &mut PersistenceWorker, state: PersistedState| {
                let id = worker.write(path.clone(), state, policy.clone()).unwrap();
                assert!(
                    matches!(wait(worker), PersistenceEvent::Saved { request_id } if request_id == id)
                );
            };

            let mut current = PersistenceWorker::start(1);
            let mut stale = PersistenceWorker::start(1);
            let mut edited = load(&mut current);
            let untouched = load(&mut stale);
            assert_eq!(edited.breakpoints, untouched.breakpoints);
            assert_ne!(edited.breakpoints[0].id, edited.breakpoints[1].id);

            // Removing the plain row must not affect the independently moved logpoint.
            edited.breakpoints.remove(0);
            edited.breakpoints[0].line = 3;
            save(&mut current, edited.clone());
            save(&mut stale, untouched.clone());
            assert_eq!(
                load(&mut PersistenceWorker::start(1)).breakpoints,
                edited.breakpoints
            );

            edited.breakpoints.clear();
            save(&mut current, edited);
            save(&mut stale, untouched);
            assert!(
                load(&mut PersistenceWorker::start(1))
                    .breakpoints
                    .is_empty()
            );
        }
    }

    #[test]
    fn two_workers_keep_repeated_history_when_the_reader_has_no_edits() {
        use super::{PersistenceEvent, PersistenceWorker};

        let directory = tempdir().unwrap();
        let path = directory.path().join("state.json");
        let policy = PersistencePolicy::default();
        let mut writer = PersistenceWorker::start(1);
        let mut reader = PersistenceWorker::start(1);
        let wait = |worker: &PersistenceWorker| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                if let Some(event) = worker.try_event().unwrap() {
                    break event;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
        };

        let save = |worker: &mut PersistenceWorker, commands: &[&str], ignored_read| {
            let id = worker
                .write_with_session_policy(
                    path.clone(),
                    PersistedState {
                        command_history: commands.iter().map(|command| (*command).into()).collect(),
                        ..PersistedState::default()
                    },
                    policy.clone(),
                    SessionWrite::Keep,
                    ignored_read,
                    HistoryWrite::Append,
                )
                .unwrap();
            assert!(matches!(
                wait(worker),
                PersistenceEvent::Saved { request_id } if request_id == id
            ));
        };
        save(&mut writer, &["help", "set number"], None);
        let ignored = reader.read(path.clone(), policy.clone()).unwrap();
        assert!(matches!(
            wait(&reader),
            PersistenceEvent::Loaded { request_id, .. } if request_id == ignored
        ));
        save(&mut writer, &["help"], None);
        let before = fs::read(&path).unwrap();
        assert_eq!(
            read_state(&path, &policy).unwrap().command_history,
            ["help", "set number", "help"]
        );

        save(&mut reader, &[], Some(ignored));
        assert_eq!(fs::read(&path).unwrap(), before);
        save(&mut reader, &["set number"], None);
        assert_eq!(
            read_state(&path, &policy).unwrap().command_history,
            ["help", "set number", "help", "set number"]
        );
    }

    fn folder_session(root: &str) -> PersistedSession {
        let mut session = state_with_horizontal_offsets().session.expect("session");
        session.roots = vec![crate::files::absolute_test_path(root)];
        session
    }

    #[test]
    fn each_folder_keeps_its_own_layout_when_another_folder_saves_or_closes_everything() {
        use super::{PersistenceEvent, PersistenceWorker};

        let directory = tempdir().unwrap();
        let path = directory.path().join("state.json");
        let policy = PersistencePolicy::default();
        let (project, course) = (folder_session("/project"), folder_session("/course"));
        let mut first = PersistenceWorker::start(1);
        let mut second = PersistenceWorker::start(1);
        first.set_folder(project.roots.clone());
        second.set_folder(course.roots.clone());
        let wait = |worker: &PersistenceWorker| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                if let Some(event) = worker.try_event().unwrap() {
                    break event;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
        };
        let save = |worker: &mut PersistenceWorker, session: Option<PersistedSession>| {
            worker
                .write(
                    path.clone(),
                    PersistedState {
                        session,
                        ..PersistedState::default()
                    },
                    policy.clone(),
                )
                .unwrap();
            assert!(matches!(wait(worker), PersistenceEvent::Saved { .. }));
        };
        let load = |worker: &mut PersistenceWorker| {
            worker.read(path.clone(), policy.clone()).unwrap();
            match wait(worker) {
                PersistenceEvent::Loaded { state, .. } => *state,
                event => panic!("expected a load, got {event:?}"),
            }
        };

        save(&mut first, Some(project.clone()));
        save(&mut second, Some(course.clone()));
        let disk = read_state(&path, &policy).unwrap();
        assert_eq!(disk.session.as_ref(), Some(&course));
        assert_eq!(disk.other_sessions, std::slice::from_ref(&project));

        // Each folder reads back only its own layout.
        let loaded = load(&mut first);
        assert_eq!(loaded.session.as_ref(), Some(&project));
        assert!(loaded.other_sessions.is_empty());
        assert_eq!(load(&mut second).session.as_ref(), Some(&course));

        // Quitting the course folder with nothing open forgets only its layout.
        save(&mut second, None);
        let disk = read_state(&path, &policy).unwrap();
        assert_eq!(disk.session.as_ref(), Some(&project));
        assert!(disk.other_sessions.is_empty());
        assert_eq!(load(&mut second).session, None);

        // A layout checkpoint for one folder leaves the other folder's layout alone.
        let mut checkpoint = course.clone();
        checkpoint.active_tab = 0;
        checkpoint.pinned = vec![crate::files::absolute_test_path("/course/notes.md")];
        second
            .checkpoint_layout(path.clone(), policy.clone(), Some(checkpoint.clone()))
            .unwrap();
        assert!(matches!(wait(&second), PersistenceEvent::Edited { .. }));
        let disk = read_state(&path, &policy).unwrap();
        assert_eq!(disk.session_for(&course.roots), Some(&checkpoint));
        assert_eq!(disk.session_for(&project.roots), Some(&project));
    }

    #[test]
    fn saved_layouts_of_other_folders_are_limited_newest_first() {
        let mut state = PersistedState::default();
        for index in 0..=FOLDER_SESSION_LIMIT + 1 {
            state.set_session_for(&[], Some(folder_session(&format!("/folder{index}"))));
        }
        let newest = FOLDER_SESSION_LIMIT + 1;
        assert_eq!(
            state.session.as_ref().map(|session| session.roots.clone()),
            Some(vec![crate::files::absolute_test_path(&format!(
                "/folder{newest}"
            ))])
        );
        assert_eq!(state.other_sessions.len(), FOLDER_SESSION_LIMIT);
        assert_eq!(
            state.other_sessions[0].roots,
            [crate::files::absolute_test_path(&format!(
                "/folder{}",
                newest - 1
            ))]
        );
        assert!(
            state
                .session_for(&folder_session("/folder0").roots)
                .is_none()
        );
        state.validate(&PersistencePolicy::default()).unwrap();

        // Saving a folder again moves it to the front instead of keeping two copies.
        state.set_session_for(&[], Some(folder_session("/folder5")));
        assert_eq!(state.other_sessions.len(), FOLDER_SESSION_LIMIT);
        assert_eq!(
            state
                .sessions()
                .filter(|session| session.roots == folder_session("/folder5").roots)
                .count(),
            1
        );
    }

    fn state_with_horizontal_offsets() -> PersistedState {
        PersistedState {
            version: STATE_VERSION,
            session: Some(PersistedSession {
                roots: vec![crate::files::absolute_test_path("/workspace")],
                tabs: vec![PersistedTab {
                    layout: PersistedLayout::Pane {
                        pane: PersistedPane {
                            path: crate::files::absolute_test_path("/workspace/main.rs"),
                            cursor: 27,
                            anchor: 27,
                            scroll_wrap_byte: None,
                            scroll_line: 3,
                            scroll_column: 19,
                        },
                    },
                    focused_path: Some(crate::files::absolute_test_path("/workspace/main.rs")),
                    focused_pane: Some(0),
                }],
                active_tab: 0,
                window_rules: vec![PersistedWindowRule {
                    content_type: "builtin.explorer".into(),
                    placement: PersistedWindowPlacement::Docked {
                        edge: "left".into(),
                        size: 41,
                    },
                }],
                content_descriptors: Vec::new(),
                pinned: Vec::new(),
            }),
            jumps: vec![PersistedLocation {
                path: crate::files::absolute_test_path("/workspace/main.rs"),
                byte: 27,
                line: None,
                anchor: 27,
                scroll_line: 3,
                scroll_column: 17,
            }],
            metadata: BTreeMap::new(),
            ..PersistedState::default()
        }
    }

    #[test]
    fn pane_and_navigation_scroll_columns_round_trip_strictly() {
        let root = tempdir().expect("temporary persistence directory");
        let path = root.path().join("state.json");
        let policy = PersistencePolicy::default();
        write_state(
            &path,
            &state_with_horizontal_offsets(),
            None,
            &policy,
            SessionWrite::Replace,
            HistoryWrite::Merge,
            None,
        )
        .expect("write state");
        let restored = read_state(&path, &policy).expect("read state");
        let pane = match &restored.session.as_ref().expect("session").tabs[0].layout {
            PersistedLayout::Pane { pane } => pane,
            PersistedLayout::Split { .. } => panic!("expected pane"),
        };
        assert_eq!(pane.scroll_column, 19);
        assert_eq!(restored.jumps[0].scroll_column, 17);
    }

    #[test]
    fn semantic_window_rules_round_trip_and_reject_missing_duplicate_or_invalid_data() {
        let state = state_with_horizontal_offsets();
        let encoded = serde_json::to_value(&state).expect("serialize state");
        let decoded: PersistedState = serde_json::from_value(encoded.clone()).expect("strict rule");
        assert_eq!(
            decoded.session.expect("session").window_rules[0].content_type,
            "builtin.explorer"
        );

        let mut missing = encoded.clone();
        missing["session"]
            .as_object_mut()
            .expect("session")
            .remove("window_rules");
        assert!(serde_json::from_value::<PersistedState>(missing).is_err());

        let mut unknown_field = encoded.clone();
        unknown_field["session"]["window_rules"][0]["runtime_window_id"] = serde_json::json!(42);
        assert!(serde_json::from_value::<PersistedState>(unknown_field).is_err());

        let mut duplicated: PersistedState =
            serde_json::from_value(encoded.clone()).expect("decode duplicate candidate");
        let duplicate = duplicated.session.as_ref().expect("session").window_rules[0].clone();
        duplicated
            .session
            .as_mut()
            .expect("session")
            .window_rules
            .push(duplicate);
        assert!(matches!(
            duplicated.validate(&PersistencePolicy::default()),
            Err(PersistenceError::InvalidWindowRule)
        ));

        let mut invalid: PersistedState =
            serde_json::from_value(encoded.clone()).expect("decode invalid");
        invalid.session.as_mut().expect("session").window_rules[0].placement =
            PersistedWindowPlacement::Docked {
                edge: "diagonal".into(),
                size: 0,
            };
        assert!(matches!(
            invalid.validate(&PersistencePolicy::default()),
            Err(PersistenceError::InvalidWindowRule)
        ));

        let mut unsupported: PersistedState =
            serde_json::from_value(encoded.clone()).expect("decode unsupported");
        unsupported.session.as_mut().expect("session").window_rules[0].content_type =
            "plugin.unknown".into();
        assert!(matches!(
            unsupported.validate(&PersistencePolicy::default()),
            Err(PersistenceError::InvalidWindowRule)
        ));

        let mut two_fullscreen: PersistedState =
            serde_json::from_value(encoded).expect("decode fullscreen");
        let rules = &mut two_fullscreen
            .session
            .as_mut()
            .expect("session")
            .window_rules;
        rules[0].placement = PersistedWindowPlacement::Fullscreen;
        rules.push(PersistedWindowRule {
            content_type: "builtin.terminal".into(),
            placement: PersistedWindowPlacement::Fullscreen,
        });
        assert!(matches!(
            two_fullscreen.validate(&PersistencePolicy::default()),
            Err(PersistenceError::InvalidWindowRule)
        ));
    }

    #[test]
    fn content_descriptors_are_bounded_strict_semantic_and_authority_free() {
        let mut state = state_with_horizontal_offsets();
        let descriptor = PersistedContentDescriptor {
            semantic_id: "text:0:0".into(),
            content_type: "builtin.text-buffer".into(),
            adapter: "text-buffer".into(),
            path: Some(crate::files::absolute_test_path("/workspace/main.rs")),
            provider: None,
            source: None,
            key: None,
            desired_placement: PersistedWindowPlacement::Floating {
                x: 80,
                y: 12,
                width: 91,
                height: 37,
            },
        };
        state.session.as_mut().expect("session").content_descriptors = vec![descriptor.clone()];
        state
            .validate(&PersistencePolicy::default())
            .expect("valid semantic descriptor");
        let encoded = serde_json::to_string(&state).expect("encode descriptor");
        for forbidden in [
            "content_id",
            "view_id",
            "window_id",
            "instance_id",
            "capabilities",
            "callback",
            "pty",
            "process",
            "cells",
        ] {
            assert!(!encoded.contains(forbidden), "serialized {forbidden}");
        }

        let mut unknown_field = serde_json::to_value(&state).expect("value");
        unknown_field["session"]["content_descriptors"][0]["runtime_id"] = serde_json::json!(7);
        assert!(serde_json::from_value::<PersistedState>(unknown_field).is_err());

        let mut duplicate = state.clone();
        duplicate
            .session
            .as_mut()
            .expect("session")
            .content_descriptors
            .push(descriptor.clone());
        assert!(matches!(
            duplicate.validate(&PersistencePolicy::default()),
            Err(PersistenceError::InvalidContentDescriptor)
        ));

        let mut stale = state.clone();
        stale.session.as_mut().expect("session").content_descriptors[0].path =
            Some(crate::files::absolute_test_path("/workspace/other.rs"));
        assert!(matches!(
            stale.validate(&PersistencePolicy::default()),
            Err(PersistenceError::StaleContentDescriptor)
        ));

        let mut oversized = state.clone();
        oversized
            .session
            .as_mut()
            .expect("session")
            .content_descriptors[0]
            .semantic_id = "x".repeat(MAXIMUM_DESCRIPTOR_ID_BYTES + 1);
        assert!(matches!(
            oversized.validate(&PersistencePolicy::default()),
            Err(PersistenceError::InvalidContentDescriptor)
        ));

        let mut invalid_placement = state.clone();
        invalid_placement
            .session
            .as_mut()
            .expect("session")
            .content_descriptors[0]
            .desired_placement = PersistedWindowPlacement::Floating {
            x: 0,
            y: 0,
            width: 0,
            height: 1,
        };
        assert!(matches!(
            invalid_placement.validate(&PersistencePolicy::default()),
            Err(PersistenceError::InvalidContentDescriptor)
        ));

        let mut unknown = state;
        unknown
            .session
            .as_mut()
            .expect("session")
            .content_descriptors[0]
            .adapter = "future-surface".into();
        assert!(matches!(
            unknown.validate(&PersistencePolicy::default()),
            Err(PersistenceError::UnknownContentDescriptor)
        ));
    }

    #[test]
    fn forbidden_and_unavailable_descriptors_are_distinguished_without_live_authority() {
        let descriptor = PersistedContentDescriptor {
            semantic_id: "virtual:0".into(),
            content_type: "builtin.virtual-document".into(),
            adapter: "virtual-document".into(),
            path: None,
            provider: Some("plugin.demo".into()),
            source: Some("plugin.demo.help".into()),
            key: Some("index".into()),
            desired_placement: PersistedWindowPlacement::Hidden,
        };
        let mut state = state_with_horizontal_offsets();
        state.session.as_mut().expect("session").tabs.clear();
        state
            .session
            .as_mut()
            .expect("session")
            .window_rules
            .clear();
        state.session.as_mut().expect("session").content_descriptors = vec![descriptor.clone()];
        state
            .validate(&PersistencePolicy::default())
            .expect("bounded unavailable provider descriptor");
        assert_eq!(
            state
                .session
                .as_ref()
                .expect("session")
                .unavailable_virtual_descriptors(),
            BTreeSet::from(["plugin.demo:plugin.demo.help:index".into()])
        );

        for (adapter, content_type) in [
            ("terminal-session", "builtin.terminal"),
            ("external-tui", "builtin.external-tui"),
            ("declarative-ui", "builtin.explorer"),
            ("declarative-ui", "plugin.demo.retained"),
            ("private-cell-surface", "plugin.demo.private"),
        ] {
            let mut forbidden = state.clone();
            let target = &mut forbidden
                .session
                .as_mut()
                .expect("session")
                .content_descriptors[0];
            target.adapter = adapter.into();
            target.content_type = content_type.into();
            target.path = None;
            assert!(matches!(
                forbidden.validate(&PersistencePolicy::default()),
                Err(PersistenceError::ForbiddenContentDescriptor)
            ));
        }

        let mut oversized_key = state.clone();
        oversized_key
            .session
            .as_mut()
            .expect("session")
            .content_descriptors[0]
            .key = Some("k".repeat(MAXIMUM_VIRTUAL_KEY_BYTES + 1));
        assert!(matches!(
            oversized_key.validate(&PersistencePolicy::default()),
            Err(PersistenceError::InvalidContentDescriptor)
        ));

        let mut too_many = state;
        too_many
            .session
            .as_mut()
            .expect("session")
            .content_descriptors
            .push(PersistedContentDescriptor {
                semantic_id: "virtual:1".into(),
                ..descriptor
            });
        assert!(matches!(
            too_many.validate(&PersistencePolicy {
                maximum_file_bytes: usize::MAX,
                maximum_entries: 1,
            }),
            Err(PersistenceError::TooManyEntries)
        ));
    }

    #[test]
    fn pre_v1_missing_unknown_and_oversized_scroll_columns_are_rejected() {
        let state = state_with_horizontal_offsets();
        let mut legacy_schema_2 = serde_json::to_value(&state).expect("serialize state");
        legacy_schema_2["session"]
            .as_object_mut()
            .expect("session")
            .remove("content_descriptors");
        let legacy: PersistedState =
            serde_json::from_value(legacy_schema_2).expect("legacy schema-2 state");
        legacy
            .validate(&PersistencePolicy::default())
            .expect("legacy descriptor omission");

        let mut unsupported = state.clone();
        unsupported.version = STATE_VERSION + 1;
        assert!(matches!(
            unsupported.validate(&PersistencePolicy::default()),
            Err(PersistenceError::UnsupportedVersion(_))
        ));

        let mut value = serde_json::to_value(&state).expect("serialize state");
        value["jumps"][0]
            .as_object_mut()
            .expect("jump object")
            .remove("scroll_column");
        assert!(serde_json::from_value::<PersistedState>(value).is_err());

        let mut value = serde_json::to_value(&state).expect("serialize state");
        value["jumps"][0]["legacy_scroll_x"] = serde_json::json!(4);
        assert!(serde_json::from_value::<PersistedState>(value).is_err());

        let root = tempdir().expect("temporary persistence directory");
        let path = root.path().join("hostile.json");
        let mut value = serde_json::to_value(&state).expect("serialize state");
        value["jumps"][0]["scroll_column"] = serde_json::json!(1_000_000_001_u64);
        fs::write(
            &path,
            serde_json::to_vec(&value).expect("encode hostile state"),
        )
        .expect("write hostile state");
        assert!(matches!(
            read_state(&path, &PersistencePolicy::default()),
            Err(PersistenceError::EntryTooLarge)
        ));
    }
}
