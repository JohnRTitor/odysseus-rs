//! Port of `core/exceptions.py`: the payloads of the four application
//! exceptions, faithfully reproduced.
//!
//! The Python originals are plain `Exception` subclasses: each stores its
//! attributes and calls `super().__init__` with an exact message. That message
//! is what `Display` reproduces here; the stored attributes are exposed by
//! accessors. The crate may later grow a typed error enum with HTTP status
//! mapping — for now only these four payloads are ported.

use std::fmt;

/// The four application error payloads from `core/exceptions.py`.
///
/// Each variant mirrors one Python exception class. The display text matches
/// `str(exc)` of that class byte for byte, including the empty-message case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppDomainError {
    /// `SessionNotFoundError`: a requested session does not exist.
    SessionNotFound {
        /// The `session_id` attribute; embedded verbatim in the message.
        session_id: String,
    },
    /// `InvalidFileUploadError`: a file upload failed validation.
    InvalidFileUpload {
        /// The `message` attribute, which is also the display text.
        message: String,
        /// The `filename` attribute, when supplied.
        filename: Option<String>,
    },
    /// `LLMServiceError`: communication with the LLM service failed.
    LLMService {
        /// The `message` attribute, which is also the display text.
        message: String,
        /// The `endpoint` attribute, when supplied.
        endpoint: Option<String>,
    },
    /// `WebSearchError`: a web search failed.
    WebSearch {
        /// The `message` attribute, which is also the display text.
        message: String,
        /// The `query` attribute, when supplied.
        query: Option<String>,
    },
}

impl AppDomainError {
    /// Construct a [`AppDomainError::SessionNotFound`] payload.
    pub fn session_not_found(session_id: impl Into<String>) -> Self {
        Self::SessionNotFound {
            session_id: session_id.into(),
        }
    }

    /// Construct a [`AppDomainError::InvalidFileUpload`] payload.
    pub fn invalid_file_upload(message: impl Into<String>, filename: Option<String>) -> Self {
        Self::InvalidFileUpload {
            message: message.into(),
            filename,
        }
    }

    /// Construct a [`AppDomainError::LLMService`] payload.
    pub fn llm_service(message: impl Into<String>, endpoint: Option<String>) -> Self {
        Self::LLMService {
            message: message.into(),
            endpoint,
        }
    }

    /// Construct a [`AppDomainError::WebSearch`] payload.
    pub fn web_search(message: impl Into<String>, query: Option<String>) -> Self {
        Self::WebSearch {
            message: message.into(),
            query,
        }
    }

    /// The `message` attribute the Python class stores.
    ///
    /// Returns [`None`] for [`AppDomainError::SessionNotFound`], which in
    /// Python stores only `session_id` and has no `message` attribute.
    #[must_use]
    pub fn message(&self) -> Option<&str> {
        match self {
            Self::SessionNotFound { .. } => None,
            Self::InvalidFileUpload { message, .. }
            | Self::LLMService { message, .. }
            | Self::WebSearch { message, .. } => Some(message),
        }
    }

    /// The `session_id` attribute, present only on [`AppDomainError::SessionNotFound`].
    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::SessionNotFound { session_id } => Some(session_id),
            _ => None,
        }
    }

    /// The `filename` attribute, present only when supplied to the Python class.
    #[must_use]
    pub fn filename(&self) -> Option<&str> {
        match self {
            Self::InvalidFileUpload { filename, .. } => filename.as_deref(),
            _ => None,
        }
    }

    /// The `endpoint` attribute, present only when supplied to the Python class.
    #[must_use]
    pub fn endpoint(&self) -> Option<&str> {
        match self {
            Self::LLMService { endpoint, .. } => endpoint.as_deref(),
            _ => None,
        }
    }

    /// The `query` attribute, present only when supplied to the Python class.
    #[must_use]
    pub fn query(&self) -> Option<&str> {
        match self {
            Self::WebSearch { query, .. } => query.as_deref(),
            _ => None,
        }
    }
}

