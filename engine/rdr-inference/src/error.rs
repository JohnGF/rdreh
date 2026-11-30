//! Typed failures for the ONNX inference path.
//!
//! Every fallible step reports what failed and where; nothing silently degrades to a
//! default answer.

use std::fmt;
use std::path::PathBuf;

#[derive(Debug)]
pub enum Error {
    /// No candidate directory contained the ONNX assets.
    AssetsNotFound {
        searched: Vec<PathBuf>,
    },
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    Config {
        path: PathBuf,
        message: String,
    },
    Tokenizer(String),
    Onnx(String),
    InvalidQuestion {
        question: String,
        message: String,
    },
    Inference(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::AssetsNotFound { searched } => {
                let dirs = searched
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "laya model assets not found; searched: {dirs}")
            }
            Error::Io { path, source } => write!(f, "failed to read {}: {source}", path.display()),
            Error::Config { path, message } => {
                write!(f, "invalid config {}: {message}", path.display())
            }
            Error::Tokenizer(msg) => write!(f, "tokenizer error: {msg}"),
            Error::Onnx(msg) => write!(f, "onnx runtime error: {msg}"),
            Error::InvalidQuestion { question, message } => {
                write!(f, "question {question:?}: {message}")
            }
            Error::Inference(msg) => write!(f, "inference failed: {msg}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<ort::Error> for Error {
    fn from(value: ort::Error) -> Self {
        Error::Onnx(value.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;
