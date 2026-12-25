//! Wire protocol between the Auroval client and host.
//!
//! A connection is one QUIC connection with three streams:
//!
//! - **control** (bidirectional): [`Hello`] → [`Welcome`], then
//!   [`ClientControl`] messages from the client and [`HostControl`] replies.
//! - **video** (host → client): [`VideoFrame`]s.
//! - **input** (client → host): [`InputEvent`]s.
//!
//! Every message is a little-endian `u32` length followed by a postcard body;
//! see [`encode`] and [`decode`], or the [`quic`] helpers (feature `quic`).
//!
//! Sound goes beside the streams, as QUIC datagrams: one [`AudioPacket`]
//! each, a postcard body without length prefix. Host → client the Mac's
//! sound; client → host the client's microphone, when both agreed on it
//! ([`Intent::Connect`], [`Welcome::mic`]). A lost one stays lost, so sound
//! never waits for a resend and never holds up video.

use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Bumped on every incompatible change. Client and host must match exactly.
pub const PROTOCOL_VERSION: u16 = 16;

/// ALPN protocol name for the QUIC/TLS handshake.
pub const ALPN: &[u8] = b"auroval/1";

/// UDP port the host listens on by default.
pub const DEFAULT_PORT: u16 = 4500;

// QUIC close codes the host uses, so the client can say what happened.
// 0 is a plain goodbye.

/// The client speaks a different [`PROTOCOL_VERSION`].
pub const CLOSE_VERSION: u32 = 1;
/// The client's certificate isn't paired with this host.
pub const CLOSE_NOT_PAIRED: u32 = 2;
/// No agent for the session on screen (the agent isn't installed or running).
pub const CLOSE_NO_AGENT: u32 = 3;
/// The host is stopping (shutdown, restart, uninstall, Ctrl+C).
pub const CLOSE_SHUTDOWN: u32 = 4;
/// The client asked to pair, but pairing isn't open on the host.
pub const CLOSE_PAIRING_CLOSED: u32 = 5;
/// Pairing failed: the code didn't match.
pub const CLOSE_WRONG_CODE: u32 = 6;
/// The client decodes none of the video formats the host can send.
pub const CLOSE_CODEC: u32 = 7;
/// Sent by the client: it heard nothing from the host for too long and
/// gives up on this connection. The link died, the client didn't leave:
/// the host treats it like a timeout (it may be back soon).
pub const CLOSE_LINK_LOST: u32 = 8;
/// The Mac doesn't let Auroval record its screen yet. Someone at the Mac
/// has to turn it on (Auroval's setup window there opens and says how); the
/// client may keep trying meanwhile.
pub const CLOSE_NO_PERMISSION: u32 = 9;

/// Upper bound for one message body, so a corrupt length can't make us
/// allocate gigabytes. A 4K keyframe is well under this.
pub const MAX_MESSAGE_LEN: usize = 16 * 1024 * 1024;

/// Largest clipboard text either side sends, in bytes. Bigger copies are
/// skipped (with a log line), not cut off: half a paste is worse than none.
pub const MAX_CLIPBOARD: usize = 1024 * 1024;

const LEN_PREFIX: usize = 4;

/// Client → host, first message on the control stream. Who the client is
/// comes from its TLS certificate, not from this message.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub version: u16,
    pub intent: Intent,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    /// Start a session; the host answers with [`Welcome`] if this client is
    /// paired. With `clipboard`, both sides pass on text copied during the
    /// session ([`ClientControl::Clipboard`], [`HostControl::Clipboard`]),
    /// and the client may send files it copied, each copy on a
    /// unidirectional stream of its own after the input stream
    /// ([`files`]); the host sends files the Mac copied the same way, on
    /// unidirectional streams after the video stream. Without it the host
    /// sends none and takes none. `codecs`: the video formats the
    /// client can decode, best first; the host takes the first it can send
    /// ([`Codec::pick`]) and names it in [`Welcome::codec`]. With `audio`
    /// the host sends the Mac's sound as [`AudioPacket`]s, where it can.
    /// With `mic` the client offers its microphone; it sends it once the
    /// host says [`Welcome::mic`].
    Connect {
        clipboard: bool,
        codecs: Vec<Codec>,
        audio: bool,
        mic: bool,
    },
    /// Pair with the host while it shows a code; [`PairMsg`]s follow.
    /// `name` is how the host will list this client.
    Pair { name: String },
}

/// Pairing, on the control stream after [`Intent::Pair`]:
///
/// 1. client → host [`PairMsg::Spake`], host → client [`PairMsg::Spake`]:
///    both sides run SPAKE2 with the code and get the same key only if they
///    used the same code. The code itself never crosses the wire.
/// 2. client → host [`PairMsg::Confirm`]: proof of the key, bound to both
///    TLS certificates, so someone in the middle can't relay it.
/// 3. host → client [`PairMsg::Paired`]: the host's own proof and name.
///
/// On a wrong code the host closes with [`CLOSE_WRONG_CODE`].
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum PairMsg {
    Spake(Vec<u8>),
    Confirm(Vec<u8>),
    Paired { name: String, confirm: Vec<u8> },
}

