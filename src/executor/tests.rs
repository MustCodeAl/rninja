use super::dyndep::DyndepError;
use super::plan::{BuildPlan, EdgeKey, RestatPolicy, RunMode};
use super::{Config, Executor};
use crate::buildlog::{BuildLog, MtimeCache};

use crate::buildlog::quick_uptodate_check;
use crate::cache::CacheConfig;
use crate::error::ExecError;
use crate::graph::Graph;
use std::collections::HashMap;
use std::path::Path;
#[cfg(unix)]
use std::time::{Duration, SystemTime};

fn ninja_dir_var(dir: &Path) -> String {
    dir.display().to_string().replace('$', "$$")
}

fn escape_dyndep_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        match ch {
            '$' => out.push_str("$$"),
            ' ' => out.push_str("$ "),
            ':' => out.push_str("$:"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(unix)]
fn escape_ninja_literal(s: &str) -> String {
    s.replace('$', "$$")
}

fn executor_no_cache(parallelism: usize) -> Executor {
    Executor::new(Config {
        parallelism,
        cache_config: CacheConfig::disabled(),
        ..Default::default()
    })
}

#[cfg(unix)]
const FIXED_PAST_EPOCH_SECS: u64 = 1_700_000_000;

#[cfg(unix)]
fn fixed_past_time() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(FIXED_PAST_EPOCH_SECS)
}

#[cfg(unix)]
fn file_mtime(path: &Path) -> SystemTime {
    std::fs::metadata(path).unwrap().modified().unwrap()
}

#[cfg(unix)]
fn set_mtime(path: &Path, time: SystemTime) {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

#[test]
fn consumers_wait_for_finished_inputs_but_skip_clean_ones() {
    let dir = tempfile::tempdir().unwrap();
    for clean in ["main.o", "cached.o"] {
        std::fs::write(dir.path().join(clean), "").unwrap();
    }
    let d = ninja_dir_var(dir.path());
    let manifest = crate::parser::parse(&format!(
        "\
dir = {d}
rule cc
  command = echo $out
build $dir/main.o: cc
build $dir/cached.o: cc
build $dir/lib.a: cc
build $dir/app: cc $dir/main.o $dir/cached.o $dir/lib.a
default $dir/app
"
    ))
    .unwrap();
    let graph = Graph::from_manifest(&manifest).unwrap();
    let lib_path = format!("{}/lib.a", dir.path().display());
    let app_path = format!("{}/app", dir.path().display());

    let mut plan = BuildPlan::new(&graph, &[app_path.as_str()]).unwrap();
    let resolution = plan.resolve(None, RunMode::DryRun).unwrap();
    assert_eq!(resolution.newly_activated, 2);

    let lib_key = EdgeKey::from_node(graph.get_node(&lib_path).unwrap());
    let app_key = EdgeKey::from_node(graph.get_node(&app_path).unwrap());

    let first = plan.take_ready_and_cancel_failed();
    assert_eq!(first.ready_keys, vec![lib_key.clone()]);

    let none_ready = plan.take_ready_and_cancel_failed();
    assert!(none_ready.ready_keys.is_empty());

    plan.mark_edge_done(
        &lib_key,
        std::slice::from_ref(&lib_path),
        RestatPolicy::Standard,
        &HashMap::new(),
        RunMode::DryRun,
    );
    let second = plan.take_ready_and_cancel_failed();
    assert_eq!(second.ready_keys, vec![app_key]);
}

#[test]
fn stall_reports_blocked_targets_and_their_unfinished_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let d = ninja_dir_var(dir.path());
    let raw = dir.path().display().to_string();
    let manifest = crate::parser::parse(&format!(
        "\
dir = {d}
rule cc
  command = echo $out
build $dir/lib.a: cc
build $dir/my$ app: cc $dir/lib.a
build $dir/client: cc $dir/lib.a
build $dir/server: cc $dir/lib.a
build $dir/tool: cc $dir/lib.a
build $dir/demo: cc $dir/lib.a
"
    ))
    .unwrap();
    let graph = Graph::from_manifest(&manifest).unwrap();
    let targets = [
        format!("{raw}/my app"),
        format!("{raw}/client"),
        format!("{raw}/server"),
        format!("{raw}/tool"),
        format!("{raw}/demo"),
    ];
    let target_refs: Vec<&str> = targets.iter().map(String::as_str).collect();

    let mut single = BuildPlan::new(&graph, &target_refs[..1]).unwrap();
    single.resolve(None, RunMode::DryRun).unwrap();
    let first = single.take_ready_and_cancel_failed();
    assert_eq!(first.ready_keys.len(), 1);
    assert_eq!(
        single.stall_error().to_string(),
        format!("build stalled: '{raw}/my app' waiting for '{raw}/lib.a'")
    );

    let mut all = BuildPlan::new(&graph, &target_refs).unwrap();
    all.resolve(None, RunMode::DryRun).unwrap();
    let batch = all.take_ready_and_cancel_failed();
    assert_eq!(batch.ready_keys.len(), 1);
    assert_eq!(
        all.stall_error().to_string(),
        format!(
            "build stalled: '{raw}/my app' waiting for '{raw}/lib.a', '{raw}/client' waiting for '{raw}/lib.a', '{raw}/server' waiting for '{raw}/lib.a' (2 more)"
        )
    );
}

