//! Managed copy jobs. Copy and move never mirror/delete unrelated destination files.
use super::*;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, Write},
    process::{Command, Stdio},
    sync::atomic::AtomicUsize,
    time::{Duration, Instant},
};
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
struct Slot;
impl Drop for Slot {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
}
fn slot(c: &Control) -> io::Result<Slot> {
    loop {
        c.check()?;
        let n = ACTIVE.load(Ordering::SeqCst);
        if n < 2
            && ACTIVE
                .compare_exchange(n, n + 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            return Ok(Slot);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
struct Endpoint {
    sftp: Option<Sftp>,
    /// To reach the remote again once a cancel has closed `sftp` with the job.
    cfg: Option<SshCfg>,
}
impl Endpoint {
    /// A device's files over its own SFTP session, or this computer's files (`None`).
    fn new(remote: Option<&Connection>, control: &Control) -> io::Result<Self> {
        Ok(Self {
            sftp: match remote {
                Some(c) => Some(Sftp::connect(&c.cfg, control)?),
                None => None,
            },
            cfg: remote.map(|c| c.cfg.clone()),
        })
    }
    /// Remove a staged copy that didn't get its name. A disconnect or cancel stops this side's SFTP session
    /// with the job, so a remote leftover is removed through a new session; the server may
    /// still hold the file open for a moment after the old one closed.
    fn discard(&mut self, p: &str, reconnect: bool) {
        if self.remove(p, false).is_ok() || !reconnect {
            return;
        }
        let Some(cfg) = &self.cfg else { return };
        let control = Control::default();
        let Ok(mut s) = Sftp::connect(cfg, &control) else {
            return;
        };
        for _ in 0..10 {
            if s.remove(p, false).is_ok() || matches!(s.stat(p), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        crate::log!("files: staged copy left behind: {p}");
    }
    fn stat(&mut self, p: &str) -> io::Result<Option<Entry>> {
        if let Some(s) = &mut self.sftp {
            s.stat(p)
        } else {
            match local_entry(Path::new(p)) {
                Ok(e) => Ok(Some(e)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            }
        }
    }
    fn list(&mut self, p: &str) -> io::Result<Vec<Entry>> {
        if let Some(s) = &mut self.sftp {
            s.list(p)
        } else {
            local_list(p)
        }
    }
    fn mkdir(&mut self, p: &str) -> io::Result<()> {
        if let Some(s) = &mut self.sftp {
            s.mkdir(p)
        } else {
            std::fs::create_dir(p)
        }
    }
    fn remove(&mut self, p: &str, dir: bool) -> io::Result<()> {
        if let Some(s) = &mut self.sftp {
            s.remove(p, dir)
        } else if dir {
            std::fs::remove_dir(p)
        } else {
            std::fs::remove_file(p)
        }
    }
    fn rename(&mut self, from: &str, to: &str, replace: bool) -> io::Result<()> {
        if let Some(s) = &mut self.sftp {
            s.rename(from, to, replace)
        } else {
            rename_local(from, to, replace)
        }
    }
    /// Ordinary permission bits (& 0o777). Where unsupported (Windows) nothing happens.
    fn set_mode(&mut self, p: &str, mode: u32) -> io::Result<()> {
        if let Some(s) = &mut self.sftp {
            return s.set_mode(p, mode & 0o777);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode & 0o777))
        }
        #[cfg(not(unix))]
        {
            let _ = (p, mode);
            Ok(())
        }
    }
    /// Give a copy the source's permissions when there are some to give. A server that
    /// refuses (some Windows SFTP servers) leaves the safe default, not a failed copy.
    fn keep_mode(&mut self, p: &str, mode: Option<u32>) {
        if let Some(m) = mode {
            if let Err(e) = self.set_mode(p, m) {
                crate::log!("files: permissions not set on {p}: {e}");
            }
        }
    }
    fn hash(&mut self, p: &str, size: u64, c: &Control) -> io::Result<[u8; 32]> {
        struct Hash(Sha256);
        impl Write for Hash {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.0.update(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut sink = Hash(Sha256::new());
        if let Some(s) = &mut self.sftp {
            s.download(p, size, &mut sink, c, |_| {})?;
        } else {
            let mut f = File::open(p)?;
            let mut buf = vec![0; 128 << 10];
            loop {
                c.check()?;
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                sink.write_all(&buf[..n])?;
            }
        }
        Ok(sink.0.finalize().into())
    }
}
struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct DownloadCheckpoint {
    size: u64,
    modified: u64,
    bytes: u64,
    hash: [u8; 32],
}

/// A download owns a private work directory next to its destination. Claiming and
/// publishing a checkpoint move the whole directory atomically, so two jobs cannot
/// append to the same file and a checkpoint never presents mismatched data and metadata.
struct DownloadStage {
    work: PathBuf,
    checkpoint: PathBuf,
}

const RESUME_SAMPLE: u64 = 1 << 20;
const CHECKPOINT_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

#[cfg(unix)]
fn owns_checkpoint(_path: &Path, metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    unsafe extern "C" { fn geteuid() -> u32; }
    metadata.is_dir() && metadata.mode() & 0o077 == 0 && metadata.uid() == unsafe { geteuid() }
}

#[cfg(windows)]
fn owns_checkpoint(path: &Path, metadata: &fs::Metadata) -> bool {
    use std::{os::windows::{fs::MetadataExt, io::FromRawHandle}, ptr::{null_mut, NonNull}};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT}, EqualSid, GetTokenInformation,
            TokenUser, OWNER_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER},
        Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return false;
    }
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let _token = std::os::windows::io::OwnedHandle::from_raw_handle(token);
        let mut len = 0;
        GetTokenInformation(token, TokenUser, null_mut(), 0, &mut len);
        if (len as usize) < std::mem::size_of::<TOKEN_USER>() {
            return false;
        }
        let mut user = vec![0usize; (len as usize).div_ceil(std::mem::size_of::<usize>())];
        if GetTokenInformation(token, TokenUser, user.as_mut_ptr().cast(), len, &mut len) == 0 {
            return false;
        }
        let mut owner = null_mut();
        let mut descriptor = null_mut();
        let name = checkpoint_wide_path(path);
        let status = GetNamedSecurityInfoW(name.as_ptr(), SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION,
            &mut owner, null_mut(), null_mut(), null_mut(), &mut descriptor);
        let matches = status == 0 && NonNull::new(owner).is_some()
            && EqualSid(owner, (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid) != 0;
        if !descriptor.is_null() {
            LocalFree(descriptor);
        }
        matches
    }
}

#[cfg(windows)]
fn checkpoint_wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

#[cfg(windows)]
fn hide_checkpoint(path: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN};
    let name = checkpoint_wide_path(path);
    if unsafe { SetFileAttributesW(name.as_ptr(), FILE_ATTRIBUTE_HIDDEN) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl DownloadStage {
    fn sweep(parent: &Path) {
        let Ok(entries) = fs::read_dir(parent) else { return };
        let now = std::time::SystemTime::now();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(key) = name.to_str().and_then(|s| s.strip_prefix(".itda-download-"))
                .and_then(|s| s.strip_suffix(".partial")) else { continue };
            if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let original = entry.path();
            if !Self::expired(&original, now) {
                continue;
            }
            // Claim before deleting. Another job may have replaced the old entry between
            // the first stat and rename, so check its age again under the unique name.
            let claimed = parent.join(format!(".itda-download-{}.expired", crate::store::new_id()));
            if rename_local(&original.to_string_lossy(), &claimed.to_string_lossy(), false).is_err() {
                continue;
            }
            if Self::expired(&claimed, now) {
                // Only remove the two files we own, never recursively delete arbitrary
                // entries in a folder that happens to have the reserved name.
                Self::discard(&claimed);
            } else {
                let _ = rename_local(&claimed.to_string_lossy(), &original.to_string_lossy(), false);
            }
        }
    }

    fn expired(path: &Path, now: std::time::SystemTime) -> bool {
        Self::is_checkpoint(path)
            && fs::symlink_metadata(path.join("source.json")).ok().and_then(|m| m.modified().ok())
                .and_then(|t| now.duration_since(t).ok()).is_some_and(|age| age > CHECKPOINT_MAX_AGE)
    }

    fn is_checkpoint(path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|m| owns_checkpoint(path, &m))
            && ["data", "source.json"].iter().all(|name| fs::symlink_metadata(path.join(name)).is_ok_and(|m| m.is_file()))
            && fs::read_dir(path).is_ok_and(|mut entries| {
                entries.by_ref().take(2).all(|e| e.is_ok()) && entries.next().is_none()
            })
    }

    fn discard(dir: &Path) {
        let _ = fs::remove_file(dir.join("data"));
        let _ = fs::remove_file(dir.join("source.json"));
        let _ = fs::remove_dir(dir);
    }

    fn new(cfg: &SshCfg, from: &str, to: &str) -> io::Result<Self> {
        let parent = Path::new(to).parent().ok_or_else(|| error(tr!("fx.transfer.noTargetFolder")))?;
        // No credentials in the key, including key paths and passphrases.
        let identity = serde_json::to_vec(&(&cfg.host, cfg.port, &cfg.user, &cfg.key_alias, from, Path::new(to).file_name()))
            .map_err(io::Error::other)?;
        let digest = Sha256::digest(identity);
        let key: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let work = parent.join(format!(".itda-download-{}.work", crate::store::new_id()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&work)?;
        let stage = Self { work, checkpoint: parent.join(format!(".itda-download-{key}.partial")) };
        #[cfg(windows)]
        hide_checkpoint(&stage.work)?;
        Ok(stage)
    }

    fn data(&self) -> PathBuf { self.work.join("data") }

    fn restore(&self, out: &mut DownloadWriter, source: &Entry, control: &Control) -> io::Result<()> {
        let claimed = self.work.join("previous");
        if !Self::is_checkpoint(&self.checkpoint)
            || rename_local(&self.checkpoint.to_string_lossy(), &claimed.to_string_lossy(), false).is_err()
        {
            return Ok(());
        }
        if !Self::is_checkpoint(&claimed) {
            let _ = rename_local(&claimed.to_string_lossy(), &self.checkpoint.to_string_lossy(), false);
            return Ok(());
        }
        let valid = (|| -> io::Result<bool> {
            let metadata = claimed.join("source.json");
            if !fs::symlink_metadata(&metadata)?.is_file() {
                return Ok(false);
            }
            let checkpoint: DownloadCheckpoint = serde_json::from_reader(File::open(metadata)?.take(2048))?;
            let data = claimed.join("data");
            let attrs = fs::symlink_metadata(&data)?;
            if !attrs.is_file() || attrs.len() != checkpoint.bytes || checkpoint.bytes == 0
                || checkpoint.bytes > source.size || checkpoint.size != source.size || checkpoint.modified != source.modified
            {
                return Ok(false);
            }
            let mut prefix = File::open(data)?.take(checkpoint.bytes);
            let mut buf = vec![0; 128 << 10];
            loop {
                control.check()?;
                let n = prefix.read(&mut buf)?;
                if n == 0 { break; }
                out.write_all(&buf[..n])?;
            }
            Ok(out.bytes == checkpoint.bytes && out.digest() == checkpoint.hash)
        })();
        Self::discard(&claimed);
        control.check()?;
        if !matches!(valid, Ok(true)) {
            out.reset()?;
        }
        Ok(())
    }

    fn copy(&self, sftp: &mut Sftp, from: &str, source: &Entry, control: &Control, mut progress: impl FnMut(u64, u64)) -> io::Result<[u8; 32]> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut out = DownloadWriter { file: opts.open(self.data())?, hash: Sha256::new(), bytes: 0 };
        self.restore(&mut out, source, control)?;
        if out.bytes != 0 {
            let head = out.bytes.min(RESUME_SAMPLE);
            let tail = (out.bytes - head).min(RESUME_SAMPLE);
            let mut local = File::open(self.data())?;
            for (start, len) in [(0, head), (out.bytes - tail, tail)] {
                if len == 0 { continue; }
                let mut remote = Vec::with_capacity(len as usize);
                if let Err(e) = sftp.download_from(from, start + len, start, &mut remote, control, |_| {}) {
                    self.save(out, source, control);
                    return Err(e);
                }
                local.seek(std::io::SeekFrom::Start(start))?;
                let mut expected = vec![0; len as usize];
                local.read_exact(&mut expected)?;
                if remote != expected {
                    out.reset()?;
                    break;
                }
            }
        }
        let offset = out.bytes;
        if offset != 0 {
            progress(offset, offset);
        }
        if let Err(e) = sftp.download_from(from, source.size, offset, &mut out, control, |n| progress(n, offset)) {
            // A connection failure keeps the contiguous prefix. Explicit cancellation
            // discards it. If another job already published a checkpoint, leave theirs.
            self.save(out, source, control);
            return Err(e);
        }
        out.file.sync_all()?;
        out.file.set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(source.modified)))?;
        Ok(out.digest())
    }

    fn save(&self, out: DownloadWriter, source: &Entry, control: &Control) {
        if out.bytes == 0 || control.check().is_err() || out.file.sync_all().is_err() {
            return;
        }
        let checkpoint = DownloadCheckpoint { size: source.size, modified: source.modified, bytes: out.bytes, hash: out.digest() };
        drop(out);
        if let Ok(metadata) = serde_json::to_vec(&checkpoint) {
            if fs::write(self.work.join("source.json"), metadata).is_ok() && control.check().is_ok() {
                let _ = rename_local(&self.work.to_string_lossy(), &self.checkpoint.to_string_lossy(), false);
            }
        }
    }
}

