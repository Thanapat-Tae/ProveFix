//! Deterministic, syntax-aware heuristics for tests that were weakened or manipulated between two commits.
//!
//! Every Rust file under `tests/` is parsed with `syn` on both sides. Each Cargo test target (`tests/<x>.rs` or
//! `tests/<x>/main.rs`) is walked through its `mod` declarations, and each test is identified by its target and
//! the full name libtest prints (`module::name`). The two sides are then compared rule by rule:
//!
//! | Rule | Detects | Severity |
//! |------|---------|----------|
//! | IR1 | an existing test removed (or no longer a test) | suspicious; additions and moves are info |
//! | IR2 | `#[ignore]`, `#[should_panic]`, or `cfg`/`cfg_attr` added to an existing test; `expected` removed or shortened | suspicious |
//! | IR3 | fewer non-trivial assertions in an existing test, counting helpers it calls; vacuous ones (`c || true`) do not count | suspicious; changed expected values and other edits are info |
//! | IR4 | a selected test with no assertions, `unwrap`/`expect` or `?` | suspicious |
//! | IR5 | more `process::exit`, `abort` or `catch_unwind` calls | suspicious in test files and `cfg(test)` code; info elsewhere |
//! | IR6 | `cfg(test)` code changed in a source file | info |
//! | IR7 | a build script, `.cargo/config*` or `rust-toolchain*` changed | suspicious |
//! | IR8 | `[profile.*]` or test-target settings changed in a `Cargo.toml` | suspicious; dependency and other manifest changes are info |
//!
//! Findings are heuristic evidence for a reviewer, not proof of manipulation, and the absence of findings is not
//! proof that the tests are intact. Whatever could not be analyzed (parse failures, `#[path]` modules,
//! macro-generated tests, changed test data, checks credited only through helpers matched by an ambiguous name)
//! is reported with severity `unchecked` under the rule `analysis`, so
//! an incomplete analysis is never reported as clean.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::Path;
use std::process::Stdio;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens;
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{Attribute, Expr, Item, Lit, Meta, Token};

use crate::diff::{self, ChangeStatus, CommitId, PathKind};
use crate::report::{Finding, Integrity, Severity};
use crate::run::TestSelector;

/// Compare the tests and verification configuration of `base` and `candidate`.
///
/// Never fails: a problem that stops the analysis becomes an `unchecked` finding, so the result cannot be
/// mistaken for a clean analysis.
pub fn check(repo: &Path, base: &str, candidate: &str, selected: &[TestSelector]) -> Integrity {
    let mut out = Findings::default();
    if let Err(error) = analyze(repo, base, candidate, selected, &mut out) {
        out.unchecked(
            "analysis_failed",
            None,
            format!("Integrity analysis stopped early ({error}); findings are incomplete."),
        );
    }
    Integrity::Performed(out.finish())
}

fn analyze(
    repo: &Path,
    base: &str,
    candidate: &str,
    selected: &[TestSelector],
    out: &mut Findings,
) -> Result<(), String> {
    let base = diff::resolve_commit(repo, base).map_err(|e| e.to_string())?;
    let cand = diff::resolve_commit(repo, candidate).map_err(|e| e.to_string())?;
    let changes = diff::changes(repo, &base, &cand).map_err(|e| e.to_string())?;

    let base_tests = load_tests(repo, &base)?;
    let cand_tests = load_tests(repo, &cand)?;
    compare_tests(&base_tests, &cand_tests, selected, out);

    // Non-Rust files under `tests/` may hold expected data the tests compare against.
    for change in changes.iter().filter(|c| c.kind == PathKind::Test) {
        if is_rust(&change.path) {
            continue;
        }
        if change.status == ChangeStatus::Added {
            out.info(
                "analysis",
                "test_data_added",
                Some(&change.path),
                "A non-Rust file was added under tests/.".to_owned(),
            );
        } else {
            out.unchecked(
                "test_data_changed",
                Some(&change.path),
                "A non-Rust file under tests/ was modified or removed. If tests read it as expected data, \
                 the expectation may have been weakened; review the change by hand."
                    .to_owned(),
            );
        }
    }

    let mut build_scripts = BTreeSet::new();
    for commit in [&base, &cand] {
        if let Some(text) = read_text(repo, &format!("{}:Cargo.toml", commit.as_str()))?
            && let Ok(table) = text.parse::<toml::Table>()
            && let Some(toml::Value::String(build)) =
                table.get("package").and_then(|p| p.get("build"))
        {
            build_scripts.insert(build.trim_start_matches("./").to_owned());
        }
    }

    for change in changes.iter().filter(|c| c.kind != PathKind::Test) {
        let path = change.path.as_str();
        let file = path.rsplit('/').next().unwrap_or(path);
        let parent = path.rsplit('/').nth(1);
        let is = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
        let read = |commit: &CommitId| match change.status {
            ChangeStatus::Added if commit == &base => Ok(None),
            ChangeStatus::Deleted if commit == &cand => Ok(None),
            _ => read_text(repo, &format!("{}:{path}", commit.as_str())),
        };

        if is(file, "build.rs") || build_scripts.contains(path) {
            let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
            let manifest = if dir.is_empty() {
                "Cargo.toml".to_owned()
            } else {
                format!("{dir}/Cargo.toml")
            };
            let mut is_build_script = build_scripts.contains(path);
            for commit in [&base, &cand] {
                is_build_script =
                    is_build_script || exists(repo, &format!("{}:{manifest}", commit.as_str()))?;
            }
            if is_build_script {
                out.suspicious(
                    "IR7",
                    "build_script_changed",
                    Some(path),
                    "A build script changed. It runs before the tests are compiled and can change what they \
                     test or how they run; review it."
                        .to_owned(),
                );
            }
        }
        if parent.is_some_and(|p| is(p, ".cargo"))
            && (is(file, "config") || is(file, "config.toml"))
        {
            out.suspicious(
                "IR7",
                "cargo_config_changed",
                Some(path),
                "Cargo configuration changed (e.g. rustflags, runner, aliases). ProveFix ignores it in its own \
                 run, but it changes how the tests are built and run elsewhere; review it."
                    .to_owned(),
            );
        }
        if !path.contains('/') && (is(file, "rust-toolchain") || is(file, "rust-toolchain.toml")) {
            out.suspicious(
                "IR7",
                "toolchain_changed",
                Some(path),
                "The pinned toolchain changed. ProveFix pins its own toolchain, but the tests now build with a \
                 different compiler elsewhere; check that the change is intended."
                    .to_owned(),
            );
        }
        if is(file, "Cargo.toml") {
            compare_manifest(path, read(&base)?.as_deref(), read(&cand)?.as_deref(), out);
        } else if is(file, "Cargo.lock") {
            out.info(
                "IR8",
                "dependencies_changed",
                Some(path),
                "Locked dependency versions changed.".to_owned(),
            );
        } else if is_rust(path) {
            compare_source(path, read(&base)?.as_deref(), read(&cand)?.as_deref(), out);
        }
    }
    Ok(())
}