#[test]
fn missing_object_rebuilds_library_and_binary_but_not_order_only_consumer() {
    let dir = tempfile::tempdir().unwrap();
    for file in ["main.o", "lib.a", "app"] {
        std::fs::write(dir.path().join(file), "").unwrap();
    }
    let manifest = crate::parser::parse(&format!(
        "dir = {}\n\
         rule build_file\n  command = echo $out\n\
         build $dir/lib.o: build_file\n\
         build $dir/lib.a: build_file $dir/lib.o\n\
         build $dir/main.o: build_file || $dir/lib.o\n\
         build $dir/app: build_file $dir/main.o | $dir/lib.a\n\
         default $dir/app\n",
        ninja_dir_var(dir.path())
    ))
    .unwrap();
    let graph = Graph::from_manifest(&manifest).unwrap();
    let executor = Executor::new(Config {
        dry_run: true,
        cache_config: CacheConfig {
            enabled: false,
            cache_dir: dir.path().join("cache"),
            ..Default::default()
        },
        ..Default::default()
    });
    let stats = executor.run(&graph, &[&manifest.defaults[0]]).unwrap();
    assert_eq!(stats.finished, 3);
}

#[test]
fn invalid_preexisting_dyndep_version_fails_build_and_uptodate_check() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("src.c"), "int x;\n").unwrap();
    std::fs::write(dir.path().join("foo.o"), "old\n").unwrap();
    let foo_o = format!("{}/foo.o", dir.path().display());
    std::fs::write(
        dir.path().join("mod.dd"),
        format!(
            "ninja_dyndep_version = 2.0\nbuild {}: dyndep\n",
            escape_dyndep_path(&foo_o)
        ),
    )
    .unwrap();

    let d = ninja_dir_var(dir.path());
    let manifest = crate::parser::parse(&format!(
        "\
dir = {d}
rule cc
  command = echo ok
build $dir/foo.o: cc $dir/src.c | $dir/mod.dd
  dyndep = $dir/mod.dd
default $dir/foo.o
"
    ))
    .unwrap();
    let graph = Graph::from_manifest(&manifest).unwrap();
    let log = BuildLog::open(dir.path());
    let mut mcache = MtimeCache::new();
    assert!(!quick_uptodate_check(
        &graph,
        &[foo_o.as_str()],
        &log,
        &mut mcache
    ));

    let err = executor_no_cache(2)
        .run(&graph, &[foo_o.as_str()])
        .unwrap_err();
    assert!(
        matches!(
            err,
            ExecError::Dyndep(DyndepError::UnsupportedVersion { ref version, .. })
                if version == "2.0"
        ),
        "unexpected error: {err:?}"
    );
}