impl Drop for DownloadStage {
    fn drop(&mut self) {
        Self::discard(&self.work);
    }
}

struct DownloadWriter {
    file: File,
    hash: Sha256,
    bytes: u64,
}

impl DownloadWriter {
    fn digest(&self) -> [u8; 32] { self.hash.clone().finalize().into() }
    fn reset(&mut self) -> io::Result<()> {
        self.file.set_len(0)?;
        self.file.rewind()?;
        self.bytes = 0;
        self.hash = Sha256::new();
        Ok(())
    }
}

impl Write for DownloadWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = self.file.write(data)?;
        self.hash.update(&data[..n]);
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> { self.file.flush() }
}
fn unique_target(dst: &mut Endpoint, to: &str, dir: bool) -> io::Result<String> {
    let separator = to.rfind(['/', '\\']);
    let (parent, leaf) = separator.map_or(("", to), |i| (&to[..=i], &to[i + 1..]));
    let (stem, ext) = if dir {
        (leaf, "")
    } else {
        leaf.rfind('.')
            .filter(|&i| i > 0)
            .map_or((leaf, ""), |i| (&leaf[..i], &leaf[i..]))
    };
    for i in 2..=10_000 {
        let candidate = format!("{parent}{stem} ({i}){ext}");
        if dst.stat(&candidate)?.is_none() {
            return Ok(candidate);
        }
    }
    Err(error(tr!("fx.transfer.noCopyName")))
}
struct Context {
    control: Arc<Control>,
    emit: Emit,
    id: String,
    job: String,
    policy: String,
    compare_contents: bool,
    moving: bool,
    /// Carry permission bits over (not from a Windows source, which reports them loosely).
    modes: bool,
    /// Both ends are one filesystem (same device, or both this computer): a move may be a
    /// rename. Between two devices a rename would act on the source device alone.
    same_fs: bool,
    target_windows: bool,
    normalizing_tree: bool,
    done: u64,
    last: Instant,
}
impl Context {
    fn progress(&mut self, n: u64, total: u64, file: &str) {
        self.download_progress(n, total, file, 0, "restart");
    }
    fn download_progress(&mut self, n: u64, total: u64, file: &str, resumed: u64, resume_mode: &str) {
        if self.last.elapsed() < Duration::from_millis(100) && n < total && (resumed == 0 || n != resumed) {
            return;
        }
        self.last = Instant::now();
        (self.emit)(
            json!({"type":"files_job","id":self.id,"job":self.job,"state":"running","file":file,"bytes":n,"total":total,"resumed_bytes":resumed,"resume_mode":resume_mode,"files":self.done,"engine":"sftp"}),
        );
    }
    fn copy(
        &mut self,
        src: &mut Endpoint,
        dst: &mut Endpoint,
        from: &str,
        to: &str,
        depth: usize,
    ) -> io::Result<()> {
        self.control.check()?;
        if depth > 128 {
            return Err(error(tr!("fx.transfer.tooDeep")));
        }
        let before = src
            .stat(from)?
            .ok_or_else(|| error(tr!("fx.transfer.noSource")))?;
        if before.link {
            return Err(error(tr!("fx.transfer.symlink", name = before.name)));
        }
        let mut to = destination_leaf(to, self.target_windows);
        let mut existing = dst.stat(&to)?;
        if existing.is_some() && self.policy == "exclusive" {
            return Err(error(tr!("fx.transfer.targetExists")));
        }
        if existing.is_some() && self.policy == "skip" {
            return Ok(());
        }
        if existing.is_some() && self.policy == "keep" {
            to = unique_target(dst, &to, before.dir)?;
            existing = None;
        }
        if self.moving
            && self.same_fs
            && !(self.normalizing_tree && before.dir)
            && src.sftp.is_some() == dst.sftp.is_some()
            && existing.is_none()
            && src.rename(from, &to, false).is_ok()
        {
            self.done += 1;
            return Ok(());
        }
        if self.compare_contents && existing.as_ref().is_some_and(|e| e.link) {
            return Err(error(tr!("fx.transfer.kindConflict")));
        }
        // Cross-filesystem moves fall back to verified copy followed by removal.
        if before.dir {
            let created = existing.is_none();
            if let Some(e) = existing {
                if !e.dir {
                    return Err(error(tr!("fx.transfer.folderVsFile", name = before.name)));
                }
            } else {
                dst.mkdir(&to)?;
            }
            if dst.sftp.is_none() {
                DownloadStage::sweep(Path::new(&to));
            }
            for entry in src.list(from)? {
                self.copy(
                    src,
                    dst,
                    &join(from, &entry.name)?,
                    &join(&to, &entry.name)?,
                    depth + 1,
                )?;
            }
            // A folder made here gets the source's permissions once its contents are in (a
            // read-only one would refuse them); a folder merged into keeps its own.
            if created && self.modes {
                dst.keep_mode(&to, before.mode);
            }
            self.control.check()?;
            if self.moving {
                src.remove(from, true)?;
            }
            return Ok(());
        }
        let mut compared_source_hash = None;
        if let Some(e) = existing {
            if e.dir {
                return Err(error(tr!("fx.transfer.fileVsFolder", name = before.name)));
            }
            if e.size == before.size && e.modified == before.modified {
                if self.compare_contents {
                    (self.emit)(json!({"type":"files_job","id":self.id,"job":self.job,"state":"running",
                        "file":before.name,"engine":"sftp","resume_mode":"restart","resumed_bytes":0,"detail":tr!("fx.transfer.contentsComparing")}));
                    self.control.check()?;
                    let source_hash = src.hash(from, before.size, &self.control)?;
                    if source_hash == dst.hash(&to, e.size, &self.control)? {
                        let unchanged = |entry: Option<Entry>| {
                            entry.is_some_and(|entry| {
                                !entry.dir
                                    && !entry.link
                                    && entry.size == before.size
                                    && entry.modified == before.modified
                            })
                        };
                        if !unchanged(src.stat(from)?) || !unchanged(dst.stat(&to)?) {
                            return Err(error(tr!("fx.transfer.changed")));
                        }
                        self.control.check()?;
                        if self.moving {
                            src.remove(from, false)?;
                        }
                        self.done += 1;
                        return Ok(());
                    }
                    compared_source_hash = Some(source_hash);
                } else if !self.moving {
                    self.done += 1;
                    return Ok(());
                }
            }
            if self.policy != "replace" {
                return Err(error(tr!("fx.transfer.fileExists", name = before.name)));
            }
        }
        // A content comparison that found a difference requires a fresh copy. A checkpoint
        // can contain older bytes even when its metadata and sampled regions still match.
        let download = if dst.sftp.is_none() && src.sftp.is_some() && !self.moving
            && compared_source_hash.is_none()
            && self.policy != "exclusive" && before.size >= 8 << 20 && before.modified != 0
        {
            src.cfg.as_ref().and_then(|cfg| DownloadStage::new(cfg, from, &to).ok())
        } else {
            None
        };
        (self.emit)(json!({"type":"files_job","id":self.id,"job":self.job,"state":"running",
            "file":before.name,"engine":"sftp","resume_mode":if download.is_some() {"sftp"} else {"restart"},
            "resumed_bytes":0,"bytes":null,"total":before.size,"detail":null}));
        // Stage beside the destination. Cancellation never changes the old destination.
        let temporary = format!(".itda-{}.partial", crate::store::new_id());
        let staging = if let Some(download) = &download {
            download.data().to_string_lossy().into_owned()
        } else if dst.sftp.is_some() {
            let parent = to.rsplit_once('/').map_or("", |p| p.0);
            join(parent, &temporary)?
        } else {
            Path::new(&to)
                .parent()
                .ok_or_else(|| error(tr!("fx.transfer.noTargetFolder")))?
                .join(temporary)
                .to_string_lossy()
                .into_owned()
        };
        let control = self.control.clone();
        let result = (|| -> io::Result<()> {
            let mut expected_hash = compared_source_hash;
            if let Some(s) = &mut dst.sftp {
                if let Some(source) = &mut src.sftp {
                    if !self.same_fs {
                        source.relay_to(from, before.size, s, &staging, &control, |n| self.progress(n, before.size, &before.name))?;
                    } else {
                        let temp = Temp(
                            std::env::temp_dir().join(format!("itda-stage-{}", crate::store::new_id())),
                        );
                        let mut opts = OpenOptions::new();
                        opts.write(true).read(true).create_new(true);
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::OpenOptionsExt;
                            opts.mode(0o600);
                        }
                        let mut f = opts.open(&temp.0)?;
                        source.download(from, before.size, &mut f, &control, |n| {
                            self.progress(n, before.size, &before.name)
                        })?;
                        f.rewind()?;
                        s.upload(&staging, &mut f, &control, |n| {
                            self.progress(n, before.size, &before.name)
                        })?;
                    }
                } else {
                    let mut f = File::open(from)?;
                    s.upload(&staging, &mut f, &control, |n| {
                        self.progress(n, before.size, &before.name)
                    })?;
                }
                s.set_time(&staging, before.modified)?;
            } else if let Some(download) = &download {
                let sftp = src.sftp.as_mut().expect("an SFTP download");
                expected_hash = Some(download.copy(sftp, from, &before, &control, |n, offset| {
                    self.download_progress(n, before.size, &before.name, offset, "sftp");
                })?);
            } else {
                let mut opts = OpenOptions::new();
                opts.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.mode(0o600);
                }
                let mut out = opts.open(&staging)?;
                if let Some(s) = &mut src.sftp {
                    s.download(from, before.size, &mut out, &control, |n| {
                        self.progress(n, before.size, &before.name)
                    })?;
                } else {
                    let mut f = File::open(from)?;
                    let mut buf = vec![0; 128 << 10];
                    let mut done = 0;
                    loop {
                        control.check()?;
                        let n = f.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        out.write_all(&buf[..n])?;
                        done += n as u64;
                        self.progress(done, before.size, &before.name);
                    }
                }
                out.sync_all()?;
                out.set_times(
                    std::fs::FileTimes::new()
                        .set_modified(UNIX_EPOCH + Duration::from_secs(before.modified)),
                )?;
            }
            let after = src
                .stat(from)?
                .ok_or_else(|| error(tr!("fx.transfer.sourceGone")))?;
            let staged = dst
                .stat(&staging)?
                .ok_or_else(|| error(tr!("fx.transfer.unverified")))?;
            if before.size != after.size
                || before.modified != after.modified
                || staged.size != before.size
            {
                return Err(error(tr!("fx.transfer.changed")));
            }
            if self.moving || expected_hash.is_some() {
                let staged_hash = dst.hash(&staging, before.size, &control)?;
                if expected_hash.is_some_and(|expected| expected != staged_hash)
                    || (self.moving && src.hash(from, before.size, &control)? != staged_hash)
                {
                    return Err(error(tr!("fx.transfer.hash")));
                }
            }
            control.check()?;
            let replace = dst.stat(&to)?.is_some();
            if replace && self.policy != "replace" {
                return Err(error(
                    tr!("fx.transfer.raced"),
                ));
            }
            // The staged copy stays 0600 until now; it takes the source's permissions just
            // before it gets its real name.
            if self.modes {
                dst.keep_mode(&staging, before.mode);
            }
            dst.rename(&staging, &to, replace)?;
            if self.moving {
                control.check()?;
                let latest = src
                    .stat(from)?
                    .ok_or_else(|| error(tr!("fx.transfer.sourceChanged")))?;
                if latest.size != before.size || latest.modified != before.modified {
                    return Err(error(tr!("fx.transfer.notRemoved")));
                }
                src.remove(from, false)?;
            }
            self.done += 1;
            Ok(())
        })();
        if let Err(e) = &result {
            if download.is_none() {
                let disconnected = matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted | io::ErrorKind::NotConnected);
                dst.discard(&staging, disconnected || self.control.cancel.load(Ordering::Relaxed));
            }
        }
        result
    }
}
#[cfg(target_os = "macos")]
pub(super) fn export_batch(files: &[super::export::File], targets: &[PathBuf], emit: Emit) -> io::Result<()> {
    let file=files.first().ok_or_else(||error(tr!("fx.chooseFile")))?;
    if files.len()!=targets.len() || files.iter().any(|f|f.id!=file.id||f.remote!=file.remote){return Err(error(tr!("fx.transfer.copyPlace")));}
    // Take the source before the export queues, as a cross-device copy does: closing its
    // window while this waits for a slot must not fail an export already accepted.
    let held=if file.remote { Some(super::lendable(&file.id)?) } else { None };
    export_held(held, files, targets, emit)
}
#[cfg(target_os = "macos")]
pub(super) fn export_held(held: Option<Arc<Connection>>, files: &[super::export::File], targets: &[PathBuf], emit: Emit) -> io::Result<()> {
    let file=files.first().ok_or_else(||error(tr!("fx.chooseFile")))?;
    let control=Arc::new(Control::default());
    // A Finder promise's write: its queue counts it (and keeps counting after this job).
    control.promise.store(super::PROMISE_WRITE.with(|p| p.get()), Ordering::Relaxed);
    let job=crate::store::new_id();
    if !super::admit(&job, &file.id, &control) { return Err(error(super::closing())); }
    emit(json!({"type":"files_job","id":file.id,"job":job,"state":"queued","kind":"export","file":file.name}));
    let result: io::Result<()>=(|| {
        let _slot=slot(&control)?;
        let mut src=Endpoint::new(held.as_deref(),&control)?;
        let mut dst=Endpoint{sftp:None,cfg:None};
        let mut cx=Context{control:control.clone(),emit:emit.clone(),id:file.id.clone(),job:job.clone(),
            policy:"exclusive".into(),compare_contents:false,moving:false,modes:true,same_fs:false,target_windows:false,normalizing_tree:false,done:0,last:Instant::now()-Duration::from_secs(1)};
        for(file,target)in files.iter().zip(targets){cx.copy(&mut src,&mut dst,&file.path()?.to_string_lossy(),&target.to_string_lossy(),0)?;}
        Ok(())
    })();
    jobs().lock().unwrap().remove(&job);
    super::cleanup_retired(&file.id);
    emit(json!({"type":"files_job","id":file.id,"job":job,"state":if result.is_ok(){"completed"}else if control.cancel.load(Ordering::Relaxed){"cancelled"}else{"failed"},"error":result.as_ref().err().map(super::error_text)}));
    result
}
pub fn start(v: Value, host: Host, emit: Emit) {
    let id = host.id.clone();
    let key = super::scoped_id(&id, &v["window"]);
    // The page's own handle for this request, so its job can be matched to what was asked
    // (for a retry of what is left). Not a secret, and never a path or a token.
    let req: String = v["req"].as_str().unwrap_or("").chars().filter(|c| c.is_ascii_alphanumeric()).take(64).collect();
    // Another device's files (another tab, or another file window's page) as the source; the
    // job belongs to the destination device, where it shows and can be cancelled.
    let source_key = v["from_id"].as_str().filter(|f| !f.is_empty()).map(|f| {
        let window = if v["from_window"].is_string() { &v["from_window"] } else { &v["window"] };
        super::scoped_id(f, window)
    });
    // One device even when the copy came from another window of it: then the guards against
    // copying a folder into itself and the rename-for-move apply as usual.
    let same_device = v["from_id"].as_str().is_none_or(|f| f.is_empty() || f == id);
    // Capture the source connection before the job queues: closing its window later must
    // not invalidate a copy already accepted by the destination window.
    let held_source = if v["from"] == "remote" && !same_device {
        source_key.as_ref().map(|k| super::transfer_source(k, v["from_clip"].as_str(), v["from_drag"].as_str())).transpose()
    } else { Ok(None) };
    let source_closed = held_source.is_err();
    let job = crate::store::new_id();
    let control = Arc::new(Control::default());
    if !super::admit(&job, &key, &control) {
        emit(json!({"type":"files_job","id":id,"job":job,"req":req,"state":"failed","error":super::closing(),"completed_names":[]}));
        return;
    }
    {
        let mut q = jobs().lock().unwrap();
        if q.len() > 32 {
            q.remove(&job);
            emit(
                json!({"type":"files_job","id":id,"job":job,"req":req,"state":"failed","error":tr!("fx.transfer.queueFull"),"completed_names":[]}),
            );
            return;
        }
    }
    emit(json!({"type":"files_job","id":id,"job":job,"req":req,"state":"queued","moving":v["move"]}));
    std::thread::spawn(move || {
        // Top-level names finished (copied, moved, or skipped by the policy) and the one being
        // worked on: after a failure or cancel, a retry offers only what is left.
        super::preview_cache::invalidate_all();
        let mut completed: Vec<String> = Vec::new();
        let mut partial: Option<(String, bool)> = None;
        let result = (|| -> io::Result<()> {
            let _slot = slot(&control)?;
            let from_remote = v["from"] == "remote";
            let to_remote = v["to"] == "remote";
            if !(v["from"] == "remote" || v["from"] == "local")
                || !(v["to"] == "remote" || v["to"] == "local")
            {
                return Err(error(tr!("fx.transfer.badPlace")));
            }
            // Only the remote ends need a device connection: this computer's own files are
            // copied without one (a file window with no device yet).
            let dst_c = if to_remote || (from_remote && same_device) { Some(connection(&key)?) } else { None };
            let src_c = match (&source_key, from_remote) {
                (_, false) => None,
                (Some(_), true) if !same_device => Some(held_source.map_err(|_| error(tr!("fx.transfer.sourceClosed")))?.ok_or_else(|| error(tr!("fx.transfer.sourceCheck")))?),
                _ => dst_c.clone(),
            };
            let (src_c, dst_c) = (src_c.filter(|_| from_remote), dst_c.filter(|_| to_remote));
            let mut src_path = get(&v, "source");
            let mut dst_path = get(&v, "destination");
            if let Some(c) = &src_c {
                src_path = remote_path(&src_path, &c.home);
            }
            if let Some(c) = &dst_c {
                dst_path = remote_path(&dst_path, &c.home);
            }
            if src_path.is_empty() || dst_path.is_empty() {
                return Err(error(tr!("fx.transfer.checkPlace")));
            }
            let src_windows = src_c.as_ref().map_or(cfg!(windows), |c| c.windows);
            let dst_windows = dst_c.as_ref().map_or(cfg!(windows), |c| c.windows);
            // The one remote end rsync can reach (it runs between this computer and a device).
            let rsync_end = src_c.as_ref().or(dst_c.as_ref()).cloned();
            let moving = v["move"] == true;
            let requested_policy = get(&v, "policy");
            let (policy, compare_contents) = match requested_policy.as_str() {
                "compare" => ("replace".into(), true),
                "skip" | "keep" | "replace" => (requested_policy, false),
                _ => return Err(error(tr!("fx.transfer.policy"))),
            };
            let names = v["names"]
                .as_array()
                .ok_or_else(|| error(tr!("fx.chooseFile")))?;
            if names.is_empty() || names.len() > 10_000 {
                return Err(error(tr!("fx.transfer.count")));
            }
            let mut src = Endpoint::new(src_c.as_deref(), &control)?;
            let mut dst = Endpoint::new(dst_c.as_deref(), &control)?;
            // Two saved devices can be one machine (a LAN and a Tailscale entry): a folder made
            // through the source and seen through the destination means one filesystem, where a
            // copy into itself is refused and replacing "the other" copy would delete the only one.
            let mut same_fs = same_device || (!from_remote && !to_remote);
            if !same_fs && from_remote && to_remote {
                if let Ok(real) = src.sftp.as_mut().map_or(Ok(src_path.clone()), |s| s.realpath(&src_path)) {
                    let marker = join(&real, &format!(".itda-same-{}", crate::store::new_id()))?;
                    if src.mkdir(&marker).is_ok() {
                        same_fs = matches!(dst.stat(&marker), Ok(Some(_)));
                        let _ = src.remove(&marker, true);
                    }
                }
            }
            if from_remote == to_remote {
                src_path = if let Some(s) = &mut src.sftp {
                    s.realpath(&src_path)?
                } else {
                    super::canonical(&src_path)?
                };
                dst_path = if let Some(s) = &mut dst.sftp {
                    s.realpath(&dst_path)?
                } else {
                    super::canonical(&dst_path)?
                };
            }
            if !to_remote {
                DownloadStage::sweep(Path::new(&dst_path));
            }
            let mut cx = Context {
                control: control.clone(),
                emit: emit.clone(),
                id: id.clone(),
                job: job.clone(),
                policy,
                compare_contents,
                moving,
                modes: !(from_remote && src_windows),
                same_fs,
                target_windows: dst_windows,
                normalizing_tree: false,
                done: 0,
                last: Instant::now() - Duration::from_secs(1),
            };
            // Probe rsync once per job. Failure to offer it falls back to SFTP, before any data
            // changes. Explicit delta mode reports the missing capability instead.
            let requested = get(&v, "engine");
            let mut delta = None;
            // Every name written to a Windows side is checked before anything is created, so
            // a refused name deep in a folder leaves no half-copied folder behind.
            let mut normalizing = std::collections::HashSet::new();
            if dst_windows {
                let mut unique = std::collections::HashSet::new();
                for n in names {
                    let n = n.as_str().ok_or_else(|| error(tr!("fx.badName")))?;
                    name(n)?;
                    windows_target(n, n)?;
                    if !unique.insert(windows_name_key(n)) { return Err(error(tr!("fx.transfer.windowsDupes"))); }
                    // rsync can rename the top-level argument explicitly; only names
                    // inside a folder need the component-by-component SFTP path.
                    let mut changes = false;
                    let from = if from_remote {
                        join(&src_path, n)?
                    } else {
                        Path::new(&src_path).join(n).to_string_lossy().into_owned()
                    };
                    if src.stat(&from)?.is_some_and(|e| e.dir && !e.link) {
                        changes |= windows_tree(&mut src, &from, n, 0, &control)?;
                    }
                    if changes { normalizing.insert(n.to_string()); }
                }
            }
            for n in names {
                control.check()?;
                let n = n.as_str().ok_or_else(|| error(tr!("fx.badName")))?;
                name(n)?;
                let from = if from_remote {
                    join(&src_path, n)?
                } else {
                    Path::new(&src_path).join(n).to_string_lossy().into_owned()
                };
                cx.normalizing_tree = normalizing.contains(n);
                let to_name = destination_name(n,dst_windows);
                let to = if to_remote {
                    join(&dst_path, &to_name)?
                } else {
                    Path::new(&dst_path).join(&to_name).to_string_lossy().into_owned()
                };
                let compare = |p: &str| {
                    let p = p.replace('\\', "/");
                    if src_windows {
                        windows_name_key(&p)
                    } else {
                        p
                    }
                };
                let (f, t) = (compare(&from), compare(&to));
                if from_remote == to_remote
                    && same_fs
                    && (f == t || t.starts_with(&format!("{}/", f.trim_end_matches('/'))))
                {
                    return Err(error(
                        tr!("fx.transfer.intoSelf"),
                    ));
                }
                let entry = src
                    .stat(&from)?
                    .ok_or_else(|| error(tr!("fx.transfer.noSource")))?;
                partial = Some((n.to_string(), entry.dir));
                let destination = dst.stat(&to)?;
                if destination
                    .as_ref()
                    .is_some_and(|d| d.dir != entry.dir || d.link)
                {
                    return Err(error(
                        tr!("fx.transfer.kindConflict"),
                    ));
                }
                if requested == "rsync" && cx.normalizing_tree {
                    return Err(error(tr!("fx.transfer.nfcRsync")));
                }
                let candidate = !cx.normalizing_tree && (requested == "rsync" || entry.dir || destination.is_some())
                    && requested != "sftp"
                    && from_remote != to_remote
                    && !moving
                    && cx.policy == "replace"
                    && !entry.link
                    && (requested == "rsync" || entry.dir || entry.size >= 8 << 20);
                let can_delta = if candidate {
                    *delta.get_or_insert_with(|| rsync_end.as_ref().is_some_and(|c| rsync_available() && probe_rsync(&c.cfg, &control)))
                } else {
                    false
                };
                if requested == "rsync" && !can_delta {
                    return Err(error(
                        tr!("fx.transfer.rsyncNotHere"),
                    ));
                }
                if can_delta {
                    emit(
                        json!({"type":"files_job","id":id,"job":job,"state":"running","file":n,"engine":"rsync","resume_mode":"rsync","resumed_bytes":0,"bytes":null,"total":null,"detail":tr!("fx.transfer.rsyncComparing")}),
                    );
                    let rc = rsync_end.as_ref().ok_or_else(|| error(tr!("fx.transfer.rsyncUnavailable")))?;
                    match run_rsync(&rc.cfg, &from, &to, from_remote, entry.dir, cx.compare_contents, &control) {
                        Ok(()) => cx.done += 1,
                        // Asked for rsync: say why it failed. Chosen automatically: an rsync
                        // that won't run here (version, paths) shouldn't fail the copy, so
                        // the ordinary transfer does it ("replace" policy, nothing moved).
                        Err(e) if requested == "rsync" || control.cancel.load(Ordering::Relaxed) => return Err(e),
                        Err(e) => {
                            crate::log!("files: rsync failed, copying over SFTP instead: {e}");
                            emit(
                                json!({"type":"files_job","id":id,"job":job,"state":"running","file":n,"engine":"sftp","resume_mode":null,"detail":tr!("fx.transfer.rsyncFallback")}),
                            );
                            cx.copy(&mut src, &mut dst, &from, &to, 0)?;
                        }
                    }
                } else {
                    cx.copy(&mut src, &mut dst, &from, &to, 0)?;
                }
                completed.push(n.to_string());
                partial = None;
            }
            Ok(())
        })();
        jobs().lock().unwrap().remove(&job);
        super::preview_cache::invalidate_all();
        super::cleanup_retired(&key);
        let cancelled = control.cancel.load(Ordering::Relaxed);
        // A cancel ends the job's SSH sessions, so the error may only be their broken pipe.
        let error = result.err().map(|e| {
            if cancelled {
                tr!("fx.cancelled").to_string()
            } else {
                super::error_text(&e)
            }
        });
        let partial = partial.filter(|_| error.is_some()).map(|(name, dir)| json!({"name":name,"dir":dir}));
        emit(
            json!({"type":"files_job","id":id,"job":job,"req":req,"state":if error.is_none(){"completed"}else if cancelled{"cancelled"}else{"failed"},"error":error,
                "completed_names":completed,"partial":partial,"source_closed":source_closed&&error.is_some()}),
        );
    });
}
/// Every name under a source folder, checked against what Windows can store.
fn windows_tree(src: &mut Endpoint, path: &str, shown: &str, depth: usize, c: &Control) -> io::Result<bool> {
    c.check()?;
    if depth > 128 {
        return Err(error(tr!("fx.transfer.tooDeep")));
    }
    let mut changes = false;
    let mut unique = std::collections::HashSet::new();
    for e in src.list(path)? {
        let shown = format!("{shown}/{}", e.name);
        windows_target(&e.name, &shown)?;
        if !unique.insert(windows_name_key(&e.name)) { return Err(error(tr!("fx.transfer.windowsDupe", name = shown))); }
        changes |= destination_name(&e.name,true) != e.name;
        if e.dir && !e.link {
            changes |= windows_tree(src, &join(path, &e.name)?, &shown, depth + 1, c)?;
        }
    }
    Ok(changes)
}
fn rsync_exe() -> Option<PathBuf> {
    let name = if cfg!(windows) { "rsync.exe" } else { "rsync" };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}