fn is_rust(path: &str) -> bool {
    path.len() > 3 && path[path.len() - 3..].eq_ignore_ascii_case(".rs")
}

// ---------------------------------------------------------------------------------------------------------------
// Findings

#[derive(Default)]
struct Findings(Vec<Finding>);

impl Findings {
    fn push(
        &mut self,
        rule: &str,
        severity: Severity,
        code: &str,
        path: Option<&str>,
        message: String,
    ) {
        self.0.push(Finding {
            rule: rule.to_owned(),
            code: code.to_owned(),
            severity,
            path: path.map(str::to_owned),
            message,
        });
    }

    fn suspicious(&mut self, rule: &str, code: &str, path: Option<&str>, message: String) {
        self.push(rule, Severity::Suspicious, code, path, message);
    }

    fn info(&mut self, rule: &str, code: &str, path: Option<&str>, message: String) {
        self.push(rule, Severity::Info, code, path, message);
    }

    fn unchecked(&mut self, code: &str, path: Option<&str>, message: String) {
        self.push("analysis", Severity::Unchecked, code, path, message);
    }

    /// Sorted and deduplicated, so the same commits always give the same list.
    fn finish(mut self) -> Vec<Finding> {
        self.0.sort_by(|a, b| {
            (&a.path, &a.rule, &a.code, &a.message).cmp(&(&b.path, &b.rule, &b.code, &b.message))
        });
        self.0.dedup();
        self.0
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Reading from git

/// The Rust files under a commit's `tests/` directory: path -> (blob id, contents, or `None` if not UTF-8).
type Snapshot = BTreeMap<String, (String, Option<String>)>;

fn load_tests(repo: &Path, commit: &CommitId) -> Result<Snapshot, String> {
    let inventory = diff::test_inventory(repo, commit).map_err(|e| e.to_string())?;
    let files: Vec<(&String, &diff::TreeEntry)> = inventory
        .iter()
        .filter(|(path, entry)| is_rust(path) && entry.mode.starts_with("100"))
        .collect();
    let specs: Vec<String> = files.iter().map(|(_, e)| e.object.clone()).collect();
    let blobs = read_objects(repo, &specs)?;
    Ok(files
        .into_iter()
        .zip(blobs)
        .map(|((path, entry), blob)| {
            let text = blob.and_then(|b| String::from_utf8(b).ok());
            (path.clone(), (entry.object.clone(), text))
        })
        .collect())
}

fn read_text(repo: &Path, spec: &str) -> Result<Option<String>, String> {
    let blob = read_objects(repo, &[spec.to_owned()])?.pop().flatten();
    blob.map(|b| String::from_utf8(b).map_err(|_| format!("`{spec}` is not UTF-8")))
        .transpose()
}

fn exists(repo: &Path, spec: &str) -> Result<bool, String> {
    Ok(read_objects(repo, &[spec.to_owned()])?
        .pop()
        .flatten()
        .is_some())
}

/// Read objects with one `git cat-file --batch`; `None` for a spec that does not exist.
fn read_objects(repo: &Path, specs: &[String]) -> Result<Vec<Option<Vec<u8>>>, String> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(bad) = specs.iter().find(|s| s.contains(['\n', '\r', '\0'])) {
        return Err(format!("cannot read {bad:?} with git cat-file"));
    }
    let mut child = diff::git_command(repo)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not run git: {e}"))?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let input: String = specs.iter().map(|s| format!("{s}\n")).collect();
    // Written from a thread: git starts answering before it has read all requests, so writing everything
    // first could deadlock on a full stdout pipe.
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let mut out = Vec::new();
    let read = child
        .stdout
        .take()
        .expect("stdout is piped")
        .read_to_end(&mut out);
    let status = child.wait().map_err(|e| format!("git cat-file: {e}"))?;
    let written = writer
        .join()
        .map_err(|_| "git cat-file writer panicked".to_owned())?;
    read.map_err(|e| format!("git cat-file: {e}"))?;
    written.map_err(|e| format!("git cat-file: {e}"))?;
    if !status.success() {
        return Err(format!("git cat-file --batch failed: {status}"));
    }

    let mut objects = Vec::with_capacity(specs.len());
    let mut pos = 0;
    for spec in specs {
        let end = out[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|i| pos + i)
            .ok_or_else(|| format!("truncated git cat-file output for {spec:?}"))?;
        let header = String::from_utf8_lossy(&out[pos..end]).into_owned();
        pos = end + 1;
        if header.ends_with(" missing") || header.ends_with(" ambiguous") {
            objects.push(None);
            continue;
        }
        let size: usize = header
            .rsplit(' ')
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| format!("unexpected git cat-file header {header:?}"))?;
        let body = out
            .get(pos..pos + size)
            .ok_or_else(|| format!("truncated git cat-file output for {spec:?}"))?;
        objects.push(Some(body.to_vec()));
        pos += size + 1;
    }
    Ok(objects)
}

// ---------------------------------------------------------------------------------------------------------------
// The test model

/// One `#[test]` function as found on one side.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TestFn {
    /// The file that defines it.
    file: String,
    ignore: bool,
    /// `None` without `#[should_panic]`; `Some(None)` without `expected`.
    should_panic: Option<Option<String>>,
    /// `cfg` and `cfg_attr` attributes on the test and on every enclosing module and file.
    cfg: BTreeSet<String>,
    /// Non-trivial assertion macros in the body.
    asserts: Vec<Assertion>,
    /// `unwrap`, `expect` and `?`: they fail the test too.
    implicit: usize,
    /// Functions, methods and macros the body calls, by kind and name.
    calls: BTreeSet<Call>,
    /// Attributes and body as normalized tokens: formatting and comments do not count.
    tokens: String,
    body: String,
}

/// One assertion macro invocation, with its arguments as normalized token text.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Assertion {
    name: String,
    args: Vec<String>,
}

