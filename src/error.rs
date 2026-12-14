use std::fmt::{Display, Formatter};

#[derive(Debug)]
pub enum AppError {
    InvalidInput(String),
    Io(std::io::Error),
    Config(String),
    Persistence(rusqlite::Error),
    Provider(String),
    Gateway(String),
    /// A recorded failure of the pinned oracle deployment, reproduced
    /// verbatim so the committed app corpus stays byte-identical.
    OracleFailure(String),
    /// A bounded turn deadline elapsed. The turn made no follow-up provider request.
    Deadline(String),
    UnsupportedEffect(String),
}

impl Display for AppError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInput(message) => write!(f, "error: {message}"),
            Self::Io(error) => write!(f, "error: {error}"),
            Self::Config(message) => write!(f, "error: config: {message}"),
            Self::Persistence(error) => write!(f, "error: persistence: {error}"),
            Self::Provider(message) => write!(f, "error: provider: {message}"),
            Self::Gateway(message) => write!(f, "error: gateway: {message}"),
            Self::OracleFailure(transcript) => write!(f, "{transcript}"),
            Self::Deadline(message) => write!(f, "error: {message}"),
            Self::UnsupportedEffect(message) => write!(f, "error: unsupported effect: {message}"),
        }
    }
}

impl std::error::Error for AppError {}

impl From<std::io::Error> for AppError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for AppError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Persistence(error)
    }
}
