//! H.264 for Share this PC (RFB encoding 50) through Media Foundation's H.264 encoder MFT,
//! one per viewer: BGRA frames converted to NV12 (BT.709, limited range, and the stream says
//! so), one reference picture, low-latency mode, Annex B out. A forced key frame (join, reset, full request) starts a fresh encoder, whose first frame is an IDR
//! with SPS/PPS. Any failure returns None/Err and the server keeps using ZRLE.
//!
//! The encoded picture may be smaller than the screen (dynamic video resolution, vscale.rs):
//! frames are then area-averaged down to it before the NV12 conversion.
use crate::server::{Video, VideoEncode};
use std::io;
use std::sync::OnceLock;
use std::time::Instant;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};

const FPS: u64 = 60;
const TICKS: i64 = 10_000_000 / FPS as i64; // 100 ns units per frame
/// The most a slow stream's pictures may grow (reached at 15 frames a second): a larger one
/// would take a slow link so long that the rate control (rate.rs) saw congestion in it.
const MOST_PER_PICTURE: i64 = 4;

/// How far apart frames come, in 100 ns units. The encoder gives each picture 1/60 of its
/// bitrate however few there are (real sample times hardly change that), so 10 frames a second
/// got a sixth of it. Never more than the last gap: the stream never exceeds its bitrate.
thread_local!(static MOST: std::cell::Cell<f64> = const { std::cell::Cell::new(MOST_PER_PICTURE as f64) });

struct Pace {
    last: Option<Instant>,
    gap: i64,
}

impl Pace {
    fn new() -> Pace {
        Pace { last: None, gap: TICKS }
    }

    fn frame(&mut self, now: Instant) {
        let Some(last) = self.last.replace(now) else { return };
        let gap = (now.saturating_duration_since(last).as_nanos() / 100).min((MOST.get() * TICKS as f64) as u128) as i64;
        let gap = gap.max(TICKS);
        // Faster counts at once, slower bit by bit: a pause is no slow stream.
        self.gap = if gap < self.gap { gap } else { self.gap + (gap - self.gap) / 4 };
    }

    /// What to ask of the encoder for `bps`.
    fn ask(&self, bps: u32) -> u32 {
        (bps as u64 * self.gap as u64 / TICKS as u64).min(u32::MAX as u64) as u32
    }
}

struct Mft {
    t: IMFTransform,
    provides_samples: bool,
    out_size: u32,
}

pub struct H264 {
    mft: Mft,
    w: usize,
    h: usize,
    /// The frames' size (larger than w×h when scaling), and the scaled frame.
    src: (usize, usize),
    small: Vec<u32>,
    bitrate: u32,
    /// The bitrate it was made with (the rate control's ceiling).
    start_bitrate: u32,
    /// ICodecAPI refused a bitrate change once (logged once).
    dynamic_failed: bool,
    frame: i64,
    pace: Pace,
    /// The bitrate the encoder was last given.
    asked: u32,
    /// This encoder has given output: a forced key must start a fresh one (until then, its
    /// first output is an IDR anyway).
    produced: bool,
    nv12: Vec<u8>,
}

// Used by one viewer's pump thread at a time.
unsafe impl Send for H264 {}

fn startup() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE).is_ok() })
}

/// COM on this (viewer) thread, once, released when the thread ends — after its encoders,
/// which the pump drops before returning.
struct Com(bool);
impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}
thread_local!(static COM: Com = Com(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok()));

/// COM on this thread and Media Foundation started: false if Media Foundation is missing
/// (Windows N without the Media Feature Pack). The viewer's H.264 decoder shares this.
pub fn mf_ready() -> bool {
    COM.with(|_| {});
    startup()
}

/// Set one of the encoder's ICodecAPI properties (a VT_UI4).
fn codec_u32(t: &IMFTransform, what: &windows::core::GUID, n: u32) -> bool {
    use windows::core::Interface;
    use windows::Win32::System::Variant::{VARIANT, VT_UI4};
    let Ok(api) = t.cast::<ICodecAPI>() else { return false };
    unsafe {
        let mut v: VARIANT = std::mem::zeroed();
        (*v.Anonymous.Anonymous).vt = VT_UI4;
        (*v.Anonymous.Anonymous).Anonymous.ulVal = n;
        api.SetValue(what, &v).is_ok()
    }
}

