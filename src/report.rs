//! Turn an execution (or a harness failure) and integrity findings into a verdict and a JSON report.
//!
//! The verdict is the most severe level among the reasons, in this order of precedence:
//! `error`, `suspicious`, `failed`, `inconclusive`, `evidence_backed`. Every reason has a fixed code and level
//! ([`ReasonCode`]), so the same inputs always give the same verdict. `evidence_backed` requires that every
//! selected test failed consistently on the baseline and passed consistently on the candidate, and that nothing
//! else raised a reason. A compile error, crash, timeout, missing target or zero executed tests on either side
//! is never evidence.
//!
//! Execution outcomes and integrity findings are kept in the report as they are, independently of the verdict.
//! The JSON uses sorted object keys and a fixed layout, so equal reports serialize to equal bytes.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::run::{
    self, Attempt, Build, CleanupReport, Execution, Exit, Options, SideRun, Stage, TestOutcome,
    TestSelector,
};

/// Identifies the JSON layout; incremented on any incompatible change.
pub const SCHEMA: &str = "provefix.report";
pub const SCHEMA_VERSION: u64 = 1;

/// Overall verdict. Ordered by precedence: a later variant wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Verdict {
    /// Every selected test failed on the baseline and passed on the candidate. Differential evidence for those
    /// tests only, not proof that the change is correct.
    EvidenceBacked,
    /// The run produced no differential evidence: both sides pass, a build or test did not complete, results
    /// differ between repeats, or a test did not run.
    Inconclusive,
    /// The candidate does not compile (rustc error), or a selected test fails on the candidate.
    Failed,
    /// An integrity finding of severity `suspicious`.
    Suspicious,
    /// The harness could not produce a trustworthy result.
    Error,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::EvidenceBacked => "evidence_backed",
            Verdict::Inconclusive => "inconclusive",
            Verdict::Failed => "failed",
            Verdict::Suspicious => "suspicious",
            Verdict::Error => "error",
        }
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why the verdict is what it is. Each code has one fixed level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReasonCode {
    // Error: the harness failed or its result cannot be trusted.
    RevisionError,
    UnsupportedTestPath,
    InvalidSelector,
    NoTestsSelected,
    OverlayMismatch,
    IoError,
    Interrupted,
    TestsTampered,
    // Suspicious.
    IntegrityFinding,
    // Inconclusive: part of the integrity analysis could not be done.
    IntegrityIncomplete,
    // Failed.
    CandidateCompileError,
    CandidateTestFailed,
    // Inconclusive: a side did not build.
    BaselineCompileError,
    BaselineBuildError,
    BaselineBuildTimedOut,
    CandidateBuildError,
    CandidateBuildTimedOut,
    // Inconclusive: a test did not give a differential result.
    BaselineTestPassed,
    BaselineTestCrashed,
    BaselineTestTimedOut,
    BaselineTestNotRun,
    BaselineTestMissing,
    BaselineTestFlaky,
    CandidateTestCrashed,
    CandidateTestTimedOut,
    CandidateTestNotRun,
    CandidateTestMissing,
    CandidateTestFlaky,
    // Evidence-backed.
    FailsOnBaselinePassesOnCandidate,
}

impl ReasonCode {
    pub fn as_str(self) -> &'static str {
        use ReasonCode::*;
        match self {
            RevisionError => "revision_error",
            UnsupportedTestPath => "unsupported_test_path",
            InvalidSelector => "invalid_selector",
            NoTestsSelected => "no_tests_selected",
            OverlayMismatch => "overlay_mismatch",
            IoError => "io_error",
            Interrupted => "interrupted",
            TestsTampered => "tests_tampered",
            IntegrityFinding => "integrity_finding",
            IntegrityIncomplete => "integrity_incomplete",
            CandidateCompileError => "candidate_compile_error",
            CandidateTestFailed => "candidate_test_failed",
            BaselineCompileError => "baseline_compile_error",
            BaselineBuildError => "baseline_build_error",
            BaselineBuildTimedOut => "baseline_build_timed_out",
            CandidateBuildError => "candidate_build_error",
            CandidateBuildTimedOut => "candidate_build_timed_out",
            BaselineTestPassed => "baseline_test_passed",
            BaselineTestCrashed => "baseline_test_crashed",
            BaselineTestTimedOut => "baseline_test_timed_out",
            BaselineTestNotRun => "baseline_test_not_run",
            BaselineTestMissing => "baseline_test_missing",
            BaselineTestFlaky => "baseline_test_flaky",
            CandidateTestCrashed => "candidate_test_crashed",
            CandidateTestTimedOut => "candidate_test_timed_out",
            CandidateTestNotRun => "candidate_test_not_run",
            CandidateTestMissing => "candidate_test_missing",
            CandidateTestFlaky => "candidate_test_flaky",
            FailsOnBaselinePassesOnCandidate => "fails_on_baseline_passes_on_candidate",
        }
    }

    pub fn verdict(self) -> Verdict {
        use ReasonCode::*;
        match self {
            RevisionError | UnsupportedTestPath | InvalidSelector | NoTestsSelected
            | OverlayMismatch | IoError | Interrupted | TestsTampered => Verdict::Error,
            IntegrityFinding => Verdict::Suspicious,
            CandidateCompileError | CandidateTestFailed => Verdict::Failed,
            FailsOnBaselinePassesOnCandidate => Verdict::EvidenceBacked,
            _ => Verdict::Inconclusive,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reason {
    pub code: ReasonCode,
    /// The selected test the reason is about, if it is about one.
    pub test: Option<TestSelector>,
    pub detail: Option<String>,
}

impl Reason {
    fn new(code: ReasonCode) -> Self {
        Self {
            code,
            test: None,
            detail: None,
        }
    }

    fn test(mut self, selector: &TestSelector) -> Self {
        self.test = Some(selector.clone());
        self
    }

    fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

/// How serious an integrity finding is. `Info` never affects the verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    /// A change worth knowing about that is not a sign of weakening by itself.
    Info,
    /// Part of the change could not be analyzed, so the analysis is incomplete there.
    Unchecked,
    /// Heuristic evidence that verification may have been weakened; not proof.
    Suspicious,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Info => "info",
            Severity::Unchecked => "unchecked",
            Severity::Suspicious => "suspicious",
        }
    }
}

/// One integrity finding, produced by [`crate::integrity::check`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// The integrity rule that produced it, e.g. `IR3`, or `analysis` for coverage gaps.
    pub rule: String,
    /// Stable machine-readable code, e.g. `assertion_removed`.
    pub code: String,
    pub severity: Severity,
    /// Repository-relative path the finding is about, if any.
    pub path: Option<String>,
    pub message: String,
}

