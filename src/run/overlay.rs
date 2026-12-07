//! Validate the candidate's `tests/` tree, write it into a worktree byte for byte, and verify it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread;

use crate::diff::{self, Inventory, TESTS_DIR};

/// Names Windows maps to devices, with or without an extension.
const RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM0", "COM1", "COM2", "COM3", "COM4",
    "COM5", "COM6", "COM7", "COM8", "COM9", "COM¹", "COM²", "COM³", "LPT0", "LPT1", "LPT2", "LPT3",
    "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "LPT¹", "LPT²", "LPT³",
];

/// Reject an inventory that cannot be written identically to every supported file system.
/// Returns the offending path and the reason.
pub(crate) fn validate(inventory: &Inventory) -> Result<(), (String, String)> {
    // Case-folded path → (spelling, is a directory). Two spellings, or a file and a directory, that fold to
    // the same key would land on one path of a case-insensitive file system.
    let mut seen: BTreeMap<String, (String, bool)> = BTreeMap::new();
    for (path, entry) in inventory {
        let fail = |reason: String| Err((path.clone(), reason));
        if !matches!(entry.mode.as_str(), "100644" | "100755") {
            return fail(format!(
                "mode {} is not a regular file (symlinks and submodules are not supported)",
                entry.mode
            ));
        }
        let parts: Vec<&str> = path.split('/').collect();
        if parts[0] != TESTS_DIR {
            return fail(format!("the test directory must be spelled `{TESTS_DIR}`"));
        }
        for part in &parts {
            if let Some(reason) = component_problem(part) {
                return fail(reason);
            }
        }
        for end in 1..=parts.len() {
            let spelling = parts[..end].join("/");
            let is_dir = end < parts.len();
            match seen.get(&fold(&spelling)) {
                Some((other, other_dir)) if *other != spelling || *other_dir != is_dir => {
                    return fail(format!(
                        "collides with `{other}` on a case-insensitive file system"
                    ));
                }
                Some(_) => {}
                None => {
                    seen.insert(fold(&spelling), (spelling, is_dir));
                }
            }
        }
    }
    Ok(())
}

/// Why one path component cannot be written on Windows, if it cannot.
fn component_problem(part: &str) -> Option<String> {
    if part.is_empty() || part == "." || part == ".." {
        return Some(format!("component {part:?} is not a file name"));
    }
    if let Some(c) = part
        .chars()
        .find(|c| c.is_control() || r#"<>:"\|?*"#.contains(*c))
    {
        return Some(format!(
            "component {part:?} contains {c:?}, which Windows does not allow"
        ));
    }
    if part.ends_with(['.', ' ']) {
        return Some(format!(
            "component {part:?} ends with a dot or space, which Windows drops"
        ));
    }
    let stem = part.split('.').next().unwrap_or(part).trim_end();
    if RESERVED_NAMES.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
        return Some(format!(
            "component {part:?} is a reserved Windows device name"
        ));
    }
    if part.eq_ignore_ascii_case(".git") {
        return Some(format!(
            "component {part:?} would be treated as a git directory"
        ));
    }
    if looks_like_short_name(part) {
        return Some(format!(
            "component {part:?} looks like an 8.3 short name, which can alias another file on Windows"
        ));
    }
    if let Some(c) = part.chars().find(|&c| is_ambiguous(c)) {
        return Some(format!(
            "component {part:?} contains U+{:04X}, an ambiguous combining or invisible character",
            c as u32
        ));
    }
    None
}

/// `~` followed by a digit, as in `LONGNA~1.RS`: Windows may resolve such a name to a different file.
fn looks_like_short_name(part: &str) -> bool {
    part.as_bytes()
        .windows(2)
        .any(|w| w[0] == b'~' && w[1].is_ascii_digit())
}

/// Combining marks, which normalising file systems compose differently, and invisible format characters,
/// which make different names look identical.
fn is_ambiguous(c: char) -> bool {
    matches!(c,
        '\u{0300}'..='\u{036F}'
        | '\u{1AB0}'..='\u{1AFF}'
        | '\u{1DC0}'..='\u{1DFF}'
        | '\u{20D0}'..='\u{20FF}'
        | '\u{FE20}'..='\u{FE2F}'
        | '\u{00AD}'
        | '\u{180E}'
        | '\u{200B}'..='\u{200F}'
        | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{206F}'
        | '\u{FE00}'..='\u{FE0F}'
        | '\u{FEFF}'
    )
}

/// Approximates the case folding of case-insensitive file systems. Upper-casing first also folds letters
/// such as `ſ` and the Kelvin sign onto ASCII. It may merge names Windows keeps apart (`ß` and `ss`); such an
/// over-match only rejects a run.
fn fold(s: &str) -> String {
    s.to_uppercase().to_lowercase()
}