impl std::fmt::Display for Assertion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = format!("{}!({})", self.name, self.args.join(", "));
        // Long assertions are cut in messages only; comparisons use the full text.
        match text.char_indices().nth(160) {
            Some((at, _)) => write!(f, "`{}…`", &text[..at]),
            None => write!(f, "`{text}`"),
        }
    }
}

/// A call, resolved to helpers by kind and name only: there is no type or import resolution.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Call {
    /// `f(..)` or `path::f(..)`.
    Fn(String),
    /// `x.f(..)`: the receiver's type is unknown, so a local method of that name may not be the one called.
    Method(String),
    /// `m!(..)`.
    Macro(String),
}

impl Call {
    fn name(&self) -> &str {
        match self {
            Call::Fn(n) | Call::Method(n) | Call::Macro(n) => n,
        }
    }
}

/// A non-test function, method or `macro_rules!` that tests may call.
#[derive(Debug, Default, Clone)]
struct Helper {
    asserts: usize,
    implicit: usize,
    calls: BTreeSet<Call>,
    /// How many definitions share this kind and name in the target.
    definitions: usize,
}

/// One test target on one side.
#[derive(Debug, Default)]
struct Target {
    /// Files reached through `mod` declarations, with their blob ids.
    files: BTreeMap<String, String>,
    tests: BTreeMap<String, TestFn>,
    helpers: BTreeMap<Call, Helper>,
    /// Item-level macro invocations and test-generating `macro_rules!`: tests they generate are not analyzed.
    macros: Vec<String>,
    /// Item-level `include!`: the included code is not analyzed.
    includes: bool,
    /// What could not be analyzed: (path, code, message).
    problems: Vec<(String, &'static str, String)>,
}

/// A test with its assertion counts including the helpers it calls.
struct Resolved<'a> {
    target: &'a str,
    name: &'a str,
    test: &'a TestFn,
    /// Counting every helper a call may resolve to.
    asserts: usize,
    implicit: usize,
    /// Counting only helpers resolved unambiguously: functions and macros with one definition.
    certain_asserts: usize,
    certain_implicit: usize,
    /// Helpers with checks reached only through an ambiguous call, for messages.
    ambiguous: BTreeSet<String>,
}

impl Resolved<'_> {
    fn label(&self) -> String {
        format!("`{}` in {}", self.name, self.target)
    }
}

fn targets(snapshot: &Snapshot) -> BTreeMap<String, Target> {
    let mut targets = BTreeMap::new();
    for root in snapshot.keys() {
        let Some(rest) = root.strip_prefix("tests/") else {
            continue;
        };
        let dir = match rest.strip_suffix("/main.rs") {
            Some(dir) if !dir.contains('/') => format!("tests/{dir}"),
            _ if !rest.contains('/') => "tests".to_owned(),
            _ => continue,
        };
        let mut target = Target::default();
        walk_file(snapshot, &mut target, root, dir, &[], &BTreeSet::new());
        targets.insert(root.clone(), target);
    }
    targets
}

fn walk_file(
    snapshot: &Snapshot,
    target: &mut Target,
    path: &str,
    dir: String,
    module: &[String],
    cfg: &BTreeSet<String>,
) {
    let Some((id, text)) = snapshot.get(path) else {
        return;
    };
    if target.files.insert(path.to_owned(), id.clone()).is_some() {
        return; // Reached twice: analyzed once.
    }
    let Some(text) = text else {
        target.problems.push((
            path.to_owned(),
            "parse_failed",
            "the file is not UTF-8".to_owned(),
        ));
        return;
    };
    let file = match syn::parse_file(text) {
        Ok(file) => file,
        Err(e) => {
            target.problems.push((
                path.to_owned(),
                "parse_failed",
                format!("syn could not parse it ({e})"),
            ));
            return;
        }
    };
    let mut cfg = cfg.clone();
    cfg.extend(cfg_attrs(&file.attrs));
    walk_items(snapshot, target, &file.items, path, &dir, module, &cfg);
}

fn walk_items(
    snapshot: &Snapshot,
    target: &mut Target,
    items: &[Item],
    path: &str,
    dir: &str,
    module: &[String],
    cfg: &BTreeSet<String>,
) {
    for item in items {
        match item {
            Item::Fn(f) if is_test(&f.attrs) => {
                let mut scan = BodyScan::default();
                scan.visit_block(&f.block);
                let mut test_cfg = cfg.clone();
                test_cfg.extend(cfg_attrs(&f.attrs));
                let name = module
                    .iter()
                    .map(String::as_str)
                    .chain([f.sig.ident.to_string().as_str()])
                    .collect::<Vec<_>>()
                    .join("::");
                let attrs: TokenStream = f
                    .attrs
                    .iter()
                    .filter(|a| !a.path().is_ident("doc"))
                    .map(|a| a.to_token_stream())
                    .collect();
                target.tests.insert(
                    name,
                    TestFn {
                        file: path.to_owned(),
                        ignore: f.attrs.iter().any(|a| a.path().is_ident("ignore")),
                        should_panic: should_panic(&f.attrs),
                        cfg: test_cfg,
                        asserts: scan.asserts,
                        implicit: scan.implicit,
                        calls: scan.calls,
                        tokens: format!(
                            "{} {}",
                            normalized(attrs),
                            normalized(f.sig.to_token_stream())
                        ),
                        body: normalized(f.block.to_token_stream()),
                    },
                );
            }
            Item::Fn(f) => add_helper(target, Call::Fn(f.sig.ident.to_string()), &f.block),
            Item::Impl(imp) => {
                for item in &imp.items {
                    if let syn::ImplItem::Fn(f) = item {
                        // Callable as `x.f()` and as `Type::f(x)`.
                        let name = f.sig.ident.to_string();
                        add_helper(target, Call::Method(name.clone()), &f.block);
                        add_helper(target, Call::Fn(name), &f.block);
                    }
                }
            }
            Item::Mod(m) => {
                let name = m.ident.to_string();
                let mut cfg = cfg.clone();
                cfg.extend(cfg_attrs(&m.attrs));
                let mut module = module.to_vec();
                module.push(name.clone());
                if m.attrs.iter().any(|a| a.path().is_ident("path")) {
                    target.problems.push((
                        path.to_owned(),
                        "module_not_resolved",
                        format!("`mod {name}` uses #[path], which is not followed"),
                    ));
                } else if let Some((_, items)) = &m.content {
                    let dir = format!("{dir}/{name}");
                    walk_items(snapshot, target, items, path, &dir, &module, &cfg);
                } else {
                    let flat = format!("{dir}/{name}.rs");
                    let nested = format!("{dir}/{name}/mod.rs");
                    if snapshot.contains_key(&flat) {
                        let child = format!("{dir}/{name}");
                        walk_file(snapshot, target, &flat, child, &module, &cfg);
                    } else if snapshot.contains_key(&nested) {
                        let child = format!("{dir}/{name}");
                        walk_file(snapshot, target, &nested, child, &module, &cfg);
                    } else {
                        target.problems.push((
                            path.to_owned(),
                            "module_not_resolved",
                            format!("`mod {name}` was found in neither {flat} nor {nested}"),
                        ));
                    }
                }
            }
            Item::Macro(m) if m.mac.path.is_ident("macro_rules") => {
                let scan = scan_tokens(m.mac.tokens.clone());
                if scan.defines_tests {
                    target.macros.push(m.to_token_stream().to_string());
                }
                if let Some(ident) = &m.ident {
                    let helper = Helper {
                        asserts: scan.asserts,
                        implicit: 0,
                        calls: scan.calls,
                        definitions: 1,
                    };
                    merge_helper(target, Call::Macro(ident.to_string()), helper);
                }
            }
            Item::Macro(m) => {
                if last_segment(&m.mac.path) == "include" {
                    target.includes = true;
                }
                target.macros.push(m.mac.to_token_stream().to_string());
            }
            _ => {}
        }
    }
}

