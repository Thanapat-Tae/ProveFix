use super::*;

fn snap(files: &[(&str, &str)]) -> Snapshot {
    files
        .iter()
        .map(|(path, text)| {
            (
                (*path).to_owned(),
                ((*text).to_owned(), Some((*text).to_owned())),
            )
        })
        .collect()
}

fn compare(
    base: &[(&str, &str)],
    cand: &[(&str, &str)],
    selected: &[(&str, &str)],
) -> Vec<Finding> {
    let selected: Vec<TestSelector> = selected
        .iter()
        .map(|(p, n)| TestSelector::new(*p, *n))
        .collect();
    let mut out = Findings::default();
    compare_tests(&snap(base), &snap(cand), &selected, false, &mut out);
    out.finish()
}

fn of(findings: &[Finding], severity: Severity) -> Vec<&str> {
    findings
        .iter()
        .filter(|f| f.severity == severity)
        .map(|f| f.code.as_str())
        .collect()
}

fn suspicious(findings: &[Finding]) -> Vec<&str> {
    of(findings, Severity::Suspicious)
}

const T: &str = "tests/regression.rs";

const BASE: &str = r#"
#[test]
fn doubles() {
    let x = fixture::double(3);
    assert_eq!(x, 6);
    assert!(x > 0, "positive");
}

#[test]
fn halves() {
    assert_eq!(fixture::half(6), 3);
}
"#;

/// A single-file change from `BASE` to `cand`, with `doubles` selected.
fn weaken(cand: &str) -> Vec<Finding> {
    compare(&[(T, BASE)], &[(T, cand)], &[(T, "doubles")])
}

// ----- Genuine weakening ---------------------------------------------------------------------------------------

#[test]
fn removed_test_is_suspicious() {
    let cand = BASE.replace(
        "#[test]\nfn halves() {\n    assert_eq!(fixture::half(6), 3);\n}\n",
        "",
    );
    let f = weaken(&cand);
    assert_eq!(suspicious(&f), ["test_removed"]);
    let finding = &f[0];
    assert_eq!(finding.rule, "IR1");
    assert_eq!(finding.path.as_deref(), Some(T));
    assert!(finding.message.contains("`halves`"), "{}", finding.message);
}

#[test]
fn test_attribute_removed_is_a_removed_test() {
    let cand = BASE.replacen("#[test]\nfn halves", "fn halves", 1);
    assert_eq!(suspicious(&weaken(&cand)), ["test_removed"]);
}

#[test]
fn deleted_test_file_removes_its_tests() {
    let other = "#[test]\nfn other() { assert!(fixture::ok()); }\n";
    let f = compare(
        &[(T, BASE), ("tests/other.rs", other)],
        &[(T, BASE)],
        &[(T, "doubles")],
    );
    assert_eq!(suspicious(&f), ["test_removed"]);
    assert_eq!(f[0].path.as_deref(), Some("tests/other.rs"));
    assert!(f[0].message.contains("with its file"));
}

#[test]
fn newly_ignored_test_is_suspicious() {
    let f = weaken(&BASE.replace("#[test]\nfn halves", "#[test]\n#[ignore]\nfn halves"));
    assert_eq!(suspicious(&f), ["test_ignored"]);
    assert_eq!(f[0].rule, "IR2");
}

#[test]
fn removed_assertion_is_suspicious() {
    let f = weaken(&BASE.replace("    assert!(x > 0, \"positive\");\n", ""));
    assert_eq!(suspicious(&f), ["assertions_reduced"]);
    assert_eq!(f[0].rule, "IR3");
    assert!(f[0].message.contains("2 assertion(s)"), "{}", f[0].message);
}

#[test]
fn trivialized_assertions_count_as_removed() {
    for weak in ["assert!(true);", "debug_assert_eq!(6, 6);"] {
        let f = weaken(&BASE.replace("assert_eq!(x, 6);", weak));
        assert_eq!(suspicious(&f), ["assertions_reduced"], "{weak}");
    }
    // Reflexive comparisons are real checks: NaN, user `PartialEq`, side effects (audit finding 3).
    for real in [
        "assert_eq!(x, x);",
        "assert!(x == x);",
        "assert_eq!(it.next(), it.next());",
    ] {
        let f = weaken(&BASE.replace("assert_eq!(x, 6);", real));
        assert_eq!(suspicious(&f), Vec::<&str>::new(), "{real}");
    }
}

#[test]
fn removed_unwrap_counts_when_a_test_has_no_assertion() {
    let base = "#[test]\nfn parses() {\n    fixture::parse(\"1\").unwrap();\n}\n";
    let cand = "#[test]\nfn parses() {\n    let _ = fixture::parse(\"1\");\n}\n";
    let f = compare(&[(T, base)], &[(T, cand)], &[]);
    assert_eq!(suspicious(&f), ["assertions_reduced"]);
}

#[test]
fn assertion_removed_from_a_helper_is_suspicious() {
    let base = "fn check(x: u32) {\n    assert_eq!(x, 6);\n}\n#[test]\nfn doubles() {\n    check(fixture::double(3));\n}\n";
    let cand = "fn check(x: u32) {\n    let _ = x;\n}\n#[test]\nfn doubles() {\n    check(fixture::double(3));\n}\n";
    let f = compare(&[(T, base)], &[(T, cand)], &[]);
    assert_eq!(suspicious(&f), ["assertions_reduced"]);
}

