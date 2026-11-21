//! T0047 — every datetime column in the schema round-trips.
//!
//! The Python stores a naive-UTC `datetime` in every `DateTime` column, and
//! SQLAlchemy's SQLite dialect writes it as `YYYY-MM-DD HH:MM:SS.ffffff`
//! (`core/database.py:23-25`, `utcnow_naive()`). The Rust has to read and
//! write exactly that, and the only way to know it does is to write a known
//! instant into every column that holds one and read it back.
//!
//! # Why the columns are *discovered* rather than listed
//!
//! The enumeration below is read out of the live schema
//! (`pragma_table_info`), so a column added by a later migration is covered
//! without anybody remembering to add it here. The expected set is then
//! compared against a literal list, so the discovery cannot silently drift
//! away from what this file claims: adding a datetime column to the schema
//! fails this test until the claim is updated deliberately.
//!
//! # What a round trip asserts
//!
//! * the value is written as **text** in the SQLAlchemy format — not as a
//!   number, and not with a `T` separator or a `Z`;
//! * the value reads back as **text**, so the column's NUMERIC affinity did
//!   not swallow it;
//! * it parses back to **the same microsecond**.
//!
//! A column that truncated microseconds, or that round-tripped through local
//! time, would fail the third assertion.
//!
//! # No mocks
//!
//! A real temporary SQLite file with the real migration chain applied
//! (AGENTS.md §11). No clock is read: the instant is a constant.
//!
//! # What this file does *not* pin
//!
//! This file pins what the **columns** can hold. What the store's **writers**
//! put in them is a separate question, pinned by `datetime_interop.rs` for the
//! session store — the one that used to write epoch seconds as a number, which
//! the Python could not read.
//!
//! One column is a deliberate exception, and it is not one the Python cares
//! about: `pending_device_flows` does not exist in the Python at all (the
//! Python keeps a pending device flow in memory, `routes/device_flow.py:54`),
//! so its `expires_at` / `next_poll_at` / `created_at` are a Rust-only table's
//! own convention — whole epoch seconds, which is what
//! `oauth_device_flow.rs` writes and reads.

use std::collections::{BTreeMap, BTreeSet};

use {
    odysseus_store::{Store, datetime},
    rusqlite::{Connection, OptionalExtension, Row, params, types::Value},
};

/// The instant every round trip writes.
///
/// 2025-09-15 12:00:00.123456 UTC — a microsecond that is not a round number,
/// so a truncation to the second or to the millisecond shows up.
const INSTANT_MICROS: i64 = 1_757_937_600_123_456;

