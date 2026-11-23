//! Application constants and environment decisions from `src/constants.py`.
//!
//! The Python module reads the environment at import time and exposes globals.
//! Here every decision is a pure function of explicitly supplied values, so a
//! caller builds configuration once at startup (AGENTS.md §8) and tests never
//! mutate process-global state.

use std::path::{Path, PathBuf};

/// Application version, kept in step with the Python source.
pub const APP_VERSION: &str = "1.0.3";

/// Cap on tool output the agent sees.
pub const MAX_OUTPUT_CHARS: usize = 10_000;
/// Cap on file/document previews.
pub const MAX_READ_CHARS: usize = 20_000;
/// Cap on unified-diff display lines.
pub const MAX_DIFF_LINES: usize = 400;
/// Default download budget for web fetch.
pub const WEB_FETCH_SOFT_MAX_BYTES: usize = 2_000_000;
/// Absolute ceiling for web fetch, even with a per-call override.
pub const WEB_FETCH_HARD_MAX_BYTES: usize = 20_000_000;
/// Maximum number of stored context messages.
pub const MAX_CONTEXT_MESSAGES: usize = 90;
/// Provider request timeout in seconds.
pub const REQUEST_TIMEOUT_SECS: u64 = 20;
/// OpenAI-compatible chat completion path.
pub const OPENAI_COMPAT_PATH: &str = "/v1/chat/completions";
/// Minimum accepted password length.
pub const PASSWORD_MIN_LENGTH: usize = 8;
/// Default sampling temperature.
pub const DEFAULT_TEMPERATURE: f64 = 1.0;
/// Default token cap (zero means provider default).
pub const DEFAULT_MAX_TOKENS: u32 = 0;
/// Default web-fetch user agent.
pub const WEB_FETCH_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.0.0 Safari/537.36";

/// Paths derived from the one configured data directory.
///
/// Every persisted file lives under this root; the agent's file tools may only
/// touch [`DataPaths::agent_workspace`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPaths {
    root: PathBuf,
}

impl DataPaths {
    /// Build the path family for a data directory.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// A file directly under the data directory.
    #[must_use]
    pub fn file(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// A subdirectory of the data directory.
    #[must_use]
    pub fn dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// The single directory the agent may read and write.
    #[must_use]
    pub fn agent_workspace(&self) -> PathBuf {
        self.dir("agent_workspace")
    }

    /// The credential file, whose bytes must never be logged.
    #[must_use]
    pub fn app_key(&self) -> PathBuf {
        self.file(".app_key")
    }

    /// The main SQLite database.
    #[must_use]
    pub fn app_db(&self) -> PathBuf {
        self.file("app.db")
    }

    /// The settings document.
    #[must_use]
    pub fn settings(&self) -> PathBuf {
        self.file("settings.json")
    }
}

/// Base URL for in-process loopback calls (`constants.py:117`).
///
/// `override` must be non-empty to win, matching Python's truthiness; trailing
/// slashes are stripped so callers can append paths without a double slash.
/// `app_port` is the value of `APP_PORT`, defaulting to 7000 when absent.
#[must_use]
pub fn internal_api_base(override_url: Option<&str>, app_port: Option<&str>) -> String {
    match override_url.filter(|value| !value.is_empty()) {
        Some(value) => value.trim_end_matches('/').to_owned(),
        None => format!("http://127.0.0.1:{}", app_port.unwrap_or("7000")),
    }
}

/// `FastEmbed` cache directory (`constants.py:63-70`).
///
/// A present-but-empty `FASTEMBED_CACHE_PATH` must fall back: docker-compose
/// injects an empty string when the host variable is unset, and creating `""`
/// fails, silently degrading all vector features.
#[must_use]
pub fn fastembed_cache_dir(env_value: Option<&str>, data_dir: &Path) -> PathBuf {
    match env_value.filter(|value| !value.is_empty()) {
        Some(value) => PathBuf::from(value),
        None => data_dir.join("fastembed_cache"),
    }
}

/// Comma-separated model hosts, trimmed and with empty entries dropped.
#[must_use]
pub fn llm_hosts(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `CLEANUP_ENABLED` parsing: only a case-insensitive `true` enables it.
#[must_use]
pub fn cleanup_enabled(raw: Option<&str>) -> bool {
    raw.unwrap_or("True").eq_ignore_ascii_case("true")
}

/// `CLEANUP_INTERVAL_HOURS` parsing; invalid input is rejected, not defaulted.
///
/// # Errors
///
/// Returns the parse error when the value is present but not a valid `i64`.
pub fn cleanup_interval_hours(raw: Option<&str>) -> Result<i64, std::num::ParseIntError> {
    raw.unwrap_or("24").parse::<i64>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_base_resolution_matches_python() {
        assert_eq!(internal_api_base(None, None), "http://127.0.0.1:7000");
        assert_eq!(
            internal_api_base(None, Some("8123")),
            "http://127.0.0.1:8123"
        );
        assert_eq!(
            internal_api_base(Some("https://proxy.example/"), Some("8123")),
            "https://proxy.example"
        );
        // An empty override is falsy in Python and must not be used.
        assert_eq!(
            internal_api_base(Some(""), Some("8123")),
            "http://127.0.0.1:8123"
        );
    }

    #[test]
    fn an_empty_cache_env_value_falls_back_to_the_data_dir() {
        let root = Path::new("/srv/odysseus/data");
        assert_eq!(
            fastembed_cache_dir(Some(""), root),
            root.join("fastembed_cache")
        );
        assert_eq!(
            fastembed_cache_dir(Some("/tmp/models"), root),
            PathBuf::from("/tmp/models")
        );
    }

    #[test]
    fn env_lists_and_flags_follow_python_coercions() {
        assert_eq!(llm_hosts(Some(" a , ,b ,")), vec!["a", "b"]);
        assert!(cleanup_enabled(None));
        assert!(cleanup_enabled(Some("TRUE")));
        assert!(!cleanup_enabled(Some("yes")));
        assert_eq!(cleanup_interval_hours(None), Ok(24));
        assert_eq!(cleanup_interval_hours(Some("48")), Ok(48));
        assert!(cleanup_interval_hours(Some("nonsense")).is_err());
    }

    #[test]
    fn data_paths_are_all_under_the_root() {
        let paths = DataPaths::new("/srv/odysseus/data");
        assert_eq!(paths.app_db(), PathBuf::from("/srv/odysseus/data/app.db"));
        assert_eq!(
            paths.app_key(),
            PathBuf::from("/srv/odysseus/data/.app_key")
        );
        assert_eq!(
            paths.agent_workspace(),
            PathBuf::from("/srv/odysseus/data/agent_workspace")
        );
    }
}
