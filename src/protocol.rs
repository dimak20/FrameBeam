//! What exactly travels between the streamer and the viewer: the link, video parameters, frames.

use std::fmt;
use std::str::FromStr;
use std::sync::OnceLock;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use iroh::EndpointAddr;
use iroh_tickets::endpoint::EndpointTicket;

use crate::lang::{t, tr};

/// Protocol name. If the data format changes, the number must be increased:
/// then old and new versions simply do not connect instead of showing garbage.
pub const ALPN: &[u8] = b"framebeam/1";

/// A frame larger than this is surely an error or foreign data. Without this check
/// the other side could make us allocate any amount of memory.
const MAX_FRAME: usize = 16 * 1024 * 1024;

/// Time since the program started in 100 ns units, as is customary in Media Foundation.
pub fn now() -> i64 {
    static START: OnceLock<Instant> = OnceLock::new();
    (START.get_or_init(Instant::now).elapsed().as_nanos() / 100) as i64
}

/// How the video is compressed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Codec {
    H264,
    H265,
}

impl Codec {
    /// Looks for a keyframe. The data consists of blocks, each one starts with
    /// the bytes 00 00 01, and the next byte holds the type of the block.
    pub fn is_keyframe(self, data: &[u8]) -> bool {
        data.windows(4).filter(|w| w[..3] == [0, 0, 1]).any(|w| match self {
            Codec::H264 => w[3] & 0x1F == 5,
            Codec::H265 => (16..=21).contains(&(w[3] >> 1 & 0x3F)),
        })
    }
}

impl fmt::Display for Codec {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Codec::H264 => "H.264",
            Codec::H265 => "H.265",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoInfo {
    pub size: (u32, u32),
    pub fps: u32,
    pub codec: Codec,
}

impl VideoInfo {
    pub const BYTES: usize = 12;

    pub fn to_bytes(self) -> [u8; Self::BYTES] {
        let mut bytes = [0; Self::BYTES];
        bytes[0..4].copy_from_slice(&self.size.0.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.size.1.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.fps.to_le_bytes());
        // The frame rate is small, so its last byte is always free. Versions before 0.5 have
        // only H.264 and put zero there. They take anything else for a wrong frame rate
        // and refuse to play, which is right: they cannot decode it.
        bytes[11] = match self.codec {
            Codec::H264 => 0,
            Codec::H265 => 1,
        };
        bytes
    }

    pub fn from_bytes(mut bytes: [u8; Self::BYTES]) -> Result<Self> {
        let codec = match std::mem::take(&mut bytes[11]) {
            0 => Codec::H264,
            1 => Codec::H265,
            _ => bail!(t!(
                "the streamer uses a newer video format, update the program",
                "стример использует более новый формат видео, обнови программу"
            )),
        };
        let number = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
        let info = Self { size: (number(0), number(4)), fps: number(8), codec };
        let good_side = |side: u32| (16..=8192).contains(&side) && side.is_multiple_of(2);
        ensure!(
            good_side(info.size.0) && good_side(info.size.1) && (1..=1000).contains(&info.fps),
            "{}",
            t!(
                "the streamer sent invalid video parameters: {info:?}",
                "стример прислал неправильные параметры видео: {info:?}"
            )
        );
        Ok(info)
    }
}

/// A compressed frame.
pub struct Packet {
    /// Sequence number: a gap shows that frames were lost.
    pub seq: u64,
    /// Watching can start from a keyframe, the others store only changes.
    pub key: bool,
    /// When the frame was captured, encoded and received by the viewer.
    pub captured: i64,
    pub encoded: i64,
    pub received: i64,
    pub data: Vec<u8>,
}

/// The header before every frame in the stream.
pub struct FrameHeader {
    pub len: usize,
    pub captured: i64,
    pub encoded: i64,
}

impl FrameHeader {
    pub const BYTES: usize = 20;

    pub fn to_bytes(&self) -> [u8; Self::BYTES] {
        let mut bytes = [0; Self::BYTES];
        bytes[0..4].copy_from_slice(&(self.len as u32).to_le_bytes());
        bytes[4..12].copy_from_slice(&self.captured.to_le_bytes());
        bytes[12..20].copy_from_slice(&self.encoded.to_le_bytes());
        bytes
    }

    pub fn from_bytes(bytes: [u8; Self::BYTES]) -> Result<Self> {
        let len = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
        ensure!(
            len <= MAX_FRAME,
            "{}",
            t!("frame is too large: {len} bytes", "слишком большой кадр: {len} байт")
        );
        Ok(Self {
            len,
            captured: i64::from_le_bytes(bytes[4..12].try_into().unwrap()),
            encoded: i64::from_le_bytes(bytes[12..20].try_into().unwrap()),
        })
    }
}

/// The link for the viewer: the streamer's address and a random secret.
/// iroh publishes the address so that the streamer can be found, so it alone is not enough.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub addr: EndpointAddr,
    pub token: [u8; 16],
}

