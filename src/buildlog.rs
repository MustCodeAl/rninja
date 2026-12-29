//! Build log for tracking output mtimes and enabling fast no-op detection
//!
//! This implements ninja's .ninja_log format for compatibility.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;
use tracing::{debug, warn};

/// Entry in the build log
#[derive(Debug, Clone)]
pub struct LogEntry {
    /// Start time of the build (ms since epoch, for ninja compat)
    pub start_time_ms: u64,
    /// End time of the build
    pub end_time_ms: u64,
    /// Mtime of the output after build (ns since epoch)
    pub mtime_ns: u64,
    /// Output path
    pub output: String,
    /// Hash of the command (for restat)
    pub command_hash: u64,
}

/// Build log for fast up-to-date checking
#[derive(Debug)]
pub struct BuildLog {
    path: PathBuf,
    entries: HashMap<String, LogEntry>,
    dirty: AtomicBool,
}

impl BuildLog {
    /// Open or create a build log
    pub fn open(dir: &Path) -> Self {
        let path = dir.join(".ninja_log");
        let mut log = Self {
            path,
            entries: HashMap::new(),
            dirty: AtomicBool::new(false),
        };
        log.load();
        log
    }

    /// Load entries from disk
    fn load(&mut self) {
        let file = match File::open(&self.path) {
            Ok(f) => f,
            Err(_) => return,
        };

        let reader = BufReader::new(file);
        let mut lines = reader.lines();

        // Check version header
        if let Some(Ok(header)) = lines.next() {
            if !header.starts_with("# ninja log v") {
                return; // Incompatible version
            }
        }

        for line in lines {
            let line = match line {
                Ok(l) => l,
                Err(_) => continue,
            };

            // Format: start_time end_time mtime_ns output command_hash
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() >= 5 {
                if let (Ok(start), Ok(end), Ok(mtime), Ok(hash)) = (
                    parts[0].parse::<u64>(),
                    parts[1].parse::<u64>(),
                    parts[2].parse::<u64>(),
                    parts[4].parse::<u64>(),
                ) {
                    let output = parts[3].to_string();
                    self.entries.insert(
                        output.clone(),
                        LogEntry {
                            start_time_ms: start,
                            end_time_ms: end,
                            mtime_ns: mtime,
                            output,
                            command_hash: hash,
                        },
                    );
                }
            }
        }
    }

    /// Record a build using the output's current on-disk mtime.
    pub fn record(&mut self, output: &str, command_hash: u64, start_ms: u64, end_ms: u64) {
        let mtime_ns = get_mtime_ns(Path::new(output)).unwrap_or(0);
        self.record_with_mtime(output, command_hash, start_ms, end_ms, mtime_ns);
    }

    /// Record a build with an explicit mtime (used by `restat = 1` edges so
    /// unchanged outputs do not re-trigger rebuilds on subsequent runs).
    pub fn record_with_mtime(
        &mut self,
        output: &str,
        command_hash: u64,
        start_ms: u64,
        end_ms: u64,
        mtime_ns: u64,
    ) {
        self.entries.insert(
            output.to_owned(),
            LogEntry {
                start_time_ms: start_ms,
                end_time_ms: end_ms,
                mtime_ns,
                output: output.to_owned(),
                command_hash,
            },
        );
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Get recorded mtime for an output
    pub fn get_mtime(&self, output: &str) -> Option<u64> {
        self.entries.get(output).map(|e| e.mtime_ns)
    }

    /// Get command hash for an output
    pub fn get_command_hash(&self, output: &str) -> Option<u64> {
        self.entries.get(output).map(|e| e.command_hash)
    }

    /// Save log to disk.
    ///
    /// # Errors
    ///
    /// Returns an [`std::io::Error`] if `.ninja_log` cannot be opened or written.
    pub fn save(&self) -> std::io::Result<()> {
        if !self.dirty.load(Ordering::Relaxed) {
            return Ok(());
        }

        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&self.path)?;

        writeln!(file, "# ninja log v5")?;

        for entry in self.entries.values() {
            writeln!(
                file,
                "{}\t{}\t{}\t{}\t{}",
                entry.start_time_ms,
                entry.end_time_ms,
                entry.mtime_ns,
                entry.output,
                entry.command_hash
            )?;
        }

        self.dirty.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// Get all output names in the log
    pub fn entries(&self) -> impl Iterator<Item = &String> {
        self.entries.keys()
    }

    /// Check if output needs rebuild based on log
    pub fn needs_rebuild(&self, output: &str, command_hash: u64) -> bool {
        match self.entries.get(output) {
            Some(entry) => {
                // Command changed?
                if entry.command_hash != command_hash {
                    return true;
                }

                // Check if file mtime matches log
                let current_mtime = get_mtime_ns(Path::new(output)).unwrap_or(0);
                if current_mtime == 0 {
                    return true; // File doesn't exist
                }

                // If mtime changed, needs rebuild
                current_mtime != entry.mtime_ns
            }
            None => true, // Not in log, needs build
        }
    }
}

impl Drop for BuildLog {
    fn drop(&mut self) {
        let _ = self.save();
    }
}

/// Mtime cache for avoiding repeated stat() calls
#[derive(Debug)]
pub struct MtimeCache {
    cache: HashMap<PathBuf, Option<u64>>,
}

impl MtimeCache {
    pub fn new() -> Self {
        Self {
            cache: HashMap::with_capacity(1024),
        }
    }

