mod node;

pub use node::Node;

use crate::error::GraphError;
use crate::parser::{Build, Manifest, Rule};
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};

/// Hash a command string for quick comparison
#[inline]
fn hash_command(cmd: &str) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    let mut hasher = DefaultHasher::new();
    cmd.hash(&mut hasher);
    hasher.finish()
}

/// The items of `list` whose position plus `offset` is not in `positions`
fn without_positions(list: &[String], offset: usize, positions: &[usize]) -> Vec<String> {
    list.iter()
        .enumerate()
        .filter(|(i, _)| !positions.contains(&(offset + i)))
        .map(|(_, item)| item.to_owned())
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuoteMode {
    Raw,
    ShellQuoted,
}

/// The build graph - a DAG of nodes representing build targets
#[derive(Debug)]
pub struct Graph {
    /// All nodes indexed by output path
    nodes: HashMap<String, Node>,
    /// Pool depths for parallelism limiting
    pools: HashMap<String, usize>,
    /// Warnings raised while building the graph, for the caller to print
    warnings: Vec<String>,
}

/// What to do when two build edges produce the same output (`-w dupbuild=`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DupeEdgeAction {
    /// Stop with a "multiple rules generate" error (`dupbuild=err`, the default).
    #[default]
    Error,
    /// Warn and keep the first edge that produces the output (`dupbuild=warn`).
    Warn,
}

/// Options for building the graph, set by the `-w` flags.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GraphOptions {
    pub dupe_edge_action: DupeEdgeAction,
}

impl Graph {
    /// Build a graph from a parsed manifest with the default options.
    ///
    /// # Errors
    ///
    /// Returns [`GraphError`] on duplicate outputs, invalid bindings, missing
    /// `dyndep` inputs, or dependency cycles.
    pub fn from_manifest(manifest: &Manifest) -> Result<Self, GraphError> {
        Self::from_manifest_with_options(manifest, GraphOptions::default())
    }