/// Every datetime column in the schema, as `(table, column)`.
///
/// The literal is the point: it is the enumeration this task owes, and a
/// mismatch against the discovered set means either a schema change nobody
/// reviewed or a column this file forgot.
const EXPECTED_DATETIME_COLUMNS: &[(&str, &str)] = &[
    ("api_tokens", "created_at"),
    ("api_tokens", "last_used_at"),
    ("api_tokens", "updated_at"),
    ("caldav_deleted_events", "created_at"),
    ("caldav_deleted_events", "updated_at"),
    ("calendar_events", "created_at"),
    ("calendar_events", "dtend"),
    ("calendar_events", "dtstart"),
    ("calendar_events", "last_pinged"),
    ("calendar_events", "updated_at"),
    ("calendars", "created_at"),
    ("calendars", "updated_at"),
    ("chat_messages", "timestamp"),
    ("comparisons", "created_at"),
    ("comparisons", "updated_at"),
    ("comparisons", "voted_at"),
    ("crew_members", "created_at"),
    ("crew_members", "updated_at"),
    ("document_versions", "created_at"),
    ("documents", "created_at"),
    ("documents", "updated_at"),
    ("editor_drafts", "created_at"),
    ("editor_drafts", "updated_at"),
    ("email_accounts", "created_at"),
    ("email_accounts", "updated_at"),
    ("gallery_albums", "created_at"),
    ("gallery_albums", "updated_at"),
    ("gallery_images", "created_at"),
    ("gallery_images", "taken_at"),
    ("gallery_images", "updated_at"),
    ("integrations", "created_at"),
    ("integrations", "updated_at"),
    ("mcp_servers", "created_at"),
    ("mcp_servers", "updated_at"),
    ("memories", "timestamp"),
    ("model_endpoints", "created_at"),
    ("model_endpoints", "updated_at"),
    ("notes", "created_at"),
    ("notes", "updated_at"),
    ("pending_device_flows", "created_at"),
    ("pending_device_flows", "expires_at"),
    ("pending_device_flows", "next_poll_at"),
    ("provider_auth_sessions", "created_at"),
    ("provider_auth_sessions", "last_refresh"),
    ("provider_auth_sessions", "updated_at"),
    ("scheduled_tasks", "created_at"),
    ("scheduled_tasks", "last_run"),
    ("scheduled_tasks", "next_run"),
    ("scheduled_tasks", "scheduled_date"),
    ("scheduled_tasks", "updated_at"),
    ("schema_version", "applied_at"),
    ("sessions", "created_at"),
    ("sessions", "last_accessed"),
    ("sessions", "last_message_at"),
    ("sessions", "updated_at"),
    ("signatures", "created_at"),
    ("signatures", "updated_at"),
    ("task_runs", "finished_at"),
    ("task_runs", "started_at"),
    ("user_tool_data", "created_at"),
    ("user_tool_data", "updated_at"),
    ("user_tools", "created_at"),
    ("user_tools", "updated_at"),
    ("webhooks", "created_at"),
    ("webhooks", "last_triggered_at"),
    ("webhooks", "updated_at"),
];

/// Columns whose *name* marks a timestamp but whose *type* does not.
///
/// These are reported rather than tested, because they do not hold a naive-UTC
/// `DateTime`:
///
/// * `notes.due_date` — a `VARCHAR` holding an ISO string **with the user's
///   own offset** (`src/tools/notes.py`, `parse_due_for_user`), so it is not a
///   UTC instant at all and the naive-UTC round trip does not apply to it;
/// * `scheduled_tasks.scheduled_time` — a `VARCHAR` holding `"HH:MM"`, a time
///   of day rather than an instant (`core/database.py:741`).
///
/// The list is asserted rather than derived, so a new `VARCHAR` that looks
/// like a timestamp has to be classified on purpose.
const EXPECTED_NON_DATETIME_COLUMNS: &[(&str, &str)] =
    &[("notes", "due_date"), ("scheduled_tasks", "scheduled_time")];

/// Columns that hold a timestamp in a unit of their own.
///
/// `email_accounts.oauth_token_expiry` is a `VARCHAR` holding a Unix-seconds
/// string — `core/database.py:426` says so in a comment. It is a timestamp, so
/// it is round-tripped, but in seconds rather than in the SQLAlchemy text form.
const EPOCH_SECONDS_TEXT_COLUMNS: &[(&str, &str)] = &[("email_accounts", "oauth_token_expiry")];

/// How a datetime column stores its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A `DateTime` column: the SQLAlchemy text form, to the microsecond.
    Text,
    /// An integer epoch-seconds column — `memories.timestamp` is
    /// `Column(Integer, default=lambda: int(utcnow_naive().timestamp()))`
    /// (`core/database.py:857`).
    EpochSeconds,
    /// A text column holding Unix seconds — `email_accounts.oauth_token_expiry`.
    EpochSecondsText,
}

/// One column of one table, as the schema declares it.
#[derive(Debug, Clone)]
struct Column {
    /// The column name.
    name: String,
    /// The declared type, verbatim.
    declared_type: String,
    /// Whether the column is `NOT NULL`.
    notnull: bool,
    /// Whether the column has a default value.
    has_default: bool,
    /// Whether the column is part of the primary key.
    primary_key: bool,
}