/// Set the running encoder's mean bitrate (CODECAPI_AVEncCommonMeanBitRate).
fn mean_bitrate(t: &IMFTransform, bps: u32) -> bool {
    codec_u32(t, &CODECAPI_AVEncCommonMeanBitRate, bps)
}

/// The colours a media type of this encoder carries: what `convert` makes.
unsafe fn colours(t: &IMFMediaType) -> windows::core::Result<()> {
    t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
    t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
    t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
    t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)
}

fn open(w: usize, h: usize, bitrate: u32) -> windows::core::Result<Mft> {
    COM.with(|_| {});
    unsafe {
        let t: IMFTransform = CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)?;
        if let Ok(a) = t.GetAttributes() {
            let _ = a.SetUINT32(&MF_LOW_LATENCY, 1);
        }
        // One reference picture: a live screen never looks further back, and the stream then
        // tells decoders so (max_num_ref_frames), who otherwise keep a picture buffer for
        // several (a Mac's stream said 12: 113 MB in a Windows viewer at 2560x1440).
        if !codec_u32(&t, &CODECAPI_AVEncVideoMaxNumRefFrame, 1) {
            crate::log!("share: H.264 encoder keeps its own number of reference pictures");
        }
        let size = ((w as u64) << 32) | h as u64;
        let rate = (FPS << 32) | 1;
        let out = MFCreateMediaType()?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        out.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
        out.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
        out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
        colours(&out)?;
        t.SetOutputType(0, &out, 0)?;
        let inp = MFCreateMediaType()?;
        inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        inp.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
        inp.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
        inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        colours(&inp)?;
        t.SetInputType(0, &inp, 0)?;
        let info = t.GetOutputStreamInfo(0)?;
        t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        t.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        Ok(Mft {
            t,
            provides_samples: info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32) != 0,
            out_size: info.cbSize.max((w * h * 2) as u32),
        })
    }
}

impl H264 {
    #[cfg(test)]
    pub fn new(w: usize, h: usize, bitrate: u32) -> Result<H264, String> {
        H264::scaled(w, h, w, h, bitrate)
    }

    /// Frames of src_w×src_h encoded at w×h (rounded down to even, at most the frames' size).
    pub fn scaled(src_w: usize, src_h: usize, w: usize, h: usize, bitrate: u32) -> Result<H264, String> {
        let (w, h) = (w.min(src_w) & !1, h.min(src_h) & !1);
        if w < 16 || h < 16 || !startup() {
            return Err("Media Foundation unavailable".into());
        }
        let mft = open(w, h, bitrate).map_err(|e| format!("H.264 encoder: {e}"))?;
        Ok(H264 { mft, w, h, src: (src_w, src_h), small: Vec::new(), bitrate, start_bitrate: bitrate, dynamic_failed: false, frame: 0, pace: Pace::new(), asked: bitrate, produced: false, nv12: vec![0; w * h * 3 / 2] })
    }

    /// BGRA (0x00RRGGBB) to NV12, BT.709 limited range: what decoders assume of an HD stream
    /// that doesn't say (it was BT.601, and colours shifted where no tag reached them).
    fn convert(&mut self, px: &[u32], stride: usize) {
        let (w, h) = (self.w, self.h);
        let (y_plane, uv) = self.nv12.split_at_mut(w * h);
        for y in 0..h {
            let row = &px[y * stride..y * stride + w];
            for (d, p) in y_plane[y * w..y * w + w].iter_mut().zip(row) {
                let (r, g, b) = (((p >> 16) & 255) as i32, ((p >> 8) & 255) as i32, (p & 255) as i32);
                *d = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8;
            }
        }
        for y in (0..h).step_by(2) {
            for x in (0..w).step_by(2) {
                let mut s = [0i32; 3];
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let p = px[(y + dy) * stride + x + dx];
                    s[0] += ((p >> 16) & 255) as i32;
                    s[1] += ((p >> 8) & 255) as i32;
                    s[2] += (p & 255) as i32;
                }
                let (r, g, b) = (s[0] / 4, s[1] / 4, s[2] / 4);
                let o = (y / 2) * w + x;
                uv[o] = (((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128) as u8;
                uv[o + 1] = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128) as u8;
            }
        }
    }

