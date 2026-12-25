//! Video decoding with ffmpeg: on the GPU when there is one (CUDA, then
//! VA-API), in software otherwise. 4:2:0 pictures come out as they are,
//! planar (I420) or with interleaved chroma (NV12, what the GPU hands back);
//! 4:4:4 ones go out as three planes where the renderer takes them, and are
//! turned into BGRA here where it doesn't — which is every released SDL so
//! far, since `SDL_PIXELFORMAT_I444` is only on their main branch.

use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI8, Ordering};

use anyhow::{Context, bail};
use auroval_proto::{Codec, VideoFrame};
use ffmpeg::ffi;
use ffmpeg::format::Pixel;
use ffmpeg_next as ffmpeg;

use crate::latency::{Timing, now_us};

/// How the planes of a [`Picture`] are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Y, U, V.
    I420,
    /// Y, then U and V interleaved; the third plane is empty.
    Nv12,
    /// Y, U, V, every plane at full size. Only where the renderer takes it;
    /// see [`planar_444`].
    I444,
    /// One plane, 4 bytes per pixel: B, G, R, A.
    Bgra,
}

/// One decoded picture, planes copied out of ffmpeg's buffers.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub layout: Layout,
    pub planes: [Vec<u8>; 3],
    pub strides: [usize; 3],
    pub timing: Timing,
}

/// Hardware decoding ffmpeg can do on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gpu {
    Cuda,
    Vaapi,
}

impl Gpu {
    fn device_type(self) -> ffi::AVHWDeviceType {
        match self {
            Gpu::Cuda => ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
            Gpu::Vaapi => ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Gpu::Cuda => "CUDA",
            Gpu::Vaapi => "VA-API",
        }
    }

    /// A new device of this kind, or `None` when there's none here.
    fn open(self) -> Option<*mut ffi::AVBufferRef> {
        let mut device = ptr::null_mut();
        let status = unsafe {
            ffi::av_hwdevice_ctx_create(
                &mut device,
                self.device_type(),
                ptr::null(),
                ptr::null_mut(),
                0,
            )
        };
        (status >= 0 && !device.is_null()).then_some(device)
    }
}

/// The GPU to decode on, if any. `AUROVAL_HWDEC=0` turns it off.
pub fn gpu() -> Option<Gpu> {
    static GPU: OnceLock<Option<Gpu>> = OnceLock::new();
    *GPU.get_or_init(|| {
        if std::env::var("AUROVAL_HWDEC").is_ok_and(|v| v == "0") {
            return None;
        }
        let _ = ffmpeg::init();
        // A missing GPU isn't an error worth ffmpeg's log lines.
        let level = ffmpeg::util::log::get_level();
        ffmpeg::util::log::set_level(ffmpeg::util::log::Level::Fatal);
        let found = [Gpu::Cuda, Gpu::Vaapi]
            .into_iter()
            .find(|g| match g.open() {
                Some(mut device) => {
                    unsafe { ffi::av_buffer_unref(&mut device) };
                    true
                }
                None => false,
            });
        if let Ok(level) = level {
            ffmpeg::util::log::set_level(level);
        }
        found
    })
}

/// One 256×256 picture in each HEVC format (see `assets/README.md`).
const PROBE_HEVC420: &[u8] = include_bytes!("../assets/probe-hevc420.hevc");
const PROBE_HEVC444: &[u8] = include_bytes!("../assets/probe-hevc444.hevc");

/// Whether the GPU decodes `codec`, tried with a tiny picture: not every
/// GPU does HEVC, let alone 4:4:4 (NVIDIA from Turing on, Intel from Gen12).
fn gpu_decodes(codec: Codec) -> bool {
    let sample = match codec {
        Codec::H264 => return gpu().is_some(),
        Codec::Hevc => PROBE_HEVC420,
        Codec::Hevc444 => PROBE_HEVC444,
    };
    // A GPU that can't is no error worth ffmpeg's log lines.
    let level = ffmpeg::util::log::get_level();
    ffmpeg::util::log::set_level(ffmpeg::util::log::Level::Fatal);
    let on_gpu = (|| {
        let (mut decoder, gpu) = open(codec).ok()?;
        gpu?;
        decoder.send_packet(&ffmpeg::Packet::copy(sample)).ok()?;
        decoder.send_eof().ok()?;
        let mut frame = ffmpeg::frame::Video::empty();
        decoder.receive_frame(&mut frame).ok()?;
        Some(matches!(frame.format(), Pixel::CUDA | Pixel::VAAPI))
    })()
    .unwrap_or(false);
    if let Ok(level) = level {
        ffmpeg::util::log::set_level(level);
    }
    on_gpu
}

