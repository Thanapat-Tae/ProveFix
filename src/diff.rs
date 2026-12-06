//! Identify what changed between a baseline commit and a candidate commit.
//!
//! All information comes from git plumbing (`rev-parse`, `diff-tree`, `ls-tree`) run against committed trees,
//! so the result never depends on the user's working tree, index, or porcelain configuration such as rename
//! detection or external diff drivers.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Directory whose contents are the regression-test inventory.
pub const TESTS_DIR: &str = "tests";

/// Environment variables that would redirect git away from the repository named on the command line,
/// for example when ProveFix is started from inside a git hook.
const GIT_REDIRECT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
];

/// A full commit object id, as resolved by git.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommitId(String);

impl CommitId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// An id that git never resolved, for unit tests of code that only carries commit ids around.
    #[cfg(test)]
    pub(crate) fn unchecked(id: &str) -> Self {
        Self(id.to_owned())
    }
}

impl fmt::Display for CommitId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeStatus {
    Added,
    Modified,
    Deleted,
    /// The path changed object type, e.g. regular file to symlink or submodule.
    TypeChanged,
}

/// What role a changed path plays for verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    /// Anything under `tests/`: test targets and the support files they read.
    Test,
    /// Library or binary code under `src/`.
    Source,
    /// Files that change how the crate is built or which toolchain builds it.
    BuildConfig,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Repository-relative path with `/` separators, exactly as stored by git.
    pub path: String,
    pub status: ChangeStatus,
    pub kind: PathKind,
}

/// One entry of a committed tree: its git mode (e.g. `100644`, `100755`, `120000`, `160000`) and object id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: String,
    pub object: String,
}

/// Path → entry for every non-tree object under a directory of a commit, ordered by path.
pub type Inventory = BTreeMap<String, TreeEntry>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffSummary {
    pub base: CommitId,
    pub candidate: CommitId,
    /// Changed paths in git's path order. Renames are reported as a deletion plus an addition.
    pub changes: Vec<Change>,
}

impl DiffSummary {
    pub fn of_kind(&self, kind: PathKind) -> impl Iterator<Item = &Change> {
        self.changes.iter().filter(move |c| c.kind == kind)
    }
}

#[derive(Debug)]
pub enum Error {
    /// `git` could not be started.
    Spawn(std::io::Error),
    /// The revision string is empty or contains characters git cannot accept on a command line.
    InvalidRevision(String),
    /// The revision does not name a commit in the repository.
    UnknownRevision(String),
    /// git ran and reported failure.
    Git {
        command: String,
        code: Option<i32>,
        stderr: String,
    },
    /// A path is not valid UTF-8. Carries the exact bytes git reported; paths are never converted lossily.
    NonUtf8Path(Vec<u8>),
    /// git produced output this module does not understand.
    Parse(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Spawn(e) => write!(f, "could not run git: {e}"),
            Error::InvalidRevision(r) => write!(f, "invalid revision {r:?}"),
            Error::UnknownRevision(r) => write!(f, "revision {r:?} does not name a commit"),
            Error::Git {
                command,
                code,
                stderr,
            } => {
                let code = code.map_or_else(|| "signal".to_owned(), |c| c.to_string());
                write!(f, "`{command}` failed (exit {code}): {}", stderr.trim())
            }
            Error::NonUtf8Path(raw) => {
                write!(f, "path is not UTF-8: \"{}\"", raw.escape_ascii())
            }
            Error::Parse(msg) => write!(f, "unexpected git output: {msg}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Spawn(e) => Some(e),
            _ => None,
        }
    }
}

/// Resolve both revisions and list the paths that differ between them.
pub fn summarize(repo: &Path, base: &str, candidate: &str) -> Result<DiffSummary, Error> {
    let base = resolve_commit(repo, base)?;
    let candidate = resolve_commit(repo, candidate)?;
    let changes = changes(repo, &base, &candidate)?;
    Ok(DiffSummary {
        base,
        candidate,
        changes,
    })
}