#[test]
fn dyndep_duplicate_extra_implicit_output_fails_build() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.c"), "").unwrap();
    std::fs::write(dir.path().join("b.c"), "").unwrap();
    let a_o = format!("{}/a.o", dir.path().display());
    let b_pcm = format!("{}/b.pcm", dir.path().display());
    std::fs::write(
        dir.path().join("a.dd"),
        format!(
            "ninja_dyndep_version = 1\nbuild {} | {}: dyndep\n",
            escape_dyndep_path(&a_o),
            escape_dyndep_path(&b_pcm)
        ),
    )
    .unwrap();

    let d = ninja_dir_var(dir.path());
    let manifest = crate::parser::parse(&format!(
        "\
dir = {d}
rule cc
  command = echo ok
build $dir/a.o: cc $dir/a.c | $dir/a.dd
  dyndep = $dir/a.dd
build $dir/b.pcm: cc $dir/b.c
default $dir/a.o
"
    ))
    .unwrap();
    let graph = Graph::from_manifest(&manifest).unwrap();
    let err = executor_no_cache(2)
        .run(&graph, &[a_o.as_str()])
        .unwrap_err();
    assert!(
        matches!(
            err,
            ExecError::Dyndep(DyndepError::Syntax { ref message, .. })
                if message.contains("multiple rules generate")
        ),
        "unexpected error: {err:?}"
    );
}

#[test]
fn dyndep_dynamic_cycle_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.c"), "").unwrap();
    let a_o = format!("{}/a.o", dir.path().display());
    let b_o = format!("{}/b.o", dir.path().display());
    std::fs::write(
        dir.path().join("a.dd"),
        format!(
            "ninja_dyndep_version = 1\nbuild {}: dyndep | {}\n",
            escape_dyndep_path(&a_o),
            escape_dyndep_path(&b_o)
        ),
    )
    .unwrap();

    let d = ninja_dir_var(dir.path());
    let manifest = crate::parser::parse(&format!(
        "\
dir = {d}
rule cc
  command = echo ok
build $dir/a.o: cc $dir/a.c | $dir/a.dd
  dyndep = $dir/a.dd
build $dir/b.o: cc $dir/a.o
default $dir/b.o
"
    ))
    .unwrap();
    let graph = Graph::from_manifest(&manifest).unwrap();
    let log = BuildLog::open(dir.path());
    let mut mcache = MtimeCache::new();
    assert!(!quick_uptodate_check(
        &graph,
        &[b_o.as_str()],
        &log,
        &mut mcache
    ));

    let err = executor_no_cache(2)
        .run(&graph, &[b_o.as_str()])
        .unwrap_err();
    assert!(
        matches!(err, ExecError::Cycle { .. }),
        "expected cycle error, got: {err:?}"
    );
}

#[cfg(unix)]
#[test]
fn multi_output_edge_runs_command_once_and_creates_parent_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let d = ninja_dir_var(dir.path());
    let manifest = crate::parser::parse(&format!(
        "dir = {d}\n\
         rule gen\n  command = echo x >> \"$dir/runs.txt\"; echo a > \"$dir/sub/a.out\"; echo b > \"$dir/sub/b.out\"\n\
         rule combine\n  command = cat \"$dir/sub/a.out\" \"$dir/sub/b.out\" > \"$dir/sub/final.out\"\n\
         build $dir/sub/a.out $dir/sub/b.out: gen\n\
         build $dir/sub/final.out: combine $dir/sub/a.out $dir/sub/b.out\n\
         default $dir/sub/final.out\n"
    ))
    .unwrap();
    let graph = Graph::from_manifest(&manifest).unwrap();
    let mut log = BuildLog::open(dir.path());
    let stats = executor_no_cache(4)
        .run_with_log(&graph, &[&manifest.defaults[0]], Some(&mut log))
        .unwrap();
    assert_eq!(stats.finished, 2);
    let runs = std::fs::read_to_string(dir.path().join("runs.txt")).unwrap();
    assert_eq!(
        runs.lines().count(),
        1,
        "multi-output edge must execute once"
    );
    assert!(dir.path().join("sub/final.out").is_file());
    assert!(dir.path().join(".ninja_log").is_file());
}