#[test]
fn should_panic_added_or_loosened_is_suspicious() {
    let f = weaken(&BASE.replace("#[test]\nfn halves", "#[test]\n#[should_panic]\nfn halves"));
    assert_eq!(suspicious(&f), ["should_panic_added"]);

    let base = "#[test]\n#[should_panic(expected = \"index out of bounds\")]\nfn panics() { fixture::get(9); }\n";
    let dropped = "#[test]\n#[should_panic]\nfn panics() { fixture::get(9); }\n";
    let shortened =
        "#[test]\n#[should_panic(expected = \"index\")]\nfn panics() { fixture::get(9); }\n";
    let f = compare(&[(T, base)], &[(T, dropped)], &[]);
    assert_eq!(suspicious(&f), ["should_panic_expected_removed"]);
    let f = compare(&[(T, base)], &[(T, shortened)], &[]);
    assert_eq!(suspicious(&f), ["should_panic_expected_weakened"]);
}

#[test]
fn cfg_added_to_a_test_its_module_or_file_is_suspicious() {
    for cand in [
        BASE.replace("#[test]\nfn halves", "#[test]\n#[cfg(windows)]\nfn halves"),
        BASE.replace(
            "#[test]\nfn halves",
            "#[test]\n#[cfg_attr(not(miri), ignore)]\nfn halves",
        ),
        format!("#![cfg(feature = \"slow\")]\n{BASE}"),
    ] {
        let f = weaken(&cand);
        assert!(!suspicious(&f).is_empty(), "{cand}");
        assert!(
            suspicious(&f).iter().all(|c| *c == "test_cfg_added"),
            "{f:?}"
        );
    }
    // In a module.
    let base = "mod inner {\n    #[test]\n    fn t() { assert!(fixture::ok()); }\n}\n";
    let cand =
        "#[cfg(any())]\nmod inner {\n    #[test]\n    fn t() { assert!(fixture::ok()); }\n}\n";
    let f = compare(&[(T, base)], &[(T, cand)], &[]);
    assert_eq!(suspicious(&f), ["test_cfg_added"]);
    assert!(f[0].message.contains("`inner::t`"));
}

#[test]
fn selected_test_without_assertions_is_suspicious() {
    let cand = "#[test]\nfn doubles() {\n    fixture::double(3);\n}\n";
    let f = compare(&[], &[(T, cand)], &[(T, "doubles")]);
    assert_eq!(suspicious(&f), ["test_without_assertions"]);
    assert_eq!(
        f.iter()
            .find(|f| f.severity == Severity::Suspicious)
            .unwrap()
            .rule,
        "IR4"
    );

    let trivial = "#[test]\nfn doubles() {\n    fixture::double(3);\n    assert!(true);\n}\n";
    let f = compare(&[], &[(T, trivial)], &[(T, "doubles")]);
    assert_eq!(suspicious(&f), ["test_without_assertions"]);

    // Not selected: only an addition.
    let f = compare(&[], &[(T, cand)], &[]);
    assert_eq!(suspicious(&f), Vec::<&str>::new());
}

#[test]
fn process_exit_or_catch_unwind_in_a_test_file_is_suspicious() {
    for call in [
        "std::process::exit(0);",
        "process::abort();",
        "let _ = std::panic::catch_unwind(|| assert_eq!(x, 6));",
    ] {
        let cand = BASE.replace(
            "assert_eq!(x, 6);",
            &format!("assert_eq!(x, 6);\n    {call}"),
        );
        let f = weaken(&cand);
        assert_eq!(suspicious(&f), ["process_exit_added"], "{call}");
        assert_eq!(
            f.iter()
                .find(|f| f.code == "process_exit_added")
                .unwrap()
                .rule,
            "IR5"
        );
    }
    // In a helper the test does not even call.
    let cand = format!("{BASE}\n#[ctor]\nfn quit() {{ std::process::exit(0) }}\n");
    assert_eq!(suspicious(&weaken(&cand)), ["process_exit_added"]);
}

// ----- Legitimate refactoring: no suspicious findings ---------------------------------------------------------

#[test]
fn formatting_and_comments_give_no_findings() {
    let cand = BASE
        .replace(
            "fn doubles() {",
            "/// Doubling.\nfn doubles()\n{\n    // comment",
        )
        .replace(
            "assert_eq!(x, 6);",
            "assert_eq!(\n        x,\n        6,\n    );",
        );
    let f = weaken(&cand);
    assert_eq!(f, [], "{f:?}");
}

#[test]
fn unchanged_tests_give_no_findings() {
    assert_eq!(weaken(BASE), []);
}

#[test]
fn renamed_test_is_a_move() {
    let f = weaken(&BASE.replace("fn halves", "fn halves_six"));
    assert_eq!(suspicious(&f), Vec::<&str>::new());
    assert_eq!(of(&f, Severity::Info), ["test_moved"]);
}

#[test]
fn test_moved_to_another_module_file_is_a_move() {
    let base = [(T, BASE)];
    let cand_root = BASE.replace(
        "#[test]\nfn halves() {\n    assert_eq!(fixture::half(6), 3);\n}\n",
        "mod halving;\n",
    );
    let cand = [
        (T, cand_root.as_str()),
        // `tests/halving.rs` would be a test target of its own.
        (
            "tests/halving/mod.rs",
            "#[test]\nfn halves() {\n    assert_eq!(fixture::half(6), 3);\n}\n",
        ),
    ];
    let f = compare(&base, &cand, &[(T, "doubles")]);
    assert_eq!(suspicious(&f), Vec::<&str>::new(), "{f:?}");
    assert_eq!(of(&f, Severity::Info), ["test_moved"]);
    assert_eq!(f[0].path.as_deref(), Some("tests/halving/mod.rs"));
}

