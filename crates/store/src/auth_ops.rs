//! Pure plans for auth-driven owner rewrites, ported from
//! `routes/auth_routes.py:372-608` and `core/database.py:1396-1517`.
//!
//! Nothing here opens a database, reads a file, generates a key or looks at the
//! clock. Both callers get an ordered, *parameterised* plan: table and column
//! names are checked against a strict identifier grammar before they are quoted
//! into SQL, and every username is a bound parameter. A username is attacker-
//! controlled data, never SQL text (`AGENTS.md` §7).
//!
//! Ordering is part of the contract. The rename plan clears duplicate default
//! mail accounts before moving owners, and its rollback is the reverse owner
//! rewrite. The sweep plan assigns a target only when there is an authority to
//! assign: the reserved local sentinel in single-user mode, an admin in
//! multi-user mode, and nobody when no admin could be resolved.

use std::fmt;

use {
    odysseus_domain::identity::{
        DEFAULT_LOCAL_OWNER, is_default_local_owner, is_request_sentinel_owner,
    },
    serde_json::{Map, Value},
};

/// Longest table or column name accepted from a caller.
const MAX_IDENT_LEN: usize = 64;

/// A caller supplied a name that cannot safely be used in a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthPlanError {
    /// A table or column name is not a plain SQL identifier.
    UnsafeIdentifier(String),
    /// An old/new owner name is blank, or the two names are equivalent.
    InvalidOwnerName(&'static str),
}

impl fmt::Display for AuthPlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsafeIdentifier(raw) => write!(f, "unsafe SQL identifier: {raw}"),
            Self::InvalidOwnerName(reason) => write!(f, "invalid owner name: {reason}"),
        }
    }
}

impl std::error::Error for AuthPlanError {}

/// A table and the column on that table holding its owner.
///
/// The pair is data supplied by the caller (in production, the vetted
/// [`OWNER_TABLES`] list); both halves are validated before use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnerTable<'a> {
    /// Table name.
    pub table: &'a str,
    /// Name of the owner column.
    pub owner_column: &'a str,
}

/// The 19 owner-bearing tables of the baseline schema.
///
/// These are the tables whose `owner` column the SQLAlchemy mapper loop rewrites
/// during a user rename (`auth_routes.py:432-440`). `DATA_MIGRATION.md` §2.2
/// records that the older Python *sweep* names 19 tables too, but five of those
/// have no owner column and five owner-bearing tables were missing from it;
/// this list is the real owner surface, not that historical list.
pub const OWNER_TABLES: &[OwnerTable<'static>] = &[
    OwnerTable {
        table: "api_tokens",
        owner_column: "owner",
    },
    OwnerTable {
        table: "caldav_deleted_events",
        owner_column: "owner",
    },
    OwnerTable {
        table: "calendars",
        owner_column: "owner",
    },
    OwnerTable {
        table: "comparisons",
        owner_column: "owner",
    },
    OwnerTable {
        table: "crew_members",
        owner_column: "owner",
    },
    OwnerTable {
        table: "documents",
        owner_column: "owner",
    },
    OwnerTable {
        table: "editor_drafts",
        owner_column: "owner",
    },
    OwnerTable {
        table: "email_accounts",
        owner_column: "owner",
    },
    OwnerTable {
        table: "gallery_albums",
        owner_column: "owner",
    },
    OwnerTable {
        table: "gallery_images",
        owner_column: "owner",
    },
    OwnerTable {
        table: "integrations",
        owner_column: "owner",
    },
    OwnerTable {
        table: "memories",
        owner_column: "owner",
    },
    OwnerTable {
        table: "model_endpoints",
        owner_column: "owner",
    },
    OwnerTable {
        table: "notes",
        owner_column: "owner",
    },
    OwnerTable {
        table: "provider_auth_sessions",
        owner_column: "owner",
    },
    OwnerTable {
        table: "scheduled_tasks",
        owner_column: "owner",
    },
    OwnerTable {
        table: "sessions",
        owner_column: "owner",
    },
    OwnerTable {
        table: "signatures",
        owner_column: "owner",
    },
    OwnerTable {
        table: "user_tools",
        owner_column: "owner",
    },
];

