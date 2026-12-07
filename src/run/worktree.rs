//! Temporary worktrees owned by one ProveFix run, and their removal.
//!
//! Everything a run creates lives under one run-unique root inside a private base directory (`private_base`).
//! Cleanup removes only the worktrees this run recorded, one by one; it never runs a global
//! `git worktree prune` and never touches other worktrees of the repository. Worktrees are not a security
//! sandbox.
//!
//! The run root is also the working directory of `cargo`, `rustc` and `rustup`, which read configuration
//! (`.cargo/config.toml`, `rust-toolchain.toml`) from their working directory and every directory above it. So
//! on Unix the base must be private and every directory above it must be writable only by its owner, who must be
//! the user or root; anything else is refused, never repaired.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::Error;
use super::process::{self, Cancel, Exit};
use crate::diff::{self, CommitId};

/// The most output kept from `git worktree add`, for error messages.
const GIT_OUTPUT_LIMIT: usize = 64 * 1024;

/// Pauses between removal attempts. On Windows a process that was just killed can keep files locked briefly.
const RETRY_PAUSES: [Duration; 4] = [
    Duration::from_millis(100),
    Duration::from_millis(300),
    Duration::from_secs(1),
    Duration::from_secs(2),
];

/// What cleanup could not remove, with the command that removes it by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leftover {
    pub path: PathBuf,
    pub error: String,
    pub remedy: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupReport {
    /// The run-unique directory that held this run's worktrees and build output.
    pub run_root: PathBuf,
    /// Empty when everything was removed.
    pub leftovers: Vec<Leftover>,
    /// The worktrees and the run root were kept on request (`leftovers` lists them); nothing was removed.
    pub retained: bool,
}

pub(crate) struct Workspace {
    repo: PathBuf,
    root: PathBuf,
    hooks: String,
    worktrees: Vec<PathBuf>,
    cleaned: bool,
}

impl Workspace {
    /// Create a new, empty run root in the private base. Creation fails if the directory exists, so the root is
    /// never shared.
    pub(crate) fn create(repo: &Path) -> io::Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let parent = private_base()?;
        let root = loop {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos());
            let name = format!(
                "{}-{nanos:08x}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            match create_private_dir(&parent.join(&name)) {
                Ok(()) => break parent.join(name),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        // An empty hooks directory: checkout must not run the repository's hooks, such as post-checkout.
        let hooks_dir = root.join("no-hooks");
        let Some(hooks) = hooks_dir.to_str().map(str::to_owned) else {
            let _ = fs::remove_dir(&root);
            return Err(io::Error::other(
                "the temporary directory path is not valid Unicode",
            ));
        };
        // Constructed first so that a failure below still removes the root on drop.
        let workspace = Self {
            repo: repo.to_owned(),
            root,
            hooks,
            worktrees: Vec::new(),
            cleaned: false,
        };
        fs::create_dir(&hooks_dir)?;
        Ok(workspace)
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Check out `commit` as a detached, locked worktree at `<root>/<name>`, without running hooks. Checkout
    /// can run repository-configured programs (filters), so git runs as a process tree that `timeout` and
    /// `cancel` end.
    pub(crate) fn add(
        &mut self,
        name: &str,
        commit: &CommitId,
        timeout: Duration,
        cancel: Cancel,
    ) -> Result<PathBuf, Error> {
        let path = self.root.join(name);
        let reason = self.lock_reason();
        let hooks = format!("core.hooksPath={}", self.hooks);
        let config = [
            "-c",
            &hooks,
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.longpaths=true",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "submodule.recurse=false",
        ];
        let args = ["worktree", "add", "--detach", "--lock", "--reason", &reason];
        let mut cmd = diff::git_command(&self.repo);
        cmd.args(config).args(args).arg(&path).arg(commit.as_str());
        // Recorded first: a checkout that is killed or fails can leave a partial worktree, registered or not;
        // cleanup finds out which.
        self.worktrees.push(path.clone());
        let context = || format!("cannot check out the {name} worktree");
        let out = process::run(&mut cmd, timeout, GIT_OUTPUT_LIMIT, cancel).map_err(|source| {
            if process::is_cancelled(&source) {
                Error::Interrupted
            } else {
                Error::Io {
                    context: context(),
                    source,
                }
            }
        })?;
        match out.exit {
            Exit::Code(0) => Ok(path),
            Exit::TimedOut => Err(Error::Io {
                context: context(),
                source: io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("`git worktree add` did not finish within {timeout:?}"),
                ),
            }),
            exit => Err(Error::Diff(diff::Error::Git {
                command: format!("git {}", args.join(" ")),
                code: match exit {
                    Exit::Code(code) => Some(code),
                    _ => None,
                },
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            })),
        }
    }

