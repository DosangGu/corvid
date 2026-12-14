use std::fmt;

/// Availability of one service in this instance. Ready means requests can be
/// attempted; OS policy can still reject an individual request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Availability {
    #[default]
    Unsupported,
    Starting,
    Ready,
    Unavailable,
}

impl Availability {
    pub fn ready(self) -> bool {
        self == Self::Ready
    }

    pub fn check(self) -> Result<(), NativeError> {
        match self {
            Self::Unsupported => Err(NativeError::Unsupported),
            Self::Starting | Self::Unavailable => Err(NativeError::Unavailable),
            Self::Ready => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub status_icon: Availability,
}

impl Capabilities {
    pub fn stopped(self) -> Self {
        Self {
            status_icon: match self.status_icon {
                Availability::Unsupported => Availability::Unsupported,
                _ => Availability::Unavailable,
            },
        }
    }

    pub fn startup_timed_out(self) -> Self {
        Self {
            status_icon: match self.status_icon {
                Availability::Starting => Availability::Unavailable,
                other => other,
            },
        }
    }

    pub fn can_start_hidden(self) -> bool {
        matches!(
            self.status_icon,
            Availability::Starting | Availability::Ready
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeError {
    Unsupported,
    Unavailable,
    Disconnected,
    Rejected(String),
}

impl fmt::Display for NativeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("Native service is not supported"),
            Self::Unavailable => f.write_str("Native service is unavailable"),
            Self::Disconnected => f.write_str("Native service disconnected"),
            Self::Rejected(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for NativeError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub text: String,
    pub attention: bool,
}

/// Local to the monitor worker. Adapters may dispatch to their native owner.
/// Dropping an adapter closes its callbacks and releases its native resources.
pub trait NativeServices {
    /// Accept a status update for the icon. Pending status can be replaced.
    fn update_status(&mut self, status: Status) -> Result<(), NativeError>;
}
