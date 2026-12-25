use std::collections::{BTreeMap, BTreeSet};

use hive_protocol::video::{negotiate, DisplayMode, NegotiatedVideo, VideoProfile};
use hive_protocol::{AgentId, SessionId};
use thiserror::Error;
use uuid::Uuid;

use crate::gate::{InputMode, InputPlan};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Layout {
    One,
    /// 1:1, two columns.
    Two,
    /// 1:[1/1], left half plus two stacked panes on the right.
    ThreeLeft,
    /// [1/1]:1, two stacked panes on the left plus right half.
    ThreeRight,
    Four,
    /// 1:[1/1/1], left 2/3 plus three stacked panes on the right 1/3.
    FourLeft,
    /// [1/1/1]:1, three stacked panes on the left 1/3 plus right 2/3.
    FourRight,
    /// 2 rows x 3 columns.
    SixWide,
    /// 3 rows x 2 columns.
    SixTall,
    /// 2 rows x 4 columns.
    Eight,
    #[default]
    Nine,
}

impl Layout {
    pub const fn capacity(self) -> usize {
        match self {
            Self::One => 1,
            Self::Two => 2,
            Self::ThreeLeft | Self::ThreeRight => 3,
            Self::Four | Self::FourLeft | Self::FourRight => 4,
            Self::SixWide | Self::SixTall => 6,
            Self::Eight => 8,
            Self::Nine => 9,
        }
    }

    /// Approximate row/column count for legacy callers. Custom split layouts
    /// are positioned by `hive-console` using their exact slot geometry.
    pub const fn rows_cols(self) -> (u8, u8) {
        match self {
            Self::One => (1, 1),
            Self::Two => (1, 2),
            Self::ThreeLeft | Self::ThreeRight => (2, 2),
            Self::Four | Self::FourLeft | Self::FourRight => (2, 2),
            Self::SixWide => (2, 3),
            Self::SixTall => (3, 2),
            Self::Eight => (2, 4),
            Self::Nine => (3, 3),
        }
    }

