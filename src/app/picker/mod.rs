//! Canonical picker rows, actions, interaction and derived presentation.
use crate::app::search::Search;
use crate::app::workspace::WorkspaceVersion;
use crate::persistence::PersistedLocation;
use crate::plugins::PluginLoadId;
use crate::tools::RegistryPackageMetadata;
use crate::tools::RegistryPackageSummary;
use crate::ui::PickerCell;
use crate::ui::PickerRow;
use crate::ui::PickerSurfaceKind;
use crate::ui::PickerUiState;
use crate::ui::Style;
use crate::workspace::PickerItem;
use crate::workspace::PickerItemId;
use crate::workspace::PickerState;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

const PICKER_LOADING_DELAY: std::time::Duration = std::time::Duration::from_millis(300);
#[derive(Clone, Debug)]
pub(in crate::app) enum PickerPayload {
    Selection(String),
    Breakpoint {
        path: PathBuf,
        identity: crate::app::debugger::BreakpointId,
    },
    Plugin(crate::app::plugins::browser::PluginChoice),
    /// A row whose whole text opens in a popup with this title, such as a past notice.
    Notice {
        title: String,
        text: String,
    },
    /// A row that groups others and is not an action: accepting it does nothing, and
    /// selection steps over it.
    Section,
    /// A workspace from the project list.
    Project(std::path::PathBuf),
    /// A recovery journal, by the journal's own path.
    Recovery(std::path::PathBuf),
    /// A code lens resolved and run on the server that offered it.
    LspCodeLens {
        server: String,
        context: Box<crate::language::lsp::EditContext>,
        lens: crate::language::lsp::LspCodeLens,
    },
    /// A row of one of the agent pickers.
    Agent(crate::app::agent::AgentChoice),
    /// Where the tutor starts: the saved step, or the first one in a language.
    Tutor(crate::app::tutor::TutorStart),
    /// A pull request number from `gh pr list`.
    PullRequest {
        root: PathBuf,
        request_id: u64,
        number: u64,
        local: Option<PathBuf>,
    },
    GitWorktree {
        main: bool,
        /// Carried so the open and close commands act on the row's own worktree instead of
        /// re-deriving a path from display text.
        #[allow(dead_code)]
        path: std::path::PathBuf,
        removal_target: Option<crate::git::GitWorktreeTarget>,
    },
    Theme(crate::app::configuration::ThemeKey),
    WorkspaceSearch(String),
    LspLocation(
        crate::language::lsp::LspLocation,
        crate::editor::text::PositionEncoding,
    ),
    Diagnostic(
        crate::app::diagnostics::DiagnosticKey,
        crate::workspace::DiagnosticSeverity,
    ),
    CodeAction(crate::app::language::edits::CodeActionKey),
    Buffer(crate::editor::BufferId),
    Command(String),
    ProposalFile(usize),
    Terminal(crate::app::terminal::TerminalKey),
    Window(crate::windows::WindowId),
    LspSession(String),
    Debug(crate::app::debugger::DebugKey),
    DebugLaunch(Box<crate::app::debugger::PresetLaunch>),
    DebugConfiguration(String),
    RecentFile(PathBuf),
    PersistedLocation(PersistedLocation),
    GitHunk {
        path: PathBuf,
        status_revision: u64,
        repository: crate::git::GitRepositoryId,
        hunk: crate::git::GitHunkId,
        new_line: usize,
    },
    MatcherSource(MatcherSource),
    TaskTest(crate::app::tasks::TestKey),
    TaskOutput(String),
    RegistrySummary(RegistryPackageSummary),
    RegistryMetadata(Box<RegistryPackageMetadata>),
    PluginProviderItem {
        plugin: String,
        load: PluginLoadId,
        request: u64,
        item: String,
        action_command: String,
    },
}

#[derive(Clone)]
pub(in crate::app) struct PickerEpoch(Arc<()>);
#[derive(Clone, Copy)]
pub(in crate::app) enum PickerOrigin {
    Problems(Option<crate::editor::BufferId>),
    General,
    Output(u64),
    Breakpoints,
    Plugins,
    PluginProvider(u64),
    WorkspaceEdit(crate::workspace::ProposalId),
    Files,
    Grep,
    LspLocations,
    CodeActions(u64),
}
pub(in crate::app) struct PickerContent {
    pub surface: PickerSurfaceKind,
    pub origin: PickerOrigin,
    pub title: String,
    pub items: Vec<(PickerItem, PickerPayload)>,
    pub query: String,
    pub complete: bool,
}
pub(in crate::app) struct PickerInteraction {
    state: PickerState,
    payloads: HashMap<PickerItemId, PickerPayload>,
    surface: PickerSurfaceKind,
    /// The surface's own footer legend, describing what its keys do here rather than the
    /// widget's mode. `None` leaves the projected keymap hint in place.
    footer: Option<String>,
    /// Which comparison the change surface's diff pane is showing. Only meaningful for that
    /// surface; it is where `Tab` switches between the unstaged and staged layers.
    changes_other_layer: bool,
    /// Where the diff pane starts. `None` until the next layout places it on the first change.
    preview_scroll: Option<usize>,
    /// The diff pane's height in the last layout, which is what a page key moves by.
    preview_rows: usize,
    origin: PickerOrigin,
    source: (WorkspaceVersion, u64),
    epoch: PickerEpoch,
    waiting_since: Option<Instant>,
}
#[derive(Default)]
pub(in crate::app) struct Picker {
    interaction: Option<PickerInteraction>,
    stream_id: u64,
    /// The surface that help was opened over, kept so closing help returns the user to the
    /// question they were looking at. Depth one: help opened over help replaces this, so the
    /// snapshot can never grow into an unbounded stack.
    suspended: Option<PickerInteraction>,
    /// Whether the surface on screen right now is a help page. Only then does closing resume
    /// the suspended surface; closing any other picker closes it as it always did.
    help_open: bool,
    /// Set while the funnel that opens a help page is installing that page, so the install
    /// does not discard the very snapshot the page was opened to preserve.
    help_install: bool,
    replacement: replacement::SelectReplacement,
}
impl Picker {
    /// Move the current surface aside so help can take the picker. Only one surface is ever
    /// suspended: help is a page you read and leave, not a place you nest.
    pub(in crate::app) fn suspend_for_help(&mut self) {
        self.help_install = true;
        if self.help_open {
            // Help opened over help: the page underneath is another help page, so the snapshot
            // the user actually wants is the one already saved. Depth stays one: the
            // intermediate page is dropped rather than stacked.
            self.interaction = None;
            return;
        }
        if self.interaction.is_some() {
            self.suspended = self.interaction.take();
        }
    }
    /// Whether the surface on screen is a help page. Accepting a row inside help is not an
    /// invocation, so the accept path asks this before it runs a row's command.
    pub(in crate::app) fn help_is_open(&self) -> bool {
        self.help_open
    }
    /// Mark that the surface now on screen is a help page. Called after the page is installed,
    /// so the install itself cannot discard what was suspended for it.
    pub(in crate::app) fn mark_help_open(&mut self) {
        self.help_open = true;
    }
    /// Consume the one-shot marker left by the help funnel, so an ordinary install still
    /// discards a stale snapshot while a help page's own install does not.
    fn take_help_install(&mut self) -> bool {
        std::mem::take(&mut self.help_install)
    }
    /// If help is on screen, put the suspended surface back, preserving its query, its rows and
    /// its selected row, and report that the close was absorbed. Returns false when the surface
    /// being closed is not help, so an ordinary close still closes.
    pub(in crate::app) fn resume_after_help(&mut self) -> bool {
        if !self.help_open {
            return false;
        }
        self.help_open = false;
        match self.suspended.take() {
            Some(previous) => {
                self.interaction = Some(previous);
                true
            }
            // Nothing was underneath, so this close closes the help page itself. Absorbing it
            // here would leave the page on screen with no way to dismiss it.
            None => false,
        }
    }
}

/// More grep rows than any terminal is tall.
pub(in crate::app) const GREP_ROWS_ON_SCREEN: usize = 200;

#[derive(Clone, Debug)]
pub(in crate::app) struct MatcherSource {
    pub(in crate::app) path: PathBuf,
    pub(in crate::app) line: usize,
    pub(in crate::app) column: usize,
    pub(in crate::app) encoding: crate::editor::text::PositionEncoding,
}

/// A surface's own footer legend: what its keys do on that surface, rather than the widget's
/// mode. Only the surfaces that draw a footer have one.
pub(in crate::app) fn surface_footer(surface: PickerSurfaceKind) -> Option<String> {
    match surface {
        // The change surface sets its own legend so it can carry the live staged count.
        PickerSurfaceKind::Changes => None,
        _ => None,
    }
}

/// The columns a change row draws: the two-character status code, the path, and an unsaved
/// badge when the buffer has edits.
///
/// The status code is its own glyph column rather than a colour, so the meaning survives a
/// terminal without colour. The path column is flexible, so a narrow picker clips the path
/// instead of the provenance.
/// A choice with an icon: the badge is the icon, coloured as the explorer colours the file
/// named by the row's source, such as `practice.rs`.
pub(in crate::app) fn choice_row_cells(
    source: &crate::workspace::PickerRowPresentation,
) -> Vec<PickerCell> {
    let icon = crate::files::file_icon(&source.source).map_or(Style::ExplorerIcon, |icon| {
        crate::ui::explorer_segment_style(crate::app::explorer::explorer_icon_role(icon.color))
    });
    let label = format!("{}  ", source.label);
    let width = u16::try_from(label.chars().count()).unwrap_or(u16::MAX);
    vec![
        PickerCell::new(format!("{} ", source.badge), icon, 2),
        PickerCell::new(label, Style::Default, width),
        PickerCell::flex(source.detail.clone(), Style::Muted),
    ]
}

