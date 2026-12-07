"""Build and package a native Cargo release, then smoke-test the archive."""

import argparse
import collections
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tarfile
import tempfile
import zipfile


def dependency_notices(packages):
    lines = ["License notices from the locked dependency graph", ""]
    dependencies = sorted(
        (package for package in packages if package["source"] is not None),
        key=lambda package: (package["name"], package["version"]),
    )
    for package in dependencies:
        root = Path(package["manifest_path"]).parent
        notices = sorted(
            path for path in root.iterdir()
            if path.is_file()
            and path.name.upper().startswith(("LICENSE", "COPYING", "NOTICE", "UNLICENSE", "COPYRIGHT"))
        )
        if not notices:
            raise ValueError(f"No license notices found for {package['name']} {package['version']}")
        lines.append(f"{package['name']} {package['version']} ({package['license']})")
        for notice in notices:
            lines.extend((f"--- {notice.name} ---", notice.read_text(encoding="utf-8"), ""))
    return "\n".join(lines).encode("utf-8")


def run(command, repo, env=None):
    return subprocess.check_output(command, cwd=repo, env=env, text=True).strip()


# Settings that make Cargo compile with something other than the `rustc` it is given, or through a wrapper that
# can substitute one. Set by the caller, they conflict with the pinned compiler: packaging refuses to run.
COMPILER_OVERRIDES = (
    "RUSTC",
    "CARGO_BUILD_RUSTC",
    "RUSTC_WRAPPER",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
)

Toolchain = collections.namedtuple("Toolchain", "name rustc cargo verbose fields sysroot")


def resolve_toolchain(rust_version, target, repo):
    """The pinned toolchain's own `rustc` and `cargo` executables, resolved once by absolute path.

    Version, commit, host and sysroot are all read from that one `rustc`; the build is then bound to it, so
    the provenance and notices describe the compiler that actually built the archive.
    """
    name = f"{rust_version}-{target}"
    rustc = Path(run(["rustup", "which", "--toolchain", name, "rustc"], repo)).resolve(strict=True)
    cargo = Path(run(["rustup", "which", "--toolchain", name, "cargo"], repo)).resolve(strict=True)
    verbose = run([rustc, "-vV"], repo)
    fields = dict(line.split(": ", 1) for line in verbose.splitlines()[1:] if ": " in line)
    if fields.get("release") != rust_version:
        raise ValueError(f"Expected Rust {rust_version}, but {rustc} reports {fields.get('release')}")
    if fields.get("host") != target:
        raise ValueError(f"Expected a native {target} compiler, but {rustc} is for {fields.get('host')}")
    if not re.fullmatch(r"[0-9a-f]{40}", fields.get("commit-hash", "")):
        raise ValueError(f"{rustc} reports no commit hash")
    sysroot = Path(run([rustc, "--print", "sysroot"], repo)).resolve(strict=True)
    if rustc.parent.parent != sysroot:
        raise ValueError(f"{rustc} is not inside its sysroot {sysroot}")
    return Toolchain(name, rustc, cargo, verbose, fields, sysroot)


def cargo_environment(environ, toolchain, rustflags):
    """The environment for Cargo, bound to `toolchain`.

    Compiler overrides already in `environ` are rejected. Cargo configuration files can set the same things
    (`build.rustc`, `build.rustc-wrapper`, `build.rustc-workspace-wrapper`), and environment variables take
    precedence over them, so the result pins `RUSTC` and disables both wrappers.
    """
    conflicts = [name for name in COMPILER_OVERRIDES if environ.get(name)]
    if conflicts:
        raise ValueError(
            "Compiler overrides conflict with the pinned release compiler: " + ", ".join(conflicts)
            + ". Unset them to package a release."
        )
    env = dict(environ)
    env.update(
        RUSTUP_TOOLCHAIN=toolchain.name,
        RUSTC=str(toolchain.rustc),
        CARGO_BUILD_RUSTC=str(toolchain.rustc),
        RUSTC_WRAPPER="",
        CARGO_BUILD_RUSTC_WRAPPER="",
        RUSTC_WORKSPACE_WRAPPER="",
        CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER="",
        CARGO_ENCODED_RUSTFLAGS=rustflags,
    )
    return env


def check_compiled_by(binary, toolchain):
    """The standard library linked into `binary` must be the pinned compiler's: its sources are embedded as
    `/rustc/<commit-hash>/...`, and no other compiler's may appear."""
    found = {commit.decode() for commit in re.findall(rb"/rustc/([0-9a-f]{40})/", binary)}
    expected = toolchain.fields["commit-hash"]
    if found != {expected}:
        raise RuntimeError(
            f"The executable embeds standard library sources from rustc commits {sorted(found)}, "
            f"not only the pinned {toolchain.fields['release']} ({expected})"
        )


