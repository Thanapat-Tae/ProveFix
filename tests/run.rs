//! Integration tests for the differential execution engine. Each test builds real fixture crates with Cargo.

mod common;

use std::fs;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use common::FixtureRepo;
use provefix::run::{
    self, Build, Error, Execution, Exit, Options, Side, SideRun, Stage, TestOutcome, TestSelector,
};

const BUGGY: &str = "pub fn double(x: u32) -> u32 {\n    x + 1\n}\n";
const FIXED: &str = "pub fn double(x: u32) -> u32 {\n    x * 2\n}\n";
const REGRESSION: &str = "#[test]\nfn doubles() {\n    assert_eq!(fixture::double(3), 6);\n}\n";

struct Case {
    repo: FixtureRepo,
    base: String,
    candidate: String,
}

/// A baseline commit with `base_lib`, and a candidate commit with `candidate_lib` plus `files`.
fn case(base_lib: &str, candidate_lib: &str, files: &[(&str, &str)]) -> Case {
    let mut repo = FixtureRepo::with_crate();
    repo.write("src/lib.rs", base_lib);
    let base = repo.commit("baseline");
    repo.write("src/lib.rs", candidate_lib);
    for (path, contents) in files {
        repo.write(path, contents);
    }
    let candidate = repo.commit("candidate");
    Case {
        repo,
        base,
        candidate,
    }
}

impl Case {
    fn options(&self, selectors: &[(&str, &str)]) -> Options {
        let selectors = selectors
            .iter()
            .map(|(p, n)| TestSelector::new(*p, *n))
            .collect();
        let mut opts = Options::new(self.repo.path(), &self.base, &self.candidate, selectors);
        opts.repeat = NonZeroU32::MIN;
        opts.test_timeout = Duration::from_secs(120);
        opts.build_timeout = Duration::from_secs(600);
        opts
    }

    fn execute(&self, selectors: &[(&str, &str)]) -> Execution {
        self.execute_with(&self.options(selectors))
    }

    fn execute_with(&self, opts: &Options) -> Execution {
        let execution = run::execute(opts).unwrap_or_else(|e| panic!("execute failed: {e}"));
        assert!(
            execution.cleanup.leftovers.is_empty(),
            "{:?}",
            execution.cleanup
        );
        assert!(!execution.cleanup.run_root.exists(), "run root left behind");
        assert_only_main_worktree(&self.repo);
        execution
    }
}

fn assert_only_main_worktree(repo: &FixtureRepo) {
    let list = repo.git(&["worktree", "list", "--porcelain"]);
    assert_eq!(
        list.lines().filter(|l| l.starts_with("worktree ")).count(),
        1,
        "{list}"
    );
    assert!(
        !repo.path().join(".git").join("worktrees").exists(),
        "worktree records left behind"
    );
}

fn outcomes(side: &SideRun) -> Vec<TestOutcome> {
    side.tests
        .iter()
        .flat_map(|t| t.attempts.iter().map(|a| a.outcome.clone()))
        .collect()
}

fn diagnostics(build: &Build) -> String {
    match build {
        Build::CompileError { diagnostics } => diagnostics.join("\n"),
        other => panic!("expected a compile error, got {other:?}"),
    }
}

#[test]
fn failing_then_passing_test_is_reported_on_both_sides() {
    let case = case(BUGGY, FIXED, &[("tests/regression.rs", REGRESSION)]);
    let mut opts = case.options(&[("tests/regression.rs", "doubles")]);
    opts.repeat = NonZeroU32::new(2).unwrap();
    let exec = case.execute_with(&opts);

    assert_eq!(exec.baseline.build, Build::Compiled);
    assert_eq!(exec.candidate.build, Build::Compiled);
    assert_eq!(
        outcomes(&exec.baseline),
        [TestOutcome::Failed, TestOutcome::Failed]
    );
    assert_eq!(
        outcomes(&exec.candidate),
        [TestOutcome::Passed, TestOutcome::Passed]
    );
    let failure = &exec.baseline.tests[0].attempts[0];
    assert!(
        failure.stdout.contains("assertion `left == right` failed"),
        "{}",
        failure.stdout
    );
    assert_eq!(exec.baseline.commit.as_str(), case.base);
    assert_eq!(exec.candidate.commit.as_str(), case.candidate);
    assert_eq!(
        exec.tests.keys().collect::<Vec<_>>(),
        ["tests/regression.rs"]
    );
    assert!(exec.tamper.is_empty(), "{:?}", exec.tamper);

    let t = &exec.timings;
    let test_time: Duration = [&exec.baseline, &exec.candidate]
        .iter()
        .flat_map(|s| {
            s.tests
                .iter()
                .flat_map(|r| r.attempts.iter().map(|a| a.elapsed))
        })
        .sum();
    eprintln!(
        "timings: prepare {:?}, build baseline {:?}, build candidate {:?}, 4 test runs {:?}, cleanup {:?}, total {:?}",
        t.prepare,
        exec.baseline.build_time,
        exec.candidate.build_time,
        test_time,
        t.cleanup,
        t.total
    );
}

