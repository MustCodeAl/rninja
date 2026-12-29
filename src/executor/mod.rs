pub(crate) use crate::parser::depfile;
pub use crate::parser::dyndep;
mod plan;
mod runner;
#[cfg(test)]
mod tests;
mod worker;

use crate::buildlog::BuildLog;

use crate::buildlog::get_mtime_ns;
use crate::cache::{Cache, CacheConfig};
use crate::error::ExecError;
use crate::graph::Graph;
use crate::output::{JsonEvent, OutputMode};
use crate::trace::BuildTrace;
use plan::{BuildPlan, EdgeKey, RestatPolicy, RunMode};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info};
use worker::{BuildState, NodeExecParams, TaskFailure, TaskOutcome, TraceCacheStatus};

use worker::{
    duration_to_u64_ms, duration_to_u64_us, execute_node_async, write_stderr_line,
    write_stdout_line,
};

type EdgeHandle = tokio::task::JoinHandle<Result<TaskOutcome, TaskFailure>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeKind {
    Command,
    Phony,
}

/// Collect environment variables that commonly affect build outputs.
///
/// This whitelist covers the most common compiler and linker environment
/// variables. A full implementation may need to be configurable per-project.
fn collect_relevant_env_vars() -> Vec<(&'static str, String)> {
    const KEYS: [&str; 16] = [
        "CC",
        "CXX",
        "LD",
        "AR",
        "RANLIB",
        "STRIP",
        "CFLAGS",
        "CCFLAGS",
        "CXXFLAGS",
        "LDFLAGS",
        "CPPFLAGS",
        "RUSTFLAGS",
        "ZERO_AR_DATE",
        "MACOSX_DEPLOYMENT_TARGET",
        "SDKROOT",
        "PATH",
    ];
    KEYS.iter()
        .filter_map(|&k| std::env::var(k).ok().map(|v| (k, v)))
        .collect()
}

/// Executor configuration
#[derive(Debug, Clone)]
pub struct Config {
    /// Number of parallel jobs
    pub parallelism: usize,
    /// Dry run mode (don't execute commands)
    pub dry_run: bool,
    /// Verbose mode (print all commands)
    pub verbose: bool,
    /// Keep going after failures (0 = infinite)
    pub keep_going: usize,
    /// Explain why targets are rebuilt
    pub explain: bool,
    /// Show stats at end
    pub stats: bool,
    /// Cache configuration
    pub cache_config: CacheConfig,
    /// Output mode (human or JSON)
    pub output_mode: OutputMode,
    /// Trace output file (None = disabled)
    pub trace_file: Option<PathBuf>,
    /// Tokio runtime handle (None means create one per run)
    pub runtime: Option<tokio::runtime::Handle>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            parallelism: num_cpus::get(),
            dry_run: false,
            verbose: false,
            keep_going: 1,
            explain: false,
            stats: false,
            cache_config: CacheConfig::from_env(),
            output_mode: OutputMode::Human,
            trace_file: None,
            runtime: None,
        }
    }
}

/// Build statistics
#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub started: usize,
    pub finished: usize,
    pub failed: usize,
    pub skipped: usize,
    pub cache_hits: usize,
    pub cache_misses: usize,
    pub total_time: Duration,
}

impl Stats {
    pub fn print(&self, output_mode: OutputMode) {
        match output_mode {
            OutputMode::Human => {
                let mut stderr = std::io::stderr().lock();
                let _ = writeln!(stderr);
                let _ = writeln!(stderr, "build statistics:");
                let _ = writeln!(stderr, "    started: {} edges", self.started);
                let _ = writeln!(stderr, "   finished: {} edges", self.finished);
                let _ = writeln!(stderr, "     failed: {} edges", self.failed);
                let _ = writeln!(stderr, "    skipped: {} edges", self.skipped);
                if self.cache_hits > 0 || self.cache_misses > 0 {
                    let total = self.cache_hits + self.cache_misses;
                    let hit_rate = if total > 0 {
                        100.0 * self.cache_hits as f64 / total as f64
                    } else {
                        0.0
                    };
                    let _ = writeln!(
                        stderr,
                        "  cache hit: {} ({:.1}%)",
                        self.cache_hits, hit_rate
                    );
                    let _ = writeln!(stderr, " cache miss: {}", self.cache_misses);
                }
                let _ = writeln!(stderr, "       time: {:.3}s", self.total_time.as_secs_f64());
            }
            OutputMode::Json => {
                // JSON stats are included in BuildFinished event
            }
        }
    }
}

