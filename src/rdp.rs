//! RDP → RFB bridge. Connects to a Windows PC over RDP (TLS + NLA/CredSSP, IronRDP) and
//! looks to the caller like a VNC server that has already authenticated and sent
//! ServerInit, so the web gateway relays it to noVNC exactly like a Mac.
//!
//! A bridge thread owns the RDP session and one end of a loopback socket pair; it decodes
//! RDP graphics into a framebuffer, answers the browser's update requests with the same
//! tile-diff + ZRLE encoder the "Share this PC" server uses, and turns RFB key/pointer
//! events into RDP fast-path input.
//!
//! Dynamic resolution: the desktop starts at the size the viewer asked for, and an RFB
//! SetDesktopSize (noVNC's "resize session") becomes a Display Control monitor layout, so
//! the Windows desktop follows the window. Its answer is an ExtendedDesktopSize update.
//!
//! Clipboard text: the RDP clipboard channel (CLIPRDR) on one side, RFB CutText on the
//! other (UTF-8 with the viewer's Extended Clipboard, else Latin-1). Opened only when the
//! connection allows clipboard sharing; View Only is the viewer's to enforce, as with VNC.
//! A clipboard failure turns the clipboard off for the session, never ends it, and a host
//! clipboard too big to pass on is skipped as it arrives (`clip_chunk`). A host whose
//! chunks run past what it may send in one message loses the channel (`ChanGuard`): the
//! session assembles chunks until the last one, so nothing else bounds them.
//!
//! Sound: the host's sound (RDPSND, with the device channel RDPDR it needs, offering no
//! devices) as PCM, given to a viewer that turned sound on through the QEMU Audio extension,
//! as the share server does (audio.rs). Only while the outbox has room: a slow link loses
//! sound, not picture. A failure on these channels turns sound off, never ends the session.

use crate::rfb::{self, Raw, Rx, CLIP_CAPS, CLIP_MAX, CLIP_NOTIFY, CLIP_PEEK, CLIP_PROVIDE, CLIP_REQUEST, CLIP_TEXT, ENC_CURSOR, ENC_DESKTOP_SIZE, ENC_EXT_CLIPBOARD, ENC_EXT_DESKTOP_SIZE, ENC_ZRLE, PIXEL_FORMAT};
use ironrdp_cliprdr::backend::CliprdrBackend;
use ironrdp_cliprdr::pdu::{ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest, FileContentsResponse, FormatDataRequest, FormatDataResponse, LockDataId, OwnedFormatDataResponse};
use ironrdp_cliprdr::{CliprdrClient, CliprdrSvcMessages};
use ironrdp_rdpdr::{NoopRdpdrBackend, Rdpdr};
use ironrdp_rdpsnd::client::{Rdpsnd, RdpsndClientHandler};
use ironrdp_rdpsnd::pdu::{AudioFormat, PitchPdu, VolumePdu, WaveFormat};
use ironrdp_displaycontrol::client::DisplayControlClient;
use ironrdp_dvc::DrdynvcClient;
use crate::demand::{self, Demand};
use crate::enc::{Cursor, Damage, Encoder, PixelFormat, Update, BACKGROUND_FRAME, ENC_ITDA_BACKGROUND, ENC_VMWARE_CURSOR};
use crate::outbox::Outbox;
use ironrdp_blocking::Framed;
use ironrdp_connector::sspi;
use ironrdp_connector::connection_activation::{ConnectionActivationFactory, ConnectionActivationState};
use ironrdp_connector::{ClientConnector, ConnectorErrorKind, Credentials, DesktopSize, Sequence};
use ironrdp_graphics::image_processing::PixelFormat as RdpPixelFormat;
use ironrdp_graphics::pointer::DecodedPointer;
use ironrdp_pdu::gcc::KeyboardType;
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::input::mouse::{MousePdu, PointerFlags};
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_pdu::rdp::client_info::{PerformanceFlags, TimezoneInfo};
use ironrdp_pdu::WriteBuf;
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput, GracefulDisconnectReason};
use std::collections::HashMap;
use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

type Tls = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

/// The desktop we ask for when the viewer doesn't say; the browser scales it to fit.
const DESKTOP: DesktopSize = DesktopSize { width: 1920, height: 1080 };
/// Display Control limits (MS-RDPEDISP): 200…8192, even width.
fn clamp_size(w: u32, h: u32) -> (u32, u32) {
    ((w.clamp(200, 8192)) & !1, h.clamp(200, 8192))
}
/// Windows wants a breath between layout changes; the latest request wins.
const RESIZE_GAP: Duration = Duration::from_millis(300);
/// How long one RDP read waits before the bridge looks at browser input again.
const POLL: Duration = Duration::from_millis(10);
/// At most one framebuffer update per this interval (~60 fps).
const FRAME: Duration = Duration::from_millis(16);

/// Log in to an RDP host ("name" or "name:port"), asking for a `size` desktop (else 1920×1080).
/// On success the returned `Raw` behaves like a VNC connection right after ServerInit (32bpp,
/// no auth left to do).
/// `verify` must authorize the server's public-key fingerprint before CredSSP sends a login.
/// `clipboard`: carry clipboard text (the connection's clipboard option).
/// `sound`: take the host's sound (the viewer has sound on). Without it the host is asked to
/// play none, so no sound crosses the RDP link at all; RDP can't start it mid-session, so a
/// viewer that turns sound on reconnects.
/// `drive`: a folder of this machine the PC gets as a drive (macOS; see rdp_drive.rs).
#[allow(clippy::too_many_arguments)]
pub fn open(
    host: &str,
    user: &str,
    pass: &str,
    size: Option<(u32, u32)>,
    clipboard: bool,
    sound: bool,
    drive: Option<std::path::PathBuf>,
    verify: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<Raw> {
    crate::log!("rdp open {host} {size:?}{}{}", if sound { " with sound" } else { "" }, if drive.is_some() { " with a drive" } else { "" });
    let r = connect(host, user, pass, size, clipboard, sound, drive, verify);
    if let Err(e) = &r {
        crate::log!("rdp failed: {e} [{}]", rfb::classify(e));
    }
    r
}

#[allow(clippy::too_many_arguments)]
fn connect(
    host: &str,
    user: &str,
    pass: &str,
    size: Option<(u32, u32)>,
    clipboard: bool,
    sound: bool,
    drive: Option<std::path::PathBuf>,
    verify: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<Raw> {
    let (name, port) = split_endpoint(host);
    if user.trim().is_empty() {
        return Err(rfb::kinded(io::ErrorKind::PermissionDenied, "need_user", tr!("rdp.needUser")));
    }
    let addrs: Vec<SocketAddr> = (name.as_str(), port).to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(rfb::kinded(io::ErrorKind::Other, "dns", tr!("conn.hostNotFound")));
    }
    let mut last = io::Error::other(tr!("conn.cantConnect"));
    let mut tcp = None;
    for a in &addrs {
        match TcpStream::connect_timeout(a, Duration::from_secs(10)) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last = e,
        }
    }
    let Some(tcp) = tcp else { return Err(last) };
    tcp.set_nodelay(true)?;
    crate::keepalive::watch(&tcp, crate::keepalive::DEVICE);
    tcp.set_read_timeout(Some(Duration::from_secs(20)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(20)))?;
    let sock = tcp.try_clone()?;

    let (username, domain) = match user.split_once('\\') {
        Some((d, u)) if !d.is_empty() && d != "." => (u.to_string(), Some(d.to_string())),
        Some((_, u)) => (u.to_string(), None),
        None => (user.to_string(), None),
    };
    let client_name: String = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Itda".into()).chars().take(15).collect();
    let config = ironrdp_connector::Config {
        credentials: Credentials::UsernamePassword { username, password: pass.to_string() },
        domain,
        // NLA (CredSSP) only. Offering plain TLS too would let a server, or anyone in the
        // middle (certificates aren't checked), pick it and receive the password itself in
        // the logon info; ironrdp refuses a selection that wasn't offered.
        enable_tls: false,
        enable_credssp: true,
        keyboard_type: KeyboardType::IbmEnhanced,
        keyboard_subtype: 0,
        keyboard_layout: 0,
        keyboard_functional_keys_count: 12,
        ime_file_name: String::new(),
        dig_product_id: String::new(),
        desktop_size: size.map_or(DESKTOP, |(w, h)| {
            let (w, h) = clamp_size(w, h);
            DesktopSize { width: w as u16, height: h as u16 }
        }),
        bitmap: None,
        client_build: 0,
        client_name: client_name.clone(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".into(),
        platform: MajorPlatformType::WINDOWS,
        enable_server_pointer: true,
        pointer_software_rendering: false,
        request_data: None,
        autologon: false,
        // The host's sound comes over RDPSND when asked for; else the host plays none.
        enable_audio_playback: sound,
        compression_type: None,
        multitransport_flags: None,
        performance_flags: PerformanceFlags::DISABLE_FULLWINDOWDRAG | PerformanceFlags::DISABLE_MENUANIMATIONS | PerformanceFlags::ENABLE_FONT_SMOOTHING,
        desktop_scale_factor: 0,
        hardware_id: None,
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        alternate_shell: String::new(),
        work_dir: String::new(),
    };

    let local = tcp.local_addr()?;
    let mut framed = Framed::new(tcp);
    // Display Control: lets the desktop follow the viewer's size.
    let dvc = DrdynvcClient::new().with_dynamic_channel(DisplayControlClient::new(|_| Ok(Vec::new())));
    let mut connector = ClientConnector::new(config, local).with_static_channel(dvc);
    // Devices (RDPDR): the shared folder as a drive, and for sound (Windows sends sound over
    // RDPSND only to a client that has RDPDR too) none.
    let sound_events = SoundEvents::default();
    #[cfg(target_os = "macos")]
    let drive_backend = drive.map(crate::rdp_drive::Confined::new);
    #[cfg(not(target_os = "macos"))]
    let drive_backend: Option<NoopRdpdrBackend> = drive.and(None);
    let has_drive = drive_backend.is_some();
    if sound || has_drive {
        let backend: Box<dyn ironrdp_rdpdr::RdpdrBackend> = match drive_backend {
            Some(b) => Box::new(b),
            None => Box::new(NoopRdpdrBackend),
        };
        let mut rdpdr = Rdpdr::new(backend, client_name);
        if has_drive {
            rdpdr = rdpdr.with_drives(Some(vec![(1, DRIVE_NAME.into())]));
        }
        connector = connector.with_static_channel(rdpdr);
    }
    // (Windows starts device redirection only for a client that has RDPSND too, even one
    // that asked for no sound.)
    if sound || has_drive {
        connector = connector.with_static_channel(Rdpsnd::new(Box::new(SoundBackend { formats: [host_pcm()], events: sound.then(|| sound_events.clone()) })));
    }
    let clip_events = clipboard.then(ClipEvents::default);
    if let Some(events) = &clip_events {
        connector = connector.with_static_channel(CliprdrClient::new(Box::new(ClipBackend(events.clone()))));
    }
    let upgrade = ironrdp_blocking::connect_begin(&mut framed, &mut connector).map_err(conn_err)?;
    let (tls, server_key) = tls_upgrade(framed.into_inner_no_leftover(), &name)?;
    verify(&key_id(&server_key))?;
    let upgraded = ironrdp_blocking::mark_as_upgraded(upgrade, &mut connector);
    let mut framed = Framed::new(tls);
    let result = ironrdp_blocking::connect_finalize(upgraded, connector, &mut framed, &mut NoKdc, name.clone().into(), server_key, None)
        .map_err(conn_err)?;
    let (w, h) = (result.desktop_size.width, result.desktop_size.height);
    crate::log!("rdp {host}: connected {w}x{h}");

    // Loopback pair: the caller gets one end, the bridge thread speaks RFB on the other.
    let l = TcpListener::bind("127.0.0.1:0")?;
    let ours = TcpStream::connect(l.local_addr()?)?;
    let theirs = loop {
        let (s, peer) = l.accept()?;
        if peer == ours.local_addr()? {
            break s;
        }
    };
    drop(l);
    ours.set_nodelay(true)?;
    theirs.set_nodelay(true)?;

    let title = format!("{name} (RDP)");
    let mut server_init = Vec::new();
    server_init.extend_from_slice(&w.to_be_bytes());
    server_init.extend_from_slice(&h.to_be_bytes());
    server_init.extend_from_slice(&PIXEL_FORMAT);
    server_init.extend_from_slice(&(title.len() as u32).to_be_bytes());
    server_init.extend_from_slice(title.as_bytes());

    // Per handle on Windows: set it on the stream the bridge reads, not a clone.
    framed.get_inner_mut().0.sock.set_read_timeout(Some(POLL))?;
    let host = host.to_string();
    let ended = Arc::new(OnceLock::new());
    let why = ended.clone();
    std::thread::spawn(move || {
        let r = theirs.try_clone().and_then(|c| Bridge::new(framed, result, c, clip_events, sound.then_some(sound_events), why)).and_then(Bridge::run);
        let _ = theirs.shutdown(Shutdown::Both);
        let _ = sock.shutdown(Shutdown::Both);
        match r {
            Ok(()) => crate::log!("rdp {host}: closed"),
            Err(e) => crate::log!("rdp {host}: {e}"),
        }
    });

    Ok(Raw {
        reader: BufReader::with_capacity(1 << 20, Rx(ours.try_clone()?)),
        writer: ours,
        width: w,
        height: h,
        name: title,
        server_init,
        ended: Some(ended),
    })
}

/// SHA-256 of the server's public key, hex: what identifies an RDP server between connections.
fn key_id(key: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(key).iter().map(|b| format!("{b:02x}")).collect()
}

/// "host[:port]" with RDP's default port; bracketed IPv6 allowed.
pub(crate) fn split_endpoint(host: &str) -> (String, u16) {
    crate::tunnel::split_host(host.trim(), 3389)
}

/// Connector errors → io errors that `rfb::classify` explains to the person.
fn conn_err(e: ironrdp_connector::ConnectorError) -> io::Error {
    crate::log!("rdp connector: {e:?}");
    match e.kind() {
        ConnectorErrorKind::AccessDenied => rfb::kinded(io::ErrorKind::PermissionDenied, "rdp_access", tr!("rdp.accessDenied")),
        ConnectorErrorKind::Credssp(_) => rfb::denied(tr!("rdp.authFailed")),
        ConnectorErrorKind::Negotiation(f) => rfb::kinded(io::ErrorKind::Other, "rdp_nla", tr!("rdp.negotiation", error = f)),
        // The server chose a protocol without NLA, which wasn't offered.
        _ if e.to_string().contains("but server selected") => rfb::kinded(io::ErrorKind::PermissionDenied, "rdp_nla", tr!("rdp.noNla")),
        _ => {
            // Keep the socket error's kind (reset, timeout…) when there is one underneath.
            let mut src: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(&e);
            while let Some(s) = src {
                if let Some(io) = s.downcast_ref::<io::Error>() {
                    return io::Error::new(io.kind(), tr!("rdp.error", error = io));
                }
                src = s.source();
            }
            io::Error::other(tr!("rdp.error", error = e))
        }
    }
}

/// Kerberos would need a KDC; NTLM inside CredSSP is what home and work PCs accept.
struct NoKdc;

impl sspi::network_client::NetworkClient for NoKdc {
    fn send(&self, _: &sspi::generator::NetworkRequest) -> sspi::Result<Vec<u8>> {
        Err(sspi::Error::new(sspi::ErrorKind::NoAuthenticatingAuthority, "Kerberos is not supported"))
    }
}

fn tls_upgrade(tcp: TcpStream, name: &str) -> io::Result<(Tls, Vec<u8>)> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = PinnedServer(provider.signature_verification_algorithms);
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(io::Error::other)?
        .dangerous()
        // RDP hosts can use self-signed certificates. Require proof of key possession here;
        // the caller verifies the public-key fingerprint before authenticating with CredSSP.
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.resumption = rustls::client::Resumption::disabled(); // CredSSP forbids resumption
    let server_name = rustls::pki_types::ServerName::try_from(name.to_string())
        .unwrap_or_else(|_| rustls::pki_types::ServerName::try_from("rdp").expect("static name"));
    let conn = rustls::ClientConnection::new(Arc::new(config), server_name).map_err(io::Error::other)?;
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    tls.flush()?;
    while tls.conn.is_handshaking() {
        tls.conn.complete_io(&mut tls.sock)?;
    }
    let cert = tls.conn.peer_certificates().and_then(|c| c.first()).ok_or_else(|| io::Error::other(tr!("rdp.noCert")))?;
    use x509_cert::der::Decode;
    let cert = x509_cert::Certificate::from_der(cert).map_err(io::Error::other)?;
    let key = cert.tbs_certificate.subject_public_key_info.subject_public_key.as_bytes().ok_or_else(|| io::Error::other("bad server key"))?.to_vec();
    Ok((tls, key))
}

