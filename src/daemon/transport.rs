//! Where `sandd` listens, and who may talk to it.
//!
//! On Unix it is a socket file in a directory only the person can enter
//! (0700, owned by them), the socket itself 0600, and each side checks the
//! other's user id with the kernel (`SO_PEERCRED` / `getpeereid`): another user
//! cannot connect, nor stand in for the daemon. A socket file is not reachable
//! over the network at all, so not from a sandbox either, whose only way out
//! is sbx's HTTP proxy.
//!
//! Windows has no Unix sockets in the standard library: the daemon listens on
//! the loopback interface, at a port it writes to a file in the person's own
//! data directory with a random secret beside it. A client proves it read that
//! file by sending the secret; nothing that cannot read the person's files
//! (another user, or a sandbox whose proxy is let through to the port) can.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::paths::Dirs;

#[cfg(unix)]
pub type Stream = std::os::unix::net::UnixStream;
#[cfg(windows)]
pub type Stream = std::net::TcpStream;

#[cfg(unix)]
type RawListener = std::os::unix::net::UnixListener;
#[cfg(windows)]
type RawListener = std::net::TcpListener;

/// The longest socket path every Unix takes (macOS allows 104 bytes with the terminator).
#[cfg(unix)]
const MAX_SOCKET_PATH: usize = 100;

/// Where the daemon of a data directory listens, and its files.
#[derive(Clone, Debug)]
pub struct Endpoint {
    /// The daemon's own directory: 0700 on Unix.
    pub dir: PathBuf,
    /// Unix: the socket. Windows: the file with the port.
    pub address: PathBuf,
    /// Windows: the file with the secret.
    #[cfg_attr(unix, allow(dead_code))]
    pub token: PathBuf,
}

impl Endpoint {
    pub fn of(dirs: &Dirs) -> Self {
        let dir = dirs.data.join("run");
        let address = dir.join(if cfg!(unix) { "sandd.sock" } else { "sandd.port" });
        #[cfg(unix)]
        let address = if address.as_os_str().len() > MAX_SOCKET_PATH { short_socket(&dirs.data) } else { address };
        Self { token: dir.join("sandd.token"), dir, address }
    }

    /// What `sand daemon status` shows.
    pub fn describe(&self) -> String {
        self.address.display().to_string()
    }

    /// Makes the daemon's directory, only the person's to enter, refusing one
    /// another user owns.
    pub fn prepare(&self) -> Result<()> {
        for dir in [Some(self.dir.as_path()), self.address.parent()].into_iter().flatten() {
            private_dir(dir)?;
        }
        Ok(())
    }
}

/// A socket path short enough for every Unix when the data directory's is
/// not: in the temporary directory, in one of the person's own, named after
/// the data directory so that each has its own daemon.
#[cfg(unix)]
fn short_socket(data: &Path) -> PathBuf {
    let uid = unsafe { libc::geteuid() };
    let hash = crate::state::long_hash(&data.to_string_lossy());
    PathBuf::from("/tmp").join(format!("sand-{uid}")).join(format!("{hash}.sock"))
}

#[cfg(unix)]
fn private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    let _ = fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
    let meta = fs::symlink_metadata(dir).with_context(|| format!("reading {}", dir.display()))?;
    let uid = unsafe { libc::geteuid() };
    if !meta.is_dir() || meta.uid() != uid {
        anyhow::bail!("{} is not a directory of this user; sandd will not use it", dir.display());
    }
    if meta.mode() & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("making {} private", dir.display()))?;
    }
    Ok(())
}

#[cfg(windows)]
fn private_dir(dir: &Path) -> Result<()> {
    // Below the person's local app data, which only they (and administrators) may read.
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))
}

/// The daemon's listening end.
pub struct Listener {
    raw: RawListener,
    /// What the socket file is: one put in its place since is another daemon's.
    #[cfg(unix)]
    identity: Option<Identity>,
    #[cfg(windows)]
    token: String,
}

/// What a file is, whatever its name: replaced, it is another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    dev: u64,
    ino: u64,
}

impl Identity {
    /// What is at `path` now; `None` when nothing is (or, on Windows, always).
    pub fn of(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = fs::symlink_metadata(path).ok()?;
            Some(Self { dev: meta.dev(), ino: meta.ino() })
        }
        #[cfg(windows)]
        {
            let _ = path;
            None
        }
    }
}