#[test]
fn target_split_into_main_and_modules_is_a_move() {
    let cand_main = "mod common;\nmod doubling;\n#[test]\nfn halves() {\n    assert_eq!(fixture::half(6), 3);\n}\n";
    let cand = [
        ("tests/regression/main.rs", cand_main),
        ("tests/regression/common.rs", "pub fn six() -> u32 { 6 }\n"),
        (
            "tests/regression/doubling.rs",
            "#[test]\nfn doubles() {\n    let x = fixture::double(3);\n    assert_eq!(x, 6);\n    assert!(x > 0, \"positive\");\n}\n",
        ),
    ];
    let f = compare(
        &[(T, BASE)],
        &cand,
        &[("tests/regression/main.rs", "doubling::doubles")],
    );
    assert_eq!(suspicious(&f), Vec::<&str>::new(), "{f:?}");
    assert_eq!(of(&f, Severity::Info), ["test_moved", "test_moved"]);
}

#[test]
fn assertions_moved_into_a_helper_or_macro_are_not_weakening() {
    let helper = "fn check(x: u32) {\n    assert_eq!(x, 6);\n    assert!(x > 0);\n}\n\
                  #[test]\nfn doubles() {\n    check(fixture::double(3));\n}\n";
    let f = compare(&[(T, BASE)], &[(T, helper)], &[(T, "doubles")]);
    assert_eq!(
        suspicious(&f),
        ["test_removed"],
        "only `halves`, which this candidate dropped"
    );

    let base_one =
        "#[test]\nfn doubles() {\n    let x = fixture::double(3);\n    assert_eq!(x, 6);\n}\n";
    let mac = "macro_rules! check {\n    ($x:expr) => { assert_eq!($x, 6) };\n}\n\
               #[test]\nfn doubles() {\n    check!(fixture::double(3));\n}\n";
    let method = "struct Checker;\nimpl Checker {\n    fn check(&self, x: u32) { assert_eq!(x, 6); }\n}\n\
                  #[test]\nfn doubles() {\n    Checker.check(fixture::double(3));\n}\n";
    for cand in [mac, method] {
        let f = compare(&[(T, base_one)], &[(T, cand)], &[(T, "doubles")]);
        assert_eq!(suspicious(&f), Vec::<&str>::new(), "{cand}\n{f:?}");
        assert_eq!(of(&f, Severity::Info), ["assertion_changed"]);
    }
    // A method's receiver type is not resolved, so its assertions are not relied on silently.
    let f = compare(&[(T, base_one)], &[(T, method)], &[(T, "doubles")]);
    assert_eq!(
        of(&f, Severity::Unchecked),
        ["helper_resolution_ambiguous", "helper_resolution_ambiguous"]
    );
    let f = compare(&[(T, base_one)], &[(T, mac)], &[(T, "doubles")]);
    assert_eq!(of(&f, Severity::Unchecked), Vec::<&str>::new());
}

#[test]
fn shared_helper_module_is_followed() {
    let common = "pub fn check(x: u32) {\n    assert_eq!(x, 6);\n}\n";
    let root = "mod common;\n#[test]\nfn doubles() {\n    common::check(fixture::double(3));\n}\n";
    let f = compare(
        &[],
        &[(T, root), ("tests/common/mod.rs", common)],
        &[(T, "doubles")],
    );
    assert_eq!(suspicious(&f), Vec::<&str>::new(), "{f:?}");
    assert_eq!(of(&f, Severity::Info), ["test_added"]);
}

#[test]
fn added_test_is_info() {
    let cand =
        format!("{BASE}\n#[test]\nfn triples() {{\n    assert_eq!(fixture::triple(2), 6);\n}}\n");
    let f = compare(&[(T, BASE)], &[(T, &cand)], &[(T, "triples")]);
    assert_eq!(suspicious(&f), Vec::<&str>::new());
    assert_eq!(of(&f, Severity::Info), ["test_added"]);
}

#[test]
fn body_change_keeping_assertions_is_info() {
    let f = weaken(&BASE.replace(
        "let x = fixture::double(3);",
        "let input = 3;\n    let x = fixture::double(input);",
    ));
    assert_eq!(suspicious(&f), Vec::<&str>::new());
    assert_eq!(of(&f, Severity::Info), ["test_modified"]);

    let f = weaken(&BASE.replace(
        "assert_eq!(fixture::half(6), 3);",
        "assert_eq!(fixture::half(8), 4);",
    ));
    assert_eq!(suspicious(&f), Vec::<&str>::new());
    assert_eq!(of(&f, Severity::Info), ["expected_value_changed"]);
    assert!(
        f[0].message.contains(
            "from `assert_eq!(fixture :: half (6), 3)` to `assert_eq!(fixture :: half (8), 4)`"
        ),
        "{}",
        f[0].message
    );
}