/// Match-first grep columns: icon and highlighted code, followed by path, line and column.
/// The renderer fits the last three cells to the available location column.
pub(in crate::app) fn grep_row_cells(
    found: &crate::files::WorkspaceSearchMatch,
    row: &crate::workspace::PickerRowPresentation,
    file_icon: Option<&str>,
) -> Vec<PickerCell> {
    let path = found.relative_path.display().to_string();
    let line = found.line.saturating_add(1).to_string();
    let column = found.column.saturating_add(1).to_string();
    let mut cells = path_cells(&path, "", file_icon);
    cells.truncate(usize::from(file_icon.is_some()));
    let text = found.line_text.as_str();
    let start = text
        .get(..found.column)
        .filter(|prefix| prefix.trim_start().chars().count() > 24)
        .and_then(|prefix| prefix.char_indices().rev().nth(16))
        .map_or(0, |(offset, _)| offset);
    let text = text[start..].trim();
    if start > 0 {
        cells.push(cell("…", Style::Muted));
    }
    let spans = crate::language::syntax::language_for_path(&found.canonical_path)
        .map(|language| crate::language::syntax::highlight(language, text))
        .unwrap_or_default();
    let mut at = 0;
    for span in spans {
        let (Some(before), Some(styled)) =
            (text.get(at..span.start), text.get(span.start..span.end))
        else {
            continue;
        };
        cells.push(cell(before, Style::Default));
        cells.push(cell(styled, Style::Syntax(span.role)));
        at = span.end;
    }
    cells.push(cell(text.get(at..).unwrap_or_default(), Style::Default));
    cells.retain(|cell| !cell.text.is_empty());
    let path = if row.source.is_empty() {
        path
    } else {
        format!("{}/{path}", row.source)
    };
    cells.push(cell(&path, Style::Muted));
    cells.push(cell(&format!(":{line}"), Style::Accent));
    cells.push(cell(&format!(":{column}"), Style::Muted));
    cells
}

/// A path as LazyVim's pickers draw it: the file's icon, then the folder dimmed and the
/// name bright. With more than one root the root's name comes first, dimmed too.
pub(in crate::app) fn path_cells(
    path: &str,
    root: &str,
    file_icon: Option<&str>,
) -> Vec<PickerCell> {
    let split = path.rfind(std::path::is_separator).map_or(0, |at| at + 1);
    let (folder, name) = path.split_at(split);
    let mut cells = Vec::new();
    if let Some(fallback) = file_icon {
        let (glyph, style) =
            crate::files::file_icon(name).map_or((fallback, Style::ExplorerIcon), |icon| {
                let role = crate::app::explorer::explorer_icon_role(icon.color);
                (icon.glyph, crate::ui::explorer_segment_style(role))
            });
        cells.push(cell(&format!("{glyph} "), style));
    }
    if !root.is_empty() {
        cells.push(cell(&format!("{root}/"), Style::Muted));
    }
    if !folder.is_empty() {
        cells.push(cell(folder, Style::Muted));
    }
    cells.push(cell(name, Style::Default));
    cells
}

/// A cell exactly as wide as its text.
fn cell(text: &str, style: Style) -> PickerCell {
    let width = unicode_width::UnicodeWidthStr::width(text);
    PickerCell::new(text, style, u16::try_from(width).unwrap_or(u16::MAX))
}

pub(in crate::app) fn changes_row_cells(
    source: &crate::workspace::PickerRowPresentation,
) -> Vec<PickerCell> {
    let code = source.source.clone();
    let status_style = match code.chars().next() {
        // A path with only unsaved edits has no comparison code to colour.
        Some(' ') | None => Style::Muted,
        // Unmerged: both sides touched it.
        Some('U') => Style::Error,
        // Untracked.
        Some('?') => Style::Muted,
        Some('A') => Style::StatusAccent,
        Some('D') => Style::Error,
        Some('R') => Style::Warning,
        _ => Style::Warning,
    };
    let mut cells = vec![
        PickerCell::new(code, status_style, 3),
        PickerCell::flex(source.label.clone(), Style::Default),
    ];
    // The section header already names the comparison, so only an unsaved buffer gets a badge.
    if !source.badge.is_empty() {
        let badge = format!(" {}", source.badge);
        let width = u16::try_from(badge.chars().count()).unwrap_or(u16::MAX);
        cells.push(PickerCell::new(badge, Style::Warning, width));
    }
    cells
}

pub(in crate::app) mod palette;
pub(in crate::app) mod preview;

pub(in crate::app) mod commands;
pub(in crate::app) mod replacement;

impl Search {
    pub(in crate::app) fn plugin_browser_open(&self) -> bool {
        self.picker
            .interaction
            .as_ref()
            .is_some_and(|picker| matches!(picker.origin, PickerOrigin::Plugins))
    }

    pub(in crate::app) fn breakpoint_picker_open(
        &self,
        scope: WorkspaceVersion,
        configuration: u64,
    ) -> bool {
        let source = (scope, configuration);
        [
            self.picker.interaction.as_ref(),
            self.picker.suspended.as_ref(),
        ]
        .into_iter()
        .flatten()
        .any(|picker| matches!(picker.origin, PickerOrigin::Breakpoints) && picker.source == source)
    }

