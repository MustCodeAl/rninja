use anyhow::{Context, Result};
use clap::Parser;
use rninja::{admin, buildlog, cache, cli, config, executor, graph, output, parser};
use std::collections::HashMap;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use cli::Cli;

fn main() -> Result<()> {
    // Initialize tracing
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer())
        .with(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();

    if cli.version {
        print!("{}", cli.version_output());
        return Ok(());
    }

    match cli.debug_request() {
        Ok(cli::DebugRequest::List) => {
            print!("{}", cli::debug_modes_list());
            return Ok(());
        }
        Ok(cli::DebugRequest::Run) => {}
        Err(message) => {
            eprintln!("rninja: fatal: {}", message);
            std::process::exit(1);
        }
    }

    let result = match cli.warning_request() {
        Ok(cli::WarningRequest::List) => {
            print!("{}", cli::warning_flags_list());
            return Ok(());
        }
        Ok(cli::WarningRequest::Run(graph_options)) => {
            if let Some(tool) = &cli.tool {
                // Handle tool mode (-t)
                run_tool(tool, &cli, graph_options)
            } else {
                // Normal build mode
                run_build(&cli, graph_options)
            }
        }
        Err(message) => Err(anyhow::anyhow!(message)),
    };

    // In --json mode, report fatal errors as a JSON error event too, so a
    // consumer reading stdout sees why the run stopped. The error is still
    // returned, so stderr and the exit status are unchanged.
    if let Err(err) = &result {
        if cli.json {
            println!("{}", fatal_error_event(err));
        }
    }

    result
}

/// The JSON `error` event line for a fatal error, including its causes.
fn fatal_error_event(err: &anyhow::Error) -> String {
    let message = format!("{:#}", err);
    serde_json::to_string(&output::JsonEvent::Error { message: &message })
        .unwrap_or_else(|_| format!("{{\"type\":\"error\",\"message\":{:?}}}", message))
}

/// Build the graph with the options from `-w` and print its warnings to
/// stderr, in Ninja's format.
fn load_graph(manifest: &parser::Manifest, options: graph::GraphOptions) -> Result<graph::Graph> {
    let graph = graph::Graph::from_manifest_with_options(manifest, options)?;
    for warning in graph.warnings() {
        eprintln!("ninja: warning: {}", warning);
    }
    Ok(graph)
}

fn run_build(cli: &Cli, graph_options: graph::GraphOptions) -> Result<()> {
    // Change to build directory if specified; once chdir succeeds, `.` is the build dir.
    if let Some(dir) = &cli.dir {
        std::env::set_current_dir(dir)?;
    }
    let build_dir = std::path::Path::new(".");

    // Parse the build file
    let build_file = cli.file.as_deref().unwrap_or("build.ninja");
    let build_path = std::path::Path::new(build_file);
    let manifest = parser::parse_file(build_path)?;

    // Build the dependency graph
    let graph = load_graph(&manifest, graph_options)?;

    // Determine targets to build
    let targets: Vec<&str> = if cli.targets.is_empty() {
        manifest.defaults.iter().map(|s| s.as_str()).collect()
    } else {
        cli.targets.iter().map(|s| s.as_str()).collect()
    };

    if targets.is_empty() {
        anyhow::bail!("no targets specified and no default target");
    }

    // Fast path: check if everything is up-to-date without creating executor
    let mut log = buildlog::BuildLog::open(build_dir);
    let mut mtime_cache = buildlog::MtimeCache::new();

    if buildlog::quick_uptodate_check(&graph, &targets, &log, &mut mtime_cache) {
        if cli.json {
            output::JsonEvent::NoWorkToDo.emit();
        } else {
            println!("ninja: no work to do.");
        }
        return Ok(());
    }

    // Determine output mode
    let output_mode = if cli.json {
        output::OutputMode::Json
    } else {
        output::OutputMode::Human
    };

    // Create executor and run
    let executor = executor::Executor::new(executor::Config {
        parallelism: cli.effective_parallelism(),
        dry_run: cli.dry_run,
        verbose: cli.verbose,
        keep_going: cli.keep_going,
        explain: cli.explain(),
        stats: cli.stats(),
        cache_config: cache::CacheConfig::from_env(),
        output_mode,
        trace_file: cli.trace.as_ref().map(std::path::PathBuf::from),
        runtime: None,
    });

    executor.run_with_log(&graph, &targets, Some(&mut log))?;

    Ok(())
}

fn load_tool_manifest(cli: &Cli) -> Result<parser::Manifest> {
    if let Some(dir) = &cli.dir {
        std::env::set_current_dir(dir)?;
    }
    let build_file = cli.file.as_deref().unwrap_or("build.ninja");
    Ok(parser::parse_file(std::path::Path::new(build_file))?)
}