    /// Build a graph from a parsed manifest.
    ///
    /// # Errors
    ///
    /// Returns [`GraphError`] on duplicate outputs (when
    /// [`DupeEdgeAction::Error`] is set), invalid bindings, missing `dyndep`
    /// inputs, or dependency cycles.
    pub fn from_manifest_with_options(
        manifest: &Manifest,
        options: GraphOptions,
    ) -> Result<Self, GraphError> {
        let mut graph = Self {
            nodes: HashMap::new(),
            pools: manifest
                .pools
                .iter()
                .map(|(k, v)| (k.to_owned(), v.depth))
                .collect(),
            warnings: Vec::new(),
        };

        // First pass: create nodes for all build outputs
        for (edge_idx, build) in manifest.builds.iter().enumerate() {
            let edge_id = edge_idx + 1;
            // Positions (in all_outputs() order) of outputs that an earlier
            // edge, or an earlier position in this edge, already produces.
            let mut seen = HashSet::new();
            let mut duplicates = Vec::new();
            for (index, output) in build.all_outputs().enumerate() {
                if graph.nodes.contains_key(output) || !seen.insert(output) {
                    if options.dupe_edge_action == DupeEdgeAction::Error {
                        return Err(GraphError::DuplicateOutput {
                            output: output.to_string(),
                        });
                    }
                    graph.warnings.push(format!(
                        "multiple rules generate {}. builds involving this target \
                         will not be correct; continuing anyway",
                        output
                    ));
                    duplicates.push(index);
                }
            }

            // With dupbuild=warn the first edge keeps the output. As in Ninja,
            // the output is dropped from this edge, so $out no longer names
            // it; an edge left with no outputs adds no nodes.
            let trimmed;
            let build = if duplicates.is_empty() {
                build
            } else {
                let explicit = build.outputs.len();
                trimmed = Build {
                    outputs: without_positions(&build.outputs, 0, &duplicates),
                    implicit_outputs: without_positions(
                        &build.implicit_outputs,
                        explicit,
                        &duplicates,
                    ),
                    ..build.clone()
                };
                &trimmed
            };

            let rule = manifest.rules.get(&build.rule);
            let expand = |s: Option<&String>, quoting: QuoteMode| {
                s.map(|s| expand_var(s, build, rule, &manifest.variables, quoting))
                    .transpose()
            };
            let command = expand(
                rule.and_then(|r| r.command.as_ref()),
                QuoteMode::ShellQuoted,
            )?;
            let description = expand(
                rule.and_then(|r| r.description.as_ref()),
                QuoteMode::ShellQuoted,
            )?;
            let depfile =
                expand(rule.and_then(|r| r.depfile.as_ref()), QuoteMode::Raw)?.unwrap_or_default();
            let rspfile = expand(rule.and_then(|r| r.rspfile.as_ref()), QuoteMode::Raw)?;
            let rspfile_content = expand(
                rule.and_then(|r| r.rspfile_content.as_ref()),
                QuoteMode::ShellQuoted,
            )?;
            let dyndep = if let Some(val) = build.variables.get("dyndep") {
                if val.is_empty() {
                    None
                } else {
                    Some(val.to_owned())
                }
            } else {
                expand(rule.and_then(|r| r.dyndep.as_ref()), QuoteMode::Raw)?
                    .filter(|s| !s.is_empty())
            };
            let restat = build.variables.get("restat").map_or_else(
                || rule.is_some_and(|r| r.restat),
                |v| matches!(v.trim(), "1" | "true"),
            );

            // Pre-compute command hash for fast up-to-date checking
            let command_hash = command.as_ref().map_or(0, |c| hash_command(c));

            let deps: Vec<String> = build.all_deps().map(str::to_string).collect();
            let all_outputs: Vec<String> = build.all_outputs().map(str::to_string).collect();
            if let Some(ref dd) = dyndep {
                if let Some(primary_output) = all_outputs.first() {
                    if !deps.iter().any(|dep| dep == dd) {
                        return Err(GraphError::DyndepNotAnInput {
                            dyndep: dd.to_owned(),
                            output: primary_output.to_owned(),
                        });
                    }
                }
            }

            if let Some((last, rest)) = all_outputs.split_last() {
                let last_key = last.to_owned();
                let rest_paths: Vec<String> = rest.to_vec();
                let base = Node {
                    path: last.to_owned(),
                    command,
                    command_hash,
                    description,
                    deps,
                    order_only_count: build.order_only_deps.len(),
                    rule: build.rule.to_owned(),
                    is_phony: build.rule == "phony",
                    is_source: false,
                    restat,
                    depfile,
                    pool: rule.and_then(|r| r.pool.as_deref().map(str::to_owned)),
                    generator: rule.is_some_and(|r| r.generator),
                    rspfile,
                    rspfile_content,
                    edge_id,
                    all_outputs,
                    validations: build.validations.to_vec(),
                    dyndep,
                };
                for output in rest_paths {
                    let mut node = base.clone();
                    node.path = output.to_owned();
                    graph.nodes.insert(output, node);
                }
                graph.nodes.insert(last_key, base);
            }
        }

        // Second pass: create implicit nodes for source files (files with no build rule)
        let mut source_files: Vec<String> = Vec::new();
        let mut seen_sources: HashSet<&str> = HashSet::new();
        for node in graph.nodes.values() {
            for dep in node.deps.iter().chain(node.validations.iter()) {
                if !graph.nodes.contains_key(dep) && seen_sources.insert(dep.as_str()) {
                    source_files.push(dep.to_owned());
                }
            }
        }

        for source in source_files {
            let key = source.to_owned();
            graph.nodes.insert(
                key,
                Node {
                    path: source,
                    is_source: true,
                    ..Default::default()
                },
            );
        }

        // Validate: check for cycles
        graph.check_cycles()?;

        Ok(graph)
    }

    /// Get a node by path
    pub fn get_node(&self, path: &str) -> Option<&Node> {
        self.nodes.get(path)
    }