    pub(in crate::app) fn install_picker(
        &mut self,
        content: PickerContent,
        maximum: usize,
        scope: WorkspaceVersion,
        configuration: u64,
    ) -> Result<PickerEpoch, &'static str> {
        let stream_id = self
            .picker
            .stream_id
            .checked_add(1)
            .ok_or("picker stream identity exhausted")?;
        let help_install = self.picker.take_help_install();
        let same_interaction = |picker: &PickerInteraction| {
            let same_origin = match (picker.origin, content.origin) {
                (PickerOrigin::Files, PickerOrigin::Files)
                | (PickerOrigin::Grep, PickerOrigin::Grep)
                | (PickerOrigin::Plugins, PickerOrigin::Plugins)
                | (PickerOrigin::Breakpoints, PickerOrigin::Breakpoints) => true,
                (PickerOrigin::Problems(a), PickerOrigin::Problems(b)) => a == b,
                (PickerOrigin::CodeActions(a), PickerOrigin::CodeActions(b)) => a == b,
                (PickerOrigin::Output(a), PickerOrigin::Output(b)) => a == b,
                (PickerOrigin::PluginProvider(a), PickerOrigin::PluginProvider(b)) => a == b,
                (PickerOrigin::WorkspaceEdit(a), PickerOrigin::WorkspaceEdit(b)) => a == b,
                _ => false,
            };
            picker.source == (scope.clone(), configuration) && same_origin
        };
        let refresh_suspended = !help_install
            && self.picker.help_open
            && self.picker.suspended.as_ref().is_some_and(same_interaction);
        if !help_install && self.picker.help_open && !refresh_suspended {
            // A genuinely new surface supersedes both the help page and what it was showing, so
            // the stale snapshot is dropped rather than restored later.
            self.picker.help_open = false;
            self.picker.suspended = None;
        }
        // Stream refreshes replace rows, not the user's interaction. A new search
        // invocation closes the old picker before starting its producer.
        let slot = if refresh_suspended {
            &mut self.picker.suspended
        } else {
            &mut self.picker.interaction
        };
        let previous = if slot.as_ref().is_some_and(same_interaction) {
            slot.take()
        } else {
            None
        };
        let mut state = PickerState::new(stream_id, content.title, maximum);
        if matches!(
            content.origin,
            PickerOrigin::Problems(_) | PickerOrigin::CodeActions(_)
        ) {
            state.preserve_item_order();
        }
        let mut payloads = HashMap::new();
        state.append(
            stream_id,
            content.items.into_iter().filter_map(|(item, payload)| {
                // First row wins, exactly as PickerState::append does; overflow is never retained.
                if let Entry::Vacant(entry) = payloads.entry(item.id.clone()) {
                    entry.insert(payload);
                    Some(item)
                } else {
                    None
                }
            }),
            content.complete,
        );
        let mut epoch = PickerEpoch(Arc::new(()));
        let mut query = content.query;
        if let Some(previous) = &previous {
            let previous_query = previous.state.query();
            epoch = previous.epoch.clone();
            if matches!(
                content.origin,
                PickerOrigin::Files
                    | PickerOrigin::PluginProvider(_)
                    | PickerOrigin::Plugins
                    | PickerOrigin::WorkspaceEdit(_)
                    | PickerOrigin::Problems(_)
                    | PickerOrigin::Breakpoints
                    | PickerOrigin::CodeActions(_)
                    | PickerOrigin::Output(_)
            ) {
                query = previous_query.to_owned();
            }
        }
        if matches!(
            content.origin,
            PickerOrigin::Files
                | PickerOrigin::PluginProvider(_)
                | PickerOrigin::WorkspaceEdit(_)
                | PickerOrigin::Problems(_)
                | PickerOrigin::Breakpoints
                | PickerOrigin::CodeActions(_)
                | PickerOrigin::Output(_)
        ) {
            state.set_query(query);
        } else {
            state.set_unfiltered_query(query);
        }
        if let Some(previous) = &previous
            && state.query() == previous.state.query()
        {
            state.restore_stream_selection(&previous.state);
        }
        if !help_install && !matches!(content.origin, PickerOrigin::Files) {
            self.cancel_files();
        }
        if !help_install && !matches!(content.origin, PickerOrigin::Grep) && self.live {
            self.cancel_grep();
            self.live = false;
            self.query.clear();
        }
        const OUTPUT_LINE_GONE: &str = "The selected line is no longer available.";
        let output_footer = if matches!(content.origin, PickerOrigin::Output(_)) {
            match &previous {
                _ if state.query().is_empty()
                    && previous.as_ref().is_none_or(|picker| {
                        picker.state.query().is_empty() && picker.state.selected_is_last()
                    }) =>
                {
                    state.select_last();
                    None
                }
                Some(previous)
                    if previous.state.selected_item().is_some()
                        && previous.state.selected_item().map(|item| &item.id)
                            != state.selected_item().map(|item| &item.id) =>
                {
                    Some(OUTPUT_LINE_GONE.to_owned())
                }
                Some(previous)
                    if previous
                        .footer
                        .as_deref()
                        .is_some_and(|footer| footer.starts_with(OUTPUT_LINE_GONE)) =>
                {
                    Some(OUTPUT_LINE_GONE.to_owned())
                }
                _ => None,
            }
        } else {
            None
        };
        let mut interaction = if let Some(mut previous) = previous {
            previous.state = state;
            previous.payloads = payloads;
            previous.waiting_since = None;
            previous
        } else {
            PickerInteraction {
                state,
                payloads,
                surface: content.surface,
                footer: surface_footer(content.surface),
                changes_other_layer: false,
                preview_scroll: None,
                preview_rows: 0,
                origin: content.origin,
                source: (scope, configuration),
                epoch: epoch.clone(),
                waiting_since: None,
            }
        };
        if matches!(content.origin, PickerOrigin::Output(_)) {
            interaction.footer = output_footer.or_else(|| surface_footer(content.surface));
        }
        if refresh_suspended {
            self.picker.suspended = Some(interaction);
        } else {
            self.picker.interaction = Some(interaction);
        }
        self.picker.stream_id = stream_id;
        if matches!(content.origin, PickerOrigin::Grep) {
            self.previous_matches.clear();
        }
        Ok(epoch)
    }
    pub(in crate::app) fn files_picker_open(&self) -> bool {
        self.picker
            .interaction
            .as_ref()
            .is_some_and(|picker| matches!(picker.origin, PickerOrigin::Files))
    }

    pub(in crate::app) fn append_file_picker_items(
        &mut self,
        items: Vec<(PickerItem, PickerPayload)>,
        complete: bool,
        now: Instant,
    ) {
        let Some(picker) = self.picker.interaction.as_mut() else {
            return;
        };
        let stream = picker.state.stream_id();
        picker.state.append(
            stream,
            items.into_iter().filter_map(|(item, payload)| {
                if let Entry::Vacant(entry) = picker.payloads.entry(item.id.clone()) {
                    entry.insert(payload);
                    Some(item)
                } else {
                    None
                }
            }),
            complete,
        );
        if complete || picker.state.visible_entry_count() != 0 {
            picker.waiting_since = None;
        } else {
            picker.waiting_since.get_or_insert(now);
        }
    }

    pub(in crate::app) fn theme_picker_key(&self) -> Option<&crate::app::configuration::ThemeKey> {
        self.picker
            .interaction
            .as_ref()?
            .payloads
            .values()
            .find_map(|payload| {
                if let PickerPayload::Theme(key) = payload {
                    Some(key)
                } else {
                    None
                }
            })
    }
    /// What is typed in the worktree list when no row matches it: the name of a new worktree.
    pub(in crate::app) fn new_worktree_name(&self) -> Option<String> {
        let picker = self.picker.interaction.as_ref()?;
        let name = picker.state.query().trim();
        (!name.is_empty()
            && picker.state.selected_item().is_none()
            && picker
                .payloads
                .contains_key(&PickerItemId("git-worktree-new".into())))
        .then(|| name.to_owned())
    }
    pub(in crate::app) fn selected_picker_payload(&self) -> Option<&PickerPayload> {
        let picker = self.picker.interaction.as_ref()?;
        if self.grep_picker_waiting() {
            return None;
        }
        picker.payloads.get(&picker.state.selected_item()?.id)
    }
    pub(in crate::app) fn take_picker_payload(&mut self) -> Option<PickerPayload> {
        let picker = self.picker.interaction.as_mut()?;
        picker.payloads.remove(&picker.state.selected_item()?.id)
    }
    pub(in crate::app) fn picker_code_actions<'a>(
        &'a self,
        epoch: &'a PickerEpoch,
    ) -> impl Iterator<Item = &'a crate::app::language::edits::CodeActionKey> {
        self.picker
            .interaction
            .iter()
            .filter(move |_| self.owns_picker_epoch(epoch))
            .flat_map(|picker| picker.payloads.values())
            .filter_map(|payload| match payload {
                PickerPayload::CodeAction(key) => Some(key),
                _ => None,
            })
    }
    pub(in crate::app) fn workspace_picker(&self) -> Option<crate::workspace::ProposalId> {
        match self.picker.interaction.as_ref()?.origin {
            PickerOrigin::WorkspaceEdit(id) => Some(id),
            _ => None,
        }
    }
    pub(in crate::app) fn select_picker_item(&mut self, id: &PickerItemId) {
        if let Some(picker) = self.picker.interaction.as_mut() {
            picker.state.select_id(id);
        }
    }
    pub(in crate::app) fn begin_picker_loading(&mut self, now: Instant) {
        if let Some(picker) = &mut self.picker.interaction {
            picker.waiting_since = Some(now);
        }
    }

    pub(in crate::app) fn grep_picker_waiting(&self) -> bool {
        self.picker.interaction.as_ref().is_some_and(|picker| {
            matches!(picker.origin, PickerOrigin::Grep) && picker.waiting_since.is_some()
        })
    }

    fn picker_loading_hint(&self, now: Instant) -> bool {
        self.picker
            .interaction
            .as_ref()
            .and_then(|picker| picker.waiting_since)
            .is_some_and(|since| now.saturating_duration_since(since) >= PICKER_LOADING_DELAY)
    }

    pub(in crate::app) fn picker(&self) -> Option<&PickerState> {
        self.picker.interaction.as_ref().map(|picker| &picker.state)
    }
    pub(in crate::app) fn picker_epoch(&self) -> Option<&PickerEpoch> {
        self.picker.interaction.as_ref().map(|picker| &picker.epoch)
    }
    pub(in crate::app) fn owns_code_actions_picker(&self, request: u64) -> bool {
        [&self.picker.interaction, &self.picker.suspended]
            .into_iter()
            .flatten()
            .any(|picker| matches!(picker.origin, PickerOrigin::CodeActions(id) if id == request))
    }

    pub(in crate::app) fn owns_picker_epoch(&self, epoch: &PickerEpoch) -> bool {
        self.picker
            .interaction
            .as_ref()
            .is_some_and(|picker| Arc::ptr_eq(&picker.epoch.0, &epoch.0))
    }
    pub(in crate::app) fn picker_is_stale(
        &self,
        scope: WorkspaceVersion,
        configuration: u64,
    ) -> bool {
        self.picker.interaction.as_ref().is_some_and(|picker| {
            picker.source != (scope, configuration)
                || match picker.origin {
                    PickerOrigin::General
                    | PickerOrigin::LspLocations
                    | PickerOrigin::CodeActions(_)
                    | PickerOrigin::Problems(_)
                    | PickerOrigin::Output(_)
                    | PickerOrigin::Breakpoints
                    | PickerOrigin::Plugins
                    | PickerOrigin::WorkspaceEdit(_)
                    | PickerOrigin::PluginProvider(_) => false,
                    PickerOrigin::Files => self.file_scope.is_none(),
                    PickerOrigin::Grep => {
                        self.scope.is_none() && !(self.live && self.query.is_empty())
                    }
                }
        })
    }
    pub(in crate::app) fn picker_surface(&self) -> PickerSurfaceKind {
        self.picker
            .interaction
            .as_ref()
            .map_or(PickerSurfaceKind::Generic, |picker| picker.surface)
    }
    pub(in crate::app) fn clear_picker(&mut self) {
        self.picker.interaction = None;
    }
    pub(in crate::app) fn picker_insert(&mut self, text: &str) -> Option<String> {
        let picker = &mut self.picker.interaction.as_mut()?.state;
        picker.insert_query(text);
        Some(picker.query().to_owned())
    }
    pub(in crate::app) fn picker_backspace(&mut self) -> Option<String> {
        let picker = &mut self.picker.interaction.as_mut()?.state;
        picker.backspace_query();
        Some(picker.query().to_owned())
    }

    /// Re-present the open picker on another surface, keeping its rows, query and selection.
    /// This is how a picker sends its results to the shared Results surface.
    pub(in crate::app) fn set_picker_surface(&mut self, surface: PickerSurfaceKind) -> bool {
        let Some(picker) = self.picker.interaction.as_mut() else {
            return false;
        };
        picker.surface = surface;
        picker.footer = surface_footer(surface);
        true
    }

    /// Replace the open surface's footer legend, for a legend that carries a live count.
    pub(in crate::app) fn set_picker_footer(&mut self, footer: String) {
        if let Some(picker) = self.picker.interaction.as_mut() {
            picker.footer = Some(footer);
        }
    }

    /// Which comparison the change surface's diff pane shows.
    pub(in crate::app) fn changes_layer(&self) -> crate::git::GitDiffLayer {
        // A row shows its own comparison, and Tab shows the other one.
        let staged = self.picker.interaction.as_ref().is_some_and(|picker| {
            let staged_row = picker
                .state
                .selected_item()
                .is_some_and(|item| item.id.0.starts_with("git:Staged:"));
            staged_row != picker.changes_other_layer
        });
        if staged {
            crate::git::GitDiffLayer::Staged
        } else {
            crate::git::GitDiffLayer::Unstaged
        }
    }

    /// Switch the change surface's diff pane to the other comparison and report which one it
    /// now shows, so the caller can refresh the pane.
    pub(in crate::app) fn switch_changes_layer(&mut self) -> Option<crate::git::GitDiffLayer> {
        let picker = self.picker.interaction.as_mut()?;
        if picker.surface != PickerSurfaceKind::Changes {
            return None;
        }
        picker.changes_other_layer = !picker.changes_other_layer;
        Some(self.changes_layer())
    }

    pub(in crate::app) fn move_diff_hunk(&mut self, direction: i8) {
        let Some(snapshot) = &self.diff_snapshot else {
            return;
        };
        let count = snapshot.hunks.len();
        if count == 0 {
            return;
        }
        self.diff_hunk = if direction < 0 {
            (self.diff_hunk + count - 1) % count
        } else {
            (self.diff_hunk + 1) % count
        };
        let Some(crate::ui::PickerPreviewBody::Diff(diff)) =
            self.preview.as_mut().map(|preview| &mut preview.body)
        else {
            return;
        };
        let layer = match snapshot.layer {
            crate::git::GitDiffLayer::Staged => "HEAD -> index",
            crate::git::GitDiffLayer::Unstaged => "index -> disk",
        };
        diff.provenance = format!("{layer} · Hunk {}/{count}", self.diff_hunk + 1);
        if let Some(picker) = &mut self.picker.interaction {
            picker.preview_scroll = Some(diff.hunk_scroll(self.diff_hunk));
        }
    }

    pub(in crate::app) fn picker_move(&mut self, direction: i8, wrap: bool) {
        if let Some(picker) = &mut self.picker.interaction {
            picker.state.move_selection(direction, wrap);
        }
    }
    pub(in crate::app) fn picker_scroll(&mut self, rows: usize) -> Option<usize> {
        let picker = &mut self.picker.interaction.as_mut()?.state;
        picker.ensure_selected_visible(rows);
        Some(picker.scroll())
    }
    /// Where the diff pane starts in a box of `rows` rows. It opens on the first change and
    /// keeps its place after that.
    pub(in crate::app) fn picker_preview_scroll(&mut self, rows: usize) -> Option<usize> {
        let picker = self.picker.interaction.as_mut()?;
        let crate::ui::PickerPreviewBody::Diff(diff) = &self.preview.as_ref()?.body else {
            return None;
        };
        let scroll = picker
            .preview_scroll
            .unwrap_or_else(|| diff.opening_scroll(rows))
            .min(diff.last_scroll(rows));
        picker.preview_scroll = Some(scroll);
        picker.preview_rows = rows;
        Some(scroll)
    }
    /// Move the diff pane by half its height. Nothing happens where no diff is showing.
    pub(in crate::app) fn picker_preview_page(&mut self, direction: i8) {
        let Some(picker) = self.picker.interaction.as_mut() else {
            return;
        };
        let Some(crate::ui::PickerPreviewBody::Diff(diff)) =
            self.preview.as_ref().map(|preview| &preview.body)
        else {
            return;
        };
        let step = (picker.preview_rows / 2).max(1);
        let current = picker.preview_scroll.unwrap_or(0);
        let scroll = if direction < 0 {
            current.saturating_sub(step)
        } else {
            current.saturating_add(step)
        };
        picker.preview_scroll = Some(scroll.min(diff.last_scroll(picker.preview_rows)));
    }
    /// A different diff is about to show, so the next layout places it afresh.
    pub(in crate::app) fn picker_preview_replaced(&mut self) {
        if let Some(picker) = &mut self.picker.interaction {
            picker.preview_scroll = None;
        }
    }
    pub(in crate::app) fn add_output_footer(&mut self, notice: String) {
        if let Some(picker) = &mut self.picker.interaction {
            picker.footer = Some(match &picker.footer {
                Some(footer) => format!("{footer} · {notice}"),
                None => notice,
            });
        }
    }

    pub(in crate::app) fn picker_follows_tail(&self) -> bool {
        self.picker().is_none_or(PickerState::selected_is_last)
    }
    pub(in crate::app) fn picker_bookmark(&self) -> Option<(String, Option<PickerItemId>)> {
        self.picker().map(|picker| {
            (
                picker.query().into(),
                picker.selected_item().map(|item| item.id.clone()),
            )
        })
    }
    pub(in crate::app) fn restore_picker_view(
        &mut self,
        previous: Option<(String, Option<PickerItemId>)>,
        follow_tail: bool,
    ) {
        let Some(picker) = &mut self.picker.interaction else {
            return;
        };
        if let Some((query, selected)) = previous {
            picker.state.set_query(query);
            if let Some(selected) = selected {
                picker.state.select_id(&selected);
            }
        }
        if follow_tail {
            picker.state.select_last();
        }
    }
    pub(in crate::app) fn picker_projection(&self) -> Option<PickerUiState> {
        self.project_picker(None)
    }

    fn project_picker(&self, viewport: Option<usize>) -> Option<PickerUiState> {
        let picker = self.picker.interaction.as_ref()?;
        let windowed = viewport.filter(|_| picker.surface == PickerSurfaceKind::Files);
        let presentation = if let Some(rows) = windowed {
            picker.state.presentation_rows(picker.state.scroll(), rows)
        } else {
            picker.state.presentation()
        };
        let preview_scroll = picker.preview_scroll.unwrap_or(0);
        let grep_matches = if picker.surface == PickerSurfaceKind::Grep {
            self.grep_matches_on_screen(&presentation)
        } else {
            HashMap::new()
        };
        Some(PickerUiState {
            input_hint: String::new(),
            surface: picker.surface,
            footer: if picker.surface == PickerSurfaceKind::Grep && self.skipped_too_large != 0 {
                Some(crate::app::search::large_search_files_notice(
                    self.skipped_too_large,
                ))
            } else {
                picker.footer.clone()
            },
            // Both sides move together; nothing scrolls one side of a diff alone yet.
            preview_side_scroll: (preview_scroll, preview_scroll),
            title: presentation.title,
            query: if self.grep_picker_waiting() {
                self.query.clone()
            } else {
                presentation.query
            },
            total: presentation.total,
            rows: presentation
                .rows
                .into_iter()
                .map(|row| match row.kind {
                    crate::workspace::PickerItemKind::Section => PickerRow::section(row.label),
                    crate::workspace::PickerItemKind::Entry => {
                        // Only the change rows carry the change columns; a row that is not a
                        // path, such as the commit draft, keeps the full list width.
                        let cells = if picker.surface == PickerSurfaceKind::Changes
                            && row.id.0.starts_with("git:")
                        {
                            changes_row_cells(&row)
                        } else if picker.surface == PickerSurfaceKind::Problems {
                            problem_row_cells(&row, picker.payloads.get(&row.id))
                        } else if picker.surface == PickerSurfaceKind::Choice
                            && !row.badge.is_empty()
                        {
                            choice_row_cells(&row)
                        } else if let Some(found) = grep_matches.get(row.id.0.as_str()) {
                            grep_row_cells(found, &row, self.file_icon.as_deref())
                        } else {
                            Vec::new()
                        };
                        if picker.surface == PickerSurfaceKind::Files {
                            self.file_picker_row(row)
                        } else {
                            let mut rendered =
                                PickerRow::text(row.id.0, row.label, row.detail, row.source);
                            rendered.cells = cells;
                            rendered
                        }
                    }
                })
                .collect(),
            visible_entries: windowed.map(|_| picker.state.visible_entry_count()),
            empty_hint: (picker.surface == PickerSurfaceKind::Grep && self.skipped_too_large != 0)
                .then(|| "No matches in the files searched.".into()),
            selected: presentation.selected,
            scroll: presentation.scroll,
            loading: presentation.loading || self.grep_picker_waiting(),
            loading_hint: false,
            preview: self.preview.clone(),
        })
    }
    fn file_picker_row(&self, row: crate::workspace::PickerRowPresentation) -> PickerRow {
        if row.kind == crate::workspace::PickerItemKind::Section {
            return PickerRow::section(row.label);
        }
        let mut rendered = PickerRow::text(row.id.0, row.label, row.detail, row.source);
        rendered.cells = path_cells(&rendered.label, &rendered.source, self.file_icon.as_deref());
        rendered
    }

    pub(in crate::app) fn project_file_picker_rows(
        &self,
        ui: &mut PickerUiState,
        scroll: usize,
        rows: usize,
    ) {
        let Some(picker) = self.picker() else {
            return;
        };
        let expected = picker.visible_row_count().saturating_sub(scroll).min(rows);
        if scroll != ui.scroll || ui.rows.len() != expected {
            ui.rows = picker
                .presentation_rows(scroll, rows)
                .rows
                .into_iter()
                .map(|row| self.file_picker_row(row))
                .collect();
        }
    }

    /// The grep matches of the rows a screen can show, by id. Only these are drawn, so only
    /// these get columns and highlighting, however many thousand matches there are.
    fn grep_matches_on_screen(
        &self,
        presentation: &crate::workspace::PickerPresentation,
    ) -> HashMap<&str, &crate::files::WorkspaceSearchMatch> {
        let shown: std::collections::HashSet<&str> = presentation
            .rows
            .iter()
            .skip(presentation.scroll)
            .take(GREP_ROWS_ON_SCREEN)
            .map(|row| row.id.0.as_str())
            .collect();
        let matches = if self.grep_picker_waiting() {
            &self.previous_matches
        } else {
            &self.matches
        };
        matches
            .iter()
            .filter(|found| shown.contains(found.id.as_str()))
            .map(|found| (found.id.as_str(), found))
            .collect()
    }
}