impl Listener {
    /// Listens at `endpoint`. Only the daemon holding the daemon lock calls
    /// this, so whatever socket file is there is a dead daemon's.
    pub fn bind(endpoint: &Endpoint) -> Result<Self> {
        endpoint.prepare()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::remove_file(&endpoint.address);
            let raw = RawListener::bind(&endpoint.address)
                .with_context(|| format!("listening at {}", endpoint.address.display()))?;
            fs::set_permissions(&endpoint.address, fs::Permissions::from_mode(0o600))?;
            Ok(Self { raw, identity: Identity::of(&endpoint.address) })
        }
        #[cfg(windows)]
        {
            let raw = RawListener::bind(("127.0.0.1", 0)).context("listening on the loopback interface")?;
            let token = secret();
            let port = raw.local_addr()?.port();
            write_whole(&endpoint.token, &token)?;
            write_whole(&endpoint.address, &port.to_string())?;
            Ok(Self { raw, token })
        }
    }

    /// The next client: on Unix only one running as this user.
    #[cfg(unix)]
    pub fn accept(&self) -> io::Result<Stream> {
        loop {
            let (stream, _) = self.raw.accept()?;
            if same_user(&stream) {
                return Ok(stream);
            }
            crate::daemon::server::note("refused a connection from another user");
        }
    }

    /// The next client, who proves itself with the secret in its hello.
    #[cfg(windows)]
    pub fn accept(&self) -> io::Result<Stream> {
        self.raw.accept().map(|(stream, _)| stream)
    }

    /// Whether `token` is the secret a client must show (always true on Unix,
    /// where the kernel vouched for the client).
    pub fn admits(&self, token: Option<&str>) -> bool {
        #[cfg(unix)]
        {
            let _ = token;
            true
        }
        #[cfg(windows)]
        {
            token.is_some_and(|t| constant_time_eq(t.as_bytes(), self.token.as_bytes()))
        }
    }

    /// Stops accepting, without waiting for a client.
    pub fn set_nonblocking(&self, on: bool) -> io::Result<()> {
        self.raw.set_nonblocking(on)
    }

    /// Removes the socket file, unless another daemon has put its own there
    /// since (one of a data directory made again at the same path).
    pub fn unlink(&self, endpoint: &Endpoint) {
        #[cfg(unix)]
        if self.identity.is_some() && Identity::of(&endpoint.address) == self.identity {
            let _ = fs::remove_file(&endpoint.address);
        }
        // A port file left behind could send a client, with its secret, to
        // whatever takes the port next.
        #[cfg(windows)]
        {
            let _ = fs::remove_file(&endpoint.address);
            let _ = fs::remove_file(&endpoint.token);
        }
    }
}

/// Connects to the daemon at `endpoint`; on Unix only to one running as this
/// user. Also answers the secret to send with the hello (Windows).
pub fn connect(endpoint: &Endpoint) -> io::Result<(Stream, Option<String>)> {
    #[cfg(unix)]
    {
        let stream = Stream::connect(&endpoint.address)?;
        if !same_user(&stream) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the socket is another user's"));
        }
        Ok((stream, None))
    }
    #[cfg(windows)]
    {
        let port: u16 = fs::read_to_string(&endpoint.address)?
            .trim()
            .parse()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "no port"))?;
        let token = fs::read_to_string(&endpoint.token)?.trim().to_string();
        let stream = Stream::connect(("127.0.0.1", port))?;
        Ok((stream, Some(token)))
    }
}

/// Whether the other end of `stream` runs as this process's user.
#[cfg(unix)]
fn same_user(stream: &Stream) -> bool {
    use std::os::fd::AsRawFd;
    peer_uid(stream.as_raw_fd()).is_some_and(|uid| uid == unsafe { libc::geteuid() })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_uid(fd: std::os::fd::RawFd) -> Option<u32> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for writes of the sizes given.
    let rc = unsafe {
        libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast::<libc::c_void>(), &mut len)
    };
    (rc == 0 && len as usize == std::mem::size_of::<libc::ucred>()).then_some(cred.uid)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn peer_uid(fd: std::os::fd::RawFd) -> Option<u32> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: both pointers are valid for writes.
    let rc = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
    (rc == 0).then_some(uid)
}

/// A secret no other process can guess: 256 bits from keyed hashes, whose
/// keys the standard library draws from the operating system's random source.
#[cfg(any(windows, test))]
pub fn secret() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for i in 0..4u64 {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(i);
        hasher.write_u128(
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos(),
        );
        out.push_str(&format!("{:016x}", hasher.finish()));
    }
    out
}

#[cfg(any(windows, test))]
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Writes `text` to `path` through a file beside it, renamed: a reader never sees half of it.
#[cfg(windows)]
fn write_whole(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_differ_and_compare_whole() {
        let (a, b) = (secret(), secret());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert!(constant_time_eq(a.as_bytes(), a.as_bytes()));
        assert!(!constant_time_eq(a.as_bytes(), b.as_bytes()));
        assert!(!constant_time_eq(b"ab", b"abc"));
    }

    #[cfg(unix)]
    #[test]
    fn the_daemon_directory_is_private_and_the_socket_answers_this_user() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dirs = Dirs { home: tmp.path().into(), data: tmp.path().join("d"), config_file: tmp.path().join("c") };
        let endpoint = Endpoint::of(&dirs);
        fs::create_dir_all(&endpoint.dir).unwrap();
        fs::set_permissions(&endpoint.dir, fs::Permissions::from_mode(0o755)).unwrap();
        let listener = Listener::bind(&endpoint).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&endpoint.dir), 0o700);
        assert_eq!(mode(&endpoint.address), 0o600);
        let (client, token) = connect(&endpoint).unwrap();
        assert!(token.is_none());
        let server = listener.accept().unwrap();
        assert!(same_user(&client) && same_user(&server));
    }

    #[cfg(unix)]
    #[test]
    fn long_data_directories_get_a_short_socket_of_their_own() {
        let long = PathBuf::from("/x").join("y".repeat(120));
        let dirs = Dirs { home: "/h".into(), data: long.clone(), config_file: "/c".into() };
        let endpoint = Endpoint::of(&dirs);
        assert!(endpoint.address.as_os_str().len() <= MAX_SOCKET_PATH, "{}", endpoint.describe());
        assert!(endpoint.address.starts_with("/tmp"));
        let other = Dirs { data: long.join("z"), ..dirs };
        assert_ne!(Endpoint::of(&other).address, endpoint.address);
    }
}