/// Read every blob of the inventory, keyed by path.
pub(crate) fn read_blobs(
    repo: &Path,
    inventory: &Inventory,
) -> Result<BTreeMap<String, Vec<u8>>, diff::Error> {
    inventory
        .iter()
        .map(|(path, entry)| {
            let blob = diff::git_stdout(repo, &["cat-file", "blob", &entry.object])?;
            Ok((path.clone(), blob))
        })
        .collect()
}

/// Replace every root entry named `tests`, in any letter case, with exactly `blobs`.
pub(crate) fn write(
    worktree: &Path,
    blobs: &BTreeMap<String, Vec<u8>>,
    inventory: &Inventory,
) -> io::Result<()> {
    for entry in fs::read_dir(worktree)? {
        let entry = entry?;
        if !is_tests_name(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            // Does not follow symlinks or junctions inside the directory.
            fs::remove_dir_all(&path)?;
        } else {
            // A file, or a symlink or junction; directory links need `remove_dir` on Windows.
            fs::remove_file(&path).or_else(|_| fs::remove_dir(&path))?;
        }
    }
    for (rel, bytes) in blobs {
        let path = worktree.join(rel);
        fs::create_dir_all(path.parent().expect("test paths have a parent"))?;
        fs::write(&path, bytes)?;
        #[cfg(unix)]
        if inventory[rel].mode == "100755" {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        }
    }
    // File modes only matter where files have an executable bit.
    #[cfg(not(unix))]
    let _ = inventory;
    Ok(())
}

fn is_tests_name(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|n| fold(n) == TESTS_DIR)
}

/// Check that the worktree's test tree is exactly `inventory`: one root `tests` directory, no links or
/// special files, the same set of files, and the same blob ids. Returns a description of the first mismatch.
pub(crate) fn verify(repo: &Path, worktree: &Path, inventory: &Inventory) -> Result<(), String> {
    let roots: Vec<String> = fs::read_dir(worktree)
        .map_err(|e| format!("cannot list {}: {e}", worktree.display()))?
        .filter_map(Result::ok)
        .map(|e| e.file_name())
        .filter(|n| is_tests_name(n))
        .map(|n| n.to_string_lossy().into_owned())
        .collect();
    if roots != [TESTS_DIR] {
        return Err(format!(
            "expected one `{TESTS_DIR}` directory, found {roots:?}"
        ));
    }

    let mut files = BTreeMap::new();
    let mut pending = vec![(worktree.join(TESTS_DIR), TESTS_DIR.to_owned())];
    while let Some((dir, rel)) = pending.pop() {
        let meta = fs::symlink_metadata(&dir).map_err(|e| format!("cannot read {rel}: {e}"))?;
        if !meta.is_dir() {
            return Err(format!("`{rel}` is not a plain directory"));
        }
        for entry in fs::read_dir(&dir).map_err(|e| format!("cannot list {rel}: {e}"))? {
            let entry = entry.map_err(|e| format!("cannot list {rel}: {e}"))?;
            let name = entry.file_name();
            let name = name
                .to_str()
                .ok_or_else(|| format!("`{rel}` contains a name that is not Unicode: {name:?}"))?;
            let child = format!("{rel}/{name}");
            let kind = entry
                .file_type()
                .map_err(|e| format!("cannot read {child}: {e}"))?;
            if kind.is_dir() {
                pending.push((entry.path(), child));
            } else if kind.is_file() {
                files.insert(child, entry.path());
            } else {
                return Err(format!("`{child}` is a symlink, junction or special file"));
            }
        }
    }

    let expected: BTreeSet<&String> = inventory.keys().collect();
    let actual: BTreeSet<&String> = files.keys().collect();
    if let Some(extra) = actual.difference(&expected).next() {
        return Err(format!("unexpected file `{extra}`"));
    }
    if let Some(missing) = expected.difference(&actual).next() {
        return Err(format!("missing file `{missing}`"));
    }
    let paths: Vec<&PathBuf> = files.values().collect();
    let hashes =
        hash_files(repo, &paths).map_err(|e| format!("cannot hash the test files: {e}"))?;
    for ((rel, path), hash) in files.iter().zip(&hashes) {
        if *hash != inventory[rel].object {
            return Err(format!(
                "`{rel}` has content {hash}, expected {}",
                inventory[rel].object
            ));
        }
        // The executable bit, as git reads it (the owner's), where files have one.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(path)
                .map_err(|e| format!("cannot read {rel}: {e}"))?
                .permissions()
                .mode();
            let executable = mode & 0o100 != 0;
            if executable != (inventory[rel].mode == "100755") {
                return Err(format!(
                    "`{rel}` has file mode {mode:o}, expected git mode {}",
                    inventory[rel].mode
                ));
            }
        }
        #[cfg(not(unix))]
        let _ = path;
    }
    Ok(())
}

