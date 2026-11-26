//! Pure decisions for the email lifecycle: schema, IMAP, SMTP, drafts, compose,
//! indexing, OAuth, urgency checkpointing, pollers and the agent tool registry.
//!
//! Nothing in this module opens a socket, reads a clock, reads a database or
//! writes a file. Callers pass observed values in and apply the returned
//! decision. That keeps every security-sensitive choice deterministic and
//! testable with injected headers, folders, identifiers and timestamps.
//!
//! # T1600 — where email data lives
//!
//! `data/scheduled_emails.db` is a raw-SQLite sidecar in the Python app
//! (`routes/email_helpers.py:697-995`, `routes/email_pollers.py:206-225`). The
//! decision recorded here is [`EMAIL_DATABASE_LAYOUT`] =
//! [`EmailDatabaseLayout::FoldIntoAppDb`]: all email tables move into the
//! single `app.db`. The reason is recorded in [`EMAIL_DATABASE_DECISION_REASON`]
//! and follows the recommendation in `DATA_MIGRATION.md` §4.1 — one file means
//! one backup, one migration chain and a single transaction domain for the
//! urgency checkpoint (T1618) and the scheduled-send claim (T1619). Email
//! churn is isolated by table prefix, not by a second database whose schema
//! has no tests and whose credentials/backups drift from the ORM's.
//!
//! # T1601 — the fifteen email tables
//!
//! [`EMAIL_TABLES`] is the exact, closed set: the fourteen sidecar tables
//! (the thirteen present in the live `scheduled_emails.db` plus
//! `email_away_replies`, created lazily by the poller) and `email_accounts`
//! from `app.db` (`core/database.py:397`). `email_account_owner_locks` is a
//! locking primitive owned by T1604, exposed as [`EMAIL_OWNER_LOCK_TABLE`] but
//! deliberately not one of the fifteen schemata. The third path
//! `data/email_cache.db` is declared in `src/constants.py:39` but never created
//! and is not part of the set.
//!
//! # T1619 — there is no IMAP IDLE to port
//!
//! `routes/email_pollers.py` runs a single 30-second scheduled-send queue and
//! a legacy auto-summarize pass on 60/1800-second ticks. It never opens an
//! IMAP IDLE connection, probes capabilities or renews an idle stream, so
//! [`poller_mode`] returns the queue tick unconditionally (T4480). An IDLE
//! branch here would be a divergence from the source, not a parity port.
//!
//! The behaviours pinned below are ported from `routes/email_routes.py`,
//! `routes/email_helpers.py`, `routes/email_pollers.py`,
//! `mcp_servers/email_server.py` and `src/tool_security.py`.

#![deny(missing_docs)]

use {
    crate::email_security::{make_oauth_state, verify_oauth_state},
    std::{
        collections::BTreeSet,
        fmt::{Display, Formatter},
    },
};

// ─── T1600 — database layout ───────────────────────────────────────────────

/// Where the email tables are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailDatabaseLayout {
    /// Historical Python layout: a separate raw-SQLite sidecar file.
    SeparateSidecar,
    /// Chosen layout: the email tables live in the primary `app.db`.
    FoldIntoAppDb,
}

/// The recorded Phase-15 decision.
pub const EMAIL_DATABASE_LAYOUT: EmailDatabaseLayout = EmailDatabaseLayout::FoldIntoAppDb;

/// Why the sidecar is folded in rather than kept separate.
pub const EMAIL_DATABASE_DECISION_REASON: &str = "one backup, one migration chain and one transaction domain for email checkpoints and scheduled sends; the sidecar's untested schema is captured in EMAIL_TABLES before it is touched";

/// Path of the historical sidecar, kept only as migration input.
pub const LEGACY_EMAIL_DB_PATH: &str = "data/scheduled_emails.db";

/// The declared-but-never-created cache path. Do not create it.
pub const UNUSED_EMAIL_CACHE_DB_PATH: &str = "data/email_cache.db";

/// The owner-lock table, owned by T1604 and not part of the fifteen schemata.
pub const EMAIL_OWNER_LOCK_TABLE: &str = "email_account_owner_locks";

// ─── T1601 — schema name set ───────────────────────────────────────────────

/// The exact set of fifteen email table names, in lexical order.
pub const EMAIL_TABLES: [&str; 15] = [
    "email_accounts",
    "email_ai_replies",
    "email_attachment_metadata_cache",
    "email_away_replies",
    "email_body_preview_cache",
    "email_boundaries",
    "email_calendar_extractions",
    "email_event_seen",
    "email_message_index",
    "email_summaries",
    "email_tags",
    "email_translations",
    "email_urgency_alerts",
    "scheduled_emails",
    "sender_signatures",
];

/// Difference between the observed table set and [`EMAIL_TABLES`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaMismatch {
    /// Expected names that were not observed, in lexical order.
    pub missing: Vec<&'static str>,
    /// Observed names that are not expected (duplicates included), sorted.
    pub unexpected: Vec<String>,
}

impl Display for SchemaMismatch {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "email schema mismatch: missing={:?}, unexpected={:?}",
            self.missing, self.unexpected
        )
    }
}

impl std::error::Error for SchemaMismatch {}

/// Validate an observed table-name set against the exact fifteen names.
///
/// The comparison is set-based but duplicates are reported as unexpected, so
/// a doubled table cannot silently stand in for a missing one.
///
/// # Errors
///
/// Returns [`SchemaMismatch`] when a name is missing, unknown or duplicated.
pub fn validate_email_tables(observed: &[&str]) -> Result<(), SchemaMismatch> {
    let expected: BTreeSet<&'static str> = EMAIL_TABLES.into_iter().collect();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut unexpected = Vec::new();
    for name in observed {
        if !expected.contains(name) || !seen.insert((*name).to_owned()) {
            unexpected.push((*name).to_owned());
        }
    }
    let missing = EMAIL_TABLES
        .into_iter()
        .filter(|name| !seen.contains(*name))
        .collect::<Vec<&'static str>>();
    if missing.is_empty() && unexpected.is_empty() {
        Ok(())
    } else {
        Err(SchemaMismatch {
            missing,
            unexpected,
        })
    }
}

/// True when a name belongs to the exact email schema set.
#[must_use]
pub fn is_email_table(name: &str) -> bool {
    EMAIL_TABLES.contains(&name)
}

// ─── Helpers shared by several decisions ───────────────────────────────────

/// `NULL` and `""` are one legacy owner scope in SQL (`COALESCE(owner, '')`).
fn normalized_owner(owner: Option<&str>) -> &str {
    owner.unwrap_or_default()
}

