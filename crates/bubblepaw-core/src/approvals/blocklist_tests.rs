// Matcher checks only: command strings are inspected, never executed.
use super::Place;
use crate::ApprovalPolicy;
use serde_json::json;
use std::path::PathBuf;

fn matched(tool: &str, command: &str) -> Option<String> {
    ApprovalPolicy::default().hardline_match(tool, &json!({ "command": command }), &[])
}

fn in_dir(command: &str, cwd: &str, roots: &[&str]) -> Option<String> {
    let roots: Vec<PathBuf> = roots.iter().map(PathBuf::from).collect();
    ApprovalPolicy::default().hardline_match(
        "exec",
        &json!({ "command": command, "cwd": cwd }),
        &roots,
    )
}

fn home_spellings() -> Vec<String> {
    let home = std::env::home_dir().expect("the test host has a home directory");
    let mut out = Vec::new();
    for dir in std::iter::once(home.as_path()).chain(home.parent()) {
        let native = dir.to_string_lossy().into_owned();
        let slashes = native.replace('\\', "/");
        out.extend([
            native.clone(),
            format!("\"{native}\""),
            slashes.clone(),
            format!("{native}/"),
            format!("{native}/."),
            format!("{native}/./"),
            format!("{native}//"),
            format!("{native}/x/.."),
            native.to_uppercase(),
        ]);
        if let [letter, b':', rest @ ..] = slashes.as_bytes() {
            let (letter, rest) = (*letter as char, String::from_utf8_lossy(rest));
            out.extend([
                format!("/{}{rest}", letter.to_ascii_lowercase()),
                format!("/{}{rest}", letter.to_ascii_uppercase()),
                format!("/cygdrive/{}{rest}", letter.to_ascii_lowercase()),
                format!("{}:{rest}", letter.to_ascii_lowercase()),
            ]);
        }
    }
    out
}