/// A decoder for `codec`, on the GPU when there is one (which is returned).
fn open(codec: Codec) -> anyhow::Result<(ffmpeg::decoder::Video, Option<Gpu>)> {
    ffmpeg::init()?;
    let id = match codec {
        Codec::H264 => ffmpeg::codec::Id::H264,
        Codec::Hevc | Codec::Hevc444 => ffmpeg::codec::Id::HEVC,
    };
    let found =
        ffmpeg::decoder::find(id).with_context(|| format!("this ffmpeg can't decode {codec}"))?;
    let mut ctx = ffmpeg::codec::context::Context::new_with_codec(found);
    ctx.set_flags(ffmpeg::codec::Flags::LOW_DELAY);
    // Frame threading buffers a frame per thread; slice threading adds no delay.
    let mut threading =
        ffmpeg::codec::threading::Config::kind(ffmpeg::codec::threading::Type::Slice);
    threading.count = 0;
    ctx.set_threading(threading);
    let on = gpu().and_then(|g| g.open().map(|d| (g, d)));
    if let Some((g, device)) = on {
        unsafe {
            let raw = ctx.as_mut_ptr();
            // The context owns the reference from here on.
            (*raw).hw_device_ctx = device;
            (*raw).get_format = Some(match g {
                Gpu::Cuda => pick_cuda,
                Gpu::Vaapi => pick_vaapi,
            });
        }
    }
    Ok((ctx.decoder().video()?, on.map(|(g, _)| g)))
}

/// The format asked for with `--video`, if any.
static PREFERRED: OnceLock<Codec> = OnceLock::new();

/// Asks for `codec` first (with H.264 behind it, for a host that can't).
pub fn prefer(codec: Codec) {
    let _ = PREFERRED.set(codec);
}

/// Whether 4:4:4 pictures may go to the renderer as three planes: -1 until
/// the window has looked, then 0 or 1. Not a `OnceLock`, so that the tests
/// can exercise both paths in one process.
static PLANAR_444: AtomicI8 = AtomicI8::new(-1);

/// What the window found: whether its renderer made a planar 4:4:4 texture.
///
/// SDL grew `SDL_PIXELFORMAT_I444` in June 2026 and has not released it yet
/// (it is documented "since SDL 3.6.0"), so this is false on every SDL that
/// ships today and true once one arrives that has it. The window decides by
/// asking for the texture rather than by reading a version, because that is
/// the question we actually care about and `SDL_CreateTexture` answers it
/// honestly: on an SDL without the format it fails with "Unsupported YUV
/// format" and makes nothing.
///
/// Called before the first frame can arrive. If it somehow isn't, the unset
/// default converts, which is what every release before this one did.
pub fn set_planar_444(ok: bool) {
    PLANAR_444.store(i8::from(ok), Ordering::Relaxed);
}

/// Whether to hand 4:4:4 over as planes instead of converting it to BGRA.
///
/// The conversion is the most expensive thing this client does to a picture:
/// at 1440p it costs more CPU than decoding the frame did, and at 4K it is
/// what keeps a 16-thread machine under 60 fps. Handing the planes to the
/// GPU instead moves the colour conversion into the shader SDL already runs
/// for 4:2:0.
///
/// `AUROVAL_444=planar|bgra` forces either path, so both stay exercised
/// while the planar one waits for an SDL that has the format.
pub fn planar_444() -> bool {
    match std::env::var("AUROVAL_444").as_deref() {
        Ok("planar") => true,
        Ok("bgra") => false,
        _ => PLANAR_444.load(Ordering::Relaxed) == 1,
    }
}

