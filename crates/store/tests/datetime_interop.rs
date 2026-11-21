//! The session store's datetime columns must hold what the **Python** holds.
//!
//! The Python stores a naive-UTC `datetime` in every `DateTime` column, and
//! SQLAlchemy's SQLite dialect writes it as `YYYY-MM-DD HH:MM:SS.ffffff`
//! (`core/database.py:23-25`, `utcnow_naive()`). This store used to write
//! epoch seconds as a **number** into `sessions.created_at` and its siblings,
//! and that was an interoperability defect rather than a cosmetic one:
//!
//! * SQLAlchemy's SQLite `DATETIME` result processor calls `str.strip()` on
//!   the stored value before parsing it (`sqlalchemy/dialects/sqlite/base.py`,
//!   `processors.str_to_datetime`), and that raises `AttributeError` on a
//!   float — so a database written here was **not readable by the Python**;
//! * SQLite orders a `TEXT` value **after** a `REAL` one, so a table holding
//!   both sorts wrongly, and a `MAX()` over the two returns the text whatever
//!   instant it holds.
//!
//! # What these tests pin
//!
//! * every converted column holds **text**, not a number — the *type* is the
//!   point of the fix, so a round-trip-only test would pass before it too;
//! * a row the Python wrote is readable here;
//! * a row this store wrote is readable by the Python's own reader, which is
//!   reproduced below rather than assumed;
//! * the sweeper's "latest instant" is the latest **instant**, not the
//!   largest string.
//!
//! # No mocks, no clock
//!
//! A real temporary SQLite file with the real migration chain applied
//! (AGENTS.md §11). Every instant is a constant, and no test reads the wall
//! clock or sleeps.

use std::error::Error;

use {
    odysseus_store::{
        Store, datetime, session_actions,
        session_search::{SearchOptions, SessionSearch},
        sessions::{NewMessage, NewSession, SessionStore},
    },
    rusqlite::{Connection, params, types::Value},
};

/// The instant most of the tests write.
///
/// 2025-09-15 12:00:00.123456 UTC — a microsecond that is not a round number,
/// so a truncation to the second or to the millisecond shows up.
const INSTANT_MICROS: i64 = 1_757_937_600_123_456;

/// The same instant in epoch seconds.
const INSTANT_SECS: f64 = 1_757_937_600.123_456;

/// The text the Python writes for [`INSTANT_MICROS`].
const INSTANT_TEXT: &str = "2025-09-15 12:00:00.123456";

/// A store over a fresh temp database with the baseline applied.
///
/// The `TempDir` is returned so it outlives the `Store`: deleting it under an
/// open connection makes the assertions meaningless rather than failing.
fn store() -> Result<(tempfile::TempDir, Store), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path().join("app.db"));
    store.migrate()?;
    Ok((dir, store))
}

/// Creates a session at a fixed instant.
async fn create(
    sessions: &SessionStore,
    id: &str,
    owner: &str,
    now: f64,
) -> Result<(), Box<dyn Error>> {
    sessions
        .create(NewSession {
            id: id.to_owned(),
            name: format!("{id} name"),
            endpoint_url: "http://127.0.0.1:11434/v1".to_owned(),
            model: "llama3".to_owned(),
            owner: owner.to_owned(),
            rag: false,
            now,
        })
        .await?;
    Ok(())
}

/// The Python's own reader, reproduced.
///
/// SQLAlchemy's SQLite `DATETIME` result processor
/// (`sqlalchemy/dialects/sqlite/base.py`, `processors.str_to_datetime`) is:
///
/// ```python
/// def process(value):
///     if value is None:
///         return None
///     return datetime.datetime.fromisoformat(value.strip())
/// ```
///
/// so the stored value has to be a **string** — `str.strip()` raises
/// `AttributeError` on a float — and `fromisoformat` has to accept what is
/// left. The Python's `fromisoformat` accepts a `T` separator, a missing
/// fractional part and a `Z` suffix as well; the reader this store uses
/// accepts the Python's own format and is stricter about the offset, so
/// anything it accepts, `fromisoformat` accepts too.
///
/// # Errors
///
/// Returns an error when the value is not a string, or is a string
/// `fromisoformat` would refuse.
fn python_reader(value: &Value) -> Result<i64, String> {
    let Value::Text(text) = value else {
        return Err(format!(
            "the Python's reader calls str.strip() on the value, and a {value:?} has no strip()"
        ));
    };
    // `str.strip()` removes leading and trailing whitespace. The text form has
    // none, so the value is unchanged — and that is worth asserting, because
    // a format with a trailing space would still parse and would still not be
    // what the Python wrote.
    let stripped = text.trim();
    if stripped.len() != text.len() {
        return Err(format!("the Python's reader would strip {text:?}"));
    }
    datetime::parse_micros(stripped)
        .ok_or_else(|| format!("fromisoformat would refuse {stripped:?}"))
}

