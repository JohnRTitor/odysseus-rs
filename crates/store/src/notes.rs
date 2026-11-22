//! Notes / checklist persistence.
//!
//! Ports the storage half of `routes/note/note_routes.py` (the canonical module
//! behind the `routes/note_routes.py` shim). The `notes` table itself is part of
//! the baseline schema (`0001_baseline.sql`) generated from the live database.
//!
//! # Ownership is enforced here, not trusted from the caller
//!
//! Every read/write takes an `owner: Option<&str>`. `None` is the documented
//! single-user mode (auth disabled, loopback bypass, unconfigured first run): no
//! filter is applied. `Some(user)` is strict — a row whose `owner` differs,
//! including a NULL/empty (shared) owner, is reported as `NotFound`. Returning a
//! distinct "forbidden" would confirm the row exists, which is the existence
//! oracle `AGENTS.md` §7 forbids.
//!
//! # Synchronous, with IO left to the caller
//!
//! Everything here is a plain `&Connection` operation. Asynchronous callers must
//! go through [`crate::blocking::with_conn`] so a SQLite connection never lives
//! across an `await` (D11). No function in this module starts a thread or reads
//! the wall clock: the caller supplies `now_secs` for timestamps, which keeps
//! route tests deterministic and independent of when they run.

use {
    rusqlite::{Connection, OptionalExtension, Row, params_from_iter, types::Value as SqlValue},
    serde_json::Value,
    thiserror::Error,
};

use crate::{StoreError, datetime};

/// A persisted note, with every column of the `notes` table.
///
/// Timestamps are the raw text SQLAlchemy writes (`YYYY-MM-DD HH:MM:SS.ffffff`);
/// [`Note::to_json`] converts them to the `isoformat()` shape the frontend sees.
#[derive(Debug, Clone)]
pub struct Note {
    /// Primary key (a UUID v4 string).
    pub id: String,
    /// The account that owns the row. `None` is a shared/legacy row.
    pub owner: Option<String>,
    /// Note title.
    pub title: String,
    /// Free-form body.
    pub content: Option<String>,
    /// Checklist items as a JSON string, or `None`.
    pub items: Option<String>,
    /// `"note"` or `"checklist"`.
    pub note_type: String,
    /// Display colour.
    pub color: Option<String>,
    /// Free-form label used by the list filter.
    pub label: Option<String>,
    /// Whether the note is pinned.
    pub pinned: bool,
    /// Whether the note is archived.
    pub archived: bool,
    /// Due date, stored verbatim (ISO text or a natural-language reminder).
    pub due_date: Option<String>,
    /// `"user"` or `"agent"`.
    pub source: String,
    /// The chat session that created the note.
    pub session_id: Option<String>,
    /// Manual ordering position within a list.
    pub sort_order: i64,
    /// Relative path to an uploaded image.
    pub image_url: Option<String>,
    /// Repeat rule: `none`, `daily`, `weekly`, `monthly`, `yearly`.
    pub repeat: String,
    /// JSON classification produced by the note classifier.
    pub ai_classification: Option<String>,
    /// Hash gating re-classification.
    pub ai_content_hash: Option<String>,
    /// The chat session spawned by the note's "Agent" button.
    pub agent_session_id: Option<String>,
    /// Creation timestamp in SQLAlchemy's naive-UTC text form.
    pub created_at: Option<String>,
    /// Last-update timestamp in SQLAlchemy's naive-UTC text form.
    pub updated_at: Option<String>,
}

/// Fields accepted when creating a note.
///
/// Defaults mirror the Pydantic `NoteCreate` model: an omitted title is `""`,
/// an omitted type is `"note"`, and so on. The web request model applies those
/// defaults; this struct just carries the resolved values to the database.
#[derive(Debug, Clone, Default)]
pub struct NewNote {
    /// Note title (`""` when omitted).
    pub title: String,
    /// Free-form body.
    pub content: Option<String>,
    /// Checklist items, already validated as a JSON array by the caller.
    pub items: Option<Value>,
    /// `"note"` or `"checklist"` (`"note"` when omitted).
    pub note_type: String,
    /// Display colour.
    pub color: Option<String>,
    /// Free-form label.
    pub label: Option<String>,
    /// Whether the note is pinned.
    pub pinned: bool,
    /// Due date, stored verbatim.
    pub due_date: Option<String>,
    /// `"user"` or `"agent"` (`"user"` when omitted).
    pub source: String,
    /// The chat session that created the note.
    pub session_id: Option<String>,
    /// Relative image path.
    pub image_url: Option<String>,
    /// Repeat rule (`"none"` when omitted).
    pub repeat: String,
    /// Manual ordering position (`0` when omitted).
    pub sort_order: i64,
}

