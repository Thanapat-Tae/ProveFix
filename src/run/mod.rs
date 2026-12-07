//! Differential execution: run the candidate's regression tests against the baseline and the candidate.
//!
//! 1. Resolve both commits and read the candidate's `tests/` inventory. Validate it and the selected tests
//!    before anything is checked out.
//! 2. Check out both commits as temporary worktrees. Replace each one's `tests/` with the candidate's
//!    tests, byte for byte, and verify the result against the inventory.
//! 3. Build the selected test targets on each side, then run each selected test in its own process.
//! 4. Verify the overlay again after the builds and after the runs, and remove the worktrees.
//!
//! **Not a sandbox.** Build scripts, procedural macros and tests from the candidate run with the user's
//! rights. Running Cargo offline and outside the worktree keeps candidate configuration out of the
//! *build settings*. It does not contain hostile code.

mod cargo;
mod overlay;
mod process;
mod worktree;

use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::diff::{self, CommitId, Inventory, TESTS_DIR};

pub use cargo::{Attempt, Build, TestOutcome};
pub use process::Exit;
pub use worktree::{CleanupReport, Leftover};

/// One test: the file under `tests/` that is a Cargo test target, and the test's full name in that target.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TestSelector {
    /// `tests/<target>.rs` or `tests/<target>/main.rs`.
    pub path: String,
    /// The name libtest prints, e.g. `doubles` or `module::doubles`.
    pub name: String,
}

impl TestSelector {
    pub fn new(path: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            name: name.into(),
        }
    }

    /// The Cargo target name for the selector's file.
    fn target(&self) -> Option<&str> {
        let rest = self.path.strip_prefix("tests/")?;
        let target = match rest.strip_suffix("/main.rs") {
            Some(dir) => dir,
            None => rest.strip_suffix(".rs")?,
        };
        (!target.is_empty() && !target.contains('/')).then_some(target)
    }
}

impl fmt::Display for TestSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}::{}", self.path, self.name)
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub repo: PathBuf,
    pub base: String,
    pub candidate: String,
    pub tests: Vec<TestSelector>,
    /// Limit for each run of one test.
    pub test_timeout: Duration,
    /// Limit for building one side.
    pub build_timeout: Duration,
    /// How often each test runs on each side; differing results show flakiness.
    pub repeat: NonZeroU32,
    /// When set, the run stops: running processes are killed, the worktrees are removed and
    /// [`execute`] returns [`Error::Interrupted`]. See [`install_interrupt_handler`].
    pub cancel: Option<Arc<AtomicBool>>,
    /// Keep the worktrees and build output instead of removing them (not after an interruption). They stay
    /// registered and locked in the repository until removed with the commands in the cleanup report.
    pub keep_worktrees: bool,
}

