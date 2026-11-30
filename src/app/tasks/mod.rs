//! Task planning, accepted run ownership, bounded output and source projections.
use crate::app::workspace::Workspace;
use crate::app::workspace::WorkspaceVersion;
mod linter;
mod output;
mod sources;
#[cfg(test)]
pub(in crate::app) use sources::OpenSources;

/// Limits for every task and tool process Dusty runs.
pub(in crate::app) const PROCESS_EVENT_CAPACITY: usize = 256;
const MAXIMUM_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const MAXIMUM_LINE_BYTES: usize = 1024 * 1024;
const MAXIMUM_STDIN_BYTES: usize = 16 * 1024 * 1024;
const MAXIMUM_TIMEOUT_MS: u64 = 300_000;
const MAXIMUM_RUNNING: usize = 16;
use crate::config::Config;
use crate::config::TaskConfig;
use crate::editor::BufferId;
use crate::editor::EditorOperation;
use crate::editor::EditorState;
use crate::editor::EditorTransaction;
use crate::editor::Precondition;
use crate::editor::TransactionId;
use crate::editor::text::ByteOffset;
use crate::editor::text::ByteRange;
use crate::editor::text::TextEdit;
use crate::editor::text::TextEditSet;
use crate::process::ExecutionPreflightRequest;
use crate::process::ExecutionPreflightResult;
use crate::process::JobEvent;
use crate::process::JobId;
use crate::process::JobPolicy;
use crate::process::JobRequest;
use crate::process::JobSupervisor;
use crate::process::{AbandonedStreams, JobStream};
use crate::workspace::DiagnosticProducer;
use crate::workspace::PickerAction;
use crate::workspace::PickerItem;
use crate::workspace::PickerItemId;
pub(super) use linter::LinterReadLoan;
pub(super) use linter::LinterUpdate;
pub(super) use sources::FormatterSource;
pub(super) use sources::TaskDiagnosticRun;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
#[derive(Clone, Debug)]
pub(in crate::app) enum AdapterContext {
    Plain,
    Formatter {
        source: FormatterSource,
    },
    /// A task whose output a matcher turns into problems. `lint` is a linter's run, where
    /// exit 1 means findings rather than failure; other tasks with a matcher, such as a build,
    /// still fail on any nonzero exit.
    Linter {
        matcher: crate::config::ProblemMatcherConfig,
        lint: bool,
    },
    Test {
        matcher: crate::config::ProblemMatcherConfig,
    },
}
#[derive(Clone, Debug)]
pub(in crate::app) struct TaskOutputRecord {
    id: u64,
    source: Option<crate::app::picker::MatcherSource>,
    pub(in crate::app) stream: JobStream,
    pub(in crate::app) text: String,
    pub(in crate::app) truncated: bool,
    capture_notice: Option<CaptureNotice>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct CaptureNotice {
    clipped: bool,
    abandoned: AbandonedStreams,
}

impl CaptureNotice {
    const CLIPPED: Self = Self {
        clipped: true,
        abandoned: AbandonedStreams::EMPTY,
    };

    fn from_event(stream: JobStream, clipped: bool, abandoned: bool) -> Option<Self> {
        if abandoned {
            let mut streams = AbandonedStreams::default();
            streams.insert(stream);
            Some(Self {
                clipped,
                abandoned: streams,
            })
        } else {
            clipped.then_some(Self::CLIPPED)
        }
    }

    fn merge(self, other: Self) -> Self {
        Self {
            clipped: self.clipped || other.clipped,
            abandoned: self.abandoned.merge(other.abandoned),
        }
    }

    fn text(self) -> String {
        const CLIPPED: &str = "Output too long; some text was cut";
        match (self.clipped, self.abandoned.names()) {
            (true, Some(streams)) => {
                format!("Some task output may be missing ({streams}); output was too long")
            }
            (false, Some(streams)) => format!("Some task output may be missing ({streams})"),
            (_, None) => CLIPPED.into(),
        }
    }