/// Fields accepted when updating a note.
///
/// `None` means "leave this column alone" for every field, matching the
/// `if body.x is not None` guards in the Python update handler. In particular a
/// JSON `null` for a field is *not* a request to clear it.
#[derive(Debug, Clone, Default)]
pub struct NotePatch {
    /// New title.
    pub title: Option<String>,
    /// New body.
    pub content: Option<String>,
    /// New checklist items (a JSON array).
    pub items: Option<Value>,
    /// New note type.
    pub note_type: Option<String>,
    /// New colour.
    pub color: Option<String>,
    /// New label.
    pub label: Option<String>,
    /// New pinned state.
    pub pinned: Option<bool>,
    /// New archived state.
    pub archived: Option<bool>,
    /// New due date.
    pub due_date: Option<String>,
    /// New image path.
    pub image_url: Option<String>,
    /// New repeat rule.
    pub repeat: Option<String>,
    /// New sort order.
    pub sort_order: Option<i64>,
    /// New agent session id.
    pub agent_session_id: Option<String>,
}

/// A note-store failure.
#[derive(Debug, Error)]
pub enum NoteError {
    /// No note with that id is visible to the caller. Covers an owner mismatch
    /// too, so the two are indistinguishable to the client.
    #[error("Note not found")]
    NotFound,

    /// The note has no checklist items to toggle.
    #[error("Note has no checklist items")]
    NoItems,

    /// The supplied item index is outside the checklist.
    #[error("Item index {index} out of range for {len} items")]
    ItemIndex {
        /// The index the caller supplied.
        index: i64,
        /// The number of items stored.
        len: usize,
    },

    /// A stored `items` value was not valid JSON.
    #[error("Note has malformed checklist items")]
    MalformedItems,

    /// A failure opening or querying SQLite.
    #[error(transparent)]
    Store(#[from] StoreError),

    /// A bare SQLite failure from a prepared statement.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// A checklist value could not be serialised to JSON.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// No entropy was available to mint a note id. A predictable id could
    /// collide and overwrite another user's note, so there is no fallback.
    #[error("no entropy for note id")]
    NoEntropy,
}

/// Synchronous note operations on one connection.
///
/// Construct this inside a [`crate::blocking::with_conn`] closure; the borrow is
/// deliberately short-lived so the connection cannot escape the blocking task.
#[derive(Debug)]
pub struct NoteStore<'conn> {
    conn: &'conn Connection,
}

impl<'conn> NoteStore<'conn> {
    /// Wraps a connection.
    #[must_use]
    pub const fn new(conn: &'conn Connection) -> Self {
        Self { conn }
    }

    /// Creates a note owned by `owner`, returning the stored row.
    ///
    /// `now_secs` is supplied by the caller (an injected clock in the web
    /// layer) so tests do not depend on the wall clock. A UUID v4 id is minted
    /// here rather than by the caller so two concurrent creates cannot collide.
    ///
    /// # Errors
    ///
    /// [`NoteError::NoEntropy`] when the platform cannot supply random bytes, and
    /// [`NoteError::Store`] / [`NoteError::Sqlite`] on a database failure.
    pub fn create(
        &self,
        owner: Option<&str>,
        new: &NewNote,
        now_secs: i64,
    ) -> Result<Note, NoteError> {
        // An empty owner is the documented single-user mode, i.e. no owner.
        let owner = owner.filter(|name| !name.is_empty());
        let id = new_id()?;
        let now = datetime::format_micros(now_secs.saturating_mul(1_000_000));
        let items = new.items.as_ref().map(serde_json::to_string).transpose()?;
        self.conn.execute(
            "INSERT INTO notes (\
                id, owner, title, content, items, note_type, color, label, \
                pinned, archived, due_date, source, session_id, sort_order, \
                image_url, repeat, created_at, updated_at\
             ) VALUES (\
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, \
                ?9, 0, ?10, ?11, ?12, ?13, \
                ?14, ?15, ?16, ?17\
             )",
            rusqlite::params![
                id,
                owner,
                new.title,
                new.content,
                items,
                new.note_type,
                new.color,
                new.label,
                new.pinned,
                new.due_date,
                new.source,
                new.session_id,
                new.sort_order,
                new.image_url,
                new.repeat,
                now,
                now,
            ],
        )?;
        self.get(owner, &id)
    }