/// Split quoted search phrases from bare terms, as `_email_search_terms` does.
fn search_terms(query: &str) -> Vec<String> {
    let chars: Vec<char> = query.trim().chars().collect();
    let mut parts = Vec::new();
    let mut consumed = vec![false; chars.len()];
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '"' {
            let mut end = i + 1;
            while end < chars.len() && chars[end] != '"' {
                end += 1;
            }
            if end < chars.len() {
                let phrase: String = chars[i + 1..end].iter().collect();
                let phrase = phrase.trim();
                if !phrase.is_empty() && phrase.chars().count() <= 120 {
                    parts.push(phrase.to_owned());
                }
                for flag in consumed.iter_mut().take(end + 1).skip(i) {
                    *flag = true;
                }
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }

    let remainder: String = chars
        .iter()
        .enumerate()
        .filter(|(index, _)| !consumed[*index])
        .map(|(_, ch)| *ch)
        .collect();
    parts.extend(
        remainder
            .split(|ch: char| ch.is_whitespace() || ch == ',' || ch == ';')
            .filter_map(|part| {
                let part = part.trim().trim_matches('"').trim();
                (part.chars().count() >= 2).then(|| part.to_owned())
            }),
    );

    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for part in parts {
        if seen.insert(part.to_lowercase()) {
            out.push(part);
        }
        if out.len() == 6 {
            break;
        }
    }
    out
}

/// Quote a term for an IMAP SEARCH command (`_imap_search_quote`).
fn imap_quote(term: &str) -> String {
    format!("\"{}\"", term.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Left-associative `OR (...) (...)` construction from `_imap_or_many`.
fn imap_or_many(terms: &[String]) -> String {
    let Some((first, rest)) = terms.split_first() else {
        return "ALL".to_owned();
    };
    rest.iter()
        .fold(first.clone(), |expr, term| format!("OR ({expr}) ({term})"))
}

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

/// Percent-encode a value with urllib's default safe set (unreserved only).
fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX_UPPER[(byte >> 4) as usize] as char);
            out.push(HEX_UPPER[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// Normalize a `To`/`Cc`/`Bcc` field the way `_normalize_addr_field` does.
fn normalize_addr_field(field: &str) -> String {
    field
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<&str>>()
        .join(", ")
}

/// Extract bare envelope addresses, respecting quoted display names.
fn envelope_addresses(fields: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for field in fields {
        let mut token = String::new();
        let mut quoted = false;
        let mut angled = false;
        let mut escaped = false;
        let flush = |token: &mut String, out: &mut Vec<String>| {
            let value = token.trim().trim_matches('"').trim();
            if !value.is_empty() {
                out.push(value.to_owned());
            }
            token.clear();
        };
        for ch in field.chars() {
            if escaped {
                token.push(ch);
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '"' => {
                    quoted = !quoted;
                    token.push(ch);
                }
                '<' if !quoted => {
                    token.clear();
                    angled = true;
                }
                '>' if angled => {
                    flush(&mut token, &mut out);
                    angled = false;
                }
                ',' if !quoted && !angled => flush(&mut token, &mut out),
                _ => token.push(ch),
            }
        }
        flush(&mut token, &mut out);
    }
    out
}

// ─── T1605 — IMAP listing and search ───────────────────────────────────────

/// Search scope: one folder, or the whole mailbox as the UI's `scope=all`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchScope {
    /// Search every folder available to the account.
    All,
    /// Search only the requested folder.
    Folder,
}

/// Why an IMAP search was refused before touching a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchRefusal {
    /// Python requires at least two characters after trimming.
    QueryTooShort,
    /// A CR or LF would terminate the IMAP command early.
    InvalidQuery,
}

/// One folder returned by IMAP `LIST`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImapFolder {
    /// Server-provided folder name, used verbatim when selected.
    pub name: String,
    /// Server-provided flags, lower-cased by [`ImapFolder::is_all_mail`].
    pub flags: String,
}

impl ImapFolder {
    /// True for a folder marked `\\All` or named "All Mail" (Gmail-class).
    #[must_use]
    pub fn is_all_mail(&self) -> bool {
        self.flags.to_lowercase().contains("\\all") || self.name.to_lowercase().contains("all mail")
    }
}

/// Parse one `* LIST (flags) "delimiter" name` response line.
#[must_use]
pub fn folder_from_list_line(line: &str) -> Option<ImapFolder> {
    let line = line.trim();
    let rest = line.strip_prefix("* ").unwrap_or(line);
    let rest = rest
        .strip_prefix("LIST ")
        .or_else(|| rest.strip_prefix("list "))?;
    let start = rest.find('(')?;
    let tail = &rest[start + 1..];
    let end = tail.find(')')?;
    let flags = &tail[..end];
    let mut after = tail[end + 1..].trim();
    if let Some(stripped) = after.strip_prefix('"') {
        let close = stripped.find('"')?;
        after = stripped[close + 1..].trim();
    } else if let Some(stripped) = after.strip_prefix("NIL") {
        after = stripped.trim();
    }
    let name = if let Some(stripped) = after.strip_prefix('"') {
        let close = stripped.find('"')?;
        &stripped[..close]
    } else {
        after.split_whitespace().next()?
    };
    if name.is_empty() {
        return None;
    }
    Some(ImapFolder {
        name: name.to_owned(),
        flags: flags.to_owned(),
    })
}

/// The exact folder an IMAP search should select, plus its SEARCH criteria.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPlan {
    /// Folder to `SELECT` — the All Mail folder when the swap applies.
    pub effective_folder: String,
    /// IMAP SEARCH criteria built from the query terms.
    pub criteria: String,
}

/// Decide the search folder and criteria without contacting IMAP.
///
/// The INBOX→All Mail swap happens only for `SearchScope::All`, only when the
/// requested folder is exactly `INBOX` (case-insensitive), and only when a
/// listed folder is flagged `\\All` or named "All Mail". The first such folder
/// in LIST order wins and its exact server name is used, matching
/// `routes/email_routes.py:2808-2823`.
///
/// # Errors
///
/// Returns [`SearchRefusal`] for a query shorter than two characters or one
/// containing CR/LF, before any folder selection or IMAP command.
pub fn search_plan(
    query: &str,
    folder: &str,
    scope: SearchScope,
    folders: &[ImapFolder],
) -> Result<SearchPlan, SearchRefusal> {
    let query = query.trim();
    if query.chars().count() < 2 {
        return Err(SearchRefusal::QueryTooShort);
    }
    if query.bytes().any(|byte| byte == b'\r' || byte == b'\n') {
        return Err(SearchRefusal::InvalidQuery);
    }
    let terms = search_terms(query);
    let criteria = if terms.is_empty() {
        "ALL".to_owned()
    } else {
        let mut expression = String::new();
        for term in &terms {
            let quoted = imap_quote(term);
            let alternatives = [
                format!("FROM {quoted}"),
                format!("TO {quoted}"),
                format!("CC {quoted}"),
                format!("SUBJECT {quoted}"),
                format!("TEXT {quoted}"),
            ];
            let part = format!("({})", imap_or_many(&alternatives));
            if expression.is_empty() {
                expression = part;
            } else {
                expression.push(' ');
                expression.push_str(&part);
            }
        }
        format!("({expression})")
    };

    let effective_folder = if scope == SearchScope::All && folder.eq_ignore_ascii_case("INBOX") {
        folders
            .iter()
            .find(|entry| entry.is_all_mail())
            .map_or_else(|| folder.to_owned(), |entry| entry.name.clone())
    } else {
        folder.to_owned()
    };
    Ok(SearchPlan {
        effective_folder,
        criteria,
    })
}

/// Folder-list filters used by the IMAP list route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListFilter<'a> {
    /// No flag constraint.
    All,
    /// `UNSEEN`.
    Unread,
    /// `FLAGGED` (the star toggle).
    Favorites,
    /// `UNSEEN UNANSWERED`.
    Unanswered,
    /// `UNANSWERED`, including read messages.
    Undone,
    /// The Odysseus reminder header or subject fallback.
    Reminders,
    /// Unanswered, delivered since a caller-supplied `DD-Mon-YYYY` date.
    Pending30d,
    /// Unanswered, delivered before a caller-supplied `DD-Mon-YYYY` date.
    Stale30d,
    /// Local `email_tags` membership; IMAP criteria cannot express it.
    Tag(&'a str),
}

