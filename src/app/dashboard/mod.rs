//! The dashboard: its visibility, what it shows about the workspace and opening its items.

use crate::app::App;
use crate::git::GitFileStatus;
use crate::ui::DashboardChange;
use crate::ui::DashboardChanges;
use crate::ui::DashboardFile;
use crate::ui::DashboardPanel;
use crate::ui::DashboardProject;
use crate::ui::DashboardWorkspace;
use crate::ui::render::DASHBOARD_LIST_LIMIT;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::mpsc;

/// Changed files whose lines are counted at most.
const COUNTED_FILES_LIMIT: usize = 500;
/// Projects checked for existence and branch in one read.
const PROJECT_CANDIDATES_LIMIT: usize = 32;

/// What the dashboard reads on a worker thread, since each read touches the disk: line counts
/// for the changed files, the last commit, each project's branch and which recent files are
/// gone.
#[derive(Default)]
pub(in crate::app) struct Dashboard {
    root: Option<PathBuf>,
    read_for: Option<ReadFor>,
    reading: Option<mpsc::Receiver<GitFacts>>,
    facts: Option<GitFacts>,
    changes_for: Option<(u64, u64, PathBuf)>,
    changes: Option<DashboardChanges>,
    /// A recent file in another project, opened once the switch to that project finishes.
    open_after_switch: Option<PathBuf>,
}

/// What a read was for; another read starts when any of it changes.
#[derive(Clone, PartialEq)]
struct ReadFor {
    root: PathBuf,
    status_revision: Option<u64>,
    projects: Vec<PathBuf>,
    recent_files: Vec<PathBuf>,
}

struct GitFacts {
    lines: BTreeMap<PathBuf, (usize, usize)>,
    last_commit: Option<(String, i64)>,
    /// What was found for each project the dashboard asked about.
    projects: Vec<ProjectFacts>,
    /// Recent files that no longer exist or are in a tutor practice project.
    hidden_files: BTreeSet<PathBuf>,
}

struct ProjectFacts {
    path: PathBuf,
    /// Where the project really is, after symlinks; `None` when it no longer exists or is a
    /// tutor practice project, so it is not listed.
    canonical: Option<PathBuf>,
    branch: Option<String>,
}

fn read_git_facts(read: &ReadFor) -> GitFacts {
    GitFacts {
        hidden_files: read
            .recent_files
            .iter()
            .filter(|file| !file.exists() || crate::app::tutor::in_practice_project(file))
            .cloned()
            .collect(),
        lines: if read.status_revision.is_some() {
            crate::git::git_line_counts(&read.root, COUNTED_FILES_LIMIT).unwrap_or_default()
        } else {
            BTreeMap::new()
        },
        last_commit: read
            .status_revision
            .and_then(|_| crate::git::git_last_commit(&read.root)),
        projects: read
            .projects
            .iter()
            .map(|project| {
                let canonical = project
                    .canonicalize()
                    .ok()
                    .filter(|canonical| canonical.is_dir())
                    .filter(|canonical| !crate::app::tutor::in_practice_project(canonical));
                let branch = canonical
                    .as_ref()
                    .and_then(|_| crate::git::git_branch_name(project).ok().flatten());
                ProjectFacts {
                    path: project.clone(),
                    canonical,
                    branch,
                }
            })
            .collect(),
    }
}

impl App {
    /// Move the dashboard logo's dust to its frame for `now` while it animates: the setting
    /// is on, the dashboard shows and the terminal has focus. The frame is not counted as a
    /// UI change; the main loop draws when it moves. Returns how long until the next frame.
    pub(in crate::app) fn advance_dashboard_logo(
        &mut self,
        now: std::time::Instant,
    ) -> Option<std::time::Duration> {
        use crate::ui::render::{DUST_LOGO_FRAME_MS, DUST_LOGO_FRAMES};
        if !self.configuration.settings().startup.dashboard_animation
            || !self.ui.dashboard
            || self.git_screen_visible
            || !self.host_focused
        {
            return None;
        }
        let frame_ms = u128::from(DUST_LOGO_FRAME_MS);
        let elapsed = now
            .saturating_duration_since(self.dashboard_logo_epoch)
            .as_millis();
        let frame = elapsed / frame_ms % DUST_LOGO_FRAMES as u128;
        self.ui.value.dashboard_logo_frame = usize::try_from(frame).unwrap_or(0);
        let wait = u64::try_from(frame_ms - elapsed % frame_ms).unwrap_or(DUST_LOGO_FRAME_MS);
        Some(std::time::Duration::from_millis(wait))
    }
}

