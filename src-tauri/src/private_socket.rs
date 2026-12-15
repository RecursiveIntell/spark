//! Owner-only unix sockets for local IPC.
//!
//! Capture and shortcut listeners accept commands from any process that can
//! connect. The shortcut socket can start the microphone. Both sockets must
//! live in an owner-only directory and be mode 0600, and a failed lockdown
//! must not leave a listener running.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;

/// Bind `path`, creating its parent directory if needed.
///
/// The parent is mode 0700 and the socket is mode 0600. If either mode cannot
/// be set, the socket is removed and this returns an error so the caller does
/// not accept connections on a socket other users can reach.
pub fn bind_owner_only(path: &Path) -> io::Result<UnixListener> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| io::Error::other("socket path has no directory"))?;
    std::fs::create_dir_all(parent)?;
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    require_mode(parent, 0o700, "socket directory")?;

    // A previous crash can leave a stale socket node. Remove it only after the
    // directory is private, then bind and lock the directory entry down.
    // `fchmod` on the socket fd changes a different inode than the one
    // `connect` checks, so the mode has to be set on the path.
    let _ = std::fs::remove_file(path);
    let listener = bind_with_private_umask(path)?;
    if let Err(err) = lock_socket_path(path) {
        drop(listener);
        let _ = std::fs::remove_file(path);
        return Err(err);
    }
    Ok(listener)
}

fn bind_with_private_umask(path: &Path) -> io::Result<UnixListener> {
    // SAFETY: umask is process-global and restored immediately after bind.
    // The directory is already 0700, so a concurrent creator cannot land a
    // node here for another user to open during this window.
    let previous = unsafe { libc::umask(0o077) };
    let bound = UnixListener::bind(path);
    unsafe { libc::umask(previous) };
    bound
}

fn lock_socket_path(path: &Path) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    require_mode(path, 0o600, "socket")
}

fn require_mode(path: &Path, want: u32, what: &str) -> io::Result<()> {
    let got = std::fs::metadata(path)?.permissions().mode() & 0o777;
    if got != want {
        return Err(io::Error::other(format!(
            "{what} mode is {got:o}, want {want:o}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileTypeExt;

    #[test]
    fn socket_and_directory_are_owner_only_even_when_the_directory_started_open() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("spark");
        std::fs::create_dir(&base).unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = base.join("shortcut.sock");

        let listener = bind_owner_only(&path).unwrap();
        let dir_mode = std::fs::metadata(&base).unwrap().permissions().mode() & 0o777;
        let sock_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            dir_mode, 0o700,
            "other users must not traverse the socket directory"
        );
        assert_eq!(
            sock_mode, 0o600,
            "other users must not connect to the socket"
        );
        assert!(std::fs::metadata(&path).unwrap().file_type().is_socket());
        drop(listener);
    }

    #[test]
    fn replaces_a_stale_world_readable_socket_node() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("spark");
        std::fs::create_dir(&base).unwrap();
        let path = base.join("capture.sock");
        std::fs::write(&path, b"stale").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let listener = bind_owner_only(&path).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert!(meta.file_type().is_socket());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        drop(listener);
    }

    #[test]
    fn does_not_create_a_socket_when_the_parent_is_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("spark");
        std::fs::write(&parent, b"not a directory").unwrap();
        let path = parent.join("capture.sock");
        assert!(bind_owner_only(&path).is_err());
        assert!(!path.exists());
    }
}
