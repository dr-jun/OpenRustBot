//! What can keep this crate from answering.

use std::fmt;

#[derive(Debug)]
pub enum StorageError {
    Sqlite(rusqlite::Error),
    Io(std::io::Error),
    /// The stored data is something this port does not read exactly as the original does: a row that
    /// does not parse, a transcript file from before `messages.db` waiting to be imported, a column
    /// of an unexpected type. While the original still runs beside the Rust server it answers these;
    /// they are never guessed at.
    Unsupported(String),
}

impl StorageError {
    pub fn unsupported(reason: impl Into<String>) -> Self {
        Self::Unsupported(reason.into())
    }
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(error) => write!(f, "messages.db: {error}"),
            Self::Io(error) => write!(f, "data directory: {error}"),
            Self::Unsupported(reason) => write!(f, "not ported: {reason}"),
        }
    }
}

impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::Unsupported(_) => None,
        }
    }
}

impl From<rusqlite::Error> for StorageError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<std::io::Error> for StorageError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}