fn selected_targets<'a>(cli: &'a Cli, manifest: &'a parser::Manifest) -> Vec<&'a str> {
    if cli.targets.is_empty() {
        manifest.defaults.iter().map(String::as_str).collect()
    } else {
        cli.targets.iter().map(String::as_str).collect()
    }
}

fn print_tool_list() {
    println!("rninja subtools:");
    println!("    cache-gc     run cache garbage collection");
    println!("    cache-health check cache health and integrity");
    println!("    cache-stats  show cache statistics");
    println!("    clean        remove built files");
    println!("    cleandead    clean built files no longer produced by manifest");
    println!("    commands     list all commands required to rebuild given targets");
    println!("    compdb       dump JSON compilation database to stdout");
    println!("    config       show config file locations and generate sample config");
    println!("    deps         show dependencies stored in the deps log");
    println!("    graph        output graphviz dot file for targets");
    println!("    inputs       list all inputs required to rebuild given targets");
    println!("    path         find dependency path between two targets");
    println!("    query        show inputs/outputs for a path");
    println!("    recompact    recompact ninja-internal data structures");
    println!("    restat       restat all outputs in the build log");
    println!("    rules        list all rules");
    println!("    targets      list targets by their rule or depth in the DAG");
    println!("    version      print rninja and Ninja compatibility versions");
}

fn run_version_tool(cli: &Cli) {
    if cli.json {
        println!(
            "{}",
            serde_json::json!({
                "rninja": env!("CARGO_PKG_VERSION"),
                "ninja_compat": cli::NINJA_COMPAT_VERSION,
            })
        );
    } else {
        println!(
            "rninja {} (ninja {})",
            env!("CARGO_PKG_VERSION"),
            cli::NINJA_COMPAT_VERSION
        );
    }
}

fn run_cache_gc_tool(cli: &Cli) -> Result<()> {
    use admin::{format_gc_report, run_cache_gc, GcOptions};
    let max_age_days = cli.targets.first().and_then(|s| s.parse().ok());
    let options = GcOptions {
        dry_run: cli.dry_run,
        max_age_days,
        remove_orphans: true,
        ..Default::default()
    };
    let report = run_cache_gc(options, cli.verbose)?;
    if cli.json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!("{}", format_gc_report(&report));
    }
    Ok(())
}

fn run_clean_tool(cli: &Cli, graph_options: graph::GraphOptions) -> Result<()> {
    let manifest = load_tool_manifest(cli)?;
    let graph = load_graph(&manifest, graph_options)?;
    let mut removed = 0;
    for output in graph.outputs() {
        let path = std::path::Path::new(output);
        if path.exists() {
            if cli.verbose {
                println!("Remove {output}");
            }
            if !cli.dry_run {
                std::fs::remove_file(path)?;
            }
            removed += 1;
        }
    }
    for log_file in &[".ninja_log", ".ninja_deps"] {
        let path = std::path::Path::new(log_file);
        if path.exists() && !cli.dry_run {
            std::fs::remove_file(path)?;
            removed += 1;
        }
    }
    println!("Removed {removed} files");
    Ok(())
}

fn run_graph_query_tool(tool: &str, cli: &Cli, graph_options: graph::GraphOptions) -> Result<()> {
    let manifest = load_tool_manifest(cli)?;
    let graph = load_graph(&manifest, graph_options)?;
    match tool {
        "commands" => {
            for target in selected_targets(cli, &manifest) {
                if let Some(cmd) = graph.get_node(target).and_then(|n| n.command.as_ref()) {
                    println!("{cmd}");
                }
            }
        }
        "graph" => println!("{}", graph.to_dot(&selected_targets(cli, &manifest))),
        "query" => {
            for target in &cli.targets {
                println!("{target}:");
                if let Some(inputs) = graph.inputs_for(target) {
                    println!("  input:");
                    for input in inputs {
                        println!("    {input}");
                    }
                }
                let outputs = graph.outputs_for(target);
                if !outputs.is_empty() {
                    println!("  outputs:");
                    for output in outputs {
                        println!("    {output}");
                    }
                }
            }
        }
        "path" => {
            if cli.targets.len() != 2 {
                anyhow::bail!("path tool requires exactly two targets");
            }
            let (from, to) = (&cli.targets[0], &cli.targets[1]);
            match graph.find_path(from, to) {
                Some(path) => {
                    for (i, node) in path.iter().enumerate() {
                        if i > 0 {
                            println!("  -> {node}");
                        } else {
                            println!("{node}");
                        }
                    }
                }
                None => println!("No path from {from} to {to}"),
            }
        }
        "deps" => {
            let targets: Vec<&str> = if cli.targets.is_empty() {
                graph.outputs()
            } else {
                cli.targets.iter().map(String::as_str).collect()
            };
            for target in targets {
                if let Some(inputs) = graph.inputs_for(target) {
                    if !inputs.is_empty() {
                        println!("{target}:");
                        for input in inputs {
                            println!("    {input}");
                        }
                    }
                }
            }
        }
        "inputs" => {
            let mut all_inputs = std::collections::HashSet::new();
            for target in graph.topological_order(&selected_targets(cli, &manifest))? {
                if let Some(node) = graph.get_node(&target) {
                    if node.is_source {
                        all_inputs.insert(target);
                    }
                }
            }
            let mut sorted: Vec<_> = all_inputs.into_iter().collect();
            sorted.sort();
            for input in sorted {
                println!("{input}");
            }
        }
        _ => anyhow::bail!("unknown graph query tool '{tool}'"),
    }
    Ok(())
}

