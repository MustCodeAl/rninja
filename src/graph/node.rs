/// A node in the build graph
#[derive(Debug, Default, Clone)]
pub struct Node {
    /// The output path this node produces
    pub path: String,
    /// The expanded command to run
    pub command: Option<String>,
    /// Pre-computed hash of the command (for fast comparison in up-to-date checks)
    pub command_hash: u64,
    /// Human-readable description
    pub description: Option<String>,
    /// Dependencies (paths of other nodes)
    pub deps: Vec<String>,
    /// Trailing dependencies that affect scheduling but not freshness.
    pub order_only_count: usize,
    /// Rule name
    pub rule: String,
    /// Is this a phony target?
    pub is_phony: bool,
    /// Is this a source file (no build rule)?
    pub is_source: bool,
    /// Should we re-stat after running to check if output changed?
    pub restat: bool,
    /// Path to depfile for discovered dependencies
    pub depfile: String,
    /// Pool name for parallelism limiting
    pub pool: Option<String>,
    /// Is this a generator rule?
    pub generator: bool,
    /// Response file path
    pub rspfile: Option<String>,
    /// Response file content
    pub rspfile_content: Option<String>,
    /// Unique build edge identifier (`0` for source/synthetic nodes).
    pub edge_id: usize,
    /// All outputs produced by the same build edge (empty defaults to `[path]`).
    pub all_outputs: Vec<String>,
    /// Validation targets (after `|@`) that must also be built when this node is
    /// requested, without blocking this node or its consumers.
    pub validations: Vec<String>,
    /// Path to a Ninja 1.10 `dyndep` file supplying dynamic inputs, outputs, and `restat`.
    pub dyndep: Option<String>,
}

impl Node {
    pub fn dirty_check_deps(&self) -> &[String] {
        &self.deps[..self.deps.len() - self.order_only_count]
    }

    /// All output paths produced by this node's build edge.
    pub fn edge_outputs(&self) -> Vec<&str> {
        if self.all_outputs.is_empty() {
            vec![self.path.as_str()]
        } else {
            self.all_outputs.iter().map(String::as_str).collect()
        }
    }

    /// Check if this node needs to be rebuilt
    pub fn needs_rebuild(&self) -> bool {
        if self.is_phony {
            return true; // phony targets always "run"
        }

        if self.is_source {
            return false; // source files don't need building
        }

        if let Some(ref dd_path) = self.dyndep {
            match crate::parser::dyndep::parse_file(std::path::Path::new(dd_path)) {
                Ok(parsed) => {
                    let outputs = self.edge_outputs();
                    self.needs_rebuild_with_dyndep(parsed.binding_for_outputs(&outputs))
                }
                Err(err) => {
                    tracing::debug!(path = dd_path, error = %err, "dyndep file unavailable during rebuild check");
                    true
                }
            }
        } else {
            self.needs_rebuild_with_dyndep(None)
        }
    }

    /// Check if this node needs to be rebuilt, additionally considering any
    /// dynamic dependencies and outputs supplied by a parsed `dyndep` binding.
    pub fn needs_rebuild_with_dyndep(
        &self,
        binding: Option<&crate::parser::dyndep::DyndepBinding>,
    ) -> bool {
        if self.is_phony {
            return true; // phony targets always "run"
        }

        if self.is_source {
            return false; // source files don't need building
        }

        let extra_outputs: &[String] = match binding {
            Some(b) => b.extra_implicit_outputs.as_slice(),
            None => &[],
        };

        // All outputs (static and dynamic) must exist; compare against the oldest output mtime.
        let mut oldest_output_mtime: Option<std::time::SystemTime> = None;
        for out in self
            .edge_outputs()
            .into_iter()
            .chain(extra_outputs.iter().map(String::as_str))
        {
            let output_path = std::path::Path::new(out);
            let mtime = match output_path.metadata().and_then(|m| m.modified()) {
                Ok(t) => t,
                Err(_) => return true,
            };
            oldest_output_mtime = Some(match oldest_output_mtime {
                Some(prev) => prev.min(mtime),
                None => mtime,
            });
        }

        let Some(output_mtime) = oldest_output_mtime else {
            return true;
        };

        for dep in self.dirty_check_deps() {
            let dep_path = std::path::Path::new(dep);
            if let Ok(meta) = dep_path.metadata() {
                if let Ok(dep_mtime) = meta.modified() {
                    if dep_mtime > output_mtime {
                        return true;
                    }
                }
            }
        }

        if let Some(binding) = binding {
            for dep in &binding.extra_implicit_inputs {
                let dep_path = std::path::Path::new(dep);
                match dep_path.metadata().and_then(|m| m.modified()) {
                    Ok(dep_mtime) if dep_mtime > output_mtime => return true,
                    Err(_) => return true,
                    _ => {}
                }
            }
        }

        if !self.depfile.is_empty() {
            if let Ok(parsed) = crate::parser::depfile::parse(&self.depfile) {
                for dep in &parsed.deps {
                    let dep_path = std::path::Path::new(dep);
                    match dep_path.metadata().and_then(|m| m.modified()) {
                        Ok(dep_mtime) if dep_mtime > output_mtime => return true,
                        Err(_) => return true,
                        _ => {}
                    }
                }
            }
        }

        false
    }

    /// Get a display string for this node (description or command)
    pub fn display(&self) -> &str {
        self.description
            .as_deref()
            .or(self.command.as_deref())
            .unwrap_or(&self.path)
    }
}