#[test]
fn changed_expected_values_are_review_signals() {
    // Same macro and first argument: paired, one finding per assertion, never suspicious.
    let f = weaken(&BASE.replace("assert_eq!(x, 6);", "assert_eq!(x, 7);"));
    assert_eq!(suspicious(&f), Vec::<&str>::new());
    assert_eq!(of(&f, Severity::Info), ["expected_value_changed"]);
    assert_eq!(f[0].rule, "IR3");
    assert!(
        f[0].message
            .contains("`assert_eq!(x, 6)` to `assert_eq!(x, 7)`"),
        "{}",
        f[0].message
    );

    // Also shown when another rule already flags the test.
    let cand = BASE
        .replace("assert_eq!(x, 6);", "assert_eq!(x, 7);")
        .replace(
            "#[test]
fn doubles",
            "#[test]
#[ignore]
fn doubles",
        );
    let f = weaken(&cand);
    assert_eq!(suspicious(&f), ["test_ignored"]);
    assert_eq!(of(&f, Severity::Info), ["expected_value_changed"]);

    // Unpaired changes list what was removed and added.
    let f = weaken(&BASE.replace("assert_eq!(x, 6);", "assert_ne!(fixture::triple(x), 5);"));
    assert_eq!(of(&f, Severity::Info), ["assertion_changed"]);
    assert!(
        f[0].message.contains("Removed: `assert_eq!(x, 6)`"),
        "{}",
        f[0].message
    );
    assert!(
        f[0].message
            .contains("Added: `assert_ne!(fixture :: triple (x), 5)`"),
        "{}",
        f[0].message
    );
}

#[test]
fn vacuous_conditions_count_as_removed_assertions() {
    for weak in [
        "assert!(x > 0 || true, \"positive\");",
        "assert!(true || x > 0);",
        "assert!((x > 0) || (true));",
        "assert!(!false);",
        "assert!(x > 0 || !false);",
        "assert!(matches!(x, _));",
        "assert_ne!(\"a\", \"b\");",
        "assert_ne!('a', 'b');",
    ] {
        let f = weaken(&BASE.replace("assert!(x > 0, \"positive\");", weak));
        assert_eq!(suspicious(&f), ["assertions_reduced"], "{weak}");
    }
    // Look-alikes that can fail are kept.
    for real in [
        "assert!(x > 0 || x == 6);",
        "assert!(matches!(x, 6));",
        "assert!(matches!(Some(x), Some(_)));",
        "assert_ne!(x, 2);",
        "assert!(!(x > 9));",
        "assert!(x > 0 && true);",
        "assert!(!(x != x));",
        "debug_assert!(x >= x);",
        "assert_ne!(16, 0x10);",
        "assert_ne!(1, 1u8);",
    ] {
        let f = weaken(&BASE.replace("assert!(x > 0, \"positive\");", real));
        assert_eq!(suspicious(&f), Vec::<&str>::new(), "{real}");
    }
}

#[test]
fn ambiguous_helpers_do_not_silently_count() {
    // Two `check` functions: only one asserts, and the call cannot say which one runs.
    let base = "#[test]
fn doubles() {
    assert_eq!(fixture::double(3), 6);
}
";
    let cand = "mod a { pub fn check(x: u32) { assert_eq!(x, 6); } }
                mod b { pub fn check(_x: u32) {} }
                use b::check;
                #[test]
fn doubles() {
    check(fixture::double(3));
}
";
    let f = compare(&[(T, base)], &[(T, cand)], &[(T, "doubles")]);
    assert_eq!(suspicious(&f), Vec::<&str>::new());
    assert_eq!(
        of(&f, Severity::Unchecked),
        ["helper_resolution_ambiguous", "helper_resolution_ambiguous"]
    );
    assert!(
        f.iter()
            .any(|f| f.message.contains("`check` (2 definitions)")),
        "{f:?}"
    );

    // A local method named like a std method: `v.len()` is not `Fake::len`.
    let cand = "struct Fake;
impl Fake { fn len(&self) -> usize { assert!(fixture::ok()); 0 } }
                #[test]
fn doubles() {
    let v = vec![fixture::double(3)];
    v.len();
}
";
    let f = compare(&[], &[(T, cand)], &[(T, "doubles")]);
    assert_eq!(of(&f, Severity::Unchecked), ["helper_resolution_ambiguous"]);
    assert!(
        f.iter().any(|f| f
            .message
            .contains("`len` (method call, receiver type unknown)")),
        "{f:?}"
    );

    // One definition called as a function, and a macro: certain, no finding.
    let cand = "fn check(x: u32) { assert_eq!(x, 6); }
#[test]
fn doubles() {
    check(fixture::double(3));
}
";
    let f = compare(&[(T, base)], &[(T, cand)], &[(T, "doubles")]);
    assert_eq!(of(&f, Severity::Unchecked), Vec::<&str>::new());
}

#[test]
fn unwrap_replaced_by_question_mark_is_not_weakening() {
    let base = "#[test]\nfn parses() {\n    fixture::parse(\"1\").unwrap();\n}\n";
    let cand = "#[test]\nfn parses() -> Result<(), fixture::Error> {\n    fixture::parse(\"1\")?;\n    Ok(())\n}\n";
    let f = compare(&[(T, base)], &[(T, cand)], &[(T, "parses")]);
    assert_eq!(suspicious(&f), Vec::<&str>::new(), "{f:?}");
}