/// Whether a column's *name* marks it as a timestamp.
///
/// The type is what decides whether it really is one; this only decides
/// whether the name is worth a second look.
fn marks_a_timestamp(name: &str) -> bool {
    name.ends_with("_at")
        || name.ends_with("_time")
        || name.ends_with("_date")
        || matches!(
            name,
            "timestamp"
                | "dtstart"
                | "dtend"
                | "next_run"
                | "last_run"
                | "last_refresh"
                | "last_pinged"
                | "last_accessed"
        )
}

/// How a column stores a timestamp, or `None` if it does not hold one.
fn classify(table: &str, column: &Column) -> Option<Kind> {
    let declared = column.declared_type.to_ascii_uppercase();
    if declared.contains("DATETIME") || declared.contains("TIMESTAMP") {
        return Some(Kind::Text);
    }
    if declared == "INTEGER" && marks_a_timestamp(&column.name) {
        return Some(Kind::EpochSeconds);
    }
    if declared == "TEXT" && marks_a_timestamp(&column.name) {
        return Some(Kind::Text);
    }
    if EPOCH_SECONDS_TEXT_COLUMNS
        .iter()
        .any(|(known_table, known_column)| *known_table == table && *known_column == column.name)
    {
        return Some(Kind::EpochSecondsText);
    }
    None
}

/// The value a timestamp column is written with.
fn timestamp_value(kind: Kind) -> Value {
    match kind {
        Kind::Text => Value::Text(datetime::format_micros(INSTANT_MICROS)),
        Kind::EpochSeconds | Kind::EpochSecondsText => Value::Integer(INSTANT_MICROS / 1_000_000),
    }
}

/// The instant a timestamp column holds, as microseconds since the epoch.
fn instant_of(kind: Kind, value: &Value) -> Option<i64> {
    match (kind, value) {
        (Kind::Text, Value::Text(text)) => datetime::parse_micros(text),
        (Kind::EpochSeconds, Value::Integer(seconds)) => Some(seconds * 1_000_000),
        (Kind::EpochSecondsText, Value::Text(text)) => {
            text.trim().parse::<i64>().ok().map(|secs| secs * 1_000_000)
        }
        _ => None,
    }
}

/// The instant a column of this kind must hold once the instant under test
/// has been written into it.
///
/// A column that stores whole seconds cannot hold the microsecond, and the
/// round trip is judged at the precision the column actually stores — which is
/// the rule this task states.
fn expected_instant(kind: Kind) -> i64 {
    match kind {
        Kind::Text => INSTANT_MICROS,
        Kind::EpochSeconds | Kind::EpochSecondsText => (INSTANT_MICROS / 1_000_000) * 1_000_000,
    }
}

/// Quotes an identifier for a statement.
///
/// Identifiers cannot be bound, so they are quoted instead — and every one
/// comes out of the schema itself, never out of a request.
fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// Refuses an identifier that is not a plain name.
///
/// The schema is trusted, but a statement that interpolates an identifier
/// should not be one line away from interpolating something else.
fn check_identifier(identifier: &str) -> Result<(), Box<dyn std::error::Error>> {
    let mut chars = identifier.chars();
    let first = chars.next();
    let ok = first.is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if ok {
        Ok(())
    } else {
        Err(format!("refusing to interpolate the identifier {identifier:?}").into())
    }
}

/// The real tables of the schema, in creation order.
///
/// The FTS5 virtual table and its shadow tables are excluded: a virtual table
/// cannot be inserted into, and its shadow tables are SQLite's own bookkeeping.
fn real_tables(conn: &Connection) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master
          WHERE type = 'table'
            AND name NOT LIKE 'sqlite_%'
            AND sql NOT LIKE 'CREATE VIRTUAL TABLE%'
            AND name NOT LIKE 'chat_messages_fts_%'
          ORDER BY name",
    )?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut tables = Vec::new();
    for row in rows {
        tables.push(row?);
    }
    Ok(tables)
}