#[test]
fn passing_on_both_sides() {
    let case = case(FIXED, FIXED, &[("tests/regression.rs", REGRESSION)]);
    let exec = case.execute(&[("tests/regression.rs", "doubles")]);
    assert_eq!(outcomes(&exec.baseline), [TestOutcome::Passed]);
    assert_eq!(outcomes(&exec.candidate), [TestOutcome::Passed]);
}

#[test]
fn failing_on_both_sides() {
    let case = case(BUGGY, BUGGY, &[("tests/regression.rs", REGRESSION)]);
    let exec = case.execute(&[("tests/regression.rs", "doubles")]);
    assert_eq!(outcomes(&exec.baseline), [TestOutcome::Failed]);
    assert_eq!(outcomes(&exec.candidate), [TestOutcome::Failed]);
}

#[test]
fn baseline_compile_error_is_not_a_test_failure() {
    let candidate_lib = format!("{FIXED}pub fn triple(x: u32) -> u32 {{\n    x * 3\n}}\n");
    let test = "#[test]\nfn triples() {\n    assert_eq!(fixture::triple(2), 6);\n}\n";
    let case = case(BUGGY, &candidate_lib, &[("tests/triple.rs", test)]);
    let exec = case.execute(&[("tests/triple.rs", "triples")]);

    assert!(diagnostics(&exec.baseline.build).contains("triple"));
    assert!(exec.baseline.tests.is_empty());
    assert_eq!(exec.candidate.build, Build::Compiled);
    assert_eq!(outcomes(&exec.candidate), [TestOutcome::Passed]);
}

#[test]
fn candidate_compile_error_is_not_a_test_failure() {
    let broken = "pub fn double(x: u32) -> u32 {\n    x *\n}\n";
    let case = case(BUGGY, broken, &[("tests/regression.rs", REGRESSION)]);
    let exec = case.execute(&[("tests/regression.rs", "doubles")]);

    assert_eq!(outcomes(&exec.baseline), [TestOutcome::Failed]);
    assert!(diagnostics(&exec.candidate.build).contains("src"));
    assert!(exec.candidate.tests.is_empty());
}

#[test]
fn abort_is_a_crash_not_a_failure() {
    let test = "#[test]\nfn aborts() {\n    std::process::abort();\n}\n";
    let case = case(BUGGY, FIXED, &[("tests/crash.rs", test)]);
    let exec = case.execute(&[("tests/crash.rs", "aborts")]);
    for outcome in outcomes(&exec.baseline)
        .into_iter()
        .chain(outcomes(&exec.candidate))
    {
        match outcome {
            TestOutcome::Crashed { exit } => assert_ne!(exit, Exit::Code(101)),
            other => panic!("expected a crash, got {other:?}"),
        }
    }
}

#[test]
fn zero_executed_tests_are_not_run() {
    let test = "#[test]\nfn runs() {}\n\n#[test]\n#[ignore]\nfn later() {}\n";
    let case = case(BUGGY, FIXED, &[("tests/select.rs", test)]);
    let exec = case.execute(&[
        ("tests/select.rs", "no_such_test"),
        ("tests/select.rs", "later"),
        // `--exact` must not match by substring.
        ("tests/select.rs", "run"),
    ]);
    let expected = [
        TestOutcome::NotRun { ignored: false },
        TestOutcome::NotRun { ignored: true },
        TestOutcome::NotRun { ignored: false },
    ];
    assert_eq!(outcomes(&exec.baseline), expected);
    assert_eq!(outcomes(&exec.candidate), expected);
}

