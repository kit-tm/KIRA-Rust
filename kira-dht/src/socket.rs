//! The listening socket passed by systemd socket activation.

use std::{
    io,
    os::{
        fd::{
            BorrowedFd,
            FromRawFd,
            OwnedFd,
            RawFd,
        },
        unix::net::UnixListener as StdUnixListener,
    },
    sync::atomic::{
        AtomicBool,
        Ordering,
    },
};

use rustix::{
    io::{
        FdFlags,
        fcntl_setfd,
    },
    net::{
        AddressFamily,
        SocketType,
        sockopt,
    },
};

/// First file descriptor passed by systemd (`SD_LISTEN_FDS_START`).
const LISTEN_FDS_START: RawFd = 3;

/// Takes the listening socket passed by systemd socket activation, if any.
///
/// Follows the protocol of `sd_listen_fds(3)`:
/// systemd passes the sockets of the socket unit starting at file descriptor 3
/// and sets `LISTEN_FDS` to their number and `LISTEN_PID` to the pid of the service.
/// Returns `None` if no socket is passed to this process, or if it was taken by an earlier call.
/// Fails unless exactly one listening unix stream socket is passed.
///
/// Must be called within a tokio runtime.
//
// TODO: Investigate whether to pull in [zoter](https://crates.io/crates/zoter).
// Could keep locally stored entries of the DHT across restarts.
// Applications wouldn't need to reconnect to the DHT service as the socket is
// saved on "handover".
// Not pulled in yet as it's very new (0.2.0) and its API isn't stable.
pub(crate) fn listen_fds() -> io::Result<Option<zlink::tokio::unix::Listener>> {
    static TAKEN: AtomicBool = AtomicBool::new(false);

    let Ok(pid) = std::env::var("LISTEN_PID") else {
        return Ok(None);
    };
    // the variables are inherited by children of the service, which must ignore them
    if pid.parse::<u32>().ok() != Some(std::process::id()) {
        return Ok(None);
    }
    let fds = std::env::var("LISTEN_FDS").unwrap_or_default();
    match fds.parse::<RawFd>() {
        Ok(0) => return Ok(None),
        Ok(1) => {}
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("expected one socket from systemd, got LISTEN_FDS={fds}"),
            ));
        }
    }
    // the environment stays as it is (removing variables isn't thread-safe), so make sure
    // that the descriptor gets only one owner
    if TAKEN.swap(true, Ordering::Relaxed) {
        return Ok(None);
    }

    // SAFETY: only borrowed for `fcntl`, which fails with EBADF if it isn't open
    let borrowed = unsafe { BorrowedFd::borrow_raw(LISTEN_FDS_START) };
    // systemd clears close-on-exec to pass it; children of kira-dht must not inherit it
    fcntl_setfd(borrowed, FdFlags::CLOEXEC)?;
    // SAFETY: it's open (see above) and systemd passed it to this process (LISTEN_PID).
    // Nothing else in kira-dht owns it and TAKEN makes sure that it's taken only once.
    let fd = unsafe { OwnedFd::from_raw_fd(LISTEN_FDS_START) };

    // anything else is a misconfigured socket unit; `fd` is closed on return
    if sockopt::socket_domain(&fd)? != AddressFamily::UNIX
        || sockopt::socket_type(&fd)? != SocketType::STREAM
        || !sockopt::socket_acceptconn(&fd)?
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket from systemd is not a listening unix stream socket (ListenStream=)",
        ));
    }
    let listener = StdUnixListener::from(fd);
    listener.set_nonblocking(true)?;
    Ok(Some(tokio::net::UnixListener::from_std(listener)?.into()))
}