/// Host → client, reply to [`Hello`].
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Welcome {
    pub version: u16,
    /// Size of the captured display in pixels.
    pub width: u32,
    pub height: u32,
    /// The format every [`VideoFrame`] of this session is in.
    pub codec: Codec,
    /// The host takes the client's microphone: send it as [`AudioPacket`]s
    /// of [`MIC_CHANNELS`]. Only when the client offered it.
    pub mic: bool,
}

/// A video format: codec and chroma subsampling. Annex B byte stream.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    /// H.264 High, 4:2:0. Every client and host can do this one.
    H264,
    /// HEVC Main, 4:2:0.
    Hevc,
    /// HEVC Main 4:4:4: full colour resolution, so small text stays sharp.
    Hevc444,
}

impl Codec {
    /// The first of `offered` (the client's, best first) that the host can
    /// send, if any.
    pub fn pick(offered: &[Codec], ours: &[Codec]) -> Option<Codec> {
        offered.iter().copied().find(|c| ours.contains(c))
    }
}

impl std::fmt::Display for Codec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Codec::H264 => "H.264 4:2:0",
            Codec::Hevc => "HEVC 4:2:0",
            Codec::Hevc444 => "HEVC 4:4:4",
        })
    }
}

/// Client → host on the control stream, after the handshake.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum ClientControl {
    /// Send a keyframe as soon as possible, e.g. after the decoder lost sync.
    RequestKeyframe,
    /// Clock probe, about once a second. The host answers with
    /// [`HostControl::Pong`]; the client uses the pair to map host clock
    /// times onto its own, which per-stage latency needs.
    Ping { client_us: u64 },
    /// Text copied on the client, for the Mac's clipboard. At most
    /// [`MAX_CLIPBOARD`] bytes; only when the session asked for clipboard.
    Clipboard(String),
    /// The client's window is this many pixels. The host sends pictures no
    /// bigger than that ([`picture_size`]): fewer pixels to capture, encode,
    /// send and decode. Sent after [`Welcome`] and when the window changed.
    ViewSize { width: u32, height: u32 },
    /// At the login window: log in as this Mac account. The host types the
    /// password there through macOS Screen Sharing, and answers with
    /// [`HostControl::LogIn`].
    LogIn(Credentials),
    /// How the Mac's display relates to the window ([`DisplayMode`]). Sent
    /// after [`Welcome`] and when the user switches; a session starts at
    /// [`DisplayMode::Fit`].
    Display(DisplayMode),
}

/// How the Mac's display relates to the client's window.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DisplayMode {
    /// The whole display, scaled to fit the window. The Mac doesn't change.
    #[default]
    Fit,
    /// The Mac switches its display to the mode that best fits the window,
    /// follows resizes, and goes back to its own mode when the session ends.
    /// Rearranges windows and desktop icons on the Mac. Only in a user
    /// session (also when locked); the login window stays at `Fit`.
    Match,
}

impl DisplayMode {
    pub fn name(self) -> &'static str {
        match self {
            DisplayMode::Fit => "fit",
            DisplayMode::Match => "match",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim() {
            "fit" => Some(DisplayMode::Fit),
            "match" => Some(DisplayMode::Match),
            _ => None,
        }
    }
}

/// A Mac account name and its password, for [`ClientControl::LogIn`]. Wiped
/// from memory when dropped, and never printed (`Debug` shows neither).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Credentials {
    pub account: String,
    pub password: String,
}

impl Drop for Credentials {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.account.zeroize();
        self.password.zeroize();
    }
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credentials { .. }")
    }
}

/// How a [`ClientControl::LogIn`] went.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum LoginResult {
    /// Screen Sharing took the account and password, and the password was
    /// typed at the login window, then Return. The login itself shows as a
    /// [`HostControl::Session`] change to [`SessionKind::User`].
    Typed,
    /// The Mac isn't at the login window (any more): nothing was typed.
    NotAtLoginWindow,
    /// Nothing answers on the Mac's Screen Sharing port: it's switched off.
    ScreenSharingOff,
    /// Screen Sharing doesn't offer logging in with a Mac account (Apple's
    /// security type 30); the security types it does offer.
    NoAccountLogin { offered: Vec<u8> },
    /// Screen Sharing refused the account and password: wrong, or the
    /// account isn't allowed to use Screen Sharing.
    Refused,
    /// Screen Sharing didn't answer in time.
    TimedOut,
    /// Too many attempts in a short time; the next one in this many seconds.
    TooMany { retry_secs: u32 },
    /// This account name or password can't be sent this way (why).
    Unsupported(String),
    /// Something else went wrong (why).
    Failed(String),
}

/// The picture size for a display shown in a window of `view` pixels: as
/// big as fits, with the display's aspect, never bigger than the display,
/// even sizes (the encoders want them). Without a view, the display's size.
pub fn picture_size(display: (u32, u32), view: Option<(u32, u32)>) -> (u32, u32) {
    let (dw, dh) = (display.0.max(2) as f64, display.1.max(2) as f64);
    let Some((vw, vh)) = view else {
        return (display.0 & !1, display.1 & !1);
    };
    // Below this the picture is useless anyway; it also keeps the encoders
    // away from sizes they refuse.
    const MIN_WIDTH: f64 = 640.0;
    let scale = (vw as f64 / dw)
        .min(vh as f64 / dh)
        // A display narrower than that itself: as it is.
        .clamp((MIN_WIDTH / dw).min(1.0), 1.0);
    let even = |v: f64| ((v.round() as u32) & !1).max(2);
    (even(dw * scale), even(dh * scale))
}

