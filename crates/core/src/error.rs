// SPDX-License-Identifier: GPL-3.0-or-later
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("not purchased, or unavailable in this country: {0}")]
    NotPurchased(String),
    #[error("not supported on the selected device profile: {0}")]
    NotSupported(String),
    #[error("rate limited by the server: {0}")]
    RateLimited(String),
    #[error("server error {code}: {message}")]
    Server { code: u16, message: String },
    #[error("network error: {0}")]
    Network(String),
    #[error("unexpected response: {0}")]
    Parse(String),
    #[error("integrity check failed: {0}")]
    Integrity(String),
    #[error("adb: {0}")]
    Adb(String),
    #[error("not permitted: {0}")]
    Denied(String),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

impl Error {
    /// Stable machine-readable code, part of the CLI/MCP output contract.
    pub fn code(&self) -> &'static str {
        match self {
            Error::InvalidInput(_) => "invalid_input",
            Error::Unauthorized(_) => "unauthorized",
            Error::NotFound(_) => "not_found",
            Error::NotPurchased(_) => "not_purchased",
            Error::NotSupported(_) => "not_supported",
            Error::RateLimited(_) => "rate_limited",
            Error::Server { .. } => "server_error",
            Error::Network(_) => "network",
            Error::Parse(_) => "parse",
            Error::Integrity(_) => "integrity",
            Error::Adb(_) => "adb",
            Error::Denied(_) => "denied",
            Error::Io(_) => "io",
        }
    }
    pub fn retryable(&self) -> bool {
        match self {
            Error::RateLimited(_) | Error::Network(_) => true,
            // `Server` also carries unmapped 4xx statuses, which will not improve on retry.
            Error::Server { code, .. } => *code >= 500,
            _ => false,
        }
    }
    /// Map a non-2xx HTTP status to an error.
    pub fn from_status(code: u16, message: String) -> Self {
        match code {
            401 => Error::Unauthorized(message),
            403 => Error::NotPurchased(message),
            404 => Error::NotFound(message),
            429 => Error::RateLimited(message),
            _ => Error::Server { code, message },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_transient_statuses_are_retryable() {
        for (status, expected) in [
            (400, false),
            (403, false),
            (404, false),
            (429, true),
            (503, true),
        ] {
            assert_eq!(
                Error::from_status(status, String::new()).retryable(),
                expected,
                "{status}"
            );
        }
    }
}