use crate::app::App;
use crate::app::PickerKind;
use crate::app::search::MAXIMUM_PICKER_ITEMS;
use crate::app::search::SEARCH_MAXIMUM_FILES;
use crate::editor::text::ByteOffset;
use crate::editor::text::PositionEncoding;
use crate::language::lsp::LspFeature;
use crate::language::lsp::LspMarkupContent;
use crate::language::lsp::path_from_file_uri;
use crate::tools::RegistryRequest;
use crate::ui::DocumentationPopupKind;
use crate::ui::render::SCRATCH_LABEL;
use crate::ui::render::editor::STATUS_DIRTY_MARKER;
use crate::ui::render::picker::PICKER_MAXIMUM_PREVIEW_BYTES;
use crate::workspace::PickerAction;

use crate::app::documents::NavigationOrigin;
use crate::app::documents::RECOVERY_PREVIEW_LINES;

const REFERENCE_PREVIEW_BYTES: usize = 1024 * 1024;

impl App {
    pub(in crate::app) fn install_picker(
        &mut self,
        title: String,
        items: Vec<(PickerItem, PickerPayload)>,
    ) {
        self.install_surface_picker(PickerSurfaceKind::Generic, title, items);
    }
}

impl App {
    pub(in crate::app) fn install_surface_picker(
        &mut self,
        surface: PickerSurfaceKind,
        title: String,
        items: Vec<(PickerItem, PickerPayload)>,
    ) {
        self.install_surface_picker_state(
            surface,
            title,
            items,
            String::new(),
            true,
            PickerOrigin::General,
        );
    }
}

impl App {
    pub(in crate::app) fn install_surface_picker_state(
        &mut self,
        surface: PickerSurfaceKind,
        title: String,
        items: Vec<(PickerItem, PickerPayload)>,
        query: String,
        complete: bool,
        origin: PickerOrigin,
    ) {
        if let PickerOrigin::PluginProvider(request) = origin
            && !self.extension.provider_presentable(request)
        {
            self.show_error("The plugin's results are out of date. Open the picker again.");
            return;
        }
        let replaced_preview = self
            .search
            .workspace_picker()
            .filter(|id| !matches!(origin, PickerOrigin::WorkspaceEdit(current) if current == *id));
        let previous_epoch = self.search.picker_epoch().cloned();
        let epoch = match self.search.install_picker(
            PickerContent {
                surface,
                origin,
                title,
                items,
                query,
                complete,
            },
            if matches!(origin, PickerOrigin::Files) {
                SEARCH_MAXIMUM_FILES
            } else {
                MAXIMUM_PICKER_ITEMS
            },
            self.workspace.version(),
            self.configuration.binding_revision(),
        ) {
            Ok(epoch) => epoch,
            Err(error) => {
                self.show_error(error);
                return;
            }
        };
        // A stream may have refreshed the picker underneath help, not the visible page.
        if self.search.help_is_open() {
            return;
        }
        if self.search.theme_picker_key().is_none() {
            self.configuration.cancel_theme_picker();
        }
        self.extension.picker_installed(match origin {
            PickerOrigin::PluginProvider(request) => Some(request),
            _ => None,
        });
        let same_interaction =
            previous_epoch.is_some_and(|epoch| self.search.owns_picker_epoch(&epoch));
        if !same_interaction {
            self.cancel_picker_open();
            self.input.begin_picker();
        }
        // A refused replacement must not destroy the still-valid old preview.
        if let Some(id) = replaced_preview {
            self.reject_workspace_picker(id);
        }
        self.language
            .retain_actions(self.search.picker_code_actions(&epoch));
        self.input.cancel_prompt_completions();
        if !same_interaction {
            self.clear_picker_preview();
        }
        self.sync_picker_ui();
        self.request_select_replacement();
    }
}

