//! Region video against whole-screen video over an emulated link: a synthetic screen, the real
//! pump and encoder, a TCP-like link in user space and a viewer that acknowledges like a real
//! one. What arrived is decoded afterwards (ffmpeg), so decoding costs the run nothing.
//! One run a process, set by ITDA_L_* (see `run`):
//! ITDA_L_MODE=region cargo test --release link_run -- --ignored --nocapture

use super::*;
use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType};
use objc2_core_video::*;
use std::ptr::{null_mut, NonNull};

const FPS: u64 = 30;
/// The blocks a picture's number is drawn with, and how many.
const BLOCK: usize = 32;
const BITS: usize = 12;

unsafe extern "C" {
    fn getrusage(who: i32, r: *mut [i64; 18]) -> i32;
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut [u64; 64]) -> i32;
    fn setsockopt(fd: i32, level: i32, name: i32, value: *const i32, len: u32) -> i32;
}

/// CPU seconds of this process so far.
fn cpu() -> f64 {
    let mut r = [0i64; 18];
    assert_eq!(unsafe { getrusage(0, &mut r) }, 0);
    let t = |i: usize| r[i] as f64 + (r[i + 1] as i32) as f64 / 1e6;
    t(0) + t(2)
}

/// This process's memory footprint, MB.
fn footprint() -> u64 {
    let mut b = [0u64; 64];
    assert_eq!(unsafe { proc_pid_rusage(std::process::id() as i32, 2, &mut b) }, 0);
    b[9] >> 20
}

/// CPU seconds of the system's encoder processes (other programs' encoding included).
fn encoder_cpu() -> f64 {
    let out = std::process::Command::new("/bin/ps").args(["-axo", "time=,comm="]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).lines().filter(|l| l.contains("VTEncoderXPC")).filter_map(|l| {
        let t = l.trim().split(' ').next()?;
        Some(t.split(':').fold(0.0, |s, p| s * 60.0 + p.parse::<f64>().unwrap_or(0.0)))
    }).sum()
}

#[derive(Clone, Copy)]
struct Scene {
    w: usize,
    h: usize,
    /// The moving window: x, y, w, h.
    win: [usize; 4],
    noisy: bool,
}

/// Grey level of the window's pixel (x, y) in picture `id`: moving waves with some grain, and
/// the picture's number in the top left corner. `noisy`: grain that is new in every picture, so
/// that the encoder needs all of its bitrate.
fn window(id: usize, x: usize, y: usize, noisy: bool) -> u32 {
    if y < BLOCK && x < BLOCK * BITS {
        return if id >> (x / BLOCK) & 1 == 1 { 235 } else { 20 };
    }
    let wave = |v: usize| { let v = (v % 256) as i32; if v < 128 { v } else { 255 - v } };
    let grain = ((x / 2 * 73856093) ^ ((y + id * 2) / 2 * 19349663)) >> 5 & 15;
    if noisy {
        let mut n = ((x / 2) as u32).wrapping_mul(73856093) ^ ((y / 2) as u32).wrapping_mul(19349663) ^ (id as u32).wrapping_mul(83492791);
        n = (n ^ n >> 13).wrapping_mul(1274126177);
        return (30 + wave(x + id * 5) / 2 + wave(y * 2 + x / 2 + id * 3) / 2) as u32 + (n >> 16 & 63);
    }
    (40 + wave(x + id * 5) / 2 + wave(y * 2 + x / 2 + id * 3) / 2 + grain as i32) as u32
}

/// A page of text-like marks: tall enough to scroll through.
fn page(w: usize, rows: usize) -> Vec<u32> {
    (0..w * rows).map(|i| {
        let (x, y) = (i % w, i / w);
        if y % 20 < 12 && (x / 3 * 7 + y / 4 * 5 + y / 20 * 11) % 5 < 2 { 0x202020 } else { 0xf8f8f8 }
    }).collect()
}

struct Surface {
    pb: CFRetained<CVPixelBuffer>,
    /// The page's scroll position drawn into it, and the caret.
    has: Option<(usize, bool)>,
}