    /// Remove this run's worktrees, then the run root. The root is kept if a worktree could not be removed,
    /// so git's record of that worktree still points at an existing directory.
    pub(crate) fn cleanup(&mut self) -> CleanupReport {
        self.cleaned = true;
        let mut leftovers = Vec::new();
        let mut cut_short = false;
        for path in std::mem::take(&mut self.worktrees).into_iter().rev() {
            if self.git_remove(&path).is_ok() {
                continue;
            }
            // A complete `.git` file: a registered worktree whose files a killed process may still hold briefly.
            let linked =
                fs::read_to_string(path.join(".git")).is_ok_and(|t| t.starts_with("gitdir:"));
            cut_short |= !linked;
            if linked && retry(|| self.git_remove(&path)).is_ok() {
                continue;
            }
            // Otherwise the checkout was stopped before it finished registering, or git still refuses. Its record
            // (if any) is removed below; its files go with the run root.
        }
        if let Err(e) = self.remove_records(cut_short, &mut leftovers) {
            leftovers.push(Leftover {
                path: self.repo.clone(),
                error: format!("cannot read git's worktree records: {e}"),
                remedy: format!(
                    "check `git -C \"{}\" worktree list` for worktrees under \"{}\"",
                    self.repo.display(),
                    self.root.display()
                ),
            });
        }
        // Records that git did not finish do not point into the root, so they do not keep it.
        if leftovers.iter().all(|l| !l.path.starts_with(&self.root))
            && let Err(e) = retry(|| fs::remove_dir_all(&self.root))
            && self.root.exists()
        {
            leftovers.push(Leftover {
                path: self.root.clone(),
                error: e.to_string(),
                remedy: format!("delete the directory \"{}\"", self.root.display()),
            });
        }
        CleanupReport {
            run_root: self.root.clone(),
            leftovers,
            retained: false,
        }
    }

    fn git_remove(&self, path: &Path) -> io::Result<()> {
        let out = diff::git_command(&self.repo)
            .args(["worktree", "remove", "--force", "--force"])
            .arg(path)
            .output()?;
        if out.status.success() {
            Ok(())
        } else {
            Err(io::Error::other(
                String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            ))
        }
    }

    /// The `--reason` this run locks its worktrees with. Git writes it to the record's `locked` file right after
    /// creating the record, and it names this run's unique root, so no other run's record carries it.
    fn lock_reason(&self) -> String {
        format!(
            "provefix run {}",
            self.root.file_name().unwrap_or_default().to_string_lossy()
        )
    }

