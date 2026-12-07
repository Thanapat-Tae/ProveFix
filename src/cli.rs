//! The `provefix` command line: `provefix verify`.
//!
//! The invocation is the only trusted configuration; nothing is read from the repository under test. The
//! pipeline resolves both revisions once, selects tests (explicitly, or the tests the candidate adds or
//! modifies), runs the integrity analysis and the differential execution on the resolved commits, and turns
//! both into one report. The exit code is the verdict.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::diff;
use crate::integrity;
use crate::report::{self, Integrity, Selection, Verdict};
use crate::run::{self, Execution, Options, TestSelector};

/// Exit code for an operational error, including invalid usage.
pub const EXIT_ERROR: i32 = 4;

/// The documented exit code for a verdict.
pub fn exit_code(verdict: Verdict) -> i32 {
    match verdict {
        Verdict::EvidenceBacked => 0,
        Verdict::Failed => 1,
        Verdict::Suspicious => 2,
        Verdict::Inconclusive => 3,
        Verdict::Error => EXIT_ERROR,
    }
}

const HELP: &str = "\
provefix: check that a change fixes a regression, with evidence from the tests

Usage:
  provefix verify --base <rev> --candidate <rev> [options]
  provefix --help | --version

Runs the selected integration tests on the baseline and on the candidate commit (both with the candidate's
tests/), and analyzes how the candidate changed the tests. Only committed revisions are used; the working
tree is never read or modified.

Options for `verify`:
  --repo <path>          Repository to verify (default: the current directory)
  --base <rev>           Baseline commit, expected to fail the tests
  --candidate <rev>      Candidate commit, expected to pass them
  --test <path::name>    A test to run, e.g. tests/regression.rs::doubles (repeatable). Without --test,
                         the tests the candidate adds or modifies under tests/ are selected automatically
  --timeout <secs>       Limit for each run of one test (default: 300)
  --repeat <n>           Runs of each test on each side; differing results are flaky (default: 2)
  --json <path>          Write the JSON report to <path>, which must be outside the repository;
                         `-` writes it to standard output and the summary to standard error
  --keep-worktrees       Keep the temporary worktrees and build output for inspection
  -h, --help             Show this help
  -V, --version          Show the version

Exit codes:
  0  evidence_backed  every selected test failed on the baseline and passed on the candidate, and the
                      integrity analysis found nothing suspicious and covered the whole change
  1  failed           the candidate does not compile, or a selected test fails on it
  2  suspicious       the integrity analysis found signs of weakened or manipulated tests
  3  inconclusive     no differential evidence, or the analysis could not cover the change
  4  error            invalid usage, or the run could not be completed

Evidence-backed is differential evidence for the selected tests on this platform and toolchain, not proof
that the change is correct. Worktrees and offline Cargo are not a sandbox: the candidate's build scripts,
procedural macros and tests run with your rights.
";

#[derive(Debug, PartialEq)]
enum Command {
    Help,
    Version,
    Verify(VerifyArgs),
}

#[derive(Debug, PartialEq)]
enum JsonOut {
    Stdout,
    File(PathBuf),
}

#[derive(Debug, PartialEq)]
struct VerifyArgs {
    repo: PathBuf,
    base: String,
    candidate: String,
    tests: Vec<TestSelector>,
    timeout: Duration,
    repeat: NonZeroU32,
    json: Option<JsonOut>,
    keep_worktrees: bool,
}