    /// Legacy preview profile helper kept for API compatibility. Console
    /// quality is now unified across every layout by the user-editable five
    /// presets, so automatic layout profiles no longer drive streams.
    pub const fn preview_profile(self) -> VideoProfile {
        VideoProfile::standard()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GroupId(pub Uuid);

impl GroupId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for GroupId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceGroup {
    pub id: GroupId,
    pub name: String,
    pub members: BTreeSet<AgentId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TargetSelector {
    #[default]
    AllConnected,
    Devices(BTreeSet<AgentId>),
    Groups(BTreeSet<GroupId>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyDecision {
    pub mode: InputMode,
    pub targets: BTreeSet<SessionId>,
    pub skipped_offline: BTreeSet<AgentId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PolicyError {
    #[error("layout capacity {capacity} is full")]
    LayoutFull { capacity: usize },
    #[error("layout {layout:?} cannot hold {count} connected sessions (capacity {capacity})")]
    TooManySessions {
        layout: Layout,
        count: usize,
        capacity: usize,
    },
    #[error("session is already connected")]
    DuplicateSession(SessionId),
    #[error("agent already has a connected session")]
    DuplicateAgent(AgentId),
    #[error("unknown session: {0:?}")]
    UnknownSession(SessionId),
    #[error("unknown group: {0:?}")]
    UnknownGroup(GroupId),
    #[error("group name cannot be empty")]
    EmptyGroupName,
    #[error("group is currently used as an input target")]
    GroupInUse(GroupId),
    #[error("the focused broadcast requires a focused session")]
    NoFocus,
    #[error("the resolved target set is empty")]
    NoTargets,
    #[error("focused broadcast target set does not contain the focused session")]
    FocusedNotTargeted,
    #[error("multi-target input requires matching display resolutions")]
    ResolutionMismatch(BTreeSet<SessionId>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionRecord {
    session_id: SessionId,
    agent_id: AgentId,
    label: String,
    display: DisplayMode,
}

pub struct HostPolicy {
    layout: Layout,
    sessions: Vec<SessionRecord>,
    groups: BTreeMap<GroupId, DeviceGroup>,
    focus: Option<SessionId>,
    zoomed: Option<SessionId>,
    mode: InputMode,
    selector: TargetSelector,
    decision: PolicyDecision,
    pause_reason: Option<PolicyError>,
}

impl HostPolicy {
    pub fn new() -> Self {
        let decision = PolicyDecision {
            mode: InputMode::Paused,
            targets: BTreeSet::new(),
            skipped_offline: BTreeSet::new(),
        };
        Self {
            layout: Layout::default(),
            sessions: Vec::new(),
            groups: BTreeMap::new(),
            focus: None,
            zoomed: None,
            mode: InputMode::Paused,
            selector: TargetSelector::default(),
            decision,
            pause_reason: None,
        }
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }

    pub fn set_layout(&mut self, layout: Layout) -> Result<(), PolicyError> {
        if self.sessions.len() > layout.capacity() {
            return Err(PolicyError::TooManySessions {
                layout,
                count: self.sessions.len(),
                capacity: layout.capacity(),
            });
        }
        self.layout = layout;
        self.recompute_current();
        Ok(())
    }

    pub fn add_session(
        &mut self,
        session_id: SessionId,
        agent_id: AgentId,
        label: String,
        display: DisplayMode,
    ) -> Result<(), PolicyError> {
        if self.sessions.len() >= self.layout.capacity() {
            return Err(PolicyError::LayoutFull {
                capacity: self.layout.capacity(),
            });
        }
        if self
            .sessions
            .iter()
            .any(|item| item.session_id == session_id)
        {
            return Err(PolicyError::DuplicateSession(session_id));
        }
        if self.sessions.iter().any(|item| item.agent_id == agent_id) {
            return Err(PolicyError::DuplicateAgent(agent_id));
        }
        self.sessions.push(SessionRecord {
            session_id,
            agent_id,
            label,
            display,
        });
        if self.focus.is_none() {
            self.focus = Some(session_id);
        }
        self.recompute_current();
        Ok(())
    }

    pub fn remove_session(&mut self, session_id: SessionId) -> Result<(), PolicyError> {
        let index = self
            .sessions
            .iter()
            .position(|item| item.session_id == session_id)
            .ok_or(PolicyError::UnknownSession(session_id))?;
        self.sessions.remove(index);
        if self.focus == Some(session_id) {
            self.focus = self.sessions.first().map(|item| item.session_id);
        }
        if self.zoomed == Some(session_id) {
            self.zoomed = None;
        }
        self.recompute_current();
        Ok(())
    }

    pub fn update_display(
        &mut self,
        session_id: SessionId,
        display: DisplayMode,
    ) -> Result<(), PolicyError> {
        let record = self
            .sessions
            .iter_mut()
            .find(|item| item.session_id == session_id)
            .ok_or(PolicyError::UnknownSession(session_id))?;
        record.display = display;
        self.recompute_current();
        Ok(())
    }

    pub fn ordered_sessions(&self) -> Vec<SessionId> {
        self.sessions.iter().map(|item| item.session_id).collect()
    }

    pub fn focused(&self) -> Option<SessionId> {
        self.focus
    }

    pub fn focus(&mut self, session_id: SessionId) -> Result<(), PolicyError> {
        self.require_session(session_id)?;
        self.focus = Some(session_id);
        self.recompute_current();
        Ok(())
    }

    pub fn zoomed(&self) -> Option<SessionId> {
        self.zoomed
    }

    pub fn zoom(&mut self, session_id: SessionId) -> Result<(), PolicyError> {
        self.require_session(session_id)?;
        self.zoomed = Some(session_id);
        Ok(())
    }

    pub fn clear_zoom(&mut self) {
        self.zoomed = None;
    }

    pub fn video_profile_for(&self, session_id: SessionId) -> Result<VideoProfile, PolicyError> {
        self.require_session(session_id)?;
        // Every layout and zoom mode uses the same quality presets; the
        // console selects one of the five shared user profiles as override.
        Ok(VideoProfile::standard())
    }

    pub fn negotiated_video(&self, session_id: SessionId) -> Result<NegotiatedVideo, PolicyError> {
        let record = self
            .sessions
            .iter()
            .find(|item| item.session_id == session_id)
            .ok_or(PolicyError::UnknownSession(session_id))?;
        let profile = self.video_profile_for(session_id)?;
        negotiate(&profile, &record.display).map_err(|_| PolicyError::NoTargets)
    }

    pub fn create_group(&mut self, name: &str) -> Result<GroupId, PolicyError> {
        if name.trim().is_empty() {
            return Err(PolicyError::EmptyGroupName);
        }
        let id = GroupId::new();
        self.groups.insert(
            id,
            DeviceGroup {
                id,
                name: name.to_owned(),
                members: BTreeSet::new(),
            },
        );
        Ok(id)
    }

    pub fn set_group_members(
        &mut self,
        group_id: GroupId,
        members: BTreeSet<AgentId>,
    ) -> Result<(), PolicyError> {
        let group = self
            .groups
            .get_mut(&group_id)
            .ok_or(PolicyError::UnknownGroup(group_id))?;
        group.members = members;
        self.recompute_current();
        Ok(())
    }

    pub fn delete_group(&mut self, group_id: GroupId) -> Result<(), PolicyError> {
        if let TargetSelector::Groups(groups) = &self.selector {
            if groups.contains(&group_id) && self.mode != InputMode::Paused {
                return Err(PolicyError::GroupInUse(group_id));
            }
        }
        if self.groups.remove(&group_id).is_none() {
            return Err(PolicyError::UnknownGroup(group_id));
        }
        self.recompute_current();
        Ok(())
    }

    pub fn group(&self, group_id: GroupId) -> Option<&DeviceGroup> {
        self.groups.get(&group_id)
    }
    pub fn groups(&self) -> Vec<DeviceGroup> {
        self.groups.values().cloned().collect()
    }

    pub fn set_mode(
        &mut self,
        mode: InputMode,
        selector: TargetSelector,
    ) -> Result<PolicyDecision, PolicyError> {
        let decision = self.build_decision(mode, &selector)?;
        self.mode = mode;
        self.selector = if mode == InputMode::Paused {
            TargetSelector::AllConnected
        } else {
            selector
        };
        self.decision = decision.clone();
        self.pause_reason = None;
        Ok(decision)
    }

    pub fn active_mode(&self) -> InputMode {
        self.mode
    }

    pub fn selector(&self) -> &TargetSelector {
        &self.selector
    }

    pub fn decision(&self) -> &PolicyDecision {
        &self.decision
    }

    pub fn pause_reason(&self) -> Option<&PolicyError> {
        self.pause_reason.as_ref()
    }

    pub fn current_input_plan(&self) -> Result<InputPlan, PolicyError> {
        if self.mode == InputMode::Paused {
            Ok(InputPlan::paused())
        } else {
            Ok(InputPlan::active(
                self.mode,
                self.focus,
                self.decision.targets.clone(),
            ))
        }
    }

    fn require_session(&self, session_id: SessionId) -> Result<(), PolicyError> {
        self.sessions
            .iter()
            .any(|item| item.session_id == session_id)
            .then_some(())
            .ok_or(PolicyError::UnknownSession(session_id))
    }

    fn recompute_current(&mut self) {
        if self.mode == InputMode::Paused {
            self.decision = PolicyDecision {
                mode: InputMode::Paused,
                targets: BTreeSet::new(),
                skipped_offline: BTreeSet::new(),
            };
            return;
        }
        match self.build_decision(self.mode, &self.selector.clone()) {
            Ok(decision) => {
                self.decision = decision;
                self.pause_reason = None;
            }
            Err(error) => {
                self.mode = InputMode::Paused;
                self.selector = TargetSelector::AllConnected;
                self.decision = PolicyDecision {
                    mode: InputMode::Paused,
                    targets: BTreeSet::new(),
                    skipped_offline: BTreeSet::new(),
                };
                self.pause_reason = Some(error);
            }
        }
    }

    fn build_decision(
        &self,
        mode: InputMode,
        selector: &TargetSelector,
    ) -> Result<PolicyDecision, PolicyError> {
        if mode == InputMode::Paused {
            return Ok(PolicyDecision {
                mode,
                targets: BTreeSet::new(),
                skipped_offline: BTreeSet::new(),
            });
        }

        let (targets, skipped_offline) = match mode {
            InputMode::FocusSingle => {
                let focus = self.focus.ok_or(PolicyError::NoFocus)?;
                (BTreeSet::from([focus]), BTreeSet::new())
            }
            InputMode::FocusBroadcast => {
                let focus = self.focus.ok_or(PolicyError::NoFocus)?;
                let (targets, skipped) = self.resolve_selector(selector)?;
                if targets.is_empty() {
                    return Err(PolicyError::NoTargets);
                }
                if !targets.contains(&focus) {
                    return Err(PolicyError::FocusedNotTargeted);
                }
                (targets, skipped)
            }
            InputMode::GlobalBroadcast => (
                self.sessions.iter().map(|item| item.session_id).collect(),
                BTreeSet::new(),
            ),
            InputMode::Targeted => self.resolve_selector(selector)?,
            InputMode::Paused => unreachable!(),
        };

        if targets.is_empty() {
            return Err(PolicyError::NoTargets);
        }
        if targets.len() > 1 {
            self.check_resolution(&targets)?;
        }
        Ok(PolicyDecision {
            mode,
            targets,
            skipped_offline,
        })
    }

    fn resolve_selector(
        &self,
        selector: &TargetSelector,
    ) -> Result<(BTreeSet<SessionId>, BTreeSet<AgentId>), PolicyError> {
        let mut agents = BTreeSet::new();
        match selector {
            TargetSelector::AllConnected => {
                return Ok((
                    self.sessions.iter().map(|item| item.session_id).collect(),
                    BTreeSet::new(),
                ));
            }
            TargetSelector::Devices(devices) => agents.extend(devices.iter().copied()),
            TargetSelector::Groups(groups) => {
                for group_id in groups {
                    let group = self
                        .groups
                        .get(group_id)
                        .ok_or(PolicyError::UnknownGroup(*group_id))?;
                    agents.extend(group.members.iter().copied());
                }
            }
        }
        let mut targets = BTreeSet::new();
        let mut skipped = BTreeSet::new();
        for agent_id in agents {
            if let Some(session) = self.sessions.iter().find(|item| item.agent_id == agent_id) {
                targets.insert(session.session_id);
            } else {
                skipped.insert(agent_id);
            }
        }
        Ok((targets, skipped))
    }

    fn check_resolution(&self, targets: &BTreeSet<SessionId>) -> Result<(), PolicyError> {
        let mut displays = targets.iter().filter_map(|session_id| {
            self.sessions
                .iter()
                .find(|item| item.session_id == *session_id)
                .map(|item| (item.display.width, item.display.height))
        });
        let Some(first) = displays.next() else {
            return Ok(());
        };
        if displays.any(|display| display != first) {
            return Err(PolicyError::ResolutionMismatch(targets.clone()));
        }
        Ok(())
    }
}

impl Default for HostPolicy {
    fn default() -> Self {
        Self::new()
    }
}