/// Resolve `rev` to a full commit id. Trees, blobs and tags of non-commits are rejected.
pub fn resolve_commit(repo: &Path, rev: &str) -> Result<CommitId, Error> {
    if rev.is_empty() || rev.contains(['\0', '\n', '\r']) {
        return Err(Error::InvalidRevision(rev.to_owned()));
    }
    let spec = format!("{rev}^{{commit}}");
    // `--end-of-options` stops a revision such as `--output=x` from being read as an option.
    let args = [
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        &spec,
    ];
    let out = run_git(repo, &args)?;
    match out.status.code() {
        Some(0) => {}
        // `--verify` exits 1 when the revision does not resolve or does not peel to a commit;
        // other failures, such as "not a git repository", exit 128.
        Some(1) => return Err(Error::UnknownRevision(rev.to_owned())),
        _ => return Err(git_failure(&args, &out)),
    }
    let id = String::from_utf8(out.stdout)
        .map_err(|_| Error::Parse("non-UTF-8 commit id".to_owned()))?
        .trim()
        .to_owned();
    if !is_object_id(&id) {
        return Err(Error::Parse(format!("not an object id: {id:?}")));
    }
    Ok(CommitId(id))
}

/// Paths that differ between two commits, classified by [`classify`].
pub fn changes(repo: &Path, base: &CommitId, candidate: &CommitId) -> Result<Vec<Change>, Error> {
    let args = [
        "diff-tree",
        "-r",
        "-z",
        "--no-renames",
        base.as_str(),
        candidate.as_str(),
        "--",
    ];
    parse_diff_tree(&git_stdout(repo, &args)?)
}

/// Every non-tree entry under the commit's `tests/` directory.
///
/// The directory is matched case-insensitively: on case-insensitive file systems Cargo discovers
/// `Tests/` as the test directory, so it must not escape the inventory.
pub fn test_inventory(repo: &Path, commit: &CommitId) -> Result<Inventory, Error> {
    // `ls-tree` does not support `icase` pathspec magic, so find every case variant of `tests`
    // among the root entries first, then list each one literally.
    let root = parse_ls_tree(&git_stdout(
        repo,
        &["ls-tree", "-z", "--full-tree", commit.as_str()],
    )?)?;
    let mut inventory = Inventory::new();
    for name in root.keys().filter(|n| n.eq_ignore_ascii_case(TESTS_DIR)) {
        let pathspec = format!(":(top,literal){name}");
        let args = [
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            commit.as_str(),
            "--",
            &pathspec,
        ];
        inventory.extend(parse_ls_tree(&git_stdout(repo, &args)?)?);
    }
    Ok(inventory)
}

/// Classify a repository-relative path. Directory and file names are compared ASCII-case-insensitively
/// because Windows file systems, and therefore Cargo on Windows, treat them that way.
pub fn classify(path: &str) -> PathKind {
    let parts: Vec<&str> = path.split('/').collect();
    let file = parts[parts.len() - 1];
    let parent = parts.len().checked_sub(2).map(|i| parts[i]);
    let top_level = parts.len() == 1;
    let is = |a: &str, b: &str| a.eq_ignore_ascii_case(b);

    let build_config = is(file, "Cargo.toml")
        || is(file, "Cargo.lock")
        || (parent.is_some_and(|p| is(p, ".cargo"))
            && (is(file, "config") || is(file, "config.toml")))
        || (top_level
            && (is(file, "build.rs")
                || is(file, "rust-toolchain")
                || is(file, "rust-toolchain.toml")));

    // A top-level `tests` or `src` entry itself (e.g. a symlink or submodule replacing the directory)
    // belongs to the same kind as the directory's contents.
    if build_config {
        PathKind::BuildConfig
    } else if is(parts[0], TESTS_DIR) {
        PathKind::Test
    } else if is(parts[0], "src") {
        PathKind::Source
    } else {
        PathKind::Other
    }
}

fn parse_diff_tree(out: &[u8]) -> Result<Vec<Change>, Error> {
    let mut fields = nul_fields(out);
    let mut changes = Vec::new();
    while let Some(header) = fields.next() {
        // Raw format with -z: ":<old mode> <new mode> <old id> <new id> <status>\0<path>\0".
        let header = utf8(header, "diff-tree header")?;
        let status = header
            .strip_prefix(':')
            .and_then(|h| h.split(' ').nth(4))
            .ok_or_else(|| Error::Parse(format!("diff-tree header {header:?}")))?;
        let status = match status {
            "A" => ChangeStatus::Added,
            "M" => ChangeStatus::Modified,
            "D" => ChangeStatus::Deleted,
            "T" => ChangeStatus::TypeChanged,
            other => return Err(Error::Parse(format!("diff-tree status {other:?}"))),
        };
        let path = fields
            .next()
            .ok_or_else(|| Error::Parse("diff-tree record without a path".to_owned()))?;
        let path = checked_path(path)?;
        changes.push(Change {
            kind: classify(&path),
            path,
            status,
        });
    }
    Ok(changes)
}