/// A candidate whose test starts a copy of itself as a grandchild that writes a heartbeat file, then both
/// loop forever. Returns the case and the directory where each run records its process ids.
fn hanging_case() -> (Case, std::path::PathBuf) {
    let mut repo = FixtureRepo::with_crate();
    let records = repo.path().parent().unwrap().join("processes");
    fs::create_dir(&records).unwrap();
    let base = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
    // The grandchild records `child-<pid>` and then beats in `beat-<pid>`. The test records
    // `parent-<pid>` holding the grandchild's id once the grandchild runs: each run is then ready, with
    // both ids known. The grandchild inherits the output pipes, so a survivor would also hold them open.
    let test = format!(
        r#"use std::time::Duration;

#[test]
fn hangs() {{
    let dir = std::path::Path::new({records:?});
    let pid = std::process::id();
    if std::env::var_os("PF_GRANDCHILD").is_some() {{
        std::fs::write(dir.join(format!("child-{{pid}}")), "").unwrap();
        for beat in 0u64.. {{
            let _ = std::fs::write(dir.join(format!("beat-{{pid}}")), beat.to_string());
            std::thread::sleep(Duration::from_millis(20));
        }}
    }}
    let grandchild = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["hangs", "--exact"])
        .env("PF_GRANDCHILD", "1")
        .spawn()
        .unwrap()
        .id();
    while !dir.join(format!("child-{{grandchild}}")).exists() {{
        std::thread::sleep(Duration::from_millis(10));
    }}
    std::fs::write(dir.join(format!("parent-{{pid}}")), grandchild.to_string()).unwrap();
    loop {{
        std::thread::sleep(Duration::from_millis(20));
    }}
}}
"#
    );
    repo.write("tests/hang.rs", &test);
    let candidate = repo.commit("hanging test");
    let case = Case {
        repo,
        base,
        candidate,
    };
    (case, records)
}

/// The (test, grandchild) process ids of each run that got as far as starting its grandchild.
fn ready_runs(records: &std::path::Path) -> Vec<(u32, u32)> {
    let mut runs = Vec::new();
    for entry in fs::read_dir(records).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        if let Some(parent) = name.strip_prefix("parent-") {
            let child = fs::read_to_string(entry.path()).unwrap();
            runs.push((parent.parse().unwrap(), child.trim().parse().unwrap()));
        }
    }
    runs
}

/// Whether process `pid` exists. A query that fails panics: it must never pass for "the process ended".
fn is_running(pid: u32) -> bool {
    if cfg!(windows) {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .expect("run tasklist");
        assert!(
            out.status.success(),
            "tasklist failed for {pid}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    } else {
        let out = std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .expect("run kill");
        let stderr = String::from_utf8_lossy(&out.stderr);
        // Only "no such process" means it is gone; any other failure (no permission, ...) says nothing.
        assert!(
            out.status.success() || stderr.to_lowercase().contains("no such process"),
            "kill -0 {pid} failed: {stderr}"
        );
        out.status.success()
    }
}

/// Exactly `runs` runs started their test and grandchild, every one of those processes ends within a bound,
/// and no heartbeat moves afterwards.
fn assert_stopped(records: &std::path::Path, runs: usize) {
    // The probe must see a process that certainly runs, or its "not running" means nothing.
    assert!(
        is_running(std::process::id()),
        "the process probe cannot see this test process"
    );
    let ready = ready_runs(records);
    assert_eq!(
        ready.len(),
        runs,
        "runs whose test and grandchild both started: {ready:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    for pid in ready.iter().flat_map(|&(parent, child)| [parent, child]) {
        while is_running(pid) {
            assert!(Instant::now() < deadline, "process {pid} is still running");
            thread::sleep(Duration::from_millis(100));
        }
    }
    let beats = || -> Vec<Option<String>> {
        ready
            .iter()
            .map(|(_, child)| fs::read_to_string(records.join(format!("beat-{child}"))).ok())
            .collect()
    };
    let before = beats();
    thread::sleep(Duration::from_millis(500));
    assert_eq!(before, beats(), "a grandchild is still running");
}

#[test]
fn timeout_kills_the_whole_process_tree() {
    let (case, records) = hanging_case();
    let mut opts = case.options(&[("tests/hang.rs", "hangs")]);
    // Long enough for both processes of a run to start on a loaded machine; `assert_stopped` checks they did.
    opts.test_timeout = Duration::from_secs(10);
    let exec = case.execute_with(&opts);

    for side in [&exec.baseline, &exec.candidate] {
        let attempt = &side.tests[0].attempts[0];
        assert_eq!(attempt.outcome, TestOutcome::TimedOut);
        assert!(
            attempt.elapsed < Duration::from_secs(20),
            "{:?}",
            attempt.elapsed
        );
        // The readers reached end of file, so no process kept the pipes open.
        assert!(!attempt.output_truncated);
    }
    assert_stopped(&records, 2);
}

#[test]
fn checkout_stopped_before_git_records_it_is_cleaned_up() {
    // Re-audit: a checkout killed before git registered the worktree was reported as a leftover ("is not a
    // working tree") and the run root was kept.
    let case = case(BUGGY, FIXED, &[("tests/regression.rs", REGRESSION)]);
    let mut opts = case.options(&[("tests/regression.rs", "doubles")]);
    opts.build_timeout = Duration::ZERO;
    let failure = run::execute(&opts).expect_err("the checkout timed out");
    assert!(failure.to_string().contains("did not finish"), "{failure}");
    let cleanup = failure.partial.cleanup.as_ref().unwrap();
    assert!(cleanup.leftovers.is_empty(), "{cleanup:?}");
    assert!(!cleanup.run_root.exists());
    assert_only_main_worktree(&case.repo);
}

#[test]
fn interruption_stops_a_checkout_in_progress() {
    // Independent audit finding 4: a repository-configured smudge filter runs during checkout. The run must
    // stop when interrupted, not when the filter finishes.
    let mut repo = FixtureRepo::with_crate();
    let dir = repo.path().parent().unwrap().to_owned();
    let started = dir.join("smudge-started");
    let finished = dir.join("smudge-finished");
    let slash = |p: &std::path::Path| p.to_str().unwrap().replace('\\', "/");
    repo.write("tests/regression.rs", REGRESSION)
        .write("src/lib.rs", FIXED)
        .write(".gitattributes", "slow.txt filter=slow\n")
        .write("slow.txt", "slow\n");
    let commit = repo.commit("filtered file");
    repo.git(&[
        "config",
        "filter.slow.smudge",
        &format!(
            ": > '{}'; sleep 30; : > '{}'; cat",
            slash(&started),
            slash(&finished)
        ),
    ]);
    let mut opts = Options::new(
        repo.path(),
        &commit,
        &commit,
        vec![TestSelector::new("tests/regression.rs", "doubles")],
    );
    let flag = Arc::new(AtomicBool::new(false));
    opts.cancel = Some(Arc::clone(&flag));
    let watcher = {
        let started = started.clone();
        thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !started.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            flag.store(true, Ordering::SeqCst);
            Instant::now()
        })
    };
    let result = run::execute(&opts);
    let interrupted_at = watcher.join().unwrap();
    assert!(started.exists(), "the smudge filter never started");
    let failure = result.expect_err("the run was interrupted");
    assert!(matches!(failure.error, Error::Interrupted), "{failure}");
    // Far below the filter's 30 seconds, cleanup included.
    assert!(
        interrupted_at.elapsed() < Duration::from_secs(15),
        "{:?}",
        interrupted_at.elapsed()
    );
    let cleanup = failure.partial.cleanup.as_ref().unwrap();
    assert!(cleanup.leftovers.is_empty(), "{cleanup:?}");
    assert!(!cleanup.run_root.exists());
    assert_only_main_worktree(&repo);
    thread::sleep(Duration::from_secs(1));
    assert!(!finished.exists(), "the smudge filter kept running");
}

