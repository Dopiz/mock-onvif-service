//! Typed service errors. Each variant maps to one HTTP status code.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use serde_json::json;

/// One failed field in a request, reported in the `details` array.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct FieldError {
    pub loc: Vec<String>,
    pub msg: String,
    #[serde(rename = "type")]
    pub kind: String,
}

impl FieldError {
    pub fn new(field: &str, msg: impl Into<String>) -> Self {
        FieldError { loc: vec![field.to_string()], msg: msg.into(), kind: "value_error".into() }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("{0}")]
    Validation(String),
    #[error("validation failed")]
    InvalidFields(Vec<FieldError>),
    #[error("{0}")]
    CameraNotFound(String),
    #[error("upload exceeds limit ({0} MB)")]
    UploadTooLarge(u64),
    #[error("{0}")]
    VideoSave(String),
    #[error("{0}")]
    Transcode(String),
    #[error("{0}")]
    Snapshot(String),
    #[error("{0}")]
    FfmpegStart(String),
    #[error("{0}")]
    OnvifStart(String),
    #[error("{0}")]
    PortAllocation(String),
    #[error("{0}")]
    Network(String),
    #[error("{0}")]
    Persistence(String),
}

pub type Result<T> = std::result::Result<T, ServiceError>;

impl ServiceError {
    pub fn http_status(&self) -> StatusCode {
        match self {
            ServiceError::Validation(_) | ServiceError::InvalidFields(_) => StatusCode::BAD_REQUEST,
            ServiceError::CameraNotFound(_) => StatusCode::NOT_FOUND,
            ServiceError::UploadTooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            ServiceError::PortAllocation(_) => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Stable name reported in the `type` field of error responses.
    pub fn type_name(&self) -> &'static str {
        match self {
            ServiceError::Validation(_) | ServiceError::InvalidFields(_) => "ValidationError",
            ServiceError::CameraNotFound(_) => "CameraNotFoundError",
            ServiceError::UploadTooLarge(_) => "UploadTooLargeError",
            ServiceError::VideoSave(_) => "VideoSaveError",
            ServiceError::Transcode(_) => "TranscodeError",
            ServiceError::Snapshot(_) => "SnapshotError",
            ServiceError::FfmpegStart(_) => "FFmpegStartError",
            ServiceError::OnvifStart(_) => "OnvifStartError",
            ServiceError::PortAllocation(_) => "PortAllocationError",
            ServiceError::Network(_) => "NetworkError",
            ServiceError::Persistence(_) => "PersistenceError",
        }
    }
}

impl IntoResponse for ServiceError {
    fn into_response(self) -> Response {
        let status = self.http_status();
        tracing::warn!("Service error: {self}");
        let body = match &self {
            ServiceError::InvalidFields(details) => {
                json!({ "error": "validation failed", "details": details })
            }
            other => json!({ "error": other.to_string(), "type": other.type_name() }),
        };
        (status, Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_mapping() {
        assert_eq!(ServiceError::Validation("x".into()).http_status(), 400);
        assert_eq!(ServiceError::CameraNotFound("x".into()).http_status(), 404);
        assert_eq!(ServiceError::UploadTooLarge(1).http_status(), 413);
        assert_eq!(ServiceError::PortAllocation("x".into()).http_status(), 503);
        for e in [
            ServiceError::VideoSave("x".into()),
            ServiceError::Transcode("x".into()),
            ServiceError::Snapshot("x".into()),
            ServiceError::FfmpegStart("x".into()),
            ServiceError::OnvifStart("x".into()),
            ServiceError::Network("x".into()),
            ServiceError::Persistence("x".into()),
        ] {
            assert_eq!(e.http_status(), 500);
        }
    }

    #[test]
    fn message_is_preserved() {
        let e = ServiceError::CameraNotFound("Camera abc not found".into());
        assert_eq!(e.to_string(), "Camera abc not found");
        assert_eq!(e.type_name(), "CameraNotFoundError");
    }
}