impl Surface {
    fn new(w: usize, h: usize) -> Surface {
        let mut pb: *mut CVPixelBuffer = null_mut();
        let attrs = unsafe { CFDictionary::<CFString, CFType>::from_slices(&[kCVPixelBufferIOSurfacePropertiesKey], &[CFDictionary::<CFString, CFType>::empty().as_ref()]) };
        assert_eq!(unsafe { CVPixelBufferCreate(None, w, h, kCVPixelFormatType_32BGRA, Some(attrs.as_opaque()), NonNull::from(&mut pb)) }, 0);
        Surface { pb: unsafe { CFRetained::from_raw(NonNull::new(pb).unwrap()) }, has: None }
    }

    fn draw(&mut self, s: &Scene, page: &[u32], scroll: usize, caret: bool, id: usize) {
        unsafe {
            CVPixelBufferLockBaseAddress(&self.pb, CVPixelBufferLockFlags(0));
            let base = CVPixelBufferGetBaseAddress(&self.pb) as *mut u32;
            let stride = CVPixelBufferGetBytesPerRow(&self.pb) / 4;
            let row = |y: usize| std::slice::from_raw_parts_mut(base.add(y * stride), s.w);
            if self.has != Some((scroll, caret)) {
                (0..s.h).for_each(|y| row(y).copy_from_slice(&page[(y + scroll) * s.w..][..s.w]));
                if caret {
                    (s.h - 60..s.h - 40).for_each(|y| row(y)[100..102].fill(0));
                }
                self.has = Some((scroll, caret));
            }
            let [x, y, w, h] = s.win;
            for r in 0..h {
                for (c, p) in row(y + r)[x..x + w].iter_mut().enumerate() {
                    *p = window(id, c, r, s.noisy) * 0x010101;
                }
            }
            CVPixelBufferUnlockBaseAddress(&self.pb, CVPixelBufferLockFlags(0));
        }
    }

    fn pixels(&self, s: &Scene) -> Vec<u32> {
        unsafe {
            CVPixelBufferLockBaseAddress(&self.pb, CVPixelBufferLockFlags::ReadOnly);
            let base = CVPixelBufferGetBaseAddress(&self.pb) as *const u32;
            let stride = CVPixelBufferGetBytesPerRow(&self.pb) / 4;
            let v = (0..s.h).flat_map(|y| std::slice::from_raw_parts(base.add(y * stride), s.w).iter().map(|p| p & 0xffffff)).collect();
            CVPixelBufferUnlockBaseAddress(&self.pb, CVPixelBufferLockFlags::ReadOnly);
            v
        }
    }
}

/// A link: `mbit` (or `narrow` between the two times), `rtt`, and packets lost at `loss`.
#[derive(Clone, Copy)]
struct Link {
    mbit: f64,
    narrow: Option<(f64, f64, f64)>,
    rtt: Duration,
    loss: f64,
}

/// Carries what the server writes to the viewer as a TCP connection over `link` would: paced
/// by the bottleneck and a congestion window that a loss cuts to 0.7, everything after a lost
/// packet held back for a round trip, at most 100 ms queued before the sender must wait.
fn carry(mut from: TcpStream, to: Sender<(Instant, Vec<u8>)>, link: Link, start: Instant, mut seed: u64) {
    const MSS: f64 = 1460.0;
    let rtt = link.rtt.as_secs_f64();
    let (mut cwnd, mut starting) = (10.0 * MSS, true);
    let (mut free, mut hold) = (Instant::now(), Instant::now());
    let mut buf = [0; MSS as usize];
    while let Ok(n @ 1..) = from.read(&mut buf) {
        while free.saturating_duration_since(Instant::now()) > Duration::from_millis(100) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let now = Instant::now();
        let at = now.duration_since(start).as_secs_f64();
        let mbit = link.narrow.filter(|n| (n.0..n.1).contains(&at)).map_or(link.mbit, |n| n.2);
        let rate = (mbit * 1e6 / 8.0).min(cwnd / rtt);
        free = free.max(now) + Duration::from_secs_f64(n as f64 / rate);
        cwnd = (cwnd + if starting { n as f64 } else { MSS * n as f64 / cwnd }).min(link.mbit * 1e6 / 8.0 * rtt * 2.0 + 65536.0);
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        if ((seed >> 33) as f64 / (1u64 << 31) as f64) < link.loss {
            (cwnd, starting) = ((cwnd * 0.7).max(2.0 * MSS), false);
            hold = hold.max(free + link.rtt / 2 + link.rtt);
        }
        if to.send(((free + link.rtt / 2).max(hold), buf[..n].to_vec())).is_err() {
            return;
        }
    }
}