    /// Warnings raised while building the graph, such as duplicate outputs
    /// under `-w dupbuild=warn`, in manifest order
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Get all nodes
    pub fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.nodes.values()
    }

    /// Get pool depths for parallelism limiting
    pub fn pool_depths(&self) -> HashMap<String, usize> {
        self.pools.clone()
    }

    /// Get nodes in topological order for given targets, including any `|@`
    /// validation targets reachable from them without adding blocking edges.
    ///
    /// # Errors
    ///
    /// Returns [`GraphError::UnknownTarget`] if any requested target is missing
    /// from the graph, or [`GraphError::Cycle`] if a dependency cycle exists.
    pub fn topo_order(&self, targets: &[&str]) -> Result<Vec<&Node>, GraphError> {
        let mut result = Vec::new();
        let mut visited: HashSet<&str> = HashSet::new();
        let mut in_stack: HashSet<&str> = HashSet::new();
        let mut validation_queue: VecDeque<&str> = VecDeque::new();

        for &target in targets {
            self.topo_visit(
                target,
                &mut visited,
                &mut in_stack,
                &mut result,
                &mut validation_queue,
            )?;
        }

        while let Some(validation) = validation_queue.pop_front() {
            self.topo_visit(
                validation,
                &mut visited,
                &mut in_stack,
                &mut result,
                &mut validation_queue,
            )?;
        }

        Ok(result)
    }

    /// Get topological order as paths (for compatibility).
    ///
    /// # Errors
    ///
    /// Returns [`GraphError::UnknownTarget`] or [`GraphError::Cycle`] from [`Self::topo_order`].
    pub fn topological_order(&self, targets: &[&str]) -> Result<Vec<String>, GraphError> {
        let nodes = self.topo_order(targets)?;
        Ok(nodes.iter().map(|n| n.path.to_owned()).collect())
    }

    /// Get all built outputs (non-source nodes)
    pub fn outputs(&self) -> Vec<&str> {
        self.nodes
            .values()
            .filter(|n| !n.is_source)
            .map(|n| n.path.as_str())
            .collect()
    }

    /// Find the shortest path between two nodes
    pub fn find_path(&self, from: &str, to: &str) -> Option<Vec<String>> {
        if from == to {
            return Some(vec![to.to_owned()]);
        }
        let start = self.nodes.get(from)?.path.as_str();
        let mut queue: VecDeque<&str> = VecDeque::new();
        let mut visited: HashSet<&str> = HashSet::new();
        let mut parent: HashMap<&str, &str> = HashMap::new();

        queue.push_back(start);
        visited.insert(start);

        while let Some(current) = queue.pop_front() {
            if current == to {
                let mut path = vec![current.to_owned()];
                let mut cursor = current;
                while let Some(&p) = parent.get(cursor) {
                    path.push(p.to_owned());
                    cursor = p;
                }
                path.reverse();
                return Some(path);
            }

            if let Some(n) = self.nodes.get(current) {
                for dep in &n.deps {
                    let dep_str = dep.as_str();
                    if visited.insert(dep_str) {
                        parent.insert(dep_str, current);
                        queue.push_back(dep_str);
                    }
                }
            }
        }

        None
    }

    /// Generate GraphViz DOT format for targets
    pub fn to_dot(&self, targets: &[&str]) -> String {
        let mut lines = vec![
            "digraph ninja {".to_string(),
            "  rankdir=BT;".to_string(),
            "  node [shape=box];".to_string(),
        ];

        // Collect all nodes reachable from targets
        let mut to_visit: Vec<&str> = targets.to_vec();
        let mut visited = HashSet::new();

        while let Some(path) = to_visit.pop() {
            if visited.contains(path) {
                continue;
            }
            visited.insert(path.to_string());

            if let Some(node) = self.nodes.get(path) {
                let node_id = escape_dot_id(path);
                let shape = if node.is_source { "ellipse" } else { "box" };
                lines.push(format!(
                    "  {} [shape={}, label=\"{}\"];",
                    node_id,
                    shape,
                    escape_dot_label(path)
                ));

                for dep in &node.deps {
                    let dep_id = escape_dot_id(dep);
                    lines.push(format!("  {} -> {};", dep_id, node_id));
                    to_visit.push(dep);
                }
            }
        }

        lines.push("}".to_string());
        lines.join("\n")
    }

    /// Get inputs for a target
    pub fn inputs_for(&self, target: &str) -> Option<&Vec<String>> {
        self.nodes.get(target).map(|n| &n.deps)
    }

    /// Get all outputs that depend on a given target
    pub fn outputs_for(&self, target: &str) -> Vec<&str> {
        self.nodes
            .values()
            .filter(|n| n.deps.contains(&target.to_string()))
            .map(|n| n.path.as_str())
            .collect()
    }

    fn topo_visit<'a>(
        &'a self,
        target: &str,
        visited: &mut HashSet<&'a str>,
        in_stack: &mut HashSet<&'a str>,
        result: &mut Vec<&'a Node>,
        validation_queue: &mut VecDeque<&'a str>,
    ) -> Result<(), GraphError> {
        if visited.contains(target) {
            return Ok(());
        }

        if in_stack.contains(target) {
            return Err(GraphError::Cycle {
                target: target.to_owned(),
            });
        }

        let node = self
            .nodes
            .get(target)
            .ok_or_else(|| GraphError::UnknownTarget {
                target: target.to_owned(),
            })?;

        let path = node.path.as_str();
        in_stack.insert(path);

        for dep in &node.deps {
            self.topo_visit(dep.as_str(), visited, in_stack, result, validation_queue)?;
        }

        in_stack.remove(path);
        visited.insert(path);
        result.push(node);

        for validation in &node.validations {
            if !visited.contains(validation.as_str()) {
                validation_queue.push_back(validation.as_str());
            }
        }

        Ok(())
    }

    fn check_cycles(&self) -> Result<(), GraphError> {
        let mut visited: HashSet<&str> = HashSet::new();
        let mut in_stack: HashSet<&str> = HashSet::new();

        for path in self.nodes.keys() {
            self.check_cycles_visit(path.as_str(), &mut visited, &mut in_stack)?;
        }

        Ok(())
    }

    fn check_cycles_visit<'a>(
        &'a self,
        path: &'a str,
        visited: &mut HashSet<&'a str>,
        in_stack: &mut HashSet<&'a str>,
    ) -> Result<(), GraphError> {
        if visited.contains(path) {
            return Ok(());
        }

        if in_stack.contains(path) {
            return Err(GraphError::Cycle {
                target: path.to_owned(),
            });
        }

        in_stack.insert(path);

        if let Some(node) = self.nodes.get(path) {
            for dep in &node.deps {
                self.check_cycles_visit(dep.as_str(), visited, in_stack)?;
            }
        }

        in_stack.remove(path);
        visited.insert(path);

        Ok(())
    }
}