fn record_edge_in_log(
    log: &mut Option<&mut BuildLog>,
    outputs: &[String],
    command_hash: u64,
    restat: RestatPolicy,
    newest_input_mtime: u64,
    start_ms: u64,
    end_ms: u64,
) {
    let Some(build_log) = log.as_deref_mut() else {
        return;
    };
    for out in outputs {
        let disk_mtime = get_mtime_ns(Path::new(out)).unwrap_or(0);
        let log_mtime = if disk_mtime > 0 && restat == RestatPolicy::Restat {
            disk_mtime.max(newest_input_mtime)
        } else {
            disk_mtime
        };
        build_log.record_with_mtime(out, command_hash, start_ms, end_ms, log_mtime);
    }
}

fn save_build_log(log: Option<&BuildLog>) {
    if let Some(build_log) = log {
        if let Err(e) = build_log.save() {
            debug!("Failed to save .ninja_log: {e}");
        }
    }
}

/// The executor runs build commands respecting the dependency graph
pub struct Executor {
    config: Config,
    cache: Option<Cache>,
}

impl std::fmt::Debug for Executor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Executor")
            .field("config", &self.config)
            .field("cache_enabled", &self.cache.is_some())
            .finish()
    }
}

impl Executor {
    pub fn new(config: Config) -> Self {
        let cache = if config.cache_config.enabled {
            match Cache::open(config.cache_config.clone()) {
                Ok(c) => {
                    info!("Cache enabled at {}", c.cache_dir().display());
                    Some(c)
                }
                Err(e) => {
                    write_stderr_line(&format!("Warning: failed to open cache: {e}"));
                    None
                }
            }
        } else {
            None
        };

        Self { config, cache }
    }

    /// Run the build for given targets.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] if target discovery, `dyndep` loading, cycle detection,
    /// command spawning, or any build or validation edge fails.
    pub fn run(&self, graph: &Graph, targets: &[&str]) -> Result<Stats, ExecError> {
        self.run_with_log(graph, targets, None)
    }

    /// Run the build for given targets, checking and updating `.ninja_log` when supplied.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] if target discovery, `dyndep` loading, cycle detection,
    /// command spawning, or any build or validation edge fails.
    pub fn run_with_log(
        &self,
        graph: &Graph,
        targets: &[&str],
        log: Option<&mut BuildLog>,
    ) -> Result<Stats, ExecError> {
        if let Some(handle) = &self.config.runtime {
            self.run_with_runtime(handle, graph, targets, log)
        } else {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(self.config.parallelism.clamp(1, num_cpus::get().max(1)))
                .enable_all()
                .build()
                .map_err(ExecError::SpawnError)?;

            self.run_with_runtime(rt.handle(), graph, targets, log)
        }
    }

    fn handle_task_result(
        result: Result<Result<TaskOutcome, TaskFailure>, tokio::task::JoinError>,
        plan: &mut BuildPlan<'_>,
        cache: &Option<Cache>,
        log: &mut Option<&mut BuildLog>,
        run_mode: RunMode,
    ) {
        match result {
            Ok(Ok(outcome)) => {
                plan.mark_edge_done(
                    &outcome.key,
                    &outcome.outputs,
                    outcome.restat,
                    &outcome.pre_mtimes,
                    run_mode,
                );
                if outcome.executed {
                    if let (Some(c), Some(key)) = (cache, outcome.cache_key) {
                        let out_paths: Vec<&Path> = outcome.outputs.iter().map(Path::new).collect();
                        if let Err(e) = c.store(&key, &out_paths, "") {
                            debug!("Failed to cache {:?}: {}", outcome.outputs, e);
                        }
                    }
                    record_edge_in_log(
                        log,
                        &outcome.outputs,
                        outcome.command_hash,
                        outcome.restat,
                        outcome.newest_input_mtime,
                        outcome.start_ms,
                        outcome.end_ms,
                    );
                }
            }
            Ok(Err(failure)) => {
                plan.mark_edge_failed(&failure.key);
                write_stderr_line(&format!("FAILED: {}", failure.path));
                if let ExecError::CommandFailed { command, code } = &failure.error {
                    write_stderr_line(&format!("Command: {command}"));
                    write_stderr_line(&format!("Exit code: {code}"));
                }
            }
            Err(e) => {
                write_stderr_line(&format!("Task error: {e}"));
            }
        }
    }

