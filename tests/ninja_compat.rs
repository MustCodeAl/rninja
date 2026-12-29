//! End-to-end CLI tests for Ninja 1.10 `dyndep`, Ninja 1.11 `|@` validations,
//! and Ninja 1.11.1 version reporting.

use std::path::Path;
use std::process::{Command, Output};

fn rninja(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rninja"))
        .current_dir(dir)
        .env("RNINJA_CACHE_DIR", dir.join("cache"))
        .env("RNINJA_CACHE_ENABLED", "0")
        .args(args)
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn version_flags_report_ninja_1_11_1_and_rninja_0_1_6() {
    let dir = tempfile::tempdir().unwrap();

    let bare = rninja(dir.path(), &["--version"]);
    assert!(bare.status.success(), "stderr: {}", text(&bare.stderr));
    assert_eq!(text(&bare.stdout), "1.11.1\n");

    let verbose = rninja(dir.path(), &["--version", "-v"]);
    assert!(
        verbose.status.success(),
        "stderr: {}",
        text(&verbose.stderr)
    );
    assert_eq!(
        text(&verbose.stdout),
        format!("rninja {} (ninja 1.11.1)\n", env!("CARGO_PKG_VERSION"))
    );

    let tool_json = rninja(dir.path(), &["-t", "version", "--json"]);
    assert!(
        tool_json.status.success(),
        "stderr: {}",
        text(&tool_json.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_str(text(&tool_json.stdout).trim()).unwrap();
    assert_eq!(parsed["ninja_compat"], "1.11.1");
    assert_eq!(parsed["rninja"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn invalid_dyndep_version_exits_nonzero_with_error_message() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("src.c"), "int x;\n").unwrap();
    std::fs::write(
        dir.path().join("mod.dd"),
        "ninja_dyndep_version = 2.0\nbuild out.o: dyndep\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("build.ninja"),
        "rule cc\n  command = echo ok > $out\nbuild out.o: cc src.c | mod.dd\n  dyndep = mod.dd\ndefault out.o\n",
    )
    .unwrap();

    let output = rninja(dir.path(), &[]);
    assert!(!output.status.success(), "expected dyndep failure");
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("unsupported ninja_dyndep_version") && stderr.contains("2.0"),
        "stderr: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn validations_run_in_parallel_and_failing_validation_exits_nonzero() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.in"), "hello\n").unwrap();
    std::fs::write(
        dir.path().join("build.ninja"),
        r#"rule make_a
  command = cp $in $out
rule make_b
  command = cp $in $out
rule validate_a
  command = i=0; while [ ! -f b.out ] && [ "$$i" -lt 100 ]; do sleep 0.05; i=$$((i+1)); done; test -f b.out && echo valid > a.valid
build a.out: make_a a.in |@ a.valid
build b.out: make_b a.out
build a.valid: validate_a a.out
default b.out
"#,
    )
    .unwrap();

    let first = rninja(dir.path(), &["-j", "4"]);
    assert!(first.status.success(), "stderr: {}", text(&first.stderr));
    assert!(dir.path().join("b.out").is_file());
    assert!(dir.path().join("a.valid").is_file());

    let second = rninja(dir.path(), &["-j", "4"]);
    assert!(second.status.success(), "stderr: {}", text(&second.stderr));
    assert_eq!(text(&second.stdout).trim(), "ninja: no work to do.");

    std::fs::write(
        dir.path().join("build.ninja"),
        r#"rule make_a
  command = cp $in $out
rule make_b
  command = cp $in $out
rule fail_val
  command = echo validation failed >&2; exit 1
build a.out: make_a a.in |@ a.valid
build b.out: make_b a.out
build a.valid: fail_val a.out
default b.out
"#,
    )
    .unwrap();
    std::fs::remove_file(dir.path().join("a.valid")).unwrap();

    let failed = rninja(dir.path(), &["-j", "4"]);
    assert!(
        !failed.status.success(),
        "failing validation must fail build"
    );
}

#[cfg(unix)]
#[test]
fn generated_dyndep_with_restat_and_extra_outputs_end_to_end() {
    use std::time::{Duration, SystemTime};

    let dir = tempfile::tempdir().unwrap();
    let past = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let mod_in = dir.path().join("mod.in");
    let use_in = dir.path().join("use.in");
    std::fs::write(&mod_in, "v1\n").unwrap();
    std::fs::write(&use_in, "use\n").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&mod_in)
        .unwrap()
        .set_modified(past)
        .unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&use_in)
        .unwrap()
        .set_modified(past)
        .unwrap();

    std::fs::write(
        dir.path().join("build.ninja"),
        r#"rule gen_dd
  command = printf 'ninja_dyndep_version = 1\nbuild mod.o | mod.pcm: dyndep\n  restat = 1\nbuild use.o: dyndep | mod.pcm\n' > shared.dd
rule build_mod
  command = echo run >> mod_runs.txt && cp mod.in mod.o && if [ ! -f mod.pcm ]; then echo iface > mod.pcm; fi
rule build_use
  command = echo run >> use_runs.txt && cat use.in mod.pcm > use.o
build shared.dd: gen_dd
build mod.o: build_mod mod.in || shared.dd
  dyndep = shared.dd
build use.o: build_use use.in || shared.dd
  dyndep = shared.dd
default use.o
"#,
    )
    .unwrap();

    let first = rninja(dir.path(), &["-j", "2"]);
    assert!(first.status.success(), "stderr: {}", text(&first.stderr));
    assert!(dir.path().join("mod.pcm").is_file());
    assert!(dir.path().join("use.o").is_file());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("use_runs.txt"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    let second = rninja(dir.path(), &["-j", "2"]);
    assert!(second.status.success(), "stderr: {}", text(&second.stderr));
    assert_eq!(text(&second.stdout).trim(), "ninja: no work to do.");

    // Advance mod.in past built outputs; build_mod leaves mod.pcm unchanged so restat prunes use.o.
    let anchor = std::fs::metadata(dir.path().join("mod.o"))
        .unwrap()
        .modified()
        .unwrap()
        .max(
            std::fs::metadata(dir.path().join("use.o"))
                .unwrap()
                .modified()
                .unwrap(),
        );
    std::fs::write(&mod_in, "v2\n").unwrap();
    let future = anchor + Duration::from_secs(5);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&mod_in)
        .unwrap()
        .set_modified(future)
        .unwrap();

    let third = rninja(dir.path(), &["-j", "2"]);
    assert!(third.status.success(), "stderr: {}", text(&third.stderr));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("mod_runs.txt"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("use_runs.txt"))
            .unwrap()
            .lines()
            .count(),
        1,
        "restat = 1 from dyndep must prune use.o when mod.pcm is unchanged"
    );

    let fourth = rninja(dir.path(), &["-j", "2"]);
    assert!(fourth.status.success(), "stderr: {}", text(&fourth.stderr));
    assert_eq!(text(&fourth.stdout).trim(), "ninja: no work to do.");
}