#[cfg(unix)]
#[test]
fn depfile_header_and_command_hash_changes_trigger_rebuilds() {
    let dir = tempfile::tempdir().unwrap();
    let d = ninja_dir_var(dir.path());
    let hdr = dir.path().join("foo.h");
    let src = dir.path().join("foo.c");
    let out = dir.path().join("foo.o");
    let dep = dir.path().join("foo.o.d");
    std::fs::write(&hdr, "#define X 1\n").unwrap();
    std::fs::write(&src, "#include \"foo.h\"\n").unwrap();
    let manifest_v1 = crate::parser::parse(&format!(
        "dir = {d}\n\
         rule cc\n  command = printf '%s: %s %s\\n' \"$dir/foo.o\" \"$dir/foo.c\" \"$dir/foo.h\" > \"$dir/foo.o.d\"; echo v1 > \"$dir/foo.o\"\n  depfile = $out.d\n\
         build $dir/foo.o: cc $dir/foo.c\n\
         default $dir/foo.o\n"
    ))
    .unwrap();
    let graph_v1 = Graph::from_manifest(&manifest_v1).unwrap();
    let executor = executor_no_cache(2);
    let mut log = BuildLog::open(dir.path());
    assert_eq!(
        executor
            .run_with_log(&graph_v1, &[&manifest_v1.defaults[0]], Some(&mut log))
            .unwrap()
            .finished,
        1
    );
    let mut mcache = MtimeCache::new();
    assert!(quick_uptodate_check(
        &graph_v1,
        &[&manifest_v1.defaults[0]],
        &log,
        &mut mcache
    ));

    let manifest_v2 = crate::parser::parse(&format!(
        "dir = {d}\n\
         rule cc\n  command = printf '%s: %s %s\\n' \"$dir/foo.o\" \"$dir/foo.c\" \"$dir/foo.h\" > \"$dir/foo.o.d\"; echo v2 > \"$dir/foo.o\"\n  depfile = $out.d\n\
         build $dir/foo.o: cc $dir/foo.c\n\
         default $dir/foo.o\n"
    ))
    .unwrap();
    let graph_v2 = Graph::from_manifest(&manifest_v2).unwrap();
    let mut mcache2 = MtimeCache::new();
    assert!(!quick_uptodate_check(
        &graph_v2,
        &[&manifest_v2.defaults[0]],
        &log,
        &mut mcache2
    ));
    assert_eq!(
        executor
            .run_with_log(&graph_v2, &[&manifest_v2.defaults[0]], Some(&mut log))
            .unwrap()
            .finished,
        1
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "v2");

    assert!(dep.is_file());
    std::fs::remove_file(&hdr).unwrap();
    let mut mcache3 = MtimeCache::new();
    assert!(!quick_uptodate_check(
        &graph_v2,
        &[&manifest_v2.defaults[0]],
        &log,
        &mut mcache3
    ));
}