    /// Remove git's records (`<common git dir>/worktrees/<id>`) that `git worktree remove` left: those locked
    /// with this run's reason are this run's own. If a checkout was cut short, a record git had only begun
    /// (no `gitdir`, and a `locked` file missing or holding only the start of the reason) may be this run's or
    /// one another run is creating right now: it is reported, never removed.
    fn remove_records(&self, cut_short: bool, leftovers: &mut Vec<Leftover>) -> io::Result<()> {
        let common = diff::git_stdout(&self.repo, &["rev-parse", "--git-common-dir"])
            .map_err(io::Error::other)?;
        let common = String::from_utf8(common).map_err(io::Error::other)?;
        let records = self.repo.join(common.trim()).join("worktrees");
        let entries = match fs::read_dir(&records) {
            Ok(entries) => entries.collect::<io::Result<Vec<_>>>()?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let reason = self.lock_reason();
        for entry in entries {
            let record = entry.path();
            let locked = fs::read_to_string(record.join("locked")).ok();
            if locked.as_deref().map(str::trim) == Some(reason.as_str()) {
                if let Err(e) = fs::remove_dir_all(&record) {
                    leftovers.push(Leftover {
                        error: e.to_string(),
                        remedy: format!("delete the directory \"{}\"", record.display()),
                        path: record,
                    });
                }
            } else if cut_short
                && !record.join("gitdir").exists()
                && locked.is_none_or(|l| reason.starts_with(l.trim_end()))
            {
                leftovers.push(Leftover {
                    error:
                        "git was stopped while recording a worktree; this record may be this run's"
                            .to_owned(),
                    remedy: format!(
                        "delete the directory \"{}\" unless another ProveFix run is in progress",
                        record.display()
                    ),
                    path: record,
                });
            }
        }
        // Git removes the `worktrees` directory once it is empty; so does this, and only then.
        let _ = fs::remove_dir(&records);
        Ok(())
    }

    /// Keep this run's worktrees and root for inspection, and say how to remove them later.
    pub(crate) fn retain(&mut self) -> CleanupReport {
        self.cleaned = true;
        let mut leftovers: Vec<Leftover> = self
            .worktrees
            .drain(..)
            .map(|path| Leftover {
                remedy: format!(
                    "git -C \"{}\" worktree remove --force --force \"{}\"",
                    self.repo.display(),
                    path.display()
                ),
                path,
                error: "kept on request".to_owned(),
            })
            .collect();
        leftovers.push(Leftover {
            path: self.root.clone(),
            error: "kept on request".to_owned(),
            remedy: format!(
                "delete the directory \"{}\" after removing the worktrees",
                self.root.display()
            ),
        });
        CleanupReport {
            run_root: self.root.clone(),
            leftovers,
            retained: true,
        }
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        if self.cleaned {
            return;
        }
        // Reached when a run stops early with an error; the report has nowhere else to go.
        for leftover in self.cleanup().leftovers {
            eprintln!(
                "{}",
                crate::printable(&format!(
                    "provefix: could not remove {}: {}\n  remove it with: {}",
                    leftover.path.display(),
                    leftover.error,
                    leftover.remedy
                ))
            );
        }
    }
}

/// The base directory's name. The 0.1.0 base (`<temp>/provefix`) was created without the checks below and is
/// never reused.
const BASE_NAME: &str = "provefix-runs";

/// What the Unix directory checks need, read with `symlink_metadata` so that a link is never followed.
#[cfg(any(unix, test))]
#[derive(Debug, Clone, Copy)]
struct DirFacts {
    is_dir: bool,
    is_symlink: bool,
    uid: u32,
    mode: u32,
}

#[cfg(any(unix, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Need {
    /// A directory at or above the base's parent: writable only by its owner, who is the user or root. A sticky
    /// world-writable directory such as `/tmp` fails, since anyone can still create a configuration file in it.
    TrustedAncestor,
    /// The base or a run root: the user's own, with no access for group or others.
    Private,
}

/// Whether a directory meets `need`, for the user `euid`. Never changes anything: an unsafe directory is refused.
#[cfg(any(unix, test))]
fn check_dir(facts: DirFacts, euid: u32, need: Need) -> Result<(), String> {
    if facts.is_symlink {
        return Err("is a symbolic link".to_owned());
    }
    if !facts.is_dir {
        return Err("is not a directory".to_owned());
    }
    let (owner_ok, owner, forbidden, access) = match need {
        Need::TrustedAncestor => (
            facts.uid == euid || facts.uid == 0,
            "you or root",
            0o022,
            "writable by group or others",
        ),
        Need::Private => (
            facts.uid == euid,
            "you",
            0o077,
            "accessible to group or others",
        ),
    };
    if !owner_ok {
        return Err(format!("is owned by uid {}, not by {owner}", facts.uid));
    }
    if facts.mode & forbidden != 0 {
        return Err(format!("is {access} (mode {:o})", facts.mode & 0o7777));
    }
    Ok(())
}

