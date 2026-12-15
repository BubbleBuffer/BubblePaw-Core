//! Architecture ratchet: dependencies and vocabulary must move down the layers.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use toml::Value;

const ALLOWLIST: &str = "layering-allowlist.txt";
struct Rule {
    name: &'static str,
    allowed: &'static [&'static str],
    forbidden: &'static [&'static str],
    words: &'static [&'static str],
}
const RULES: &[Rule] = &[
    Rule {
        name: "bubblepaw-ai",
        allowed: &[],
        forbidden: &[],
        words: &[
            "session", "rusqlite", "approval", "episode", "chapter", "child",
        ],
    },
    Rule {
        name: "bubblepaw-agent",
        allowed: &["bubblepaw-ai"],
        forbidden: &["rusqlite", "reqwest"],
        words: &["episode", "chapter", "child", "opencode", "quota", "\"js\""],
    },
    Rule {
        name: "bubblepaw-core",
        allowed: &["bubblepaw-ai", "bubblepaw-agent"],
        forbidden: &["reqwest"],
        words: &["episode", "chapter", "child", "opencode", "quota", "\"js\""],
    },
    Rule {
        name: "bubblepaw-context",
        allowed: &["bubblepaw-ai", "bubblepaw-core"],
        forbidden: &["reqwest"],
        words: &[],
    },
    Rule {
        name: "bubblepaw-net",
        allowed: &["bubblepaw-ai", "bubblepaw-core"],
        forbidden: &[],
        words: &[],
    },
    Rule {
        name: "bubblepaw-delegate",
        allowed: &["bubblepaw-ai", "bubblepaw-core", "bubblepaw-process"],
        forbidden: &["reqwest"],
        words: &[],
    },
    Rule {
        name: "bubblepaw-process",
        allowed: &[],
        forbidden: &[],
        words: &[],
    },
];

#[derive(Default)]
struct Allowlist {
    deps: BTreeSet<(String, String)>,
    words: BTreeMap<(String, String), usize>,
}

fn read_allowlist(text: &str) -> Allowlist {
    let mut allow = Allowlist::default();
    for (index, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default();
        let fields: Vec<_> = line.split_whitespace().collect();
        let valid = match fields.as_slice() {
            [] => true,
            ["dep", krate, dependency] => allow
                .deps
                .insert((krate.to_string(), dependency.to_string())),
            ["word", krate, word, ceiling] => {
                let ceiling = ceiling
                    .parse()
                    .unwrap_or_else(|_| panic!("{ALLOWLIST}:{}: invalid count", index + 1));
                allow
                    .words
                    .insert((krate.to_string(), word.to_string()), ceiling)
                    .is_none()
            }
            _ => false,
        };
        assert!(
            valid,
            "{ALLOWLIST}:{}: malformed or duplicate entry: {line}",
            index + 1
        );
    }
    allow
}

fn collect_dep_table(
    table: Option<&toml::map::Map<String, Value>>,
    ws: &BTreeMap<String, String>,
    out: &mut BTreeSet<String>,
) {
    let Some(table) = table else { return };
    for (alias, spec) in table {
        let name = spec
            .get("package")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                spec.get("workspace")
                    .and_then(Value::as_bool)
                    .filter(|&w| w)
                    .map(|_| {
                        ws.get(alias)
                            .unwrap_or_else(|| panic!("missing workspace dependency {alias}"))
                            .clone()
                    })
            })
            .unwrap_or_else(|| alias.clone());
        out.insert(name);
    }
}

fn parse_manifest(text: &str, ws: &BTreeMap<String, String>) -> (String, BTreeSet<String>) {
    let doc: Value = toml::from_str(text).expect("valid Cargo.toml");
    let name = doc
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut deps = BTreeSet::new();
    collect_dep_table(
        doc.get("dependencies").and_then(Value::as_table),
        ws,
        &mut deps,
    );
    collect_dep_table(
        doc.get("build-dependencies").and_then(Value::as_table),
        ws,
        &mut deps,
    );
    if let Some(targets) = doc.get("target").and_then(Value::as_table) {
        for target in targets.values() {
            collect_dep_table(
                target.get("dependencies").and_then(Value::as_table),
                ws,
                &mut deps,
            );
            collect_dep_table(
                target.get("build-dependencies").and_then(Value::as_table),
                ws,
                &mut deps,
            );
        }
    }
    (name, deps)
}

