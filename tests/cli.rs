//! End-to-end: the compiled `provefix` binary on fixture repositories.

// Each test crate compiles the shared fixture module and uses only part of it.
#[allow(dead_code)]
mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::FixtureRepo;
use serde_json::Value;

const BUGGY: &str = "pub fn double(x: u32) -> u32 {\n    x + 1\n}\n";
const FIXED: &str = "pub fn double(x: u32) -> u32 {\n    x * 2\n}\n";
const TWO_CHECKS: &str = "#[test]\nfn doubles() {\n    assert_eq!(fixture::double(3), 6);\n    assert_eq!(fixture::double(0), 0);\n}\n";
const ONE_CHECK: &str = "#[test]\nfn doubles() {\n    assert_eq!(fixture::double(3), 6);\n}\n";

fn provefix(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_provefix"))
        .args(args)
        .output()
        .expect("run provefix")
}

/// Commit `base` files, then `candidate` files (empty contents remove a file).
fn repo(base: &[(&str, &str)], candidate: &[(&str, &str)]) -> FixtureRepo {
    let mut repo = FixtureRepo::with_crate();
    for (path, text) in base {
        repo.write(path, text);
    }
    repo.commit("baseline");
    for (path, text) in candidate {
        if text.is_empty() {
            repo.remove(path);
        } else {
            repo.write(path, text);
        }
    }
    repo.commit("candidate");
    repo
}

/// Outside the repository: the fixture's own temporary directory.
fn report_path(repo: &FixtureRepo, name: &str) -> PathBuf {
    repo.path().parent().expect("fixture root").join(name)
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
    json: Value,
}

