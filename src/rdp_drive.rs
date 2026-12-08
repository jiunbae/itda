//! A folder of this Mac as a drive on the Remote Desktop PC (RDPDR drive redirection), for
//! the RDP bridge. IronRDP's native backend serves the files; it joins whatever path the PC
//! sends to the folder, so every path is checked here first: no `.`/`..` components, no
//! alternate data streams, and nothing that resolves (through a symlink) outside the folder.
//! The PC's reads are capped, so it can't make this side allocate what it likes.

use std::path::{Path, PathBuf};

use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::pdu::efs::{
    ClientDriveQueryDirectoryResponse, ClientDriveSetInformationResponse, DeviceControlRequest, DeviceCreateResponse, DeviceIoResponse, FileInformationClass, Information, NtStatus,
    ServerDeviceAnnounceResponse, ServerDriveIoRequest,
};
use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp_rdpdr::pdu::RdpdrPdu;
use ironrdp_rdpdr::RdpdrBackend;
use ironrdp_rdpdr_native::backend::NixRdpdrBackend;
use ironrdp_svc::SvcMessage;


/// The most one read may ask for (Windows asks for far less; past this a read returns less).
const READ_MAX: u32 = 8 << 20;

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
}
impl_as_any!(Confined);

impl Confined {
    /// `base`: the shared folder, canonical.
    pub fn new(base: PathBuf) -> Confined {
        Confined { inner: NixRdpdrBackend::new(base.to_string_lossy().into_owned()), base }
    }
}

/// Whether the PC's `path` ("\dir\file", or a directory query "\dir\*") stays in `base`.
pub fn inside(base: &Path, path: &str) -> bool {
    let rel = path.replace('\\', "/");
    let mut parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
    // A directory query's pattern: only its folder is opened.
    if parts.last().is_some_and(|p| p.contains(['*', '?'])) {
        parts.pop();
    }
    if parts.iter().any(|p| *p == "." || *p == ".." || p.contains([':', '\0', '*', '?'])) {
        return false;
    }
    // The nearest part that exists, resolved, must be in the folder (a symlink in it may
    // point anywhere).
    let mut at = parts.iter().fold(base.to_path_buf(), |p, c| p.join(c));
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

fn denied(req: &ServerDriveIoRequest) -> Option<RdpdrPdu> {
    let no = |io| DeviceIoResponse::new(io, NtStatus::ACCESS_DENIED);
    match req {
        ServerDriveIoRequest::ServerCreateDriveRequest(r) => Some(RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse { device_io_reply: no(r.device_io_request.clone()), file_id: 0, information: Information::empty() })),
        ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(r) => Some(RdpdrPdu::ClientDriveQueryDirectoryResponse(ClientDriveQueryDirectoryResponse { device_io_reply: no(r.device_io_request.clone()), buffer: None })),
        ServerDriveIoRequest::ServerDriveSetInformationRequest(r) => ClientDriveSetInformationResponse::new(r, NtStatus::ACCESS_DENIED).ok().map(RdpdrPdu::ClientDriveSetInformationResponse),
        _ => None,
    }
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
            ServerDriveIoRequest::ServerCreateDriveRequest(r) => Some(r.path.as_str()),
            ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(r) if r.initial_query > 0 => Some(r.path.as_str()),
            ServerDriveIoRequest::ServerDriveSetInformationRequest(r) => match &r.set_buffer {
                FileInformationClass::Rename(info) => Some(info.file_name.as_str()),
                _ => None,
            },
            _ => None,
        };
        if let Some(path) = path.filter(|p| !inside(&self.base, p)) {
            crate::log!("rdp drive: refused a path outside the shared folder: {path:?}");
            if let Some(pdu) = denied(&req) {
                return Ok(vec![SvcMessage::from(pdu)]);
            }
        }
        if let ServerDriveIoRequest::DeviceReadRequest(r) = &mut req {
            r.length = r.length.min(READ_MAX);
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
            assert!(inside(&base, ok), "{ok:?} is inside");
        }
        for bad in ["\\..\\secret.txt", "\\sub\\..\\..\\secret.txt", "\\.", "\\out\\secret.txt", "\\out", "\\out\\*", "\\sub\\a.txt:Zone.Identifier", "\\a\0b", "\\sub\\..\\*", "\\x*\\y"] {
            assert!(!inside(&base, bad), "{bad:?} is outside");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
