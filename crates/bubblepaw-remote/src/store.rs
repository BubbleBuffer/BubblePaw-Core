//! Caller-located JSON pairing stores. One writer owns each path.

use std::collections::BTreeMap;
#[cfg(not(target_arch = "wasm32"))]
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(target_arch = "wasm32")]
use bubblepaw_web::{
    clock::{SystemTime, UNIX_EPOCH},
    fs::{self, File, OpenOptions},
};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::device::{DeviceId, noise_public_key};
use crate::{Error, Result};

const MAX_STORE_BYTES: u64 = 4 * 1024 * 1024;

/// Host authorization metadata; enforcement belongs to the host dispatcher.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    Read,
    Edit,
    Full,
}

/// What sort of device a peer says it is. The device declares it while
/// pairing, so it never raises what the device may do. For all but `Browser`
/// it is only a display hint (an icon); a host may give a `Browser` less than
/// its pairing offer names. Entries written before kinds existed read as
/// `Other`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    Desktop,
    Phone,
    Tablet,
    /// A page in a web browser. Hosts that predate this kind refuse it.
    Browser,
    #[default]
    Other,
}

impl DeviceKind {
    fn is_other(&self) -> bool {
        *self == Self::Other
    }
}

/// Unix seconds now.
pub fn unix_now() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_secs())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PairedClient {
    pub public_key: [u8; 32],
    pub name: String,
    pub profile: Profile,
    /// When the host approved the pairing, in Unix seconds. Absent in older files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired_at: Option<u64>,
    /// What the device declared while pairing (`Other` when it did not).
    #[serde(default, skip_serializing_if = "DeviceKind::is_other")]
    pub kind: DeviceKind,
    /// Unix seconds of the last accepted tunnel; the host writes it at most
    /// once a minute per device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<u64>,
    /// Whether the host user let this device send its model traffic through
    /// this host (see `docs/remote.md`, "Model traffic through a paired
    /// device"). A grant of its own, separate from `profile`; older files and
    /// older pairings read as `false`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub egress: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PairedHost {
    pub id: String,
    pub public_key: [u8; 32],
    pub name: String,
    pub reach_address: String,
    /// The profile the host granted this device when it approved the pairing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<Profile>,
    /// When the host approved the pairing, in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired_at: Option<u64>,
    /// Unix seconds of the last tunnel this device opened to the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_connected: Option<u64>,
    /// Whether the host granted this device model-traffic forwarding when it
    /// approved the pairing.
    #[serde(default, skip_serializing_if = "is_false")]
    pub egress: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

pub trait PeerRecord: Clone + Serialize + DeserializeOwned {
    fn public_key(&self) -> &[u8; 32];
    fn validate(&self) -> Result<()>;

    /// Whether a stored entry is of a sort this version does not know. Such an
    /// entry is set aside: it is never listed or authorized, but stays in the
    /// file until it is revoked or replaced.
    fn is_unknown(_entry: &serde_json::Value) -> bool {
        false
    }

    fn id(&self) -> DeviceId {
        DeviceId::from_public_key(self.public_key())
    }
}

impl PeerRecord for PairedClient {
    fn public_key(&self) -> &[u8; 32] {
        &self.public_key
    }

    fn validate(&self) -> Result<()> {
        validate_name(&self.name)?;
        noise_public_key(&self.public_key)?;
        Ok(())
    }

    fn is_unknown(entry: &serde_json::Value) -> bool {
        entry
            .get("kind")
            .is_some_and(|kind| kind.is_string() && DeviceKind::deserialize(kind).is_err())
    }
}

impl PeerRecord for PairedHost {
    fn public_key(&self) -> &[u8; 32] {
        &self.public_key
    }

    fn validate(&self) -> Result<()> {
        validate_name(&self.name)?;
        noise_public_key(&self.public_key)?;
        if DeviceId::parse(&self.id)? != self.id() {
            return Err(Error::Protocol(
                "stored host ID does not match its public key",
            ));
        }
        if self.reach_address.is_empty() || self.reach_address.len() > 2048 {
            return Err(Error::Protocol("invalid host reach address"));
        }
        Ok(())
    }
}

pub(crate) fn validate_name(name: &str) -> Result<()> {
    if name.trim().is_empty() || name.len() > 256 || name.chars().any(char::is_control) {
        return Err(Error::Protocol(
            "device name must contain 1..256 non-control bytes",
        ));
    }
    Ok(())
}

/// An atomic snapshot store. Serialize modifications through a single owner;
/// concurrent writers to the same path would overwrite each other's snapshots.
pub struct PairStore<T> {
    path: PathBuf,
    entries: BTreeMap<String, T>,
    /// Entries of a sort this version does not know (see
    /// [`PeerRecord::is_unknown`]), as they were read.
    refused: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Document<T> {
    version: u8,
    devices: T,
}

impl<T: PeerRecord> PairStore<T> {
    /// A missing file means an empty store. Corruption is an error, never a reset.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    path,
                    entries: BTreeMap::new(),
                    refused: BTreeMap::new(),
                });
            }
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_STORE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_STORE_BYTES {
            return Err(Error::Protocol("pairing store exceeds maximum size"));
        }
        let document: Document<BTreeMap<String, serde_json::Value>> =
            serde_json::from_slice(&bytes)?;
        if document.version != 1 {
            return Err(Error::Protocol("unsupported pairing store version"));
        }
        let (refused, known): (BTreeMap<_, _>, BTreeMap<_, _>) = document
            .devices
            .into_iter()
            .partition(|(_, entry)| T::is_unknown(entry));
        let mut entries = BTreeMap::new();
        for (id, entry) in known {
            let peer: T = serde_json::from_value(entry)?;
            peer.validate()?;
            if id != peer.id().to_string() {
                return Err(Error::Protocol(
                    "stored device ID does not match its public key",
                ));
            }
            entries.insert(id, peer);
        }
        if !refused.is_empty() {
            tracing::warn!(
                "{} paired device(s) of an unknown kind are refused; a newer version wrote them",
                refused.len()
            );
        }
        Ok(Self {
            path,
            entries,
            refused,
        })
    }

    pub fn get(&self, id: &DeviceId) -> Option<&T> {
        self.entries.get(&id.to_string())
    }

    pub fn devices(&self) -> impl Iterator<Item = (&str, &T)> {
        self.entries.iter().map(|(id, entry)| (id.as_str(), entry))
    }

    pub fn public_keys(&self) -> Vec<[u8; 32]> {
        self.entries
            .values()
            .map(|peer| *peer.public_key())
            .collect()
    }

    /// Pre-commit failures leave memory unchanged. After rename, memory follows
    /// the new file even if directory sync reports `Error::StoreDurability`.
    pub fn insert(&mut self, peer: T) -> Result<()> {
        peer.validate()?;
        let mut entries = self.entries.clone();
        let id = peer.id().to_string();
        let mut refused = self.refused.clone();
        refused.remove(&id);
        entries.insert(id, peer);
        self.persist(entries, refused)
    }

    /// Change one stored entry and save. Returns false (writing nothing) when
    /// the device is not in the store, so a revoked device is never re-added.
    pub fn update(&mut self, id: &DeviceId, change: impl FnOnce(&mut T)) -> Result<bool> {
        let mut entries = self.entries.clone();
        let Some(entry) = entries.get_mut(&id.to_string()) else {
            return Ok(false);
        };
        change(entry);
        entry.validate()?;
        self.persist(entries, self.refused.clone())?;
        Ok(true)
    }

    /// Remove every entry and save. Returns how many there were.
    pub fn clear(&mut self) -> Result<usize> {
        let count = self.entries.len() + self.refused.len();
        if count > 0 {
            self.persist(BTreeMap::new(), BTreeMap::new())?;
        }
        Ok(count)
    }

    pub fn revoke(&mut self, id: &DeviceId) -> Result<bool> {
        let id = id.to_string();
        let (mut entries, mut refused) = (self.entries.clone(), self.refused.clone());
        if entries.remove(&id).is_none() && refused.remove(&id).is_none() {
            return Ok(false);
        }
        self.persist(entries, refused)?;
        Ok(true)
    }

    fn persist(
        &mut self,
        entries: BTreeMap<String, T>,
        refused: BTreeMap<String, serde_json::Value>,
    ) -> Result<()> {
        self.persist_with_sync(entries, refused, sync_directory)
    }

    fn persist_with_sync(
        &mut self,
        entries: BTreeMap<String, T>,
        refused: BTreeMap<String, serde_json::Value>,
        sync: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> Result<()> {
        let mut devices = refused.clone();
        for (id, entry) in &entries {
            devices.insert(id.clone(), serde_json::to_value(entry)?);
        }
        let bytes = serde_json::to_vec_pretty(&Document {
            version: 1,
            devices,
        })?;
        if bytes.len() as u64 > MAX_STORE_BYTES {
            return Err(Error::Protocol("pairing store exceeds maximum size"));
        }
        let parent = self
            .path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let mut random = [0u8; 16];
        OsRng
            .try_fill_bytes(&mut random)
            .map_err(|_| Error::Protocol("OS randomness unavailable"))?;
        let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let temp_path = parent.join(format!(".bubblepaw-pairs-{suffix}.tmp"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let result = (|| -> Result<()> {
            let mut file = options.open(&temp_path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp_path, &self.path)?;
            self.entries = entries;
            self.refused = refused;
            sync(parent).map_err(Error::StoreDurability)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp_path);
        }
        result
    }
}

fn sync_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Saved client profiles are the host's admission policy.
impl crate::trust::PeerAuthorizer for PairStore<PairedClient> {
    fn authorize(&self, id: &DeviceId, public_key: &crate::trust::PublicKey) -> Option<Profile> {
        self.get(id)
            .filter(|peer| peer.public_key == *public_key)
            .map(|peer| peer.profile)
    }
}

/// A saved host grants a `Full` connection; request permissions remain a host
/// dispatcher concern. Host records do not contain a per-host profile.
impl crate::trust::PeerAuthorizer for PairStore<PairedHost> {
    fn authorize(&self, id: &DeviceId, public_key: &crate::trust::PublicKey) -> Option<Profile> {
        self.get(id)
            .filter(|peer| peer.public_key == *public_key)
            .map(|_| Profile::Full)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::DeviceKey;

    #[test]
    fn directory_sync_failure_preserves_the_committed_revocation_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clients.json");
        let mut store = PairStore::<PairedClient>::open(&path).unwrap();
        let key = DeviceKey::from_seed(&[19; 32]);
        store
            .insert(PairedClient {
                public_key: key.public_key(),
                name: "Phone".into(),
                profile: Profile::Full,
                paired_at: None,
                kind: DeviceKind::Other,
                last_seen: None,
                egress: false,
            })
            .unwrap();
        let result = store.persist_with_sync(BTreeMap::new(), BTreeMap::new(), |_| {
            Err(std::io::Error::other("injected directory sync failure"))
        });
        assert!(matches!(result, Err(Error::StoreDurability(_))));
        assert!(
            store.get(&key.id()).is_none(),
            "rename already committed the revocation"
        );
        assert!(
            PairStore::<PairedClient>::open(&path)
                .unwrap()
                .get(&key.id())
                .is_none()
        );
    }
}