    fn lint_warning(self) -> String {
        let streams = match (
            self.abandoned.contains(JobStream::Stdout),
            self.abandoned.contains(JobStream::Stderr),
        ) {
            (true, false) => "standard output",
            (false, true) => "error output",
            (true, true) => "standard output and error output",
            (false, false) => return CLIPPED_LINT_NOTICE.into(),
        };
        let cause = if self.clipped {
            "output was too long and "
        } else {
            ""
        };
        format!("No lint results shown: {cause}some {streams} may be missing")
    }
}

const CLIPPED_LINT_NOTICE: &str = "No lint results shown: output was too long";

fn trim_output_rows(rows: &mut VecDeque<TaskOutputRecord>) {
    while rows.len() > 10_000 {
        // The single clipping/abandonment notice must survive rollover.
        if rows.front().is_some_and(|row| row.capture_notice.is_some()) {
            rows.remove(1);
        } else {
            rows.pop_front();
        }
    }
}

pub(in crate::app) struct RunningTask {
    output: Vec<u8>,
    cancelled: bool,
    key: RunKey,
    diagnostic_source: Option<TaskDiagnosticRun>,
    requested: String,
    name: String,
    adapter: AdapterContext,
    root: PathBuf,
    cwd: PathBuf,
}

impl RunningTask {
    pub(in crate::app) fn requested(&self) -> &String {
        &self.requested
    }
    pub(in crate::app) fn name(&self) -> &String {
        &self.name
    }
    pub(in crate::app) fn adapter(&self) -> &AdapterContext {
        &self.adapter
    }
    fn is_explicit_linter(&self) -> bool {
        matches!(self.adapter, AdapterContext::Linter { lint: true, .. })
    }
}
#[derive(Clone, Debug)]
pub(in crate::app) struct TestCaseResult {
    pub(in crate::app) name: String,
    pub(in crate::app) status: String,
    pub(in crate::app) duration: String,
    pub(in crate::app) message: String,
    pub(in crate::app) source: Option<crate::app::picker::MatcherSource>,
}

pub(in crate::app) fn task_plan(
    name: &str,
    tasks: &BTreeMap<String, crate::config::TaskConfig>,
) -> Option<Vec<String>> {
    fn visit(
        name: &str,
        tasks: &BTreeMap<String, crate::config::TaskConfig>,
        seen: &mut BTreeSet<String>,
        active: &mut BTreeSet<String>,
        plan: &mut Vec<String>,
    ) -> Option<()> {
        if seen.contains(name) {
            return Some(());
        }
        if active.len() >= 256 || !active.insert(name.into()) {
            return None;
        }
        let task = tasks.get(name)?;
        for dependency in &task.dependencies {
            visit(dependency, tasks, seen, active, plan)?;
        }
        active.remove(name);
        seen.insert(name.into());
        plan.push(name.into());
        Some(())
    }
    let mut seen = BTreeSet::new();
    let mut plan = Vec::new();
    visit(name, tasks, &mut seen, &mut BTreeSet::new(), &mut plan)?;
    Some(plan)
}

#[derive(Clone, Debug)]
struct RunKey {
    epoch: Arc<()>,
    workspace: WorkspaceVersion,
    configuration: u64,
}
#[derive(Clone, Debug)]
pub(super) struct TestKey {
    pub(super) name: String,
    run: Arc<()>,
    pub(super) index: usize,
}

struct Plan {
    remaining: VecDeque<(String, TaskConfig)>,
    formatter: Option<crate::tools::ManagedFormatter>,
    adapter: AdapterContext,
    awaiting: bool,
}
pub(super) struct TaskStep {
    request: ExecutionPreflightRequest,
    requested: String,
    name: String,
    task: TaskConfig,
    formatter: Option<crate::tools::ManagedFormatter>,
    adapter: AdapterContext,
    key: RunKey,
}
pub(super) enum TaskUpdate {
    Output,
    Finished {
        task: Box<RunningTask>,
        code: Option<i32>,
        timed_out: bool,
        capture_notice: Option<CaptureNotice>,
        next: bool,
    },
    Failed {
        source: Option<DiagnosticProducer>,
        message: String,
    },
}
pub(super) struct Tasks {
    linters: linter::Linters,
    jobs: JobSupervisor,
    preflights: HashMap<crate::process::PreflightId, TaskStep>,
    running: HashMap<JobId, RunningTask>,
    keys: HashMap<String, RunKey>,
    plans: HashMap<String, Plan>,
    adapters: HashMap<String, AdapterContext>,
    rows: HashMap<String, VecDeque<TaskOutputRecord>>,
    output_sequence: u64,
    output_dirty: bool,
    active_output: Option<String>,
    output_picker: u64,
    capture_notices: HashMap<JobId, CaptureNotice>,
    statuses: HashMap<String, String>,
    tests: HashMap<String, Vec<TestCaseResult>>,
    matchers: HashMap<String, regex::Regex>,
    events: VecDeque<JobEvent>,
    maximum_output: usize,
    closed: bool,
}
impl Tasks {
    pub(in crate::app) fn new(config: &Config) -> Self {
        let mut owner = Self {
            linters: linter::Linters::default(),
            jobs: JobSupervisor::new(PROCESS_EVENT_CAPACITY),
            preflights: HashMap::new(),
            running: HashMap::new(),
            keys: HashMap::new(),
            plans: HashMap::new(),
            adapters: HashMap::new(),
            rows: HashMap::new(),
            active_output: None,
            output_sequence: 0,
            output_dirty: false,
            output_picker: 0,
            capture_notices: HashMap::new(),
            statuses: HashMap::new(),
            tests: HashMap::new(),
            matchers: HashMap::new(),
            events: VecDeque::new(),
            maximum_output: 0,
            closed: false,
        };
        owner.configure(config);
        owner
    }
    pub(in crate::app) fn configure(&mut self, config: &Config) {
        self.adapters.clear();
        self.maximum_output = MAXIMUM_OUTPUT_BYTES;
        self.matchers = config
            .tasks
            .iter()
            .filter_map(|(name, task)| {
                Some((
                    name.clone(),
                    regex::Regex::new(&task.matcher.as_ref()?.pattern).ok()?,
                ))
            })
            .collect();
        self.linters
            .invalidate("task configuration or workspace changed");
        for status in self.statuses.values_mut() {
            if status == "queued"
                || status.starts_with("starting:")
                || status.starts_with("running:")
            {
                *status = "cancelled".into();
            }
        }
        self.keys.clear();
        self.plans.clear();
        self.preflights.clear();
        for (id, task) in &mut self.running {
            task.cancelled = true;
            let _ = self.jobs.cancel(*id);
        }
    }
    pub(in crate::app) fn plan(
        &mut self,
        name: &str,
        adapter: &AdapterContext,
        config: &Config,
        workspace: &Workspace,
        configuration: u64,
        formatter: Option<crate::tools::ManagedFormatter>,
    ) -> Result<(), String> {
        workspace
            .execution_allowed()
            .map_err(|_| "tasks run only in a trusted workspace".to_owned())?;
        self.plan_checked(name, adapter, config, workspace, configuration)?;
        self.plans
            .get_mut(name)
            .expect("accepted task plan")
            .formatter = formatter;
        Ok(())
    }
    pub(in crate::app) fn plan_checked(
        &mut self,
        name: &str,
        adapter: &AdapterContext,
        config: &Config,
        workspace: &Workspace,
        configuration: u64,
    ) -> Result<(), String> {
        if self.keys.contains_key(name)
            && self.statuses.get(name).is_some_and(|status| {
                status == "queued"
                    || status.starts_with("running:")
                    || status.starts_with("starting:")
            })
        {
            return Err(format!("{name} is already running or waiting to start."));
        }
        if self.closed || configuration == u64::MAX {
            return Err(format!(
                "Couldn't start {name}. Restart Dusty to try again."
            ));
        }
        if self.running.len() >= MAXIMUM_RUNNING {
            return Err("Too many tasks are running. Try again in a moment.".into());
        }
        let plan = task_plan(name, &config.tasks).ok_or("unknown task or dependency")?;
        self.keys.insert(
            name.into(),
            RunKey {
                epoch: Arc::new(()),
                workspace: workspace.version(),
                configuration,
            },
        );
        self.plans.insert(
            name.into(),
            Plan {
                remaining: plan
                    .into_iter()
                    .map(|name| {
                        let task = config.tasks[&name].clone();
                        (name, task)
                    })
                    .collect(),
                formatter: None,
                adapter: adapter.clone(),
                awaiting: false,
            },
        );
        self.adapters.insert(name.into(), adapter.clone());
        self.rows.insert(name.into(), VecDeque::new());
        self.output_dirty |= self.active_output() == Some(name);
        self.tests.remove(name);
        self.statuses.insert(name.into(), "queued".into());
        Ok(())
    }
    pub(in crate::app) fn last_adapter(&self, name: &str) -> Option<&AdapterContext> {
        self.adapters.get(name)
    }
    pub(in crate::app) fn step(
        &mut self,
        requested: &str,
        workspace: &Workspace,
        configuration: u64,
    ) -> Result<(TaskStep, ExecutionPreflightRequest), String> {
        let key = self
            .keys
            .get(requested)
            .filter(|key| {
                key.workspace == workspace.version() && key.configuration == configuration
            })
            .ok_or_else(|| {
                format!(
                    "The workspace or task changed before {requested} could start. Run it again."
                )
            })?;
        let plan = self
            .plans
            .get_mut(requested)
            .ok_or("This task is no longer queued. Run it again.")?;
        if self.closed || plan.awaiting {
            return Err(
                "This task can't start another step. Wait for it to finish or run it again.".into(),
            );
        }
        let (name, task) = plan
            .remaining
            .pop_front()
            .ok_or("No more steps are queued for this task.")?;
        plan.awaiting = true;
        let adapter = if name == requested {
            plan.adapter.clone()
        } else if let Some(matcher) = &task.matcher {
            AdapterContext::Linter {
                matcher: matcher.clone(),
                lint: false,
            }
        } else if let AdapterContext::Linter { matcher, .. } = &plan.adapter {
            AdapterContext::Linter {
                matcher: matcher.clone(),
                lint: false,
            }
        } else {
            AdapterContext::Plain
        };
        let root = workspace
            .roots()
            .iter()
            .find(|root| Some(root.id) == workspace.active_root())
            .ok_or("Open a workspace folder before running this task.")?;
        let cwd = task.cwd.clone().map_or_else(
            || root.identity.canonical_path.clone(),
            |p| {
                if p.is_absolute() {
                    p
                } else {
                    root.identity.canonical_path.join(p)
                }
            },
        );
        let request = ExecutionPreflightRequest {
            executable: task.executable.clone(),
            cwd,
            roots: workspace
                .roots()
                .iter()
                .map(|root| root.identity.canonical_path.clone())
                .collect(),
            root_revision: workspace.root_revision(),
        };
        Ok((
            TaskStep {
                requested: requested.into(),
                formatter: if name == requested {
                    plan.formatter.take()
                } else {
                    None
                },
                name,
                request: request.clone(),
                task,
                adapter,
                key: key.clone(),
            },
            request,
        ))
    }
    pub(in crate::app) fn preflight_count(&self) -> usize {
        self.preflights.len()
    }
    pub(in crate::app) fn take_preflight(
        &mut self,
        id: crate::process::PreflightId,
    ) -> Option<TaskStep> {
        self.preflights.remove(&id)
    }
    pub(in crate::app) fn queue_preflight(
        &mut self,
        step: TaskStep,
        mut lane: crate::app::workspace::ExecutionLane<'_>,
    ) -> Result<(), String> {
        let result = (|| {
            if self.closed
                || !lane.current(&step.key.workspace)
                || !self
                    .keys
                    .get(&step.requested)
                    .is_some_and(|key| Arc::ptr_eq(&key.epoch, &step.key.epoch))
            {
                return Err(format!(
                    "The workspace or task changed before {} could start. Run it again.",
                    step.name
                ));
            }
            if self.preflights.len() >= 256 || !lane.preflight_available()? {
                return Err("Too many tasks are waiting to start. Try again in a moment.".into());
            }
            lane.preflight(step.request.clone())
                .map_err(|error| error.to_string())
        })();
        match result {
            Ok(id) => {
                self.preflights.insert(id, step);
                Ok(())
            }
            Err(error) => {
                self.reject_step(&step);
                Err(error)
            }
        }
    }
    pub(in crate::app) fn reject_step(&mut self, step: &TaskStep) {
        if self
            .keys
            .get(&step.requested)
            .is_some_and(|key| Arc::ptr_eq(&key.epoch, &step.key.epoch))
        {
            self.keys.remove(&step.requested);
            self.plans.remove(&step.requested);
            self.statuses
                .insert(step.requested.clone(), "failed".into());
        }
    }
    pub(in crate::app) fn launch(
        &mut self,
        step: TaskStep,
        ready: crate::app::workspace::ExecutionReady,
        editor: &EditorState,
        workspace: &Workspace,
        configuration: u64,
    ) -> Result<Option<DiagnosticProducer>, String> {
        if !self.key_current(&step.requested, &step.key, workspace, configuration) {
            return Err(format!(
                "The workspace or task changed before {} could start. Run it again.",
                step.name
            ));
        }
        let name = step.requested.clone();
        let result = ready
            .into_execution_result(&step.request, workspace)
            .and_then(|result| self.launch_inner(step, result, editor, workspace, configuration));
        if result.is_err() {
            self.keys.remove(&name);
            self.plans.remove(&name);
            self.statuses.insert(name, "failed".into());
        }
        result
    }
    pub(in crate::app) fn launch_inner(
        &mut self,
        step: TaskStep,
        result: ExecutionPreflightResult,
        editor: &EditorState,
        workspace: &Workspace,
        configuration: u64,
    ) -> Result<Option<DiagnosticProducer>, String> {
        if !self.key_current(&step.requested, &step.key, workspace, configuration)
            || result.root_revision != workspace.root_revision()
        {
            return Err(format!(
                "The workspace or task changed before {} could start. Run it again.",
                step.name
            ));
        }
        if self.running.len() >= MAXIMUM_RUNNING {
            return Err("Too many tasks are running. Try again in a moment.".into());
        }
        let root = workspace
            .roots()
            .iter()
            .find(|root| root.identity.canonical_path == result.root)
            .ok_or_else(|| {
                format!(
                    "The workspace folder changed before {} could start. Run it again.",
                    step.name
                )
            })?;
        // Reservation lends the actual supervisor before snapshots or request serialization.
        let reservation = self.jobs.reserve().map_err(|e| e.to_string())?;
        let stdin = match &step.adapter {
            AdapterContext::Formatter { source } if step.name == step.requested => {
                Some(source.stdin(editor, MAXIMUM_STDIN_BYTES)?)
            }
            _ => None,
        };
        let diagnostic_source = if matches!(step.adapter, AdapterContext::Linter { .. }) {
            // Each dependency owns its findings independently of later steps in the plan.
            let diagnostic_name = if step.name == step.requested {
                step.requested.clone()
            } else {
                format!("{}:{}", step.requested, step.name)
            };
            Some(TaskDiagnosticRun::capture(
                &diagnostic_name,
                editor,
                workspace,
                configuration,
            )?)
        } else {
            None
        };
        let producer = diagnostic_source
            .as_ref()
            .map(|source| source.producer().clone());
        let cwd = result.cwd.clone();
        let request = JobRequest {
            program: result.executable,
            argv0: Some(step.request.executable.clone()),
            arguments: step.formatter.as_ref().map_or_else(
                || step.task.arguments.into_iter().map(Into::into).collect(),
                |formatter| formatter.arguments.clone(),
            ),
            cwd: result.cwd,
            // A task runs with what the user's shell gave Dusty, as a terminal does, and its own
            // settings win.
            environment: std::env::vars_os()
                .filter_map(|(key, value)| Some((key.into_string().ok()?, value)))
                .chain(
                    step.task
                        .environment
                        .into_iter()
                        .map(|(key, value)| (key, value.into())),
                )
                .chain(
                    step.formatter
                        .into_iter()
                        .flat_map(|formatter| formatter.environment),
                )
                .collect(),
            root_revision: result.root_revision,
            stdin,
            policy: JobPolicy {
                maximum_output_bytes: MAXIMUM_OUTPUT_BYTES,
                maximum_line_bytes: MAXIMUM_LINE_BYTES,
                maximum_stdin_bytes: MAXIMUM_STDIN_BYTES,
                timeout: Duration::from_millis(step.task.timeout_ms.unwrap_or(MAXIMUM_TIMEOUT_MS)),
            },
        };
        let id = reservation
            .submit_scoped(request, root.identity.clone())
            .map_err(|e| e.to_string())?;
        self.statuses
            .insert(step.requested.clone(), format!("starting:{}", step.name));
        self.running.insert(
            id,
            RunningTask {
                output: Vec::new(),
                cancelled: false,
                key: step.key,
                requested: step.requested,
                name: step.name,
                adapter: step.adapter,
                root: result.root,
                cwd,
                diagnostic_source,
            },
        );
        Ok(producer)
    }
    fn key_current(
        &self,
        name: &str,
        key: &RunKey,
        workspace: &Workspace,
        configuration: u64,
    ) -> bool {
        !self.closed
            && key.workspace == workspace.version()
            && key.configuration == configuration
            && self
                .keys
                .get(name)
                .is_some_and(|current| Arc::ptr_eq(&key.epoch, &current.epoch))
    }
    pub(in crate::app) fn current(
        &self,
        task: &RunningTask,
        workspace: &Workspace,
        configuration: u64,
    ) -> bool {
        self.key_current(&task.requested, &task.key, workspace, configuration)
    }
    pub(in crate::app) fn running_count(&self) -> usize {
        self.running.len()
    }
    pub(in crate::app) fn status_count(&self) -> usize {
        self.statuses.len()
    }
    pub(in crate::app) fn names(&self) -> impl Iterator<Item = &String> {
        self.statuses.keys()
    }
    pub(in crate::app) fn active_output(&self) -> Option<&str> {
        self.active_output.as_deref()
    }
    pub(in crate::app) fn select_output(&mut self, name: Option<&str>) {
        if self.active_output() != name {
            self.output_picker += 1;
            self.active_output = name.map(str::to_owned);
            self.output_dirty = false;
        }
    }
    pub(in crate::app) fn launch_pending(&self, name: &str) -> bool {
        self.plans.contains_key(name) || self.preflights.values().any(|step| step.requested == name)
    }
    pub(in crate::app) fn is_running(&self, name: &str) -> bool {
        self.launch_pending(name) || self.running.values().any(|task| task.requested == name)
    }
    pub(in crate::app) fn stop_formatter(&mut self, name: &str, buffer: BufferId) {
        if matches!(self.adapters.get(name), Some(AdapterContext::Formatter { source }) if source.buffer() == buffer)
        {
            // stop invalidates the run key as well as cancelling the process, so already
            // buffered results cannot apply after a formatting-save timeout.
            let _ = self.stop(name);
        }
    }
    pub(in crate::app) fn stop(
        &mut self,
        name: &str,
    ) -> Result<Option<DiagnosticProducer>, String> {
        let pending = self.launch_pending(name);
        let current = self.keys.get(name).cloned();
        let mut producer = current.as_ref().and_then(|key| self.linters.stop_run(key));
        let mut found = pending || producer.is_some();
        let running = current.as_ref().is_some_and(|key| {
            self.running.values().any(|task| {
                task.requested == name
                    && !task.cancelled
                    && Arc::ptr_eq(&key.epoch, &task.key.epoch)
            })
        });
        if !found && !running {
            return Err("task is not running".into());
        }
        if let Some(key) = &current {
            // Stop invalidates results, but not clipping that was already reported.
            self.events.extend(self.jobs.poll());
            let notice = self
                .events
                .iter()
                .filter_map(|event| {
                    let JobEvent::Output {
                        job,
                        stream,
                        truncated,
                        abandoned,
                        ..
                    } = event
                    else {
                        return None;
                    };
                    let task = self.running.get(job)?;
                    if task.requested == name && Arc::ptr_eq(&key.epoch, &task.key.epoch) {
                        CaptureNotice::from_event(*stream, *truncated && !*abandoned, *abandoned)
                    } else {
                        None
                    }
                })
                .reduce(CaptureNotice::merge);
            if let Some(notice) = notice {
                self.note_output_capture(name, notice);
            }
        }
        self.preflights.retain(|_, step| step.requested != name);
        self.keys.remove(name);
        self.plans.remove(name);
        let mut clipped = false;
        for (id, task) in &mut self.running {
            if task.requested == name {
                match self.jobs.cancel(*id) {
                    Ok(()) | Err(crate::process::JobError::Unknown(_)) => {}
                    Err(error) => return Err(error.to_string()),
                }
                found = true;
                task.cancelled = true;
                if current
                    .as_ref()
                    .is_some_and(|key| Arc::ptr_eq(&key.epoch, &task.key.epoch))
                {
                    clipped |= self.jobs.output_clipped(*id);
                    producer = task
                        .diagnostic_source
                        .as_ref()
                        .map(|source| source.producer().clone());
                }
            }
        }
        if clipped {
            self.note_output_capture(name, CaptureNotice::CLIPPED);
        }
        if found {
            self.statuses.insert(name.into(), "cancelled".into());
            Ok(producer)
        } else {
            Err("task is not running".into())
        }
    }
    pub(in crate::app) fn cancel_workspace_tasks(&mut self) {
        self.preflights.clear();
        self.linters
            .invalidate("task configuration or workspace changed");
        self.keys.clear();
        self.plans.clear();
        for (id, task) in &mut self.running {
            task.cancelled = true;
            let _ = self.jobs.cancel(*id);
        }
        self.rows.clear();
        self.tests.clear();
        self.statuses.clear();
        self.select_output(None);
    }
    pub(in crate::app) fn begin_shutdown(&mut self) {
        self.preflights.clear();
        self.closed = true;
        self.linters
            .invalidate("task configuration or workspace changed");
        self.keys.clear();
        self.plans.clear();
        for task in self.running.values_mut() {
            task.cancelled = true;
        }
        self.jobs.begin_shutdown();
    }
    pub(in crate::app) fn abandon(&mut self) -> usize {
        let count = self.running.len();
        self.jobs.abandon();
        self.running.clear();
        count
    }
    pub(in crate::app) fn next_update(
        &mut self,
        workspace: &Workspace,
        configuration: u64,
    ) -> Option<TaskUpdate> {
        if self.events.is_empty() {
            self.events.extend(self.jobs.poll());
        }
        while let Some(event) = self.events.pop_front() {
            match event {
                JobEvent::Started { job, root_revision } => {
                    if let Some(task) = self.running.get(&job).filter(|task| {
                        self.current(task, workspace, configuration)
                            && root_revision == workspace.root_revision()
                    }) {
                        self.output_dirty |=
                            self.active_output.as_deref() == Some(task.requested.as_str());
                        self.statuses
                            .insert(task.requested.clone(), format!("running:{}", task.name));
                    }
                }
                JobEvent::Output {
                    job,
                    stream,
                    bytes,
                    truncated,
                    abandoned,
                } => {
                    if !self
                        .running
                        .get(&job)
                        .is_some_and(|task| self.current(task, workspace, configuration))
                    {
                        continue;
                    }
                    let Some(task) = self.running.get_mut(&job) else {
                        continue;
                    };
                    let mut clipped = truncated && !abandoned;
                    let formatter_stderr = matches!(task.adapter, AdapterContext::Formatter { .. })
                        && stream == JobStream::Stderr;
                    let accepted = &bytes[..bytes
                        .len()
                        .min(self.maximum_output.saturating_sub(task.output.len()))];
                    clipped |= accepted.len() != bytes.len();
                    if !formatter_stderr {
                        task.output.extend_from_slice(accepted);
                        // Job output events contain complete records, including an unterminated
                        // last record on each stream. Keep those records separate for matchers.
                        if !matches!(task.adapter, AdapterContext::Formatter { .. })
                            && !accepted.is_empty()
                            && !accepted.ends_with(b"\n")
                        {
                            if task.output.len() < self.maximum_output {
                                task.output.push(b'\n');
                            } else {
                                clipped = true;
                            }
                        }
                    }
                    let rows = self.rows.entry(task.requested.clone()).or_default();
                    let before = self.output_sequence;
                    for line in String::from_utf8_lossy(accepted).lines().take(1024) {
                        self.output_sequence += 1;
                        let text = output::plain_line(line);
                        rows.push_back(TaskOutputRecord {
                            id: self.output_sequence,
                            source: output::source_location(&text, &task.cwd),
                            stream,
                            text,
                            truncated,
                            capture_notice: None,
                        });
                    }
                    trim_output_rows(rows);
                    self.output_dirty |= self.output_sequence != before
                        && self.active_output.as_deref() == Some(task.requested.as_str());
                    if let Some(notice) = CaptureNotice::from_event(stream, clipped, abandoned) {
                        let notice = self
                            .capture_notices
                            .get(&job)
                            .map_or(notice, |old| old.merge(notice));
                        if self.capture_notices.insert(job, notice) != Some(notice) {
                            let name = task.requested.clone();
                            self.note_output_capture(&name, notice);
                        }
                    }
                    return Some(TaskUpdate::Output);
                }
                JobEvent::Exited {
                    job,
                    code,
                    timed_out,
                } => {
                    let Some(task) = self.running.remove(&job) else {
                        continue;
                    };
                    let capture_notice = self.capture_notices.remove(&job);
                    let succeeded = !timed_out && code == Some(0);
                    if !self.current(&task, workspace, configuration) {
                        continue;
                    }
                    // A run with a failing test exits non-zero, and that is the run with results
                    // worth seeing.
                    if capture_notice.is_none() && !timed_out {
                        self.apply_test_result(&task);
                    }
                    let next = if succeeded {
                        self.plans.get_mut(&task.requested).is_some_and(|plan| {
                            plan.awaiting = false;
                            !plan.remaining.is_empty()
                        })
                    } else {
                        false
                    };
                    if !next {
                        self.plans.remove(&task.requested);
                    }
                    self.statuses.insert(
                        task.requested.clone(),
                        if next {
                            "queued"
                        } else if !timed_out
                            && (code == Some(0)
                                && matches!(task.adapter, AdapterContext::Formatter { .. })
                                || matches!(code, Some(0 | 1))
                                    && matches!(
                                        task.adapter,
                                        AdapterContext::Linter { lint: true, .. }
                                    ))
                        {
                            "process exited"
                        } else if succeeded {
                            "succeeded"
                        } else {
                            "failed"
                        }
                        .into(),
                    );
                    let status = if timed_out {
                        code.map_or_else(
                            || "timed out".into(),
                            |code| format!("timed out (exit {code})"),
                        )
                    } else {
                        code.map_or_else(
                            || "terminated by signal".into(),
                            |code| format!("exit {code}"),
                        )
                    };
                    self.append_output_status(
                        &task.requested,
                        format!("[{} · {status}]", task.name),
                    );
                    return Some(TaskUpdate::Finished {
                        task: Box::new(task),
                        code,
                        timed_out,
                        capture_notice,
                        next,
                    });
                }
                JobEvent::Failed { job, message } => {
                    let Some(task) = self.running.remove(&job) else {
                        continue;
                    };
                    let capture_notice = self.capture_notices.remove(&job);
                    if !self.current(&task, workspace, configuration) {
                        // Stopping a task can end its output early; that isn't a failure.
                        if task.cancelled {
                            continue;
                        }
                        return Some(TaskUpdate::Failed {
                            source: None,
                            message: format!("cancelled task {}: {message}", task.requested),
                        });
                    }
                    self.plans.remove(&task.requested);
                    self.statuses
                        .insert(task.requested.clone(), "failed".into());
                    self.append_output_status(
                        &task.requested,
                        format!("[{} · failed: {message}]", task.name),
                    );
                    let mut message = message;
                    if task.is_explicit_linter()
                        && let Some(notice) = capture_notice
                    {
                        message.push_str(". ");
                        message.push_str(&notice.lint_warning());
                    }
                    return Some(TaskUpdate::Failed {
                        source: task
                            .diagnostic_source
                            .map(|source| source.producer().clone()),
                        message,
                    });
                }
            }
        }
        None
    }
    pub(in crate::app) fn task_items(&self) -> Vec<PickerItem> {
        self.statuses
            .iter()
            .map(|(name, status)| PickerItem {
                badge: String::new(),
                kind: crate::workspace::PickerItemKind::Entry,
                id: PickerItemId(format!("task:{name}")),
                label: name.clone(),
                detail: status.clone(),
                source: String::new(),
                action: PickerAction::None,
            })
            .collect()
    }
    fn note_output_capture(&mut self, name: &str, notice: CaptureNotice) {
        self.output_dirty |= self.active_output() == Some(name);
        let rows = self.rows.entry(name.into()).or_default();
        if let Some(row) = rows.iter_mut().find(|row| row.capture_notice.is_some()) {
            let notice = row.capture_notice.map_or(notice, |old| old.merge(notice));
            row.text = notice.text();
            row.capture_notice = Some(notice);
        } else {
            self.output_sequence += 1;
            rows.push_back(TaskOutputRecord {
                id: self.output_sequence,
                source: None,
                stream: JobStream::Stdout,
                text: notice.text(),
                truncated: false,
                capture_notice: Some(notice),
            });
            trim_output_rows(rows);
        }
    }

