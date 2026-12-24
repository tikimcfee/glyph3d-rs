//! Deterministic I/O error taxonomy shared across [`crate::fs`] and [`crate::net`].

use std::fmt;

/// Error classification mirroring OS POSIX/Win32 I/O errors without depending on host errnos.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SimIoKind {
    NotFound,
    AlreadyExists,
    IsADirectory,
    NotADirectory,
    DirectoryNotEmpty,
    InvalidInput,
    PermissionDenied,
    WouldBlock,
    Interrupted,
    BrokenPipe,
    ConnectionReset,
    ConnectionRefused,
    NotConnected,
    AddrInUse,
    AddrNotAvailable,
    TimedOut,
    NoSpace,
    Io,
    BadFd,
    CrossDev,
    Loop,
    Unsupported,
    Other,
}

impl SimIoKind {
    /// Short stable symbolic code for diagnostics and deterministic test assertions.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "ENOENT",
            Self::AlreadyExists => "EEXIST",
            Self::IsADirectory => "EISDIR",
            Self::NotADirectory => "ENOTDIR",
            Self::DirectoryNotEmpty => "ENOTEMPTY",
            Self::InvalidInput => "EINVAL",
            Self::PermissionDenied => "EACCES",
            Self::WouldBlock => "EAGAIN",
            Self::Interrupted => "EINTR",
            Self::BrokenPipe => "EPIPE",
            Self::ConnectionReset => "ECONNRESET",
            Self::ConnectionRefused => "ECONNREFUSED",
            Self::NotConnected => "ENOTCONN",
            Self::AddrInUse => "EADDRINUSE",
            Self::AddrNotAvailable => "EADDRNOTAVAIL",
            Self::TimedOut => "ETIMEDOUT",
            Self::NoSpace => "ENOSPC",
            Self::Io => "EIO",
            Self::BadFd => "EBADF",
            Self::CrossDev => "EXDEV",
            Self::Loop => "ELOOP",
            Self::Unsupported => "ENOTSUP",
            Self::Other => "EOTHER",
        }
    }
}

/// Error returned by simulated filesystem and network operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimIoError {
    pub kind: SimIoKind,
    pub context: String,
}

impl SimIoError {
    /// Construct a new simulated I/O error with contextual path/operation detail.
    #[must_use]
    pub fn new(kind: SimIoKind, context: impl Into<String>) -> Self {
        Self {
            kind,
            context: context.into(),
        }
    }

    /// Shorthand for an error with empty context.
    #[must_use]
    pub const fn of(kind: SimIoKind) -> Self {
        Self {
            kind,
            context: String::new(),
        }
    }
}

impl fmt::Display for SimIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.context.is_empty() {
            f.write_str(self.kind.as_str())
        } else {
            write!(f, "{}: {}", self.kind.as_str(), self.context)
        }
    }
}

impl std::error::Error for SimIoError {}

impl From<SimIoError> for std::io::Error {
    fn from(err: SimIoError) -> Self {
        let io_kind = match err.kind {
            SimIoKind::NotFound => std::io::ErrorKind::NotFound,
            SimIoKind::AlreadyExists => std::io::ErrorKind::AlreadyExists,
            SimIoKind::InvalidInput | SimIoKind::BadFd => std::io::ErrorKind::InvalidInput,
            SimIoKind::PermissionDenied => std::io::ErrorKind::PermissionDenied,
            SimIoKind::WouldBlock => std::io::ErrorKind::WouldBlock,
            SimIoKind::Interrupted => std::io::ErrorKind::Interrupted,
            SimIoKind::BrokenPipe => std::io::ErrorKind::BrokenPipe,
            SimIoKind::ConnectionReset => std::io::ErrorKind::ConnectionReset,
            SimIoKind::ConnectionRefused => std::io::ErrorKind::ConnectionRefused,
            SimIoKind::NotConnected => std::io::ErrorKind::NotConnected,
            SimIoKind::AddrInUse => std::io::ErrorKind::AddrInUse,
            SimIoKind::AddrNotAvailable => std::io::ErrorKind::AddrNotAvailable,
            SimIoKind::TimedOut => std::io::ErrorKind::TimedOut,
            SimIoKind::Unsupported => std::io::ErrorKind::Unsupported,
            SimIoKind::IsADirectory
            | SimIoKind::NotADirectory
            | SimIoKind::DirectoryNotEmpty
            | SimIoKind::NoSpace
            | SimIoKind::Io
            | SimIoKind::CrossDev
            | SimIoKind::Loop
            | SimIoKind::Other => std::io::ErrorKind::Other,
        };
        std::io::Error::new(io_kind, err.to_string())
    }
}

/// Result alias for simulated I/O operations.
pub type SimResult<T> = Result<T, SimIoError>;