    /// Reads one note, or [`NoteError::NotFound`] when it is absent or not the
    /// caller's.
    ///
    /// # Errors
    ///
    /// See [`NoteError`]. A mismatched owner is deliberately the same error as a
    /// missing row.
    pub fn get(&self, owner: Option<&str>, id: &str) -> Result<Note, NoteError> {
        let owner = owner.filter(|name| !name.is_empty());
        let note = self
            .conn
            .query_row("SELECT * FROM notes WHERE id = ?1", [id], map_note)
            .optional()?
            .ok_or(NoteError::NotFound)?;
        visible(owner, &note)?;
        Ok(note)
    }

    /// Lists notes, owner-scoped, with the Python handler's filters and ordering.
    ///
    /// `archived: None` means "active notes only" (the default view);
    /// `Some(true)` lists archived notes ordered by most-recently-updated.
    /// Every caller-supplied value reaches SQLite through a bound parameter.
    ///
    /// # Errors
    ///
    /// [`NoteError::Sqlite`] on a query failure.
    pub fn list(
        &self,
        owner: Option<&str>,
        archived: Option<bool>,
        label: Option<&str>,
    ) -> Result<Vec<Note>, NoteError> {
        let owner = owner.filter(|name| !name.is_empty());
        let mut sql = String::from("SELECT * FROM notes WHERE 1 = 1");
        let mut params: Vec<SqlValue> = Vec::new();
        if let Some(owner) = owner {
            sql.push_str(" AND owner = ?");
            params.push(SqlValue::Text(owner.to_owned()));
        }
        match archived {
            Some(true) => sql.push_str(" AND archived = 1"),
            Some(false) | None => sql.push_str(" AND archived = 0"),
        }
        if let Some(label) = label {
            sql.push_str(" AND label = ?");
            params.push(SqlValue::Text(label.to_owned()));
        }
        if archived == Some(true) {
            sql.push_str(" ORDER BY updated_at DESC");
        } else {
            sql.push_str(" ORDER BY pinned DESC, sort_order ASC, updated_at DESC");
        }

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), map_note)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(NoteError::from)
    }

    /// Applies a patch to one note, returning the updated row.
    ///
    /// `now_secs` refreshes `updated_at`; `created_at` is never touched.
    ///
    /// # Errors
    ///
    /// [`NoteError::NotFound`] on a missing/mismatched row, or a database failure.
    pub fn update(
        &self,
        owner: Option<&str>,
        id: &str,
        patch: &NotePatch,
        now_secs: i64,
    ) -> Result<Note, NoteError> {
        let mut note = self.get(owner, id)?;
        if let Some(title) = &patch.title {
            note.title.clone_from(title);
        }
        if let Some(content) = &patch.content {
            note.content = Some(content.clone());
        }
        if let Some(items) = &patch.items {
            note.items = Some(serde_json::to_string(items)?);
        }
        if let Some(note_type) = &patch.note_type {
            note.note_type.clone_from(note_type);
        }
        if let Some(color) = &patch.color {
            note.color = Some(color.clone());
        }
        if let Some(label) = &patch.label {
            note.label = Some(label.clone());
        }
        if let Some(pinned) = patch.pinned {
            note.pinned = pinned;
        }
        if let Some(archived) = patch.archived {
            note.archived = archived;
        }
        if let Some(due_date) = &patch.due_date {
            note.due_date = Some(due_date.clone());
        }
        if let Some(image_url) = &patch.image_url {
            note.image_url = Some(image_url.clone());
        }
        if let Some(repeat) = &patch.repeat {
            note.repeat.clone_from(repeat);
        }
        if let Some(sort_order) = patch.sort_order {
            note.sort_order = sort_order;
        }
        if let Some(agent_session_id) = &patch.agent_session_id {
            note.agent_session_id = Some(agent_session_id.clone());
        }

        let now = datetime::format_micros(now_secs.saturating_mul(1_000_000));
        self.conn.execute(
            "UPDATE notes SET title = ?1, content = ?2, items = ?3, note_type = ?4, \
                color = ?5, label = ?6, pinned = ?7, archived = ?8, due_date = ?9, \
                image_url = ?10, repeat = ?11, sort_order = ?12, agent_session_id = ?13, \
                updated_at = ?14 WHERE id = ?15",
            rusqlite::params![
                note.title,
                note.content,
                note.items,
                note.note_type,
                note.color,
                note.label,
                note.pinned,
                note.archived,
                note.due_date,
                note.image_url,
                note.repeat,
                note.sort_order,
                note.agent_session_id,
                now,
                id,
            ],
        )?;
        self.get(owner, id)
    }

    /// Deletes one note the caller owns.
    ///
    /// # Errors
    ///
    /// [`NoteError::NotFound`] on a missing/mismatched row, or a database failure.
    pub fn delete(&self, owner: Option<&str>, id: &str) -> Result<(), NoteError> {
        self.get(owner, id)?;
        self.conn.execute("DELETE FROM notes WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Flips `pinned`, returning the new value.
    ///
    /// # Errors
    ///
    /// [`NoteError::NotFound`] on a missing/mismatched row, or a database failure.
    pub fn toggle_pin(&self, owner: Option<&str>, id: &str) -> Result<bool, NoteError> {
        let mut note = self.get(owner, id)?;
        note.pinned = !note.pinned;
        self.set_flag(id, "pinned", note.pinned)?;
        Ok(note.pinned)
    }

    /// Flips `archived`, returning the new value.
    ///
    /// # Errors
    ///
    /// [`NoteError::NotFound`] on a missing/mismatched row, or a database failure.
    pub fn toggle_archive(&self, owner: Option<&str>, id: &str) -> Result<bool, NoteError> {
        let mut note = self.get(owner, id)?;
        note.archived = !note.archived;
        self.set_flag(id, "archived", note.archived)?;
        Ok(note.archived)
    }

    /// Flips the `done` flag on one checklist item and returns the full list.
    ///
    /// # Errors
    ///
    /// [`NoteError::NoItems`] when there are no checklist items,
    /// [`NoteError::MalformedItems`] when the stored JSON is not an array,
    /// [`NoteError::ItemIndex`] when `index` is out of range, and
    /// [`NoteError::NotFound`] on a missing/mismatched note.
    pub fn toggle_item(
        &self,
        owner: Option<&str>,
        id: &str,
        index: i64,
    ) -> Result<Vec<Value>, NoteError> {
        let note = self.get(owner, id)?;
        let raw = note
            .items
            .filter(|s| !s.is_empty())
            .ok_or(NoteError::NoItems)?;
        let mut items: Vec<Value> =
            serde_json::from_str(&raw).map_err(|_| NoteError::MalformedItems)?;
        let len = items.len();
        let len_i64 = i64::try_from(len).unwrap_or(i64::MAX);
        if index < 0 || index >= len_i64 {
            return Err(NoteError::ItemIndex { index, len });
        }
        let position = usize::try_from(index).map_err(|_| NoteError::ItemIndex { index, len })?;
        let slot = &mut items[position];
        let done = Self::py_truthy(slot.get("done"));
        if let Some(object) = slot.as_object_mut() {
            object.insert(String::from("done"), Value::Bool(!done));
        } else {
            return Err(NoteError::MalformedItems);
        }
        let serialised = serde_json::to_string(&items)?;
        self.conn.execute(
            "UPDATE notes SET items = ?1 WHERE id = ?2",
            rusqlite::params![serialised, id],
        )?;
        Ok(items)
    }

    fn py_truthy(value: Option<&Value>) -> bool {
        match value {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
            Some(Value::String(text)) => !text.is_empty(),
            Some(Value::Array(items)) => !items.is_empty(),
            Some(Value::Object(fields)) => !fields.is_empty(),
        }
    }

    /// Sets `sort_order = i` for each id in the order supplied, ignoring ids the
    /// caller may not touch. Returns the number of ids supplied (the Python's
    /// `count` is `len(ids)`, not the number of rows changed).
    ///
    /// # Errors
    ///
    /// [`NoteError::Sqlite`] on a query failure.
    pub fn reorder(
        &self,
        owner: Option<&str>,
        ids: &[String],
        allow_null_owner: bool,
    ) -> Result<usize, NoteError> {
        let owner = owner.filter(|name| !name.is_empty());
        let mut stmt = self.conn.prepare(if owner.is_some() && allow_null_owner {
            "UPDATE notes SET sort_order = ?1 WHERE id = ?2 AND (owner = ?3 OR owner IS NULL)"
        } else if owner.is_some() {
            "UPDATE notes SET sort_order = ?1 WHERE id = ?2 AND owner = ?3"
        } else {
            "UPDATE notes SET sort_order = ?1 WHERE id = ?2"
        })?;
        for (position, id) in ids.iter().enumerate() {
            let order = i64::try_from(position).unwrap_or(i64::MAX);
            match owner {
                Some(owner) if allow_null_owner => {
                    stmt.execute(rusqlite::params![order, id, owner])?;
                }
                Some(owner) => {
                    stmt.execute(rusqlite::params![order, id, owner])?;
                }
                None => {
                    stmt.execute(rusqlite::params![order, id])?;
                }
            }
        }
        Ok(ids.len())
    }

    /// Writes a single boolean column. `column` is always a static literal from
    /// this module, never caller text.
    fn set_flag(&self, id: &str, column: &str, value: bool) -> Result<(), NoteError> {
        let sql = format!("UPDATE notes SET {column} = ?1 WHERE id = ?2");
        self.conn.execute(&sql, rusqlite::params![value, id])?;
        Ok(())
    }
}

/// Whether a row is visible to `owner`, using the Python's strict comparison.
///
/// An empty `owner` is single-user mode and sees everything. Otherwise the row
/// must carry exactly that owner — a NULL/empty owner is *not* shared with a
/// signed-in caller.
fn visible(owner: Option<&str>, note: &Note) -> Result<(), NoteError> {
    match owner {
        None => Ok(()),
        Some(owner) if note.owner.as_deref() == Some(owner) && !owner.is_empty() => Ok(()),
        Some(_) => Err(NoteError::NotFound),
    }
}

/// Maps one `notes` row into [`Note`].
fn map_note(row: &Row<'_>) -> std::result::Result<Note, rusqlite::Error> {
    Ok(Note {
        id: row.get("id")?,
        owner: row.get("owner")?,
        title: row.get::<_, Option<String>>("title")?.unwrap_or_default(),
        content: row.get("content")?,
        items: row.get("items")?,
        note_type: row
            .get::<_, Option<String>>("note_type")?
            .unwrap_or_else(|| String::from("note")),
        color: row.get("color")?,
        label: row.get("label")?,
        pinned: row.get::<_, Option<i64>>("pinned")?.unwrap_or(0) != 0,
        archived: row.get::<_, Option<i64>>("archived")?.unwrap_or(0) != 0,
        due_date: row.get("due_date")?,
        source: row
            .get::<_, Option<String>>("source")?
            .unwrap_or_else(|| String::from("user")),
        session_id: row.get("session_id")?,
        sort_order: row.get::<_, Option<i64>>("sort_order")?.unwrap_or(0),
        image_url: row.get("image_url")?,
        repeat: row
            .get::<_, Option<String>>("repeat")?
            .unwrap_or_else(|| String::from("none")),
        ai_classification: row.get("ai_classification")?,
        ai_content_hash: row.get("ai_content_hash")?,
        agent_session_id: row.get("agent_session_id")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

/// Mints a UUID v4, failing closed when there is no entropy.
fn new_id() -> Result<String, NoteError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| NoteError::NoEntropy)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    ))
}

