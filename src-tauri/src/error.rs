use serde::Serialize;
use std::fmt;

/// Error returned by every Tauri command. Serializes to `{ kind, message, details? }`.
///
/// `message` is plain language: what happened and what to do next. `details` carries the raw
/// technical text, when there is one, for the UI's "Show details" toggle.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppError {
    pub kind: ErrorKind,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorKind {
    /// rclone is not running or cannot be reached.
    NotRunning,
    /// rclone answered with an error.
    Rclone,
    /// The caller passed a value we refuse to use.
    InvalidInput,
    /// A local file or folder operation failed.
    Io,
    /// The feature is not available on this platform.
    Unsupported,
    /// Something went wrong inside Orbit.
    Internal,
    /// The person stopped what they started. The UI shows no error for it.
    Cancelled,
}

impl AppError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            details: None,
        }
    }

    /// Attaches the technical text behind a plain message.
    pub fn with_details(mut self, details: impl Into<String>) -> Self {
        let details = details.into();
        self.details = if details.trim().is_empty() {
            None
        } else {
            Some(details)
        };
        self
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Internal, message)
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AppError {}

impl From<std::io::Error> for AppError {
    fn from(err: std::io::Error) -> Self {
        let message = match err.kind() {
            std::io::ErrorKind::NotFound => "A file or folder Orbit needs is missing.",
            std::io::ErrorKind::PermissionDenied => {
                "Orbit is not allowed to access a file or folder it needs."
            }
            _ => "A file operation on this computer failed.",
        };
        Self::new(ErrorKind::Io, message).with_details(err.to_string())
    }
}

impl From<serde_json::Error> for AppError {
    fn from(err: serde_json::Error) -> Self {
        Self::internal(crate::text::ENGINE_BAD_ANSWER).with_details(err.to_string())
    }
}

pub type AppResult<T> = Result<T, AppError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_kind_and_message() {
        let err = AppError::new(ErrorKind::NotRunning, "rclone is starting");
        let json = serde_json::to_value(&err).unwrap();
        assert_eq!(json["kind"], "notRunning");
        assert_eq!(json["message"], "rclone is starting");
        assert!(
            json.get("details").is_none(),
            "no details key when there are none"
        );
        let with = err.with_details("raw text");
        assert_eq!(serde_json::to_value(&with).unwrap()["details"], "raw text");
        assert_eq!(AppError::internal("x").with_details("  ").details, None);
    }
}