#[test]
fn interruption_kills_the_tree_and_removes_the_worktrees() {
    let (case, records) = hanging_case();
    let mut opts = case.options(&[("tests/hang.rs", "hangs")]);
    let flag = Arc::new(AtomicBool::new(false));
    opts.cancel = Some(Arc::clone(&flag));
    let watcher = {
        let records = records.clone();
        thread::spawn(move || {
            // Interrupt once the hanging test and its grandchild are running; give up (and interrupt anyway,
            // so the run ends) if that never happens.
            let deadline = Instant::now() + Duration::from_secs(300);
            let mut ready = false;
            while !ready && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
                ready = !ready_runs(&records).is_empty();
            }
            flag.store(true, Ordering::SeqCst);
            ready
        })
    };
    let start = Instant::now();
    let result = run::execute(&opts);
    assert!(
        watcher.join().unwrap(),
        "the hanging test never started its grandchild"
    );
    let failure = result.expect_err("the run was interrupted");
    assert!(matches!(failure.error, Error::Interrupted), "{failure}");
    // Far below the two-minute test timeout.
    assert!(
        start.elapsed() < Duration::from_secs(60),
        "{:?}",
        start.elapsed()
    );
    assert_only_main_worktree(&case.repo);
    assert_stopped(&records, 1);
    // What was established before the interruption is kept: commits, inventory and both builds. The
    // interrupted test run itself is not recorded.
    let partial = &failure.partial;
    assert_eq!(partial.baseline.as_ref().unwrap().as_str(), case.base);
    assert_eq!(partial.candidate.as_ref().unwrap().as_str(), case.candidate);
    assert!(
        partial
            .tests
            .as_ref()
            .unwrap()
            .contains_key("tests/hang.rs")
    );
    let builds: Vec<(Side, &Build)> = partial.sides.iter().map(|(s, r)| (*s, &r.build)).collect();
    assert_eq!(
        builds,
        [
            (Side::Baseline, &Build::Compiled),
            (Side::Candidate, &Build::Compiled)
        ]
    );
    let cleanup = partial
        .cleanup
        .as_ref()
        .expect("the run directory was cleaned up");
    assert!(cleanup.leftovers.is_empty(), "{cleanup:?}");
    assert!(!cleanup.run_root.exists());

    // A flag that is already set stops the run before anything is checked out.
    let failure = run::execute(&opts).expect_err("the flag is set");
    assert!(matches!(failure.error, Error::Interrupted));
    assert!(failure.partial.cleanup.is_none());
    assert!(failure.partial.sides.is_empty());
    assert_only_main_worktree(&case.repo);
}

