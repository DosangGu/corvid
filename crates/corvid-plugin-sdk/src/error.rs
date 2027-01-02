//! SDK error type shielding plugins from internal transport and Protobuf errors.

use thiserror::Error;

/// Error returned by synchronous and async `corvid-plugin-sdk` client operations.
#[derive(Debug, Error)]
pub enum SdkError {
    #[error("connection failed: {0}")]
    Connection(String),
    #[error("protocol error ({code}): {message}")]
    Protocol { code: String, message: String },
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("operation timed out")]
    Timeout,
    #[error("connection closed")]
    Closed,
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("missing environment variable {0}")]
    MissingEnv(&'static str),
}

#[cfg(any(feature = "native", feature = "wasm"))]
impl SdkError {
    pub(crate) fn from_anyhow(err: anyhow::Error) -> Self {
        if let Some(fault) = err.downcast_ref::<corvid_protocol::ProtocolFault>() {
            return match fault.code.as_str() {
                "PermissionDenied" => Self::PermissionDenied(fault.message.clone()),
                "InvalidArgument" => Self::InvalidArgument(fault.message.clone()),
                _ => Self::Protocol {
                    code: fault.code.clone(),
                    message: fault.message.clone(),
                },
            };
        }
        Self::Connection(format!("{err:#}"))
    }
}
