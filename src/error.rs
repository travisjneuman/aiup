//! Core error types and exit codes for aiup.

use std::fmt;

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_INTERRUPTED: i32 = 130;

pub type Result<T> = std::result::Result<T, AiupError>;

#[derive(Debug)]
pub enum AiupError {
    Usage(String),
    Io(std::io::Error),
    Json(serde_json::Error),
    Http(String),
    Config(String),
    Catalog(String),
    PlatformUnsupported(String),
    Privilege(String),
    Timeout(String),
    Interrupted,
    Other(String),
}

impl AiupError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_) => EXIT_USAGE,
            Self::Interrupted => EXIT_INTERRUPTED,
            Self::Io(_)
            | Self::Json(_)
            | Self::Http(_)
            | Self::Config(_)
            | Self::Catalog(_)
            | Self::PlatformUnsupported(_)
            | Self::Privilege(_)
            | Self::Timeout(_)
            | Self::Other(_) => EXIT_FAILED,
        }
    }

    pub fn render(&self) -> String {
        match self {
            Self::Usage(msg) => format!("aiup: {msg}. Run aiup help."),
            _ => format!("aiup: {self}"),
        }
    }
}

impl fmt::Display for AiupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg)
            | Self::Http(msg)
            | Self::Config(msg)
            | Self::Catalog(msg)
            | Self::PlatformUnsupported(msg)
            | Self::Privilege(msg)
            | Self::Timeout(msg)
            | Self::Other(msg) => f.write_str(msg),
            Self::Io(err) => write!(f, "{err}"),
            Self::Json(err) => write!(f, "{err}"),
            Self::Interrupted => f.write_str("stopped"),
        }
    }
}

impl std::error::Error for AiupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Json(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for AiupError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<serde_json::Error> for AiupError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}
