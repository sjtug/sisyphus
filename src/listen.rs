use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener as StdTcpListener};
use std::path::Path;

use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use tokio::net::TcpListener;

/// Parses a listen address string, supporting Go-style `:port` syntax (bound to `0.0.0.0:port`)
/// in addition to standard `host:port` / `[ipv6]:port` socket addresses.
pub fn parse_listen_addr(addr: &str) -> io::Result<SocketAddr> {
    let trimmed = addr.trim();
    if let Some(port_str) = trimmed.strip_prefix(':') {
        let port: u16 = port_str.parse().map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid port in listen address {addr:?}: {err}"),
            )
        })?;
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port));
    }

    trimmed.parse::<SocketAddr>().map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid listen address {addr:?}: {err}"),
        )
    })
}

#[cfg(target_os = "linux")]
fn enable_freebind(socket: &Socket, is_ipv6: bool) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let optval: libc::c_int = 1;
    let (level, optname) = if is_ipv6 {
        (libc::SOL_IPV6, libc::IPV6_FREEBIND)
    } else {
        (libc::SOL_IP, libc::IP_FREEBIND)
    };

    // SAFETY: `optval` is a valid `c_int` pointer for the duration of `setsockopt`.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            level,
            optname,
            (&raw const optval).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Binds a TCP listener with `SO_REUSEADDR` and (on Linux) `IP_FREEBIND` / `IPV6_FREEBIND`,
/// allowing binding to bridge gateway IPs (e.g. `172.31.0.1`) before Podman creates the bridge.
pub fn listen_tcp(addr: &str) -> io::Result<TcpListener> {
    let sock_addr = parse_listen_addr(addr)?;
    let domain = match sock_addr {
        SocketAddr::V4(_) => Domain::IPV4,
        SocketAddr::V6(_) => Domain::IPV6,
    };

    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;

    #[cfg(target_os = "linux")]
    enable_freebind(&socket, sock_addr.is_ipv6())?;

    socket.bind(&SockAddr::from(sock_addr))?;
    socket.listen(128)?;
    socket.set_nonblocking(true)?;

    let std_listener: StdTcpListener = socket.into();
    TcpListener::from_std(std_listener)
}

/// Binds a root-only (`0600`) Unix domain stream listener, creating parent directories and
/// removing any stale socket file first.
#[cfg(unix)]
pub fn listen_unix(path: &Path) -> io::Result<tokio::net::UnixListener> {
    use std::fs;
    use std::os::unix::fs::{
        DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt,
    };

    // Use a dedicated parent, never chmod the cwd, /run, /tmp or a symlink target.
    let parent = path
        .parent()
        .filter(|p| p.file_name().is_some() && p.parent() != Some(Path::new("/")))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "admin socket requires a dedicated parent directory",
            )
        })?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(parent)?;
    let meta = dir.metadata()?;
    // SAFETY: geteuid has no preconditions.
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o1000 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "admin socket requires a private, owned directory",
        ));
    }
    dir.set_permissions(fs::Permissions::from_mode(0o700))?;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(path)?,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "refusing to replace non-socket",
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    let listener = tokio::net::UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_go_style_and_standard_addresses() {
        assert_eq!(
            parse_listen_addr(":7001").unwrap(),
            "0.0.0.0:7001".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            parse_listen_addr("172.31.0.1:7001").unwrap(),
            "172.31.0.1:7001".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            parse_listen_addr("[::1]:8081").unwrap(),
            "[::1]:8081".parse::<SocketAddr>().unwrap()
        );
        assert!(parse_listen_addr(":notaport").is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tightens_existing_parent_before_bind_without_replacing_regular_files() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let parent = tmp.path().join("run");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = parent.join("admin.sock");
        std::fs::write(&path, "not a socket").unwrap();
        assert!(listen_unix(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not a socket");
        assert_eq!(
            std::fs::metadata(parent).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[tokio::test]
    async fn binds_tcp_and_0600_unix_socket() {
        let tcp = listen_tcp("127.0.0.1:0").unwrap();
        assert_ne!(tcp.local_addr().unwrap().port(), 0);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let tmp = tempfile::TempDir::new().unwrap();
            let sock_path = tmp.path().join("run").join("sisyphus.sock");
            let _unix = listen_unix(&sock_path).unwrap();
            let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            assert_eq!(
                std::fs::metadata(sock_path.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
    }
}
