mod common;

use common::FixtureRepo;
use provefix::diff::{self, ChangeStatus, Error, PathKind};

fn summary_of(changes: &[diff::Change]) -> Vec<(&str, ChangeStatus, PathKind)> {
    changes
        .iter()
        .map(|c| (c.path.as_str(), c.status, c.kind))
        .collect()
}

#[test]
fn fixture_commits_are_reproducible() {
    let build = || {
        let mut repo = FixtureRepo::with_crate();
        repo.write("tests/regression.rs", "#[test]\nfn t() {}\n");
        let second = repo.commit("add regression test");
        (repo.git(&["rev-parse", "HEAD~1"]).trim().to_owned(), second)
    };
    let (first_a, second_a) = build();
    let (first_b, second_b) = build();
    assert_eq!(first_a, first_b);
    assert_eq!(second_a, second_b);
}

#[test]
fn fixture_git_is_isolated_from_user_configuration() {
    let repo = FixtureRepo::new();
    assert_eq!(repo.git(&["config", "--global", "--list"]), "");
    for line in repo.git(&["config", "--list", "--show-origin"]).lines() {
        assert!(
            line.starts_with("file:.git/config") || line.starts_with("command line:"),
            "configuration leaked in from outside the fixture: {line}"
        );
    }
    assert!(
        !repo.path().join(".git").join("hooks").exists(),
        "templates (and their hooks) must not be copied"
    );
}

#[test]
fn resolves_revisions_to_full_commit_ids() {
    let mut repo = FixtureRepo::with_crate();
    let base = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
    repo.write(
        "src/lib.rs",
        "pub fn add(a: u32, b: u32) -> u32 { a.wrapping_add(b) }\n",
    );
    let head = repo.commit("candidate");

    assert_eq!(
        diff::resolve_commit(repo.path(), "HEAD").unwrap().as_str(),
        head
    );
    assert_eq!(
        diff::resolve_commit(repo.path(), "main").unwrap().as_str(),
        head
    );
    assert_eq!(
        diff::resolve_commit(repo.path(), "HEAD~1")
            .unwrap()
            .as_str(),
        base
    );
    assert_eq!(
        diff::resolve_commit(repo.path(), &base[..10])
            .unwrap()
            .as_str(),
        base
    );
}

#[test]
fn rejects_revisions_that_are_not_commits() {
    let repo = FixtureRepo::with_crate();
    for rev in ["does-not-exist", "HEAD~5", "HEAD:Cargo.toml", "HEAD^{tree}"] {
        let err = diff::resolve_commit(repo.path(), rev).unwrap_err();
        assert!(matches!(err, Error::UnknownRevision(_)), "{rev}: {err}");
    }
}

#[test]
fn option_like_revision_is_not_interpreted_as_an_option() {
    let repo = FixtureRepo::with_crate();
    let err = diff::resolve_commit(repo.path(), "--output=injected.txt").unwrap_err();
    assert!(matches!(err, Error::UnknownRevision(_)), "{err}");
    assert!(!repo.path().join("injected.txt").exists());
}

#[test]
fn outside_a_repository_is_a_git_error() {
    let dir = std::env::temp_dir();
    let missing = dir.join("provefix-no-such-repo-dir");
    let err = diff::resolve_commit(&missing, "HEAD").unwrap_err();
    assert!(matches!(err, Error::Git { .. }), "{err}");
}