    /// Give the running encoder its bitrate at this pace, unless it's about that already.
    fn ask(&mut self) {
        let ask = self.pace.ask(self.bitrate);
        if ask.abs_diff(self.asked) <= self.asked / 32 {
            return;
        }
        self.asked = ask;
        if !mean_bitrate(&self.mft.t, ask) && !self.dynamic_failed {
            self.dynamic_failed = true;
            crate::log!("share: H.264 encoder can't change bitrate while running");
        }
    }

    fn encode_at(&mut self, now: Instant, px: &[u32], stride: usize, key: bool) -> windows::core::Result<Vec<u8>> {
        self.pace.frame(now);
        // A bitrate set before the first picture has no effect on the encoder: make it again.
        if (key && self.produced) || (!self.produced && self.asked != self.bitrate) {
            self.mft = open(self.w, self.h, self.bitrate)?;
            (self.frame, self.produced, self.asked) = (0, false, self.bitrate);
        }
        if self.produced {
            self.ask();
        }
        let (sw, sh) = self.src;
        if (sw & !1, sh & !1) != (self.w, self.h) {
            let mut small = std::mem::take(&mut self.small);
            small.resize(self.w * self.h, 0);
            crate::vscale::downscale(px, stride, sw, sh, &mut small, self.w, self.w, self.h);
            self.convert(&small, self.w);
            self.small = small;
        } else {
            self.convert(px, stride);
        }
        unsafe {
            let buf = MFCreateMemoryBuffer(self.nv12.len() as u32)?;
            let mut p = std::ptr::null_mut();
            buf.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(self.nv12.as_ptr(), p, self.nv12.len());
            buf.Unlock()?;
            buf.SetCurrentLength(self.nv12.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(self.frame * TICKS)?;
            sample.SetSampleDuration(TICKS)?;
            self.frame += 1;
            self.mft.t.ProcessInput(0, &sample, 0)?;
            let mut out = Vec::new();
            loop {
                let given = if self.mft.provides_samples {
                    None
                } else {
                    let s = MFCreateSample()?;
                    s.AddBuffer(&MFCreateMemoryBuffer(self.mft.out_size)?)?;
                    Some(s)
                };
                let mut db = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: std::mem::ManuallyDrop::new(given), dwStatus: 0, pEvents: std::mem::ManuallyDrop::new(None) }];
                let mut status = 0u32;
                let r = self.mft.t.ProcessOutput(0, &mut db, &mut status);
                let sample = std::mem::ManuallyDrop::take(&mut db[0].pSample);
                drop(std::mem::ManuallyDrop::take(&mut db[0].pEvents));
                match r {
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => return Err(e),
                    Ok(()) => {}
                }
                if let Some(s) = sample {
                    let b = s.ConvertToContiguousBuffer()?;
                    let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                    b.Lock(&mut p, None, Some(&mut len))?;
                    out.extend_from_slice(std::slice::from_raw_parts(p, len as usize));
                    b.Unlock()?;
                }
            }
            // An IDR without parameter sets in-band: take them from the output type
            // (MF_MT_MPEG_SEQUENCE_HEADER), so a decoder can start here.
            let nal = |t: u8| nal_types(&out).any(|kind| kind == t);
            if nal(5) && !nal(7) {
                if let Ok(mt) = self.mft.t.GetOutputCurrentType(0) {
                    if let Ok(n) = mt.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                        let mut seq = vec![0u8; n as usize];
                        if mt.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut seq, None).is_ok() {
                            out.splice(0..0, seq);
                        }
                    }
                }
            }
            self.produced |= !out.is_empty();
            Ok(out)
        }
    }
}

