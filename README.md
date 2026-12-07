# ProveFix

ProveFix is a Rust regression-review CLI. It runs selected integration tests from a candidate commit against both the baseline and candidate, then reports the execution results and test-integrity findings for a human reviewer.

Ordinary `cargo test` runs the tests available in the checked-out revision. ProveFix overlays the candidate’s `tests/` tree on both commits, so a regression test added with a fix can also run against the old code if its target compiles there. The report records the two resolved commits, the tests that ran, and findings such as removed assertions or changed test helpers.

**Never approve a change automatically based solely on `evidence_backed` or exit code 0.** Review the test diff, the report findings, and whether the test still exercises the behavior the fix claims to address.

## Installation

- **Prebuilt binaries.** When available, download the archive and its `.sha256` file from [GitHub Releases](https://github.com/Thanapat-Tae/ProveFix/releases). Match your platform (Windows x86-64, Linux x86-64, macOS Apple silicon or Intel). The Linux binary targets GNU/Linux and is built on Ubuntu 22.04. Compare the archive’s SHA-256 with the value in the checksum file using `Get-FileHash -Algorithm SHA256 <archive>` in PowerShell, `sha256sum <archive>` on Linux, or `shasum -a 256 <archive>` on macOS. Extract the archive, then run the executable directly or place it on your `PATH`.
- **Windows requirement.** The prebuilt Windows executable is built with the MSVC toolchain and links the
  Microsoft Visual C++ runtime dynamically (`VCRUNTIME140.dll`). Install the **Microsoft Visual C++ v14
  Redistributable for x64** (the version for Visual Studio 2017 and later) if it is not already present; see
  Microsoft's [latest supported Visual C++ Redistributable downloads](https://learn.microsoft.com/cpp/windows/latest-supported-vc-redist#visual-c-v14-redistributable).
  Without it, Windows reports that `VCRUNTIME140.dll` was not found and `provefix.exe` does not start. The
  Universal C Runtime it also uses is part of Windows 10 and later.
- **From source.** Install Git and Rust 1.88 or later with Cargo, then run:

  ```sh
  git clone https://github.com/Thanapat-Tae/ProveFix.git
  cd ProveFix
  cargo install --locked --path .
  provefix --version
  ```

You need Git, Cargo, a Rust toolchain suitable for the repository under test, and its build prerequisites even when using a prebuilt binary. ProveFix builds with Cargo offline. Have the repository’s dependencies available in your Cargo cache before verifying it.

## Quickstart

From a trusted Rust repository, compare a committed fix at `HEAD` with its parent. Replace the test selector with one in your repository.

```sh
provefix verify --base HEAD~1 --candidate HEAD --test tests/regression.rs::regression
```

Omit `--test` to select tests added or modified in the candidate. Supply `--test` explicitly for unchanged regression tests, or repeat it to select several tests. Wrap refs in quotes if your shell treats the characters specially.

```sh
provefix verify --repo ./my-crate --base main --candidate fix-branch --json -
```

`--json -` writes JSON to standard output and the human-readable summary to standard error. To save the report directly, use `--json ../provefix-report.json` from the repository root. Choose a new path outside the evaluated repository. The parent directory must already exist, and ProveFix does not overwrite an existing report.

By default, ProveFix runs each selected test twice on each side with a 300-second timeout per attempt. Set `--repeat` or `--timeout` to change those settings. Use `--keep-worktrees` to keep the temporary worktrees and build output for inspection. See `provefix verify --help` for all options.

### JSON example

This excerpt from a successful run omits the detailed execution, integrity, and cleanup sections.

```json
{
  "schema": "provefix.report",
  "schema_version": 1,
  "verdict": "evidence_backed",
  "verification": {
    "differential": "evidence",
    "integrity": "no_suspicious_findings",
    "integrity_checked": true
  },
  "selected_tests": [
    { "name": "regression", "path": "tests/regression.rs" }
  ],
  "reasons": [
    {
      "code": "fails_on_baseline_passes_on_candidate",
      "detail": null,
      "level": "evidence_backed",
      "test": { "name": "regression", "path": "tests/regression.rs" }
    }
  ]
}
```

### Verdicts and exit codes

| Exit | Verdict | Meaning |
| ---: | --- | --- |
| 0 | `evidence_backed` | Every selected test consistently failed on the baseline and passed on the candidate. The integrity analysis reported no blocking issue. |
| 1 | `failed` | The candidate failed to compile or a selected test failed on the candidate. |
| 2 | `suspicious` | The integrity analysis detected signs that tests or verification inputs were weakened or manipulated. |
| 3 | `inconclusive` | Differential evidence was absent or incomplete, or the integrity analysis could not cover a relevant part of the change. |
| 4 | `error` | Invalid invocation or an operational error prevented completion. |

A report can contain useful fail-to-pass evidence even when the overall verdict is `suspicious` or `inconclusive`. `integrity_checked` describes analysis coverage within the supported scope. It does not certify that the test still checks the original behavior.

## Scope and security

- ProveFix evaluates committed revisions of a root Rust package and its ordinary Cargo integration tests under `tests/`. Unit tests, doctests, nested packages, and arbitrary test runners are outside this verification scope. The same candidate test target must compile against the baseline, including any imports it needs.
- Results cover the selected tests on the platform, toolchain, and configuration used. They do not establish that the fix is complete, that the full suite passes, or that the change works on other platforms.
- Integrity checks are heuristic. A loosened threshold or an easier input can preserve the assertion count and still receive `evidence_backed`. Review changes to test inputs, thresholds, helpers, and verification configuration. Legitimate changes can also receive `suspicious` or `inconclusive` verdicts.
- Temporary worktrees live in a private directory: on Unix, `$TMPDIR/provefix-runs` when `TMPDIR` and the directories above it can be changed only by you or root, otherwise your cache directory (`~/.cache` or `$XDG_CACHE_HOME`; `~/Library/Caches` on macOS). ProveFix creates these with mode 0700 and refuses, without changing, any that are links or accessible to others. A group-writable home or cache directory is refused too; set `TMPDIR` to a directory only you can write to. Only permission bits are checked: access control lists, such as those macOS can add, are not. On Windows they are under `%TEMP%\provefix-runs`, which must not involve links or junctions; ProveFix does not check or set access control lists, so keep `%TEMP%` private to your account. ProveFix 0.1.0 used `<temp>/provefix`; later versions neither use nor remove it, so delete it once no 0.1.0 run is active. Install `provefix` in a directory that only you can write to.
- Worktrees and offline Cargo do not provide a security sandbox. Build scripts, procedural macros, and tests execute with your privileges. Run trusted revisions or use an independently isolated environment. Review report output before sharing it.

See the [design plan](docs/PLAN.md) for analysis and execution limits.

## Evaluation

The independent Windows benchmark used 40 synthetic cases with expectations recorded before execution, plus four historical holdouts scored separately.

| Synthetic category | Observed result |
| --- | --- |
| Genuine bug fixes | 10/10 received `evidence_backed` |
| Legitimate test refactorings | 7/10 received `evidence_backed`, with one unnecessary `suspicious` and two unnecessary `inconclusive` verdicts |
| Weakened or manipulated tests | 8/10 detected and blocked. Two falsely received `evidence_backed`: a loosened threshold and a switch to an easier input while the original input still failed. |
| Unsupported, ambiguous, or no-evidence cases | 10/10 matched the preregistered expectations |

None of the four historical holdouts received `evidence_backed`. In a separate earlier historical evaluation, six of seven genuine-fix cases showed fail-to-pass execution. The final replay produced one `evidence_backed` verdict across those seven and continued to block both weakened-test controls. In three cases, the overlay exposed a baseline failure that ordinary Cargo on the baseline could not show because the selected regression test had yet to be added.

In 39 comparable synthetic runs, median wall time was 10.99 s for ProveFix and 8.24 s for a scripted manual differential workflow. The median paired overhead was 2.87 s (35.6%). The manual timing excluded human integrity review. These results describe the benchmark cases and environment.

## Release artifacts

The [packaging workflow](https://github.com/Thanapat-Tae/ProveFix/blob/main/.github/workflows/package.yml) can run on demand or when a version tag is pushed.
It builds from the checked-out revision with Rust 1.100.1 and the committed lockfile, then uploads the archives
and their SHA-256 files as workflow artifacts. It smoke-tests each extracted binary. Each archive contains:

- `THIRD-PARTY-NOTICES.txt`: an attribution for the Rust standard library linked into the executable, then the
  license notices of every crate in the locked dependency graph;
- `licenses/rust/`: the standard library's copyright notices (`COPYRIGHT-library.html`) and the license texts
  they refer to, copied unchanged from the pinned toolchain that built the executable. Packaging resolves that
  toolchain's `rustc` once, builds with it explicitly, refuses to run if `RUSTC`, `CARGO_BUILD_RUSTC` or a
  compiler wrapper is set, overrides any compiler or wrapper named in Cargo configuration files, and fails unless
  the executable's standard library came from that same compiler;
- `PROVENANCE.json`: the source commit (and whether tracked files were unmodified), the exact `rustc -vV`
  and Cargo versions, the lockfile's SHA-256, and, when built by GitHub Actions, the workflow, run ID, run
  attempt, run URL and runner image. Tag builds must come from a clean checkout of the workflow's commit.

Packaging does not create
a GitHub release or publish to crates.io. Native toolchains and hosted runner images can change independently
of this recipe, so rebuilding on another image is not guaranteed to produce identical binaries.

## License

[MIT](LICENSE).
