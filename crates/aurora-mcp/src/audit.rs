//! Tamper-evident, privacy-preserving MCP tool audit log (`C6`).
//!
//! Records mutating calls, policy refusals, and dry-runs in a bounded memory
//! ring buffer (plus optional JSONL append file when `AURORA_MCP_AUDIT_LOG` is
//! set). Arguments are SHA-256 hashed so passwords and private messages never
//! enter the log.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MAX_AUDIT_ENTRIES: usize = 500;
const MAX_AUDIT_ERROR_CHARS: usize = 256;

fn sanitize_audit_error(raw: String) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_AUDIT_ERROR_CHARS + 1)
        .collect();
    if cleaned.chars().count() > MAX_AUDIT_ERROR_CHARS {
        let truncated: String = cleaned.chars().take(MAX_AUDIT_ERROR_CHARS).collect();
        format!("{truncated}...")
    } else {
        cleaned
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEntry {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub session_id: String,
    pub tool: String,
    pub args_sha256: String,
    pub mutating: bool,
    pub dry_run: bool,
    pub outcome: String,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Computes a deterministic SHA-256 hex digest of `args` without retaining raw values.
pub fn hash_args_sha256(args: &Value) -> String {
    let serialized = serde_json::to_vec(args).unwrap_or_default();
    let digest = Sha256::digest(&serialized);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

struct AuditState {
    next_seq: u64,
    entries: VecDeque<AuditEntry>,
}

pub struct AuditLog {
    state: Mutex<AuditState>,
    file_tx: Option<std::sync::mpsc::SyncSender<String>>,
    writer_thread: Option<std::thread::JoinHandle<()>>,
    writer_done: Arc<(StdMutex<bool>, Condvar)>,
    dropped_count: Arc<AtomicU64>,
}

impl Default for AuditLog {
    fn default() -> Self {
        Self::from_env()
    }
}

impl Drop for AuditLog {
    fn drop(&mut self) {
        drop(self.file_tx.take());
        if let Some(handle) = self.writer_thread.take() {
            let (lock, cv) = &*self.writer_done;
            let finished = match lock.lock() {
                Ok(guard) => {
                    let (guard, _) = cv
                        .wait_timeout_while(guard, Duration::from_secs(2), |done| !*done)
                        .unwrap_or_else(|e| e.into_inner());
                    *guard
                }
                Err(e) => *e.into_inner(),
            };
            if finished || handle.is_finished() {
                let _ = handle.join();
            } else {
                log::warn!("mcp audit writer thread did not finish within 2s during shutdown; detaching");
            }
        }
    }
}

impl AuditLog {
    pub fn from_env() -> Self {
        let file_path = std::env::var_os("AURORA_MCP_AUDIT_LOG")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        Self::new(file_path)
    }

    pub fn new(file_path: Option<PathBuf>) -> Self {
        let dropped_count = Arc::new(AtomicU64::new(0));
        let writer_done = Arc::new((StdMutex::new(false), Condvar::new()));
        let (file_tx, writer_thread) = match file_path {
            Some(path) => {
                let (tx, rx) = std::sync::mpsc::sync_channel::<String>(1024);
                let dropped_bg = Arc::clone(&dropped_count);
                let done_bg = Arc::clone(&writer_done);
                let handle = std::thread::Builder::new()
                    .name("aurora-mcp-audit".to_owned())
                    .spawn(move || {
                        audit_writer_loop(path, rx, dropped_bg);
                        let (lock, cv) = &*done_bg;
                        if let Ok(mut done) = lock.lock() {
                            *done = true;
                            cv.notify_all();
                        }
                    })
                    .ok();
                (handle.is_some().then_some(tx), handle)
            }
            None => (None, None),
        };
        Self {
            state: Mutex::new(AuditState {
                next_seq: 0,
                entries: VecDeque::with_capacity(MAX_AUDIT_ENTRIES),
            }),
            file_tx,
            writer_thread,
            writer_done,
            dropped_count,
        }
    }

    /// Number of JSONL file records dropped because the background writer queue
    /// was full or disconnected.
    pub fn dropped_records(&self) -> u64 {
        self.dropped_count.load(Ordering::Relaxed)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        session_id: &str,
        tool: &str,
        args: &Value,
        mutating: bool,
        dry_run: bool,
        outcome: &str,
        duration_ms: u64,
        error: Option<String>,
    ) -> AuditEntry {
        let timestamp_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        let args_sha256 = hash_args_sha256(args);
        let sanitized_error = error.map(sanitize_audit_error);
        let entry = {
            let mut st = self.state.lock();
            st.next_seq += 1;
            let entry = AuditEntry {
                seq: st.next_seq,
                timestamp_ms,
                session_id: session_id.to_owned(),
                tool: tool.to_owned(),
                args_sha256,
                mutating,
                dry_run,
                outcome: outcome.to_owned(),
                duration_ms,
                error: sanitized_error,
            };
            if st.entries.len() >= MAX_AUDIT_ENTRIES {
                st.entries.pop_front();
            }
            st.entries.push_back(entry.clone());
            entry
        };
        if let Some(tx) = &self.file_tx
            && let Ok(line) = serde_json::to_string(&entry)
            && let Err(err) = tx.try_send(line)
        {
            let dropped = self.dropped_count.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped == 1 || dropped.is_power_of_two() || dropped.is_multiple_of(100) {
                log::warn!("mcp audit writer dropped {dropped} JSONL record(s): {err}");
            }
        }
        entry
    }

    pub fn read(
        &self,
        after: Option<u64>,
        tool_filter: Option<&str>,
        session_filter: Option<&str>,
        outcome_filter: Option<&str>,
        limit: usize,
    ) -> (Vec<AuditEntry>, u64) {
        let limit = limit.clamp(1, 200);
        let st = self.state.lock();
        let matches = |e: &&AuditEntry| {
            tool_filter.is_none_or(|t| e.tool.eq_ignore_ascii_case(t))
                && session_filter.is_none_or(|s| e.session_id == s)
                && outcome_filter.is_none_or(|o| e.outcome.eq_ignore_ascii_case(o))
        };
        let matched: Vec<AuditEntry> = if let Some(min_seq) = after {
            st.entries
                .iter()
                .filter(|e| e.seq > min_seq)
                .filter(matches)
                .take(limit)
                .cloned()
                .collect()
        } else {
            let mut newest: Vec<AuditEntry> = st.entries.iter().rev().filter(matches).take(limit).cloned().collect();
            newest.reverse();
            newest
        };
        (matched, st.next_seq)
    }

    /// Return up to `limit` newest audit entries (in ascending sequence order).
    pub fn read_recent(&self, limit: usize) -> (Vec<AuditEntry>, u64) {
        let limit = limit.clamp(1, 200);
        let st = self.state.lock();
        let skip = st.entries.len().saturating_sub(limit);
        let entries: Vec<AuditEntry> = st.entries.iter().skip(skip).cloned().collect();
        (entries, st.next_seq)
    }
}

pub(crate) fn is_reparse_point_meta(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        (meta.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

pub(crate) fn create_user_only_dir(path: &std::path::Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || is_reparse_point_meta(&meta) || !meta.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "directory path is not a regular directory",
                ));
            }
            #[cfg(windows)]
            {
                windows_perms::tighten_existing_dir_dacl(path)?;
            }
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        create_user_only_dir(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e),
        }
    }
    #[cfg(windows)]
    {
        windows_perms::create_user_only_dir(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::create_dir(path)
    }
}

fn open_audit_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || is_reparse_point_meta(&meta) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refusing to write audit log through a symlink or reparse point",
            ));
        }
        if !meta.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "audit log path is not a regular file",
            ));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true).mode(0o600).custom_flags(libc::O_NOFOLLOW);
        let file = opts.open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "audit log path is not a regular file",
            ));
        }
        let mode = meta.permissions().mode() & 0o777;
        if mode != 0o600 {
            let mut perms = meta.permissions();
            perms.set_mode(0o600);
            file.set_permissions(perms)?;
        }
        Ok(file)
    }
    #[cfg(windows)]
    {
        windows_perms::open_user_only_append(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::OpenOptions::new().create(true).append(true).open(path)
    }
}