/// Build the IMAP SEARCH criteria for a list filter (`_list_emails_sync`).
#[must_use]
pub fn list_criteria(
    filter: &ListFilter<'_>,
    from_addr: Option<&str>,
    date: &str,
) -> Option<String> {
    if matches!(filter, ListFilter::Tag(_)) {
        return None;
    }
    let from_criteria = from_addr.filter(|from| !from.is_empty()).map(|from| {
        format!(
            "FROM \"{}\"",
            from.replace('\\', "\\\\").replace('"', "\\\"")
        )
    });
    let mut pieces: Vec<String> = match filter {
        ListFilter::All | ListFilter::Tag(_) => Vec::new(),
        ListFilter::Unread => vec!["UNSEEN".to_owned()],
        ListFilter::Favorites => vec!["FLAGGED".to_owned()],
        ListFilter::Unanswered => vec!["UNSEEN UNANSWERED".to_owned()],
        ListFilter::Undone => vec!["UNANSWERED".to_owned()],
        ListFilter::Reminders => vec![
            "(OR HEADER X-Odysseus-Kind \"reminder\" SUBJECT \"Reminder (Odysseus):\")".to_owned(),
        ],
        ListFilter::Pending30d => vec![format!("UNANSWERED SINCE \"{date}\"")],
        ListFilter::Stale30d => vec![format!("UNANSWERED BEFORE \"{date}\"")],
    };
    pieces.extend(from_criteria);
    if pieces.is_empty() {
        Some("ALL".to_owned())
    } else {
        Some(format!("({})", pieces.join(" ")))
    }
}

// ─── T1607 — message mutations ─────────────────────────────────────────────

/// On/off state chosen by an enum instead of a boolean flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toggle {
    /// Enable the flag.
    On,
    /// Clear the flag.
    Off,
}

/// IMAP flags the mutation layer can set or clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlagName {
    /// `\Seen` — read state.
    Seen,
    /// `\Flagged` — favourite/star.
    Flagged,
    /// `\Answered` — reply state.
    Answered,
    /// `\Deleted` — deletion marker.
    Deleted,
}

impl FlagName {
    /// The wire spelling of the flag.
    #[must_use]
    pub const fn imap(self) -> &'static str {
        match self {
            Self::Seen => "\\Seen",
            Self::Flagged => "\\Flagged",
            Self::Answered => "\\Answered",
            Self::Deleted => "\\Deleted",
        }
    }
}

/// Whether a flag is added or removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlagChange {
    /// `+FLAGS`.
    Add,
    /// `-FLAGS`.
    Remove,
}

impl FlagChange {
    /// The IMAP STORE operator.
    #[must_use]
    pub const fn operator(self) -> &'static str {
        match self {
            Self::Add => "+FLAGS",
            Self::Remove => "-FLAGS",
        }
    }
}

/// Provider-neutral destination role, resolved against the server's folders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderRole {
    /// The archive folder (`\Archive` or `\All`).
    Archive,
    /// The trash folder (`\Trash`).
    Trash,
    /// The junk/spam folder (`\Junk`).
    Junk,
}

impl FolderRole {
    /// The canonical name used when no server folder is a better match.
    #[must_use]
    pub const fn canonical(self) -> &'static str {
        match self {
            Self::Archive => "Archive",
            Self::Trash => "Trash",
            Self::Junk => "Spam",
        }
    }

    /// Candidate names tried in order by `_resolve_mail_folder`.
    #[must_use]
    pub const fn candidates(self) -> &'static [&'static str] {
        match self {
            Self::Archive => &[
                "Archive",
                "Archives",
                "[Gmail]/All Mail",
                "[Google Mail]/All Mail",
                "All Mail",
            ],
            Self::Trash => &[
                "Trash",
                "[Gmail]/Trash",
                "[Google Mail]/Trash",
                "Bin",
                "[Gmail]/Bin",
                "Deleted Messages",
                "Deleted Items",
            ],
            Self::Junk => &["Junk", "Spam", "[Gmail]/Spam", "[Google Mail]/Spam"],
        }
    }
}

/// Infer a folder role from its name, as `_folder_role_from_name` does.
#[must_use]
pub fn folder_role_from_name(name: &str) -> Option<FolderRole> {
    let lower = name.to_lowercase();
    if lower.contains("trash") || lower.contains("bin") || lower.contains("deleted") {
        Some(FolderRole::Trash)
    } else if lower.contains("spam") || lower.contains("junk") {
        Some(FolderRole::Junk)
    } else if lower.contains("archive") || lower.contains("all mail") {
        Some(FolderRole::Archive)
    } else {
        None
    }
}

/// How a deletion is performed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteMode {
    /// Move to Trash (the default).
    ToTrash,
    /// Set `\Deleted` and expunge.
    Permanent,
}

/// The seven mutation families exposed by the email routes and MCP tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmailMutation {
    /// Set `\Seen`.
    MarkRead,
    /// Clear `\Seen`.
    MarkUnread,
    /// Set or clear `\Flagged`.
    Flag(Toggle),
    /// Move to the archive folder.
    Archive,
    /// Move to a caller-named folder.
    Move(String),
    /// Trash or permanently delete.
    Delete(DeleteMode),
    /// Set `\Answered`.
    MarkAnswered,
    /// Clear `\Answered`.
    ClearAnswered,
    /// Move to Spam and record the local spam verdict.
    Spam,
}

/// One IMAP command in a mutation plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImapOperation {
    /// `UID STORE` a flag.
    Store {
        /// Flag to change.
        flag: FlagName,
        /// Add or remove it.
        change: FlagChange,
        /// Whether the caller must expunge after the store.
        expunge: bool,
    },
    /// `UID MOVE`, falling back to COPY + `\Deleted` + EXPUNGE.
    Move {
        /// Exact destination folder name.
        destination: String,
        /// Provider role used to resolve that name.
        role: Option<FolderRole>,
    },
    /// `EXPUNGE` the selected folder.
    Expunge,
}

/// The matching local `email_message_index` / `email_tags` effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexEffect {
    /// Add or remove a flag in the cached `flags` column.
    Flag {
        /// Flag to change.
        flag: FlagName,
        /// Whether it is present after the mutation.
        present: Toggle,
    },
    /// Remove the cached row after a move or deletion.
    Delete,
    /// Set the cached spam verdict.
    SpamVerdict {
        /// Spam state to store.
        state: SpamState,
    },
}

/// Stored spam classification state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpamState {
    /// Classified as spam.
    Spam,
    /// User-overridden as not spam.
    NotSpam,
}

/// The pure plan a caller executes against IMAP and the local index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationPlan {
    /// IMAP operations in execution order.
    pub operations: Vec<ImapOperation>,
    /// Local cache update to apply after IMAP succeeds.
    pub index: IndexEffect,
}

/// Decide the IMAP operations and cache effect for an email mutation.
#[must_use]
pub fn mutation_plan(mutation: &EmailMutation) -> MutationPlan {
    let store = |flag: FlagName, change: FlagChange, expunge: bool| ImapOperation::Store {
        flag,
        change,
        expunge,
    };
    let flag_plan = |flag: FlagName, toggle: Toggle| MutationPlan {
        operations: vec![store(
            flag,
            match toggle {
                Toggle::On => FlagChange::Add,
                Toggle::Off => FlagChange::Remove,
            },
            false,
        )],
        index: IndexEffect::Flag {
            flag,
            present: toggle,
        },
    };
    let move_plan =
        |destination: &str, role: Option<FolderRole>, index: IndexEffect| MutationPlan {
            operations: vec![ImapOperation::Move {
                destination: destination.to_owned(),
                role,
            }],
            index,
        };
    match mutation {
        EmailMutation::MarkRead => flag_plan(FlagName::Seen, Toggle::On),
        EmailMutation::MarkUnread => flag_plan(FlagName::Seen, Toggle::Off),
        EmailMutation::Flag(toggle) => flag_plan(FlagName::Flagged, *toggle),
        EmailMutation::MarkAnswered => flag_plan(FlagName::Answered, Toggle::On),
        EmailMutation::ClearAnswered => flag_plan(FlagName::Answered, Toggle::Off),
        EmailMutation::Archive => move_plan(
            FolderRole::Archive.canonical(),
            Some(FolderRole::Archive),
            IndexEffect::Delete,
        ),
        EmailMutation::Move(destination) => move_plan(
            destination,
            folder_role_from_name(destination),
            IndexEffect::Delete,
        ),
        EmailMutation::Delete(DeleteMode::ToTrash) => move_plan(
            FolderRole::Trash.canonical(),
            Some(FolderRole::Trash),
            IndexEffect::Delete,
        ),
        EmailMutation::Delete(DeleteMode::Permanent) => MutationPlan {
            operations: vec![
                store(FlagName::Deleted, FlagChange::Add, false),
                ImapOperation::Expunge,
            ],
            index: IndexEffect::Delete,
        },
        EmailMutation::Spam => MutationPlan {
            operations: vec![ImapOperation::Move {
                destination: FolderRole::Junk.canonical().to_owned(),
                role: Some(FolderRole::Junk),
            }],
            index: IndexEffect::SpamVerdict {
                state: SpamState::Spam,
            },
        },
    }
}