/// Both Annex B start codes end in 00 00 01.
fn nal_types(bytes: &[u8]) -> impl Iterator<Item = u8> + '_ {
    bytes.windows(4).filter(|w| w[..3] == [0, 0, 1]).map(|w| w[3] & 31)
}

impl VideoEncode for H264 {
    fn size(&self) -> (usize, usize) {
        (self.w, self.h)
    }
    fn source(&self) -> (usize, usize) {
        self.src
    }
    fn bitrate(&self) -> u32 {
        self.start_bitrate
    }
    /// From the next frame, through ICodecAPI on the running encoder when it allows that; else
    /// the next encoder (made at the next forced key frame) starts at it.
    fn set_bitrate(&mut self, bps: u32) {
        self.bitrate = bps;
    }
    fn encode(&mut self, px: &[u32], stride: usize, key: bool) -> io::Result<Vec<u8>> {
        self.encode_at(Instant::now(), px, stride, key).map_err(io::Error::other)
    }
}

/// An encoder for a w×h screen encoded at vw×vh, starting at the screen's bitrate, or None
/// (no Media Foundation H.264 encoder here).
pub fn video(w: usize, h: usize, vw: usize, vh: usize) -> Option<Video> {
    let bitrate = crate::server::video_bitrate(w, h);
    match H264::scaled(w, h, vw, vh, bitrate) {
        Ok(e) => Some(Box::new(e)),
        Err(e) => {
            crate::log!("share: no H.264 encoder ({e}); viewers get ZRLE");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// The SEI and IDR can use shorter prefixes than the parameter sets.
    #[test]
    fn annex_b_mixed_prefixes() {
        let headers = [0x09, 0x67, 0x68, 0x06, 0x65];
        for all_four in [false, true] {
            let mut stream = Vec::new();
            for (i, &header) in headers.iter().enumerate() {
                if i < 3 || all_four {
                    stream.push(0);
                }
                stream.extend_from_slice(&[0, 0, 1, header, 0x88, 0x80]);
            }
            let types: Vec<u8> = nal_types(&stream).collect();
            assert_eq!(types, [9, 7, 8, 6, 5], "all_four={all_four}");
        }
    }

    /// Where Media Foundation's encoder exists (a desktop Windows; not every CI image), its
    /// first frame is an IDR with SPS/PPS and a nearly unchanged frame is small.
    #[test]
    fn encodes_annex_b() {
        let mut e = match H264::new(640, 360, 4_000_000) {
            Ok(e) => e,
            Err(why) => return eprintln!("skipped: no Media Foundation H.264 encoder here ({why})"),
        };
        let mut px: Vec<u32> = (0..640 * 360).map(|i| (i as u32).wrapping_mul(2654435761) & 0xff_ffff).collect();
        let first = e.encode(&px, 640, true).unwrap();
        let types: Vec<u8> = nal_types(&first).collect();
        assert!(types.contains(&7) && types.contains(&8) && types.contains(&5), "{types:?}");
        // One reference picture; BT.709 when the stream says (any decoder assumes it otherwise).
        let sps = crate::yuv::sps::parse(&first).unwrap();
        eprintln!("SPS: refs {} max_dec_frame_buffering {:?} matrix {:?} full {}", sps.refs, sps.max_dec_frame_buffering, sps.matrix, sps.full_range);
        assert_eq!(sps.refs, 1);
        assert!(sps.matrix.is_none_or(|m| m == 1) && !sps.full_range);
        px[1000] ^= 0xffffff;
        let next = e.encode(&px, 640, false).unwrap();
        assert!(next.len() < first.len(), "{} vs {}", next.len(), first.len());
        // The rate control's bitrate changes reach the running encoder.
        e.set_bitrate(1_000_000);
        px[2000] ^= 0xffffff;
        e.encode(&px, 640, false).unwrap();
        assert!(!e.dynamic_failed && e.asked < 4_000_000, "CODECAPI_AVEncCommonMeanBitRate refused");
        // Scaled: 640x360 frames as a 426x240 picture.
        let mut s = H264::scaled(640, 360, 426, 240, 1_000_000).unwrap();
        assert_eq!(s.size(), (426, 240));
        assert!(!s.encode(&px, 640, true).unwrap().is_empty() || !s.encode(&px, 640, false).unwrap().is_empty());
    }

    /// Mbit/s in each second of noise at `fps`, after a flat first picture (a large first one
    /// is paid back over the next seconds).
    fn noise(e: &mut H264, start: Instant, from: u64, fps: u64, secs: u64) -> Vec<f64> {
        let (w, h) = e.src;
        let mut seed = 7u32;
        let mut sizes = Vec::new();
        for i in 0..fps * secs {
            let flat = from == 0 && i == 0;
            let px: Vec<u32> = (0..w * h)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    if flat { 0x808080 } else { seed >> 8 }
                })
                .collect();
            let now = start + Duration::from_secs(from) + Duration::from_micros(1_000_000 * i / fps);
            sizes.push(e.encode_at(now, &px, w, flat).unwrap().len());
        }
        sizes.chunks(fps as usize).map(|c| c.iter().sum::<usize>() as f64 * 8.0 / 1e6).collect()
    }

    #[test]
    fn pictures_grow_with_the_time_between_them() {
        let mut now = Instant::now();
        let mut pace = Pace::new();
        let mut run = |ms: u64, n: usize| {
            for _ in 0..n {
                now += Duration::from_millis(ms);
                pace.frame(now);
            }
            pace.ask(6_000_000) as f64 / 1e6
        };
        assert_eq!(run(10, 20), 6.0, "never less than asked");
        assert!((run(33, 30) - 12.0).abs() < 0.3, "30 a second: twice as much each");
        assert!((run(1000, 40) - 24.0).abs() < 0.1, "at most four times");
        assert_eq!(run(16, 1), 6.0, "at once when it speeds up");
        assert!(run(5000, 1) < 11.0, "one pause isn't a slow stream");
    }

    #[test]
    fn a_slow_stream_gets_its_bitrate() {
        let mut e = match H264::new(640, 360, 6_000_000) {
            Ok(e) => e,
            Err(e) => return eprintln!("skipped: {e}"),
        };
        let start = Instant::now();
        let slow = noise(&mut e, start, 0, 10, 6);
        let fast = noise(&mut e, start, 6, 60, 3);
        eprintln!("6 Mbit/s asked: {slow:.2?} at 10 frames a second, then {fast:.2?} at 60");
        assert!(slow[3..].iter().all(|s| (3.0..6.6).contains(s)), "{slow:?}");
        assert!(fast.iter().all(|s| (4.5..7.5).contains(s)), "{fast:?}");
    }

    #[test]
    fn a_bitrate_set_before_the_first_picture_counts() {
        let mut e = match H264::new(640, 360, 6_000_000) {
            Ok(e) => e,
            Err(e) => return eprintln!("skipped: {e}"),
        };
        e.set_bitrate(3_000_000);
        let got = noise(&mut e, Instant::now(), 0, 60, 4);
        eprintln!("3 Mbit/s asked before the first picture: {got:.2?}");
        assert!(got[2..].iter().all(|s| *s < 3.6), "{got:?}");
    }

    /// 1920x1080 pictures of a page scrolling 600 pixels a second or a film, at time `t`.
    struct Source { page: Option<Vec<u32>>, film: Option<std::fs::File>, bytes: Vec<u8> }
    impl Source {
        fn at(&mut self, t: f64, px: &mut [u32]) {
            use std::io::{Read, Seek, SeekFrom};
            if let Some(page) = &self.page {
                let rows = page.len() / W;
                let top = (t * 600.0) as usize % (rows - H);
                px.copy_from_slice(&page[top * W..(top + H) * W]);
            } else {
                let f = self.film.as_mut().unwrap();
                f.seek(SeekFrom::Start(((t * 30.0) as u64 % 299) * (W * H * 4) as u64)).unwrap();
                f.read_exact(&mut self.bytes).unwrap();
                for (p, b) in px.iter_mut().zip(self.bytes.chunks_exact(4)) { *p = u32::from_le_bytes([b[0], b[1], b[2], 0]); }
            }
        }
    }
    const QUEUE: usize = 512 << 10;
    const W: usize = 1920;
    const H: usize = 1080;

    fn psnr(px: &[u32], pic: &[u8], w: usize, h: usize) -> f64 {
        let mut sum = 0u64;
        let xs: Vec<(usize, usize, i32)> = (0..W).map(|x| { let f = ((x as f64 + 0.5) * w as f64 / W as f64 - 0.5).max(0.0); let i = f as usize; (i, (i + 1).min(w - 1), (f.fract() * 256.0) as i32) }).collect();
        for y in 0..H {
            let f = ((y as f64 + 0.5) * h as f64 / H as f64 - 0.5).max(0.0);
            let (y0, fy) = (f as usize, (f.fract() * 256.0) as i32);
            let (a, b) = (&pic[y0 * w..], &pic[(y0 + 1).min(h - 1) * w..]);
            for x in 0..W {
                let p = px[y * W + x];
                let (r, g, bl) = ((p >> 16 & 255) as i32, (p >> 8 & 255) as i32, (p & 255) as i32);
                let want = (47 * r + 157 * g + 16 * bl + 128 >> 8) + 16;
                let (i, j, fx) = xs[x];
                let top = a[i] as i32 * (256 - fx) + a[j] as i32 * fx;
                let low = b[i] as i32 * (256 - fx) + b[j] as i32 * fx;
                let got = (top * (256 - fy) + low * fy + 32768) >> 16;
                sum += ((got - want) * (got - want)) as u64;
            }
        }
        10.0 * (219.0f64 * 219.0 / (sum as f64 / (W * H) as f64).max(0.01)).log10()
    }

    /// One viewer over a link of `mbps`, in simulated time: the pump's window (demand.rs), send
    /// queue, rate control (rate.rs) and picture size (vscale.rs), a real encoder and decoder.
    fn view(name: &str, src: &mut Source, fps: u64, mbps: f64, most: &str) {
        MOST.set(if most == "1" { 1.0 } else { 4.0 });
        let zero = Instant::now();
        let at = |t: f64| zero + Duration::from_secs_f64(t);
        let max = crate::server::video_bitrate(W, H);
        let mut rate = crate::rate::Rate::new(max, zero);
        let mut scaler = crate::vscale::Scaler::new(zero);
        let mut enc: Option<H264> = None;
        let mut dec = crate::h264dec_win::Decoder::new(W, H, false).unwrap();
        // fps 0: a second at 10 and a second at 60 in turn.
        let mut times = vec![0.0f64];
        while *times.last().unwrap() < 21.0 {
            let t = times.last().unwrap();
            let f = if fps > 0 { fps as f64 } else if (t + 1e-6) as u64 % 2 == 0 { 10.0 } else { 60.0 };
            times.push(t + 1.0 / f);
        }
        let mut px = vec![0u32; W * H];
        let (mut next, mut changed, mut busy) = (0usize, None::<f64>, 0.0f64);
        let mut flight: std::collections::VecDeque<(f64, f64, f64, usize)> = Default::default(); // sent, left, acked, bytes
        let (mut lat, mut q, mut bits, mut sizes, mut resizes, mut low) = (Vec::new(), Vec::new(), 0usize, Vec::new(), 0, f64::MAX);
        let mut t = 0.0;
        while t < 21.0 {
            while next < times.len() && times[next] <= t { changed = Some(times[next]); next += 1; }
            while flight.front().is_some_and(|f| f.2 <= t) { let f = flight.pop_front().unwrap(); rate.ack(Duration::from_secs_f64(f.2 - f.0)); }
            let queued: usize = flight.iter().filter(|f| f.1 > t).map(|f| f.3).sum();
            let out_room = queued < QUEUE;
            if !out_room { rate.held(); }
            if let (Some(b), Some(e)) = (rate.tick(at(t)), enc.as_mut()) { e.set_bitrate(b); }
            let n = flight.len();
            let bytes: usize = flight.iter().map(|f| f.3).sum();
            let room = out_room && (n == 0 || (bytes < 1 << 20 && (n < 4 || (n < 16 && t - flight[0].0 < 0.150))));
            if room && changed.is_some() {
                let c = changed.take().unwrap();
                src.at(c, &mut px);
                let size = scaler.size(W, H, rate.bitrate(), max, at(t));
                let mut reset = false;
                if enc.as_ref().map(|e| (e.w, e.h)) != Some(size) {
                    resizes += enc.is_some() as i32;
                    let mut e = H264::scaled(W, H, size.0, size.1, max).unwrap();
                    e.set_bitrate(rate.bitrate());
                    (enc, reset) = (Some(e), true);
                }
                let data = enc.as_mut().unwrap().encode_at(at(t), &px, W, reset).unwrap();
                busy = busy.max(t) + data.len() as f64 * 8.0 / (mbps * 1e6);
                let shown = busy + 0.015;
                flight.push_back((t, busy, shown + 0.015, data.len()));
                let mut p = 0.0;
                dec.decode(&data, reset, |n, _| {
                    let mut y = Vec::with_capacity(n.w * n.h);
                    for r in 0..n.h { y.extend_from_slice(&n.y[r * n.stride..r * n.stride + n.w]); }
                    p = psnr(&px, &y, n.w, n.h);
                }).unwrap();
                // (The first 3 s, while the rate control finds the link, count apart.)
                if t >= 3.0 { lat.push((shown - c) * 1000.0); q.push(p); bits += data.len() * 8; sizes.push(data.len()); low = low.min(rate.bitrate() as f64 / 1e6); }
            }
            t += 0.004;
            let share = rate.bitrate() as f64 / max as f64;
            MOST.set(match most { "half" => 1.0 + 3.0 * (2.0 * share - 1.0).clamp(0.0, 1.0), "full" => if share > 0.99 { 4.0 } else { 1.0 }, "line" => 1.0 + 3.0 * share, n => n.parse().unwrap() });
        }
        let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
        let pick = |v: &mut Vec<f64>, p: f64| { v.sort_by(f64::total_cmp); v[((v.len() - 1) as f64 * p) as usize] };
        let (ml, mq, n) = (mean(&lat), mean(&q), lat.len());
        eprintln!("SIM {name} fps={fps} link={mbps} most={most} psnr {mq:.2} p5 {:.2} | ms mean {ml:.0} p95 {:.0} max {:.0} | shown/s {:.1} Mbit/s {:.2} biggest {} kB asked>= {low:.2} resizes {resizes} at {:?}",
            pick(&mut q, 0.05), pick(&mut lat, 0.95), pick(&mut lat, 1.0), n as f64 / 18.0, bits as f64 / 18e6, sizes.iter().max().unwrap() / 1000, enc.map(|e| (e.w, e.h)).unwrap());
    }

    #[test]
    fn measure_views() {
        let (Ok(page), Ok(film)) = (std::env::var("SIM_PAGE"), std::env::var("SIM_FILM")) else { return };
        let page: Vec<u32> = std::fs::read(page).unwrap().chunks_exact(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], 0])).collect();
        let mut jobs = Vec::new();
        for name in ["text", "film"] { for fps in [10, 15, 30, 0] { for link in [50.0, 6.0, 4.0, 2.0, 1.0] { for most in ["1", "4", "half", "full", "line"] {
            jobs.push((name, fps, link, most));
        }}}}
        let jobs = std::sync::Mutex::new(jobs.into_iter());
        std::thread::scope(|s| for _ in 0..4 { s.spawn(|| loop {
            let Some((name, fps, link, most)) = jobs.lock().unwrap().next() else { return };
            let mut src = if name == "text" { Source { page: Some(page.clone()), film: None, bytes: vec![] } } else { Source { page: None, film: Some(std::fs::File::open(&film).unwrap()), bytes: vec![0; W * H * 4] } };
            view(name, &mut src, fps, link, most);
        }); });
    }
}