/// Private directories on Unix: created with mode 0700, owner and mode checked, never repaired.
#[cfg(unix)]
mod private_dir {
    use std::fs::{self, DirBuilder};
    use std::io;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::path::{Path, PathBuf};

    use super::{BASE_NAME, DirFacts, Need, check_dir};

    unsafe extern "C" {
        fn geteuid() -> u32;
    }

    pub(super) fn euid() -> u32 {
        // SAFETY: `geteuid` has no preconditions and always succeeds.
        unsafe { geteuid() }
    }

    fn require(path: &Path, euid: u32, need: Need) -> io::Result<()> {
        let meta = fs::symlink_metadata(path)?;
        let facts = DirFacts {
            is_dir: meta.file_type().is_dir(),
            is_symlink: meta.file_type().is_symlink(),
            uid: meta.uid(),
            mode: meta.mode(),
        };
        check_dir(facts, euid, need).map_err(|why| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("\"{}\" {why}", path.display()),
            )
        })
    }

    /// Create `path` exclusively (it must not exist) with mode 0700, and confirm the result is private.
    pub(super) fn create_private_dir(path: &Path) -> io::Result<()> {
        DirBuilder::new().mode(0o700).create(path)?;
        require(path, euid(), Need::Private)
    }

    /// `dir`, canonicalized, if it and every directory above it are trusted. Directories that only the user or
    /// root can change cannot be swapped after this check, so checking first and using later is safe.
    pub(super) fn trusted_dir(dir: &Path, euid: u32) -> io::Result<PathBuf> {
        let dir = fs::canonicalize(dir)?;
        for ancestor in dir.ancestors() {
            require(ancestor, euid, Need::TrustedAncestor)?;
        }
        Ok(dir)
    }

    /// The user's cache directory: `$XDG_CACHE_HOME` or `~/.cache`, or `~/Library/Caches` on macOS.
    fn cache_dir() -> Option<PathBuf> {
        let home = || {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|h| h.is_absolute())
        };
        if cfg!(target_os = "macos") {
            return home().map(|h| h.join("Library").join("Caches"));
        }
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| home().map(|h| h.join(".cache")))
    }

    /// The base in the temporary directory (`TMPDIR`) if that is trusted, otherwise in the user's cache
    /// directory, which is created (mode 0700) if missing.
    pub(super) fn private_base() -> io::Result<PathBuf> {
        let mut parents = vec![(std::env::temp_dir(), false)];
        parents.extend(cache_dir().map(|dir| (dir, true)));
        private_base_among(&parents, euid())
    }

    /// The base in the first trusted parent; the flag says whether a missing parent may be created. A parent that
    /// is not trusted is skipped. A base that exists but is not private is refused and left as it is, not skipped:
    /// in a trusted parent only the user or root can have made it.
    pub(super) fn private_base_among(
        parents: &[(PathBuf, bool)],
        euid: u32,
    ) -> io::Result<PathBuf> {
        let mut rejected = Vec::new();
        for (parent, create) in parents {
            if *create && !parent.exists() {
                // Mode 0700 for each directory created; the trust check below still decides.
                let _ = DirBuilder::new().recursive(true).mode(0o700).create(parent);
            }
            let parent = match trusted_dir(parent, euid) {
                Ok(parent) => parent,
                Err(e) => {
                    rejected.push(format!("{}: {e}", parent.display()));
                    continue;
                }
            };
            let base = parent.join(BASE_NAME);
            match DirBuilder::new().mode(0o700).create(&base) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            require(&base, euid, Need::Private).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("{e}; it was left unchanged: remove it or make it private (mode 0700)"),
                )
            })?;
            return Ok(base);
        }
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "no private directory for temporary worktrees ({}); set TMPDIR to a directory that only you \
                 can write to",
                rejected.join("; ")
            ),
        ))
    }
}