// ─── T1609 — SMTP message shape ────────────────────────────────────────────

/// MIME layout chosen by the presence of attachments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MimeLayout {
    /// A single `multipart/alternative` with plain and HTML parts.
    Alternative,
    /// `multipart/mixed` wrapping an `alternative` body and attachments.
    Mixed,
}

/// The two body parts always attached to a composed message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyPartKind {
    /// `text/plain; charset=utf-8`.
    Plain,
    /// `text/html; charset=utf-8`.
    Html,
}

/// Inputs to the message-shape decision, all supplied by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComposeMessage<'a> {
    /// Resolved `From` address.
    pub from: &'a str,
    /// `To` header text.
    pub to: &'a str,
    /// Optional `Cc` header text.
    pub cc: Option<&'a str>,
    /// Envelope-only `Bcc`; never emitted as a header.
    pub bcc: Option<&'a str>,
    /// Subject text.
    pub subject: &'a str,
    /// Plain body (markdown in the composer).
    pub plain_body: &'a str,
    /// Optional sanitized HTML body.
    pub html_body: Option<&'a str>,
    /// Thread parent, emitted as `In-Reply-To` when non-empty.
    pub in_reply_to: Option<&'a str>,
    /// Reference chain, emitted as `References` when non-empty.
    pub references: Option<&'a str>,
    /// Number of staged attachments.
    pub attachment_count: usize,
    /// Caller-supplied `Date` value (no clock is read here).
    pub date: &'a str,
    /// Caller-supplied `Message-ID` (no RNG is read here).
    pub message_id: &'a str,
}

/// The message headers and MIME structure handed to `lettre`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageShape {
    /// Outer MIME type.
    pub layout: MimeLayout,
    /// Headers in emission order.
    pub headers: Vec<(String, String)>,
    /// Body parts; the HTML part falls back to the plain body when absent.
    pub parts: Vec<(BodyPartKind, String)>,
    /// Bare SMTP envelope recipients from To, Cc and Bcc.
    pub envelope_recipients: Vec<String>,
}

/// Decide the MIME shape, headers and envelope of an outbound message.
#[must_use]
pub fn message_shape(message: &ComposeMessage<'_>) -> MessageShape {
    let mut headers = vec![
        ("From".to_owned(), message.from.to_owned()),
        ("To".to_owned(), normalize_addr_field(message.to)),
        ("Subject".to_owned(), message.subject.to_owned()),
        ("Date".to_owned(), message.date.to_owned()),
        ("Message-ID".to_owned(), message.message_id.to_owned()),
    ];
    if let Some(cc) = message.cc
        && !normalize_addr_field(cc).is_empty()
    {
        headers.insert(2, ("Cc".to_owned(), normalize_addr_field(cc)));
    }
    if let Some(reply) = message.in_reply_to
        && !reply.is_empty()
    {
        headers.push(("In-Reply-To".to_owned(), reply.to_owned()));
    }
    if let Some(references) = message.references
        && !references.is_empty()
    {
        headers.push(("References".to_owned(), references.to_owned()));
    }
    let html = message
        .html_body
        .filter(|body| !body.is_empty())
        .unwrap_or(message.plain_body)
        .to_owned();
    MessageShape {
        layout: if message.attachment_count > 0 {
            MimeLayout::Mixed
        } else {
            MimeLayout::Alternative
        },
        headers,
        parts: vec![
            (BodyPartKind::Plain, message.plain_body.to_owned()),
            (BodyPartKind::Html, html),
        ],
        envelope_recipients: envelope_addresses(&[
            &normalize_addr_field(message.to),
            message
                .cc
                .map(normalize_addr_field)
                .unwrap_or_default()
                .as_str(),
            message
                .bcc
                .map(normalize_addr_field)
                .unwrap_or_default()
                .as_str(),
        ]),
    }
}

/// Threading values for a reply to an existing message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyHeaders {
    /// Subject with a single `Re: ` prefix.
    pub subject: String,
    /// Message-ID of the message being answered.
    pub in_reply_to: String,
    /// Prior References chain followed by the answered Message-ID.
    pub references: String,
}

/// Decide the reply subject and threading headers (`reply_to_email`).
#[must_use]
pub fn reply_headers(original_subject: &str, message_id: &str, references: &str) -> ReplyHeaders {
    let subject = if original_subject.to_lowercase().starts_with("re:") {
        original_subject.to_owned()
    } else {
        format!("Re: {original_subject}")
    };
    let message_id = message_id.trim();
    let references = if references.trim().is_empty() {
        message_id.to_owned()
    } else {
        format!("{} {}", references.trim(), message_id)
            .trim()
            .to_owned()
    };
    ReplyHeaders {
        subject,
        in_reply_to: message_id.to_owned(),
        references,
    }
}

// ─── Scheduling and drafts (T1610, T1611) ─────────────────────────────────

/// Status stored in `scheduled_emails.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduledStatus {
    /// Waiting for the poller.
    Pending,
    /// Delivery failed and may be retried.
    Failed,
    /// Agent-composed draft awaiting explicit approval.
    AgentDraft,
    /// Cancelled by the user.
    Cancelled,
    /// Delivered successfully.
    Sent,
}

impl ScheduledStatus {
    /// The exact stored status text.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Failed => "failed",
            Self::AgentDraft => "agent_draft",
            Self::Cancelled => "cancelled",
            Self::Sent => "sent",
        }
    }
}

/// `send_at` used for staged agent drafts: never selected by the poller.
pub const AGENT_DRAFT_SEND_AT: &str = "9999-12-31T00:00:00";

/// Why a schedule was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleRefusal {
    /// The route requires an explicit `send_at`.
    MissingSendAt,
    /// Not an ISO-8601 timestamp the route can compare.
    InvalidIso8601,
    /// The timestamp is earlier than the injected current time.
    InThePast,
}

/// The normalized timestamp and status to persist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedulePlan {
    /// Naive UTC ISO text: offsets and `Z` are normalized before storage.
    pub send_at: String,
    /// Initial row status.
    pub status: ScheduledStatus,
}

/// A parsed instant in UTC microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Instant {
    /// Microseconds since the Unix epoch.
    micros: i64,
    /// Whether the input carried an explicit offset or `Z`.
    had_offset: bool,
}

const MICROS_PER_DAY: i64 = 86_400_000_000;

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let shifted = year - i64::from(month <= 2);
    let era = if shifted >= 0 {
        shifted / 400
    } else {
        (shifted - 399) / 400
    };
    let year_of_era = shifted - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted / 146_097
    } else {
        (shifted - 146_096) / 146_097
    };
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = shifted_month + if shifted_month < 10 { 3 } else { -9 };
    (year + i64::from(month <= 2), month, day)
}

