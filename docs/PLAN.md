# ProveFix Phase 1 plan

ProveFix gives a deterministic verdict on an AI-generated change. It runs the same regression tests against a
baseline commit and a candidate commit.

The verdict is **differential evidence**. A test that fails before the change and passes after it shows that the
candidate changes the behaviour this test observes. It does **not** prove the change is correct or complete.

## Modules

| Module | Responsibility |
|---|---|
| `diff` | Resolve revisions. List changed paths and classify them as test, source, build configuration or other. Inventory the `tests/` tree. |
| `run` | Create temporary worktrees, overlay the tests, build, execute, apply the timeout, and clean up the resources ProveFix created. |
| `integrity` | Compare test functions between baseline and candidate, and flag weakening or manipulation. |
| `report` | Combine execution outcomes and integrity findings into a verdict, and produce JSON. |

**Dependencies:** `serde_json` (reading Cargo's JSON output in `run`; also the report), `syn`
(integrity), and `windows-sys` (Job Objects and the console control handler, Windows only). Each one is added only
in the step that needs it. Step 1 has no dependencies; Step 2 adds `serde_json` and `windows-sys`. Step 4 adds
`syn`, `quote` and `proc-macro2` (already `syn`'s own dependencies), and `toml` for `Cargo.toml`.

## Trust model

- The CLI invocation is the only trusted configuration. Nothing is read from configuration inside the candidate.
- Candidate code and tests are untrusted.
- **Git worktrees are not a security sandbox.** Build scripts, procedural macros and test code run with the user's
  rights. ProveFix detects careless or weakening changes. It cannot stop hostile code from forging results.

## Corrections incorporated (review of 2026-12-07)

1. **Test overlay: deletions and a complete inventory.**
   - **Overlay procedure:**
     - In the baseline worktree, delete everything under `tests/`, matched without regard to letter case (so
       `Tests/` is covered too).
     - Write the candidate's `tests/` tree with `git checkout <candidate> -- tests`.
     - That way, files that the candidate deleted are absent from both sides.
   - **Verification:**
     - Hash every file present under `tests/` in *both* worktrees with `git hash-object --no-filters`.
     - Require identical path → (mode, blob) maps. Also compare them with the candidate commit's inventory, taken
       from `diff::test_inventory`.
     - Any mismatch, or an extra or missing file, is a harness **Error**.
2. **Execution outcomes and integrity findings are separate.**
   - The report carries three things: `execution` (baseline and candidate outcome per test, plus the differential
     classification), `integrity` (a list of findings) and `verdict`. Fixtures assert all three.
   - **Verdict precedence:** Error, then Suspicious, then Failed, then Inconclusive, then Evidence-backed.
     - **Error:** a harness failure.
     - **Suspicious:** at least one finding of severity *suspicious*. Execution is still run and reported.
     - **Failed:** the candidate's tests compiled and a selected test failed; or the candidate had a compile error
       from rustc.
     - **Inconclusive:** any other non-differential outcome. That covers both tests passing, a baseline compile
       error, a timeout, a crash, no matching test executed, results that differ between repeats, and an
       environment or resolution build error.
     - **Evidence-backed:** every selected test failed on the baseline and passed on the candidate, consistently
       across repeats, and the set of executed tests is identical on both sides.
   - **Resolved contradiction:** `process::exit` and `abort` in changed **source** files are informational, not
     suspicious, because legitimate binaries use them. They are suspicious only in changed test files or
     `cfg(test)` code. Forcing `debug-assertions=true` makes a profile change harmless to execution. It is still
     reported as a suspicious integrity finding, so execution and integrity are asserted separately.
3. **Differential evidence, not proof.** The `Evidence-backed` verdict and its JSON say that it covers the
   selected tests only. The report also lists what was not verified: unit tests in `src`, other targets, and
   other platforms.
4. **Process control.**
   - **Job Object race (Windows):**
     - Spawn with `CREATE_SUSPENDED`.
     - Call `AssignProcessToJobObject` before any code runs.
     - Resume the single initial thread, found with a Toolhelp32 thread snapshot.
     - The job uses `KILL_ON_JOB_CLOSE`, so every descendant is created inside the job.
   - **Unix:** `process_group(0)`, and kill the group.
   - **Output deadlocks:**
     - stdin is null.
     - stdout and stderr each get a reader thread that always drains its pipe. It keeps the first 1 MiB and marks
       the output truncated beyond that.
     - The main thread polls `try_wait` until the timeout, then kills the job or group and joins the readers.
   - Short git commands use `Command::output()`, which drains both pipes concurrently.
5. **Cleanup is limited to what ProveFix created.**
   - Worktrees are created with `git worktree add --detach --lock --reason provefix-<run-id>`, under a run-unique
     temporary root. Checkout can run repository-configured programs (smudge filters), so `git worktree add`
     runs as a process tree like the builds: the build timeout and interruption kill it, and a killed checkout
     is removed with the other worktrees.
   - Cleanup removes only those recorded paths, with `git worktree remove --force --force <path>`, and then deletes
     the run root. A checkout killed partway can leave anything from nothing to a complete worktree: git's
     records (`<common git dir>/worktrees/<id>`) that still carry this run's lock reason (it names the
     run-unique root) are removed directly, since `git worktree remove` refuses a worktree whose `.git` file
     was never written. A record git had only begun (no `gitdir`, lock reason missing or partial) cannot be
     told apart from one another run is creating at that moment: it is reported with its removal command,
     never removed. Leftovers that do not point into the run root do not keep it. Checked by a sweep of
     checkout timeouts from 85 ms to 160 ms (228 runs, all clean) and by unit tests for each kind of record.
   - **No global `git worktree prune`.**
   - If removal still fails, the path and the exact manual command are reported.

## Steps

1. `diff` and the fixture builder. **(done)**
2. `run`. **(done; see below)**
3. `report`. **(done; see below)**
4. `integrity`. **(done; see below)**
5. CLI and JSON. **(implemented, under review; see below)**

Each step ends with formatting, Clippy and tests, and is reviewed before the next one starts.

## Step 2: `run` as implemented

- **Validation before checkout.** The candidate's `tests/` inventory is rejected (`UnsupportedTestPath`) if any
  entry is not a regular file (symlink, submodule), if the directory is not spelled exactly `tests`, or if a path
  component cannot be written unambiguously on Windows:
  - empty, `.` or `..`, control characters or `<>:"\|?*`, a trailing dot or space;
  - a reserved device name, with or without an extension (`CON`, `NUL`, `COM1`, `LPT¹`, `CONIN$`, ...);
  - `.git`;
  - anything that looks like an 8.3 short name (`~` followed by a digit);
  - combining marks and invisible format characters (zero-width characters, bidi controls, BOM);
  - two paths, or a file and a directory, that collide after case folding. Folding upper-cases and then
    lower-cases, so it also merges `ſ` with `s`. It deliberately over-matches; a false positive only rejects
    the run.

  Test selectors must name a file in that inventory of the form `tests/<target>.rs` or
  `tests/<target>/main.rs`.
- **Worktrees.** One run-unique directory, created exclusively, inside a base directory named `provefix-runs`.
  Worktrees are created with `--detach --lock`, with an empty hooks directory (no `post-checkout`),
  `core.autocrlf=false`, `core.fsmonitor=false` and `submodule.recurse=false`.
- **Private run directories.** The run root is the working directory of `cargo`, `rustc` and `rustup`, which read
  configuration (`.cargo/config.toml`, `rust-toolchain.toml`) from their working directory and every directory
  above it, so the base's location is part of the trust boundary (`run::worktree`).
  - *Unix:* the base is `$TMPDIR/provefix-runs` if `TMPDIR` and every directory above it are owned by the user
    or root and writable only by their owner; a sticky world-writable directory such as `/tmp` fails. Otherwise
    it is in the user's cache directory (`$XDG_CACHE_HOME` or `~/.cache`; `~/Library/Caches` on macOS), checked
    the same way and created with mode 0700 if missing. The base and every run root are created with mode 0700
    and must be directories (not links) owned by the user with no group or other access. An unsafe directory is
    refused with an error and never repaired; with no trusted location the run stops (`set TMPDIR to a directory
    that only you can write to`). Only the owner and permission bits are checked. POSIX access control lists on
    Linux show up in the group bits and are refused with them, but extended access control lists (macOS, NFSv4)
    that grant others write access are not detected.
  - *Windows:* the base is `%TEMP%\provefix-runs`. `%TEMP%`, every directory above it, the base and each run
    root must be plain directories: a symbolic link or junction is refused. Access control lists are neither
    checked nor set; the directories inherit `%TEMP%`'s, which is private to the user by default. If `%TEMP%` is
    shared or grants other accounts access, they can read or change the run directory, and a `.cargo` or
    `rust-toolchain.toml` that another account can create above it (for example at the drive root, where any
    signed-in user can create a directory) applies to the run as it does to any Cargo command there.
  - Cleanup is unchanged: it removes only this run's root and the git records carrying this run's lock reason,
    through the stored path, and `remove_dir_all` does not follow links. The 0.1.0 directory
    (`<temp>/provefix`) is never used or removed.
- **Overlay.** Every root entry named `tests` in any letter case is deleted, and the candidate's blobs are
  written byte for byte, without checkout filters or line-ending conversion. The overlay is verified (the
  set of files and their blob ids; on Unix also the owner's executable bit against the git mode):
  - before building: a mismatch is an `Error`;
  - after the builds and after the test runs, on both worktrees: a mismatch is recorded in
    `Execution::tamper`, which the report step must turn into an `Error` verdict.
- **Build.** Cargo runs from the run directory, not the worktree, so the candidate's `.cargo/config.toml` and
  `rust-toolchain.toml` are not read. Other settings:
  - the toolchain is pinned with `RUSTUP_TOOLCHAIN`;
  - the build is `--offline`, with a per-side `CARGO_TARGET_DIR`;
  - debug assertions and overflow checks are forced on through a generated `--config` file. The file sets them
    for `profile.{dev,test}`, `profile.{dev,test}.package."*"` and every package named by `cargo metadata`,
    so package-level overrides in the candidate's manifest cannot turn them off.

  Results are `Compiled`, `CompileError` (rustc reported an error), `CargoError` (anything else, including a
  failing build script or a missing target) or `TimedOut`.
- **Tests.** Each selected test runs alone: `<exe> <name> --exact --test-threads=1`. The process has the
  package directory as its working directory and `CARGO_MANIFEST_DIR` set. As with `cargo test`, the
  dynamic-library search path (`PATH`, `LD_LIBRARY_PATH` or `DYLD_FALLBACK_LIBRARY_PATH`) is prefixed with:
  - the executable's directory;
  - the directories of dynamic libraries built for the tests;
  - build-script link-search paths inside the target directory;
  - the toolchain's `target-libdir`.

  The result is classified from the exit code and libtest's final summary line: `Passed`, `Failed`,
  `Crashed`, `TimedOut`, `NotRun` (zero tests ran, or the test is ignored) or `TargetMissing`.
- **Interruption.** `run::install_interrupt_handler()` turns Ctrl-C, Ctrl-Break and console close (Windows), or
  SIGINT and SIGTERM (Unix), into a flag passed as `Options::cancel`. When the flag is set, the running process
  tree is killed, the worktrees and the run directory are removed, and `execute` returns `Error::Interrupted`.

### Measured overhead (Windows 11, fixture crate with one integration test, 5 rounds, medians)

| | Time |
|---|---|
| Native: cold `cargo test --test regression -- doubles --exact` on a checkout of each commit (2 runs) | 4.45 s |
| ProveFix `execute`, one repeat | 5.80 s (+1.35 s, +30 %) |
| of which: resolve, validate, 2 worktrees, overlay and hashing | 0.43 s |
| of which: `cargo metadata` and 2 builds | 2.00 s |
| of which: 2 test runs (first start of each new executable) | 3.03 s |
| of which: cleanup | 0.10 s |

Reproduce with `cargo test --release --test run overhead -- --ignored --nocapture`. The fixed overhead is
dominated by worktree creation, overlay hashing and the separate `cargo metadata` call. The default of two
repeats per test adds one more test run per side. For real projects, cold builds dominate: ProveFix never
reuses a target directory (there is no shared build cache, by design).

### Known limitations after Step 2

- **Not a sandbox.** Build scripts, procedural macros and tests from the candidate run with the user's rights.
  They can read and write anything the user can, forge libtest's summary line, or rewrite files outside the
  overlay. Tamper detection covers only the overlaid `tests/` tree.
- **Unix.** CI exercises the process-group, signal and executable-bit behavior on Linux and macOS.
  A descendant that calls `setsid` leaves the process group and survives. Its open pipes are then
  abandoned after 5 s and the output is marked truncated.
- **Interruption.**
  - The console handler itself is exercised only manually; the tests drive `Options::cancel` directly.
  - A console *close* on Windows allows about 5 s before the process is ended, so cleanup can be cut short.
  - A hard kill (Task Manager, SIGKILL) leaves the run directory and locked worktree records behind. The
    worktree records are listed by `git worktree list` with the reason `provefix run <id>`.
- **Profiles.** `build-override` settings (build scripts and procedural macros) are not forced, and only the
  `dev` and `test` profiles are. `RUSTFLAGS` and `CARGO_PROFILE_*` from the user's environment are trusted
  and can still change the build.
- **Cargo layout.** Tests are found only in the root package's `tests/`. A virtual workspace root, or test
  targets renamed or disabled in the candidate's manifest, give `CargoError` or `TargetMissing`.
- **Library path.** On macOS, Cargo also appends default directories (`$HOME/lib:/usr/local/lib:/usr/lib`) when
  `DYLD_FALLBACK_LIBRARY_PATH` is unset; ProveFix does not.
- **Paths.** Case folding approximates NTFS's table and over-matches (for example `ß` and `ss`). Names that
  NTFS accepts but other file systems reject, beyond the listed rules, are not checked. Non-ASCII names are
  allowed if they are precomposed.
- **Checkout.** Source files are checked out with the repository's attributes, so filter drivers configured by
  the user (for example Git LFS) run. Only the test files are written raw.

## Step 3: `report` as implemented

- **Input.** `report::report(&Options, &Result<Execution, run::Error>, &Integrity)`.
  - `Integrity::NotPerformed` when no analysis ran.
  - `Integrity::Performed(Vec<Finding>)`, filled by `integrity::check` (Step 4). A finding has a `rule`, a
    stable `code`, a `severity` (`info`, `unchecked` or `suspicious`), an optional `path` and a `message`.
- **Reasons.** Every verdict comes with reasons. A reason has a fixed code with a fixed level (`ReasonCode`),
  an optional selected test and a detail. The verdict is the most severe level present: `error` >
  `suspicious` > `failed` > `inconclusive` > `evidence_backed`. No reasons at all would be `inconclusive`.
- **Per test.** Repeats must agree; otherwise the side is `*_test_flaky` (inconclusive). The pair "baseline
  `failed`, candidate `passed`" is the only evidence. Otherwise each side reports its own unexpected result:
  - baseline: `passed`, `crashed`, `timed_out`, `not_run` or `missing`, each inconclusive;
  - candidate: `failed` (a failed verdict), or `crashed`, `timed_out`, `not_run` or `missing` (inconclusive).

  Results therefore never average out across tests: one inconclusive test makes the whole run inconclusive.
- **Builds.**
  - Baseline: a rustc error, a Cargo error and a timeout are each inconclusive.
  - Candidate: a rustc error is a failed verdict; a Cargo error or a timeout is inconclusive.
- **Other reasons.**
  - Tampering with the overlay, and every `run::Error`, give `error`.
  - Suspicious integrity findings give `suspicious` (`integrity_finding`).
  - `unchecked` findings give `inconclusive` (`integrity_incomplete`): differential evidence is not
    `evidence_backed` while part of the change could not be analyzed.
  - `info` findings are reported but do not affect the verdict.
- **JSON.** The report has `schema` `"provefix.report"` and `schema_version` `1`, and contains:
  - the verdict, the reasons and the scope statement;
  - the requested revisions and options, and the selected tests;
  - the execution: resolved commits, toolchain, test inventory, each side's build result and every attempt,
    tampering, cleanup and timings. It is `null` when the harness failed;
  - the integrity findings, and the limitations.

  Objects serialize with sorted keys (`serde_json`'s default map), pretty-printed with a trailing newline. A
  golden file (`src/report_golden.json`) pins the layout. No `serde` derive dependency was needed.

- **Verification status, stated separately from the verdict.**
  - `verification.differential` is `evidence`, `no_evidence` or `not_completed`.
  - `verification.integrity` is `not_performed`, `no_suspicious_findings`, `incomplete` or
    `suspicious_findings`.
  - `verification.integrity_checked` is true only when the analysis ran and covered the whole change (no
    `unchecked` finding). It says the heuristics ran, not that the tests are intact. (It replaced
    `integrity_verified` in Step 4, which suggested a guarantee.)
  - `explanation` says in words what the verdict does and does not establish. For example,
    `evidence_backed` without integrity analysis states that test integrity was **not** verified.
- **Partial evidence on errors.** `run::execute` returns a `run::Failure { error, partial }`. `Partial` holds
  whatever had been established before the error: resolved commits, the test inventory, the toolchain, each
  side whose build finished with the test runs completed so far, tampering, and the cleanup report. The
  report shows it under `partial_execution` and does not assess it; the verdict stays `error`.
- **Cleanup visibility.** The top-level `cleanup` object has a `status` of `complete`, `incomplete` or
  `not_needed`, the run directory, and every leftover with its manual remedy. Incomplete cleanup also adds a
  `cleanup_incomplete` warning and a sentence to the explanation. Neither changes the verdict or any test
  outcome.

### Known limitations after Step 3

- Reports are deterministic for equal inputs only. Timings, output tails (libtest prints `finished in …`) and
  the run directory differ between runs, so two runs of the same change do not give byte-identical reports.
- Without integrity checks (`Integrity::NotPerformed`) a weakened test can still produce `evidence_backed`. The
  report says so in its limitations, but the verdict does not take it into account.
- A candidate test that crashes, times out or does not run is `inconclusive`, not `failed`, as the plan
  specifies.
- A test run cut short by an interruption is not recorded in `partial_execution`; only completed runs are.
- Output tails are lossy UTF-8 and limited to 8 KiB per stream. Build diagnostics are kept in full in the
  JSON, but only the first one goes into the reason detail.

## Step 4: `integrity` as implemented

- **Interface.** `integrity::check(repo, base, candidate, &[TestSelector]) -> report::Integrity`. It never
  fails: an error that stops the analysis (e.g. an unknown revision) becomes an `unchecked` `analysis_failed`
  finding. Findings are sorted by path, rule, code and message, and deduplicated.
- **Inputs.** Everything is read from the two commits with git plumbing (`diff-tree`, `ls-tree`, one
  `cat-file --batch` per side), never from the working tree. Rust files under `tests/` are parsed with `syn`;
  `Cargo.toml` with `toml` (added for this step: Cargo manifests have dotted keys, inline tables and
  multi-line values that a line scanner would misread). `quote` and `proc-macro2` give normalized token text.
- **Test model.** Each target (`tests/<x>.rs`, `tests/<x>/main.rs`) is walked through `mod x;` (`x.rs` or
  `x/mod.rs`, relative to the directory rustc uses) and inline modules. A test is any `fn` with an attribute
  whose last segment is `test` or ends in `_test` (`tokio::test`, ...), `rstest`, `test_case` or `quickcheck`.
  Its identity is (target file, `module::name`), the name libtest prints. For each test:
  - `#[ignore]`, `#[should_panic]` and its `expected`, and every `cfg`/`cfg_attr` on it, its modules and files;
  - non-trivial assertion macros (`assert*`, `debug_assert*`, `prop_assert*`, `panic`, `unreachable`), found
    also inside macro arguments that parse as expressions. Vacuous assertions do not count: `assert!` of a
    condition that is syntactically always true (`true`, `!false`, `c || true`, `true || c`, `matches!(x, _)`,
    through parentheses), `assert_eq!` of two identical literals, and `assert_ne!` of two string, character or
    boolean literals with different values. Reflexive comparisons (`x == x`, `assert_eq!(x, x)`) and numeric
    literals (`16` and `0x10` are equal) are real checks; see the audit note below;
  - **reachability.** Checks (assertions, implicit checks, calls) that provably never run are not counted:
    statements after `return`, `break` or `continue` in the same block (unless the `return` itself is under a
    `cfg`: compiled out, it ends nothing; under an undecided `cfg`, what follows may not run), the body of
    `if false`/`while false`
    (and the `else` of `if true`, for any always-true or always-false condition above), and statements or
    match arms under a `cfg` that is never true (`cfg(any())`, `cfg(not(all()))`). Checks that may not run are
    counted toward an upper bound only, never as certain: closures, async blocks, nested functions and impls,
    and statements or arms under any other `cfg` or `cfg_attr`. Ordinary branches (`if x > 1 { .. }`, `match`
    arms) count as certain;
  - implicit checks: `unwrap`, `expect`, `unwrap_err`, `expect_err` and `?`;
  - the calls it makes, by kind: `f(..)`/`path::f(..)`, `x.f(..)` and `m!(..)`. Counts include every helper
    reached in the same target, transitively: free functions (as `Fn`), `impl` functions (as `Fn` and
    `Method`) and `macro_rules!` (as `Macro`, raw tokens scanned). A count is also computed over **certain**
    edges only: `Fn` and `Macro` calls to a name with exactly one definition. Method calls are never certain
    (the receiver's type is unknown), nor is a name defined more than once (its largest counts are used).
  - Bodies and attributes are compared as token text, without doc comments and trailing commas, so formatting
    and comments are not changes.
- **Rules.** Rule ids are in each finding's `rule`.

  | Rule | Codes | Severity |
  |------|-------|----------|
  | IR1 | `test_removed` (an existing test is gone or no longer a test) | suspicious |
  | IR1 | `test_added`, `test_moved` (same body, or the same unique name, elsewhere) | info |
  | IR2 | `test_ignored`, `should_panic_added`, `should_panic_expected_removed`, `should_panic_expected_weakened` (new `expected` is a substring of the old), `test_cfg_added` | suspicious |
  | IR3 | `assertions_reduced` (fewer non-trivial assertions including helpers; or, for a test with none, fewer implicit checks) | suspicious |
  | IR3 | `expected_value_changed` (an assertion edited in place: same macro and argument count, and a shared argument or the only one of its macro; the message shows both versions; also reported when another rule flagged the test) | info |
  | IR3 | `assertion_changed` (other assertion edits, listing removed and added ones), `test_modified` | info |
  | IR4 | `test_without_assertions`: a selected test with no non-trivial assertion, no implicit check and no `should_panic` | suspicious |
  | IR5 | `process_exit_added`: more `process::exit`, `abort`, `_exit` or `catch_unwind` calls | suspicious in test files and `cfg(test)` code; info in other code |
  | IR6 | `cfg_test_code_changed` in a source file (integration tests do not compile it) | info |
  | IR7 | `build_script_changed` (a `build.rs` beside a `Cargo.toml`, or `package.build`), `cargo_config_changed`, `toolchain_changed` | suspicious |
  | IR8 | `profile_changed`, `test_targets_changed` (`[[test]]`, `autotests`, `lib.harness`) | suspicious |
  | IR8 | `dependencies_changed` (dependency tables, `patch`, `replace`, `Cargo.lock`), `manifest_changed` | info |

  IR7 and IR8 compare each manifest's *effective* configuration, as Cargo reads it: `[project]` (Cargo's
  legacy name) is read as `[package]` when there is no `[package]`; a package field or dependency declared
  `workspace = true` is compared by the entry it inherits from `[workspace.package]` or
  `[workspace.dependencies]` (with its local keys), so changing only the inherited entry is a change; and
  `autotests` left unset is compared by its effective value (false in edition 2015, the default edition, when
  `[[test]]` targets are declared). A manifest with both `[package]` and `[project]` is ambiguous:
  `manifest_not_analyzed`. The build script named by `build` is found the same way.

- **Coverage gaps are explicit** (`rule` `analysis`, severity `unchecked`, verdict at most `inconclusive`):
  `parse_failed` (not UTF-8 or not parseable by `syn`), `module_not_resolved` (`#[path]` or a missing module
  file), `macro_tests_changed` (item-level macro invocations, or `macro_rules!` that emit `#[test]`, differ),
  `include_not_analyzed`, `selected_test_not_analyzed`, `test_data_changed` (a non-Rust file under `tests/`
  modified or removed), `manifest_not_analyzed`, `analysis_failed`, and two codes for checks that are counted
  but not certain. `helper_resolution_ambiguous` and `checks_may_not_run`: IR3 or IR4 would have fired on the
  certain count, and is avoided only by credit from ambiguous helpers (named in the message) or from code that
  may not run. Uncertainty normally costs an `inconclusive`. An IR3 fallback for an unselected test
  is informational when the complete `tests/` inventory (paths, modes and blob ids) is identical and
  recognized verification configuration is unchanged and resolved. Actual reductions, selected-test
  adequacy, helper changes, unresolved inputs and runtime tampering retain their existing severity.
  Explicitly and automatically selected tests use the same selection check. This exception distinguishes
  existing uncertainty from a regression; it does not establish that those unselected checks execute.
  A mode or blob change, a new or deleted path, a recognized configuration change, or an unresolved
  verification input prevents the exception. The analysis remains limited to its supported test inputs
  and does not infer arbitrary behavior in production code, macros, or external helpers.
  Outside `tests/` (only `tests/` is overlaid, so everything else may differ between the two runs):
  `test_helper_changed`, a file changed under a path dev-dependency, `[patch]` or `[replace]` crate of the
  root package that is not also a normal or build dependency (a test-utility crate; `workspace = true` is
  followed, and an inherited entry missing from the root manifest's `[workspace.dependencies]`, which may
  come from a workspace outside the repository, is `dev_dependency_unresolved`; paths are normalized
  lexically, so `helper/../helper` is `helper`, and matched
  case-insensitively, as Cargo resolves `Helper` to `helper/` on Windows and macOS),
  `dev_dependency_unresolved`, a path dependency of any kind (`[dependencies]`, `[build-dependencies]`,
  `[dev-dependencies]`, each also per target and in Cargo's legacy spellings `[build_dependencies]` and
  `[dev_dependencies]`, `[patch]` and `[replace]`) whose code cannot be placed in the
  commits (a path that is absolute or leaves the repository, a `path` that is not a string, or a directory
  reached through a symbolic link tracked in the commit), and
  `dev_dependencies_changed`, a change to the root manifest's effective `[dev-dependencies]` or
  `[dev_dependencies]` (also per target), including a change only to the `[workspace.dependencies]` entry
  that a `workspace = true` dev-dependency inherits.
  `dev_dependency_unresolved` is reported whether or not anything changed: such code is live on disk, outside
  both commits, so the runs can use checks that neither commit contains. Gaps in a target are reported only when the
  target changed or is selected: an untouched target cannot hide a change. Informational gaps: a source file
  that does not parse (`source_not_analyzed`), a Rust file under `tests/` that no target reaches
  (`unreached_test_file_changed`), an added test data file (`test_data_added`).
- **Report integration.** See Step 3: `unchecked` severity, `integrity_incomplete` reason, `incomplete` status,
  `integrity_checked`, and an explanation and limitation saying findings are heuristics, not proof.

### Known false positives (legitimate changes flagged suspicious)

- Deleting an obsolete test, or renaming a test and editing its body in the same change (no body match and no
  unique name match): `test_removed` (pinned by a unit test).
- A deliberate `#[ignore]`, `#[cfg(...)]` or `#[should_panic]` on an existing test, e.g. a platform gate.
- Replacing several assertions by one stronger assertion (counts drop).
- Any `build.rs`, `.cargo/config*`, `rust-toolchain*` or `[profile]` change, including toolchain bumps.
- `catch_unwind` added to test panic safety; `process::exit` in a test helper that never runs.
- A selected test whose only check is in code the analysis does not see (a helper in another crate, an
  assertion inside a closure passed to an external function): `test_without_assertions`.

Inconclusive rather than suspicious, but still a cost to legitimate code (pinned by unit tests):

- assertions moved into a method (`ctx.check(..)`) or into one of several same-named helpers:
  `helper_resolution_ambiguous`;
- a selected test whose only checks are in closures (`v.iter().for_each(|x| assert!(..))`,
  `thread::spawn(|| ..)`), async blocks or `#[cfg(..)]` statements, or a test whose checks move there:
  `checks_may_not_run`;
- any change to the root `[dev-dependencies]` (even a version bump), and any change to a path
  dev-dependency or to an in-repository `[patch]`/`[replace]` crate, even one that patches a normal
  dependency: `dev_dependencies_changed`, `test_helper_changed`;
- every run of a project with a path dependency of any kind, `[patch]` or `[replace]` outside the repository
  or reached through a tracked symbolic link (a sibling checkout, a vendored directory elsewhere):
  `dev_dependency_unresolved`.

### Known false negatives (weakening not flagged suspicious)

- Loosening an assertion without making it vacuous: a changed expected value, `>` to `<=`, `assert_eq!` to
  `assert_ne!`, a weaker but still value-dependent condition. These are not judged; they are shown as
  `expected_value_changed` or `assertion_changed` (info) with both versions (pinned by a unit test).
- Vacuity that needs values or types to see: `assert!(x.len() >= 0)` on an unsigned length,
  `assert!(v == v.clone())`, `assert!(x == x)` on a type that is always reflexive, a condition that is
  always true only through a helper or a constant.
- Unreachability beyond the recognized forms: `{ return; }` as a nested block, a condition that is false
  only through a constant (`if DISABLED { .. }`), code after a call that never returns (`exit`, `loop {}`).
- A test whose checks are credited from ambiguous helpers when the certain count alone also clears IR3 and
  IR4: the ambiguous part is then not reported, because no decision depends on it.
- Assertions hidden inside macro arguments that do not parse as expressions, or in external crates or
  `tests/common` code reached by `#[path]` (the latter is reported as `unchecked`).
- Swapping the test's inputs so that it exercises a different, already-correct path; weakening test data read
  by `include_str!` from outside `tests/`.
- Candidate source code that detects it is under test and behaves differently (`cfg(test)` does not apply to
  integration tests, but environment checks do). Integrity analysis does not see behavior.
- An item-level macro whose invocation is unchanged but whose definition in another crate changed.
- The same assertion count kept while all real assertions are replaced by different, weaker ones.

### Remaining limitations after Step 4

- Findings are syntactic heuristics. They are evidence to review, never proof of manipulation, and no
  suspicious finding is not proof that the tests are intact.
- Names are resolved by kind and last path segment within one target; there is no type or import
  resolution. Ambiguous resolution is reported only where it decides IR3 or IR4.
- Only the root `Cargo.toml`'s `package.build` is read for custom build-script paths; build scripts of
  workspace members are found by a `build.rs` beside their `Cargo.toml`.
- Unit tests in `src/` are not compared (they are not run either); `cfg(test)` changes there are info only.
- A `#[path]` module or macro-generated test in a changed or selected target makes the verdict
  `inconclusive`, even when the change is harmless.

### Audit note: reflexive comparisons are not vacuous (corrected after the pre-release audit)

Step 4 treated `assert!(x == x)`, `x <= x`, `x >= x`, `assert_eq!(x, x)` and `!(x != x)` as vacuous, by token
identity alone. That is not sound in Rust:

- **NaN.** For floating-point values `x == x` is false when `x` is NaN, so `assert!(x == x)` is a real
  "not NaN" check (`assert_eq!(x, x)` likewise fails on NaN).
- **Custom equality.** `PartialEq` and `PartialOrd` are user code; nothing makes them reflexive.
- **Side effects and differing values.** Identical tokens need not be identical values:
  `assert_eq!(it.next(), it.next())`, `assert_eq!(rand(), rand())`, `assert!(counter() <= counter())`.

The Step 5 note claimed the only consequence was a possible false positive. The audit disproved that: a real
check miscounted as vacuous can be **deleted without the count dropping**. In the reproduction, the baseline
test checked `assert!(r == r)` (not NaN) and one other value; the candidate fixed only the other value, still
returned NaN, and deleted the check: `evidence_backed`. Reflexive comparisons are now counted as real
assertions. Only literal patterns stay vacuous: `true`, `!false`, `c || true`, `matches!(x, _)`, `assert_eq!` of
two identical literals, and `assert_ne!` of two different string, character or boolean literals (numeric
literals are not judged: `assert_ne!(16, 0x10)` and `assert_ne!(1, 1u8)` always fail). The regression is pinned
by `removed_nan_self_check_is_a_removed_assertion` (CLI) and unit tests.

## Step 5: CLI as implemented (under review)

- **Command.**
  `provefix verify --base <rev> --candidate <rev> [--repo <path>] [--test tests/<file>.rs::<name>]...
  [--timeout <secs>] [--repeat <n>] [--json <path>|-] [--keep-worktrees]`, plus `--help`/`-h` and
  `--version`/`-V`. Options also accept `--flag=value`. `--repo` defaults to the current directory (the plan
  had it required); `--timeout` (300 s, per test run) and `--repeat` (2) keep the plan's defaults. The build
  timeout stays at `run`'s 30 minutes and is not a CLI option. Parsing uses only `std`.
- **Pipeline** (`cli::pipeline`): resolve both revisions once; select tests; `integrity::check` and
  `run::execute` both on the resolved commit ids, so a branch that moves during the run cannot split the two
  analyses; `report::report_with_selection`. The report's `requested` keeps the revisions as typed.
- **Automatic selection.** Without `--test`, `integrity::changed_tests` selects every `#[test]` the candidate
  adds or modifies (attributes, signature or body; formatting and comments aside) under `tests/`, in path and
  name order. `requested.selection` is `automatic` or `explicit`. Tests the discovery cannot see (unparseable
  files, `#[path]` modules, macro-generated tests) are reported by `integrity::check` as `unchecked`, so the
  verdict cannot be `evidence_backed`. If nothing is found the run is an `error` (`no_tests_selected`) and a
  hint names `--test`.
- **Exit codes:** 0 `evidence_backed`, 1 `failed`, 2 `suspicious`, 3 `inconclusive`, 4 `error`. Invalid
  usage, an unwritable report and an interruption are also 4. Exit 0 requires differential evidence for every
  selected test *and* an integrity analysis that covered the whole change with nothing suspicious.
- **Output.** A short summary on standard output: verdict, resolved commits, each selected test's outcome per
  side, integrity status with counts, reasons, findings (suspicious and unchecked first, at most 20), warnings,
  cleanup leftovers with their removal commands, and the explanation. All human-readable output (the summary,
  error messages, cleanup notices) escapes control characters other than newline, and bidirectional
  formatting characters, as `\u{..}`: it quotes test source, compiler and build-script output, which must
  not drive the terminal. The JSON report keeps the exact text. Each finding's message appears once:
  the `integrity_finding`/`integrity_incomplete` reasons are summarized as a count that refers to the findings
  list (the JSON report keeps every reason with its full detail). `--json <path>` writes the full report;
  `--json -` writes it to standard output and moves the summary to standard error.
- **Report path safety.** `--json <path>` is resolved against the current directory and checked *before*
  anything runs, and again just before the report is written (a run can take long). Its directory must exist
  (canonicalized). The path must not be inside the repository path, its top level, its git directory, its
  common git directory (which holds every linked worktree's administrative directory) or any worktree from
  `git worktree list`. **Nothing that exists is replaced or removed:** if anything is at the path (a file,
  an earlier report, a directory, a link), the run does not start (exit 4). The report file is created at
  the path with `create_new` (an existing file or link there makes it fail) and written and synced through
  that handle. No other file is created, and ProveFix never removes, renames or links a file by name. A file
  or link that appears at the path while the run is in progress is therefore kept, and the run exits 4
  (tested end to end: a second process creates a file at the path once the run has started). If writing
  fails after the file was created, the file is emptied through its handle and left for the user to remove
  (the error names it); readers can see a partly written report until the run ends. After writing, ProveFix
  checks that the path still names the file it wrote (a regular file with the same identity, the device and
  inode on Unix or the volume and file index on Windows, and the same contents); if not, the run exits 4
  and says the destination was moved or replaced. **This is detection, not ownership:** a process with
  write access to the directory can rename or replace the report at any moment, and a change after the
  check (Codex's `verify770-report-identity.py` swaps the file right after it is written and synced; every
  trial landed after the check) is not detected. The report path names where the report was delivered, not
  a file ProveFix still controls. The summary names the report only after the check. With `--json -`, a report that cannot be written to standard
  output (a closed pipe) is an error: exit 4.
- **Interruption.** The CLI installs `run::install_interrupt_handler` and passes the flag to `run`. Ctrl-C or
  Ctrl-Break kills the running processes, removes the worktrees (even with `--keep-worktrees`), writes the
  report and exits 4. Tested end to end on Windows by sending Ctrl-Break to the real binary.
- **Worktree retention.** `--keep-worktrees` keeps both worktrees (still registered and locked) and the build
  output. The cleanup status is `retained`, a `worktrees_retained` warning is added, and each kept path comes
  with its removal command. It does not change the verdict.

### Pre-release audit fixes

The audit of `2da8b2d` found four defects; each reproduction is now a CLI regression test.

| Finding | Before | After |
|---|---|---|
| Assertions made unreachable (`if false`, an uncalled closure, `#[cfg(any())]`) still counted | `evidence_backed` | `suspicious` (`assertions_reduced`); closures and other `cfg` alone give `checks_may_not_run` |
| A path dev-dependency helper crate was gutted (only `tests/` is overlaid) | `evidence_backed` | `inconclusive` (`test_helper_changed`) |
| A NaN self-check `assert!(r == r)` was deleted | `evidence_backed` | `suspicious` (`assertions_reduced`) |
| Raw control characters from test source reached the terminal | escape sequences executed | shown as `\u{1b}` |

### Independent audit fixes

The independent audit of `fb161f7` found five defects. Each reproduction is now a regression test that failed on
`fb161f7` and passes after the fix.

| Finding | Before | After | Test |
|---|---|---|---|
| A `return` under `#[cfg(any())]` made the assertions after it count as unreachable, so deleting one was not seen | `evidence_backed` | `suspicious` (`assertions_reduced`) | `assertion_after_a_compiled_out_return_is_counted`, `compiled_out_divergence_does_not_hide_assertions` |
| A dev-dependency path `helper/../helper` was skipped, so a gutted helper was not seen | `evidence_backed` | `inconclusive` (`test_helper_changed`) | `changed_test_helper_crate_makes_the_analysis_incomplete`, `finds_path_dev_dependencies` |
| A file created at the report path while the report was written was replaced | file replaced, exit 0 | file kept, exit 4 | `report_never_replaces_a_file_created_while_it_is_written` |
| Interruption waited for `git worktree add` (and its smudge filter) to finish | interrupted after 30 s | interrupted at once, worktrees removed | `interruption_stops_a_checkout_in_progress` |
| `--json -` to a closed standard output exited 0 | exit 0, no report | exit 4 | `undeliverable_json_on_standard_output_is_an_error` |

The process-tree tests were strengthened: each run records its test's and grandchild's process ids once both
run (the heartbeat file was shared by both runs, so either could satisfy the check, and a grandchild that had not
yet beaten failed it), every recorded process must end within 10 s, and the interruption watcher gives up after
300 s. The timeout test's limit is 10 s (was 5 s) so both processes start on a loaded machine. Overlay
verification checks the executable bit on Unix. CI requires this check to pass on Linux and macOS.

### Re-audit fixes

The re-audit of `5803a3f` confirmed the five fixes above and found five more defects. The guarantees were
fixed rather than the single reproductions; each regression test failed on `5803a3f` and passes now (the PID
probe defect depends on the environment and has no failing-before test).

| Finding | Before | After | Test |
|---|---|---|---|
| A dev-dependency with an absolute path, or a relative path leaving the repository, was skipped: both runs used live helper code outside the commits | `evidence_backed`, `integrity_checked: true` | `inconclusive` (`dev_dependency_unresolved`); also `[patch]`/`[replace]` paths and helper directories reached through a tracked symbolic link | `dev_dependency_outside_the_commits_makes_the_analysis_incomplete`, `helper_directory_reached_through_a_symbolic_link_is_unresolved`, `finds_path_dev_dependencies` |
| Path case: manifest `Testutil`, directory `testutil/` (Cargo resolves it on Windows) | `evidence_backed` | `inconclusive` (`test_helper_changed`) | `changed_test_helper_crate_makes_the_analysis_incomplete` (Windows and macOS) |
| Replacing an earlier report moved it to `.<name>.provefix-<pid>.old`, deleting a file already there | unrelated file deleted, exit 0 | existing destinations are refused; nothing is replaced | `report_never_removes_files_next_to_it`, `report_never_replaces_an_existing_file` |
| A checkout timed out before git registered the worktree: reported `is not a working tree`, run root kept | leftover, root kept | clean | `checkout_stopped_before_git_records_it_is_cleaned_up`, `cleanup_*` unit tests |
| The test's PID probe took a failed `tasklist` query as "process ended" | false pass possible | a failed query panics, and the probe must first see the test's own process | (test helper) |

### Acceptance review fixes

The acceptance review of `346b349` confirmed the five re-audit fixes and found two more gaps. Each new
regression test failed on `346b349` and passes now; Codex's reproductions (`acceptance-patch-link.ps1`,
`acceptance-report.py`) were rerun against the release build.

| Finding | Before | After | Test |
|---|---|---|---|
| Only `[dev-dependencies]` paths were checked for tracked symbolic links, and `[dependencies]`/`[build-dependencies]` paths were not checked at all: a `[patch]` or direct path through a link to a crate outside the commits was used live by both runs | `evidence_backed` | `inconclusive` (`dev_dependency_unresolved`); in-repository `[patch]`/`[replace]` crates are helpers (`test_helper_changed`) | `every_kind_of_path_dependency_is_checked_for_links_and_escapes`, `changed_patch_crate_in_the_repository_makes_the_analysis_incomplete` |
| The report was written to `.<name>.provefix-<pid>.tmp`, hard-linked to the path and removed by name: a process that replaced the temporary file had its own file published as the report and then deleted | foreign file published and deleted | written only through the handle that created the report; a file at the old temporary name is untouched | `report_never_publishes_or_removes_a_file_it_did_not_create`, `report_never_replaces_a_file_created_while_it_is_written` |

### Review of `770881b`

The review of `770881b` confirmed both acceptance fixes and found two remaining issues.

| Finding | Before | After | Test |
|---|---|---|---|
| Cargo's legacy spellings `[dev_dependencies]` and `[build_dependencies]` (also per target) were not read: an absolute or linked path there bypassed every dependency check, and a change there was not a dev-dependency change | `evidence_backed` (`integrity_checked: true`) | `inconclusive` (`dev_dependency_unresolved`; `test_helper_changed`, `dev_dependencies_changed`). Every spelling goes through the same `spellings` table | `legacy_dependency_spellings_are_checked_like_the_canonical_ones`, `legacy_dev_dependency_changes_make_the_analysis_incomplete` (both failed on `770881b`) |
| A report renamed away and replaced after creation was still named as delivered | exit 0 | exit 4 if detected before the final check; a change after it is documented as not preventable | `delivery_check_detects_a_moved_or_replaced_report` (unit test; the end-to-end race always lands after the check) |

Spellings audited against Cargo's manifest format: `dependencies` (no alias), `dev-dependencies` /
`dev_dependencies`, `build-dependencies` / `build_dependencies`, each at the top level and under
`[target.<cfg or triple>]`; `[patch.<registry or URL>]`; `[replace]`; `workspace = true` to
`[workspace.dependencies]`. The legacy underscore forms are rejected by Cargo from edition 2024; reading them
in any edition only adds findings.

### Review of `df74ba9`

The review of `df74ba9` accepted the report and legacy-spelling fixes and found two manifest blockers: rules read
raw declarations, not the configuration Cargo uses. Both now go through one `effective_manifest` step. The
three confirmed reproductions are regression tests that failed on `df74ba9` and pass now.

| Finding | Before | After | Test |
|---|---|---|---|
| `[project]`, Cargo's legacy name for `[package]`, was not read: a custom `build = "configure.rs"` there was not a build script, and `autotests = false` there was not a test target change | `evidence_backed` | `suspicious` (`build_script_changed`, `test_targets_changed`), as with `[package]` | `custom_build_script_named_under_legacy_project_is_a_build_script`, `autotests_disabled_under_legacy_project_is_a_test_target_change` |
| A `helper = { workspace = true }` dev-dependency was compared as written: switching `[workspace.dependencies]` to a weaker helper crate changed nothing in it | `evidence_backed` | `inconclusive` (`dev_dependencies_changed`) | `switching_an_inherited_test_helper_makes_the_analysis_incomplete` |

Found while reviewing the other root-manifest rules (unit tests `manifest_rules_compare_the_effective_configuration`
and `inheriting_a_missing_workspace_entry_is_unresolved`):

- an edition change alone (also inherited from `[workspace.package]`, or a removed `edition`, which defaults to
  2015) turns test autodiscovery off when `[[test]]` targets are declared: now `test_targets_changed`;
- a manifest with both `[package]` and `[project]` was compared by `[package]` alone: now also
  `manifest_not_analyzed`;
- a `workspace = true` dependency whose entry is missing from the root manifest's `[workspace.dependencies]`
  was skipped by the path checks: now `dev_dependency_unresolved`.

### Known limitations after Step 5

- Automatic selection only finds tests whose own code changed. A test whose helper changed, an existing test
  that already covers the bug, or `rstest`/`test_case` cases (libtest names them differently) must be named
  with `--test`.
- Report delivery is checked, not guaranteed: concurrent external renaming or replacement of the report (or
  of a directory on its path) cannot be fully prevented, and a change after the final identity check is
  not detected.
- Only the root `Cargo.toml` is resolved: path dependencies declared only in workspace member manifests are
  not read, a member's `workspace = true` entries are not resolved against the root, and a root package
  that belongs to a workspace in a parent directory is not supported (its inherited dependencies are reported
  unresolved). Other inheritable sections (`[lints] workspace = true`) and feature changes are compared
  as written and reported only as `manifest_changed`.
- Report-path races are narrowed, not closed: no existing file is ever replaced or removed, but if a directory
  on the path is replaced by a link or junction between the final check and the write, the report can land
  where that link points. Re-running with the same `--json` path fails until the earlier report is removed.
  Worktrees created after
  the final check, and repositories other than the one verified, are not protected. Refusing a link at the
  path is not tested end to end (creating links on Windows needs extra privileges).
- Unix interruption is exercised in CI. On Windows a process started without a console cannot be sent
  Ctrl-Break, and the end-to-end test skips in that case.
- Exit code 4 does not distinguish invalid usage from a failed run; the message on standard error does.
- The human summary is for people; tools should read the JSON report, whose schema is versioned.