/// Reads one column's value, whatever storage class it holds.
fn read_column(
    conn: &Connection,
    table: &str,
    column: &str,
    key: &str,
) -> Result<Value, Box<dyn Error>> {
    let sql = format!("SELECT {column} FROM {table} WHERE id = ?1");
    Ok(conn.query_row(&sql, params![key], |row| row.get(0))?)
}

/// The storage class SQLite gave a column's value.
fn read_storage_class(
    conn: &Connection,
    table: &str,
    column: &str,
    key: &str,
) -> Result<String, Box<dyn Error>> {
    let sql = format!("SELECT typeof({column}) FROM {table} WHERE id = ?1");
    Ok(conn.query_row(&sql, params![key], |row| row.get(0))?)
}

// ---------------------------------------------------------------------------
// The writes
// ---------------------------------------------------------------------------

/// Every datetime column the session store writes holds **text**.
///
/// The type is the point of the fix: a round-trip-only assertion would pass
/// before it too, because the reader accepted both forms. So each column is
/// checked twice — that it is text, and that the text is exactly what the
/// Python writes.
#[tokio::test]
async fn every_session_datetime_column_is_written_as_text() -> Result<(), Box<dyn Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store.clone());

    create(&sessions, "s1", "alice", INSTANT_SECS).await?;
    sessions.touch("s1", INSTANT_SECS).await?;
    sessions
        .add_message("s1", NewMessage::new("m1", "user", "hello", INSTANT_SECS))
        .await?;

    let conn = store.connect()?;

    // `sessions.created_at` and `sessions.updated_at` come from `create`,
    // `sessions.last_accessed` from `touch`, and `sessions.last_message_at`
    // from the message write.
    for (table, column, key) in [
        ("sessions", "created_at", "s1"),
        ("sessions", "updated_at", "s1"),
        ("sessions", "last_accessed", "s1"),
        ("sessions", "last_message_at", "s1"),
        ("chat_messages", "timestamp", "m1"),
    ] {
        let value = read_column(&conn, table, column, key)?;
        assert_eq!(
            read_storage_class(&conn, table, column, key)?,
            "text",
            "{table}.{column} must hold TEXT: the column is declared DATETIME, whose \
             SQLite affinity is NUMERIC, and a NUMERIC column keeps a value that is \
             not a well-formed number as text"
        );
        assert_eq!(
            python_reader(&value)?,
            INSTANT_MICROS,
            "{table}.{column} must hold the instant the Python would write"
        );
        let Value::Text(text) = &value else {
            unreachable!("the storage class was asserted above");
        };
        assert_eq!(
            text, INSTANT_TEXT,
            "{table}.{column} must hold the SQLAlchemy format verbatim: a space \
             separator, six fractional digits and no timezone marker"
        );
    }
    Ok(())
}

/// The write survives the column's affinity, and the value reads back.
///
/// `DATETIME` is a NUMERIC-affinity column in SQLite: a value that *looks*
/// like a number would be converted to one. The Python's format does not look
/// like a number, so it is kept as text — and this asserts that rather than
/// assuming it.
#[tokio::test]
async fn the_datetime_columns_keep_their_text_through_the_column_affinity()
-> Result<(), Box<dyn Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store.clone());
    create(&sessions, "s1", "alice", INSTANT_SECS).await?;

    let conn = store.connect()?;
    let affinity: String = conn.query_row(
        "SELECT type FROM pragma_table_info('sessions') WHERE name = 'created_at'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        affinity, "DATETIME",
        "the column is declared DATETIME, whose SQLite affinity is NUMERIC"
    );

    let value = read_column(&conn, "sessions", "created_at", "s1")?;
    assert!(
        matches!(value, Value::Text(_)),
        "a NUMERIC-affinity column keeps a value that is not a well-formed number \
         as text, so the Python can read it: {value:?}"
    );
    assert_eq!(
        python_reader(&value)?,
        INSTANT_MICROS,
        "the value the Python reads back is the instant that was written"
    );
    Ok(())
}