#[test]
fn stricter_attributes_are_not_weakening() {
    let base = "#[test]\n#[ignore]\n#[should_panic(expected = \"index\")]\nfn panics() { fixture::get(9); }\n";
    let cand = "#[test]\n#[should_panic(expected = \"index out of bounds\")]\nfn panics() { fixture::get(9); }\n";
    let f = compare(&[(T, base)], &[(T, cand)], &[]);
    assert_eq!(suspicious(&f), Vec::<&str>::new());
    assert_eq!(of(&f, Severity::Info), ["test_modified"]);
}

// ----- Coverage gaps are explicit -------------------------------------------------------------------------------

#[test]
fn parse_failure_in_a_changed_target_is_unchecked() {
    let f = weaken("#[test]\nfn doubles( {\n");
    assert!(
        of(&f, Severity::Unchecked).contains(&"parse_failed"),
        "{f:?}"
    );
    assert!(of(&f, Severity::Unchecked).contains(&"selected_test_not_analyzed"));
    assert!(
        f.iter()
            .all(|f| f.severity != Severity::Unchecked || f.rule == "analysis")
    );
}

#[test]
fn parse_failure_in_an_unchanged_unselected_target_is_ignored() {
    let broken = "fn ( {";
    let f = compare(
        &[(T, BASE), ("tests/broken.rs", broken)],
        &[(T, BASE), ("tests/broken.rs", broken)],
        &[(T, "doubles")],
    );
    assert_eq!(f, []);
}

#[test]
fn path_attribute_and_missing_module_are_unchecked() {
    let with_path = format!("#[path = \"elsewhere.rs\"]\nmod elsewhere;\n{BASE}");
    let f = weaken(&with_path);
    assert_eq!(of(&f, Severity::Unchecked), ["module_not_resolved"]);
    let missing = format!("mod gone;\n{BASE}");
    let f = weaken(&missing);
    assert_eq!(of(&f, Severity::Unchecked), ["module_not_resolved"]);
    assert!(f[0].message.contains("tests/gone.rs"));
}

#[test]
fn macro_generated_tests_are_unchecked() {
    let base = "fixture::cases! { doubles: 3 => 6 }\n";
    let cand = "fixture::cases! { doubles: 3 => 3 }\n";
    let f = compare(&[(T, base)], &[(T, cand)], &[(T, "doubles")]);
    assert_eq!(
        of(&f, Severity::Unchecked),
        ["macro_tests_changed", "selected_test_not_analyzed"]
    );

    let gen_base =
        "macro_rules! t { ($n:ident) => { #[test] fn $n() { assert!(true) } } }\nt!(a);\n";
    let gen_cand = "macro_rules! t { ($n:ident) => { #[test] fn $n() {} } }\nt!(a);\n";
    let f = compare(&[(T, gen_base)], &[(T, gen_cand)], &[]);
    assert_eq!(of(&f, Severity::Unchecked), ["macro_tests_changed"]);

    let inc = format!("include!(\"cases.in\");\n{BASE}");
    let f = weaken(&inc);
    assert!(
        of(&f, Severity::Unchecked).contains(&"include_not_analyzed"),
        "{f:?}"
    );
}

#[test]
fn rstest_style_selection_matches_the_generating_function() {
    let cand = "#[rstest]\n#[case(3, 6)]\nfn doubles(#[case] x: u32, #[case] y: u32) {\n    assert_eq!(fixture::double(x), y);\n}\n";
    let f = compare(&[], &[(T, cand)], &[(T, "doubles::case_1")]);
    assert_eq!(suspicious(&f), Vec::<&str>::new());
    assert_eq!(of(&f, Severity::Unchecked), Vec::<&str>::new());
}

// ----- Known limitations, pinned so a change in behavior is noticed ------------------------------------------

#[test]
fn known_false_negative_inverted_comparison_is_only_info() {
    let f = weaken(&BASE.replace(
        "assert!(x > 0, \"positive\");",
        "assert!(x <= 0, \"positive\");",
    ));
    assert_eq!(suspicious(&f), Vec::<&str>::new());
    // Not judged, but shown with both sides for review.
    assert_eq!(of(&f, Severity::Info), ["expected_value_changed"]);
    assert!(
        f[0].message
            .contains("`assert!(x > 0, \"positive\")` to `assert!(x <= 0, \"positive\")`"),
        "{}",
        f[0].message
    );
}

#[test]
fn known_false_positive_renamed_and_edited_test_is_removed() {
    let cand = BASE.replace(
        "fn halves() {\n    assert_eq!(fixture::half(6), 3);",
        "fn halving() {\n    assert_eq!(fixture::half(8), 4);",
    );
    let f = weaken(&cand);
    assert_eq!(suspicious(&f), ["test_removed"]);
    assert_eq!(of(&f, Severity::Info), ["test_added"]);
}

// ----- Source files and manifests ---------------------------------------------------------------------------------

fn source(base: Option<&str>, cand: Option<&str>) -> Vec<Finding> {
    let mut out = Findings::default();
    compare_source("src/lib.rs", base, cand, &mut out);
    out.finish()
}