/// Run the command line with `args` (without the program name) and return the exit code.
pub fn main(args: Vec<OsString>) -> i32 {
    match parse(args) {
        Ok(Command::Help) => {
            print!("{HELP}");
            0
        }
        Ok(Command::Version) => {
            println!("provefix {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Ok(Command::Verify(args)) => verify(args),
        Err(message) => {
            eprintln!(
                "provefix: error: {}\nRun `provefix --help` for usage.",
                crate::printable(&message)
            );
            EXIT_ERROR
        }
    }
}

fn parse(args: Vec<OsString>) -> Result<Command, String> {
    let mut args = args
        .into_iter()
        .map(|a| {
            a.into_string()
                .map_err(|a| format!("argument {a:?} is not valid Unicode"))
        })
        .collect::<Result<Vec<String>, String>>()?
        .into_iter();
    match args.next().as_deref() {
        None => Err("missing command; use `provefix verify`".to_owned()),
        Some("-h" | "--help" | "help") => Ok(Command::Help),
        Some("-V" | "--version") => Ok(Command::Version),
        Some("verify") => parse_verify(args),
        Some(other) => Err(format!(
            "unknown command `{other}`; the only command is `verify`"
        )),
    }
}

fn parse_verify(mut args: impl Iterator<Item = String>) -> Result<Command, String> {
    let mut repo = None;
    let mut base = None;
    let mut candidate = None;
    let mut tests = Vec::new();
    let mut timeout = None;
    let mut repeat = None;
    let mut json = None;
    let mut keep_worktrees = false;

    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => {
                (flag.to_owned(), Some(value.to_owned()))
            }
            _ => (arg.clone(), None),
        };
        let mut value = || {
            inline
                .clone()
                .or_else(|| args.next())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("{flag} needs a value"))
        };

        match flag.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--repo" => {
                once(&flag, &repo)?;
                repo = Some(PathBuf::from(value()?));
            }
            "--base" => {
                once(&flag, &base)?;
                base = Some(value()?);
            }
            "--candidate" => {
                once(&flag, &candidate)?;
                candidate = Some(value()?);
            }
            "--test" => tests.push(parse_selector(&value()?)?),
            "--timeout" => {
                once(&flag, &timeout)?;
                let v = value()?;
                let secs: u64 = v.parse().ok().filter(|&s| s > 0).ok_or_else(|| {
                    format!("--timeout must be a positive number of seconds, not `{v}`")
                })?;
                timeout = Some(Duration::from_secs(secs));
            }
            "--repeat" => {
                once(&flag, &repeat)?;
                let v = value()?;
                repeat =
                    Some(v.parse::<NonZeroU32>().map_err(|_| {
                        format!("--repeat must be a positive whole number, not `{v}`")
                    })?);
            }
            "--json" => {
                once(&flag, &json)?;
                let v = value()?;
                json = Some(if v == "-" {
                    JsonOut::Stdout
                } else {
                    JsonOut::File(PathBuf::from(v))
                });
            }
            "--keep-worktrees" if inline.is_none() => keep_worktrees = true,
            _ if flag.starts_with('-') => return Err(format!("unknown option `{flag}`")),
            _ => return Err(format!("unexpected argument `{arg}`")),
        }
    }
    let defaults = Options::new(".", "", "", Vec::new());
    Ok(Command::Verify(VerifyArgs {
        repo: repo.unwrap_or_else(|| PathBuf::from(".")),
        base: base.ok_or("missing --base <rev>: the commit expected to fail the tests")?,
        candidate: candidate
            .ok_or("missing --candidate <rev>: the commit expected to pass the tests")?,
        tests,
        timeout: timeout.unwrap_or(defaults.test_timeout),
        repeat: repeat.unwrap_or(defaults.repeat),
        json,
        keep_worktrees,
    }))
}

fn once<T>(flag: &str, slot: &Option<T>) -> Result<(), String> {
    match slot {
        Some(_) => Err(format!("{flag} was given more than once")),
        None => Ok(()),
    }
}

/// `tests/<file>.rs::<name>` or `tests/<dir>/main.rs::<name>`; backslashes are accepted as separators.
fn parse_selector(text: &str) -> Result<TestSelector, String> {
    let bad = || {
        format!(
            "--test `{text}` is not of the form tests/<file>.rs::<test name> (e.g. tests/regression.rs::doubles)"
        )
    };
    let (path, name) = text.split_once("::").ok_or_else(bad)?;
    let path = path.replace('\\', "/");
    if !path.starts_with("tests/") || !path.ends_with(".rs") || name.is_empty() {
        return Err(bad());
    }
    Ok(TestSelector::new(path, name))
}