/// The columns of one table, as the schema declares them.
fn table_columns(
    conn: &Connection,
    table: &str,
) -> Result<Vec<Column>, Box<dyn std::error::Error>> {
    let mut stmt = conn.prepare(
        "SELECT name, type, \"notnull\", dflt_value IS NULL, pk
           FROM pragma_table_info(?1)",
    )?;
    let rows = stmt.query_map([table], |row: &Row<'_>| {
        Ok(Column {
            name: row.get(0)?,
            declared_type: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            notnull: row.get::<_, i64>(2)? != 0,
            // `dflt_value IS NULL` is 1 when there is **no** default.
            has_default: row.get::<_, i64>(3)? == 0,
            primary_key: row.get::<_, i64>(4)? != 0,
        })
    })?;
    let mut columns = Vec::new();
    for row in rows {
        columns.push(row?);
    }
    Ok(columns)
}

/// The parent tables of one table, and the column each reference hangs off.
fn foreign_keys(
    conn: &Connection,
    table: &str,
) -> Result<BTreeMap<String, String>, Box<dyn std::error::Error>> {
    let mut stmt = conn.prepare("SELECT \"from\", \"table\" FROM pragma_foreign_key_list(?1)")?;
    let rows = stmt.query_map([table], |row: &Row<'_>| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut parents = BTreeMap::new();
    for row in rows {
        let (from, parent) = row?;
        parents.insert(from, parent);
    }
    Ok(parents)
}

/// Orders the tables so that a parent is always inserted before its children.
fn dependency_order(
    conn: &Connection,
    tables: &[String],
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut order: Vec<String> = Vec::new();
    for table in tables {
        visit(conn, table, tables, &mut visited, &mut order)?;
    }
    Ok(order)
}

/// Depth-first visit that puts a table's parents before it.
fn visit(
    conn: &Connection,
    table: &str,
    all: &[String],
    visited: &mut BTreeSet<String>,
    order: &mut Vec<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    if !visited.insert(table.to_owned()) {
        return Ok(());
    }
    for parent in foreign_keys(conn, table)?.values() {
        // A self-reference is not an ordering constraint, and the only one in
        // the schema (`scheduled_tasks.then_task_id`) is nullable anyway.
        if parent != table && all.contains(parent) {
            visit(conn, parent, all, visited, order)?;
        }
    }
    order.push(table.to_owned());
    Ok(())
}

/// A value for a column that is neither a key nor a timestamp.
fn sample_value(declared_type: &str) -> Value {
    let declared = declared_type.to_ascii_uppercase();
    if declared.contains("BOOL") || declared.contains("INT") {
        Value::Integer(0)
    } else if declared.contains("REAL")
        || declared.contains("FLOA")
        || declared.contains("DOUB")
        || declared.contains("NUMERIC")
    {
        Value::Real(0.0)
    } else if declared.contains("BLOB") {
        Value::Blob(Vec::new())
    } else {
        Value::Text(String::new())
    }
}

/// The primary-key value a new row gets.
fn key_value(table: &str, column: &Column) -> Value {
    if column.declared_type.to_ascii_uppercase().contains("INT") {
        Value::Integer(1)
    } else {
        Value::Text(format!("dt-{table}"))
    }
}

/// Makes sure the table holds a row, and returns that row's primary key.
///
/// The row is the minimum the schema allows: every `NOT NULL` column without a
/// default gets a value, a foreign key gets its parent's key, and a datetime
/// column gets the instant under test.
fn ensure_row(
    conn: &Connection,
    table: &str,
    columns: &[Column],
    parents: &BTreeMap<String, String>,
    keys: &BTreeMap<String, Value>,
) -> Result<Value, Box<dyn std::error::Error>> {
    let primary = columns
        .iter()
        .find(|column| column.primary_key)
        .ok_or_else(|| format!("{table} has no primary key"))?;

    // A table that already has a row — `schema_version` does, because the
    // migration chain wrote one — is used as it stands.
    let existing: Option<Value> = conn
        .query_row(
            &format!(
                "SELECT {} FROM {} LIMIT 1",
                quote(&primary.name),
                quote(table)
            ),
            [],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(value) = existing {
        return Ok(value);
    }

    let mut names: Vec<&str> = Vec::new();
    let mut values: Vec<Value> = Vec::new();
    for column in columns {
        if column.has_default || !column.notnull {
            // A default fills the column, and a nullable column may stay NULL.
            continue;
        }
        let value = if let Some(parent) = parents.get(&column.name) {
            keys.get(parent).cloned().ok_or_else(|| {
                format!(
                    "{table}.{} needs {parent}, which has no row yet",
                    column.name
                )
            })?
        } else if let Some(kind) = classify(table, column) {
            timestamp_value(kind)
        } else if column.primary_key {
            key_value(table, column)
        } else {
            sample_value(&column.declared_type)
        };
        names.push(&column.name);
        values.push(value);
    }

    let placeholders = (1..=names.len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let columns_sql = names
        .iter()
        .map(|name| quote(name))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "INSERT INTO {} ({}) VALUES ({})",
        quote(table),
        columns_sql,
        placeholders
    );
    conn.execute(&sql, rusqlite::params_from_iter(values.iter()))?;

    let key = keys
        .get(table)
        .cloned()
        .or_else(|| {
            names
                .iter()
                .position(|name| *name == primary.name)
                .and_then(|index| values.get(index).cloned())
        })
        .ok_or_else(|| format!("{table} has no key value"))?;
    Ok(key)
}

/// Writes a known instant into one column and reads it back.
///
/// # Errors
///
/// Returns an error if the write or the read fails, or if the column does not
/// hold the value it was given.
fn round_trip(
    conn: &Connection,
    table: &str,
    column: &Column,
    key: &Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let kind = classify(table, column)
        .ok_or_else(|| format!("{table}.{} is not a timestamp", column.name))?;
    let written = timestamp_value(kind);

    conn.execute(
        &format!(
            "UPDATE {} SET {} = ?1 WHERE {} = ?2",
            quote(table),
            quote(&column.name),
            quote(&primary_key_name(conn, table)?)
        ),
        params![written, key],
    )?;

    let read: Value = conn.query_row(
        &format!(
            "SELECT {} FROM {} WHERE {} = ?1",
            quote(&column.name),
            quote(table),
            quote(&primary_key_name(conn, table)?)
        ),
        params![key],
        |row| row.get(0),
    )?;

    if kind == Kind::Text {
        assert!(
            matches!(read, Value::Text(_)),
            "{table}.{} must hold the text form, not {read:?}: the SQLAlchemy format is \
             what the Python reads",
            column.name
        );
    }
    assert_eq!(
        instant_of(kind, &read),
        Some(expected_instant(kind)),
        "{table}.{} did not round-trip the instant it was given, at the precision \
         the column stores",
        column.name
    );
    Ok(())
}

/// The name of a table's primary-key column.
fn primary_key_name(conn: &Connection, table: &str) -> Result<String, Box<dyn std::error::Error>> {
    let columns = table_columns(conn, table)?;
    columns
        .iter()
        .find(|column| column.primary_key)
        .map(|column| column.name.clone())
        .ok_or_else(|| format!("{table} has no primary key").into())
}

/// The whole enumeration, in one test.
///
/// Every datetime column is discovered from the schema, checked against the
/// literal list, and round-tripped.
#[test]
fn every_datetime_column_round_trips() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path().join("app.db"));
    store.migrate()?;
    let conn = store.connect()?;

    let tables = real_tables(&conn)?;
    for table in &tables {
        check_identifier(table)?;
    }
    let ordered = dependency_order(&conn, &tables)?;

    let mut discovered: BTreeSet<(String, String)> = BTreeSet::new();
    let mut reported: BTreeSet<(String, String)> = BTreeSet::new();
    for table in &ordered {
        for column in table_columns(&conn, table)? {
            if !marks_a_timestamp(&column.name) {
                continue;
            }
            let entry = (table.clone(), column.name.clone());
            if classify(table, &column).is_some() {
                discovered.insert(entry);
            } else {
                reported.insert(entry);
            }
        }
    }

    let expected: BTreeSet<(String, String)> = EXPECTED_DATETIME_COLUMNS
        .iter()
        .map(|(table, column)| ((*table).to_owned(), (*column).to_owned()))
        .collect();
    assert_eq!(
        discovered, expected,
        "the datetime columns in the schema and the ones this file claims differ: \
         a new datetime column must be covered here, and a column that is no longer \
         a timestamp must be moved to EXPECTED_NON_DATETIME_COLUMNS"
    );
    let expected_reported: BTreeSet<(String, String)> = EXPECTED_NON_DATETIME_COLUMNS
        .iter()
        .map(|(table, column)| ((*table).to_owned(), (*column).to_owned()))
        .collect();
    assert_eq!(
        reported, expected_reported,
        "a timestamp-named column changed its type: say so here rather than leaving \
         the enumeration quietly wrong"
    );

    let mut keys: BTreeMap<String, Value> = BTreeMap::new();
    for table in &ordered {
        let columns = table_columns(&conn, table)?;
        let timestamp_columns: Vec<Column> = columns
            .iter()
            .filter(|column| classify(table, column).is_some())
            .cloned()
            .collect();
        if timestamp_columns.is_empty() {
            continue;
        }
        let parents = foreign_keys(&conn, table)?;
        let key = ensure_row(&conn, table, &columns, &parents, &keys)?;
        keys.insert(table.clone(), key.clone());
        for column in &timestamp_columns {
            round_trip(&conn, table, column, &key)?;
        }
    }
    Ok(())
}