impl App {
    pub(in crate::app) fn set_dashboard_visibility(&mut self, visible: bool) {
        if visible {
            self.window_session.open_dashboard();
        } else {
            self.window_session.close_dashboard();
        }
        self.project_window_activation();
    }

    /// Gathers what the dashboard shows: the saved recent files, the last Git status, the
    /// workspaces Dusty has opened, and what the worker last read about them.
    pub(in crate::app) fn sync_dashboard_ui(&mut self) {
        if !self.ui.dashboard
            && (self.state.active_view().is_some() || self.ui.startup_file.is_some())
        {
            return;
        }
        let root = self.state.workspace_root.clone();
        if self.dashboard.root.as_ref() != Some(&root) {
            self.dashboard.root = Some(root.clone());
            self.dashboard.read_for = None;
            self.dashboard.reading = None;
            self.dashboard.facts = None;
            self.dashboard.changes_for = None;
            self.dashboard.changes = None;
            self.ui.set(DashboardWorkspace::default(), |ui| {
                &mut ui.dashboard_workspace
            });
        }
        if self.persistence.loading() {
            return;
        }
        let seen = self.workspace.seen_roots();
        let now = self
            .clock
            .system_time()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        // This workspace first, then projects in the order their files were last opened.
        let mut projects = vec![root.clone()];
        let mut recent = Vec::new();
        for file in self.persistence.recent_files() {
            let project = if file.path.starts_with(&root) {
                Some(root.clone())
            } else {
                project_of(&seen, &file.path).cloned()
            };
            if let Some(project) = &project
                && !projects.contains(project)
            {
                projects.push(project.clone());
            }
            recent.push((file.clone(), project));
        }
        let mut others = seen
            .into_iter()
            .filter(|project| !projects.contains(project))
            .collect::<Vec<_>>();
        others.sort();
        projects.extend(others);
        projects.truncate(PROJECT_CANDIDATES_LIMIT);

        let status = self.git.status().filter(|status| {
            status.root_revision == self.workspace.root_revision() && status.scope_root == root
        });
        let read_for = ReadFor {
            root: root.clone(),
            status_revision: status.map(|status| status.revision),
            projects: projects.clone(),
            recent_files: recent.iter().map(|(file, _)| file.path.clone()).collect(),
        };
        if self.dashboard.read_for.as_ref() != Some(&read_for) {
            let (sender, receiver) = mpsc::channel();
            let read = read_for.clone();
            let started = std::thread::Builder::new()
                .name("dusty-dashboard".into())
                .spawn(move || {
                    let facts = read_git_facts(&read);
                    let _ = sender.send(facts);
                });
            self.dashboard.read_for = Some(read_for);
            self.dashboard.facts = None;
            self.dashboard.reading = started.is_ok().then_some(receiver);
        }
        if let Some(receiver) = &self.dashboard.reading {
            match receiver.try_recv() {
                Ok(facts) => {
                    self.dashboard.facts = Some(facts);
                    self.dashboard.changes_for = None;
                    self.dashboard.reading = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.dashboard.reading = None,
            }
        }
        let Some(facts) = &self.dashboard.facts else {
            // Keep the previous, verified rows for this root until the replacement is ready.
            return;
        };
        let old = &self.ui.dashboard_workspace;
        let mut summary = DashboardWorkspace {
            recent_checked: true,
            ..DashboardWorkspace::default()
        };

        // Only publish files that were checked for this list.
        for (file, project) in recent
            .iter()
            .filter(|(file, _)| !facts.hidden_files.contains(&file.path))
            .take(DASHBOARD_LIST_LIMIT)
        {
            let label = project
                .as_ref()
                .and_then(|project| file.path.strip_prefix(project).ok())
                .unwrap_or(&file.path)
                .display()
                .to_string();
            summary.recent_files.push(DashboardFile {
                path: file.path.clone(),
                label,
                project: project
                    .as_ref()
                    .filter(|project| **project != root)
                    .map(|project| directory_name(project)),
                age: file
                    .opened_at
                    .map(|opened| short_age(now.saturating_sub(opened)))
                    .unwrap_or_default(),
            });
        }

        if self.git.not_repository() {
            summary.not_repository = true;
        } else if status.is_none() {
            // A refresh clears the Git worker's current result; that is not a new answer.
            summary.changes.clone_from(&old.changes);
            summary.branch.clone_from(&old.branch);
            summary.last_commit.clone_from(&old.last_commit);
            summary.not_repository = old.not_repository;
        }
        if let Some(status) = status {
            let changes_for = (status.revision, status.root_revision, &status.scope_root);
            if self.dashboard.changes.is_none()
                || self
                    .dashboard
                    .changes_for
                    .as_ref()
                    .map(|(revision, root_revision, root)| (*revision, *root_revision, root))
                    != Some(changes_for)
            {
                self.dashboard.changes_for = Some((
                    status.revision,
                    status.root_revision,
                    status.scope_root.clone(),
                ));
                let (mut changed, mut untracked) = (0, 0);
                let mut tracked_rows = Vec::new();
                let mut untracked_rows = Vec::new();
                for entry in &status.entries {
                    // Leave out files that differ only in an unsaved buffer.
                    if !entry.sources.staged && !entry.sources.unstaged {
                        continue;
                    }
                    let rows = if entry.status == GitFileStatus::Untracked {
                        untracked += 1;
                        &mut untracked_rows
                    } else {
                        changed += 1;
                        &mut tracked_rows
                    };
                    if rows.len() < DASHBOARD_LIST_LIMIT {
                        rows.push(entry);
                    }
                }
                let files = tracked_rows
                    .into_iter()
                    .chain(untracked_rows)
                    .take(DASHBOARD_LIST_LIMIT)
                    .map(|entry| {
                        let path = status.scope_root.join(&entry.relative_path);
                        DashboardChange {
                            lines: facts.lines.get(&path).copied(),
                            label: entry.relative_path.display().to_string(),
                            code: change_code(&entry.status),
                            path,
                        }
                    })
                    .collect();
                self.dashboard.changes = Some(DashboardChanges {
                    files,
                    changed,
                    untracked,
                });
            }
            summary.changes.clone_from(&self.dashboard.changes);
            summary.branch = self.git.branch().map(str::to_owned);
            summary.last_commit = facts.last_commit.as_ref().map(|(subject, time)| {
                let made = u64::try_from(*time).unwrap_or(0);
                let age = match short_age(now.saturating_sub(made)) {
                    age if age == "now" => "just now".to_owned(),
                    age => format!("{age} ago"),
                };
                (subject.clone(), age)
            });
        }
        // Each verified folder once, however it was reached.
        let mut listed = Vec::new();
        summary.projects = projects
            .iter()
            .filter_map(|project| {
                let read = facts.projects.iter().find(|read| read.path == *project)?;
                let canonical = read.canonical.as_ref()?;
                if listed.contains(&canonical) {
                    return None;
                }
                listed.push(canonical);
                Some(DashboardProject {
                    path: project.clone(),
                    name: directory_name(project),
                    branch: read.branch.clone(),
                })
            })
            .take(DASHBOARD_LIST_LIMIT)
            .collect();
        let panel = crate::ui::render::dashboard_focus(&self.ui, self.dashboard_panels());
        let old_paths = row_paths(old, panel);
        let new_paths = row_paths(&summary, panel);
        let selected = crate::ui::render::dashboard_selected_row(&self.ui, panel);
        let row = old_paths
            .get(selected)
            .and_then(|path| new_paths.iter().position(|new| new == path))
            .unwrap_or_else(|| selected.min(new_paths.len().saturating_sub(1)));
        if panel != DashboardPanel::Start {
            self.ui.set(row, |ui| &mut ui.dashboard_row);
        }
        self.ui.set(summary, |ui| &mut ui.dashboard_workspace);
    }

    /// The boxes the dashboard shows at its current size.
    pub(in crate::app) fn dashboard_panels(&self) -> &'static [DashboardPanel] {
        let (width, height) = self.dashboard_size();
        crate::ui::render::dashboard_panels(width, height)
    }