/// The video formats this client offers the host, best first. Without a
/// choice: every HEVC format the GPU decodes, 4:4:4 first (sharpest), then
/// H.264. Without a GPU just H.264: in software HEVC costs more than it
/// gains. `AUROVAL_CODECS=hevc,h264` overrides everything (for tests).
pub fn codecs() -> &'static [Codec] {
    static CODECS: OnceLock<Vec<Codec>> = OnceLock::new();
    CODECS.get_or_init(|| {
        if let Ok(list) = std::env::var("AUROVAL_CODECS") {
            let parsed: Vec<Codec> = list
                .split(',')
                .filter_map(|c| parse_codec(c.trim()))
                .collect();
            if !parsed.is_empty() {
                return parsed;
            }
        }
        match (PREFERRED.get(), gpu()) {
            (Some(&Codec::H264), _) => vec![Codec::H264],
            (Some(&c), _) => vec![c, Codec::H264],
            (None, Some(_)) => [Codec::Hevc444, Codec::Hevc]
                .into_iter()
                .filter(|&c| gpu_decodes(c))
                .chain([Codec::H264])
                .collect(),
            (None, None) => vec![Codec::H264],
        }
    })
}

pub fn parse_codec(s: &str) -> Option<Codec> {
    match s.to_ascii_lowercase().as_str() {
        "h264" => Some(Codec::H264),
        "hevc" => Some(Codec::Hevc),
        "hevc444" => Some(Codec::Hevc444),
        _ => None,
    }
}

unsafe extern "C" fn pick_cuda(
    _ctx: *mut ffi::AVCodecContext,
    formats: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    unsafe { pick(formats, ffi::AVPixelFormat::AV_PIX_FMT_CUDA) }
}

unsafe extern "C" fn pick_vaapi(
    _ctx: *mut ffi::AVCodecContext,
    formats: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    unsafe { pick(formats, ffi::AVPixelFormat::AV_PIX_FMT_VAAPI) }
}

/// ffmpeg's `get_format`: the GPU format when offered, else its first
/// choice (software).
unsafe fn pick(formats: *const ffi::AVPixelFormat, want: ffi::AVPixelFormat) -> ffi::AVPixelFormat {
    let mut p = formats;
    unsafe {
        while *p != ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *p == want {
                return want;
            }
            p = p.add(1);
        }
        *formats
    }
}

pub struct Decoder {
    inner: ffmpeg::decoder::Video,
    frame: ffmpeg::frame::Video,
    /// Where GPU frames are copied to.
    downloaded: ffmpeg::frame::Video,
    /// For 4:4:4 pictures, made on the first one.
    to_bgra: Option<ToBgra>,
    /// #113 experiments: `AUROVAL_DUMP_FRAME`, `AUROVAL_SHARPEN`.
    dump: Option<crate::dump::Dump>,
    sharpen: Option<crate::sharpen::Sharpen>,
}

/// Turns 4:4:4 pictures into BGRA on all cores, using the colour matrix and
/// range the stream is tagged with.
struct ToBgra {
    ctx: *mut ffi::SwsContext,
    out: ffmpeg::frame::Video,
}

impl ToBgra {
    fn new() -> anyhow::Result<Self> {
        let ctx = unsafe { ffi::sws_alloc_context() };
        if ctx.is_null() {
            bail!("swscale: no context");
        }
        unsafe { (*ctx).threads = 0 }; // one per core
        Ok(Self {
            ctx,
            out: ffmpeg::frame::Video::empty(),
        })
    }

    fn convert(&mut self, src: &ffmpeg::frame::Video) -> anyhow::Result<&ffmpeg::frame::Video> {
        if (self.out.width(), self.out.height()) != (src.width(), src.height()) {
            self.out = ffmpeg::frame::Video::new(Pixel::BGRA, src.width(), src.height());
        }
        let status = unsafe { ffi::sws_scale_frame(self.ctx, self.out.as_mut_ptr(), src.as_ptr()) };
        if status < 0 {
            bail!("converting a 4:4:4 picture failed ({status})");
        }
        Ok(&self.out)
    }
}

impl Drop for ToBgra {
    fn drop(&mut self) {
        unsafe { ffi::sws_free_context(&mut self.ctx) };
    }
}

impl Decoder {
    pub fn new(codec: Codec) -> anyhow::Result<Self> {
        let (inner, gpu) = open(codec)?;
        match gpu {
            Some(g) => say!("decoding {codec} on the GPU ({})", g.name()),
            None => say!("decoding {codec} in software"),
        }
        Ok(Self {
            inner,
            frame: ffmpeg::frame::Video::empty(),
            downloaded: ffmpeg::frame::Video::empty(),
            to_bgra: None,
            dump: crate::dump::Dump::from_env(),
            sharpen: crate::sharpen::Sharpen::from_env(),
        })
    }