impl App {
    pub(in crate::app) fn close_stale_picker(&mut self) {
        if self.search.picker_is_stale(
            self.workspace.version(),
            self.configuration.binding_revision(),
        ) {
            self.close_picker();
        }
    }
}

impl App {
    pub(in crate::app) fn selected_picker_payload(&self) -> Option<&PickerPayload> {
        self.search.selected_picker_payload()
    }
}

impl App {
    pub(in crate::app) fn open_lsp_locations_picker(
        &mut self,
        locations: Vec<crate::language::lsp::LspLocation>,
        encoding: PositionEncoding,
    ) {
        let items = locations
            .into_iter()
            .enumerate()
            .map(|(index, location)| {
                let line = location.range.start.line;
                let path = path_from_file_uri(&location.uri).map_or_else(
                    || location.uri.clone(),
                    |path| self.workspace_relative_label(&path),
                );
                let id = PickerItemId(format!("location:{index}:{}", location.uri));
                (
                    PickerItem {
                        badge: String::new(),
                        kind: crate::workspace::PickerItemKind::Entry,
                        id,
                        label: format!("{path}:{}", line.saturating_add(1)),
                        detail: String::new(),
                        source: String::new(),
                        action: PickerAction::None,
                    },
                    PickerPayload::LspLocation(location, encoding),
                )
            })
            .collect();
        self.install_surface_picker_state(
            PickerSurfaceKind::Generic,
            self.message("picker_references_title", &[]),
            items,
            String::new(),
            true,
            PickerOrigin::LspLocations,
        );
    }
}

impl App {
    pub(in crate::app) fn open_lsp_symbols_picker(
        &mut self,
        server: &str,
        symbols: Vec<crate::language::lsp::LspSymbol>,
    ) {
        let encoding = self.language.server_encoding(server);
        let server = self.lsp_server_label(server);
        let items = symbols
            .into_iter()
            .enumerate()
            .map(|(index, symbol)| {
                let id = PickerItemId(format!("symbol:{index}:{}", symbol.name));
                let payload = symbol.location.map_or_else(
                    || PickerPayload::Command(String::new()),
                    |location| PickerPayload::LspLocation(location, encoding),
                );
                (
                    PickerItem {
                        badge: String::new(),
                        kind: crate::workspace::PickerItemKind::Entry,
                        id,
                        label: symbol.name,
                        detail: symbol.kind.map_or_else(String::new, |kind| {
                            self.message(
                                "picker_symbol_kind",
                                &[(
                                    "kind",
                                    crate::language::lsp::lsp_symbol_kind_name(kind).to_owned(),
                                )],
                            )
                        }),
                        source: server.clone(),
                        action: PickerAction::None,
                    },
                    payload,
                )
            })
            .collect();
        self.install_picker(self.message("picker_symbols_title", &[]), items);
    }
}

impl App {
    pub(in crate::app) fn open_lsp_code_actions_picker(&mut self, request: u64) -> bool {
        let extend = self.search.owns_code_actions_picker(request);
        let choices = match self
            .language
            .install_offered_actions(extend, MAXIMUM_PICKER_ITEMS)
        {
            Ok(choices) => choices,
            Err(error) => {
                self.show_error(error);
                return false;
            }
        };
        if choices.is_empty() {
            return false;
        }
        let items = choices
            .into_iter()
            .enumerate()
            .map(|(index, choice)| {
                (
                    PickerItem {
                        badge: String::new(),
                        kind: crate::workspace::PickerItemKind::Entry,
                        id: PickerItemId(format!("code-action:{index}:{}", choice.title)),
                        label: choice.title,
                        detail: choice.detail,
                        source: self.lsp_server_label(&choice.server),
                        action: PickerAction::None,
                    },
                    PickerPayload::CodeAction(choice.key),
                )
            })
            .collect();
        self.install_surface_picker_state(
            PickerSurfaceKind::Generic,
            self.message("picker_code_actions_title", &[]),
            items,
            String::new(),
            true,
            PickerOrigin::CodeActions(request),
        );
        self.search.owns_code_actions_picker(request)
    }
}

impl App {
    fn install_problems_picker(&mut self, buffer: Option<crate::editor::BufferId>) {
        use crate::app::diagnostics::problems::{ProblemEntry, ProblemFile};
        use crate::workspace::{DiagnosticSeverity, PickerItemKind};

        let root = &self.state.workspace_root;
        let (filter, title) = if let Some(id) = buffer {
            let Some(document) = self.state.buffers.get(id) else {
                return;
            };
            let uri = crate::app::diagnostics::document_uri(id, document.path.as_deref());
            let name = document
                .path
                .as_deref()
                .and_then(std::path::Path::file_name)
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| document.virtual_title().unwrap_or(SCRATCH_LABEL).to_owned());
            (
                Some(ProblemFile::from_uri(root, &uri)),
                self.message("picker_buffer_diagnostics_title", &[("file", name)]),
            )
        } else {
            (None, self.message("picker_diagnostics_title", &[]))
        };
        let mut entries = Vec::new();
        for entry in self.problem_entries() {
            let (file, point, severity, id, message, source, payload) = match entry {
                ProblemEntry::Diagnostic(key, problem) => {
                    let file = ProblemFile::from_uri(root, &problem.uri);
                    let point = self
                        .diagnostics
                        .point(problem, &self.state)
                        .map(|(line, column)| (line, Some(column)));
                    let mut source = problem.source.clone();
                    if let Some(code) = &problem.code {
                        if !source.is_empty() {
                            source.push(' ');
                        }
                        match code.as_str() {
                            Some(code) => source.push_str(code),
                            None => source.push_str(&code.to_string()),
                        }
                    }
                    let id = key.picker_id();
                    (
                        file,
                        point,
                        problem.severity,
                        id,
                        first_problem_line(&problem.message),
                        source,
                        PickerPayload::Diagnostic(key, problem.severity),
                    )
                }
                ProblemEntry::Test(path, line, summary, key) => {
                    let file = ProblemFile::from_path(root, &path);
                    let column = self
                        .tasks
                        .resolve_test(&key)
                        .and_then(|source| self.test_problem_column(&file, &source));
                    let id = PickerItemId(format!("test:{}:{}", key.name, key.index));
                    (
                        file,
                        Some((line, column)),
                        DiagnosticSeverity::Error,
                        id,
                        first_problem_line(&summary),
                        key.name.clone(),
                        PickerPayload::TaskTest(key),
                    )
                }
            };
            if filter.as_ref().is_some_and(|filter| filter != &file) {
                continue;
            }
            let mut label = file.label(self);
            if let Some((line, column)) = point {
                use std::fmt::Write;
                let _ = write!(label, ":{}", line.saturating_add(1));
                if let Some(column) = column {
                    let _ = write!(label, ":{}", column.saturating_add(1));
                }
            }
            let explorer = &self.configuration.settings().ui.explorer;
            let tabs = &self.configuration.settings().ui.buffer_line;
            let file_icon = match &file {
                ProblemFile::Path(path)
                    if explorer.icon_mode == crate::config::ExplorerIconMode::NerdFont =>
                {
                    tabs.file_icon_override(path)
                        .or_else(|| {
                            crate::files::file_icon(path.file_name()?.to_str()?)
                                .map(|icon| icon.glyph)
                        })
                        .unwrap_or(&explorer.active_glyphs().file)
                }
                _ => &explorer.active_glyphs().file,
            };
            let item = PickerItem {
                badge: format!(
                    "{} {file_icon} ",
                    crate::ui::render::severity_glyph(severity, explorer.icon_mode)
                ),
                kind: PickerItemKind::Entry,
                id,
                label,
                detail: message,
                source,
                action: PickerAction::None,
            };
            entries.push(((severity, file, point), (item, payload)));
        }
        entries.sort_by(|(a, _), (b, _)| a.cmp(b));
        self.install_surface_picker_state(
            PickerSurfaceKind::Problems,
            title,
            entries.into_iter().map(|(_, item)| item).collect(),
            String::new(),
            true,
            PickerOrigin::Problems(buffer),
        );
    }

    pub(in crate::app) fn refresh_problems_picker(&mut self) {
        let scope = self.workspace.version();
        let configuration = self.configuration.binding_revision();
        let buffer = [
            &self.search.picker.interaction,
            &self.search.picker.suspended,
        ]
        .into_iter()
        .flatten()
        .find_map(|picker| match picker.origin {
            PickerOrigin::Problems(buffer) if picker.source == (scope.clone(), configuration) => {
                Some(buffer)
            }
            _ => None,
        });
        if let Some(buffer) = buffer {
            self.install_problems_picker(buffer);
        }
    }

    pub(in crate::app) fn open_builtin_picker(&mut self, kind: PickerKind) {
        match kind {
            PickerKind::Diagnostics => self.install_problems_picker(None),
            PickerKind::DiagnosticsBuffer => {
                if let Some(buffer) = self.state.active_buffer_id() {
                    self.install_problems_picker(Some(buffer));
                }
            }
            PickerKind::Buffers => {
                let items = self
                    .state
                    .buffers
                    .iter()
                    .enumerate()
                    .map(|(index, (buffer, state))| {
                        let id = PickerItemId(format!("buffer:{index}"));
                        (
                            PickerItem {
                                badge: String::new(),
                                kind: crate::workspace::PickerItemKind::Entry,
                                id,
                                label: state.path.as_ref().map_or_else(
                                    || SCRATCH_LABEL.to_owned(),
                                    |path| self.workspace_relative_label(path),
                                ),
                                detail: if state.dirty {
                                    STATUS_DIRTY_MARKER.to_owned()
                                } else {
                                    String::new()
                                },
                                source: String::new(),
                                action: PickerAction::None,
                            },
                            PickerPayload::Buffer(buffer),
                        )
                    })
                    .collect();
                self.install_picker(self.message("picker_buffers_title", &[]), items);
            }
            PickerKind::Roots => {
                // Every workspace Dusty has opened on this machine; choosing one moves the
                // editor there like a worktree switch.
                let current = self.state.workspace_root.clone();
                let mut projects = self
                    .workspace
                    .seen_roots()
                    .into_iter()
                    .chain(
                        self.workspace
                            .roots()
                            .iter()
                            .map(|root| root.identity.canonical_path.clone()),
                    )
                    .filter(|path| path.is_dir())
                    .collect::<Vec<_>>();
                projects.sort();
                projects.dedup();
                let open_roots = self
                    .workspace
                    .roots()
                    .iter()
                    .map(|root| root.identity.canonical_path.clone())
                    .collect::<Vec<_>>();
                let home = std::env::var_os("HOME").map(PathBuf::from);
                let items = projects
                    .into_iter()
                    .map(|path| {
                        let name = path.file_name().map_or_else(
                            || path.display().to_string(),
                            |name| name.to_string_lossy().into_owned(),
                        );
                        let shown = match home
                            .as_deref()
                            .and_then(|home| path.strip_prefix(home).ok())
                        {
                            Some(rest) => format!("~/{}", rest.display()),
                            None => path.display().to_string(),
                        };
                        (
                            PickerItem {
                                badge: String::new(),
                                kind: crate::workspace::PickerItemKind::Entry,
                                id: PickerItemId(format!("project:{}", path.display())),
                                label: name,
                                detail: shown,
                                source: if path == current {
                                    "open here".into()
                                } else if open_roots.contains(&path) {
                                    "workspace root".into()
                                } else {
                                    String::new()
                                },
                                action: PickerAction::None,
                            },
                            PickerPayload::Project(path),
                        )
                    })
                    .collect();
                self.install_picker("Projects".to_owned(), items);
                self.search
                    .set_picker_footer("Enter Switch · Esc Esc Close".to_owned());
                self.sync_picker_ui();
            }
            PickerKind::Recents => {
                let items = self
                    .persistence
                    .recent_files()
                    .iter()
                    .map(|file| file.path.clone())
                    .enumerate()
                    .map(|(index, path)| {
                        (
                            PickerItem {
                                badge: String::new(),
                                kind: crate::workspace::PickerItemKind::Entry,
                                id: PickerItemId(format!("recent:{index}")),
                                label: self.workspace_relative_label(&path),
                                detail: String::new(),
                                source: self.message("navigation_recent_source", &[]),
                                action: PickerAction::None,
                            },
                            PickerPayload::RecentFile(path),
                        )
                    })
                    .collect();
                self.install_picker(self.message("navigation_recents_title", &[]), items);
            }
            PickerKind::Marks => {
                self.persistence.reconcile_marks(&self.state);
                let items = self
                    .persistence
                    .marks()
                    .iter()
                    .cloned()
                    .enumerate()
                    .map(|(index, mark)| {
                        (
                            PickerItem {
                                badge: String::new(),
                                kind: crate::workspace::PickerItemKind::Entry,
                                id: PickerItemId(format!("mark:{index}:{}", mark.name)),
                                label: mark.name,
                                detail: self.persisted_location_label(&mark.location),
                                source: self.message("navigation_mark_source", &[]),
                                action: PickerAction::None,
                            },
                            PickerPayload::PersistedLocation(mark.location),
                        )
                    })
                    .collect();
                self.install_picker(self.message("navigation_marks_title", &[]), items);
            }
            PickerKind::Jumps | PickerKind::Changes => {
                let (source, title, rows) = if matches!(kind, PickerKind::Jumps) {
                    (
                        self.message("navigation_jump_source", &[]),
                        self.message("navigation_jumps_title", &[]),
                        self.persistence.jumps().to_vec(),
                    )
                } else {
                    (
                        self.message("navigation_change_source", &[]),
                        self.message("navigation_changes_title", &[]),
                        self.persistence.changes().to_vec(),
                    )
                };
                let items = rows
                    .into_iter()
                    .enumerate()
                    .map(|(index, location)| {
                        (
                            PickerItem {
                                badge: String::new(),
                                kind: crate::workspace::PickerItemKind::Entry,
                                id: PickerItemId(format!("navigation:{index}")),
                                label: self.persisted_location_label(&location),
                                detail: String::new(),
                                source: source.clone(),
                                action: PickerAction::None,
                            },
                            PickerPayload::PersistedLocation(location),
                        )
                    })
                    .collect();
                self.install_picker(title, items);
            }
            PickerKind::Commands => self.open_command_palette(),
        }
    }
}