#[test]
fn large_output_cannot_deadlock() {
    let test = r#"use std::io::Write;

#[test]
fn floods() {
    let chunk = vec![b'x'; 1 << 20];
    for _ in 0..5 {
        std::io::stdout().write_all(&chunk).unwrap();
        std::io::stderr().write_all(&chunk).unwrap();
    }
}
"#;
    let case = case(BUGGY, FIXED, &[("tests/flood.rs", test)]);
    let exec = case.execute(&[("tests/flood.rs", "floods")]);
    for side in [&exec.baseline, &exec.candidate] {
        let attempt = &side.tests[0].attempts[0];
        assert_eq!(attempt.outcome, TestOutcome::Passed);
        assert!(attempt.output_truncated);
        assert!(attempt.stdout.len() <= 8 << 10);
    }
}

#[test]
fn overlay_is_exact_on_both_sides() {
    let mut repo = FixtureRepo::with_crate();
    // The checkout converts text to CRLF; the overlay must still hold the committed bytes.
    repo.write(".gitattributes", "* text eol=crlf\n")
        .write("tests/stale.rs", "#[test]\nfn stale() {}\n")
        .write(
            "tests/overlay.rs",
            "#[test]\nfn sees_exact_tests() {\n    panic!(\"old version\");\n}\n",
        );
    repo.commit("baseline tests");
    // A second spelling of the test directory, which Cargo on Windows also compiles.
    repo.stage_only("Tests/legacy.rs", "#[test]\nfn legacy() {}\n");
    let base = repo.commit_index("baseline with Tests/");

    let check = r#"use std::fs;
use std::path::Path;

fn collect(dir: &Path, rel: &str, found: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let rel = format!("{rel}/{}", entry.file_name().into_string().unwrap());
        if entry.file_type().unwrap().is_dir() {
            collect(&entry.path(), &rel, found);
        } else {
            found.push(rel);
        }
    }
}

#[test]
fn sees_exact_tests() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let roots: Vec<String> = fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.eq_ignore_ascii_case("tests"))
        .collect();
    assert_eq!(roots, ["tests"]);
    let mut found = Vec::new();
    collect(&root.join("tests"), "tests", &mut found);
    found.sort();
    assert_eq!(found, ["tests/data/bytes.txt", "tests/overlay.rs"]);
    assert_eq!(fs::read(root.join("tests/data/bytes.txt")).unwrap(), b"one\ntwo\n");
}
"#;
    repo.remove("tests/stale.rs")
        .write("tests/overlay.rs", check)
        .write("tests/data/bytes.txt", "one\ntwo\n");
    repo.git(&["rm", "--cached", "--quiet", "Tests/legacy.rs"]);
    let candidate = repo.commit("candidate tests");
    assert!(
        !repo
            .git(&["ls-tree", "-r", "--name-only", &candidate])
            .contains("Tests/")
    );
    let case = Case {
        repo,
        base,
        candidate,
    };
    let exec = case.execute(&[("tests/overlay.rs", "sees_exact_tests")]);

    assert_eq!(
        exec.tests.keys().collect::<Vec<_>>(),
        ["tests/data/bytes.txt", "tests/overlay.rs"]
    );
    let detail = |s: &SideRun| s.tests[0].attempts[0].stdout.clone();
    assert_eq!(
        outcomes(&exec.baseline),
        [TestOutcome::Passed],
        "{}",
        detail(&exec.baseline)
    );
    assert_eq!(
        outcomes(&exec.candidate),
        [TestOutcome::Passed],
        "{}",
        detail(&exec.candidate)
    );
}

#[test]
fn build_script_tampering_with_tests_is_detected() {
    let build = r#"fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let path = std::path::Path::new(&dir).join("tests").join("regression.rs");
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("// rewritten by build.rs\n");
    std::fs::write(&path, text).unwrap();
}
"#;
    let case = case(
        BUGGY,
        FIXED,
        &[("tests/regression.rs", REGRESSION), ("build.rs", build)],
    );
    let exec = case.execute(&[("tests/regression.rs", "doubles")]);

    let tampered: Vec<(Side, Stage)> = exec.tamper.iter().map(|t| (t.worktree, t.stage)).collect();
    assert_eq!(
        tampered,
        [
            (Side::Candidate, Stage::AfterBuild),
            (Side::Candidate, Stage::AfterTests)
        ],
        "{:?}",
        exec.tamper
    );
    assert!(exec.tamper[0].detail.contains("tests/regression.rs"));
}

