/// Lightweight systemd `sd_notify(3)` helper talking to `$NOTIFY_SOCKET`.
///
/// Silently succeeds as a no-op when `$NOTIFY_SOCKET` is unset (e.g. local/Compose mode).
pub fn notify_ready() {
    send_notify("READY=1");
}

pub fn notify_stopping() {
    send_notify("STOPPING=1");
}

pub fn notify_status(status: &str) {
    send_notify(&format!("STATUS={status}"));
}

#[cfg(unix)]
fn send_notify(payload: &str) {
    use std::os::unix::net::UnixDatagram;

    let Some(sock_path) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    if sock_path.is_empty() {
        return;
    }

    let Ok(sock) = UnixDatagram::unbound() else {
        return;
    };

    #[cfg(target_os = "linux")]
    {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::net::SocketAddr;

        let raw = sock_path.as_bytes();
        if let Some(abstract_name) = raw.strip_prefix(b"@") {
            if let Ok(addr) = SocketAddr::from_abstract_name(abstract_name) {
                let _ = sock.send_to_addr(payload.as_bytes(), &addr);
            }
            return;
        }
    }

    let _ = sock.send_to(payload.as_bytes(), &sock_path);
}

#[cfg(not(unix))]
fn send_notify(_payload: &str) {}