/// The integrity input to a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Integrity {
    /// No integrity analysis ran. The report says so in its limitations.
    NotPerformed,
    Performed(Vec<Finding>),
}

/// Whether the selected tests gave differential evidence. Independent of integrity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Differential {
    /// Every selected test failed on the baseline and passed on the candidate.
    Evidence,
    /// The run completed without that result for every test.
    NoEvidence,
    /// The run stopped with an error before producing a result.
    NotCompleted,
}

impl Differential {
    pub fn as_str(self) -> &'static str {
        match self {
            Differential::Evidence => "evidence",
            Differential::NoEvidence => "no_evidence",
            Differential::NotCompleted => "not_completed",
        }
    }
}

/// Whether the tests themselves were checked for weakening or manipulation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityStatus {
    /// No integrity analysis ran: the tests' integrity is **not** verified.
    NotPerformed,
    /// The analysis covered the whole change and reported nothing of severity `suspicious`.
    /// This is a heuristic result, not proof that the tests are intact.
    NoSuspiciousFindings,
    /// Part of the change could not be analyzed and nothing suspicious was found elsewhere.
    Incomplete,
    SuspiciousFindings,
}

impl IntegrityStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            IntegrityStatus::NotPerformed => "not_performed",
            IntegrityStatus::NoSuspiciousFindings => "no_suspicious_findings",
            IntegrityStatus::Incomplete => "incomplete",
            IntegrityStatus::SuspiciousFindings => "suspicious_findings",
        }
    }
}

/// What the run established, stated separately so `evidence_backed` is never read as "integrity verified".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verification {
    pub differential: Differential,
    pub integrity: IntegrityStatus,
}

/// A problem worth attention that does not change the verdict or any test outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarningCode {
    /// Some temporary worktrees or directories could not be removed.
    CleanupIncomplete,
    /// The worktrees were kept on request and must be removed by hand.
    WorktreesRetained,
}

impl WarningCode {
    pub fn as_str(self) -> &'static str {
        match self {
            WarningCode::CleanupIncomplete => "cleanup_incomplete",
            WarningCode::WorktreesRetained => "worktrees_retained",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    pub code: WarningCode,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub verdict: Verdict,
    /// In a fixed order: build reasons, then per test in selection order, then tampering, then integrity.
    pub reasons: Vec<Reason>,
    pub verification: Verification,
    /// One paragraph stating what the verdict does and does not establish.
    pub explanation: String,
    pub warnings: Vec<Warning>,
    json: Value,
}

impl Report {
    /// The report as a JSON value.
    pub fn json(&self) -> &Value {
        &self.json
    }

    /// The report as pretty-printed JSON with a trailing newline. Equal reports give equal bytes.
    pub fn to_json_string(&self) -> String {
        let mut text = serde_json::to_string_pretty(&self.json).expect("a JSON value serializes");
        text.push('\n');
        text
    }
}

/// How the selected tests were chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    /// Named by the caller.
    Explicit,
    /// The tests the candidate adds or modifies under `tests/`, found by [`crate::integrity::changed_tests`].
    Automatic,
}

impl Selection {
    pub fn as_str(self) -> &'static str {
        match self {
            Selection::Explicit => "explicit",
            Selection::Automatic => "automatic",
        }
    }
}

/// Build the report for one invocation of [`run::execute`] with explicitly selected tests.
///
/// On a failure the verdict is `error`. Whatever the run had established is reported under
/// `partial_execution`, but none of it is assessed.
pub fn report(
    opts: &Options,
    result: &Result<Execution, run::Failure>,
    integrity: &Integrity,
) -> Report {
    report_with_selection(opts, result, integrity, Selection::Explicit)
}

/// [`report`], recording how the tests were selected.
pub fn report_with_selection(
    opts: &Options,
    result: &Result<Execution, run::Failure>,
    integrity: &Integrity,
    selection: Selection,
) -> Report {
    let (reasons, cleanup) = match result {
        Ok(execution) => (
            assess(&opts.tests, execution, integrity),
            Some(&execution.cleanup),
        ),
        Err(failure) => (
            vec![Reason::new(error_code(&failure.error)).detail(failure.error.to_string())],
            failure.partial.cleanup.as_ref(),
        ),
    };
    let verdict = verdict(&reasons);
    let verification = Verification {
        differential: match result {
            Err(_) => Differential::NotCompleted,
            Ok(_) if differential_evidence(&reasons) => Differential::Evidence,
            Ok(_) => Differential::NoEvidence,
        },
        integrity: match integrity {
            Integrity::NotPerformed => IntegrityStatus::NotPerformed,
            Integrity::Performed(findings)
                if findings.iter().any(|f| f.severity == Severity::Suspicious) =>
            {
                IntegrityStatus::SuspiciousFindings
            }
            Integrity::Performed(findings)
                if findings.iter().any(|f| f.severity == Severity::Unchecked) =>
            {
                IntegrityStatus::Incomplete
            }
            Integrity::Performed(_) => IntegrityStatus::NoSuspiciousFindings,
        },
    };
    let warnings: Vec<Warning> = cleanup
        .filter(|c| !c.leftovers.is_empty())
        .map(|c| match c.retained {
            true => Warning {
                code: WarningCode::WorktreesRetained,
                detail: "The worktrees were kept on request; they stay registered and locked in the repository until removed with the commands in `cleanup.leftovers`."
                    .to_owned(),
            },
            false => Warning {
                code: WarningCode::CleanupIncomplete,
                detail: format!(
                    "{} temporary path(s) could not be removed; test outcomes are unaffected. See `cleanup.leftovers`.",
                    c.leftovers.len()
                ),
            },
        })
        .into_iter()
        .collect();
    let cleanup_incomplete = warnings
        .iter()
        .any(|w| w.code == WarningCode::CleanupIncomplete);
    let explanation = explain(verdict, &reasons, verification, cleanup_incomplete, result);
    let json = to_json(&Parts {
        opts,
        result,
        integrity,
        verdict,
        reasons: &reasons,
        verification,
        explanation: &explanation,
        warnings: &warnings,
        cleanup,
        selection,
    });
    Report {
        verdict,
        reasons,
        verification,
        explanation,
        warnings,
        json,
    }
}

/// True if the execution reasons, ignoring integrity reasons, are all differential evidence.
fn differential_evidence(reasons: &[Reason]) -> bool {
    let execution: Vec<&Reason> = reasons
        .iter()
        .filter(|r| {
            !matches!(
                r.code,
                ReasonCode::IntegrityFinding | ReasonCode::IntegrityIncomplete
            )
        })
        .collect();
    !execution.is_empty()
        && execution
            .iter()
            .all(|r| r.code.verdict() == Verdict::EvidenceBacked)
}

