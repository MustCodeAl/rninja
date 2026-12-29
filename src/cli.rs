use clap::Parser;
use thiserror::Error;

use crate::graph::{DupeEdgeAction, GraphOptions};

/// Errors raised while validating `-d` debug modes or `-w` warning flags.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    /// Unknown `-d` debugging mode name.
    #[error("unknown debug setting '{mode}'")]
    UnknownDebugMode {
        /// Unrecognized debug setting passed to `-d`.
        mode: String,
    },
    /// Unknown `-w` warning flag name.
    #[error("unknown warning flag '{flag}'")]
    UnknownWarningFlag {
        /// Unrecognized flag passed to `-w`.
        flag: String,
    },
    /// Recognized `-w` warning flag that `rninja` intentionally rejects.
    #[error("warning flag '{flag}' is not supported: {reason}")]
    UnsupportedWarningFlag {
        /// Flag passed to `-w`.
        flag: &'static str,
        /// Explanation of why the flag is rejected.
        reason: &'static str,
    },
}

/// Highest Ninja manifest version whose features `rninja` implements.
///
/// Satisfies CMake (`>= 1.3`, `console` pool `>= 1.5`, C++20 modules `dyndep`
/// `>= 1.10`), Meson (`>= 1.8.2`), and Ninja 1.11 `|@` validation targets.
pub const NINJA_COMPAT_VERSION: &str = "1.11.1";

/// rninja - a drop-in replacement for Ninja with caching
#[derive(Parser, Debug)]
#[command(name = "rninja", disable_version_flag = true, about)]
pub struct Cli {
    /// Print Ninja compatibility version (combine with -v for rninja version)
    #[arg(long = "version")]
    pub version: bool,

    /// Change to DIR before doing anything else
    #[arg(short = 'C', long = "dir", value_name = "DIR")]
    pub dir: Option<std::path::PathBuf>,

    /// Specify input build file [default: build.ninja]
    #[arg(short = 'f', long = "file", value_name = "FILE")]
    pub file: Option<String>,

    /// Run N jobs in parallel (0 means infinity) [default: CPU count]
    #[arg(short = 'j', long = "jobs", value_name = "N")]
    pub jobs: Option<usize>,

    /// Keep going until N jobs fail (0 means infinity) [default: 1]
    #[arg(
        short = 'k',
        long = "keep-going",
        value_name = "N",
        default_value = "1"
    )]
    pub keep_going: usize,

    /// Do not start new jobs if the load average is greater than N
    #[arg(short = 'l', long = "load-average", value_name = "N")]
    pub load_average: Option<f64>,

    /// Dry run (don't run commands but act like they succeeded)
    #[arg(short = 'n', long = "dry-run")]
    pub dry_run: bool,

    /// Show all command lines while building
    #[arg(short = 'v', long = "verbose")]
    pub verbose: bool,

    /// Debugging mode, can be repeated (see -d list for modes)
    #[arg(short = 'd', long = "debug", value_name = "MODE")]
    pub debug: Vec<String>,

    /// Run a subtool (use -t list to list subtools)
    #[arg(short = 't', long = "tool", value_name = "TOOL")]
    pub tool: Option<String>,

    /// Adjust warnings, can be repeated (use -w list to list flags)
    #[arg(short = 'w', value_name = "FLAG")]
    pub warnings: Vec<String>,

    /// Write Chrome trace output to FILE
    #[arg(long = "trace", value_name = "FILE")]
    pub trace: Option<String>,

    /// Output in JSON format for machine consumption (AI agents, scripts)
    #[arg(long = "json", alias = "machine")]
    pub json: bool,

    /// Disable daemon mode (run in single-shot mode)
    #[arg(long = "no-daemon")]
    pub no_daemon: bool,

    /// Custom daemon socket path
    #[arg(long = "daemon-socket", value_name = "PATH")]
    pub daemon_socket: Option<std::path::PathBuf>,

    /// Targets to build
    #[arg(trailing_var_arg = true)]
    pub targets: Vec<String>,
}

/// Debug modes accepted by `-d`, with the description `-d list` prints.
pub const DEBUG_MODES: &[(&str, &str)] = &[
    ("stats", "print operation counts/timing info"),
    ("explain", "explain what caused a command to execute"),
    (
        "keepdepfile",
        "don't delete depfiles after they're read (rninja always keeps them)",
    ),
];

/// What the `-d` flags ask for, once checked.
#[derive(Debug, PartialEq, Eq)]
pub enum DebugRequest {
    /// Build with the given modes enabled.
    Run,
    /// `-d list`: print the modes and exit.
    List,
}