fn run_maintenance_tool(tool: &str, cli: &Cli, graph_options: graph::GraphOptions) -> Result<()> {
    match tool {
        "restat" => {
            let manifest = load_tool_manifest(cli)?;
            let graph = load_graph(&manifest, graph_options)?;
            let cwd = std::env::current_dir()?;
            let mut log = buildlog::BuildLog::open(&cwd);
            let mut count = 0;
            for output in graph.outputs() {
                if std::path::Path::new(output).exists() {
                    if let Some(node) = graph.get_node(output) {
                        let cmd_hash = node
                            .command
                            .as_ref()
                            .map(|c| buildlog::hash_command(c))
                            .unwrap_or(0);
                        log.record(output, cmd_hash, 0, 0);
                        count += 1;
                    }
                }
            }
            log.save().context("Failed to save build log")?;
            println!("Restat'd {count} outputs");
        }
        "cleandead" => {
            let manifest = load_tool_manifest(cli)?;
            let graph = load_graph(&manifest, graph_options)?;
            let cwd = std::env::current_dir()?;
            let log = buildlog::BuildLog::open(&cwd);
            let current_outputs: std::collections::HashSet<_> =
                graph.outputs().into_iter().collect();
            let mut removed = 0;
            for entry in log.entries() {
                if !current_outputs.contains(entry.as_str()) {
                    let path = std::path::Path::new(&entry);
                    if path.exists() {
                        if cli.verbose {
                            println!("Remove {entry}");
                        }
                        if !cli.dry_run {
                            std::fs::remove_file(path)?;
                        }
                        removed += 1;
                    }
                }
            }
            println!("Removed {removed} dead outputs");
        }
        "recompact" => {
            if let Some(dir) = &cli.dir {
                std::env::set_current_dir(dir)?;
            }
            let cwd = std::env::current_dir()?;
            let log = buildlog::BuildLog::open(&cwd);
            log.save().context("Failed to recompact .ninja_log")?;
            println!("Recompacted .ninja_log");
        }
        _ => anyhow::bail!("unknown maintenance tool '{tool}'"),
    }
    Ok(())
}

fn run_compdb_tool(cli: &Cli) -> Result<()> {
    let manifest = load_tool_manifest(cli)?;
    let cwd = std::env::current_dir()?;
    let mut entries = Vec::new();
    for build in &manifest.builds {
        let Some(cmd_template) = manifest
            .rules
            .get(&build.rule)
            .and_then(|r| r.command.as_ref())
        else {
            continue;
        };
        let rule = &manifest.rules[&build.rule];
        let mut vars = manifest.variables.clone();
        vars.extend(rule.variables.clone());
        vars.extend(build.variables.clone());
        vars.insert("in".to_string(), build.inputs.join(" "));
        vars.insert("out".to_string(), build.outputs.join(" "));
        let command = expand_variables(cmd_template, &vars);
        for input in &build.inputs {
            if input.ends_with(".c")
                || input.ends_with(".cc")
                || input.ends_with(".cpp")
                || input.ends_with(".cxx")
                || input.ends_with(".m")
                || input.ends_with(".mm")
            {
                entries.push(serde_json::json!({
                    "directory": cwd.to_string_lossy(),
                    "command": command,
                    "file": input,
                    "output": build.outputs.first().unwrap_or(&String::new())
                }));
            }
        }
    }
    println!("{}", serde_json::to_string_pretty(&entries)?);
    Ok(())
}