fn parse_ls_tree(out: &[u8]) -> Result<Inventory, Error> {
    let mut inventory = Inventory::new();
    for record in nul_fields(out) {
        // "<mode> SP <type> SP <object> TAB <path>"
        let tab = record
            .iter()
            .position(|&b| b == b'\t')
            .ok_or_else(|| Error::Parse("ls-tree record without a tab".to_owned()))?;
        let meta = utf8(&record[..tab], "ls-tree metadata")?;
        let path = checked_path(&record[tab + 1..])?;
        let mut parts = meta.split(' ');
        let (Some(mode), Some(_kind), Some(object), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(Error::Parse(format!("ls-tree metadata {meta:?}")));
        };
        if !is_object_id(object) {
            return Err(Error::Parse(format!("ls-tree object id {object:?}")));
        }
        let entry = TreeEntry {
            mode: mode.to_owned(),
            object: object.to_owned(),
        };
        if inventory.insert(path.clone(), entry).is_some() {
            return Err(Error::Parse(format!("duplicate ls-tree path {path:?}")));
        }
    }
    Ok(inventory)
}

/// NUL-terminated fields; the terminator after the last field does not produce an empty field.
fn nul_fields(out: &[u8]) -> impl Iterator<Item = &[u8]> {
    out.strip_suffix(b"\0")
        .unwrap_or(out)
        .split(|&b| b == 0)
        .filter(|_| !out.is_empty())
}

fn checked_path(raw: &[u8]) -> Result<String, Error> {
    let path = std::str::from_utf8(raw).map_err(|_| Error::NonUtf8Path(raw.to_vec()))?;
    if path.is_empty() {
        return Err(Error::Parse("empty path".to_owned()));
    }
    Ok(path.to_owned())
}

fn utf8<'a>(raw: &'a [u8], what: &str) -> Result<&'a str, Error> {
    std::str::from_utf8(raw).map_err(|_| Error::Parse(format!("non-UTF-8 {what}")))
}

/// SHA-1 (40) or SHA-256 (64) lowercase hex object id.
fn is_object_id(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `git -C <repo>` with variables that could redirect it to another repository removed and prompts disabled.
pub(crate) fn git_command(repo: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo);
    for var in GIT_REDIRECT_ENV {
        cmd.env_remove(var);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null());
    cmd
}

fn run_git(repo: &Path, args: &[&str]) -> Result<Output, Error> {
    // `output()` drains stdout and stderr concurrently, so a chatty git cannot deadlock on a full pipe.
    git_command(repo).args(args).output().map_err(Error::Spawn)
}

pub(crate) fn git_stdout(repo: &Path, args: &[&str]) -> Result<Vec<u8>, Error> {
    let out = run_git(repo, args)?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(git_failure(args, &out))
    }
}