    fn compute_cache_key(
        &self,
        command: Option<&str>,
        edge_kind: EdgeKind,
        deps: &[String],
        depfile: &str,
    ) -> Option<String> {
        let (Some(cache), Some(cmd)) = (&self.cache, command) else {
            return None;
        };
        if edge_kind == EdgeKind::Phony {
            return None;
        }
        let env_vars = collect_relevant_env_vars();
        let env_refs: Vec<(&str, &str)> = env_vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let mut owned_inputs: Vec<String> = deps.to_vec();
        if !depfile.is_empty() {
            if let Ok(parsed) = depfile::parse(depfile) {
                owned_inputs.extend(parsed.deps);
            }
        }
        let input_paths: Vec<&Path> = owned_inputs.iter().map(|d| Path::new(d.as_str())).collect();
        match cache.action_key(cmd, &input_paths, &env_refs) {
            Ok(key) => Some(key),
            Err(e) => {
                tracing::warn!("Failed to compute cache key: {e}");
                None
            }
        }
    }

    fn try_restore_cache(
        &self,
        cache_key: Option<&str>,
        path: &str,
        outputs: &[String],
        description: Option<&str>,
        command: Option<&str>,
        state: &BuildState,
    ) -> bool {
        let (Some(cache), Some(key)) = (&self.cache, cache_key) else {
            return false;
        };
        let Some(entry) = cache.lookup(key) else {
            return false;
        };
        match cache.restore(&entry) {
            Ok(true) => {
                state.record_cache_hit();
                for out in outputs {
                    state.mark_completed(out);
                }
                let idx = state.next_progress();
                let total = state.total();
                match state.output_mode() {
                    OutputMode::Human => {
                        let desc = description.unwrap_or("cached");
                        write_stdout_line(&format!("[{idx}/{total}] {desc} (cached)"));
                    }
                    OutputMode::Json => {
                        JsonEvent::CacheHit {
                            target: path,
                            index: idx,
                            total,
                        }
                        .emit();
                    }
                }
                let tid = state.allocate_tid();
                let trace_start = state.trace_timestamp();
                state.trace_complete(path, trace_start, 0, tid, command, TraceCacheStatus::Hit);
                true
            }
            Ok(false) => {
                debug!("Cache entry found but blob missing for {path}");
                false
            }
            Err(e) => {
                debug!("Cache restore failed for {path}: {e}");
                false
            }
        }
    }

    fn drain_handles(
        &self,
        rt_handle: &tokio::runtime::Handle,
        handles: Vec<EdgeHandle>,
        plan: &mut BuildPlan<'_>,
        log: &mut Option<&mut BuildLog>,
        run_mode: RunMode,
    ) {
        for handle in handles {
            let result = rt_handle.block_on(handle);
            Self::handle_task_result(result, plan, &self.cache, log, run_mode);
        }
    }

