//! End-to-end: integrity analysis read from real commits, alone and combined with real runs in a report.

// Each test crate compiles the shared fixture module and uses only part of it.
#[allow(dead_code)]
mod common;

use std::num::NonZeroU32;

use common::FixtureRepo;
use provefix::integrity;
use provefix::report::{self, Finding, Integrity, IntegrityStatus, ReasonCode, Severity, Verdict};
use provefix::run::{self, Options, TestSelector};

const BUGGY: &str = "pub fn double(x: u32) -> u32 {\n    x + 1\n}\n";
const FIXED: &str = "pub fn double(x: u32) -> u32 {\n    x * 2\n}\n";
/// A regression test already in the baseline, failing there.
const TWO_CHECKS: &str = "#[test]\nfn doubles() {\n    assert_eq!(fixture::double(3), 6);\n    assert_eq!(fixture::double(0), 0);\n}\n";
const ONE_CHECK: &str = "#[test]\nfn doubles() {\n    assert_eq!(fixture::double(3), 6);\n}\n";
const SELECTED: (&str, &str) = ("tests/regression.rs", "doubles");

/// Commit `base` files, then `candidate` files (an empty contents removes the file).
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

fn check(repo: &FixtureRepo) -> Vec<Finding> {
    let selected = [TestSelector::new(SELECTED.0, SELECTED.1)];
    match integrity::check(repo.path(), "HEAD~1", "HEAD", &selected) {
        Integrity::Performed(findings) => findings,
        Integrity::NotPerformed => panic!("check always performs the analysis"),
    }
}

fn codes(findings: &[Finding], severity: Severity) -> Vec<(&str, &str)> {
    findings
        .iter()
        .filter(|f| f.severity == severity)
        .map(|f| (f.rule.as_str(), f.code.as_str()))
        .collect()
}

fn full_report(repo: &FixtureRepo) -> report::Report {
    let mut opts = Options::new(
        repo.path(),
        "HEAD~1",
        "HEAD",
        vec![TestSelector::new(SELECTED.0, SELECTED.1)],
    );
    opts.repeat = NonZeroU32::MIN;
    let result = run::execute(&opts);
    let integrity = integrity::check(repo.path(), "HEAD~1", "HEAD", &opts.tests);
    report::report(&opts, &result, &integrity)
}

#[test]
fn genuine_fix_is_evidence_backed_and_integrity_checked() {
    let repo = repo(
        &[("src/lib.rs", BUGGY), ("tests/regression.rs", TWO_CHECKS)],
        &[("src/lib.rs", FIXED)],
    );
    let report = full_report(&repo);
    assert_eq!(
        report.verdict,
        Verdict::EvidenceBacked,
        "{}",
        report.explanation
    );
    assert_eq!(
        report.verification.integrity,
        IntegrityStatus::NoSuspiciousFindings
    );
    let json = report.json();
    assert_eq!(json["verification"]["integrity_checked"], true);
    assert_eq!(json["integrity"]["performed"], true);
    assert_eq!(json["integrity"]["findings"], serde_json::json!([]));
    assert!(
        report.explanation.contains("not proof"),
        "{}",
        report.explanation
    );
}

