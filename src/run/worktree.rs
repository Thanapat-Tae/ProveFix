//! Temporary worktrees owned by one ProveFix run, and their removal.
//!
//! Everything a run creates lives under one run-unique root in the system temporary directory. Cleanup
//! removes only the worktrees this run recorded, one by one; it never runs a global `git worktree prune` and
//! never touches other worktrees of the repository. Worktrees are not a security sandbox.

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
    /// Create a new, empty run root. `create_dir` fails if the directory exists, so the root is never shared.
    pub(crate) fn create(repo: &Path) -> io::Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let parent = std::env::temp_dir().join("provefix");
        fs::create_dir_all(&parent)?;
        let root = loop {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos());
            let name = format!(
                "{}-{nanos:08x}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            match fs::create_dir(parent.join(&name)) {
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
