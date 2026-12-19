use thiserror::Error;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("configuration error: {0}")]
    Config(String),
    #[error("model provider error: {0}")]
    Model(String),
    #[error("fast judge error: {0}")]
    Judge(String),
    #[error("platform error: {0}")]
    Platform(String),
    #[error("not supported on this platform: {0}")]
    Unsupported(&'static str),
    #[error("element {0} not found in the current observation")]
    UnknownElement(u32),
    #[error("cancelled")]
    Cancelled,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}