#[cfg(windows)]
pub(crate) mod windows_perms {
    use std::ffi::c_void;
    use std::fs;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
        SetSecurityInfo,
    };
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, EqualSid, GetSecurityDescriptorDacl, GetTokenInformation, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
        FILE_GENERIC_WRITE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle, GetFinalPathNameByHandleW,
        OPEN_ALWAYS, OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    struct Local(*mut c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: allocated by LocalAlloc via Windows security APIs.
                unsafe { LocalFree(self.0) };
            }
        }
    }

    fn current_user_sid_buf() -> io::Result<([usize; 32], String)> {
        let mut token = std::ptr::null_mut();
        // SAFETY: pseudo-handle for current process and valid out pointer.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: OpenProcessToken transferred one owned handle.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut storage = [0usize; 32];
        let mut returned = 0;
        // SAFETY: aligned buffer large enough for TOKEN_USER and any SID.
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                storage.as_mut_ptr().cast(),
                std::mem::size_of_val(&storage) as u32,
                &mut returned,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if (returned as usize) < std::mem::size_of::<TOKEN_USER>() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "missing user SID"));
        }
        // SAFETY: successful query wrote an aligned TOKEN_USER header.
        let user = unsafe { &*storage.as_ptr().cast::<TOKEN_USER>() };
        if user.User.Sid.is_null() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "missing user SID"));
        }
        let mut text = std::ptr::null_mut();
        // SAFETY: SID lives in storage; text owns LocalAlloc string on success.
        if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let alloc = Local(text.cast());
        // SAFETY: null-terminated UTF-16 string kept alive by alloc.
        let sid = unsafe {
            let mut len = 0;
            while *text.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
        };
        drop(alloc);
        if !sid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected user SID"));
        }
        Ok((storage, sid))
    }

    pub(crate) fn user_sid() -> io::Result<String> {
        current_user_sid_buf().map(|(_, sid)| sid)
    }

    fn descriptor(text: &str) -> io::Result<Local> {
        let sddl: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let mut desc = std::ptr::null_mut();
        // SAFETY: null-terminated UTF-16 SDDL string and valid output pointer.
        if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut desc, std::ptr::null_mut()) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Local(desc))
    }

    fn handle_file_info(handle: windows_sys::Win32::Foundation::HANDLE) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: valid handle and aligned output struct.
        if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    }

    fn apply_dacl_from_sddl(handle: windows_sys::Win32::Foundation::HANDLE, sddl: &str) -> io::Result<()> {
        let desc = descriptor(sddl)?;
        let mut present = 0;
        let mut defaulted = 0;
        let mut dacl: *mut ACL = std::ptr::null_mut();
        // SAFETY: desc is a valid security descriptor owned by Local.
        if unsafe { GetSecurityDescriptorDacl(desc.0, &mut present, &mut dacl, &mut defaulted) } == 0 || present == 0 || dacl.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: handle and dacl are valid for the duration of SetSecurityInfo.
        let status = unsafe {
            SetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl,
                std::ptr::null_mut(),
            )
        };
        drop(desc);
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        Ok(())
    }

    fn handle_owned_by_current_user(handle: windows_sys::Win32::Foundation::HANDLE) -> io::Result<bool> {
        let (storage, _) = current_user_sid_buf()?;
        // SAFETY: storage holds a valid TOKEN_USER header from current_user_sid_buf.
        let my_sid: PSID = unsafe { (*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        let mut owner_sid: PSID = std::ptr::null_mut();
        let mut sd = std::ptr::null_mut();
        // SAFETY: valid handle and out pointers; sd is freed via Local on drop.
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner_sid,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        let _sd_guard = Local(sd);
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        if owner_sid.is_null() {
            return Ok(false);
        }
        // SAFETY: both SIDs are valid while storage and _sd_guard remain alive.
        Ok(unsafe { EqualSid(owner_sid, my_sid) } != 0)
    }

    pub(crate) fn is_dir_owned_by_current_user(path: &Path) -> bool {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: null-terminated UTF-16 path.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                READ_CONTROL,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return false;
        }
        // SAFETY: CreateFileW returned an owned handle.
        let owned = unsafe { OwnedHandle::from_raw_handle(handle) };
        let Ok(info) = handle_file_info(owned.as_raw_handle()) else {
            return false;
        };
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
            return false;
        }
        handle_owned_by_current_user(owned.as_raw_handle()).unwrap_or(false)
    }

    pub(crate) fn tighten_existing_dir_dacl(path: &Path) -> io::Result<()> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: null-terminated UTF-16 path.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                READ_CONTROL | WRITE_DAC,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileW returned an owned handle.
        let owned = unsafe { OwnedHandle::from_raw_handle(handle) };
        let info = handle_file_info(owned.as_raw_handle())?;
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory path is a reparse point or not a directory",
            ));
        }
        if !handle_owned_by_current_user(owned.as_raw_handle())? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to use directory not owned by current user",
            ));
        }
        let sid = user_sid()?;
        apply_dacl_from_sddl(owned.as_raw_handle(), &format!("D:P(A;OICI;FA;;;{sid})"))
    }

    pub(crate) fn create_user_only_dir(path: &Path) -> io::Result<()> {
        let sid = user_sid()?;
        let desc = descriptor(&format!("D:P(A;OICI;FA;;;{sid})"))?;
        let attrs = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: desc.0,
            bInheritHandle: 0,
        };
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: null-terminated path and attributes whose descriptor outlives call.
        let ok = unsafe { CreateDirectoryW(wide.as_ptr(), &attrs) };
        drop(desc);
        if ok == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) {
                return tighten_existing_dir_dacl(path);
            }
            return Err(err);
        }
        Ok(())
    }

    pub(crate) fn create_user_only_new_file(path: &Path) -> io::Result<fs::File> {
        let sid = user_sid()?;
        let desc = descriptor(&format!("D:P(A;;FA;;;{sid})"))?;
        let attrs = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: desc.0,
            bInheritHandle: 0,
        };
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: null-terminated path and attributes whose descriptor outlives call.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_GENERIC_WRITE,
                FILE_SHARE_READ,
                &attrs,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        drop(desc);
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileW succeeded and returned an owned handle.
        let file = unsafe { fs::File::from_raw_handle(handle) };
        let info = handle_file_info(file.as_raw_handle())?;
        if (info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to write through reparse point or directory",
            ));
        }
        Ok(file)
    }

    pub(crate) fn open_user_only_append(path: &Path) -> io::Result<fs::File> {
        let sid = user_sid()?;
        let sddl = format!("D:P(A;;FA;;;{sid})");
        let desc = descriptor(&sddl)?;
        let attrs = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: desc.0,
            bInheritHandle: 0,
        };
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: null-terminated path and attributes whose descriptor outlives call.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_APPEND_DATA | WRITE_DAC | READ_CONTROL,
                FILE_SHARE_READ,
                &attrs,
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        drop(desc);
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileW succeeded and returned an owned handle.
        let file = unsafe { fs::File::from_raw_handle(handle) };
        let info = handle_file_info(file.as_raw_handle())?;
        if (info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to append audit log through reparse point or directory",
            ));
        }
        apply_dacl_from_sddl(file.as_raw_handle(), &sddl)?;
        Ok(file)
    }

    pub(crate) fn open_readonly_no_reparse(path: &Path) -> io::Result<fs::File> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: null-terminated UTF-16 path.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileW succeeded and returned an owned handle.
        let file = unsafe { fs::File::from_raw_handle(handle) };
        let info = handle_file_info(file.as_raw_handle())?;
        if (info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to read reparse point or directory",
            ));
        }
        Ok(file)
    }

    pub(crate) fn verify_handle_identity(file: &fs::File, canonical_path: &Path) -> io::Result<()> {
        let mut buf = vec![0u16; 512];
        loop {
            // SAFETY: valid handle and writable UTF-16 buffer.
            let len = unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0) };
            if len == 0 {
                return Err(io::Error::last_os_error());
            }
            if (len as usize) < buf.len() {
                buf.truncate(len as usize);
                break;
            }
            buf.resize(len as usize + 1, 0);
        }
        let final_path = PathBuf::from(String::from_utf16_lossy(&buf));
        let norm = |p: &Path| {
            let s = p.to_string_lossy();
            s.strip_prefix(r"\\?\").unwrap_or(&s).to_ascii_lowercase()
        };
        if norm(&final_path) != norm(canonical_path) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "file identity changed concurrently during open",
            ));
        }
        Ok(())
    }
}

