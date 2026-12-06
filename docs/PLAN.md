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

**Dependencies:** `serde_json` (reading Cargo's JSON output in `run`; also the report), `serde` (report), `syn`
(integrity), and `windows-sys` (Job Objects and the console control handler, Windows only). Each one is added only
in the step that needs it. Step 1 has no dependencies; Step 2 adds `serde_json` and `windows-sys`.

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
     temporary root.
   - Cleanup removes only those recorded paths, with `git worktree remove --force --force <path>`, and then deletes
     the run root.
   - **No global `git worktree prune`.**
   - If removal still fails, the path and the exact manual command are reported.

## Steps

1. `diff` and the fixture builder. **(done)**
2. `run`. **(done; see below)**
3. `report`. **(done; see below)**
4. `integrity`.
5. CLI and JSON.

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
- **Worktrees.** One run-unique directory under `%TEMP%\provefix` (or `$TMPDIR/provefix`). Worktrees are
  created with `--detach --lock`, with an empty hooks directory (no `post-checkout`), `core.autocrlf=false`,
  `core.fsmonitor=false` and `submodule.recurse=false`.
- **Overlay.** Every root entry named `tests` in any letter case is deleted, and the candidate's blobs are
  written byte for byte, without checkout filters or line-ending conversion. The overlay is verified:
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
- **Unix.** The Unix process-group, signal and executable-bit code is not compiled or tested in this Windows
  environment. A descendant that calls `setsid` leaves the process group and survives. Its open pipes are then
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
  - `Integrity::NotPerformed` is used until Step 4.
  - `Integrity::Performed(Vec<Finding>)` is the interface Step 4 fills. A finding has a stable `code`, a
    `severity` (`info` or `suspicious`), an optional `path` and a `message`.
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
  - Suspicious integrity findings give `suspicious`.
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
  - `verification.integrity` is `not_performed`, `no_suspicious_findings` or `suspicious_findings`.
  - `verification.integrity_verified` is a boolean.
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
- Without integrity checks (until Step 4) a weakened test can still produce `evidence_backed`. The report says
  so in its limitations, but the verdict does not take it into account.
- A candidate test that crashes, times out or does not run is `inconclusive`, not `failed`, as the plan
  specifies.
- A test run cut short by an interruption is not recorded in `partial_execution`; only completed runs are.
- Output tails are lossy UTF-8 and limited to 8 KiB per stream. Build diagnostics are kept in full in the
  JSON, but only the first one goes into the reason detail.