impl Note {
    /// Serialises a note to the shape `_note_to_dict` returns to the frontend.
    ///
    /// Stored JSON strings (`items`, `ai_classification`) are parsed and emitted
    /// as JSON values; a malformed or empty value becomes `null`, matching the
    /// Python's `try/except` guards. Naive-UTC timestamps get the `T` separator
    /// `datetime.isoformat()` produces.
    #[must_use]
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "id": self.id,
            "owner": self.owner,
            "title": self.title,
            "content": self.content,
            "items": parse_json_field(self.items.as_deref()),
            "note_type": self.note_type,
            "color": self.color,
            "label": self.label,
            "pinned": self.pinned,
            "archived": self.archived,
            "due_date": self.due_date,
            "source": self.source,
            "session_id": self.session_id,
            "sort_order": self.sort_order,
            "image_url": self.image_url,
            "repeat": if self.repeat.is_empty() { "none" } else { &self.repeat },
            "ai_classification": parse_json_field(self.ai_classification.as_deref()),
            "ai_content_hash": self.ai_content_hash,
            "agent_session_id": self.agent_session_id,
            "created_at": isoformat(self.created_at.as_deref()),
            "updated_at": isoformat(self.updated_at.as_deref()),
        })
    }
}

/// Parses a stored JSON string, mapping absence/empty/malformed to `null`.
fn parse_json_field(raw: Option<&str>) -> Value {
    raw.filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null)
}