fn run_config_tool(cli: &Cli) {
    println!("Configuration file locations (in order of precedence):");
    println!("  1. .rninjarc (project local)");
    if let Some(home) = dirs_next::home_dir() {
        println!("  2. {}/.rninjarc", home.display());
    }
    if let Some(config_dir) = dirs_next::config_dir() {
        println!("  3. {}/rninja/config.toml", config_dir.display());
    }
    if cli.verbose {
        println!("\n# Sample configuration file:");
        println!("{}", config::Config::sample_config());
        return;
    }
    let cfg = config::Config::load();
    println!("\nCurrent configuration:");
    println!("  Build:");
    println!("    jobs: {} (0 = num CPUs)", cfg.build.jobs);
    println!("    keep_going: {}", cfg.build.keep_going);
    println!("    explain: {}", cfg.build.explain);
    println!("  Cache:");
    println!("    enabled: {}", cfg.cache.enabled);
    println!("    mode: {}", cfg.cache.mode);
    if let Some(ref dir) = cfg.cache.directory {
        println!("    directory: {dir}");
    }
    println!("  Output:");
    println!("    verbose: {}", cfg.output.verbose);
    println!("    stats: {}", cfg.output.stats);
    println!("    color: {}", cfg.output.color);
    if let Some(ref trace) = cfg.output.trace_file {
        println!("    trace_file: {trace}");
    }
    println!("\nUse -v to show sample configuration file.");
}

fn run_tool(tool: &str, cli: &Cli, graph_options: graph::GraphOptions) -> Result<()> {
    match tool {
        "list" => print_tool_list(),
        "version" => run_version_tool(cli),
        "cache-stats" => admin::run_cache_stats(cli.verbose, cli.json)?,
        "cache-gc" => run_cache_gc_tool(cli)?,
        "cache-health" => {
            admin::run_cache_health(cli.verbose, cli.json)?;
        }
        "clean" => run_clean_tool(cli, graph_options)?,
        "targets" => {
            let manifest = load_tool_manifest(cli)?;
            for build in &manifest.builds {
                for output in &build.outputs {
                    println!("{output}: {}", build.rule);
                }
            }
        }
        "commands" | "graph" | "query" | "path" | "deps" | "inputs" => {
            run_graph_query_tool(tool, cli, graph_options)?;
        }
        "restat" | "cleandead" | "recompact" => run_maintenance_tool(tool, cli, graph_options)?,
        "rules" => {
            let manifest = load_tool_manifest(cli)?;
            for (name, rule) in &manifest.rules {
                if cli.verbose {
                    println!("{name}:");
                    if let Some(cmd) = &rule.command {
                        println!("  command = {cmd}");
                    }
                    if let Some(desc) = &rule.description {
                        println!("  description = {desc}");
                    }
                    if let Some(depfile) = &rule.depfile {
                        println!("  depfile = {depfile}");
                    }
                } else {
                    println!("{name}");
                }
            }
        }
        "compdb" => run_compdb_tool(cli)?,
        "config" => run_config_tool(cli),
        _ => anyhow::bail!("unknown tool '{tool}'"),
    }
    Ok(())
}

/// Expand variables in a string
fn expand_variables(input: &str, variables: &HashMap<String, String>) -> String {
    let mut result = input.to_string();
    let mut i = 0;

    while i < result.len() {
        if result[i..].starts_with('$') {
            let rest = &result[i + 1..];

            if rest.starts_with('{') {
                if let Some(end) = rest.find('}') {
                    let var_name = &rest[1..end];
                    let value = variables.get(var_name).cloned().unwrap_or_default();
                    result.replace_range(i..i + end + 2, &value);
                    i += value.len();
                    continue;
                }
            } else if rest.starts_with('$') {
                result.replace_range(i..i + 2, "$");
                i += 1;
                continue;
            } else {
                let end = rest
                    .find(|c: char| !c.is_alphanumeric() && c != '_')
                    .unwrap_or(rest.len());
                if end > 0 {
                    let var_name = &rest[..end];
                    let value = variables.get(var_name).cloned().unwrap_or_default();
                    result.replace_range(i..i + end + 1, &value);
                    i += value.len();
                    continue;
                }
            }
        }
        i += 1;
    }

    result
}

#[cfg(test)]
mod fatal_error_tests {
    use super::*;

    #[test]
    fn fatal_error_event_is_one_json_error_object() {
        let err = anyhow::anyhow!("no targets specified and no default target");

        let line = fatal_error_event(&err);

        assert!(!line.contains('\n'));
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["type"], "error");
        assert_eq!(
            value["message"],
            "no targets specified and no default target"
        );
    }

    #[test]
    fn fatal_error_event_includes_the_cause_chain() {
        let err = anyhow::anyhow!("file not found").context("loading build.ninja");

        let value: serde_json::Value = serde_json::from_str(&fatal_error_event(&err)).unwrap();

        assert_eq!(value["message"], "loading build.ninja: file not found");
    }
}