/// A session the Python wrote is readable, with the same instant.
#[tokio::test]
async fn a_session_the_python_wrote_is_readable() -> Result<(), Box<dyn Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store.clone());

    let conn = store.connect()?;
    conn.execute(
        "INSERT INTO sessions (id, name, endpoint_url, model, owner, created_at, updated_at)
         VALUES ('s1', 'n', 'http://x/v1', 'm', 'alice', ?1, ?1)",
        params![INSTANT_TEXT],
    )?;
    conn.execute(
        "INSERT INTO chat_messages (id, session_id, role, content, metadata, timestamp)
         VALUES ('m1', 's1', 'user', 'hello', NULL, ?1)",
        params![INSTANT_TEXT],
    )?;
    let message = read_column(&conn, "chat_messages", "timestamp", "m1")?;
    drop(conn);

    let meta = sessions.get("s1").await?.expect("the session exists");
    assert_eq!(
        meta.created.to_bits(),
        INSTANT_SECS.to_bits(),
        "the Python's timestamp must read back as the same instant"
    );
    assert_eq!(
        python_reader(&message)?,
        INSTANT_MICROS,
        "the Python's message timestamp must read back as the same instant"
    );
    Ok(())
}

/// A session this store wrote is readable by the Python's reader.
///
/// The reader is reproduced above, exactly as SQLAlchemy writes it: `strip()`
/// and then `fromisoformat`. A number fails at the `strip()`, which is the
/// defect this fixes.
#[tokio::test]
async fn a_session_this_store_wrote_is_readable_by_the_python() -> Result<(), Box<dyn Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store.clone());
    create(&sessions, "s1", "alice", INSTANT_SECS).await?;

    let conn = store.connect()?;
    let value = read_column(&conn, "sessions", "created_at", "s1")?;
    assert_eq!(
        python_reader(&value)?,
        INSTANT_MICROS,
        "the Python must read the row this store wrote"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// The sweeper's "latest instant"
// ---------------------------------------------------------------------------

/// The sweeper's latest-of-four is the latest **instant**, not the largest
/// string.
///
/// This is the case a SQL `MAX()` gets wrong. SQLite compares a `TEXT` value
/// with a `REAL` one by storage class, and the text always wins — so a `MAX()`
/// over a table that carries rows from two writers returns the text even when
/// the number holds the later instant. The sweep decides what to **delete**,
/// so it has to compare instants.
#[test]
fn the_sweeper_takes_the_latest_instant_not_the_largest_string() -> Result<(), Box<dyn Error>> {
    let (_dir, store) = store()?;
    let conn = store.connect()?;

    // The text is the *earlier* instant; the number is the later one.
    conn.execute(
        "INSERT INTO sessions
            (id, name, endpoint_url, model, owner, created_at, updated_at,
             last_accessed, last_message_at)
         VALUES ('s1', 'n', 'http://x/v1', 'm', 'alice', ?1, ?1, ?2, ?1)",
        params![INSTANT_TEXT, 1_757_941_200.0_f64],
    )?;

    let rows = session_actions::load_rows(&conn, "alice", 1_757_941_200.0)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].last_touched.to_bits(),
        1_757_941_200.0_f64.to_bits(),
        "the number holds the later instant, and a MAX() over mixed types would \
         have returned the text"
    );
    Ok(())
}

/// The latest of the four columns is the latest, whichever column it is.
///
/// The Python checks all four (`session_actions.py:44-48`) and keeps a row if
/// any of them is recent, so the latest of the four is the row's "last
/// touched" instant.
#[test]
fn the_latest_of_the_four_columns_is_the_latest_instant() -> Result<(), Box<dyn Error>> {
    let (_dir, store) = store()?;
    let conn = store.connect()?;

    // `created_at` is the latest of the four here, and the other three are
    // earlier — the case a reader that only looked at the activity columns
    // would get wrong.
    conn.execute(
        "INSERT INTO sessions
            (id, name, endpoint_url, model, owner, created_at, updated_at,
             last_accessed, last_message_at)
         VALUES ('s1', 'n', 'http://x/v1', 'm', 'alice', ?1, ?2, ?2, ?2)",
        params![INSTANT_TEXT, "2025-09-15 11:00:00.000000"],
    )?;

    let rows = session_actions::load_rows(&conn, "alice", INSTANT_SECS)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].last_touched.to_bits(),
        INSTANT_SECS.to_bits(),
        "`created_at` is the latest of the four and must be the row's last touch"
    );
    Ok(())
}

/// A column with no value does not win the comparison.
///
/// `sessions.last_accessed` is nullable, and a row that has never been opened
/// has none. The Python skips an absent value (`if not value: continue`), and
/// the sweep must not read the absence as "touched at the epoch" and then
/// treat the row as the freshest one.
#[test]
fn an_absent_timestamp_does_not_win_the_comparison() -> Result<(), Box<dyn Error>> {
    let (_dir, store) = store()?;
    let conn = store.connect()?;

    conn.execute(
        "INSERT INTO sessions
            (id, name, endpoint_url, model, owner, created_at, updated_at,
             last_accessed, last_message_at)
         VALUES ('s1', 'n', 'http://x/v1', 'm', 'alice', ?1, ?1, NULL, NULL)",
        params![INSTANT_TEXT],
    )?;

    let rows = session_actions::load_rows(&conn, "alice", INSTANT_SECS)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].last_touched.to_bits(),
        INSTANT_SECS.to_bits(),
        "the two absent columns must not count as the epoch"
    );
    Ok(())
}