/// The 19 tables named by the Python F032 sweep (`database.py:1442-1449`).
///
/// Kept verbatim for the migration planner: five of these (`calendar_events`,
/// `gallery_people`, `task_runs`, `user_tool_data`, `webhooks`) have no owner
/// column and must be skipped, as the Python's `PRAGMA table_info` guard does.
pub const PYTHON_SWEEP_TABLES: &[&str] = &[
    "sessions",
    "memories",
    "gallery_images",
    "user_tools",
    "comparisons",
    "documents",
    "signatures",
    "notes",
    "calendars",
    "calendar_events",
    "integrations",
    "scheduled_tasks",
    "task_runs",
    "crew_members",
    "gallery_albums",
    "gallery_people",
    "user_tool_data",
    "api_tokens",
    "webhooks",
];

/// A single SQL statement with all values bound as parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateStatement {
    /// SQL text. Only validated identifiers and `?N` placeholders appear in it.
    pub sql: String,
    /// Values for `?1`, `?2`, … in order.
    pub params: Box<[String]>,
}

/// One ordered step of a rename plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerRewriteStep {
    /// Clear duplicate default mail accounts before moving owners
    /// (`auth_routes.py:392-430`).
    ClearEmailDefaults(UpdateStatement),
    /// Rewrite one table's owner column.
    UpdateOwner(UpdateStatement),
}

/// Default email-account ids, ordered oldest first as the Python query returns
/// them. Empty slices mean "nothing to clear".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EmailDefaults<'a> {
    /// Defaults owned by the old name, ordered by `created_at`, then `id`.
    pub source_default_ids: &'a [&'a str],
    /// Defaults owned by the new name, in the same order.
    pub destination_default_ids: &'a [&'a str],
}

/// The complete rename plan, plus the statement sequence that undoes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerRewritePlan {
    /// Statements to execute in order: defaults first, then owner columns.
    pub steps: Box<[OwnerRewriteStep]>,
    /// Owner columns rewritten back, in reverse order.
    ///
    /// Default flags are deliberately absent: the plan knows which ids were
    /// cleared but not their original values, so restoring them needs a
    /// caller-held snapshot rather than a guess.
    pub rollback_steps: Box<[OwnerRewriteStep]>,
}

/// A non-SQL owner store that a rename must also update.
///
/// These mirror the order of the file/cache patches in
/// `auth_routes.py:456-607`; the executor owns the IO, this enum is the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerFileStep {
    /// `user_prefs.json` `_users` key.
    UserPrefsKey {
        /// Normalised old owner.
        old: String,
        /// New owner.
        new: String,
    },
    /// In-flight research tasks keyed by owner.
    ActiveResearchOwner {
        /// Normalised old owner.
        old: String,
        /// New owner.
        new: String,
    },
    /// `deep_research/*.json` report `owner` fields.
    DeepResearchOwner {
        /// Normalised old owner.
        old: String,
        /// New owner.
        new: String,
    },
    /// `memory.json` entry `owner` fields.
    MemoryOwner {
        /// Normalised old owner.
        old: String,
        /// New owner.
        new: String,
    },
    /// Upload metadata and owner-prefixed index keys.
    UploadOwner {
        /// Normalised old owner.
        old: String,
        /// New owner.
        new: String,
    },
    /// Per-owner personal RAG directories and vector metadata.
    PersonalRagOwner {
        /// Normalised old owner.
        old: String,
        /// New owner.
        new: String,
    },
    /// `SKILL.md` frontmatter `owner:` lines.
    SkillFrontmatter {
        /// Normalised old owner.
        old: String,
        /// New owner.
        new: String,
    },
    /// `skills/_usage.json` `owner::skill` keys.
    SkillUsageKeys {
        /// Normalised old owner.
        old: String,
        /// New owner.
        new: String,
    },
    /// In-memory session cache owner fields.
    SessionCacheOwner {
        /// Normalised old owner.
        old: String,
        /// New owner.
        new: String,
    },
    /// Bearer-token cache invalidation after the SQL rewrite.
    InvalidateTokenCache,
}

