//! Calendar/email sync decisions from `src/caldav_sync.py`,
//! `routes/email_routes.py` and `src/builtin_actions.py`.
//! Pure: no sockets, no DB, no clock.

/// Maps a Google CalDAV principal `/user` URL to its `/events` collection
/// (`caldav_sync.py:185-228`). Both the newer googleusercontent and legacy
/// google.com forms are recognised; other URLs are returned unchanged.
#[must_use]
pub fn google_events_url(url: &str) -> Option<String> {
    let scheme_end = url.find("://")?;
    let scheme = &url[..scheme_end];
    let rest = &url[scheme_end + 3..];
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    let path = &rest[authority_end..];
    let path = path.trim_end_matches('/');
    let stripped = path.strip_suffix("/user")?;
    let is_google = host.ends_with("googleusercontent.com")
        || ((host == "www.google.com" || host == "google.com")
            && stripped.contains("/calendar/dav/"));
    if !is_google {
        return None;
    }
    Some(format!("{scheme}://{authority}{stripped}/events"))
}

/// CalDAV sync direction (I4). `both` pushes first, then pulls; an unknown
/// direction fails closed with an error rather than silently pulling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncDirection {
    /// Pull remote events into the local store.
    Pull,
    /// Push pending local events to the remote calendar.
    Push,
    /// Push first, then pull, returning both reports.
    Both,
    /// Unrecognised input; the caller reports an error with this text.
    Unsupported,
}

/// Normalises a raw direction to a closed enum. Unknown values become
/// `Unsupported` rather than defaulting to a network operation.
#[must_use]
pub fn sync_direction(raw: Option<&str>) -> SyncDirection {
    match raw.unwrap_or("pull").trim().to_ascii_lowercase().as_str() {
        "pull" => SyncDirection::Pull,
        "push" => SyncDirection::Push,
        "both" => SyncDirection::Both,
        _ => SyncDirection::Unsupported,
    }
}

/// Google OAuth IMAP/SMTP transport pinning (`email_routes.py:73-93`).
/// Ports and TLS mode must agree exactly; a mismatch is refused before any
/// credential is sent.
#[must_use]
pub fn google_oauth_imap_transport_allowed(port: u16, starttls: bool) -> bool {
    (port == 993 && !starttls) || (port == 143 && starttls)
}

/// Checks the SMTP port/TLS pairing for a Google OAuth account.
#[must_use]
pub fn google_oauth_smtp_transport_allowed(port: u16, security: &str) -> bool {
    let security = security.trim().to_ascii_lowercase();
    (port == 465 && security == "ssl") || (port == 587 && security == "starttls")
}

/// Server-owned OAuth fields a client may not override (`_SERVER_OWNED_OAUTH_FIELDS`).
pub const SERVER_OWNED_OAUTH_FIELDS: [&str; 4] = [
    "oauth_provider",
    "oauth_access_token",
    "oauth_refresh_token",
    "oauth_token_expiry",
];

/// Strips client-supplied overrides of server-owned credential fields.
#[must_use]
pub fn strip_client_oauth_overrides(entries: &[(String, String)]) -> Vec<(String, String)> {
    entries
        .iter()
        .filter(|(name, _)| !SERVER_OWNED_OAUTH_FIELDS.contains(&name.as_str()))
        .cloned()
        .collect()
}

/// `email_received` baseline semantics (I6): only INBOX fires, and only for
/// message keys not already in the seen set. The first observation records a
/// baseline and fires NO event; later new keys fire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedDecision {
    /// Keys to record as newly seen.
    pub new_keys: Vec<String>,
    /// True when events should fire for these keys.
    pub fire: bool,
}

/// Decides which message keys to baseline and whether to fire `email_received`.
///
/// Only INBOX with a named owner participates. A first observation with an
/// empty seen set is a baseline (no event); later new keys fire.
#[must_use]
pub fn email_received_decision(
    folder: &str,
    owner: &str,
    keys: &[String],
    already_seen: &std::collections::BTreeSet<String>,
) -> ReceivedDecision {
    if owner.is_empty() || !folder.eq_ignore_ascii_case("INBOX") || keys.is_empty() {
        return ReceivedDecision {
            new_keys: Vec::new(),
            fire: false,
        };
    }
    let mut unique = std::collections::BTreeSet::new();
    let fresh: Vec<String> = keys
        .iter()
        .filter(|key| !key.trim().is_empty())
        .filter(|key| unique.insert((*key).clone()))
        .filter(|key| !already_seen.contains(*key))
        .cloned()
        .collect();
    // Python's first call has an empty seen table: it baselines all current
    // mail without firing. A later call with genuinely new keys fires.
    let fire = !already_seen.is_empty() && !fresh.is_empty();
    ReceivedDecision {
        new_keys: fresh,
        fire,
    }
}

/// One rung of the event-extraction retry ladder (`builtin_actions.py:1518`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtractionAttempt {
    /// Human-readable label used in the result message.
    pub label: &'static str,
    /// Days of mail looked back.
    pub days_back: u8,
    /// Maximum messages processed.
    pub max_emails: u8,
    /// Per-attempt timeout in seconds.
    pub timeout_secs: u16,
}

/// The Python ladder in exact order: 3d/3/240, 3d/2/150, 1d/1/90.
pub const EXTRACTION_ATTEMPTS: [ExtractionAttempt; 3] = [
    ExtractionAttempt {
        label: "3d window, 3 emails",
        days_back: 3,
        max_emails: 3,
        timeout_secs: 240,
    },
    ExtractionAttempt {
        label: "3d window, 2 emails",
        days_back: 3,
        max_emails: 2,
        timeout_secs: 150,
    },
    ExtractionAttempt {
        label: "1d window, 1 email",
        days_back: 1,
        max_emails: 1,
        timeout_secs: 90,
    },
];

