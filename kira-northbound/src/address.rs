use std::{
    io,
    os::{
        linux::net::SocketAddrExt,
        unix::{
            fs::FileTypeExt,
            net::{
                SocketAddr,
                UnixListener as StdUnixListener,
                UnixStream as StdUnixStream,
            },
        },
    },
};

use derive_more::{
    Display,
    Error,
};

/// A parsed varlink address.
#[derive(Debug, Display, Clone, Copy, PartialEq, Eq)]
pub enum Address<'a> {
    /// Unix socket in the file system.
    #[display("unix:{_0}")]
    Path(&'a str),
    /// Abstract unix socket (Linux only).
    #[display("unix:@{_0}")]
    Abstract(&'a str),
}

/// Unsupported varlink address.
#[derive(Debug, Display, Error)]
#[display("unsupported varlink address `{_0}`, expected `unix:PATH` or `unix:@NAME`")]
pub struct AddressParseErr(#[error(ignore)] String);

impl<'a> TryFrom<&'a str> for Address<'a> {
    type Error = AddressParseErr;

    /// Parse the varlink address.
    ///
    /// Varlink address: `unix:PATH` (e.g. `unix:/run/edu.kit.tm.telematics.kira`) or an
    /// abstract unix socket `unix:@NAME` (Linux only, separate per network namespace).
    fn try_from(address: &'a str) -> Result<Self, Self::Error> {
        let rest = address
            .strip_prefix("unix:")
            .ok_or(AddressParseErr(address.to_string()))?;
        let rest = rest.split(';').next().unwrap_or(rest);
        match rest.strip_prefix('@') {
            Some("") => Err(AddressParseErr(address.to_string())),
            Some(name) => Ok(Self::Abstract(name)),
            None if rest.is_empty() => Err(AddressParseErr(address.to_string())),
            None => Ok(Self::Path(rest)),
        }
    }
}

impl Address<'_> {
    /// Connects to the address (blocking).
    pub fn connect(self) -> io::Result<StdUnixStream> {
        match self {
            Self::Path(path) => StdUnixStream::connect(path),
            Self::Abstract(name) => {
                StdUnixStream::connect_addr(&SocketAddr::from_abstract_name(name)?)
            }
        }
    }

    /// Connects a varlink client to the address.
    ///
    /// Must be called within a tokio runtime.
    pub fn connect_varlink(self) -> io::Result<zlink::Connection<zlink::tokio::unix::Stream>> {
        let stream = zlink::tokio::unix::Stream::try_from(self.connect()?).map_err(into_io)?;
        Ok(zlink::Connection::new(stream))
    }

    /// Binds a listener to the address.
    ///
    /// A stale socket file (nobody answering, see [Address::ensure_unused]) is replaced.
    /// Must be called within a tokio runtime.
    pub fn bind(self) -> io::Result<zlink::tokio::unix::Listener> {
        match self {
            Self::Path(path) => {
                match std::fs::symlink_metadata(path) {
                    Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(path)?,
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            format!("{path} exists and is not a socket"),
                        ));
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
                zlink::tokio::unix::bind(path).map_err(into_io)
            }
            Self::Abstract(name) => {
                let listener = StdUnixListener::bind_addr(&SocketAddr::from_abstract_name(name)?)?;
                listener.set_nonblocking(true)?;
                Ok(tokio::net::UnixListener::from_std(listener)?.into())
            }
        }
    }

    /// Fails if a varlink service is already listening on `address`.
    ///
    /// Binding a socket file replaces an existing one, so a second kirad on the same host
    /// would otherwise steal the socket of a running one.
    /// Stale socket files (nobody answering) are fine; they are replaced on startup.
    ///
    /// Note: two services starting at the same time may both pass the check.
    pub fn ensure_unused(self) -> io::Result<()> {
        if self.connect().is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("a varlink service is already running on {self}"),
            ));
        }
        Ok(())
    }
}

fn into_io(e: zlink::Error) -> io::Error {
    match e {
        zlink::Error::Io(e) => e,
        e => io::Error::other(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_addresses() {
        assert_eq!(
            Address::try_from("unix:/run/kira").unwrap(),
            Address::Path("/run/kira")
        );
        assert_eq!(
            Address::try_from("unix:@kira;mode=0666").unwrap(),
            Address::Abstract("kira")
        );
        for invalid in ["unix:", "unix:@", "tcp:[::1]:9999", "/run/kira"] {
            assert!(Address::try_from(invalid).is_err(), "{invalid}");
        }
    }
}
