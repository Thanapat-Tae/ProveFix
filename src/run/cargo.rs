//! Build test targets with Cargo and run single tests, classifying each result.
//!
//! Building (`cargo test --no-run`) and running are separate steps, so a compile error can never be
//! mistaken for a failing test.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::Value;

use super::process::{self, Cancel, Captured, Exit};

/// Cargo's JSON output must be complete to find every artifact, so it gets a generous limit.
const BUILD_OUTPUT_LIMIT: usize = 64 << 20;
/// Test output keeps its last bytes; libtest's summary is at the end.
const TEST_OUTPUT_LIMIT: usize = 1 << 20;
/// How much of each output stream an attempt keeps for the report.
const OUTPUT_TAIL: usize = 8 << 10;
/// Inherited variables that change how libtest selects, orders or reports tests.
const LIBTEST_ENV: &[&str] = &[
    "RUST_TEST_THREADS",
    "RUST_TEST_NOCAPTURE",
    "RUST_TEST_SHUFFLE",
    "RUST_TEST_SHUFFLE_SEED",
    "RUST_TEST_TIME_UNIT",
    "RUST_TEST_TIME_INTEGRATION",
    "RUST_TEST_TIME_DOCTEST",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Build {
    Compiled,
    /// rustc reported at least one error. Holds the rendered diagnostics.
    CompileError {
        diagnostics: Vec<String>,
    },
    /// Cargo failed without a rustc error, e.g. dependency resolution, an offline dependency that is not
    /// cached, a missing test target or a failing build script. Holds the end of Cargo's stderr.
    CargoError {
        detail: String,
    },
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestOutcome {
    Passed,
    /// The test ran and failed: an assertion or other panic inside the test.
    Failed,
    /// The test binary ended without a consistent libtest result: abort, crash, `process::exit`, or a signal.
    Crashed {
        exit: Exit,
    },
    TimedOut,
    /// Zero tests ran: the name matched nothing, or matched an ignored test.
    NotRun {
        ignored: bool,
    },
    /// The build produced no test executable for the selected file.
    TargetMissing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    pub outcome: TestOutcome,
    pub elapsed: Duration,
    /// The last bytes of stdout and stderr, decoded lossily.
    pub stdout: String,
    pub stderr: String,
    /// The output exceeded the capture limit or could not be read to its end.
    pub output_truncated: bool,
}

/// A test executable produced by the build.
#[derive(Debug, Clone)]
pub(crate) struct Artifact {
    pub target: String,
    pub src_path: PathBuf,
    pub executable: PathBuf,
    pub manifest_dir: PathBuf,
}

pub(crate) struct Built {
    pub build: Build,
    pub elapsed: Duration,
    pub artifacts: Vec<Artifact>,
    /// Directories Cargo would put on the dynamic library search path when running the tests.
    pub library_dirs: Vec<PathBuf>,
}

/// Build the named test targets of the package at `worktree`.
///
/// Cargo runs from `cwd`, outside the worktree, so configuration inside the candidate (`.cargo/config.toml`,
/// `rust-toolchain.toml`) is not read. The toolchain is pinned and the network is not used. Debug
/// assertions and overflow checks are forced on for every package, which also overrides package-level
/// profile settings in the candidate's manifest.
pub(crate) fn build(
    worktree: &Path,
    cwd: &Path,
    target_dir: &Path,
    targets: &BTreeSet<String>,
    toolchain: Option<&str>,
    timeout: Duration,
    cancel: Cancel,
) -> io::Result<Built> {
    let manifest = worktree.join("Cargo.toml");
    let cargo = |args: &[&str]| {
        let mut cmd = Command::new("cargo");
        cmd.current_dir(cwd)
            .args(args)
            .arg("--manifest-path")
            .arg(&manifest)
            .env("CARGO_TARGET_DIR", target_dir)
            .env("CARGO_TERM_COLOR", "never")
            .env("CARGO_INCREMENTAL", "0");
        if let Some(toolchain) = toolchain {
            cmd.env("RUSTUP_TOOLCHAIN", toolchain);
        }
        cmd
    };

    // Package names are needed to override package-level profile settings, which beat `[profile.*]`.
    let metadata = process::run(
        &mut cargo(&["metadata", "--offline", "--format-version", "1"]),
        timeout,
        BUILD_OUTPUT_LIMIT,
        cancel,
    )?;
    let Some(packages) = package_names(&metadata) else {
        let build = match metadata.exit {
            Exit::TimedOut => Build::TimedOut,
            _ => Build::CargoError {
                detail: tail(&metadata.stderr),
            },
        };
        return Ok(Built {
            build,
            elapsed: metadata.elapsed,
            artifacts: Vec::new(),
            library_dirs: Vec::new(),
        });
    };
    // A file, not `KEY=VALUE` arguments, so the command line stays short however many packages there are.
    let config = target_dir.with_extension("toml");
    std::fs::write(&config, forced_checks(&packages))?;

    let mut cmd = cargo(&["test", "--no-run", "--offline", "--message-format=json"]);
    cmd.arg("--config").arg(&config);
    for target in targets {
        cmd.arg("--test").arg(target);
    }
    let out = process::run(&mut cmd, timeout, BUILD_OUTPUT_LIMIT, cancel)?;
    let mut built = classify_build(&out, target_dir);
    built.elapsed += metadata.elapsed;
    built
        .library_dirs
        .extend(toolchain_library_dir(cwd, toolchain));
    Ok(built)
}

/// Names of every package in the dependency graph, from `cargo metadata`; `None` if it failed.
fn package_names(out: &Captured) -> Option<BTreeSet<String>> {
    if out.exit != Exit::Code(0) || out.truncated {
        return None;
    }
    let metadata: Value = serde_json::from_slice(&out.stdout).ok()?;
    metadata["packages"]
        .as_array()?
        .iter()
        .map(|p| p["name"].as_str().map(str::to_owned))
        .collect()
}

/// Cargo configuration that turns debug assertions and overflow checks on in the `dev` and `test` profiles,
/// for all packages and for each named package.
fn forced_checks(packages: &BTreeSet<String>) -> String {
    let settings = "debug-assertions = true\noverflow-checks = true\n";
    let mut config = String::new();
    for profile in ["dev", "test"] {
        config.push_str(&format!("[profile.{profile}]\n{settings}"));
        config.push_str(&format!("[profile.{profile}.package.\"*\"]\n{settings}"));
        for name in packages {
            // Package names are limited to ASCII letters, digits, `-` and `_`; `{:?}` quotes them for TOML.
            config.push_str(&format!("[profile.{profile}.package.{name:?}]\n{settings}"));
        }
    }
    config
}

/// The toolchain's own library directory, where the standard library's dynamic libraries live.
fn toolchain_library_dir(cwd: &Path, toolchain: Option<&str>) -> Option<PathBuf> {
    let mut cmd = Command::new("rustc");
    cmd.current_dir(cwd)
        .args(["--print", "target-libdir"])
        .stdin(std::process::Stdio::null());
    if let Some(toolchain) = toolchain {
        cmd.env("RUSTUP_TOOLCHAIN", toolchain);
    }
    let out = cmd.output().ok().filter(|o| o.status.success())?;
    let dir = String::from_utf8(out.stdout).ok()?;
    Some(PathBuf::from(dir.trim()))
}

fn classify_build(out: &Captured, target_dir: &Path) -> Built {
    let mut diagnostics = Vec::new();
    let mut artifacts = Vec::new();
    let mut library_dirs = Vec::new();
    let mut finished = false;
    for line in out.stdout.split(|&b| b == b'\n') {
        let Ok(msg) = serde_json::from_slice::<Value>(line.trim_ascii()) else {
            continue;
        };
        match msg["reason"].as_str() {
            Some("compiler-message") if msg["message"]["level"] == "error" => {
                let rendered = msg["message"]["rendered"].as_str();
                let text = rendered.or(msg["message"]["message"].as_str());
                diagnostics.push(text.unwrap_or_default().to_owned());
            }
            Some("compiler-artifact") => {
                artifacts.extend(test_artifact(&msg));
                // Directories of dynamic libraries built for the tests, such as `dylib` dependencies.
                let files = msg["filenames"].as_array().into_iter().flatten();
                for file in files.filter_map(Value::as_str) {
                    if [".dll", ".so", ".dylib"].iter().any(|x| file.ends_with(x)) {
                        library_dirs.extend(Path::new(file).parent().map(Path::to_owned));
                    }
                }
            }
            Some("build-script-executed") => {
                // Like Cargo, keep only link search paths inside the target directory.
                let paths = msg["linked_paths"].as_array().into_iter().flatten();
                for path in paths.filter_map(Value::as_str) {
                    let path = Path::new(path.split_once('=').map_or(path, |(_, p)| p));
                    if path.starts_with(target_dir) {
                        library_dirs.push(path.to_owned());
                    }
                }
            }
            Some("build-finished") => finished = msg["success"] == true,
            _ => {}
        }
    }
    library_dirs.sort();
    library_dirs.dedup();
    let build = match out.exit {
        Exit::TimedOut => Build::TimedOut,
        _ if out.truncated => Build::CargoError {
            detail: "Cargo's output exceeded the capture limit".to_owned(),
        },
        Exit::Code(0) if finished => Build::Compiled,
        _ if !diagnostics.is_empty() => Build::CompileError { diagnostics },
        _ => Build::CargoError {
            detail: tail(&out.stderr),
        },
    };
    Built {
        build,
        elapsed: out.elapsed,
        artifacts,
        library_dirs,
    }
}

fn test_artifact(msg: &Value) -> Option<Artifact> {
    let is_test = msg["target"]["kind"]
        .as_array()?
        .iter()
        .any(|k| k == "test");
    if !is_test || msg["profile"]["test"] != true {
        return None;
    }
    Some(Artifact {
        target: msg["target"]["name"].as_str()?.to_owned(),
        src_path: msg["target"]["src_path"].as_str()?.into(),
        executable: msg["executable"].as_str()?.into(),
        manifest_dir: Path::new(msg["manifest_path"].as_str()?)
            .parent()?
            .to_owned(),
    })
}

/// The variable through which the platform's loader finds dynamic libraries, as Cargo sets it.
const LIBRARY_PATH_VAR: &str = if cfg!(windows) {
    "PATH"
} else if cfg!(target_os = "macos") {
    "DYLD_FALLBACK_LIBRARY_PATH"
} else {
    "LD_LIBRARY_PATH"
};

/// Run one test, by exact name, in its own process. Like `cargo test`, the executable's directory and
/// `library_dirs` are put in front of the dynamic library search path.
pub(crate) fn run_test(
    artifact: &Artifact,
    library_dirs: &[PathBuf],
    name: &str,
    timeout: Duration,
    cancel: Cancel,
) -> io::Result<Attempt> {
    let mut search: Vec<PathBuf> = artifact
        .executable
        .parent()
        .map(Path::to_owned)
        .into_iter()
        .collect();
    search.extend(library_dirs.iter().cloned());
    search.extend(std::env::split_paths(
        &std::env::var_os(LIBRARY_PATH_VAR).unwrap_or_default(),
    ));
    let search = std::env::join_paths(search).map_err(io::Error::other)?;

    let mut cmd = Command::new(&artifact.executable);
    cmd.args([name, "--exact", "--test-threads=1", "--color", "never"])
        .current_dir(&artifact.manifest_dir)
        .env("CARGO_MANIFEST_DIR", &artifact.manifest_dir)
        .env(LIBRARY_PATH_VAR, search)
        .env("RUST_BACKTRACE", "0");
    for var in LIBTEST_ENV {
        cmd.env_remove(var);
    }
    let out = process::run(&mut cmd, timeout, TEST_OUTPUT_LIMIT, cancel)?;
    Ok(Attempt {
        outcome: classify_test(out.exit, &out.stdout),
        elapsed: out.elapsed,
        stdout: tail(&out.stdout),
        stderr: tail(&out.stderr),
        output_truncated: out.truncated,
    })
}

/// Counts from libtest's final `test result:` line.
#[derive(Debug, PartialEq, Eq)]
struct Summary {
    passed: u64,
    failed: u64,
    ignored: u64,
}

fn classify_test(exit: Exit, stdout: &[u8]) -> TestOutcome {
    let summary = parse_summary(stdout);
    match (exit, summary) {
        (Exit::TimedOut, _) => TestOutcome::TimedOut,
        (Exit::Code(0), Some(s)) if s.passed == 1 && s.failed == 0 => TestOutcome::Passed,
        (Exit::Code(0), Some(s)) if s.passed == 0 && s.failed == 0 => TestOutcome::NotRun {
            ignored: s.ignored > 0,
        },
        // libtest exits with 101 when a test failed.
        (Exit::Code(101), Some(s)) if s.passed == 0 && s.failed == 1 => TestOutcome::Failed,
        (exit, _) => TestOutcome::Crashed { exit },
    }
}

fn parse_summary(stdout: &[u8]) -> Option<Summary> {
    let text = String::from_utf8_lossy(stdout);
    let line = text
        .lines()
        .rev()
        .find_map(|l| l.trim_end().strip_prefix("test result: "))?;
    let count = |word: &str| {
        line.split([';', '.'])
            .filter_map(
                |part| match part.split_whitespace().collect::<Vec<_>>()[..] {
                    [n, w] if w == word => n.parse().ok(),
                    _ => None,
                },
            )
            .next()
    };
    Some(Summary {
        passed: count("passed")?,
        failed: count("failed")?,
        ignored: count("ignored")?,
    })
}

fn tail(bytes: &[u8]) -> String {
    let start = bytes.len().saturating_sub(OUTPUT_TAIL);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &[u8] = b"\nrunning 1 test\ntest t ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.00s\n\n";
    const FAILED: &[u8] = b"running 1 test\ntest t ... FAILED\n\nfailures:\n\n---- t stdout ----\npanicked\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n";
    const NONE: &[u8] = b"running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 0.00s\n";
    const IGNORED: &[u8] = b"running 1 test\ntest t ... ignored\n\ntest result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";

    #[test]
    fn classifies_libtest_results() {
        assert_eq!(classify_test(Exit::Code(0), OK), TestOutcome::Passed);
        assert_eq!(classify_test(Exit::Code(101), FAILED), TestOutcome::Failed);
        assert_eq!(
            classify_test(Exit::Code(0), NONE),
            TestOutcome::NotRun { ignored: false }
        );
        assert_eq!(
            classify_test(Exit::Code(0), IGNORED),
            TestOutcome::NotRun { ignored: true }
        );
        assert_eq!(classify_test(Exit::TimedOut, OK), TestOutcome::TimedOut);
    }

    #[test]
    fn inconsistent_results_are_crashes() {
        // An exit code that contradicts the summary, or no summary at all.
        for (exit, out) in [
            (Exit::Code(101), OK),
            (Exit::Code(0), FAILED),
            (Exit::Code(0), b"running 1 test\n".as_slice()),
            (Exit::Code(-1073740791), b"running 1 test\n".as_slice()),
            (Exit::Signal(6), b"".as_slice()),
        ] {
            assert_eq!(classify_test(exit, out), TestOutcome::Crashed { exit });
        }
    }

    #[test]
    fn uses_the_last_summary_line() {
        let mut out = b"test result: ok. 1 passed; 0 failed; 0 ignored;\n".to_vec();
        out.extend_from_slice(FAILED);
        assert_eq!(classify_test(Exit::Code(101), &out), TestOutcome::Failed);
    }
}