fn verify(args: VerifyArgs) -> i32 {
    // Checked before anything runs, so a bad report path cannot waste a run.
    if let Some(JsonOut::File(path)) = &args.json
        && let Err(message) = check_report_path(&args.repo, path)
    {
        eprintln!("provefix: error: {}", crate::printable(&message));
        return EXIT_ERROR;
    }
    let selection = if args.tests.is_empty() {
        Selection::Automatic
    } else {
        Selection::Explicit
    };
    let mut opts = Options::new(&args.repo, &args.base, &args.candidate, args.tests);
    opts.test_timeout = args.timeout;
    opts.repeat = args.repeat;
    opts.keep_worktrees = args.keep_worktrees;
    match run::install_interrupt_handler() {
        Ok(flag) => opts.cancel = Some(flag),
        Err(e) => eprintln!(
            "provefix: warning: cannot handle Ctrl-C ({e}); interrupting may leave temporary worktrees behind"
        ),
    }

    let (result, integrity) = pipeline(&mut opts, selection);
    let report = report::report_with_selection(&opts, &result, &integrity, selection);
    let mut code = exit_code(report.verdict);

    // Written before the summary, so the summary names the report only once it exists. The path is checked
    // again: the run can take a long time.
    let mut written = None;
    if let Some(JsonOut::File(path)) = &args.json {
        match write_report(&args.repo, path, &report.to_json_string()) {
            Ok(path) => written = Some(path),
            Err(message) => {
                eprintln!("provefix: error: {}", crate::printable(&message));
                code = EXIT_ERROR;
            }
        }
    }
    let summary = summarize(&report, written.as_deref());
    let mut human: Box<dyn Write> = match args.json {
        Some(JsonOut::Stdout) => {
            let mut out = io::stdout().lock();
            let delivered = out
                .write_all(report.to_json_string().as_bytes())
                .and_then(|()| out.flush());
            if let Err(e) = delivered {
                eprintln!("provefix: error: cannot write the report to standard output: {e}");
                code = EXIT_ERROR;
            }
            Box::new(io::stderr())
        }
        _ => Box::new(io::stdout()),
    };
    let _ = human.write_all(summary.as_bytes());
    if selection == Selection::Automatic && opts.tests.is_empty() {
        eprintln!(
            "provefix: hint: the candidate adds or modifies no #[test] functions under tests/ that could be \
             found; name the tests to run with --test tests/<file>.rs::<name>"
        );
    }
    code
}

/// Resolve, select, analyze and run. Returns what [`report::report_with_selection`] needs.
fn pipeline(
    opts: &mut Options,
    selection: Selection,
) -> (Result<Execution, run::Failure>, Integrity) {
    let fail = |error: run::Error, partial: run::Partial| {
        let failure = run::Failure {
            error,
            partial: Box::new(partial),
        };
        (Err(failure), Integrity::NotPerformed)
    };
    let mut partial = run::Partial::default();
    let base = match diff::resolve_commit(&opts.repo, &opts.base) {
        Ok(id) => id,
        Err(e) => return fail(e.into(), partial),
    };
    partial.baseline = Some(base.clone());
    let candidate = match diff::resolve_commit(&opts.repo, &opts.candidate) {
        Ok(id) => id,
        Err(e) => return fail(e.into(), partial),
    };
    partial.candidate = Some(candidate.clone());
    if selection == Selection::Automatic {
        match integrity::changed_tests(&opts.repo, &base, &candidate) {
            Ok(tests) => opts.tests = tests,
            Err(e) => {
                let error = run::Error::Io {
                    context: "cannot find the tests the candidate changed".to_owned(),
                    source: io::Error::other(e),
                };
                return fail(error, partial);
            }
        }
    }
    let integrity = integrity::check(&opts.repo, base.as_str(), candidate.as_str(), &opts.tests);
    // Both analyses use the resolved commits, even if a branch moves while the run is in progress. `opts`
    // keeps the revisions as given, for the report.
    let mut resolved = opts.clone();
    resolved.base = base.as_str().to_owned();
    resolved.candidate = candidate.as_str().to_owned();
    (run::execute(&resolved), integrity)
}