/// A session the Python wrote is swept on the same rule as one this store
/// wrote.
///
/// The columns hold different storage classes, and the decision must not
/// depend on which one wrote them.
#[test]
fn a_session_the_python_wrote_is_swept_on_the_same_rule() -> Result<(), Box<dyn Error>> {
    let (_dir, store) = store()?;
    let conn = store.connect()?;

    // Written by the Python: text.  Touched two hours ago, so it is past the
    // ten-minute grace window and an empty session is a deletion.
    conn.execute(
        "INSERT INTO sessions
            (id, name, endpoint_url, model, owner, created_at, updated_at,
             last_accessed, last_message_at)
         VALUES ('s1', 'Real work', 'http://x/v1', 'm', 'alice', ?1, ?1, ?1, NULL)",
        params!["2025-09-15 10:00:00.000000"],
    )?;

    let now = 1_757_941_200.0_f64;
    let rows = session_actions::load_rows(&conn, "alice", now)?;
    assert_eq!(rows.len(), 1);
    assert!(
        !session_actions::is_recently_active(rows[0].last_touched, now),
        "a session last touched two hours ago is not recent, whatever wrote it"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// The search
// ---------------------------------------------------------------------------

/// The search reads the text timestamp.
///
/// A reader that asked SQLite for an `f64` would fail on the text with
/// `InvalidColumnType`, and the whole search would be an error — which is
/// what happened to a Python-written database before this change.
#[tokio::test]
async fn a_search_reads_the_text_timestamp() -> Result<(), Box<dyn Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store.clone());
    create(&sessions, "s1", "alice", INSTANT_SECS).await?;

    // A message written by the Python, with the text timestamp.
    let conn = store.connect()?;
    conn.execute(
        "INSERT INTO chat_messages (id, session_id, role, content, metadata, timestamp)
         VALUES ('m1', 's1', 'user', 'we talked about modal jazz', NULL, ?1)",
        params![INSTANT_TEXT],
    )?;
    drop(conn);

    let hits = SessionSearch::new(store)
        .search("modal jazz", &SearchOptions::default())
        .await?;
    assert_eq!(hits.len(), 1, "the Python-written message must be found");
    assert_eq!(
        hits[0].timestamp.map(f64::to_bits),
        Some(INSTANT_SECS.to_bits()),
        "the timestamp must read back as the same instant"
    );
    Ok(())
}

/// The context window is split on instants, not on storage classes.
///
/// A message written by the Python (text) and one written by an earlier build
/// of this store (a number) have to end up on the right sides of the hit,
/// which a comparison in SQL could not do: the text always sorts after the
/// number.
#[tokio::test]
async fn the_context_window_splits_on_instants() -> Result<(), Box<dyn Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store.clone());
    create(&sessions, "s1", "alice", INSTANT_SECS).await?;

    let conn = store.connect()?;
    // The hit, written by the Python.
    conn.execute(
        "INSERT INTO chat_messages (id, session_id, role, content, metadata, timestamp)
         VALUES ('hit', 's1', 'user', 'we talked about modal jazz', NULL, ?1)",
        params![INSTANT_TEXT],
    )?;
    // The neighbour before it, written by an earlier build of this store: a
    // number, and the *later* of the two storage classes in SQLite's order.
    conn.execute(
        "INSERT INTO chat_messages (id, session_id, role, content, metadata, timestamp)
         VALUES ('before', 's1', 'user', 'earlier', NULL, ?1)",
        params![1_757_937_000.0_f64],
    )?;
    // The neighbour after it, also a number.
    conn.execute(
        "INSERT INTO chat_messages (id, session_id, role, content, metadata, timestamp)
         VALUES ('after', 's1', 'user', 'later', NULL, ?1)",
        params![1_757_938_000.0_f64],
    )?;
    drop(conn);

    let hits = SessionSearch::new(store)
        .search("modal jazz", &SearchOptions::default())
        .await?;
    assert_eq!(hits.len(), 1);
    let hit = &hits[0];
    assert_eq!(hit.message_id, "hit");
    assert_eq!(
        hit.context_before.len(),
        1,
        "the earlier message belongs before the hit"
    );
    assert_eq!(hit.context_before[0].message_id, "before");
    assert_eq!(hit.context_after.len(), 1);
    assert_eq!(hit.context_after[0].message_id, "after");
    Ok(())
}