#[derive(Debug)]
struct PinnedServer(rustls::crypto::WebPkiSupportedAlgorithms);

impl rustls::client::danger::ServerCertVerifier for PinnedServer {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        signature: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, signature, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        signature: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, signature, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.supported_schemes()
    }
}

// ---------------------------------------------------------------- bridge

#[derive(Debug)]
enum Msg {
    Format(PixelFormat),
    Encodings(Vec<i32>),
    Request { incremental: bool },
    Key { down: bool, sym: u32 },
    Pointer { mask: u8, x: u16, y: u16 },
    /// SetDesktopSize: the viewer would like this desktop size.
    Resize { w: u16, h: u16 },
    /// EnableContinuousUpdates, Fence.
    Ext(demand::Ext),
    /// Classic ClientCutText (Latin-1).
    CutText(String),
    /// QEMU Audio: the viewer's sound request.
    Audio(crate::audio::Op),
    /// Extended Clipboard message: flags, then its data.
    ClipExt(Vec<u8>),
}

/// Browser → bridge: parse RFB client messages (after ClientInit) into `Msg`s.
fn read_client(mut r: BufReader<TcpStream>, tx: Sender<Msg>) -> io::Result<()> {
    fn rd<const N: usize>(r: &mut impl Read) -> io::Result<[u8; N]> {
        let mut b = [0u8; N];
        r.read_exact(&mut b)?;
        Ok(b)
    }
    loop {
        let m = match rd::<1>(&mut r)?[0] {
            0 => Msg::Format(PixelFormat::from_viewer(&rd::<19>(&mut r)?[3..])?),
            2 => {
                let b: [u8; 3] = rd(&mut r)?;
                let n = u16::from_be_bytes([b[1], b[2]]) as usize;
                let mut e = vec![0u8; n * 4];
                r.read_exact(&mut e)?;
                Msg::Encodings(e.chunks_exact(4).map(|c| i32::from_be_bytes([c[0], c[1], c[2], c[3]])).collect())
            }
            3 => Msg::Request { incremental: rd::<9>(&mut r)?[0] != 0 },
            4 => {
                let b: [u8; 7] = rd(&mut r)?;
                Msg::Key { down: b[0] != 0, sym: u32::from_be_bytes([b[3], b[4], b[5], b[6]]) }
            }
            5 => {
                let b: [u8; 5] = rd(&mut r)?;
                Msg::Pointer { mask: b[0], x: u16::from_be_bytes([b[1], b[2]]), y: u16::from_be_bytes([b[3], b[4]]) }
            }
            6 => {
                let b: [u8; 7] = rd(&mut r)?;
                let n = i32::from_be_bytes([b[3], b[4], b[5], b[6]]);
                let len = n.unsigned_abs() as u64;
                if len > CLIP_MAX as u64 + 4 {
                    // Too big to carry: skip it.
                    io::copy(&mut (&mut r).take(len), &mut io::sink())?;
                    continue;
                }
                let mut d = vec![0u8; len as usize];
                r.read_exact(&mut d)?;
                if n < 0 {
                    Msg::ClipExt(d)
                } else {
                    Msg::CutText(String::from_utf8(d).unwrap_or_else(|e| e.into_bytes().iter().map(|&b| b as char).collect()))
                }
            }
            251 => {
                let b: [u8; 7] = rd(&mut r)?;
                io::copy(&mut (&mut r).take(b[5] as u64 * 16), &mut io::sink())?;
                Msg::Resize { w: u16::from_be_bytes([b[1], b[2]]), h: u16::from_be_bytes([b[3], b[4]]) }
            }
            t @ (demand::MSG_CONTINUOUS | demand::MSG_FENCE) => Msg::Ext(demand::read(t, &mut r)?),
            crate::audio::MSG_QEMU => match crate::audio::read(&mut r)? {
                Some(op) => Msg::Audio(op),
                None => continue,
            },
            other => return Err(io::Error::other(format!("unknown client message {other}"))),
        };
        if tx.send(m).is_err() {
            return Ok(());
        }
    }
}

/// The PC ended the session on purpose: signing in again on its own would undo that (or push
/// out whoever took the session over).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ended {
    /// The user signed out or disconnected in the session.
    SignedOut,
    /// Another device connected to the same session.
    TakenOver,
    /// An administrator or a time limit ended it.
    ByPc,
}

/// None: the session ended for some other reason (a restart, a failure), so it may come back.
fn ended(reason: &GracefulDisconnectReason) -> Option<Ended> {
    use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode as Code};
    // (The library hands on only the code's description.)
    let is = |c: Code| matches!(reason, GracefulDisconnectReason::Other(d) if *d == ErrorInfo::ProtocolIndependentCode(c).description());
    if matches!(reason, GracefulDisconnectReason::UserInitiated) || is(Code::LogoffByUser) || is(Code::RpcInitiatedDisconnectByuser) {
        Some(Ended::SignedOut)
    } else if is(Code::DisconnectedByOtherconnection) {
        Some(Ended::TakenOver)
    } else if [Code::RpcInitiatedDisconnect, Code::RpcInitiatedLogoff, Code::IdleTimeout, Code::LogonTimeout].into_iter().any(is) {
        Some(Ended::ByPc)
    } else {
        None
    }
}

struct Bridge {
    /// Why the host ended the session, for the gateway.
    ended: Arc<OnceLock<Ended>>,
    framed: Framed<Tls>,
    stage: ActiveStage,
    factory: ConnectionActivationFactory,
    image: DecodedImage,
    rx: Receiver<Msg>,
    /// Everything for the viewer goes through here, in order.
    out: Outbox,
    /// RFB state
    pf: PixelFormat,
    encs: Vec<i32>,
    demand: Demand,
    frames: Frames,
    damage: Damage,
    enc: Encoder,
    update: Update,
    resized: bool,
    /// ExtendedDesktopSize: told the viewer it may ask for sizes; a requested size waiting
    /// for its turn; the answer owed to the viewer (status: 0 = done, 1 = not allowed).
    ext_told: bool,
    pending_size: Option<(u32, u32)>,
    last_resize: Instant,
    resize_reply: Option<u16>,
    cursor: Option<Cursor>,
    last_sent: Instant,
    /// Input state
    keys: Keys,
    buttons: u8,
    pos: (u16, u16),
    /// Clipboard sharing (None: this connection doesn't share the clipboard, or it failed).
    clip: Option<Clip>,
    /// The clipboard channel's id, and whether the message arriving on it is being skipped.
    clip_channel: Option<u16>,
    clip_guard: ChanGuard,
    /// The host's sound (None after it failed), and the channels it uses.
    sound: Option<Sound>,
    /// The device channels (sound's RDPSND, RDPDR for sound and the drive), each with its
    /// guard and limit, and whether they still work (a failure turns them off together).
    sound_channels: Vec<(u16, ChanGuard, u64)>,
    devices_on: bool,
    /// The share's I/O channel: the only one the deactivation-reactivation sequence reads.
    io_channel: u16,
}


impl Bridge {
    /// `sound`: the host's sound, when it was asked for (RDPSND may be there for the drive only).
    fn new(framed: Framed<Tls>, r: ironrdp_connector::ConnectionResult, client: TcpStream, clip: Option<ClipEvents>, sound: Option<SoundEvents>, ended: Arc<OnceLock<Ended>>) -> io::Result<Bridge> {
        let (tx, rx) = channel();
        let reader = BufReader::new(client.try_clone()?);
        std::thread::spawn(move || {
            let _ = read_client(reader, tx);
        });
        let image = DecodedImage::new(RdpPixelFormat::BgrX32, r.desktop_size.width, r.desktop_size.height);
        let clip_channel = r.static_channels.get_channel_id_by_type::<CliprdrClient>();
        let sound_channels: Vec<(u16, ChanGuard, u64)> = [(r.static_channels.get_channel_id_by_type::<Rdpsnd>(), SOUND_PDU_MAX), (r.static_channels.get_channel_id_by_type::<Rdpdr>(), RDPDR_PDU_MAX)]
            .into_iter()
            .filter_map(|(c, max)| Some((c?, ChanGuard::default(), max)))
            .collect();
        // No sound channel joined (the host has none): no sound to confirm to the viewer.
        let sound = sound.filter(|_| r.static_channels.get_channel_id_by_type::<Rdpsnd>().is_some()).map(Sound::new);
        let io_channel = r.io_channel_id;
        let stage = ActiveStageBuilder {
            static_channels: r.static_channels,
            user_channel_id: r.user_channel_id,
            io_channel_id: r.io_channel_id,
            message_channel_id: r.message_channel_id,
            share_id: r.share_id,
            compression_type: r.compression_type,
            enable_server_pointer: r.enable_server_pointer,
            pointer_software_rendering: r.pointer_software_rendering,
        }
        .build();
        Ok(Bridge {
            ended,
            framed,
            stage,
            factory: r.activation_factory,
            image,
            rx,
            out: Outbox::new(client)?,
            pf: PixelFormat::parse(&PIXEL_FORMAT),
            encs: Vec::new(),
            demand: Demand::default(),
            frames: Frames::default(),
            damage: Damage::default(),
            enc: Encoder::new(),
            update: Update::default(),
            resized: false,
            ext_told: false,
            pending_size: None,
            last_resize: Instant::now() - RESIZE_GAP,
            resize_reply: None,
            cursor: Some(arrow()),
            last_sent: Instant::now() - FRAME,
            keys: Keys::default(),
            buttons: 0,
            pos: (0, 0),
            clip: clip.map(Clip::new),
            clip_channel,
            clip_guard: ChanGuard::default(),
            sound,
            sound_channels,
            devices_on: true,
            io_channel,
        })
    }

    fn run(mut self) -> io::Result<()> {
        let r = self.pump();
        // Say goodbye to the RDP host so the session is disconnected (not left hanging).
        if let Ok(outs) = self.stage.graceful_shutdown() {
            for o in outs {
                if let ActiveStageOutput::ResponseFrame(f) = o {
                    let _ = self.framed.write_all(&f);
                }
            }
        }
        r
    }

