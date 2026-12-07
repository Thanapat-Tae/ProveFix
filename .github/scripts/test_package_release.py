"""Regression checks for package_release.py: the release must be built and described by one pinned compiler.

Unit checks always run. The end-to-end checks need the pinned toolchain for the native target and run when
RELEASE_RUST and TARGET are set (as in the packaging workflow), e.g.:

    RELEASE_RUST=1.100.1 TARGET=x86_64-pc-windows-msvc python -B -m unittest discover -s .github/scripts -v
"""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True  # Importing the script must not leave bytecode beside it.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import package_release  # noqa: E402

SCRIPT = Path(__file__).resolve().parent / "package_release.py"
PINNED_COMMIT = "a" * 40
TOOLCHAIN = package_release.Toolchain(
    name="1.0.0-x86_64-unknown-linux-gnu",
    rustc=Path("/pinned/bin/rustc"),
    cargo=Path("/pinned/bin/cargo"),
    verbose="",
    fields={"release": "1.0.0", "commit-hash": PINNED_COMMIT, "host": "x86_64-unknown-linux-gnu"},
    sysroot=Path("/pinned"),
)


class CargoEnvironment(unittest.TestCase):
    def test_rejects_every_compiler_override_from_the_caller(self):
        for name in package_release.COMPILER_OVERRIDES:
            with self.subTest(name), self.assertRaisesRegex(ValueError, name):
                package_release.cargo_environment({name: "/elsewhere/rustc"}, TOOLCHAIN, "")

    def test_binds_cargo_to_the_pinned_compiler_without_wrappers(self):
        # Cargo configuration files can set the compiler and wrappers; the environment takes precedence.
        env = package_release.cargo_environment({"PATH": "/bin", "RUSTC_WRAPPER": ""}, TOOLCHAIN, "-Cflag")
        self.assertEqual(env["RUSTC"], str(TOOLCHAIN.rustc))
        self.assertEqual(env["CARGO_BUILD_RUSTC"], str(TOOLCHAIN.rustc))
        self.assertEqual(env["RUSTUP_TOOLCHAIN"], TOOLCHAIN.name)
        for name in ("RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER",
                     "RUSTC_WORKSPACE_WRAPPER", "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"):
            self.assertEqual(env[name], "", name)
        self.assertEqual(env["CARGO_ENCODED_RUSTFLAGS"], "-Cflag")
        self.assertEqual(env["PATH"], "/bin")


class CompiledBy(unittest.TestCase):
    def test_accepts_only_the_pinned_standard_library(self):
        package_release.check_compiled_by(b"x/rustc/" + PINNED_COMMIT.encode() + b"/library/std", TOOLCHAIN)
        other = b"/rustc/" + b"b" * 40 + b"/library/std"
        for binary in (other, other + b"/rustc/" + PINNED_COMMIT.encode() + b"/", b"no standard library paths"):
            with self.subTest(binary[:20]), self.assertRaises(RuntimeError):
                package_release.check_compiled_by(binary, TOOLCHAIN)


@unittest.skipUnless(os.environ.get("RELEASE_RUST") and os.environ.get("TARGET"),
                     "set RELEASE_RUST and TARGET to run against the pinned toolchain")
class PinnedToolchain(unittest.TestCase):
    def setUp(self):
        self.repo = SCRIPT.parents[2]
        self.toolchain = package_release.resolve_toolchain(
            os.environ["RELEASE_RUST"], os.environ["TARGET"], self.repo)

    def test_resolves_one_compiler_and_reads_everything_from_it(self):
        t = self.toolchain
        self.assertTrue(t.rustc.is_absolute() and t.cargo.is_absolute())
        self.assertEqual(t.fields["release"], os.environ["RELEASE_RUST"])
        self.assertEqual(t.rustc.parent.parent, t.sysroot)
        self.assertTrue((t.sysroot / "share" / "doc" / "rust" / "COPYRIGHT-library.html").is_file())

    def test_codex_rustc_override_is_rejected_before_anything_is_built(self):
        # Codex: RUSTUP_TOOLCHAIN named the pinned release while RUSTC pointed at another compiler; Cargo built
        # with RUSTC, but the provenance and notices described the pinned one.
        other = os.environ.get("OTHER_RUSTC") or str(Path(tempfile.gettempdir()) / "other" / "rustc")
        with tempfile.TemporaryDirectory(prefix="provefix-override-") as out:
            env = dict(os.environ, RUSTC=other, RUSTUP_TOOLCHAIN=self.toolchain.name, PYTHONDONTWRITEBYTECODE="1")
            result = subprocess.run(
                [sys.executable, "-B", SCRIPT, "--target", os.environ["TARGET"], "--output", out,
                 "--rust-version", os.environ["RELEASE_RUST"]],
                cwd=self.repo, env=env, capture_output=True, text=True, timeout=600,
            )
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertIn("Compiler overrides conflict with the pinned release compiler: RUSTC", result.stderr)
            self.assertNotIn("Compiling", result.stderr)
            self.assertEqual(os.listdir(out), [])

    def test_configured_compiler_and_wrappers_are_neutralized(self):
        # A Cargo configuration file naming another compiler and wrappers does not take effect.
        with tempfile.TemporaryDirectory(prefix="provefix-config-") as directory:
            crate = Path(directory)
            (crate / "src").mkdir()
            (crate / ".cargo").mkdir()
            (crate / "Cargo.toml").write_text('[package]\nname = "probe"\nversion = "0.1.0"\nedition = "2021"\n')
            (crate / "src" / "main.rs").write_text('fn main() { let v: Vec<u8> = Vec::new(); println!("{}", v[0]); }\n')
            (crate / ".cargo" / "config.toml").write_text(
                '[build]\nrustc = "no-such-rustc"\nrustc-wrapper = "no-such-wrapper"\n'
                'rustc-workspace-wrapper = "no-such-wrapper"\n'
            )
            env = package_release.cargo_environment(os.environ, self.toolchain, "")
            subprocess.run([self.toolchain.cargo, "build", "--quiet", "--release", "--target-dir", crate / "target"],
                           cwd=crate, env=env, check=True, timeout=600)
            exe = next(p for p in (crate / "target" / "release").iterdir() if p.stem == "probe" and p.is_file()
                       and p.suffix in ("", ".exe"))
            package_release.check_compiled_by(exe.read_bytes(), self.toolchain)


if __name__ == "__main__":
    unittest.main()