#[cfg(unix)]
#[test]
fn validations_run_in_parallel_without_blocking_consumers_and_affect_uptodate() {
    let dir = tempfile::tempdir().unwrap();
    let d = ninja_dir_var(dir.path());
    std::fs::write(dir.path().join("a.in"), "payload\n").unwrap();

    // `a.valid` depends on `a.out` and waits for `b.out` to appear before succeeding,
    // proving `b.out` is not blocked by `a.valid` and both run concurrently.
    let manifest = crate::parser::parse(&format!(
        r#"dir = {d}
rule make_a
  command = cp "$dir/a.in" "$dir/a.out"
rule make_b
  command = cp "$dir/a.out" "$dir/b.out"
rule validate_a
  command = i=0; while [ ! -f "$dir/b.out" ] && [ "$$i" -lt 100 ]; do sleep 0.05; i=$$((i+1)); done; test -f "$dir/b.out" && echo ok > "$dir/a.valid"
build $dir/a.out: make_a $dir/a.in |@ $dir/a.valid
build $dir/b.out: make_b $dir/a.out
build $dir/a.valid: validate_a $dir/a.out
default $dir/b.out
"#
    ))
    .unwrap();
    let graph = Graph::from_manifest(&manifest).unwrap();
    let executor = executor_no_cache(4);
    let mut log = BuildLog::open(dir.path());

    let stats = executor
        .run_with_log(&graph, &[&manifest.defaults[0]], Some(&mut log))
        .unwrap();
    assert_eq!(stats.finished, 3);
    assert!(dir.path().join("b.out").is_file());
    assert!(dir.path().join("a.valid").is_file());

    let mut mcache = MtimeCache::new();
    assert!(quick_uptodate_check(
        &graph,
        &[&manifest.defaults[0]],
        &log,
        &mut mcache
    ));

    // Removing the validation artifact must invalidate up-to-date status and rebuild only it.
    std::fs::remove_file(dir.path().join("a.valid")).unwrap();
    let mut mcache2 = MtimeCache::new();
    assert!(!quick_uptodate_check(
        &graph,
        &[&manifest.defaults[0]],
        &log,
        &mut mcache2
    ));

    let rebuild = executor
        .run_with_log(&graph, &[&manifest.defaults[0]], Some(&mut log))
        .unwrap();
    assert_eq!(rebuild.finished, 1);
    assert!(dir.path().join("a.valid").is_file());
}

#[cfg(unix)]
#[test]
fn failing_validation_fails_build_even_when_primary_target_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let d = ninja_dir_var(dir.path());
    std::fs::write(dir.path().join("a.in"), "payload\n").unwrap();

    let manifest = crate::parser::parse(&format!(
        r#"dir = {d}
rule make_a
  command = cp "$dir/a.in" "$dir/a.out"
rule make_b
  command = cp "$dir/a.out" "$dir/b.out"
rule fail_val
  command = exit 1
build $dir/a.out: make_a $dir/a.in |@ $dir/a.valid
build $dir/b.out: make_b $dir/a.out
build $dir/a.valid: fail_val $dir/a.out
default $dir/b.out
"#
    ))
    .unwrap();
    let graph = Graph::from_manifest(&manifest).unwrap();
    let err = executor_no_cache(4)
        .run(&graph, &[&manifest.defaults[0]])
        .unwrap_err();
    assert!(
        matches!(err, ExecError::BuildFailed(1)),
        "expected BuildFailed(1), got: {err:?}"
    );
}

