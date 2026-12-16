//! `read_first`: workspace files an assignment names, read before the first model call and
//! sent in the first user message. Any bad entry rejects the whole assignment.
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{
    fs,
    io::ErrorKind,
    path::{Component, Path},
};

/// Bytes of `read_first` content allowed per assignment, all files together.
pub const MAX_BYTES: usize = 64 * 1024;

/// One `read_first` entry: a workspace-relative path, optionally with a 1-based inclusive
/// line range written `path:start-end`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReadFirst {
    /// The entry as written, trimmed; messages and block headings name it.
    pub entry: String,
    pub path: String,
    pub lines: Option<(usize, usize)>,
}

impl ReadFirst {
    /// Syntax only. Files are checked by [`section`], which knows the workspace.
    pub fn parse(entry: &str) -> Result<Self> {
        let entry = entry.trim();
        ensure!(!entry.is_empty(), "read_first entries must not be empty");
        ensure!(
            !is_absolute(entry),
            "read_first `{entry}` is absolute; paths are relative to the workspace"
        );
        let (path, lines) = match entry.rsplit_once(':') {
            Some((path, range)) => {
                let lines = parse_range(range).ok_or_else(|| {
                    anyhow!(
                        "read_first `{entry}` has a malformed line range; write `path:start-end` with 1-based lines and start <= end"
                    )
                })?;
                (path, Some(lines))
            }
            None => (entry, None),
        };
        ensure!(!path.is_empty(), "read_first `{entry}` names no path");
        Ok(Self {
            entry: entry.to_owned(),
            path: path.to_owned(),
            lines,
        })
    }
}

fn is_absolute(entry: &str) -> bool {
    entry.starts_with(['/', '\\'])
        || Path::new(entry)
            .components()
            .next()
            .is_some_and(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
}

fn parse_range(range: &str) -> Option<(usize, usize)> {
    let (start, end) = range.split_once('-')?;
    let number = |text: &str| -> Option<usize> {
        if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse().ok()
    };
    let (start, end) = (number(start)?, number(end)?);
    (start >= 1 && end >= start).then_some((start, end))
}

/// The `## Read first` section for `entries`, or an empty string when there are none.
/// Every entry is resolved and read here; the first bad one rejects the assignment.
pub fn section(entries: &[ReadFirst], workspace: &Path) -> Result<String> {
    if entries.is_empty() {
        return Ok(String::new());
    }
    let root = workspace
        .canonicalize()
        .with_context(|| format!("workspace {} is not readable", workspace.display()))?;
    let mut total = 0usize;
    let mut out = String::from("## Read first\n");
    for entry in entries {
        let content = read_entry(&root, entry)?;
        total += content.len();
        ensure!(
            total <= MAX_BYTES,
            "read_first `{}` takes the contents over the {MAX_BYTES}-byte total; trim the ranges or drop entries",
            entry.entry
        );
        out.push('\n');
        out.push_str(&block(&entry.entry, &content));
    }
    Ok(out.trim_end().to_owned())
}

fn read_entry(root: &Path, entry: &ReadFirst) -> Result<String> {
    let found = match root.join(&entry.path).canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            bail!(
                "read_first `{}` is not a file in the workspace",
                entry.entry
            )
        }
        Err(error) => {
            return Err(error).with_context(|| format!("read_first `{}`", entry.entry));
        }
    };
    ensure!(
        found.starts_with(root),
        "read_first `{}` resolves outside the workspace",
        entry.entry
    );
    ensure!(
        found.is_file(),
        "read_first `{}` is not a regular file",
        entry.entry
    );
    let bytes = fs::read(&found).with_context(|| format!("read_first `{}`", entry.entry))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| anyhow!("read_first `{}` is not UTF-8 text", entry.entry))?;
    let Some((start, end)) = entry.lines else {
        return Ok(text);
    };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    ensure!(
        end <= lines.len(),
        "read_first `{}` ends at line {end}, but the file has {} lines",
        entry.entry,
        lines.len()
    );
    Ok(lines[start - 1..end].concat())
}

