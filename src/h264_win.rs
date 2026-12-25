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
/// The most a slow stream's pictures may grow (reached at 15 frames a second), on a link with
/// room for it (`set_spare`). On one without, each waits for the whole larger picture: a film at
/// 10 frames a second over 2 Mbit/s came 0.2 s later on average, and up to 0.6 s.
const MOST_PER_PICTURE: i64 = 4;

/// How far apart frames come, in 100 ns units. The encoder gives each picture 1/60 of its
/// bitrate however few there are (real sample times hardly change that), so 10 frames a second
/// got a sixth of it. Never more than the last gap: the stream never exceeds its bitrate.
struct Pace {
    last: Option<Instant>,
    gap: i64,
    /// The largest gap that counts, in frames (1: every picture gets its 1/60).
    most: i64,
}

impl Pace {
    fn new() -> Pace {
        Pace { last: None, gap: TICKS, most: MOST_PER_PICTURE }
    }

    fn frame(&mut self, now: Instant) {
        let Some(last) = self.last.replace(now) else { return };
        let gap = (now.saturating_duration_since(last).as_nanos() / 100).min((self.most * TICKS) as u128) as i64;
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
    /// The bitrate the encoder was last given. One given before the first picture has no effect,
    /// which is left so: a new picture size starts with a large picture, and charged to the low
    /// bitrate of a slow link it leaves the next seconds of scrolling text at the worst quality
    /// (1 dB lower over 2 Mbit/s). The rate control's next change reaches the encoder.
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
        if key && self.produced {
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
        if !self.produced {
            self.asked = bps;
        }
    }
    fn set_spare(&mut self, spare: bool) {
        self.pace.most = if spare { MOST_PER_PICTURE } else { 1 };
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
        assert!((run(100, 40) - 24.0).abs() < 0.1);
        pace.most = 1;
        now += Duration::from_millis(100);
        pace.frame(now);
        assert_eq!(pace.ask(6_000_000), 6_000_000, "at once when the link has no room");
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
        e.set_spare(false);
        let full = noise(&mut e, start, 9, 10, 4);
        eprintln!("then {full:.2?} at 10 on a link without room");
        assert!(full[1..].iter().all(|s| *s < 1.5), "{full:?}");
    }

    /// Over a slow link the picture gets smaller, by a new encoder that is given the link's low
    /// bitrate before its first picture.
    #[test]
    fn a_low_bitrate_waits_for_the_change_after_the_first_picture() {
        let mut e = match H264::new(640, 360, 6_000_000) {
            Ok(e) => e,
            Err(e) => return eprintln!("skipped: {e}"),
        };
        e.set_spare(false);
        e.set_bitrate(600_000);
        let start = Instant::now();
        let got = noise(&mut e, start, 0, 15, 4);
        e.set_bitrate(690_000);
        let next = noise(&mut e, start, 4, 15, 5);
        eprintln!("6 Mbit/s encoder given 0.6 before its first picture: {got:.2?}, then 0.69: {next:.2?}");
        // (Taken before the first picture, these are 1.1 and 1.1.)
        assert!(got[1..].iter().all(|s| *s > 1.3), "{got:?}");
        assert!(next[1..].iter().all(|s| *s < 0.8), "the next change counts: {next:?}");
    }
}
