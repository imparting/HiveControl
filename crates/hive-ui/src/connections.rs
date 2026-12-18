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

impl SavedConnections {
    pub fn load() -> Self {
        std::fs::read(Self::path())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let path = Self::path();
        let Some(parent) = path.parent() else {
            return;
        };
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        let Ok(bytes) = serde_json::to_vec_pretty(self) else {
            return;
        };
        let temporary = path.with_extension("json.tmp");
        if std::fs::write(&temporary, &bytes).is_err() {
            return;
        }
        if std::fs::rename(&temporary, &path).is_err() {
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::rename(&temporary, &path);
        }
    }

    pub fn find(&self, address: &str) -> Option<&SavedHost> {
        self.hosts.iter().find(|host| host.address == address)
    }

    pub fn for_device(&self, agent_id: Uuid, address: &str) -> Option<&SavedHost> {
        self.hosts
            .iter()
            .find(|host| host.agent_id == Some(agent_id))
            .or_else(|| self.find(address))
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