#[test]
fn classifies_every_kind_of_change() {
    let mut repo = FixtureRepo::with_crate();
    repo.write("tests/old.rs", "#[test]\nfn old() {}\n")
        .write("tests/common/mod.rs", "pub fn helper() {}\n");
    repo.commit("base tests");
    let base = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();

    repo.write(
        "src/lib.rs",
        "pub fn add(a: u32, b: u32) -> u32 { a.saturating_add(b) }\n",
    )
    .write("tests/regression.rs", "#[test]\nfn overflow() {}\n")
    .write("tests/common/mod.rs", "pub fn helper() { let _ = 1; }\n")
    .remove("tests/old.rs")
    .write(
        "Cargo.toml",
        "[package]\nname = \"fixture\"\nversion = \"0.1.1\"\nedition = \"2021\"\n",
    )
    .write(".cargo/config.toml", "[build]\n")
    .write("build.rs", "fn main() {}\n")
    .write("README.md", "fixture\n");
    let candidate = repo.commit("candidate");

    let summary = diff::summarize(repo.path(), &base, &candidate).unwrap();
    assert_eq!(summary.base.as_str(), base);
    assert_eq!(summary.candidate.as_str(), candidate);
    assert_eq!(
        summary_of(&summary.changes),
        [
            (
                ".cargo/config.toml",
                ChangeStatus::Added,
                PathKind::BuildConfig
            ),
            ("Cargo.toml", ChangeStatus::Modified, PathKind::BuildConfig),
            ("README.md", ChangeStatus::Added, PathKind::Other),
            ("build.rs", ChangeStatus::Added, PathKind::BuildConfig),
            ("src/lib.rs", ChangeStatus::Modified, PathKind::Source),
            (
                "tests/common/mod.rs",
                ChangeStatus::Modified,
                PathKind::Test
            ),
            ("tests/old.rs", ChangeStatus::Deleted, PathKind::Test),
            ("tests/regression.rs", ChangeStatus::Added, PathKind::Test),
        ]
    );
    let tests: Vec<_> = summary
        .of_kind(PathKind::Test)
        .map(|c| c.path.as_str())
        .collect();
    assert_eq!(
        tests,
        ["tests/common/mod.rs", "tests/old.rs", "tests/regression.rs"]
    );
}

#[test]
fn renames_are_a_deletion_plus_an_addition() {
    let mut repo = FixtureRepo::with_crate();
    let body = "#[test]\nfn renamed_but_otherwise_identical() { assert_eq!(1, 1); }\n";
    repo.write("tests/a.rs", body);
    let base = repo.commit("a");
    repo.remove("tests/a.rs").write("tests/b.rs", body);
    let candidate = repo.commit("rename a to b");

    let summary = diff::summarize(repo.path(), &base, &candidate).unwrap();
    assert_eq!(
        summary_of(&summary.changes),
        [
            ("tests/a.rs", ChangeStatus::Deleted, PathKind::Test),
            ("tests/b.rs", ChangeStatus::Added, PathKind::Test),
        ]
    );
}

#[test]
fn identical_commits_have_no_changes() {
    let mut repo = FixtureRepo::with_crate();
    let base = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let candidate = repo.commit("empty commit");
    assert_ne!(base, candidate);
    assert!(
        diff::summarize(repo.path(), &base, &candidate)
            .unwrap()
            .changes
            .is_empty()
    );
}

#[test]
fn diff_ignores_the_working_tree_and_index() {
    let mut repo = FixtureRepo::with_crate();
    let base = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
    repo.write("tests/t.rs", "#[test]\nfn t() {}\n");
    let candidate = repo.commit("add test");
    // Uncommitted and staged noise must not leak into the comparison.
    repo.write("src/lib.rs", "uncommitted\n")
        .write("tests/untracked.rs", "x\n");
    repo.git(&["add", "src/lib.rs"]);

    let summary = diff::summarize(repo.path(), &base, &candidate).unwrap();
    assert_eq!(
        summary_of(&summary.changes),
        [("tests/t.rs", ChangeStatus::Added, PathKind::Test)]
    );
}

#[test]
fn test_inventory_lists_the_complete_tests_tree() {
    let mut repo = FixtureRepo::with_crate();
    repo.write("tests/regression.rs", "#[test]\nfn t() {}\n")
        .write("tests/common/mod.rs", "pub fn helper() {}\n")
        .write("tests/data/input.txt", "data\n")
        .write("testsuite/other.rs", "not a test dir\n");
    repo.git(&["add", "--all"]);
    // A second directory differing only in case: Cargo on Windows would read it as `tests/`.
    repo.stage_only("Tests/shadow.rs", "#[test]\nfn hidden_on_windows() {}\n");
    let commit = repo.commit_index("tests");
    let id = diff::resolve_commit(repo.path(), &commit).unwrap();

    let inventory = diff::test_inventory(repo.path(), &id).unwrap();
    let mut paths: Vec<&str> = inventory.keys().map(String::as_str).collect();
    paths.sort_by_key(|p| p.to_ascii_lowercase());
    assert_eq!(
        paths,
        [
            "tests/common/mod.rs",
            "tests/data/input.txt",
            "tests/regression.rs",
            "Tests/shadow.rs",
        ]
    );
    let blob = repo.git(&["rev-parse", "HEAD:tests/regression.rs"]);
    assert_eq!(inventory["tests/regression.rs"].object, blob.trim());
    assert_eq!(inventory["tests/regression.rs"].mode, "100644");
}