pub(crate) fn git_failure(args: &[&str], out: &Output) -> Error {
    Error::Git {
        command: format!("git {}", args.join(" ")),
        code: out.status.code(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OID_A: &str = "1111111111111111111111111111111111111111";
    const OID_B: &str = "2222222222222222222222222222222222222222";

    #[test]
    fn classifies_paths() {
        let cases = [
            ("tests/regression.rs", PathKind::Test),
            ("tests/common/mod.rs", PathKind::Test),
            ("tests/data/input.txt", PathKind::Test),
            ("Tests/regression.rs", PathKind::Test),
            ("src/lib.rs", PathKind::Source),
            ("src/bin/tool.rs", PathKind::Source),
            ("Cargo.toml", PathKind::BuildConfig),
            ("cargo.toml", PathKind::BuildConfig),
            ("Cargo.lock", PathKind::BuildConfig),
            ("tests/Cargo.toml", PathKind::BuildConfig),
            ("build.rs", PathKind::BuildConfig),
            ("rust-toolchain", PathKind::BuildConfig),
            ("rust-toolchain.toml", PathKind::BuildConfig),
            (".cargo/config.toml", PathKind::BuildConfig),
            (".cargo/config", PathKind::BuildConfig),
            ("sub/.cargo/config.toml", PathKind::BuildConfig),
            ("src/build.rs", PathKind::Source),
            ("tests/build.rs", PathKind::Test),
            ("tests", PathKind::Test),
            ("TESTS", PathKind::Test),
            ("src", PathKind::Source),
            ("README.md", PathKind::Other),
            ("benches/bench.rs", PathKind::Other),
            ("testsuite/a.rs", PathKind::Other),
        ];
        for (path, kind) in cases {
            assert_eq!(classify(path), kind, "{path}");
        }
    }

    #[test]
    fn parses_diff_tree_records() {
        let out = format!(
            ":100644 100644 {OID_A} {OID_B} M\0src/lib.rs\0\
             :000000 100644 {z} {OID_B} A\0tests/a b.rs\0\
             :100644 000000 {OID_A} {z} D\0tests/old.rs\0\
             :100644 120000 {OID_A} {OID_B} T\0tests/link\0",
            z = "0".repeat(40)
        );
        let changes = parse_diff_tree(out.as_bytes()).unwrap();
        let got: Vec<_> = changes
            .iter()
            .map(|c| (c.path.as_str(), c.status, c.kind))
            .collect();
        assert_eq!(
            got,
            [
                ("src/lib.rs", ChangeStatus::Modified, PathKind::Source),
                ("tests/a b.rs", ChangeStatus::Added, PathKind::Test),
                ("tests/old.rs", ChangeStatus::Deleted, PathKind::Test),
                ("tests/link", ChangeStatus::TypeChanged, PathKind::Test),
            ]
        );
    }

    #[test]
    fn empty_diff_tree_is_no_changes() {
        assert!(parse_diff_tree(b"").unwrap().is_empty());
    }

    #[test]
    fn rejects_malformed_diff_tree() {
        let rename = format!(":100644 100644 {OID_A} {OID_B} R100\0a\0b\0");
        let truncated = format!(":100644 100644 {OID_A} {OID_B} M\0");
        for bad in [
            rename.as_bytes(),
            truncated.as_bytes(),
            b"garbage\0path\0".as_slice(),
        ] {
            assert!(
                matches!(parse_diff_tree(bad), Err(Error::Parse(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn non_utf8_paths_keep_their_exact_bytes() {
        let mut diff = format!(":100644 100644 {OID_A} {OID_B} M\0").into_bytes();
        diff.extend_from_slice(b"tests/\xff\xfe.rs\0");
        match parse_diff_tree(&diff) {
            Err(Error::NonUtf8Path(raw)) => assert_eq!(raw, b"tests/\xff\xfe.rs"),
            other => panic!("{other:?}"),
        }

        let mut tree = format!("100644 blob {OID_A}\t").into_bytes();
        tree.extend_from_slice(b"tests/caf\xe9.rs\0");
        match parse_ls_tree(&tree) {
            Err(Error::NonUtf8Path(raw)) => assert_eq!(raw, b"tests/caf\xe9.rs"),
            other => panic!("{other:?}"),
        }
        let shown = Error::NonUtf8Path(b"tests/caf\xe9.rs".to_vec()).to_string();
        assert_eq!(shown, r#"path is not UTF-8: "tests/caf\xe9.rs""#);
    }

    #[test]
    fn parses_ls_tree_records() {
        let out = format!(
            "100644 blob {OID_A}\ttests/a\tb.rs\0\
             100755 blob {OID_B}\ttests/run.sh\0\
             160000 commit {OID_A}\ttests/vendor\0"
        );
        let inv = parse_ls_tree(out.as_bytes()).unwrap();
        assert_eq!(inv.len(), 3);
        assert_eq!(inv["tests/a\tb.rs"].object, OID_A);
        assert_eq!(inv["tests/run.sh"].mode, "100755");
        assert_eq!(inv["tests/vendor"].mode, "160000");
    }

    #[test]
    fn rejects_malformed_ls_tree() {
        let dup = format!("100644 blob {OID_A}\ttests/a.rs\0100644 blob {OID_B}\ttests/a.rs\0");
        let bad_oid = "100644 blob xyz\ttests/a.rs\0".to_owned();
        let no_tab = format!("100644 blob {OID_A} tests/a.rs\0");
        for bad in [dup, bad_oid, no_tab] {
            assert!(
                matches!(parse_ls_tree(bad.as_bytes()), Err(Error::Parse(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn recognises_object_ids() {
        assert!(is_object_id(OID_A));
        assert!(is_object_id(&"a".repeat(64)));
        assert!(!is_object_id(&"A".repeat(40)));
        assert!(!is_object_id("abc"));
    }

    #[test]
    fn rejects_unusable_revisions_without_running_git() {
        let nowhere = Path::new("this-directory-does-not-exist");
        for rev in ["", "main\nHEAD", "a\0b"] {
            assert!(
                matches!(resolve_commit(nowhere, rev), Err(Error::InvalidRevision(_))),
                "{rev:?}"
            );
        }
    }
}
