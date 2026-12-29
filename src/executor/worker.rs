//! Shared build execution state, terminal output helpers, and single-edge task runner.

use super::Config;

use super::plan::{EdgeKey, RestatPolicy};
use super::{depfile, runner};
use crate::error::ExecError;
use crate::output::{JsonEvent, OutputMode};
use crate::trace::BuildTrace;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::Semaphore;
use tracing::debug;

pub(super) fn write_stdout_line(line: &str) {
    let mut stdout = std::io::stdout().lock();
    if let Err(e) = writeln!(stdout, "{line}").and_then(|()| stdout.flush()) {
        debug!("Failed to write to stdout: {e}");
    }
}

pub(super) fn write_stderr_line(line: &str) {
    let mut stderr = std::io::stderr().lock();
    if let Err(e) = writeln!(stderr, "{line}") {
        debug!("Failed to write to stderr: {e}");
    }
}

pub(super) fn duration_to_u64_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

pub(super) fn duration_to_u64_us(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

/// Tracks the current state of a build node.
/// Whether a traced build target was served from cache or executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TraceCacheStatus {
    Hit,
    Miss,
}

#[derive(Debug, Clone, PartialEq, Eq, Copy)]
enum NodeState {
    Pending,
    Ready,
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// Error returned when an invalid state transition is attempted.
#[derive(Debug)]
struct InvalidTransition {
    from: NodeState,
    to: NodeState,
}

impl std::fmt::Display for InvalidTransition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "invalid node state transition: {:?} -> {:?}",
            self.from, self.to
        )
    }
}

impl NodeState {
    fn transition(self, new: NodeState) -> Result<NodeState, InvalidTransition> {
        match (self, new) {
            (NodeState::Pending, NodeState::Ready)
            | (NodeState::Pending, NodeState::Running)
            | (NodeState::Pending, NodeState::Completed)
            | (NodeState::Pending, NodeState::Cancelled) => Ok(new),
            (NodeState::Ready, NodeState::Running)
            | (NodeState::Ready, NodeState::Failed)
            | (NodeState::Ready, NodeState::Cancelled) => Ok(new),
            (NodeState::Running, NodeState::Completed)
            | (NodeState::Running, NodeState::Failed)
            | (NodeState::Running, NodeState::Cancelled) => Ok(new),
            (old, new) if old == new => Ok(new),
            (from, to) => Err(InvalidTransition { from, to }),
        }
    }
}

/// Shared state for parallel execution.
pub(super) struct BuildState {
    node_states: Mutex<HashMap<String, NodeState>>,
    fail_count: AtomicUsize,
    progress: AtomicUsize,
    total: AtomicUsize,
    pools: HashMap<String, Arc<Semaphore>>,
    job_semaphore: Arc<Semaphore>,
    console_semaphore: Arc<Semaphore>,
    cache_hits: AtomicUsize,
    cache_misses: AtomicUsize,
    output_mode: OutputMode,
    trace: Arc<BuildTrace>,
}

impl BuildState {
    pub(super) fn new(
        parallelism: usize,
        total: usize,
        pools: &HashMap<String, usize>,
        output_mode: OutputMode,
        trace: Arc<BuildTrace>,
    ) -> Self {
        let mut pool_sems = HashMap::new();
        for (name, depth) in pools {
            pool_sems.insert(name.clone(), Arc::new(Semaphore::new(*depth)));
        }

        Self {
            node_states: Mutex::new(HashMap::new()),
            fail_count: AtomicUsize::new(0),
            progress: AtomicUsize::new(0),
            total: AtomicUsize::new(total),
            pools: pool_sems,
            job_semaphore: Arc::new(Semaphore::new(parallelism.max(1))),
            console_semaphore: Arc::new(Semaphore::new(1)),
            cache_hits: AtomicUsize::new(0),
            cache_misses: AtomicUsize::new(0),
            output_mode,
            trace,
        }
    }