/// Run directories on Windows: under `%TEMP%`, which is per-user by default. Links and junctions on the path are
/// refused. Access control lists are not checked or set: the directories inherit `%TEMP%`'s.
#[cfg(windows)]
mod private_dir {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    use super::BASE_NAME;

    /// Refuse `path` unless it is a directory reached without a symbolic link or junction (std reports both as
    /// symbolic links).
    fn require_plain_dir(path: &Path) -> io::Result<()> {
        let meta = fs::symlink_metadata(path)?;
        let why = if meta.file_type().is_symlink() {
            "is a symbolic link or junction"
        } else if !meta.is_dir() {
            "is not a directory"
        } else {
            return Ok(());
        };
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("\"{}\" {why}", path.display()),
        ))
    }

    pub(super) fn create_private_dir(path: &Path) -> io::Result<()> {
        fs::create_dir(path)?;
        require_plain_dir(path)
    }

    pub(super) fn private_base() -> io::Result<PathBuf> {
        base_in(&std::env::temp_dir())
    }

    /// The base in `parent`, refusing links or junctions on the way to it and at it.
    pub(super) fn base_in(parent: &Path) -> io::Result<PathBuf> {
        for dir in parent.ancestors().filter(|d| !d.as_os_str().is_empty()) {
            require_plain_dir(dir)?;
        }
        let base = parent.join(BASE_NAME);
        match fs::create_dir(&base) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        require_plain_dir(&base)?;
        Ok(base)
    }
}

use private_dir::{create_private_dir, private_base};