def toolchain_notices(stem, toolchain):
    """The standard library's copyright notices and the license texts they name, from the building toolchain.

    The Rust standard library (and the crates it depends on) is linked into the executable. The `rustc`
    component installs its notices under `share/doc/rust`: `COPYRIGHT-library.html` covers the standard library
    and its dependencies, and `licenses/` holds the license texts it refers to.
    """
    docs = toolchain.sysroot / "share" / "doc" / "rust"
    library = docs / "COPYRIGHT-library.html"
    if not library.is_file():
        raise ValueError(f"The toolchain has no standard library notice at {library}")
    notice = library.read_bytes()
    text = re.sub(r"<[^>]+>", " ", notice.decode("utf-8"))
    licenses = sorted(
        path for path in (docs / "licenses").glob("*.txt")
        if re.search(rf"(?<![\w.-]){re.escape(path.stem)}(?![\w.-])", text)
    )
    names = {path.stem for path in licenses}
    if not {"Apache-2.0", "MIT"} <= names:
        raise ValueError(f"Standard library license texts missing from {docs / 'licenses'}: found {sorted(names)}")
    prefix = f"{stem}/licenses/rust"
    members = [(f"{prefix}/COPYRIGHT-library.html", notice, 0o644)]
    members += [(f"{prefix}/{path.name}", path.read_bytes(), 0o644) for path in licenses]
    attribution = "\n".join((
        "The Rust standard library",
        "",
        f"This executable links the Rust standard library and its dependencies from Rust {toolchain.fields['release']}",
        f"(rustc commit {toolchain.fields['commit-hash']}, host {toolchain.fields['host']}).",
        "The Rust standard library is dual-licensed under the Apache License, Version 2.0 and the MIT license;",
        "its copyrights are retained by their contributors. The complete copyright notices for the standard",
        "library and the crates it depends on are in licenses/rust/COPYRIGHT-library.html, copied unchanged from",
        "that toolchain, and the license texts it refers to are next to it:",
        *(f"  licenses/rust/{path.name}" for path in licenses),
        "",
        "",
    )).encode("utf-8")
    return members, attribution


def provenance(repo, args, version, toolchain, cargo_env, lockfile):
    """Where the archive comes from: the source commit and, when built by GitHub Actions, the workflow run."""
    commit = run(["git", "rev-parse", "HEAD"], repo)
    clean = run(["git", "status", "--porcelain", "--untracked-files=no"], repo) == ""
    env = os.environ
    if env.get("GITHUB_SHA") and env["GITHUB_SHA"] != commit:
        raise ValueError(f"Checked-out commit {commit} is not the workflow commit {env['GITHUB_SHA']}")
    if args.tag is not None and not clean:
        raise ValueError("Release archives for a tag must be built from a clean checkout")
    workflow_run = None
    if env.get("GITHUB_ACTIONS") == "true":
        server, repository, run_id = env["GITHUB_SERVER_URL"], env["GITHUB_REPOSITORY"], env["GITHUB_RUN_ID"]
        workflow_run = {
            "repository": f"{server}/{repository}",
            "workflow": env.get("GITHUB_WORKFLOW"),
            "workflow_ref": env.get("GITHUB_WORKFLOW_REF"),
            "event": env.get("GITHUB_EVENT_NAME"),
            "ref": env.get("GITHUB_REF"),
            "run_id": run_id,
            "run_attempt": env.get("GITHUB_RUN_ATTEMPT"),
            "url": f"{server}/{repository}/actions/runs/{run_id}",
            "runner": {
                "os": env.get("RUNNER_OS"),
                "arch": env.get("RUNNER_ARCH"),
                "image": env.get("ImageOS"),
                "image_version": env.get("ImageVersion"),
            },
        }
    record = {
        "name": "provefix",
        "version": version,
        "target": args.target,
        "tag": args.tag,
        "source": {"commit": commit, "tracked_files_clean": clean},
        "workflow_run": workflow_run,
        "toolchain": {
            "name": toolchain.name,
            "rustc": toolchain.verbose,
            "cargo": run([toolchain.cargo, "--version"], repo, cargo_env),
            "standard_library_commit_in_executable": toolchain.fields["commit-hash"],
        },
        "lockfile_sha256": hashlib.sha256(lockfile).hexdigest(),
    }
    return (json.dumps(record, indent=2) + "\n").encode("utf-8")