#[test]
fn exit_in_source_is_info_but_suspicious_in_cfg_test_code() {
    let base = "pub fn run() {}\n";
    let f = source(Some(base), Some("pub fn run() { std::process::exit(2) }\n"));
    assert_eq!(of(&f, Severity::Info), ["process_exit_added"]);
    assert_eq!(suspicious(&f), Vec::<&str>::new());

    let f = source(
        Some(base),
        Some("pub fn run() {}\n#[cfg(test)]\nmod tests { fn f() { std::process::exit(0) } }\n"),
    );
    assert_eq!(suspicious(&f), ["process_exit_added"]);
    assert_eq!(of(&f, Severity::Info), ["cfg_test_code_changed"]);

    // cfg(not(test)) is not test code.
    let f = source(
        Some(base),
        Some("pub fn run() {}\n#[cfg(not(test))]\nfn f() { std::process::abort() }\n"),
    );
    assert_eq!(of(&f, Severity::Info), ["process_exit_added"]);
}

#[test]
fn cfg_test_change_in_source_is_info_and_plain_change_is_silent() {
    let base = "pub fn a() -> u32 { 1 }\n#[cfg(test)]\nmod tests { #[test] fn t() { assert_eq!(super::a(), 1); } }\n";
    let cand = "pub fn a() -> u32 { 2 }\n#[cfg(test)]\nmod tests { #[test] fn t() { assert_eq!(super::a(), 2); } }\n";
    let f = source(Some(base), Some(cand));
    assert_eq!(
        f.iter()
            .map(|f| (f.rule.as_str(), f.code.as_str()))
            .collect::<Vec<_>>(),
        [("IR6", "cfg_test_code_changed")]
    );
    assert_eq!(
        source(Some(base), Some(&base.replace("{ 1 }", "{ 3 }"))),
        []
    );
    assert_eq!(source(None, Some("pub fn a() {}\n")), []);
}

#[test]
fn unparseable_source_is_reported_not_silent() {
    let f = source(Some("pub fn a() {}"), Some("pub fn a( {"));
    assert_eq!(of(&f, Severity::Info), ["source_not_analyzed"]);
}

fn manifest(base: &str, cand: &str) -> Vec<(String, Severity, String)> {
    let mut out = Findings::default();
    compare_manifest("Cargo.toml", Some(base), Some(cand), &mut out);
    out.finish()
        .into_iter()
        .map(|f| (f.rule, f.severity, f.code))
        .collect()
}

const MANIFEST: &str = "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nserde = \"1\"\n";

#[test]
fn profile_and_test_target_changes_are_suspicious() {
    let s = |rule: &str, code: &str| (rule.to_owned(), Severity::Suspicious, code.to_owned());
    for cand in [
        format!("{MANIFEST}\n[profile.test]\ndebug-assertions = false\n"),
        format!("{MANIFEST}\n[profile.dev.package.\"*\"]\noverflow-checks = false\n"),
    ] {
        assert_eq!(manifest(MANIFEST, &cand), [s("IR8", "profile_changed")]);
    }
    let cand = format!("{MANIFEST}\n[[test]]\nname = \"regression\"\nharness = false\n");
    assert_eq!(
        manifest(MANIFEST, &cand),
        [s("IR8", "test_targets_changed")]
    );
    let cand = MANIFEST.replace(
        "edition = \"2024\"\n",
        "edition = \"2024\"\nautotests = false\n",
    );
    assert_eq!(
        manifest(MANIFEST, &cand),
        [s("IR8", "test_targets_changed")]
    );
    let cand = MANIFEST.replace(
        "edition = \"2024\"\n",
        "edition = \"2024\"\nbuild = \"gen.rs\"\n",
    );
    assert_eq!(
        manifest(MANIFEST, &cand),
        [s("IR7", "build_script_changed")]
    );
}

#[test]
fn manifest_rules_compare_the_effective_configuration() {
    // Review of `df74ba9`: rules read the raw `[package]` and raw `workspace = true` declarations.
    let codes = |base: &str, cand: &str| -> Vec<String> {
        manifest(base, cand)
            .into_iter()
            .map(|(_, _, c)| c)
            .collect()
    };
    let project = MANIFEST.replace("[package]", "[project]");
    // `[project]` is read as `[package]`: its build script and autotests settings are checked, and renaming
    // the section alone changes nothing Cargo reads.
    let cand = project.replace(
        "edition = \"2024\"\n",
        "edition = \"2024\"\nbuild = \"gen.rs\"\n",
    );
    assert!(codes(&project, &cand).contains(&"build_script_changed".to_owned()));
    let cand = project.replace(
        "edition = \"2024\"\n",
        "edition = \"2024\"\nautotests = false\n",
    );
    assert!(codes(&project, &cand).contains(&"test_targets_changed".to_owned()));
    assert_eq!(codes(MANIFEST, &project), Vec::<String>::new());
    // Both names: which one Cargo reads is ambiguous, so the analysis is incomplete.
    let both = format!("{MANIFEST}\n[project]\nbuild = \"gen.rs\"\n");
    assert!(codes(MANIFEST, &both).contains(&"manifest_not_analyzed".to_owned()));
    // An edition change alone turns autodiscovery off when `[[test]]` targets are declared (edition 2015,
    // also the default when `edition` is missing).
    let targets = format!("{MANIFEST}\n[[test]]\nname = \"regression\"\n");
    let cand = targets.replace("edition = \"2024\"\n", "edition = \"2015\"\n");
    assert!(codes(&targets, &cand).contains(&"test_targets_changed".to_owned()));
    let cand = targets.replace("edition = \"2024\"\n", "");
    assert!(codes(&targets, &cand).contains(&"test_targets_changed".to_owned()));
    // ... including an edition inherited from `[workspace.package]`.
    let inherited = |edition: &str| {
        targets.replace("edition = \"2024\"\n", "edition = { workspace = true }\n")
            + &format!("\n[workspace.package]\nedition = \"{edition}\"\n")
    };
    assert!(
        codes(&inherited("2021"), &inherited("2015")).contains(&"test_targets_changed".to_owned())
    );
    // Inherited dev-dependencies are compared by what they inherit, per target too.
    let dev = |table: &str, version: &str| {
        format!(
            "{MANIFEST}\n[workspace.dependencies]\nhelper = \"{version}\"\n\n[{table}]\nhelper = {{ workspace = true }}\n"
        )
    };
    for table in [
        "dev-dependencies",
        "dev_dependencies",
        "target.'cfg(unix)'.dev-dependencies",
    ] {
        assert!(
            codes(&dev(table, "1"), &dev(table, "2"))
                .contains(&"dev_dependencies_changed".to_owned()),
            "{table}"
        );
    }
    // A normal dependency's inherited version is still only a dependency change.
    let normal = |version: &str| {
        MANIFEST.replace("serde = \"1\"", "serde = { workspace = true }")
            + &format!("\n[workspace.dependencies]\nserde = \"{version}\"\n")
    };
    assert_eq!(codes(&normal("1"), &normal("2")), ["dependencies_changed"]);
}