/// Whether changing the picture from `current` to `wanted` is worth a new
/// keyframe: not for a few pixels while a window is being dragged.
pub fn worth_resizing(current: (u32, u32), wanted: (u32, u32)) -> bool {
    let differs = |a: u32, b: u32| a.abs_diff(b) as f64 > a.max(1) as f64 * 0.04;
    differs(current.0, wanted.0) || differs(current.1, wanted.1)
}

/// Host → client on the control stream, after [`Welcome`].
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum HostControl {
    /// Answer to [`ClientControl::Ping`]: the client's time echoed back and
    /// the host's clock when it answered.
    Pong { client_us: u64, host_us: u64 },
    /// Which session the picture shows. Sent after [`Welcome`] and whenever
    /// it changes (login, logout); the connection stays up across changes.
    Session(SessionKind),
    /// Text copied on the Mac, for the client's clipboard. At most
    /// [`MAX_CLIPBOARD`] bytes; only when the client asked for clipboard.
    Clipboard(String),
    /// The pointer's shape changed to one not sent before. From the first
    /// one on, the video no longer contains the pointer: the client draws
    /// it, so it follows the hand without the round trip. A host that can't
    /// read the shape never sends this, and the pointer stays in the video.
    CursorImage(CursorImage),
    /// The pointer's shape changed to one sent before, by its id.
    CursorShow(u64),
    /// The Mac moved the pointer itself (an app warped it, or the session
    /// just started): where it is now, `0.0..=1.0` over the picture.
    CursorMoved { x: f32, y: f32 },
    /// The pointer is in the video again (e.g. the login window took over,
    /// where the shape can't be read): stop drawing it locally.
    CursorInVideo,
    /// The client's latest copy of files is on the Mac's clipboard, or,
    /// for a drop ([`files::FileDest::Drop`]), something there took it.
    FilesTaken,
    /// The Mac didn't take the client's latest copy of files, and why
    /// (the screen is locked, the login window, a write failed). The client
    /// stops sending it.
    FilesRefused(String),
    /// A copy of files on the Mac couldn't be sent to the client, and why
    /// (macOS didn't let the host read it, too big, a read failed). Sent
    /// instead of the copy's stream, or after it was reset.
    FilesFailed(String),
    /// Answer to [`ClientControl::LogIn`].
    LogIn(LoginResult),
}

/// A pointer shape, in the captured display's pixels (2× on a Retina Mac).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CursorImage {
    /// Stable for the same image, so it's sent once and then named.
    pub id: u64,
    pub width: u32,
    pub height: u32,
    /// The pixel that points.
    pub hot_x: u32,
    pub hot_y: u32,
    /// Straight (not premultiplied) RGBA, row by row, no padding.
    pub rgba: Vec<u8>,
}

/// Keeps clipboard sync from echoing back and forth. Each side holds one:
/// text that came from the other side is [`noted`](Self::noted) before it's
/// put on the local clipboard, and a local change is only sent when
/// [`is_new`](Self::is_new) says it differs from what's already in sync.
#[derive(Debug, Default)]
pub struct ClipboardEcho {
    last: Option<u64>,
}

impl ClipboardEcho {
    fn hash(text: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        h.finish()
    }

    /// Text from the other side, about to be put on our clipboard.
    pub fn noted(&mut self, text: &str) {
        self.last = Some(Self::hash(text));
    }

    /// Our clipboard changed to `text`: true when it's a new copy to send,
    /// false when it's what we just put there (or sent) ourselves.
    pub fn is_new(&mut self, text: &str) -> bool {
        let h = Self::hash(text);
        if self.last == Some(h) {
            return false;
        }
        self.last = Some(h);
        true
    }
}

/// The macOS session on screen.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    /// A logged-in user's desktop, or its lock screen: input works.
    User,
    /// The login window after logout or restart. View-only: macOS ignores
    /// synthetic input there (macOS 26.6.2, issue #3).
    LoginWindow,
}

/// When a frame passed each stage on the host, in microseconds on the
/// host's monotonic clock (the same clock as [`HostControl::Pong`]).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HostTiming {
    /// The screen was captured (the frame's presentation time).
    pub captured_us: u64,
    /// ScreenCaptureKit handed the frame to us.
    pub delivered_us: u64,
    /// It went into the encoder (later than delivered when the encoder was
    /// still busy with the one before).
    pub submitted_us: u64,
    /// The encoder handed the frame back.
    pub encoded_us: u64,
    /// The frame was handed to QUIC.
    pub sent_us: u64,
}

/// One encoded access unit in the session's [`Codec`], Annex B byte stream.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    /// Capture time in microseconds since the stream started.
    pub pts_us: u64,
    pub keyframe: bool,
    pub timing: HostTiming,
    pub data: Vec<u8>,
}