#[test]
fn test_inventory_reflects_deletions() {
    let mut repo = FixtureRepo::with_crate();
    repo.write("tests/keep.rs", "#[test]\nfn keep() {}\n")
        .write("tests/drop.rs", "#[test]\nfn drop_me() {}\n");
    let base = repo.commit("two tests");
    repo.remove("tests/drop.rs");
    let candidate = repo.commit("drop one");

    let inv = |rev: &str| {
        let id = diff::resolve_commit(repo.path(), rev).unwrap();
        diff::test_inventory(repo.path(), &id)
            .unwrap()
            .into_keys()
            .collect::<Vec<_>>()
    };
    assert_eq!(inv(&base), ["tests/drop.rs", "tests/keep.rs"]);
    assert_eq!(inv(&candidate), ["tests/keep.rs"]);
}

#[test]
fn commit_without_tests_has_empty_inventory() {
    let repo = FixtureRepo::with_crate();
    let id = diff::resolve_commit(repo.path(), "HEAD").unwrap();
    assert!(diff::test_inventory(repo.path(), &id).unwrap().is_empty());
}

#[test]
fn case_colliding_test_paths_are_all_reported() {
    let mut repo = FixtureRepo::with_crate();
    let base = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
    // Three distinct git paths that a case-insensitive file system maps to one file.
    repo.stage_only("tests/a.rs", "#[test]\nfn lower() {}\n")
        .stage_only("tests/A.rs", "#[test]\nfn upper() {}\n")
        .stage_only("Tests/a.rs", "#[test]\nfn other_dir() {}\n");
    let candidate = repo.commit_index("colliding tests");

    let summary = diff::summarize(repo.path(), &base, &candidate).unwrap();
    let mut changed: Vec<_> = summary_of(&summary.changes);
    changed.sort_by_key(|c| c.0);
    assert_eq!(
        changed,
        [
            ("Tests/a.rs", ChangeStatus::Added, PathKind::Test),
            ("tests/A.rs", ChangeStatus::Added, PathKind::Test),
            ("tests/a.rs", ChangeStatus::Added, PathKind::Test),
        ]
    );
    let inventory = diff::test_inventory(repo.path(), &summary.candidate).unwrap();
    assert_eq!(inventory.len(), 3);
    let objects: std::collections::BTreeSet<_> = inventory.values().map(|e| &e.object).collect();
    assert_eq!(
        objects.len(),
        3,
        "each colliding path keeps its own content"
    );
}

#[test]
fn symlinks_and_submodules_under_tests_keep_their_modes() {
    let mut repo = FixtureRepo::with_crate();
    let base = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let target = repo.hash_blob("../src/lib.rs");
    repo.stage_entry("120000", &target, b"tests/link.rs")
        .stage_entry("160000", &base, b"tests/vendor");
    let candidate = repo.commit_index("symlink and submodule");

    let summary = diff::summarize(repo.path(), &base, &candidate).unwrap();
    assert_eq!(
        summary_of(&summary.changes),
        [
            ("tests/link.rs", ChangeStatus::Added, PathKind::Test),
            ("tests/vendor", ChangeStatus::Added, PathKind::Test),
        ]
    );
    let inventory = diff::test_inventory(repo.path(), &summary.candidate).unwrap();
    assert_eq!(inventory["tests/link.rs"].mode, "120000");
    assert_eq!(inventory["tests/link.rs"].object, target);
    assert_eq!(inventory["tests/vendor"].mode, "160000");
    assert_eq!(inventory["tests/vendor"].object, base);
}