/// The text `rninja -d list` prints, in Ninja's format.
pub fn debug_modes_list() -> String {
    let mut text = String::from("debugging modes:\n");
    for (mode, description) in DEBUG_MODES {
        text.push_str(&format!("  {:<12} {}\n", mode, description));
    }
    text.push_str("multiple modes can be enabled via -d FOO -d BAR\n");
    text
}

impl Cli {
    /// Check the `-d` modes: `list` asks for the list, and any mode not in
    /// [`DEBUG_MODES`] is an error with Ninja's message.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::UnknownDebugMode`] if any `-d` argument is not listed
    /// in [`DEBUG_MODES`] and is not `"list"`.
    pub fn debug_request(&self) -> Result<DebugRequest, CliError> {
        let mut request = DebugRequest::Run;
        for mode in &self.debug {
            if mode == "list" {
                request = DebugRequest::List;
            } else if !DEBUG_MODES.iter().any(|(known, _)| known == mode) {
                return Err(CliError::UnknownDebugMode {
                    mode: mode.to_owned(),
                });
            }
        }
        Ok(request)
    }
}

/// Warning flags accepted by `-w`, with the description `-w list` prints.
pub const WARNING_FLAGS: &[(&str, &str)] = &[
    ("dupbuild={err,warn}", "multiple build lines for one target"),
    ("phonycycle=err", "phony build statement references itself"),
];

/// The text `rninja -w list` prints, in Ninja's format.
pub fn warning_flags_list() -> String {
    let mut text = String::from("warning flags:\n");
    for (flag, description) in WARNING_FLAGS {
        text.push_str(&format!("  {:<20} {}\n", flag, description));
    }
    text
}

/// What the `-w` flags ask for, once checked.
#[derive(Debug, PartialEq, Eq)]
pub enum WarningRequest {
    /// Load the manifest with these options.
    Run(GraphOptions),
    /// `-w list`: print the flags and exit.
    List,
}

impl Cli {
    /// Check the `-w` flags in order, as Ninja does: `list` asks for the
    /// list, a later `dupbuild=` overrides an earlier one, and any other
    /// flag is an error naming it.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::UnsupportedWarningFlag`] for `phonycycle=warn` or
    /// [`CliError::UnknownWarningFlag`] for any unrecognized `-w` flag.
    pub fn warning_request(&self) -> Result<WarningRequest, CliError> {
        let mut options = GraphOptions::default();
        for flag in &self.warnings {
            match flag.as_str() {
                "list" => return Ok(WarningRequest::List),
                "dupbuild=err" => options.dupe_edge_action = DupeEdgeAction::Error,
                "dupbuild=warn" => options.dupe_edge_action = DupeEdgeAction::Warn,
                // rninja always reports a phony target that names itself as
                // a dependency cycle, which is what phonycycle=err asks for.
                "phonycycle=err" => {}
                "phonycycle=warn" => {
                    return Err(CliError::UnsupportedWarningFlag {
                        flag: "phonycycle=warn",
                        reason: "rninja always reports a phony target that names itself as a dependency cycle",
                    });
                }
                other => {
                    return Err(CliError::UnknownWarningFlag {
                        flag: other.to_owned(),
                    });
                }
            }
        }
        Ok(WarningRequest::Run(options))
    }

    fn debug_mode(&self, mode: &str) -> bool {
        self.debug.iter().any(|m| m == mode)
    }

    /// Check if explain mode is enabled via -d
    pub fn explain(&self) -> bool {
        self.debug_mode("explain")
    }

    /// Check if stats mode is enabled via -d
    pub fn stats(&self) -> bool {
        self.debug_mode("stats")
    }

    /// Format version output for `--version` (or `--version -v`).
    pub fn version_output(&self) -> String {
        if self.verbose {
            format!(
                "rninja {} (ninja {})\n",
                env!("CARGO_PKG_VERSION"),
                NINJA_COMPAT_VERSION
            )
        } else {
            format!("{}\n", NINJA_COMPAT_VERSION)
        }
    }

    /// Resolve effective job parallelism honoring `-j`, `mbx` scheduler slots,
    /// and `CMAKE_BUILD_PARALLEL_LEVEL`.
    pub fn effective_parallelism(&self) -> usize {
        resolve_parallelism(self.jobs, |k| std::env::var(k).ok(), num_cpus::get())
    }
}

/// Parse a positive job count from an optional environment variable value.
fn parse_positive_jobs(val: Option<String>) -> Option<usize> {
    val.and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
}