fn retry(mut attempt: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let mut result = attempt();
    for pause in RETRY_PAUSES {
        if result.is_ok() {
            break;
        }
        thread::sleep(pause);
        result = attempt();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh repository in a unique temporary directory.
    fn repo(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("provefix-worktree-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let out = diff::git_command(&dir)
            .args(["init", "--quiet", "--template="])
            .output()
            .unwrap();
        assert!(out.status.success());
        dir
    }

    /// A record as git leaves it when stopped while registering a worktree at `<root>/baseline`.
    fn stopped_record(repo: &Path, locked: Option<&str>) -> PathBuf {
        let record = repo.join(".git").join("worktrees").join("baseline");
        fs::create_dir_all(&record).unwrap();
        if let Some(locked) = locked {
            fs::write(record.join("locked"), locked).unwrap();
        }
        record
    }

    #[test]
    fn cleanup_removes_this_runs_unfinished_record() {
        let repo = repo("own");
        let mut workspace = Workspace::create(&repo).unwrap();
        let record = stopped_record(&repo, Some(&format!("{}\n", workspace.lock_reason())));
        workspace.worktrees.push(workspace.root.join("baseline"));
        let report = workspace.cleanup();
        assert!(report.leftovers.is_empty(), "{report:?}");
        assert!(!record.exists());
        assert!(!repo.join(".git").join("worktrees").exists());
        assert!(!report.run_root.exists());
        fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn cleanup_reports_a_record_it_cannot_attribute() {
        // Stopped before the lock reason was written: it could be another run's record in the making.
        for locked in [None, Some(""), Some("provefix ru")] {
            let repo = repo("unattributed");
            let mut workspace = Workspace::create(&repo).unwrap();
            let record = stopped_record(&repo, locked);
            workspace.worktrees.push(workspace.root.join("baseline"));
            let report = workspace.cleanup();
            assert_eq!(report.leftovers.len(), 1, "{locked:?} {report:?}");
            assert_eq!(report.leftovers[0].path, record);
            assert!(record.exists(), "never removed");
            // The record does not point into the run root, so the root is removed.
            assert!(!report.run_root.exists());
            fs::remove_dir_all(&repo).unwrap();
        }
    }

    /// A new directory for one test inside the private base, which is itself trusted.
    fn scratch(name: &str) -> PathBuf {
        let dir = private_base()
            .unwrap()
            .join(format!("test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        create_private_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn check_dir_accepts_only_safe_directories() {
        const ME: u32 = 1000;
        let dir = |uid: u32, mode: u32| DirFacts {
            is_dir: true,
            is_symlink: false,
            uid,
            mode: 0o40000 | mode,
        };
        let link = DirFacts {
            is_symlink: true,
            ..dir(ME, 0o700)
        };
        let file = DirFacts {
            is_dir: false,
            ..dir(ME, 0o600)
        };
        use Need::{Private, TrustedAncestor};
        let cases = [
            (dir(ME, 0o700), Private, true),
            (dir(ME, 0o750), Private, false),
            (dir(ME, 0o701), Private, false),
            (dir(0, 0o700), Private, false),
            (dir(1001, 0o700), Private, false),
            (link, Private, false),
            (file, Private, false),
            (dir(0, 0o755), TrustedAncestor, true),
            (dir(ME, 0o755), TrustedAncestor, true),
            (dir(ME, 0o700), TrustedAncestor, true),
            (dir(1001, 0o755), TrustedAncestor, false),
            (dir(0, 0o1777), TrustedAncestor, false),
            (dir(0, 0o775), TrustedAncestor, false),
            (dir(ME, 0o757), TrustedAncestor, false),
            (link, TrustedAncestor, false),
            (file, TrustedAncestor, false),
        ];
        for (facts, need, ok) in cases {
            assert_eq!(check_dir(facts, ME, need).is_ok(), ok, "{facts:?} {need:?}");
        }
    }

    #[test]
    fn run_root_creation_is_exclusive() {
        let dir = scratch("exclusive");
        let root = dir.join("root");
        create_private_dir(&root).unwrap();
        let again = create_private_dir(&root).unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    mod unix {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

        use super::super::private_dir::{euid, private_base_among, trusted_dir};
        use super::*;

        fn mode(path: &Path) -> u32 {
            fs::symlink_metadata(path).unwrap().mode() & 0o7777
        }

        fn dir_with_mode(path: &Path, mode: u32) -> PathBuf {
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            path.to_owned()
        }

        #[test]
        fn run_root_and_base_are_private() {
            let repo = repo("private");
            let mut workspace = Workspace::create(&repo).unwrap();
            for dir in [
                workspace.root().to_owned(),
                workspace.root().parent().unwrap().to_owned(),
            ] {
                let meta = fs::symlink_metadata(&dir).unwrap();
                assert!(meta.is_dir() && !meta.file_type().is_symlink(), "{dir:?}");
                assert_eq!(meta.uid(), euid(), "{dir:?}");
                assert_eq!(mode(&dir), 0o700, "{dir:?}");
            }
            assert!(
                trusted_dir(workspace.root().parent().unwrap().parent().unwrap(), euid()).is_ok()
            );
            assert!(workspace.cleanup().leftovers.is_empty());
            fs::remove_dir_all(&repo).unwrap();
        }

        #[test]
        fn trusted_chain_rejects_shared_and_group_writable_directories() {
            let dir = scratch("chain");
            let sticky = dir_with_mode(&dir.join("sticky"), 0o1777);
            let group = dir_with_mode(&dir.join("group"), 0o775);
            let own = dir_with_mode(&dir.join("own"), 0o700);
            let below = dir_with_mode(&sticky.join("below"), 0o700);
            assert!(trusted_dir(&own, euid()).is_ok());
            for untrusted in [&sticky, &group, &below] {
                let e = trusted_dir(untrusted, euid()).unwrap_err();
                assert_eq!(
                    e.kind(),
                    io::ErrorKind::PermissionDenied,
                    "{untrusted:?}: {e}"
                );
            }
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn falls_back_from_an_untrusted_temporary_directory() {
            let dir = scratch("fallback");
            let shared = dir_with_mode(&dir.join("shared"), 0o1777);
            let tmp = dir_with_mode(&shared.join("tmp"), 0o700);
            let cache = dir.join("home").join(".cache");
            let base =
                private_base_among(&[(tmp.clone(), false), (cache.clone(), true)], euid()).unwrap();
            assert_eq!(base, fs::canonicalize(&cache).unwrap().join(BASE_NAME));
            assert_eq!(mode(&cache), 0o700, "created private");
            assert_eq!(mode(&base), 0o700);
            assert!(
                !tmp.join(BASE_NAME).exists(),
                "nothing created in the untrusted directory"
            );

            let e = private_base_among(&[(tmp, false)], euid()).unwrap_err();
            assert!(e.to_string().contains("set TMPDIR"), "{e}");
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn an_unsafe_existing_base_is_refused_and_left_unchanged() {
            let dir = scratch("unsafe-base");
            let fallback = dir_with_mode(&dir.join("fallback"), 0o700);

            let open = dir_with_mode(&dir.join("open"), 0o700);
            dir_with_mode(&open.join(BASE_NAME), 0o755);
            let e = private_base_among(&[(open.clone(), false), (fallback.clone(), false)], euid())
                .unwrap_err();
            assert!(e.to_string().contains("left unchanged"), "{e}");
            assert_eq!(
                mode(&open.join(BASE_NAME)),
                0o755,
                "permissions not repaired"
            );

            let linked = dir_with_mode(&dir.join("linked"), 0o700);
            let target = dir_with_mode(&dir.join("target"), 0o700);
            symlink(&target, linked.join(BASE_NAME)).unwrap();
            assert!(
                private_base_among(
                    &[(linked.clone(), false), (fallback.clone(), false)],
                    euid()
                )
                .is_err()
            );
            assert_eq!(
                fs::read_dir(&target).unwrap().count(),
                0,
                "link target untouched"
            );
            assert!(
                fs::symlink_metadata(linked.join(BASE_NAME))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );

            assert!(!fallback.join(BASE_NAME).exists(), "refused, not skipped");
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[cfg(windows)]
    mod windows {
        use super::super::private_dir::base_in;
        use super::*;

        /// A directory junction at `link` to `target`; creating one needs no administrator rights.
        fn junction(link: &Path, target: &Path) {
            let out = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        fn run_root_and_base_are_plain_directories() {
            let repo = repo("plain");
            let mut workspace = Workspace::create(&repo).unwrap();
            for dir in [workspace.root(), workspace.root().parent().unwrap()] {
                let meta = fs::symlink_metadata(dir).unwrap();
                assert!(meta.is_dir() && !meta.file_type().is_symlink(), "{dir:?}");
            }
            assert!(workspace.cleanup().leftovers.is_empty());
            fs::remove_dir_all(&repo).unwrap();
        }

        #[test]
        fn junctions_on_the_path_are_refused() {
            let dir = scratch("junction");
            let target = dir.join("target");
            fs::create_dir(&target).unwrap();

            // The base itself is a junction.
            let parent = dir.join("parent");
            fs::create_dir(&parent).unwrap();
            junction(&parent.join(BASE_NAME), &target);
            let e = base_in(&parent).unwrap_err();
            assert!(e.to_string().contains("junction"), "{e}");

            // A directory above the base is a junction.
            let linked = dir.join("linked");
            junction(&linked, &target);
            let e = base_in(&linked).unwrap_err();
            assert!(e.to_string().contains("junction"), "{e}");

            assert_eq!(
                fs::read_dir(&target).unwrap().count(),
                0,
                "junction target untouched"
            );
            // Junctions are removed as links: `remove_dir_all` does not descend into them.
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn cleanup_leaves_other_records_alone() {
        // Another run's complete record, and (no checkout of this run was cut short) an unfinished one.
        let repo = repo("other");
        let mut workspace = Workspace::create(&repo).unwrap();
        let other = stopped_record(&repo, Some("provefix run 1-2-3\n"));
        fs::write(other.join("gitdir"), "/elsewhere/baseline/.git\n").unwrap();
        let report = workspace.cleanup();
        assert!(report.leftovers.is_empty(), "{report:?}");
        assert!(other.exists());
        fs::remove_dir_all(&repo).unwrap();
    }
}