#[test]
fn regular_file_replaced_by_symlink_is_a_type_change() {
    let mut repo = FixtureRepo::with_crate();
    repo.write("tests/t.rs", "#[test]\nfn t() {}\n");
    let base = repo.commit("regular test file");
    let target = repo.hash_blob("../src/lib.rs");
    repo.stage_entry("120000", &target, b"tests/t.rs");
    let candidate = repo.commit_index("now a symlink");

    let summary = diff::summarize(repo.path(), &base, &candidate).unwrap();
    assert_eq!(
        summary_of(&summary.changes),
        [("tests/t.rs", ChangeStatus::TypeChanged, PathKind::Test)]
    );
}

#[test]
fn tests_directory_replaced_by_a_symlink_or_submodule() {
    for (mode, kind) in [("120000", "symlink"), ("160000", "submodule")] {
        let mut repo = FixtureRepo::with_crate();
        let base = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
        let object = if mode == "120000" {
            repo.hash_blob("../elsewhere")
        } else {
            base.clone()
        };
        repo.stage_entry(mode, &object, b"tests");
        let candidate = repo.commit_index(kind);

        let summary = diff::summarize(repo.path(), &base, &candidate).unwrap();
        assert_eq!(
            summary_of(&summary.changes),
            [("tests", ChangeStatus::Added, PathKind::Test)],
            "{kind}"
        );
        let inventory = diff::test_inventory(repo.path(), &summary.candidate).unwrap();
        assert_eq!(inventory.len(), 1, "{kind}");
        assert_eq!(inventory["tests"].mode, mode, "{kind}");
    }
}

#[test]
fn unicode_and_control_character_paths_round_trip_exactly() {
    let mut repo = FixtureRepo::with_crate();
    let base = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
    // Through the real file system first.
    repo.write("tests/ทดสอบ.rs", "#[test]\nfn thai() {}\n")
        .write("tests/with space.rs", "#[test]\nfn space() {}\n");
    let on_disk = repo.commit("unicode names");
    let id = diff::resolve_commit(repo.path(), &on_disk).unwrap();
    assert_eq!(
        diff::test_inventory(repo.path(), &id)
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["tests/with space.rs", "tests/ทดสอบ.rs"]
    );

    // Newline, tab and quote cannot exist in Windows file names, and Git for Windows refuses to stage
    // them, but a commit made elsewhere can contain them.
    let blob = repo.hash_blob("x\n");
    let candidate = repo.commit_tests_tree(
        &[
            ("100644", &blob, "new\nline.rs".as_bytes()),
            ("100644", &blob, "tab\there\".rs".as_bytes()),
            ("100644", &blob, "with space.rs".as_bytes()),
            ("100644", &blob, "ทดสอบ.rs".as_bytes()),
        ],
        "control characters",
    );

    let summary = diff::summarize(repo.path(), &base, &candidate).unwrap();
    let expected = [
        "tests/new\nline.rs",
        "tests/tab\there\".rs",
        "tests/with space.rs",
        "tests/ทดสอบ.rs",
    ];
    let changed: Vec<&str> = summary.changes.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(changed, expected);
    let inventory = diff::test_inventory(repo.path(), &summary.candidate).unwrap();
    assert_eq!(
        inventory.keys().map(String::as_str).collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn non_utf8_paths_fail_closed_with_the_exact_bytes() {
    let mut repo = FixtureRepo::with_crate();
    let base = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let raw: &[u8] = b"tests/caf\xe9.rs";
    let blob = repo.hash_blob("#[test]\nfn latin1() {}\n");
    repo.stage_entry("100644", &blob, raw);
    let candidate = repo.commit_index("latin-1 file name");

    match diff::summarize(repo.path(), &base, &candidate) {
        Err(Error::NonUtf8Path(bytes)) => assert_eq!(bytes, raw),
        other => panic!("expected NonUtf8Path, got {other:?}"),
    }
    let id = diff::resolve_commit(repo.path(), &candidate).unwrap();
    match diff::test_inventory(repo.path(), &id) {
        Err(Error::NonUtf8Path(bytes)) => assert_eq!(bytes, raw),
        other => panic!("expected NonUtf8Path, got {other:?}"),
    }
}
