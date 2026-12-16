use hive_session::gate::InputMode;
use hive_session::policy::Layout;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Control,
    Agent,
    Groups,
    Settings,
    About,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileStatus {
    Offline,
    Connecting,
    Connected,
    Controlled,
    Paused,
    Error,
}

impl TileStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Offline => "离线",
            Self::Connecting => "连接中",
            Self::Connected => "在线",
            Self::Controlled => "被控",
            Self::Paused => "已暂停",
            Self::Error => "异常",
        }
    }

    pub fn is_online(self) -> bool {
        self != Self::Offline
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileModel {
    pub id: u8,
    pub name: String,
    pub address: String,
    pub status: TileStatus,
    pub resolution: String,
    pub sink: String,
    pub errors: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupModel {
    pub name: String,
    pub members: Vec<String>,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum UiError {
    #[error("layout {layout:?} cannot hold {connected} connected sessions")]
    LayoutTooSmall { layout: Layout, connected: usize },
    #[error("tile is not connected")]
    UnavailableTile,
}

#[derive(Debug, Clone)]
pub struct UiModel {
    pub page: Page,
    pub layout: Layout,
    pub mode: InputMode,
    pub focused: Option<u8>,
    pub zoomed: Option<u8>,
    pub dark: bool,
    pub tiles: Vec<TileModel>,
    pub agent_enabled: bool,
    pub agent_password: String,
    pub agent_sink: String,
    pub agent_port: u16,
    pub groups: Vec<GroupModel>,
    pub status_message: String,
}

impl UiModel {
    pub fn demo() -> Self {
        let tiles = vec![
            tile(
                1,
                "PC-Work-01",
                "10.20.1.11",
                TileStatus::Connected,
                "1920×1080",
                "SoftwareSink",
                0,
            ),
            tile(
                2,
                "PC-Work-02",
                "10.20.1.12",
                TileStatus::Controlled,
                "1920×1080",
                "KM04 HardwareSink",
                2,
            ),
            tile(
                3,
                "PC-Work-03",
                "10.20.1.13",
                TileStatus::Connected,
                "1280×720",
                "SoftwareSink",
                0,
            ),
            tile(
                4,
                "PC-Work-04",
                "10.20.1.14",
                TileStatus::Offline,
                "—",
                "—",
                0,
            ),
            tile(
                5,
                "PC-Work-05",
                "10.20.1.15",
                TileStatus::Offline,
                "—",
                "—",
                0,
            ),
            tile(
                6,
                "PC-Work-06",
                "10.20.1.16",
                TileStatus::Offline,
                "—",
                "—",
                0,
            ),
            tile(
                7,
                "PC-Work-07",
                "10.20.1.17",
                TileStatus::Offline,
                "—",
                "—",
                0,
            ),
            tile(
                8,
                "PC-Work-08",
                "10.20.1.18",
                TileStatus::Offline,
                "—",
                "—",
                0,
            ),
            tile(
                9,
                "PC-Work-09",
                "10.20.1.19",
                TileStatus::Offline,
                "—",
                "—",
                0,
            ),
        ];
        Self {
            page: Page::Control,
            layout: Layout::Nine,
            mode: InputMode::Paused,
            focused: Some(1),
            zoomed: None,
            dark: true,
            tiles,
            agent_enabled: false,
            agent_password: "••••••••".into(),
            agent_sink: "KM04 HardwareSink（未检测到设备）".into(),
            agent_port: 47810,
            groups: vec![
                GroupModel {
                    name: "渲染机".into(),
                    members: vec!["PC-Work-01".into(), "PC-Work-02".into()],
                },
                GroupModel {
                    name: "办公区".into(),
                    members: vec!["PC-Work-03".into()],
                },
            ],
            status_message: "UI 演示数据 · 等待接入实时会话".into(),
        }
    }

    pub fn connected_count(&self) -> usize {
        self.tiles
            .iter()
            .filter(|tile| tile.status.is_online())
            .count()
    }

    pub fn can_set_layout(&self, layout: Layout) -> bool {
        self.connected_count() <= layout.capacity()
    }

    pub fn set_layout(&mut self, layout: Layout) -> Result<(), UiError> {
        let connected = self.connected_count();
        if connected > layout.capacity() {
            return Err(UiError::LayoutTooSmall { layout, connected });
        }
        self.layout = layout;
        Ok(())
    }

    pub fn visible_tiles(&self) -> Vec<&TileModel> {
        self.tiles.iter().take(self.layout.capacity()).collect()
    }

    pub fn focus(&mut self, id: u8) -> Result<(), UiError> {
        self.require_online_tile(id)?;
        self.focused = Some(id);
        Ok(())
    }

    pub fn zoom(&mut self, id: u8) -> Result<(), UiError> {
        self.require_online_tile(id)?;
        self.zoomed = Some(id);
        Ok(())
    }

    fn require_online_tile(&self, id: u8) -> Result<(), UiError> {
        self.tiles
            .iter()
            .find(|tile| tile.id == id && tile.status.is_online())
            .map(|_| ())
            .ok_or(UiError::UnavailableTile)
    }
}

fn tile(
    id: u8,
    name: &str,
    address: &str,
    status: TileStatus,
    resolution: &str,
    sink: &str,
    errors: u32,
) -> TileModel {
    TileModel {
        id,
        name: name.into(),
        address: address.into(),
        status,
        resolution: resolution.into(),
        sink: sink.into(),
        errors,
    }
}
