use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use hive_session::policy::Layout;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutTemplate {
    Two,
    ThreeLeft,
    ThreeRight,
    Four,
    FourLeft,
    FourRight,
    SixWide,
    SixTall,
    Eight,
    Nine,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SlotRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl LayoutTemplate {
    pub const ALL: [Self; 10] = [
        Self::Two,
        Self::ThreeLeft,
        Self::ThreeRight,
        Self::Four,
        Self::FourLeft,
        Self::FourRight,
        Self::SixWide,
        Self::SixTall,
        Self::Eight,
        Self::Nine,
    ];

    pub const fn capacity(self) -> usize {
        match self {
            Self::Two => 2,
            Self::ThreeLeft | Self::ThreeRight => 3,
            Self::Four | Self::FourLeft | Self::FourRight => 4,
            Self::SixWide | Self::SixTall => 6,
            Self::Eight => 8,
            Self::Nine => 9,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Two => "1:1 左右双屏",
            Self::ThreeLeft => "1:[1/1] 左大右双",
            Self::ThreeRight => "[1/1]:1 左双右大",
            Self::Four => "2×2 田字格",
            Self::FourLeft => "1:[1/1/1] 左大右三",
            Self::FourRight => "[1/1/1]:1 左三右大",
            Self::SixWide => "2 行 × 3 列 六屏",
            Self::SixTall => "3 行 × 2 列 六屏",
            Self::Eight => "2 行 × 4 列 八屏",
            Self::Nine => "3 行 × 3 列 九宫格",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Two => "1:1",
            Self::ThreeLeft => "1:[1/1]",
            Self::ThreeRight => "[1/1]:1",
            Self::Four => "2×2",
            Self::FourLeft => "1:[1/1/1]",
            Self::FourRight => "[1/1/1]:1",
            Self::SixWide => "2×3",
            Self::SixTall => "3×2",
            Self::Eight => "2×4",
            Self::Nine => "3×3",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Two => "左右各 50% 宽，共 2 屏",
            Self::ThreeLeft => "左右各 50%，右栏上下各 50%，共 3 屏",
            Self::ThreeRight => "左右各 50%，左栏上下各 50%，共 3 屏",
            Self::Four => "2×2，田字格，共 4 屏",
            Self::FourLeft => "左右 2:1 宽，右栏 3 行，共 4 屏",
            Self::FourRight => "左右 1:2 宽，左栏 3 行，共 4 屏",
            Self::SixWide => "2 行 × 3 列，共 6 屏",
            Self::SixTall => "3 行 × 2 列，共 6 屏",
            Self::Eight => "2 行 × 4 列，共 8 屏",
            Self::Nine => "3 行 × 3 列，共 9 屏",
        }
    }

    pub const fn console_layout(self) -> Layout {
        match self {
            Self::Two => Layout::Two,
            Self::ThreeLeft => Layout::ThreeLeft,
            Self::ThreeRight => Layout::ThreeRight,
            Self::Four => Layout::Four,
            Self::FourLeft => Layout::FourLeft,
            Self::FourRight => Layout::FourRight,
            Self::SixWide => Layout::SixWide,
            Self::SixTall => Layout::SixTall,
            Self::Eight => Layout::Eight,
            Self::Nine => Layout::Nine,
        }
    }

    /// Normalized slot rectangles (0..1), in slot order.
    pub fn slot_rects(self) -> Vec<SlotRect> {
        let rect = |x: f32, y: f32, w: f32, h: f32| SlotRect { x, y, w, h };
        let grid = |cols: usize, rows: usize| {
            let mut out = Vec::with_capacity(cols * rows);
            for row in 0..rows {
                for col in 0..cols {
                    out.push(rect(
                        col as f32 / cols as f32,
                        row as f32 / rows as f32,
                        1.0 / cols as f32,
                        1.0 / rows as f32,
                    ));
                }
            }
            out
        };
        match self {
            Self::Two => vec![rect(0.0, 0.0, 0.5, 1.0), rect(0.5, 0.0, 0.5, 1.0)],
            Self::ThreeLeft => vec![
                rect(0.0, 0.0, 0.5, 1.0),
                rect(0.5, 0.0, 0.5, 0.5),
                rect(0.5, 0.5, 0.5, 0.5),
            ],
            Self::ThreeRight => vec![
                rect(0.0, 0.0, 0.5, 0.5),
                rect(0.0, 0.5, 0.5, 0.5),
                rect(0.5, 0.0, 0.5, 1.0),
            ],
            Self::Four => grid(2, 2),
            Self::FourLeft => vec![
                rect(0.0, 0.0, 2.0 / 3.0, 1.0),
                rect(2.0 / 3.0, 0.0, 1.0 / 3.0, 1.0 / 3.0),
                rect(2.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0),
                rect(2.0 / 3.0, 2.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0),
            ],
            Self::FourRight => vec![
                rect(0.0, 0.0, 1.0 / 3.0, 1.0 / 3.0),
                rect(0.0, 1.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0),
                rect(0.0, 2.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0),
                rect(1.0 / 3.0, 0.0, 2.0 / 3.0, 1.0),
            ],
            Self::SixWide => grid(3, 2),
            Self::SixTall => grid(2, 3),
            Self::Eight => grid(4, 2),
            Self::Nine => grid(3, 3),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct WorkspaceSlot {
    pub agent_id: Option<Uuid>,
    pub address: Option<String>,
    pub name: Option<String>,
}

impl WorkspaceSlot {
    pub fn is_empty(&self) -> bool {
        self.agent_id.is_none()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Workspace {
    pub id: Uuid,
    pub name: String,
    pub template: LayoutTemplate,
    pub slots: Vec<WorkspaceSlot>,
}

impl Workspace {
    fn new(name: String, template: LayoutTemplate) -> Self {
        Self {
            id: Uuid::new_v4(),
            name,
            template,
            slots: vec![WorkspaceSlot::default(); template.capacity()],
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Workspaces {
    pub active: Option<Uuid>,
    pub items: Vec<Workspace>,
}

impl Workspaces {
    pub fn load() -> Self {
        let mut workspaces: Self = std::fs::read(Self::path())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        if workspaces
            .active
            .is_none_or(|id| !workspaces.items.iter().any(|workspace| workspace.id == id))
        {
            workspaces.active = workspaces.items.first().map(|workspace| workspace.id);
        }
        for workspace in &mut workspaces.items {
            workspace
                .slots
                .resize(workspace.template.capacity(), WorkspaceSlot::default());
        }
        workspaces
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

    pub fn path() -> PathBuf {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
            .unwrap_or_else(std::env::temp_dir)
            .join("HiveControl")
            .join("workspaces.json")
    }

    pub fn create(&mut self, template: LayoutTemplate) -> Uuid {
        let count = self
            .items
            .iter()
            .filter(|workspace| workspace.template == template)
            .count();
        let name = format!("{} 工作台 {}", template.short_label(), count + 1);
        let workspace = Workspace::new(name, template);
        let id = workspace.id;
        self.items.push(workspace);
        self.active = Some(id);
        id
    }

    pub fn delete(&mut self, id: Uuid) {
        self.items.retain(|workspace| workspace.id != id);
        if self.active == Some(id) {
            self.active = self.items.first().map(|workspace| workspace.id);
        }
    }

    pub fn get(&self, id: Uuid) -> Option<&Workspace> {
        self.items.iter().find(|workspace| workspace.id == id)
    }

    pub fn get_mut(&mut self, id: Uuid) -> Option<&mut Workspace> {
        self.items.iter_mut().find(|workspace| workspace.id == id)
    }

    pub fn active_workspace(&self) -> Option<&Workspace> {
        self.active.and_then(|id| self.get(id))
    }

    pub fn active_workspace_mut(&mut self) -> Option<&mut Workspace> {
        let id = self.active?;
        self.get_mut(id)
    }

    pub fn set_template(&mut self, id: Uuid, template: LayoutTemplate) {
        if let Some(workspace) = self.get_mut(id) {
            workspace.template = template;
            workspace
                .slots
                .resize(template.capacity(), WorkspaceSlot::default());
        }
    }

    pub fn assign(&mut self, id: Uuid, slot: usize, agent_id: Uuid, address: String, name: String) {
        if let Some(workspace) = self.get_mut(id) {
            if let Some(target) = workspace.slots.get_mut(slot) {
                *target = WorkspaceSlot {
                    agent_id: Some(agent_id),
                    address: Some(address),
                    name: Some(name),
                };
            }
        }
    }

    pub fn clear_slot(&mut self, id: Uuid, slot: usize) {
        if let Some(workspace) = self.get_mut(id) {
            if let Some(target) = workspace.slots.get_mut(slot) {
                *target = WorkspaceSlot::default();
            }
        }
    }

    pub fn swap_slots(&mut self, id: Uuid, a: usize, b: usize) {
        if a == b {
            return;
        }
        if let Some(workspace) = self.get_mut(id) {
            if a < workspace.slots.len() && b < workspace.slots.len() {
                workspace.slots.swap(a, b);
            }
        }
    }

    pub fn sync_device(&mut self, agent_id: Uuid, address: &str, name: &str) -> bool {
        let mut changed = false;
        for workspace in &mut self.items {
            for slot in &mut workspace.slots {
                if slot.agent_id == Some(agent_id)
                    && (slot.address.as_deref() != Some(address)
                        || slot.name.as_deref() != Some(name))
                {
                    slot.address = Some(address.to_owned());
                    slot.name = Some(name.to_owned());
                    changed = true;
                }
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_have_the_requested_capacities_and_rects() {
        let expected = [
            (LayoutTemplate::Two, 2),
            (LayoutTemplate::ThreeLeft, 3),
            (LayoutTemplate::ThreeRight, 3),
            (LayoutTemplate::Four, 4),
            (LayoutTemplate::FourLeft, 4),
            (LayoutTemplate::FourRight, 4),
            (LayoutTemplate::SixWide, 6),
            (LayoutTemplate::SixTall, 6),
            (LayoutTemplate::Eight, 8),
            (LayoutTemplate::Nine, 9),
        ];
        for (template, capacity) in expected {
            assert_eq!(template.capacity(), capacity);
            let rects = template.slot_rects();
            assert_eq!(rects.len(), capacity);
            let area: f32 = rects.iter().map(|rect| rect.w * rect.h).sum();
            assert!((area - 1.0).abs() < 0.0001, "{template:?} area={area}");
        }
    }

    #[test]
    fn same_template_can_create_multiple_workspaces_and_duplicate_devices() {
        let mut workspaces = Workspaces::default();
        let first = workspaces.create(LayoutTemplate::Two);
        let second = workspaces.create(LayoutTemplate::Two);
        assert_ne!(first, second);
        let device = Uuid::from_u128(7);
        workspaces.assign(first, 0, device, "10.0.0.7:47810".into(), "PC-7".into());
        workspaces.assign(first, 1, device, "10.0.0.7:47810".into(), "PC-7".into());
        let workspace = workspaces.get(first).unwrap();
        assert_eq!(workspace.slots[0].agent_id, Some(device));
        assert_eq!(workspace.slots[1].agent_id, Some(device));
    }

    #[test]
    fn syncing_device_name_updates_every_slot() {
        let mut workspaces = Workspaces::default();
        let id = workspaces.create(LayoutTemplate::Two);
        let device = Uuid::from_u128(9);
        workspaces.assign(id, 0, device, "10.0.0.9:47810".into(), "OLD".into());
        workspaces.assign(id, 1, device, "10.0.0.9:47810".into(), "OLD".into());
        assert!(workspaces.sync_device(device, "10.0.0.19:47810", "NEW-NAME"));
        let workspace = workspaces.get(id).unwrap();
        for slot in &workspace.slots {
            assert_eq!(slot.name.as_deref(), Some("NEW-NAME"));
            assert_eq!(slot.address.as_deref(), Some("10.0.0.19:47810"));
        }
    }
}