    fn dashboard_size(&self) -> (u16, u16) {
        crate::ui::render::dashboard_size(&self.ui)
            .unwrap_or((self.window_session.width(), self.window_session.height()))
    }

    fn start_grid(&self) -> Option<(crate::windows::WindowRect, usize)> {
        let (width, height) = self.dashboard_size();
        crate::ui::render::dashboard_start_grid(
            &self.ui,
            self.configuration.dashboard(),
            self.configuration.settings(),
            width,
            height,
        )
    }

    /// Opens the `index`th recent file, first switching to its project when that is not open.
    pub(in crate::app) fn open_dashboard_recent_file(&mut self, index: usize) {
        let Some(file) = self.ui.dashboard_workspace.recent_files.get(index) else {
            return;
        };
        let path = file.path.clone();
        let open_here = self
            .workspace
            .roots()
            .iter()
            .any(|root| path.starts_with(&root.identity.canonical_path));
        if !open_here && let Some(project) = project_of(&self.workspace.seen_roots(), &path) {
            let project = project.clone();
            self.dashboard.open_after_switch = Some(path);
            self.switch_workspace_root(project);
            return;
        }
        self.open_dashboard_file(path);
    }

    pub(in crate::app) fn open_dashboard_file(&mut self, path: PathBuf) {
        self.navigate_recent_file(path, crate::app::documents::NavigationOrigin::Editor);
    }