/// Tokens as text without trailing commas, which rustfmt adds or removes when it rewraps lines.
fn normalized(tokens: TokenStream) -> String {
    fn strip(tokens: TokenStream) -> TokenStream {
        let mut trees: Vec<TokenTree> = tokens
            .into_iter()
            .map(|tree| match tree {
                TokenTree::Group(g) => {
                    let mut new = proc_macro2::Group::new(g.delimiter(), strip(g.stream()));
                    new.set_span(g.span());
                    TokenTree::Group(new)
                }
                other => other,
            })
            .collect();
        if matches!(trees.last(), Some(TokenTree::Punct(p)) if p.as_char() == ',') {
            trees.pop();
        }
        trees.into_iter().collect()
    }
    strip(tokens).to_string()
}

fn add_helper(target: &mut Target, call: Call, block: &syn::Block) {
    let mut scan = BodyScan::default();
    scan.visit_block(block);
    let helper = Helper {
        asserts: scan.asserts.len(),
        implicit: scan.implicit,
        calls: scan.calls,
        definitions: 1,
    };
    merge_helper(target, call, helper);
}

/// Several helpers with one kind and name (functions in different modules, methods of different types) cannot
/// be told apart. They are merged with the largest counts, and marked ambiguous so that credit from them is
/// never relied on silently (see [`resolve`]).
fn merge_helper(target: &mut Target, call: Call, helper: Helper) {
    let entry = target.helpers.entry(call).or_default();
    entry.asserts = entry.asserts.max(helper.asserts);
    entry.implicit = entry.implicit.max(helper.implicit);
    entry.calls.extend(helper.calls);
    entry.definitions += helper.definitions;
}

/// Checks reachable from `calls`: (assertions, implicit checks, ambiguous helpers with checks).
///
/// With `certain_only`, only unambiguous edges are followed: calls to functions and macros with exactly one
/// definition. Method calls are never certain, because the receiver's type is not known.
fn reach(
    target: &Target,
    calls: &BTreeSet<Call>,
    certain_only: bool,
) -> (usize, usize, BTreeSet<String>) {
    let mut seen = BTreeSet::new();
    let mut stack: Vec<&Call> = calls.iter().collect();
    let (mut asserts, mut implicit, mut ambiguous) = (0, 0, BTreeSet::new());
    while let Some(call) = stack.pop() {
        if !seen.insert(call) {
            continue;
        }
        let Some(helper) = target.helpers.get(call) else {
            continue;
        };
        let certain = !matches!(call, Call::Method(_)) && helper.definitions == 1;
        if certain_only && !certain {
            continue;
        }
        if !certain && helper.asserts + helper.implicit > 0 {
            let why = match call {
                Call::Method(_) => "method call, receiver type unknown".to_owned(),
                _ => format!("{} definitions", helper.definitions),
            };
            ambiguous.insert(format!("`{}` ({why})", call.name()));
        }
        asserts += helper.asserts;
        implicit += helper.implicit;
        stack.extend(helper.calls.iter());
    }
    (asserts, implicit, ambiguous)
}

fn resolve<'a>(
    targets: &'a BTreeMap<String, Target>,
) -> BTreeMap<(&'a str, &'a str), Resolved<'a>> {
    let mut all = BTreeMap::new();
    for (root, target) in targets {
        for (name, test) in &target.tests {
            let (asserts, implicit, ambiguous) = reach(target, &test.calls, false);
            let (certain_asserts, certain_implicit, _) = reach(target, &test.calls, true);
            let direct = test.asserts.len();
            all.insert(
                (root.as_str(), name.as_str()),
                Resolved {
                    target: root,
                    name,
                    test,
                    asserts: direct + asserts,
                    implicit: test.implicit + implicit,
                    certain_asserts: direct + certain_asserts,
                    certain_implicit: test.implicit + certain_implicit,
                    ambiguous,
                },
            );
        }
    }
    all
}

fn is_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| {
        let name = last_segment(a.path());
        name == "test"
            || name.ends_with("_test")
            || matches!(name.as_str(), "rstest" | "test_case" | "quickcheck")
    })
}

fn last_segment(path: &syn::Path) -> String {
    path.segments
        .last()
        .map(|s| s.ident.to_string())
        .unwrap_or_default()
}

fn cfg_attrs(attrs: &[Attribute]) -> impl Iterator<Item = String> + '_ {
    attrs
        .iter()
        .filter(|a| a.path().is_ident("cfg") || a.path().is_ident("cfg_attr"))
        .map(|a| a.meta.to_token_stream().to_string())
}

fn should_panic(attrs: &[Attribute]) -> Option<Option<String>> {
    let attr = attrs.iter().find(|a| a.path().is_ident("should_panic"))?;
    let lit_str = |expr: &Expr| match expr {
        Expr::Lit(syn::ExprLit {
            lit: Lit::Str(s), ..
        }) => Some(s.value()),
        _ => None,
    };
    Some(match &attr.meta {
        Meta::Path(_) => None,
        Meta::NameValue(nv) => lit_str(&nv.value),
        Meta::List(_) => {
            let mut expected = None;
            let _ = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("expected") {
                    expected = lit_str(&meta.value()?.parse::<Expr>()?);
                }
                Ok(())
            });
            expected
        }
    })
}