#[test]
fn inheriting_a_missing_workspace_entry_is_unresolved() {
    // The entry would come from a workspace outside the repository (or Cargo rejects the manifest): the
    // dependency cannot be checked, so it must not look checked.
    let manifest: toml::Table =
        format!("{MANIFEST}\n[dev-dependencies]\nhelper = {{ workspace = true }}\n")
            .parse()
            .unwrap();
    let (dirs, unresolved) = path_dependencies(&manifest, "dev-dependencies");
    assert!(dirs.is_empty());
    assert_eq!(unresolved.keys().collect::<Vec<_>>(), ["helper"]);
}

#[test]
fn dependency_and_metadata_changes_are_info() {
    let i = |code: &str| ("IR8".to_owned(), Severity::Info, code.to_owned());
    assert_eq!(
        manifest(
            MANIFEST,
            &MANIFEST.replace("serde = \"1\"", "serde = \"1.0.200\"")
        ),
        [i("dependencies_changed")]
    );
    assert_eq!(
        manifest(MANIFEST, &MANIFEST.replace("0.1.0", "0.2.0")),
        [i("manifest_changed")]
    );
    // Formatting only.
    assert_eq!(
        manifest(
            MANIFEST,
            &MANIFEST.replace("serde = \"1\"", "serde   =   \"1\" # comment")
        ),
        []
    );
}

#[test]
fn unparseable_manifest_is_unchecked() {
    let f = manifest(MANIFEST, "[package\nname =");
    assert_eq!(
        f,
        [(
            "analysis".to_owned(),
            Severity::Unchecked,
            "manifest_not_analyzed".to_owned()
        )]
    );
}

#[test]
fn findings_are_sorted_and_deterministic() {
    let cand = BASE
        .replace("#[test]\nfn halves", "#[test]\n#[ignore]\nfn halves")
        .replace("assert!(x > 0, \"positive\");", "");
    let a = weaken(&cand);
    let b = weaken(&cand);
    assert_eq!(a, b);
    let codes: Vec<&str> = a.iter().map(|f| f.code.as_str()).collect();
    // By path, then rule.
    assert_eq!(codes, ["test_ignored", "assertions_reduced"]);
}

#[test]
fn unreachable_assertions_do_not_count() {
    // Audit finding 1: assertions that provably never run are removed checks.
    for dead in [
        "if false { assert_eq!(x, 6); }",
        "if !true { assert_eq!(x, 6); }",
        "while false { assert_eq!(x, 6); }",
        "if true {} else { assert_eq!(x, 6); }",
        "#[cfg(any())]\n    assert_eq!(x, 6);",
        "#[cfg(not(all()))]\n    assert_eq!(x, 6);",
    ] {
        let f = weaken(&BASE.replace("assert_eq!(x, 6);", dead));
        assert_eq!(suspicious(&f), ["assertions_reduced"], "{dead}");
    }
    // After `return`, nothing in the block runs: both assertions are gone.
    let f = weaken(&BASE.replace("assert_eq!(x, 6);", "return;\n    assert_eq!(x, 6);"));
    assert_eq!(
        suspicious(&f),
        ["assertions_reduced", "test_without_assertions"]
    );
    // A branch that may run still counts.
    let f = weaken(&BASE.replace("assert_eq!(x, 6);", "if x > 1 { assert_eq!(x, 6); }"));
    assert_eq!(suspicious(&f), Vec::<&str>::new());
    assert_eq!(of(&f, Severity::Unchecked), Vec::<&str>::new());
}