fn digits(input: &str, start: usize, len: usize) -> Option<i64> {
    let slice = input.get(start..start + len)?;
    if !slice.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    slice.parse::<i64>().ok()
}

fn parse_instant(input: &str) -> Option<Instant> {
    let bytes = input.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = digits(input, 0, 4)?;
    let month = digits(input, 5, 2)?;
    let day = digits(input, 8, 2)?;
    let hour = digits(input, 11, 2)?;
    let minute = digits(input, 14, 2)?;
    let second = digits(input, 17, 2)?;
    if !(1..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let (normalized_year, normalized_month, _) = civil_from_days(days);
    if normalized_year != year || normalized_month != month {
        return None;
    }
    let mut cursor = 19;
    let mut micros = 0_i64;
    if bytes.get(cursor) == Some(&b'.') {
        cursor += 1;
        let start = cursor;
        while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
            cursor += 1;
        }
        if cursor == start {
            return None;
        }
        let fraction = &input[start..cursor];
        let taken = fraction.chars().take(6).collect::<String>();
        let mut value = taken.parse::<i64>().ok()?;
        for _ in taken.len()..6 {
            value *= 10;
        }
        micros = value;
    }
    let mut had_offset = false;
    let mut offset_minutes = 0_i64;
    match bytes.get(cursor).copied() {
        None => {}
        Some(b'Z') if cursor + 1 == bytes.len() => had_offset = true,
        Some(sign @ (b'+' | b'-')) => {
            had_offset = true;
            let rest = &input[cursor + 1..];
            let (hour_text, minute_text) = match rest.len() {
                2 => (rest, "00"),
                4 => (&rest[..2], &rest[2..]),
                5 if rest.as_bytes()[2] == b':' => (&rest[..2], &rest[3..]),
                _ => return None,
            };
            let offset_hour = hour_text.parse::<i64>().ok()?;
            let offset_minute = minute_text.parse::<i64>().ok()?;
            if offset_hour > 23
                || offset_minute > 59
                || !rest.bytes().all(|b| b.is_ascii_digit() || b == b':')
            {
                return None;
            }
            offset_minutes = offset_hour * 60 + offset_minute;
            if sign == b'-' {
                offset_minutes = -offset_minutes;
            }
        }
        _ => return None,
    }
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - offset_minutes * 60;
    let total = seconds.checked_mul(1_000_000)?.checked_add(micros)?;
    Some(Instant {
        micros: total,
        had_offset,
    })
}

fn format_instant(micros: i64) -> Option<String> {
    let days = micros.div_euclid(MICROS_PER_DAY);
    let remainder = micros.rem_euclid(MICROS_PER_DAY);
    let seconds = remainder / 1_000_000;
    let fraction = remainder % 1_000_000;
    let (year, month, day) = civil_from_days(days);
    if !(1..=9999).contains(&year) {
        return None;
    }
    let hour = seconds / 3600;
    let minute = (seconds % 3600) / 60;
    let second = seconds % 60;
    if fraction == 0 {
        Some(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}"
        ))
    } else {
        Some(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{fraction:06}"
        ))
    }
}

/// Validate and normalize a scheduled send time against an injected `now`.
///
/// Offset-bearing inputs are converted to naive UTC before storage because
/// the poller compares ISO strings lexicographically. Naive inputs are stored
/// unchanged, as in `routes/email_routes.py:4304-4327`.
///
/// # Errors
///
/// Returns [`ScheduleRefusal`] when `send_at` or `now_utc` is missing,
/// unparseable, or earlier than `now_utc`.
pub fn schedule_decision(
    send_at: Option<&str>,
    now_utc: &str,
) -> Result<SchedulePlan, ScheduleRefusal> {
    let Some(send_at) = send_at.filter(|value| !value.is_empty()) else {
        return Err(ScheduleRefusal::MissingSendAt);
    };
    let instant = parse_instant(send_at).ok_or(ScheduleRefusal::InvalidIso8601)?;
    let now = parse_instant(now_utc).ok_or(ScheduleRefusal::InvalidIso8601)?;
    if instant.micros < now.micros {
        return Err(ScheduleRefusal::InThePast);
    }
    let stored = if instant.had_offset {
        format_instant(instant.micros).ok_or(ScheduleRefusal::InvalidIso8601)?
    } else {
        send_at.to_owned()
    };
    Ok(SchedulePlan {
        send_at: stored,
        status: ScheduledStatus::Pending,
    })
}

/// What the user asked the agent-staged draft to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalAction {
    /// Send immediately by flipping the row to `pending` with `send_at = now`.
    Approve,
    /// Discard the staged draft.
    Reject,
}

/// Why an approval transition was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalRefusal {
    /// The id does not name a staged agent draft for this owner.
    NotFound,
    /// The draft was already approved or cancelled.
    AlreadyHandled,
}

/// The resulting status and `send_at` of an approved or rejected draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftTransition {
    /// New row status.
    pub status: ScheduledStatus,
    /// New `send_at` value.
    pub send_at: String,
}

/// Decide the one legal transition out of `agent_draft`.
///
/// Only [`ScheduledStatus::AgentDraft`] can be approved or rejected; an
/// already-pending row cannot be sent twice and an already-cancelled row cannot
/// be revived by a stale approval card.
///
/// # Errors
///
/// Returns [`ApprovalRefusal`] when the row is not owned by the approver or is
/// no longer in the `agent_draft` state.
pub fn draft_approval_decision(
    current: ScheduledStatus,
    owner_matches: bool,
    action: ApprovalAction,
    now_utc: &str,
) -> Result<DraftTransition, ApprovalRefusal> {
    if !owner_matches {
        return Err(ApprovalRefusal::NotFound);
    }
    match current {
        ScheduledStatus::AgentDraft => Ok(match action {
            ApprovalAction::Approve => DraftTransition {
                status: ScheduledStatus::Pending,
                send_at: now_utc.to_owned(),
            },
            ApprovalAction::Reject => DraftTransition {
                status: ScheduledStatus::Cancelled,
                send_at: AGENT_DRAFT_SEND_AT.to_owned(),
            },
        }),
        _ => Err(ApprovalRefusal::AlreadyHandled),
    }
}

// ─── T1612 — compose staging ───────────────────────────────────────────────

/// Maximum staged attachment size, from `src/upload_limits.py:53-54`.
pub const COMPOSE_UPLOAD_MAX_BYTES: usize = 25 * 1024 * 1024;

/// Maximum number of items collapsed into one staged zip.
pub const COMPOSE_ZIP_MAX_ITEMS: usize = 100;

/// The four staging paths exposed by the compose routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposeStageKind {
    /// Direct multipart upload (`POST /compose-upload`).
    Upload,
    /// One document or gallery item (`POST /compose-from-odysseus`).
    OdysseusItem,
    /// Several items zipped (`POST /compose-from-odysseus-zip`).
    OdysseusZip,
    /// An attachment of an existing message (`POST /compose-from-attachment/...`).
    EmailAttachment,
}

/// Why staging was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageRefusal {
    /// Content exceeds the shared limit.
    TooLarge {
        /// Configured limit in bytes.
        limit: usize,
        /// Observed size in bytes.
        actual: usize,
    },
    /// A zip request contained no usable items.
    EmptyZip,
    /// A zip request exceeded the item cap.
    TooManyItems {
        /// Configured item cap.
        limit: usize,
        /// Observed item count.
        actual: usize,
    },
    /// The injected id is not a `uuid4().hex` staging id.
    InvalidStageId,
}

/// Inputs to a staging decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StageRequest<'a> {
    /// Which compose route produced the request.
    pub kind: ComposeStageKind,
    /// Caller-supplied filename.
    pub filename: &'a str,
    /// Size of the staged bytes.
    pub size: usize,
    /// Number of items for the zip path; ignored by the other paths.
    pub item_count: usize,
    /// Caller-injected `uuid4().hex` staging id.
    pub stage_id: &'a str,
}