    /// Get mtime in nanoseconds, cached
    pub fn get(&mut self, path: &Path) -> Option<u64> {
        if let Some(&cached) = self.cache.get(path) {
            return cached;
        }

        let mtime = get_mtime_ns(path);
        self.cache.insert(path.to_path_buf(), mtime);
        mtime
    }

    /// Invalidate cache entry (after build)
    pub fn invalidate(&mut self, path: &Path) {
        self.cache.remove(path);
    }

    /// Pre-populate cache with multiple paths (sequential)
    pub fn prefetch(&mut self, paths: &[&Path]) {
        for path in paths {
            if !self.cache.contains_key(*path) {
                let mtime = get_mtime_ns(path);
                self.cache.insert(path.to_path_buf(), mtime);
            }
        }
    }

    /// Pre-populate cache with multiple paths in parallel using rayon
    pub fn prefetch_parallel(&mut self, paths: &[PathBuf]) {
        use rayon::prelude::*;

        // Filter paths we haven't cached yet
        let uncached: Vec<&PathBuf> = paths
            .iter()
            .filter(|p| !self.cache.contains_key(*p))
            .collect();

        if uncached.is_empty() {
            return;
        }

        // Stat files in parallel
        let results: Vec<(PathBuf, Option<u64>)> = uncached
            .par_iter()
            .map(|p| ((*p).clone(), get_mtime_ns(p)))
            .collect();

        // Insert results into cache
        for (path, mtime) in results {
            self.cache.insert(path, mtime);
        }
    }

    /// Insert a known mtime (used for batch operations)
    pub fn insert(&mut self, path: PathBuf, mtime: Option<u64>) {
        self.cache.insert(path, mtime);
    }
}

impl Default for MtimeCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Get file mtime in nanoseconds since epoch
pub fn get_mtime_ns(path: &Path) -> Option<u64> {
    let metadata = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => {
            debug!("Failed to get metadata for {}: {}", path.display(), e);
            return None;
        }
    };
    let mtime = match metadata.modified() {
        Ok(m) => m,
        Err(e) => {
            warn!("Failed to get mtime for {}: {}", path.display(), e);
            return None;
        }
    };
    let duration = match mtime.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d,
        Err(e) => {
            warn!("Failed to compute duration for {}: {}", path.display(), e);
            return None;
        }
    };
    Some(duration.as_nanos() as u64)
}

/// Hash a command string for log storage
pub fn hash_command(cmd: &str) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    cmd.hash(&mut hasher);
    hasher.finish()
}