/// The value a column holds is the text the Python wrote.
///
/// This is the interoperability half of T0047: a database written by the
/// Python holds `2025-09-15 12:00:00.123456`, and a store that can only read
/// its own format cannot open it.
#[test]
fn a_text_timestamp_reads_back_as_the_python_wrote_it() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path().join("app.db"));
    store.migrate()?;
    let conn = store.connect()?;

    conn.execute(
        "INSERT INTO sessions (id, name, endpoint_url, model, created_at, updated_at)
         VALUES ('s1', 'n', 'http://x/v1', 'm', ?1, ?1)",
        params![datetime::format_micros(INSTANT_MICROS)],
    )?;

    let stored: String = conn.query_row(
        "SELECT created_at FROM sessions WHERE id = 's1'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        stored, "2025-09-15 12:00:00.123456",
        "the column must hold the text verbatim"
    );

    let value = conn.query_row(
        "SELECT created_at FROM sessions WHERE id = 's1'",
        [],
        |row| Ok(datetime::column_micros(&row.get_ref(0)?)),
    )?;
    assert_eq!(
        value,
        Some(INSTANT_MICROS),
        "the column reader must read the Python's format"
    );
    Ok(())
}

/// The value `from_sql` rejects is a typed error, not a panic.
///
/// `rusqlite` hands a TEXT value to a reader that asked for an `f64` as
/// `InvalidColumnType`; the store's own reader must not be that strict.
#[test]
fn reading_a_text_timestamp_as_a_float_is_an_error_not_a_value()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path().join("app.db"));
    store.migrate()?;
    let conn = store.connect()?;

    conn.execute(
        "INSERT INTO sessions (id, name, endpoint_url, model, created_at, updated_at)
         VALUES ('s1', 'n', 'http://x/v1', 'm', ?1, ?1)",
        params![datetime::format_micros(INSTANT_MICROS)],
    )?;

    let as_float: rusqlite::Result<f64> = conn.query_row(
        "SELECT created_at FROM sessions WHERE id = 's1'",
        [],
        |row| row.get(0),
    );
    assert!(
        as_float.is_err(),
        "a TEXT timestamp is not an f64: this is the defect the tolerant reader exists for"
    );
    Ok(())
}
