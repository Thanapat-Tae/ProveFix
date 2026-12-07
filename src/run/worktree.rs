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
        let reason = format!(
            "provefix run {}",
            self.root.file_name().unwrap_or_default().to_string_lossy()
        );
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
        // Recorded first: a checkout that is killed leaves a registered, partial worktree for cleanup.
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
            exit => {
                // git removed what it created when it failed on its own.
                self.worktrees.pop();
                Err(Error::Diff(diff::Error::Git {
                    command: format!("git {}", args.join(" ")),
                    code: match exit {
                        Exit::Code(code) => Some(code),
                        _ => None,
                    },
                    stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                }))
            }
        }
    }

    /// Remove this run's worktrees, then the run root. The root is kept if a worktree could not be removed,
    /// so git's record of that worktree still points at an existing directory.
    pub(crate) fn cleanup(&mut self) -> CleanupReport {
        self.cleaned = true;
        let mut leftovers = Vec::new();
        for path in self.worktrees.drain(..).rev() {
            let attempt = || {
                let out = diff::git_command(&self.repo)
                    .args(["worktree", "remove", "--force", "--force"])
                    .arg(&path)
                    .output()?;
                if out.status.success() {
                    Ok(())
                } else {
                    Err(io::Error::other(
                        String::from_utf8_lossy(&out.stderr).trim().to_owned(),
                    ))
                }
            };
            if let Err(e) = retry(attempt) {
                leftovers.push(Leftover {
                    remedy: format!(
                        "git -C \"{}\" worktree remove --force --force \"{}\"",
                        self.repo.display(),
                        path.display()
                    ),
                    path,
                    error: e.to_string(),
                });
            }
        }
        if leftovers.is_empty()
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
