use super::MAX_BODY;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

fn safe_name(name: &str) -> bool {
    (1..=100).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
        && !name.starts_with('.')
}

/// `<data dir>/auth/opencode-console-<account>.json`.
pub fn credential_path(data_dir: &Path, account: &str) -> Result<PathBuf> {
    ensure!(
        safe_name(account),
        "OpenCode login account names use letters, digits, '.', '_' and '-'"
    );
    Ok(data_dir
        .join("auth")
        .join(format!("opencode-console-{account}.json")))
}

/// A BubblePaw-owned console session. `Debug` never shows the tokens.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ConsoleCredential {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: DateTime<Utc>,
    pub org_id: String,
}

impl std::fmt::Debug for ConsoleCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsoleCredential")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

pub(super) fn token_text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty() && text.len() <= 16_384 && !text.contains(['\r', '\n']))
        .map(str::to_owned)
}

/// Token responses: device grant and refresh grant. A refresh may omit the
/// organization or a rotated refresh token; the previous values then stay.
pub(super) fn credential_from(
    body: &Value,
    now: DateTime<Utc>,
    previous: Option<&ConsoleCredential>,
) -> Option<ConsoleCredential> {
    let access_token = token_text(&body["access_token"])?;
    let refresh_token = token_text(&body["refresh_token"])
        .or_else(|| previous.map(|old| old.refresh_token.clone()))?;
    let org_id = body["org_id"]
        .as_str()
        .filter(|org| safe_header(org))
        .map(str::to_owned)
        .or_else(|| previous.map(|old| old.org_id.clone()))?;
    let seconds = body["expires_in"]
        .as_i64()
        .or_else(|| body["expires_in"].as_f64().map(|value| value as i64))
        .filter(|seconds| *seconds > 0)
        .unwrap_or(3600)
        .min(366 * 24 * 3600);
    Some(ConsoleCredential {
        access_token,
        refresh_token,
        expires_at: now + Duration::seconds(seconds),
        org_id,
    })
}

pub(super) fn safe_header(value: &str) -> bool {
    (1..=200).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Reads at most 1 MB; a missing, oversized or malformed file is no credential.
pub fn read_credential(path: &Path) -> Option<(ConsoleCredential, [u8; 32])> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_BODY as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_BODY {
        return None;
    }
    let credential: ConsoleCredential = serde_json::from_slice(&bytes).ok()?;
    let valid = token_text(&Value::from(credential.access_token.as_str())).is_some()
        && token_text(&Value::from(credential.refresh_token.as_str())).is_some()
        && safe_header(&credential.org_id);
    valid.then(|| (credential, Sha256::digest(&bytes).into()))
}

/// Replaces the file atomically (temporary file in the same directory, then
/// rename), user-only on Unix. Returns the fingerprint of what was written.
pub fn write_credential(path: &Path, credential: &ConsoleCredential) -> Result<[u8; 32]> {
    let directory = path.parent().context("credential path has no directory")?;
    std::fs::create_dir_all(directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))?;
    }
    let bytes = serde_json::to_vec_pretty(credential)?;
    // NamedTempFile is created 0600 on Unix.
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(&bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)
        .map_err(|error| anyhow::anyhow!("could not store the OpenCode login: {}", error.error))?;
    Ok(Sha256::digest(&bytes).into())
}

/// Returns whether a stored login existed.
pub fn delete_credential(path: &Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}