fn quote_identifier(raw: &str) -> Result<String, AuthPlanError> {
    let bytes = raw.as_bytes();
    let first_ok = bytes
        .first()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_');
    let rest_ok = bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_');
    if !(first_ok && rest_ok && bytes.len() <= MAX_IDENT_LEN) {
        return Err(AuthPlanError::UnsafeIdentifier(raw.to_owned()));
    }
    Ok(format!("\"{raw}\""))
}

/// Python's `.strip().lower()` comparison key (`auth_routes.py:340-341`).
fn owner_key(raw: &str) -> String {
    raw.trim().to_lowercase()
}

fn owner_update(
    row: &OwnerTable<'_>,
    new_owner: &str,
    old_key: &str,
) -> Result<UpdateStatement, AuthPlanError> {
    let table = quote_identifier(row.table)?;
    let column = quote_identifier(row.owner_column)?;
    Ok(UpdateStatement {
        sql: format!("UPDATE {table} SET {column} = ?1 WHERE lower({column}) = ?2"),
        params: vec![new_owner.to_owned(), old_key.to_owned()].into_boxed_slice(),
    })
}

fn clear_defaults_statement(defaults: EmailDefaults<'_>) -> Option<UpdateStatement> {
    // Python keeps the first destination default when one exists; otherwise it
    // keeps the first source default. Everything else is cleared in one UPDATE.
    let ids: Vec<&str> = if defaults.destination_default_ids.is_empty() {
        defaults
            .source_default_ids
            .iter()
            .skip(1)
            .copied()
            .collect()
    } else {
        defaults
            .destination_default_ids
            .iter()
            .skip(1)
            .chain(defaults.source_default_ids.iter())
            .copied()
            .collect()
    };
    if ids.is_empty() {
        return None;
    }
    let placeholders = (1..=ids.len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    Some(UpdateStatement {
        sql: format!(
            "UPDATE \"email_accounts\" SET \"is_default\" = 0 WHERE \"id\" IN ({placeholders})"
        ),
        params: ids
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    })
}

/// Build the ordered SQL plan for a user rename.
///
/// `old_name` is compared case-insensitively, as in the Python route, so a
/// legacy mixed-case owner is still rewritten. `new_name` is written verbatim
/// after trimming. Every value is bound; only vetted identifiers become SQL.
///
/// # Errors
///
/// [`AuthPlanError`] when a name is blank/equivalent or an identifier is unsafe.
pub fn plan_owner_rewrite(
    rows: &[OwnerTable<'_>],
    old_name: &str,
    new_name: &str,
    defaults: EmailDefaults<'_>,
) -> Result<OwnerRewritePlan, AuthPlanError> {
    let old = owner_key(old_name);
    let new = new_name.trim().to_owned();
    if old.is_empty() {
        return Err(AuthPlanError::InvalidOwnerName("old name is blank"));
    }
    if new.is_empty() {
        return Err(AuthPlanError::InvalidOwnerName("new name is blank"));
    }
    if old == owner_key(&new) {
        return Err(AuthPlanError::InvalidOwnerName(
            "old and new names are equivalent",
        ));
    }

    let mut steps = Vec::with_capacity(rows.len() + 1);
    if let Some(statement) = clear_defaults_statement(defaults) {
        steps.push(OwnerRewriteStep::ClearEmailDefaults(statement));
    }
    for row in rows {
        steps.push(OwnerRewriteStep::UpdateOwner(owner_update(
            row, &new, &old,
        )?));
    }

    let mut rollback_steps = Vec::with_capacity(rows.len());
    for row in rows.iter().rev() {
        rollback_steps.push(OwnerRewriteStep::UpdateOwner(owner_update(
            row, &old, &new,
        )?));
    }

    Ok(OwnerRewritePlan {
        steps: steps.into_boxed_slice(),
        rollback_steps: rollback_steps.into_boxed_slice(),
    })
}

/// The ordered file/cache targets of the same rename (`auth_routes.py:456-607`).
#[must_use]
pub fn owner_file_steps(old_name: &str, new_name: &str) -> Box<[OwnerFileStep]> {
    let old = owner_key(old_name);
    let new = new_name.trim().to_owned();
    let named = |old: &str, new: &str, step: fn(String, String) -> OwnerFileStep| {
        step(old.to_owned(), new.to_owned())
    };
    vec![
        named(&old, &new, |old, new| OwnerFileStep::UserPrefsKey {
            old,
            new,
        }),
        named(&old, &new, |old, new| OwnerFileStep::ActiveResearchOwner {
            old,
            new,
        }),
        named(&old, &new, |old, new| OwnerFileStep::DeepResearchOwner {
            old,
            new,
        }),
        named(&old, &new, |old, new| OwnerFileStep::MemoryOwner {
            old,
            new,
        }),
        named(&old, &new, |old, new| OwnerFileStep::UploadOwner {
            old,
            new,
        }),
        named(&old, &new, |old, new| OwnerFileStep::PersonalRagOwner {
            old,
            new,
        }),
        named(&old, &new, |old, new| OwnerFileStep::SkillFrontmatter {
            old,
            new,
        }),
        named(&old, &new, |old, new| OwnerFileStep::SkillUsageKeys {
            old,
            new,
        }),
        named(&old, &new, |old, new| OwnerFileStep::SessionCacheOwner {
            old,
            new,
        }),
        OwnerFileStep::InvalidateTokenCache,
    ]
    .into_boxed_slice()
}

/// Whether a parsed JSON document carries `owner` equal to `old` after the
/// Python's `.strip().lower()` normalisation.
#[must_use]
pub fn owner_field_matches(doc: &Value, old: &str) -> bool {
    let Some(owner) = doc.get("owner").and_then(Value::as_str) else {
        return false;
    };
    owner_key(owner) == owner_key(old)
}

/// Rewrite one JSON document's `owner` field, returning whether it changed.
#[must_use]
pub fn rewrite_owner_field(doc: &mut Value, old: &str, new: &str) -> bool {
    if !owner_field_matches(doc, old) {
        return false;
    }
    let Some(map) = doc.as_object_mut() else {
        return false;
    };
    map.insert(String::from("owner"), Value::String(new.trim().to_owned()));
    true
}

/// Rewrite the `owner` field of every object in `memory.json`'s flat array.
#[must_use]
pub fn rewrite_owner_entries(entries: &mut [Value], old: &str, new: &str) -> bool {
    let mut changed = false;
    for entry in entries {
        changed |= rewrite_owner_field(entry, old, new);
    }
    changed
}

/// Rename a key of `user_prefs.json`'s `_users` map.
///
/// A destination key that already exists wins, matching
/// `auth_routes.py:462-469`; the flat/root preferences are left untouched.
#[must_use]
pub fn rename_prefs_owner(prefs: &mut Value, old: &str, new: &str) -> bool {
    let Some(users) = prefs
        .as_object_mut()
        .and_then(|root| root.get_mut("_users"))
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let old_key = owner_key(old);
    let new_key = owner_key(new);
    let Some(key) = users
        .keys()
        .find(|candidate| owner_key(candidate) == old_key)
        .cloned()
    else {
        return false;
    };
    if users
        .keys()
        .any(|candidate| owner_key(candidate) == new_key)
    {
        return false;
    }
    let Some(value) = users.remove(&key) else {
        return false;
    };
    users.insert(new.trim().to_owned(), value);
    true
}

/// Rewrite the `owner::skill` keys of `skills/_usage.json`.
#[must_use]
pub fn rewrite_usage_keys(usage: &mut Map<String, Value>, old: &str, new: &str) -> bool {
    let old_key = owner_key(old);
    let mut rewritten = Map::with_capacity(usage.len());
    let mut changed = false;
    for (key, value) in std::mem::take(usage) {
        let Some((owner, skill)) = key.split_once("::") else {
            rewritten.insert(key, value);
            continue;
        };
        if owner_key(owner) == old_key {
            rewritten.insert(format!("{}::{}", new.trim(), skill), value);
            changed = true;
        } else {
            rewritten.insert(key, value);
        }
    }
    *usage = rewritten;
    changed
}

/// How a NULL or empty owner came to be ownerless.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerVacancy {
    /// `owner IS NULL` — the shape the Python sweep repairs.
    Null,
    /// `owner = ''` — the other ownerless spelling present in Rust-written rows.
    Empty,
}

/// One ownerless row class encountered during the sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnerlessRow<'a> {
    /// Table holding the row.
    pub table: &'a str,
    /// Owner column to repair.
    pub owner_column: &'a str,
    /// Which ownerless spelling was found.
    pub vacancy: OwnerVacancy,
}

