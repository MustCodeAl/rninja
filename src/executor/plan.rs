//! Dynamic build planning, `dyndep` resolution, cycle checking, and `restat` pruning.

use crate::buildlog::BuildLog;

use crate::buildlog::get_mtime_ns;
use crate::error::{ExecError, GraphError};
use crate::executor::dyndep::{self, DyndepBinding, DyndepError, DyndepFile};
use crate::graph::{Graph, Node};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum EdgeKey {
    Id(usize),
    Path(String),
}

impl EdgeKey {
    pub(super) fn from_node(node: &Node) -> Self {
        if node.edge_id != 0 {
            Self::Id(node.edge_id)
        } else {
            Self::Path(node.path.to_owned())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RestatPolicy {
    Standard,
    Restat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RunMode {
    Execute,
    DryRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DyndepStatus {
    None,
    Pending,
    Loaded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DirtyReason {
    Direct,
    FromDeps,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DirtyState {
    Clean,
    Deferred,
    Dirty(DirtyReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EdgeRunState {
    Inactive,
    Pending,
    Running,
    Done,
    Failed,
    Cancelled,
}

pub(super) struct EdgeEntry<'a> {
    pub(super) node: &'a Node,
    pub(super) outputs: Vec<String>,
    pub(super) extra_inputs: Vec<String>,
    pub(super) restat: RestatPolicy,
    dyndep_status: DyndepStatus,
    pub(super) dirty: DirtyState,
    pub(super) run_state: EdgeRunState,
    explained: bool,
}

impl EdgeEntry<'_> {
    fn is_waiting(&self) -> bool {
        self.run_state == EdgeRunState::Pending
            || (self.run_state == EdgeRunState::Inactive && self.dirty == DirtyState::Deferred)
    }

    fn is_satisfied(&self) -> bool {
        self.run_state == EdgeRunState::Done
            || (self.run_state == EdgeRunState::Inactive && self.dirty == DirtyState::Clean)
    }

    pub(super) fn all_deps(&self) -> impl Iterator<Item = &str> {
        self.node
            .deps
            .iter()
            .chain(self.extra_inputs.iter())
            .map(String::as_str)
    }

    pub(super) fn dirty_check_deps(&self) -> impl Iterator<Item = &str> {
        self.node
            .dirty_check_deps()
            .iter()
            .chain(self.extra_inputs.iter())
            .map(String::as_str)
    }

    pub(super) fn newest_input_mtime(&self) -> u64 {
        let mut newest = 0u64;
        for dep in self.dirty_check_deps() {
            if let Some(t) = get_mtime_ns(Path::new(dep)) {
                newest = newest.max(t);
            }
        }
        if !self.node.depfile.is_empty() {
            if let Ok(parsed) = crate::executor::depfile::parse(&self.node.depfile) {
                for dep in &parsed.deps {
                    if let Some(t) = get_mtime_ns(Path::new(dep)) {
                        newest = newest.max(t);
                    }
                }
            }
        }
        newest
    }

    pub(super) fn snapshot_output_mtimes(&self) -> HashMap<String, Option<u64>> {
        self.outputs
            .iter()
            .map(|out| (out.to_owned(), get_mtime_ns(Path::new(out))))
            .collect()
    }

    fn explain_rebuild(&self, log: Option<&BuildLog>) -> Option<String> {
        if command_hash_changed(self, log) {
            return Some(format!(
                "ninja explain: command line changed for {}",
                self.node.path
            ));
        }
        let out_t = match oldest_effective_output_mtime(self, log) {
            Ok(t) => t,
            Err(missing) => return Some(format!("ninja explain: {missing} is missing")),
        };
        for dep in self.dirty_check_deps() {
            match get_mtime_ns(Path::new(dep)) {
                Some(dep_t) if dep_t > out_t => {
                    return Some(format!(
                        "ninja explain: {dep} is newer than {}",
                        self.node.path
                    ));
                }
                None if self.extra_inputs.iter().any(|e| e == dep) => {
                    return Some(format!("ninja explain: dyndep input {dep} is missing"));
                }
                _ => {}
            }
        }
        None
    }
}

pub(super) struct Resolution {
    pub(super) newly_activated: usize,
    pub(super) pruned_edges: usize,
}

pub(super) struct ReadyBatch {
    pub(super) ready_keys: Vec<EdgeKey>,
    pub(super) cancelled_outputs: Vec<String>,
}

pub(super) struct BuildPlan<'a> {
    graph: &'a Graph,
    edges: HashMap<EdgeKey, EdgeEntry<'a>>,
    edge_order: Vec<EdgeKey>,
    output_to_edge: HashMap<String, EdgeKey>,
    dyndep_cache: HashMap<String, DyndepFile>,
    dyndep_extra_output_owners: HashMap<String, String>,
    actually_rebuilt: HashSet<String>,
}

impl<'a> BuildPlan<'a> {
    pub(super) fn new(graph: &'a Graph, targets: &[&str]) -> Result<Self, ExecError> {
        let mut plan = Self {
            graph,
            edges: HashMap::new(),
            edge_order: Vec::new(),
            output_to_edge: HashMap::new(),
            dyndep_cache: HashMap::new(),
            dyndep_extra_output_owners: HashMap::new(),
            actually_rebuilt: HashSet::new(),
        };
        plan.discover_targets(targets)?;
        Ok(plan)
    }

    pub(super) fn entry(&self, key: &EdgeKey) -> Option<&EdgeEntry<'a>> {
        self.edges.get(key)
    }

    pub(super) fn has_pending(&self) -> bool {
        self.edges
            .values()
            .any(|e| e.run_state == EdgeRunState::Pending)
    }

    pub(super) fn has_deferred(&self) -> bool {
        self.edges
            .values()
            .any(|e| e.run_state == EdgeRunState::Inactive && e.dirty == DirtyState::Deferred)
    }

    pub(super) fn explain_unexplained(&mut self, log: Option<&BuildLog>) -> Vec<String> {
        let mut lines = Vec::new();
        for key in &self.edge_order {
            if let Some(entry) = self.edges.get_mut(key) {
                if entry.run_state == EdgeRunState::Pending
                    && entry.dirty == DirtyState::Dirty(DirtyReason::Direct)
                    && !entry.explained
                {
                    if let Some(msg) = entry.explain_rebuild(log) {
                        lines.push(msg);
                    }
                    entry.explained = true;
                }
            }
        }
        lines
    }

    pub(super) fn resolve(
        &mut self,
        log: Option<&BuildLog>,
        run_mode: RunMode,
    ) -> Result<Resolution, ExecError> {
        let mut pruned_edges = 0usize;

        loop {
            let dirty_changed = self.recompute_dirty_states(log);
            let newly_pruned = self.prune_clean_pending_edges();
            pruned_edges += newly_pruned;
            let loaded = self.load_ready_dyndeps(run_mode)?;
            if loaded {
                self.check_cycles()?;
            }
            if !dirty_changed && newly_pruned == 0 && !loaded {
                break;
            }
        }

        let mut newly_activated = 0usize;
        for key in &self.edge_order {
            if let Some(entry_mut) = self.edges.get_mut(key) {
                if entry_mut.run_state == EdgeRunState::Inactive
                    && matches!(entry_mut.dirty, DirtyState::Dirty(_))
                {
                    entry_mut.run_state = EdgeRunState::Pending;
                    newly_activated += 1;
                }
            }
        }

        Ok(Resolution {
            newly_activated,
            pruned_edges,
        })
    }

    fn recompute_dirty_states(&mut self, log: Option<&BuildLog>) -> bool {
        let mut any_changed = false;
        loop {
            let mut pass_changed = false;
            let len = self.edge_order.len();
            for idx in 0..len {
                let new_dirty = {
                    let Some(entry) = self.edges.get(&self.edge_order[idx]) else {
                        continue;
                    };
                    if !matches!(
                        entry.run_state,
                        EdgeRunState::Inactive | EdgeRunState::Pending
                    ) {
                        continue;
                    }
                    let computed = self.compute_dirty_state(entry, log);
                    if computed == entry.dirty {
                        continue;
                    }
                    computed
                };
                if let Some(entry_mut) = self.edges.get_mut(&self.edge_order[idx]) {
                    entry_mut.dirty = new_dirty;
                }
                pass_changed = true;
                any_changed = true;
            }
            if !pass_changed {
                break;
            }
        }
        any_changed
    }

    fn prune_clean_pending_edges(&mut self) -> usize {
        let mut pruned = 0usize;
        for key in &self.edge_order {
            if let Some(entry_mut) = self.edges.get_mut(key) {
                if entry_mut.run_state == EdgeRunState::Pending
                    && entry_mut.dirty == DirtyState::Clean
                {
                    entry_mut.run_state = EdgeRunState::Done;
                    pruned += 1;
                }
            }
        }
        pruned
    }

    fn load_ready_dyndeps(&mut self, run_mode: RunMode) -> Result<bool, ExecError> {
        let mut loaded_any = false;
        let initial_len = self.edge_order.len();
        for idx in 0..initial_len {
            let ready_dd: Option<(String, Vec<String>)> =
                match self.edges.get(&self.edge_order[idx]) {
                    Some(e) if e.dyndep_status == DyndepStatus::Pending => {
                        match e.node.dyndep.as_deref() {
                            Some(dd) if self.is_dyndep_ready(dd) => Some((
                                dd.to_owned(),
                                e.node
                                    .edge_outputs()
                                    .into_iter()
                                    .map(str::to_owned)
                                    .collect(),
                            )),
                            _ => None,
                        }
                    }
                    _ => None,
                };
            let Some((dd_path, static_outputs)) = ready_dd else {
                continue;
            };

            let static_refs: Vec<&str> = static_outputs.iter().map(String::as_str).collect();
            let binding = self.load_dyndep_binding(&dd_path, &static_refs, run_mode)?;
            let key = self.edge_order[idx].clone();
            if let Some(ref binding) = binding {
                for extra_out in &binding.extra_implicit_outputs {
                    let conflict_in_plan = self
                        .output_to_edge
                        .get(extra_out)
                        .is_some_and(|existing| existing != &key);
                    let conflict_in_graph = self
                        .graph
                        .get_node(extra_out)
                        .is_some_and(|node| !node.is_source && EdgeKey::from_node(node) != key);
                    if conflict_in_plan || conflict_in_graph {
                        return Err(ExecError::Dyndep(DyndepError::Syntax {
                            path: dd_path,
                            line: 0,
                            message: format!("multiple rules generate '{extra_out}'"),
                        }));
                    }
                }
            }

            let mut new_targets: Vec<String> = Vec::new();
            if let Some(entry_mut) = self.edges.get_mut(&key) {
                entry_mut.dyndep_status = DyndepStatus::Loaded;
                if let Some(binding) = binding {
                    if binding.restat {
                        entry_mut.restat = RestatPolicy::Restat;
                    }
                    for extra_out in binding.extra_implicit_outputs {
                        if !entry_mut.outputs.contains(&extra_out) {
                            entry_mut.outputs.push(extra_out.to_owned());
                        }
                        self.output_to_edge.insert(extra_out, key.clone());
                    }
                    for extra_in in binding.extra_implicit_inputs {
                        if !entry_mut.extra_inputs.contains(&extra_in) {
                            entry_mut.extra_inputs.push(extra_in.to_owned());
                        }
                        if !self.output_to_edge.contains_key(&extra_in) {
                            if self.graph.get_node(&extra_in).is_some() {
                                new_targets.push(extra_in);
                            } else if let Some(owner) =
                                self.dyndep_extra_output_owners.get(&extra_in)
                            {
                                if self.graph.get_node(owner).is_some()
                                    && !self.output_to_edge.contains_key(owner)
                                {
                                    new_targets.push(owner.to_owned());
                                }
                            }
                        }
                    }
                }
            }

            loaded_any = true;
            if !new_targets.is_empty() {
                let refs: Vec<&str> = new_targets.iter().map(String::as_str).collect();
                self.discover_targets(&refs)?;
                break;
            }
        }
        Ok(loaded_any)
    }

    pub(super) fn take_ready_and_cancel_failed(&mut self) -> ReadyBatch {
        let mut cancelled_outputs = Vec::new();
        loop {
            let mut cancelled_any = false;
            let len = self.edge_order.len();
            for idx in 0..len {
                let should_cancel = self
                    .edges
                    .get(&self.edge_order[idx])
                    .is_some_and(|e| e.is_waiting() && self.has_failed_dep(e));
                if should_cancel {
                    if let Some(entry_mut) = self.edges.get_mut(&self.edge_order[idx]) {
                        entry_mut.run_state = EdgeRunState::Cancelled;
                        cancelled_outputs.extend(entry_mut.outputs.iter().cloned());
                    }
                    cancelled_any = true;
                }
            }
            if !cancelled_any {
                break;
            }
        }

        let mut ready_keys = Vec::new();
        let len = self.edge_order.len();
        for idx in 0..len {
            let is_ready = self.edges.get(&self.edge_order[idx]).is_some_and(|e| {
                e.run_state == EdgeRunState::Pending
                    && e.dyndep_status != DyndepStatus::Pending
                    && self.blocking_dep(e).is_none()
            });
            if is_ready {
                let key = self.edge_order[idx].clone();
                if let Some(entry_mut) = self.edges.get_mut(&key) {
                    entry_mut.run_state = EdgeRunState::Running;
                }
                ready_keys.push(key);
            }
        }

        ReadyBatch {
            ready_keys,
            cancelled_outputs,
        }
    }

    pub(super) fn cancel_all_pending(&mut self) -> Vec<String> {
        let mut cancelled = Vec::new();
        for key in &self.edge_order {
            if let Some(entry_mut) = self.edges.get_mut(key) {
                if entry_mut.is_waiting() {
                    entry_mut.run_state = EdgeRunState::Cancelled;
                    cancelled.extend(entry_mut.outputs.iter().cloned());
                }
            }
        }
        cancelled
    }

    pub(super) fn mark_edge_done(
        &mut self,
        key: &EdgeKey,
        outputs: &[String],
        restat: RestatPolicy,
        pre_mtimes: &HashMap<String, Option<u64>>,
        run_mode: RunMode,
    ) {
        if let Some(entry) = self.edges.get_mut(key) {
            entry.run_state = EdgeRunState::Done;
        }
        for out in outputs {
            let unchanged = run_mode == RunMode::Execute
                && restat == RestatPolicy::Restat
                && pre_mtimes
                    .get(out)
                    .copied()
                    .flatten()
                    .is_some_and(|pre| get_mtime_ns(Path::new(out)) == Some(pre));
            if !unchanged {
                self.actually_rebuilt.insert(out.to_owned());
            }
        }
    }

    pub(super) fn mark_edge_failed(&mut self, key: &EdgeKey) {
        if let Some(entry) = self.edges.get_mut(key) {
            entry.run_state = EdgeRunState::Failed;
        }
    }

    pub(super) fn stall_error(&self) -> ExecError {
        const LIMIT: usize = 3;
        let stuck: Vec<&EdgeEntry<'_>> = self
            .edge_order
            .iter()
            .filter_map(|k| self.edges.get(k))
            .filter(|e| e.is_waiting())
            .collect();
        let mut blocked = stuck
            .iter()
            .take(LIMIT)
            .map(|entry| match self.blocking_dep(entry) {
                Some(dep) => format!("'{}' waiting for '{dep}'", entry.node.path),
                None => format!("'{}' pending", entry.node.path),
            })
            .collect::<Vec<_>>()
            .join(", ");
        if stuck.len() > LIMIT {
            let _ = write!(blocked, " ({} more)", stuck.len() - LIMIT);
        }
        ExecError::BuildStalled(blocked)
    }

    fn discover_targets(&mut self, targets: &[&str]) -> Result<(), ExecError> {
        let order = self.graph.topo_order(targets).map_err(map_graph_error)?;
        for node in order {
            if node.is_source {
                continue;
            }
            let key = EdgeKey::from_node(node);
            if self.edges.contains_key(&key) {
                continue;
            }
            let outputs: Vec<String> = node.edge_outputs().into_iter().map(str::to_owned).collect();
            for out in &outputs {
                self.output_to_edge.insert(out.to_owned(), key.clone());
            }
            let dyndep_status = if node.dyndep.is_some() {
                DyndepStatus::Pending
            } else {
                DyndepStatus::None
            };
            let restat = if node.restat {
                RestatPolicy::Restat
            } else {
                RestatPolicy::Standard
            };
            self.edges.insert(
                key.clone(),
                EdgeEntry {
                    node,
                    outputs,
                    extra_inputs: Vec::new(),
                    restat,
                    dyndep_status,
                    dirty: DirtyState::Deferred,
                    run_state: EdgeRunState::Inactive,
                    explained: false,
                },
            );
            self.edge_order.push(key);
        }
        Ok(())
    }

    fn is_dyndep_ready(&self, dd_path: &str) -> bool {
        self.output_to_edge
            .get(dd_path)
            .and_then(|key| self.edges.get(key))
            .is_none_or(EdgeEntry::is_satisfied)
    }

    fn load_dyndep_binding(
        &mut self,
        dd_path: &str,
        static_outputs: &[&str],
        run_mode: RunMode,
    ) -> Result<Option<DyndepBinding>, ExecError> {
        if !self.dyndep_cache.contains_key(dd_path) {
            if run_mode == RunMode::DryRun
                && self.output_to_edge.contains_key(dd_path)
                && !Path::new(dd_path).exists()
            {
                return Ok(None);
            }
            let parsed = dyndep::parse_file(Path::new(dd_path))?;
            for (owner, binding) in &parsed.bindings {
                for extra_out in &binding.extra_implicit_outputs {
                    self.dyndep_extra_output_owners
                        .insert(extra_out.to_owned(), owner.to_owned());
                }
            }
            self.dyndep_cache.insert(dd_path.to_owned(), parsed);
        }
        Ok(self
            .dyndep_cache
            .get(dd_path)
            .and_then(|file| file.binding_for_outputs(static_outputs))
            .cloned())
    }

    fn compute_dirty_state(&self, entry: &EdgeEntry<'_>, log: Option<&BuildLog>) -> DirtyState {
        if is_directly_dirty(entry, log) {
            return DirtyState::Dirty(DirtyReason::Direct);
        }

        let mut any_deferred = entry.dyndep_status == DyndepStatus::Pending;

        for dep in entry.dirty_check_deps() {
            let Some(producer_key) = self.output_to_edge.get(dep) else {
                continue;
            };
            let Some(producer) = self.edges.get(producer_key) else {
                continue;
            };
            match producer.run_state {
                EdgeRunState::Done => {
                    if self.actually_rebuilt.contains(dep) {
                        return DirtyState::Dirty(DirtyReason::FromDeps);
                    }
                }
                EdgeRunState::Pending | EdgeRunState::Running => {
                    return DirtyState::Dirty(DirtyReason::FromDeps);
                }
                EdgeRunState::Inactive => match producer.dirty {
                    DirtyState::Dirty(_) => return DirtyState::Dirty(DirtyReason::FromDeps),
                    DirtyState::Deferred => any_deferred = true,
                    DirtyState::Clean => {}
                },
                EdgeRunState::Failed | EdgeRunState::Cancelled => {
                    return DirtyState::Dirty(DirtyReason::FromDeps);
                }
            }
        }

        if any_deferred {
            DirtyState::Deferred
        } else {
            DirtyState::Clean
        }
    }

    fn has_failed_dep(&self, entry: &EdgeEntry<'_>) -> bool {
        entry.all_deps().any(|dep| {
            self.output_to_edge
                .get(dep)
                .and_then(|key| self.edges.get(key))
                .is_some_and(|p| {
                    matches!(p.run_state, EdgeRunState::Failed | EdgeRunState::Cancelled)
                })
        })
    }

    fn blocking_dep<'b>(&'b self, entry: &'b EdgeEntry<'_>) -> Option<&'b str> {
        entry.all_deps().find(|dep| {
            self.output_to_edge
                .get(*dep)
                .and_then(|key| self.edges.get(key))
                .is_some_and(|p| !p.is_satisfied())
        })
    }

    fn check_cycles(&self) -> Result<(), ExecError> {
        let mut visited: HashSet<&EdgeKey> = HashSet::with_capacity(self.edges.len());
        let mut in_stack: HashSet<&EdgeKey> = HashSet::new();

        for key in &self.edge_order {
            self.visit_cycle(key, &mut visited, &mut in_stack)?;
        }
        Ok(())
    }

    fn visit_cycle<'b>(
        &'b self,
        key: &'b EdgeKey,
        visited: &mut HashSet<&'b EdgeKey>,
        in_stack: &mut HashSet<&'b EdgeKey>,
    ) -> Result<(), ExecError> {
        if visited.contains(key) {
            return Ok(());
        }
        let Some(entry) = self.edges.get(key) else {
            return Ok(());
        };
        if !in_stack.insert(key) {
            return Err(ExecError::Cycle {
                target: entry.node.path.to_owned(),
            });
        }
        for dep in entry.all_deps() {
            if let Some(dep_key) = self.output_to_edge.get(dep) {
                self.visit_cycle(dep_key, visited, in_stack)?;
            }
        }
        in_stack.remove(key);
        visited.insert(key);
        Ok(())
    }
}

fn map_graph_error(err: GraphError) -> ExecError {
    match err {
        GraphError::Cycle { target } => ExecError::Cycle { target },
        _ => ExecError::SubcommandFailed,
    }
}

fn effective_restat_mtime(
    output: &str,
    disk_mtime: u64,
    restat: RestatPolicy,
    command_hash: u64,
    log: Option<&BuildLog>,
) -> u64 {
    if restat != RestatPolicy::Restat {
        return disk_mtime;
    }
    let Some(build_log) = log else {
        return disk_mtime;
    };
    if build_log.get_command_hash(output) == Some(command_hash) {
        if let Some(logged_mtime) = build_log.get_mtime(output) {
            return disk_mtime.max(logged_mtime);
        }
    }
    disk_mtime
}

fn command_hash_changed(entry: &EdgeEntry<'_>, log: Option<&BuildLog>) -> bool {
    let Some(build_log) = log.filter(|_| entry.node.command.is_some()) else {
        return false;
    };
    entry.outputs.iter().any(|out| {
        build_log
            .get_command_hash(out)
            .is_some_and(|logged| logged != entry.node.command_hash)
    })
}

fn oldest_effective_output_mtime<'b>(
    entry: &'b EdgeEntry<'_>,
    log: Option<&BuildLog>,
) -> Result<u64, &'b str> {
    let mut oldest: Option<u64> = None;
    for out in &entry.outputs {
        let Some(disk_mtime) = get_mtime_ns(Path::new(out)) else {
            return Err(out.as_str());
        };
        let effective =
            effective_restat_mtime(out, disk_mtime, entry.restat, entry.node.command_hash, log);
        oldest = Some(oldest.map_or(effective, |prev| prev.min(effective)));
    }
    oldest.ok_or(entry.node.path.as_str())
}

fn is_directly_dirty(entry: &EdgeEntry<'_>, log: Option<&BuildLog>) -> bool {
    let node = entry.node;
    if node.is_phony {
        return true;
    }
    if node.is_source {
        return false;
    }
    if command_hash_changed(entry, log) {
        return true;
    }
    let Ok(output_mtime) = oldest_effective_output_mtime(entry, log) else {
        return true;
    };
    if node
        .dirty_check_deps()
        .iter()
        .any(|dep| get_mtime_ns(Path::new(dep)).is_some_and(|t| t > output_mtime))
    {
        return true;
    }
    if entry
        .extra_inputs
        .iter()
        .any(|dep| get_mtime_ns(Path::new(dep)).is_none_or(|t| t > output_mtime))
    {
        return true;
    }
    if !node.depfile.is_empty() {
        if let Ok(parsed) = crate::executor::depfile::parse(&node.depfile) {
            if parsed
                .deps
                .iter()
                .any(|dep| get_mtime_ns(Path::new(dep)).is_none_or(|t| t > output_mtime))
            {
                return true;
            }
        }
    }
    false
}