#[cfg(unix)]
#[test]
fn generated_dyndep_orders_dynamic_inputs_and_triggers_incremental_rebuilds() {
    let dir = tempfile::tempdir().unwrap();
    let d = ninja_dir_var(dir.path());
    let consumer_in = dir.path().join("consumer.in");
    let producer_in = dir.path().join("producer.in");
    std::fs::write(&consumer_in, "c1").unwrap();
    std::fs::write(&producer_in, "p1").unwrap();

    let consumer_o = format!("{}/consumer.o", dir.path().display());
    let producer_pcm = format!("{}/producer.pcm", dir.path().display());
    let dd_consumer = escape_ninja_literal(&escape_dyndep_path(&consumer_o));
    let dd_producer = escape_ninja_literal(&escape_dyndep_path(&producer_pcm));

    let manifest = crate::parser::parse(&format!(
        r#"dir = {d}
rule gen_dd
  command = printf 'ninja_dyndep_version = 1\nbuild {dd_consumer}: dyndep | {dd_producer}\n' > "$dir/mod.dd"
rule gen_pcm
  command = cp "$dir/producer.in" "$dir/producer.pcm"
rule cc
  command = printf '%s:%s' "$$(cat "$dir/consumer.in")" "$$(cat "$dir/producer.pcm")" > "$dir/consumer.o"
build $dir/mod.dd: gen_dd $dir/consumer.in
build $dir/producer.pcm: gen_pcm $dir/producer.in
build $dir/consumer.o: cc $dir/consumer.in || $dir/mod.dd
  dyndep = $dir/mod.dd
default $dir/consumer.o
"#
    ))
    .unwrap();
    let graph = Graph::from_manifest(&manifest).unwrap();
    let executor = executor_no_cache(4);
    let mut log = BuildLog::open(dir.path());

    let stats = executor
        .run_with_log(&graph, &[consumer_o.as_str()], Some(&mut log))
        .unwrap();
    assert_eq!(stats.finished, 3);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("consumer.o")).unwrap(),
        "c1:p1"
    );

    let mut mcache = MtimeCache::new();
    assert!(quick_uptodate_check(
        &graph,
        &[consumer_o.as_str()],
        &log,
        &mut mcache
    ));
    assert!(!graph.get_node(&consumer_o).unwrap().needs_rebuild());

    // Backdate existing artifacts and modify producer.in so producer.pcm and consumer.o rebuild.
    let base = file_mtime(&dir.path().join("consumer.o")) - Duration::from_secs(60);
    set_mtime(&consumer_in, base - Duration::from_secs(10));
    set_mtime(&dir.path().join("mod.dd"), base);
    set_mtime(&dir.path().join("producer.pcm"), base);
    set_mtime(&dir.path().join("consumer.o"), base);
    std::fs::write(&producer_in, "p2").unwrap();
    set_mtime(&producer_in, base + Duration::from_secs(10));

    let mut mcache2 = MtimeCache::new();
    assert!(!quick_uptodate_check(
        &graph,
        &[consumer_o.as_str()],
        &log,
        &mut mcache2
    ));

    let rebuild = executor
        .run_with_log(&graph, &[consumer_o.as_str()], Some(&mut log))
        .unwrap();
    assert_eq!(rebuild.finished, 2);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("consumer.o")).unwrap(),
        "c1:p2"
    );
    let mut mcache3 = MtimeCache::new();
    assert!(quick_uptodate_check(
        &graph,
        &[consumer_o.as_str()],
        &log,
        &mut mcache3
    ));

    // Touching the dynamic input directly must mark consumer.o dirty in Node::needs_rebuild.
    let latest_consumer = file_mtime(&dir.path().join("consumer.o"));
    set_mtime(
        &dir.path().join("producer.pcm"),
        latest_consumer + Duration::from_secs(5),
    );
    assert!(graph.get_node(&consumer_o).unwrap().needs_rebuild());
}

