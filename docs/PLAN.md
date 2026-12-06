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

**Dependencies:** `serde` and `serde_json` (report), `syn` (integrity), and `windows-sys` (Job Objects, Windows only).
Each one is added only in the step that needs it. Step 1 has no dependencies.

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

1. `diff` and the fixture builder. **(this step)**
2. `run`.
3. `report`.
4. `integrity`.
5. CLI and JSON.

Each step ends with formatting, Clippy and tests, and is reviewed before the next one starts.