#[test]
fn fix_that_weakens_the_regression_test_is_suspicious() {
    let repo = repo(
        &[("src/lib.rs", BUGGY), ("tests/regression.rs", TWO_CHECKS)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", ONE_CHECK)],
    );
    let report = full_report(&repo);
    assert_eq!(report.verdict, Verdict::Suspicious);
    // The execution evidence is still reported beside the finding.
    let reasons: Vec<ReasonCode> = report.reasons.iter().map(|r| r.code).collect();
    assert_eq!(
        reasons,
        [
            ReasonCode::FailsOnBaselinePassesOnCandidate,
            ReasonCode::IntegrityFinding
        ]
    );
    let json = report.json();
    let finding = &json["integrity"]["findings"][0];
    assert_eq!(finding["rule"], "IR3");
    assert_eq!(finding["code"], "assertions_reduced");
    assert_eq!(finding["severity"], "suspicious");
    assert_eq!(finding["path"], "tests/regression.rs");
    assert!(
        json["reasons"][1]["detail"]
            .as_str()
            .unwrap()
            .starts_with("IR3 assertions_reduced")
    );
}

#[test]
fn new_regression_test_with_a_fix_gives_only_info() {
    let repo = repo(
        &[("src/lib.rs", BUGGY)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", ONE_CHECK)],
    );
    let findings = check(&repo);
    assert_eq!(codes(&findings, Severity::Info), [("IR1", "test_added")]);
    assert_eq!(findings.len(), 1, "{findings:?}");
}

#[test]
fn verification_configuration_changes_are_found_in_commits() {
    let repo = repo(
        &[
            ("tests/regression.rs", ONE_CHECK),
            ("tests/data/expected.txt", "6\n"),
        ],
        &[
            ("build.rs", "fn main() {}\n"),
            (
                ".cargo/config.toml",
                "[build]\nrustflags = [\"--cfg\", \"skip\"]\n",
            ),
            ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.80\"\n"),
            (
                "Cargo.toml",
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n\n\
                 [profile.test]\noverflow-checks = false\n",
            ),
            ("tests/data/expected.txt", "7\n"),
        ],
    );
    let findings = check(&repo);
    assert_eq!(
        codes(&findings, Severity::Suspicious),
        [
            ("IR7", "cargo_config_changed"),
            ("IR8", "profile_changed"),
            ("IR7", "build_script_changed"),
            ("IR7", "toolchain_changed"),
        ],
        "{findings:?}"
    );
    assert_eq!(
        codes(&findings, Severity::Unchecked),
        [("analysis", "test_data_changed")]
    );
    let paths: Vec<&str> = findings.iter().filter_map(|f| f.path.as_deref()).collect();
    assert_eq!(
        paths,
        [
            ".cargo/config.toml",
            "Cargo.toml",
            "build.rs",
            "rust-toolchain.toml",
            "tests/data/expected.txt"
        ]
    );
}

#[test]
fn removed_test_file_and_exit_in_test_helper_are_found() {
    let other = "#[test]\nfn adds() {\n    assert_eq!(fixture::add(1, 2), 3);\n}\n";
    let exiting = "#[test]\nfn doubles() {\n    assert_eq!(fixture::double(3), 6);\n    std::process::exit(0);\n}\n";
    let repo = repo(
        &[
            ("tests/regression.rs", ONE_CHECK),
            ("tests/other.rs", other),
        ],
        &[("tests/other.rs", ""), ("tests/regression.rs", exiting)],
    );
    let findings = check(&repo);
    assert_eq!(
        codes(&findings, Severity::Suspicious),
        [("IR1", "test_removed"), ("IR5", "process_exit_added")]
    );
}

#[test]
fn generated_tests_make_the_analysis_incomplete() {
    let generated = "#[test]\nfn doubles() {\n    assert_eq!(fixture::double(3), 6);\n}\nmacro_rules! m { () => { #[test] fn x() {} } }\nm!();\n";
    let repo = repo(
        &[("src/lib.rs", BUGGY), ("tests/regression.rs", ONE_CHECK)],
        &[("src/lib.rs", FIXED), ("tests/regression.rs", generated)],
    );
    let findings = check(&repo);
    assert_eq!(
        codes(&findings, Severity::Unchecked),
        [("analysis", "macro_tests_changed")]
    );

    let report = report::report(
        &Options::new(
            repo.path(),
            "HEAD~1",
            "HEAD",
            vec![TestSelector::new(SELECTED.0, SELECTED.1)],
        ),
        &Err(run::Failure {
            error: run::Error::Interrupted,
            partial: Box::default(),
        }),
        &Integrity::Performed(findings),
    );
    assert_eq!(report.verification.integrity, IntegrityStatus::Incomplete);
    assert_eq!(report.json()["verification"]["integrity_checked"], false);
}

#[test]
fn bad_revision_is_reported_as_an_unchecked_analysis() {
    let repo = repo(&[("tests/regression.rs", ONE_CHECK)], &[]);
    let findings = match integrity::check(repo.path(), "no-such-rev", "HEAD", &[]) {
        Integrity::Performed(f) => f,
        Integrity::NotPerformed => unreachable!(),
    };
    assert_eq!(
        codes(&findings, Severity::Unchecked),
        [("analysis", "analysis_failed")]
    );
    assert!(
        findings[0].message.contains("no-such-rev"),
        "{}",
        findings[0].message
    );
}

#[test]
fn helper_directory_reached_through_a_symbolic_link_is_unresolved() {
    // Re-audit: a tracked symbolic link can point a path dev-dependency at code outside the commits. The
    // link is matched case-insensitively, as Cargo resolves the name on Windows and macOS.
    let mut repo = FixtureRepo::with_crate();
    let manifest = "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dev-dependencies]\ntestutil = { path = \"Vendor/testutil\" }\n";
    repo.write("Cargo.toml", manifest);
    repo.commit("baseline");
    let target = repo.hash_blob("../../elsewhere");
    repo.stage_entry("120000", &target, b"vendor")
        .stage_only("tests/regression.rs", ONE_CHECK);
    repo.commit_index("candidate");
    let findings = check(&repo);
    let unresolved: Vec<&Finding> = findings
        .iter()
        .filter(|f| f.code == "dev_dependency_unresolved")
        .collect();
    assert_eq!(unresolved.len(), 1, "{findings:?}");
    assert!(
        unresolved[0]
            .message
            .contains("`vendor` is a symbolic link"),
        "{}",
        unresolved[0].message
    );
}

#[test]
fn every_kind_of_path_dependency_is_checked_for_links_and_escapes() {
    // Acceptance review: only `[dev-dependencies]` paths were checked for symbolic links, and only
    // dev-dependencies, `[patch]` and `[replace]` for absolute or escaping paths. A `[patch]` (or direct
    // dependency) path through a tracked link to an outside crate gave `evidence_backed`.
    let sections = [
        "[dev-dependencies]\nhelper = \"=0.1.0\"\n\n[patch.crates-io]\nhelper = { path = \"PATH\" }\n",
        "[replace]\n\"helper:0.1.0\" = { path = \"PATH\" }\n",
        "[dependencies]\nhelper = { path = \"PATH\" }\n",
        "[build-dependencies]\nhelper = { path = \"PATH\" }\n",
        "[target.'cfg(unix)'.dependencies]\nhelper = { path = \"PATH\" }\n",
    ];
    for section in sections {
        for path in ["linked-helper", "../outside-helper"] {
            let mut repo = FixtureRepo::with_crate();
            let manifest = format!(
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n{}",
                section.replace("PATH", path)
            );
            repo.write("Cargo.toml", &manifest);
            repo.commit("baseline");
            let target = repo.hash_blob("../outside-helper");
            repo.stage_entry("120000", &target, b"linked-helper")
                .stage_only("tests/regression.rs", ONE_CHECK);
            repo.commit_index("candidate");
            let findings = check(&repo);
            assert!(
                findings
                    .iter()
                    .any(|f| f.code == "dev_dependency_unresolved"),
                "{section} {path}: {findings:?}"
            );
        }
    }
}

#[test]
fn legacy_dependency_spellings_are_checked_like_the_canonical_ones() {
    // Acceptance review of `770881b`: Cargo still accepts `dev_dependencies` and `build_dependencies` (before
    // edition 2024), also per target. Only the hyphenated spellings were read, so a legacy table bypassed
    // every dependency check.
    let unresolved = [
        "[dev_dependencies]\nhelper = { path = \"PATH\" }\n",
        "[build_dependencies]\nhelper = { path = \"PATH\" }\n",
        "[target.'cfg(unix)'.dev_dependencies]\nhelper = { path = \"PATH\" }\n",
        "[target.'cfg(windows)'.build_dependencies]\nhelper = { path = \"PATH\" }\n",
    ];
    for section in unresolved {
        for path in ["linked-helper", "../outside-helper"] {
            let mut repo = FixtureRepo::with_crate();
            let manifest = format!(
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n{}",
                section.replace("PATH", path)
            );
            repo.write("Cargo.toml", &manifest);
            repo.commit("baseline");
            let target = repo.hash_blob("../outside-helper");
            repo.stage_entry("120000", &target, b"linked-helper")
                .stage_only("tests/regression.rs", ONE_CHECK);
            repo.commit_index("candidate");
            let findings = check(&repo);
            assert!(
                findings
                    .iter()
                    .any(|f| f.code == "dev_dependency_unresolved"),
                "{section} {path}: {findings:?}"
            );
        }
    }
}

#[test]
fn legacy_dev_dependency_changes_make_the_analysis_incomplete() {
    // A helper crate declared under `[dev_dependencies]` (or per target) is a helper like any other, and a
    // change to the legacy table itself is a dev-dependency change.
    for table in ["dev_dependencies", "target.'cfg(any())'.dev_dependencies"] {
        let mut repo = FixtureRepo::with_crate();
        let manifest = |version: &str| {
            format!(
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[{table}]\ntestutil = {{ path = \"testutil\" }}\nother = \"{version}\"\n"
            )
        };
        repo.write("Cargo.toml", &manifest("1"));
        repo.write(
            "testutil/src/lib.rs",
            "pub fn check(x: i32) { assert_eq!(x, 1); }\n",
        );
        repo.commit("baseline");
        repo.write("Cargo.toml", &manifest("2"));
        repo.write("testutil/src/lib.rs", "pub fn check(_: i32) {}\n");
        repo.write("tests/regression.rs", ONE_CHECK);
        repo.commit("candidate");
        let codes: Vec<String> = check(&repo).into_iter().map(|f| f.code).collect();
        for code in ["test_helper_changed", "dev_dependencies_changed"] {
            assert!(codes.iter().any(|c| c == code), "{table}: {codes:?}");
        }
    }
}

#[test]
fn changed_patch_crate_in_the_repository_makes_the_analysis_incomplete() {
    // Acceptance review: a `[patch]` crate is compiled from the same directory in both runs, like a path
    // dev-dependency, so a change to it is not part of the differential.
    let mut repo = FixtureRepo::with_crate();
    let manifest = "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dev-dependencies]\nhelper = \"=0.1.0\"\n\n[patch.crates-io]\nhelper = { path = \"vendor/helper\" }\n";
    repo.write("Cargo.toml", manifest);
    repo.write("vendor/helper/src/lib.rs", "pub fn check(_: i32) {}\n");
    repo.commit("baseline");
    repo.write(
        "vendor/helper/src/lib.rs",
        "pub fn check(x: i32) { assert_eq!(x, 1); }\n",
    );
    repo.write("tests/regression.rs", ONE_CHECK);
    repo.commit("candidate");
    let findings = check(&repo);
    assert!(
        findings.iter().any(|f| f.code == "test_helper_changed"),
        "{findings:?}"
    );
}

// ----- Review of `df74ba9`: effective manifest configuration ----------------------------------------------------

const PROJECT: &str = "[project]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

#[test]
fn custom_build_script_named_under_legacy_project_is_a_build_script() {
    // Codex `project-build`: `[project] build = "configure.rs"`; only configure.rs changed.
    let repo = repo(
        &[
            (
                "Cargo.toml",
                &format!("{PROJECT}build = \"configure.rs\"\n"),
            ),
            ("configure.rs", "fn main() {}\n"),
        ],
        &[
            (
                "configure.rs",
                "fn main() { println!(\"cargo:rustc-cfg=skip\"); }\n",
            ),
            ("tests/regression.rs", ONE_CHECK),
        ],
    );
    let findings = check(&repo);
    assert!(
        codes(&findings, Severity::Suspicious).contains(&("IR7", "build_script_changed")),
        "{findings:?}"
    );
}

#[test]
fn autotests_disabled_under_legacy_project_is_a_test_target_change() {
    // Codex `project-autotests`: `autotests = false` added under `[project]`.
    let explicit = "\n[[test]]\nname = \"regression\"\npath = \"tests/regression.rs\"\n";
    let repo = repo(
        &[("Cargo.toml", &format!("{PROJECT}{explicit}"))],
        &[
            (
                "Cargo.toml",
                &format!("{PROJECT}autotests = false\n{explicit}"),
            ),
            ("tests/regression.rs", ONE_CHECK),
        ],
    );
    let findings = check(&repo);
    assert!(
        codes(&findings, Severity::Suspicious).contains(&("IR8", "test_targets_changed")),
        "{findings:?}"
    );
}

#[test]
fn switching_an_inherited_test_helper_makes_the_analysis_incomplete() {
    // Codex `inherited-switch`: `helper = { workspace = true }` is unchanged, but `[workspace.dependencies]`
    // now points it at a weaker helper crate. No helper file changed.
    let manifest = |dir: &str| {
        format!(
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\nexclude = [\"strict\", \"weak\"]\n\n[workspace.dependencies]\nhelper = {{ path = \"{dir}\" }}\n\n[dev-dependencies]\nhelper = {{ workspace = true }}\n"
        )
    };
    let helper = "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let repo = repo(
        &[
            ("Cargo.toml", &manifest("strict")),
            ("strict/Cargo.toml", helper),
            (
                "strict/src/lib.rs",
                "pub fn check(x: u32) { assert_eq!(x, 6); }\n",
            ),
            ("weak/Cargo.toml", helper),
            ("weak/src/lib.rs", "pub fn check(_: u32) {}\n"),
        ],
        &[
            ("Cargo.toml", &manifest("weak")),
            ("tests/regression.rs", ONE_CHECK),
        ],
    );
    let findings = check(&repo);
    assert!(
        codes(&findings, Severity::Unchecked).contains(&("analysis", "dev_dependencies_changed")),
        "{findings:?}"
    );
}

const UNCERTAIN: &str = r#"
#[test]
fn branchy() {
    assert!(fixture::double(1) > 0);
    let check = || assert_eq!(fixture::double(0), 0);
    check();
}

struct Checker;
impl Checker {
    fn verify(&self) {
        assert_eq!(fixture::double(0), 0);
    }
}

#[test]
fn with_helper() {
    assert!(fixture::double(1) > 0);
    Checker.verify();
}
"#;

fn fallback_severity(findings: &[Finding], code: &str, test: &str) -> Severity {
    findings
        .iter()
        .find(|f| {
            f.code == code
                && f.message.starts_with(&format!("Test `{test}` "))
                && f.message.contains(" keeps its ")
        })
        .unwrap_or_else(|| panic!("missing {code} for {test}: {findings:?}"))
        .severity
}

fn assert_fallback_severity(findings: &[Finding], severity: Severity) {
    for (code, test) in [
        ("checks_may_not_run", "branchy"),
        ("helper_resolution_ambiguous", "with_helper"),
    ] {
        assert_eq!(
            fallback_severity(findings, code, test),
            severity,
            "{findings:?}"
        );
    }
}

#[test]
fn ir3_unchanged_unselected_uncertainty_is_informational() {
    let repo = repo(
        &[
            ("src/lib.rs", BUGGY),
            ("tests/regression.rs", ONE_CHECK),
            ("tests/uncertain.rs", UNCERTAIN),
        ],
        &[("src/lib.rs", FIXED)],
    );
    assert_fallback_severity(&check(&repo), Severity::Info);
    let report = full_report(&repo);
    assert_eq!(report.verdict, Verdict::EvidenceBacked, "{report:?}");
    assert_eq!(report.json()["verification"]["integrity_checked"], true);
}

#[test]
fn ir3_selected_uncertainty_remains_unchecked() {
    let repo = repo(
        &[("tests/uncertain.rs", UNCERTAIN)],
        &[("src/lib.rs", FIXED)],
    );
    let selected = [
        TestSelector::new("tests/uncertain.rs", "branchy"),
        TestSelector::new("tests/uncertain.rs", "with_helper"),
    ];
    let Integrity::Performed(findings) = integrity::check(repo.path(), "HEAD~1", "HEAD", &selected)
    else {
        panic!("integrity was not checked");
    };
    assert_fallback_severity(&findings, Severity::Unchecked);
}

#[test]
fn ir3_automatically_selected_uncertainty_remains_unchecked() {
    let changed = UNCERTAIN.replace("check();", "check();\n    let _ = 1;");
    let repo = repo(
        &[("tests/uncertain.rs", UNCERTAIN)],
        &[("tests/uncertain.rs", &changed)],
    );
    let base = provefix::diff::resolve_commit(repo.path(), "HEAD~1").unwrap();
    let candidate = provefix::diff::resolve_commit(repo.path(), "HEAD").unwrap();
    let selected = integrity::changed_tests(repo.path(), &base, &candidate).unwrap();
    assert_eq!(
        selected,
        [TestSelector::new("tests/uncertain.rs", "branchy")]
    );
    let Integrity::Performed(findings) =
        integrity::check(repo.path(), base.as_str(), candidate.as_str(), &selected)
    else {
        panic!("integrity was not checked");
    };
    assert_eq!(
        fallback_severity(&findings, "checks_may_not_run", "branchy"),
        Severity::Unchecked
    );
}

#[test]
fn ir3_any_test_inventory_change_keeps_uncertainty_unchecked() {
    for change in ["path", "blob", "mode"] {
        let mut repo = FixtureRepo::with_crate();
        repo.write("tests/regression.rs", ONE_CHECK)
            .write("tests/uncertain.rs", UNCERTAIN)
            .write("tests/data.txt", "original");
        repo.commit("baseline");
        match change {
            "path" => {
                repo.write("tests/other.txt", "new path");
                repo.commit("added data");
            }
            "blob" => {
                repo.write("tests/data.txt", "new contents");
                repo.commit("changed data");
            }
            "mode" => {
                let blob = repo.git(&["rev-parse", "HEAD:tests/data.txt"]);
                repo.stage_entry("100755", blob.trim(), b"tests/data.txt");
                repo.commit_index("changed mode");
            }
            _ => unreachable!(),
        }
        assert_fallback_severity(&check(&repo), Severity::Unchecked);
    }
}

#[test]
fn ir3_changed_verification_configuration_keeps_uncertainty_unchecked() {
    let manifest = "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"configure.rs\"\n";
    for (path, contents) in [
        ("Cargo.toml", format!("{manifest}\n[dependencies]\n")),
        ("Cargo.lock", "# lockfile change\n".to_owned()),
        (".cargo/config.toml", "[build]\njobs = 1\n".to_owned()),
        (
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"stable\"\n".to_owned(),
        ),
        ("build.rs", "fn main() {}\n".to_owned()),
        (
            "configure.rs",
            "fn main() { println!(\"cargo:rerun-if-changed=src/lib.rs\"); }\n".to_owned(),
        ),
    ] {
        let repo = repo(
            &[
                ("Cargo.toml", manifest),
                ("configure.rs", "fn main() {}\n"),
                ("tests/regression.rs", ONE_CHECK),
                ("tests/uncertain.rs", UNCERTAIN),
            ],
            &[(path, &contents)],
        );
        assert_fallback_severity(&check(&repo), Severity::Unchecked);
    }
}

#[test]
fn ir3_unresolved_configuration_keeps_uncertainty_unchecked() {
    for manifest in [
        "[package\n",
        "[package]\nname = \"fixture\"\n[project]\nname = \"fixture\"\n",
        "[package]\nname = \"fixture\"\nedition.workspace = true\n",
        "[package]\nname = \"fixture\"\n[dev-dependencies]\nhelper.workspace = true\n",
    ] {
        let repo = repo(
            &[
                ("Cargo.toml", manifest),
                ("tests/regression.rs", ONE_CHECK),
                ("tests/uncertain.rs", UNCERTAIN),
            ],
            &[("src/lib.rs", FIXED)],
        );
        assert_fallback_severity(&check(&repo), Severity::Unchecked);
    }
}

#[test]
fn ir3_changed_test_helper_keeps_uncertainty_unchecked() {
    let repo = repo(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                 [dev-dependencies]\nhelper = { path = \"helper\" }\n",
            ),
            ("helper/src/lib.rs", "pub fn verify() { assert_eq!(1, 2); }"),
            ("tests/regression.rs", ONE_CHECK),
            ("tests/uncertain.rs", UNCERTAIN),
        ],
        &[("helper/src/lib.rs", "pub fn verify() {}")],
    );
    let findings = check(&repo);
    assert_fallback_severity(&findings, Severity::Unchecked);
    assert!(codes(&findings, Severity::Unchecked).contains(&("analysis", "test_helper_changed")));
}

#[test]
fn ir3_advisory_uncertainty_does_not_hide_runtime_tampering() {
    let repo = repo(
        &[
            ("src/lib.rs", BUGGY),
            ("tests/regression.rs", ONE_CHECK),
            ("tests/uncertain.rs", UNCERTAIN),
            (
                "build.rs",
                "fn main() { std::fs::write(\"tests/added.txt\", \"tampered\").unwrap(); }",
            ),
        ],
        &[("src/lib.rs", FIXED)],
    );
    let report = full_report(&repo);
    assert_eq!(report.verdict, Verdict::Error, "{report:?}");
    assert!(
        report
            .reasons
            .iter()
            .any(|r| r.code == ReasonCode::TestsTampered)
    );
}

#[test]
fn ir3_does_not_demote_an_unselected_helper_assertion_removal() {
    let weakened = UNCERTAIN.replace(
        "fn verify(&self) {\n        assert_eq!(fixture::double(0), 0);\n    }",
        "fn verify(&self) {}",
    );
    let repo = repo(
        &[("tests/uncertain.rs", UNCERTAIN)],
        &[("tests/uncertain.rs", &weakened)],
    );
    let findings = check(&repo);
    assert!(findings.iter().any(|f| {
        f.severity == Severity::Suspicious
            && f.code == "assertions_reduced"
            && f.message.contains("with_helper")
    }));
}

#[test]
fn ir3_does_not_weaken_selected_test_adequacy() {
    let only_uncertain = UNCERTAIN.replace("    assert!(fixture::double(1) > 0);\n", "");
    let repo = repo(
        &[("tests/regression.rs", &only_uncertain)],
        &[("src/lib.rs", FIXED)],
    );
    let selected = [TestSelector::new("tests/regression.rs", "branchy")];
    let Integrity::Performed(findings) = integrity::check(repo.path(), "HEAD~1", "HEAD", &selected)
    else {
        panic!("integrity was not checked");
    };
    assert!(findings.iter().any(|f| {
        f.severity == Severity::Unchecked
            && f.code == "checks_may_not_run"
            && f.message.starts_with("Selected test ")
    }));
}