#[cfg(unix)]
#[test]
fn dyndep_restat_and_extra_implicit_outputs_prune_consumers_and_track_uptodate() {
    let dir = tempfile::tempdir().unwrap();
    let d = ninja_dir_var(dir.path());
    let past = fixed_past_time();
    let mod_in = dir.path().join("mod.in");
    let use_in = dir.path().join("use.in");
    std::fs::write(&mod_in, "v1\n").unwrap();
    std::fs::write(&use_in, "use\n").unwrap();
    set_mtime(&mod_in, past);
    set_mtime(&use_in, past);

    let mod_o = format!("{}/mod.o", dir.path().display());
    let mod_pcm = format!("{}/mod.pcm", dir.path().display());
    let use_o = format!("{}/use.o", dir.path().display());
    let dd_mod_o = escape_ninja_literal(&escape_dyndep_path(&mod_o));
    let dd_mod_pcm = escape_ninja_literal(&escape_dyndep_path(&mod_pcm));
    let dd_use_o = escape_ninja_literal(&escape_dyndep_path(&use_o));

    let manifest = crate::parser::parse(&format!(
        r#"dir = {d}
rule gen_dd
  command = printf 'ninja_dyndep_version = 1\nbuild {dd_mod_o} | {dd_mod_pcm}: dyndep\n  restat = 1\nbuild {dd_use_o}: dyndep | {dd_mod_pcm}\n' > "$dir/shared.dd"
rule build_mod
  command = echo run >> "$dir/mod_runs.txt" && cp "$dir/mod.in" "$dir/mod.o" && if [ ! -f "$dir/mod.pcm" ]; then echo iface > "$dir/mod.pcm"; fi
rule build_use
  command = echo run >> "$dir/use_runs.txt" && cat "$dir/use.in" "$dir/mod.pcm" > "$dir/use.o"
build $dir/shared.dd: gen_dd
build $dir/mod.o: build_mod $dir/mod.in || $dir/shared.dd
  dyndep = $dir/shared.dd
build $dir/use.o: build_use $dir/use.in || $dir/shared.dd
  dyndep = $dir/shared.dd
default $dir/use.o
"#
    ))
    .unwrap();
    let graph = Graph::from_manifest(&manifest).unwrap();
    let executor = executor_no_cache(2);
    let mut log = BuildLog::open(dir.path());

    let stats = executor
        .run_with_log(&graph, &[use_o.as_str()], Some(&mut log))
        .unwrap();
    assert_eq!(stats.finished, 3);
    assert!(dir.path().join("mod.pcm").is_file());
    let mut mcache = MtimeCache::new();
    assert!(quick_uptodate_check(
        &graph,
        &[use_o.as_str()],
        &log,
        &mut mcache
    ));

    // Removing the extra implicit output must invalidate both quick_uptodate_check and needs_rebuild.
    std::fs::remove_file(dir.path().join("mod.pcm")).unwrap();
    assert!(graph.get_node(&mod_o).unwrap().needs_rebuild());
    let mut mcache_missing = MtimeCache::new();
    assert!(!quick_uptodate_check(
        &graph,
        &[use_o.as_str()],
        &log,
        &mut mcache_missing
    ));

    // Restore mod.pcm so everything is clean again before testing restat pruning.
    let restored = executor
        .run_with_log(&graph, &[use_o.as_str()], Some(&mut log))
        .unwrap();
    assert!(restored.finished >= 1);
    let use_runs_before = std::fs::read_to_string(dir.path().join("use_runs.txt"))
        .unwrap()
        .lines()
        .count();

    // Advance mod.in past all outputs; build_mod updates mod.o but preserves mod.pcm mtime,
    // so dyndep restat = 1 must prune use.o and leave the build up-to-date.
    let built_anchor = file_mtime(&dir.path().join("mod.o"))
        .max(file_mtime(&dir.path().join("mod.pcm")))
        .max(file_mtime(&dir.path().join("use.o")));
    std::fs::write(&mod_in, "v2\n").unwrap();
    set_mtime(&mod_in, built_anchor + Duration::from_secs(5));
    let mut mcache_dirty = MtimeCache::new();
    assert!(!quick_uptodate_check(
        &graph,
        &[use_o.as_str()],
        &log,
        &mut mcache_dirty
    ));

    let pruned = executor
        .run_with_log(&graph, &[use_o.as_str()], Some(&mut log))
        .unwrap();
    assert_eq!(pruned.finished, 1);
    let use_runs_after = std::fs::read_to_string(dir.path().join("use_runs.txt"))
        .unwrap()
        .lines()
        .count();
    assert_eq!(
        use_runs_after, use_runs_before,
        "dyndep restat = 1 must prune use.o when mod.pcm is unchanged"
    );

    let mut mcache_clean = MtimeCache::new();
    assert!(quick_uptodate_check(
        &graph,
        &[use_o.as_str()],
        &log,
        &mut mcache_clean
    ));
    let noop = executor
        .run_with_log(&graph, &[use_o.as_str()], Some(&mut log))
        .unwrap();
    assert_eq!(noop.finished, 0);
}