/// A staged attachment as handed to the JSON send payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedAttachment {
    /// Opaque staged id (`<uuid-hex>_<safe-filename>`).
    pub id: String,
    /// Safe filename kept for display.
    pub filename: String,
    /// Staged size in bytes.
    pub size: usize,
}

/// Sanitize a compose filename exactly as `_safe_compose_filename` does.
#[must_use]
pub fn sanitize_compose_filename(name: &str) -> String {
    // POSIX `Path(name).name` strips only `/`; a backslash is sanitized to `_`.
    let base = name
        .rsplit('/')
        .next()
        .unwrap_or(name)
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '_' || ch.is_whitespace() || ch == '-' || ch == '.' {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    let trimmed = base.trim_matches(|ch: char| ch == '.' || ch == ' ');
    let truncated: String = trimmed.chars().take(180).collect();
    if truncated.is_empty() {
        "attachment".to_owned()
    } else {
        truncated
    }
}

fn is_stage_nonce(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// True for a `uuid4().hex` staging id without any path separator.
#[must_use]
pub fn is_stage_id(value: &str) -> bool {
    let Some((nonce, name)) = value.split_once('_') else {
        return false;
    };
    is_stage_nonce(nonce) && !name.is_empty() && !name.contains(['/', '\\'])
}

/// Decide whether and how a compose attachment may be staged.
///
/// # Errors
///
/// Returns [`StageRefusal`] for an invalid staging id, oversized content, an
/// empty zip or a zip with more than [`COMPOSE_ZIP_MAX_ITEMS`] items.
pub fn stage_attachment(request: &StageRequest<'_>) -> Result<StagedAttachment, StageRefusal> {
    if !is_stage_nonce(request.stage_id) {
        return Err(StageRefusal::InvalidStageId);
    }
    if request.size > COMPOSE_UPLOAD_MAX_BYTES {
        return Err(StageRefusal::TooLarge {
            limit: COMPOSE_UPLOAD_MAX_BYTES,
            actual: request.size,
        });
    }
    if request.kind == ComposeStageKind::OdysseusZip {
        if request.item_count == 0 {
            return Err(StageRefusal::EmptyZip);
        }
        if request.item_count > COMPOSE_ZIP_MAX_ITEMS {
            return Err(StageRefusal::TooManyItems {
                limit: COMPOSE_ZIP_MAX_ITEMS,
                actual: request.item_count,
            });
        }
    }
    let filename = if request.kind == ComposeStageKind::OdysseusZip {
        "odysseus-attachments.zip".to_owned()
    } else {
        sanitize_compose_filename(request.filename)
    };
    Ok(StagedAttachment {
        id: format!("{}_{}", request.stage_id, filename),
        filename,
        size: request.size,
    })
}

/// Escape a string for a JSON array literal without pulling in a serializer.
fn json_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => {
                out.push_str("\\u00");
                out.push(HEX_LOWER[((ch as u32 >> 4) & 0x0f) as usize] as char);
                out.push(HEX_LOWER[(ch as u32 & 0x0f) as usize] as char);
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Build the staged-id JSON body used by `/send` instead of multipart upload.
#[must_use]
pub fn compose_send_json(attachments: &[StagedAttachment]) -> String {
    let body = attachments
        .iter()
        .map(|item| json_quote(&item.id))
        .collect::<Vec<String>>()
        .join(",");
    format!("[{body}]")
}

// ─── T1615 — local message index ───────────────────────────────────────────

/// Read/flag state derived from the cached `flags` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlagState {
    /// The flag is present.
    Set,
    /// The flag is absent.
    Clear,
}

/// Flag state of a locally cached message; IMAP is not consulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageFlags {
    /// `\Seen`.
    pub read: FlagState,
    /// `\Answered`.
    pub answered: FlagState,
    /// `\Flagged`.
    pub flagged: FlagState,
}

impl MessageFlags {
    /// Parse a whitespace-separated IMAP flag string.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut read = FlagState::Clear;
        let mut answered = FlagState::Clear;
        let mut flagged = FlagState::Clear;
        for part in text.split_whitespace() {
            match part {
                "\\Seen" => read = FlagState::Set,
                "\\Answered" => answered = FlagState::Set,
                "\\Flagged" => flagged = FlagState::Set,
                _ => {}
            }
        }
        Self {
            read,
            answered,
            flagged,
        }
    }

    /// Serialize flags in the sorted order used by `_email_index_update_flags`.
    #[must_use]
    pub fn to_text(self) -> String {
        let mut parts = Vec::new();
        if self.answered == FlagState::Set {
            parts.push("\\Answered");
        }
        if self.flagged == FlagState::Set {
            parts.push("\\Flagged");
        }
        if self.read == FlagState::Set {
            parts.push("\\Seen");
        }
        parts.join(" ")
    }
}

/// Index-only filters; a tag filter is resolved from `email_tags` by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexFilter {
    /// Every cached message.
    All,
    /// No `\Seen` flag.
    Unread,
    /// No `\Answered` flag.
    Unanswered,
    /// `\Flagged`.
    Favorites,
}

/// Decide whether a cached row satisfies an index filter.
#[must_use]
pub fn index_matches(
    filter: IndexFilter,
    flags: &str,
    has_attachments: bool,
    attachments_only: bool,
) -> bool {
    let parsed = MessageFlags::parse(flags);
    let matches = match filter {
        IndexFilter::All => true,
        IndexFilter::Unread => parsed.read == FlagState::Clear,
        IndexFilter::Unanswered => parsed.answered == FlagState::Clear,
        IndexFilter::Favorites => parsed.flagged == FlagState::Set,
    };
    matches && (!attachments_only || has_attachments)
}

/// Apply one flag change to a cached flag string, sorted and deduplicated.
#[must_use]
pub fn index_flag_update(flags: &str, flag: FlagName, change: FlagChange) -> String {
    let mut parts: BTreeSet<&str> = flags
        .split_whitespace()
        .filter(|part| !part.is_empty())
        .collect();
    match change {
        FlagChange::Add => {
            parts.insert(flag.imap());
        }
        FlagChange::Remove => {
            parts.remove(flag.imap());
        }
    }
    parts.into_iter().collect::<Vec<&str>>().join(" ")
}

/// Clamp list pagination the way `_email_index_list` does.
#[must_use]
pub fn index_page_bounds(limit: i64, offset: i64) -> (usize, usize) {
    let limit = usize::try_from(limit.clamp(1, 200)).unwrap_or(200);
    let offset = usize::try_from(offset.max(0)).unwrap_or(usize::MAX);
    (limit, offset)
}

/// Whether the local search spans all folders or just one.
#[must_use]
pub fn index_search_scope(folder: &str, scope: SearchScope) -> IndexSearchScope {
    if scope == SearchScope::Folder || !folder.eq_ignore_ascii_case("INBOX") {
        IndexSearchScope::Folder(folder.to_owned())
    } else {
        IndexSearchScope::AllFolders
    }
}

/// Scope of a local-index search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexSearchScope {
    /// Search every cached folder (the Gmail-style global search).
    AllFolders,
    /// Search exactly this folder.
    Folder(String),
}

// ─── T1616 — Google OAuth ──────────────────────────────────────────────────

/// Whether the auth middleware admits a route without a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteAuth {
    /// Requires a session or bearer token.
    Required,
    /// Outside the auth gate; the handler must prove identity itself.
    Exempt,
}

/// The authorize route keeps the normal auth gate.
pub const OAUTH_AUTHORIZE_PATH: &str = "/api/email/oauth/google/authorize";