impl Options {
    pub fn new(
        repo: impl Into<PathBuf>,
        base: impl Into<String>,
        candidate: impl Into<String>,
        tests: Vec<TestSelector>,
    ) -> Self {
        Self {
            repo: repo.into(),
            base: base.into(),
            candidate: candidate.into(),
            tests,
            test_timeout: Duration::from_secs(300),
            build_timeout: Duration::from_secs(1800),
            repeat: NonZeroU32::new(2).expect("non-zero"),
            cancel: None,
            keep_worktrees: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Baseline,
    Candidate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    AfterBuild,
    AfterTests,
}

/// The overlaid tests no longer matched the candidate inventory, e.g. because a build script rewrote them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tamper {
    pub worktree: Side,
    pub stage: Stage,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestRun {
    pub selector: TestSelector,
    /// One entry per repeat; a single `TargetMissing` entry when the build produced no executable.
    pub attempts: Vec<Attempt>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideRun {
    pub commit: CommitId,
    pub build: Build,
    pub build_time: Duration,
    /// Empty unless the build compiled.
    pub tests: Vec<TestRun>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timings {
    /// Resolving, validating, creating worktrees and overlaying the tests.
    pub prepare: Duration,
    pub cleanup: Duration,
    pub total: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Execution {
    pub baseline: SideRun,
    pub candidate: SideRun,
    /// The candidate's `tests/` inventory, overlaid identically on both sides.
    pub tests: Inventory,
    /// The toolchain pinned for both builds, if rustup manages the toolchain.
    pub toolchain: Option<String>,
    /// Empty unless the overlay changed during the run. Any entry invalidates the run.
    pub tamper: Vec<Tamper>,
    pub cleanup: CleanupReport,
    pub timings: Timings,
}

#[derive(Debug)]
pub enum Error {
    Diff(diff::Error),
    /// The candidate's test tree holds a path that cannot be reproduced exactly on every platform.
    UnsupportedTestPath {
        path: String,
        reason: String,
    },
    InvalidSelector {
        selector: TestSelector,
        reason: String,
    },
    NoTestsSelected,
    Io {
        context: String,
        source: io::Error,
    },
    /// The overlay did not match the candidate inventory before anything ran.
    Overlay {
        worktree: Side,
        detail: String,
    },
    /// [`Options::cancel`] was set. Everything the run created has been removed, as far as possible.
    Interrupted,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Diff(e) => e.fmt(f),
            Error::UnsupportedTestPath { path, reason } => {
                write!(f, "unsupported test path {path:?}: {reason}")
            }
            Error::InvalidSelector { selector, reason } => {
                write!(f, "invalid test selector {selector}: {reason}")
            }
            Error::NoTestsSelected => f.write_str("no tests selected"),
            Error::Io { context, source } => write!(f, "{context}: {source}"),
            Error::Interrupted => f.write_str("interrupted"),
            Error::Overlay { worktree, detail } => {
                write!(
                    f,
                    "test overlay in the {worktree:?} worktree does not match: {detail}"
                )
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Diff(e) => Some(e),
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// What a run that stopped with an error had established before it stopped. Nothing here was assessed; it
/// is kept so a report can show it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Partial {
    pub baseline: Option<CommitId>,
    pub candidate: Option<CommitId>,
    /// The candidate's test inventory, once read (even if it was then rejected).
    pub tests: Option<Inventory>,
    pub toolchain: Option<String>,
    /// Sides whose build finished, in run order, each with the test runs completed before the stop.
    pub sides: Vec<(Side, SideRun)>,
    pub tamper: Vec<Tamper>,
    /// `None` if the run stopped before it created its directory, so there was nothing to clean up.
    pub cleanup: Option<CleanupReport>,
}

/// A run that stopped with an error, and what it had established.
#[derive(Debug)]
pub struct Failure {
    pub error: Error,
    /// Boxed: it is large, and errors are passed around by value.
    pub partial: Box<Partial>,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for Failure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl From<diff::Error> for Error {
    fn from(e: diff::Error) -> Self {
        Error::Diff(e)
    }
}

fn io_error(context: impl Into<String>) -> impl FnOnce(io::Error) -> Error {
    let context = context.into();
    move |source| {
        if process::is_cancelled(&source) {
            Error::Interrupted
        } else {
            Error::Io { context, source }
        }
    }
}

fn check_cancel(opts: &Options) -> Result<(), Error> {
    match &opts.cancel {
        Some(flag) if flag.load(Ordering::SeqCst) => Err(Error::Interrupted),
        _ => Ok(()),
    }
}

/// Install a process-wide handler for Ctrl-C (and Ctrl-Break and console close on Windows, SIGINT and
/// SIGTERM on Unix) and return the flag it sets, for [`Options::cancel`]. The process is then no longer
/// ended by those signals; the caller must stop on its own after [`Error::Interrupted`].
pub fn install_interrupt_handler() -> io::Result<Arc<AtomicBool>> {
    process::install_interrupt_handler()
}

/// Run the selected tests against both commits. See the module documentation.
pub fn execute(opts: &Options) -> Result<Execution, Failure> {
    let start = Instant::now();
    let mut partial = Partial::default();
    let mut workspace = None;
    let result = run_stages(opts, start, &mut partial, &mut workspace);
    let cleanup_start = Instant::now();
    let keep = opts.keep_worktrees && !matches!(result, Err(Error::Interrupted));
    let cleanup = workspace
        .as_mut()
        .map(|w| if keep { w.retain() } else { w.cleanup() });
    let cleanup_time = cleanup_start.elapsed();
    let prepare = match result {
        Ok(prepare) => prepare,
        Err(error) => {
            partial.cleanup = cleanup;
            return Err(Failure {
                error,
                partial: Box::new(partial),
            });
        }
    };
    let mut sides = partial.sides.into_iter().map(|(_, side)| side);
    let (Some(baseline), Some(candidate)) = (sides.next(), sides.next()) else {
        unreachable!("a successful run built both sides");
    };
    Ok(Execution {
        baseline,
        candidate,
        tests: partial.tests.expect("set before building"),
        toolchain: partial.toolchain,
        tamper: partial.tamper,
        cleanup: cleanup.expect("a successful run created its directory"),
        timings: Timings {
            prepare,
            cleanup: cleanup_time,
            total: start.elapsed(),
        },
    })
}

/// Everything except cleanup. Records each result in `partial` as soon as it is known, so a failure part-way
/// still reports it. Returns the preparation time.
fn run_stages(
    opts: &Options,
    start: Instant,
    partial: &mut Partial,
    workspace: &mut Option<worktree::Workspace>,
) -> Result<Duration, Error> {
    let base = diff::resolve_commit(&opts.repo, &opts.base)?;
    partial.baseline = Some(base.clone());
    let candidate = diff::resolve_commit(&opts.repo, &opts.candidate)?;
    partial.candidate = Some(candidate.clone());
    let tests = diff::test_inventory(&opts.repo, &candidate)?;
    partial.tests = Some(tests.clone());
    overlay::validate(&tests)
        .map_err(|(path, reason)| Error::UnsupportedTestPath { path, reason })?;
    let targets = check_selectors(&opts.tests, &tests)?;
    let blobs = overlay::read_blobs(&opts.repo, &tests)?;
    check_cancel(opts)?;

    let workspace = workspace.insert(
        worktree::Workspace::create(&opts.repo)
            .map_err(io_error("cannot create the run directory"))?,
    );
    partial.toolchain = trusted_toolchain(workspace.root());
    let mut worktrees = Vec::new();
    for (side, commit) in [(Side::Baseline, &base), (Side::Candidate, &candidate)] {
        let name = side_name(side);
        check_cancel(opts)?;
        let path = workspace.add(name, commit, opts.build_timeout, opts.cancel.as_deref())?;
        overlay::write(&path, &blobs, &tests).map_err(io_error(format!(
            "cannot write the tests into the {name} worktree"
        )))?;
        overlay::verify(&opts.repo, &path, &tests).map_err(|detail| Error::Overlay {
            worktree: side,
            detail,
        })?;
        worktrees.push((side, commit.clone(), path));
    }
    let prepare = start.elapsed();

    let mut built = Vec::new();
    for (side, commit, path) in &worktrees {
        let target_dir = workspace
            .root()
            .join(format!("target-{}", side_name(*side)));
        let result = cargo::build(
            path,
            workspace.root(),
            &target_dir,
            &targets,
            partial.toolchain.as_deref(),
            opts.build_timeout,
            opts.cancel.as_deref(),
        )
        .map_err(io_error("cannot run cargo"))?;
        partial.sides.push((
            *side,
            SideRun {
                commit: commit.clone(),
                build: result.build.clone(),
                build_time: result.elapsed,
                tests: Vec::new(),
            },
        ));
        built.push(result);
    }
    partial.tamper.extend(check_overlay(
        &opts.repo,
        &worktrees,
        &tests,
        Stage::AfterBuild,
    ));

    for (i, ((_, _, path), built)) in worktrees.iter().zip(&built).enumerate() {
        if built.build != Build::Compiled {
            continue;
        }
        for selector in &opts.tests {
            let run = run_selector(selector, path, built, opts)?;
            partial.sides[i].1.tests.push(run);
        }
    }
    partial.tamper.extend(check_overlay(
        &opts.repo,
        &worktrees,
        &tests,
        Stage::AfterTests,
    ));
    Ok(prepare)
}

fn side_name(side: Side) -> &'static str {
    match side {
        Side::Baseline => "baseline",
        Side::Candidate => "candidate",
    }
}

/// Check that each selector names a test target in the candidate inventory; returns the target names.
fn check_selectors(
    selectors: &[TestSelector],
    tests: &Inventory,
) -> Result<BTreeSet<String>, Error> {
    if selectors.is_empty() {
        return Err(Error::NoTestsSelected);
    }
    let mut targets = BTreeSet::new();
    for selector in selectors {
        let invalid = |reason: &str| Error::InvalidSelector {
            selector: selector.clone(),
            reason: reason.to_owned(),
        };
        if !tests.contains_key(&selector.path) {
            return Err(invalid("the file is not in the candidate's tests"));
        }
        let target = selector.target().ok_or_else(|| {
            invalid(&format!(
                "not a test target; expected {TESTS_DIR}/<name>.rs or {TESTS_DIR}/<name>/main.rs"
            ))
        })?;
        if selector.name.is_empty() || selector.name.starts_with('-') {
            return Err(invalid(
                "the test name must be non-empty and must not start with '-'",
            ));
        }
        targets.insert(target.to_owned());
    }
    Ok(targets)
}

fn run_selector(
    selector: &TestSelector,
    worktree: &Path,
    built: &cargo::Built,
    opts: &Options,
) -> Result<TestRun, Error> {
    let source = worktree.join(&selector.path).canonicalize().ok();
    let artifact = built.artifacts.iter().find(|a| {
        Some(a.target.as_str()) == selector.target() && a.src_path.canonicalize().ok() == source
    });
    let Some(artifact) = artifact.filter(|_| source.is_some()) else {
        let missing = Attempt {
            outcome: TestOutcome::TargetMissing,
            elapsed: Duration::ZERO,
            stdout: String::new(),
            stderr: String::new(),
            output_truncated: false,
        };
        return Ok(TestRun {
            selector: selector.clone(),
            attempts: vec![missing],
        });
    };
    let attempts = (0..opts.repeat.get())
        .map(|_| {
            cargo::run_test(
                artifact,
                &built.library_dirs,
                &selector.name,
                opts.test_timeout,
                opts.cancel.as_deref(),
            )
        })
        .collect::<io::Result<_>>()
        .map_err(io_error(format!("cannot run test {selector}")))?;
    Ok(TestRun {
        selector: selector.clone(),
        attempts,
    })
}

fn check_overlay(
    repo: &Path,
    worktrees: &[(Side, CommitId, PathBuf)],
    tests: &Inventory,
    stage: Stage,
) -> Vec<Tamper> {
    worktrees
        .iter()
        .filter_map(|(side, _, path)| {
            let detail = overlay::verify(repo, path, tests).err()?;
            Some(Tamper {
                worktree: *side,
                stage,
                detail,
            })
        })
        .collect()
}

/// The toolchain to pin for both builds: `RUSTUP_TOOLCHAIN` if set, otherwise rustup's choice for `dir`,
/// which lies outside the repository so that no toolchain file from the candidate applies. `None` when
/// rustup is not available, in which case `cargo` on `PATH` is used as is.
fn trusted_toolchain(dir: &Path) -> Option<String> {
    if let Some(toolchain) = std::env::var("RUSTUP_TOOLCHAIN")
        .ok()
        .filter(|t| !t.is_empty())
    {
        return Some(toolchain);
    }
    let out = Command::new("rustup")
        .args(["show", "active-toolchain"])
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    String::from_utf8(out.stdout)
        .ok()?
        .split_whitespace()
        .next()
        .map(str::to_owned)
}