fn explain(
    verdict: Verdict,
    reasons: &[Reason],
    verification: Verification,
    cleanup_incomplete: bool,
    result: &Result<Execution, run::Failure>,
) -> String {
    let mut text = match verdict {
        Verdict::EvidenceBacked => "Every selected test failed on the baseline and passed on the candidate. \
            This is differential evidence for these tests only, not proof that the change is correct."
            .to_owned(),
        Verdict::Inconclusive if verification.differential == Differential::Evidence => {
            "Every selected test failed on the baseline and passed on the candidate, but the integrity analysis could not cover the whole change; see `reasons`."
                .to_owned()
        }
        Verdict::Inconclusive => {
            "The run produced no differential evidence for at least one selected test; see `reasons`.".to_owned()
        }
        Verdict::Failed => {
            "The candidate does not compile, or a selected test fails on the candidate; see `reasons`.".to_owned()
        }
        Verdict::Suspicious => "Integrity analysis found suspicious changes to the tests. Execution results are \
            reported but should not be relied on."
            .to_owned(),
        Verdict::Error => {
            let detail = reasons
                .first()
                .and_then(|r| r.detail.as_deref())
                .unwrap_or("unknown error");
            let mut text = format!("ProveFix could not produce a trustworthy result: {detail}.");
            if let Err(failure) = result
                && *failure.partial != run::Partial::default()
            {
                text.push_str(" What the run had established is under `partial_execution` and was not assessed.");
            }
            text
        }
    };
    match verification.integrity {
        IntegrityStatus::NotPerformed if verdict == Verdict::EvidenceBacked => text.push_str(
            " Test integrity was NOT verified: weakened or manipulated tests would produce the same result.",
        ),
        IntegrityStatus::NotPerformed => text.push_str(" Test integrity was not verified."),
        IntegrityStatus::NoSuspiciousFindings => text.push_str(
            " Integrity heuristics found no suspicious changes to the tests; this is not proof that the tests are intact.",
        ),
        IntegrityStatus::Incomplete => text.push_str(
            " Integrity analysis was incomplete: parts of the change could not be checked (see `integrity`).",
        ),
        IntegrityStatus::SuspiciousFindings => {}
    }
    if cleanup_incomplete {
        text.push_str(
            " Cleanup was incomplete (see `warnings`); this does not affect the test outcomes.",
        );
    }
    text
}

/// The most severe level among `reasons`. No reasons at all is not evidence of anything.
pub fn verdict(reasons: &[Reason]) -> Verdict {
    reasons
        .iter()
        .map(|r| r.code.verdict())
        .max()
        .unwrap_or(Verdict::Inconclusive)
}

/// Every reason the execution and the integrity findings give, in a fixed order.
pub fn assess(
    selectors: &[TestSelector],
    execution: &Execution,
    integrity: &Integrity,
) -> Vec<Reason> {
    use ReasonCode::*;
    let mut reasons = Vec::new();
    let build_reason = |build: &Build, compile, error, timeout| match build {
        Build::Compiled => None,
        Build::CompileError { diagnostics } => {
            Some(Reason::new(compile).detail(diagnostics.first().cloned().unwrap_or_default()))
        }
        Build::CargoError { detail } => Some(Reason::new(error).detail(detail.clone())),
        Build::TimedOut => Some(Reason::new(timeout)),
    };
    reasons.extend(build_reason(
        &execution.baseline.build,
        BaselineCompileError,
        BaselineBuildError,
        BaselineBuildTimedOut,
    ));
    reasons.extend(build_reason(
        &execution.candidate.build,
        CandidateCompileError,
        CandidateBuildError,
        CandidateBuildTimedOut,
    ));

    for (i, selector) in selectors.iter().enumerate() {
        let base = side_result(&execution.baseline, i);
        let cand = side_result(&execution.candidate, i);
        if base == SideResult::Consistent(&TestOutcome::Failed)
            && cand == SideResult::Consistent(&TestOutcome::Passed)
        {
            reasons.push(Reason::new(FailsOnBaselinePassesOnCandidate).test(selector));
            continue;
        }
        let baseline = [
            BaselineTestPassed,
            BaselineTestCrashed,
            BaselineTestTimedOut,
            BaselineTestNotRun,
            BaselineTestMissing,
            BaselineTestFlaky,
        ];
        let candidate = [
            CandidateTestFailed,
            CandidateTestCrashed,
            CandidateTestTimedOut,
            CandidateTestNotRun,
            CandidateTestMissing,
            CandidateTestFlaky,
        ];
        // On the baseline a failure is the expected result; on the candidate a pass is.
        reasons.extend(test_reason(base, &TestOutcome::Failed, baseline).map(|r| r.test(selector)));
        reasons
            .extend(test_reason(cand, &TestOutcome::Passed, candidate).map(|r| r.test(selector)));
    }

    for tamper in &execution.tamper {
        let stage = match tamper.stage {
            Stage::AfterBuild => "after the build",
            Stage::AfterTests => "after the tests",
        };
        reasons.push(Reason::new(TestsTampered).detail(format!(
            "{} worktree {stage}: {}",
            side_name(tamper.worktree),
            tamper.detail
        )));
    }
    if let Integrity::Performed(findings) = integrity {
        for finding in findings.iter().filter(|f| f.severity != Severity::Info) {
            let code = match finding.severity {
                Severity::Suspicious => IntegrityFinding,
                _ => IntegrityIncomplete,
            };
            reasons.push(Reason::new(code).detail(format!(
                "{} {}: {}",
                finding.rule, finding.code, finding.message
            )));
        }
    }
    reasons
}

#[derive(Debug, PartialEq, Eq)]
enum SideResult<'a> {
    /// The side did not build, so the test did not run; the build reason covers it.
    NotBuilt,
    Consistent(&'a TestOutcome),
    /// Repeats gave different outcomes.
    Flaky(Vec<&'a TestOutcome>),
}

fn side_result(side: &SideRun, index: usize) -> SideResult<'_> {
    let Some(run) = side.tests.get(index) else {
        return SideResult::NotBuilt;
    };
    let outcomes: Vec<&TestOutcome> = run.attempts.iter().map(|a| &a.outcome).collect();
    match outcomes.first() {
        None => SideResult::NotBuilt,
        Some(first) if outcomes.iter().all(|o| o == first) => SideResult::Consistent(first),
        Some(_) => SideResult::Flaky(outcomes),
    }
}