/// The viewer's end: bytes become readable when they arrive.
struct Arriving {
    rx: Receiver<(Instant, Vec<u8>)>,
    have: Vec<u8>,
    at: usize,
}

impl Read for Arriving {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        if self.at == self.have.len() {
            let Ok((when, data)) = self.rx.recv() else { return Ok(0) };
            std::thread::sleep(when.saturating_duration_since(Instant::now()));
            (self.have, self.at) = (data, 0);
        }
        let n = b.len().min(self.have.len() - self.at);
        b[..n].copy_from_slice(&self.have[self.at..][..n]);
        self.at += n;
        Ok(n)
    }
}

/// An update as it arrived: when, and its rectangles (each a whole message).
type Arrived = (f64, Vec<Vec<u8>>);

/// Read server messages, acknowledging each fence half a round trip later. Keeps the updates
/// if `keep`; else only counts them.
fn view(mut r: Arriving, tx: Sender<Msg>, rtt: Duration, size: (usize, usize), start: Instant, keep: bool) -> (Vec<Arrived>, usize, usize) {
    let (later, due) = channel::<(Instant, Msg)>();
    std::thread::spawn(move || for (at, m) in due {
        std::thread::sleep(at.saturating_duration_since(Instant::now()));
        let _ = tx.send(m);
    });
    let (mut got, mut updates, mut bytes) = (Vec::new(), 0, 0);
    let mut kind = [0];
    while r.read_exact(&mut kind).is_ok() {
        let mut take = |n: usize| { let mut b = vec![0; n]; r.read_exact(&mut b).ok().map(|_| b) };
        let reply = |m: Msg| { let _ = later.send((Instant::now() + rtt / 2, m)); };
        match kind[0] {
            0 => {
                let Some(h) = take(3) else { break };
                let mut rects = Vec::new();
                for _ in 0..u16::from_be_bytes([h[1], h[2]]) {
                    let Some(mut m) = take(16) else { return (got, updates, bytes) };
                    let enc = i32::from_be_bytes(m[8..12].try_into().unwrap());
                    assert!(enc == ENC_H264 || enc == ENC_ZRLE, "{enc}");
                    let len = u32::from_be_bytes(m[12..16].try_into().unwrap()) as usize + if enc == ENC_H264 { 4 } else { 0 };
                    let Some(body) = take(len) else { return (got, updates, bytes) };
                    bytes += 16 + len;
                    m.extend(body);
                    rects.push(m);
                }
                updates += 1;
                if keep {
                    got.push((start.elapsed().as_secs_f64(), rects));
                }
            }
            demand::MSG_CONTINUOUS => reply(Msg::Ext(demand::Ext::Continuous { on: true, x: 0, y: 0, w: size.0 as u16, h: size.1 as u16 })),
            demand::MSG_FENCE => {
                let Some(h) = take(8) else { break };
                let Some(payload) = take(h[7] as usize) else { break };
                reply(Msg::Ext(demand::Ext::Fence { flags: 0, payload }));
            }
            k => panic!("message {k}"),
        }
    }
    (got, updates, bytes)
}

/// An H.264 stream being decoded: one picture out per rectangle in.
struct Decoding {
    out: std::process::ChildStdout,
    child: std::process::Child,
    size: (usize, usize),
}

