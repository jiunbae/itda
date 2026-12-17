//! A folder of this Mac as a drive on the Remote Desktop PC (RDPDR drive redirection), for
//! the RDP bridge. IronRDP's native backend serves the files; it joins whatever path the PC
//! sends to the folder, so every path is checked here first: rooted (`\…`), no `.`/`..`
//! components, no alternate data streams, a directory query's pattern only `*`, and nothing
//! that resolves (through a symlink) outside the folder. The PC's reads and open handles are
//! capped, so it can't make this side allocate (or open) what it likes. Deleting follows the
//! PC's "delete pending" flag (and removes empty folders), and "supersede" replaces a file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::pdu::efs::{
    ClientDriveQueryDirectoryResponse, ClientDriveQueryInformationResponse, ClientDriveSetInformationResponse, CreateDisposition, DeviceControlRequest, DeviceCreateResponse, DeviceIoResponse, FileInformationClass, Information, NtStatus,
    ServerDeviceAnnounceResponse, ServerDriveIoRequest, ServerDriveQueryDirectoryRequest,
};
use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp_rdpdr::pdu::RdpdrPdu;
use ironrdp_rdpdr::RdpdrBackend;
use ironrdp_rdpdr_native::backend::NixRdpdrBackend;
use ironrdp_svc::SvcMessage;


/// The most one read may ask for (Windows asks for far less; past this a read returns less).
const READ_MAX: u32 = 8 << 20;
/// The most files and folders the PC may hold open at once (Explorer holds a handful).
const OPEN_MAX: usize = 32;

/// The folder shared: `~/Itda`, made if missing.
pub fn folder() -> std::io::Result<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_absolute()).ok_or_else(|| std::io::Error::other("no home folder"))?;
    let dir = home.join("Itda");
    std::fs::create_dir_all(&dir)?;
    dir.canonicalize()
}

#[derive(Debug)]
pub struct Confined {
    inner: NixRdpdrBackend,
    base: PathBuf,
    /// What the PC holds open, by file id (as the backend numbered them), at the path it was opened
    /// by: the backend deletes, renames and looks up by that path, so it is checked again before
    /// each (renames since may have put a symlink on the way).
    open: HashMap<u32, PathBuf>,
}
impl_as_any!(Confined);

impl Confined {
    /// `base`: the shared folder, canonical.
    pub fn new(base: PathBuf) -> Confined {
        // (The backend appends the PC's path to this string: ending it with '/' keeps even a
        // path the checks missed inside.)
        let root = format!("{}/", base.to_string_lossy().trim_end_matches('/'));
        Confined { inner: NixRdpdrBackend::new(root), base, open: HashMap::new() }
    }
}

/// A create's answer: (status, file id) from its encoded DR_CREATE_RSP.
fn create_result(msgs: &[SvcMessage]) -> Option<(u32, u32)> {
    let b = msgs.first()?.encode_unframed_pdu().ok()?;
    let word = |at: usize| b.get(at..at + 4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]));
    Some((word(12)?, word(16)?))
}

/// A directory query's answer: the (name, size) of the entry it lists, from its encoded
/// DR_DRIVE_QUERY_DIRECTORY_RSP (a FILE_BOTH_DIRECTORY_INFORMATION, the only class the backend
/// answers), if it lists one.
fn listed(msgs: &[SvcMessage]) -> Option<(String, i64)> {
    let b = msgs.first()?.encode_unframed_pdu().ok()?;
    let at = |i: usize, n: usize| b.get(i..i + n);
    // Header, device id, completion id, status (12), buffer length (16), then the buffer (20):
    // the size (EndOfFile) at +40, the name's length at +60 and the name (UTF-16) at +93.
    if at(12, 4)? != [0; 4] {
        return None;
    }
    let size = i64::from_le_bytes(at(60, 8)?.try_into().ok()?);
    let len = u32::from_le_bytes(at(80, 4)?.try_into().ok()?) as usize;
    let name: Vec<u16> = at(113, len)?.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
    Some((String::from_utf16(&name).ok()?, size))
}