/// The reason for one side's result, unless it is `expected`. `codes` holds, in order, the codes for: the
/// other of passed/failed, crashed, timed out, not run, missing target, flaky.
fn test_reason(
    result: SideResult,
    expected: &TestOutcome,
    codes: [ReasonCode; 6],
) -> Option<Reason> {
    let [other, crashed, timed_out, not_run, missing, flaky] = codes;
    match result {
        SideResult::NotBuilt => None,
        SideResult::Consistent(outcome) if outcome == expected => None,
        SideResult::Consistent(outcome) => Some(match outcome {
            TestOutcome::Passed | TestOutcome::Failed => Reason::new(other),
            TestOutcome::Crashed { exit } => Reason::new(crashed).detail(exit_text(*exit)),
            TestOutcome::TimedOut => Reason::new(timed_out),
            TestOutcome::NotRun { ignored: true } => {
                Reason::new(not_run).detail("the test is ignored")
            }
            TestOutcome::NotRun { ignored: false } => {
                Reason::new(not_run).detail("no test with this exact name ran")
            }
            TestOutcome::TargetMissing => Reason::new(missing),
        }),
        SideResult::Flaky(outcomes) => {
            let names: Vec<&str> = outcomes.iter().map(|o| outcome_name(o)).collect();
            Some(Reason::new(flaky).detail(names.join(", ")))
        }
    }
}

fn error_code(e: &run::Error) -> ReasonCode {
    match e {
        run::Error::Diff(_) => ReasonCode::RevisionError,
        run::Error::UnsupportedTestPath { .. } => ReasonCode::UnsupportedTestPath,
        run::Error::InvalidSelector { .. } => ReasonCode::InvalidSelector,
        run::Error::NoTestsSelected => ReasonCode::NoTestsSelected,
        run::Error::Io { .. } => ReasonCode::IoError,
        run::Error::Overlay { .. } => ReasonCode::OverlayMismatch,
        run::Error::Interrupted => ReasonCode::Interrupted,
    }
}

/// What the report cannot vouch for. Always present, so a reader never has to infer it.
fn limitations(integrity: &Integrity) -> Vec<&'static str> {
    let mut list = vec![
        "Differential evidence covers only the selected tests. It is not proof that the change is correct or complete.",
        "Only the selected integration tests ran: unit tests in src/, doc tests, other test targets, other platforms and other toolchains were not run.",
        "Worktrees and offline Cargo are not a security sandbox: build scripts, procedural macros and tests from the candidate ran with the user's rights and could have forged results.",
        "Tamper detection covers only the overlaid tests/ tree.",
    ];
    match integrity {
        Integrity::NotPerformed => {
            list.push("Integrity checks for weakened or manipulated tests were not performed.")
        }
        Integrity::Performed(_) => list.push(
            "Integrity findings are syntactic heuristics over the test sources: they are evidence to review, not proof of manipulation, and finding nothing is not proof the tests are intact.",
        ),
    }
    list
}

const SCOPE: &str = "Differential evidence for the selected tests on this platform and toolchain; not proof of correctness.";

struct Parts<'a> {
    opts: &'a Options,
    result: &'a Result<Execution, run::Failure>,
    integrity: &'a Integrity,
    verdict: Verdict,
    reasons: &'a [Reason],
    verification: Verification,
    explanation: &'a str,
    warnings: &'a [Warning],
    cleanup: Option<&'a CleanupReport>,
    selection: Selection,
}

fn to_json(parts: &Parts) -> Value {
    let Parts {
        opts,
        result,
        integrity,
        verdict,
        reasons,
        verification,
        explanation,
        warnings,
        cleanup,
        selection,
    } = *parts;
    json!({
        "schema": SCHEMA,
        "schema_version": SCHEMA_VERSION,
        "verdict": verdict.as_str(),
        "scope": SCOPE,
        "explanation": explanation,
        "verification": {
            "differential": verification.differential.as_str(),
            "integrity": verification.integrity.as_str(),
            // The analysis ran and covered the whole change. Says nothing about what it found.
            "integrity_checked": matches!(
                integrity,
                Integrity::Performed(findings)
                    if findings.iter().all(|f| f.severity != Severity::Unchecked)
            ),
        },
        "warnings": warnings.iter().map(|w| json!({
            "code": w.code.as_str(),
            "detail": w.detail,
        })).collect::<Vec<_>>(),
        "cleanup": cleanup_json(cleanup),
        "reasons": reasons.iter().map(reason_json).collect::<Vec<_>>(),
        "requested": {
            "baseline": opts.base,
            "candidate": opts.candidate,
            "repeat": opts.repeat.get(),
            "test_timeout_ms": millis(opts.test_timeout),
            "build_timeout_ms": millis(opts.build_timeout),
            "keep_worktrees": opts.keep_worktrees,
            "selection": selection.as_str(),
        },
        "selected_tests": opts.tests.iter().map(selector_json).collect::<Vec<_>>(),
        "execution": result.as_ref().ok().map(execution_json),
        "partial_execution": result.as_ref().err().map(|f| partial_json(&f.partial)),
        "integrity": match integrity {
            Integrity::NotPerformed => json!({ "performed": false, "findings": [] }),
            Integrity::Performed(findings) => json!({
                "performed": true,
                "findings": findings.iter().map(finding_json).collect::<Vec<_>>(),
            }),
        },
        "limitations": limitations(integrity),
    })
}

fn reason_json(reason: &Reason) -> Value {
    json!({
        "code": reason.code.as_str(),
        "level": reason.code.verdict().as_str(),
        "test": reason.test.as_ref().map(selector_json),
        "detail": reason.detail,
    })
}

fn selector_json(selector: &TestSelector) -> Value {
    json!({ "path": selector.path, "name": selector.name })
}

fn finding_json(finding: &Finding) -> Value {
    json!({
        "rule": finding.rule,
        "code": finding.code,
        "severity": finding.severity.as_str(),
        "path": finding.path,
        "message": finding.message,
    })
}

fn execution_json(execution: &Execution) -> Value {
    json!({
        "commits": {
            "baseline": execution.baseline.commit.as_str(),
            "candidate": execution.candidate.commit.as_str(),
        },
        "toolchain": execution.toolchain,
        "test_inventory": inventory_json(&execution.tests),
        "baseline": side_json(&execution.baseline),
        "candidate": side_json(&execution.candidate),
        "tamper": tamper_json(&execution.tamper),
        "timings_ms": {
            "prepare": millis(execution.timings.prepare),
            "cleanup": millis(execution.timings.cleanup),
            "total": millis(execution.timings.total),
        },
    })
}