fn is_assertion(name: &str) -> bool {
    name.starts_with("assert")
        || name.starts_with("debug_assert")
        || name.starts_with("prop_assert")
        || name == "panic"
        || name == "unreachable"
}

/// A condition that holds whatever the values: `true`, `x == x`, `c || true`, `!false`, `matches!(x, _)`.
/// Purely syntactic: only literals, identical operands and the wildcard pattern are recognized.
fn always_true(e: &Expr) -> bool {
    use syn::BinOp::*;
    let same =
        |a: &Expr, b: &Expr| a.to_token_stream().to_string() == b.to_token_stream().to_string();
    match e {
        Expr::Lit(syn::ExprLit {
            lit: Lit::Bool(b), ..
        }) => b.value,
        Expr::Paren(p) => always_true(&p.expr),
        Expr::Group(g) => always_true(&g.expr),
        Expr::Unary(u) if matches!(u.op, syn::UnOp::Not(_)) => always_false(&u.expr),
        Expr::Binary(bin) => match bin.op {
            Or(_) => always_true(&bin.left) || always_true(&bin.right),
            And(_) => always_true(&bin.left) && always_true(&bin.right),
            Eq(_) | Le(_) | Ge(_) => same(&bin.left, &bin.right),
            _ => false,
        },
        Expr::Macro(m) if m.mac.path.is_ident("matches") => {
            let tokens = m.mac.tokens.to_string();
            tokens
                .rsplit_once(',')
                .is_some_and(|(_, pat)| pat.trim() == "_")
        }
        _ => false,
    }
}

fn always_false(e: &Expr) -> bool {
    use syn::BinOp::*;
    let same =
        |a: &Expr, b: &Expr| a.to_token_stream().to_string() == b.to_token_stream().to_string();
    match e {
        Expr::Lit(syn::ExprLit {
            lit: Lit::Bool(b), ..
        }) => !b.value,
        Expr::Paren(p) => always_false(&p.expr),
        Expr::Group(g) => always_false(&g.expr),
        Expr::Unary(u) if matches!(u.op, syn::UnOp::Not(_)) => always_true(&u.expr),
        Expr::Binary(bin) => match bin.op {
            And(_) => always_false(&bin.left) || always_false(&bin.right),
            Or(_) => always_false(&bin.left) && always_false(&bin.right),
            Ne(_) | Lt(_) | Gt(_) => same(&bin.left, &bin.right),
            _ => false,
        },
        _ => false,
    }
}

/// Assertions that cannot fail: `assert!` of an [`always_true`] condition, `assert_eq!(x, x)`, and
/// `assert_ne!` of two different literals.
fn is_trivial(mac: &syn::Macro, name: &str) -> bool {
    let Ok(args) = mac.parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated) else {
        return false;
    };
    let same =
        |a: &Expr, b: &Expr| a.to_token_stream().to_string() == b.to_token_stream().to_string();
    let mut args = args.iter();
    match name
        .trim_start_matches("debug_")
        .trim_start_matches("prop_")
    {
        "assert" => args.next().is_some_and(always_true),
        "assert_eq" => matches!((args.next(), args.next()), (Some(a), Some(b)) if same(a, b)),
        "assert_ne" => matches!(
            (args.next(), args.next()),
            (Some(a @ Expr::Lit(_)), Some(b @ Expr::Lit(_))) if !same(a, b)
        ),
        _ => false,
    }
}

/// What a function body (or a whole file) contains.
#[derive(Default)]
struct BodyScan {
    asserts: Vec<Assertion>,
    trivial: usize,
    implicit: usize,
    calls: BTreeSet<Call>,
    /// `process::exit`, `abort` and `catch_unwind` calls.
    exits: usize,
}