def write_archive(archive, members):
    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive, "w") as output:
            for name, contents, mode in members:
                entry = zipfile.ZipInfo(name)
                entry.create_system = 3
                entry.external_attr = (0o100000 | mode) << 16
                output.writestr(entry, contents, compress_type=zipfile.ZIP_DEFLATED)
        return

    with archive.open("wb") as raw:
        with gzip.GzipFile(filename="", fileobj=raw, mode="wb", mtime=0) as compressed:
            with tarfile.open(fileobj=compressed, mode="w") as output:
                for name, contents, mode in members:
                    entry = tarfile.TarInfo(name)
                    entry.mode = mode
                    entry.size = len(contents)
                    output.addfile(entry, io.BytesIO(contents))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, choices=(
        "x86_64-pc-windows-msvc",
        "x86_64-unknown-linux-gnu",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
    ))
    parser.add_argument("--target-dir", type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--tag")
    parser.add_argument("--rust-version", required=True,
                        help="The pinned Rust release, e.g. 1.100.1; its toolchain for --target must be installed")
    args = parser.parse_args()

    repo = Path(__file__).resolve().parents[2]
    toolchain = resolve_toolchain(args.rust_version, args.target, repo)
    target_dir = args.target_dir.resolve() if args.target_dir else repo / "target"
    cargo_home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")).resolve()
    cargo_env = cargo_environment(os.environ, toolchain, "\x1f".join((
        f"--remap-path-prefix={repo}=/provefix",
        f"--remap-path-prefix={cargo_home}=/cargo",
        f"--remap-path-prefix={target_dir}=/target",
    )))
    metadata = json.loads(run(
        [toolchain.cargo, "metadata", "--format-version", "1", "--locked", "--offline"], repo, cargo_env,
    ))
    version = next(
        package["version"] for package in metadata["packages"]
        if Path(package["manifest_path"]).resolve() == repo / "Cargo.toml"
    )
    if not re.fullmatch(r"\d+\.\d+\.\d+", version):
        raise ValueError(f"Expected a release version, got {version}")
    if args.tag is not None and args.tag != f"v{version}":
        raise ValueError(f"Tag {args.tag} does not match Cargo version {version}")

    windows = args.target.endswith("-windows-msvc")
    binary_name = "provefix.exe" if windows else "provefix"
    subprocess.run(
        [toolchain.cargo, "build", "--release", "--locked", "--offline",
         "--target", args.target, "--target-dir", target_dir],
        cwd=repo, env=cargo_env, check=True,
    )
    binary = target_dir / args.target / "release" / binary_name
    check_compiled_by(binary.read_bytes(), toolchain)
    stem = f"provefix-v{version}-{args.target}"
    args.output.mkdir(parents=True, exist_ok=True)
    archive = args.output / (stem + (".zip" if windows else ".tar.gz"))
    rust_members, attribution = toolchain_notices(stem, toolchain)
    notices = attribution + dependency_notices(metadata["packages"])
    lockfile = (repo / "Cargo.lock").read_bytes()
    members = [
        (f"{stem}/{binary_name}", binary.read_bytes(), 0o755),
        (f"{stem}/LICENSE", (repo / "LICENSE").read_bytes(), 0o644),
        (f"{stem}/README.md", (repo / "README.md").read_bytes(), 0o644),
        (f"{stem}/docs/PLAN.md", (repo / "docs" / "PLAN.md").read_bytes(), 0o644),
        (f"{stem}/THIRD-PARTY-NOTICES.txt", notices, 0o644),
        *rust_members,
        (f"{stem}/PROVENANCE.json", provenance(repo, args, version, toolchain, cargo_env, lockfile), 0o644),
    ]
    write_archive(archive, members)

    # Extract only our own archive into a fresh directory, then run the packaged executable.
    with tempfile.TemporaryDirectory(prefix="provefix-package-") as directory:
        shutil.unpack_archive(archive, directory)
        # Every member, notices and provenance included, must come out exactly as packaged.
        for name, contents, _ in members:
            extracted = Path(directory) / name
            if not extracted.is_file() or extracted.read_bytes() != contents:
                raise RuntimeError(f"Archive member {name} is missing or differs after extraction")
        binary = Path(directory) / stem / binary_name
        version_output = subprocess.check_output([binary, "--version"], text=True, timeout=30)
        help_output = subprocess.check_output([binary, "--help"], text=True, timeout=30)
        if version_output.strip() != f"provefix {version}" or "provefix verify --base" not in help_output:
            raise RuntimeError("Packaged executable returned unexpected version or help output")

    checksum = hashlib.sha256(archive.read_bytes()).hexdigest()
    archive.with_name(archive.name + ".sha256").write_bytes(
        f"{checksum}  {archive.name}\n".encode("ascii")
    )
    print(f"Packaged and smoke-tested {archive.name}")


if __name__ == "__main__":
    main()
