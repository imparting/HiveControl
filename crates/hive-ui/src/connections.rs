use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_SAVED_HOSTS: usize = 30;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SavedHost {
    /// Normalized `address:port` target used by the console.
    pub address: String,
    pub name: String,
    pub password: String,
    pub last_used: u64,
    /// Stable Agent id advertised on the LAN, when known.
    pub agent_id: Option<Uuid>,
    /// True only after an authentication handshake succeeded. A verified
    /// entry may legitimately carry an empty password.
    pub verified: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SavedConnections {
    /// Most recently used first.
    pub hosts: Vec<SavedHost>,
}

/// Atomically replaces `path` with `bytes`: writes a uniquely named
/// sibling temp file, fsyncs it, then uses the service config module's
/// MoveFileEx-based replace (REPLACE_EXISTING | WRITE_THROUGH). The
/// previous implementation deleted the target before renaming, so a
/// crash or a failed second rename destroyed the only good copy.
pub(crate) fn atomic_write(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let temporary = path.with_extension(format!(
        "json.{}.{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        nanos
    ));
    {
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    match hive_service::config::replace_file(&temporary, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            Err(error)
        }
    }
}

impl SavedConnections {
    pub fn load() -> Self {
        let mut loaded: Self = std::fs::read(Self::path())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        for host in &mut loaded.hosts {
            host.password = hive_service::dpapi::decode_secret(&host.password);
        }
        loaded
    }

    pub fn save(&self) {
        let mut stored = self.clone();
        for host in &mut stored.hosts {
            host.password = hive_service::dpapi::encode_secret(&host.password, false);
        }
        let Ok(bytes) = serde_json::to_vec_pretty(&stored) else {
            return;
        };
        let _ = atomic_write(&Self::path(), &bytes);
    }

    pub fn find(&self, address: &str) -> Option<&SavedHost> {
        self.hosts.iter().find(|host| host.address == address)
    }

    pub fn for_device(&self, agent_id: Uuid, address: &str) -> Option<&SavedHost> {
        // A saved credential is only offered when BOTH the stable agent id
        // and the address match (or the entry predates agent ids). Matching
        // on agent_id alone would let a spoofed discovery reply that copies
        // a known agent id harvest the saved password at an attacker IP.
        self.hosts
            .iter()
            .find(|host| host.agent_id == Some(agent_id) && host.address == address)
            .or_else(|| {
                self.hosts
                    .iter()
                    .find(|host| host.agent_id.is_none() && host.address == address)
            })
    }

    pub fn password_for(&self, address: &str) -> Option<&str> {
        self.find(address)
            .map(|host| host.password.as_str())
            .filter(|password| !password.is_empty())
    }

    pub fn credential_for(&self, agent_id: Uuid, address: &str) -> Option<&str> {
        self.for_device(agent_id, address)
            .filter(|host| host.verified)
            .map(|host| host.password.as_str())
    }

    pub fn is_verified(&self, agent_id: Uuid, address: &str) -> bool {
        self.credential_for(agent_id, address).is_some()
    }

    pub fn last_password(&self) -> Option<&str> {
        self.hosts
            .iter()
            .find(|host| !host.password.is_empty())
            .map(|host| host.password.as_str())
    }

    pub fn remember_verified(
        &mut self,
        agent_id: Option<Uuid>,
        address: &str,
        name: &str,
        password: &str,
    ) {
        let address = address.trim();
        if address.is_empty() {
            return;
        }
        self.hosts.retain(|host| {
            host.address != address && !(agent_id.is_some() && host.agent_id == agent_id)
        });
        self.hosts.insert(
            0,
            SavedHost {
                address: address.to_owned(),
                name: name.trim().to_owned(),
                password: password.to_owned(),
                last_used: unix_now(),
                agent_id,
                verified: true,
            },
        );
        self.hosts.truncate(MAX_SAVED_HOSTS);
    }

    pub fn remember(&mut self, address: &str, name: &str, password: &str) {
        self.remember_verified(None, address, name, password);
    }

    pub fn forget(&mut self, address: &str) {
        self.hosts.retain(|host| host.address != address);
    }

    pub fn forget_agent(&mut self, agent_id: Uuid) {
        self.hosts.retain(|host| host.agent_id != Some(agent_id));
    }

    pub fn path() -> PathBuf {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
            .unwrap_or_else(std::env::temp_dir)
            .join("HiveControl")
            .join("connections.json")
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembering_a_host_updates_and_reorders_it() {
        let mut saved = SavedConnections::default();
        let id_a = Uuid::from_u128(1);
        let id_b = Uuid::from_u128(2);
        saved.remember_verified(Some(id_a), "192.168.1.20:47810", "PC-20", "first");
        saved.remember_verified(Some(id_b), "192.168.1.21:47810", "PC-21", "second");
        saved.remember_verified(Some(id_a), "192.168.1.20:47810", "PC-20", "updated");
        assert_eq!(saved.hosts.len(), 2);
        assert_eq!(saved.hosts[0].address, "192.168.1.20:47810");
        assert_eq!(
            saved.credential_for(id_a, "192.168.1.20:47810"),
            Some("updated")
        );
    }

    #[test]
    fn verified_passwordless_host_is_remembered() {
        let mut saved = SavedConnections::default();
        let id = Uuid::from_u128(3);
        saved.remember_verified(Some(id), "10.0.0.8:47810", "Lab", "");
        assert!(saved.is_verified(id, "10.0.0.8:47810"));
        assert_eq!(saved.credential_for(id, "10.0.0.8:47810"), Some(""));
        assert_eq!(saved.password_for("10.0.0.8:47810"), None);
    }

    #[test]
    fn saved_hosts_round_trip_as_json() {
        let mut saved = SavedConnections::default();
        saved.remember("10.0.0.8:47810", "Lab", "secret");
        let bytes = serde_json::to_vec(&saved).unwrap();
        let decoded: SavedConnections = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded, saved);
    }

    #[test]
    fn forgetting_a_host_removes_its_password() {
        let mut saved = SavedConnections::default();
        saved.remember("10.0.0.8:47810", "Lab", "secret");
        saved.forget("10.0.0.8:47810");
        assert!(saved.hosts.is_empty());
        assert_eq!(saved.password_for("10.0.0.8:47810"), None);
    }
}

#[cfg(test)]
mod atomic_write_tests {
    use super::*;

    #[test]
    fn credential_requires_matching_id_and_address() {
        let mut saved = SavedConnections::default();
        let id = Uuid::new_v4();
        saved.remember_verified(Some(id), "192.168.1.20:47810", "PC", "secret");
        assert_eq!(
            saved.credential_for(id, "192.168.1.20:47810"),
            Some("secret")
        );
        // Same id but a different address (spoofed discovery reply served
        // from an attacker host) must not receive the saved password.
        assert_eq!(saved.credential_for(id, "192.168.1.99:47810"), None);
        // Same address but a different id must not either.
        assert_eq!(
            saved.credential_for(Uuid::new_v4(), "192.168.1.20:47810"),
            None
        );
    }

    #[test]
    fn atomic_write_replaces_existing_content() {
        let directory = std::env::temp_dir().join(format!(
            "hivecontrol-atomic-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = directory.join("settings.json");
        atomic_write(&path, b"one").unwrap();
        atomic_write(&path, b"two-two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two-two");
        let leftovers: Vec<_> = std::fs::read_dir(&directory)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(leftovers.len(), 1, "no temp files must remain");
        std::fs::remove_dir_all(directory).unwrap();
    }
}