/// One heading and fenced block. The fence is longer than any backtick run in the content,
/// so the content cannot close it.
fn block(entry: &str, content: &str) -> String {
    let longest = content.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    let newline = if content.is_empty() || content.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    format!("### `{entry}`\n\n{fence}\n{content}{newline}{fence}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_all(entries: &[&str]) -> Vec<ReadFirst> {
        entries
            .iter()
            .map(|e| ReadFirst::parse(e).unwrap())
            .collect()
    }

    #[test]
    fn parses_valid_entries_and_rejects_bad_syntax() {
        let whole = ReadFirst::parse(" docs/x.md ").unwrap();
        assert_eq!(
            (whole.entry.as_str(), whole.path.as_str(), whole.lines),
            ("docs/x.md", "docs/x.md", None)
        );
        let ranged = ReadFirst::parse("crates/a/src/lib.rs:10-80").unwrap();
        assert_eq!(
            (ranged.path.as_str(), ranged.lines),
            ("crates/a/src/lib.rs", Some((10, 80)))
        );
        assert_eq!(ReadFirst::parse("a.md:3-3").unwrap().lines, Some((3, 3)));

        for case in [
            "",
            "   ",
            "/etc/passwd",
            "\\windows\\x.md",
            "C:/x.md",
            ":1-2",
            "a.md:0-3",
            "a.md:5-3",
            "a.md:1",
            "a.md:x-2",
            "a.md:1-2-3",
            "a.md:-2",
            "a.md:1-",
        ] {
            let error = ReadFirst::parse(case).unwrap_err().to_string();
            assert!(!error.is_empty(), "{case} should be rejected");
        }
        assert!(
            ReadFirst::parse("a.md:5-3")
                .unwrap_err()
                .to_string()
                .contains("a.md:5-3")
        );
    }

    #[test]
    fn renders_fenced_sections_and_enforces_file_range_and_byte_caps() {
        assert_eq!(section(&[], Path::new(".")).unwrap(), "");
        let fence = block("n.md", "a ```` b\n");
        assert!(fence.contains("`````\na ```` b\n`````"), "{fence}");
        assert!(block("n.md", "plain\n").contains("```\nplain\n```"));
        assert!(block("n.md", "no newline").contains("no newline\n```\n"));

        let root = tempfile::tempdir().unwrap();
        let ws = root.path().join("ws");
        fs::create_dir_all(ws.join("docs")).unwrap();
        fs::write(ws.join("docs/a.md"), "one\ntwo\nthree\n").unwrap();
        assert_eq!(
            section(&parse_all(&["docs/a.md", "docs/a.md:2-3"]), &ws).unwrap(),
            "## Read first\n\n### `docs/a.md`\n\n```\none\ntwo\nthree\n```\n\n### `docs/a.md:2-3`\n\n```\ntwo\nthree\n```"
        );

        let missing = section(&parse_all(&["nope.md"]), &ws)
            .unwrap_err()
            .to_string();
        assert!(missing.contains("`nope.md`") && missing.contains("not a file in the workspace"));

        fs::write(ws.join("a.md"), "one\ntwo\n").unwrap();
        fs::write(ws.join("empty.md"), "").unwrap();
        let oob = section(&parse_all(&["a.md:2-9"]), &ws)
            .unwrap_err()
            .to_string();
        assert!(oob.contains("`a.md:2-9`") && oob.contains("ends at line 9"));
        assert!(section(&parse_all(&["a.md:3-3"]), &ws).is_err());
        assert!(section(&parse_all(&["empty.md:1-1"]), &ws).is_err());
        assert!(section(&parse_all(&["a.md:2-2"]), &ws).is_ok());

        fs::create_dir(ws.join("dir")).unwrap();
        fs::write(ws.join("bin.dat"), [0xff_u8, 0xfe, 0x00]).unwrap();
        let dir = section(&parse_all(&["dir"]), &ws).unwrap_err().to_string();
        assert!(dir.contains("`dir`") && dir.contains("not a regular file"));
        let bin = section(&parse_all(&["bin.dat"]), &ws)
            .unwrap_err()
            .to_string();
        assert!(bin.contains("`bin.dat`") && bin.contains("not UTF-8"));

        let half = "x".repeat(MAX_BYTES / 2 + 1);
        fs::write(ws.join("one.txt"), &half).unwrap();
        fs::write(ws.join("two.txt"), &half).unwrap();
        assert!(section(&parse_all(&["one.txt"]), &ws).is_ok());
        let cap = section(&parse_all(&["one.txt", "two.txt"]), &ws)
            .unwrap_err()
            .to_string();
        assert!(cap.contains("`two.txt`") && cap.contains("65536-byte total"));
    }

    #[test]
    fn rejects_workspace_traversal_and_outside_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let ws = root.path().join("ws");
        fs::create_dir(&ws).unwrap();
        fs::write(root.path().join("secret.md"), "outside\n").unwrap();
        let error = section(&parse_all(&["../secret.md"]), &ws)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("`../secret.md`") && error.contains("resolves outside the workspace")
        );
        fs::create_dir(ws.join("sub")).unwrap();
        fs::write(ws.join("in.md"), "inside\n").unwrap();
        assert!(section(&parse_all(&["sub/../in.md"]), &ws).is_ok());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.path().join("secret.md"), ws.join("link.md")).unwrap();
            let err = section(&parse_all(&["link.md"]), &ws)
                .unwrap_err()
                .to_string();
            assert!(err.contains("`link.md`") && err.contains("resolves outside the workspace"));
        }
    }
}