    fn spawn_edge_task(
        &self,
        rt_handle: &tokio::runtime::Handle,
        plan: &BuildPlan<'_>,
        key: &EdgeKey,
        start: Instant,
        state: &Arc<BuildState>,
        run_mode: RunMode,
    ) -> Option<EdgeHandle> {
        let entry = plan.entry(key)?;
        let key = key.clone();
        let node = entry.node;
        let path = node.path.clone();
        let outputs = entry.outputs.clone();
        let restat = entry.restat;
        let pre_mtimes = entry.snapshot_output_mtimes();
        let newest_input_mtime = entry.newest_input_mtime();
        let command_hash = node.command_hash;
        let command = node.command.clone();
        let description = node.description.clone();
        let is_phony = node.is_phony;
        let depfile = node.depfile.clone();
        let rspfile = node.rspfile.clone();
        let rspfile_content = node.rspfile_content.clone();
        let pool = node.pool.clone();
        let all_deps: Vec<String> = entry.all_deps().map(str::to_owned).collect();

        let edge_kind = if is_phony {
            EdgeKind::Phony
        } else {
            EdgeKind::Command
        };
        let cache_key = self.compute_cache_key(command.as_deref(), edge_kind, &all_deps, &depfile);

        if run_mode == RunMode::Execute
            && self.try_restore_cache(
                cache_key.as_deref(),
                &path,
                &outputs,
                description.as_deref(),
                command.as_deref(),
                state,
            )
        {
            return None;
        }
        for out in &outputs {
            state.mark_ready(out);
        }

        let state = Arc::clone(state);
        let config = self.config.clone();

        let handle = rt_handle.spawn(async move {
            let sem = state.get_pool_semaphore(pool.as_deref());
            let _permit = match sem.acquire().await {
                Ok(permit) => permit,
                Err(e) => {
                    tracing::error!("Failed to acquire semaphore: {e}");
                    state.mark_edge_failed(&outputs);
                    return Err(TaskFailure {
                        key,
                        path,
                        error: ExecError::SpawnError(std::io::Error::other(format!(
                            "semaphore error: {e}"
                        ))),
                    });
                }
            };

            for out in &outputs {
                state.mark_running(out);
            }

            let tid = state.allocate_tid();
            let trace_start = state.trace_timestamp();
            let start_ms = duration_to_u64_ms(start.elapsed());
            let exec_start = Instant::now();
            let idx = state.next_progress();
            let total = state.total();

            let params = NodeExecParams {
                path: &path,
                outputs: &outputs,
                command: command.as_deref(),
                description: description.as_deref(),
                is_phony,
                depfile: &depfile,
                rspfile: rspfile.as_deref(),
                rspfile_content: rspfile_content.as_deref(),
                idx,
                total,
            };
            let result = execute_node_async(&params, &config, &state).await;

            let duration_us = duration_to_u64_us(exec_start.elapsed());
            let end_ms = duration_to_u64_ms(start.elapsed());
            state.trace_complete(
                &path,
                trace_start,
                duration_us,
                tid,
                command.as_deref(),
                TraceCacheStatus::Miss,
            );

            match result {
                Ok(executed) => {
                    for out in &outputs {
                        state.mark_completed(out);
                    }
                    Ok(TaskOutcome {
                        key,
                        outputs,
                        executed,
                        cache_key,
                        command_hash,
                        restat,
                        pre_mtimes,
                        newest_input_mtime,
                        start_ms,
                        end_ms,
                    })
                }
                Err(error) => {
                    state.mark_edge_failed(&outputs);
                    Err(TaskFailure { key, path, error })
                }
            }
        });
        Some(handle)
    }