/// Resolve build parallelism from `-j`, `mbx` scheduler slots, CMake env, or CPU count.
pub(crate) fn resolve_parallelism<F>(cli_jobs: Option<usize>, get_env: F, cpu_count: usize) -> usize
where
    F: Fn(&str) -> Option<String>,
{
    let cpus = cpu_count.max(1);
    let mbx_slots = parse_positive_jobs(get_env("MBX_SCHED_BUILD_SLOTS"))
        .or_else(|| parse_positive_jobs(get_env("MBX_SCHED_SLOTS")));

    match cli_jobs {
        Some(0) => mbx_slots.unwrap_or_else(|| cpus.saturating_mul(4)),
        Some(n) => n,
        None => mbx_slots
            .or_else(|| parse_positive_jobs(get_env("CMAKE_BUILD_PARALLEL_LEVEL")))
            .unwrap_or(cpus),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("rninja").chain(args.iter().copied())).unwrap()
    }

    #[test]
    fn debug_can_be_repeated() {
        let cli = parse(&["-d", "explain", "-d", "stats"]);
        assert_eq!(cli.debug, vec!["explain", "stats"]);
        assert!(cli.explain());
        assert!(cli.stats());
        assert_eq!(cli.debug_request(), Ok(DebugRequest::Run));
    }

    #[test]
    fn no_debug_mode_enables_nothing() {
        let cli = parse(&[]);
        assert!(!cli.explain());
        assert!(!cli.stats());
        assert_eq!(cli.debug_request(), Ok(DebugRequest::Run));
    }

    #[test]
    fn debug_list_is_a_request() {
        assert_eq!(
            parse(&["-d", "list"]).debug_request(),
            Ok(DebugRequest::List)
        );
        assert_eq!(
            parse(&["-d", "explain", "-d", "list"]).debug_request(),
            Ok(DebugRequest::List)
        );
    }

    #[test]
    fn debug_list_names_every_mode() {
        let list = debug_modes_list();
        assert!(list.starts_with("debugging modes:\n"));
        for (mode, _) in DEBUG_MODES {
            assert!(list.contains(&format!("  {:<12} ", mode)), "{mode}");
        }
        assert!(list.ends_with("multiple modes can be enabled via -d FOO -d BAR\n"));
    }

    #[test]
    fn unknown_debug_mode_is_an_error() {
        let cli = parse(&["-d", "explain", "-d", "explian"]);
        let err = cli.debug_request().unwrap_err();
        assert_eq!(
            err,
            CliError::UnknownDebugMode {
                mode: "explian".to_string(),
            }
        );
        assert_eq!(err.to_string(), "unknown debug setting 'explian'");
    }

    #[test]
    fn keepdepfile_is_accepted() {
        let cli = parse(&["-d", "keepdepfile"]);
        assert_eq!(cli.debug_request(), Ok(DebugRequest::Run));
    }

    fn run_with(action: DupeEdgeAction) -> Result<WarningRequest, CliError> {
        Ok(WarningRequest::Run(GraphOptions {
            dupe_edge_action: action,
        }))
    }

    #[test]
    fn no_warning_flag_keeps_dupbuild_err() {
        let cli = parse(&[]);
        assert!(cli.warnings.is_empty());
        assert_eq!(cli.warning_request(), run_with(DupeEdgeAction::Error));
    }

    #[test]
    fn dupbuild_flags_set_the_duplicate_edge_action() {
        assert_eq!(
            parse(&["-w", "dupbuild=warn"]).warning_request(),
            run_with(DupeEdgeAction::Warn)
        );
        assert_eq!(
            parse(&["-w", "dupbuild=err"]).warning_request(),
            run_with(DupeEdgeAction::Error)
        );
    }

    #[test]
    fn warning_flag_can_be_repeated_and_the_last_dupbuild_wins() {
        let cli = parse(&["-w", "dupbuild=warn", "-w", "phonycycle=err"]);
        assert_eq!(cli.warnings, vec!["dupbuild=warn", "phonycycle=err"]);
        assert_eq!(cli.warning_request(), run_with(DupeEdgeAction::Warn));

        let cli = parse(&["-w", "dupbuild=warn", "-w", "dupbuild=err"]);
        assert_eq!(cli.warning_request(), run_with(DupeEdgeAction::Error));
    }

    #[test]
    fn warning_flag_is_not_a_log_file_path() {
        // -w used to be "--log FILE"; the long form is gone.
        assert!(Cli::try_parse_from(["rninja", "--log", "build.log"]).is_err());
        let err = parse(&["-w", "build.log"]).warning_request().unwrap_err();
        assert_eq!(
            err,
            CliError::UnknownWarningFlag {
                flag: "build.log".to_string(),
            }
        );
        assert_eq!(err.to_string(), "unknown warning flag 'build.log'");
    }

    #[test]
    fn warning_list_is_a_request() {
        assert_eq!(
            parse(&["-w", "list"]).warning_request(),
            Ok(WarningRequest::List)
        );
        assert_eq!(
            parse(&["-w", "dupbuild=warn", "-w", "list"]).warning_request(),
            Ok(WarningRequest::List)
        );
    }

    #[test]
    fn warning_list_names_every_flag() {
        let list = warning_flags_list();
        assert!(list.starts_with("warning flags:\n"));
        for (flag, description) in WARNING_FLAGS {
            assert!(
                list.contains(&format!("  {:<20} {}\n", flag, description)),
                "{flag}"
            );
        }
        assert!(list.contains("dupbuild={err,warn}"));
        assert!(list.contains("phonycycle=err"));
    }

    #[test]
    fn unknown_warning_flag_is_an_error_naming_it() {
        let cli = parse(&["-w", "dupbuild=err", "-w", "dupbuld=warn"]);
        let err = cli.warning_request().unwrap_err();
        assert_eq!(
            err,
            CliError::UnknownWarningFlag {
                flag: "dupbuld=warn".to_string(),
            }
        );
        assert_eq!(err.to_string(), "unknown warning flag 'dupbuld=warn'");
    }

    #[test]
    fn phonycycle_warn_is_rejected_by_name() {
        let err = parse(&["-w", "phonycycle=warn"])
            .warning_request()
            .unwrap_err();
        assert!(err.to_string().contains("'phonycycle=warn'"), "{err}");
    }

    #[test]
    fn version_flag_prints_bare_ninja_compat_version() {
        let cli = parse(&["--version"]);
        assert!(cli.version);
        assert_eq!(NINJA_COMPAT_VERSION, "1.11.1");
        assert_eq!(cli.version_output(), format!("{NINJA_COMPAT_VERSION}\n"));
    }

    #[test]
    fn version_flag_with_verbose_includes_rninja_version() {
        let cli = parse(&["--version", "-v"]);
        assert!(cli.version);
        assert!(cli.verbose);
        assert_eq!(
            cli.version_output(),
            format!(
                "rninja {} (ninja {NINJA_COMPAT_VERSION})\n",
                env!("CARGO_PKG_VERSION")
            )
        );
    }

    #[test]
    fn parallelism_honors_explicit_jobs_over_env() {
        let env = |k: &str| match k {
            "MBX_SCHED_BUILD_SLOTS" => Some("6".to_string()),
            "CMAKE_BUILD_PARALLEL_LEVEL" => Some("4".to_string()),
            _ => None,
        };
        assert_eq!(resolve_parallelism(Some(3), env, 8), 3);
    }

    #[test]
    fn parallelism_prefers_mbx_build_slots_then_slots_then_cmake() {
        assert_eq!(
            resolve_parallelism(
                None,
                |k| match k {
                    "MBX_SCHED_BUILD_SLOTS" => Some("5".to_string()),
                    "MBX_SCHED_SLOTS" => Some("6".to_string()),
                    "CMAKE_BUILD_PARALLEL_LEVEL" => Some("7".to_string()),
                    _ => None,
                },
                8,
            ),
            5
        );
        assert_eq!(
            resolve_parallelism(
                None,
                |k| match k {
                    "MBX_SCHED_SLOTS" => Some("6".to_string()),
                    "CMAKE_BUILD_PARALLEL_LEVEL" => Some("7".to_string()),
                    _ => None,
                },
                8,
            ),
            6
        );
        assert_eq!(
            resolve_parallelism(
                None,
                |k| match k {
                    "CMAKE_BUILD_PARALLEL_LEVEL" => Some("4".to_string()),
                    _ => None,
                },
                8,
            ),
            4
        );
        assert_eq!(resolve_parallelism(None, |_| None, 8), 8);
    }

    #[test]
    fn zero_jobs_never_deadlocks_and_respects_mbx_slots() {
        assert_eq!(
            resolve_parallelism(
                Some(0),
                |k| (k == "MBX_SCHED_BUILD_SLOTS").then(|| "6".to_string()),
                8,
            ),
            6
        );
        assert!(resolve_parallelism(Some(0), |_| None, 8) >= 8);
    }
}