impl App {
    /// Use the current open buffer, or the line remembered when the location was recorded.
    pub(in crate::app) fn persisted_location_label(&self, location: &PersistedLocation) -> String {
        let name = self.workspace_relative_label(&location.path);
        let line = self
            .state
            .buffers
            .values()
            .find(|buffer| buffer.path.as_ref() == Some(&location.path))
            .and_then(|buffer| buffer.text.byte_to_line(ByteOffset(location.byte)).ok())
            .or(location.line);
        match line {
            Some(line) => format!("{name}:{}", line.saturating_add(1)),
            None => name,
        }
    }
}

fn problem_row_cells(
    row: &crate::workspace::PickerRowPresentation,
    payload: Option<&PickerPayload>,
) -> Vec<PickerCell> {
    let severity = match payload {
        Some(PickerPayload::Diagnostic(_, severity)) => *severity,
        Some(PickerPayload::TaskTest(_)) => crate::workspace::DiagnosticSeverity::Error,
        _ => return Vec::new(),
    };
    let Some((glyph, file_icon)) = row.badge.split_once(' ') else {
        return Vec::new();
    };
    vec![
        cell(
            &format!("{glyph} "),
            Style::ProblemSeverity(severity, false),
        ),
        cell(file_icon, Style::Default),
    ]
}

fn first_problem_line(message: &str) -> String {
    message.lines().next().unwrap_or_default().trim().to_owned()
}

impl App {
    pub(in crate::app) fn sync_picker_ui(&mut self) {
        // The preview on screen now, before the rows are rebuilt, so a "loading…" preview the
        // picker hasn't shown yet is never mistaken for the one it shows.
        let shown = self
            .ui
            .picker
            .as_ref()
            .and_then(|picker| picker.preview.clone());
        self.close_stale_picker();
        let explorer = &self.configuration.settings().ui.explorer;
        let icon = (explorer.icon_mode == crate::config::ExplorerIconMode::NerdFont)
            .then(|| explorer.active_glyphs().file.clone());
        self.search.set_file_icon(icon);
        self.ui.picker = if self.select_replacement_pending() {
            None
        } else {
            let viewport = self
                .window_session
                .content()
                .picker
                .map_or(1, |geometry| usize::from(geometry.list.height));
            self.search.project_picker(Some(viewport))
        };
        let theme = match self.search.selected_picker_payload() {
            Some(PickerPayload::Theme(key)) => Some(key),
            _ => None,
        };
        self.configuration.preview_theme(theme);
        let context = self.active_input_context();
        let theme_picker = self.search.theme_picker_key().is_some();
        let accept_action = if matches!(
            self.search.selected_picker_payload(),
            Some(PickerPayload::Breakpoint { .. })
        ) {
            "remove breakpoint"
        } else {
            "accept"
        };
        if let Some(picker) = &mut self.ui.picker {
            let (mode, commands): (&str, &[(&str, &str)]) =
                if self.search.workspace_picker().is_some() {
                    (
                        "Review",
                        &[
                            ("workspace.edit.toggle", "toggle"),
                            ("workspace.edit.accept", "apply"),
                            ("workspace.edit.reject", "reject"),
                        ],
                    )
                } else if theme_picker {
                    ("", &[("picker.cancel", "cancel")])
                } else if self.input.picker_normal() {
                    (
                        "Normal",
                        &[
                            ("picker.mode.insert", "edit"),
                            ("picker.accept", accept_action),
                            ("picker.cancel", "close"),
                        ],
                    )
                } else {
                    (
                        "Insert",
                        &[
                            ("picker.mode.normal", "normal"),
                            ("picker.accept", accept_action),
                            ("picker.cancel", "close"),
                        ],
                    )
                };
            let hints = commands
                .iter()
                .filter_map(|(command, action)| {
                    self.configuration
                        .keymaps()
                        .inspect_key(&context, "escape")
                        .filter(|binding| {
                            *command == "picker.cancel"
                                && binding.command.as_deref() == Some(*command)
                        })
                        .or_else(|| self.configuration.keymaps().inspect(&context, command))
                        .map(|binding| {
                            if theme_picker {
                                let key = if binding.keys == "escape" {
                                    "Escape"
                                } else {
                                    &binding.keys
                                };
                                format!("Press {key} to {action}")
                            } else {
                                format!("{} {action}", binding.keys)
                            }
                        })
                })
                .collect::<Vec<_>>()
                .join(" · ");
            picker.input_hint = if mode.is_empty() {
                hints
            } else {
                format!("{mode} · {hints}")
            };
        }
        if !self.search.help_is_open() && !self.search.grep_picker_waiting() {
            self.sync_picker_preview();
        }
        self.project_picker_preview(shown);
        self.update_picker_loading_hint();
        self.refresh_window_content();
    }
}

impl App {
    fn project_picker_preview(&mut self, shown: Option<crate::ui::PickerPreview>) {
        let help = self.search.help_is_open();
        let preview = self
            .search
            .shown_preview(shown.as_ref(), std::time::Instant::now());
        if let Some(picker) = &mut self.ui.picker {
            let preview = if help { None } else { preview };
            if picker.preview != preview {
                picker.preview = preview;
            }
        }
    }

    /// Shows "loading…" in the picker's preview once a file has taken a moment to read.
    pub(in crate::app) fn reveal_picker_loading(&mut self) {
        if self
            .search
            .placeholder
            .as_ref()
            .is_some_and(|(_, _, at)| std::time::Instant::now() >= *at)
        {
            let shown = self
                .ui
                .picker
                .as_ref()
                .and_then(|picker| picker.preview.clone());
            self.project_picker_preview(shown);
        }
    }

    pub(in crate::app) fn update_picker_loading_hint(&mut self) {
        let visible = self.search.picker_loading_hint(self.clock.monotonic())
            || self
                .search
                .preview_media
                .as_ref()
                .is_some_and(|(_, view)| view.pane.hint == Some("Loading…") && !view.ready());
        if let Some(picker) = &mut self.ui.picker
            && picker.loading_hint != visible
        {
            picker.loading_hint = visible;
            self.ui.revision = self.ui.revision.wrapping_add(1);
        }
    }
}

impl App {
    pub(in crate::app) fn picker_insert(&mut self, text: &str) {
        self.close_stale_picker();
        self.cancel_picker_open();
        if self.search.live() {
            let mut query = self.search.query().to_owned();
            query.push_str(text);
            self.restart_live_workspace_search(query);
        } else {
            self.search.picker_insert(text);
            self.sync_picker_ui();
        }
    }
}