const MAX_PENDING_AUDIT_LINES: usize = 1024;

fn write_audit_line(
    path: &std::path::Path,
    dir_created: &mut bool,
    writer: &mut Option<std::io::BufWriter<std::fs::File>>,
    line: &str,
) -> bool {
    if !*dir_created {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
            && let Err(e) = create_user_only_dir(dir)
        {
            log::warn!("mcp audit: could not create audit directory {}: {e}", dir.display());
            return false;
        }
        *dir_created = true;
    }
    if writer.is_none() {
        match open_audit_file(path) {
            Ok(f) => *writer = Some(std::io::BufWriter::new(f)),
            Err(e) => {
                log::warn!("mcp audit: refusing to open {}: {e}", path.display());
                return false;
            }
        }
    }
    if let Some(w) = writer.as_mut() {
        if let Err(e) = writeln!(w, "{line}") {
            log::warn!("mcp audit: write failed for {}: {e}", path.display());
            *writer = None;
            return false;
        }
        return true;
    }
    false
}

fn flush_audit_batch(
    path: &std::path::Path,
    dir_created: &mut bool,
    writer: &mut Option<std::io::BufWriter<std::fs::File>>,
    pending: &mut Vec<String>,
    dropped_count: &AtomicU64,
) {
    if pending.is_empty() {
        return;
    }
    let batch = std::mem::take(pending);
    let mut iter = batch.into_iter();
    while let Some(line) = iter.next() {
        if !write_audit_line(path, dir_created, writer, &line) {
            pending.push(line);
            pending.extend(iter);
            if pending.len() > MAX_PENDING_AUDIT_LINES {
                let excess = pending.len() - MAX_PENDING_AUDIT_LINES;
                pending.drain(0..excess);
                dropped_count.fetch_add(excess as u64, Ordering::Relaxed);
                log::warn!("mcp audit: dropped {excess} oldest buffered lines after persistent write failure");
            }
            return;
        }
    }
    if let Some(w) = writer.as_mut()
        && let Err(e) = w.flush()
    {
        log::warn!("mcp audit: flush failed for {}: {e}", path.display());
        *writer = None;
    }
}

