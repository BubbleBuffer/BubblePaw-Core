//! File-size ratchet: hand-written source stays at 500 lines or fewer unless allowlisted.
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

const LIMIT: usize = 500;
const ALLOWLIST: &str = "file-size-allowlist.txt";

fn collect(root: &Path, dir: &Path, exts: &[&str], out: &mut BTreeMap<String, usize>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let path = entry.expect("entry").path();
        let name = path.file_name().expect("name").to_string_lossy();
        if path.is_dir() {
            if !name.starts_with('.')
                && !["target", "node_modules", "dist", "build"].contains(&name.as_ref())
            {
                collect(root, &path, exts, out);
            }
        } else if !name.ends_with(".d.ts")
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| exts.contains(&e))
        {
            let bytes = fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]);
            if head
                .lines()
                .take(5)
                .any(|l| l.contains("@generated") || l.contains("DO NOT EDIT"))
            {
                continue;
            }
            let lines = bytes.iter().filter(|&&b| b == b'\n').count()
                + usize::from(bytes.last().is_some_and(|&b| b != b'\n'));
            let rel = path
                .strip_prefix(root)
                .expect("under root")
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel, lines);
        }
    }
}

#[test]
fn source_files_respect_the_line_limit() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut counts = BTreeMap::new();
    collect(&root, &root.join("crates"), &["rs"], &mut counts);
    collect(
        &root,
        &root.join("extensions"),
        &["ts", "tsx", "js", "jsx", "mjs", "cjs"],
        &mut counts,
    );
    assert!(
        counts.contains_key("crates/bubblepaw-core/src/lib.rs")
            && counts.contains_key("extensions/claude-code/src/main.ts")
    );
    let (mut allow, mut prev) = (BTreeMap::new(), String::new());
    for (i, line) in fs::read_to_string(root.join(ALLOWLIST))
        .expect("allowlist")
        .lines()
        .enumerate()
    {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<_> = line.split_whitespace().collect();
        let &[file, n] = fields.as_slice() else {
            panic!("{ALLOWLIST}:{}: bad entry", i + 1)
        };
        let ceiling: usize = n
            .parse()
            .unwrap_or_else(|_| panic!("{ALLOWLIST}:{}: bad count", i + 1));
        assert!(
            file > prev.as_str(),
            "{ALLOWLIST}:{}: `{file}` out of order",
            i + 1
        );
        prev = file.to_string();
        allow.insert(file.to_string(), ceiling);
    }
    let mut failures: Vec<String> = counts
        .iter()
        .filter_map(|(f, &n)| match allow.get(f) {
            None if n > LIMIT => Some(format!("{f}: {n} lines, over {LIMIT}")),
            Some(_) if n <= LIMIT => {
                Some(format!("{f}: now {n} <= {LIMIT}; remove from {ALLOWLIST}"))
            }
            Some(&c) if n != c => Some(format!(
                "{f}: {n} lines, expected ceiling {c} in {ALLOWLIST}"
            )),
            _ => None,
        })
        .collect();
    failures.extend(
        allow
            .keys()
            .filter(|f| !counts.contains_key(*f))
            .map(|f| format!("{f}: missing from scanned sources")),
    );
    assert!(
        failures.is_empty(),
        "file size ratchet failed:\n{}",
        failures.join("\n")
    );
}
