//! Local bearer-token authentication shared by the viewer's MCP server and the
//! `aurora-mcp-stdio` proxy.
//!
//! The server needs a token by default. `AURORA_MCP_TOKEN` sets it; otherwise a
//! random one is made at every launch. Either way it is written to a file only
//! the user can read ([`token_file_path`]). The stdio proxy reads that file by
//! itself, so agents need no setup. Only `AURORA_MCP_NO_AUTH=1` turns
//! authentication off.

use std::path::PathBuf;
use uuid::Uuid;

fn private_temp_subdir(prefix: &str) -> PathBuf {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` is always safe to call and has no preconditions.
        let uid = unsafe { libc::geteuid() };
        std::env::temp_dir().join(format!("{prefix}-{uid}"))
    }
    #[cfg(windows)]
    {
        let suffix = crate::audit::windows_perms::user_sid().unwrap_or_else(|_| "user".to_owned());
        std::env::temp_dir().join(format!("{prefix}-{suffix}"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::env::temp_dir().join(prefix)
    }
}

/// The file holding the server's token for `port`.
///
/// `$XDG_RUNTIME_DIR` (per-user, 0700) when set; otherwise
/// `%LOCALAPPDATA%\Aurora` on Windows or `~/.cache/aurora` elsewhere; a
/// UID/SID-scoped owner-only directory inside the system temp dir as a last resort.
pub fn token_file_path(port: u16) -> PathBuf {
    let name = format!("aurora-mcp-{port}.token");
    if let Some(dir) = std::env::var_os("AURORA_MCP_TOKEN_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir).join(name);
    }
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir).join(name);
    }
    if cfg!(windows)
        && let Some(dir) = std::env::var_os("LOCALAPPDATA").filter(|d| !d.is_empty())
    {
        return PathBuf::from(dir).join("Aurora").join(name);
    }
    if let Some(home) = std::env::var_os("HOME").filter(|d| !d.is_empty()) {
        return PathBuf::from(home).join(".cache").join("aurora").join(name);
    }
    private_temp_subdir("aurora-mcp-auth").join(name)
}

/// `AURORA_MCP_NO_AUTH=1`: the server takes requests without a token.
pub fn auth_disabled() -> bool {
    matches!(
        std::env::var("AURORA_MCP_NO_AUTH").as_deref().map(str::trim),
        Ok("1" | "true" | "yes")
    )
}

fn env_token() -> Option<String> {
    std::env::var("AURORA_MCP_TOKEN")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// 256 random bits from the OS generator (two v4 UUIDs), hex-encoded.
pub fn generate_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

/// The server side: the token to require (None when authentication is off),
/// and the file it was published to. Fails startup if a freshly generated token
/// cannot be written so clients are never locked out of an unreachable token.
pub fn server_token(port: u16) -> Result<(Option<String>, Option<PathBuf>), String> {
    if auth_disabled() {
        log::warn!("aurora-mcp: AURORA_MCP_NO_AUTH=1, the MCP endpoint accepts any local client");
        return Ok((None, None));
    }
    let explicit_env = env_token();
    let is_generated = explicit_env.is_none();
    let token = explicit_env.unwrap_or_else(generate_token);
    let path = token_file_path(port);
    match write_private(&path, &token) {
        Ok(()) => Ok((Some(token), Some(path))),
        Err(e) if is_generated => Err(format!(
            "could not publish generated MCP auth token to {}: {e}; set AURORA_MCP_TOKEN_DIR or AURORA_MCP_TOKEN",
            path.display()
        )),
        Err(e) => {
            log::warn!(
                "aurora-mcp: could not write the token file {}: {e}; clients must use AURORA_MCP_TOKEN",
                path.display()
            );
            Ok((Some(token), None))
        }
    }
}

/// The client side (stdio proxy): `AURORA_MCP_TOKEN`, else the token file
/// the running viewer wrote for `port`. Read on every request, so a viewer
/// restart (with a new token) is picked up.
pub fn client_token(port: u16) -> Option<String> {
    env_token().or_else(|| read_private_token(&token_file_path(port)).ok())
}

const MAX_TOKEN_FILE_BYTES: u64 = 4096;

fn read_private_token(path: &std::path::Path) -> std::io::Result<String> {
    use std::io::Read;
    let lmeta = std::fs::symlink_metadata(path)?;
    if lmeta.file_type().is_symlink() || crate::audit::is_reparse_point_meta(&lmeta) || !lmeta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to read token from non-regular file or symlink",
        ));
    }
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?
    };
    #[cfg(windows)]
    let file = crate::audit::windows_perms::open_readonly_no_reparse(path)?;
    #[cfg(not(any(unix, windows)))]
    let file = std::fs::File::open(path)?;

    let fmeta = file.metadata()?;
    if !fmeta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "token path is not a regular file",
        ));
    }
    let mut buf = Vec::new();
    file.take(MAX_TOKEN_FILE_BYTES + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_TOKEN_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "token file exceeds 4096-byte limit",
        ));
    }
    let text = String::from_utf8(buf).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "token is not UTF-8"))?;
    let trimmed = text.trim().to_owned();
    if trimmed.is_empty() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "token file is empty"));
    }
    Ok(trimmed)
}

fn is_private_owned_dir(dir: &std::path::Path) -> bool {
    dir.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("aurora") || n.starts_with("aurora-mcp-auth"))
}

fn write_private(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        if is_private_owned_dir(dir) {
            crate::audit::create_user_only_dir(dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                let meta = std::fs::symlink_metadata(dir)?;
                // SAFETY: `geteuid` is always safe to call and has no preconditions.
                if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "token directory is not owned by current user",
                    ));
                }
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
        } else {
            std::fs::create_dir_all(dir)?;
        }
    }
    // never follow a file someone else planted: remove, then create fresh
    let _ = std::fs::remove_file(path);
    use std::io::Write;
    #[cfg(windows)]
    let mut f = crate::audit::windows_perms::create_user_only_new_file(path)?;
    #[cfg(unix)]
    let mut f = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?
    };
    #[cfg(not(any(unix, windows)))]
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    f.write_all(contents.as_bytes())?;
    f.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_tokens_are_long_and_distinct() {
        let a = generate_token();
        let b = generate_token();
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
    }

    #[test]
    fn private_file_roundtrip() {
        let dir = std::env::temp_dir().join(format!("aurora-mcp-auth-test-{}", Uuid::new_v4().simple()));
        let path = dir.join("t.token");
        write_private(&path, "abc").expect("write");
        write_private(&path, "def").expect("rewrite");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "def");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
