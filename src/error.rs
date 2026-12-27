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
    /// Terminate with a specific exit code, printing the message to stdout (D7b refusal uses 4).
    Exit {
        code: i32,
        message: String,
    },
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
            Self::Exit { message, .. } => write!(f, "{message}"),
        }
    }
}

impl AppError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Exit { code, .. } => *code,
            _ => 1,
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