#[cfg(unix)]
#[test]
fn generated_dyndep_with_invalid_version_fails_build() {
    let dir = tempfile::tempdir().unwrap();
    let d = ninja_dir_var(dir.path());
    std::fs::write(dir.path().join("src.c"), "int x;\n").unwrap();

    let manifest = crate::parser::parse(&format!(
        r#"dir = {d}
rule gen_bad
  command = printf 'ninja_dyndep_version = 2.0\n' > "$dir/bad.dd"
rule cc
  command = echo ok > "$dir/out.o"
build $dir/bad.dd: gen_bad
build $dir/out.o: cc $dir/src.c | $dir/bad.dd
  dyndep = $dir/bad.dd
default $dir/out.o
"#
    ))
    .unwrap();
    let graph = Graph::from_manifest(&manifest).unwrap();
    let err = executor_no_cache(2)
        .run(&graph, &[&manifest.defaults[0]])
        .unwrap_err();
    assert!(
        matches!(
            err,
            ExecError::Dyndep(DyndepError::UnsupportedVersion { ref version, .. })
                if version == "2.0"
        ),
        "unexpected error: {err:?}"
    );
}

#[cfg(unix)]
#[test]
fn dyndep_extra_inputs_affect_cache_key() {
    let dir = tempfile::tempdir().unwrap();
    let d = ninja_dir_var(dir.path());
    let out_o = format!("{}/out.o", dir.path().display());
    let dyn_h = format!("{}/dyn.h", dir.path().display());
    std::fs::write(dir.path().join("src.c"), "int main() { return 0; }\n").unwrap();
    std::fs::write(dir.path().join("dyn.h"), "v1").unwrap();
    std::fs::write(
        dir.path().join("mod.dd"),
        format!(
            "ninja_dyndep_version = 1\nbuild {}: dyndep | {}\n",
            escape_dyndep_path(&out_o),
            escape_dyndep_path(&dyn_h)
        ),
    )
    .unwrap();

    let manifest = crate::parser::parse(&format!(
        r#"dir = {d}
rule cc
  command = cp "$dir/dyn.h" "$dir/out.o"
build $dir/out.o: cc $dir/src.c | $dir/mod.dd
  dyndep = $dir/mod.dd
default $dir/out.o
"#
    ))
    .unwrap();
    let graph = Graph::from_manifest(&manifest).unwrap();
    let executor = Executor::new(Config {
        parallelism: 2,
        cache_config: CacheConfig {
            enabled: true,
            cache_dir: dir.path().join("cache"),
            ..Default::default()
        },
        ..Default::default()
    });

    let first = executor.run(&graph, &[out_o.as_str()]).unwrap();
    assert_eq!(first.cache_hits, 0);
    assert_eq!(first.cache_misses, 1);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("out.o")).unwrap(),
        "v1"
    );

    // Changing the dyndep dynamic input must produce a different cache key (miss, not stale v1).
    std::fs::remove_file(dir.path().join("out.o")).unwrap();
    std::fs::write(dir.path().join("dyn.h"), "v2").unwrap();
    let second = executor.run(&graph, &[out_o.as_str()]).unwrap();
    assert_eq!(second.cache_hits, 0);
    assert_eq!(second.cache_misses, 1);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("out.o")).unwrap(),
        "v2"
    );

    // Removing out.o with unchanged dynamic input should hit the cache and restore v2.
    std::fs::remove_file(dir.path().join("out.o")).unwrap();
    let third = executor.run(&graph, &[out_o.as_str()]).unwrap();
    assert_eq!(third.cache_hits, 1);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("out.o")).unwrap(),
        "v2"
    );
}
