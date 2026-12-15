//! Formats carried by an RTP stream. Chroma and depth distinguish repair histories.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Codec {
    H264,
    H265,
    Av1,
}
impl Codec {
    pub fn from_mime(value: &str) -> Option<Self> {
        [Self::H264, Self::H265, Self::Av1]
            .into_iter()
            .find(|codec| value.eq_ignore_ascii_case(codec.mime()))
    }
    pub fn media(self) -> farwing_codec::Codec {
        match self {
            Self::H264 => farwing_codec::Codec::H264,
            Self::H265 => farwing_codec::Codec::H265,
            Self::Av1 => farwing_codec::Codec::Av1,
        }
    }
    pub fn session(self) -> farwing_protocol::session::Codec {
        match self {
            Self::H264 => farwing_protocol::session::Codec::H264,
            Self::H265 => farwing_protocol::session::Codec::Hevc,
            Self::Av1 => farwing_protocol::session::Codec::Av1,
        }
    }
    pub fn of(codec: farwing_protocol::session::Codec) -> Self {
        match codec {
            farwing_protocol::session::Codec::H264 => Self::H264,
            farwing_protocol::session::Codec::Hevc => Self::H265,
            farwing_protocol::session::Codec::Av1 => Self::Av1,
        }
    }
    pub fn mime(self) -> &'static str {
        match self {
            Self::H264 => "video/H264",
            Self::H265 => "video/H265",
            Self::Av1 => "video/AV1",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Format {
    pub codec: Codec,
    pub chroma: u8,
    pub depth: u8,
}
impl Format {
    pub fn software(self) -> farwing_codec::Format {
        farwing_codec::Format {
            codec: self.codec.media(),
            chroma: self.chroma,
            depth: self.depth,
        }
    }

    pub const AVC: Self = Self {
        codec: Codec::H264,
        chroma: 1,
        depth: 8,
    };
    pub fn valid(self) -> bool {
        matches!(self.chroma, 1 | 3) && matches!(self.depth, 8 | 10)
    }
}