/// Who may own rows repaired by the sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SweepAuthority<'a> {
    /// Auth disabled / no login: use the reserved local owner.
    SingleUser,
    /// Auth enabled: use the first administrator from `auth.json`.
    ///
    /// A blank or reserved/sentinel name is refused: there is no real account
    /// to attribute the rows to.
    MultiUser {
        /// The resolved administrator username.
        admin: &'a str,
    },
    /// No administrator could be resolved: repair nothing.
    Unavailable,
}

impl SweepAuthority<'_> {
    fn target(&self) -> Option<String> {
        match self {
            Self::SingleUser => Some(String::from(DEFAULT_LOCAL_OWNER)),
            Self::MultiUser { admin } => {
                let admin = admin.trim();
                // A reserved/sentinel value in auth.json is not an account. It
                // must never become the sweep target in multi-user mode: that
                // would silently recreate the shared bucket F032 exists to
                // remove (`domain::identity`).
                let usable = !admin.is_empty()
                    && !is_default_local_owner(Some(admin))
                    && !is_request_sentinel_owner(Some(admin));
                usable.then(|| admin.to_owned())
            }
            Self::Unavailable => None,
        }
    }
}

/// One ordered step of the legacy-owner sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerSweepStep {
    /// A parameterised `UPDATE` for one table.
    Update(UpdateStatement),
    /// Backfill ownerless `memory.json` entries.
    MemoryJson,
    /// Nest flat `user_prefs.json` under the resolved owner.
    UserPrefsJson,
}