/// Fast check if all targets are up-to-date (no tokio needed)
/// Uses parallel stat() for large builds, sequential for small ones.
pub fn quick_uptodate_check(
    graph: &crate::graph::Graph,
    targets: &[&str],
    log: &BuildLog,
    mtime_cache: &mut MtimeCache,
) -> bool {
    // Get all nodes we'd need to build (including reachable `|@` validation targets)
    let order = match graph.topo_order(targets) {
        Ok(o) => o,
        Err(_) => return false,
    };

    let mut seen_nodes: HashSet<&str> = HashSet::with_capacity(order.len());
    let mut work_queue: VecDeque<&crate::graph::Node> = VecDeque::with_capacity(order.len());
    let mut nodes_to_check: Vec<(&str, &crate::graph::Node)> = Vec::with_capacity(order.len());
    let mut dyndep_files: HashMap<String, crate::parser::dyndep::DyndepFile> = HashMap::new();
    let mut dyndep_extra_output_owners: HashMap<String, String> = HashMap::new();
    let mut node_bindings: HashMap<&str, crate::parser::dyndep::DyndepBinding> = HashMap::new();
    let mut total_paths = 0usize;

    for node in order {
        if seen_nodes.insert(node.path.as_str()) {
            work_queue.push_back(node);
        }
    }

    while let Some(node) = work_queue.pop_front() {
        if node.is_source || node.is_phony {
            continue;
        }

        if let Some(ref dd_path) = node.dyndep {
            if !dyndep_files.contains_key(dd_path) {
                match crate::parser::dyndep::parse_file(Path::new(dd_path)) {
                    Ok(parsed) => {
                        for (owner, binding) in &parsed.bindings {
                            for extra_out in &binding.extra_implicit_outputs {
                                dyndep_extra_output_owners
                                    .insert(extra_out.to_owned(), owner.to_owned());
                            }
                        }
                        dyndep_files.insert(dd_path.to_owned(), parsed);
                    }
                    Err(_) => return false,
                }
            }
            if let Some(parsed) = dyndep_files.get(dd_path) {
                let outputs = node.edge_outputs();
                if let Some(binding) = parsed.binding_for_outputs(&outputs) {
                    for extra_in in &binding.extra_implicit_inputs {
                        let target_to_visit: Option<&str> = if graph.get_node(extra_in).is_some() {
                            Some(extra_in.as_str())
                        } else {
                            dyndep_extra_output_owners
                                .get(extra_in)
                                .map(String::as_str)
                                .filter(|owner| graph.get_node(owner).is_some())
                        };
                        if let Some(target_name) = target_to_visit {
                            let sub_order = match graph.topo_order(&[target_name]) {
                                Ok(o) => o,
                                Err(_) => return false,
                            };
                            for sub_node in sub_order {
                                if seen_nodes.insert(sub_node.path.as_str()) {
                                    work_queue.push_back(sub_node);
                                }
                            }
                        }
                    }
                    total_paths +=
                        binding.extra_implicit_inputs.len() + binding.extra_implicit_outputs.len();
                    for out in outputs {
                        node_bindings.insert(out, binding.clone());
                    }
                }
            }
        }

        total_paths += node.edge_outputs().len() + node.dirty_check_deps().len();
        nodes_to_check.push((node.path.as_str(), node));
    }

    if !node_bindings.is_empty() && has_dynamic_cycle(graph, &nodes_to_check, &node_bindings) {
        return false;
    }

    // Use parallel stat() for large builds (> 2000 paths), sequential otherwise
    if total_paths > 2000 {
        quick_uptodate_check_parallel(&nodes_to_check, &node_bindings, log)
    } else {
        quick_uptodate_check_sequential(&nodes_to_check, &node_bindings, log, mtime_cache)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestatCheck {
    Disabled,
    Enabled,
}

fn effective_output_mtime(
    output: &str,
    disk_mtime: u64,
    restat: RestatCheck,
    command_hash: u64,
    log: &BuildLog,
) -> u64 {
    if restat == RestatCheck::Enabled && log.get_command_hash(output) == Some(command_hash) {
        if let Some(logged_mtime) = log.get_mtime(output) {
            return disk_mtime.max(logged_mtime);
        }
    }
    disk_mtime
}

fn has_dynamic_cycle<'a>(
    graph: &'a crate::graph::Graph,
    nodes: &[(&'a str, &'a crate::graph::Node)],
    node_bindings: &'a HashMap<&'a str, crate::parser::dyndep::DyndepBinding>,
) -> bool {
    fn visit<'a>(
        raw_path: &'a str,
        graph: &'a crate::graph::Graph,
        node_bindings: &'a HashMap<&'a str, crate::parser::dyndep::DyndepBinding>,
        dynamic_producers: &HashMap<&'a str, &'a str>,
        visited: &mut HashSet<&'a str>,
        in_stack: &mut HashSet<&'a str>,
    ) -> bool {
        let path = dynamic_producers.get(raw_path).copied().unwrap_or(raw_path);
        if visited.contains(path) {
            return false;
        }
        if !in_stack.insert(path) {
            return true;
        }
        if let Some(node) = graph.get_node(path) {
            for dep in &node.deps {
                if visit(
                    dep.as_str(),
                    graph,
                    node_bindings,
                    dynamic_producers,
                    visited,
                    in_stack,
                ) {
                    return true;
                }
            }
        }
        if let Some(binding) = node_bindings.get(path) {
            for dep in &binding.extra_implicit_inputs {
                if visit(
                    dep.as_str(),
                    graph,
                    node_bindings,
                    dynamic_producers,
                    visited,
                    in_stack,
                ) {
                    return true;
                }
            }
        }
        in_stack.remove(path);
        visited.insert(path);
        false
    }

    let mut dynamic_producers: HashMap<&'a str, &'a str> = HashMap::new();
    for (&owner, binding) in node_bindings {
        for extra_out in &binding.extra_implicit_outputs {
            dynamic_producers.insert(extra_out.as_str(), owner);
        }
    }

    let mut visited = HashSet::new();
    let mut in_stack = HashSet::new();
    for &(path, _) in nodes {
        if visit(
            path,
            graph,
            node_bindings,
            &dynamic_producers,
            &mut visited,
            &mut in_stack,
        ) {
            return true;
        }
    }
    false
}