    fn apply_transition(&self, path: &str, new: NodeState) -> bool {
        let mut states = self.node_states.lock();
        let current = states.get(path).copied().unwrap_or(NodeState::Pending);
        match current.transition(new) {
            Ok(final_state) => {
                let newly_failed = final_state == NodeState::Failed && current != NodeState::Failed;
                states.insert(path.to_owned(), final_state);
                newly_failed
            }
            Err(e) => {
                tracing::warn!("State transition error for {path}: {e}");
                false
            }
        }
    }

    pub(super) fn mark_ready(&self, path: &str) {
        self.apply_transition(path, NodeState::Ready);
    }

    pub(super) fn mark_running(&self, path: &str) {
        self.apply_transition(path, NodeState::Running);
    }

    pub(super) fn mark_completed(&self, path: &str) {
        self.apply_transition(path, NodeState::Completed);
    }

    pub(super) fn mark_edge_failed(&self, outputs: &[String]) {
        let mut any_newly_failed = false;
        for out in outputs {
            if self.apply_transition(out, NodeState::Failed) {
                any_newly_failed = true;
            }
        }
        if any_newly_failed || outputs.is_empty() {
            self.fail_count.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub(super) fn mark_cancelled(&self, path: &str) {
        self.apply_transition(path, NodeState::Cancelled);
    }

    pub(super) fn fail_count(&self) -> usize {
        self.fail_count.load(Ordering::SeqCst)
    }

    pub(super) fn progress(&self) -> usize {
        self.progress.load(Ordering::SeqCst)
    }

    pub(super) fn total(&self) -> usize {
        self.total.load(Ordering::SeqCst)
    }

    pub(super) fn add_total(&self, delta: usize) {
        self.total.fetch_add(delta, Ordering::SeqCst);
    }

    pub(super) fn sub_total(&self, delta: usize) {
        let _ = self
            .total
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                Some(cur.saturating_sub(delta))
            });
    }