/// Sound: Opus at 48 kHz, stereo, in packets of 10 ms.
pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
/// Frames (one sample per channel) in each [`AudioPacket`].
pub const AUDIO_FRAMES: u32 = 480;
/// The client's microphone: the same, but mono.
pub const MIC_CHANNELS: u32 = 1;

/// One QUIC datagram: 10 ms of sound, one Opus packet
/// ([RFC 6716](https://www.rfc-editor.org/rfc/rfc6716)). Host → client the
/// Mac's sound, client → host its microphone. See [`AUDIO_RATE`] and
/// friends for the format.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AudioPacket {
    /// Counts up by one per packet, wrapping. A gap is a lost packet. It
    /// starts again from 0 when the host restarts its sound capture (e.g.
    /// at login or logout).
    pub seq: u32,
    /// When the packet's first sound was captured, in microseconds on the
    /// host clock (as [`HostTiming`]).
    pub captured_us: u64,
    pub data: Vec<u8>,
}

impl AudioPacket {
    /// The datagram for this packet.
    pub fn to_datagram(&self) -> Result<Vec<u8>, Error> {
        Ok(postcard::to_stdvec(self)?)
    }

    pub fn from_datagram(bytes: &[u8]) -> Result<Self, Error> {
        decode_body(bytes)
    }
}

/// Client → host on the input stream.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum InputEvent {
    /// USB HID usage ID from the Keyboard/Keypad page (0x07). SDL scancodes
    /// use the same numbers, so the client passes them through unchanged.
    Key {
        hid: u16,
        down: bool,
    },
    /// Absolute pointer position, normalized to `0.0..=1.0` over the display.
    MouseMove {
        x: f32,
        y: f32,
    },
    MouseButton {
        button: MouseButton,
        down: bool,
    },
    /// Scroll distance in lines; positive `dy` scrolls up, positive `dx` right.
    Scroll {
        dx: f32,
        dy: f32,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("message of {0} bytes exceeds the {MAX_MESSAGE_LEN} byte limit")]
    TooLarge(usize),
    #[error("malformed message: {0}")]
    Malformed(#[from] postcard::Error),
}

/// Encodes `msg` as one length-prefixed frame.
pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, Error> {
    let mut out = postcard::to_extend(msg, vec![0; LEN_PREFIX])?;
    let len = out.len() - LEN_PREFIX;
    if len > MAX_MESSAGE_LEN {
        return Err(Error::TooLarge(len));
    }
    out[..LEN_PREFIX].copy_from_slice(&(len as u32).to_le_bytes());
    Ok(out)
}

/// Length of the body that follows a 4-byte prefix, checked against
/// [`MAX_MESSAGE_LEN`]. For readers that pull the prefix and body separately.
pub fn body_len(prefix: [u8; LEN_PREFIX]) -> Result<usize, Error> {
    let len = u32::from_le_bytes(prefix) as usize;
    if len > MAX_MESSAGE_LEN {
        return Err(Error::TooLarge(len));
    }
    Ok(len)
}

/// Decodes a message body (without its length prefix).
pub fn decode_body<T: DeserializeOwned>(body: &[u8]) -> Result<T, Error> {
    Ok(postcard::from_bytes(body)?)
}

/// Decodes one frame from the start of `buf`.
///
/// Returns `Ok(None)` if `buf` doesn't hold a complete frame yet; otherwise
/// the message and the number of bytes it used, so the caller can drop them.
pub fn decode<T: DeserializeOwned>(buf: &[u8]) -> Result<Option<(T, usize)>, Error> {
    let Some(prefix) = buf.first_chunk::<LEN_PREFIX>() else {
        return Ok(None);
    };
    let len = body_len(*prefix)?;
    let Some(body) = buf.get(LEN_PREFIX..LEN_PREFIX + len) else {
        return Ok(None);
    };
    Ok(Some((decode_body(body)?, LEN_PREFIX + len)))
}

pub mod files;

#[cfg(feature = "quic")]
pub mod trust;

#[cfg(feature = "quic")]
pub mod discovery;

#[cfg(feature = "still")]
pub mod still;