    fn pump(&mut self) -> io::Result<()> {
        loop {
            if self.out.dead() {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "viewer connection lost"));
            }
            // RDP → framebuffer
            match self.framed.read_pdu() {
                Ok((action, payload)) => {
                    if !self.host_pdu(action, &payload)? {
                        return Ok(());
                    }
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                Err(e) => return Err(e),
            }
            // Browser → RDP
            loop {
                match self.rx.try_recv() {
                    Ok(m) => self.client_msg(m)?,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Ok(()),
                }
            }
            self.resize_now()?;
            self.send_update()?;
            self.sound_tick()?;
        }
    }

    /// One PDU from the host; false = the host ended the session.
    fn host_pdu(&mut self, action: ironrdp_pdu::Action, payload: &[u8]) -> io::Result<bool> {
        // The device channels: their failures only turn sound and the drive off.
        let chunk = sound_chunk(&mut self.sound_channels, self.devices_on, action, payload);
        let sound_pdu = chunk != ClipChunk::Other;
        let chunk = match sound_pdu {
            true => chunk,
            false => clip_chunk(self.clip_channel, self.clip.is_some(), &mut self.clip_guard, action, payload),
        };
        match process_pdu(&mut self.stage, &mut self.image, chunk, action, payload)? {
            Processed::Outputs(outs) => {
                if !self.outputs(outs)? {
                    return Ok(false);
                }
                self.clip_events()?;
                self.sound_events()?;
            }
            Processed::Skipped => {}
            Processed::ChannelFailed(e) if sound_pdu => {
                crate::log!("rdp devices: {e}; sound and drive off for this session");
                self.devices_on = false;
                self.sound_off()?;
            }
            Processed::ChannelFailed(e) => {
                crate::log!("rdp clipboard: {e}; clipboard off for this session");
                if let Some(m) = clip_off(&mut self.clip) {
                    self.out.send(m)?;
                }
            }
        }
        Ok(true)
    }

    /// Handle session outputs; false = the host ended the session.
    fn outputs(&mut self, outs: Vec<ActiveStageOutput>) -> io::Result<bool> {
        for o in outs {
            match o {
                ActiveStageOutput::ResponseFrame(f) => self.framed.write_all(&f)?,
                ActiveStageOutput::GraphicsUpdate(r) => {
                    let (w, h) = (self.image.width() as usize, self.image.height() as usize);
                    let (x, y) = ((r.left as usize).min(w), (r.top as usize).min(h));
                    self.damage.add(x, y, (r.right as usize + 1).min(w).saturating_sub(x), (r.bottom as usize + 1).min(h).saturating_sub(y));
                }
                ActiveStageOutput::PointerBitmap(p) => self.cursor = Some(rdp_cursor(&p)),
                ActiveStageOutput::PointerDefault => self.cursor = Some(arrow()),
                ActiveStageOutput::PointerHidden => self.cursor = Some(Cursor::hidden()),
                ActiveStageOutput::Terminate(reason) => {
                    crate::log!("rdp: host ended the session ({reason:?})");
                    if let Some(e) = ended(&reason) {
                        let _ = self.ended.set(e);
                    }
                    return Ok(false);
                }
                ActiveStageOutput::DeactivateAll => self.reactivate()?,
                _ => {}
            }
        }
        Ok(true)
    }

    /// Deactivation-Reactivation (the host changed resolution, reconnected a session…).
    fn reactivate(&mut self) -> io::Result<()> {
        let mut seq = self.factory.create();
        let until = Instant::now() + REACTIVATE_TIME;
        let mut buf = WriteBuf::new();
        loop {
            if let ConnectionActivationState::Finalized { desktop_size, share_id, .. } = seq.connection_activation_state() {
                self.stage.set_share_id(share_id);
                if (desktop_size.width, desktop_size.height) != (self.image.width(), self.image.height()) {
                    crate::log!("rdp: desktop is now {}x{}", desktop_size.width, desktop_size.height);
                    self.image = DecodedImage::new(RdpPixelFormat::BgrX32, desktop_size.width, desktop_size.height);
                    self.resized = true;
                    self.frames.prev.clear();
                }
                self.damage.everything();
                return Ok(());
            }
            buf.clear();
            let written = match seq.next_pdu_hint() {
                Some(hint) => {
                    let pdu = read_pdu(&mut self.framed, hint, until, || self.out.dead())?;
                    // Sound and clipboard keep arriving on their own channels meanwhile; the
                    // sequence would take them for its own PDUs and fail, so they go where
                    // they always do.
                    if let Some(c) = reactivation_aside(&pdu, self.io_channel) {
                        if !self.host_pdu(ironrdp_pdu::Action::X224, &pdu)? {
                            return Err(io::Error::other(format!("RDP: host ended the session during reactivation (channel {c})")));
                        }
                        continue;
                    }
                    seq.step(&pdu, &mut buf)
                }
                None => seq.step_no_input(&mut buf),
            }
            .map_err(|e| io::Error::other(format!("RDP reactivation: {e}")))?;
            if let Some(n) = written.size() {
                self.framed.write_all(&buf[..n])?;
            }
        }
    }

    fn client_msg(&mut self, m: Msg) -> io::Result<()> {
        let events = match m {
            Msg::Format(p) => {
                self.pf = p;
                self.frames.prev.clear();
                self.damage.everything();
                return Ok(());
            }
            Msg::Encodings(e) => {
                let mut reply = Vec::new();
                self.demand.encodings(&e, &mut reply);
                if let Some(s) = &mut self.sound {
                    s.wants = e.contains(&crate::audio::ENC_QEMU_AUDIO);
                    if !s.wants && std::mem::take(&mut s.on) && std::mem::take(&mut s.playing) {
                        crate::audio::op_msg(&mut reply, 0);
                    }
                }
                if let Some(c) = self.clip.as_mut().filter(|c| !c.ext && e.contains(&ENC_EXT_CLIPBOARD)) {
                    c.ext = true;
                    reply.extend(rfb::clip_msg(CLIP_CAPS | CLIP_TEXT | CLIP_REQUEST | CLIP_PEEK | CLIP_NOTIFY | CLIP_PROVIDE, &CLIP_MAX.to_be_bytes()));
                }
                self.encs = e;
                return self.out.send(reply);
            }
            Msg::CutText(t) => return self.clip_from_viewer(t),
            Msg::Audio(op) => return self.sound_op(op),
            Msg::ClipExt(d) => return self.clip_ext(&d),
            Msg::Request { incremental } => {
                self.demand.request(incremental);
                return Ok(());
            }
            Msg::Ext(m) => {
                let (w, h) = (self.image.width() as usize, self.image.height() as usize);
                let mut reply = Vec::new();
                if self.demand.ext(m, w, h, &mut reply) {
                    self.frames.prev.clear();
                    self.damage.everything();
                }
                return self.out.send(reply);
            }
            Msg::Resize { w, h } => {
                let size = clamp_size(w as u32, h as u32);
                if size == (self.image.width() as u32, self.image.height() as u32) {
                    self.resize_reply = Some(0);
                } else {
                    self.pending_size = Some(size);
                }
                return Ok(());
            }
            Msg::Key { down, sym } => self.keys.key(down, sym),
            Msg::Pointer { mask, x, y } => self.pointer(mask, x, y),
        };
        if events.is_empty() {
            return Ok(());
        }
        let outs = self.stage.process_fastpath_input(&mut self.image, &events).map_err(|e| io::Error::other(format!("RDP input: {e}")))?;
        self.outputs(outs).map(|_| ())
    }

    /// Send the waiting size request once Display Control is up (and not too soon after the
    /// last one). The new size arrives later as a reactivation.
    fn resize_now(&mut self) -> io::Result<()> {
        let Some((w, h)) = self.pending_size else { return Ok(()) };
        if self.last_resize.elapsed() < RESIZE_GAP {
            return Ok(());
        }
        let ready = self
            .stage
            .get_dvc::<DisplayControlClient>()
            .and_then(|d| d.channel_processor_downcast_ref::<DisplayControlClient>())
            .is_some_and(DisplayControlClient::ready);
        if !ready {
            // The host never offered Display Control (older Windows, policy): say no.
            if self.last_resize.elapsed() > Duration::from_secs(5) {
                self.pending_size = None;
                self.resize_reply = Some(1);
            }
            return Ok(());
        }
        self.pending_size = None;
        self.last_resize = Instant::now();
        match self.stage.encode_resize(w, h, None, None) {
            Some(Ok(frame)) => {
                crate::log!("rdp: asking for {w}x{h}");
                self.framed.write_all(&frame)
            }
            Some(Err(e)) => Err(io::Error::other(format!("RDP resize: {e}"))),
            None => {
                self.resize_reply = Some(1);
                Ok(())
            }
        }
    }

    /// One ExtendedDesktopSize rectangle: reason (0 server, 1 this client), status, one screen.
    fn ext_size(out: &mut Vec<u8>, reason: u16, status: u16, w: u16, h: u16) {
        crate::enc::ext_desktop_size(out, reason, status, w, h, &[crate::enc::Screen { id: 0, x: 0, y: 0, w, h }]);
    }

    fn pointer(&mut self, mask: u8, x: u16, y: u16) -> Vec<FastPathInputEvent> {
        let x = x.min(self.image.width().saturating_sub(1));
        let y = y.min(self.image.height().saturating_sub(1));
        let ev = |flags: PointerFlags, wheel: i16| FastPathInputEvent::MouseEvent(MousePdu { flags, number_of_wheel_rotation_units: wheel, x_position: x, y_position: y });
        let mut v = Vec::new();
        if (x, y) != self.pos {
            v.push(ev(PointerFlags::MOVE, 0));
            self.pos = (x, y);
        }
        let changed = mask ^ self.buttons;
        for (bit, flag) in [(1u8, PointerFlags::LEFT_BUTTON), (2, PointerFlags::MIDDLE_BUTTON_OR_WHEEL), (4, PointerFlags::RIGHT_BUTTON)] {
            if changed & bit != 0 {
                v.push(ev(if mask & bit != 0 { flag | PointerFlags::DOWN } else { flag }, 0));
            }
        }
        let press = |bit: u8| changed & bit != 0 && mask & bit != 0;
        if press(8) {
            v.push(ev(PointerFlags::VERTICAL_WHEEL, 120));
        }
        if press(16) {
            v.push(ev(PointerFlags::VERTICAL_WHEEL, -120));
        }
        if press(32) {
            v.push(ev(PointerFlags::HORIZONTAL_WHEEL, -120));
        }
        if press(64) {
            v.push(ev(PointerFlags::HORIZONTAL_WHEEL, 120));
        }
        self.buttons = mask;
        v
    }

    /// Answer a pending FramebufferUpdateRequest (or, with Continuous Updates, push) what
    /// changed (tiles), the new size and pointer shape.
    fn send_update(&mut self) -> io::Result<()> {
        if self.demand.stalled() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "viewer stopped acknowledging updates"));
        }
        let Some(incremental) = self.demand.due() else { return Ok(()) };
        if !self.out.room() {
            return Ok(()); // the viewer is behind: changes keep piling up as damage
        }
        let cursor_due = self.cursor.is_some() && (self.encs.contains(&ENC_CURSOR) || self.encs.contains(&ENC_VMWARE_CURSOR));
        let ext = self.encs.contains(&ENC_EXT_DESKTOP_SIZE);
        let ext_due = ext && (!self.ext_told || self.resize_reply.is_some());
        let sound_due = self.sound.as_ref().is_some_and(|s| s.wants && !s.confirmed);
        // A viewer nobody is looking at gets a few frames a second (damage piles up meanwhile).
        let gap = if self.encs.contains(&ENC_ITDA_BACKGROUND) { BACKGROUND_FRAME } else { FRAME };
        if (incremental && self.damage.is_empty() && !cursor_due && !self.resized && !ext_due && !sound_due) || self.last_sent.elapsed() < gap {
            return Ok(());
        }
        let (w, h) = (self.image.width() as usize, self.image.height() as usize);
        let full = !incremental || self.frames.prev.len() != w * h;
        let whole = self.frames.refresh(self.image.data(), w, h, &self.damage, full);
        let u = &mut self.update;
        u.start();
        if ext && (self.resized || ext_due) {
            // A new size we asked for is the answer to the viewer's request.
            let reason = if self.resized || self.resize_reply.is_some() { 1 } else { 0 };
            Self::ext_size(&mut u.buf, reason, self.resize_reply.take().unwrap_or(0), w as u16, h as u16);
            self.ext_told = true;
            u.rects += 1;
        } else if self.resized && self.encs.contains(&ENC_DESKTOP_SIZE) {
            u.buf.extend_from_slice(&[0, 0, 0, 0]);
            u.buf.extend_from_slice(&(w as u16).to_be_bytes());
            u.buf.extend_from_slice(&(h as u16).to_be_bytes());
            u.buf.extend_from_slice(&ENC_DESKTOP_SIZE.to_be_bytes());
            u.rects += 1;
        }
        self.resized = false;
        if let Some(s) = self.sound.as_mut().filter(|_| sound_due) {
            // This bridge sends sound (QEMU Audio): the viewer may now turn it on.
            crate::audio::confirm_rect(&mut u.buf);
            u.rects += 1;
            s.confirmed = true;
        }
        if cursor_due {
            if let Some(c) = self.cursor.take() {
                if c.encode(&mut u.buf, &self.pf, &self.encs) {
                    u.rects += 1;
                }
            }
        }
        let (demand, damage) = (&self.demand, &self.damage);
        let want = |x, y, tw, th| demand.covers(x, y, tw, th) && (whole || damage.hits(x, y, tw, th));
        self.enc.changes(u, &self.frames.cur, &self.frames.prev, w, h, full, want, &self.pf, self.encs.contains(&ENC_ZRLE))?;
        if !u.finish() {
            self.damage.clear(); // nothing visible changed: keep the request pending
            return Ok(());
        }
        self.demand.sent(u.buf.len(), &mut u.buf);
        self.out.send(std::mem::replace(&mut u.buf, self.out.buffer()))?;
        self.frames.sent(w, &self.damage, whole);
        self.damage.clear();
        self.last_sent = Instant::now();
        Ok(())
    }
}

/// The framebuffer as last sent to the viewer and as it is now (0x00RRGGBB). `cur` is
/// converted from the RDP image only where the host redrew it.
#[derive(Default)]
struct Frames {
    prev: Vec<u32>,
    cur: Vec<u32>,
}

impl Frames {
    /// Bring `cur` up to date with the w×h BgrX32 `img`: everything when `full` (or when
    /// damage can't say), otherwise the damaged rectangles. True when it was everything.
    fn refresh(&mut self, img: &[u8], w: usize, h: usize, damage: &Damage, full: bool) -> bool {
        let whole = full || damage.is_all() || self.cur.len() != w * h;
        if whole {
            self.cur.resize(w * h, 0);
            to_rgb(img, w, &mut self.cur, (0, 0, w, h));
        } else {
            for &r in damage.rects() {
                to_rgb(img, w, &mut self.cur, r);
            }
        }
        whole
    }

    /// The update went out: what was sent is now `prev` too.
    fn sent(&mut self, w: usize, damage: &Damage, whole: bool) {
        if whole || self.prev.len() != self.cur.len() {
            self.prev.clone_from(&self.cur);
            return;
        }
        for &(x, y, rw, rh) in damage.rects() {
            for row in y..y + rh {
                let a = row * w + x;
                self.prev[a..a + rw].copy_from_slice(&self.cur[a..a + rw]);
            }
        }
    }
}

// ---------------------------------------------------------------- sound

/// The one format offered to the host: plain PCM, 44.1 kHz stereo 16-bit, which Windows
/// offers RDP clients. One format, so no wave can be read in the wrong one.
fn host_pcm() -> AudioFormat {
    AudioFormat { format: WaveFormat::PCM, n_channels: 2, n_samples_per_sec: HOST_RATE, n_avg_bytes_per_sec: HOST_RATE * 4, n_block_align: 4, bits_per_sample: 16, data: None }
}
const HOST_RATE: u32 = 44_100;

#[derive(Debug)]
enum SoundEvent {
    /// Interleaved stereo S16LE at HOST_RATE.
    Wave(Vec<u8>),
    Close,
}

type SoundEvents = Arc<Mutex<Vec<SoundEvent>>>;

#[derive(Debug)]
struct SoundBackend {
    formats: [AudioFormat; 1],
    /// None: RDPSND only for the drive's sake (sound wasn't asked for); anything is dropped.
    events: Option<SoundEvents>,
}

impl RdpsndClientHandler for SoundBackend {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }
    fn wave(&mut self, _format_no: usize, _ts: u32, data: std::borrow::Cow<'_, [u8]>) {
        if let Some(events) = &self.events {
            events.lock().unwrap().push(SoundEvent::Wave(data.into_owned()));
        }
    }
    fn set_volume(&mut self, _: VolumePdu) {}
    fn set_pitch(&mut self, _: PitchPdu) {}
    fn close(&mut self) {
        if let Some(events) = &self.events {
            events.lock().unwrap().push(SoundEvent::Close);
        }
    }
}

/// The host's sound on its way to the viewer.
struct Sound {
    events: SoundEvents,
    /// The viewer lists QEMU Audio / was told this bridge has sound / turned it on.
    wants: bool,
    confirmed: bool,
    on: bool,
    ingest: crate::audio::Ingest,
    conv: crate::audio::Converter,
    /// A stream is open at the viewer (begun, not yet ended), and when it last got data.
    playing: bool,
    last_data: Instant,
}

impl Sound {
    fn new(events: SoundEvents) -> Sound {
        Sound {
            events,
            wants: false,
            confirmed: false,
            on: false,
            ingest: crate::audio::Ingest::default(),
            conv: crate::audio::Converter::new(crate::audio::Format::DEFAULT),
            playing: false,
            last_data: Instant::now(),
        }
    }

    /// The QEMU Audio messages for one wave (S16LE stereo at HOST_RATE), or nothing when it is
    /// silent: the stream's begin first if it isn't open.
    fn wave(&mut self, pcm: &[u8], now: Instant, out: &mut Vec<u8>) {
        let f: Vec<f32> = pcm.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect();
        let Some(stereo) = self.ingest.push(&f, HOST_RATE, 2) else { return };
        if !std::mem::replace(&mut self.playing, true) {
            crate::audio::op_msg(out, 1);
        }
        crate::audio::op_msg(out, 2);
        let at = out.len();
        out.extend_from_slice(&[0; 4]);
        self.conv.convert(&stereo, out);
        let n = (out.len() - at - 4) as u32;
        out[at..at + 4].copy_from_slice(&n.to_be_bytes());
        self.last_data = now;
    }

    /// End the stream (silence, the host closed its sound, the viewer turned it off).
    fn end(&mut self, out: &mut Vec<u8>) {
        if std::mem::take(&mut self.playing) {
            crate::audio::op_msg(out, 0);
        }
    }
}

/// How long the host may take to reactivate (a new desktop size, a user switch).
const REACTIVATE_TIME: Duration = Duration::from_secs(20);

/// The next PDU the reactivation waits for. The socket's own reads give up every few
/// milliseconds: a host that went silent meanwhile, or a viewer that left, ends the wait.
fn read_pdu<S: io::Read>(framed: &mut Framed<S>, hint: &dyn ironrdp_pdu::PduHint, until: Instant, gone: impl Fn() -> bool) -> io::Result<Vec<u8>> {
    loop {
        match framed.read_by_hint(hint) {
            Ok(p) => return Ok(p.to_vec()),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
            Err(e) => return Err(e),
        }
        if gone() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the viewer left during the RDP reactivation"));
        }
        if Instant::now() >= until {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "the RDP host stopped answering during its reactivation"));
        }
    }
}

/// During reactivation: the channel of a host PDU that isn't for the sequence (a TPKT
/// frame on a channel other than the I/O channel), if it is one.
fn reactivation_aside(pdu: &[u8], io_channel: u16) -> Option<u16> {
    // TPKT version 3: an X.224 frame (fast-path frames have their action bits clear).
    (pdu.first() == Some(&3)).then(|| host_channel(ironrdp_pdu::Action::X224, pdu)).flatten().filter(|&c| c != io_channel)
}