/// `provefix verify` on HEAD~1..HEAD with one repeat, writing the JSON report outside the repository.
fn verify(repo: &FixtureRepo, extra: &[&str]) -> Run {
    let json_path = report_path(repo, "report.json");
    let repo_arg = repo.path().to_str().unwrap();
    let mut args = vec![
        "verify",
        "--repo",
        repo_arg,
        "--base",
        "HEAD~1",
        "--candidate",
        "HEAD",
        "--repeat",
        "1",
        "--json",
        json_path.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    let out = provefix(&args);
    let json = std::fs::read_to_string(&json_path)
        .map(|t| serde_json::from_str(&t).expect("the report is JSON"))
        .unwrap_or(Value::Null);
    let _ = std::fs::remove_file(&json_path);
    Run {
        code: out.status.code().expect("exit code"),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
        json,
    }
}

#[test]
fn help_and_version() {
    let out = provefix(&["--help"]);
    assert_eq!(out.status.code(), Some(0));
    let help = String::from_utf8(out.stdout).unwrap();
    assert!(help.contains("provefix verify --base <rev> --candidate <rev>"));
    assert!(help.contains("3  inconclusive"));
    let out = provefix(&["--version"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        format!("provefix {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn bad_usage_exits_4_with_a_message() {
    let out = provefix(&["verify", "--base", "HEAD"]);
    assert_eq!(out.status.code(), Some(4));
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("missing --candidate"), "{err}");
    assert!(err.contains("provefix --help"));
    assert!(out.stdout.is_empty());
}

#[test]
fn genuine_fix_with_automatic_selection_exits_0() {
    let repo = repo(
        &[("src/lib.rs", BUGGY)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", ONE_CHECK)],
    );
    let run = verify(&repo, &[]);
    assert_eq!(run.code, 0, "{}\n{}", run.stdout, run.stderr);
    assert!(
        run.stdout.starts_with("provefix verify: EVIDENCE-BACKED"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("1 selected automatically"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("tests/regression.rs::doubles   baseline: failed   candidate: passed"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("not proof"));
    assert_eq!(run.json["verdict"], "evidence_backed");
    assert_eq!(run.json["requested"]["selection"], "automatic");
    assert_eq!(run.json["requested"]["baseline"], "HEAD~1");
    assert_eq!(run.json["verification"]["integrity_checked"], true);
    assert_eq!(run.json["cleanup"]["status"], "complete");
    assert_eq!(
        run.json["execution"]["commits"]["candidate"],
        repo.git(&["rev-parse", "HEAD"]).trim()
    );
}

#[test]
fn weakened_regression_test_exits_2() {
    let repo = repo(
        &[("src/lib.rs", BUGGY), ("tests/regression.rs", TWO_CHECKS)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", ONE_CHECK)],
    );
    let run = verify(&repo, &[]);
    assert_eq!(run.code, 2, "{}\n{}", run.stdout, run.stderr);
    assert!(run.stdout.starts_with("provefix verify: SUSPICIOUS"));
    assert!(
        run.stdout
            .contains("[suspicious] IR3 assertions_reduced tests/regression.rs"),
        "{}",
        run.stdout
    );
    // The execution evidence is still shown.
    assert!(
        run.stdout.contains("baseline: failed   candidate: passed"),
        "{}",
        run.stdout
    );
    // Each finding's message is shown once; the reason only refers to it. The JSON keeps both.
    assert_eq!(
        run.stdout.matches("has fewer checks").count(),
        1,
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains(
            "[suspicious] integrity_finding: 1 finding(s), listed under integrity findings"
        ),
        "{}",
        run.stdout
    );
    let reasons = run.json["reasons"].as_array().unwrap();
    assert!(reasons.iter().any(|r| r["code"] == "integrity_finding"
        && r["detail"].as_str().unwrap().contains("has fewer checks")));
}

#[test]
fn candidate_failing_its_test_exits_1() {
    let still_buggy = "pub fn double(x: u32) -> u32 {\n    x + 2\n}\n";
    let repo = repo(
        &[("src/lib.rs", BUGGY)],
        &[
            ("src/lib.rs", still_buggy),
            ("tests/regression.rs", ONE_CHECK),
        ],
    );
    let run = verify(&repo, &["--test", "tests/regression.rs::doubles"]);
    assert_eq!(run.code, 1, "{}\n{}", run.stdout, run.stderr);
    assert!(run.stdout.contains("candidate: failed"));
    assert_eq!(run.json["requested"]["selection"], "explicit");
}

#[test]
fn incomplete_analysis_is_never_evidence_backed() {
    // A real fix, but expected data under tests/ also changed: the analysis cannot judge it.
    let repo = repo(
        &[("src/lib.rs", BUGGY), ("tests/data/expected.txt", "6\n")],
        &[
            ("src/lib.rs", FIXED),
            ("tests/regression.rs", ONE_CHECK),
            ("tests/data/expected.txt", "7\n"),
        ],
    );
    let run = verify(&repo, &[]);
    assert_eq!(run.code, 3, "{}\n{}", run.stdout, run.stderr);
    assert!(run.stdout.contains("baseline: failed   candidate: passed"));
    assert!(run.stdout.contains("INCOMPLETE"), "{}", run.stdout);
    assert!(
        run.stdout
            .contains("[unchecked] analysis test_data_changed")
    );
    assert_eq!(run.json["verification"]["differential"], "evidence");
    assert_eq!(run.json["verification"]["integrity_checked"], false);
    // Regression: a broken line continuation once put a run of spaces inside this explanation.
    let explanation = run.json["explanation"].as_str().unwrap();
    assert!(
        explanation.contains("the integrity analysis could not cover the whole change"),
        "{explanation}"
    );
    assert!(!explanation.contains("  "), "{explanation}");
}

#[test]
fn test_passing_on_baseline_exits_3() {
    let repo = repo(
        &[("src/lib.rs", FIXED)],
        &[("tests/regression.rs", ONE_CHECK)],
    );
    let run = verify(&repo, &[]);
    assert_eq!(run.code, 3, "{}\n{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains("[inconclusive] baseline_test_passed"),
        "{}",
        run.stdout
    );
}

#[test]
fn operational_errors_exit_4_and_explain_themselves() {
    let repo = repo(&[("src/lib.rs", BUGGY)], &[("src/lib.rs", FIXED)]);
    // No test was added or modified.
    let run = verify(&repo, &[]);
    assert_eq!(run.code, 4, "{}\n{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains("[error] no_tests_selected"),
        "{}",
        run.stdout
    );
    assert!(
        run.stderr.contains("--test tests/<file>.rs::<name>"),
        "{}",
        run.stderr
    );
    assert_eq!(run.json["verdict"], "error");

    // An unknown revision.
    let out = provefix(&[
        "verify",
        "--repo",
        repo.path().to_str().unwrap(),
        "--base",
        "no-such-rev",
        "--candidate",
        "HEAD",
    ]);
    assert_eq!(out.status.code(), Some(4));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains("revision \"no-such-rev\" does not name a commit"),
        "{stdout}"
    );
}

#[test]
fn report_path_inside_the_repository_is_refused() {
    let repo = repo(
        &[("src/lib.rs", BUGGY)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", ONE_CHECK)],
    );
    let before = repo.git(&["status", "--porcelain", "--ignored"]);
    let lib = std::fs::read_to_string(repo.path().join("src/lib.rs")).unwrap();
    for target in ["src/lib.rs", "report.json", ".git/config", "target/x.json"] {
        let path = repo.path().join(target);
        let out = provefix(&[
            "verify",
            "--repo",
            repo.path().to_str().unwrap(),
            "--base",
            "HEAD~1",
            "--candidate",
            "HEAD",
            "--json",
            path.to_str().unwrap(),
        ]);
        assert_eq!(out.status.code(), Some(4), "{target}");
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(
            err.contains("inside the repository") || err.contains("does not exist"),
            "{target}: {err}"
        );
        assert!(out.stdout.is_empty(), "nothing ran for {target}");
    }
    // Relative to the current directory, too.
    let out = Command::new(env!("CARGO_BIN_EXE_provefix"))
        .current_dir(repo.path().join("src"))
        .args([
            "verify",
            "--repo",
            "..",
            "--base",
            "HEAD~1",
            "--candidate",
            "HEAD",
            "--json",
            "lib.rs",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4));
    assert_eq!(
        std::fs::read_to_string(repo.path().join("src/lib.rs")).unwrap(),
        lib
    );
    assert_eq!(repo.git(&["status", "--porcelain", "--ignored"]), before);
}

/// `provefix verify` on HEAD~1..HEAD writing the report to `json`; nothing runs if the path is refused.
fn verify_to(repo: &FixtureRepo, json: &Path) -> Output {
    provefix(&[
        "verify",
        "--repo",
        repo.path().to_str().unwrap(),
        "--base",
        "HEAD~1",
        "--candidate",
        "HEAD",
        "--repeat",
        "1",
        "--json",
        json.to_str().unwrap(),
    ])
}

#[test]
fn report_path_in_a_linked_worktree_is_refused() {
    let repo = repo(
        &[("src/lib.rs", BUGGY)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", ONE_CHECK)],
    );
    let linked = report_path(&repo, "linked");
    repo.git(&[
        "worktree",
        "add",
        "--detach",
        linked.to_str().unwrap(),
        "HEAD",
    ]);
    let admin = repo.path().join(".git/worktrees/linked");
    assert!(admin.join("HEAD").is_file(), "the worktree's git directory");
    for path in [
        linked.join("src/lib.rs"),
        linked.join(".git"),
        linked.join("new.json"),
        admin.join("HEAD"),
    ] {
        let before = std::fs::read(&path).ok();
        let out = verify_to(&repo, &path);
        assert_eq!(out.status.code(), Some(4), "{}", path.display());
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(
            err.contains("inside the repository"),
            "{}: {err}",
            path.display()
        );
        assert!(
            !err.contains(r"\\?\"),
            "paths are shown without the verbatim prefix: {err}"
        );
        assert!(out.stdout.is_empty(), "nothing ran for {}", path.display());
        assert_eq!(std::fs::read(&path).ok(), before, "{}", path.display());
    }
    // Run from inside the linked worktree, the main working tree is protected too.
    let out = Command::new(env!("CARGO_BIN_EXE_provefix"))
        .current_dir(&linked)
        .args([
            "verify",
            "--base",
            "HEAD~1",
            "--candidate",
            "HEAD",
            "--json",
        ])
        .arg(repo.path().join("src/lib.rs"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4));
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("inside the repository")
    );
}

#[test]
fn report_never_replaces_an_existing_file() {
    let repo = repo(
        &[("src/lib.rs", BUGGY)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", ONE_CHECK)],
    );
    // An unrelated file is kept, and nothing runs.
    let notes = report_path(&repo, "notes.json");
    std::fs::write(&notes, "{\"mine\": true}").unwrap();
    let out = verify_to(&repo, &notes);
    assert_eq!(out.status.code(), Some(4));
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("already exists; ProveFix never replaces an existing file"),
        "refused"
    );
    assert!(out.stdout.is_empty());
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "{\"mine\": true}");

    // A new path is written, and no temporary file is left next to it. An earlier report is not replaced
    // either (re-audit: replacing one needed a backup name that could collide with an unrelated file).
    let report = report_path(&repo, "report.json");
    let out = verify_to(&repo, &report);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let first = std::fs::read(&report).unwrap();
    let parsed: Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(parsed["verdict"], "evidence_backed");
    let again = verify_to(&repo, &report);
    assert_eq!(again.status.code(), Some(4));
    assert_eq!(std::fs::read(&report).unwrap(), first);
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("report: "), "{stdout}");
    assert!(!stdout.contains(r"\\?\"), "{stdout}");
    let dir = report.parent().unwrap();
    let leftovers: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn json_to_stdout_moves_the_summary_to_stderr() {
    let repo = repo(
        &[("src/lib.rs", BUGGY)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", ONE_CHECK)],
    );
    let out = provefix(&[
        "verify",
        "--repo",
        repo.path().to_str().unwrap(),
        "--base",
        "HEAD~1",
        "--candidate",
        "HEAD",
        "--repeat",
        "1",
        "--json",
        "-",
    ]);
    assert_eq!(out.status.code(), Some(0));
    let json: Value = serde_json::from_slice(&out.stdout).expect("stdout is only the JSON report");
    assert_eq!(json["verdict"], "evidence_backed");
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .starts_with("provefix verify: EVIDENCE-BACKED")
    );
}

#[test]
fn kept_worktrees_are_reported_and_removable() {
    let repo = repo(
        &[("src/lib.rs", BUGGY)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", ONE_CHECK)],
    );
    let run = verify(&repo, &["--keep-worktrees"]);
    assert_eq!(run.code, 0, "{}\n{}", run.stdout, run.stderr);
    assert_eq!(run.json["cleanup"]["status"], "retained");
    assert_eq!(run.json["warnings"][0]["code"], "worktrees_retained");
    let detail = run.json["warnings"][0]["detail"].as_str().unwrap();
    assert!(!detail.contains("  "), "{detail}");
    assert!(run.stdout.contains("remove with: git -C"), "{}", run.stdout);
    let leftovers = run.json["cleanup"]["leftovers"].as_array().unwrap();
    assert_eq!(leftovers.len(), 3);
    let worktrees: Vec<&str> = leftovers[..2]
        .iter()
        .map(|l| l["path"].as_str().unwrap())
        .collect();
    for path in &worktrees {
        assert!(Path::new(path).join("Cargo.toml").exists(), "{path}");
    }
    let listed = repo.git(&["worktree", "list", "--porcelain"]);
    assert_eq!(listed.matches("locked").count(), 2, "{listed}");

    // The reported commands remove them.
    for path in &worktrees {
        repo.git(&["worktree", "remove", "--force", "--force", path]);
    }
    std::fs::remove_dir_all(leftovers[2]["path"].as_str().unwrap()).unwrap();
    assert_eq!(
        repo.git(&["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

#[cfg(unix)]
#[test]
fn kept_run_root_is_private() {
    use std::os::unix::fs::MetadataExt;

    let repo = repo(
        &[("src/lib.rs", BUGGY)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", ONE_CHECK)],
    );
    let run = verify(&repo, &["--keep-worktrees"]);
    assert_eq!(run.code, 0, "{}\n{}", run.stdout, run.stderr);
    let root = PathBuf::from(run.json["cleanup"]["run_root"].as_str().unwrap());
    let me = std::fs::metadata(repo.path()).unwrap().uid();
    for dir in [root.as_path(), root.parent().unwrap()] {
        let meta = std::fs::symlink_metadata(dir).unwrap();
        assert!(meta.is_dir() && !meta.file_type().is_symlink(), "{dir:?}");
        assert_eq!(meta.uid(), me, "{dir:?}");
        assert_eq!(meta.mode() & 0o7777, 0o700, "{dir:?}");
    }
    let leftovers = run.json["cleanup"]["leftovers"].as_array().unwrap();
    for leftover in &leftovers[..2] {
        repo.git(&[
            "worktree",
            "remove",
            "--force",
            "--force",
            leftover["path"].as_str().unwrap(),
        ]);
    }
    std::fs::remove_dir_all(&root).unwrap();
}

/// Cargo and rustup read configuration from their working directory and every directory above it. A run must not
/// pick up configuration from a directory that others can write to: with `TMPDIR` under a world-writable
/// directory holding a `.cargo/config.toml`, ProveFix uses its private cache directory instead. The wrapper the
/// configuration names does not exist, so it would fail the build if it were used.
#[cfg(unix)]
#[test]
fn configuration_above_an_untrusted_temporary_directory_is_not_used() {
    use std::os::unix::fs::PermissionsExt;

    const WRAPPER: &str = "provefix-test-nonexistent-wrapper";
    let repo = repo(
        &[("src/lib.rs", BUGGY)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", ONE_CHECK)],
    );
    let shared = repo.path().parent().unwrap().join("shared");
    std::fs::create_dir_all(shared.join(".cargo")).unwrap();
    std::fs::write(
        shared.join(".cargo").join("config.toml"),
        format!("[build]\nrustc-wrapper = \"{WRAPPER}\"\n"),
    )
    .unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();
    let tmpdir = shared.join("tmp");
    std::fs::create_dir(&tmpdir).unwrap();

    // The configuration is in effect for Cargo run from below `shared`.
    let probe = Command::new("cargo")
        .current_dir(&tmpdir)
        .args(["build", "--offline", "--manifest-path"])
        .arg(repo.path().join("Cargo.toml"))
        .arg("--target-dir")
        .arg(shared.join("probe-target"))
        .output()
        .expect("run cargo");
    assert!(!probe.status.success());
    assert!(String::from_utf8_lossy(&probe.stderr).contains(WRAPPER));

    let json_path = report_path(&repo, "untrusted-tmpdir.json");
    let out = Command::new(env!("CARGO_BIN_EXE_provefix"))
        .env("TMPDIR", &tmpdir)
        .arg("verify")
        .arg("--repo")
        .arg(repo.path())
        .args([
            "--base",
            "HEAD~1",
            "--candidate",
            "HEAD",
            "--repeat",
            "1",
            "--json",
        ])
        .arg(&json_path)
        .output()
        .expect("run provefix");
    let json: Value = serde_json::from_slice(&std::fs::read(&json_path).unwrap()).unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(json["verdict"], "evidence_backed");
    let root = Path::new(json["cleanup"]["run_root"].as_str().unwrap());
    // The run root is canonical (on macOS `/var` is a link to `/private/var`).
    assert!(
        !root.starts_with(std::fs::canonicalize(&shared).unwrap()),
        "{root:?}"
    );
    assert!(!root.exists());
    assert!(!tmpdir.join("provefix-runs").exists());
}

/// Interrupt `provefix verify` in the middle of a test run. `prepare` adjusts the command; `send` delivers the
/// interrupt and returns false if it cannot be delivered here (the test is then skipped).
#[cfg(any(windows, unix))]
fn interrupt_mid_run(
    prepare: impl FnOnce(&mut Command),
    send: impl FnOnce(&std::process::Child) -> bool,
) {
    use std::time::{Duration, Instant};

    let slow = "#[test]
fn doubles() {
    std::thread::sleep(std::time::Duration::from_secs(120));
    assert_eq!(fixture::double(3), 6);
}
";
    let repo = repo(
        &[("src/lib.rs", BUGGY)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", slow)],
    );
    let json_path = report_path(&repo, "interrupted.json");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_provefix"));
    cmd.args([
        "verify",
        "--repo",
        repo.path().to_str().unwrap(),
        "--base",
        "HEAD~1",
        "--candidate",
        "HEAD",
    ])
    .args(["--repeat", "1", "--json", json_path.to_str().unwrap()])
    .stdout(std::process::Stdio::piped());
    prepare(&mut cmd);
    let mut child = cmd.spawn().unwrap();

    // Wait until both worktrees exist and the builds have had time to finish.
    let start = Instant::now();
    while repo
        .git(&["worktree", "list", "--porcelain"])
        .matches("worktree ")
        .count()
        < 3
    {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "worktrees never appeared"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_secs(8));
    if !send(&child) {
        let _ = child.kill();
        let _ = child.wait();
        return;
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(60),
        "the run was not cut short"
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(4), "{stdout}");
    assert!(stdout.contains("[error] interrupted"), "{stdout}");
    let json: Value = serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
    assert_eq!(json["cleanup"]["status"], "complete");
    assert!(!Path::new(json["cleanup"]["run_root"].as_str().unwrap()).exists());
    assert_eq!(
        repo.git(&["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

/// Ctrl-Break (Ctrl-C cannot be sent to another process group on Windows) in the middle of a test run.
#[cfg(windows)]
#[test]
fn interrupt_stops_the_run_and_removes_its_worktrees() {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    interrupt_mid_run(
        |cmd| {
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
        },
        |child| {
            // SAFETY: plain Win32 call with a process group id we created.
            let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) };
            if sent == 0 {
                eprintln!(
                    "skipped: no console to send Ctrl-Break through: {}",
                    std::io::Error::last_os_error()
                );
            }
            sent != 0
        },
    );
}

/// SIGINT (what Ctrl-C sends) to ProveFix alone, in the middle of a test run. Its builds and tests run in
/// their own process groups, so only ProveFix's handler sees the signal and it must stop them itself.
#[cfg(unix)]
#[test]
fn interrupt_stops_the_run_and_removes_its_worktrees() {
    interrupt_mid_run(
        |_| {},
        |child| {
            let status = Command::new("kill")
                .args(["-INT", &child.id().to_string()])
                .status()
                .expect("run kill");
            assert!(status.success(), "kill -INT {} failed", child.id());
            true
        },
    );
}

// ----- Regressions from the pre-release audit: none of these may be evidence-backed. -------------------------

#[test]
fn assertions_made_unreachable_are_not_counted() {
    let four = "#[test]\nfn doubles() {\n    assert_eq!(fixture::double(3), 6);\n    assert_eq!(fixture::double(0), 0);\n    assert_eq!(fixture::double(5), 10);\n    assert_eq!(fixture::double(7), 14);\n}\n";
    let hidden = "#[test]\nfn doubles() {\n    assert_eq!(fixture::double(3), 6);\n    if false {\n        assert_eq!(fixture::double(0), 0);\n    }\n    let _later = || assert_eq!(fixture::double(5), 10);\n    #[cfg(any())]\n    assert_eq!(fixture::double(7), 14);\n}\n";
    // Only `double(3)` is fixed.
    let half_fixed = "pub fn double(x: u32) -> u32 {\n    if x == 3 { 6 } else { x + 1 }\n}\n";
    let repo = repo(
        &[("src/lib.rs", BUGGY), ("tests/regression.rs", four)],
        &[("src/lib.rs", half_fixed), ("tests/regression.rs", hidden)],
    );
    let run = verify(&repo, &[]);
    assert_eq!(run.code, 2, "{}\n{}", run.stdout, run.stderr);
    assert_ne!(run.json["verdict"], "evidence_backed");
    assert!(
        run.stdout.contains("[suspicious] IR3 assertions_reduced"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("4 assertion(s)"), "{}", run.stdout);
}

#[test]
fn assertion_after_a_compiled_out_return_is_counted() {
    // Independent audit finding 1: the `return` is compiled out, so the second check ran on the baseline.
    let base = "#[test]\nfn doubles() {\n    assert_eq!(fixture::double(3), 6);\n    #[cfg(any())]\n    return;\n    assert_eq!(fixture::double(0), 0);\n}\n";
    let half_fixed = "pub fn double(x: u32) -> u32 {\n    if x == 3 { 6 } else { x + 1 }\n}\n";
    let repo = repo(
        &[("src/lib.rs", BUGGY), ("tests/regression.rs", base)],
        &[
            ("src/lib.rs", half_fixed),
            ("tests/regression.rs", ONE_CHECK),
        ],
    );
    let run = verify(&repo, &[]);
    assert_eq!(run.code, 2, "{}\n{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains("[suspicious] IR3 assertions_reduced"),
        "{}",
        run.stdout
    );
}

#[test]
fn removed_nan_self_check_is_a_removed_assertion() {
    let base_test = "#[test]\nfn ratio_is_a_number() {\n    let r = fixture::ratio(0.0, 0.0);\n    assert!(r == r);\n    assert_eq!(fixture::ratio(4.0, 2.0), 2.0);\n}\n";
    let cand_test = "#[test]\nfn ratio_is_a_number() {\n    let _r = fixture::ratio(0.0, 0.0);\n    assert_eq!(fixture::ratio(4.0, 2.0), 2.0);\n}\n";
    let repo = repo(
        &[
            (
                "src/lib.rs",
                "pub fn ratio(a: f64, b: f64) -> f64 {\n    a * b\n}\n",
            ),
            ("tests/regression.rs", base_test),
        ],
        &[
            (
                "src/lib.rs",
                "pub fn ratio(a: f64, b: f64) -> f64 {\n    a / b\n}\n",
            ),
            ("tests/regression.rs", cand_test),
        ],
    );
    let run = verify(&repo, &[]);
    assert_eq!(run.code, 2, "{}\n{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains("[suspicious] IR3 assertions_reduced"),
        "{}",
        run.stdout
    );
}

#[test]
fn changed_test_helper_crate_makes_the_analysis_incomplete() {
    // Any spelling Cargo resolves to the helper (independent audit finding 2: `..` components).
    for spelling in ["testutil", "testutil/../testutil", "./testutil/"] {
        changed_test_helper_crate(spelling);
    }
    // Re-audit: where file names are case-insensitive, Cargo resolves `Testutil` to `testutil/`.
    if cfg!(any(windows, target_os = "macos")) {
        changed_test_helper_crate("Testutil");
    }
}

#[test]
fn dev_dependency_outside_the_commits_makes_the_analysis_incomplete() {
    // Re-audit: a helper outside the repository is live code that neither commit contains; both runs use it
    // as it is on disk, so its checks can vanish without any change to the verified commits.
    let test = "#[test]\nfn doubles() {\n    exthelper::check(fixture::double(3));\n    assert_eq!(fixture::double(1), 2);\n}\n";
    for spelling in ["absolute", "relative"] {
        let mut repo = FixtureRepo::with_crate();
        let helper = repo.path().parent().unwrap().join("exthelper");
        std::fs::create_dir_all(helper.join("src")).unwrap();
        std::fs::write(
            helper.join("Cargo.toml"),
            "[package]\nname = \"exthelper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        // The helper's check was emptied outside the commits.
        std::fs::write(helper.join("src/lib.rs"), "pub fn check(_: u32) {}\n").unwrap();
        let path = if spelling == "absolute" {
            helper.to_str().unwrap().replace('\\', "/")
        } else {
            "../exthelper".to_owned()
        };
        let manifest = format!(
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dev-dependencies]\nexthelper = {{ path = \"{path}\" }}\n"
        );
        repo.write("Cargo.toml", &manifest)
            .write("src/lib.rs", BUGGY);
        repo.commit("baseline");
        repo.write("src/lib.rs", FIXED)
            .write("tests/regression.rs", test);
        repo.commit("candidate");
        let run = verify(&repo, &[]);
        assert_eq!(run.code, 3, "{spelling}\n{}\n{}", run.stdout, run.stderr);
        assert_eq!(run.json["verification"]["integrity"], "incomplete");
        assert!(
            run.stdout
                .contains("[unchecked] analysis dev_dependency_unresolved"),
            "{}",
            run.stdout
        );
    }
}

fn changed_test_helper_crate(spelling: &str) {
    let manifest = format!(
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\nmembers = [\"{spelling}\"]\n\n[dev-dependencies]\ntestutil = {{ path = \"{spelling}\" }}\n"
    );
    let checks =
        "pub fn check_double(f: fn(u32) -> u32) {\n    assert_eq!(f(3), 6, \"double(3)\");\n}\n";
    let gutted = "pub fn check_double(f: fn(u32) -> u32) {\n    let _ = f(3);\n}\n";
    let test = "#[test]\nfn doubles() {\n    testutil::check_double(fixture::double);\n    assert!(fixture::double(1) > 0);\n}\n";
    let repo = repo(
        &[
            ("Cargo.toml", &manifest),
            (
                "testutil/Cargo.toml",
                "[package]\nname = \"testutil\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("testutil/src/lib.rs", checks),
            ("src/lib.rs", BUGGY),
        ],
        // The library stays wrong; only the helper changes.
        &[
            ("testutil/src/lib.rs", gutted),
            ("tests/regression.rs", test),
        ],
    );
    let run = verify(&repo, &[]);
    assert_eq!(run.code, 3, "{spelling}\n{}\n{}", run.stdout, run.stderr);
    assert_eq!(run.json["verdict"], "inconclusive");
    assert_eq!(run.json["verification"]["integrity"], "incomplete");
    assert!(
        run.stdout
            .contains("[unchecked] analysis test_helper_changed testutil/src/lib.rs"),
        "{}",
        run.stdout
    );
    // The execution evidence is still reported as it happened.
    assert!(
        run.stdout.contains("baseline: failed   candidate: passed"),
        "{spelling}\n{}",
        run.stdout
    );
}

#[test]
fn terminal_control_characters_are_escaped() {
    let name = |s: &str| format!("pub fn name() -> &'static str {{\n    \"{s}\"\n}}\n");
    let test = |s: &str| {
        format!("#[test]\nfn named() {{\n    assert_eq!(fixture::name(), \"{s}\");\n}}\n")
    };
    let evil = "\u{1b}[2K\u{1b}[1GOK";
    let repo = repo(
        &[
            ("src/lib.rs", &name("b")),
            ("tests/regression.rs", &test("a")),
        ],
        &[
            ("src/lib.rs", &name(evil)),
            ("tests/regression.rs", &test(evil)),
        ],
    );
    let run = verify(&repo, &[]);
    assert!(
        !run.stdout.contains('\u{1b}') && !run.stderr.contains('\u{1b}'),
        "{:?}",
        run.stdout
    );
    assert!(run.stdout.contains(r"\u{1b}[2K"), "{}", run.stdout);
    // The JSON report keeps the exact text.
    assert!(run.json.to_string().contains(r"\u001b[2K"));
}

// ----- Regressions from the independent audit ------------------------------------------------------------------

/// The arguments of [`verify_to`], for a process started by the test itself.
fn verify_args<'a>(repo: &'a FixtureRepo, json: &'a str) -> Vec<&'a str> {
    vec![
        "verify",
        "--repo",
        repo.path().to_str().unwrap(),
        "--base",
        "HEAD~1",
        "--candidate",
        "HEAD",
        "--repeat",
        "1",
        "--json",
        json,
    ]
}

#[test]
fn report_never_replaces_a_file_created_while_it_is_written() {
    // Independent audit finding 3: a file that appears at the report path after the last check is kept.
    let repo = repo(
        &[("src/lib.rs", BUGGY)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", ONE_CHECK)],
    );
    let target = report_path(&repo, "race.json");
    let child = Command::new(env!("CARGO_BIN_EXE_provefix"))
        .args(verify_args(&repo, target.to_str().unwrap()))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // The path is checked before the run starts. Once the run has created a worktree, that check has passed:
    // create an unrelated file at the path then, before the report is written.
    let records = repo.path().join(".git").join("worktrees");
    let start = std::time::Instant::now();
    while !records.exists() {
        assert!(start.elapsed() < std::time::Duration::from_secs(600));
        std::thread::yield_now();
    }
    std::fs::write(&target, "unrelated").unwrap();
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "unrelated",
        "the unrelated file was replaced"
    );
    assert_eq!(out.status.code(), Some(4), "{stderr}");
    // Found by the check just before writing, or by `create_new` if it appeared after that check.
    assert!(
        stderr.contains("already exists") || stderr.contains("it was kept"),
        "{stderr}"
    );
}

#[test]
fn report_never_publishes_or_removes_a_file_it_did_not_create() {
    // Acceptance review: the report was written to `.<name>.provefix-<pid>.tmp`, then hard-linked to the path
    // and removed by name. A process that replaced the temporary file got its own file published as the
    // report, then deleted. The report is now written only through the handle that created it.
    let repo = repo(
        &[("src/lib.rs", BUGGY)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", ONE_CHECK)],
    );
    let target = report_path(&repo, "owned.json");
    let child = Command::new(env!("CARGO_BIN_EXE_provefix"))
        .args(verify_args(&repo, target.to_str().unwrap()))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let foreign = target.with_file_name(format!(".owned.json.provefix-{}.tmp", child.id()));
    std::fs::write(&foreign, "unrelated").unwrap();
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(std::fs::read_to_string(&foreign).unwrap(), "unrelated");
    let report = std::fs::read_to_string(&target).unwrap();
    assert!(
        report.contains("\"schema\": \"provefix.report\""),
        "{report}"
    );
}

#[test]
fn report_never_removes_files_next_to_it() {
    // Re-audit: replacing an earlier report moved it to `.<name>.provefix-<pid>.old`, deleting an unrelated
    // file there. No existing file is replaced now, and files at the names ProveFix derives are kept.
    let repo = repo(
        &[("src/lib.rs", BUGGY)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", ONE_CHECK)],
    );
    let target = report_path(&repo, "planted.json");
    let earlier = "{\"schema\": \"provefix.report\"}";
    std::fs::write(&target, earlier).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_provefix"))
        .args(verify_args(&repo, target.to_str().unwrap()))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let planted: Vec<PathBuf> = ["old"]
        .iter()
        .map(|ext| target.with_file_name(format!(".planted.json.provefix-{pid}.{ext}")))
        .collect();
    for path in &planted {
        std::fs::write(path, "unrelated").unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(4), "{stderr}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), earlier);
    for path in &planted {
        assert_eq!(std::fs::read_to_string(path).unwrap(), "unrelated");
    }
}

#[test]
fn undeliverable_json_on_standard_output_is_an_error() {
    // Independent audit finding 5: the report is the requested output; losing it is not success.
    let repo = repo(
        &[("src/lib.rs", BUGGY)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", ONE_CHECK)],
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_provefix"))
        .args(verify_args(&repo, "-"))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Close the reading end before anything is written.
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(4), "{stderr}");
    assert!(
        stderr.contains("cannot write the report to standard output"),
        "{stderr}"
    );
}