/// Whether the PC's `path` ("\dir\file"; with `pattern`, a directory query "\dir\*") stays
/// in `base`.
pub fn inside(base: &Path, path: &str, pattern: bool) -> bool {
    // Rooted, as Windows sends them (the backend joins it to the folder as is).
    if !(path.is_empty() || path.starts_with('\\')) {
        return false;
    }
    let rel = path.replace('\\', "/");
    let mut parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
    // A directory query's pattern: only "*" (the backend lists the folder before it).
    if pattern && parts.last() == Some(&"*") {
        parts.pop();
    }
    if parts.iter().any(|p| *p == "." || *p == ".." || p.contains([':', '\0', '*', '?'])) {
        return false;
    }
    resolves_inside(base, parts.iter().fold(base.to_path_buf(), |p, c| p.join(c)))
}

/// Whether `at` (under `base`) is in `base` once resolved: the nearest part of it that exists
/// (a symlink in the folder may point anywhere).
fn resolves_inside(base: &Path, mut at: PathBuf) -> bool {
    loop {
        match at.symlink_metadata() {
            Ok(_) => return at.canonicalize().is_ok_and(|real| real.starts_with(base)),
            Err(_) if at == base => return false,
            Err(_) => {
                if !at.pop() {
                    return false;
                }
            }
        }
    }
}

/// The answer to `req` with `status` (for the requests this side answers itself).
fn answer(req: &ServerDriveIoRequest, status: NtStatus) -> PduResult<Vec<SvcMessage>> {
    let io = |r: &ironrdp_rdpdr::pdu::efs::DeviceIoRequest| DeviceIoResponse::new(r.clone(), status);
    let pdu = match req {
        ServerDriveIoRequest::ServerCreateDriveRequest(r) => RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse { device_io_reply: io(&r.device_io_request), file_id: 0, information: Information::empty() }),
        ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(r) => RdpdrPdu::ClientDriveQueryDirectoryResponse(ClientDriveQueryDirectoryResponse { device_io_reply: io(&r.device_io_request), buffer: None }),
        ServerDriveIoRequest::ServerDriveQueryInformationRequest(r) => RdpdrPdu::ClientDriveQueryInformationResponse(ClientDriveQueryInformationResponse { device_io_response: io(&r.device_io_request), buffer: None }),
        ServerDriveIoRequest::ServerDriveSetInformationRequest(r) => {
            RdpdrPdu::ClientDriveSetInformationResponse(ClientDriveSetInformationResponse::new(r, status).map_err(|e| ironrdp_pdu::encode_err!(e))?)
        }
        // (Only the four above are answered here.)
        _ => return Err(ironrdp_pdu::pdu_other_err!("rdp drive", "no answer for this request")),
    };
    Ok(vec![SvcMessage::from(pdu)])
}

impl RdpdrBackend for Confined {
    fn handle_server_device_announce_response(&mut self, pdu: ServerDeviceAnnounceResponse) -> PduResult<()> {
        crate::log!("rdp drive: the PC answered the drive's announce: {:?}", pdu.result_code);
        self.inner.handle_server_device_announce_response(pdu)
    }