/// The static channel a host PDU is on (X.224 data indications), if any.
fn host_channel(action: ironrdp_pdu::Action, frame: &[u8]) -> Option<u16> {
    (action == ironrdp_pdu::Action::X224).then(|| ironrdp_pdu::mcs::decode_send_data_indication(frame).ok().map(|d| d.channel_id)).flatten()
}

impl Bridge {
    /// Waves from the host: to the viewer when it has sound on and the outbox has room
    /// (else dropped, so the picture never waits for sound).
    fn sound_events(&mut self) -> io::Result<()> {
        let Some(s) = &mut self.sound else { return Ok(()) };
        let events = std::mem::take(&mut *s.events.lock().unwrap());
        let mut out = Vec::new();
        for e in events {
            match e {
                SoundEvent::Wave(pcm) if s.on && self.out.room() => s.wave(&pcm, Instant::now(), &mut out),
                SoundEvent::Wave(_) => {}
                SoundEvent::Close => s.end(&mut out),
            }
        }
        if out.is_empty() { Ok(()) } else { self.out.send(out) }
    }

    /// End a stream that has had no sound for a while (the viewer's player can rest).
    fn sound_tick(&mut self) -> io::Result<()> {
        let Some(s) = self.sound.as_mut().filter(|s| s.playing && s.last_data.elapsed() >= crate::audio::END_AFTER) else { return Ok(()) };
        let mut out = Vec::new();
        s.end(&mut out);
        self.out.send(out)
    }

    fn sound_op(&mut self, op: crate::audio::Op) -> io::Result<()> {
        use crate::audio::Op;
        let Some(s) = &mut self.sound else { return Ok(()) };
        let mut out = Vec::new();
        match op {
            Op::Format(f) if f.valid() => s.conv = crate::audio::Converter::new(f),
            Op::Format(f) => crate::log!("rdp sound: format not supported: {f:?}"),
            // (Only after the confirmation, as the extension says.)
            Op::Enable => s.on = s.confirmed && s.wants,
            Op::Disable => {
                s.on = false;
                s.end(&mut out);
            }
        }
        if out.is_empty() { Ok(()) } else { self.out.send(out) }
    }

    /// Sound failed: end the viewer's stream and drop sound for the session.
    fn sound_off(&mut self) -> io::Result<()> {
        let Some(mut s) = self.sound.take() else { return Ok(()) };
        let mut out = Vec::new();
        s.end(&mut out);
        if out.is_empty() { Ok(()) } else { self.out.send(out) }
    }
}

// ---------------------------------------------------------------- clipboard

/// A host PDU, for the clipboard channel's sake.
#[derive(Debug, PartialEq, Clone, Copy)]
enum ClipChunk {
    /// Not on the clipboard channel: errors are the session's.
    Other,
    /// A clipboard channel chunk: its errors only turn the clipboard off.
    Clip,
    /// Part of a clipboard message too big to pass on (or the clipboard is off): dropped
    /// unread, so it is never assembled in memory.
    Skip,
    /// The host's chunks ran past the channel's limit: the channel fails (dropped unread).
    Overflow,
}

/// One channel's chunks on their way to the session, which assembles a message until its
/// last chunk (whatever its first one said, and ignoring later first chunks).
#[derive(Debug, Default)]
struct ChanGuard {
    /// Bytes passed since the last chunk that ended a message.
    passed: u64,
    /// The message arriving is being skipped (declared too big).
    skipping: bool,
}

impl ChanGuard {
    /// Sort a chunk (an MCS data indication's user data) of a channel taking messages of up
    /// to `max` bytes: one declared bigger is skipped from its first chunk to its last, and
    /// chunks passed beyond `max` without a last one fail the channel.
    fn sort(&mut self, max: u64, user_data: &[u8], what: &str) -> ClipChunk {
        let Some(h) = user_data.get(..8) else { return ClipChunk::Clip };
        let (len, flags) = (u32::from_le_bytes([h[0], h[1], h[2], h[3]]), u32::from_le_bytes([h[4], h[5], h[6], h[7]]));
        if flags & CHANNEL_FLAG_FIRST != 0 && !self.skipping && u64::from(len) > max {
            crate::log!("rdp {what}: skipping a {len}-byte message from the host (too big to pass on)");
            self.skipping = true;
        }
        if self.skipping {
            if flags & CHANNEL_FLAG_LAST != 0 {
                self.skipping = false;
            }
            return ClipChunk::Skip;
        }
        self.passed += (user_data.len() - 8) as u64;
        if self.passed > max {
            return ClipChunk::Overflow;
        }
        if flags & CHANNEL_FLAG_LAST != 0 {
            self.passed = 0;
        }
        ClipChunk::Clip
    }
}

/// The largest clipboard channel message taken in: the text the viewer can get (CLIP_MAX
/// bytes of UTF-8, with LF line ends) as Windows sends it, UTF-16 with CRLF, is at most four
/// times as long (a 1-byte LF is 4 bytes of CR LF), plus the message's own header.
const CLIP_PDU_MAX: u64 = 4 * CLIP_MAX as u64 + 64;

/// CHANNEL_PDU_HEADER flags (MS-RDPBCGR 2.2.6.1.1).
const CHANNEL_FLAG_FIRST: u32 = 1;
const CHANNEL_FLAG_LAST: u32 = 2;

/// The largest sound channel message taken in (RDPSND waves and format lists, RDPDR's
/// device messages are a few KB).
const SOUND_PDU_MAX: u64 = 1 << 20;
/// The largest RDPDR message taken in: the drive's writes (Windows writes a file in pieces
/// far smaller), and its other requests.
const RDPDR_PDU_MAX: u64 = 16 << 20;
/// The name the PC shows the shared folder under.
const DRIVE_NAME: &str = "Itda";

/// Sort a host PDU before the session sees it. A clipboard message comes in chunks; the
/// first one gives its whole length, so one too big is skipped from that chunk to its last.
/// `on`: the clipboard still works (after a failure its channel is dropped unread).
fn clip_chunk(channel: Option<u16>, on: bool, guard: &mut ChanGuard, action: ironrdp_pdu::Action, frame: &[u8]) -> ClipChunk {
    let Some(channel) = channel.filter(|_| action == ironrdp_pdu::Action::X224) else { return ClipChunk::Other };
    let Ok(data) = ironrdp_pdu::mcs::decode_send_data_indication(frame) else { return ClipChunk::Other };
    if data.channel_id != channel {
        return ClipChunk::Other;
    }
    if !on {
        return ClipChunk::Skip;
    }
    guard.sort(CLIP_PDU_MAX, &data.user_data, "clipboard")
}

/// The same for the sound channels (`guards`: theirs, by channel id); Other when the PDU
/// isn't on one.
fn sound_chunk(guards: &mut [(u16, ChanGuard, u64)], on: bool, action: ironrdp_pdu::Action, frame: &[u8]) -> ClipChunk {
    if guards.is_empty() || action != ironrdp_pdu::Action::X224 {
        return ClipChunk::Other;
    }
    let Ok(data) = ironrdp_pdu::mcs::decode_send_data_indication(frame) else { return ClipChunk::Other };
    let Some((_, guard, max)) = guards.iter_mut().find(|(c, _, _)| *c == data.channel_id) else { return ClipChunk::Other };
    if !on {
        return ClipChunk::Skip;
    }
    guard.sort(*max, &data.user_data, "device")
}

#[derive(Debug)]
enum Processed {
    Outputs(Vec<ActiveStageOutput>),
    Skipped,
    /// The clipboard channel failed (the session goes on without it).
    ChannelFailed(String),
}

/// Run one host PDU through the session.
fn process_pdu(stage: &mut ActiveStage, image: &mut DecodedImage, chunk: ClipChunk, action: ironrdp_pdu::Action, frame: &[u8]) -> io::Result<Processed> {
    match chunk {
        ClipChunk::Skip => return Ok(Processed::Skipped),
        ClipChunk::Overflow => return Ok(Processed::ChannelFailed("the host's message ran past its limit".into())),
        _ => {}
    }
    match stage.process(image, action, frame) {
        Ok(outs) => Ok(Processed::Outputs(outs)),
        Err(e) if chunk == ClipChunk::Clip => Ok(Processed::ChannelFailed(e.to_string())),
        Err(e) => Err(io::Error::other(format!("RDP: {e}"))),
    }
}

/// What the clipboard channel reported; the bridge acts on it after each RDP PDU (the
/// channel's backend can't send anything itself).
#[derive(Debug)]
enum ClipEvent {
    /// The host is ready for our first format list (sent with our capabilities).
    FormatListWanted,
    /// The host accepted it: copies can go both ways now.
    Ready,
    /// Something was copied on the host; `true` when it has text.
    RemoteCopy(bool),
    /// The host is pasting what the viewer copied, in this format.
    DataRequest(ClipboardFormatId),
    /// The text asked for (None: the host couldn't give it).
    Data(Option<String>),
}

type ClipEvents = Arc<Mutex<Vec<ClipEvent>>>;

#[derive(Debug)]
struct ClipBackend(ClipEvents);
ironrdp_core::impl_as_any!(ClipBackend);

impl ClipBackend {
    fn push(&self, e: ClipEvent) {
        self.0.lock().unwrap().push(e);
    }
}

impl CliprdrBackend for ClipBackend {
    fn temporary_directory(&self) -> &str {
        // Only for files, which aren't offered.
        ".cliprdr"
    }
    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
    }
    fn on_ready(&mut self) {
        self.push(ClipEvent::Ready);
    }
    fn on_request_format_list(&mut self) {
        self.push(ClipEvent::FormatListWanted);
    }
    fn on_process_negotiated_capabilities(&mut self, _: ClipboardGeneralCapabilityFlags) {}
    fn on_remote_copy(&mut self, formats: &[ClipboardFormat]) {
        self.push(ClipEvent::RemoteCopy(formats.iter().any(|f| f.id == ClipboardFormatId::CF_UNICODETEXT)));
    }
    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.push(ClipEvent::DataRequest(request.format));
    }
    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let text = (!response.is_error()).then(|| response.to_unicode_string().ok()).flatten();
        self.push(ClipEvent::Data(text));
    }
    fn on_file_contents_request(&mut self, _: FileContentsRequest) {}
    fn on_file_contents_response(&mut self, _: FileContentsResponse<'_>) {}
    fn on_lock(&mut self, _: LockDataId) {}
    fn on_unlock(&mut self, _: LockDataId) {}
}

struct Clip {
    events: ClipEvents,
    /// The host accepted our first format list.
    ready: bool,
    /// The viewer speaks the Extended Clipboard (UTF-8); else classic Latin-1 CutText.
    ext: bool,
    /// The viewer's last text, offered to the host (what it pastes).
    local: Option<String>,
    /// The text both sides hold now, whichever copied it last: what isn't sent again (the
    /// other side's own text coming back). A text copied again after a different one goes.
    shared: Option<String>,
}

impl Clip {
    fn new(events: ClipEvents) -> Clip {
        Clip { events, ready: false, ext: false, local: None, shared: None }
    }
}

/// Turn the clipboard off for the session; what the viewer is told, if anything. A viewer
/// offered the Extended Clipboard gets capabilities with no formats in its place (noVNC
/// takes new ones at any time), so it stops offering text into a channel that's gone;
/// a classic CutText viewer has nothing to withdraw (its text is dropped from now on).
fn clip_off(clip: &mut Option<Clip>) -> Option<Vec<u8>> {
    clip.take().filter(|c| c.ext).map(|_| rfb::clip_msg(CLIP_CAPS, &[]))
}

/// Text for Windows' CF_UNICODETEXT: CRLF line ends.
fn windows_text(t: &str) -> String {
    t.replace("\r\n", "\n").replace('\n', "\r\n")
}

impl Bridge {
    /// Run a clipboard channel request and send what it produced to the host. A clipboard
    /// failure is logged, not fatal: the screen keeps going.
    fn clip_send(&mut self, f: impl FnOnce(&mut CliprdrClient) -> ironrdp_pdu::PduResult<CliprdrSvcMessages<ironrdp_cliprdr::Client>>) -> io::Result<()> {
        let Some(c) = self.stage.get_svc_processor_mut::<CliprdrClient>() else { return Ok(()) };
        let frame = match f(c) {
            Ok(m) => self.stage.process_svc_processor_messages(m).map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        match frame {
            Ok(frame) => self.framed.write_all(&frame),
            Err(e) => {
                crate::log!("rdp clipboard: {e}");
                Ok(())
            }
        }
    }

    /// The formats the viewer's text offers the host (none before it copied anything).
    fn clip_formats(&self) -> Vec<ClipboardFormat> {
        match self.clip.as_ref().and_then(|c| c.local.as_ref()) {
            Some(_) => vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)],
            None => Vec::new(),
        }
    }

    /// Act on what the clipboard channel reported.
    fn clip_events(&mut self) -> io::Result<()> {
        let Some(c) = &self.clip else { return Ok(()) };
        let events = std::mem::take(&mut *c.events.lock().unwrap());
        for e in events {
            match e {
                ClipEvent::FormatListWanted => {
                    let formats = self.clip_formats();
                    self.clip_send(|c| c.initiate_copy(&formats))?;
                }
                ClipEvent::Ready => {
                    let Some(c) = &mut self.clip else { continue };
                    c.ready = true;
                    // The viewer copied while the channel was starting: offer it now.
                    let formats = self.clip_formats();
                    if !formats.is_empty() {
                        self.clip_send(|c| c.initiate_copy(&formats))?;
                    }
                }
                ClipEvent::RemoteCopy(text) => {
                    // Before the channel is up, the host only tells what it held already
                    // (and our first format list replaces it): nothing the user copied for
                    // the viewer. The share server doesn't send its old clipboard either.
                    if text && self.clip.as_ref().is_some_and(|c| c.ready) {
                        self.clip_send(|c| c.initiate_paste(ClipboardFormatId::CF_UNICODETEXT))?;
                    }
                }
                ClipEvent::DataRequest(format) => {
                    let text = self.clip.as_ref().and_then(|c| c.local.clone()).filter(|_| format == ClipboardFormatId::CF_UNICODETEXT);
                    let response: OwnedFormatDataResponse = match text {
                        Some(t) => FormatDataResponse::new_unicode_string(&windows_text(&t)),
                        None => FormatDataResponse::new_error(),
                    };
                    self.clip_send(|c| c.submit_format_data(response))?;
                }
                ClipEvent::Data(text) => {
                    let Some(c) = &mut self.clip else { continue };
                    let Some(t) = text.map(|t| t.replace("\r\n", "\n")).filter(|t| !t.is_empty() && t.len() <= CLIP_MAX as usize) else { continue };
                    if c.shared.as_ref() == Some(&t) {
                        continue; // the viewer has it already
                    }
                    let m = if c.ext { rfb::clip_provide(&t) } else { rfb::cut_text_latin1(&t) };
                    c.shared = Some(t);
                    self.out.send(m)?;
                }
            }
        }
        Ok(())
    }

    /// The viewer copied text: offer it to the host (now, or with the first format list).
    fn clip_from_viewer(&mut self, text: String) -> io::Result<()> {
        let Some(c) = &mut self.clip else { return Ok(()) };
        let text = text.replace("\r\n", "\n");
        if c.shared.as_ref() == Some(&text) {
            return Ok(()); // the host's own text coming back, or nothing new
        }
        c.local = Some(text.clone());
        c.shared = Some(text);
        if !c.ready {
            return Ok(());
        }
        let formats = self.clip_formats();
        self.clip_send(|c| c.initiate_copy(&formats))
    }

    /// The viewer's Extended Clipboard message.
    fn clip_ext(&mut self, d: &[u8]) -> io::Result<()> {
        let Some(c) = &self.clip else { return Ok(()) };
        let Some(flags) = d.get(..4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])) else { return Ok(()) };
        let reply = if flags & CLIP_CAPS != 0 {
            None
        } else if flags & CLIP_REQUEST != 0 && flags & CLIP_TEXT != 0 {
            c.shared.as_deref().map(rfb::clip_provide)
        } else if flags & CLIP_PEEK != 0 {
            Some(rfb::clip_msg(CLIP_NOTIFY | if c.shared.is_some() { CLIP_TEXT } else { 0 }, &[]))
        } else if flags & CLIP_NOTIFY != 0 {
            (flags & CLIP_TEXT != 0).then(|| rfb::clip_msg(CLIP_REQUEST | CLIP_TEXT, &[]))
        } else if flags & CLIP_PROVIDE != 0 && flags & CLIP_TEXT != 0 {
            if let Some(t) = rfb::clip_text(&d[4..]) {
                return self.clip_from_viewer(t);
            }
            None
        } else {
            None
        };
        match reply {
            Some(m) => self.out.send(m),
            None => Ok(()),
        }
    }
}