/// The callback is reached by Google's browser with no session cookie.
pub const OAUTH_CALLBACK_PATH: &str = "/api/email/oauth/google/callback";

/// Google's OAuth authorization endpoint.
pub const GOOGLE_AUTHORIZE_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";

/// The exact scope requested by the Python route.
pub const GOOGLE_OAUTH_SCOPE: &str = "https://mail.google.com/ email";

/// HTTP status used for the authorize redirect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirectStatus {
    /// `302 Found`.
    Found302,
}

/// The authorize route's redirect status.
pub const OAUTH_AUTHORIZE_STATUS: RedirectStatus = RedirectStatus::Found302;

/// Decide whether a path is allowed through the auth gate unauthenticated.
///
/// Only the callback is exempt. The authorize route still requires an
/// authenticated owner, because that is where the signed state is minted.
#[must_use]
pub fn route_auth(path: &str) -> RouteAuth {
    let path = path.split('?').next().unwrap_or(path);
    let path = path.trim_end_matches('/');
    if path == OAUTH_CALLBACK_PATH {
        RouteAuth::Exempt
    } else {
        RouteAuth::Required
    }
}

/// Why an authorize request was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorizeRefusal {
    /// `GOOGLE_OAUTH_CLIENT_ID` is unset.
    MissingClientId,
    /// No account was selected.
    MissingAccount,
    /// The signing key is absent or too short. A short key makes the state
    /// forgeable on the auth-exempt callback, so this fails closed.
    WeakSigningKey,
    /// The nonce is empty or too short, making states deterministic/replayable.
    WeakNonce,
}

/// Minimum HMAC key length, from Python's random 32-byte Fernet key
/// (`routes/email_helpers.py:68-99`).
pub const OAUTH_KEY_MIN_BYTES: usize = 32;
/// Minimum nonce length; the caller supplies a fresh random value.
pub const OAUTH_NONCE_MIN_CHARS: usize = 16;

/// The 302 target and the signed state embedded in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizePlan {
    /// Full Google authorization URL.
    pub location: String,
    /// Signed state token, also present in `location`.
    pub state: String,
}

/// Decide the Google authorize redirect with a caller-injected nonce and key.
///
/// # Errors
///
/// Returns [`AuthorizeRefusal`] when the client id is unset or no account was
/// selected; neither case can produce a safe redirect.
pub fn authorize_decision(
    client_id: Option<&str>,
    account_id: &str,
    owner: &str,
    nonce: &str,
    redirect_uri: &str,
    key: &[u8],
) -> Result<AuthorizePlan, AuthorizeRefusal> {
    let Some(client_id) = client_id.filter(|value| !value.is_empty()) else {
        return Err(AuthorizeRefusal::MissingClientId);
    };
    if account_id.is_empty() {
        return Err(AuthorizeRefusal::MissingAccount);
    }
    // A security critic found that an unset config key (`&[]`) or a constant
    // nonce made the signed state forgeable on the auth-exempt callback.
    if key.len() < OAUTH_KEY_MIN_BYTES {
        return Err(AuthorizeRefusal::WeakSigningKey);
    }
    if nonce.chars().count() < OAUTH_NONCE_MIN_CHARS {
        return Err(AuthorizeRefusal::WeakNonce);
    }
    let state = make_oauth_state(account_id, owner, nonce, key);
    let query = [
        ("client_id", client_id),
        ("redirect_uri", redirect_uri),
        ("response_type", "code"),
        ("scope", GOOGLE_OAUTH_SCOPE),
        ("access_type", "offline"),
        ("prompt", "consent"),
        ("state", state.as_str()),
    ]
    .iter()
    .map(|(name, value)| format!("{}={}", urlencode(name), urlencode(value)))
    .collect::<Vec<String>>()
    .join("&");
    Ok(AuthorizePlan {
        location: format!("{GOOGLE_AUTHORIZE_ENDPOINT}?{query}"),
        state,
    })
}

/// Outcome of the auth-exempt callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackDecision {
    /// Google reported an error before issuing a code.
    ProviderError,
    /// Missing `code` or `state`.
    MissingCodeOrState,
    /// State signature is missing, malformed, tampered or wrongly keyed.
    InvalidState,
    /// State names an owner other than the target account row.
    OwnerMismatch,
    /// Flow validated; the caller may exchange the code.
    Accepted {
        /// Account id bound into the state.
        account_id: String,
        /// Owner bound into the state.
        owner: String,
    },
}

/// Validate a sessionless callback solely by its HMAC-signed `state`.
///
/// Skipping the session is safe only because this decision refuses an absent,
/// malformed or wrongly-keyed state before any token write is allowed.
#[must_use]
pub fn callback_decision(
    code: Option<&str>,
    state: Option<&str>,
    provider_error: Option<&str>,
    account_owner: Option<&str>,
    key: &[u8],
) -> CallbackDecision {
    if provider_error.is_some() {
        return CallbackDecision::ProviderError;
    }
    let (Some(code), Some(state)) = (code, state) else {
        return CallbackDecision::MissingCodeOrState;
    };
    if code.is_empty() || state.is_empty() {
        return CallbackDecision::MissingCodeOrState;
    }
    // Refuse a weak key BEFORE verification: any state signed under it is
    // forgeable, so accepting one would let a caller write another user's
    // Google tokens through the auth-exempt callback.
    if key.len() < OAUTH_KEY_MIN_BYTES {
        return CallbackDecision::InvalidState;
    }
    let Some(signed) = verify_oauth_state(state, key) else {
        return CallbackDecision::InvalidState;
    };
    // Python rejects only when BOTH owners are set and differ. A legacy
    // ownerless row is bound by the signed state plus the mailbox-identity
    // check, matching email_security::oauth_callback_decision.
    let row_owner = normalized_owner(account_owner);
    if !row_owner.is_empty() && !signed.owner.is_empty() && row_owner != signed.owner {
        return CallbackDecision::OwnerMismatch;
    }
    CallbackDecision::Accepted {
        account_id: signed.account_id,
        owner: signed.owner,
    }
}

// ─── T1618 — urgency checkpoint ────────────────────────────────────────────

/// Message keys already alerted by a committed urgency run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UrgencyCheckpoint {
    alerted: BTreeSet<String>,
}

impl UrgencyCheckpoint {
    /// Restore a checkpoint from persisted keys.
    #[must_use]
    pub fn from_persisted(keys: impl IntoIterator<Item = String>) -> Self {
        Self {
            alerted: keys.into_iter().collect(),
        }
    }

    /// True when this key was already alerted by a committed run.
    #[must_use]
    pub fn has_alerted(&self, key: &str) -> bool {
        self.alerted.contains(key)
    }

    /// Persisted keys in deterministic order.
    pub fn alerted(&self) -> impl Iterator<Item = &str> {
        self.alerted.iter().map(String::as_str)
    }
}

/// Alerts to dispatch, plus the checkpoint that must commit with them.
///
/// The next checkpoint is private on purpose: the only way to obtain it is
/// [`UrgencyAlertPlan::commit`], which consumes the plan. A crash between
/// detecting an urgent key and committing therefore cannot publish a
/// checkpoint and cannot lose an alert either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrgencyAlertPlan {
    alerts: Vec<String>,
    next: UrgencyCheckpoint,
}

impl UrgencyAlertPlan {
    /// Keys that still need an alert, in the order they were observed.
    #[must_use]
    pub fn alerts(&self) -> &[String] {
        &self.alerts
    }

    /// Atomically publish the advanced checkpoint.
    #[must_use]
    pub fn commit(self) -> UrgencyCheckpoint {
        self.next
    }
}

/// What the delivery channel reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrgencyDelivery {
    /// At least one configured channel accepted the alert.
    Delivered,
    /// Delivery failed or the run crashed before confirmation.
    Failed,
}