/// Writes the report to `path`, which must not exist: checks the path again, then creates the file there with
/// `create_new` (which never opens an existing file or follows a link) and writes it through that handle. No
/// other file is created, and nothing is ever removed or replaced by name: a file or link that appears at the
/// path meanwhile is kept, and the write fails. If writing fails after the file was created, the file this
/// process holds open is emptied through its handle and left in place for the user to remove. After writing,
/// the path is checked to still hold this file ([`delivered`]); if another process moved or replaced it, the
/// run fails rather than naming a report that may not be there. That check narrows the window but cannot close
/// it: a concurrent rename or replacement right after it is not detected.
fn write_report(repo: &Path, path: &Path, contents: &str) -> Result<PathBuf, String> {
    let target = check_report_path(repo, path)?;
    let fail = |e: io::Error| format!("cannot write the report to {}: {e}", shown(&target));
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            return Err(format!(
                "a file appeared at {} while the report was being written; it was kept",
                shown(&target)
            ));
        }
        Err(e) => return Err(fail(e)),
    };
    let written = file
        .write_all(contents.as_bytes())
        .and_then(|()| file.sync_all());
    match written {
        Ok(()) if delivered(&file, &target, contents) => Ok(target),
        Ok(()) => Err(format!(
            "the report was written, but {} no longer holds it: the file was moved or replaced while the \
             report was being written. Nothing was removed; check that path before using it",
            shown(&target)
        )),
        Err(e) => {
            let emptied = file.set_len(0).and_then(|()| file.sync_all()).is_ok();
            Err(format!(
                "{}; the incomplete file {} was left there{}, remove it",
                fail(e),
                shown(&target),
                if emptied { " empty" } else { "" }
            ))
        }
    }
}

/// Whether `target` still names the file this process created and wrote through `file`: a regular file (not a
/// link) with the same identity (device and inode on Unix, volume and file index on Windows) and the report's
/// contents. This detects a destination moved or replaced before the check; nothing can stop it from being
/// moved or replaced right after, so it is a best-effort check, not an ownership guarantee.
fn delivered(file: &fs::File, target: &Path, contents: &str) -> bool {
    if !fs::symlink_metadata(target).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(mut there) = fs::File::open(target) else {
        return false;
    };
    let mut bytes = Vec::new();
    file_id(file).is_some_and(|id| file_id(&there) == Some(id))
        && io::Read::read_to_end(&mut there, &mut bytes).is_ok()
        && bytes == contents.as_bytes()
}

/// The identity of an open file: device and inode.
#[cfg(unix)]
fn file_id(file: &fs::File) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    file.metadata().ok().map(|m| (m.dev(), m.ino()))
}