fn collect_sources(
    root: &Path,
    dir: &Path,
    krate: &str,
    words: &[&str],
    files: &mut Vec<(String, String, BTreeMap<String, usize>)>,
) {
    if !dir.exists() {
        return;
    }
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let path = entry.expect("source directory entry").path();
        if path.is_dir() {
            collect_sources(root, &path, krate, words, files);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let source = fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
                .to_lowercase();
            let rel = path
                .strip_prefix(root)
                .expect("source under root")
                .to_string_lossy()
                .replace('\\', "/");
            files.push((
                krate.to_string(),
                rel,
                words
                    .iter()
                    .map(|&w| (w.to_string(), source.matches(w).count()))
                    .collect(),
            ));
        }
    }
}

#[test]
fn workspace_respects_layers() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let read =
        |p: &Path| fs::read_to_string(p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()));
    let ws_doc: Value =
        toml::from_str(&read(&root.join("Cargo.toml"))).expect("workspace Cargo.toml");
    let ws: BTreeMap<String, String> = ws_doc
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(Value::as_table)
        .map(|t| {
            t.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.get("package")
                            .and_then(Value::as_str)
                            .unwrap_or(k)
                            .to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let mut deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut files = Vec::new();
    for entry in fs::read_dir(root.join("crates")).expect("workspace crates directory") {
        let dir = entry.expect("crate directory entry").path();
        if !dir.join("Cargo.toml").is_file() {
            continue;
        }
        let (name, kdeps) = parse_manifest(&read(&dir.join("Cargo.toml")), &ws);
        assert!(!name.is_empty(), "missing package name: {}", dir.display());
        deps.insert(name.clone(), kdeps);
        if let Some(rule) = RULES.iter().find(|r| r.name == name) {
            collect_sources(&root, &dir.join("src"), &name, rule.words, &mut files);
        }
    }
    assert!(deps.contains_key("bubblepaw-core"), "no core crate found");
    let allow = read_allowlist(&read(&root.join(ALLOWLIST)));
    let mut messages = Vec::new();
    let mut violations = BTreeSet::new();
    for (krate, kdeps) in &deps {
        let rule = RULES.iter().find(|r| r.name == krate);
        for dep in kdeps {
            let global =
                dep == "bubblepaw-sdk" || (dep == "bubblepaw-runner" && krate != "bubblepaw-sdk");
            let forbidden = rule.is_some_and(|r| {
                (deps.contains_key(dep) && !r.allowed.contains(&dep.as_str()))
                    || r.forbidden.contains(&dep.as_str())
            });
            if global || forbidden {
                violations.insert((krate.clone(), dep.clone()));
            }
        }
    }
    for (k, d) in violations.difference(&allow.deps) {
        messages.push(format!(
            "{k}: forbidden dependency {d}; move the dependency to its owning layer ({ALLOWLIST})"
        ));
    }
    for (k, d) in allow.deps.difference(&violations) {
        messages.push(format!(
            "stale dependency allowance: dep {k} {d}; remove it from {ALLOWLIST}"
        ));
    }
    for rule in RULES.iter().filter(|r| deps.contains_key(r.name)) {
        for &word in rule.words {
            let mut hits: Vec<_> = files
                .iter()
                .filter(|(k, _, _)| k == rule.name)
                .filter_map(|(_, p, c)| c.get(word).filter(|&&n| n > 0).map(|&n| (n, p.as_str())))
                .collect();
            let total: usize = hits.iter().map(|(n, _)| n).sum();
            let ceiling = allow
                .words
                .get(&(rule.name.to_string(), word.to_string()))
                .copied()
                .unwrap_or(0);
            if total > ceiling {
                hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
                let top = hits
                    .iter()
                    .take(10)
                    .map(|(n, p)| format!("  {p}: {n}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                messages.push(format!("{}: word {word:?} occurs {total} times, above ceiling {ceiling}. Top files:\n{top}", rule.name));
            }
        }
    }
    assert!(
        messages.is_empty(),
        "layering guard failed:\n{}",
        messages.join("\n")
    );
}