impl App {
    pub(in crate::app) fn picker_backspace(&mut self) {
        self.close_stale_picker();
        self.cancel_picker_open();
        if self.search.live() {
            use unicode_segmentation::UnicodeSegmentation;
            let mut query = self.search.query().to_owned();
            if let Some((last, _)) = query.grapheme_indices(true).next_back() {
                query.truncate(last);
                self.restart_live_workspace_search(query);
            }
        } else {
            self.search.picker_backspace();
            self.sync_picker_ui();
        }
    }
}

impl App {
    pub(in crate::app) fn picker_move(&mut self, direction: i8) {
        self.close_stale_picker();
        self.cancel_picker_open();
        if !self.search.grep_picker_waiting() {
            self.search.picker_move(direction, true);
            self.sync_picker_ui();
        }
    }
}

impl App {
    /// Read the focused change's diff on the preview's own hunk worker.
    fn sync_changes_diff_preview(&mut self) {
        let Some(crate::app::picker::PickerPayload::MatcherSource(source)) =
            self.selected_picker_payload().cloned()
        else {
            self.clear_picker_preview();
            return;
        };
        let Some(status) = self.git.status().cloned() else {
            self.clear_picker_preview();
            return;
        };
        let layer = self.search.changes_layer();
        // A hunk policy takes a path RELATIVE to the scope root: it rejects an absolute one,
        // and the status row carries an absolute path.
        let Ok(relative) = source.path.strip_prefix(&status.scope_root) else {
            self.clear_picker_preview();
            return;
        };
        let policy = crate::app::git::Git::policy(&status, relative.to_owned(), layer);
        if let Some(id) = self.search.prepare_diff_preview(
            policy,
            self.workspace.version(),
            self.configuration.binding_revision(),
            relative.display().to_string(),
        ) {
            self.documents.cancel_request(id);
        }
    }
}

impl App {
    fn clear_picker_preview(&mut self) {
        if let Some(id) = self.search.clear_preview() {
            self.documents.cancel_request(id);
        }
    }
}

impl App {
    /// The change surface's focused row as a path RELATIVE to the scope root, when that
    /// surface is open.
    ///
    /// `None` means the caller should act on the active buffer, which is what every other
    /// surface wants. The change surface labels `s` and `u` by focus, so it stages the row
    /// under the cursor rather than whatever buffer happens to be active.
    pub(in crate::app) fn changes_focused_relative(&self) -> Option<std::path::PathBuf> {
        if self.search.picker_surface() != PickerSurfaceKind::Changes {
            return None;
        }
        let crate::app::picker::PickerPayload::MatcherSource(source) =
            self.selected_picker_payload()?
        else {
            return None;
        };
        let status = self.git.status()?;
        source
            .path
            .strip_prefix(&status.scope_root)
            .ok()
            .map(std::path::Path::to_owned)
    }
}

impl App {
    fn sync_picker_preview(&mut self) {
        if self.search.picker_surface() == PickerSurfaceKind::Changes {
            self.sync_changes_diff_preview();
            return;
        }
        if let Some(PickerPayload::ProposalFile(index)) = self.selected_picker_payload() {
            let index = *index;
            let (preview, loading) = self.workspace_edits.proposal_diff(index);
            let cancelled = if let Some(preview) = preview {
                self.search.set_preview(preview)
            } else if let Some(title) = loading {
                self.search.proposal_preview_loading(title)
            } else {
                None
            };
            if let Some(id) = cancelled {
                self.documents.cancel_request(id);
            }
            return;
        }
        let Some((label, payload)) = self
            .search
            .picker()
            .and_then(PickerState::selected_item)
            .and_then(|item| {
                self.selected_picker_payload()
                    .cloned()
                    .map(|payload| (item.label.clone(), payload))
            })
        else {
            self.clear_picker_preview();
            return;
        };
        let payload = if let PickerPayload::TaskTest(key) = payload {
            let Some(source) = self.tasks.resolve_test(&key) else {
                self.clear_picker_preview();
                return;
            };
            PickerPayload::MatcherSource(source)
        } else {
            payload
        };
        match payload {
            PickerPayload::LspLocation(location, _)
                if self
                    .search
                    .picker
                    .interaction
                    .as_ref()
                    .is_some_and(|picker| matches!(picker.origin, PickerOrigin::LspLocations)) =>
            {
                let Some(path) = path_from_file_uri(&location.uri) else {
                    self.clear_picker_preview();
                    return;
                };
                self.sync_file_picker_preview(path, (location.range.start.line, 0), label, true);
            }
            PickerPayload::Recovery(journal) => {
                let preview = self
                    .recovery
                    .records()
                    .iter()
                    .find(|(path, _)| *path == journal)
                    .map(|(_, record)| crate::ui::PickerPreview {
                        title: label,
                        body: crate::ui::PickerPreviewBody::Text(
                            crate::ui::PickerTextPreview::new(
                                record
                                    .content
                                    .lines()
                                    .take(RECOVERY_PREVIEW_LINES)
                                    .map(str::to_owned)
                                    .collect(),
                                0,
                                None,
                                record
                                    .path()
                                    .as_deref()
                                    .and_then(crate::language::syntax::language_for_path),
                            ),
                        ),
                    });
                match preview {
                    Some(preview) => {
                        if let Some(id) = self.search.set_preview(preview) {
                            self.documents.cancel_request(id);
                        }
                    }
                    None => self.clear_picker_preview(),
                }
            }
            PickerPayload::WorkspaceSearch(key) => {
                if let Some(id) = self
                    .search
                    .preview_match(&key, PICKER_MAXIMUM_PREVIEW_BYTES)
                {
                    self.documents.cancel_request(id);
                }
            }
            PickerPayload::MatcherSource(source) => {
                self.sync_file_picker_preview(
                    source.path,
                    (source.line, source.column),
                    label,
                    false,
                );
            }
            _ => self.clear_picker_preview(),
        }
    }

    fn sync_file_picker_preview(
        &mut self,
        path: std::path::PathBuf,
        location: (usize, usize),
        label: String,
        reference: bool,
    ) {
        let (previous_request, ticket) = self.search.prepare_preview(
            path.clone(),
            Some(location),
            label,
            "Loading…".into(),
            self.workspace.version(),
            self.configuration.binding_revision(),
        );
        if let Some(id) = previous_request {
            self.documents.cancel_request(id);
        }
        let Some(ticket) = ticket else {
            return;
        };
        if reference
            && let Some(buffer) = self
                .state
                .buffers
                .values()
                .find(|buffer| buffer.path.as_ref() == Some(&path))
        {
            let first = location.0.saturating_sub(8);
            let lines = if buffer.text.len_bytes() <= REFERENCE_PREVIEW_BYTES {
                preview::picker_preview_lines_from(
                    &buffer.text.to_string(),
                    first,
                    512,
                    Some(location),
                )
            } else {
                vec!["This file is too large to preview.".into()]
            };
            self.search.finish_open_file_preview(first, lines);
            return;
        }
        let mut roots: Vec<_> = self
            .workspace
            .roots()
            .iter()
            .map(|root| root.identity.canonical_path.clone())
            .collect();
        if reference && path.is_absolute() && !roots.iter().any(|root| path.starts_with(root)) {
            roots.extend(path.parent().map(std::path::Path::to_owned));
        }
        let maximum = if reference {
            REFERENCE_PREVIEW_BYTES
        } else {
            PICKER_MAXIMUM_PREVIEW_BYTES
        };
        match self
            .documents
            .read_scoped_bounded(path, roots, maximum as u64)
        {
            Ok(id) => {
                if !self.search.track_preview_read(ticket, id, maximum) {
                    self.documents.cancel_request(id);
                }
            }
            Err(error) => {
                self.health.record(
                    crate::telemetry::LogLevel::Warn,
                    "preview",
                    "request-failed",
                    std::collections::BTreeMap::from([("error".into(), format!("{error:?}"))]),
                );
                self.search.preview_failed(ticket, error);
            }
        }
    }
}

impl App {
    pub(in crate::app) fn take_picker_open(&mut self, id: crate::files::RequestId) -> bool {
        if self.picker_open != Some(id) {
            return false;
        }
        self.picker_open = None;
        true
    }

    pub(super) fn cancel_picker_open(&mut self) {
        self.cancel_pending_picker_media();
        if let Some(id) = self.picker_open.take() {
            self.navigation_reads.remove(&id);
            self.search.forget_document_request(id);
            self.language.forget_document_request(id);
            self.persistence.forget_document_request(id);
            self.documents.cancel_request(id);
        }
    }

    pub(in crate::app) fn close_picker(&mut self) {
        self.cancel_picker_open();
        self.finish_item_select(None);
        self.cancel_select_replacement();
        if self.search.help_is_open() {
            self.search.close_picker();
            self.project_input_prompt();
            if self.search.picker().is_some() {
                self.sync_picker_ui();
                self.refresh_window_content();
                return;
            }
        }
        self.configuration.cancel_theme_picker();
        self.debugger_session.dismiss_choices();
        if self.ui.picker.is_some() {
            self.input.capture_changed();
        }
        if let Some(id) = self.search.workspace_picker() {
            self.reject_workspace_picker(id);
        }
        self.language.clear_actions();
        if let Some(id) = self.search.close_picker() {
            self.documents.cancel_request(id);
        }
        self.extension.picker_installed(None);
        self.tasks.select_output(None);
        self.ui.picker = None;
        self.refresh_window_content();
        // Restore graph focus before the accepted row captures a navigation target.
        self.reconcile_editor_windows();
    }
}

