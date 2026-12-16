//! The operating system in the `Execution environment` prompt line, with its
//! version, such as `Windows 11 (10.0.26100, x86_64)`. It is read once per
//! process, so the prompt prefix stays byte-stable for caching.
use crate::process_output;
use std::{fs, sync::OnceLock, time::Duration};
use tokio::process::Command;

/// The label for this machine. Any source that cannot be read falls back to
/// `std::env::consts::OS` and the architecture.
pub fn os_label() -> &'static str {
    static LABEL: OnceLock<String> = OnceLock::new();
    LABEL.get_or_init(detect).as_str()
}

fn detect() -> String {
    let os = std::env::consts::OS;
    let found = match os {
        "linux" => linux(),
        "macos" => macos(),
        "windows" => windows(),
        _ => None,
    };
    compose(os, found, std::env::consts::ARCH)
}

/// Joins a found name and its optional detail with the architecture. Without
/// a name the label is the plain OS constant and the architecture.
fn compose(os: &str, found: Option<(String, Option<String>)>, arch: &str) -> String {
    match found {
        Some((name, Some(detail))) => format!("{name} ({detail}, {arch})"),
        Some((name, None)) => format!("{name} ({arch})"),
        None => format!("{os} ({arch})"),
    }
}

fn linux() -> Option<(String, Option<String>)> {
    let release = fs::read_to_string("/etc/os-release")
        .or_else(|_| fs::read_to_string("/usr/lib/os-release"))
        .ok()?;
    let name = parse_os_release(&release)?;
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|kernel| kernel.trim().to_owned())
        .filter(|kernel| !kernel.is_empty())
        .map(|kernel| format!("Linux {kernel}"));
    Some((name, kernel))
}

fn macos() -> Option<(String, Option<String>)> {
    let plist = fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist").ok()?;
    Some((format!("macOS {}", parse_product_version(&plist)?), None))
}

fn windows() -> Option<(String, Option<String>)> {
    let mut command = Command::new("cmd");
    command.args(["/d", "/c", "ver"]);
    let output = process_output::output_blocking(command, Duration::from_secs(2)).ok()??;
    let (major, minor, build) = parse_ver(&String::from_utf8_lossy(&output.stdout))?;
    Some((
        windows_name(major, minor, build),
        Some(format!("{major}.{minor}.{build}")),
    ))
}

/// The `PRETTY_NAME` of an os-release file, such as `Ubuntu 24.04.1 LTS`.
fn parse_os_release(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="))
        .map(|name| name.trim().trim_matches('"').to_owned())
        .filter(|name| !name.is_empty())
}

/// The `ProductVersion` of a `SystemVersion.plist`: the first `<string>` after
/// its key, found by plain text search.
fn parse_product_version(plist: &str) -> Option<String> {
    let after_key = plist.split("<key>ProductVersion</key>").nth(1)?;
    let value = after_key
        .split("<string>")
        .nth(1)?
        .split("</string>")
        .next()?
        .trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// The `major.minor.build` in `cmd /c ver` output, such as
/// `Microsoft Windows [Version 10.0.26100.2033]`.
fn parse_ver(output: &str) -> Option<(u32, u32, u32)> {
    let version = output.split("[Version ").nth(1)?.split(']').next()?;
    let mut numbers = version
        .split('.')
        .take(3)
        .map(|part| part.parse::<u32>().ok());
    Some((numbers.next()??, numbers.next()??, numbers.next()??))
}

/// The product name for a Windows version. Build 22000 and later is Windows 11;
/// other major versions print as `major.minor`.
fn windows_name(major: u32, minor: u32, build: u32) -> String {
    match major {
        10 if build >= 22000 => "Windows 11".to_owned(),
        10 => "Windows 10".to_owned(),
        _ => format!("Windows {major}.{minor}"),
    }
}
