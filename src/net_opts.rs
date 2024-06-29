//! TCP keepalive.
//!
//! A client whose machine loses power or network never sends FIN or RST, so
//! a blocking `read()` on its socket would wait forever and pin a thread.
//! With keepalive on, the kernel probes idle connections and, if the peer
//! doesn't answer, fails the pending `read()` with an error.
//!
//! std doesn't expose these socket options and CodeCrafters doesn't allow
//! new dependencies (no `socket2`/`libc`), so this calls `setsockopt`
//! directly. The option numbers differ per OS.

use std::io;
use std::net::TcpStream;
use std::time::Duration;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod sys {
    use std::os::raw::{c_int, c_void};

    extern "C" {
        pub fn setsockopt(
            fd: c_int,
            level: c_int,
            name: c_int,
            value: *const c_void,
            len: u32,
        ) -> c_int;
    }

    pub const IPPROTO_TCP: c_int = 6;

    #[cfg(target_os = "linux")]
    pub const SOL_SOCKET: c_int = 1;
    #[cfg(target_os = "linux")]
    pub const SO_KEEPALIVE: c_int = 9;
    #[cfg(target_os = "linux")]
    pub const TCP_KEEPIDLE: c_int = 4;
    #[cfg(target_os = "linux")]
    pub const TCP_KEEPINTVL: c_int = 5;
    #[cfg(target_os = "linux")]
    pub const TCP_KEEPCNT: c_int = 6;

    #[cfg(target_os = "macos")]
    pub const SOL_SOCKET: c_int = 0xffff;
    #[cfg(target_os = "macos")]
    pub const SO_KEEPALIVE: c_int = 0x0008;
    /// Called `TCP_KEEPALIVE` on macOS; same meaning as Linux's `TCP_KEEPIDLE`.
    #[cfg(target_os = "macos")]
    pub const TCP_KEEPIDLE: c_int = 0x10;
    #[cfg(target_os = "macos")]
    pub const TCP_KEEPINTVL: c_int = 0x101;
    #[cfg(target_os = "macos")]
    pub const TCP_KEEPCNT: c_int = 0x102;
}

/// Enables keepalive the way Redis does (`tcp-keepalive 300`): first probe
/// after `idle` of silence, then every `idle / 3`, give up after 3 misses.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn enable_keepalive(stream: &TcpStream, idle: Duration) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::raw::c_int;

    let fd = stream.as_raw_fd();
    let set = |level: c_int, name: c_int, value: c_int| -> io::Result<()> {
        // SAFETY: `fd` is a live socket owned by `stream`, and we pass a
        // pointer to a c_int along with its exact size.
        let rc = unsafe {
            sys::setsockopt(
                fd,
                level,
                name,
                &value as *const c_int as *const _,
                std::mem::size_of::<c_int>() as u32,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };

    let idle_secs = idle.as_secs().clamp(1, c_int::MAX as u64) as c_int;
    set(sys::SOL_SOCKET, sys::SO_KEEPALIVE, 1)?;
    set(sys::IPPROTO_TCP, sys::TCP_KEEPIDLE, idle_secs)?;
    set(sys::IPPROTO_TCP, sys::TCP_KEEPINTVL, (idle_secs / 3).max(1))?;
    set(sys::IPPROTO_TCP, sys::TCP_KEEPCNT, 3)?;
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn enable_keepalive(_stream: &TcpStream, _idle: Duration) -> io::Result<()> {
    Ok(())
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::os::fd::AsRawFd;
    use std::os::raw::{c_int, c_void};

    extern "C" {
        fn getsockopt(fd: c_int, level: c_int, name: c_int, value: *mut c_void, len: *mut u32) -> c_int;
    }

    fn get(stream: &TcpStream, level: c_int, name: c_int) -> c_int {
        let mut value: c_int = 0;
        let mut len = std::mem::size_of::<c_int>() as u32;
        let rc = unsafe {
            getsockopt(stream.as_raw_fd(), level, name, &mut value as *mut c_int as *mut _, &mut len)
        };
        assert_eq!(rc, 0, "{}", io::Error::last_os_error());
        value
    }

    #[test]
    fn options_are_applied() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        enable_keepalive(&stream, Duration::from_secs(300)).unwrap();

        assert_ne!(get(&stream, sys::SOL_SOCKET, sys::SO_KEEPALIVE), 0);
        assert_eq!(get(&stream, sys::IPPROTO_TCP, sys::TCP_KEEPIDLE), 300);
        assert_eq!(get(&stream, sys::IPPROTO_TCP, sys::TCP_KEEPINTVL), 100);
        assert_eq!(get(&stream, sys::IPPROTO_TCP, sys::TCP_KEEPCNT), 3);
    }
}