    fn run_with_runtime(
        &self,
        rt_handle: &tokio::runtime::Handle,
        graph: &Graph,
        targets: &[&str],
        mut log: Option<&mut BuildLog>,
    ) -> Result<Stats, ExecError> {
        let start = Instant::now();
        let run_mode = if self.config.dry_run {
            RunMode::DryRun
        } else {
            RunMode::Execute
        };

        let mut plan = BuildPlan::new(graph, targets)?;
        let initial = plan.resolve(log.as_deref(), run_mode)?;
        if self.config.explain {
            for line in plan.explain_unexplained(log.as_deref()) {
                write_stdout_line(&line);
            }
        }

        let initial_total = initial.newly_activated;
        if initial_total == 0 && !plan.has_deferred() {
            match self.config.output_mode {
                OutputMode::Human => write_stdout_line("ninja: no work to do."),
                OutputMode::Json => JsonEvent::NoWorkToDo.emit(),
            }
            return Ok(Stats {
                total_time: start.elapsed(),
                ..Default::default()
            });
        }

        let pools = graph.pool_depths();
        if self.config.output_mode == OutputMode::Json {
            JsonEvent::BuildStarted {
                total_targets: initial_total,
                parallelism: self.config.parallelism,
            }
            .emit();
        }

        let trace = Arc::new(BuildTrace::new(self.config.trace_file.is_some()));
        trace.add_metadata("process_name", "rninja");

        let state = Arc::new(BuildState::new(
            self.config.parallelism,
            initial_total,
            &pools,
            self.config.output_mode,
            Arc::clone(&trace),
        ));

        let mut handles: Vec<EdgeHandle> = Vec::new();
        let mut needs_resolve = false;

        while plan.has_pending() || plan.has_deferred() || !handles.is_empty() {
            let fail_count = state.fail_count();
            if self.config.keep_going > 0 && fail_count >= self.config.keep_going {
                for out in plan.cancel_all_pending() {
                    state.mark_cancelled(&out);
                }
                break;
            }

            if needs_resolve {
                let resolution = match plan.resolve(log.as_deref(), run_mode) {
                    Ok(res) => res,
                    Err(err) => {
                        self.drain_handles(rt_handle, handles, &mut plan, &mut log, run_mode);
                        save_build_log(log.as_deref());
                        return Err(err);
                    }
                };
                if resolution.newly_activated > 0 {
                    state.add_total(resolution.newly_activated);
                }
                if resolution.pruned_edges > 0 {
                    state.sub_total(resolution.pruned_edges);
                }
                if self.config.explain {
                    for line in plan.explain_unexplained(log.as_deref()) {
                        write_stdout_line(&line);
                    }
                }
                needs_resolve = false;
            }

            let batch = plan.take_ready_and_cancel_failed();
            for out in &batch.cancelled_outputs {
                state.mark_cancelled(out);
            }

            let mut progressed = !batch.cancelled_outputs.is_empty();

            for key in batch.ready_keys {
                progressed = true;
                let Some(restored_meta) = plan.entry(&key).map(|e| {
                    (
                        e.outputs.clone(),
                        e.snapshot_output_mtimes(),
                        e.node.command_hash,
                        e.restat,
                        e.newest_input_mtime(),
                    )
                }) else {
                    continue;
                };
                if let Some(handle) =
                    self.spawn_edge_task(rt_handle, &plan, &key, start, &state, run_mode)
                {
                    handles.push(handle);
                } else {
                    let (outputs, pre_mtimes, command_hash, restat, newest_input_mtime) =
                        restored_meta;
                    plan.mark_edge_done(
                        &key,
                        &outputs,
                        RestatPolicy::Standard,
                        &pre_mtimes,
                        run_mode,
                    );
                    let now_ms = duration_to_u64_ms(start.elapsed());
                    record_edge_in_log(
                        &mut log,
                        &outputs,
                        command_hash,
                        restat,
                        newest_input_mtime,
                        now_ms,
                        now_ms,
                    );
                    needs_resolve = true;
                }
            }

            if needs_resolve {
                continue;
            }

            if !progressed && handles.is_empty() && (plan.has_pending() || plan.has_deferred()) {
                return Err(plan.stall_error());
            }

            if !handles.is_empty() && (!plan.has_pending() || !progressed) {
                let (result, _idx, remaining) =
                    rt_handle.block_on(futures::future::select_all(handles));
                handles = remaining;
                Self::handle_task_result(result, &mut plan, &self.cache, &mut log, run_mode);
                needs_resolve = true;
            }
        }

        self.drain_handles(rt_handle, handles, &mut plan, &mut log, run_mode);
        save_build_log(log.as_deref());

        let fail_count = state.fail_count();
        let finish_count = state.progress();
        let final_total = state.total();
        let cache_hits = state.cache_hits();
        let cache_misses = state.cache_misses();

        let stats = Stats {
            started: finish_count,
            finished: finish_count.saturating_sub(fail_count),
            failed: fail_count,
            skipped: final_total.saturating_sub(finish_count),
            cache_hits,
            cache_misses,
            total_time: start.elapsed(),
        };

        if self.config.stats {
            stats.print(self.config.output_mode);
        }

        if self.config.output_mode == OutputMode::Json {
            JsonEvent::BuildFinished {
                success: fail_count == 0,
                targets_built: finish_count,
                targets_total: final_total,
                duration_ms: duration_to_u64_ms(stats.total_time),
                cache_hits: (cache_hits > 0).then_some(cache_hits),
                cache_misses: (cache_misses > 0).then_some(cache_misses),
            }
            .emit();
        }

        if let Some(ref trace_path) = self.config.trace_file {
            if let Err(e) = trace.write_to_file(trace_path) {
                write_stderr_line(&format!("Warning: failed to write trace file: {e}"));
            } else {
                info!("Trace written to {}", trace_path.display());
            }
        }

        if fail_count > 0 {
            Err(ExecError::BuildFailed(fail_count))
        } else {
            Ok(stats)
        }
    }
}