/// Rectangle (x, y, w, h) of a BgrX32 image `w` pixels wide into `cur` as 0x00RRGGBB.
fn to_rgb(img: &[u8], w: usize, cur: &mut [u32], (x, y, rw, rh): (usize, usize, usize, usize)) {
    for row in y..y + rh {
        let a = row * w + x;
        for (d, p) in cur[a..a + rw].iter_mut().zip(img[a * 4..(a + rw) * 4].chunks_exact(4)) {
            *d = u32::from_le_bytes([p[0], p[1], p[2], 0]);
        }
    }
}

/// An RDP pointer (RGBA, straight alpha) as an RFB cursor.
fn rdp_cursor(p: &DecodedPointer) -> Cursor {
    let px = p.bitmap_data.chunks_exact(4).map(|c| u32::from_be_bytes([c[3], c[0], c[1], c[2]])).collect();
    Cursor { w: p.width, h: p.height, hx: p.hotspot_x, hy: p.hotspot_y, px }
}

/// Windows' default arrow, for "use the system pointer".
fn arrow() -> Cursor {
    const ART: [&str; 17] = [
        "X..........",
        "XX.........",
        "X#X........",
        "X##X.......",
        "X###X......",
        "X####X.....",
        "X#####X....",
        "X######X...",
        "X#######X..",
        "X########X.",
        "X#####XXXXX",
        "X##X##X....",
        "X#X.X##X...",
        "XX..X##X...",
        "X....X##X..",
        ".....X##X..",
        "......XX...",
    ];
    let px = ART.iter().flat_map(|r| r.bytes()).map(|b| match b {
        b'#' => 0xffff_ffff,
        b'X' => 0xff00_0000,
        _ => 0,
    }).collect();
    Cursor { w: 11, h: 17, hx: 0, hy: 0, px }
}

// ---------------------------------------------------------------- keyboard

#[derive(Clone, Copy)]
enum Pressed {
    Scan(u8, bool),
    Unicode(u16),
}

#[derive(Default)]
struct Keys {
    /// keysym → what we sent for it, so the release matches.
    down: HashMap<u32, Pressed>,
}

impl Keys {
    fn key(&mut self, down: bool, sym: u32) -> Vec<FastPathInputEvent> {
        if !down {
            return self.down.remove(&sym).map(|p| vec![event(p, false)]).unwrap_or_default();
        }
        let p = if let Some((sc, ext)) = special(sym) {
            Pressed::Scan(sc, ext)
        } else if (0xfd00..=0xffff).contains(&sym) {
            // Another function key, not the character with its number (AltGr, 0xfe03, too: what
            // it types arrives as its own character).
            return Vec::new();
        } else {
            let Some(ch) = crate::keysym::typed(sym) else { return Vec::new() };
            match us_scancode(ch) {
                // Shortcuts (Ctrl+C, Alt+F…) and space need real keys, not characters.
                Some(sc) if ch == ' ' || self.modifiers_held() => Pressed::Scan(sc, false),
                _ => {
                    let mut b = [0u16; 2];
                    let s = ch.encode_utf16(&mut b);
                    if s.len() != 1 {
                        // Outside the BMP: the surrogate pair as one keystroke.
                        return s.iter().flat_map(|&u| [event(Pressed::Unicode(u), true), event(Pressed::Unicode(u), false)]).collect();
                    }
                    Pressed::Unicode(s[0])
                }
            }
        };
        self.down.insert(sym, p);
        vec![event(p, true)]
    }

    fn modifiers_held(&self) -> bool {
        self.down.values().any(|p| matches!(p, Pressed::Scan(0x1d | 0x38, _) | Pressed::Scan(0x5b | 0x5c, true)))
    }
}

fn event(p: Pressed, down: bool) -> FastPathInputEvent {
    let up = if down { KeyboardFlags::empty() } else { KeyboardFlags::RELEASE };
    match p {
        Pressed::Scan(sc, ext) => FastPathInputEvent::KeyboardEvent(if ext { up | KeyboardFlags::EXTENDED } else { up }, sc),
        Pressed::Unicode(u) => FastPathInputEvent::UnicodeKeyboardEvent(up, u),
    }
}

/// X11 keysym → (set-1 scancode, extended) for keys that are not characters.
fn special(sym: u32) -> Option<(u8, bool)> {
    const KP: [u8; 10] = [0x52, 0x4f, 0x50, 0x51, 0x4b, 0x4c, 0x4d, 0x47, 0x48, 0x49];
    Some(match sym {
        0xff08 => (0x0e, false), // BackSpace
        0xff09 => (0x0f, false), // Tab
        0xff0d => (0x1c, false), // Return
        0xff8d => (0x1c, true),  // KP_Enter
        0xff14 => (0x46, false), // Scroll_Lock
        0xff1b => (0x01, false), // Escape
        0xffff => (0x53, true),  // Delete
        0xff50 => (0x47, true),  // Home
        0xff51 => (0x4b, true),  // Left
        0xff52 => (0x48, true),  // Up
        0xff53 => (0x4d, true),  // Right
        0xff54 => (0x50, true),  // Down
        0xff55 => (0x49, true),  // Prior
        0xff56 => (0x51, true),  // Next
        0xff57 => (0x4f, true),  // End
        0xff61 => (0x37, true),  // Print
        0xff63 => (0x52, true),  // Insert
        0xff67 => (0x5d, true),  // Menu
        0xff7f => (0x45, false), // Num_Lock
        0xff31 => (0x72, false), // Hangul
        0xff34 => (0x71, false), // Hangul_Hanja
        0xffaa => (0x37, false), // KP_Multiply
        0xffab => (0x4e, false), // KP_Add
        0xffad => (0x4a, false), // KP_Subtract
        0xffae => (0x53, false), // KP_Decimal
        0xffaf => (0x35, true),  // KP_Divide
        0xffb0..=0xffb9 => (KP[(sym - 0xffb0) as usize], false),
        0xffbe..=0xffc7 => (0x3b + (sym - 0xffbe) as u8, false), // F1–F10
        0xffc8 => (0x57, false),                                  // F11
        0xffc9 => (0x58, false),                                  // F12
        0xffe1 => (0x2a, false),                                  // Shift_L
        0xffe2 => (0x36, false),                                  // Shift_R
        0xffe3 => (0x1d, false),                                  // Control_L
        0xffe4 => (0x1d, true),                                   // Control_R
        0xffe5 => (0x3a, false),                                  // Caps_Lock
        0xffe7 | 0xffe9 => (0x38, false),                         // Meta_L, Alt_L
        0xffe8 | 0xffea => (0x38, true),                          // Meta_R, Alt_R
        0xffeb => (0x5b, true),                                   // Super_L
        0xffec => (0x5c, true),                                   // Super_R
        0xff7e => (0x38, false),                                  // Mode_switch: a Mac's left ⌥, as noVNC sends it
        // The number pad with NumLock off.
        0xff95 => (0x47, false),
        0xff96 => (0x4b, false),
        0xff97 => (0x48, false),
        0xff98 => (0x4d, false),
        0xff99 => (0x50, false),
        0xff9a => (0x49, false),
        0xff9b => (0x51, false),
        0xff9c => (0x4f, false),
        0xff9d => (0x4c, false),
        0xff9e => (0x52, false),
        0xff9f => (0x53, false),
        _ => return None,
    })
}