/// Turns SQLAlchemy's `YYYY-MM-DD HH:MM:SS.ffffff` into the `isoformat()` string
/// the Python handler emits. A `None` timestamp stays `null`.
fn isoformat(raw: Option<&str>) -> Value {
    raw.map_or(Value::Null, |text| {
        let text = text.replacen(' ', "T", 1);
        // Python's `datetime.isoformat()` omits the fractional part when the
        // microseconds are zero.
        let text = text.strip_suffix(".000000").unwrap_or(&text).to_owned();
        Value::String(text)
    })
}

#[cfg(test)]
mod tests {
    use {super::*, crate::Store, serde_json::json, std::path::PathBuf};

    const NOW: i64 = 1_781_000_000;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(PathBuf::from(dir.path()).join("app.db"));
        store.migrate().expect("migrate");
        (dir, store)
    }

    fn new_note(title: &str) -> NewNote {
        NewNote {
            title: String::from(title),
            note_type: String::from("note"),
            source: String::from("user"),
            repeat: String::from("none"),
            ..NewNote::default()
        }
    }

    #[test]
    fn create_round_trips_every_written_value() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let notes = NoteStore::new(&conn);
        let created = notes
            .create(
                Some("alice"),
                &NewNote {
                    title: String::from("Buy milk"),
                    content: Some(String::from("two bottles")),
                    items: Some(json!([{"text": "milk", "done": false}])),
                    note_type: String::from("checklist"),
                    color: Some(String::from("red")),
                    label: Some(String::from("errands")),
                    pinned: true,
                    due_date: Some(String::from("2026-06-08T09:00:00")),
                    source: String::from("user"),
                    session_id: Some(String::from("sess-1")),
                    image_url: Some(String::from("/uploads/x.png")),
                    repeat: String::from("weekly"),
                    sort_order: 7,
                },
                NOW,
            )
            .expect("create");

        assert_eq!(created.owner.as_deref(), Some("alice"));
        assert_eq!(created.title, "Buy milk");
        assert_eq!(created.content.as_deref(), Some("two bottles"));
        assert_eq!(created.note_type, "checklist");
        assert_eq!(created.color.as_deref(), Some("red"));
        assert_eq!(created.label.as_deref(), Some("errands"));
        assert!(created.pinned);
        assert!(!created.archived);
        assert_eq!(created.due_date.as_deref(), Some("2026-06-08T09:00:00"));
        assert_eq!(created.source, "user");
        assert_eq!(created.session_id.as_deref(), Some("sess-1"));
        assert_eq!(created.sort_order, 7);
        assert_eq!(created.image_url.as_deref(), Some("/uploads/x.png"));
        assert_eq!(created.repeat, "weekly");
        assert!(created.created_at.is_some());
        assert_eq!(created.created_at, created.updated_at);

        let wire = created.to_json();
        assert_eq!(wire["id"], json!(created.id));
        assert_eq!(wire["items"], json!([{"text": "milk", "done": false}]));
        assert_eq!(wire["sort_order"], json!(7));
        assert_eq!(wire["repeat"], json!("weekly"));
        assert_eq!(wire["ai_classification"], Value::Null);
        let created_iso = wire["created_at"].as_str().expect("created_at string");
        assert!(
            created_iso.contains('T'),
            "isoformat uses a T separator: {created_iso}"
        );
    }

    /// Due dates are opaque strings in the CRUD layer, exactly as in the Python
    /// routes. The reminder scanner is what parses them later, so persistence
    /// must not normalise or reject any shape the caller provides. These are the
    /// shapes the Python tests exercise; pinning them here catches a store that
    /// "helpfully" reformats a value and stops the reminder from ever firing.
    #[test]
    fn due_dates_round_trip_verbatim_across_edge_shapes() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let notes = NoteStore::new(&conn);
        for due in [
            "2026-06-08T09:00:00",
            "2026-06-08T09:00:00Z",
            "2026-06-08T09:00:00+00:00",
            "2026-06-08 09:00:00",
            "3pm today",
            "11pm today",
            "9am tomorrow",
            "2:30pm tomorrow",
            "today at 3pm",
            "",
        ] {
            let created = notes
                .create(
                    Some("alice"),
                    &NewNote {
                        due_date: Some(String::from(due)),
                        ..new_note("due")
                    },
                    NOW,
                )
                .expect("create");
            assert_eq!(
                created.due_date.as_deref(),
                Some(due),
                "due_date must survive unchanged: {due}"
            );
            assert_eq!(
                notes
                    .get(Some("alice"), &created.id)
                    .expect("get")
                    .due_date
                    .as_deref(),
                Some(due)
            );
        }
    }

    #[test]
    fn owner_isolation_hides_every_other_users_row_as_not_found() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let notes = NoteStore::new(&conn);
        let alice = notes
            .create(Some("alice"), &new_note("mine"), NOW)
            .expect("create");

        assert!(matches!(
            notes.get(Some("bob"), &alice.id),
            Err(NoteError::NotFound)
        ));
        assert!(matches!(
            notes.update(Some("bob"), &alice.id, &NotePatch::default(), NOW),
            Err(NoteError::NotFound)
        ));
        assert!(matches!(
            notes.delete(Some("bob"), &alice.id),
            Err(NoteError::NotFound)
        ));
        assert!(matches!(
            notes.toggle_pin(Some("bob"), &alice.id),
            Err(NoteError::NotFound)
        ));
        // The delete above failed, so alice still has her note.
        assert!(notes.get(Some("alice"), &alice.id).is_ok());

        // A shared/legacy NULL-owner row is nobody's once a user is signed in.
        conn.execute(
            "INSERT INTO notes (id, owner, title, created_at, updated_at) VALUES ('shared', NULL, 'x', ?1, ?1)",
            ["2026-01-01 00:00:00.000000"],
        )
        .expect("insert shared");
        assert!(matches!(
            notes.get(Some("alice"), "shared"),
            Err(NoteError::NotFound)
        ));
        // Single-user mode still sees it.
        assert!(notes.get(None, "shared").is_ok());
    }

    #[test]
    fn list_filters_by_owner_and_archived_without_leaking_rows() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let notes = NoteStore::new(&conn);
        notes
            .create(Some("alice"), &new_note("a-active"), NOW)
            .expect("a");
        notes
            .create(Some("alice"), &new_note("b-active"), NOW)
            .expect("b");
        let archived = notes
            .create(Some("alice"), &new_note("c-archived"), NOW)
            .expect("c");
        notes
            .create(Some("bob"), &new_note("d-bob"), NOW)
            .expect("d");

        notes
            .update(
                Some("alice"),
                &archived.id,
                &NotePatch {
                    archived: Some(true),
                    ..NotePatch::default()
                },
                NOW,
            )
            .expect("archive");

        let active = notes.list(Some("alice"), None, None).expect("active");
        assert_eq!(
            active.len(),
            2,
            "bob's row and the archived row must be absent"
        );
        assert!(
            active
                .iter()
                .all(|n| n.title.starts_with("a-") || n.title.starts_with("b-"))
        );

        let archived_list = notes
            .list(Some("alice"), Some(true), None)
            .expect("archived");
        assert_eq!(archived_list.len(), 1);
        assert_eq!(archived_list[0].id, archived.id);

        // Single-user mode has no owner filter.
        assert_eq!(notes.list(None, None, None).expect("all").len(), 3);
    }

    #[test]
    fn toggle_item_uses_python_truthiness_and_isoformat_omits_zero_fraction() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let notes = NoteStore::new(&conn);
        let mut note = new_note("items");
        note.items = Some(json!([{"text":"x","done":1}]));
        let created = notes.create(Some("alice"), &note, NOW).expect("create");
        let after = notes
            .toggle_item(Some("alice"), &created.id, 0)
            .expect("toggle");
        assert_eq!(after[0]["done"], Value::Bool(false));
        let view = created.to_json();
        assert!(
            view["created_at"]
                .as_str()
                .is_some_and(|text| !text.contains(".000000"))
        );
    }

    #[test]
    fn list_order_is_pinned_then_sort_order_then_recency() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let notes = NoteStore::new(&conn);
        let mut plain = new_note("plain");
        plain.sort_order = 5;
        let mut early = new_note("early");
        early.sort_order = 1;
        let mut pinned = new_note("pinned");
        pinned.pinned = true;
        pinned.sort_order = 9;
        for new in [plain, early, pinned] {
            notes.create(Some("alice"), &new, NOW).expect("create");
        }
        let listed = notes.list(Some("alice"), None, None).expect("list");
        let titles: Vec<&str> = listed.iter().map(|note| note.title.as_str()).collect();
        assert_eq!(titles, vec!["pinned", "early", "plain"]);
    }

    #[test]
    fn update_only_changes_supplied_fields() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let notes = NoteStore::new(&conn);
        let note = notes
            .create(
                Some("alice"),
                &NewNote {
                    content: Some(String::from("original")),
                    ..new_note("title")
                },
                NOW,
            )
            .expect("create");

        let updated = notes
            .update(
                Some("alice"),
                &note.id,
                &NotePatch {
                    pinned: Some(true),
                    ..NotePatch::default()
                },
                NOW + 5,
            )
            .expect("update");
        assert_eq!(updated.title, "title", "absent title must be preserved");
        assert_eq!(updated.content.as_deref(), Some("original"));
        assert!(updated.pinned);
    }

    #[test]
    fn toggles_and_item_toggle_behave_like_the_python_routes() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let notes = NoteStore::new(&conn);
        let note = notes
            .create(
                Some("alice"),
                &NewNote {
                    items: Some(json!([
                        {"text": "one", "done": false},
                        {"text": "two", "done": true}
                    ])),
                    ..new_note("items")
                },
                NOW,
            )
            .expect("create");

        assert!(notes.toggle_pin(Some("alice"), &note.id).expect("pin"));
        assert!(!notes.toggle_pin(Some("alice"), &note.id).expect("unpin"));
        assert!(
            notes
                .toggle_archive(Some("alice"), &note.id)
                .expect("archive")
        );

        let toggled = notes
            .toggle_item(Some("alice"), &note.id, 0)
            .expect("toggle item");
        assert_eq!(toggled[0]["done"], json!(true));
        assert_eq!(toggled[1]["done"], json!(true));
        let toggled = notes
            .toggle_item(Some("alice"), &note.id, 1)
            .expect("toggle item");
        assert_eq!(toggled[1]["done"], json!(false));

        assert!(matches!(
            notes.toggle_item(Some("alice"), &note.id, 2),
            Err(NoteError::ItemIndex { index: 2, len: 2 })
        ));
        assert!(matches!(
            notes.toggle_item(Some("alice"), &note.id, -1),
            Err(NoteError::ItemIndex { index: -1, .. })
        ));
    }

    #[test]
    fn reorder_is_owner_scoped_and_reports_the_requested_count() {
        let (_dir, store) = store();
        let conn = store.connect().expect("connect");
        let notes = NoteStore::new(&conn);
        let a = notes.create(Some("alice"), &new_note("a"), NOW).expect("a");
        let b = notes.create(Some("alice"), &new_note("b"), NOW).expect("b");
        let bob = notes
            .create(Some("bob"), &new_note("bob"), NOW)
            .expect("bob");

        let count = notes
            .reorder(
                Some("alice"),
                &[b.id.clone(), a.id.clone(), bob.id.clone()],
                false,
            )
            .expect("reorder");
        assert_eq!(count, 3, "count is len(ids), not rows changed");
        assert_eq!(notes.get(Some("alice"), &b.id).expect("b").sort_order, 0);
        assert_eq!(notes.get(Some("alice"), &a.id).expect("a").sort_order, 1);
        assert_eq!(
            notes.get(Some("bob"), &bob.id).expect("bob").sort_order,
            0,
            "bob's row untouched"
        );
    }
}