/// Blob ids of `paths` as stored, without clean filters or line-ending conversion.
fn hash_files(repo: &Path, paths: &[&PathBuf]) -> io::Result<Vec<String>> {
    let mut list = String::new();
    for path in paths {
        let path = path
            .to_str()
            .ok_or_else(|| io::Error::other(format!("path is not Unicode: {path:?}")))?;
        list.push_str(path);
        list.push('\n');
    }
    let mut child = diff::git_command(repo)
        .args(["hash-object", "--no-filters", "--stdin-paths"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Feed stdin from another thread while `wait_with_output` drains stdout and stderr, so no pipe can fill up.
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let writer = thread::spawn(move || stdin.write_all(list.as_bytes()));
    let out = child.wait_with_output()?;
    writer
        .join()
        .map_err(|_| io::Error::other("stdin writer panicked"))??;
    if !out.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ));
    }
    let hashes: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    if hashes.len() != paths.len() {
        return Err(io::Error::other(format!(
            "expected {} hashes, got {}",
            paths.len(),
            hashes.len()
        )));
    }
    Ok(hashes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::TreeEntry;

    fn inventory(paths: &[&str]) -> Inventory {
        paths
            .iter()
            .map(|p| {
                let entry = TreeEntry {
                    mode: "100644".into(),
                    object: "0".repeat(40),
                };
                ((*p).to_owned(), entry)
            })
            .collect()
    }

    fn rejects(paths: &[&str]) -> String {
        validate(&inventory(paths))
            .expect_err("should be rejected")
            .1
    }

    #[test]
    fn accepts_ordinary_layouts() {
        assert!(
            validate(&inventory(&[
                "tests/a.rs",
                "tests/common/mod.rs",
                "tests/data/x.y.txt"
            ]))
            .is_ok()
        );
    }

    #[test]
    fn rejects_case_collisions() {
        assert!(rejects(&["tests/a.rs", "tests/A.rs"]).contains("collides"));
        assert!(rejects(&["tests/Data/x", "tests/data/y"]).contains("collides"));
        // A file and a directory that fold to the same name.
        assert!(rejects(&["tests/data", "tests/DATA/y"]).contains("collides"));
        assert!(rejects(&["tests/É.rs", "tests/é.rs"]).contains("collides"));
    }

    #[test]
    fn rejects_unwritable_names() {
        assert!(rejects(&["Tests/a.rs"]).contains("spelled"));
        for name in [
            "con.rs", "NUL", "com1.txt", "lpt9", "a:b.rs", "a?.rs", "x.", "x ", "tab\t.rs", ".git",
            "GIT~1",
        ] {
            assert!(
                validate(&inventory(&[&format!("tests/{name}")])).is_err(),
                "{name:?} accepted"
            );
        }
        // Names that merely contain a reserved word are fine.
        assert!(
            validate(&inventory(&[
                "tests/console.rs",
                "tests/com10.rs",
                "tests/nul_check.rs"
            ]))
            .is_ok()
        );
    }

    #[test]
    fn rejects_ambiguous_names_conservatively() {
        // `ſ` (long s) upper-cases to `S`; Windows' case table can fold it onto `s`.
        assert!(rejects(&["tests/ſ.rs", "tests/s.rs"]).contains("collides"));
        // An 8.3 short name can alias a long name on volumes that generate short names.
        assert!(rejects(&["tests/LONGNA~1.RS"]).contains("short name"));
        assert!(rejects(&["tests/data~2/x.rs"]).contains("short name"));
        // Decomposed and invisible characters make names that look identical but differ, or that
        // normalising file systems merge.
        assert!(rejects(&["tests/e\u{301}.rs"]).contains("ambiguous"));
        assert!(rejects(&["tests/a\u{200b}.rs"]).contains("ambiguous"));
        assert!(rejects(&["tests/\u{feff}x.rs"]).contains("ambiguous"));
        // Precomposed letters and a tilde without digits are fine.
        assert!(validate(&inventory(&["tests/é.rs", "tests/a~b.rs", "tests/x~.rs"])).is_ok());
    }

    #[test]
    fn rejects_links_and_submodules() {
        for mode in ["120000", "160000", "040000"] {
            let mut inv = inventory(&["tests/a.rs"]);
            inv.get_mut("tests/a.rs").unwrap().mode = mode.into();
            assert!(validate(&inv).unwrap_err().1.contains("mode"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn verify_checks_the_executable_bit() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("provefix-overlay-mode-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("tests")).unwrap();
        let file = dir.join("tests").join("a.rs");
        fs::write(&file, "fn main() {}\n").unwrap();
        let object = String::from_utf8(
            std::process::Command::new("git")
                .args(["hash-object", "--no-filters"])
                .arg(&file)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        let with_mode = |mode: &str| {
            let mut inv = inventory(&["tests/a.rs"]);
            let entry = inv.get_mut("tests/a.rs").unwrap();
            entry.mode = mode.into();
            entry.object = object.clone();
            inv
        };
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(verify(&dir, &dir, &with_mode("100644")), Ok(()));
        assert!(
            verify(&dir, &dir, &with_mode("100755"))
                .unwrap_err()
                .contains("file mode")
        );
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(verify(&dir, &dir, &with_mode("100755")), Ok(()));
        assert!(
            verify(&dir, &dir, &with_mode("100644"))
                .unwrap_err()
                .contains("file mode")
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