    fn append_output_status(&mut self, name: &str, text: String) {
        self.output_dirty |= self.active_output() == Some(name);
        let rows = self.rows.entry(name.into()).or_default();
        self.output_sequence += 1;
        rows.push_back(TaskOutputRecord {
            id: self.output_sequence,
            source: None,
            stream: JobStream::Stdout,
            text,
            truncated: false,
            capture_notice: None,
        });
        trim_output_rows(rows);
    }
    pub(in crate::app) fn output_items(&self, name: &str) -> Vec<(PickerItem, PickerPayload)> {
        self.rows
            .get(name)
            .into_iter()
            .flatten()
            .map(|row| {
                (
                    PickerItem {
                        badge: String::new(),
                        kind: crate::workspace::PickerItemKind::Entry,
                        id: PickerItemId(format!("output:{name}:{}", row.id)),
                        label: row.text.clone(),
                        detail: format!(
                            "{:?}{}",
                            row.stream,
                            if row.truncated { " · truncated" } else { "" }
                        ),
                        source: String::new(),
                        action: PickerAction::None,
                    },
                    row.source.clone().map_or_else(
                        || PickerPayload::Notice {
                            title: name.to_owned(),
                            text: row.text.clone(),
                        },
                        PickerPayload::MatcherSource,
                    ),
                )
            })
            .collect()
    }
    pub(in crate::app) fn test_items(&self, name: &str) -> Vec<(PickerItem, TestKey)> {
        let Some(key) = self.keys.get(name) else {
            return Vec::new();
        };
        self.tests
            .get(name)
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(index, case)| {
                (
                    PickerItem {
                        badge: String::new(),
                        kind: crate::workspace::PickerItemKind::Entry,
                        id: PickerItemId(format!("test:{name}:{index}")),
                        label: case.name.clone(),
                        detail: format!("{} {}", case.status, case.duration),
                        source: case.message.clone(),
                        action: PickerAction::None,
                    },
                    TestKey {
                        name: name.into(),
                        run: key.epoch.clone(),
                        index,
                    },
                )
            })
            .collect()
    }
    /// Failed cases of the current runs that name a source line, for the Problems list.
    pub(in crate::app) fn failed_tests(&self) -> Vec<(PathBuf, usize, String, TestKey)> {
        let mut names = self.tests.keys().collect::<Vec<_>>();
        names.sort();
        let mut failed = Vec::new();
        for name in names {
            let Some(key) = self.keys.get(name) else {
                continue;
            };
            for (index, case) in self.tests[name].iter().enumerate() {
                let status = case.status.to_lowercase();
                let Some(source) = &case.source else {
                    continue;
                };
                if status.contains("fail") || status.contains("error") {
                    failed.push((
                        source.path.clone(),
                        source.line,
                        format!("{}: {}", case.name, case.message),
                        TestKey {
                            name: name.clone(),
                            run: key.epoch.clone(),
                            index,
                        },
                    ));
                }
            }
        }
        failed
    }
    pub(in crate::app) fn resolve_test(
        &self,
        key: &TestKey,
    ) -> Option<crate::app::picker::MatcherSource> {
        let current = self.keys.get(&key.name)?;
        if !Arc::ptr_eq(&current.epoch, &key.run) {
            return None;
        }
        self.tests.get(&key.name)?.get(key.index)?.source.clone()
    }
    pub(in crate::app) fn formatter_transaction(
        &self,
        task: &RunningTask,
        editor: &EditorState,
        workspace: &Workspace,
        configuration: u64,
        id: TransactionId,
    ) -> Result<Option<EditorTransaction>, String> {
        let AdapterContext::Formatter { source } = &task.adapter else {
            return Ok(None);
        };
        if !self.current(task, workspace, configuration) {
            return Err("formatter run is stale".into());
        }
        source.check(editor)?;
        let bytes = &task.output;
        let replacement = crate::editor::text::decode_utf8(bytes)
            .map_err(|_| "formatter output is not UTF-8")?
            .text;
        let text = &editor.buffers[source.buffer()].text;
        // Only what the formatter changed is replaced, so the cursor stays on the code it was on.
        let edits = crate::editor::text::diff::changed_spans(&text.to_string(), &replacement)
            .into_iter()
            .map(|(range, inserted)| {
                ByteRange::new(ByteOffset(range.start), ByteOffset(range.end))
                    .map(|range| TextEdit::new(range, inserted))
                    .map_err(|e| e.to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(
            EditorTransaction::new(id)
                .with_precondition(Precondition::BufferRevision {
                    buffer: source.buffer(),
                    revision: text.revision(),
                })
                .with_precondition(Precondition::BufferWritable(source.buffer()))
                .with_operation(EditorOperation::ApplyEdits {
                    buffer: source.buffer(),
                    edits: TextEditSet::new(text.revision(), edits),
                }),
        ))
    }
}
#[cfg(test)]
impl Tasks {
    pub(in crate::app) fn fixture_formatter_result(
        &mut self,
        name: &str,
        buffer: crate::editor::BufferId,
        output: &[u8],
        editor: &EditorState,
        workspace: &Workspace,
        configuration: u64,
    ) {
        let key = RunKey {
            epoch: Arc::new(()),
            workspace: workspace.version(),
            configuration,
        };
        self.keys.insert(name.into(), key.clone());
        self.adapters.insert(
            name.into(),
            AdapterContext::Formatter {
                source: FormatterSource::capture(editor, buffer).unwrap(),
            },
        );
        let job = JobId(self.running.len() as u64 + 1000);
        self.running.insert(
            job,
            RunningTask {
                output: output.into(),
                cancelled: false,
                key,
                diagnostic_source: None,
                requested: name.into(),
                name: name.into(),
                adapter: AdapterContext::Formatter {
                    source: FormatterSource::capture(editor, buffer).unwrap(),
                },
                root: editor.workspace_root.clone(),
                cwd: editor.workspace_root.clone(),
            },
        );
        self.events.push_back(JobEvent::Exited {
            job,
            code: Some(0),
            timed_out: false,
        });
    }
}

pub(in crate::app) mod commands;

use crate::app::App;
use crate::app::diagnostics::MAXIMUM_DIAGNOSTICS;
use crate::app::picker::PickerPayload;
use crate::app::search::SEARCH_MAXIMUM_FILE_BYTES;
use crate::tools::managed_formatter;
use crate::ui::PickerSurfaceKind;
use crate::workspace::DiagnosticOwner;
use std::time::Instant;

impl App {
    pub(in crate::app) fn rebuild_matcher_cache(&mut self) {
        self.tasks.configure(self.configuration.settings());
        self.refresh_problems_picker();
    }
}

impl App {
    pub(in crate::app) fn stop_task(&mut self, name: &str) {
        let stopped = self.tasks.stop(name);
        self.refresh_problems_picker();
        match stopped {
            Ok(source) => {
                if let Some(source) = source {
                    self.diagnostics.clear_source(&source);
                    self.sync_ui_diagnostics();
                }
                if self.tasks.active_output() == Some(name)
                    && self.search.picker_surface() == PickerSurfaceKind::Output
                {
                    self.show_output_picker(name);
                }
                self.notify_message(
                    self.message("task_stopped", &[("name", name.into())]),
                    false,
                );
            }
            Err(error) => self.show_error(error),
        }
    }
}

enum FormatterAdmissionError {
    NotFormatter,
    Missing,
}

impl App {
    fn resolve_task_formatter(
        &self,
        name: &str,
        buffer: BufferId,
    ) -> Result<Option<crate::tools::ManagedFormatter>, FormatterAdmissionError> {
        // A configured task takes precedence over a tool with the same name.
        if let Some(task) = self.configuration.settings().tasks.get(name) {
            if task.kind == crate::config::TaskKind::Formatter && task.stdin {
                return Ok(None);
            }
            return Err(FormatterAdmissionError::NotFormatter);
        }
        let path = self
            .state
            .buffers
            .get(buffer)
            .and_then(|buffer| buffer.path.as_deref())
            .unwrap_or_else(|| std::path::Path::new(""));
        managed_formatter(|tool| tool.id == name, path)
            .map(Some)
            .ok_or(FormatterAdmissionError::Missing)
    }

    fn formatter_admission_message(&self, name: &str, error: FormatterAdmissionError) -> String {
        match error {
            FormatterAdmissionError::NotFormatter => format!("{name:?} is not a formatter"),
            FormatterAdmissionError::Missing => {
                self.message("formatter_missing", &[("name", name.into())])
            }
        }
    }

    pub(in crate::app) fn capture_save_task_formatter(
        &self,
        name: &str,
        buffer: BufferId,
    ) -> Result<FormatterSource, String> {
        self.resolve_task_formatter(name, buffer)
            .map_err(|error| match error {
                FormatterAdmissionError::Missing => format!("No formatter named {name:?}"),
                other => self.formatter_admission_message(name, other),
            })?;
        FormatterSource::capture(&self.state, buffer)
    }

    pub(in crate::app) fn capture_task_formatter(
        &self,
        name: &str,
        buffer: BufferId,
    ) -> Result<FormatterSource, String> {
        self.resolve_task_formatter(name, buffer)
            .map_err(|error| self.formatter_admission_message(name, error))?;
        FormatterSource::capture(&self.state, buffer)
    }

    pub(in crate::app) fn start_task_plan(&mut self, name: &str, adapter: AdapterContext) {
        let managed = if let AdapterContext::Formatter { source } = &adapter {
            match self.resolve_task_formatter(name, source.buffer()) {
                Ok(tool) => tool,
                Err(error) => {
                    self.show_error(self.formatter_admission_message(name, error));
                    return;
                }
            }
        } else {
            None
        };
        let managed = managed.map(|tool| {
            let mut config = self.configuration.settings().clone();
            config.tasks.insert(
                name.into(),
                TaskConfig {
                    kind: crate::config::TaskKind::Formatter,
                    executable: tool.executable.clone(),
                    arguments: Vec::new(),
                    cwd: None,
                    environment: BTreeMap::new(),
                    dependencies: Vec::new(),
                    timeout_ms: Some(10_000),
                    stdin: true,
                    matcher: None,
                },
            );
            (config, tool)
        });
        match self.tasks.plan(
            name,
            &adapter,
            managed
                .as_ref()
                .map_or(self.configuration.settings(), |(config, _)| config),
            &self.workspace,
            self.configuration.binding_revision(),
            managed.as_ref().map(|(_, tool)| tool.clone()),
        ) {
            Ok(()) => {}
            Err(error) => {
                self.show_error(error);
                return;
            }
        };
        if let Ok(owner) = DiagnosticOwner::new(format!("task:{name}")) {
            self.diagnostics.clear_owner(&owner);
            self.sync_ui_diagnostics();
        } else {
            self.refresh_problems_picker();
        }
        self.start_task_step(name.into());
    }
}

impl App {
    fn start_task_step(&mut self, requested: String) {
        let (step, _) = match self.tasks.step(
            &requested,
            &self.workspace,
            self.configuration.binding_revision(),
        ) {
            Ok(value) => value,
            Err(error) => {
                self.show_error(error);
                return;
            }
        };
        if let Err(error) = self.tasks.queue_preflight(
            step,
            self.workspace
                .execution_lane(crate::app::workspace::DiscoveryKind::Language),
        ) {
            self.show_error(error);
        }
    }
}

impl App {
    fn apply_formatter_result(&mut self, task: &RunningTask) -> bool {
        let transaction = self.transaction_id();
        match self.tasks.formatter_transaction(
            task,
            &self.state,
            &self.workspace,
            self.configuration.binding_revision(),
            transaction,
        ) {
            Ok(Some(transaction)) => match self
                .state
                .prepare_transaction(&transaction)
                .map_err(|e| e.to_string())
                .and_then(|draft| self.commit_editor_draft(draft, None, false))
            {
                Ok(()) => {
                    self.notify_message(self.message("formatter_applied", &[]), false);
                    true
                }
                Err(error) => {
                    self.show_error(error);
                    false
                }
            },
            Ok(None) => false,
            Err(error) => {
                self.show_error(error);
                false
            }
        }
    }
}

impl App {
    pub(in crate::app) fn drain_linter_sources(&mut self) {
        self.tasks.invalidate_linter_sources(
            &self.state,
            &self.workspace,
            self.configuration.binding_revision(),
            &self.diagnostics,
        );
        for key in self.tasks.linter_cancellations() {
            if let Some(cancel) = self.documents.cancel_linter_read(&key) {
                self.tasks.linter_cancelled(cancel);
            }
        }
        for _ in 0..64 {
            let Some(loan) = self.tasks.linter_read(
                &self.state,
                &self.workspace,
                self.configuration.binding_revision_ref(),
                &self.diagnostics,
            ) else {
                break;
            };
            // Full capacity preserves the unread path for retry. Permanent failure discards
            // only this build; already-accepted reads stay owned until a proven terminal.
            if !matches!(self.documents.submit_linter_read(loan), Ok(true)) {
                break;
            }
        }
        while let Some(update) = self.tasks.next_linter_update(
            &self.state,
            &self.workspace,
            self.configuration.binding_revision(),
            &self.diagnostics,
        ) {
            match update {
                crate::app::tasks::LinterUpdate::Publish { producer, batches } => {
                    if let Err(error) =
                        self.diagnostics
                            .replace_source(&producer, batches, &self.state)
                    {
                        self.show_error(error);
                    }
                    self.sync_ui_diagnostics();
                }
                crate::app::tasks::LinterUpdate::Failed(error) => self.show_error(error),
            }
        }
    }
}

impl App {
    pub(in crate::app) fn show_task_picker(&mut self) {
        let items = self
            .tasks
            .task_items()
            .into_iter()
            .map(|item| {
                let payload = PickerPayload::TaskOutput(item.label.clone());
                (item, payload)
            })
            .collect();
        self.install_picker(self.message("picker_tasks_title", &[]), items);
    }
}

impl App {
    pub(in crate::app) fn show_output_picker(&mut self, name: &str) {
        if self.search.picker_surface() != PickerSurfaceKind::Output {
            self.tasks.select_output(None);
        }
        self.tasks.select_output(Some(name));
        self.tasks.output_dirty = false;
        let items = self.tasks.output_items(name);
        let title = self.message("picker_output_title", &[("name", name.into())]);
        let title = self
            .tasks
            .statuses
            .get(name)
            .map_or(title.clone(), |status| format!("{title} · {status}"));
        self.install_surface_picker_state(
            PickerSurfaceKind::Output,
            title,
            items,
            String::new(),
            true,
            crate::app::picker::PickerOrigin::Output(self.tasks.output_picker),
        );
        if let Some(notice) = self
            .tasks
            .rows
            .get(name)
            .and_then(|rows| rows.iter().find_map(|row| row.capture_notice))
        {
            self.search.add_output_footer(notice.text());
        }
        self.sync_picker_ui();
    }
}

impl App {
    pub(in crate::app) fn show_test_picker(&mut self, name: &str) {
        let items = self
            .tasks
            .test_items(name)
            .into_iter()
            .map(|(item, key)| (item, PickerPayload::TaskTest(key)))
            .collect();
        self.install_picker(
            self.message("picker_tests_title", &[("name", name.into())]),
            items,
        );
    }
}

impl App {
    pub(in crate::app) fn process_job_events(&mut self) {
        self.drain_job_events(Some(Instant::now() + std::time::Duration::from_millis(4)));
    }
}

impl App {
    pub(in crate::app) fn drain_job_events(&mut self, deadline: Option<Instant>) {
        for _ in 0..256 {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                break;
            }
            let Some(update) = self
                .tasks
                .next_update(&self.workspace, self.configuration.binding_revision())
            else {
                break;
            };
            match update {
                crate::app::tasks::TaskUpdate::Output => {}
                crate::app::tasks::TaskUpdate::Finished {
                    task,
                    code,
                    timed_out,
                    capture_notice,
                    next,
                } => {
                    if !self.tasks.current(
                        &task,
                        &self.workspace,
                        self.configuration.binding_revision(),
                    ) {
                        continue;
                    }
                    if matches!(task.adapter(), AdapterContext::Test { .. }) {
                        self.refresh_problems_picker();
                    }
                    let next_step = next.then(|| task.requested().clone());
                    let succeeded = !timed_out && code == Some(0);
                    let linter_ran =
                        !timed_out && task.is_explicit_linter() && matches!(code, Some(0 | 1));
                    let lint_warning = capture_notice
                        .filter(|_| task.is_explicit_linter())
                        .map(CaptureNotice::lint_warning);
                    if !next {
                        if let AdapterContext::Formatter { source } = task.adapter() {
                            let applied = if succeeded {
                                match capture_notice {
                                    Some(CaptureNotice::CLIPPED) => {
                                        self.show_error(self.message("formatter_truncated", &[]));
                                        false
                                    }
                                    Some(notice) => {
                                        self.show_error(notice.text());
                                        false
                                    }
                                    None => self.apply_formatter_result(&task),
                                }
                            } else {
                                false
                            };
                            // Whatever the formatter did, the save it was holding back goes on.
                            if self
                                .format_on_save
                                .get(&source.buffer())
                                .is_some_and(|pending| {
                                    pending.formatter.as_ref() == Some(task.requested())
                                })
                            {
                                if applied {
                                    self.note_save_formatter_ran(source.buffer());
                                }
                                self.finish_format_on_save(source.buffer());
                            }
                        }
                        if !linter_ran
                            && (!matches!(task.adapter(), AdapterContext::Formatter { .. })
                                || !succeeded)
                            && (!succeeded
                                || self.search.picker_surface() != PickerSurfaceKind::Output
                                || self.tasks.active_output() != Some(task.name().as_str()))
                        {
                            let name = task.name().clone();
                            let mut notice = if timed_out {
                                format!("Task {name} timed out")
                            } else {
                                match code {
                                    Some(0) => self.message("task_finished", &[("name", name)]),
                                    Some(code) => self.message(
                                        "task_exited",
                                        &[("name", name), ("code", code.to_string())],
                                    ),
                                    None => self.message("task_interrupted", &[("name", name)]),
                                }
                            };
                            if let Some(warning) = lint_warning.as_deref() {
                                if !notice.ends_with('.') {
                                    notice.push('.');
                                }
                                notice.push(' ');
                                notice.push_str(warning);
                            }
                            self.notify_message(notice, !succeeded);
                        }
                    }
                    // Interpret dependency output too, before advancing to the next step.
                    if capture_notice.is_none()
                        && !timed_out
                        && matches!(task.adapter(), AdapterContext::Linter { lint, .. } if linter_ran || !lint)
                        && let Err(error) = self.tasks.begin_linter(
                            *task,
                            &self.state,
                            &self.workspace,
                            self.configuration.binding_revision(),
                            &self.diagnostics,
                            (MAXIMUM_DIAGNOSTICS, SEARCH_MAXIMUM_FILE_BYTES as u64),
                        )
                    {
                        self.show_error(error);
                    }
                    if let Some(name) = next_step {
                        self.start_task_step(name);
                    }
                    if linter_ran && let Some(warning) = lint_warning {
                        self.notify_warning(warning);
                    }
                }
                crate::app::tasks::TaskUpdate::Failed { source, message } => {
                    if let Some(source) = source {
                        self.diagnostics.clear_source(&source);
                        self.sync_ui_diagnostics();
                    }
                    self.show_error(message);
                }
            }
        }
        if self.tasks.output_dirty
            && self.search.picker_surface() == PickerSurfaceKind::Output
            && let Some(name) = self.tasks.active_output().map(str::to_owned)
        {
            self.show_output_picker(&name);
        }
        self.drain_linter_sources();
    }
}

impl App {
    pub(in crate::app) fn project_operation_bar(&mut self) {
        let Some(status) = self.git.status() else {
            self.ui.operation_bar = None;
            return;
        };
        let state = match status.conflict_state.as_deref() {
            None => return,
            Some(Ok(state)) => state,
            Some(Err(error)) => {
                let error = error.clone();
                self.ui.operation_bar = Some(crate::ui::OperationBarState {
                    operation: "Git".into(),
                    phase: "operation state unavailable".into(),
                    blockers: Vec::new(),
                    actions: Vec::new(),
                    abort_binding: None,
                });
                self.show_error(error);
                return;
            }
        };
        self.ui.operation_bar =
            crate::git::GitOperationBar::of(state).map(|bar| crate::ui::OperationBarState {
                operation: bar.operation,
                phase: bar.phase,
                blockers: bar.blockers,
                // Skip is available through the Git screen, where it has a destructive-action confirmation.
                actions: bar
                    .actions
                    .iter()
                    .filter(|a| a.name() != "skip")
                    .map(|a| a.name().to_owned())
                    .collect(),
                abort_binding: self
                    .configuration
                    .keymaps()
                    .binding_for("editor.normal", "workspace.git.conflict.abort")
                    .map(crate::app::picker::palette::readable_keys),
            });
    }
}

#[cfg(test)]
pub(in crate::app) mod tests;