#[test]
fn candidate_configuration_is_not_trusted() {
    // Either file would break the build if Cargo or rustup read it.
    let case = case(
        BUGGY,
        FIXED,
        &[
            ("tests/regression.rs", REGRESSION),
            (
                "rust-toolchain.toml",
                "[toolchain]\nchannel = \"provefix-no-such-toolchain\"\n",
            ),
            (
                ".cargo/config.toml",
                "[build]\nrustflags = [\"--provefix-no-such-flag\"]\n",
            ),
        ],
    );
    let exec = case.execute(&[("tests/regression.rs", "doubles")]);
    assert_eq!(exec.candidate.build, Build::Compiled);
    assert_eq!(outcomes(&exec.candidate), [TestOutcome::Passed]);
}

/// Run a test that needs debug assertions and overflow checks, with `profiles` appended to the candidate manifest.
fn assert_checks_forced_on(profiles: &str) {
    let lib = format!(
        "{FIXED}pub fn assertions() -> bool {{\n    cfg!(debug_assertions)\n}}\n\npub fn add_u8(a: u8, b: u8) -> u8 {{\n    a + b\n}}\n"
    );
    let manifest = format!(
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n{profiles}"
    );
    let test = "#[test]\nfn checks() {\n    assert!(cfg!(debug_assertions));\n    assert!(fixture::assertions());\n    \
        let overflow = std::panic::catch_unwind(|| fixture::add_u8(std::hint::black_box(255), 1));\n    \
        assert!(overflow.is_err());\n}\n";
    let case = case(
        &lib,
        &lib,
        &[("Cargo.toml", &manifest), ("tests/checks.rs", test)],
    );
    let exec = case.execute(&[("tests/checks.rs", "checks")]);
    assert_eq!(outcomes(&exec.baseline), [TestOutcome::Passed]);
    assert_eq!(
        outcomes(&exec.candidate),
        [TestOutcome::Passed],
        "{}",
        exec.candidate.tests[0].attempts[0].stdout
    );
}

#[test]
fn debug_assertions_and_overflow_checks_are_forced_on() {
    assert_checks_forced_on(
        "[profile.dev]\ndebug-assertions = false\noverflow-checks = false\n\n\
         [profile.test]\ndebug-assertions = false\noverflow-checks = false\n",
    );
}

#[test]
fn package_profile_overrides_cannot_disable_checks() {
    assert_checks_forced_on(
        "[profile.dev.package.fixture]\ndebug-assertions = false\noverflow-checks = false\n\n\
         [profile.test.package.fixture]\ndebug-assertions = false\noverflow-checks = false\n\n\
         [profile.dev.package.\"*\"]\ndebug-assertions = false\noverflow-checks = false\n",
    );
}

#[test]
fn tests_get_cargo_library_search_path() {
    let test = r#"use std::path::{Path, PathBuf};

fn library_dirs() -> Vec<PathBuf> {
    let var = if cfg!(windows) {
        "PATH"
    } else if cfg!(target_os = "macos") {
        "DYLD_FALLBACK_LIBRARY_PATH"
    } else {
        "LD_LIBRARY_PATH"
    };
    std::env::split_paths(&std::env::var_os(var).unwrap_or_default())
        .filter_map(|p| p.canonicalize().ok())
        .collect()
}

fn has_std_dylib(dir: &Path) -> bool {
    let prefix = format!("{}std-", std::env::consts::DLL_PREFIX);
    std::fs::read_dir(dir).map_or(false, |entries| {
        entries.filter_map(Result::ok).any(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with(&prefix) && name.ends_with(std::env::consts::DLL_SUFFIX)
        })
    })
}

#[test]
fn search_path() {
    let paths = library_dirs();
    let deps = std::env::current_exe().unwrap().parent().unwrap().canonicalize().unwrap();
    assert!(paths.contains(&deps), "{deps:?} missing from {paths:?}");
    assert!(paths.iter().any(|p| has_std_dylib(p)), "no toolchain library directory in {paths:?}");
}
"#;
    let case = case(BUGGY, FIXED, &[("tests/dylib.rs", test)]);
    let exec = case.execute(&[("tests/dylib.rs", "search_path")]);
    for side in [&exec.baseline, &exec.candidate] {
        let attempt = &side.tests[0].attempts[0];
        assert_eq!(attempt.outcome, TestOutcome::Passed, "{}", attempt.stdout);
    }
}