fn audit_writer_loop(path: PathBuf, rx: std::sync::mpsc::Receiver<String>, dropped_count: Arc<AtomicU64>) {
    let mut dir_created = false;
    let mut writer: Option<std::io::BufWriter<std::fs::File>> = None;
    let mut pending = Vec::new();
    while let Ok(line) = rx.recv() {
        pending.push(line);
        while let Ok(next_line) = rx.try_recv() {
            pending.push(next_line);
        }
        flush_audit_batch(&path, &mut dir_created, &mut writer, &mut pending, &dropped_count);
    }
    flush_audit_batch(&path, &mut dir_created, &mut writer, &mut pending, &dropped_count);
    if !pending.is_empty() {
        dropped_count.fetch_add(pending.len() as u64, Ordering::Relaxed);
        log::warn!(
            "mcp audit: dropped {} unflushed line(s) on shutdown for {}",
            pending.len(),
            path.display()
        );
    }
    if let Some(w) = writer.as_mut()
        && let Err(e) = w.flush()
    {
        log::warn!("mcp audit: shutdown flush failed for {}: {e}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn audit_hashes_arguments_caps_ring_buffer_and_filters() {
        let log = AuditLog::new(None);
        let secret = "super-secret-password-999";
        let e1 = log.record("s1", "viewer_login", &json!({ "password": secret }), true, false, "ok", 12, None);
        assert_eq!(e1.args_sha256.len(), 64);
        assert!(!serde_json::to_string(&e1).unwrap().contains(secret));

        log.record("s2", "prim_delete", &json!({ "local_ids": [1] }), true, true, "dry_run", 1, None);
        log.record(
            "s2",
            "economy_pay_avatar",
            &json!({ "amount": 500 }),
            true,
            false,
            "permission_denied",
            2,
            Some("cap exceeded".into()),
        );

        let (filtered, last_seq) = log.read(Some(1), None, Some("s2"), Some("permission_denied"), 50);
        assert_eq!(last_seq, 3);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].tool, "economy_pay_avatar");

        for i in 0..(MAX_AUDIT_ENTRIES + 25) {
            log.record("s3", "prim_transform", &json!({ "i": i }), true, false, "ok", 1, None);
        }
        let (all_capped, total) = log.read(None, None, None, None, 200);
        assert_eq!(total, (MAX_AUDIT_ENTRIES + 28) as u64);
        assert_eq!(all_capped.len(), 200);
        assert_eq!(all_capped.last().unwrap().seq, total, "after: None must return newest entries");
        assert_eq!(all_capped.first().unwrap().seq, total - 199);

        // Forward pagination with explicit `after` continues in ascending order.
        let (paged, _) = log.read(Some(total - 205), None, None, None, 5);
        assert_eq!(paged.len(), 5);
        assert_eq!(paged[0].seq, total - 204);
        assert_eq!(paged[4].seq, total - 200);
    }

    #[test]
    fn audit_tracks_dropped_records_when_writer_queue_is_full() {
        let (tx, _rx) = std::sync::mpsc::sync_channel::<String>(1);
        let log = AuditLog {
            state: Mutex::new(AuditState {
                next_seq: 0,
                entries: VecDeque::with_capacity(MAX_AUDIT_ENTRIES),
            }),
            file_tx: Some(tx),
            writer_thread: None,
            writer_done: Arc::new((StdMutex::new(true), Condvar::new())),
            dropped_count: Arc::new(AtomicU64::new(0)),
        };
        log.record("s1", "prim_rez_new", &json!({}), true, false, "ok", 1, None);
        assert_eq!(log.dropped_records(), 0);
        log.record("s1", "prim_rez_new", &json!({}), true, false, "ok", 1, None);
        log.record("s1", "prim_rez_new", &json!({}), true, false, "ok", 1, None);
        assert_eq!(log.dropped_records(), 2);
    }

    #[test]
    fn audit_writes_jsonl_to_file_without_blocking() {
        let dir = std::env::temp_dir().join(format!("aurora-audit-test-{}", uuid::Uuid::new_v4().simple()));
        let path = dir.join("nested").join("audit.jsonl");
        {
            let log = AuditLog::new(Some(path.clone()));
            log.record("s1", "prim_rez_new", &json!({ "a": 1 }), true, false, "ok", 5, None);
            log.record("s1", "prim_delete", &json!({ "a": 2 }), true, false, "ok", 7, None);
        }
        let content = std::fs::read_to_string(&path).expect("audit file written");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\"tool\":\"prim_rez_new\""));
        assert!(lines[1].contains("\"tool\":\"prim_delete\""));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(path.parent().unwrap())
                .expect("stat audit dir")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "audit log directory must be owner-only (0700)");
            let mode = std::fs::metadata(&path).expect("stat audit").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "audit log file must be owner-only (0600)");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn audit_tightens_existing_file_perms_and_refuses_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = std::env::temp_dir().join(format!("aurora-audit-perm-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();

        let existing = dir.join("existing.jsonl");
        std::fs::write(&existing, "").unwrap();
        let mut perms = std::fs::metadata(&existing).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&existing, perms).unwrap();
        {
            let log = AuditLog::new(Some(existing.clone()));
            log.record("s1", "prim_rez_new", &json!({}), true, false, "ok", 1, None);
        }
        let mode = std::fs::metadata(&existing).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "existing audit file permissions must be tightened to 0600");

        let target = dir.join("target.txt");
        std::fs::write(&target, "untouched").unwrap();
        let link = dir.join("audit-link.jsonl");
        symlink(&target, &link).unwrap();
        {
            let log = AuditLog::new(Some(link));
            log.record("s1", "prim_rez_new", &json!({}), true, false, "ok", 1, None);
        }
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_sanitizes_control_chars_and_truncates_errors() {
        let log = AuditLog::new(None);
        let noisy = format!("line1\nline2\r\t{}", "x".repeat(MAX_AUDIT_ERROR_CHARS + 40));
        let e = log.record("s1", "setting_set", &json!({}), true, false, "error", 1, Some(noisy));
        let err = e.error.expect("error preserved");
        assert!(!err.contains('\n') && !err.contains('\r') && !err.contains('\t'));
        assert!(err.ends_with("..."));
        assert!(err.len() <= MAX_AUDIT_ERROR_CHARS + 3);
    }
}