/// Sequential up-to-date check for smaller builds
#[inline]
fn quick_uptodate_check_sequential(
    nodes_to_check: &[(&str, &crate::graph::Node)],
    node_bindings: &HashMap<&str, crate::parser::dyndep::DyndepBinding>,
    log: &BuildLog,
    mtime_cache: &mut MtimeCache,
) -> bool {
    for &(output, node) in nodes_to_check {
        let binding = node_bindings.get(output);
        let extra_outputs: &[String] = match binding {
            Some(b) => b.extra_implicit_outputs.as_slice(),
            None => &[],
        };

        let restat = if node.restat || binding.is_some_and(|b| b.restat) {
            RestatCheck::Enabled
        } else {
            RestatCheck::Disabled
        };

        // Check all outputs exist and find the oldest effective output mtime
        let mut oldest_output_mtime: Option<u64> = None;
        for out in node
            .edge_outputs()
            .into_iter()
            .chain(extra_outputs.iter().map(String::as_str))
        {
            let Some(disk_mtime) = mtime_cache.get(Path::new(out)) else {
                return false;
            };
            let mtime = effective_output_mtime(out, disk_mtime, restat, node.command_hash, log);
            oldest_output_mtime = Some(match oldest_output_mtime {
                Some(prev) => prev.min(mtime),
                None => mtime,
            });
        }
        let Some(output_mtime) = oldest_output_mtime else {
            return false;
        };

        // Check command hash hasn't changed across all edge outputs
        if node.command.is_some()
            && node
                .edge_outputs()
                .into_iter()
                .chain(extra_outputs.iter().map(String::as_str))
                .any(|out| {
                    log.get_command_hash(out)
                        .is_some_and(|logged| logged != node.command_hash)
                })
        {
            return false;
        }

        // Check all inputs are older than output
        for dep in node.dirty_check_deps() {
            let dep_path = Path::new(dep.as_str());
            if let Some(dep_mtime) = mtime_cache.get(dep_path) {
                if dep_mtime > output_mtime {
                    return false; // Input is newer than output
                }
            }
        }

        // Check dynamic implicit inputs from dyndep
        if let Some(binding) = binding {
            for dep in &binding.extra_implicit_inputs {
                match mtime_cache.get(Path::new(dep.as_str())) {
                    Some(dep_mtime) if dep_mtime > output_mtime => return false,
                    None => return false,
                    Some(_) => {}
                }
            }
        }

        // Check discovered header dependencies from kept depfile if present
        if !node.depfile.is_empty() {
            if let Ok(parsed) = crate::parser::depfile::parse(&node.depfile) {
                for dep in &parsed.deps {
                    match mtime_cache.get(Path::new(dep.as_str())) {
                        Some(dep_mtime) if dep_mtime > output_mtime => return false,
                        None => return false,
                        Some(_) => {}
                    }
                }
            }
        }
    }

    true
}