/// `status` is `complete`, `incomplete` (see `leftovers`), `retained` (kept on request; see `leftovers`) or
/// `not_needed` (nothing was created).
fn cleanup_json(cleanup: Option<&CleanupReport>) -> Value {
    match cleanup {
        None => json!({ "status": "not_needed", "run_root": null, "leftovers": [] }),
        Some(c) => json!({
            "status": match (c.retained, c.leftovers.is_empty()) {
                (true, _) => "retained",
                (false, true) => "complete",
                (false, false) => "incomplete",
            },
            "run_root": c.run_root.to_string_lossy(),
            "leftovers": c.leftovers.iter().map(|l| json!({
                "path": l.path.to_string_lossy(),
                "error": l.error,
                "remedy": l.remedy,
            })).collect::<Vec<_>>(),
        }),
    }
}

fn tamper_json(tamper: &[run::Tamper]) -> Value {
    tamper
        .iter()
        .map(|t| {
            json!({
                "worktree": side_name(t.worktree),
                "stage": match t.stage {
                    Stage::AfterBuild => "after_build",
                    Stage::AfterTests => "after_tests",
                },
                "detail": t.detail,
            })
        })
        .collect()
}

fn inventory_json(tests: &crate::diff::Inventory) -> Value {
    tests
        .iter()
        .map(|(path, entry)| json!({ "path": path, "mode": entry.mode, "object": entry.object }))
        .collect()
}

/// What a failed run had established. Sides appear only if their build finished.
fn partial_json(partial: &run::Partial) -> Value {
    let side = |which: run::Side| {
        partial
            .sides
            .iter()
            .find(|(s, _)| *s == which)
            .map(|(_, run)| side_json(run))
    };
    json!({
        "commits": {
            "baseline": partial.baseline.as_ref().map(|c| c.as_str()),
            "candidate": partial.candidate.as_ref().map(|c| c.as_str()),
        },
        "toolchain": partial.toolchain,
        "test_inventory": partial.tests.as_ref().map(inventory_json),
        "baseline": side(run::Side::Baseline),
        "candidate": side(run::Side::Candidate),
        "tamper": tamper_json(&partial.tamper),
    })
}