impl App {
    pub(in crate::app) fn accept_picker(&mut self) {
        // A help page documents; it does not act. Accepting inside help closes the page and
        // returns the surface it was opened over, exactly like Escape, instead of running the
        // row's command and resurrecting a surface underneath it.
        if self.search.help_is_open() {
            self.close_picker();
            return;
        }
        self.close_stale_picker();
        if self.search.grep_picker_waiting() {
            return;
        }
        if let Some(name) = self.search.new_worktree_name() {
            self.close_picker();
            self.create_git_worktree(name, None);
            return;
        }
        if let Some(PickerPayload::Theme(key)) = self.search.selected_picker_payload() {
            match self.configuration.apply_theme(key) {
                Ok(name) => {
                    self.close_picker();
                    self.finish_theme_choice(&name);
                }
                Err(error) => self.show_error(error),
            }
            return;
        }
        self.cancel_picker_open();
        if let Some(PickerPayload::RegistrySummary(summary)) =
            self.selected_picker_payload().cloned()
        {
            self.request_registry(
                RegistryRequest::Show {
                    publisher: summary.publisher,
                    name: summary.name,
                    version: summary.version,
                },
                false,
            );
            return;
        }
        let review_line = if self.search.picker_surface() == PickerSurfaceKind::Changes {
            self.git_review_line()
        } else {
            None
        };
        if let Some(PickerPayload::Breakpoint { path, identity }) =
            self.search.selected_picker_payload().cloned()
        {
            self.remove_picked_breakpoint(&path, identity);
            return;
        }
        let file_navigation = matches!(
            self.search.selected_picker_payload(),
            Some(
                PickerPayload::WorkspaceSearch(_)
                    | PickerPayload::LspLocation(..)
                    | PickerPayload::Diagnostic(..)
                    | PickerPayload::GitHunk { .. }
                    | PickerPayload::TaskTest(_)
                    | PickerPayload::MatcherSource(_)
                    | PickerPayload::PersistedLocation(_)
                    | PickerPayload::RecentFile(_)
            )
        );
        let mut payload = if file_navigation
            || matches!(
                self.search.selected_picker_payload(),
                Some(PickerPayload::Debug(_))
            ) {
            self.search.selected_picker_payload().cloned()
        } else {
            self.search.take_picker_payload()
        };
        if let (Some(line), Some(PickerPayload::MatcherSource(source))) =
            (review_line, &mut payload)
        {
            source.line = line;
        }
        if let Some(PickerPayload::Selection(id)) = &payload {
            self.finish_item_select(Some(id.clone()));
        }
        if let Some(PickerPayload::ProposalFile(index)) = &payload {
            if let Err(error) = self.workspace_edits.toggle(*index) {
                self.show_error(error);
            }
            self.show_workspace_proposal();
            return;
        }
        // Navigation owns its snapshot independently of subsequent searches.
        let search_match = match &payload {
            Some(PickerPayload::WorkspaceSearch(id)) => self
                .search
                .matches()
                .iter()
                .find(|found| &found.id == id)
                .cloned(),
            _ => None,
        };
        let code_action = match &payload {
            Some(PickerPayload::CodeAction(key)) => {
                let documents = self
                    .state
                    .buffers
                    .iter()
                    .filter_map(|(id, buffer)| {
                        Some(crate::app::language::edits::EditDocument {
                            id,
                            path: buffer.path.as_deref()?,
                            text: &buffer.text,
                            dirty: buffer.dirty,
                        })
                    })
                    .collect::<Vec<_>>();
                Some(self.language.take_action(key, &documents))
            }
            _ => None,
        };
        let debug_selection = match &payload {
            Some(PickerPayload::Debug(key)) => Some(self.debugger_session.take_selection(key)),
            _ => None,
        };
        let provider_selection = match &payload {
            Some(PickerPayload::PluginProviderItem {
                plugin,
                load,
                request,
                item,
                action_command,
            }) => self.extension.provider_selection(
                plugin,
                *load,
                *request,
                item,
                action_command,
                &self.state,
            ),
            _ => None,
        };
        let file_navigation = file_navigation
            || debug_selection.as_ref().is_some_and(|selection| {
                selection
                    .as_ref()
                    .is_ok_and(|selection| selection.opens_file())
            });
        let origin = if file_navigation {
            self.reconcile_editor_windows();
            NavigationOrigin::Picker
        } else {
            self.close_picker();
            NavigationOrigin::Editor
        };
        match payload {
            Some(PickerPayload::Theme(_)) => {}
            Some(PickerPayload::Plugin(choice)) => self.accept_plugin_choice(choice),
            Some(PickerPayload::WorkspaceSearch(_)) => {
                if let Some(found) = search_match {
                    self.navigate_workspace_search_match(found, origin);
                } else {
                    self.close_picker();
                }
            }
            Some(PickerPayload::LspLocation(location, encoding)) => {
                self.navigate_location_encoded(&location, encoding, origin)
            }
            Some(PickerPayload::Diagnostic(key, _)) => {
                self.jump_to_problem_diagnostic(&key, origin)
            }
            Some(PickerPayload::CodeAction(_)) => {
                let offered = match code_action.expect("selected code action") {
                    Ok(offered) => offered,
                    Err(error) if error == crate::app::language::edits::STALE_EDIT => return,
                    Err(error) => {
                        self.show_error(error);
                        return;
                    }
                };
                let action = offered.action;
                if let Some(edit) = action.edit {
                    if self.workspace_edits.check_begin().is_err() {
                        self.show_error(
                            "Another change is already open for review. Apply or cancel it first.",
                        );
                        return;
                    }
                    self.begin_workspace_proposal_owned(
                        action.title,
                        edit,
                        None,
                        self.language.server_encoding(&offered.server),
                        offered.context,
                    );
                    if let Some(command) = action.command {
                        self.language.set_edit_command(offered.server, command);
                    }
                } else if let Some(command) = action.command {
                    self.select_lsp_session(&offered.server);
                    self.request_lsp(LspFeature::ExecuteCommand(command));
                }
            }
            Some(PickerPayload::LspCodeLens {
                server,
                context,
                lens,
            }) => {
                if !self.language.edit_context_current(&context) {
                    self.show_error("This code action is out of date. Ask for the list again.");
                    return;
                }
                if let Some(command) = lens.command {
                    self.execute_lsp_command(&server, command);
                } else if let Some(item) = lens.resolve_item {
                    self.refresh_lsp_projection_owner();
                    if let Some((_, document)) = self.active_lsp_document()
                        && let Err(error) = self.language.request_projected(
                            &server,
                            LspFeature::CodeLensResolve { item },
                            document,
                            ByteOffset(0),
                            None,
                        )
                    {
                        self.show_error(error);
                    }
                }
            }
            Some(PickerPayload::Buffer(buffer)) => {
                if let Err(error) = self.state.show_buffer(buffer) {
                    self.show_error(error);
                }
            }
            Some(PickerPayload::GitWorktree { path, .. } | PickerPayload::Project(path)) => {
                self.switch_workspace_root(path)
            }
            Some(PickerPayload::Agent(choice)) => self.accept_agent_choice(choice),
            Some(PickerPayload::PullRequest {
                root,
                request_id,
                number,
                local,
            }) => self.checkout_pull_request(root, request_id, number, local),
            Some(PickerPayload::Terminal(key)) => {
                if let Some(id) = self.terminal_session.resolve(&key) {
                    self.terminal_session.select(id);
                    self.reveal_terminal(id);
                } else {
                    self.show_error(self.message("terminal_missing", &[]));
                }
            }
            Some(PickerPayload::Window(window)) => {
                self.reconcile_editor_windows();
                let result = self
                    .window_session
                    .plan_focus(
                        window,
                        &self.state.window_version(),
                        self.extension.contributions().version(),
                    )
                    .and_then(|plan| self.apply_window_plan(plan));
                if let Err(error) = result {
                    self.show_error(error);
                }
            }
            Some(PickerPayload::LspSession(key)) => self.select_lsp_session(&key),
            Some(PickerPayload::DebugLaunch(launch)) => self.start_debug_preset(*launch),
            Some(PickerPayload::DebugConfiguration(name)) => self.start_dap_configuration(&name),
            Some(PickerPayload::Debug(_)) => {
                self.debugger_session.refresh(
                    &self.configuration.settings().debug,
                    self.workspace.version(),
                );
                let target = crate::app::debugger::SourceTarget {
                    line: 1,
                    column: 1,
                    navigation: self
                        .window_session
                        .navigation_stamp(self.state.window_version(), self.state.active_view()),
                    capture: self.input.capture_epoch(),
                };
                let debug_selection = debug_selection.expect("debug selection routed");
                // A value with nothing inside it opens to the whole of itself, unclipped.
                if let Some(value) = debug_selection.as_ref().ok().and_then(|s| s.value()) {
                    let value = value.to_owned();
                    self.debugger_session.record_inspected_value(value.clone());
                    self.notify_message(value, false);
                }
                match debug_selection
                    .and_then(|selection| self.debugger_session.activate(selection, target))
                {
                    Ok(Some(location)) => self.navigate_debug_location_from(location, origin),
                    Ok(None) => {}
                    Err(error) => self.fail_navigation(origin, error),
                }
            }
            Some(PickerPayload::GitHunk {
                path,
                status_revision,
                repository,
                hunk,
                new_line,
            }) => {
                if self.git.select(
                    status_revision,
                    repository,
                    self.workspace.root_revision(),
                    &path,
                    hunk,
                ) {
                    self.navigate_matcher_source(
                        MatcherSource {
                            path,
                            line: new_line,
                            column: 0,
                            encoding: PositionEncoding::Utf8,
                        },
                        origin,
                    )
                } else {
                    self.fail_navigation(origin, "This block of changes no longer matches the diff. Refresh and select it again.")
                }
            }
            Some(PickerPayload::TaskOutput(name)) => self.show_output_picker(&name),
            Some(PickerPayload::TaskTest(key)) => self.jump_to_problem_test(&key, origin),
            Some(PickerPayload::MatcherSource(source)) => {
                self.navigate_matcher_source(source, origin)
            }
            Some(PickerPayload::RecentFile(path)) => self.navigate_recent_file(path, origin),
            Some(PickerPayload::PersistedLocation(location)) => {
                self.navigate_persisted_location(location, origin)
            }
            Some(PickerPayload::RegistryMetadata(metadata)) => {
                self.request_registry(RegistryRequest::Fetch { metadata }, true)
            }
            Some(PickerPayload::Command(command)) if !command.is_empty() => {
                self.run_palette_command(&command);
            }
            Some(PickerPayload::Recovery(journal)) => self.recover_journal(&journal),
            Some(PickerPayload::Tutor(start)) => self.start_tutor(start),
            Some(PickerPayload::Notice {
                title,
                text: message,
            }) => {
                self.present_documentation_popup(
                    DocumentationPopupKind::Notice,
                    title,
                    "application".into(),
                    None,
                    vec![LspMarkupContent {
                        kind: crate::language::lsp::LspMarkupKind::PlainText,
                        value: message,
                    }],
                );
            }
            Some(PickerPayload::PluginProviderItem { plugin, .. }) => {
                if let Some((command, arguments)) = provider_selection {
                    self.execute_plugin_command(plugin, command, arguments);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
pub(in crate::app) mod tests;