/// The identity of an open file: volume serial number and file index.
#[cfg(windows)]
fn file_id(file: &fs::File) -> Option<(u32, u32, u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    // SAFETY: an all-zero BY_HANDLE_FILE_INFORMATION is a valid value of this plain C struct.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle stays open for the call, and `info` is a valid, writable out pointer.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0;
    ok.then_some((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

/// No portable identity elsewhere: the contents are still compared.
#[cfg(not(any(unix, windows)))]
fn file_id(_: &fs::File) -> Option<()> {
    Some(())
}

/// The absolute path to write the report to. Refuses a path inside the repository or any worktree linked to it
/// (working trees and git directories), so a report can never overwrite a file under verification, and
/// refuses a path where anything exists: reports are never replaced.
fn check_report_path(repo: &Path, path: &Path) -> Result<PathBuf, String> {
    let cwd =
        std::env::current_dir().map_err(|e| format!("cannot read the current directory: {e}"))?;
    let path = cwd.join(path);
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(format!("--json {} does not name a file", path.display()));
    };
    let parent = fs::canonicalize(parent).map_err(|e| {
        format!(
            "--json: the directory {} does not exist or cannot be read ({e})",
            parent.display()
        )
    })?;
    let target = parent.join(name);
    for protected in protected_dirs(&cwd.join(repo)) {
        if target.starts_with(&protected) {
            return Err(format!(
                "refusing to write the report to {}: it is inside the repository ({}). Choose a path outside \
                 it, or use `--json -` for standard output",
                shown(&target),
                shown(&protected)
            ));
        }
    }
    // Nothing at the path is replaced or followed, so the check above covers where the report goes.
    if let Ok(meta) = fs::symlink_metadata(&target) {
        let shown_target = shown(&target);
        let what = if meta.is_dir() {
            "is a directory"
        } else if meta.is_file() {
            "already exists"
        } else {
            "is a link or special file"
        };
        return Err(format!(
            "--json {shown_target} {what}; ProveFix never replaces an existing file. Remove it or choose \
             another path"
        ));
    }
    Ok(target)
}

/// A path for display, without the `\\?\` prefix that `fs::canonicalize` adds to drive paths on Windows.
fn shown(path: &Path) -> String {
    let text = path.display().to_string();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.to_owned(),
        _ => text,
    }
}

/// The repository path as given, its top level, its git directories (the common one holds the administrative
/// directories of every linked worktree) and every worktree linked to it, canonicalized.
fn protected_dirs(repo: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::canonicalize(repo).into_iter().collect();
    let git = |args: &[&str]| -> Vec<String> {
        match diff::git_command(repo).args(args).output() {
            Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(|l| l.trim().to_owned())
                .collect(),
            _ => Vec::new(),
        }
    };
    let mut paths = git(&[
        "rev-parse",
        "--path-format=absolute",
        "--show-toplevel",
        "--git-dir",
        "--git-common-dir",
    ]);
    paths.extend(
        git(&["worktree", "list", "--porcelain"])
            .into_iter()
            .filter_map(|l| l.strip_prefix("worktree ").map(str::to_owned)),
    );
    dirs.extend(paths.iter().filter_map(|p| fs::canonicalize(p).ok()));
    dirs
}

/// The human-readable summary, with control characters escaped (see [`crate::printable`]).
fn summarize(report: &report::Report, json_path: Option<&Path>) -> String {
    let j = report.json();
    let s = |v: &Value| v.as_str().unwrap_or("").to_owned();
    let mut out = String::new();
    let label = match report.verdict {
        Verdict::EvidenceBacked => {
            "EVIDENCE-BACKED (differential evidence for the selected tests; not proof)"
        }
        Verdict::Failed => "FAILED",
        Verdict::Suspicious => "SUSPICIOUS",
        Verdict::Inconclusive => "INCONCLUSIVE",
        Verdict::Error => "ERROR",
    };
    let _ = writeln!(out, "provefix verify: {label}");

    let execution = &j["execution"];
    let commits = if execution.is_null() {
        &j["partial_execution"]["commits"]
    } else {
        &execution["commits"]
    };
    for side in ["baseline", "candidate"] {
        let requested = s(&j["requested"][side]);
        match commits[side].as_str() {
            Some(id) => {
                let _ = writeln!(
                    out,
                    "  {side:<10} {}  ({requested})",
                    &id[..id.len().min(12)]
                );
            }
            None => {
                let _ = writeln!(out, "  {side:<10} {requested}");
            }
        }
    }

    let tests = j["selected_tests"].as_array().cloned().unwrap_or_default();
    let how = match s(&j["requested"]["selection"]).as_str() {
        "automatic" => "automatically: added or modified by the candidate",
        _ => "explicitly",
    };
    let _ = writeln!(out, "  tests      {} selected {how}", tests.len());
    for test in &tests {
        let (path, name) = (s(&test["path"]), s(&test["name"]));
        let outcome = |side: &str| -> String {
            let run = &execution[side];
            if run.is_null() {
                return "not run".to_owned();
            }
            let build = s(&run["build"]["status"]);
            if build != "compiled" {
                return format!("build {}", build.replace('_', " "));
            }
            let attempts = run["tests"]
                .as_array()
                .and_then(|t| {
                    t.iter()
                        .find(|t| s(&t["path"]) == path && s(&t["name"]) == name)
                })
                .and_then(|t| t["attempts"].as_array().cloned())
                .unwrap_or_default();
            let mut outcomes: Vec<String> = attempts.iter().map(|a| s(&a["outcome"])).collect();
            outcomes.dedup();
            if outcomes.is_empty() {
                "not run".to_owned()
            } else {
                outcomes.join("/").replace('_', " ")
            }
        };
        let _ = writeln!(
            out,
            "    {path}::{name}   baseline: {}   candidate: {}",
            outcome("baseline"),
            outcome("candidate")
        );
    }

    let findings = j["integrity"]["findings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let count = |severity: &str| {
        findings
            .iter()
            .filter(|f| f["severity"] == severity)
            .count()
    };
    let integrity = match s(&j["verification"]["integrity"]).as_str() {
        "not_performed" => "not performed".to_owned(),
        "no_suspicious_findings" => {
            "no suspicious findings (heuristic; not proof the tests are intact)".to_owned()
        }
        "incomplete" => "INCOMPLETE: part of the change could not be analyzed".to_owned(),
        other => other.replace('_', " "),
    };
    let _ = writeln!(
        out,
        "  integrity  {integrity}; {} suspicious, {} unchecked, {} info",
        count("suspicious"),
        count("unchecked"),
        count("info")
    );

    let reasons = j["reasons"].as_array().cloned().unwrap_or_default();
    if !reasons.is_empty() {
        let _ = writeln!(out, "reasons:");
        let mut integrity_codes = Vec::new();
        for r in &reasons {
            let code = s(&r["code"]);
            // One reason per integrity finding: summarize them, since the findings are listed below.
            if code == "integrity_finding" || code == "integrity_incomplete" {
                if !integrity_codes.contains(&code) {
                    let n = reasons.iter().filter(|o| s(&o["code"]) == code).count();
                    let _ = writeln!(
                        out,
                        "  [{}] {code}: {n} finding(s), listed under integrity findings",
                        s(&r["level"])
                    );
                    integrity_codes.push(code);
                }
                continue;
            }
            let mut line = format!("  [{}] {code}", s(&r["level"]));
            if !r["test"].is_null() {
                let _ = write!(
                    line,
                    "  {}::{}",
                    s(&r["test"]["path"]),
                    s(&r["test"]["name"])
                );
            }
            if let Some(detail) = r["detail"].as_str() {
                let first = detail.lines().next().unwrap_or("");
                let _ = write!(line, ": {}", truncate(first, 300));
            }
            let _ = writeln!(out, "{line}");
        }
    }

    const SHOWN: usize = 20;
    if !findings.is_empty() {
        let _ = writeln!(out, "integrity findings:");
        // Suspicious and unchecked first: they decide the verdict.
        let rank = |f: &Value| match f["severity"].as_str() {
            Some("suspicious") => 0,
            Some("unchecked") => 1,
            _ => 2,
        };
        let mut sorted = findings.clone();
        sorted.sort_by_key(rank);
        for f in sorted.iter().take(SHOWN) {
            let _ = writeln!(
                out,
                "  [{}] {} {} {}: {}",
                s(&f["severity"]),
                s(&f["rule"]),
                s(&f["code"]),
                f["path"].as_str().unwrap_or("-"),
                truncate(&s(&f["message"]), 300)
            );
        }
        if sorted.len() > SHOWN {
            let _ = writeln!(
                out,
                "  ... {} more in the JSON report",
                sorted.len() - SHOWN
            );
        }
    }

    for w in j["warnings"].as_array().into_iter().flatten() {
        let _ = writeln!(out, "warning: {}: {}", s(&w["code"]), s(&w["detail"]));
    }
    for l in j["cleanup"]["leftovers"].as_array().into_iter().flatten() {
        let _ = writeln!(
            out,
            "  {}\n    remove with: {}",
            s(&l["path"]),
            s(&l["remedy"])
        );
    }
    let _ = writeln!(out, "{}", report.explanation);
    if let Some(path) = json_path {
        let _ = writeln!(out, "report: {}", shown(path));
    }
    // The summary quotes test source, compiler and build-script output: none of it may drive the terminal.
    crate::printable(&out)
}

fn truncate(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn delivery_check_detects_a_moved_or_replaced_report() {
        // Acceptance review: a report moved or replaced after it was created was still named as written.
        let dir = std::env::temp_dir().join(format!("provefix-delivery-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("report.json");
        let create = || {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
                .unwrap();
            file.write_all(b"report").unwrap();
            file
        };
        let file = create();
        assert!(delivered(&file, &target, "report"));
        assert!(!delivered(&file, &target, "other contents"));
        // Moved away: nothing at the path.
        fs::rename(&target, dir.join("moved.json")).unwrap();
        assert!(!delivered(&file, &target, "report"));
        // Replaced by a different file with the same contents.
        fs::write(&target, "report").unwrap();
        assert!(!delivered(&file, &target, "report"));
        // The new file is itself delivered.
        fs::remove_file(&target).unwrap();
        let other = create();
        assert!(delivered(&other, &target, "report"));
        drop((file, other));
        fs::remove_dir_all(&dir).unwrap();
    }

    fn verify_args(list: &[&str]) -> Result<VerifyArgs, String> {
        let mut all = vec!["verify"];
        all.extend_from_slice(list);
        match parse(args(&all))? {
            Command::Verify(v) => Ok(v),
            other => panic!("expected verify, got {other:?}"),
        }
    }

    #[test]
    fn parses_every_option() {
        let v = verify_args(&[
            "--repo",
            "r",
            "--base=HEAD~1",
            "--candidate",
            "HEAD",
            "--test",
            "tests/a.rs::m::t",
            "--test",
            r"tests\b\main.rs::u",
            "--timeout",
            "30",
            "--repeat=3",
            "--json",
            "out.json",
            "--keep-worktrees",
        ])
        .unwrap();
        assert_eq!(v.repo, PathBuf::from("r"));
        assert_eq!((v.base.as_str(), v.candidate.as_str()), ("HEAD~1", "HEAD"));
        assert_eq!(
            v.tests,
            [
                TestSelector::new("tests/a.rs", "m::t"),
                TestSelector::new("tests/b/main.rs", "u")
            ]
        );
        assert_eq!(v.timeout, Duration::from_secs(30));
        assert_eq!(v.repeat.get(), 3);
        assert_eq!(v.json, Some(JsonOut::File(PathBuf::from("out.json"))));
        assert!(v.keep_worktrees);
    }

    #[test]
    fn defaults_follow_the_plan() {
        let v = verify_args(&["--base", "a", "--candidate", "b"]).unwrap();
        assert_eq!(v.repo, PathBuf::from("."));
        assert!(v.tests.is_empty());
        assert_eq!(v.timeout, Duration::from_secs(300));
        assert_eq!(v.repeat.get(), 2);
        assert_eq!(v.json, None);
        assert!(!v.keep_worktrees);
        assert_eq!(
            verify_args(&["--base", "a", "--candidate", "b", "--json", "-"])
                .unwrap()
                .json,
            Some(JsonOut::Stdout)
        );
    }

    #[test]
    fn rejects_bad_usage_with_actionable_messages() {
        for (list, expected) in [
            (&["--candidate", "b"][..], "missing --base"),
            (&["--base", "a"][..], "missing --candidate"),
            (
                &["--base", "a", "--base", "b", "--candidate", "c"][..],
                "more than once",
            ),
            (
                &["--base", "a", "--candidate", "b", "--timeout", "0"][..],
                "--timeout must be",
            ),
            (
                &["--base", "a", "--candidate", "b", "--repeat", "x"][..],
                "--repeat must be",
            ),
            (
                &["--base", "a", "--candidate", "b", "--test", "doubles"][..],
                "tests/<file>.rs::<test name>",
            ),
            (
                &["--base", "a", "--candidate", "b", "--test", "src/lib.rs::t"][..],
                "tests/<file>.rs",
            ),
            (
                &["--base", "a", "--candidate", "b", "--frobnicate"][..],
                "unknown option `--frobnicate`",
            ),
            (
                &["--base", "a", "--candidate", "b", "extra"][..],
                "unexpected argument `extra`",
            ),
            (&["--base"][..], "--base needs a value"),
            (
                &["--base", "a", "--candidate", "b", "--keep-worktrees=yes"][..],
                "unknown option",
            ),
        ] {
            let err = verify_args(list).unwrap_err();
            assert!(err.contains(expected), "{list:?}: {err}");
        }
        assert!(parse(args(&[])).unwrap_err().contains("missing command"));
        assert!(
            parse(args(&["check"]))
                .unwrap_err()
                .contains("unknown command `check`")
        );
    }

    #[test]
    fn help_and_version() {
        for a in [&["--help"][..], &["-h"], &["help"], &["verify", "--help"]] {
            assert_eq!(parse(args(a)).unwrap(), Command::Help);
        }
        assert_eq!(parse(args(&["--version"])).unwrap(), Command::Version);
        assert_eq!(parse(args(&["-V"])).unwrap(), Command::Version);
    }

    #[test]
    fn exit_codes_are_the_documented_ones() {
        assert_eq!(exit_code(Verdict::EvidenceBacked), 0);
        assert_eq!(exit_code(Verdict::Failed), 1);
        assert_eq!(exit_code(Verdict::Suspicious), 2);
        assert_eq!(exit_code(Verdict::Inconclusive), 3);
        assert_eq!(exit_code(Verdict::Error), 4);
    }

    #[test]
    fn truncates_on_char_boundaries() {
        assert_eq!(truncate("héllo", 2), "hé…");
        assert_eq!(truncate("hi", 2), "hi");
    }

    #[test]
    fn shows_drive_paths_without_the_verbatim_prefix() {
        assert_eq!(shown(Path::new(r"\\?\C:\a\b.json")), r"C:\a\b.json");
        assert_eq!(
            shown(Path::new(r"\\?\UNC\srv\share\b.json")),
            r"\\?\UNC\srv\share\b.json"
        );
        assert_eq!(shown(Path::new("out/b.json")), "out/b.json");
    }
}
