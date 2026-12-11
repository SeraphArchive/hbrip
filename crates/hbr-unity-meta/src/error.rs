use std::fmt;

#[derive(Debug)]
pub enum MetaError {
    Io(std::io::Error),
    Unsupported { code: &'static str, message: String },
    Corrupt { code: &'static str, message: String },
}

impl MetaError {
    pub fn unsupported(code: &'static str, message: impl Into<String>) -> Self {
        Self::Unsupported {
            code,
            message: message.into(),
        }
    }

    pub fn corrupt(code: &'static str, message: impl Into<String>) -> Self {
        Self::Corrupt {
            code,
            message: message.into(),
        }
    }

    pub fn is_unsupported(&self) -> bool {
        matches!(self, Self::Unsupported { .. })
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Io(_) => "io_error",
            Self::Unsupported { code, .. } => code,
            Self::Corrupt { code, .. } => code,
        }
    }
}

impl fmt::Display for MetaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::Unsupported { code, message } => write!(f, "unsupported ({code}): {message}"),
            Self::Corrupt { code, message } => write!(f, "corrupt ({code}): {message}"),
        }
    }
}

impl std::error::Error for MetaError {}

impl From<std::io::Error> for MetaError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, MetaError>;