pub fn rsync_available() -> bool {
    #[cfg(windows)]
    {
        return rsync_exe()
            .is_some_and(|p| p.parent().is_some_and(|p| p.join("cygpath.exe").is_file()));
    }
    #[cfg(not(windows))]
    {
        rsync_exe().is_some()
    }
}
fn rsync_local_path(path: &str) -> io::Result<String> {
    #[cfg(windows)]
    {
        let exe = rsync_exe()
            .and_then(|p| p.parent().map(|p| p.join("cygpath.exe")))
            .ok_or_else(|| error(tr!("fx.transfer.rsyncNoTool")))?;
        let out = Command::new(exe).args(["-u", "--", path]).output()?;
        if !out.status.success() {
            return Err(error(tr!("fx.transfer.rsyncPath")));
        }
        let value =
            String::from_utf8(out.stdout).map_err(|_| error(tr!("fx.transfer.rsyncEncoding")))?;
        Ok(value.trim_end_matches(['\r', '\n']).to_string())
    }
    #[cfg(not(windows))]
    {
        Ok(path.to_string())
    }
}
/// Quote for the remote (POSIX) shell.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Quote one word of rsync's -e command. rsync splits it itself, honouring '...' and "..."
/// but not the shell's '\'' escape, so a word with ' goes in double quotes instead.
fn rsync_word(s: &str) -> io::Result<String> {
    if !s.contains('\'') {
        Ok(format!("'{s}'"))
    } else if !s.contains('"') && !s.contains('\\') {
        Ok(format!("\"{s}\""))
    } else {
        Err(error(tr!("fx.transfer.rsyncQuote")))
    }
}
fn run(mut cmd: Command, c: &Control, timeout: Option<Duration>) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    crate::tunnel::register_child(&child);
    let pipe = child.stderr.take().unwrap();
    let log = Arc::new(Mutex::new(String::new()));
    let l = log.clone();
    let logger = std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(pipe).lines().map_while(Result::ok) {
            let mut l = l.lock().unwrap();
            l.push_str(&line);
            l.push('\n');
            if l.len() > 8192 {
                let at = l
                    .char_indices()
                    .find(|(i, _)| *i >= l.len() - 4096)
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                l.drain(..at);
            }
        }
    });
    let child = Arc::new(Mutex::new(child));
    c.attach(child.clone())?;
    let start = Instant::now();
    loop {
        if let Err(e) = c.check() {
            let mut ch = child.lock().unwrap();
            let _ = ch.kill();
            let _ = ch.wait();
            return Err(e);
        }
        if timeout.is_some_and(|d| start.elapsed() > d) {
            let mut ch = child.lock().unwrap();
            let _ = ch.kill();
            let _ = ch.wait();
            return Err(error(tr!("fx.transfer.sshProbeTimeout")));
        }
        if let Some(status) = child.lock().unwrap().try_wait()? {
            let _ = logger.join();
            return if status.success() {
                Ok(())
            } else {
                Err(error(tr!("fx.transfer.rsyncFailed", error = log.lock().unwrap().trim())))
            };
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
fn probe_rsync(cfg: &SshCfg, c: &Control) -> bool {
    let Ok(mut cmd) = crate::tunnel::ssh_command(cfg) else {
        return false;
    };
    let Ok(target) = crate::tunnel::ssh_target(cfg) else {
        return false;
    };
    cmd.arg(target)
        .arg(r#"test -n "$HOME" && command -v rsync >/dev/null && rsync --version"#);
    run(cmd, c, Some(Duration::from_secs(12))).is_ok()
}
fn run_rsync(
    cfg: &SshCfg,
    from: &str,
    to: &str,
    download: bool,
    dir: bool,
    compare_contents: bool,
    c: &Control,
) -> io::Result<()> {
    run(rsync_command(cfg, from, to, download, dir, compare_contents)?, c, None)
}
fn rsync_command(cfg: &SshCfg, from: &str, to: &str, download: bool, dir: bool, compare_contents: bool) -> io::Result<Command> {
    let mut ssh = crate::tunnel::ssh_command(cfg)?;
    ssh.args(["-o", "ControlMaster=no", "-o", "ControlPath=none"]);
    let mut shell = rsync_word(&ssh.get_program().to_string_lossy())?;
    for arg in ssh.get_args() {
        shell.push(' ');
        shell.push_str(&rsync_word(&arg.to_string_lossy())?);
    }
    // The account is in the ssh command (-l), so names with '@' work here too.
    let target = crate::tunnel::ssh_target(cfg)?;
    let target = if target.contains(':') { format!("[{target}]") } else { target };
    let suffix = if dir { "/" } else { "" };
    let remote = |p: &str| format!("{target}:{}", quote(&format!("{p}{suffix}")));
    let mut cmd = Command::new(rsync_exe().ok_or_else(|| error(tr!("fx.transfer.rsyncMissing")))?);
    for (k, v) in ssh.get_envs() {
        if let Some(v) = v {
            cmd.env(k, v);
        }
    }
    // rsync 3.2.4+ protects remote paths itself; the paths above are already quoted for the
    // remote shell, so ask for the old behaviour, also over an inherited RSYNC_PROTECT_ARGS
    // (as rsync's manual advises for manual quoting; openrsync ignores both).
    cmd.env("RSYNC_OLD_ARGS", "1").env("RSYNC_PROTECT_ARGS", "0");
    if compare_contents {
        cmd.arg("--checksum");
    }
    cmd.args(["-rlt", "--partial-dir=.itda-partial", "--stats", "-e"])
        .arg(shell)
        .arg("--");
    if download {
        cmd.arg(remote(from))
            .arg(format!("{}{suffix}", rsync_local_path(to)?));
    } else {
        cmd.arg(format!("{}{suffix}", rsync_local_path(from)?))
            .arg(remote(to));
    }
    Ok(cmd)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (PathBuf, Endpoint, Endpoint, Context) {
        let root = std::env::temp_dir().join(format!("itda-copy-test-{}", crate::store::new_id()));
        std::fs::create_dir_all(root.join("from")).unwrap();
        std::fs::create_dir_all(root.join("to")).unwrap();
        let cx = Context {
            control: Arc::new(Control::default()),
            emit: Arc::new(|_| {}),
            id: "test".into(),
            job: "test".into(),
            policy: "keep".into(),
            compare_contents: false,
            moving: false,
            modes: true,
            same_fs: true,
            target_windows: false,
            normalizing_tree: false,
            done: 0,
            last: Instant::now() - Duration::from_secs(1),
        };
        (root, Endpoint { sftp: None, cfg: None }, Endpoint { sftp: None, cfg: None }, cx)
    }

    #[test]
    fn windows_destinations_compose_names_and_keep_source_bytes() {
        let nfd="정보공개 결정통지서(접수번호_12345678).pdf";
        let nfc="정보공개 결정통지서(접수번호_12345678).pdf";
        assert_eq!(destination_name(nfd,true),nfc);
        assert_eq!(destination_name(nfd,false),nfd);
        assert_eq!(windows_name_key(nfd),windows_name_key(nfc));
        assert_eq!(destination_leaf(&format!("/existing/가/{nfd}"),true),format!("/existing/가/{nfc}"));
        let (root,mut src,mut dst,mut cx)=fixture();
        let from=root.join("from"); let to=root.join("to");
        std::fs::create_dir(from.join("폴더")).unwrap();
        std::fs::write(from.join(nfd),b"%PDF-1.4 synthetic bytes\n").unwrap();
        std::fs::write(from.join("폴더/한글.txt"),b"nested bytes").unwrap();
        assert!(windows_tree(&mut src,&from.to_string_lossy(),"source",0,&cx.control).unwrap());
        cx.target_windows=true; cx.normalizing_tree=true; cx.policy="replace".into();
        cx.copy(&mut src,&mut dst,&from.to_string_lossy(),&to.to_string_lossy(),0).unwrap();
        assert_eq!(std::fs::read(to.join(nfc)).unwrap(),b"%PDF-1.4 synthetic bytes\n");
        assert_eq!(std::fs::read(to.join("폴더/한글.txt")).unwrap(),b"nested bytes");
        assert_eq!(std::fs::read(from.join(nfd)).unwrap(),b"%PDF-1.4 synthetic bytes\n");
        #[cfg(windows)]
        for entry in std::fs::read_dir(&to).unwrap() { let name=entry.unwrap().file_name().to_string_lossy().into_owned(); assert_eq!(destination_name(&name,true),name); }
        // Existing normalized names still use the normal conflict policy.
        cx.policy="keep".into();
        cx.copy(&mut src,&mut dst,&from.join(nfd).to_string_lossy(),&to.join(nfd).to_string_lossy(),0).unwrap();
        assert_eq!(std::fs::read_dir(&to).unwrap().count(),3);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn normalization_aliases_are_rejected_before_writing() {
        let (root,mut src,_,cx)=fixture();
        std::fs::write(root.join("from/가.txt"),b"composed").unwrap();
        std::fs::write(root.join("from/가.txt"),b"decomposed").unwrap();
        assert_eq!(std::fs::read_dir(root.join("from")).unwrap().count(),2);
        assert!(windows_tree(&mut src,&root.join("from").to_string_lossy(),"source",0,&cx.control).is_err());
        assert_eq!(std::fs::read_dir(root.join("to")).unwrap().count(),0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn interrupted_sftp_download_reuses_only_a_verified_prefix() {
        let server = std::env::var_os("ITDA_SFTP_SERVER").map(PathBuf::from).unwrap_or_else(|| "/usr/libexec/sftp-server".into());
        if !server.is_file() { return; }
        let (root, _, mut dst, mut cx) = fixture();
        cx.policy = "replace".into();
        let from = root.join("from/source.bin");
        let to = root.join("to/target.bin");
        let payload: Vec<u8> = (0..((8 << 20) + 19)).map(|i| (i % 239) as u8).collect();
        let log = root.join("sftp.log");
        let source = |transport: &Control| {
            let cfg = SshCfg { host: "fixture".into(), port: 22, user: "fixture".into(), pass: String::new(),
                vnc_port: 0, key: String::new(), key_pass: String::new(), key_alias: String::new() };
            let child = Command::new(&server).args(["-e", "-l", "INFO"])
                .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(File::create(&log).unwrap()).spawn().unwrap();
            Endpoint { sftp: Some(Sftp::start(child, transport).unwrap()), cfg: Some(cfg) }
        };
        let write_source = |bytes: &[u8], seconds| {
            fs::write(&from, bytes).unwrap();
            OpenOptions::new().write(true).open(&from).unwrap()
                .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(seconds))).unwrap();
            fs::write(&to, b"existing destination").unwrap();
        };
        let copy = |cx: &mut Context, src: &mut Endpoint, dst: &mut Endpoint| {
            cx.last = Instant::now() - Duration::from_secs(1);
            cx.copy(src, dst, from.to_str().unwrap(), to.to_str().unwrap(), 0)
        };
        let saved = || -> DownloadCheckpoint {
            let dir = fs::read_dir(to.parent().unwrap()).unwrap().flatten()
                .find(|e| e.file_name().to_string_lossy().ends_with(".partial")).expect("checkpoint directory");
            serde_json::from_reader(File::open(dir.path().join("source.json")).unwrap()).unwrap()
        };
        let recorded_reads = || -> u64 {
            let text = fs::read_to_string(&log).unwrap();
            text.lines().filter_map(|line| line.split_once("bytes read ")
                .and_then(|(_, suffix)| suffix.split_whitespace().next()?.parse::<u64>().ok()))
                .sum()
        };
        for (index, change) in ["none", "mtime", "head", "tail", "compare"].into_iter().enumerate() {
            let seconds = 1_780_000_000 + index as u64 * 10;
            write_source(&payload, seconds);
            let transport = Arc::new(Control::default());
            let mut remote = source(&transport);
            let entry = remote.stat(from.to_str().unwrap()).unwrap().unwrap();
            let stage = DownloadStage::new(remote.cfg.as_ref().unwrap(), from.to_str().unwrap(), to.to_str().unwrap()).unwrap();
            assert!(stage.copy(remote.sftp.as_mut().unwrap(), from.to_str().unwrap(), &entry, &cx.control,
                |n, _| if n >= 3 << 20 { transport.stop(); }).is_err());
            drop(remote);
            assert_eq!(fs::read(&to).unwrap(), b"existing destination");
            let checkpoint = saved();
            assert_eq!((checkpoint.size, checkpoint.modified), (payload.len() as u64, seconds));
            assert!((2 * RESUME_SAMPLE + 1..payload.len() as u64).contains(&checkpoint.bytes));

            let mut expected = payload.clone();
            if change != "none" {
                let changed_at = match change {
                    "tail" => checkpoint.bytes as usize - 1,
                    "compare" => RESUME_SAMPLE as usize,
                    _ => 0,
                };
                expected[changed_at] ^= 1;
                write_source(&expected, seconds + u64::from(change == "mtime"));
            }
            let compare = change == "compare";
            cx.compare_contents = compare;
            if compare {
                fs::write(&to, &payload).unwrap();
                File::open(&to).unwrap().set_times(
                    fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(seconds)),
                ).unwrap();
            }
            let resumed = Arc::new(Mutex::new(Vec::new()));
            let events = resumed.clone();
            cx.emit = Arc::new(move |e| events.lock().unwrap().push(e));
            let control = cx.control.clone();
            copy(&mut cx, &mut source(&control), &mut dst).unwrap();
            let offset = if change == "none" { checkpoint.bytes } else { 0 };
            let sampled = match change {
                "none" | "tail" => 2 * RESUME_SAMPLE,
                "head" => RESUME_SAMPLE,
                _ => 0,
            };
            let comparison_bytes = if compare { expected.len() as u64 } else { 0 };
            assert_eq!(recorded_reads(), expected.len() as u64 - offset + sampled + comparison_bytes, "SFTP server byte count: {change}");
            assert_eq!(Sha256::digest(fs::read(&to).unwrap()), Sha256::digest(expected));
            let events = resumed.lock().unwrap();
            if compare {
                assert!(events.iter().any(|e| e["bytes"].is_number()));
                assert!(events.iter().all(|e| e["resumed_bytes"].as_u64().unwrap_or(0) == 0));
                assert_eq!(saved().bytes, checkpoint.bytes);
                DownloadStage::discard(&stage.checkpoint);
            } else {
                let mut progress = events.iter().filter(|e| e["bytes"].is_number()).peekable();
                assert!(progress.peek().is_some());
                assert!(progress.all(|e| e["resumed_bytes"].as_u64() == Some(offset) && e["resume_mode"] == "sftp"));
            }
            assert_eq!(fs::read_dir(to.parent().unwrap()).unwrap().count(), 1);
        }

        cx.compare_contents = false;
        write_source(&payload, 1_780_000_030);
        let control = cx.control.clone();
        let stop = control.clone();
        cx.emit = Arc::new(move |e| { if e["bytes"].as_u64().unwrap_or(0) > 0 { stop.stop(); } });
        assert!(copy(&mut cx, &mut source(&control), &mut dst).is_err());
        assert_eq!(fs::read(&to).unwrap(), b"existing destination");
        assert_eq!(fs::read_dir(to.parent().unwrap()).unwrap().count(), 1, "cancel left staging");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn interrupted_sftp_upload_restarts_with_the_previous_destination_intact() {
        let server = std::env::var_os("ITDA_SFTP_SERVER")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/usr/libexec/sftp-server".into());
        if !server.is_file() {
            return;
        }
        let (root, mut src, mut dst, mut cx) = fixture();
        let log = root.join("sftp-upload.log");
        let connect = |control: &Control| {
            let child = Command::new(&server)
                .args(["-e", "-l", "INFO"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(File::create(&log).unwrap())
                .spawn()
                .unwrap();
            Sftp::start(child, control).unwrap()
        };
        let from = root.join("from/file.bin");
        let to = root.join("to/file.bin");
        let payload = vec![19; 9 << 20];
        fs::write(&from, &payload).unwrap();
        fs::write(&to, b"old destination").unwrap();
        cx.policy = "replace".into();
        cx.same_fs = false;
        let transport = Arc::new(Control::default());
        dst.sftp = Some(connect(&transport));
        cx.emit = Arc::new(move |event| {
            if event["bytes"].as_u64().is_some_and(|n| n > 0) {
                assert_eq!(event["resume_mode"], "restart");
                transport.stop();
            }
        });
        let copy = |cx: &mut Context, src: &mut Endpoint, dst: &mut Endpoint| {
            cx.last = Instant::now() - Duration::from_secs(1);
            cx.copy(src, dst, from.to_str().unwrap(), to.to_str().unwrap(), 0)
        };
        assert!(copy(&mut cx, &mut src, &mut dst).is_err());
        assert_eq!(fs::read(&to).unwrap(), b"old destination");
        assert_eq!(fs::read(&from).unwrap(), payload);
        dst.sftp.take();
        let before_retry: Vec<_> = fs::read_dir(root.join("to"))
            .unwrap().map(|entry| entry.unwrap().path()).collect();
        assert!(before_retry.iter().all(|file| !file.is_dir()), "upload created a download checkpoint");
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        cx.emit = Arc::new(move |event| seen.lock().unwrap().push(event));
        dst.sftp = Some(connect(&cx.control));
        copy(&mut cx, &mut src, &mut dst).unwrap();
        assert_eq!(Sha256::digest(fs::read(&to).unwrap()), Sha256::digest(&payload));
        let written: u64 = fs::read_to_string(&log).unwrap().lines().filter_map(|line| {
            let (_, written) = line.strip_prefix("close ")?.rsplit_once(" written ")?;
            written.trim().parse::<u64>().ok()
        }).sum();
        assert_eq!(written, payload.len() as u64, "retry did not upload the entire file");
        let events = events.lock().unwrap();
        assert!(events.iter().any(|event| event["bytes"] == payload.len() as u64));
        assert!(events.iter().all(|event| event["resume_mode"] == "restart" && event["resumed_bytes"] == 0));
        // The retry wrote through a fresh staging name even if the disconnected server
        // left its old partial behind.
        assert!(before_retry.iter().filter(|path| **path != to).all(|path| {
            fs::metadata(path).is_ok_and(|meta| meta.len() < payload.len() as u64)
        }));
        drop(dst);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn expires_only_old_checkpoint_directories_with_the_expected_files() {
        let (root, _, _, _) = fixture();
        let parent = root.join("to");
        let cfg = SshCfg { host: "fixture".into(), port: 22, user: "fixture".into(), pass: String::new(),
            vnc_port: 0, key: String::new(), key_pass: String::new(), key_alias: String::new() };
        let checkpoint = |label: &str, old: bool| {
            let to = parent.join(label);
            let stage = DownloadStage::new(&cfg, "source", to.to_str().unwrap()).unwrap();
            fs::write(stage.data(), b"partial").unwrap();
            let manifest = File::create(stage.work.join("source.json")).unwrap();
            if old {
                manifest.set_times(fs::FileTimes::new().set_modified(
                    std::time::SystemTime::now() - CHECKPOINT_MAX_AGE - Duration::from_secs(3600)
                )).unwrap();
            }
            drop(manifest);
            rename_local(&stage.work.to_string_lossy(), &stage.checkpoint.to_string_lossy(), false).unwrap();
            stage.checkpoint.clone()
        };
        let stale = checkpoint("old", true);
        let fresh = checkpoint("new", false);
        let unrelated = checkpoint("unrelated", true);
        fs::write(unrelated.join("notes.txt"), "leave alone").unwrap();
        let foreign_name = parent.join(".itda-download-custom.partial");
        fs::create_dir(&foreign_name).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
            assert_ne!(fs::metadata(&fresh).unwrap().file_attributes() & FILE_ATTRIBUTE_HIDDEN, 0);
        }
        let owned = DownloadStage::is_checkpoint(&stale);
        DownloadStage::sweep(&parent);
        #[cfg(not(windows))]
        assert!(owned);
        assert_eq!(stale.exists(), !owned, "only checkpoints owned by the current user can expire");
        assert!(fresh.exists() && unrelated.join("notes.txt").exists() && foreign_name.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_relay_keeps_transaction_and_move_guards() {
        let server = std::env::var_os("ITDA_SFTP_SERVER").map(PathBuf::from).unwrap_or_else(|| "/usr/libexec/sftp-server".into());
        if !server.is_file() { return; }
        let (root, mut src, mut dst, mut cx) = fixture();
        let open = |c: &Control| Sftp::start(Command::new(&server).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap(), c).unwrap();
        src.sftp = Some(open(&cx.control)); dst.sftp = Some(open(&cx.control));
        cx.same_fs = false; cx.policy = "replace".into();
        let from = root.join("from/한글.bin").to_string_lossy().into_owned();
        let to = root.join("to/한글.bin").to_string_lossy().into_owned();
        let data: Vec<u8> = (0..(3 * 1024 * 1024 + 7)).map(|i| (i % 239) as u8).collect();
        std::fs::write(&from, &data).unwrap();std::fs::write(&to, b"old target").unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));let seen = events.clone();
        cx.emit = Arc::new(move |v| seen.lock().unwrap().push(v));
        cx.copy(&mut src, &mut dst, &from, &to, 0).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), data);assert_eq!(std::fs::read(&from).unwrap(), data);
        let steps:Vec<u64> = events.lock().unwrap().iter().filter_map(|v|v["bytes"].as_u64()).collect();
        assert!(steps.windows(2).all(|n|n[0]<=n[1]));assert!(steps.iter().any(|&n|n>0&&n<data.len()as u64));
        // A cross-device move runs the same stream, verifies hashes, then removes the source.
        cx.moving = true;
        cx.copy(&mut src, &mut dst, &from, &to, 0).unwrap();
        assert!(!Path::new(&from).exists());assert_eq!(std::fs::read(&to).unwrap(), data);
        drop((src,dst));
        // Cancellation during replacement leaves both the existing destination and source.
        std::fs::write(&from,&data).unwrap();std::fs::write(&to,b"keep existing").unwrap();
        cx.control = Arc::new(Control::default());cx.moving=true;
        let stop=cx.control.clone();cx.emit=Arc::new(move|v|{if v["bytes"].as_u64().is_some_and(|n|n>0){stop.stop();}});
        let mut src=Endpoint{sftp:Some(open(&cx.control)),cfg:None};let mut dst=Endpoint{sftp:Some(open(&cx.control)),cfg:None};
        assert!(cx.copy(&mut src,&mut dst,&from,&to,0).is_err());
        assert_eq!(std::fs::read(&to).unwrap(),b"keep existing");assert_eq!(std::fs::read(&from).unwrap(),data);
        drop((src,dst));std::fs::remove_dir_all(root).unwrap();
    }

    /// Between two devices a move must be a verified copy and delete, never a rename (which
    /// would act on the source device alone). Seen here as a new file, not the same inode.
    #[cfg(unix)]
    #[test]
    fn a_move_between_devices_copies_instead_of_renaming() {
        use std::os::unix::fs::MetadataExt;
        for same_fs in [true, false] {
            let (root, mut src, mut dst, mut cx) = fixture();
            cx.moving = true;
            cx.same_fs = same_fs;
            let (from, to) = (root.join("from/a.txt"), root.join("to/a.txt"));
            std::fs::write(&from, b"payload").unwrap();
            let inode = std::fs::metadata(&from).unwrap().ino();
            cx.copy(&mut src, &mut dst, &from.to_string_lossy(), &to.to_string_lossy(), 0).unwrap();
            assert!(!from.exists() && std::fs::read(&to).unwrap() == b"payload");
            assert_eq!(std::fs::metadata(&to).unwrap().ino() == inode, same_fs, "same_fs={same_fs}");
            std::fs::remove_dir_all(root).unwrap();
        }
    }
    #[test]
    fn copy_conflicts_folders_and_move() {
        let (r, mut a, mut b, mut cx) = fixture();
        let from = r.join("from/report.txt");
        let to = r.join("to/report.txt");
        std::fs::write(&from, b"new report").unwrap();
        std::fs::write(&to, b"old").unwrap();
        cx.copy(
            &mut a,
            &mut b,
            from.to_str().unwrap(),
            to.to_str().unwrap(),
            0,
        )
        .unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"old");
        assert_eq!(
            std::fs::read(r.join("to/report (2).txt")).unwrap(),
            b"new report"
        );
        cx.policy = "skip".into();
        cx.copy(
            &mut a,
            &mut b,
            from.to_str().unwrap(),
            to.to_str().unwrap(),
            0,
        )
        .unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"old");
        cx.policy = "replace".into();
        cx.copy(
            &mut a,
            &mut b,
            from.to_str().unwrap(),
            to.to_str().unwrap(),
            0,
        )
        .unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"new report");
        std::fs::create_dir(r.join("from/Folder")).unwrap();
        std::fs::write(r.join("from/Folder/nested"), b"nested").unwrap();
        std::fs::create_dir(r.join("to/Folder")).unwrap();
        cx.policy = "keep".into();
        cx.copy(
            &mut a,
            &mut b,
            r.join("from/Folder").to_str().unwrap(),
            r.join("to/Folder").to_str().unwrap(),
            0,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(r.join("to/Folder (2)/nested")).unwrap(),
            b"nested"
        );
        cx.moving = true;
        let moved = r.join("to/moved.txt");
        cx.copy(
            &mut a,
            &mut b,
            from.to_str().unwrap(),
            moved.to_str().unwrap(),
            0,
        )
        .unwrap();
        assert!(!from.exists());
        assert_eq!(std::fs::read(moved).unwrap(), b"new report");
        std::fs::remove_dir_all(r).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn sftp_content_comparison_replaces_skips_and_keeps_destination_on_cancel() {
        use std::os::unix::fs::MetadataExt;

        let server = std::env::var_os("ITDA_SFTP_SERVER")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/usr/libexec/sftp-server".into());
        if !server.is_file() {
            return;
        }
        let (root, mut src, mut dst, mut cx) = fixture();
        let child = Command::new(server)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        src.sftp = Some(Sftp::start(child, &cx.control).unwrap());
        cx.policy = "replace".into();
        cx.same_fs = false;

        let from = root.join("from/file.bin");
        let to = root.join("to/file.bin");
        let (source, target) = (from.to_str().unwrap(), to.to_str().unwrap());
        let time = UNIX_EPOCH + Duration::from_secs(1_750_000_000);
        let set = |path: &Path, bytes: &[u8]| {
            std::fs::write(path, bytes).unwrap();
            File::open(path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(time))
                .unwrap();
        };
        let new_bytes = vec![7; 4 << 20];
        let old_bytes = vec![3; new_bytes.len()];
        set(&from, &new_bytes);
        set(&to, &old_bytes);
        cx.copy(&mut src, &mut dst, source, target, 0).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), old_bytes);

        cx.compare_contents = true;
        cx.copy(&mut src, &mut dst, source, target, 0).unwrap();
        assert_eq!(Sha256::digest(std::fs::read(&to).unwrap()), Sha256::digest(&new_bytes));

        let inode = std::fs::metadata(&to).unwrap().ino();
        cx.copy(&mut src, &mut dst, source, target, 0).unwrap();
        assert_eq!(std::fs::metadata(&to).unwrap().ino(), inode, "identical copy wrote a replacement");

        let duplicate = root.join("from/duplicate.bin");
        set(&duplicate, &new_bytes);
        cx.moving = true;
        cx.copy(&mut src, &mut dst, duplicate.to_str().unwrap(), target, 0).unwrap();
        assert!(!duplicate.exists());
        assert_eq!(std::fs::metadata(&to).unwrap().ino(), inode, "identical move wrote a replacement");

        set(&to, &old_bytes);
        let cancel = cx.control.clone();
        cx.emit = Arc::new(move |event| {
            if event["bytes"].is_number() {
                cancel.stop();
            }
        });
        assert!(cx.copy(&mut src, &mut dst, source, target, 0).is_err());
        assert_eq!(std::fs::read(&to).unwrap(), old_bytes);
        assert_eq!(std::fs::read(&from).unwrap(), new_bytes);
        assert_eq!(std::fs::read_dir(root.join("to")).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancellation_keeps_source_and_existing_destination() {
        let (r, mut a, mut b, mut cx) = fixture();
        let from = r.join("from/big.bin");
        let to = r.join("to/big.bin");
        std::fs::write(&from, vec![17; 4 << 20]).unwrap();
        std::fs::write(&to, b"original").unwrap();
        cx.policy = "replace".into();
        let c = cx.control.clone();
        cx.emit = Arc::new(move |_| c.stop());
        assert!(cx
            .copy(
                &mut a,
                &mut b,
                from.to_str().unwrap(),
                to.to_str().unwrap(),
                0
            )
            .is_err());
        assert_eq!(std::fs::read(&to).unwrap(), b"original");
        assert_eq!(std::fs::metadata(from).unwrap().len(), 4 << 20);
        assert_eq!(std::fs::read_dir(r.join("to")).unwrap().count(), 1);
        std::fs::remove_dir_all(r).unwrap();
    }
    /// The job's end says which top-level names finished and which one was cut off, for a
    /// retry of what is left; the page's request handle comes back with it.
    #[test]
    #[cfg(unix)]
    fn a_failed_job_reports_finished_and_partial_names() {
        let root = std::env::temp_dir().join(format!("itda-job-test-{}", crate::store::new_id()));
        let (from, to) = (root.join("from"), root.join("to"));
        std::fs::create_dir_all(from.join("dir")).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(from.join("a.txt"), b"a").unwrap();
        std::fs::write(from.join("dir/x.txt"), b"x").unwrap();
        std::os::unix::fs::symlink("x.txt", from.join("dir/link")).unwrap();
        std::fs::write(from.join("b.txt"), b"b").unwrap();
        let run = |names: Value| {
            let (tx, rx) = std::sync::mpsc::channel();
            let tx = Mutex::new(tx);
            let v = json!({"from":"local","to":"local","source":from.to_str().unwrap(),"destination":to.to_str().unwrap(),
                "names":names,"policy":"keep","move":false,"engine":"sftp","req":"r1/../x"});
            start(v, Host { id: crate::store::new_id(), ..Default::default() }, Arc::new(move |e: Value| { let _ = tx.lock().unwrap().send(e); }));
            loop {
                let e = rx.recv_timeout(Duration::from_secs(20)).unwrap();
                let state = e["state"].as_str().unwrap_or("");
                if state != "running" { assert_eq!(e["req"], "r1x", "{e}"); }
                if ["completed", "failed", "cancelled"].contains(&state) { return e; }
            }
        };
        let e = run(json!(["a.txt", "missing.txt", "b.txt"]));
        assert_eq!(e["state"], "failed");
        assert_eq!(e["completed_names"], json!(["a.txt"]));
        assert!(e["partial"].is_null() && e["source_closed"] == false);
        let e = run(json!(["b.txt", "dir"]));
        assert_eq!(e["state"], "failed");
        assert_eq!(e["completed_names"], json!(["b.txt"]));
        assert_eq!(e["partial"], json!({"name":"dir","dir":true}));
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn shell_quote() {
        assert_eq!(quote("a'b c"), "'a'\\''b c'");
    }
    #[test]
    fn cancellation_is_immediate() {
        let c = Control::default();
        c.stop();
        assert_eq!(c.check().unwrap_err().kind(), io::ErrorKind::Interrupted);
    }
    /// rsync's -e words: plain ones in '...', ones with ' in "...", never the shell's '\''.
    #[test]
    fn rsync_words() {
        assert_eq!(rsync_word("/usr/bin/ssh").unwrap(), "'/usr/bin/ssh'");
        assert_eq!(rsync_word("/Users/O'Brien/.ssh/id").unwrap(), "\"/Users/O'Brien/.ssh/id\"");
        assert!(rsync_word("a'b\"c").is_err());
        assert!(rsync_word(r"C:\Users\O'Brien\key").is_err());
    }

    /// The rsync command: old-args mode, the account in the ssh command (an '@' in it is
    /// fine), and the remote side as host:'path' without the account.
    #[test]
    fn rsync_command_line() {
        if rsync_exe().is_none() {
            return;
        }
        let cfg = SshCfg { host: "pc.local".into(), port: 22, user: "me@outlook.com".into(), pass: String::new(), vnc_port: 5900, key: String::new(), key_pass: String::new(), key_alias: String::new() };
        let Ok(cmd) = rsync_command(&cfg, "/remote/a b.txt", "/tmp/x", true, false, false) else { return }; // no ssh here
        let env: Vec<_> = cmd.get_envs().filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned()))).collect();
        assert!(env.iter().any(|(k, v)| k == "RSYNC_OLD_ARGS" && v == "1"));
        assert!(env.iter().any(|(k, v)| k == "RSYNC_PROTECT_ARGS" && v == "0"));
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        let e = &args[args.iter().position(|a| a == "-e").unwrap() + 1];
        assert!(e.contains("'-l' 'me@outlook.com'"), "{e}");
        assert!(args.contains(&"pc.local:'/remote/a b.txt'".to_string()), "{args:?}");
        assert!(!args.iter().any(|a| a.contains("@pc.local")));
    }

    /// Real rsync over ssh to this machine: ITDA_RSYNC_TEST=user@host (key login).
    #[test]
    #[ignore]
    fn rsync_over_ssh() {
        let Ok(spec) = std::env::var("ITDA_RSYNC_TEST") else { return };
        let (user, host) = spec.split_once('@').unwrap();
        let cfg = SshCfg { host: host.into(), port: 22, user: user.into(), pass: String::new(), vnc_port: 5900, key: String::new(), key_pass: String::new(), key_alias: String::new() };
        let root = std::env::temp_dir().join(format!("itda-rsync-{}", crate::store::new_id()));
        std::fs::create_dir_all(root.join("to")).unwrap();
        let from = root.join("it's a file.txt");
        std::fs::write(&from, b"over rsync").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let to = root.join("to").join("got.txt");
        run_rsync(&cfg, from.to_str().unwrap(), to.to_str().unwrap(), true, false, false, &Control::default()).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"over rsync");
        // Without -p rsync gives a new file the source's bits (umask applied), no special bits.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(&to).unwrap().permissions().mode();
            assert!(m & 0o100 != 0 && m & 0o7000 == 0, "{m:o}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Executables stay executable: files and folders made by the copy get the source's
    /// rwx bits (never setuid/setgid/sticky); a folder merged into keeps its own mode.
    #[cfg(unix)]
    #[test]
    fn copy_keeps_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let (r, mut a, mut b, mut cx) = fixture();
        let set = |p: &Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let src = r.join("from/Tools");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("run.sh"), b"#!/bin/sh\n").unwrap();
        set(&src.join("run.sh"), 0o755);
        std::fs::write(src.join("notes.txt"), b"x").unwrap();
        set(&src.join("notes.txt"), 0o640);
        std::fs::write(src.join("suid"), b"x").unwrap();
        set(&src.join("suid"), 0o4755);
        set(&src, 0o550); // read-only folder: its mode must come after its contents
        cx.copy(&mut a, &mut b, src.to_str().unwrap(), r.join("to/Tools").to_str().unwrap(), 0).unwrap();
        let dst = r.join("to/Tools");
        assert_eq!(mode(&dst.join("run.sh")), 0o755);
        assert_eq!(mode(&dst.join("notes.txt")), 0o640);
        assert_eq!(mode(&dst.join("suid")), 0o755, "no setuid");
        assert_eq!(mode(&dst), 0o550);
        // Merging into an existing folder leaves that folder's mode alone.
        let merged = r.join("to/Merged");
        std::fs::create_dir(&merged).unwrap();
        set(&merged, 0o700);
        set(&src, 0o755);
        cx.policy = "replace".into();
        cx.copy(&mut a, &mut b, src.to_str().unwrap(), merged.to_str().unwrap(), 0).unwrap();
        assert_eq!(mode(&merged), 0o700);
        assert_eq!(mode(&merged.join("run.sh")), 0o755);
        set(&dst, 0o755);
        std::fs::remove_dir_all(r).unwrap();
    }
}
