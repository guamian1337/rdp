use thiserror::Error;

/// Shared error type across `rdp-core` contracts and crate boundaries.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("invalid window handle")]
    InvalidWindowHandle,

    #[error("viewport is not attached to a parent window")]
    NotAttached,

    #[error("device lost or reset required: {0}")]
    DeviceLost(String),

    #[error("render backend error: {0}")]
    RenderBackend(String),

    #[error("video decoder error: {0}")]
    Decoder(String),

    #[error("rdp protocol/session error: {0}")]
    Session(String),

    #[error("unsupported operation: {0}")]
    Unsupported(String),

    #[error("internal error: {0}")]
    Internal(String),
}

pub type CoreResult<T> = Result<T, CoreError>;
