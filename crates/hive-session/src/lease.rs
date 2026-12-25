use std::collections::HashMap;

use hive_protocol::{HostId, LeaseEpoch};
use thiserror::Error;

pub const RECONNECT_GRACE_MS: u64 = 5_000;
pub const CLAIM_TTL_MS: u64 = 5_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseSnapshot {
    pub epoch: LeaseEpoch,
    pub host_id: HostId,
    pub host_name: String,
    pub paused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Idle,
    Hosting { sessions: usize },
    Controlled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RoleError {
    #[error("this computer is currently controlled by another host")]
    ControlledByAgent,
    #[error("this computer has no local host session to end")]
    NoHostSession,
}

/// Cross-process machine role coordination. A guard remains held until the
/// returned box is dropped; on Windows this is backed by named kernel mutexes
/// so process crashes release the role automatically.
pub type RoleGuard = Box<dyn Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MachineRoleError {
    #[error("this computer is currently controlled by another host")]
    ControlledByAgent,
    #[error("this computer is currently hosting a HiveControl session")]
    Hosting,
    #[error("machine role lock failed: {0}")]
    Backend(String),
}

pub trait MachineRoleLock: Send + Sync {
    fn host_active(&self) -> Result<bool, MachineRoleError>;
    fn agent_active(&self) -> Result<bool, MachineRoleError>;
    fn acquire_host(&self) -> Result<RoleGuard, MachineRoleError>;
    fn acquire_agent(&self) -> Result<RoleGuard, MachineRoleError>;
}
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LeaseError {
    #[error("the claim reservation is unknown or expired")]
    UnknownClaim,
    #[error("a local Host role prevents accepting agent control")]
    RoleLockedAsHost,
    #[error("the agent is already controlled by another host")]
    Occupied,
    #[error("this host does not own the active lease")]
    NotController,
    #[error("the lease epoch does not match")]
    EpochMismatch,
    #[error("the pending claim is not a force takeover")]
    NotForced,
    #[error("the pending claim has expired")]
    ClaimExpired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimDecision {
    Ready {
        epoch: LeaseEpoch,
        displaced: Option<LeaseSnapshot>,
    },
    Occupied {
        holder: LeaseSnapshot,
    },
    RoleLockedAsHost,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmOutcome {
    Activated {
        lease: LeaseSnapshot,
        displaced: Option<LeaseSnapshot>,
    },
    ReleaseRequired {
        old: LeaseSnapshot,
        new_epoch: LeaseEpoch,
    },
}

#[derive(Debug, Clone)]
struct PendingClaim {
    host_id: HostId,
    host_name: String,
    force: bool,
    expires_at_ms: u64,
}

#[derive(Debug, Clone)]
struct GraceLease {
    lease: LeaseSnapshot,
    until_ms: u64,
}

pub struct Coordinator {
    host_sessions: usize,
    active: Option<LeaseSnapshot>,
    grace: Option<GraceLease>,
    pending: HashMap<LeaseEpoch, PendingClaim>,
    next_epoch: u64,
}

impl Coordinator {
    pub fn new() -> Self {
        Self {
            host_sessions: 0,
            active: None,
            grace: None,
            pending: HashMap::new(),
            next_epoch: 1,
        }
    }

    pub fn role(&self) -> Role {
        if self.active.is_some() {
            Role::Controlled
        } else if self.host_sessions > 0 {
            Role::Hosting {
                sessions: self.host_sessions,
            }
        } else {
            Role::Idle
        }
    }

    pub fn active(&self) -> Option<&LeaseSnapshot> {
        self.active.as_ref()
    }

    pub fn is_controller(&self, host_id: HostId, epoch: LeaseEpoch) -> bool {
        self.active
            .as_ref()
            .is_some_and(|lease| lease.host_id == host_id && lease.epoch == epoch)
    }

    pub fn begin_host_session(&mut self) -> Result<(), RoleError> {
        if self.active.is_some() {
            return Err(RoleError::ControlledByAgent);
        }
        self.host_sessions += 1;
        self.grace = None;
        Ok(())
    }

    pub fn end_host_session(&mut self) -> Result<(), RoleError> {
        if self.host_sessions == 0 {
            return Err(RoleError::NoHostSession);
        }
        self.host_sessions -= 1;
        Ok(())
    }

    pub fn request_claim(
        &mut self,
        host_id: HostId,
        host_name: &str,
        force: bool,
        now_ms: u64,
    ) -> Result<ClaimDecision, LeaseError> {
        self.expire(now_ms);
        if self.host_sessions > 0 {
            return Ok(ClaimDecision::RoleLockedAsHost);
        }

        let holder = self
            .active
            .clone()
            .or_else(|| self.grace.as_ref().map(|grace| grace.lease.clone()));
        let displaced = match holder {
            Some(holder) if holder.host_id == host_id && self.active.is_some() => {
                return Ok(ClaimDecision::Occupied { holder });
            }
            Some(holder) if holder.host_id == host_id => None,
            Some(holder) if !force => return Ok(ClaimDecision::Occupied { holder }),
            Some(holder) => Some(holder),
            None => None,
        };

        let epoch = LeaseEpoch(self.next_epoch);
        self.next_epoch += 1;
        self.pending.insert(
            epoch,
            PendingClaim {
                host_id,
                host_name: host_name.to_owned(),
                force,
                expires_at_ms: now_ms.saturating_add(CLAIM_TTL_MS),
            },
        );
        Ok(ClaimDecision::Ready { epoch, displaced })
    }

    pub fn cancel_claim(&mut self, epoch: LeaseEpoch) {
        self.pending.remove(&epoch);
    }
    pub fn confirm_claim(
        &mut self,
        epoch: LeaseEpoch,
        now_ms: u64,
    ) -> Result<ConfirmOutcome, LeaseError> {
        self.expire(now_ms);
        let pending = self
            .pending
            .get(&epoch)
            .cloned()
            .ok_or(LeaseError::UnknownClaim)?;
        if self.host_sessions > 0 {
            return Err(LeaseError::RoleLockedAsHost);
        }

        if let Some(active) = &self.active {
            if active.host_id == pending.host_id {
                return Err(LeaseError::Occupied);
            }
            if !pending.force {
                return Err(LeaseError::Occupied);
            }
            return Ok(ConfirmOutcome::ReleaseRequired {
                old: active.clone(),
                new_epoch: epoch,
            });
        }

        let displaced = self.grace.take().map(|grace| grace.lease);
        if let Some(holder) = &displaced {
            if holder.host_id != pending.host_id && !pending.force {
                self.grace = Some(GraceLease {
                    lease: holder.clone(),
                    until_ms: now_ms.saturating_add(RECONNECT_GRACE_MS),
                });
                return Err(LeaseError::Occupied);
            }
        }

        let lease = LeaseSnapshot {
            epoch,
            host_id: pending.host_id,
            host_name: pending.host_name,
            paused: false,
        };
        self.pending.remove(&epoch);
        self.active = Some(lease.clone());
        Ok(ConfirmOutcome::Activated { lease, displaced })
    }

    pub fn complete_takeover(
        &mut self,
        new_epoch: LeaseEpoch,
        old_epoch: LeaseEpoch,
        now_ms: u64,
    ) -> Result<ConfirmOutcome, LeaseError> {
        self.expire(now_ms);
        let pending = self
            .pending
            .get(&new_epoch)
            .cloned()
            .ok_or(LeaseError::ClaimExpired)?;
        if !pending.force {
            return Err(LeaseError::NotForced);
        }
        let old = self.active.clone().ok_or(LeaseError::EpochMismatch)?;
        if old.epoch != old_epoch {
            return Err(LeaseError::EpochMismatch);
        }
        let lease = LeaseSnapshot {
            epoch: new_epoch,
            host_id: pending.host_id,
            host_name: pending.host_name,
            paused: false,
        };
        self.pending.remove(&new_epoch);
        self.active = Some(lease.clone());
        Ok(ConfirmOutcome::Activated {
            lease,
            displaced: Some(old),
        })
    }

    /// Explicit graceful release: removes the active lease or any matching
    /// reconnect-grace reservation without creating a new grace window, so a
    /// controller (or a freshly started console with a new HostId) can claim
    /// the machine immediately.
    pub fn release(
        &mut self,
        host_id: HostId,
        epoch: LeaseEpoch,
        now_ms: u64,
    ) -> Result<LeaseSnapshot, LeaseError> {
        self.expire(now_ms);
        if let Some(active) = &self.active {
            if active.host_id == host_id && active.epoch == epoch {
                let lease = self.active.take().expect("checked above");
                self.grace = None;
                return Ok(lease);
            }
            return Err(LeaseError::NotController);
        }
        if let Some(grace) = &self.grace {
            if grace.lease.host_id == host_id && grace.lease.epoch == epoch {
                let lease = grace.lease.clone();
                self.grace = None;
                return Ok(lease);
            }
        }
        Err(LeaseError::NotController)
    }

    pub fn disconnect(
        &mut self,
        host_id: HostId,
        epoch: LeaseEpoch,
        now_ms: u64,
    ) -> Result<LeaseSnapshot, LeaseError> {
        let active = self.active.as_ref().ok_or(LeaseError::NotController)?;
        if active.host_id != host_id || active.epoch != epoch {
            return Err(LeaseError::NotController);
        }
        let lease = self.active.take().expect("checked above");
        self.grace = Some(GraceLease {
            lease: lease.clone(),
            until_ms: now_ms.saturating_add(RECONNECT_GRACE_MS),
        });
        Ok(lease)
    }

    pub fn set_paused(
        &mut self,
        host_id: HostId,
        epoch: LeaseEpoch,
        paused: bool,
        _now_ms: u64,
    ) -> Result<(), LeaseError> {
        let active = self.active.as_mut().ok_or(LeaseError::NotController)?;
        if active.host_id != host_id || active.epoch != epoch {
            return Err(LeaseError::NotController);
        }
        active.paused = paused;
        Ok(())
    }

    pub fn expire(&mut self, now_ms: u64) {
        self.pending.retain(|_, claim| claim.expires_at_ms > now_ms);
        if self
            .grace
            .as_ref()
            .is_some_and(|grace| grace.until_ms <= now_ms)
        {
            self.grace = None;
        }
    }
}

impl Default for Coordinator {
    fn default() -> Self {
        Self::new()
    }
}