/// The complete F032 repair plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerSweepPlan {
    /// The owner rows will be assigned to, if an authority existed.
    pub target: Option<String>,
    /// Steps in execution order: table updates, then the two JSON files.
    pub steps: Box<[OwnerSweepStep]>,
}

/// Build the ordered F032 repair plan.
///
/// The sentinel is used **only** in [`SweepAuthority::SingleUser`]. In multi-user
/// mode the caller must supply a real administrator; a blank one repairs
/// nothing rather than silently creating a shared bucket.
///
/// # Errors
///
/// [`AuthPlanError`] when a row names an unsafe identifier.
pub fn plan_owner_sweep(
    rows: &[OwnerlessRow<'_>],
    authority: SweepAuthority<'_>,
) -> Result<OwnerSweepPlan, AuthPlanError> {
    let Some(target) = authority.target() else {
        return Ok(OwnerSweepPlan {
            target: None,
            steps: Box::new([]),
        });
    };

    let mut steps = Vec::with_capacity(rows.len() + 2);
    for row in rows {
        let table = quote_identifier(row.table)?;
        let column = quote_identifier(row.owner_column)?;
        let (predicate, params) = match row.vacancy {
            OwnerVacancy::Null => (format!("{column} IS NULL"), vec![target.clone()]),
            OwnerVacancy::Empty => (
                format!("{column} = ?2"),
                vec![target.clone(), String::new()],
            ),
        };
        steps.push(OwnerSweepStep::Update(UpdateStatement {
            sql: format!("UPDATE {table} SET {column} = ?1 WHERE {predicate}"),
            params: params.into_boxed_slice(),
        }));
    }
    steps.push(OwnerSweepStep::MemoryJson);
    steps.push(OwnerSweepStep::UserPrefsJson);

    Ok(OwnerSweepPlan {
        target: Some(target),
        steps: steps.into_boxed_slice(),
    })
}