impl fmt::Display for AppDomainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SessionNotFound { session_id } => {
                write!(f, "Session '{session_id}' not found")
            }
            Self::InvalidFileUpload { message, .. }
            | Self::LLMService { message, .. }
            | Self::WebSearch { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for AppDomainError {}

#[cfg(test)]
mod tests {
    use super::AppDomainError;

    #[test]
    fn session_not_found_matches_python_messages() {
        // Recorded from `SessionNotFoundError` via the rust-anything oracle.
        let cases = [
            ("sess-123", "Session 'sess-123' not found"),
            ("", "Session '' not found"),
            (
                "sess-ünïcødé-日本語-Ω",
                "Session 'sess-ünïcødé-日本語-Ω' not found",
            ),
            (
                "id'with\"quotes\nand\ttabs",
                "Session 'id'with\"quotes\nand\ttabs' not found",
            ),
            ("abc'def", "Session 'abc'def' not found"),
        ];

        for (id, expected) in cases {
            let err = AppDomainError::session_not_found(id);
            assert_eq!(err.to_string(), expected);
            assert_eq!(err.session_id(), Some(id));
            // Python's SessionNotFoundError has no `message` attribute.
            assert_eq!(err.message(), None);
            assert!(err.filename().is_none());
            assert!(err.endpoint().is_none());
            assert!(err.query().is_none());
        }

        // The 500-character case from the recording.
        let long_id = "Z".repeat(500);
        let err = AppDomainError::session_not_found(long_id.as_str());
        assert_eq!(err.to_string(), format!("Session '{long_id}' not found"));
        assert_eq!(err.session_id(), Some(long_id.as_str()));
    }

    #[test]
    fn invalid_file_upload_matches_python_messages() {
        let long_message = "M".repeat(500);
        let long_filename = "f".repeat(500);
        let cases: [(&str, Option<&str>); 8] = [
            ("Invalid file type", Some("report.pdf")),
            ("Bad upload", None),
            ("Bad upload", None), // explicit None in the recording
            ("", Some("")),
            ("", None),
            ("无效的文件 é", Some("文件- Ω.pdf")),
            ("line1\nline2 \"quoted\"", Some("f'name.txt")),
            (long_message.as_str(), Some(long_filename.as_str())),
        ];

        for (message, filename) in cases {
            let err = AppDomainError::invalid_file_upload(message, filename.map(str::to_owned));
            assert_eq!(err.to_string(), message);
            assert_eq!(err.message(), Some(message));
            assert_eq!(err.filename(), filename);
            assert!(err.session_id().is_none());
            assert!(err.endpoint().is_none());
            assert!(err.query().is_none());
        }
    }

    #[test]
    fn llm_service_matches_python_messages() {
        let long_message = "E".repeat(500);
        let long_endpoint = format!("https://api.example.com/{}", "a".repeat(500));
        let cases: [(&str, Option<&str>); 7] = [
            ("Connection failed", Some("https://api.example.com/v1")),
            ("timeout", None),
            ("timeout", None), // explicit None in the recording
            ("", None),
            ("服务不可用 Ω", Some("端点/路径/é")),
            ("err\n\"quoted\"", Some("http://x/'y")),
            (long_message.as_str(), Some(long_endpoint.as_str())),
        ];

        for (message, endpoint) in cases {
            let err = AppDomainError::llm_service(message, endpoint.map(str::to_owned));
            assert_eq!(err.to_string(), message);
            assert_eq!(err.message(), Some(message));
            assert_eq!(err.endpoint(), endpoint);
            assert!(err.session_id().is_none());
            assert!(err.filename().is_none());
            assert!(err.query().is_none());
        }
    }

    #[test]
    fn web_search_matches_python_messages() {
        let long_message = "W".repeat(500);
        let long_query = format!("query {}", "z".repeat(500));
        let cases: [(&str, Option<&str>); 7] = [
            ("Search failed", Some("rust port")),
            ("no results", None),
            ("no results", None), // explicit None in the recording
            ("", None),
            ("搜索失败", Some("查询词 日本語 Ω")),
            ("q\n\"quote\"", Some("what's 'this'")),
            (long_message.as_str(), Some(long_query.as_str())),
        ];

        for (message, query) in cases {
            let err = AppDomainError::web_search(message, query.map(str::to_owned));
            assert_eq!(err.to_string(), message);
            assert_eq!(err.message(), Some(message));
            assert_eq!(err.query(), query);
            assert!(err.session_id().is_none());
            assert!(err.filename().is_none());
            assert!(err.endpoint().is_none());
        }
    }

    #[test]
    fn implements_std_error() {
        fn assert_error<E: std::error::Error>() {}
        assert_error::<AppDomainError>();

        let err = AppDomainError::session_not_found("missing");
        let as_error: &dyn std::error::Error = &err;
        assert_eq!(as_error.to_string(), "Session 'missing' not found");
    }
}
