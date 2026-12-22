//! One error type, always in words a person can act on.

use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    Msg(String),
    /// The user stopped it - not a failure.
    Cancelled,
    /// Listed by the delivery service, but no download yet (rolling out).
    NotPublished(String),
    /// Nothing newer is actually downloadable yet - not a failure, just wait.
    NotYetOut(String),
    /// The server answered with an HTTP error.
    Http(u16),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn msg(s: impl Into<String>) -> Self {
        Error::Msg(s.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Msg(s) | Error::NotPublished(s) | Error::NotYetOut(s) => f.write_str(s),
            Error::Cancelled => f.write_str("cancelled"),
            Error::Http(c) if *c < 500 => write!(f, "Microsoft's server refused the request (HTTP {c})"),
            Error::Http(c) => write!(f, "Microsoft's server had a problem (HTTP {c}) - try again later"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Msg(e.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Msg(format!("unreadable answer: {e}"))
    }
}

impl From<windows::core::Error> for Error {
    fn from(e: windows::core::Error) -> Self {
        Error::Msg(format!("{} (0x{:08X})", e.message().trim(), e.code().0))
    }
}

impl From<ureq::Error> for Error {
    fn from(e: ureq::Error) -> Self {
        use ureq::Error as U;
        match e {
            U::StatusCode(c) => Error::Http(c),
            U::Timeout(_) => Error::msg("Microsoft's servers didn't answer in time - try again in a minute"),
            U::HostNotFound | U::ConnectionFailed | U::Io(_) | U::Tls(_) | U::NativeTls(_) => {
                crate::log::info(&format!("network error: {e}"));
                Error::msg("Can't reach Microsoft's servers - check your internet connection")
            }
            e => {
                crate::log::info(&format!("network error: {e}"));
                Error::msg("The download was interrupted - try again")
            }
        }
    }
}

macro_rules! bail {
    ($($t:tt)*) => { return Err($crate::error::Error::Msg(format!($($t)*))) };
}
pub(crate) use bail;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_errors_read_plainly() {
        assert_eq!(
            Error::from(ureq::Error::HostNotFound).to_string(),
            "Can't reach Microsoft's servers - check your internet connection"
        );
        assert!(Error::from(ureq::Error::Timeout(ureq::Timeout::Global)).to_string().contains("didn't answer in time"));
        let e = Error::from(ureq::Error::StatusCode(503)).to_string();
        assert!(e.contains("HTTP 503") && e.contains("try again"));
        assert_eq!(Error::msg("signature check failed").to_string(), "signature check failed");
    }
}
