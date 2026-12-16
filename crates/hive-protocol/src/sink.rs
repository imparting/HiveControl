use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SinkKind {
    Software,
    Km04,
}

impl SinkKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Software => "软件重放",
            Self::Km04 => "KM04 硬件重放",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SinkSelection {
    Software,
    Km04,
    Km04WithSoftwareFallback,
}

impl SinkSelection {
    pub fn primary_kind(self) -> SinkKind {
        match self {
            Self::Software => SinkKind::Software,
            Self::Km04 | Self::Km04WithSoftwareFallback => SinkKind::Km04,
        }
    }

    pub fn allows_fallback(self) -> bool {
        self == Self::Km04WithSoftwareFallback
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SinkStatus {
    pub desired: SinkSelection,
    pub active: Option<SinkKind>,
    pub hardware_present: bool,
    pub fallback_active: bool,
    pub faulted: bool,
    pub error_count: u64,
}