    pub(super) fn next_progress(&self) -> usize {
        self.progress.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub(super) fn get_pool_semaphore(&self, pool: Option<&str>) -> Arc<Semaphore> {
        match pool {
            Some("console") => Arc::clone(&self.console_semaphore),
            Some(name) => self
                .pools
                .get(name)
                .map(Arc::clone)
                .unwrap_or_else(|| Arc::clone(&self.job_semaphore)),
            None => Arc::clone(&self.job_semaphore),
        }
    }

    pub(super) fn record_cache_hit(&self) {
        self.cache_hits.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn record_cache_miss(&self) {
        self.cache_misses.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn cache_hits(&self) -> usize {
        self.cache_hits.load(Ordering::SeqCst)
    }

    pub(super) fn cache_misses(&self) -> usize {
        self.cache_misses.load(Ordering::SeqCst)
    }

    pub(super) fn output_mode(&self) -> OutputMode {
        self.output_mode
    }

    pub(super) fn allocate_tid(&self) -> u32 {
        self.trace.allocate_tid()
    }

    pub(super) fn trace_timestamp(&self) -> u64 {
        self.trace.timestamp()
    }

    pub(super) fn trace_complete(
        &self,
        target: &str,
        start_us: u64,
        duration_us: u64,
        tid: u32,
        command: Option<&str>,
        cache_status: TraceCacheStatus,
    ) {
        self.trace.complete_target(
            target,
            start_us,
            duration_us,
            tid,
            command,
            cache_status == TraceCacheStatus::Hit,
        );
    }
}

pub(super) struct TaskOutcome {
    pub(super) key: EdgeKey,
    pub(super) outputs: Vec<String>,
    pub(super) executed: bool,
    pub(super) cache_key: Option<String>,
    pub(super) command_hash: u64,
    pub(super) restat: RestatPolicy,
    pub(super) pre_mtimes: HashMap<String, Option<u64>>,
    pub(super) newest_input_mtime: u64,
    pub(super) start_ms: u64,
    pub(super) end_ms: u64,
}

pub(super) struct TaskFailure {
    pub(super) key: EdgeKey,
    pub(super) path: String,
    pub(super) error: ExecError,
}

pub(super) struct NodeExecParams<'a> {
    pub(super) path: &'a str,
    pub(super) outputs: &'a [String],
    pub(super) command: Option<&'a str>,
    pub(super) description: Option<&'a str>,
    pub(super) is_phony: bool,
    pub(super) depfile: &'a str,
    pub(super) rspfile: Option<&'a str>,
    pub(super) rspfile_content: Option<&'a str>,
    pub(super) idx: usize,
    pub(super) total: usize,
}

/// Execute a single build edge asynchronously.
///
/// Returns `Ok(true)` if the command ran or `Ok(false)` for phony / dry-run / empty-command edges.
pub(super) async fn execute_node_async(
    params: &NodeExecParams<'_>,
    config: &Config,
    state: &BuildState,
) -> Result<bool, ExecError> {
    if params.is_phony {
        return Ok(false);
    }

    let Some(command) = params.command else {
        return Ok(false);
    };

    state.record_cache_miss();

    match state.output_mode() {
        OutputMode::Human => {
            let desc = params.description.unwrap_or(command);
            if config.verbose {
                write_stdout_line(&format!("[{}/{}] {command}", params.idx, params.total));
            } else {
                write_stdout_line(&format!("[{}/{}] {desc}", params.idx, params.total));
            }
        }
        OutputMode::Json => {
            JsonEvent::TargetStarted {
                target: params.path,
                index: params.idx,
                total: params.total,
                command: config.verbose.then_some(command),
            }
            .emit();
        }
    }

    if config.dry_run {
        return Ok(false);
    }

    // Ensure parent directories exist for all outputs (static + dyndep extra outputs)
    for out in params.outputs {
        if let Some(parent) = Path::new(out).parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent).await?;
            }
        }
    }

    if let (Some(rsp), Some(content)) = (params.rspfile, params.rspfile_content) {
        if let Some(parent) = Path::new(rsp).parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent).await?;
            }
        }
        tokio::fs::write(rsp, content).await?;
    }

    let output = Command::from(runner::build_command(command))
        .output()
        .await?;

    if !output.stdout.is_empty() {
        if let Err(e) = std::io::stdout().write_all(&output.stdout) {
            debug!("Failed to write to stdout: {e}");
        }
    }
    if !output.stderr.is_empty() {
        if let Err(e) = std::io::stderr().write_all(&output.stderr) {
            debug!("Failed to write to stderr: {e}");
        }
    }

    if !params.depfile.is_empty() {
        if let Ok(content) = tokio::fs::read_to_string(params.depfile).await {
            if let Ok(deps) = depfile::parse_content(&content) {
                debug!("Parsed depfile {}: {:?}", params.depfile, deps);
            }
        }
    }

    if let Some(rsp) = params.rspfile {
        if let Err(e) = tokio::fs::remove_file(rsp).await {
            tracing::warn!("Failed to clean up response file {rsp}: {e}");
        }
    }

    if output.status.success() {
        if state.output_mode() == OutputMode::Json {
            JsonEvent::TargetFinished {
                target: params.path,
                index: params.idx,
                total: params.total,
                success: true,
                error: None,
            }
            .emit();
        }
        Ok(true)
    } else {
        let code = output.status.code().unwrap_or(-1);
        if state.output_mode() == OutputMode::Json {
            let error_msg = format!("exit code {code}");
            JsonEvent::TargetFinished {
                target: params.path,
                index: params.idx,
                total: params.total,
                success: false,
                error: Some(&error_msg),
            }
            .emit();
        }
        Err(ExecError::CommandFailed {
            command: command.to_owned(),
            code,
        })
    }
}