/// Parallel up-to-date check for large builds
fn quick_uptodate_check_parallel<'a>(
    nodes_to_check: &[(&'a str, &'a crate::graph::Node)],
    node_bindings: &'a HashMap<&'a str, crate::parser::dyndep::DyndepBinding>,
    log: &BuildLog,
) -> bool {
    use rayon::prelude::*;

    // Collect all unique paths we need to stat
    let mut all_paths: Vec<&'a str> = Vec::with_capacity(nodes_to_check.len() * 3);
    for &(output, node) in nodes_to_check {
        for out in node.edge_outputs() {
            all_paths.push(out);
        }
        for dep in node.dirty_check_deps() {
            all_paths.push(dep.as_str());
        }
        if let Some(binding) = node_bindings.get(output) {
            for out in &binding.extra_implicit_outputs {
                all_paths.push(out.as_str());
            }
            for dep in &binding.extra_implicit_inputs {
                all_paths.push(dep.as_str());
            }
        }
    }

    // Parallel stat() all paths at once
    let mtimes: HashMap<&'a str, Option<u64>> = all_paths
        .par_iter()
        .map(|&path| (path, get_mtime_ns(Path::new(path))))
        .collect();

    // Now check each node using cached mtimes
    for &(output, node) in nodes_to_check {
        let binding = node_bindings.get(output);
        let extra_outputs: &[String] = match binding {
            Some(b) => b.extra_implicit_outputs.as_slice(),
            None => &[],
        };

        let restat = if node.restat || binding.is_some_and(|b| b.restat) {
            RestatCheck::Enabled
        } else {
            RestatCheck::Disabled
        };

        // Check all outputs exist and find the oldest effective output mtime
        let mut oldest_output_mtime: Option<u64> = None;
        for out in node
            .edge_outputs()
            .into_iter()
            .chain(extra_outputs.iter().map(String::as_str))
        {
            let Some(disk_mtime) = mtimes.get(out).copied().flatten() else {
                return false;
            };
            let mtime = effective_output_mtime(out, disk_mtime, restat, node.command_hash, log);
            oldest_output_mtime = Some(match oldest_output_mtime {
                Some(prev) => prev.min(mtime),
                None => mtime,
            });
        }
        let Some(output_mtime) = oldest_output_mtime else {
            return false;
        };

        // Check command hash hasn't changed across all edge outputs
        if node.command.is_some()
            && node
                .edge_outputs()
                .into_iter()
                .chain(extra_outputs.iter().map(String::as_str))
                .any(|out| {
                    log.get_command_hash(out)
                        .is_some_and(|logged| logged != node.command_hash)
                })
        {
            return false;
        }

        // Check all inputs are older than output
        for dep in node.dirty_check_deps() {
            if let Some(dep_mtime) = mtimes.get(dep.as_str()).copied().flatten() {
                if dep_mtime > output_mtime {
                    return false;
                }
            }
        }

        // Check dynamic implicit inputs from dyndep
        if let Some(binding) = binding {
            for dep in &binding.extra_implicit_inputs {
                match mtimes.get(dep.as_str()).copied().flatten() {
                    Some(dep_mtime) if dep_mtime > output_mtime => return false,
                    None => return false,
                    Some(_) => {}
                }
            }
        }

        if !node.depfile.is_empty() {
            if let Ok(parsed) = crate::parser::depfile::parse(&node.depfile) {
                for dep in &parsed.deps {
                    match get_mtime_ns(Path::new(dep.as_str())) {
                        Some(dep_mtime) if dep_mtime > output_mtime => return false,
                        None => return false,
                        Some(_) => {}
                    }
                }
            }
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_mtime_cache() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("test.txt");
        fs::write(&file, "content").unwrap();

        let mut cache = MtimeCache::new();

        let mtime1 = cache.get(&file);
        assert!(mtime1.is_some());

        let mtime2 = cache.get(&file);
        assert_eq!(mtime1, mtime2);
    }

    #[test]
    fn test_build_log_roundtrip() {
        let dir = tempdir().unwrap();

        {
            let mut log = BuildLog::open(dir.path());
            log.record("output.o", 12345, 1000, 2000);
            log.save().unwrap();
        }

        {
            let log = BuildLog::open(dir.path());
            assert_eq!(log.get_command_hash("output.o"), Some(12345));
        }
    }

    #[test]
    fn test_hash_command() {
        let h1 = hash_command("gcc -c foo.c -o foo.o");
        let h2 = hash_command("gcc -c foo.c -o foo.o");
        let h3 = hash_command("gcc -c bar.c -o bar.o");

        assert_eq!(h1, h2);
        assert_ne!(h1, h3);
    }
}