/// Evaluate rule bindings once. An unbound name contributes no text.
fn expand_var(
    s: &str,
    build: &Build,
    rule: Option<&Rule>,
    globals: &HashMap<String, String>,
    quoting: QuoteMode,
) -> Result<String, GraphError> {
    crate::parser::expand(s, |key, result| {
        let paths = match key {
            "in" | "in_newline" => &build.inputs[..],
            "out" => &build.outputs[..],
            "first_input" => &build.inputs[..build.inputs.len().min(1)],
            "first_output" => &build.outputs[..build.outputs.len().min(1)],
            _ => {
                if let Some(value) = build
                    .variables
                    .get(key)
                    .or_else(|| rule.and_then(|r| r.variables.get(key)))
                    .or_else(|| globals.get(key))
                {
                    result.push_str(value);
                }
                return;
            }
        };
        for (index, path) in paths.iter().enumerate() {
            if index > 0 {
                result.push(if key == "in_newline" { '\n' } else { ' ' });
            }
            if quoting == QuoteMode::ShellQuoted {
                append_quoted_path(result, path);
            } else {
                result.push_str(path);
            }
        }
    })
    .map_err(GraphError::InvalidBinding)
}

#[cfg(windows)]
fn append_quoted_path(out: &mut String, path: &str) {
    if !path.contains([' ', '"']) {
        out.push_str(path);
        return;
    }
    out.push('"');
    let mut backslashes = 0;
    for ch in path.chars() {
        // Double backslashes before a quote, including the closing quote.
        if ch == '"' {
            out.extend(std::iter::repeat_n('\\', backslashes + 1));
        }
        backslashes = if ch == '\\' { backslashes + 1 } else { 0 };
        out.push(ch);
    }
    out.extend(std::iter::repeat_n('\\', backslashes));
    out.push('"');
}