impl Link {
    pub fn new(addr: EndpointAddr) -> Result<Self> {
        let mut token = [0; 16];
        getrandom::fill(&mut token)?;
        Ok(Self { addr, token })
    }
}

impl fmt::Display for Link {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let token = u128::from_be_bytes(self.token);
        write!(f, "{}.{token:032x}", EndpointTicket::new(self.addr.clone()))
    }
}

impl FromStr for Link {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let broken = tr(
            "the link is incomplete or damaged, copy all of it",
            "ссылка неполная или повреждена, скопируй её целиком",
        );
        // Messengers may have inserted line breaks into the long link.
        let text: String = text.split_whitespace().collect();
        let (ticket, token) = text.rsplit_once('.').context(broken)?;
        if token.len() != 32 {
            bail!(broken);
        }
        let token = u128::from_str_radix(token, 16).context(broken)?.to_be_bytes();
        let ticket: EndpointTicket = ticket.parse().context(broken)?;
        Ok(Self { addr: ticket.into(), token })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    fn link() -> Link {
        Link::new(EndpointAddr::new(SecretKey::generate().public())).unwrap()
    }

    #[test]
    fn link_survives_round_trip() {
        let link = link();
        assert_eq!(link.to_string().parse::<Link>().unwrap(), link);
        // Zeros at the beginning of the secret must not be lost.
        let link = Link { token: [0; 16], ..link };
        assert_eq!(link.to_string().parse::<Link>().unwrap(), link);
    }

    #[test]
    fn link_ignores_whitespace() {
        let link = link();
        let text = link.to_string();
        let (a, b) = text.split_at(30);
        assert_eq!(format!("  {a}\n{b} ").parse::<Link>().unwrap(), link);
    }

    #[test]
    fn broken_link_is_rejected() {
        let text = link().to_string();
        assert!("".parse::<Link>().is_err());
        assert!("https://example.com".parse::<Link>().is_err());
        assert!(text[..text.len() - 1].parse::<Link>().is_err());
        assert!(text[5..].parse::<Link>().is_err());
    }

    #[test]
    fn video_info_round_trip_and_limits() {
        let info = VideoInfo { size: (1920, 1080), fps: 200, codec: Codec::H265 };
        assert_eq!(VideoInfo::from_bytes(info.to_bytes()).unwrap(), info);
        let info = VideoInfo { codec: Codec::H264, ..info };
        assert_eq!(VideoInfo::from_bytes(info.to_bytes()).unwrap(), info);
        for bad in [
            VideoInfo { size: (0, 1080), ..info },
            VideoInfo { size: (1921, 1080), ..info },
            VideoInfo { size: (1920, 100_000), ..info },
            VideoInfo { fps: 0, ..info },
        ] {
            assert!(VideoInfo::from_bytes(bad.to_bytes()).is_err());
        }
    }

    #[test]
    fn old_versions_understand_h264_and_refuse_h265() {
        let info = VideoInfo { size: (1920, 1080), fps: 100, codec: Codec::H264 };
        let fps = |info: VideoInfo| u32::from_le_bytes(info.to_bytes()[8..].try_into().unwrap());
        assert_eq!(fps(info), 100);
        // Before 0.5 everything above 1000 was an error.
        assert!(fps(VideoInfo { codec: Codec::H265, ..info }) > 1000);
        // A format from the future.
        let mut bytes = info.to_bytes();
        bytes[11] = 2;
        assert!(VideoInfo::from_bytes(bytes).is_err());
    }

    #[test]
    fn huge_frame_is_rejected() {
        let header = FrameHeader { len: 1000, captured: -5, encoded: 7 };
        let parsed = FrameHeader::from_bytes(header.to_bytes()).unwrap();
        assert_eq!((parsed.len, parsed.captured, parsed.encoded), (1000, -5, 7));
        let header = FrameHeader { len: MAX_FRAME + 1, captured: 0, encoded: 0 };
        assert!(FrameHeader::from_bytes(header.to_bytes()).is_err());
    }

    #[test]
    fn finds_keyframe() {
        // SPS (7), PPS (8), IDR (5)
        let key = [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 3];
        assert!(Codec::H264.is_keyframe(&key));
        // An ordinary frame (1)
        assert!(!Codec::H264.is_keyframe(&[0, 0, 0, 1, 0x41, 5, 0x65]));
        assert!(!Codec::H264.is_keyframe(&[]));
        // H.265: VPS (32) and IDR (19), then an ordinary frame (1)
        assert!(Codec::H265.is_keyframe(&[0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x26, 1]));
        assert!(!Codec::H265.is_keyframe(&[0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x02, 1]));
    }
}