impl Decoding {
    fn new(data: Vec<u8>) -> Decoding {
        let size = crate::h264_mac::tests::sps_size(&data).expect("a stream starts with its parameter sets");
        let mut child = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "h264", "-i", "-", "-fps_mode", "passthrough", "-vf", "scale=out_range=full,format=gray", "-f", "rawvideo", "-"])
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().expect("ffmpeg");
        let mut stdin = child.stdin.take().unwrap();
        std::thread::spawn(move || stdin.write_all(&data));
        Decoding { out: child.stdout.take().unwrap(), child, size }
    }

    fn next(&mut self) -> Vec<u8> {
        let mut v = vec![0; self.size.0 * self.size.1];
        self.out.read_exact(&mut v).expect("a picture per rectangle");
        v
    }
}

impl Drop for Decoding {
    fn drop(&mut self) {
        let _ = (self.child.kill(), self.child.wait());
    }
}

fn percentile(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    v.get(((v.len().max(1) - 1) as f64 * p).round() as usize).copied().unwrap_or(f64::NAN)
}

/// What the viewer saw, from what arrived: `sent` is when each picture was shown here, motion
/// lasts from `from` to `to`, `last` is the final picture.
fn judge(got: &[Arrived], s: &Scene, sent: &[f64], from: f64, to: f64, back: Option<f64>, last: &[u32]) -> String {
    let [wx, wy, ww, wh] = s.win;
    let at = |m: &[u8], i: usize| u16::from_be_bytes([m[i], m[i + 1]]) as usize;
    let video = |m: &[u8]| i32::from_be_bytes(m[8..12].try_into().unwrap()) == ENC_H264;
    // Each stream (from a rectangle that resets the decoder to the next) in one piece.
    let mut streams: Vec<Vec<u8>> = Vec::new();
    for m in got.iter().flat_map(|g| &g.1).filter(|m| video(m)) {
        if m[19] & 1 != 0 {
            streams.push(Vec::new());
        }
        streams.last_mut().expect("starts with a reset").extend_from_slice(&m[20..]);
    }
    let boxes = streams.len();
    let mut streams = streams.into_iter();
    let mut decoder = None;
    let mut z = flate2::Decompress::new(true);
    let mut shown: Vec<Option<u32>> = vec![None; s.w * s.h];
    const T: usize = 64;
    let (cols, rows) = (s.w.div_ceil(T), s.h.div_ceil(T));
    let mut exact = vec![false; cols * rows];
    let text: Vec<usize> = (0..cols * rows).filter(|t| {
        let (x, y) = (t % cols * T, t / cols * T);
        x + T <= wx || wx + ww <= x || y + T <= wy || wy + wh <= y
    }).collect();
    let (mut ids, mut mse, mut sharp, mut whole_exact) = (Vec::<(f64, usize)>::new(), Vec::new(), 0.0, None);
    let (mut before, mut share) = (from, 0.0);
    for (n, (when, rects)) in got.iter().enumerate() {
        let until = when.clamp(from, to);
        sharp += share * (until - before);
        before = until;
        let mut id = None;
        for m in rects {
            let (x, y, w, h) = (at(m, 0), at(m, 2), at(m, 4), at(m, 6));
            let tiles = (y / T..(y + h).div_ceil(T)).flat_map(|r| (x / T..(x + w).div_ceil(T)).map(move |c| r * cols + c));
            tiles.for_each(|t| exact[t] = !video(m));
            if video(m) {
                if m[19] & 1 != 0 {
                    decoder = streams.next().map(Decoding::new);
                }
                let d = decoder.as_mut().unwrap();
                let (pw, ph) = d.size;
                let px = d.next();
                (y..y + h).for_each(|r| shown[r * s.w + x..][..w].fill(None));
                if x <= wx && y <= wy && x + w >= wx + ww && y + h >= wy + wh {
                    let near = |sx: f64, sy: f64| {
                        let (fx, fy) = (((sx - x as f64 + 0.5) * pw as f64 / w as f64 - 0.5).clamp(0.0, (pw - 1) as f64), ((sy - y as f64 + 0.5) * ph as f64 / h as f64 - 0.5).clamp(0.0, (ph - 1) as f64));
                        let (ix, iy) = (fx as usize, fy as usize);
                        let (jx, jy) = ((ix + 1).min(pw - 1), (iy + 1).min(ph - 1));
                        let (ax, ay) = (fx.fract(), fy.fract());
                        let p = |x: usize, y: usize| px[y * pw + x] as f64;
                        (p(ix, iy) * (1.0 - ax) + p(jx, iy) * ax) * (1.0 - ay) + (p(ix, jy) * (1.0 - ax) + p(jx, jy) * ax) * ay
                    };
                    let i = (0..BITS).fold(0, |i, b| i | usize::from(near((wx + b * BLOCK + BLOCK / 2) as f64, (wy + BLOCK / 2) as f64) > 128.0) << b);
                    id = Some(i);
                    if n % 5 == 0 && (from..to).contains(when) {
                        let e: f64 = (BLOCK..wh).step_by(3).flat_map(|r| (0..ww).step_by(3).map(move |c| (c, r))).map(|(c, r)| (near((wx + c) as f64, (wy + r) as f64) - window(i, c, r, s.noisy) as f64).powi(2)).sum();
                        mse.push(e / ((wh - BLOCK).div_ceil(3) * ww.div_ceil(3)) as f64);
                    }
                }
            } else {
                let (.., px) = crate::enc::tests::decode(m, &mut z, 3, &mut [false; 256]);
                for (i, p) in px.iter().enumerate() {
                    shown[(y + i / w) * s.w + x + i % w] = Some(u32::from_le_bytes([p[0], p[1], p[2], 0]));
                }
            }
        }
        if let Some(i) = id.or_else(|| {
            // Shown losslessly: the number's own pixels.
            (0..BITS).try_fold(0, |i, b| shown[(wy + BLOCK / 2) * s.w + wx + b * BLOCK + BLOCK / 2].map(|p| i | usize::from(p & 255 > 128) << b))
        }) {
            assert!(i < sent.len(), "picture {i} was never shown ({} were)", sent.len());
            if ids.last().is_none_or(|l| l.1 != i) {
                ids.push((*when, i));
            }
        }
        share = text.iter().filter(|&&t| exact[t]).count() as f64 / text.len() as f64;
        if whole_exact.is_none() && *when >= to && exact.iter().all(|&e| e) && shown.iter().zip(last).all(|(s, p)| *s == Some(*p)) {
            whole_exact = Some(when - to);
        }
    }
    sharp += share * (to - before);
    let mut late: Vec<f64> = ids.iter().filter(|(t, _)| (from..to + 5.0).contains(t)).map(|&(t, i)| (t - sent[i]) * 1000.0).collect();
    let seen: Vec<f64> = ids.iter().map(|i| i.0).filter(|t| (from..to).contains(t)).collect();
    let mut edges = vec![from];
    edges.extend(&seen);
    edges.push(to);
    let gaps: Vec<f64> = edges.windows(2).map(|w| w[1] - w[0]).collect();
    let frozen: f64 = gaps.iter().filter(|&&g| g > 0.15).sum();
    let moved = sent.iter().filter(|t| (from..to).contains(*t)).count();
    let distinct = ids.iter().filter(|(_, i)| (from..to).contains(&sent[*i])).map(|i| i.1).collect::<std::collections::HashSet<_>>().len();
    // After the link got its width back: when pictures come as promptly as before for a second.
    let recovered = back.map(|b| {
        let narrowed = b - 3.0;
        let mut quiet: Vec<f64> = ids.iter().filter(|(t, _)| (from..narrowed).contains(t)).map(|&(t, i)| t - sent[i]).collect();
        let good = percentile(&mut quiet, 0.5) + 0.05;
// (A second without a late picture: one lost packet much later isn't the link's narrowing.)
        let late: Vec<f64> = ids.iter().filter(|&&(t, i)| t >= b && t < to && t - sent[i] > good).map(|&(t, _)| t - b).collect();
        let mut at = 0.0;
        late.iter().for_each(|&t| if t - at < 1.0 { at = t });
        at
    });
    let video_bytes: usize = got.iter().filter(|g| (from..to).contains(&g.0)).flat_map(|g| &g.1).filter(|m| video(m)).map(|m| m.len()).sum();
    let all_bytes: usize = got.iter().filter(|g| (from..to).contains(&g.0)).flat_map(|g| &g.1).map(|m| m.len()).sum();
    let db = 10.0 * (65025.0 / (mse.iter().sum::<f64>() / mse.len() as f64)).log10();
    format!("fps={:.1} frozen={:.1} maxgap={:.0} p50={:.0} p95={:.0} skipped={} of={moved} exact_after={:.2} back={:.2} text={:.1} psnr={db:.1} mbit={:.2} video_mbit={:.2} streams={boxes}",
        seen.len() as f64 / (to - from), frozen / (to - from) * 100.0, gaps.iter().copied().fold(0.0, f64::max) * 1000.0,
        percentile(&mut late, 0.5), percentile(&mut late, 0.95), moved - distinct, whole_exact.unwrap_or(f64::INFINITY), recovered.unwrap_or(f64::NAN),
        sharp / (to - from) * 100.0, all_bytes as f64 * 8e-6 / (to - from), video_bytes as f64 * 8e-6 / (to - from))
}

