use thiserror::Error;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("configuration error: {0}")]
    Config(String),
    #[error("model provider error: {0}")]
    Model(String),
    /// The provider could not be reached, dropped the connection or is
    /// overloaded: the same request may work in a moment.
    #[error("connection to the model lost: {0}")]
    Connection(String),
    /// The provider's usage limit is reached, for `wait` when it says so.
    #[error("the model's usage limit is reached: {message}")]
    RateLimited {
        message: String,
        wait: Option<std::time::Duration>,
    },
    #[error("fast judge error: {0}")]
    Judge(String),
    #[error("platform error: {0}")]
    Platform(String),
    #[error("not supported on this platform: {0}")]
    Unsupported(&'static str),
    #[error("element {0} not found in the current observation")]
    UnknownElement(u32),
    /// The model kept going back to something the user had refused.
    #[error("stopped: you declined \"{0}\" and there was no other way")]
    Declined(String),
    #[error("cancelled")]
    Cancelled,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}