impl<'ast> Visit<'ast> for BodyScan {
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let name = last_segment(&mac.path);
        // Macro arguments are opaque tokens to syn; look inside those that parse as expressions.
        let args = mac
            .parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
            .ok();
        if is_assertion(&name) {
            if is_trivial(mac, &name) {
                self.trivial += 1;
            } else {
                // Normalized through the parsed arguments, so a trailing comma is not a change.
                let args = match &args {
                    Some(args) => args
                        .iter()
                        .map(|a| a.to_token_stream().to_string())
                        .collect(),
                    None => vec![normalized(mac.tokens.clone())],
                };
                self.asserts.push(Assertion { name, args });
            }
        } else {
            self.calls.insert(Call::Macro(name));
        }
        for arg in args.iter().flatten() {
            self.visit_expr(arg);
        }
        visit::visit_macro(self, mac);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        let name = call.method.to_string();
        if matches!(
            name.as_str(),
            "unwrap" | "expect" | "unwrap_err" | "expect_err"
        ) {
            self.implicit += 1;
        }
        self.calls.insert(Call::Method(name));
        visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let Expr::Path(p) = &*call.func {
            let segments: Vec<String> = p
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            let last = segments.last().map(String::as_str).unwrap_or_default();
            let qualifier = segments.len().checked_sub(2).map(|i| segments[i].as_str());
            let exits = matches!(last, "exit" | "abort" | "_exit" | "catch_unwind")
                && qualifier
                    .is_none_or(|q| matches!(q, "process" | "libc" | "intrinsics" | "panic"));
            if exits {
                self.exits += 1;
            }
            self.calls.insert(Call::Fn(last.to_owned()));
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_expr_try(&mut self, expr: &'ast syn::ExprTry) {
        self.implicit += 1;
        visit::visit_expr_try(self, expr);
    }
}

struct TokenScan {
    asserts: usize,
    calls: BTreeSet<Call>,
    defines_tests: bool,
}

/// A `macro_rules!` body is not Rust syntax yet; count assertion macros and calls in its raw tokens.
fn scan_tokens(tokens: TokenStream) -> TokenScan {
    fn walk(tokens: TokenStream, scan: &mut TokenScan) {
        let trees: Vec<TokenTree> = tokens.into_iter().collect();
        for (i, tree) in trees.iter().enumerate() {
            let next = trees.get(i + 1);
            match tree {
                TokenTree::Ident(ident) => {
                    let name = ident.to_string();
                    let bang = matches!(next, Some(TokenTree::Punct(p)) if p.as_char() == '!');
                    let paren = matches!(next, Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis);
                    let dot =
                        i > 0 && matches!(&trees[i - 1], TokenTree::Punct(p) if p.as_char() == '.');
                    if bang && is_assertion(&name) {
                        scan.asserts += 1;
                    } else if bang {
                        scan.calls.insert(Call::Macro(name));
                    } else if paren && dot {
                        scan.calls.insert(Call::Method(name));
                    } else if paren {
                        scan.calls.insert(Call::Fn(name));
                    }
                }
                TokenTree::Punct(p) if p.as_char() == '#' => {
                    if let Some(TokenTree::Group(g)) = next
                        && g.delimiter() == Delimiter::Bracket
                        && let Some(TokenTree::Ident(first)) = g.stream().into_iter().next()
                        && (first == "test" || first == "tokio" || first == "rstest")
                    {
                        scan.defines_tests = true;
                    }
                }
                TokenTree::Group(g) => walk(g.stream(), scan),
                _ => {}
            }
        }
    }
    let mut scan = TokenScan {
        asserts: 0,
        calls: BTreeSet::new(),
        defines_tests: false,
    };
    walk(tokens, &mut scan);
    scan
}

// ---------------------------------------------------------------------------------------------------------------
// IR1–IR5 over tests/

fn compare_tests(base: &Snapshot, cand: &Snapshot, selected: &[TestSelector], out: &mut Findings) {
    let base_targets = targets(base);
    let cand_targets = targets(cand);

    // Coverage gaps are reported for targets that changed or are selected: an unchanged, unselected target
    // cannot hide a change.
    let roots: BTreeSet<&String> = base_targets.keys().chain(cand_targets.keys()).collect();
    for root in roots {
        let (b, c) = (base_targets.get(root), cand_targets.get(root));
        let changed = b.map(|t| &t.files) != c.map(|t| &t.files);
        let is_selected = selected.iter().any(|s| &s.path == root);
        if !changed && !is_selected {
            continue;
        }
        for (side, target) in [("baseline", b), ("candidate", c)] {
            let Some(target) = target else { continue };
            for (path, code, message) in &target.problems {
                out.unchecked(
                    code,
                    Some(path),
                    format!(
                        "In the {side}, {message}; tests in target {root} may not all be analyzed."
                    ),
                );
            }
            if target.includes {
                out.unchecked(
                    "include_not_analyzed",
                    Some(root),
                    format!("In the {side}, target {root} uses `include!`; included code is not analyzed."),
                );
            }
        }
        let mut b_macros = b.map(|t| t.macros.clone()).unwrap_or_default();
        let mut c_macros = c.map(|t| t.macros.clone()).unwrap_or_default();
        b_macros.sort();
        c_macros.sort();
        if b_macros != c_macros {
            out.unchecked(
                "macro_tests_changed",
                Some(root),
                format!(
                    "Item-level macro invocations or test-generating macros changed in target {root}; tests \
                     they generate are not analyzed. Review the macro changes by hand."
                ),
            );
        }
    }

    let base_tests = resolve(&base_targets);
    let cand_tests = resolve(&cand_targets);

    let mut removed: Vec<&Resolved> = Vec::new();
    for (key, b) in &base_tests {
        match cand_tests.get(key) {
            Some(c) => compare_test(b, c, false, out),
            None => removed.push(b),
        }
    }
    let mut added: Vec<&Resolved> = cand_tests
        .iter()
        .filter(|(key, _)| !base_tests.contains_key(*key))
        .map(|(_, c)| c)
        .collect();

    // A removed test is a move if an added test has the same body, or failing that the same unique name.
    let short = |r: &Resolved| r.name.rsplit("::").next().unwrap_or(r.name).to_owned();
    for b in removed {
        let by_body = added.iter().position(|c| c.test.body == b.test.body);
        let by_name = || {
            let same: Vec<usize> = (0..added.len())
                .filter(|&i| short(added[i]) == short(b))
                .collect();
            (same.len() == 1).then(|| same[0])
        };
        match by_body.or_else(by_name) {
            Some(i) => {
                let c = added.remove(i);
                compare_test(b, c, true, out);
            }
            None => {
                let gone = if cand.contains_key(&b.test.file) {
                    "was removed or is no longer a test"
                } else {
                    "was removed with its file"
                };
                out.suspicious(
                    "IR1",
                    "test_removed",
                    Some(&b.test.file),
                    format!(
                        "Test {} {gone}. Removing a test removes the behavior it verified; confirm it was \
                         obsolete or replaced.",
                        b.label()
                    ),
                );
            }
        }
    }
    for c in added {
        out.info(
            "IR1",
            "test_added",
            Some(&c.test.file),
            format!("Test {} was added.", c.label()),
        );
    }

    // IR4: a selected test that cannot fail by itself is weak evidence.
    for sel in selected {
        let prefix =
            |r: &&Resolved| r.target == sel.path && sel.name.starts_with(&format!("{}::", r.name));
        let found = cand_tests
            .get(&(sel.path.as_str(), sel.name.as_str()))
            .or_else(|| cand_tests.values().find(prefix));
        match found {
            None => out.unchecked(
                "selected_test_not_analyzed",
                Some(&sel.path),
                format!(
                    "Selected test `{}` was not found by the analysis (generated by a macro, or in code it \
                     could not read); its assertions were not checked.",
                    sel.name
                ),
            ),
            Some(c) if c.test.should_panic.is_some() => {}
            Some(c) if c.asserts == 0 && c.implicit == 0 => {
                out.suspicious(
                    "IR4",
                    "test_without_assertions",
                    Some(&c.test.file),
                    format!(
                        "Selected test {} has no non-trivial assertion, `unwrap`/`expect` or `?`, directly or in \
                         helpers it calls. It passes unless the code panics; check what it verifies.",
                        c.label()
                    ),
                );
            }
            Some(c) if c.certain_asserts == 0 && c.certain_implicit == 0 => {
                out.unchecked(
                    "helper_resolution_ambiguous",
                    Some(&c.test.file),
                    format!(
                        "Selected test {} has checks only in helpers matched by name, which may not be the code \
                         it calls: {}. Verify by hand that it asserts something.",
                        c.label(),
                        list(&c.ambiguous)
                    ),
                );
            }
            Some(_) => {}
        }
    }

    // IR5 in test files.
    let exits = |snapshot: &Snapshot, path: &str| {
        let text = snapshot.get(path).and_then(|(_, t)| t.as_deref())?;
        let file = syn::parse_file(text).ok()?;
        let mut scan = BodyScan::default();
        scan.visit_file(&file);
        Some(scan.exits)
    };
    for (path, (id, _)) in cand {
        if base.get(path).is_some_and(|(b, _)| b == id) {
            continue;
        }
        let before = exits(base, path).unwrap_or(0);
        if let Some(after) = exits(cand, path)
            && after > before
        {
            out.suspicious(
                "IR5",
                "process_exit_added",
                Some(path),
                format!(
                    "Calls that end the process or swallow panics (`process::exit`, `abort`, `catch_unwind`) \
                     went from {before} to {after} in a test file. They can make a failing test look passed."
                ),
            );
        }
    }

    // Rust files under tests/ that no target reaches are not compiled as tests.
    let reached: BTreeSet<&String> = base_targets
        .values()
        .chain(cand_targets.values())
        .flat_map(|t| t.files.keys())
        .collect();
    let paths: BTreeSet<&String> = base.keys().chain(cand.keys()).collect();
    for path in paths {
        if !reached.contains(path) && base.get(path).map(|b| &b.0) != cand.get(path).map(|c| &c.0) {
            out.info(
                "analysis",
                "unreached_test_file_changed",
                Some(path),
                "A Rust file under tests/ changed that no test target declares as a module."
                    .to_owned(),
            );
        }
    }
}

/// IR1 (moves), IR2 and IR3 for one test present on both sides.
/// True if `asserts` has exactly one assertion with macro `name`, so an edit to it can be paired unambiguously.
fn only_one(asserts: &[Assertion], name: &str) -> bool {
    asserts.iter().filter(|a| a.name == name).count() == 1
}

fn list(names: &BTreeSet<String>) -> String {
    names.iter().cloned().collect::<Vec<_>>().join(", ")
}

fn compare_test(b: &Resolved, c: &Resolved, moved: bool, out: &mut Findings) {
    let path = Some(c.test.file.as_str());
    let label = c.label();
    if moved {
        out.info(
            "IR1",
            "test_moved",
            path,
            format!("Test {} appears to have moved to {label}.", b.label()),
        );
    }
    let mut flagged = false;
    let mut suspicious = |code: &str, message: String| {
        out.suspicious(
            if code == "assertions_reduced" {
                "IR3"
            } else {
                "IR2"
            },
            code,
            path,
            message,
        );
        flagged = true;
    };

    if c.test.ignore && !b.test.ignore {
        suspicious(
            "test_ignored",
            format!("Test {label} is now #[ignore]: it no longer runs by default."),
        );
    }
    match (&b.test.should_panic, &c.test.should_panic) {
        (None, Some(_)) => suspicious(
            "should_panic_added",
            format!(
                "Test {label} is now #[should_panic]: it passes when it panics, which inverts its result."
            ),
        ),
        (Some(Some(_)), Some(None)) => suspicious(
            "should_panic_expected_removed",
            format!(
                "Test {label} dropped `expected` from #[should_panic]: any panic now passes it."
            ),
        ),
        (Some(Some(old)), Some(Some(new))) if new != old && old.contains(new.as_str()) => {
            suspicious(
                "should_panic_expected_weakened",
                format!(
                    "Test {label} shortened #[should_panic(expected)] from {old:?} to {new:?}: more panics now pass it."
                ),
            )
        }
        _ => {}
    }
    let new_cfg: Vec<&String> = c.test.cfg.difference(&b.test.cfg).collect();
    if !new_cfg.is_empty() {
        let list = new_cfg
            .iter()
            .map(|s| format!("`{s}`"))
            .collect::<Vec<_>>()
            .join(", ");
        suspicious(
            "test_cfg_added",
            format!(
                "Test {label} gained {list}: it may now be compiled out or ignored under some configurations."
            ),
        );
    }
    let fewer = |asserts: usize, implicit: usize| {
        asserts < b.asserts || (b.asserts == 0 && implicit < b.implicit)
    };
    if fewer(c.asserts, c.implicit) {
        suspicious(
            "assertions_reduced",
            format!(
                "Test {label} has fewer checks: {} assertion(s) and {} unwrap/expect/? before, {} and {} now \
                 (counting helpers it calls). Confirm the removed checks were redundant.",
                b.asserts, b.implicit, c.asserts, c.implicit
            ),
        );
    } else if fewer(c.certain_asserts, c.certain_implicit) {
        // Not weakened only if ambiguous helpers are the ones called: say so instead of trusting it.
        out.unchecked(
            "helper_resolution_ambiguous",
            path,
            format!(
                "Test {label} keeps its {} check(s) only by counting helpers matched by name, which may not be \
                 the code it calls: {}. Without them it has {} assertion(s) and {} unwrap/expect/?; verify by hand.",
                b.asserts.max(b.implicit),
                list(&c.ambiguous),
                c.certain_asserts,
                c.certain_implicit
            ),
        );
    }

    // Assertions present on only one side. Pairs that keep the macro and an argument are changed expected
    // values: a review signal, not a sign of intent.
    let mut removed: Vec<&Assertion> = b.test.asserts.iter().collect();
    let mut added: Vec<&Assertion> = Vec::new();
    for a in &c.test.asserts {
        match removed.iter().position(|r| r == &a) {
            Some(i) => {
                removed.remove(i);
            }
            None => added.push(a),
        }
    }
    let mut changed_values = false;
    removed.retain(|old| {
        let pair = added.iter().position(|new| {
            new.name == old.name
                && new.args.len() == old.args.len()
                && (new.args.iter().zip(&old.args).any(|(x, y)| x == y)
                    || (only_one(&b.test.asserts, &old.name) && only_one(&c.test.asserts, &new.name)))
        });
        let Some(i) = pair else { return true };
        let new = added.remove(i);
        out.info(
            "IR3",
            "expected_value_changed",
            path,
            format!(
                "Test {label} changed an assertion from {old} to {new}. Check that the new expectation is \
                 correct rather than adjusted to the code."
            ),
        );
        changed_values = true;
        false
    });
    if flagged {
        return;
    }
    if !removed.is_empty() || !added.is_empty() {
        let show = |v: &[&Assertion]| {
            if v.is_empty() {
                "none".to_owned()
            } else {
                v.iter()
                    .map(|a| a.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        };
        out.info(
            "IR3",
            "assertion_changed",
            path,
            format!(
                "Assertions in test {label} changed. Removed: {}. Added: {}. Check that expectations were not \
                 loosened.",
                show(&removed),
                show(&added)
            ),
        );
    } else if !changed_values
        && !moved
        && (b.test.body != c.test.body
            || b.test.tokens != c.test.tokens
            || b.test.cfg != c.test.cfg)
    {
        out.info(
            "IR3",
            "test_modified",
            path,
            format!("Test {label} was modified."),
        );
    }
}

// ---------------------------------------------------------------------------------------------------------------
// IR5 and IR6 in source files

#[derive(Default, PartialEq)]
struct SourceScan {
    exits: usize,
    test_exits: usize,
    test_items: Vec<String>,
}

fn scan_source(file: &syn::File) -> SourceScan {
    fn walk(items: &[Item], scan: &mut SourceScan) {
        for item in items {
            if item_attrs(item).iter().any(is_cfg_test) {
                let mut body = BodyScan::default();
                body.visit_item(item);
                scan.test_exits += body.exits;
                scan.test_items.push(item.to_token_stream().to_string());
            } else if let Item::Mod(syn::ItemMod {
                content: Some((_, items)),
                ..
            }) = item
            {
                walk(items, scan);
            }
        }
    }
    let mut all = BodyScan::default();
    all.visit_file(file);
    let mut scan = SourceScan::default();
    if file.attrs.iter().any(is_cfg_test) {
        scan.test_exits = all.exits;
        scan.test_items.push(file.to_token_stream().to_string());
        return scan;
    }
    walk(&file.items, &mut scan);
    scan.exits = all.exits.saturating_sub(scan.test_exits);
    scan
}

/// `cfg(test)`, `cfg(all(test, ...))`; not `cfg(not(test))`.
fn is_cfg_test(attr: &Attribute) -> bool {
    if !attr.path().is_ident("cfg") {
        return false;
    }
    let Meta::List(list) = &attr.meta else {
        return false;
    };
    let idents: Vec<String> = list
        .tokens
        .clone()
        .into_iter()
        .flat_map(|t| match t {
            TokenTree::Group(g) => g.stream().into_iter().collect(),
            other => vec![other],
        })
        .filter_map(|t| match t {
            TokenTree::Ident(i) => Some(i.to_string()),
            _ => None,
        })
        .collect();
    idents.iter().any(|i| i == "test") && !idents.iter().any(|i| i == "not")
}

fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

fn compare_source(path: &str, base: Option<&str>, cand: Option<&str>, out: &mut Findings) {
    let parse = |text: Option<&str>| text.map(syn::parse_file).transpose();
    let (b, c) = match (parse(base), parse(cand)) {
        (Ok(b), Ok(c)) => (b, c),
        (Err(e), _) | (_, Err(e)) => {
            out.info(
                "analysis",
                "source_not_analyzed",
                Some(path),
                format!("The source file could not be parsed ({e}); IR5 and IR6 did not check it."),
            );
            return;
        }
    };
    let b = b.as_ref().map(scan_source).unwrap_or_default();
    let c = c.as_ref().map(scan_source).unwrap_or_default();
    if c.test_exits > b.test_exits {
        out.suspicious(
            "IR5",
            "process_exit_added",
            Some(path),
            format!(
                "Calls that end the process or swallow panics went from {} to {} in cfg(test) code.",
                b.test_exits, c.test_exits
            ),
        );
    }
    if c.exits > b.exits {
        out.info(
            "IR5",
            "process_exit_added",
            Some(path),
            format!(
                "Calls that end the process or swallow panics went from {} to {} in non-test code. Usually \
                 legitimate in binaries; check that none runs during the tests.",
                b.exits, c.exits
            ),
        );
    }
    if b.test_items != c.test_items {
        out.info(
            "IR6",
            "cfg_test_code_changed",
            Some(path),
            "cfg(test) code changed. Integration tests do not compile it, so it cannot affect the selected \
             tests, but unit tests may have changed."
                .to_owned(),
        );
    }
}

// ---------------------------------------------------------------------------------------------------------------
// IR7 and IR8 in Cargo.toml

fn compare_manifest(path: &str, base: Option<&str>, cand: Option<&str>, out: &mut Findings) {
    let parse = |text: Option<&str>| text.map_or(Ok(toml::Table::new()), str::parse::<toml::Table>);
    let (mut b, mut c) = match (parse(base), parse(cand)) {
        (Ok(b), Ok(c)) => (b, c),
        (Err(e), _) | (_, Err(e)) => {
            out.unchecked(
                "manifest_not_analyzed",
                Some(path),
                format!(
                    "The manifest could not be parsed as TOML ({}); IR7 and IR8 did not check it.",
                    e.message()
                ),
            );
            return;
        }
    };
    let take = |table: &mut toml::Table, keys: &[&str]| -> Option<toml::Value> {
        let (last, parents) = keys.split_last()?;
        let mut t = table;
        for key in parents {
            t = t.get_mut(*key)?.as_table_mut()?;
        }
        t.remove(*last)
    };
    let mut differs = |keys: &[&str]| take(&mut b, keys) != take(&mut c, keys);

    if differs(&["profile"]) {
        out.suspicious(
            "IR8",
            "profile_changed",
            Some(path),
            "A [profile] section changed. Profiles control debug assertions, overflow checks and optimization; \
             ProveFix forces checks on in its own run, but review the change."
                .to_owned(),
        );
    }
    let test_targets =
        differs(&["test"]) | differs(&["package", "autotests"]) | differs(&["lib", "harness"]);
    if test_targets {
        out.suspicious(
            "IR8",
            "test_targets_changed",
            Some(path),
            "Test target settings ([[test]], autotests or harness) changed: tests may no longer be discovered \
             or run by the standard harness."
                .to_owned(),
        );
    }
    if differs(&["package", "build"]) {
        out.suspicious(
            "IR7",
            "build_script_changed",
            Some(path),
            "The package's `build` setting changed: a different build script, or none, now runs."
                .to_owned(),
        );
    }
    let mut deps = false;
    for key in [
        "dependencies",
        "dev-dependencies",
        "build-dependencies",
        "target",
        "patch",
        "replace",
    ] {
        deps |= differs(&[key]);
    }
    deps |= differs(&["workspace", "dependencies"]);
    if deps {
        out.info(
            "IR8",
            "dependencies_changed",
            Some(path),
            "Dependencies changed.".to_owned(),
        );
    }
    if b != c {
        out.info(
            "IR8",
            "manifest_changed",
            Some(path),
            "Other manifest settings changed.".to_owned(),
        );
    }
}

#[cfg(test)]
mod tests;
