use serde::{Deserialize, Serialize};

/// Video codecs. Order in a capability list = preference.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VideoCodec {
    H264 = 1,
    H265 = 2,
    Av1 = 3,
}
impl VideoCodec {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::H264),
            2 => Some(Self::H265),
            3 => Some(Self::Av1),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::H265 => "H.265",
            Self::Av1 => "AV1",
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AudioCodec {
    Opus = 1,
}
impl AudioCodec {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Opus),
            _ => None,
        }
    }
}

/// Which pixels a desktop session streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DesktopMode {
    /// One display.
    Display,
    /// All displays composited.
    AllDisplays,
    /// A single window.
    Window,
    /// An application and its transient surfaces (dialogs, menus, ...).
    Application,
}
