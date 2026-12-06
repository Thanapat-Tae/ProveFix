//! End-to-end: real executions of fixture crates turned into reports.

// Each test crate compiles the shared fixture module and uses only part of it.
#[allow(dead_code)]
mod common;

use std::num::NonZeroU32;

use common::FixtureRepo;
use provefix::report::{self, Integrity, ReasonCode, Verdict};
use provefix::run::{self, Options, TestSelector};
use serde_json::Value;

const BUGGY: &str = "pub fn double(x: u32) -> u32 {\n    x + 1\n}\n";
const FIXED: &str = "pub fn double(x: u32) -> u32 {\n    x * 2\n}\n";
const REGRESSION: &str = "#[test]\nfn doubles() {\n    assert_eq!(fixture::double(3), 6);\n}\n";

/// Commit `base_lib`, then `candidate_lib` plus `files`; returns the report for one selected test.
fn report_for(
    base_lib: &str,
    candidate_lib: &str,
    files: &[(&str, &str)],
    test: (&str, &str),
) -> (report::Report, Value) {
    let mut repo = FixtureRepo::with_crate();
    repo.write("src/lib.rs", base_lib);
    repo.commit("baseline");
    repo.write("src/lib.rs", candidate_lib);
    for (path, contents) in files {
        repo.write(path, contents);
    }
    repo.commit("candidate");
    let mut opts = Options::new(
        repo.path(),
        "HEAD~1",
        "HEAD",
        vec![TestSelector::new(test.0, test.1)],
    );
    opts.repeat = NonZeroU32::MIN;
    let result = run::execute(&opts);
    let report = report::report(&opts, &result, &Integrity::NotPerformed);
    let parsed: Value =
        serde_json::from_str(&report.to_json_string()).expect("the report is valid JSON");
    assert_eq!(&parsed, report.json());
    assert_eq!(parsed["schema"], report::SCHEMA);
    assert_eq!(parsed["schema_version"], report::SCHEMA_VERSION);
    if let Ok(exec) = &result {
        assert_eq!(
            parsed["execution"]["commits"]["baseline"],
            exec.baseline.commit.as_str()
        );
        assert_eq!(
            parsed["execution"]["commits"]["candidate"],
            exec.candidate.commit.as_str()
        );
        assert_eq!(
            repo.git(&["rev-parse", "HEAD"]).trim(),
            exec.candidate.commit.as_str()
        );
    }
    (report, parsed)
}

fn codes(report: &report::Report) -> Vec<ReasonCode> {
    report.reasons.iter().map(|r| r.code).collect()
}

#[test]
fn fixed_regression_is_evidence_backed() {
    let (report, json) = report_for(
        BUGGY,
        FIXED,
        &[("tests/regression.rs", REGRESSION)],
        ("tests/regression.rs", "doubles"),
    );
    assert_eq!(report.verdict, Verdict::EvidenceBacked);
    assert_eq!(
        codes(&report),
        [ReasonCode::FailsOnBaselinePassesOnCandidate]
    );
    assert_eq!(json["verdict"], "evidence_backed");
    assert_eq!(json["requested"]["baseline"], "HEAD~1");
    assert_eq!(json["selected_tests"][0]["name"], "doubles");
    assert_eq!(json["execution"]["baseline"]["build"]["status"], "compiled");
    assert_eq!(
        json["execution"]["baseline"]["tests"][0]["attempts"][0]["outcome"],
        "failed"
    );
    assert_eq!(
        json["execution"]["candidate"]["tests"][0]["attempts"][0]["outcome"],
        "passed"
    );
    assert!(json["execution"]["timings_ms"]["total"].as_u64().unwrap() > 0);
    assert_eq!(json["integrity"]["performed"], false);
    assert_eq!(json["verification"]["differential"], "evidence");
    assert_eq!(json["verification"]["integrity_verified"], false);
    assert!(report.explanation.contains("NOT verified"));
    assert_eq!(json["cleanup"]["status"], "complete");
    assert_eq!(json["warnings"], serde_json::json!([]));
    assert!(json["limitations"].as_array().unwrap().len() >= 4);
}

#[test]
fn baseline_compile_error_is_inconclusive() {
    let candidate_lib = format!("{FIXED}pub fn triple(x: u32) -> u32 {{\n    x * 3\n}}\n");
    let test = "#[test]\nfn triples() {\n    assert_eq!(fixture::triple(2), 6);\n}\n";
    let (report, json) = report_for(
        BUGGY,
        &candidate_lib,
        &[("tests/triple.rs", test)],
        ("tests/triple.rs", "triples"),
    );
    assert_eq!(report.verdict, Verdict::Inconclusive);
    assert_eq!(codes(&report), [ReasonCode::BaselineCompileError]);
    assert_eq!(
        json["execution"]["baseline"]["build"]["status"],
        "compile_error"
    );
    assert_eq!(
        json["execution"]["candidate"]["tests"][0]["attempts"][0]["outcome"],
        "passed"
    );
}

#[test]
fn rejected_input_is_an_operational_error() {
    let (report, json) = report_for(
        BUGGY,
        FIXED,
        &[("tests/regression.rs", REGRESSION)],
        ("tests/missing.rs", "doubles"),
    );
    assert_eq!(report.verdict, Verdict::Error);
    assert_eq!(codes(&report), [ReasonCode::InvalidSelector]);
    assert_eq!(json["execution"], Value::Null);
    // The commits were resolved before the selector was rejected, so they are kept.
    assert_eq!(
        json["partial_execution"]["commits"]["candidate"]
            .as_str()
            .unwrap()
            .len(),
        40
    );
    assert_eq!(json["cleanup"]["status"], "not_needed");
    assert_eq!(json["requested"]["candidate"], "HEAD");
    assert!(
        json["reasons"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("tests/missing.rs")
    );
}