/// Outcome of one rung. A config error stops the ladder with failure; work
/// found succeeds; no work is a `Noop`; a timeout proceeds to the next rung.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RungOutcome {
    /// A provider configuration error aborts the ladder with failure.
    ConfigError,
    /// Usable work was found and the action succeeds.
    WorkFound,
    /// Nothing to do; the scheduler records a skipped run.
    Noop,
    /// The rung timed out; proceed to the smaller batch.
    TimedOut,
}

/// Decides the final outcome of the whole ladder.
#[must_use]
pub fn extraction_ladder_outcome(outcomes: &[RungOutcome]) -> RungOutcome {
    // Python short-circuits: TaskNoop is a BaseException that aborts the loop,
    // so a later rung NEVER runs after an earlier Noop. The old global
    // aggregation could report WorkFound after a Noop, contradicting it.
    for outcome in outcomes {
        match outcome {
            RungOutcome::ConfigError | RungOutcome::WorkFound | RungOutcome::Noop => {
                return *outcome;
            }
            RungOutcome::TimedOut => {}
        }
    }
    RungOutcome::Noop
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn google_principal_maps_to_events_only_for_known_hosts() {
        let newer = "https://apidata.googleusercontent.com/caldav/v2/123/user";
        assert_eq!(
            google_events_url(newer),
            Some("https://apidata.googleusercontent.com/caldav/v2/123/events".to_owned())
        );
        let legacy = "https://www.google.com/calendar/dav/me@gmail.com/user/";
        assert_eq!(
            google_events_url(legacy),
            Some("https://www.google.com/calendar/dav/me@gmail.com/events".to_owned())
        );
        assert_eq!(google_events_url("https://dav.example.com/user"), None);
        assert_eq!(
            google_events_url("https://apidata.googleusercontent.com/caldav/v2/123/events"),
            None
        );
    }

    #[test]
    fn sync_directions_are_total_and_both_is_push_then_pull() {
        assert_eq!(sync_direction(None), SyncDirection::Pull);
        assert_eq!(sync_direction(Some(" BOTH ")), SyncDirection::Both);
        assert_eq!(sync_direction(Some("push")), SyncDirection::Push);
        assert_eq!(sync_direction(Some("sideways")), SyncDirection::Unsupported);
    }

    #[test]
    fn oauth_transport_pinning_is_exact() {
        assert!(google_oauth_imap_transport_allowed(993, false));
        assert!(google_oauth_imap_transport_allowed(143, true));
        assert!(!google_oauth_imap_transport_allowed(993, true));
        assert!(google_oauth_smtp_transport_allowed(465, "ssl"));
        assert!(google_oauth_smtp_transport_allowed(587, "STARTTLS"));
        assert!(!google_oauth_smtp_transport_allowed(465, "starttls"));
    }

    #[test]
    fn client_cannot_override_server_owned_oauth_fields() {
        let input = vec![
            ("host".to_owned(), "imap.gmail.com".to_owned()),
            ("oauth_access_token".to_owned(), "stolen".to_owned()),
            ("oauth_provider".to_owned(), "evil".to_owned()),
        ];
        let out = strip_client_oauth_overrides(&input);
        assert_eq!(out, vec![("host".to_owned(), "imap.gmail.com".to_owned())]);
    }

    #[test]
    fn email_received_baselines_first_then_fires_only_new_keys() {
        let seen = std::collections::BTreeSet::new();
        let first = email_received_decision("INBOX", "alice", &["m1".to_owned()], &seen);
        assert_eq!(first.new_keys, ["m1"]);
        assert!(!first.fire, "the first observation is a baseline");
        let seen: std::collections::BTreeSet<String> = ["m1".to_owned()].into();
        let second =
            email_received_decision("INBOX", "alice", &["m1".to_owned(), "m2".to_owned()], &seen);
        assert_eq!(second.new_keys, ["m2"]);
        assert!(second.fire);
        assert!(!email_received_decision("Sent", "alice", &["m3".to_owned()], &seen).fire);
    }

    #[test]
    fn extraction_ladder_matches_python_rungs_and_precedence() {
        assert_eq!(EXTRACTION_ATTEMPTS.len(), 3);
        assert_eq!(EXTRACTION_ATTEMPTS[0].days_back, 3);
        assert_eq!(EXTRACTION_ATTEMPTS[2].timeout_secs, 90);
        assert_eq!(
            extraction_ladder_outcome(&[RungOutcome::TimedOut, RungOutcome::WorkFound]),
            RungOutcome::WorkFound
        );
        assert_eq!(
            extraction_ladder_outcome(&[RungOutcome::Noop, RungOutcome::WorkFound]),
            RungOutcome::Noop,
            "TaskNoop aborts the loop; later rungs never run"
        );
        assert_eq!(
            extraction_ladder_outcome(&[RungOutcome::WorkFound, RungOutcome::ConfigError]),
            RungOutcome::WorkFound,
            "work found returns before any later rung"
        );
        assert_eq!(
            extraction_ladder_outcome(&[RungOutcome::Noop, RungOutcome::Noop, RungOutcome::Noop]),
            RungOutcome::Noop
        );
        assert_eq!(
            extraction_ladder_outcome(&[RungOutcome::TimedOut, RungOutcome::ConfigError]),
            RungOutcome::ConfigError
        );
        assert_eq!(extraction_ladder_outcome(&[]), RungOutcome::Noop);
    }
}