/// Compute the alert set, leaving the checkpoint uncommitted.
#[must_use]
pub fn urgency_alert_plan(prior: &UrgencyCheckpoint, urgent_keys: &[&str]) -> UrgencyAlertPlan {
    let mut alerted = prior.alerted.clone();
    let mut alerts = Vec::new();
    for key in urgent_keys {
        if alerted.insert((*key).to_owned()) {
            alerts.push((*key).to_owned());
        }
    }
    UrgencyAlertPlan {
        alerts,
        next: UrgencyCheckpoint { alerted },
    }
}

/// Finish an urgency run: commit on delivery, otherwise leave state untouched.
///
/// A failed delivery keeps the prior checkpoint so the retry alerts again; a
/// successful delivery commits the advanced checkpoint so a resumed run after
/// a crash does not re-alert what was already delivered.
#[must_use]
pub fn urgency_run(
    prior: &UrgencyCheckpoint,
    plan: UrgencyAlertPlan,
    delivery: UrgencyDelivery,
) -> UrgencyCheckpoint {
    match delivery {
        UrgencyDelivery::Delivered => plan.commit(),
        UrgencyDelivery::Failed => prior.clone(),
    }
}

// ─── T1619 — pollers ───────────────────────────────────────────────────────
//
// T4480: Python runs only a 30-second `scheduled_emails` queue
// (`routes/email_pollers.py:1498-1508`) and the legacy auto-summarize pass on
// 60/1800-second ticks (`:1370-1381`). There is no IMAP IDLE path, no
// capability probe and no idle-renewal branch, so this decision models none
// of them: adding one would be a Rust-only invention, not a port.

/// Preference encoded as a type rather than a boolean setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollerPreference {
    /// Drive the `scheduled_emails` queue on Python's fixed tick.
    ScheduledQueue,
}

/// The ported poller decision (`routes/email_pollers.py:1498-1508`).
pub const POLLER_PREFERENCE: PollerPreference = PollerPreference::ScheduledQueue;

/// Scheduled-send queue tick (`routes/email_pollers.py:1498-1508`).
pub const SCHEDULED_POLL_SECS: u64 = 30;

/// Legacy auto-summarize tick when auto-replies are enabled (`:1377`).
pub const AUTO_REPLY_POLL_SECS: u64 = 60;

/// Legacy auto-summarize tick when auto-replies are disabled (`:1377`).
pub const SUMMARY_POLL_SECS: u64 = 1800;

/// The chosen poller strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollerMode {
    /// Poll the `scheduled_emails` SQLite queue on a fixed interval.
    ScheduledQueue {
        /// Seconds between queue ticks.
        interval_secs: u64,
    },
}

/// Choose the scheduled-send queue tick.
///
/// Python has no IMAP IDLE branch, so no capabilities are consulted: the
/// answer is always the fixed 30-second queue.
#[must_use]
pub const fn poller_mode() -> PollerMode {
    PollerMode::ScheduledQueue {
        interval_secs: SCHEDULED_POLL_SECS,
    }
}

/// Auto-summary tick from the injected auto-reply setting.
#[must_use]
pub const fn summary_poll_interval(auto_reply_enabled: bool) -> u64 {
    if auto_reply_enabled {
        AUTO_REPLY_POLL_SECS
    } else {
        SUMMARY_POLL_SECS
    }
}

/// Whether a scheduled row is due at the injected current time.
///
/// Malformed timestamps are never due, so a corrupt row cannot trigger a send.
#[must_use]
pub fn scheduled_send_due(send_at: &str, now_utc: &str) -> bool {
    match (parse_instant(send_at), parse_instant(now_utc)) {
        (Some(due), Some(now)) => due.micros <= now.micros,
        _ => false,
    }
}

// ─── T1620 — agent email tool registry ─────────────────────────────────────

/// The exact sixteen built-in email tool names, from `src/tool_security.py:17`.
///
/// This array is the single source of truth: fence tags, bare-name dispatch,
/// MCP aliases and the non-admin blocklist are all derived from it by the
/// callers. A missing or extra name fails the schema test.
pub const BUILTIN_EMAIL_TOOLS: [&str; 16] = [
    "list_email_accounts",
    "list_emails",
    "read_email",
    "search_emails",
    "scan_email_unsubscribes",
    "unsubscribe_email",
    "send_email",
    "reply_to_email",
    "draft_email",
    "draft_email_reply",
    "ai_draft_email_reply",
    "archive_email",
    "delete_email",
    "mark_email_read",
    "bulk_email",
    "download_attachment",
];

/// Prefix used for the MCP-qualified alias of a built-in email tool.
pub const EMAIL_TOOL_PREFIX: &str = "mcp__email__";

/// Whether a tool is read-only or may change state/send mail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailToolCategory {
    /// Listing, reading and scanning only.
    ReadOnly,
    /// Sends, drafts or mutates mail.
    Mutating,
}

/// Difference between an observed tool registry and [`BUILTIN_EMAIL_TOOLS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRegistryMismatch {
    /// Expected names that were not observed.
    pub missing: Vec<&'static str>,
    /// Observed names that are not built-in email tools.
    pub unexpected: Vec<String>,
    /// Names observed more than once.
    pub duplicates: Vec<String>,
}

/// Validate a registry snapshot against the exact sixteen names.
///
/// # Errors
///
/// Returns [`ToolRegistryMismatch`] when a name is missing, unknown or listed
/// twice, including the `mcp__email__` spelling.
pub fn validate_email_tool_registry(names: &[&str]) -> Result<(), ToolRegistryMismatch> {
    let expected: BTreeSet<&'static str> = BUILTIN_EMAIL_TOOLS.into_iter().collect();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut unexpected = Vec::new();
    let mut duplicates = Vec::new();
    for name in names {
        let bare = bare_email_tool(name).unwrap_or(name);
        if !expected.contains(bare) {
            unexpected.push((*name).to_owned());
        }
        if !seen.insert(bare.to_owned()) {
            duplicates.push((*name).to_owned());
        }
    }
    let missing = BUILTIN_EMAIL_TOOLS
        .into_iter()
        .filter(|name| !seen.contains(*name))
        .collect::<Vec<&'static str>>();
    if missing.is_empty() && unexpected.is_empty() && duplicates.is_empty() {
        Ok(())
    } else {
        Err(ToolRegistryMismatch {
            missing,
            unexpected,
            duplicates,
        })
    }
}

/// Strip the MCP qualification from a tool name, if present.
#[must_use]
pub fn bare_email_tool(name: &str) -> Option<&str> {
    name.strip_prefix(EMAIL_TOOL_PREFIX)
}

/// True for either spelling of a built-in email tool name.
#[must_use]
pub fn is_builtin_email_tool(name: &str) -> bool {
    bare_email_tool(name).map_or_else(
        || BUILTIN_EMAIL_TOOLS.contains(&name),
        |bare| BUILTIN_EMAIL_TOOLS.contains(&bare),
    )
}

/// Classify a built-in email tool for plan-mode and non-admin gating.
#[must_use]
pub fn email_tool_category(name: &str) -> Option<EmailToolCategory> {
    let bare = bare_email_tool(name).unwrap_or(name);
    match bare {
        "list_email_accounts"
        | "list_emails"
        | "read_email"
        | "search_emails"
        | "scan_email_unsubscribes" => Some(EmailToolCategory::ReadOnly),
        "unsubscribe_email"
        | "send_email"
        | "reply_to_email"
        | "draft_email"
        | "draft_email_reply"
        | "ai_draft_email_reply"
        | "archive_email"
        | "delete_email"
        | "mark_email_read"
        | "bulk_email"
        | "download_attachment" => Some(EmailToolCategory::Mutating),
        _ => None,
    }
}