/// QUIC endpoints and sending/receiving messages on QUIC streams.
#[cfg(feature = "quic")]
pub mod quic {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;

    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::crypto::CryptoProvider;
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
    use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, SignatureScheme};

    use super::*;
    use crate::trust::{Fingerprint, Identity};

    pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

    /// Server name the client asks for; the host's certificate is made out to it.
    pub const SERVER_NAME: &str = "auroval";

    fn provider() -> Arc<CryptoProvider> {
        Arc::new(rustls::crypto::ring::default_provider())
    }

    /// How long a connection survives without hearing anything. Long
    /// enough to ride out a short outage (Wi-Fi roaming, a router hiccup) on
    /// the same connection: then only the missing packets follow, no new
    /// handshake and session. The client gives up sooner on its own
    /// ([`CLOSE_LINK_LOST`]), and recovers faster than QUIC alone would
    /// after an outage ([`rebind`]).
    pub const IDLE_TIMEOUT: Duration = Duration::from_secs(15);

    fn transport() -> Arc<quinn::TransportConfig> {
        let mut t = quinn::TransportConfig::default();
        // Keep-alives every second keep a quiet link (still screen, no
        // input) from looking dead.
        t.keep_alive_interval(Some(Duration::from_secs(1)));
        t.max_idle_timeout(Some(IDLE_TIMEOUT.try_into().expect("in range")));
        // No segmentation offload (GSO): the kernel refuses a batch whose
        // segments are bigger than the path MTU even when fragmenting is
        // allowed, so on a narrow path everything after the handshake would
        // be lost (see `endpoint`). Single datagrams fragment fine.
        t.enable_segmentation_offload(false);
        if let Some(cc) = congestion_from_env() {
            t.congestion_controller_factory(cc);
        }
        Arc::new(t)
    }

    /// `AUROVAL_QUIC_CC=cubic|newreno|bbr[:INITIAL_WINDOW_BYTES]`: an
    /// experiment for #109, on the side that sends (the host, for video).
    /// Unset: quinn's default (Cubic, its own initial window).
    pub const CC_ENV: &str = "AUROVAL_QUIC_CC";

    fn congestion_from_env()
    -> Option<Arc<dyn quinn::congestion::ControllerFactory + Send + Sync + 'static>> {
        let v = std::env::var(CC_ENV).ok()?;
        let cc = parse_congestion(&v);
        // Once per process: every endpoint builds its transport here.
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| match &cc {
            Some(_) => eprintln!("quic: congestion control {v} ({CC_ENV})"),
            None => eprintln!("{CC_ENV}={v}: not cubic, newreno or bbr[:bytes]; ignored"),
        });
        cc
    }

    fn parse_congestion(
        v: &str,
    ) -> Option<Arc<dyn quinn::congestion::ControllerFactory + Send + Sync + 'static>> {
        use quinn::congestion::{BbrConfig, CubicConfig, NewRenoConfig};
        let (name, window) = match v.trim().split_once(':') {
            Some((name, w)) => (name, Some(w.trim().parse::<u64>().ok()?)),
            None => (v.trim(), None),
        };
        Some(match name.to_ascii_lowercase().as_str() {
            "cubic" => {
                let mut c = CubicConfig::default();
                if let Some(w) = window {
                    c.initial_window(w);
                }
                Arc::new(c)
            }
            "newreno" => {
                let mut c = NewRenoConfig::default();
                if let Some(w) = window {
                    c.initial_window(w);
                }
                Arc::new(c)
            }
            "bbr" => {
                let mut c = BbrConfig::default();
                if let Some(w) = window {
                    c.initial_window(w);
                }
                Arc::new(c)
            }
            _ => return None,
        })
    }

    /// A listening endpoint with this host's certificate. Every client must
    /// present a certificate; whether it is paired is checked right after
    /// the handshake, with [`peer_fingerprint`], before anything else.
    pub fn server_endpoint(addr: SocketAddr, id: &Identity) -> Result<quinn::Endpoint, BoxError> {
        let provider = provider();
        let mut tls = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(Arc::new(Check {
                provider,
                pinned: None,
            }))
            .with_single_cert(vec![id.cert.clone()], id.key())?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls)?;
        let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        config.transport_config(transport());
        endpoint(addr, Some(config))
    }

    /// An endpoint on a UDP socket that may fragment. quinn marks every
    /// packet "don't fragment" (for its path-MTU probing), but QUIC's
    /// smallest packet (1200 bytes of UDP payload, 1228 on the wire) doesn't
    /// fit through every path: a VPN over a narrow mobile or guest network
    /// carries ~1200. Then nothing gets through at all, while SSH, which
    /// adapts, works fine. Allowing fragmentation lets the kernel split
    /// those packets instead; on a normal path nothing is split.
    fn endpoint(
        addr: SocketAddr,
        server: Option<quinn::ServerConfig>,
    ) -> Result<quinn::Endpoint, BoxError> {
        let socket = std::net::UdpSocket::bind(addr)?;
        // The same socket, kept to change its options after quinn set them.
        let same = socket.try_clone()?;
        let runtime = quinn::default_runtime().ok_or("no async runtime for QUIC")?;
        let endpoint =
            quinn::Endpoint::new(quinn::EndpointConfig::default(), server, socket, runtime)?;
        allow_fragments(&same, addr.is_ipv6());
        Ok(endpoint)
    }

    /// Moves a client endpoint to a new UDP socket (a new local port), so
    /// its connections continue from there: a connection migration.
    ///
    /// After an outage QUIC on its own is slow to notice the link is back:
    /// both sides back off their retransmissions exponentially, so after
    /// 10 s of silence the next try can be seconds away, and the host has
    /// its congestion window full of lost packets until then. A packet from
    /// a new address makes the host start a fresh path right away (nothing
    /// in flight there yet) and send at once. So while the client hears
    /// nothing it rebinds every so often; the first rebind after the link
    /// is back gets the picture going again within a round trip or two.
    pub fn rebind(endpoint: &quinn::Endpoint) -> std::io::Result<()> {
        let local = endpoint.local_addr()?;
        let any: SocketAddr = if local.is_ipv6() {
            (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
        } else {
            (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
        };
        let socket = std::net::UdpSocket::bind(any)?;
        let same = socket.try_clone()?;
        endpoint.rebind(socket)?;
        allow_fragments(&same, any.is_ipv6());
        Ok(())
    }

    /// Turns off "don't fragment" on `socket`, as far as the platform lets
    /// us; best effort, since a socket that keeps it still works on normal
    /// paths.
    fn allow_fragments(socket: &std::net::UdpSocket, ipv6: bool) {
        use std::os::fd::AsRawFd;
        let fd = socket.as_raw_fd();
        let set = |level: libc::c_int, name: libc::c_int, value: libc::c_int| unsafe {
            libc::setsockopt(
                fd,
                level,
                name,
                (&value as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        #[cfg(target_os = "linux")]
        {
            set(
                libc::IPPROTO_IP,
                libc::IP_MTU_DISCOVER,
                libc::IP_PMTUDISC_DONT,
            );
            if ipv6 {
                set(
                    libc::IPPROTO_IPV6,
                    libc::IPV6_MTU_DISCOVER,
                    libc::IPV6_PMTUDISC_DONT,
                );
            }
        }
        #[cfg(target_vendor = "apple")]
        {
            set(libc::IPPROTO_IP, libc::IP_DONTFRAG, 0);
            if ipv6 {
                set(libc::IPPROTO_IPV6, libc::IPV6_DONTFRAG, 0);
            }
        }
        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
        let _ = (set, ipv6);
    }

    /// Which host certificate a client accepts.
    #[derive(Clone, Debug)]
    pub enum HostTrust {
        /// Only the paired host's.
        Pinned(Fingerprint),
        /// Any of these paired hosts' (connecting by an address the client
        /// doesn't know yet, e.g. over a VPN).
        OneOf(Vec<Fingerprint>),
        /// Any, for pairing: the pairing proof covers the certificate the
        /// client actually saw, so a stand-in can't pair.
        Pairing,
    }

    /// A client endpoint that shows this client's certificate.
    pub fn client_endpoint(
        bind: SocketAddr,
        id: &Identity,
        trust: HostTrust,
    ) -> Result<quinn::Endpoint, BoxError> {
        let provider = provider();
        let pinned = match trust {
            HostTrust::Pinned(f) => Some(vec![f]),
            HostTrust::OneOf(fs) => Some(fs),
            HostTrust::Pairing => None,
        };
        let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Check { provider, pinned }))
            .with_client_auth_cert(vec![id.cert.clone()], id.key())?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls)?;
        let mut config = quinn::ClientConfig::new(Arc::new(crypto));
        config.transport_config(transport());
        let mut endpoint = endpoint(bind, None)?;
        endpoint.set_default_client_config(config);
        Ok(endpoint)
    }

    /// The fingerprint of the other side's certificate.
    pub fn peer_fingerprint(conn: &quinn::Connection) -> Option<Fingerprint> {
        let certs = conn
            .peer_identity()?
            .downcast::<Vec<CertificateDer<'static>>>()
            .ok()?;
        certs.first().map(Fingerprint::of)
    }

    /// What a certificate on the other side must be: the pinned one, or any
    /// (pairing, and the host's view of clients). Self-signed certificates
    /// have no chain to check; the handshake signatures are still verified,
    /// so the peer holds the key.
    #[derive(Debug)]
    struct Check {
        provider: Arc<CryptoProvider>,
        /// The certificates allowed; `None` while pairing.
        pinned: Option<Vec<Fingerprint>>,
    }

    impl Check {
        fn cert(&self, cert: &CertificateDer<'_>) -> Result<(), rustls::Error> {
            match &self.pinned {
                Some(allowed) if !allowed.contains(&Fingerprint::of(cert)) => {
                    Err(rustls::Error::InvalidCertificate(CertificateError::Other(
                        rustls::OtherError(Arc::new(NotPaired)),
                    )))
                }
                _ => Ok(()),
            }
        }

        fn tls12(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(
                message,
                cert,
                dss,
                &self.provider.signature_verification_algorithms,
            )
        }

        fn tls13(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(
                message,
                cert,
                dss,
                &self.provider.signature_verification_algorithms,
            )
        }

        fn schemes(&self) -> Vec<SignatureScheme> {
            self.provider
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    /// The host's certificate isn't the one paired with.
    #[derive(Debug, thiserror::Error)]
    #[error("the host's certificate isn't the one this client paired with")]
    pub struct NotPaired;

    impl ServerCertVerifier for Check {
        fn verify_server_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp_response: &[u8],
            _now: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            self.cert(end_entity)?;
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            self.tls12(message, cert, dss)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            self.tls13(message, cert, dss)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.schemes()
        }
    }

    impl ClientCertVerifier for Check {
        fn root_hint_subjects(&self) -> &[DistinguishedName] {
            &[]
        }

        fn verify_client_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _now: UnixTime,
        ) -> Result<ClientCertVerified, rustls::Error> {
            self.cert(end_entity)?;
            Ok(ClientCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            self.tls12(message, cert, dss)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            self.tls13(message, cert, dss)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.schemes()
        }
    }

    #[derive(Debug, thiserror::Error)]
    pub enum StreamError {
        #[error(transparent)]
        Protocol(#[from] Error),
        #[error("stream write: {0}")]
        Write(#[from] quinn::WriteError),
        #[error("stream read: {0}")]
        Read(#[from] quinn::ReadExactError),
    }

    /// Writes one message. Our copy of its bytes is wiped afterwards: a
    /// control message can carry a password ([`Credentials`]). Next to the
    /// network, clearing a buffer costs nothing.
    pub async fn send<T: Serialize>(
        stream: &mut quinn::SendStream,
        msg: &T,
    ) -> Result<(), StreamError> {
        let mut bytes = encode(msg)?;
        let written = stream.write_all(&bytes).await;
        zeroize::Zeroize::zeroize(&mut bytes);
        written?;
        Ok(())
    }

    /// Reads one message; `Ok(None)` when the peer finished the stream cleanly
    /// between messages. Not cancel-safe: don't race it in `select!`.
    pub async fn recv<T: DeserializeOwned>(
        stream: &mut quinn::RecvStream,
    ) -> Result<Option<T>, StreamError> {
        let mut prefix = [0u8; LEN_PREFIX];
        match stream.read_exact(&mut prefix).await {
            Ok(()) => {}
            Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let mut body = vec![0u8; body_len(prefix)?];
        stream.read_exact(&mut body).await?;
        let msg = decode_body(&body);
        // As in `send`: the bytes may hold a password.
        zeroize::Zeroize::zeroize(&mut body);
        Ok(Some(msg?))
    }

    #[cfg(test)]
    mod tests {
        use super::parse_congestion;

        #[test]
        fn congestion_switch() {
            for ok in ["cubic", "NewReno", " bbr ", "bbr:100000", "cubic: 64000"] {
                assert!(parse_congestion(ok).is_some(), "{ok}");
            }
            for bad in ["", "vegas", "bbr:lots", "cubic:"] {
                assert!(parse_congestion(bad).is_none(), "{bad}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(msg: T) {
        let bytes = encode(&msg).unwrap();
        let (back, used) = decode::<T>(&bytes).unwrap().unwrap();
        assert_eq!(back, msg);
        assert_eq!(used, bytes.len());
    }

    #[test]
    fn pictures_fit_the_view() {
        let mac = (3456, 2234);
        assert_eq!(picture_size(mac, None), (3456, 2234));
        // A full-screen window on a 2560×1440 monitor: height limits.
        assert_eq!(picture_size(mac, Some((2560, 1440))), (2228, 1440));
        // Bigger than the display: the display's own size.
        assert_eq!(picture_size(mac, Some((7680, 4320))), (3456, 2234));
        // A tiny window: not below 640 wide.
        assert_eq!(picture_size(mac, Some((200, 100))).0, 640);
        // A display narrower than the minimum stays as it is (the fake host
        // in match makes one the size of a small window).
        assert_eq!(picture_size((500, 900), Some((500, 900))), (500, 900));
        assert_eq!(picture_size((500, 900), Some((250, 450))), (500, 900));
        let (w, h) = picture_size(mac, Some((1279, 801)));
        assert!(w % 2 == 0 && h % 2 == 0 && w <= 1279 && h <= 801, "{w}x{h}");
    }

    #[test]
    fn display_modes_have_names() {
        for m in [DisplayMode::Fit, DisplayMode::Match] {
            assert_eq!(DisplayMode::parse(m.name()), Some(m));
        }
        assert_eq!(DisplayMode::parse("stretch"), None);
        assert_eq!(DisplayMode::default(), DisplayMode::Fit);
    }

    #[test]
    fn small_changes_dont_resize() {
        assert!(!worth_resizing((2228, 1440), (2220, 1435)));
        assert!(worth_resizing((2228, 1440), (1600, 1034)));
        assert!(worth_resizing((3456, 2234), (2228, 1440)));
    }

    #[test]
    fn codec_is_the_clients_best_that_the_host_has() {
        use Codec::*;
        assert_eq!(
            Codec::pick(&[Hevc444, Hevc, H264], &[H264, Hevc]),
            Some(Hevc)
        );
        assert_eq!(Codec::pick(&[H264, Hevc444], &[Hevc444, H264]), Some(H264));
        assert_eq!(Codec::pick(&[Hevc444], &[H264]), None);
        assert_eq!(Codec::pick(&[], &[H264]), None);
    }

    #[test]
    fn clipboard_doesnt_echo() {
        let mut echo = ClipboardEcho::default();
        // A local copy is new once; seeing it again is not.
        assert!(echo.is_new("a"));
        assert!(!echo.is_new("a"));
        // Text from the other side, put on our clipboard: its change event
        // must not send it back.
        echo.noted("b");
        assert!(!echo.is_new("b"));
        // Copying the earlier text again is a real copy.
        assert!(echo.is_new("a"));
    }

    #[test]
    fn credentials_never_print() {
        let c = ClientControl::LogIn(Credentials {
            account: "dummy-account".into(),
            password: "dummy-password".into(),
        });
        let shown = format!("{c:?}");
        assert!(!shown.contains("dummy"), "{shown}");
    }

    #[test]
    fn messages_roundtrip() {
        roundtrip(Hello {
            version: PROTOCOL_VERSION,
            intent: Intent::Connect {
                clipboard: true,
                codecs: vec![Codec::Hevc444, Codec::H264],
                audio: true,
                mic: true,
            },
        });
        roundtrip(ClientControl::Clipboard("héllo 👋\n世界".into()));
        roundtrip(ClientControl::ViewSize {
            width: 2560,
            height: 1400,
        });
        roundtrip(ClientControl::Display(DisplayMode::Match));
        roundtrip(HostControl::Clipboard(String::new()));
        roundtrip(HostControl::CursorImage(CursorImage {
            id: 7,
            width: 2,
            height: 1,
            hot_x: 0,
            hot_y: 0,
            rgba: vec![255, 0, 0, 255, 0, 0, 0, 0],
        }));
        roundtrip(HostControl::CursorShow(7));
        roundtrip(HostControl::CursorMoved { x: 0.25, y: 1.0 });
        roundtrip(HostControl::CursorInVideo);
        roundtrip(HostControl::FilesTaken);
        roundtrip(HostControl::FilesRefused("locked".into()));
        roundtrip(HostControl::FilesFailed("unreadable".into()));
        roundtrip(ClientControl::LogIn(Credentials {
            account: "dummy".into(),
            password: "not-a-real-password ü".into(),
        }));
        roundtrip(HostControl::LogIn(LoginResult::Typed));
        roundtrip(HostControl::LogIn(LoginResult::NoAccountLogin {
            offered: vec![33, 36],
        }));
        roundtrip(HostControl::LogIn(LoginResult::TooMany { retry_secs: 42 }));
        roundtrip(Hello {
            version: PROTOCOL_VERSION,
            intent: Intent::Pair {
                name: "desk".into(),
            },
        });
        roundtrip(PairMsg::Spake(vec![1, 2, 3]));
        roundtrip(PairMsg::Paired {
            name: "MacBook".into(),
            confirm: vec![9; 32],
        });
        roundtrip(Welcome {
            version: PROTOCOL_VERSION,
            width: 3456,
            height: 2234,
            codec: Codec::H264,
            mic: true,
        });
        roundtrip(ClientControl::RequestKeyframe);
        roundtrip(ClientControl::Ping { client_us: 42 });
        roundtrip(HostControl::Session(SessionKind::LoginWindow));
        roundtrip(HostControl::Pong {
            client_us: 42,
            host_us: 1_000_000,
        });
        roundtrip(VideoFrame {
            pts_us: 16_667,
            keyframe: true,
            timing: HostTiming {
                captured_us: 1,
                delivered_us: 2,
                submitted_us: 2,
                encoded_us: 2,
                sent_us: 3,
            },
            data: vec![0, 0, 0, 1, 0x67],
        });
        roundtrip(InputEvent::Key {
            hid: 0xE3,
            down: true,
        });
        roundtrip(InputEvent::MouseMove { x: 0.25, y: 1.0 });
        roundtrip(InputEvent::MouseButton {
            button: MouseButton::Right,
            down: false,
        });
        roundtrip(InputEvent::Scroll { dx: 0.0, dy: -3.0 });
    }

    #[test]
    fn audio_packets_fit_a_datagram() {
        // The biggest Opus packet macOS made at 128 kbit/s was 303 bytes;
        // QUIC datagrams take about 1100 on the narrowest path.
        let p = AudioPacket {
            seq: u32::MAX,
            captured_us: u64::MAX,
            data: vec![0xAB; 400],
        };
        let bytes = p.to_datagram().unwrap();
        assert!(bytes.len() < 450, "{}", bytes.len());
        assert_eq!(AudioPacket::from_datagram(&bytes).unwrap(), p);
        assert!(AudioPacket::from_datagram(&[0xFF]).is_err());
    }

    #[test]
    fn partial_input_needs_more_bytes() {
        let bytes = encode(&InputEvent::Key { hid: 4, down: true }).unwrap();
        for cut in 0..bytes.len() {
            assert!(
                decode::<InputEvent>(&bytes[..cut]).unwrap().is_none(),
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn decodes_back_to_back_frames() {
        let a = InputEvent::Key { hid: 4, down: true };
        let b = InputEvent::Key {
            hid: 4,
            down: false,
        };
        let mut buf = encode(&a).unwrap();
        buf.extend(encode(&b).unwrap());

        let (first, used) = decode::<InputEvent>(&buf).unwrap().unwrap();
        let (second, rest) = decode::<InputEvent>(&buf[used..]).unwrap().unwrap();
        assert_eq!((first, second), (a, b));
        assert_eq!(used + rest, buf.len());
    }

    #[test]
    fn rejects_oversized_length() {
        let mut buf = ((MAX_MESSAGE_LEN + 1) as u32).to_le_bytes().to_vec();
        buf.push(0);
        assert!(matches!(decode::<Hello>(&buf), Err(Error::TooLarge(_))));
        assert!(matches!(
            body_len(((MAX_MESSAGE_LEN + 1) as u32).to_le_bytes()),
            Err(Error::TooLarge(_))
        ));
    }

    #[test]
    fn rejects_garbage_body() {
        let buf = [1, 0, 0, 0, 0xFF];
        assert!(matches!(
            decode::<ClientControl>(&buf),
            Err(Error::Malformed(_))
        ));
    }
}
