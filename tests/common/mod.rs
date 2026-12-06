//! Reproducible fixture repositories for integration tests.
//!
//! Every fixture is a fresh git repository in its own temporary directory. Git runs with no system or global
//! configuration, no templates (so no hooks) and fixed author, committer and timestamps, so the same sequence of
//! writes and commits produces the same commit ids on every machine.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds since the epoch for the first fixture commit; each further commit is one minute later.
const EPOCH: u64 = 1_700_000_000;

/// Inherited variables that would point git at another repository, identity, date or configuration.
const INHERITED_GIT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_DATE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

pub struct FixtureRepo {
    root: PathBuf,
    repo: PathBuf,
    global_config: PathBuf,
    commits: u64,
}

impl FixtureRepo {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock before 1970")
            .subsec_nanos();
        let root = std::env::temp_dir().join("provefix-fixtures").join(format!(
            "{}-{}-{nanos}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let repo = root.join("repo");
        fs::create_dir_all(root.join("home")).expect("create fixture home");
        fs::create_dir_all(&repo).expect("create fixture repo dir");
        let global_config = root.join("gitconfig");
        fs::write(&global_config, "").expect("create empty global git config");

        let fixture = Self {
            root,
            repo,
            global_config,
            commits: 0,
        };
        fixture.git(&["init", "--quiet", "--template=", "--initial-branch=main"]);
        fixture
    }

    /// A repository whose first commit is a minimal dependency-free crate.
    pub fn with_crate() -> Self {
        let mut fixture = Self::new();
        fixture
            .write(
                "Cargo.toml",
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n",
            )
            .write(".gitignore", "/target\n")
            .write("src/lib.rs", "pub fn add(a: u32, b: u32) -> u32 {\n    a + b\n}\n");
        fixture.commit("base crate");
        fixture
    }

    pub fn path(&self) -> &Path {
        &self.repo
    }

    /// Write `contents` to a repository-relative path, creating parent directories.
    pub fn write(&self, rel: &str, contents: &str) -> &Self {
        let path = self.repo.join(rel);
        fs::create_dir_all(path.parent().expect("path has a parent")).expect("create parent dirs");
        fs::write(&path, contents).expect("write fixture file");
        self
    }

    pub fn remove(&self, rel: &str) -> &Self {
        fs::remove_file(self.repo.join(rel)).expect("remove fixture file");
        self
    }

    /// Stage everything and commit; returns the new commit id.
    pub fn commit(&mut self, message: &str) -> String {
        self.git(&["add", "--all"]);
        self.commit_index(message)
    }

    /// Put a file into the index only, bypassing the file system. Needed for paths that a
    /// case-insensitive file system cannot hold next to an existing one, e.g. `Tests/x.rs` beside `tests/`.
    pub fn stage_only(&self, rel: &str, contents: &str) -> &Self {
        self.stage_entry("100644", &self.hash_blob(contents), rel.as_bytes())
    }

    /// Store `contents` as a blob and return its id.
    pub fn hash_blob(&self, contents: &str) -> String {
        let out = self.git_with_stdin(&["hash-object", "-w", "--stdin"], contents.as_bytes());
        String::from_utf8(out)
            .expect("UTF-8 object id")
            .trim()
            .to_owned()
    }

    /// Put an arbitrary index entry: any mode (`120000` symlink, `160000` submodule, ...) and any path
    /// bytes, including bytes that are not UTF-8 or cannot exist in a Windows file name.
    pub fn stage_entry(&self, mode: &str, object: &str, path: &[u8]) -> &Self {
        let mut record = format!("{mode} {object}\t").into_bytes();
        record.extend_from_slice(path);
        record.push(0);
        self.git_with_stdin(&["update-index", "-z", "--add", "--index-info"], &record);
        // update-index skips paths it refuses (Git for Windows rejects e.g. newlines) and still exits 0.
        let mut needle = vec![b'\t'];
        needle.extend_from_slice(path);
        needle.push(0);
        let staged = self.git_with_stdin(&["ls-files", "-z", "--stage"], b"");
        assert!(
            staged.windows(needle.len()).any(|w| w == needle),
            "git refused to stage {:?}; use commit_tests_tree for such names",
            path.escape_ascii().to_string()
        );
        self
    }

    /// Commit HEAD's tree with `tests` replaced by a directory holding exactly `entries`
    /// (`mode`, `object`, file name inside `tests/`). The tree is built with `mktree`, which accepts names
    /// that Git for Windows refuses to stage, such as names containing newlines, exactly as a commit made on
    /// another platform could contain them. The index and working tree are left untouched.
    pub fn commit_tests_tree(&mut self, entries: &[(&str, &str, &[u8])], message: &str) -> String {
        let mut tests = Vec::new();
        for (mode, object, name) in entries {
            let kind = if *mode == "160000" { "commit" } else { "blob" };
            tests.extend_from_slice(format!("{mode} {kind} {object}\t").as_bytes());
            tests.extend_from_slice(name);
            tests.push(0);
        }
        let tests_tree = String::from_utf8(self.git_with_stdin(&["mktree", "-z"], &tests))
            .expect("UTF-8 tree id");

        let mut root: Vec<u8> = self
            .git_with_stdin(&["ls-tree", "-z", "HEAD"], b"")
            .split(|&b| b == 0)
            .filter(|r| !r.is_empty() && !r.ends_with(b"\ttests"))
            .flat_map(|r| r.iter().copied().chain([0]))
            .collect();
        root.extend_from_slice(format!("040000 tree {}\ttests\0", tests_tree.trim()).as_bytes());
        let root_tree = String::from_utf8(self.git_with_stdin(&["mktree", "-z"], &root))
            .expect("UTF-8 tree id");

        let date = self.next_date();
        let out = self
            .command(&["commit-tree", root_tree.trim(), "-p", "HEAD", "-m", message])
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .output()
            .expect("run git commit-tree");
        assert!(out.status.success(), "git commit-tree failed");
        let commit = String::from_utf8(out.stdout)
            .expect("UTF-8 commit id")
            .trim()
            .to_owned();
        self.git(&["update-ref", "HEAD", &commit]);
        commit
    }

    fn next_date(&mut self) -> String {
        let date = format!("@{} +0000", EPOCH + 60 * self.commits);
        self.commits += 1;
        date
    }

    fn git_with_stdin(&self, args: &[&str], input: &[u8]) -> Vec<u8> {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run git");
        // Inputs are tiny, so writing all of stdin before reading output cannot fill a pipe.
        std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), input)
            .expect("write git stdin");
        let out = child.wait_with_output().expect("wait for git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    /// Commit the index as it is; returns the new commit id.
    pub fn commit_index(&mut self, message: &str) -> String {
        let date = self.next_date();
        let out = self
            .command(&[
                "commit",
                "--quiet",
                "--no-verify",
                "--allow-empty",
                "-m",
                message,
            ])
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .output()
            .expect("run git commit");
        assert!(
            out.status.success(),
            "git commit failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        self.git(&["rev-parse", "HEAD"]).trim().to_owned()
    }

    /// Run isolated git in the fixture repository and return stdout; panics on failure.
    pub fn git(&self, args: &[&str]) -> String {
        let out = self.command(args).output().expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("git output is UTF-8")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new("git");
        for var in INHERITED_GIT_ENV {
            cmd.env_remove(var);
        }
        cmd.arg("-C")
            .arg(&self.repo)
            .args(["-c", "core.autocrlf=false", "-c", "core.fsmonitor=false"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &self.global_config)
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("home"))
            .env("GIT_AUTHOR_NAME", "ProveFix Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@provefix.invalid")
            .env("GIT_COMMITTER_NAME", "ProveFix Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@provefix.invalid")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null());
        cmd
    }
}

impl Drop for FixtureRepo {
    fn drop(&mut self) {
        // Best effort: a leftover temp directory must not turn a passing test into a failure.
        let _ = fs::remove_dir_all(&self.root);
    }
}