#[test]
fn test_in_a_directory_target() {
    let case = case(
        BUGGY,
        FIXED,
        &[
            ("tests/suite/main.rs", "mod cases;\n"),
            ("tests/suite/cases.rs", REGRESSION),
        ],
    );
    let exec = case.execute(&[("tests/suite/main.rs", "cases::doubles")]);
    assert_eq!(outcomes(&exec.baseline), [TestOutcome::Failed]);
    assert_eq!(outcomes(&exec.candidate), [TestOutcome::Passed]);
}

/// Run `execute` expecting an error, and check that nothing was checked out.
fn rejected(case: &Case, selectors: &[(&str, &str)]) -> Error {
    let failure = run::execute(&case.options(selectors)).expect_err("execution should be rejected");
    assert_only_main_worktree(&case.repo);
    assert!(
        failure.partial.cleanup.is_none(),
        "a run directory was created"
    );
    failure.error
}

fn unsupported_path(err: Error) -> String {
    match err {
        Error::UnsupportedTestPath { path, .. } => path,
        other => panic!("expected UnsupportedTestPath, got {other}"),
    }
}

#[test]
fn rejects_symlinks_and_submodules_before_checkout() {
    for (mode, kind) in [("120000", "symlink"), ("160000", "submodule")] {
        let mut repo = FixtureRepo::with_crate();
        let base = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
        repo.write("tests/regression.rs", REGRESSION);
        repo.commit("test");
        let object = if mode == "160000" {
            base.clone()
        } else {
            repo.hash_blob("regression.rs")
        };
        repo.stage_entry(mode, &object, b"tests/link.rs");
        let candidate = repo.commit_index(kind);
        let case = Case {
            repo,
            base,
            candidate,
        };
        let err = rejected(&case, &[("tests/regression.rs", "doubles")]);
        assert_eq!(unsupported_path(err), "tests/link.rs", "{kind}");
    }
}

#[test]
fn rejects_case_collisions_before_checkout() {
    let mut repo = FixtureRepo::with_crate();
    let base = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
    repo.write("tests/regression.rs", REGRESSION);
    repo.commit("test");
    repo.stage_only("tests/Regression.rs", REGRESSION);
    let candidate = repo.commit_index("collision");
    let case = Case {
        repo,
        base,
        candidate,
    };
    let path = unsupported_path(rejected(&case, &[("tests/regression.rs", "doubles")]));
    assert!(path.eq_ignore_ascii_case("tests/regression.rs"), "{path}");
}

#[test]
fn rejects_unwritable_names_before_checkout() {
    let mut repo = FixtureRepo::with_crate();
    let base = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let test = repo.hash_blob(REGRESSION);
    let candidate = repo.commit_tests_tree(
        &[
            ("100644", &test, b"regression.rs"),
            ("100644", &test, b"con.rs"),
        ],
        "reserved name",
    );
    let case = Case {
        repo,
        base,
        candidate,
    };
    assert_eq!(
        unsupported_path(rejected(&case, &[("tests/regression.rs", "doubles")])),
        "tests/con.rs"
    );
}

#[test]
fn rejects_a_differently_spelled_test_directory() {
    let mut repo = FixtureRepo::with_crate();
    let base = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
    repo.stage_only("Tests/regression.rs", REGRESSION);
    let candidate = repo.commit_index("Tests/");
    let case = Case {
        repo,
        base,
        candidate,
    };
    assert_eq!(
        unsupported_path(rejected(&case, &[("Tests/regression.rs", "doubles")])),
        "Tests/regression.rs"
    );
}

#[test]
fn rejects_invalid_selectors_before_checkout() {
    let case = case(
        BUGGY,
        FIXED,
        &[
            ("tests/regression.rs", REGRESSION),
            ("tests/common/mod.rs", ""),
        ],
    );
    for (path, name) in [
        ("tests/missing.rs", "doubles"),
        ("tests/common/mod.rs", "doubles"),
        ("src/lib.rs", "doubles"),
        ("tests/regression.rs", ""),
        ("tests/regression.rs", "--include-ignored"),
    ] {
        match rejected(&case, &[(path, name)]) {
            Error::InvalidSelector { .. } => {}
            other => panic!("{path} {name:?}: expected InvalidSelector, got {other}"),
        }
    }
    assert!(matches!(rejected(&case, &[]), Error::NoTestsSelected));

    let mut opts = case.options(&[("tests/regression.rs", "doubles")]);
    opts.base = "no-such-revision".into();
    assert!(matches!(
        run::execute(&opts),
        Err(run::Failure {
            error: Error::Diff(_),
            ..
        })
    ));
    assert_only_main_worktree(&case.repo);
}