    /// Decodes one access unit. Usually yields one picture; none while the
    /// decoder is still waiting for a keyframe.
    pub fn decode(
        &mut self,
        frame: &VideoFrame,
        timing: Timing,
        mut out: impl FnMut(Picture),
    ) -> anyhow::Result<()> {
        let packet = ffmpeg::Packet::copy(&frame.data);
        self.inner.send_packet(&packet)?;
        while self.inner.receive_frame(&mut self.frame).is_ok() {
            let on_gpu = matches!(self.frame.format(), Pixel::CUDA | Pixel::VAAPI);
            let f = if on_gpu {
                // ffmpeg copies into the buffers it finds and only allocates
                // when there are none: after the host changed the picture
                // size, the old ones would keep the old size and strides.
                if (self.downloaded.width(), self.downloaded.height())
                    != (self.frame.width(), self.frame.height())
                {
                    self.downloaded = ffmpeg::frame::Video::empty();
                }
                let status = unsafe {
                    ffi::av_hwframe_transfer_data(
                        self.downloaded.as_mut_ptr(),
                        self.frame.as_ptr(),
                        0,
                    )
                };
                if status < 0 {
                    bail!("copying a picture from the GPU failed ({status})");
                }
                &self.downloaded
            } else {
                &self.frame
            };
            let (f, layout) = match f.format() {
                Pixel::YUV420P | Pixel::YUVJ420P => (f, Layout::I420),
                Pixel::NV12 => (f, Layout::Nv12),
                // Three full planes, straight to the GPU: no colour
                // conversion on the CPU at all.
                Pixel::YUV444P | Pixel::YUVJ444P if planar_444() => (f, Layout::I444),
                Pixel::YUV444P | Pixel::YUVJ444P => {
                    if self.to_bgra.is_none() {
                        self.to_bgra = Some(ToBgra::new()?);
                    }
                    let to_bgra = self.to_bgra.as_mut().expect("just made");
                    (to_bgra.convert(f)?, Layout::Bgra)
                }
                other => bail!("unexpected decoder output format {other:?}"),
            };
            let plane = |i: usize| f.data(i)[..f.stride(i) * f.plane_height(i) as usize].to_vec();
            let (planes, strides) = match layout {
                // Both are Y, U, V; I444's chroma planes are simply full
                // size, which `plane_height` already accounts for.
                Layout::I420 | Layout::I444 => (
                    [plane(0), plane(1), plane(2)],
                    [f.stride(0), f.stride(1), f.stride(2)],
                ),
                Layout::Nv12 => (
                    [plane(0), plane(1), Vec::new()],
                    [f.stride(0), f.stride(1), 0],
                ),
                Layout::Bgra => ([plane(0), Vec::new(), Vec::new()], [f.stride(0), 0, 0]),
            };
            let mut picture = Picture {
                width: f.width(),
                height: f.height(),
                layout,
                planes,
                strides,
                timing: Timing {
                    decoded: now_us(),
                    ..timing
                },
            };
            if let Some(d) = &mut self.dump {
                d.offer(&picture);
            }
            if let Some(s) = &mut self.sharpen {
                s.apply(&mut picture);
            }
            out(picture);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n` H.264 access units of `w`×`h`, every pixel's luma `y`, the first
    /// a keyframe: like the host after the window changed size.
    fn h264_stream(w: u32, h: u32, y: u8, n: usize) -> Vec<VideoFrame> {
        ffmpeg::init().unwrap();
        let codec = ffmpeg::encoder::find_by_name("libx264").expect("ffmpeg has no libx264");
        let mut enc = ffmpeg::codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()
            .unwrap();
        enc.set_width(w);
        enc.set_height(h);
        enc.set_format(Pixel::YUV420P);
        enc.set_time_base((1, 30));
        let mut opts = ffmpeg::Dictionary::new();
        opts.set("preset", "ultrafast");
        opts.set("tune", "zerolatency");
        let mut enc = enc.open_with(opts).unwrap();
        let mut frame = ffmpeg::frame::Video::new(Pixel::YUV420P, w, h);
        frame.data_mut(0).fill(y);
        frame.data_mut(1).fill(128);
        frame.data_mut(2).fill(128);
        let mut out = Vec::new();
        let mut packet = ffmpeg::Packet::empty();
        for i in 0..n {
            frame.set_pts(Some(i as i64));
            enc.send_frame(&frame).unwrap();
            while enc.receive_packet(&mut packet).is_ok() {
                out.push(VideoFrame {
                    pts_us: i as u64,
                    keyframe: packet.is_key(),
                    timing: Default::default(),
                    data: packet.data().unwrap().to_vec(),
                });
            }
        }
        out
    }

    /// The host changes the picture size when the window does. Every
    /// picture must come out at its own size, filled to the last pixel,
    /// also when decoded on the GPU (where a reused copy buffer once kept
    /// the first size).
    #[test]
    fn pictures_follow_size_changes() {
        let mut decoder = Decoder::new(Codec::H264).unwrap();
        for (w, h, y) in [(640, 360, 60), (1280, 720, 200), (640, 360, 60)] {
            let mut pictures = Vec::new();
            for frame in h264_stream(w, h, y, 3) {
                decoder
                    .decode(&frame, Timing::default(), |p| pictures.push(p))
                    .unwrap();
            }
            assert!(!pictures.is_empty(), "no picture at {w}x{h}");
            for p in pictures {
                assert_eq!((p.width, p.height), (w, h));
                assert_ne!(p.layout, Layout::Bgra);
                let stride = p.strides[0];
                assert!(stride >= w as usize, "stride {stride} for width {w}");
                let last = (h as usize - 1) * stride + w as usize - 1;
                let luma = p.planes[0][last];
                assert!(
                    luma.abs_diff(y) <= 3,
                    "last pixel {luma}, expected {y} at {w}x{h}"
                );
            }
        }
    }

    /// Decodes the embedded 4:4:4 probe and returns the first picture.
    fn decode_444() -> Option<Picture> {
        let mut decoder = Decoder::new(Codec::Hevc444).ok()?;
        let frame = VideoFrame {
            pts_us: 0,
            keyframe: true,
            timing: Default::default(),
            data: PROBE_HEVC444.to_vec(),
        };
        // The probe is a single keyframe and `Decoder` has no flush, so one
        // packet sits in the reorder buffer. Sending it a few times, as a
        // stream of keyframes, gets pictures out the same way a session
        // does.
        let mut out = Vec::new();
        for i in 0..4 {
            let frame = VideoFrame {
                pts_us: i,
                ..frame.clone()
            };
            decoder
                .decode(&frame, Timing::default(), |p| out.push(p))
                .unwrap();
            if !out.is_empty() {
                break;
            }
        }
        out.into_iter().next()
    }

    /// 4:4:4 is the format this client exists for, and what it costs turns
    /// entirely on who converts it. Where the renderer takes three planes
    /// the decoder must hand them over whole, chroma at full size; where it
    /// doesn't, BGRA is still the only thing such a renderer can show. Both
    /// paths ship — every released SDL takes the second one — so both are
    /// tested here rather than one being assumed.
    #[test]
    fn planar_444_is_handed_over_whole() {
        set_planar_444(true);
        let Some(planar) = decode_444() else {
            panic!("the 4:4:4 probe decoded to nothing; the test proves nothing");
        };
        assert_eq!(planar.layout, Layout::I444);
        let h = planar.height as usize;
        for i in 1..3 {
            // Full-size chroma is the whole point: a plane of the 4:2:0
            // size would mean the picture was quietly subsampled.
            assert_eq!(
                planar.planes[i].len(),
                planar.strides[i] * h,
                "chroma plane {i} is not full height"
            );
            assert!(
                planar.strides[i] >= planar.width as usize,
                "chroma plane {i} is narrower than the picture"
            );
        }

        set_planar_444(false);
        let converted = decode_444().expect("the probe decoded once already");
        assert_eq!(converted.layout, Layout::Bgra);
        assert_eq!(converted.strides[0], converted.width as usize * 4);
        assert!(converted.planes[1].is_empty(), "BGRA is one plane");
    }

    #[test]
    fn codec_names_parse() {
        assert_eq!(parse_codec("HEVC"), Some(Codec::Hevc));
        assert_eq!(parse_codec("h264"), Some(Codec::H264));
        assert_eq!(parse_codec("hevc444"), Some(Codec::Hevc444));
        assert_eq!(parse_codec("av1"), None);
    }
}