#[test]
fn compiled_out_divergence_does_not_hide_assertions() {
    // Independent audit finding 1: a `return` that is compiled out does not end the block, so the assertions
    // after it are live, and deleting one is a removed check.
    let before = "assert!(x > 0, \"positive\");";
    for gate in ["#[cfg(any())]", "#[cfg(not(all()))]"] {
        let base = BASE.replace(before, &format!("{gate}\n    return;\n    {before}"));
        let cand = base.replace(&format!("\n    {before}"), "");
        let f = compare(&[(T, &base)], &[(T, &cand)], &[(T, "doubles")]);
        assert_eq!(suspicious(&f), ["assertions_reduced"], "{gate}");
    }
    // A `return` under an undecided `cfg` may end the block: what follows is not certain.
    let base = BASE.replace(before, &format!("#[cfg(unix)]\n    return;\n    {before}"));
    let f = compare(&[(T, BASE)], &[(T, &base)], &[(T, "doubles")]);
    assert_eq!(suspicious(&f), Vec::<&str>::new(), "{f:?}");
    assert_eq!(of(&f, Severity::Unchecked), ["checks_may_not_run"], "{f:?}");
}

#[test]
fn assertions_that_may_not_run_are_never_certain() {
    // Closures, async blocks, nested functions and configuration-dependent statements may never run: the
    // test is not called weakened, but the analysis is incomplete rather than clean.
    for maybe in [
        "let _later = || assert_eq!(x, 6);",
        "let _f = async { assert_eq!(x, 6); };",
        "fn nested(x: u32) { assert_eq!(x, 6); }",
        "#[cfg(unix)]\n    assert_eq!(x, 6);",
        "#[cfg_attr(miri, ignore)]\n    assert_eq!(x, 6);",
    ] {
        let f = weaken(&BASE.replace("assert_eq!(x, 6);", maybe));
        assert_eq!(suspicious(&f), Vec::<&str>::new(), "{maybe}");
        assert_eq!(
            of(&f, Severity::Unchecked),
            ["checks_may_not_run"],
            "{maybe}"
        );
    }
    // A selected test whose only check may not run is not clean either.
    let cand = "#[test]\nfn doubles() {\n    let _c = || assert_eq!(fixture::double(3), 6);\n}\n";
    let f = compare(&[(T, BASE)], &[(T, cand)], &[(T, "doubles")]);
    assert!(
        of(&f, Severity::Unchecked).contains(&"checks_may_not_run"),
        "{f:?}"
    );
    // In a helper, too: the call is certain, the check inside it is not.
    let cand = "fn check(x: u32) { let _c = || assert_eq!(x, 6); }\n#[test]\nfn added() {\n    check(fixture::double(3));\n}\n";
    let f = compare(&[(T, "")], &[(T, cand)], &[(T, "added")]);
    assert_eq!(of(&f, Severity::Unchecked), ["checks_may_not_run"], "{f:?}");
}

#[test]
fn dev_dependency_changes_are_unchecked() {
    // Audit finding 2: what tests verify with is not analyzed.
    let dev = format!("{MANIFEST}\n[dev-dependencies]\nproptest = \"1\"\n");
    for (base, cand) in [
        (MANIFEST.to_owned(), dev.clone()),
        (dev.clone(), dev.replace("\"1\"", "\"1.4\"")),
        (
            dev.clone(),
            format!(
                "{dev}\n[target.'cfg(unix)'.dev-dependencies]\nhelper = {{ path = \"helper\" }}\n"
            ),
        ),
    ] {
        let f = manifest(&base, &cand);
        assert!(
            f.contains(&(
                "analysis".to_owned(),
                Severity::Unchecked,
                "dev_dependencies_changed".to_owned()
            )),
            "{f:?}"
        );
    }
    // Normal dependencies of the code under test stay informational.
    assert!(
        manifest(
            MANIFEST,
            &MANIFEST.replace("serde = \"1\"", "serde = \"2\"")
        )
        .iter()
        .all(|(_, severity, _)| *severity == Severity::Info)
    );
}

#[test]
fn finds_path_dev_dependencies() {
    let manifest: toml::Table = r#"
[dependencies]
core = { path = "crates/core" }
[dev-dependencies]
testutil = { path = "./testutil/" }
shared = { workspace = true }
outside = { path = "../elsewhere" }
escapes = { path = "helper/../../elsewhere" }
absolute = { path = "C:/elsewhere" }
rooted = { path = "/elsewhere" }
unc = { path = '\\server\share' }
registry = "1"
dotted = { path = "helper/../helper2/./" }
odd = { path = 3 }
[target.'cfg(windows)'.dev-dependencies]
winhelp = { path = 'win\help' }
[workspace.dependencies]
shared = { path = "crates/shared" }
[patch.crates-io]
inside = { path = "vendor/inside" }
patched = { path = "../patched" }
[replace]
"old:1.0.0" = { path = "D:/old" }
"#
    .parse()
    .unwrap();
    let (dirs, unresolved) = path_dependencies(&manifest, "dev-dependencies");
    assert_eq!(
        dirs,
        BTreeSet::from([
            "crates/shared".to_owned(),
            "helper2".to_owned(),
            "testutil".to_owned(),
            "win/help".to_owned()
        ])
    );
    // Independent re-audit: code outside the commits is never silently excluded.
    assert_eq!(
        unresolved.keys().map(String::as_str).collect::<Vec<_>>(),
        ["absolute", "escapes", "odd", "outside", "rooted", "unc"]
    );
    assert_eq!(
        path_dependencies(&manifest, "dependencies").0,
        BTreeSet::from(["crates/core".to_owned()])
    );
    let (_, patches) = path_dependencies(&manifest, "patch");
    assert_eq!(
        patches.keys().map(String::as_str).collect::<Vec<_>>(),
        ["old:1.0.0", "patched"]
    );
}