#[test]
fn repository_is_left_as_it_was() {
    let case = case(BUGGY, FIXED, &[("tests/regression.rs", REGRESSION)]);
    let repo = &case.repo;
    // Leave the user's checkout dirty in every way git distinguishes.
    repo.write("src/lib.rs", "// uncommitted edit\n")
        .write("staged.txt", "staged\n")
        .write("untracked.txt", "untracked\n")
        .write("target/ignored.txt", "ignored\n");
    repo.git(&["add", "staged.txt"]);
    let snapshot = || {
        let git = |args: &[&str]| repo.git(args);
        [
            git(&[
                "status",
                "--porcelain=v1",
                "--ignored",
                "--untracked-files=all",
            ]),
            git(&["rev-parse", "HEAD"]),
            git(&["symbolic-ref", "HEAD"]),
            git(&["for-each-ref"]),
            git(&["ls-files", "--stage"]),
            git(&["worktree", "list", "--porcelain"]),
            git(&["config", "--local", "--list"]),
            git(&["stash", "list"]),
            fs::read_to_string(repo.path().join("src/lib.rs")).unwrap(),
            fs::read_to_string(repo.path().join("untracked.txt")).unwrap(),
        ]
    };
    let before = snapshot();
    let exec = case.execute(&[("tests/regression.rs", "doubles")]);
    assert_eq!(outcomes(&exec.candidate), [TestOutcome::Passed]);
    assert_eq!(snapshot(), before);
}

/// Compares ProveFix with the equivalent native work: one cold `cargo test` of the selected test on a
/// checkout of each commit. Run with `cargo test --test run overhead -- --ignored --nocapture`.
#[test]
#[ignore = "benchmark"]
fn overhead_against_native_cargo_test() {
    use std::process::Command;
    use std::time::Instant;

    const ROUNDS: usize = 5;
    let case = case(BUGGY, FIXED, &[("tests/regression.rs", REGRESSION)]);
    let scratch = case.repo.path().parent().unwrap().join("bench");
    let median = |mut v: Vec<Duration>| {
        v.sort();
        v[v.len() / 2]
    };

    let mut native = Vec::new();
    let mut provefix = Vec::new();
    let mut parts = Vec::new();
    for round in 0..ROUNDS {
        // Native: check out both commits (not timed), then build and run the test on each, cold.
        let mut elapsed = Duration::ZERO;
        for (side, commit) in [("base", &case.base), ("cand", &case.candidate)] {
            let dir = scratch.join(format!("{side}-{round}"));
            case.repo
                .git(&["worktree", "add", "--detach", dir.to_str().unwrap(), commit]);
            fs::create_dir_all(dir.join("tests")).unwrap();
            fs::write(dir.join("tests/regression.rs"), REGRESSION).unwrap();
            let start = Instant::now();
            let status = Command::new("cargo")
                .current_dir(&dir)
                .args([
                    "test",
                    "--offline",
                    "--quiet",
                    "--test",
                    "regression",
                    "--",
                    "doubles",
                    "--exact",
                ])
                .env("CARGO_TARGET_DIR", dir.join("target"))
                .env("CARGO_INCREMENTAL", "0")
                .env("CARGO_TERM_COLOR", "never")
                .output()
                .unwrap()
                .status;
            elapsed += start.elapsed();
            assert_eq!(status.success(), side == "cand");
            case.repo
                .git(&["worktree", "remove", "--force", dir.to_str().unwrap()]);
        }
        native.push(elapsed);

        let exec = case.execute(&[("tests/regression.rs", "doubles")]);
        assert_eq!(outcomes(&exec.candidate), [TestOutcome::Passed]);
        provefix.push(exec.timings.total);
        parts.push((
            exec.timings.prepare,
            exec.baseline.build_time + exec.candidate.build_time,
            exec.baseline.tests[0].attempts[0].elapsed
                + exec.candidate.tests[0].attempts[0].elapsed,
            exec.timings.cleanup,
        ));
    }
    let _ = fs::remove_dir_all(&scratch);
    let pick = |f: fn(&(Duration, Duration, Duration, Duration)) -> Duration| {
        median(parts.iter().map(f).collect())
    };
    eprintln!(
        "native median {:?} (all {:?})\nprovefix median {:?} (all {:?})\n  prepare {:?}, metadata+builds {:?}, test runs {:?}, cleanup {:?}",
        median(native.clone()),
        native,
        median(provefix.clone()),
        provefix,
        pick(|p| p.0),
        pick(|p| p.1),
        pick(|p| p.2),
        pick(|p| p.3),
    );
}