/// The US-layout key that types `ch` (shifted symbols map to their key).
fn us_scancode(ch: char) -> Option<u8> {
    const ROW_Q: &[u8] = b"qwertyuiop";
    const ROW_A: &[u8] = b"asdfghjkl";
    const ROW_Z: &[u8] = b"zxcvbnm";
    let c = ch.to_ascii_lowercase();
    if !c.is_ascii() {
        return None;
    }
    let b = c as u8;
    let pos = |row: &[u8]| row.iter().position(|&x| x == b).map(|i| i as u8);
    Some(match b {
        b'a'..=b'z' => pos(ROW_Q).map(|i| 0x10 + i).or_else(|| pos(ROW_A).map(|i| 0x1e + i)).or_else(|| pos(ROW_Z).map(|i| 0x2c + i))?,
        b'1'..=b'9' => 0x02 + (b - b'1'),
        b'0' => 0x0b,
        b'!' => 0x02,
        b'@' => 0x03,
        b'#' => 0x04,
        b'$' => 0x05,
        b'%' => 0x06,
        b'^' => 0x07,
        b'&' => 0x08,
        b'*' => 0x09,
        b'(' => 0x0a,
        b')' => 0x0b,
        b'-' | b'_' => 0x0c,
        b'=' | b'+' => 0x0d,
        b'[' | b'{' => 0x1a,
        b']' | b'}' => 0x1b,
        b';' | b':' => 0x27,
        b'\'' | b'"' => 0x28,
        b'`' | b'~' => 0x29,
        b'\\' | b'|' => 0x2b,
        b',' | b'<' => 0x33,
        b'.' | b'>' => 0x34,
        b'/' | b'?' => 0x35,
        b' ' => 0x39,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    /// A server (or anyone in the middle) answering with plain TLS instead of NLA gets no TLS
    /// handshake, so no logon info with the password: the client stops at the confirm.
    #[test]
    fn refuses_a_downgrade_to_tls_without_nla() {
        use std::io::Read;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut req = [0u8; 4];
            c.read_exact(&mut req).unwrap();
            let mut rest = vec![0u8; u16::from_be_bytes([req[2], req[3]]) as usize - 4];
            c.read_exact(&mut rest).unwrap();
            // The request offers HYBRID (2) | HYBRID_EX (8), not SSL (1).
            let offered = u32::from_le_bytes(rest[rest.len() - 4..].try_into().unwrap());
            // TPKT + X.224 Connection Confirm + RDP_NEG_RSP selecting PROTOCOL_SSL.
            c.write_all(&[3, 0, 0, 19, 14, 0xd0, 0, 0, 0x12, 0x34, 0, 2, 0, 8, 0, 1, 0, 0, 0]).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut next = Vec::new();
            let _ = c.read_to_end(&mut next);
            (offered, next)
        });
        let e = open(&format!("127.0.0.1:{port}"), "me", "secret", None, true, false, None, |_| panic!("TLS-only negotiation reached key verification")).err().expect("a TLS-only server must be refused");
        assert!(e.to_string().contains("NLA"), "{e}");
        let (offered, next) = server.join().unwrap();
        assert_eq!(offered & 1, 0, "plain TLS offered: {offered:#x}");
        assert!(offered & 2 != 0, "NLA not offered: {offered:#x}");
        assert!(next.is_empty(), "the client went on after the downgrade: {} bytes", next.len());
    }

    use super::*;

    /// Converting and comparing only damaged areas sends exactly what a full conversion and
    /// full comparison would, over random redraws (some skipped updates included).
    #[test]
    fn damage_tracks_full_diff() {
        let (w, h) = (200, 150);
        let mut img = vec![0u8; w * h * 4];
        let mut fr = Frames::default();
        let mut dmg = Damage::default();
        let mut seed = 9u64;
        let mut rnd = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        let pf = PixelFormat::parse(&PIXEL_FORMAT);
        let (mut a, mut b) = (Encoder::new(), Encoder::new());
        let (mut ua, mut ub) = (Update::default(), Update::default());
        let mut reference: Vec<u32> = Vec::new(); // what a full-frame bridge would have sent
        for step in 0..300 {
            for _ in 0..rnd(4) {
                let (x, y) = (rnd(w), rnd(h));
                let (rw, rh) = (1 + rnd(w - x), 1 + rnd(h - y));
                let c = rnd(5) as u8 * 50;
                for row in y..y + rh {
                    for p in img[(row * w + x) * 4..(row * w + x + rw) * 4].chunks_exact_mut(4) {
                        p.copy_from_slice(&[c, c / 2, 255 - c, 0x5a]);
                    }
                }
                dmg.add(x, y, rw, rh);
            }
            if step % 7 == 3 {
                continue; // window full: damage piles up
            }
            let full = fr.prev.len() != w * h || step % 50 == 0;
            let whole = fr.refresh(&img, w, h, &dmg, full);
            ua.start();
            a.changes(&mut ua, &fr.cur, &fr.prev, w, h, full, |x, y, tw, th| whole || dmg.hits(x, y, tw, th), &pf, false).unwrap();
            ua.finish();
            let mut now = vec![0u32; w * h];
            to_rgb(&img, w, &mut now, (0, 0, w, h));
            assert_eq!(fr.cur, now, "step {step}: cur mirrors the image");
            ub.start();
            let rfull = full || reference.len() != now.len();
            b.changes(&mut ub, &now, &reference, w, h, rfull, |_, _, _, _| true, &pf, false).unwrap();
            ub.finish();
            assert_eq!(ua.buf, ub.buf, "step {step}: same update as a full diff");
            fr.sent(w, &dmg, whole);
            dmg.clear();
            reference = now;
            assert_eq!(fr.prev, reference, "step {step}");
        }
    }

    /// End-to-end against a test RDP server: ITDA_RDP_TEST="host:port|user|pass".
    /// The server draws R = x & 255, G = y & 255, B = 0x80 on an 800x600 desktop.
    #[test]
    #[ignore]
    fn bridge_e2e() {
        let cfg = std::env::var("ITDA_RDP_TEST").expect("ITDA_RDP_TEST");
        let mut it = cfg.split('|');
        let (host, user, pass) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
        crate::log::init("rdptest");

        let e = open(host, user, "wrong-password", None, true, false, None, |_| Ok(())).err().expect("bad password must fail");
        assert_eq!(rfb::classify(&e), "auth", "{e}");
        // Another server key than the one expected: refused before the login.
        let e = open(host, user, pass, None, true, false, None, |_| Err(rfb::denied(tr!("rdp.keyChanged"))))
            .err().expect("a different server key must fail");
        assert!(e.to_string().contains("서버 키"), "{e}");

        let mut key = String::new();
        let raw = open(host, user, pass, None, true, false, None, |fingerprint| {
            key = fingerprint.into();
            Ok(())
        }).expect("open");
        assert_eq!(key.len(), 64);
        drop(raw);
        let raw = open(host, user, pass, None, true, false, None, |fingerprint| {
            assert_eq!(fingerprint, key);
            Ok(())
        }).expect("open with its own key");
        assert_eq!((raw.width, raw.height), (800, 600));
        assert_eq!(&raw.server_init[..4], &[3, 32, 2, 88]);
        assert_eq!(&raw.server_init[4..20], &PIXEL_FORMAT);
        let (mut r, mut w) = (raw.reader, raw.writer);
        // SetEncodings: Raw, Cursor, DesktopSize
        let mut m = vec![2, 0, 0, 3];
        for e in [0i32, ENC_CURSOR, ENC_DESKTOP_SIZE] {
            m.extend_from_slice(&e.to_be_bytes());
        }
        w.write_all(&m).unwrap();
        let mut fb = vec![0u32; 800 * 600];
        let want = |x: usize, y: usize| ((x & 255) << 16 | (y & 255) << 8 | 0x80) as u32;
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut incremental = 0u8;
        let mut cursor = false;
        // The test server sends RemoteFX (lossy): allow small colour error.
        let near = |fb: &[u32], x: usize, y: usize| {
            let (a, b) = (fb[y * 800 + x], want(x, y));
            (0..3).all(|i| ((a >> (8 * i)) & 255).abs_diff((b >> (8 * i)) & 255) <= 12)
        };
        let points = [(300, 50), (10, 10), (700, 500), (450, 300), (128, 590)];
        while !points.iter().all(|&(x, y)| near(&fb, x, y)) {
            assert!(Instant::now() < deadline, "pattern never arrived");
            w.write_all(&[3, incremental, 0, 0, 0, 0, 3, 32, 2, 88]).unwrap();
            incremental = 1;
            assert_eq!(rfb::rd_u8(&mut r).unwrap(), 0);
            rfb::rd_u8(&mut r).unwrap();
            for _ in 0..rfb::rd_u16(&mut r).unwrap() {
                let (x, y, rw, rh) = (rfb::rd_u16(&mut r).unwrap() as usize, rfb::rd_u16(&mut r).unwrap() as usize, rfb::rd_u16(&mut r).unwrap() as usize, rfb::rd_u16(&mut r).unwrap() as usize);
                match rfb::rd_u32(&mut r).unwrap() as i32 {
                    0 => {
                        for row in y..y + rh {
                            for col in x..x + rw {
                                let p = rfb::rd_vec(&mut r, 4).unwrap();
                                fb[row * 800 + col] = u32::from_le_bytes([p[0], p[1], p[2], 0]);
                            }
                        }
                    }
                    ENC_CURSOR => {
                        rfb::rd_vec(&mut r, rw * rh * 4 + rw.div_ceil(8) * rh).unwrap();
                        cursor = true;
                    }
                    other => panic!("unexpected encoding {other}"),
                }
            }
        }
        assert!(cursor, "pointer shape was not sent");
        // Input: 'a', Ctrl+C, a move and a left click, a wheel notch.
        let key = |down: u8, sym: u32| {
            let mut m = vec![4, down, 0, 0];
            m.extend_from_slice(&sym.to_be_bytes());
            m
        };
        for m in [key(1, 'a' as u32), key(0, 'a' as u32), key(1, 0xffe3), key(1, 'c' as u32), key(0, 'c' as u32), key(0, 0xffe3), key(1, 0xac00), key(0, 0xac00)] {
            w.write_all(&m).unwrap();
        }
        for (mask, x, y) in [(0u8, 10u16, 20u16), (1, 10, 20), (0, 10, 20), (8, 10, 20), (0, 10, 20)] {
            let mut m = vec![5, mask];
            m.extend_from_slice(&x.to_be_bytes());
            m.extend_from_slice(&y.to_be_bytes());
            w.write_all(&m).unwrap();
        }
        std::thread::sleep(Duration::from_millis(500));
        // Closing our end must end the RDP session too.
        w.shutdown(Shutdown::Both).unwrap();
        std::thread::sleep(Duration::from_millis(500));
    }

    /// Dynamic resolution against the test server in resize mode:
    /// ITDA_RDP_TEST="host:port|user|pass" with `rdpsrv <port> <user> <pass> resize`.
    #[test]
    #[ignore]
    fn bridge_resize() {
        let cfg = std::env::var("ITDA_RDP_TEST").expect("ITDA_RDP_TEST");
        let mut it = cfg.split('|');
        let (host, user, pass) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
        crate::log::init("rdptest");

        // (Windows starts at the size asked for here; the IronRDP test server keeps its own.)
        let raw = open(host, user, pass, Some((1001, 701)), true, false, None, |_| Ok(())).expect("open");
        let (w0, h0) = (raw.width as usize, raw.height as usize);
        let (mut r, mut w) = (raw.reader, raw.writer);
        let mut m = vec![2, 0, 0, 3];
        for e in [0i32, ENC_EXT_DESKTOP_SIZE, ENC_DESKTOP_SIZE] {
            m.extend_from_slice(&e.to_be_bytes());
        }
        w.write_all(&m).unwrap();
        // Read updates until an ExtendedDesktopSize arrives: (reason, status, w, h).
        let mut size = (w0, h0);
        let next_ext = |w: &mut TcpStream, r: &mut BufReader<Rx>, size: &mut (usize, usize)| -> (u16, u16, usize, usize) {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                assert!(Instant::now() < deadline, "no ExtendedDesktopSize");
                w.write_all(&[3, 1, 0, 0, 0, 0, (size.0 >> 8) as u8, size.0 as u8, (size.1 >> 8) as u8, size.1 as u8]).unwrap();
                assert_eq!(rfb::rd_u8(r).unwrap(), 0);
                rfb::rd_u8(r).unwrap();
                let mut found = None;
                for _ in 0..rfb::rd_u16(r).unwrap() {
                    let (x, y, rw, rh) = (rfb::rd_u16(r).unwrap(), rfb::rd_u16(r).unwrap(), rfb::rd_u16(r).unwrap() as usize, rfb::rd_u16(r).unwrap() as usize);
                    match rfb::rd_u32(r).unwrap() as i32 {
                        0 => {
                            rfb::rd_vec(r, rw * rh * 4).unwrap();
                        }
                        ENC_EXT_DESKTOP_SIZE => {
                            let n = rfb::rd_u8(r).unwrap() as usize;
                            rfb::rd_vec(r, 3 + n * 16).unwrap();
                            *size = (rw, rh);
                            found = Some((x, y, rw, rh));
                        }
                        other => panic!("unexpected encoding {other}"),
                    }
                }
                if let Some(f) = found {
                    return f;
                }
            }
        };
        let first = next_ext(&mut w, &mut r, &mut size);
        assert_eq!(first, (0, 0, w0, h0), "first update says resizing is possible");
        // SetDesktopSize 1281x800 → the host reactivates at 1280x800 (even width).
        let mut req = vec![251, 0];
        req.extend_from_slice(&1281u16.to_be_bytes());
        req.extend_from_slice(&800u16.to_be_bytes());
        req.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5, 0, 3, 32, 0, 0, 0, 0]);
        w.write_all(&req).unwrap();
        let done = next_ext(&mut w, &mut r, &mut size);
        assert_eq!(done, (1, 0, 1280, 800), "resized as asked");
        // Asking for the current size is answered at once.
        let mut req = vec![251, 0];
        req.extend_from_slice(&1280u16.to_be_bytes());
        req.extend_from_slice(&800u16.to_be_bytes());
        req.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5, 0, 3, 32, 0, 0, 0, 0]);
        w.write_all(&req).unwrap();
        assert_eq!(next_ext(&mut w, &mut r, &mut size), (1, 0, 1280, 800));
        w.shutdown(Shutdown::Both).unwrap();
    }

    #[test]
    fn host_port() {
        assert_eq!(split_endpoint("pc"), ("pc".into(), 3389));
        assert_eq!(split_endpoint("pc:3390"), ("pc".into(), 3390));
        assert_eq!(split_endpoint("[fe80::1]:3391"), ("fe80::1".into(), 3391));
        assert_eq!(split_endpoint("fe80::1"), ("fe80::1".into(), 3389));
        assert_eq!(split_endpoint("[2001:db8::a]"), ("2001:db8::a".into(), 3389));
        assert_eq!(split_endpoint("[fe80::1%en0]:3391"), ("fe80::1%en0".into(), 3391));
    }

    #[test]
    fn scancodes() {
        assert_eq!(us_scancode('a'), Some(0x1e));
        assert_eq!(us_scancode('Q'), Some(0x10));
        assert_eq!(us_scancode('m'), Some(0x32));
        assert_eq!(us_scancode('0'), Some(0x0b));
        assert_eq!(us_scancode('한'), None);
        assert_eq!(special(0xffc9), Some((0x58, false)));
        assert_eq!(special(0xffbe + 9), Some((0x44, false)));
        // A Mac's ⌥ and the number pad without NumLock typed 'ｾ' and 'ﾕ'.
        let mut k = Keys::default();
        for (sym, sc) in [(0xff7e, 0x38), (0xff95, 0x47), (0xff9f, 0x53)] {
            assert!(matches!(k.key(true, sym)[..], [FastPathInputEvent::KeyboardEvent(_, c)] if c == sc), "{sym:#x}");
            assert_eq!(k.key(false, sym).len(), 1);
        }
        assert!(k.key(true, 0xfe03).is_empty() && k.key(false, 0xfe03).is_empty());
        assert!(matches!(k.key(true, 0x0100_ff31)[..], [FastPathInputEvent::UnicodeKeyboardEvent(_, 0xff31)]));
        // А by its older number typed another character.
        assert!(matches!(k.key(true, 0x06e1)[..], [FastPathInputEvent::UnicodeKeyboardEvent(_, 0x0410)]));
    }

    #[test]
    fn clipboard_messages_from_the_viewer() {
        let (a, b) = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            (a, l.accept().unwrap().0)
        };
        let (tx, rx) = channel();
        std::thread::spawn(move || read_client(BufReader::new(b), tx));
        let mut w = a;
        // Classic ClientCutText (Latin-1), an Extended Clipboard Provide, one too big to keep.
        w.write_all(&[6, 0, 0, 0, 0, 0, 0, 5, b'c', b'a', b'f', 0xe9, b'!']).unwrap();
        let provide = rfb::clip_provide("안녕\n둘째 줄");
        w.write_all(&[6, 0, 0, 0]).unwrap();
        w.write_all(&provide[4..]).unwrap();
        let big = CLIP_MAX + 5;
        w.write_all(&[6, 0, 0, 0]).unwrap();
        w.write_all(&(-(big as i32)).to_be_bytes()).unwrap();
        w.write_all(&vec![0u8; big as usize]).unwrap();
        w.write_all(&[3, 1, 0, 0, 0, 0, 0, 10, 0, 10]).unwrap();
        match rx.recv().unwrap() {
            Msg::CutText(t) => assert_eq!(t, "café!"),
            other => panic!("{other:?}"),
        }
        match rx.recv().unwrap() {
            Msg::ClipExt(d) => {
                assert_eq!(u32::from_be_bytes(d[..4].try_into().unwrap()), CLIP_PROVIDE | CLIP_TEXT);
                assert_eq!(rfb::clip_text(&d[4..]).as_deref(), Some("안녕\n둘째 줄"));
            }
            other => panic!("{other:?}"),
        }
        // The oversized one was skipped whole: the next message reads correctly.
        assert!(matches!(rx.recv().unwrap(), Msg::Request { incremental: true }));
    }

    #[test]
    fn clipboard_text_forms() {
        assert_eq!(windows_text("a\nb\r\nc"), "a\r\nb\r\nc");
        assert_eq!(rfb::cut_text_latin1("café\r\n안"), [&[3u8, 0, 0, 0, 0, 0, 0, 6][..], b"caf\xe9\n?"].concat());
    }

    /// The clipboard failing withdraws what the viewer was offered: capabilities with no
    /// formats for an Extended Clipboard viewer, nothing for a classic one or none at all.
    #[test]
    fn clipboard_off_withdraws_the_viewer_offer() {
        let mut clip = Some(Clip::new(ClipEvents::default()));
        clip.as_mut().unwrap().ext = true;
        let m = clip_off(&mut clip).expect("an Extended Clipboard viewer is told");
        assert!(clip.is_none());
        assert_eq!(m, [&[3u8, 0, 0, 0][..], &(-4i32).to_be_bytes(), &CLIP_CAPS.to_be_bytes()].concat());
        let mut classic = Some(Clip::new(ClipEvents::default()));
        assert_eq!(clip_off(&mut classic), None);
        assert!(classic.is_none());
        assert_eq!(clip_off(&mut None), None);
    }

    /// A real session with the clipboard channel, fed host PDUs as pump does: one too big is
    /// skipped chunk by chunk without being assembled (and the channel works on), and a broken
    /// clipboard message turns the clipboard off instead of ending the session.
    #[test]
    fn clipboard_failures_and_oversized_text_spare_the_session() {
        use ironrdp_pdu::Action;
        use ironrdp_svc::{server_encode_svc_messages, StaticChannelSet, SvcMessage};
        const CLIP_ID: u16 = 1004;
        const USER: u16 = 1007;
        let events = ClipEvents::default();
        let mut channels = StaticChannelSet::new();
        channels.insert(CliprdrClient::new(Box::new(ClipBackend(events.clone()))));
        channels.attach_channel_id(std::any::TypeId::of::<CliprdrClient>(), CLIP_ID);
        let channel = channels.get_channel_id_by_type::<CliprdrClient>();
        assert_eq!(channel, Some(CLIP_ID));
        let mut stage = ActiveStageBuilder {
            static_channels: channels,
            user_channel_id: USER,
            io_channel_id: 1003,
            message_channel_id: None,
            share_id: 0,
            compression_type: None,
            enable_server_pointer: true,
            pointer_software_rendering: false,
        }
        .build();
        let mut image = DecodedImage::new(RdpPixelFormat::BgrX32, 64, 64);
        // The host's frames for one message on a channel, as they arrive (1600-byte chunks).
        let frames = |data: Vec<u8>, channel_id: u16| -> Vec<Vec<u8>> {
            let mut all = server_encode_svc_messages(vec![SvcMessage::from(data)], channel_id, USER).unwrap();
            let mut out = Vec::new();
            while !all.is_empty() {
                let n = ironrdp_pdu::find_size(&all).unwrap().unwrap().length;
                out.push(all.drain(..n).collect());
            }
            out
        };
        // As pump does: sort, process, and turn the clipboard off when it fails.
        let (mut guard, mut on) = (ChanGuard::default(), true);
        let mut run = |f: &[u8]| {
            let chunk = clip_chunk(channel, on, &mut guard, Action::X224, f);
            let out = process_pdu(&mut stage, &mut image, chunk, Action::X224, f).expect("the session goes on");
            if matches!(out, Processed::ChannelFailed(_)) {
                on = false;
            }
            (chunk, out, guard.skipping)
        };
        // CB_MONITOR_READY: the channel answers by asking for our format list.
        let monitor_ready = frames(vec![1u8, 0, 0, 0, 0, 0, 0, 0], CLIP_ID);

        // Too big to pass on: every chunk skipped, never assembled.
        let big = frames(vec![b'x'; CLIP_PDU_MAX as usize + 1], CLIP_ID);
        assert!(big.len() > 2);
        for (i, f) in big.iter().enumerate() {
            let (chunk, out, skipping) = run(f);
            assert_eq!(chunk, ClipChunk::Skip);
            assert!(matches!(out, Processed::Skipped));
            assert_eq!(skipping, i + 1 < big.len(), "skipping ends with the message's last chunk");
        }
        // The channel works on after it.
        let (chunk, out, _) = run(&monitor_ready[0]);
        assert_eq!(chunk, ClipChunk::Clip);
        assert!(matches!(out, Processed::Outputs(_)), "{out:?}");
        assert!(matches!(events.lock().unwrap().as_slice(), [ClipEvent::FormatListWanted]));

        // A clipboard message that doesn't decode: the clipboard fails, not the session…
        let broken = frames(vec![0xff, 0xff], CLIP_ID);
        assert_eq!(broken.len(), 1);
        let (chunk, out, _) = run(&broken[0]);
        assert_eq!(chunk, ClipChunk::Clip);
        assert!(matches!(out, Processed::ChannelFailed(_)), "{out:?}");
        // …and its channel is dropped unread from then on.
        let (chunk, out, _) = run(&monitor_ready[0]);
        assert_eq!(chunk, ClipChunk::Skip);
        assert!(matches!(out, Processed::Skipped));

        // Other channels and fast-path PDUs aren't the clipboard's.
        let other = frames(vec![1u8, 0, 0, 0, 0, 0, 0, 0], 1005);
        let mut skip = ChanGuard::default();
        assert_eq!(clip_chunk(channel, true, &mut skip, Action::X224, &other[0]), ClipChunk::Other);
        assert_eq!(clip_chunk(channel, false, &mut skip, Action::X224, &other[0]), ClipChunk::Other);
        assert_eq!(clip_chunk(channel, true, &mut skip, Action::FastPath, &broken[0]), ClipChunk::Other);
        assert_eq!(clip_chunk(None, true, &mut skip, Action::X224, &broken[0]), ClipChunk::Other);
        // Without the guard, the broken clipboard message would end the session.
        let mut stage2 = stage;
        let e = process_pdu(&mut stage2, &mut DecodedImage::new(RdpPixelFormat::BgrX32, 64, 64), ClipChunk::Other, Action::X224, &broken[0]);
        assert!(e.is_err(), "{e:?}");
    }

    /// The dominant frequency of interleaved stereo S16LE (left channel), by zero crossings.
    fn tone_hz(pcm: &[u8], rate: u32) -> f64 {
        let left: Vec<i16> = pcm.chunks_exact(4).map(|f| i16::from_le_bytes([f[0], f[1]])).collect();
        let ups = left.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
        ups as f64 * rate as f64 / left.len() as f64
    }

    #[test]
    fn channel_chunks_stay_within_the_limit() {
        let chunk = |len: u32, flags: u32, n: usize| [&len.to_le_bytes()[..], &flags.to_le_bytes(), &vec![0u8; n]].concat();
        const MAX: u64 = 100;
        let (first, last) = (CHANNEL_FLAG_FIRST, CHANNEL_FLAG_LAST);
        // Honest messages, one chunk or several, as many as come.
        let mut g = ChanGuard::default();
        for _ in 0..5 {
            assert_eq!(g.sort(MAX, &chunk(60, first | last, 60), "test"), ClipChunk::Clip);
            assert_eq!(g.sort(MAX, &chunk(100, first, 50), "test"), ClipChunk::Clip);
            assert_eq!(g.sort(MAX, &chunk(100, last, 50), "test"), ClipChunk::Clip);
        }
        // Declared too big: skipped to its last chunk, then the channel goes on.
        assert_eq!(g.sort(MAX, &chunk(500, first, 50), "test"), ClipChunk::Skip);
        assert_eq!(g.sort(MAX, &chunk(500, first, 50), "test"), ClipChunk::Skip, "a first chunk inside it doesn't end the skip");
        assert_eq!(g.sort(MAX, &chunk(500, last, 50), "test"), ClipChunk::Skip);
        assert_eq!(g.sort(MAX, &chunk(60, first | last, 60), "test"), ClipChunk::Clip);
        // A host that says 10 bytes and goes on sending: the channel fails at the limit…
        let mut g = ChanGuard::default();
        assert_eq!(g.sort(MAX, &chunk(10, first, 60), "test"), ClipChunk::Clip);
        assert_eq!(g.sort(MAX, &chunk(10, 0, 41), "test"), ClipChunk::Overflow);
        // …and new first chunks don't start the count over (the session keeps assembling).
        let mut g = ChanGuard::default();
        assert_eq!(g.sort(MAX, &chunk(60, first, 60), "test"), ClipChunk::Clip);
        assert_eq!(g.sort(MAX, &chunk(60, first, 60), "test"), ClipChunk::Overflow);
        // An overflow fails the channel without the session seeing the chunk.
        let mut stage = ActiveStageBuilder {
            static_channels: ironrdp_svc::StaticChannelSet::new(),
            user_channel_id: 1007,
            io_channel_id: 1003,
            message_channel_id: None,
            share_id: 0,
            compression_type: None,
            enable_server_pointer: true,
            pointer_software_rendering: false,
        }
        .build();
        let mut image = DecodedImage::new(RdpPixelFormat::BgrX32, 8, 8);
        let out = process_pdu(&mut stage, &mut image, ClipChunk::Overflow, ironrdp_pdu::Action::X224, &[0xff]).unwrap();
        assert!(matches!(out, Processed::ChannelFailed(_)), "{out:?}");
        // Sound's channels are sorted the same way, by their own ids.
        use ironrdp_svc::{server_encode_svc_messages, SvcMessage};
        let mut guards = vec![(1005u16, ChanGuard::default(), SOUND_PDU_MAX), (1006, ChanGuard::default(), RDPDR_PDU_MAX)];
        let wave = server_encode_svc_messages(vec![SvcMessage::from(vec![1u8; 40])], 1005, 1007).unwrap();
        assert_eq!(sound_chunk(&mut guards, true, ironrdp_pdu::Action::X224, &wave), ClipChunk::Clip);
        assert_eq!(sound_chunk(&mut guards, false, ironrdp_pdu::Action::X224, &wave), ClipChunk::Skip);
        let other = server_encode_svc_messages(vec![SvcMessage::from(vec![1u8; 40])], 1004, 1007).unwrap();
        assert_eq!(sound_chunk(&mut guards, true, ironrdp_pdu::Action::X224, &other), ClipChunk::Other);
        assert_eq!(sound_chunk(&mut [], true, ironrdp_pdu::Action::X224, &wave), ClipChunk::Other);
    }

    #[test]
    fn reactivation_leaves_other_channels_alone() {
        use ironrdp_svc::{server_encode_svc_messages, SvcMessage};
        let frame = |channel| server_encode_svc_messages(vec![SvcMessage::from(vec![1u8, 2, 3])], channel, 1007).unwrap();
        // A wave on the sound channel mid-reactivation goes to the session, not the sequence…
        assert_eq!(reactivation_aside(&frame(1005), 1003), Some(1005));
        // …the I/O channel's PDUs (the sequence's own) and fast-path frames don't.
        assert_eq!(reactivation_aside(&frame(1003), 1003), None);
        assert_eq!(reactivation_aside(&[0x00, 0x05, 1, 2, 3], 1003), None);
        assert_eq!(reactivation_aside(&[], 1003), None);
    }

    /// The host went to sleep between deactivating and reactivating: the wait ends, at once
    /// when the viewer leaves.
    #[test]
    fn a_reactivation_that_stalls_is_given_up() {
        #[derive(Debug)]
        struct Any;
        impl ironrdp_pdu::PduHint for Any {
            fn find_size(&self, _: &[u8]) -> ironrdp_core::DecodeResult<Option<(bool, usize)>> {
                Ok(None)
            }
        }
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let _silent = l.accept().unwrap();
        c.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut f = Framed::new(c);
            for (wait, gone) in [(Duration::from_millis(200), false), (Duration::from_secs(60), true)] {
                let _ = tx.send(read_pdu(&mut f, &Any, Instant::now() + wait, || gone).err().map(|e| e.kind()));
            }
        });
        for want in [io::ErrorKind::TimedOut, io::ErrorKind::BrokenPipe] {
            assert_eq!(rx.recv_timeout(Duration::from_secs(10)).expect("still waiting"), Some(want));
        }
    }

    /// Reasons as they arrive from a host: signing out, being taken over and an administrator's
    /// disconnect are final; a restart or a crash isn't.
    #[test]
    fn a_session_ended_on_purpose_is_told_apart() {
        use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ServerSetErrorInfoPdu};
        use GracefulDisconnectReason::{Other, ServerInitiated, UserInitiated};
        let code = |n: u32| {
            let pdu: ServerSetErrorInfoPdu = ironrdp_core::decode(&n.to_le_bytes()).unwrap();
            let info: ErrorInfo = pdu.0;
            ended(&Other(info.description()))
        };
        assert_eq!([0xb, 0xc].map(code), [Some(Ended::SignedOut); 2]);
        assert_eq!(code(0x5), Some(Ended::TakenOver));
        assert_eq!([0x1, 0x2, 0x3, 0x4].map(code), [Some(Ended::ByPc); 4]);
        assert_eq!([0x6, 0x10, 0x17, 0x18, 0x10c9].map(code), [None; 5]);
        assert_eq!(ended(&UserInitiated), Some(Ended::SignedOut));
        assert_eq!(ended(&ServerInitiated), None);
    }

    /// What a real Windows host says when it ends a session: `ITDA_RDP_TEST="host:port|user|-"`
    /// (the password on stdin). A second connection takes the first one over, then types
    /// `logoff` into Win+R there: use a test PC with nothing open.
    #[test]
    #[ignore]
    fn bridge_ended() {
        let cfg = std::env::var("ITDA_RDP_TEST").expect("ITDA_RDP_TEST");
        let mut it = cfg.split('|');
        let (host, user) = (it.next().unwrap(), it.next().unwrap());
        let mut pass = String::new();
        io::stdin().read_line(&mut pass).unwrap();
        crate::log::init("rdptest");
        let start = || {
            let mut raw = open(host, user, pass.trim_end_matches(['\r', '\n']), Some((800, 600)), false, false, None, |_| Ok(())).expect("open");
            raw.writer.write_all(&[3, 0, 0, 0, 0, 0, 3, 32, 2, 88]).unwrap();
            raw
        };
        // Reads until the bridge ends, then says why.
        let end = |mut raw: Raw| {
            raw.reader.get_ref().0.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
            let mut b = vec![0u8; 1 << 16];
            while raw.reader.read(&mut b).expect("still open after 60 s") > 0 {}
            raw.ended.unwrap().get().copied()
        };
        let first = start();
        std::thread::sleep(Duration::from_secs(8));
        let mut second = start();
        assert_eq!(end(first), Some(Ended::TakenOver));
        println!("taken over");
        std::thread::sleep(Duration::from_secs(8));
        let mut key = |down: bool, sym: u32| {
            let mut m = vec![4, down as u8, 0, 0];
            m.extend_from_slice(&sym.to_be_bytes());
            second.writer.write_all(&m).unwrap();
            std::thread::sleep(Duration::from_millis(60));
        };
        for (down, sym) in [(true, 0xffeb), (true, 'r' as u32), (false, 'r' as u32), (false, 0xffeb)] {
            key(down, sym);
        }
        std::thread::sleep(Duration::from_secs(3));
        for sym in "logoff".chars().map(|c| c as u32).chain([0xff0d]) {
            key(true, sym);
            key(false, sym);
        }
        assert_eq!(end(second), Some(Ended::SignedOut));
        println!("signed out");
    }

    #[test]
    fn host_sound_to_the_viewer() {
        // 0.5 s of a 440 Hz tone from the host (44.1 kHz stereo S16LE), in 20 ms waves.
        let pcm: Vec<u8> = (0..HOST_RATE / 2)
            .flat_map(|i| {
                let v = ((i as f64 * 440.0 * std::f64::consts::TAU / HOST_RATE as f64).sin() * 12000.0) as i16;
                [v.to_le_bytes(), v.to_le_bytes()].concat()
            })
            .collect();
        let mut snd = Sound::new(SoundEvents::default());
        let (mut out, now) = (Vec::new(), Instant::now());
        for w in pcm.chunks(HOST_RATE as usize / 50 * 4) {
            snd.wave(w, now, &mut out);
        }
        assert!(snd.playing);
        // Begin once, then data messages: 48 kHz stereo S16LE (the viewer's default format).
        assert_eq!(&out[..4], &[255, 1, 0, 1]);
        let (mut at, mut got) = (4, Vec::new());
        while at < out.len() {
            assert_eq!(&out[at..at + 4], &[255, 1, 0, 2]);
            let n = u32::from_be_bytes(out[at + 4..at + 8].try_into().unwrap()) as usize;
            got.extend_from_slice(&out[at + 8..at + 8 + n]);
            at += 8 + n;
        }
        let frames = got.len() / 4;
        assert!((23_900..=24_100).contains(&frames), "{frames} frames for 0.5 s at 48 kHz");
        let hz = tone_hz(&got, crate::audio::RATE);
        assert!((hz - 440.0).abs() < 5.0, "{hz} Hz");
        // A short pause is sent as it is, a longer silence isn't; the stream ends when asked.
        let mut quiet = Vec::new();
        for _ in 0..3 {
            quiet.clear();
            snd.wave(&vec![0u8; 4410 * 4], now, &mut quiet);
            assert_eq!(quiet[..4], [255, 1, 0, 2], "100 ms of a pause");
            assert!(quiet[24..].iter().all(|&b| b == 0)); // (after the step down from the tone)
        }
        quiet.clear();
        snd.wave(&vec![0u8; 4410 * 4], now, &mut quiet);
        assert!(quiet.is_empty());
        snd.end(&mut quiet);
        assert_eq!(quiet, [255, 1, 0, 0]);
        assert!(!snd.playing);
    }

    #[test]
    fn sound_requests_from_the_viewer() {
        let (a, b) = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            (a, l.accept().unwrap().0)
        };
        let (tx, rx) = channel();
        std::thread::spawn(move || read_client(BufReader::new(b), tx));
        let mut w = a;
        // QEMU Audio: set format (S16, stereo, 44100), enable; an extended key event (ignored).
        w.write_all(&[255, 1, 0, 2, 3, 2, 0, 0, 0xac, 0x44]).unwrap();
        w.write_all(&[255, 1, 0, 0]).unwrap();
        w.write_all(&[255, 0, 0, 1, 0, 0, 0, 0x61, 0, 0, 0, 0x1e]).unwrap();
        w.write_all(&[255, 1, 0, 1]).unwrap();
        use crate::audio::{Format, Op};
        assert!(matches!(rx.recv().unwrap(), Msg::Audio(Op::Format(Format { sample: 3, channels: 2, freq: 44_100 }))));
        assert!(matches!(rx.recv().unwrap(), Msg::Audio(Op::Enable)));
        assert!(matches!(rx.recv().unwrap(), Msg::Audio(Op::Disable)));
    }

    /// A Remote Desktop opened without sound, with the same tone playing as `bridge_audio`:
    /// the viewer asks for sound but gets no confirmation and no sound for 20 s, and the
    /// session works (updates keep coming). (Measure the PC's sent bytes meanwhile to see
    /// that no sound crosses the link.)
    #[test]
    #[ignore]
    fn bridge_no_sound() {
        let cfg = std::env::var("ITDA_RDP_TEST").expect("ITDA_RDP_TEST");
        let mut it = cfg.split('|');
        let (host, user, pass) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
        let mut stdin_pass = String::new();
        let pass = if pass == "-" {
            io::stdin().read_line(&mut stdin_pass).unwrap();
            stdin_pass.trim_end_matches(['\r', '\n'])
        } else {
            pass
        };
        crate::log::init("rdptest");
        let raw = open(host, user, pass, Some((800, 600)), false, false, None, |key| match std::env::var("ITDA_RDP_KEY") {
            Ok(want) if want != key => Err(rfb::denied(format!("server key {key}, expected {want}"))),
            _ => Ok(()),
        })
        .expect("open");
        let (mut r, mut w) = (raw.reader, raw.writer);
        r.get_ref().0.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let mut m = vec![2, 0, 0, 2];
        for e in [0i32, crate::audio::ENC_QEMU_AUDIO] {
            m.extend_from_slice(&e.to_be_bytes());
        }
        w.write_all(&m).unwrap();
        w.write_all(&[3, 0, 0, 0, 0, 0, 3, 32, 2, 88]).unwrap();
        w.write_all(&[255, 1, 0, 2, 3, 2, 0, 0, 0xbb, 0x80]).unwrap();
        w.write_all(&[255, 1, 0, 0]).unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        let mut updates = 0;
        println!("connected without sound");
        while Instant::now() < end {
            match rfb::rd_u8(&mut r).unwrap() {
                0 => {
                    rfb::rd_u8(&mut r).unwrap();
                    for _ in 0..rfb::rd_u16(&mut r).unwrap() {
                        let (_, _, rw, rh) = (rfb::rd_u16(&mut r).unwrap(), rfb::rd_u16(&mut r).unwrap(), rfb::rd_u16(&mut r).unwrap() as usize, rfb::rd_u16(&mut r).unwrap() as usize);
                        match rfb::rd_u32(&mut r).unwrap() as i32 {
                            0 => drop(rfb::rd_vec(&mut r, rw * rh * 4).unwrap()),
                            other => panic!("unexpected encoding {other} (no sound confirmation without sound)"),
                        }
                    }
                    updates += 1;
                    std::thread::sleep(Duration::from_millis(200));
                    w.write_all(&[3, 0, 0, 0, 0, 0, 3, 32, 2, 88]).unwrap();
                }
                3 => {
                    let b = rfb::rd_vec(&mut r, 7).unwrap();
                    rfb::rd_vec(&mut r, i32::from_be_bytes([b[3], b[4], b[5], b[6]]).unsigned_abs() as usize).unwrap();
                }
                t => panic!("unexpected message {t}"),
            }
        }
        println!("{updates} updates, no sound in 20 s");
        assert!(updates > 0);
        w.shutdown(Shutdown::Both).unwrap();
        std::thread::sleep(Duration::from_millis(500));
    }

    /// This Mac's folder as a drive on a real Windows host: `ITDA_RDP_TEST="host:port|user|-"`
    /// (the password on stdin; ITDA_RDP_KEY its key), and on that PC, in the session this user
    /// gets, scripts/fixtures/rdp-drive.ps1. The PC reads a text and a 3 MiB file from the
    /// drive, answers the text, copies the file back and writes the hash it read.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn bridge_drive() {
        use sha2::{Digest, Sha256};
        let cfg = std::env::var("ITDA_RDP_TEST").expect("ITDA_RDP_TEST");
        let mut it = cfg.split('|');
        let (host, user, pass) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
        let mut stdin_pass = String::new();
        let pass = if pass == "-" {
            io::stdin().read_line(&mut stdin_pass).unwrap();
            stdin_pass.trim_end_matches(['\r', '\n'])
        } else {
            pass
        };
        crate::log::init("rdptest");
        let dir = std::env::temp_dir().join(format!("itda-drive-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let nonce = format!("{:x}", Instant::now().elapsed().as_nanos() ^ std::process::id() as u128);
        std::fs::write(dir.join("to-pc.txt"), format!("ITDA-TO-PC {nonce} 한글")).unwrap();
        let big: Vec<u8> = (0..3u32 << 20).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        std::fs::write(dir.join("big.bin"), &big).unwrap();
        let raw = open(host, user, pass, Some((800, 600)), false, false, Some(dir.clone()), |key| match std::env::var("ITDA_RDP_KEY") {
            Ok(want) if want != key => Err(rfb::denied(format!("server key {key}, expected {want}"))),
            _ => Ok(()),
        })
        .expect("open");
        let (mut r, mut w) = (raw.reader, raw.writer);
        r.get_ref().0.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        w.write_all(&[2, 0, 0, 1, 0, 0, 0, 0]).unwrap();
        println!("connected with the drive at {}", dir.display());
        let deadline = Instant::now() + Duration::from_secs(150);
        while !dir.join("hash.txt").exists() {
            assert!(Instant::now() < deadline, "the PC didn't answer through the drive");
            w.write_all(&[3, 0, 0, 0, 0, 0, 3, 32, 2, 88]).unwrap();
            assert_eq!(rfb::rd_u8(&mut r).unwrap(), 0);
            rfb::rd_u8(&mut r).unwrap();
            for _ in 0..rfb::rd_u16(&mut r).unwrap() {
                let (_, _, rw, rh) = (rfb::rd_u16(&mut r).unwrap(), rfb::rd_u16(&mut r).unwrap(), rfb::rd_u16(&mut r).unwrap() as usize, rfb::rd_u16(&mut r).unwrap() as usize);
                assert_eq!(rfb::rd_u32(&mut r).unwrap(), 0);
                rfb::rd_vec(&mut r, rw * rh * 4).unwrap();
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        std::thread::sleep(Duration::from_millis(500));
        let answer = std::fs::read_to_string(dir.join("from-pc.txt")).unwrap();
        assert_eq!(answer, format!("PC-TO-ITDA {nonce} 한글"));
        let hash: String = Sha256::digest(&big).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(std::fs::read_to_string(dir.join("hash.txt")).unwrap(), hash, "what the PC read");
        assert!(std::fs::read(dir.join("back.bin")).unwrap() == big, "what the PC wrote back");
        assert!(!dir.join("made").exists(), "a folder the PC deleted");
        assert_eq!(std::fs::read_to_string(dir.join("kept").join("k.txt")).unwrap(), "kept");
        println!("text both ways; 3 MiB read by the PC (hash {}) and written back; folders made and deleted", &hash[..12]);
        w.shutdown(Shutdown::Both).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The host's sound with a real Windows host: `ITDA_RDP_TEST="host:port|user|-"` (the
    /// password on stdin; ITDA_RDP_KEY its key), and on that PC, in the session this user
    /// gets, a 440 Hz tone playing (scripts/fixtures/rdp-tone.ps1). Asks for 48 kHz stereo S16
    /// and needs a second of it at 440 Hz; then resizes the desktop twice while it plays (the
    /// host deactivates and reactivates with sound arriving) and needs another second.
    #[test]
    #[ignore]
    fn bridge_audio() {
        let cfg = std::env::var("ITDA_RDP_TEST").expect("ITDA_RDP_TEST");
        let mut it = cfg.split('|');
        let (host, user, pass) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
        let mut stdin_pass = String::new();
        let pass = if pass == "-" {
            io::stdin().read_line(&mut stdin_pass).unwrap();
            stdin_pass.trim_end_matches(['\r', '\n'])
        } else {
            pass
        };
        crate::log::init("rdptest");
        let raw = open(host, user, pass, Some((800, 600)), false, true, None, |key| match std::env::var("ITDA_RDP_KEY") {
            Ok(want) if want != key => Err(rfb::denied(format!("server key {key}, expected {want}"))),
            _ => Ok(()),
        })
        .expect("open");
        let (mut r, mut w) = (raw.reader, raw.writer);
        r.get_ref().0.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
        // SetEncodings: Raw and QEMU Audio; one full update request (it carries the audio
        // confirmation), then the format and Enable.
        let mut m = vec![2, 0, 0, 3];
        for e in [0i32, crate::audio::ENC_QEMU_AUDIO, ENC_EXT_DESKTOP_SIZE] {
            m.extend_from_slice(&e.to_be_bytes());
        }
        w.write_all(&m).unwrap();
        w.write_all(&[3, 0, 0, 0, 0, 0, 3, 32, 2, 88]).unwrap();
        let (mut confirmed, mut enabled, mut began) = (false, false, false);
        // Sound before the resizes, the sizes still to ask for, and sound after them.
        let (mut pcm, mut after) = (Vec::new(), Vec::new());
        let mut sizes = vec![(800u16, 600u16), (1024, 768)];
        let mut asked: Option<(u16, u16)> = None;
        let set_size = |w: &mut TcpStream, (sw, sh): (u16, u16)| {
            let mut req = vec![251, 0];
            req.extend_from_slice(&sw.to_be_bytes());
            req.extend_from_slice(&sh.to_be_bytes());
            req.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            req.extend_from_slice(&sw.to_be_bytes());
            req.extend_from_slice(&sh.to_be_bytes());
            req.extend_from_slice(&[0, 0, 0, 0]);
            w.write_all(&req).unwrap();
        };
        let deadline = Instant::now() + Duration::from_secs(120);
        while after.len() < 48_000 * 4 {
            assert!(Instant::now() < deadline, "no sound (confirmed {confirmed}, began {began}, {} + {} bytes, resizes left {})", pcm.len(), after.len(), sizes.len());
            match rfb::rd_u8(&mut r).unwrap() {
                0 => {
                    rfb::rd_u8(&mut r).unwrap();
                    for _ in 0..rfb::rd_u16(&mut r).unwrap() {
                        let (x, y, rw, rh) = (rfb::rd_u16(&mut r).unwrap(), rfb::rd_u16(&mut r).unwrap(), rfb::rd_u16(&mut r).unwrap() as usize, rfb::rd_u16(&mut r).unwrap() as usize);
                        match rfb::rd_u32(&mut r).unwrap() as i32 {
                            0 => drop(rfb::rd_vec(&mut r, rw * rh * 4).unwrap()),
                            crate::audio::ENC_QEMU_AUDIO => confirmed = true,
                            ENC_EXT_DESKTOP_SIZE => {
                                let n = rfb::rd_u8(&mut r).unwrap() as usize;
                                rfb::rd_vec(&mut r, 3 + n * 16).unwrap();
                                // (reason 1: our request; status 0: done)
                                if (x, y) == (1, 0) && asked.is_some_and(|a| (a.0 as usize, a.1 as usize) == (rw, rh)) {
                                    println!("resized to {rw}x{rh} with the tone playing");
                                    asked = None;
                                }
                            }
                            other => panic!("unexpected encoding {other}"),
                        }
                    }
                    if confirmed && !enabled {
                        w.write_all(&[255, 1, 0, 2, 3, 2, 0, 0, 0xbb, 0x80]).unwrap(); // S16, stereo, 48000
                        w.write_all(&[255, 1, 0, 0]).unwrap();
                        enabled = true;
                        println!("sound confirmed and enabled; waiting for the tone");
                    }
                    // Once the first second is in: the next size, when the last one is done.
                    if pcm.len() >= 48_000 * 4 && asked.is_none() {
                        if let Some(size) = sizes.pop() {
                            set_size(&mut w, size);
                            asked = Some(size);
                        }
                    }
                    w.write_all(&[3, 1, 0, 0, 0, 0, 4, 0, 3, 0]).unwrap();
                }
                3 => {
                    let b = rfb::rd_vec(&mut r, 7).unwrap();
                    rfb::rd_vec(&mut r, i32::from_be_bytes([b[3], b[4], b[5], b[6]]).unsigned_abs() as usize).unwrap();
                }
                255 => {
                    assert_eq!(rfb::rd_u8(&mut r).unwrap(), 1);
                    match rfb::rd_u16(&mut r).unwrap() {
                        1 => began = true,
                        0 => {}
                        2 => {
                            let n = rfb::rd_u32(&mut r).unwrap() as usize;
                            let data = rfb::rd_vec(&mut r, n).unwrap();
                            match (pcm.len() < 48_000 * 4, sizes.is_empty() && asked.is_none()) {
                                (true, _) => pcm.extend_from_slice(&data),
                                (false, true) => after.extend_from_slice(&data),
                                _ => {}
                            }
                        }
                        op => panic!("audio op {op}"),
                    }
                }
                t => panic!("unexpected message {t}"),
            }
        }
        assert!(began);
        // The steady middle of it (the tone starts and stops within the first data).
        for (when, pcm) in [("before", &pcm), ("after the resizes", &after)] {
            // (From a whole frame: 4 bytes each.)
            let hz = tone_hz(&pcm[pcm.len() / 16 * 4..], crate::audio::RATE);
            println!("received {} ms of sound {when} at {hz:.1} Hz", pcm.len() / 4 / 48);
            // Per 100 ms: the left channel's peak and rate (to tell silence or noise from a tone).
            let seg: Vec<String> = pcm.chunks(4 * 4800).map(|c| {
                let peak = c.chunks_exact(4).map(|f| i16::from_le_bytes([f[0], f[1]]).unsigned_abs()).max().unwrap_or(0);
                format!("{peak}@{:.0}", tone_hz(c, crate::audio::RATE))
            }).collect();
            println!("  {}", seg.join(" "));
            assert!((hz - 440.0).abs() < 10.0, "{when}: {hz} Hz");
        }
        w.shutdown(Shutdown::Both).unwrap();
        std::thread::sleep(Duration::from_millis(500));
    }

    /// Clipboard text both ways with a real Windows host:
    /// `ITDA_RDP_TEST="host:port|user|-"` (the password on stdin), and on that PC, in the
    /// session this user gets, something that answers clipboard text "ITDA-TO-PC <n> …" by
    /// copying "PC-TO-ITDA <n> …" (scripts/fixtures/rdp-clipboard-echo.ps1).
    #[test]
    #[ignore]
    fn bridge_clipboard() {
        let cfg = std::env::var("ITDA_RDP_TEST").expect("ITDA_RDP_TEST");
        let mut it = cfg.split('|');
        let (host, user, pass) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
        let mut stdin_pass = String::new();
        let pass = if pass == "-" {
            io::stdin().read_line(&mut stdin_pass).unwrap();
            stdin_pass.trim_end_matches(['\r', '\n'])
        } else {
            pass
        };
        crate::log::init("rdptest");
        // ITDA_RDP_KEY: the host's key fingerprint, read on the PC; refused before the login
        // (the password) if the server shows another key.
        let raw = open(host, user, pass, Some((1280, 800)), true, false, None, |key| match std::env::var("ITDA_RDP_KEY") {
            Ok(want) if want != key => Err(rfb::denied(format!("server key {key}, expected {want}"))),
            _ => Ok(()),
        })
        .expect("open");
        let (mut r, mut w) = (raw.reader, raw.writer);
        // SetEncodings: Raw and the Extended Clipboard. No update requests: only clipboard
        // messages come back.
        let mut m = vec![2, 0, 0, 2];
        for e in [0i32, ENC_EXT_CLIPBOARD] {
            m.extend_from_slice(&e.to_be_bytes());
        }
        w.write_all(&m).unwrap();
        r.get_ref().0.set_read_timeout(Some(Duration::from_secs(90))).unwrap();
        let mut next_clip = || -> (u32, Vec<u8>) {
            loop {
                let t = rfb::rd_u8(&mut r).expect("message from the bridge");
                assert_eq!(t, 3, "unexpected message {t}");
                let b = rfb::rd_vec(&mut r, 7).unwrap();
                let n = i32::from_be_bytes([b[3], b[4], b[5], b[6]]);
                let d = rfb::rd_vec(&mut r, n.unsigned_abs() as usize).unwrap();
                if n < 0 {
                    return (u32::from_be_bytes(d[..4].try_into().unwrap()), d[4..].to_vec());
                }
                panic!("classic CutText despite the Extended Clipboard: {:?}", String::from_utf8_lossy(&d));
            }
        };
        let (flags, _) = next_clip();
        assert!(flags & CLIP_CAPS != 0 && flags & CLIP_TEXT != 0, "capabilities first: {flags:#x}");
        // Twice the same text: a text copied again after the PC's answer must go again, and
        // the PC's answer (the same as before) must come back again.
        let nonce = std::process::id();
        for round in 1..=2 {
            let sent = format!("ITDA-TO-PC {nonce} 안녕하세요\n둘째 줄 ✓");
            let provide = rfb::clip_provide(&sent);
            w.write_all(&[6, 0, 0, 0]).unwrap();
            w.write_all(&provide[4..]).unwrap();
            println!("round {round}: sent {sent:?}; waiting for the PC's answer");
            let want = format!("PC-TO-ITDA {nonce} 안녕하세요\n둘째 줄 ✓");
            let deadline = Instant::now() + Duration::from_secs(90);
            loop {
                assert!(Instant::now() < deadline, "round {round}: no answer from the PC");
                let (flags, d) = next_clip();
                if flags & CLIP_PROVIDE != 0 {
                    let got = rfb::clip_text(&d).expect("provided text");
                    println!("round {round}: received {got:?}");
                    if got == want {
                        break;
                    }
                }
            }
        }
        w.shutdown(Shutdown::Both).unwrap();
        std::thread::sleep(Duration::from_millis(500));
    }
}