#[test]
fn hardline_blocks_destructive_commands_and_spellings_table() {
    let (root, home, drive, workspace) = (
        "rm -rf of the filesystem root",
        "rm -rf of the home directory",
        "rm -rf of a drive root",
        "rm -rf of the workspace root",
    );
    let (ps_root, ps_home, ps_drive, ps_workspace) = (
        "Remove-Item -Recurse -Force of the filesystem root",
        "Remove-Item -Recurse -Force of the home directory",
        "Remove-Item -Recurse -Force of a drive root",
        "Remove-Item -Recurse -Force of the workspace root",
    );
    let cases = [
        ("git reset --hard", "git reset --hard"),
        ("  git   reset  HEAD~1 --hard", "git reset --hard"),
        ("\"git\" -C repo reset --hard", "git reset --hard"),
        (
            "git --no-pager reset --hard origin/main",
            "git reset --hard",
        ),
        ("GIT RESET --HARD", "git reset --hard"),
        ("git push --force origin main", "git push --force"),
        ("git push origin main -f", "git push --force"),
        ("git push -fu origin main", "git push --force"),
        (
            "git push --force-with-lease --force origin main",
            "git push --force",
        ),
        ("git -C repo push -f", "git push --force"),
        ("git clean -fd", "git clean -f"),
        ("git clean -xdf", "git clean -f"),
        ("git clean --force -d", "git clean -f"),
        ("git clean -f -d", "git clean -f"),
        ("rm -rf /", root),
        ("rm -fr /", root),
        ("rm -r -f /", root),
        ("rm -Rf /", root),
        ("rm --recursive --force /", root),
        ("rm -rf -- /", root),
        ("rm -rf /*", root),
        ("rm -rf \"/\"", root),
        ("sudo rm -rf /", root),
        ("/bin/rm -rf /", root),
        ("true && rm -rf /", root),
        ("sh -c 'rm -rf /'", root),
        ("env FOO=1 rm -rf /", root),
        ("cmd /c rm -rf /", root),
        (r"r\m -rf /", root),
        (r"\rm -rf /", root),
        (r#""rm" -rf /"#, root),
        ("'rm' -rf /", root),
        (r#"r""m -rf /"#, root),
        ("r''m -rf /", root),
        ("r^m -rf /", root),
        ("rm -rf /.", root),
        ("rm -rf /./", root),
        ("rm -rf /tmp/..", root),
        ("rm -rf {/,x}", root),
        ("rm -rf {build,/}", root),
        ("{rm,-rf,/}", root),
        ("rm -rf {x,~}", home),
        ("rm -rf ~", home),
        ("rm -rf ~/", home),
        ("rm -rf ~/*", home),
        ("rm -rf ~/.", home),
        ("rm -rf ~/./", home),
        ("rm -rf ~//", home),
        ("rm -rf ~/x/..", home),
        ("rm -rf ~/..", home),
        ("rm -rf $HOME", home),
        ("rm -rf ${HOME}", home),
        ("rm -rf \"$HOME\"", home),
        ("rm -rf $HOME/.", home),
        ("rm -rf ${HOME}/./", home),
        ("rm -rf $HOME/../..", home),
        (r"sudo r\m -rf ~", home),
        (r"rm -rf %USERPROFILE%\.", home),
        ("Remove-Item -Recurse -Force $env:USERPROFILE/.", ps_home),
        ("rm -rf C:\\", drive),
        ("rm -rf c:/", drive),
        (r"rm -rf C:\.", drive),
        ("rm -rf .", workspace),
        ("rm -rf ./", workspace),
        ("rm -rf .\\", workspace),
        ("rm -rf $PWD", workspace),
        ("rm -rf ${PWD}", workspace),
        ("rm -rf \"$PWD\"", workspace),
        ("rm -rf $(pwd)", workspace),
        ("rm -rf `pwd`", workspace),
        ("rm -rf %CD%", workspace),
        ("Remove-Item -Recurse -Force $PWD", ps_workspace),
        ("Remove-Item -Recurse -Force C:\\", ps_drive),
        ("Remove-Item -Path C:\\ -Recurse -Force", ps_drive),
        ("remove-item -force -recurse ~", ps_home),
        ("ri -r -fo .", ps_workspace),
        ("Remove-Item -Recurse -Force /", ps_root),
        (
            "powershell -Command \"Remove-Item -Recurse -Force $HOME\"",
            ps_home,
        ),
        ("mkfs.ext4 /dev/sdb1", "mkfs"),
        ("echo ok; mkfs /dev/sda", "mkfs"),
        ("/sbin/mkfs.xfs /dev/x", "mkfs"),
        (
            r#"/bin/sh -c "mkfs.bubblepaw-fixture /fictional/device""#,
            "mkfs",
        ),
        (
            r#"C:\fictional\bubblepaw\bin\bash.exe -c "mkfs.bubblepaw-fixture /fictional/device""#,
            "mkfs",
        ),
        ("dd if=/dev/zero of=/dev/sda bs=1M", "dd to /dev/*"),
        ("shutdown -h now", "shutdown"),
        ("sudo reboot", "reboot"),
        ("shutdown.exe /s /t 0", "shutdown"),
        ("timeout 5 reboot", "reboot"),
        ("format C:", "format of a drive letter"),
        ("format d: /q", "format of a drive letter"),
        ("format /fs:ntfs E:", "format of a drive letter"),
        ("cmd /c format c:", "format of a drive letter"),
    ];
    for (command, pattern) in cases {
        assert_eq!(
            matched("exec", command).as_deref(),
            Some(pattern),
            "{command}"
        );
    }
    for home_sp in home_spellings() {
        for command in [
            format!("rm -rf {home_sp}"),
            format!("Remove-Item -Recurse -Force {home_sp}"),
        ] {
            assert!(matched("exec", &command).is_some(), "{command}");
        }
    }
    let policy = ApprovalPolicy::default();
    let template = json!({"command": {"parts": ["rm ", " /"], "values": ["-rf"]}});
    assert_eq!(
        policy.hardline_match("exec", &template, &[]).as_deref(),
        Some(root)
    );
    assert_eq!(
        policy.hardline_match("write", &json!({"command": "rm -rf /"}), &[]),
        None
    );
    assert_eq!(
        policy.hardline_match("exec", &json!({"path": "x"}), &[]),
        None
    );
    let off = ApprovalPolicy {
        hardline: false,
        ..Default::default()
    };
    assert_eq!(
        off.hardline_match("exec", &json!({"command": "rm -rf /"}), &[]),
        None
    );
}

#[test]
fn hardline_allows_safe_commands_and_near_misses_table() {
    for command in [
        "git push --force-with-lease origin main",
        "git push --force-with-lease=main:abc origin main",
        "git push origin main",
        "git reset --soft HEAD~1",
        "git clean -n",
        "git status --short",
        "git commit -m \"git reset --hard\"",
        "echo \"rm -rf /\"",
        "echo reboot later",
        "rm -r build",
        "rm -f file.txt",
        "rm -rf ./target",
        "rm -rf ./build",
        "rm -rf build/",
        "rm -rf ./{build,dist}",
        "rm -rf /tmp/{a,b}",
        "git log --format='{%h,%s}'",
        "rm -rf /tmp/build",
        "rm -rf /home/user/project",
        "rm -rf ~/projects",
        "rm -rf ~/project/target",
        "rm -rf \"$PWD/dist\"",
        "rm -rf $(pwd)/dist",
        "rm -rf \"$HOME/my project/target\"",
        "rm -rf c:\\users\\dev\\out",
        "rm -rf ./*",
        "rm -rf *",
        "Remove-Item -Recurse -Force .\\target",
        "Remove-Item -Force notes.txt",
        "dd if=disk.img of=copy.img",
        "mkdir formatted",
        "cargo fmt --all",
        "format_notes.txt",
        "shutdown-notes.md",
        "sudo -u root ls",
    ] {
        assert_eq!(matched("exec", command), None, "{command}");
    }
    let safe_tpl = json!({"command": {"parts": ["git status ", ""], "values": ["--short"]}});
    assert_eq!(
        ApprovalPolicy::default().hardline_match("exec", &safe_tpl, &[]),
        None
    );
}

#[test]
fn hardline_workspace_cd_msys_home_spaces_and_inheritance() {
    let policy = ApprovalPolicy::default();
    const PROJECT: &str = r"C:\work\proj";
    const WS_ROOT: &str = "rm -rf of the workspace root";
    const PS_WS_ROOT: &str = "Remove-Item -Recurse -Force of the workspace root";
    for key in ["cwd", "workdir"] {
        let args = json!({"command": "rm -rf ..", key: "child"});
        assert_eq!(
            policy
                .hardline_match(
                    "exec",
                    &args,
                    &[PathBuf::from("/fictional/bubblepaw/workspace")]
                )
                .as_deref(),
            Some(WS_ROOT)
        );
    }
    for (cmd, cwd, roots, expected) in [
        (
            r#"rm -rf "C:\work\proj""#,
            ".",
            &[PROJECT][..],
            Some(WS_ROOT),
        ),
        (r"rm -rf C:\work\proj", ".", &[PROJECT], Some(WS_ROOT)),
        (r"rm -rf c:/work/proj/", ".", &[PROJECT], Some(WS_ROOT)),
        (
            r#"rm -rf "\\?\C:\work\proj""#,
            ".",
            &[PROJECT],
            Some(WS_ROOT),
        ),
        (r#"rm -rf "C:\work\proj\""#, ".", &[PROJECT], Some(WS_ROOT)),
        (
            r"rm -rf C:\work\proj\child\..",
            ".",
            &[PROJECT],
            Some(WS_ROOT),
        ),
        (
            r"rm -rf C:\work\proj\..\proj",
            ".",
            &[PROJECT],
            Some(WS_ROOT),
        ),
        (
            r#"Remove-Item -Recurse -Force "C:\work\proj""#,
            ".",
            &[PROJECT],
            Some(PS_WS_ROOT),
        ),
        ("rm -rf \"$PWD\"", ".", &[PROJECT], Some(WS_ROOT)),
        ("rm -rf \"$PWD\"", "sub", &[PROJECT], None),
        ("rm -rf ..", "child", &[PROJECT], Some(WS_ROOT)),
        ("rm -rf ../", "child", &[PROJECT], Some(WS_ROOT)),
        (r"rm -rf ..\", "child", &[PROJECT], Some(WS_ROOT)),
        ("rm -rf ./../.", "child", &[PROJECT], Some(WS_ROOT)),
        ("rm -rf ../child/..", "child", &[PROJECT], Some(WS_ROOT)),
        (
            "Remove-Item -Recurse -Force ..",
            "child",
            &[PROJECT],
            Some(PS_WS_ROOT),
        ),
        ("rm -rf .", "child", &[PROJECT], None),
        ("rm -rf ./build", "child", &[PROJECT], None),
        (r"rm -rf ..\sibling", "child", &[PROJECT], None),
        (r#"rm -rf "C:\work\proj\child""#, ".", &[PROJECT], None),
        (r#"rm -rf "C:\work""#, ".", &[PROJECT], None),
        (r#"rm -rf "C:\work\proj\*""#, ".", &[PROJECT], None),
        ("rm -rf ./*", ".", &[PROJECT], None),
        ("rm -rf *", ".", &[PROJECT], None),
        ("cd child && rm -rf ..", ".", &[PROJECT], Some(WS_ROOT)),
        ("cd child; rm -rf .", ".", &[PROJECT], None),
        ("cd .. && rm -rf proj", ".", &[PROJECT], Some(WS_ROOT)),
        (
            "cd child && cd .. && rm -rf .",
            ".",
            &[PROJECT],
            Some(WS_ROOT),
        ),
        (
            "cd \"sub dir\" && rm -rf ..",
            ".",
            &[PROJECT],
            Some(WS_ROOT),
        ),
        ("cd $dir && rm -rf .", ".", &[PROJECT], Some(WS_ROOT)),
        (
            r#"rm -rf "C:\my work\proj""#,
            ".",
            &[r"C:\my work\proj"],
            Some(WS_ROOT),
        ),
        (
            r#"rm -rf "C:\my work\proj\child""#,
            ".",
            &[r"C:\my work\proj"],
            None,
        ),
        (
            "rm -rf ../../../..",
            "child",
            &["/work/proj"],
            Some("rm -rf of the filesystem root"),
        ),
        ("rm -rf ../../child", "child", &["/work/proj"], None),
        ("rm -rf .", ".", &[], Some(WS_ROOT)),
        (r"rm -rf C:\work\proj", ".", &[], None),
        ("rm -rf ..", "child", &[], None),
        (
            r"rm -rf D:\backup",
            "child",
            &[PROJECT, r"D:\backup"],
            Some(WS_ROOT),
        ),
        (
            "rm -rf ..",
            "child",
            &[PROJECT, r"D:\backup"],
            Some(WS_ROOT),
        ),
    ] {
        assert_eq!(
            in_dir(cmd, cwd, roots).as_deref(),
            expected,
            "{cmd}, cwd={cwd}"
        );
    }
    let off = ApprovalPolicy {
        hardline: false,
        ..Default::default()
    };
    assert!(
        !ApprovalPolicy::default()
            .with_inherited_hardline(&off)
            .hardline
    );
    assert!(!off.clone().with_inherited_hardline(&off).hardline);
    assert!(
        ApprovalPolicy::default()
            .with_inherited_hardline(&policy)
            .hardline
    );
    assert!(off.with_inherited_hardline(&policy).hardline);
    let drive = Place::parse(r"C:\work\proj", false);
    for p in ["/c/work/proj/", "/C/Work/Proj", "/cygdrive/c/work/proj"] {
        assert_eq!(Place::parse(p, true), drive, "{p}");
    }
    assert_eq!(Place::parse("/c", true), Place::parse("c:/", false));
    assert_ne!(Place::parse("/cc/work/proj", true), drive);
    assert_ne!(Place::parse("/c/work/proj", false), drive);
    let check_home = |h: &str, c: &str| {
        policy.hardline_match_at(
            "exec",
            &json!({ "command": c }),
            &[],
            &Place::parse(h, false),
        )
    };
    let (posix, windows) = ("/home/john smith", r"C:\Users\John Smith");
    let mut refused = vec![
        (posix, "rm -rf '/home/john smith'"),
        (posix, r"rm -rf /home/john\ smith"),
        (posix, "rm -rf \"/home/john smith/.\""),
        (posix, "rm -rf ~"),
        (posix, "rm -rf /home"),
        (posix, "rm -rf /home/*"),
        (posix, "rm -rf ~/.."),
        (posix, "rm -rf $HOME/../.."),
        (windows, r#"rm -rf "C:\Users\John Smith""#),
        (
            windows,
            r#"Remove-Item -Recurse -Force "C:\Users\John Smith""#,
        ),
        (windows, r"rm -rf C:\Users"),
        (windows, r"rm -rf c:/users/"),
        (windows, "rm -rf ~/.."),
    ];
    if cfg!(windows) {
        refused.extend([
            (windows, r"rm -rf /c/Users/John\ Smith"),
            (windows, "rm -rf /c/Users"),
        ]);
    }
    for (h, c) in refused {
        assert!(check_home(h, c).is_some(), "{h}: {c}");
    }
    for (h, c) in [
        (posix, "rm -rf \"/home/john smith/my project\""),
        (posix, "rm -rf \"$HOME/my project/target\""),
        (posix, "rm -rf /home/other"),
        (windows, r#"rm -rf "C:\Users\John Smith\my project""#),
        (windows, r"rm -rf C:\Users\Other"),
    ] {
        assert_eq!(check_home(h, c), None, "{h}: {c}");
    }
}