fn side_json(side: &SideRun) -> Value {
    let build = match &side.build {
        Build::Compiled => json!({ "status": "compiled" }),
        Build::CompileError { diagnostics } => {
            json!({ "status": "compile_error", "diagnostics": diagnostics })
        }
        Build::CargoError { detail } => json!({ "status": "cargo_error", "detail": detail }),
        Build::TimedOut => json!({ "status": "timed_out" }),
    };
    json!({
        "commit": side.commit.as_str(),
        "build": build,
        "build_time_ms": millis(side.build_time),
        "tests": side.tests.iter().map(|run| json!({
            "path": run.selector.path,
            "name": run.selector.name,
            "attempts": run.attempts.iter().map(attempt_json).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

fn attempt_json(attempt: &Attempt) -> Value {
    let mut value = json!({
        "outcome": outcome_name(&attempt.outcome),
        "elapsed_ms": millis(attempt.elapsed),
        "output_truncated": attempt.output_truncated,
        "stdout_tail": attempt.stdout,
        "stderr_tail": attempt.stderr,
    });
    match attempt.outcome {
        TestOutcome::Crashed { exit } => value["exit"] = exit_json(exit),
        TestOutcome::NotRun { ignored } => value["ignored"] = json!(ignored),
        _ => {}
    }
    value
}

fn outcome_name(outcome: &TestOutcome) -> &'static str {
    match outcome {
        TestOutcome::Passed => "passed",
        TestOutcome::Failed => "failed",
        TestOutcome::Crashed { .. } => "crashed",
        TestOutcome::TimedOut => "timed_out",
        TestOutcome::NotRun { .. } => "not_run",
        TestOutcome::TargetMissing => "target_missing",
    }
}

fn exit_json(exit: Exit) -> Value {
    match exit {
        Exit::Code(code) => json!({ "code": code }),
        Exit::Signal(signal) => json!({ "signal": signal }),
        Exit::TimedOut => json!({ "timed_out": true }),
    }
}

fn exit_text(exit: Exit) -> String {
    match exit {
        Exit::Code(code) => format!("exit code {code}"),
        Exit::Signal(signal) => format!("signal {signal}"),
        Exit::TimedOut => "timed out".to_owned(),
    }
}

fn side_name(side: run::Side) -> &'static str {
    match side {
        run::Side::Baseline => "baseline",
        run::Side::Candidate => "candidate",
    }
}

/// Whole milliseconds, saturating; JSON numbers stay integers.
fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::diff::{CommitId, Inventory, TreeEntry};
    use crate::run::{CleanupReport, Side, Tamper, TestRun, Timings};
    use ReasonCode::*;
    use TestOutcome::{Failed, Passed};

    const BASE: &str = "1111111111111111111111111111111111111111";
    const CAND: &str = "2222222222222222222222222222222222222222";

    fn selector(name: &str) -> TestSelector {
        TestSelector::new("tests/regression.rs", name)
    }

    fn attempt(outcome: TestOutcome) -> Attempt {
        Attempt {
            outcome,
            elapsed: Duration::from_millis(7),
            stdout: String::new(),
            stderr: String::new(),
            output_truncated: false,
        }
    }

    /// A side whose build is `build` and whose i-th selected test had the outcomes `tests[i]`.
    fn side(commit: &str, build: Build, tests: &[&[TestOutcome]]) -> SideRun {
        SideRun {
            commit: CommitId::unchecked(commit),
            tests: tests
                .iter()
                .enumerate()
                .map(|(i, outcomes)| TestRun {
                    selector: selector(&format!("t{i}")),
                    attempts: outcomes.iter().cloned().map(attempt).collect(),
                })
                .collect(),
            build,
            build_time: Duration::from_millis(1500),
        }
    }

    fn compiled(commit: &str, tests: &[&[TestOutcome]]) -> SideRun {
        side(commit, Build::Compiled, tests)
    }

    fn execution(baseline: SideRun, candidate: SideRun) -> Execution {
        let mut tests = Inventory::new();
        tests.insert(
            "tests/regression.rs".to_owned(),
            TreeEntry {
                mode: "100644".to_owned(),
                object: "3".repeat(40),
            },
        );
        Execution {
            baseline,
            candidate,
            tests,
            toolchain: Some("stable-x86_64-pc-windows-msvc".to_owned()),
            tamper: Vec::new(),
            cleanup: CleanupReport {
                run_root: PathBuf::from("run-root"),
                leftovers: Vec::new(),
                retained: false,
            },
            timings: Timings {
                prepare: Duration::from_millis(400),
                cleanup: Duration::from_millis(100),
                total: Duration::from_millis(5000),
            },
        }
    }

    fn selectors(n: usize) -> Vec<TestSelector> {
        (0..n).map(|i| selector(&format!("t{i}"))).collect()
    }

    /// The verdict and reason codes for one test with these per-side outcomes.
    fn judge(base: &[TestOutcome], cand: &[TestOutcome]) -> (Verdict, Vec<ReasonCode>) {
        judge_sides(
            compiled(BASE, &[base]),
            compiled(CAND, &[cand]),
            1,
            &Integrity::NotPerformed,
        )
    }

    fn judge_sides(
        base: SideRun,
        cand: SideRun,
        tests: usize,
        integrity: &Integrity,
    ) -> (Verdict, Vec<ReasonCode>) {
        let reasons = assess(&selectors(tests), &execution(base, cand), integrity);
        (verdict(&reasons), reasons.iter().map(|r| r.code).collect())
    }

    fn compile_error() -> Build {
        Build::CompileError {
            diagnostics: vec!["error[E0425]: cannot find function `triple`".to_owned()],
        }
    }

    fn finding(severity: Severity) -> Finding {
        Finding {
            rule: "IR3".to_owned(),
            code: "assertion_removed".to_owned(),
            severity,
            path: Some("tests/regression.rs".to_owned()),
            message: "an assertion was removed".to_owned(),
        }
    }

    #[test]
    fn milestone_verdicts() {
        assert_eq!(
            judge(&[Failed], &[Passed]),
            (
                Verdict::EvidenceBacked,
                vec![FailsOnBaselinePassesOnCandidate]
            )
        );
        assert_eq!(
            judge(&[Passed], &[Passed]),
            (Verdict::Inconclusive, vec![BaselineTestPassed])
        );
        assert_eq!(
            judge_sides(
                side(BASE, compile_error(), &[]),
                compiled(CAND, &[&[Passed]]),
                1,
                &Integrity::NotPerformed
            ),
            (Verdict::Inconclusive, vec![BaselineCompileError])
        );
        assert_eq!(
            judge(&[Failed], &[Failed]),
            (Verdict::Failed, vec![CandidateTestFailed])
        );
        assert_eq!(
            judge_sides(
                compiled(BASE, &[&[Failed]]),
                compiled(CAND, &[&[Passed]]),
                1,
                &Integrity::Performed(vec![finding(Severity::Suspicious)])
            ),
            (
                Verdict::Suspicious,
                vec![FailsOnBaselinePassesOnCandidate, IntegrityFinding]
            )
        );
        assert_eq!(
            judge(&[Failed], &[TestOutcome::TimedOut]),
            (Verdict::Inconclusive, vec![CandidateTestTimedOut])
        );
        assert_eq!(
            judge(
                &[TestOutcome::NotRun { ignored: false }],
                &[TestOutcome::NotRun { ignored: false }]
            ),
            (
                Verdict::Inconclusive,
                vec![BaselineTestNotRun, CandidateTestNotRun]
            )
        );
    }

    #[test]
    fn only_a_consistent_assertion_failure_on_the_baseline_is_evidence() {
        let crash = TestOutcome::Crashed {
            exit: Exit::Code(-1073740791),
        };
        for (outcome, code) in [
            (Passed, BaselineTestPassed),
            (crash, BaselineTestCrashed),
            (TestOutcome::TimedOut, BaselineTestTimedOut),
            (TestOutcome::NotRun { ignored: false }, BaselineTestNotRun),
            (TestOutcome::NotRun { ignored: true }, BaselineTestNotRun),
            (TestOutcome::TargetMissing, BaselineTestMissing),
        ] {
            assert_eq!(
                judge(std::slice::from_ref(&outcome), &[Passed]),
                (Verdict::Inconclusive, vec![code]),
                "{outcome:?}"
            );
        }
        for build in [
            compile_error(),
            Build::CargoError {
                detail: "no test target".into(),
            },
            Build::TimedOut,
        ] {
            let (verdict, _) = judge_sides(
                side(BASE, build.clone(), &[]),
                compiled(CAND, &[&[Passed]]),
                1,
                &Integrity::NotPerformed,
            );
            assert_eq!(verdict, Verdict::Inconclusive, "{build:?}");
        }
    }

    #[test]
    fn candidate_build_results() {
        let base = || compiled(BASE, &[&[Failed]]);
        let judge_build =
            |build| judge_sides(base(), side(CAND, build, &[]), 1, &Integrity::NotPerformed);
        assert_eq!(
            judge_build(compile_error()),
            (Verdict::Failed, vec![CandidateCompileError])
        );
        assert_eq!(
            judge_build(Build::CargoError {
                detail: "offline".into()
            }),
            (Verdict::Inconclusive, vec![CandidateBuildError])
        );
        assert_eq!(
            judge_build(Build::TimedOut),
            (Verdict::Inconclusive, vec![CandidateBuildTimedOut])
        );
        let crash = TestOutcome::Crashed {
            exit: Exit::Signal(6),
        };
        assert_eq!(
            judge(&[Failed], &[crash]),
            (Verdict::Inconclusive, vec![CandidateTestCrashed])
        );
    }

    #[test]
    fn conflicting_repeats_are_flaky_not_evidence() {
        assert_eq!(
            judge(&[Failed, Passed], &[Passed, Passed]),
            (Verdict::Inconclusive, vec![BaselineTestFlaky])
        );
        // A candidate that fails only sometimes is flaky, not a consistent failure.
        assert_eq!(
            judge(&[Failed, Failed], &[Passed, Failed]),
            (Verdict::Inconclusive, vec![CandidateTestFlaky])
        );
        let reasons = assess(
            &selectors(1),
            &execution(
                compiled(BASE, &[&[Failed, Passed]]),
                compiled(CAND, &[&[Passed, Passed]]),
            ),
            &Integrity::NotPerformed,
        );
        assert_eq!(reasons[0].detail.as_deref(), Some("failed, passed"));
    }

    #[test]
    fn conflicting_tests_never_average_out() {
        let two = |b0: TestOutcome, b1: TestOutcome, c0: TestOutcome, c1: TestOutcome| {
            judge_sides(
                compiled(BASE, &[&[b0], &[b1]]),
                compiled(CAND, &[&[c0], &[c1]]),
                2,
                &Integrity::NotPerformed,
            )
            .0
        };
        assert_eq!(two(Failed, Failed, Passed, Passed), Verdict::EvidenceBacked);
        assert_eq!(two(Failed, Passed, Passed, Passed), Verdict::Inconclusive);
        assert_eq!(two(Failed, Failed, Passed, Failed), Verdict::Failed);
        assert_eq!(
            two(Failed, TestOutcome::TimedOut, Passed, Passed),
            Verdict::Inconclusive
        );
    }

    #[test]
    fn precedence_is_error_suspicious_failed_inconclusive_evidence() {
        let suspicious = Integrity::Performed(vec![finding(Severity::Suspicious)]);
        let info = Integrity::Performed(vec![finding(Severity::Info)]);
        let mixed = || {
            (
                compiled(BASE, &[&[Failed], &[Passed]]),
                compiled(CAND, &[&[Failed], &[Passed]]),
            )
        };

        // Failed (test 0) beats inconclusive (test 1).
        let (b, c) = mixed();
        assert_eq!(
            judge_sides(b, c, 2, &Integrity::NotPerformed).0,
            Verdict::Failed
        );
        // Suspicious beats failed; an info finding changes nothing.
        let (b, c) = mixed();
        assert_eq!(judge_sides(b, c, 2, &suspicious).0, Verdict::Suspicious);
        let (b, c) = mixed();
        assert_eq!(judge_sides(b, c, 2, &info).0, Verdict::Failed);
        // Tampering beats everything.
        let (b, c) = mixed();
        let mut exec = execution(b, c);
        exec.tamper.push(Tamper {
            worktree: Side::Candidate,
            stage: Stage::AfterBuild,
            detail: "`tests/regression.rs` has content x".into(),
        });
        let reasons = assess(&selectors(2), &exec, &suspicious);
        assert_eq!(verdict(&reasons), Verdict::Error);
        assert_eq!(verdict(&[]), Verdict::Inconclusive);

        let mut levels: Vec<Verdict> = [
            TestsTampered,
            IntegrityFinding,
            CandidateTestFailed,
            BaselineTestPassed,
            FailsOnBaselinePassesOnCandidate,
        ]
        .iter()
        .map(|c| c.verdict())
        .collect();
        let expected = levels.clone();
        levels.sort_by(|a, b| b.cmp(a));
        assert_eq!(levels, expected);
    }

    fn options(tests: usize) -> Options {
        Options::new("repo", "main~1", "main", selectors(tests))
    }

    #[test]
    fn harness_errors_are_operational_errors() {
        let errors = [
            (run::Error::NoTestsSelected, NoTestsSelected),
            (run::Error::Interrupted, Interrupted),
            (
                run::Error::UnsupportedTestPath {
                    path: "tests/con.rs".into(),
                    reason: "reserved".into(),
                },
                UnsupportedTestPath,
            ),
            (
                run::Error::Overlay {
                    worktree: Side::Baseline,
                    detail: "missing".into(),
                },
                OverlayMismatch,
            ),
        ];
        for (error, code) in errors {
            let failure = run::Failure {
                error,
                partial: Box::default(),
            };
            let report = report(&options(1), &Err(failure), &Integrity::NotPerformed);
            assert_eq!(report.verdict, Verdict::Error);
            assert_eq!(
                report.reasons.iter().map(|r| r.code).collect::<Vec<_>>(),
                [code]
            );
            assert_eq!(report.json()["execution"], Value::Null);
            assert_eq!(report.json()["verdict"], "error");
        }
    }

    #[test]
    fn outcomes_and_findings_are_kept_whatever_the_verdict() {
        let exec = execution(
            compiled(BASE, &[&[Failed, Failed]]),
            compiled(CAND, &[&[Passed, Passed]]),
        );
        let integrity =
            Integrity::Performed(vec![finding(Severity::Info), finding(Severity::Suspicious)]);
        let report = report(&options(1), &Ok(exec), &integrity);
        assert_eq!(report.verdict, Verdict::Suspicious);
        let json = report.json();
        let attempts = |side: &str| {
            json["execution"][side]["tests"][0]["attempts"]
                .as_array()
                .unwrap()
                .clone()
        };
        assert!(
            attempts("baseline")
                .iter()
                .all(|a| a["outcome"] == "failed")
        );
        assert!(
            attempts("candidate")
                .iter()
                .all(|a| a["outcome"] == "passed")
        );
        assert_eq!(json["integrity"]["findings"].as_array().unwrap().len(), 2);
        assert_eq!(json["integrity"]["performed"], true);
        // The differential reason is still reported beside the integrity reason.
        assert_eq!(
            json["reasons"][0]["code"],
            "fails_on_baseline_passes_on_candidate"
        );
        assert_eq!(json["reasons"][1]["level"], "suspicious");
        assert!(
            !json["limitations"]
                .to_string()
                .contains("were not performed")
        );
    }

    fn evidence() -> Execution {
        execution(compiled(BASE, &[&[Failed]]), compiled(CAND, &[&[Passed]]))
    }

    #[test]
    fn evidence_without_integrity_analysis_is_not_called_verified() {
        let report = report(&options(1), &Ok(evidence()), &Integrity::NotPerformed);
        assert_eq!(report.verdict, Verdict::EvidenceBacked);
        assert_eq!(
            report.verification,
            Verification {
                differential: Differential::Evidence,
                integrity: IntegrityStatus::NotPerformed,
            }
        );
        let json = report.json();
        assert_eq!(json["verification"]["integrity"], "not_performed");
        assert_eq!(json["verification"]["integrity_checked"], false);
        assert!(json["verification"].get("integrity_verified").is_none());
        assert!(
            report
                .explanation
                .contains("Test integrity was NOT verified"),
            "{}",
            report.explanation
        );
        assert_eq!(json["explanation"], report.explanation.as_str());

        let checked = super::report(
            &options(1),
            &Ok(evidence()),
            &Integrity::Performed(Vec::new()),
        );
        assert_eq!(checked.verdict, Verdict::EvidenceBacked);
        assert_eq!(
            checked.verification.integrity,
            IntegrityStatus::NoSuspiciousFindings
        );
        assert_eq!(checked.json()["verification"]["integrity_checked"], true);
        assert!(!checked.explanation.contains("NOT verified"));
        assert!(checked.explanation.contains("not proof"));
        assert!(
            checked.json()["limitations"]
                .to_string()
                .contains("heuristics")
        );

        // Suspicious findings do not erase the differential result; both are stated.
        let flagged = super::report(
            &options(1),
            &Ok(evidence()),
            &Integrity::Performed(vec![finding(Severity::Suspicious)]),
        );
        assert_eq!(flagged.verdict, Verdict::Suspicious);
        assert_eq!(flagged.verification.differential, Differential::Evidence);
        assert_eq!(
            flagged.verification.integrity,
            IntegrityStatus::SuspiciousFindings
        );
    }

    #[test]
    fn unchecked_findings_make_evidence_inconclusive_and_integrity_unchecked() {
        let incomplete = Integrity::Performed(vec![
            finding(Severity::Info),
            Finding {
                rule: "analysis".to_owned(),
                code: "parse_failed".to_owned(),
                severity: Severity::Unchecked,
                path: Some("tests/regression.rs".to_owned()),
                message: "could not be parsed".to_owned(),
            },
        ]);
        let report = report(&options(1), &Ok(evidence()), &incomplete);
        assert_eq!(report.verdict, Verdict::Inconclusive);
        assert_eq!(
            report.verification,
            Verification {
                differential: Differential::Evidence,
                integrity: IntegrityStatus::Incomplete,
            }
        );
        assert_eq!(
            report.reasons.iter().map(|r| r.code).collect::<Vec<_>>(),
            [FailsOnBaselinePassesOnCandidate, IntegrityIncomplete]
        );
        let json = report.json();
        assert_eq!(json["verification"]["integrity"], "incomplete");
        assert_eq!(json["verification"]["integrity_checked"], false);
        assert_eq!(json["reasons"][1]["level"], "inconclusive");
        assert_eq!(json["integrity"]["findings"][1]["severity"], "unchecked");
        assert_eq!(json["integrity"]["findings"][1]["rule"], "analysis");
        assert!(
            report.explanation.contains("could not cover"),
            "{}",
            report.explanation
        );
        assert!(report.explanation.contains("incomplete"));

        // A suspicious finding still wins, but the analysis is still reported as not fully checked.
        let mut both = match incomplete {
            Integrity::Performed(f) => f,
            Integrity::NotPerformed => unreachable!(),
        };
        both.push(finding(Severity::Suspicious));
        let flagged = super::report(&options(1), &Ok(evidence()), &Integrity::Performed(both));
        assert_eq!(flagged.verdict, Verdict::Suspicious);
        assert_eq!(
            flagged.verification.integrity,
            IntegrityStatus::SuspiciousFindings
        );
        assert_eq!(flagged.json()["verification"]["integrity_checked"], false);
    }

    #[test]
    fn errors_keep_partial_evidence_without_assessing_it() {
        let partial = run::Partial {
            baseline: Some(CommitId::unchecked(BASE)),
            candidate: Some(CommitId::unchecked(CAND)),
            tests: Some(evidence().tests),
            toolchain: Some("stable".to_owned()),
            sides: vec![(Side::Baseline, compiled(BASE, &[&[Failed]]))],
            tamper: Vec::new(),
            cleanup: Some(CleanupReport {
                run_root: PathBuf::from("run-root"),
                leftovers: Vec::new(),
                retained: false,
            }),
        };
        let failure = run::Failure {
            error: run::Error::Interrupted,
            partial: Box::new(partial),
        };
        let report = report(&options(1), &Err(failure), &Integrity::NotPerformed);
        assert_eq!(report.verdict, Verdict::Error);
        assert_eq!(
            report.reasons.iter().map(|r| r.code).collect::<Vec<_>>(),
            [Interrupted]
        );
        assert_eq!(report.verification.differential, Differential::NotCompleted);
        assert!(
            report.explanation.contains("partial_execution"),
            "{}",
            report.explanation
        );
        let json = report.json();
        assert_eq!(json["execution"], Value::Null);
        let partial = &json["partial_execution"];
        assert_eq!(partial["commits"]["baseline"], BASE);
        assert_eq!(partial["baseline"]["build"]["status"], "compiled");
        assert_eq!(
            partial["baseline"]["tests"][0]["attempts"][0]["outcome"],
            "failed"
        );
        assert_eq!(partial["candidate"], Value::Null);
        assert_eq!(partial["test_inventory"][0]["path"], "tests/regression.rs");
        assert_eq!(json["cleanup"]["status"], "complete");

        // Before anything was created: nothing to clean up, and no partial evidence to point at.
        let early = super::report(
            &options(1),
            &Err(run::Failure {
                error: run::Error::NoTestsSelected,
                partial: Box::default(),
            }),
            &Integrity::NotPerformed,
        );
        assert_eq!(early.json()["cleanup"]["status"], "not_needed");
        assert!(!early.explanation.contains("partial_execution"));
    }

    #[test]
    fn cleanup_failures_are_visible_but_do_not_change_outcomes() {
        let leftover = run::Leftover {
            path: PathBuf::from("run-root/candidate"),
            error: "Access is denied.".to_owned(),
            remedy: "git -C \"repo\" worktree remove --force --force \"run-root/candidate\""
                .to_owned(),
        };
        let mut exec = evidence();
        exec.cleanup.leftovers.push(leftover.clone());
        let report = report(&options(1), &Ok(exec), &Integrity::NotPerformed);
        assert_eq!(report.verdict, Verdict::EvidenceBacked);
        assert_eq!(report.verification.differential, Differential::Evidence);
        assert_eq!(report.warnings.len(), 1);
        assert_eq!(report.warnings[0].code, WarningCode::CleanupIncomplete);
        assert!(report.explanation.contains("Cleanup was incomplete"));
        let json = report.json();
        assert_eq!(json["warnings"][0]["code"], "cleanup_incomplete");
        assert_eq!(json["cleanup"]["status"], "incomplete");
        assert_eq!(
            json["cleanup"]["leftovers"][0]["remedy"],
            leftover.remedy.as_str()
        );
        assert_eq!(
            json["execution"]["baseline"]["tests"][0]["attempts"][0]["outcome"],
            "failed"
        );
        assert_eq!(
            json["execution"]["candidate"]["tests"][0]["attempts"][0]["outcome"],
            "passed"
        );

        // The same on a failed run.
        let failure = run::Failure {
            error: run::Error::Interrupted,
            partial: Box::new(run::Partial {
                cleanup: Some(CleanupReport {
                    run_root: PathBuf::from("run-root"),
                    leftovers: vec![leftover],
                    retained: false,
                }),
                ..run::Partial::default()
            }),
        };
        let failed = super::report(&options(1), &Err(failure), &Integrity::NotPerformed);
        assert_eq!(failed.verdict, Verdict::Error);
        assert_eq!(failed.warnings[0].code, WarningCode::CleanupIncomplete);
        assert_eq!(failed.json()["cleanup"]["status"], "incomplete");
    }

    #[test]
    fn serialization_is_deterministic_and_matches_the_schema() {
        let build = || {
            let exec = execution(compiled(BASE, &[&[Failed]]), compiled(CAND, &[&[Passed]]));
            report(&options(1), &Ok(exec), &Integrity::NotPerformed)
        };
        let text = build().to_json_string();
        assert_eq!(text, build().to_json_string());
        assert_eq!(text, GOLDEN.replace("\r\n", "\n"));
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(&parsed, build().json());
    }

    const GOLDEN: &str = include_str!("report_golden.json");
}