    /// The recent file waiting for a switch to `root` to finish, if there is one.
    pub(in crate::app) fn take_dashboard_file_after_switch(
        &mut self,
        root: &Path,
    ) -> Option<PathBuf> {
        self.dashboard
            .open_after_switch
            .take()
            .filter(|file| file.starts_with(root))
    }
}

fn row_paths(workspace: &DashboardWorkspace, panel: DashboardPanel) -> Vec<&Path> {
    match panel {
        DashboardPanel::RecentFiles => workspace
            .recent_files
            .iter()
            .map(|file| file.path.as_path())
            .collect(),
        DashboardPanel::Projects => workspace
            .projects
            .iter()
            .map(|project| project.path.as_path())
            .collect(),
        DashboardPanel::Changes => workspace
            .changes
            .iter()
            .flat_map(|changes| &changes.files)
            .map(|file| file.path.as_path())
            .collect(),
        DashboardPanel::Start => Vec::new(),
    }
}

/// The innermost project `path` is in.
fn project_of<'a>(projects: &'a [PathBuf], path: &Path) -> Option<&'a PathBuf> {
    projects
        .iter()
        .filter(|project| path.starts_with(project))
        .max_by_key(|project| project.as_os_str().len())
}

fn directory_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn change_code(status: &GitFileStatus) -> char {
    match status {
        GitFileStatus::Untracked => '?',
        GitFileStatus::Added => 'A',
        GitFileStatus::Modified => 'M',
        GitFileStatus::TypeChanged => 'T',
        GitFileStatus::Deleted => 'D',
        GitFileStatus::Renamed => 'R',
        GitFileStatus::Conflicted => 'U',
    }
}

/// A duration in seconds, shortly: `now`, `14m`, `3h`, `2d`, `5w`, `8mo` or `2y`.
fn short_age(seconds: u64) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    match seconds {
        seconds if seconds < MINUTE => "now".to_owned(),
        seconds if seconds < HOUR => format!("{}m", seconds / MINUTE),
        seconds if seconds < DAY => format!("{}h", seconds / HOUR),
        seconds if seconds < 14 * DAY => format!("{}d", seconds / DAY),
        seconds if seconds < 60 * DAY => format!("{}w", seconds / (7 * DAY)),
        seconds if seconds < 365 * DAY => format!("{}mo", seconds / (30 * DAY)),
        seconds => format!("{}y", seconds / (365 * DAY)),
    }
}

mod commands;

#[cfg(test)]
pub(in crate::app) mod tests;