#[cfg(not(windows))]
fn append_quoted_path(out: &mut String, path: &str) {
    if path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_+-./".contains(c))
    {
        out.push_str(path);
    } else {
        out.push('\'');
        out.push_str(&path.replace('\'', "'\\''"));
        out.push('\'');
    }
}

fn escape_dot_id(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn escape_dot_label(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser;

    #[test]
    fn command_expansion_uses_complete_names_and_preserves_literal_dollars() {
        let manifest = parser::parse(
            r#"
prefix = cc
rule cc
    command = ${LAUNCHER}${CODE_CHECK}$prefix $FLAGS $in $in_newline $out $$in $input
build obj: cc a b | implicit || order
    FLAGS = -Wall
"#,
        )
        .unwrap();
        let graph = Graph::from_manifest(&manifest).unwrap();
        assert_eq!(
            graph.get_node("obj").unwrap().command.as_deref(),
            Some("cc -Wall a b a\nb obj $in ")
        );
    }

    #[test]
    fn command_paths_are_quoted_but_depfile_paths_are_raw() {
        let manifest = parser::parse("rule cc\n  command = cc $in -o $out\n  depfile = $out.d\nbuild my$ obj: cc my$ file.c\n").unwrap();
        let graph = Graph::from_manifest(&manifest).unwrap();
        let node = graph.get_node("my obj").unwrap();
        assert_eq!(node.depfile, "my obj.d");
        #[cfg(windows)]
        assert_eq!(
            node.command.as_deref(),
            Some(r#"cc "my file.c" -o "my obj""#)
        );
        #[cfg(not(windows))]
        assert_eq!(node.command.as_deref(), Some("cc 'my file.c' -o 'my obj'"));
    }

    #[test]
    fn test_simple_graph() {
        let content = r#"
rule cc
    command = gcc -c $in -o $out

build foo.o: cc foo.c
build bar.o: cc bar.c
build prog: phony foo.o bar.o
"#;
        let manifest = parser::parse(content).unwrap();
        let graph = Graph::from_manifest(&manifest).unwrap();

        assert!(graph.get_node("foo.o").is_some());
        assert!(graph.get_node("bar.o").is_some());
        assert!(graph.get_node("prog").is_some());
        assert!(graph.get_node("foo.c").is_some()); // source file
    }

    #[test]
    fn test_topo_order() {
        let content = r#"
rule cc
    command = gcc -c $in -o $out
rule link
    command = gcc $in -o $out

build foo.o: cc foo.c
build bar.o: cc bar.c
build prog: link foo.o bar.o
"#;
        let manifest = parser::parse(content).unwrap();
        let graph = Graph::from_manifest(&manifest).unwrap();

        let order = graph.topo_order(&["prog"]).unwrap();
        let paths: Vec<&str> = order.iter().map(|n| n.path.as_str()).collect();

        // prog should come after foo.o and bar.o
        let prog_idx = paths.iter().position(|&p| p == "prog").unwrap();
        let foo_idx = paths.iter().position(|&p| p == "foo.o").unwrap();
        let bar_idx = paths.iter().position(|&p| p == "bar.o").unwrap();

        assert!(foo_idx < prog_idx);
        assert!(bar_idx < prog_idx);
    }

    #[test]
    fn test_cycle_detection() {
        let content = r#"
rule cc
    command = echo

build a: cc b
build b: cc c
build c: cc a
"#;
        let manifest = parser::parse(content).unwrap();
        let result = Graph::from_manifest(&manifest);
        assert!(matches!(result, Err(GraphError::Cycle { .. })));
    }

    /// Two edges produce `a`; the second also produces `b`.
    const DUPLICATE_OUTPUT: &str = r#"
rule first
    command = echo first $out
rule second
    command = echo second $out

build a: first x
build a b: second y
"#;

    fn warn_on_duplicates() -> GraphOptions {
        GraphOptions {
            dupe_edge_action: DupeEdgeAction::Warn,
        }
    }

    #[test]
    fn duplicate_output_is_an_error_by_default() {
        let manifest = parser::parse(DUPLICATE_OUTPUT).unwrap();
        for result in [
            Graph::from_manifest(&manifest),
            Graph::from_manifest_with_options(&manifest, GraphOptions::default()),
        ] {
            assert!(
                matches!(&result, Err(GraphError::DuplicateOutput { output }) if output == "a"),
                "{result:?}"
            );
        }
    }

    #[test]
    fn dupbuild_warn_keeps_the_first_edge_for_a_duplicate_output() {
        let manifest = parser::parse(DUPLICATE_OUTPUT).unwrap();
        let graph = Graph::from_manifest_with_options(&manifest, warn_on_duplicates()).unwrap();

        let a = graph.get_node("a").unwrap();
        assert_eq!(a.command.as_deref(), Some("echo first a"));
        assert_eq!(a.rule, "first");
        assert_eq!(a.deps, vec!["x"]);

        // The second edge still builds `b`, and its $out no longer names `a`.
        let b = graph.get_node("b").unwrap();
        assert_eq!(b.command.as_deref(), Some("echo second b"));
        assert_eq!(b.deps, vec!["y"]);

        assert_eq!(
            graph.warnings(),
            [
                "multiple rules generate a. builds involving this target will not be \
              correct; continuing anyway"
            ]
        );
    }

    #[test]
    fn dupbuild_warn_drops_an_edge_whose_outputs_are_all_taken() {
        let content = r#"
rule first
    command = echo first $out
rule second
    command = echo second $out

build a c: first x
build c a: second y
"#;
        let manifest = parser::parse(content).unwrap();
        let graph = Graph::from_manifest_with_options(&manifest, warn_on_duplicates()).unwrap();

        assert_eq!(graph.get_node("a").unwrap().rule, "first");
        assert_eq!(
            graph.get_node("c").unwrap().command.as_deref(),
            Some("echo first a c")
        );
        // `y` was only an input of the dropped edge, so it is not in the graph.
        assert!(graph.get_node("y").is_none());
        assert_eq!(graph.warnings().len(), 2);
    }

    #[test]
    fn dupbuild_warn_drops_a_duplicate_implicit_output() {
        let mut manifest =
            parser::parse("rule r\n    command = echo $out\nbuild a: r x\nbuild b: r y\n").unwrap();
        manifest.builds[0].implicit_outputs = vec!["a.d".to_string()];
        manifest.builds[1].implicit_outputs = vec!["a.d".to_string(), "b.d".to_string()];

        let graph = Graph::from_manifest_with_options(&manifest, warn_on_duplicates()).unwrap();

        assert_eq!(graph.get_node("a.d").unwrap().deps, vec!["x"]);
        assert_eq!(graph.get_node("b.d").unwrap().deps, vec!["y"]);
        assert_eq!(
            graph.get_node("b").unwrap().command.as_deref(),
            Some("echo b")
        );
        assert_eq!(graph.warnings().len(), 1);
        assert!(graph.warnings()[0].starts_with("multiple rules generate a.d."));
    }

    #[test]
    fn graph_without_duplicates_has_no_warnings() {
        let manifest = parser::parse("rule cc\n    command = cc\nbuild a: cc b\n").unwrap();
        let graph = Graph::from_manifest_with_options(&manifest, warn_on_duplicates()).unwrap();
        assert!(graph.warnings().is_empty());
    }

    #[test]
    fn validations_included_in_topo_order_without_blocking_or_false_cycles() {
        let content = r#"
rule cc
    command = gcc -c $in -o $out
rule link
    command = gcc $in -o $out
rule lint
    command = lint $in > $out

build foo.o: cc foo.c |@ foo.lint raw_val
build foo.lint: lint foo.o |@ transitive.check
build transitive.check: lint foo.c
build app: link foo.o
"#;
        let manifest = parser::parse(content).unwrap();
        let graph = Graph::from_manifest(&manifest).unwrap();

        // Source validation nodes are materialized automatically
        assert!(graph.get_node("raw_val").is_some_and(|n| n.is_source));

        let order = graph.topological_order(&["app"]).unwrap();
        let pos = |name: &str| order.iter().position(|p| p == name).unwrap();
        assert!(pos("foo.c") < pos("foo.o"));
        assert!(pos("foo.o") < pos("app"));
        assert!(pos("foo.o") < pos("foo.lint"));
        assert!(order.iter().any(|p| p == "transitive.check"));
        assert!(order.iter().any(|p| p == "raw_val"));

        // `foo.o` and `app` must not depend on `foo.lint`
        let foo_deps = &graph.get_node("foo.o").unwrap().deps;
        let app_deps = &graph.get_node("app").unwrap().deps;
        assert!(!foo_deps.contains(&"foo.lint".to_string()));
        assert!(!app_deps.contains(&"foo.lint".to_string()));
    }

    #[test]
    fn dyndep_must_be_input_or_order_only_dep() {
        let missing_dep = r#"
rule cxx
    command = g++ -c $in -o $out
build foo.o: cxx foo.cpp
    dyndep = foo.dd
"#;
        let manifest = parser::parse(missing_dep).unwrap();
        assert!(matches!(
            Graph::from_manifest(&manifest),
            Err(GraphError::DyndepNotAnInput { ref dyndep, ref output }) if dyndep == "foo.dd" && output == "foo.o"
        ));

        let only_validation = r#"
rule cxx
    command = g++ -c $in -o $out
build foo.o: cxx foo.cpp |@ foo.dd
    dyndep = foo.dd
"#;
        let manifest = parser::parse(only_validation).unwrap();
        assert!(matches!(
            Graph::from_manifest(&manifest),
            Err(GraphError::DyndepNotAnInput { .. })
        ));

        let valid = r#"
rule cxx
    command = g++ -c $in -o $out
    dyndep = $out.dd
build a.o: cxx a.cpp || a.o.dd
build b.o: cxx b.cpp | custom.dd
    dyndep = custom.dd
"#;
        let manifest = parser::parse(valid).unwrap();
        let graph = Graph::from_manifest(&manifest).unwrap();
        assert_eq!(
            graph.get_node("a.o").unwrap().dyndep.as_deref(),
            Some("a.o.dd")
        );
        assert_eq!(
            graph.get_node("b.o").unwrap().dyndep.as_deref(),
            Some("custom.dd")
        );
    }

    #[test]
    fn dyndep_accepts_explicit_input_empty_override_and_build_restat() {
        let content = r#"
rule cxx
    command = g++ -c $in -o $out
    dyndep = $out.dd

build explicit.o: cxx explicit.dd
    dyndep = explicit.dd
build cleared.o: cxx cleared.cpp
    dyndep =
    restat = 1
"#;
        let manifest = parser::parse(content).unwrap();
        let graph = Graph::from_manifest(&manifest).unwrap();
        assert_eq!(
            graph.get_node("explicit.o").unwrap().dyndep.as_deref(),
            Some("explicit.dd")
        );
        let cleared = graph.get_node("cleared.o").unwrap();
        assert_eq!(cleared.dyndep, None);
        assert!(cleared.restat);
    }
}