    fn handle_user_logged_on(&mut self, rdpdr: &mut ironrdp_rdpdr::Rdpdr) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_user_logged_on(rdpdr)
    }

    fn handle_scard_call(&mut self, req: DeviceControlRequest<ScardIoCtlCode>, call: ScardCall) -> PduResult<()> {
        self.inner.handle_scard_call(req, call)
    }

    fn handle_drive_io_request(&mut self, mut req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        let path = match &req {
            ServerDriveIoRequest::ServerCreateDriveRequest(r) => Some((r.path.as_str(), false)),
            ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(r) if r.initial_query > 0 => Some((r.path.as_str(), true)),
            ServerDriveIoRequest::ServerDriveSetInformationRequest(r) => match &r.set_buffer {
                FileInformationClass::Rename(info) => Some((info.file_name.as_str(), false)),
                _ => None,
            },
            _ => None,
        };
        if let Some((path, _)) = path.filter(|(p, pattern)| !inside(&self.base, p, *pattern)) {
            crate::log!("rdp drive: refused a path outside the shared folder: {path:?}");
            return answer(&req, NtStatus::ACCESS_DENIED);
        }
        // What works by an open file's path: that path must still lead into the folder.
        let by_path = match &req {
            ServerDriveIoRequest::ServerDriveSetInformationRequest(r) => Some(r.device_io_request.file_id),
            ServerDriveIoRequest::ServerDriveQueryInformationRequest(r) => Some(r.device_io_request.file_id),
            ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(r) => Some(r.device_io_request.file_id),
            _ => None,
        };
        if let Some(p) = by_path.and_then(|id| self.open.get(&id)).filter(|p| !resolves_inside(&self.base, p.to_path_buf())) {
            crate::log!("rdp drive: refused an open file now outside the shared folder: {}", p.display());
            return answer(&req, NtStatus::ACCESS_DENIED);
        }
        match &mut req {
            ServerDriveIoRequest::ServerCreateDriveRequest(r) => {
                if self.open.len() >= OPEN_MAX {
                    crate::log!("rdp drive: refused an open past {OPEN_MAX} at once");
                    return answer(&req, NtStatus::ACCESS_DENIED);
                }
                // Supersede is replace-or-create (the backend would append).
                if r.create_disposition == CreateDisposition::FILE_SUPERSEDE {
                    r.create_disposition = CreateDisposition::FILE_OVERWRITE_IF;
                }
                let path = self.base.join(r.path.trim_start_matches('\\').replace('\\', "/"));
                let out = self.inner.handle_drive_io_request(req)?;
                if let Some((0, id)) = create_result(&out) {
                    self.open.insert(id, path);
                }
                return Ok(out);
            }
            ServerDriveIoRequest::DeviceCloseRequest(r) => {
                self.open.remove(&r.device_io_request.file_id);
            }
            // The backend lists each entry with the metadata of what it leads to: one that leads
            // out of the folder (a symlink) is left out, as opening it is refused.
            ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(r) => {
                let initial = r.initial_query > 0;
                // A first ask names its entry after the folder asked for, the later ones after the
                // handle's path (as opened: the backend keeps it through renames, and so does
                // `open`), so a first ask is only for the handle's own folder. (A first ask for one
                // name, not "*", lists the path asked for, checked above.)
                let asked = r.path.strip_suffix('*').filter(|_| initial).map(|p| self.base.join(p.trim_start_matches('\\').replace('\\', "/")));
                let dir = self.open.get(&r.device_io_request.file_id).cloned();
                if asked.is_some() && asked != dir {
                    crate::log!("rdp drive: refused a listing of a folder other than the one open: {:?}", r.path);
                    return answer(&req, NtStatus::ACCESS_DENIED);
                }
                let next = ServerDriveQueryDirectoryRequest { initial_query: 0, ..r.clone() };
                let mut out = self.inner.handle_drive_io_request(req.clone())?;
                let Some(dir) = dir.filter(|_| asked.is_some() || !initial) else { return Ok(out) };
                let mut skipped = false;
                // (Fail closed: an entry that doesn't resolve at all counts as outside.)
                while let Some((name, _)) = listed(&out).filter(|(n, _)| !dir.join(n).canonicalize().is_ok_and(|real| real.starts_with(&self.base))) {
                    crate::log!("rdp drive: kept from a listing an entry leading outside the shared folder: {name:?}");
                    skipped = true;
                    out = self.inner.handle_drive_io_request(ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(next.clone()))?;
                }
                // A first ask that found only those: "no such file", as for an empty folder.
                if initial && skipped && listed(&out).is_none() {
                    return answer(&req, NtStatus::NO_SUCH_FILE);
                }
                return Ok(out);
            }
            ServerDriveIoRequest::DeviceReadRequest(r) => r.length = r.length.min(READ_MAX),
            ServerDriveIoRequest::ServerDriveSetInformationRequest(r) => {
                if let FileInformationClass::Disposition(d) = &r.set_buffer {
                    // Not pending (the PC took a delete back): nothing to do. A folder: removed
                    // if empty (the backend only removes files).
                    let dir = self.open.get(&r.device_io_request.file_id).filter(|p| p.is_dir()).cloned();
                    match (d.delete_pending, dir) {
                        (0, _) => return answer(&req, NtStatus::SUCCESS),
                        (_, Some(dir)) => return answer(&req, if std::fs::remove_dir(dir).is_ok() { NtStatus::SUCCESS } else { NtStatus::UNSUCCESSFUL }),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        self.inner.handle_drive_io_request(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_in_the_folder() {
        let root = std::env::temp_dir().join(format!("itda-drive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let base = root.join("shared");
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::write(base.join("sub").join("a.txt"), b"a").unwrap();
        std::fs::write(root.join("secret.txt"), b"s").unwrap();
        std::os::unix::fs::symlink(&root, base.join("out")).unwrap();
        std::os::unix::fs::symlink(base.join("sub"), base.join("in")).unwrap();
        let base = base.canonicalize().unwrap();
        for ok in ["", "\\", "\\sub", "\\sub\\a.txt", "\\sub\\*", "\\new.txt", "\\sub\\new\\deeper.txt", "\\in\\a.txt", "\\*"] {
            assert!(inside(&base, ok, true), "{ok:?} is inside");
        }
        for bad in ["-evil\\x", ".command", "sub\\a.txt", "\\sub*", "\\in*", "\\*.txt", "\\..\\secret.txt", "\\sub\\..\\..\\secret.txt", "\\.", "\\out\\secret.txt", "\\out", "\\out\\*", "\\sub\\a.txt:Zone.Identifier", "\\a\0b", "\\sub\\..\\*", "\\x*\\y"] {
            assert!(!inside(&base, bad, true), "{bad:?} is outside");
        }
        // "*" is a pattern only in a directory query: as a name to open it's refused (a symlink
        // named "*" may point anywhere).
        std::os::unix::fs::symlink(root.join("secret.txt"), base.join("*")).unwrap();
        assert!(!inside(&base, "\\*", false) && !inside(&base, "\\sub\\*", false));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn listings_omit_symlinks_out() {
        use ironrdp_rdpdr::pdu::efs::*;
        let root = std::env::temp_dir().join(format!("itda-drive-l-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let shared = root.join("shared");
        std::fs::create_dir_all(shared.join("sub")).unwrap();
        std::fs::create_dir_all(shared.join("only")).unwrap();
        std::fs::write(shared.join("sub").join("a.txt"), b"a").unwrap();
        std::fs::write(root.join("secret.txt"), b"outside").unwrap();
        std::os::unix::fs::symlink(root.join("secret.txt"), shared.join("out.txt")).unwrap();
        std::os::unix::fs::symlink(&root, shared.join("outdir")).unwrap();
        std::os::unix::fs::symlink(shared.join("sub").join("a.txt"), shared.join("in.txt")).unwrap();
        std::os::unix::fs::symlink(root.join("secret.txt"), shared.join("only").join("out.txt")).unwrap();
        let base = shared.canonicalize().unwrap();
        let mut d = Confined::new(base.clone());
        let io = |major, file_id| DeviceIoRequest { device_id: 1, file_id, completion_id: 7, major_function: major, minor_function: MinorFunction::from(0) };
        let list = |d: &mut Confined, dir: &str| {
            let create = ServerDriveIoRequest::ServerCreateDriveRequest(DeviceCreateRequest {
                device_io_request: io(MajorFunction::Create, 0),
                desired_access: DesiredAccess::empty(),
                allocation_size: 0,
                file_attributes: FileAttributes::empty(),
                shared_access: SharedAccess::empty(),
                create_disposition: CreateDisposition::FILE_OPEN,
                create_options: CreateOptions::FILE_DIRECTORY_FILE,
                path: dir.into(),
            });
            let (_, id) = create_result(&d.handle_drive_io_request(create).unwrap()).unwrap();
            let mut names = Vec::new();
            for initial in std::iter::once(1).chain(std::iter::repeat(0)) {
                let q = ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(ServerDriveQueryDirectoryRequest {
                    device_io_request: io(MajorFunction::DirectoryControl, id),
                    file_info_class_lvl: FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
                    initial_query: initial,
                    path: format!("{}\\*", dir.trim_end_matches('\\')),
                });
                let out = d.handle_drive_io_request(q).unwrap();
                let status = create_result(&out).unwrap().0;
                match listed(&out) {
                    Some((name, size)) => names.push((name, size)),
                    None => {
                        // NO_SUCH_FILE on the first ask, NO_MORE_FILES after.
                        assert_eq!(status, if initial == 1 { 0xC000_000F } else { 0x8000_0006 }, "how {dir:?} ends");
                        break;
                    }
                }
            }
            d.handle_drive_io_request(ServerDriveIoRequest::DeviceCloseRequest(DeviceCloseRequest { device_io_request: io(MajorFunction::Close, id) })).unwrap();
            names.sort();
            names
        };
        let names = list(&mut d, "\\");
        let only: Vec<&str> = names.iter().map(|(n, _)| n.as_str()).filter(|n| !n.starts_with('.')).collect();
        assert_eq!(only, ["in.txt", "only", "sub"], "symlinks out aren't listed (an in-folder one is)");
        assert_eq!(names.iter().find(|(n, _)| n == "in.txt").unwrap().1, 1, "an in-folder symlink reports its target");
        // A folder whose every entry leads out reads as empty, as an empty one does.
        assert!(list(&mut d, "\\only").iter().all(|(n, _)| n.starts_with('.')));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Lists of one handle can't show what leads outside, however the PC mixes folders and
    /// renames: the backend names later entries after the handle's path as opened.
    #[test]
    fn listings_follow_the_handle() {
        use ironrdp_rdpdr::pdu::efs::*;
        let root = std::env::temp_dir().join(format!("itda-drive-m-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let shared = root.join("shared");
        std::fs::create_dir_all(shared.join("a")).unwrap();
        std::fs::create_dir_all(shared.join("b")).unwrap();
        std::fs::write(root.join("secret.txt"), b"outside secret").unwrap();
        let names = ["n1", "n2", "n3", "n4", "n5", "n6", "n7", "n8"];
        // a: symlinks out; b: plain files under the same names, but the one it lists first a
        // symlink out (so a first ask for b skips it and asks the backend on).
        for n in names {
            std::fs::write(shared.join("b").join(n), b"b").unwrap();
            std::os::unix::fs::symlink(root.join("secret.txt"), shared.join("a").join(n)).unwrap();
        }
        loop {
            let first = std::fs::read_dir(shared.join("b")).unwrap().next().unwrap().unwrap().path();
            if first.is_symlink() {
                break;
            }
            std::fs::remove_file(&first).unwrap();
            std::os::unix::fs::symlink(root.join("secret.txt"), &first).unwrap();
        }
        assert!(std::fs::read_dir(shared.join("b")).unwrap().any(|e| !e.unwrap().path().is_symlink()), "b keeps a plain file");
        let base = shared.canonicalize().unwrap();
        let mut d = Confined::new(base.clone());
        let io = |major, file_id| DeviceIoRequest { device_id: 1, file_id, completion_id: 7, major_function: major, minor_function: MinorFunction::from(0) };
        let open = |d: &mut Confined, path: &str| {
            let create = ServerDriveIoRequest::ServerCreateDriveRequest(DeviceCreateRequest {
                device_io_request: io(MajorFunction::Create, 0),
                desired_access: DesiredAccess::empty(),
                allocation_size: 0,
                file_attributes: FileAttributes::empty(),
                shared_access: SharedAccess::empty(),
                create_disposition: CreateDisposition::FILE_OPEN,
                create_options: CreateOptions::FILE_DIRECTORY_FILE,
                path: path.into(),
            });
            create_result(&d.handle_drive_io_request(create).unwrap()).unwrap().1
        };
        let query = |d: &mut Confined, id, initial, path: &str| {
            let q = ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(ServerDriveQueryDirectoryRequest {
                device_io_request: io(MajorFunction::DirectoryControl, id),
                file_info_class_lvl: FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
                initial_query: initial,
                path: path.into(),
            });
            d.handle_drive_io_request(q).unwrap()
        };
        let secret = b"outside secret".len() as i64;
        // Every size listed by asking on: none is the secret's.
        let rest = |d: &mut Confined, id| {
            for _ in 0..names.len() + 2 {
                if let Some((n, size)) = listed(&query(d, id, 0, "")) {
                    assert_ne!(size, secret, "{n:?} listed with the metadata of a file outside");
                }
            }
        };
        // A first ask on a's handle for b's folder: refused (else b's first entry, then a's
        // symlinks out under b's next names).
        let a = open(&mut d, "\\a");
        let out = query(&mut d, a, 1, "\\b\\*");
        assert_ne!(listed(&out).map(|(_, s)| s), Some(secret), "a first ask listed the metadata of a file outside");
        assert_eq!(create_result(&out).unwrap().0, 0xC000_0022, "a listing of another folder is refused");
        rest(&mut d, a);
        // Its own folder (and the root's, as "\*" on "\"): asked as before.
        let b = open(&mut d, "\\b");
        assert_eq!(listed(&query(&mut d, b, 1, "\\b\\*")).map(|(_, s)| s), Some(1));
        let top = open(&mut d, "\\");
        assert!(listed(&query(&mut d, top, 1, "\\*")).is_some());
        // b's handle renamed to c, and a put in b's place: the backend names b's next entries
        // after "\b" still, so they're checked there (the symlinks out), not under "\c".
        let rename = ServerDriveIoRequest::ServerDriveSetInformationRequest(ServerDriveSetInformationRequest { device_io_request: io(MajorFunction::SetInformation, b), set_buffer: FileInformationClass::Rename(FileRenameInformation { replace_if_exists: Boolean::False, file_name: "\\c".into() }) });
        assert_eq!(create_result(&d.handle_drive_io_request(rename).unwrap()).unwrap().0, 0);
        std::fs::rename(base.join("a"), base.join("b")).unwrap();
        rest(&mut d, b);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn handles_deletes_and_supersede() {
        use ironrdp_rdpdr::pdu::efs::*;
        let root = std::env::temp_dir().join(format!("itda-drive-h-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("dir")).unwrap();
        std::fs::write(root.join("f.txt"), b"old contents").unwrap();
        let base = root.canonicalize().unwrap();
        let mut d = Confined::new(base.clone());
        let io = |major, file_id| DeviceIoRequest { device_id: 1, file_id, completion_id: 7, major_function: major, minor_function: MinorFunction::from(0) };
        let create = |path: &str, disposition, options| {
            ServerDriveIoRequest::ServerCreateDriveRequest(DeviceCreateRequest {
                device_io_request: io(MajorFunction::Create, 0),
                desired_access: DesiredAccess::empty(),
                allocation_size: 0,
                file_attributes: FileAttributes::empty(),
                shared_access: SharedAccess::empty(),
                create_disposition: disposition,
                create_options: options,
                path: path.into(),
            })
        };
        let status = |out: &[SvcMessage]| create_result(out).unwrap().0;
        // Opens are counted until closed, and capped.
        let mut ids = Vec::new();
        for _ in 0..OPEN_MAX {
            let out = d.handle_drive_io_request(create("\\f.txt", CreateDisposition::FILE_OPEN, CreateOptions::empty())).unwrap();
            let (st, id) = create_result(&out).unwrap();
            assert_eq!(st, 0);
            ids.push(id);
        }
        let out = d.handle_drive_io_request(create("\\f.txt", CreateDisposition::FILE_OPEN, CreateOptions::empty())).unwrap();
        assert_eq!(status(&out), 0xC000_0022, "past the cap");
        // A failed open isn't counted.
        assert_eq!(d.open.len(), OPEN_MAX);
        d.handle_drive_io_request(ServerDriveIoRequest::DeviceCloseRequest(DeviceCloseRequest { device_io_request: io(MajorFunction::Close, ids[0]) })).unwrap();
        let out = d.handle_drive_io_request(create("\\missing.txt", CreateDisposition::FILE_OPEN, CreateOptions::empty())).unwrap();
        assert_ne!(status(&out), 0);
        assert_eq!(d.open.len(), OPEN_MAX - 1, "a failed open isn't held");
        for id in &ids[1..] {
            d.handle_drive_io_request(ServerDriveIoRequest::DeviceCloseRequest(DeviceCloseRequest { device_io_request: io(MajorFunction::Close, *id) })).unwrap();
        }
        assert!(d.open.is_empty());
        // Supersede replaces what was there.
        let out = d.handle_drive_io_request(create("\\f.txt", CreateDisposition::FILE_SUPERSEDE, CreateOptions::empty())).unwrap();
        assert_eq!(status(&out), 0);
        assert_eq!(std::fs::read(base.join("f.txt")).unwrap(), b"", "superseded, not appended to");
        // Delete taken back: the file stays; a folder is removed when deleted.
        let (_, f) = create_result(&d.handle_drive_io_request(create("\\f.txt", CreateDisposition::FILE_OPEN, CreateOptions::empty())).unwrap()).unwrap();
        let set = |file_id, pending| ServerDriveIoRequest::ServerDriveSetInformationRequest(ServerDriveSetInformationRequest { device_io_request: io(MajorFunction::SetInformation, file_id), set_buffer: FileInformationClass::Disposition(FileDispositionInformation { delete_pending: pending }) });
        d.handle_drive_io_request(set(f, 0)).unwrap();
        assert!(base.join("f.txt").exists(), "a delete taken back keeps the file");
        d.handle_drive_io_request(set(f, 1)).unwrap();
        assert!(!base.join("f.txt").exists());
        let (_, dir) = create_result(&d.handle_drive_io_request(create("\\dir", CreateDisposition::FILE_OPEN, CreateOptions::FILE_DIRECTORY_FILE)).unwrap()).unwrap();
        d.handle_drive_io_request(set(dir, 1)).unwrap();
        assert!(!base.join("dir").exists(), "an empty folder is deleted");
        // Renames after an open can't turn its path into a way out: with a symlink P\Y to a
        // folder outside, X\Y\Z and X\Y\s.txt opened, then X moved aside and P put in its
        // place, neither deleting Z nor renaming s.txt reaches outside.
        let out_dir = root.with_file_name(format!("{}-outside", root.file_name().unwrap().to_string_lossy()));
        let _ = std::fs::remove_dir_all(&out_dir);
        std::fs::create_dir_all(out_dir.join("Z")).unwrap();
        std::fs::write(out_dir.join("s.txt"), b"secret").unwrap();
        std::fs::create_dir_all(base.join("X").join("Y").join("Z")).unwrap();
        std::fs::write(base.join("X").join("Y").join("s.txt"), b"mine").unwrap();
        std::fs::create_dir_all(base.join("P")).unwrap();
        std::os::unix::fs::symlink(&out_dir, base.join("P").join("Y")).unwrap();
        let opened = |d: &mut Confined, path: &str, options| create_result(&d.handle_drive_io_request(create(path, CreateDisposition::FILE_OPEN, options)).unwrap()).unwrap().1;
        let z = opened(&mut d, "\\X\\Y\\Z", CreateOptions::FILE_DIRECTORY_FILE);
        let st = opened(&mut d, "\\X\\Y\\s.txt", CreateOptions::empty());
        let rename = |file_id, to: &str| ServerDriveIoRequest::ServerDriveSetInformationRequest(ServerDriveSetInformationRequest { device_io_request: io(MajorFunction::SetInformation, file_id), set_buffer: FileInformationClass::Rename(FileRenameInformation { replace_if_exists: Boolean::False, file_name: to.into() }) });
        let x = opened(&mut d, "\\X", CreateOptions::FILE_DIRECTORY_FILE);
        d.handle_drive_io_request(rename(x, "\\X2")).unwrap();
        let p = opened(&mut d, "\\P", CreateOptions::FILE_DIRECTORY_FILE);
        d.handle_drive_io_request(rename(p, "\\X")).unwrap();
        assert!(base.join("X").join("Y").canonicalize().unwrap().starts_with(&out_dir.canonicalize().unwrap()), "the trap is set");
        d.handle_drive_io_request(set(z, 1)).unwrap();
        assert!(out_dir.join("Z").exists(), "a folder outside deleted through a stale path");
        d.handle_drive_io_request(rename(st, "\\got.txt")).unwrap();
        assert!(out_dir.join("s.txt").exists() && !base.join("got.txt").exists(), "a file outside moved in through a stale path");
        std::fs::remove_dir_all(&out_dir).unwrap();
        // A path outside: refused before the backend sees it.
        let out = d.handle_drive_io_request(create("-evil\\x", CreateDisposition::FILE_OPEN_IF, CreateOptions::empty())).unwrap();
        assert_eq!(status(&out), 0xC000_0022);
        assert!(!root.with_file_name(format!("{}-evil", root.file_name().unwrap().to_string_lossy())).exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
