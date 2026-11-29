//! Bounded Git CLI requests for history, previews and operations not owned by a Git worker.
use crate::history::{CheckoutCheck, Run};
use crate::process::{
    AbandonedStreams, JobEvent, JobId, JobPolicy, JobRequest, JobStream, JobSupervisor,
};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// Git jobs in flight across the process; the forge's cache-warming worker waits while this
/// is non-zero so it never competes with the user's Git work.
static RUNNING: AtomicUsize = AtomicUsize::new(0);

pub(super) fn running() -> usize {
    RUNNING.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Request {
    History,
    Numstat,
    /// `diff --cached --numstat`: what the next commit contains.
    StagedNumstat,
    /// `diff --cached`: the commit sheet's staged patch.
    StagedPatch,
    Reflog,
    Stashes,
    Tags,
    Remotes,
    Files,
    Preview,
    CommitInfo,
    Write,
}

struct WriteOptions {
    env: Vec<(String, OsString)>,
    timeout: Duration,
    check: Option<CheckoutCheck>,
}

struct Pending {
    request: Request,
    started: std::time::Instant,
    action: &'static str,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    clipped: bool,
    stdout_clipped: bool,
    abandoned: AbandonedStreams,
    patch: Option<Option<PathBuf>>,
}

pub(super) enum Projection {
    History(super::PreparedHistory),
    Patch(super::Preview),
}

type ReadToPrepare = (JobId, Pending);
type Preparing = (JobId, Request, JoinHandle<Projection>);

pub(super) struct Reply {
    pub request: Request,
    pub result: Result<String, String>,
    pub warning: Option<String>,
    pub projection: Option<Projection>,
}

pub(super) struct Jobs {
    supervisor: JobSupervisor,
    pending: HashMap<JobId, Pending>,
    preview: Option<JobId>,
    history: Option<(JobId, std::time::Instant)>,
    preparing: Option<Preparing>,
    prepare_patch: Option<ReadToPrepare>,
    prepare_history: Option<ReadToPrepare>,
}

impl Default for Jobs {
    fn default() -> Self {
        Self {
            supervisor: JobSupervisor::new(256),
            pending: HashMap::new(),
            preview: None,
            history: None,
            preparing: None,
            prepare_patch: None,
            prepare_history: None,
        }
    }
}

impl Drop for Jobs {
    fn drop(&mut self) {
        self.pending.clear();
        self.count();
    }
}

impl Jobs {
    fn count(&self) {
        RUNNING.store(self.pending.len(), Ordering::Relaxed);
    }

    pub fn read_started(&self, request: Request) -> Option<std::time::Instant> {
        if request == Request::History {
            return self.history.map(|(_, started)| started);
        }
        self.pending
            .values()
            .find(|pending| pending.request == request)
            .map(|pending| pending.started)
    }

    pub fn preview_loading(&self) -> bool {
        self.preview.is_some()
    }

    pub fn cancel_reads(&mut self) {
        let ids = self
            .pending
            .iter()
            .filter_map(|(id, pending)| (pending.request != Request::Write).then_some(*id))
            .collect::<Vec<_>>();
        for id in ids {
            let _ = self.supervisor.cancel(id);
            self.pending.remove(&id);
        }
        self.preview = None;
        self.history = None;
        self.prepare_patch = None;
        self.prepare_history = None;
        self.count();
    }

    pub fn cancel_history(&mut self) {
        self.cancel_request(Request::History);
    }

    pub fn cancel_request(&mut self, request: Request) {
        if request == Request::History {
            self.history = None;
            self.prepare_history = None;
        }
        self.pending.retain(|id, pending| {
            if pending.request == request {
                let _ = self.supervisor.cancel(*id);
                false
            } else {
                true
            }
        });
        self.count();
    }

    pub fn cancel_preview(&mut self) {
        self.prepare_patch = None;
        if let Some(id) = self.preview.take() {
            let _ = self.supervisor.cancel(id);
            self.pending.remove(&id);
        }
        self.count();
    }
    pub fn start(
        &mut self,
        root: &Path,
        request: Request,
        args: Vec<OsString>,
    ) -> Result<(), String> {
        self.start_with_input(root, request, args, None)
    }

    pub fn start_with_input(
        &mut self,
        root: &Path,
        request: Request,
        args: Vec<OsString>,
        stdin: Option<Vec<u8>>,
    ) -> Result<(), String> {
        self.start_full(root, request, args, stdin, None)
    }

    /// A write that adds variables to Git's environment (a rebase's todo, a reflog tag)
    /// and may run for minutes (a pull or a push over the network).
    pub fn start_run(&mut self, root: &Path, run: Run, timeout: Duration) -> Result<(), String> {
        self.start_full(
            root,
            Request::Write,
            run.args,
            None,
            Some(WriteOptions {
                env: run.env,
                timeout,
                check: run.check,
            }),
        )
    }

    /// The last line a running write printed on stderr (Git's progress), if any.
    pub fn write_progress(&self) -> Option<String> {
        let pending = self
            .pending
            .values()
            .find(|pending| pending.request == Request::Write)?;
        let text = String::from_utf8_lossy(&pending.stderr);
        text.split(['\r', '\n'])
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .map(str::to_owned)
    }

    fn start_full(
        &mut self,
        root: &Path,
        request: Request,
        args: Vec<OsString>,
        stdin: Option<Vec<u8>>,
        write: Option<WriteOptions>,
    ) -> Result<(), String> {
        let preview = matches!(request, Request::Preview | Request::CommitInfo);
        if preview {
            self.cancel_preview();
        }
        if matches!(
            request,
            Request::History
                | Request::Numstat
                | Request::StagedNumstat
                | Request::StagedPatch
                | Request::Reflog
                | Request::Stashes
                | Request::Files
        ) {
            self.cancel_request(request);
        }
        let mut arguments: Vec<OsString> = [
            "--no-pager",
            "-c",
            "color.ui=false",
            "-c",
            "core.quotepath=false",
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        if request != Request::Write {
            // Optional-lock suppression alone does not prevent diff's stat refresh
            // with all fsmonitor configurations. Reads must leave the index alone.
            arguments.extend(
                ["-c", "diff.autoRefreshIndex=false"]
                    .into_iter()
                    .map(Into::into),
            );
        }
        let action = match request {
            Request::History => "load the commit history",
            Request::Numstat | Request::StagedNumstat => "count the changed lines",
            Request::StagedPatch => "show the staged changes",
            Request::Reflog => "load the reflog",
            Request::Stashes => "load stashes",
            Request::Tags => "load tags",
            Request::Remotes => "load remotes",
            Request::Files => "list files",
            Request::Preview => "open the preview",
            Request::CommitInfo => "show this commit",
            Request::Write => match args.first().and_then(|arg| arg.to_str()) {
                Some("add") => "stage changes",
                Some("branch") => "update the branch",
                Some("checkout" | "switch") => "switch branches",
                Some("cherry-pick") => "cherry-pick the commit",
                Some("commit") => "save the commit",
                Some("fetch") => "fetch from the remote",
                Some("merge") => "merge the changes",
                Some("pull") => "pull from the remote",
                Some("push") => "push to the remote",
                Some("rebase") => "rebase the branch",
                Some("reflog") => "update the reflog",
                Some("reset" | "restore") => "restore the changes",
                Some("revert") => "revert the commit",
                Some("stash") => "update the stash",
                Some("tag") => "update the tag",
                Some("worktree") => "update the worktree",
                _ => "finish the Git action",
            },
        };
        let patch = (request == Request::Preview && !args.first().is_some_and(|arg| arg == "log"))
            .then(|| {
                args.windows(2)
                    .find(|pair| pair[0] == "--")
                    .map(|pair| PathBuf::from(&pair[1]))
            });
        arguments.extend(args);
        let mut environment = crate::command::environment();
        if request != Request::Write {
            // Even a content-clean diff can refresh stat data in the index.
            environment.insert("GIT_OPTIONAL_LOCKS".into(), "0".into());
        }
        let mut timeout = Duration::from_secs(30);
        let mut check = None;
        if let Some(write) = write {
            environment.extend(write.env);
            timeout = write.timeout;
            check = write.check;
        }
        let job = JobRequest {
            program: crate::process::discover_executable("git")
                .ok_or("Git is not installed or not on PATH")?,
            argv0: None,
            arguments,
            cwd: root.into(),
            environment,
            root_revision: 0,
            stdin,
            policy: JobPolicy {
                maximum_output_bytes: output_limit(request),
                timeout,
                ..JobPolicy::default()
            },
        };
        let id = match check {
            Some(check) => self
                .supervisor
                .start_checked(job, move |root| check.verify(root)),
            None => self.supervisor.start(job),
        }
        .map_err(|e| e.to_string())?;
        let started = std::time::Instant::now();
        self.pending.insert(
            id,
            Pending {
                request,
                started,
                action,
                stdout: Vec::new(),
                stderr: Vec::new(),
                clipped: false,
                stdout_clipped: false,
                abandoned: AbandonedStreams::default(),
                patch,
            },
        );
        if preview {
            self.preview = Some(id);
        }
        if request == Request::History {
            self.history = Some((id, started));
        }
        self.count();
        Ok(())
    }

    pub fn poll(&mut self) -> Vec<Reply> {
        let mut replies = Vec::new();
        for event in self.supervisor.poll() {
            match event {
                JobEvent::Output {
                    job,
                    stream,
                    bytes,
                    truncated,
                    abandoned,
                } => {
                    if let Some(pending) = self.pending.get_mut(&job) {
                        if abandoned {
                            pending.abandoned.insert(stream);
                            continue;
                        }
                        pending.clipped |= truncated;
                        pending.stdout_clipped |= truncated && stream == JobStream::Stdout;
                        let output = if stream == JobStream::Stdout {
                            &mut pending.stdout
                        } else {
                            &mut pending.stderr
                        };
                        let remaining = output_limit(pending.request).saturating_sub(output.len());
                        output.extend(bytes.iter().take(remaining));
                    }
                }
                JobEvent::Exited {
                    job,
                    code,
                    timed_out,
                } => {
                    if let Some(pending) = self.pending.remove(&job) {
                        let write = pending.request == Request::Write;
                        // A write's exit status is authoritative even if a hook's
                        // helper prevented us from collecting all its output.
                        let completed_write = write && code == Some(0);
                        let warning = write
                            .then(|| {
                                crate::rewrite::capture_warning(pending.clipped, pending.abandoned)
                            })
                            .flatten()
                            .or_else(|| {
                                (timed_out && completed_write)
                                    .then(|| "Some Git output may be missing".into())
                            });
                        if code == Some(0)
                            && !timed_out
                            && !pending.abandoned.contains(JobStream::Stdout)
                        {
                            if pending.request == Request::History {
                                self.prepare_history = Some((job, pending));
                                continue;
                            }
                            if pending.patch.is_some() {
                                self.prepare_patch = Some((job, pending));
                                continue;
                            }
                        }
                        self.finish_read(job, pending.request);
                        let result = if timed_out && !completed_write {
                            Err(format!(
                                "Couldn't {}. Git took too long. Try again.",
                                pending.action
                            ))
                        } else if !write && pending.abandoned.contains(JobStream::Stdout) {
                            Err(format!(
                                "Some Git output may be missing ({})",
                                pending.abandoned.names().unwrap_or("standard output")
                            ))
                        } else if !write
                            && pending.stdout_clipped
                            && matches!(
                                pending.request,
                                Request::Files | Request::CommitInfo | Request::Reflog
                            )
                        {
                            Err(match pending.request {
                                Request::Files => "Too many files to show.",
                                Request::CommitInfo => "This commit has too much detail to show.",
                                Request::Reflog => "The reflog is too large to show.",
                                _ => unreachable!("checked which request was clipped"),
                            }
                            .into())
                        } else if code == Some(0) {
                            let mut text = String::from_utf8_lossy(&pending.stdout).into_owned();
                            if !write && pending.stdout_clipped {
                                text.push_str("\n[output truncated]\n");
                            }
                            Ok(text)
                        } else {
                            let stderr = String::from_utf8_lossy(&pending.stderr);
                            let message = if stderr.trim().is_empty() {
                                String::from_utf8_lossy(&pending.stdout).trim().to_owned()
                            } else {
                                stderr.trim().to_owned()
                            };
                            Err(failure_message(pending.action, &message))
                        };
                        replies.push(Reply {
                            request: pending.request,
                            result,
                            warning,
                            projection: None,
                        });
                    }
                }
                JobEvent::Failed { job, message } => {
                    if let Some(pending) = self.pending.remove(&job) {
                        self.finish_read(job, pending.request);
                        replies.push(Reply {
                            request: pending.request,
                            result: Err(message),
                            warning: None,
                            projection: None,
                        });
                    }
                }
                JobEvent::Started { .. } => {}
            }
        }
        if self
            .preparing
            .as_ref()
            .is_some_and(|(_, _, worker)| worker.is_finished())
            && let Some((id, request, worker)) = self.preparing.take()
        {
            if self.finish_read(id, request) {
                let projection = worker.join();
                replies.push(Reply {
                    request,
                    result: projection
                        .as_ref()
                        .map(|_| String::new())
                        .map_err(|_| "Couldn't prepare the Git view".into()),
                    warning: None,
                    projection: projection.ok(),
                });
            }
        }
        if self.preparing.is_none()
            && let Some((id, pending)) = self
                .prepare_patch
                .take()
                .or_else(|| self.prepare_history.take())
        {
            let request = pending.request;
            self.preparing = Some((
                id,
                request,
                std::thread::spawn(move || {
                    let mut text = String::from_utf8_lossy(&pending.stdout).into_owned();
                    if pending.stdout_clipped {
                        text.push_str("\n[output truncated]\n");
                    }
                    match pending.patch {
                        Some(path) => {
                            Projection::Patch(super::Preview::git(&text, path.as_deref()))
                        }
                        None => Projection::History(super::PreparedHistory::new(&text)),
                    }
                }),
            ));
        }
        self.count();
        replies
    }

    fn finish_read(&mut self, id: JobId, request: Request) -> bool {
        if request == Request::History && self.history.is_some_and(|(active, _)| active == id) {
            self.history = None;
            true
        } else if self.preview == Some(id) {
            self.preview = None;
            true
        } else {
            false
        }
    }
}

fn failure_message(action: &str, output: &str) -> String {
    let reference = output.lines().find_map(|line| {
        let (_, rest) = line.split_once("cannot lock ref '")?;
        let (reference, _) = rest.split_once('\'')?;
        reference
            .strip_prefix("refs/heads/")
            .or_else(|| reference.strip_prefix("refs/tags/"))
    });
    if let Some(reference) = reference {
        format!(
            "Couldn't {action}: Git couldn't update {reference}. Check whether another Git command is running, then try again.\n\n{output}"
        )
    } else if output.is_empty() {
        format!("Couldn't {action}. Try again.")
    } else {
        format!("Couldn't {action}. See Git output for details.\n\n{output}")
    }
}

/// How much of a request's output is kept. History may be read whole (`End` on a 50,000-commit
/// log is about 6 MiB); everything else is a preview-sized read.
fn output_limit(request: Request) -> usize {
    if request == Request::History {
        64 << 20
    } else {
        2 << 20
    }
}

#[cfg(test)]
mod tests {
    use super::{Jobs, Request};
    use std::fs::{self, File};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant, UNIX_EPOCH};

    #[test]
    fn ref_lock_failure_leads_with_the_action_and_keeps_git_output() {
        let output = "error: cannot lock ref 'refs/heads/topic': already locked\nhint: retry";
        assert_eq!(
            super::failure_message("update the branch", output),
            format!(
                "Couldn't update the branch: Git couldn't update topic. Check whether another Git command is running, then try again.\n\n{output}"
            ),
        );
    }

    fn git(root: &Path, args: &[&str]) -> Vec<u8> {
        let output =
            Command::new(crate::process::discover_executable("git").expect("Git installed"))
                .current_dir(root)
                .env_clear()
                .envs(crate::command::environment())
                .env("GIT_OPTIONAL_LOCKS", "1")
                .args(args)
                .output()
                .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn committed_file() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "--template="]);
        git(root, &["config", "user.name", "Jobs test"]);
        git(root, &["config", "user.email", "jobs@example.invalid"]);
        git(root, &["config", "commit.gpgsign", "false"]);
        git(root, &["config", "core.autocrlf", "false"]);
        git(root, &["config", "core.fsmonitor", "false"]);
        let hooks = root.join("empty-hooks");
        fs::create_dir(&hooks).unwrap();
        git(root, &["config", "core.hooksPath", hooks.to_str().unwrap()]);
        let file = root.join("tracked.txt");
        fs::write(&file, b"committed\n").unwrap();
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000))
            .unwrap();
        git(root, &["add", "--", "tracked.txt"]);
        git(root, &["commit", "-m", "fixture"]);
        dir
    }

    fn complete(jobs: &mut Jobs, request: Request) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let replies = jobs.poll();
            if !replies.is_empty() {
                assert_eq!(replies.len(), 1);
                let reply = replies.into_iter().next().unwrap();
                assert_eq!(reply.request, request);
                assert!(reply.warning.is_none());
                return reply.result.expect("Git job must complete successfully");
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {request:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(unix)]
    #[test]
    fn commit_keeps_its_screen_receipt_when_a_hook_holds_stderr_open() {
        use std::os::unix::fs::PermissionsExt;

        let dir = committed_file();
        let root = dir.path();
        let hook = root.join("empty-hooks/post-commit");
        fs::write(&hook, "#!/bin/sh\nsleep 4 >/dev/null &\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("tracked.txt"), "changed\n").unwrap();
        git(root, &["add", "--", "tracked.txt"]);
        let mut screen = super::super::GitScreen::open(root).unwrap();
        screen
            .jobs
            .start_run(
                root,
                crate::history::Run::new(["commit", "-m", "hook receipt"]),
                Duration::from_millis(1500),
            )
            .unwrap();
        screen.busy = true;
        let deadline = Instant::now() + Duration::from_secs(5);
        while screen.busy {
            screen.poll();
            assert!(Instant::now() < deadline, "commit did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            screen
                .receipt
                .as_ref()
                .is_some_and(|(_, text)| text.contains("hook receipt")),
            "missing commit receipt: {}",
            screen.notice
        );
        let frame = screen.frame(120, 40);
        let footer = frame.grid.row_text(39);
        assert!(
            footer.contains("⚠ Some Git output may be missing (standard error)"),
            "{footer}"
        );
        assert!(!footer.contains('✕'), "{footer}");
        let mark = (0..120)
            .find_map(|column| frame.grid.get(column, 39).filter(|cell| cell.symbol == "⚠"))
            .expect("warning mark");
        use crate::ui::{Emphasis, GitRole, GitSurface, Style};
        assert_eq!(
            mark.style,
            Style::Git {
                role: GitRole::Modified,
                surface: GitSurface::TopBar,
                emphasis: Emphasis::Bold,
            }
        );
        assert!((0..39).any(|row| frame.grid.row_text(row).contains("hook receipt")));
        assert_eq!(git(root, &["log", "-1", "--format=%s"]), b"hook receipt\n");
    }

    #[test]
    fn preview_diff_preserves_stat_dirty_index_bytes() {
        let dir = committed_file();
        let root = dir.path();
        let file = root.join("tracked.txt");
        let original_modified = fs::metadata(&file).unwrap().modified().unwrap();
        // A whole-minute difference is deterministic even on coarse timestamp filesystems.
        let modified = original_modified + Duration::from_secs(60);
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), modified);
        assert_eq!(fs::read(&file).unwrap(), b"committed\n");
        let index = root.join(".git/index");
        let before = fs::read(&index).unwrap();
        let args = [
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            "tracked.txt",
        ];
        let mut jobs = Jobs::default();
        jobs.start(
            root,
            Request::Preview,
            args.into_iter().map(Into::into).collect(),
        )
        .unwrap();
        assert_eq!(complete(&mut jobs, Request::Preview), "");
        assert_eq!(fs::read(&index).unwrap(), before);
        assert_eq!(fs::read(&file).unwrap(), b"committed\n");

        // Positive control: the same diff with optional locks enabled refreshes
        // this fixture's index, so the byte comparison above is not vacuous.
        assert!(git(root, &args).is_empty());
        assert_ne!(fs::read(&index).unwrap(), before);
    }

    #[test]
    fn write_add_stages_changed_file_without_changing_worktree() {
        let dir = committed_file();
        let root = dir.path();
        let file = root.join("tracked.txt");
        let index = root.join(".git/index");
        let before = fs::read(&index).unwrap();
        let changed = b"changed worktree\n";
        fs::write(&file, changed).unwrap();
        let mut jobs = Jobs::default();
        jobs.start(
            root,
            Request::Write,
            ["add", "--", "tracked.txt"]
                .into_iter()
                .map(Into::into)
                .collect(),
        )
        .unwrap();
        assert_eq!(complete(&mut jobs, Request::Write), "");
        assert_ne!(fs::read(&index).unwrap(), before);
        assert_eq!(git(root, &["show", ":tracked.txt"]), changed);
        assert_eq!(git(root, &["show", "HEAD:tracked.txt"]), b"committed\n");
        assert_eq!(fs::read(&file).unwrap(), changed);
    }
}