/// ITDA_L_MODE=whole|region|none (none: the screen is drawn, nobody watches), ITDA_L_SIZE=1080|2160,
/// ITDA_L_SCENE=window|mixed|scroll|caret, ITDA_L_LINK=a|b|c|d|drop, ITDA_L_NOISY=0|1, ITDA_L_SEED, ITDA_L_SECS,
/// ITDA_L_JUDGE=0 to only count CPU and memory.
#[test]
#[ignore]
fn link_run() {
    let var = |k: &str, d: &str| std::env::var(format!("ITDA_L_{k}")).unwrap_or(d.into());
    let (mode, scene, name) = (var("MODE", "whole"), var("SCENE", "window"), var("LINK", "a"));
    let judged = var("JUDGE", "1") == "1";
    let secs: f64 = var("SECS", "10").parse().unwrap();
    let seed: u64 = var("SEED", "1").parse().unwrap();
    let noisy = var("NOISY", "1") == "1";
    let s = if var("SIZE", "1080") == "2160" { Scene { w: 3840, h: 2160, win: [1290, 600, 1280, 768], noisy } } else { Scene { w: 1920, h: 1080, win: [645, 300, 640, 384], noisy } };
    let ms = Duration::from_millis;
    let link = match &*name {
        "a" => Link { mbit: 100.0, narrow: None, rtt: ms(4), loss: 0.0 },
        "b" => Link { mbit: 10.0, narrow: None, rtt: ms(40), loss: 0.001 },
        "c" => Link { mbit: 4.0, narrow: None, rtt: ms(80), loss: 0.005 },
        "d" => Link { mbit: 2.0, narrow: None, rtt: ms(120), loss: 0.01 },
        // (Seconds from the connection; motion starts at 2.)
        _ => Link { mbit: 10.0, narrow: Some((4.5, 7.5, 2.0)), rtt: ms(40), loss: 0.001 },
    };
    let from = 2.0;
    let to = from + secs;
    let paper = page(s.w, s.h + 7 * FPS as usize * (secs as usize + 2));
    let mut ring: Vec<Surface> = (0..8).map(|_| Surface::new(s.w, s.h)).collect();
    ring.iter_mut().for_each(|r| r.draw(&s, &paper, 0, false, 0));
    let cap = Arc::new(Mutex::new(platform::fixed_capture(s.w, s.h, ring[0].pixels(&s))));
    let (tx, rx) = channel();
    let woken = Arc::new(AtomicBool::new(false));
    let start = Instant::now();
    let mut worker = None;
    let mut viewer = None;
    if mode != "none" {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let far = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let served = listener.accept().unwrap().0;
        // What a connection over such a link would buffer, not what loopback grows to.
        use std::os::fd::AsRawFd;
        for (fd, name, size) in [(served.as_raw_fd(), 0x1001, 128 << 10), (far.as_raw_fd(), 0x1002, 32 << 10)] {
            assert_eq!(unsafe { setsockopt(fd, 0xffff, name, &size, 4) }, 0);
        }
        let (cap, woken, region) = (cap.clone(), woken.clone(), mode == "region");
        worker = Some(std::thread::spawn(move || {
            let _ = pump_with(&Outbox::new(served).unwrap(), &rx, &woken, &cap, (s.w, s.h), &AtomicBool::new(false), true, &Default::default(), sound_waker(channel().0), region.then(|| Regional::new(true)), platform::video);
        }));
        let (packets, arriving) = channel();
        std::thread::spawn(move || carry(far, packets, link, start, seed));
        let acks = tx.clone();
        viewer = Some(std::thread::spawn(move || view(Arriving { rx: arriving, have: Vec::new(), at: 0 }, acks, link.rtt, (s.w, s.h), start, judged)));
        tx.send(Msg::Encodings(vec![ENC_H264, ENC_ITDA_SCALED_VIDEO, ENC_ZRLE, demand::ENC_CONTINUOUS, demand::ENC_FENCE])).unwrap();
        tx.send(Msg::Request { incremental: false }).unwrap();
    }
    let peak = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let watching = Arc::new(AtomicBool::new(true));
    let memory = {
        let (peak, watching) = (peak.clone(), watching.clone());
        std::thread::spawn(move || while watching.load(Relaxed) {
            peak.fetch_max(footprint(), Relaxed);
            std::thread::sleep(ms(20));
        })
    };
    let mut sent = vec![0.0];
    let (mut scroll, mut lag, mut last) = (0, 0.0f64, 0);
    let mut used = (0.0, 0.0);
    // (Costs from half a second into the motion.)
    let settled = (0.5 * FPS as f64) as u64;
    for n in 0..(secs * FPS as f64) as u64 {
        let due = start + Duration::from_secs_f64(from + n as f64 / FPS as f64);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        lag = lag.max(due.elapsed().as_secs_f64());
        if n == settled {
            // (Asking `ps` takes longer than a picture: only where nothing is timed.)
            used = (cpu(), if judged { 0.0 } else { encoder_cpu() });
        }
        let caret = scene == "caret" && n / (FPS / 2) % 2 == 1;
        if scene == "scroll" || (scene == "mixed" && (3 * FPS..3 * FPS + FPS * 7 / 10).contains(&(n % (4 * FPS)))) {
            scroll += 7;
        }
        if scene == "caret" && n % (FPS / 2) != 0 {
            continue;
        }
        let id = if scene == "caret" { 0 } else { n as usize + 1 };
        last = (last + 1) % ring.len();
        ring[last].draw(&s, &paper, scroll, caret, id);
        if id > 0 {
            sent.push(start.elapsed().as_secs_f64());
        }
        cap.lock().unwrap().show(ring[last].pb.clone());
        if !woken.swap(true, Relaxed) {
            let _ = tx.send(Msg::Frame);
        }
    }
    std::thread::sleep((start + Duration::from_secs_f64(to)).saturating_duration_since(Instant::now()));
    let span = secs - settled as f64 / FPS as f64;
    let used = ((cpu() - used.0) / span * 100.0, (if judged { 0.0 } else { encoder_cpu() } - used.1) / span * 100.0);
    // Long enough for the still picture to get through.
    std::thread::sleep(if judged { ms(6000) } else { ms(1500) });
    watching.store(false, Relaxed);
    memory.join().unwrap();
    let _ = tx.send(Msg::Gone);
    let mut line = format!("RESULT mode={mode} size={} scene={scene} noisy={} link={name} seed={seed} cpu={:.1} enccpu={:.1} peak={} lag={:.0}", s.h, u8::from(noisy), used.0, used.1, peak.load(Relaxed), lag * 1000.0);
    if let (Some(w), Some(v)) = (worker, viewer) {
        w.join().unwrap();
        let (got, updates, bytes) = v.join().unwrap();
        line += &format!(" updates={updates} mbytes={:.2}", bytes as f64 / 1e6);
        if judged {
            line += &format!(" {}", judge(&got, &s, &sent, from, to, (name == "drop").then_some(7.5), &ring[last].pixels(&s)));
        }
    }
    println!("{line}");
}
