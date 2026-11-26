//! The session operations the web layer was standing in for, and
//! `ensure_task_session` (T0208).
//!
//! Four of these used to live in `crates/web/src/routes/sessions.rs` as a
//! `store_gap` module — a second copy of a query in the transport layer, which
//! is how the two drift apart. They are here now, in the crate that owns the
//! schema.
//!
//! # The owner filter is the point
//!
//! Every operation here takes an owner and applies the filter **in SQL**. The
//! tests below do not check that the filter exists; they check that another
//! owner's row is *unreachable* — a read returns nothing, a write changes
//! nothing, and the row itself is untouched.
//!
//! # The Python is the specification
//!
//! Each operation names the Python it ports. Where the web layer's `store_gap`
//! and the Python disagreed, the Python won; the differences are called out in
//! the store's own documentation and in the report that came with this change.
//!
//! No test sleeps: every timestamp is passed in, so the suite is instant and
//! deterministic (AGENTS.md §11). `Result` and `?` rather than `expect` —
//! `clippy.toml`'s `allow-expect-in-tests` covers `#[cfg(test)]` modules, not
//! `crates/*/tests/`, and the `expect`s that remain are assertions about
//! values rather than about I/O.

use odysseus_store::{
    Store, datetime,
    sessions::{NewMessage, NewSession, SessionStore},
};

/// A store over a fresh temp database with the baseline applied.
fn store() -> Result<(tempfile::TempDir, Store), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path().join("app.db"));
    store.migrate()?;
    Ok((dir, store))
}

/// Creates a session with a fixed timestamp.
async fn create(
    sessions: &SessionStore,
    id: &str,
    owner: &str,
    now: f64,
) -> Result<(), Box<dyn std::error::Error>> {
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

// ---------------------------------------------------------------------------
// The transcript reader
// ---------------------------------------------------------------------------

/// The transcript is the session's messages, oldest first.
///
/// The Python's export writes `session.history` in order
/// (`routes/session_routes.py:864`), and the history is hydrated from the
/// database ordered by timestamp (`core/session_manager.py:173-176`).
#[tokio::test]
async fn the_transcript_is_the_messages_oldest_first() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store);
    create(&sessions, "s1", "alice", 1_000.0).await?;

    for (n, role) in ["user", "assistant", "user"].into_iter().enumerate() {
        sessions
            .add_message(
                "s1",
                NewMessage::new(
                    format!("m{n}"),
                    role,
                    format!("body {n}"),
                    1_000.0 + f64::from(u16::try_from(n).unwrap_or(u16::MAX)),
                ),
            )
            .await?;
    }

    let transcript = sessions.read_transcript("s1", "alice").await?;
    assert_eq!(transcript.len(), 3);
    assert_eq!(transcript[0].role.as_ref(), "user");
    assert_eq!(transcript[0].content.as_ref(), "body 0");
    assert_eq!(transcript[2].content.as_ref(), "body 2");
    Ok(())
}

/// Another owner's transcript is unreachable, not merely filtered out.
///
/// This is the test the transport layer's version could not have: it read the
/// transcript with no owner at all and relied on the route's own check.
#[tokio::test]
async fn another_owners_transcript_is_unreachable() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store);
    create(&sessions, "theirs", "bob", 1_000.0).await?;
    sessions
        .add_message("theirs", NewMessage::new("m1", "user", "secret", 1_100.0))
        .await?;

    let transcript = sessions.read_transcript("theirs", "alice").await?;
    assert!(
        transcript.is_empty(),
        "alice must not read bob's transcript, not even its length"
    );
    Ok(())
}

/// An empty owner means every owner, the same rule `list` uses.
#[tokio::test]
async fn an_empty_owner_reads_every_transcript() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store);
    create(&sessions, "s1", "alice", 1_000.0).await?;
    sessions
        .add_message("s1", NewMessage::new("m1", "user", "hello", 1_100.0))
        .await?;

    let transcript = sessions.read_transcript("s1", "").await?;
    assert_eq!(transcript.len(), 1);
    Ok(())
}

// ---------------------------------------------------------------------------
// The PATCH fields
// ---------------------------------------------------------------------------

/// A folder is set, and `None` clears it.
///
/// The Python writes `db_session.folder = folder if folder else None`
/// (`routes/session_routes.py:520-527`).
#[tokio::test]
async fn a_folder_is_set_and_cleared() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store);
    create(&sessions, "s1", "alice", 1_000.0).await?;

    let changed = sessions
        .set_folder("s1", "alice", Some("work"), 2_000.0)
        .await?;
    assert_eq!(changed, 1, "the row must be written");
    let meta = sessions.get("s1").await?.expect("the session exists");
    assert_eq!(meta.folder.as_ref(), "work");

    let changed = sessions.set_folder("s1", "alice", None, 3_000.0).await?;
    assert_eq!(changed, 1);
    let meta = sessions.get("s1").await?.expect("the session exists");
    assert_eq!(meta.folder.as_ref(), "", "clearing leaves the column empty");
    Ok(())
}

/// Another owner's folder cannot be written.
///
/// The write reports **zero** rows changed rather than pretending it worked:
/// a `PATCH` that silently ignored its field is a silent failure.
#[tokio::test]
async fn another_owners_folder_cannot_be_written() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store);
    create(&sessions, "theirs", "bob", 1_000.0).await?;

    let changed = sessions
        .set_folder("theirs", "alice", Some("mine"), 2_000.0)
        .await?;
    assert_eq!(changed, 0, "alice must not write bob's folder");
    let meta = sessions.get("theirs").await?.expect("the session exists");
    assert_eq!(meta.folder.as_ref(), "", "the row must be untouched");
    Ok(())
}

/// The model and the endpoint are written together.
///
/// The Python writes both in one commit (`routes/session_routes.py:555-568`).
#[tokio::test]
async fn the_model_and_the_endpoint_are_written_together() -> Result<(), Box<dyn std::error::Error>>
{
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store);
    create(&sessions, "s1", "alice", 1_000.0).await?;

    let changed = sessions
        .set_model_and_endpoint("s1", "alice", "qwen3", "http://127.0.0.1:8080/v1", 2_000.0)
        .await?;
    assert_eq!(changed, 1);
    let meta = sessions.get("s1").await?.expect("the session exists");
    assert_eq!(meta.model.as_ref(), "qwen3");
    assert_eq!(meta.endpoint_url.as_ref(), "http://127.0.0.1:8080/v1");
    Ok(())
}

/// Switching the endpoint drops the old endpoint's credential.
///
/// The Python's `PATCH` writes `db_session.headers = session.headers or {}` in
/// the same commit as the new endpoint (`routes/session_routes.py:562`), where
/// `session.headers` is `build_headers(new_key, new_base)` or `{}`. The old
/// endpoint's credential must not survive the switch — it would be sent to a
/// host the user did not choose.
#[tokio::test]
async fn switching_the_endpoint_drops_the_old_credential() -> Result<(), Box<dyn std::error::Error>>
{
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store.clone());
    create(&sessions, "s1", "alice", 1_000.0).await?;

    let headers = serde_json::json!({"Authorization": "Bearer old-key"});
    let changed = sessions
        .set_headers("s1", "alice", &headers, 2_000.0)
        .await?;
    assert_eq!(changed, 1);

    sessions
        .set_model_and_endpoint("s1", "alice", "qwen3", "http://127.0.0.1:8080/v1", 3_000.0)
        .await?;

    let stored: String =
        store
            .connect()?
            .query_row("SELECT headers FROM sessions WHERE id = 's1'", [], |row| {
                row.get(0)
            })?;
    assert_eq!(
        stored, "{}",
        "the old endpoint's credential must not outlive the switch"
    );
    Ok(())
}

/// Another owner's session cannot be repointed.
#[tokio::test]
async fn another_owners_session_cannot_be_repointed() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store);
    create(&sessions, "theirs", "bob", 1_000.0).await?;

    let changed = sessions
        .set_model_and_endpoint("theirs", "alice", "evil", "http://evil/v1", 2_000.0)
        .await?;
    assert_eq!(changed, 0);
    let meta = sessions.get("theirs").await?.expect("the session exists");
    assert_eq!(meta.model.as_ref(), "llama3", "the row must be untouched");
    Ok(())
}

/// The headers are stored as JSON, and only for the owner.
#[tokio::test]
async fn the_headers_are_stored_as_json() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store.clone());
    create(&sessions, "s1", "alice", 1_000.0).await?;
    create(&sessions, "theirs", "bob", 1_000.0).await?;

    let headers = serde_json::json!({"Authorization": "Bearer secret", "X-Trace": "1"});
    let changed = sessions
        .set_headers("s1", "alice", &headers, 2_000.0)
        .await?;
    assert_eq!(changed, 1);

    let stored: String =
        store
            .connect()?
            .query_row("SELECT headers FROM sessions WHERE id = 's1'", [], |row| {
                row.get(0)
            })?;
    let parsed: serde_json::Value = serde_json::from_str(&stored)?;
    assert_eq!(parsed["Authorization"], "Bearer secret");
    assert_eq!(parsed["X-Trace"], "1");

    let changed = sessions
        .set_headers("theirs", "alice", &headers, 3_000.0)
        .await?;
    assert_eq!(changed, 0, "alice must not write bob's headers");
    Ok(())
}

// ---------------------------------------------------------------------------
// The enriched list item
// ---------------------------------------------------------------------------

/// The list item carries the token total and the two flags.
///
/// The Python's list route reads them in three more queries
/// (`routes/session_routes.py:302`, `:317-330`); here they come from the same
/// statement as the metadata.
#[tokio::test]
async fn the_list_item_carries_the_tokens_and_the_flags() -> Result<(), Box<dyn std::error::Error>>
{
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store.clone());
    create(&sessions, "s1", "alice", 1_000.0).await?;

    let conn = store.connect()?;
    conn.execute(
        "UPDATE sessions
            SET total_input_tokens = 120, total_output_tokens = 30
          WHERE id = 's1'",
        [],
    )?;
    conn.execute(
        "INSERT INTO documents (id, title, current_content, is_active, owner, session_id, created_at, updated_at)
         VALUES ('d1', 't', 'body', 1, 'alice', 's1', 0, 0)",
        [],
    )?;
    conn.execute(
        "INSERT INTO documents (id, title, current_content, is_active, owner, session_id, created_at, updated_at)
         VALUES ('d2', 't', 'body', 1, 'alice', 's1', 0, 0)",
        [],
    )?;
    conn.execute(
        "UPDATE documents SET current_content = '' WHERE id = 'd2'",
        [],
    )?;
    conn.execute(
        "INSERT INTO gallery_images (id, filename, prompt, session_id, owner, created_at, updated_at)
         VALUES ('g1', 'pic.png', 'a cat', 's1', 'alice', 0, 0)",
        [],
    )?;
    drop(conn);

    let items = sessions.list_enriched("alice").await?;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].meta.id.as_ref(), "s1");
    assert_eq!(
        items[0].total_tokens, 150,
        "input and output tokens are summed"
    );
    assert!(
        items[0].has_documents,
        "an active document with content counts"
    );
    assert!(items[0].has_images, "a gallery image counts");
    Ok(())
}

/// A document with no content does not count.
///
/// The Python filters on `Document.current_content != None` **and**
/// `func.trim(Document.current_content) != ""` (`routes/session_routes.py:319-322`),
/// so an empty document is not a document for this flag.
#[tokio::test]
async fn an_empty_document_does_not_count() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store.clone());
    create(&sessions, "s1", "alice", 1_000.0).await?;

    let conn = store.connect()?;
    conn.execute(
        "INSERT INTO documents (id, title, current_content, is_active, owner, created_at, updated_at)
         VALUES ('d1', 't', '   ', 1, 'alice', 0, 0)",
        [],
    )?;
    conn.execute("UPDATE documents SET session_id = 's1' WHERE id = 'd1'", [])?;
    drop(conn);

    let items = sessions.list_enriched("alice").await?;
    assert_eq!(items.len(), 1);
    assert!(
        !items[0].has_documents,
        "a whitespace-only document is not content"
    );
    Ok(())
}

/// Another owner's document does not make a session look as though it has one.
///
/// The Python reaches the documents through `owner_filter`
/// (`routes/session_routes.py:317-323`), which is
/// `owner = :user OR owner IS NULL` (`src/auth_helpers.py:197-198`). A document
/// belonging to somebody else is therefore not counted, while a **shared**
/// document is.
#[tokio::test]
async fn only_the_owner_or_a_shared_document_counts() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store.clone());
    create(&sessions, "s1", "alice", 1_000.0).await?;

    let conn = store.connect()?;
    conn.execute(
        "INSERT INTO documents (id, title, current_content, is_active, owner, session_id, created_at, updated_at)
         VALUES ('d-theirs', 't', 'body', 1, 'bob', 's1', 0, 0)",
        [],
    )?;
    drop(conn);

    let items = sessions.list_enriched("alice").await?;
    assert_eq!(items.len(), 1);
    assert!(
        !items[0].has_documents,
        "another owner's document must not decide alice's flag"
    );

    // And a shared one does count: the Python's `owner_filter` admits it.
    let conn = store.connect()?;
    conn.execute("DELETE FROM documents WHERE id = 'd-theirs'", [])?;
    conn.execute(
        "INSERT INTO documents (id, title, current_content, is_active, owner, session_id, created_at, updated_at)
         VALUES ('d-shared', 't', 'body', 1, NULL, 's1', 0, 0)",
        [],
    )?;
    drop(conn);
    let items = sessions.list_enriched("alice").await?;
    assert!(
        items[0].has_documents,
        "a shared document is part of the session"
    );
    Ok(())
}

/// The list is scoped to the owner, exactly as `list` is.
#[tokio::test]
async fn the_enriched_list_is_scoped_to_the_owner() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store);
    create(&sessions, "mine", "alice", 1_000.0).await?;
    create(&sessions, "theirs", "bob", 1_000.0).await?;

    let items = sessions.list_enriched("alice").await?;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].meta.id.as_ref(), "mine");

    let everyone = sessions.list_enriched("").await?;
    assert_eq!(everyone.len(), 2, "an empty owner means every owner");
    Ok(())
}

// ---------------------------------------------------------------------------
// T0208 — ensure_task_session
// ---------------------------------------------------------------------------

/// A task session is created when it does not exist.
#[tokio::test]
async fn a_task_session_is_created_when_it_is_absent() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store);
    let meta = sessions
        .ensure_task_session(NewSession {
            id: "task-1".to_owned(),
            name: "Task".to_owned(),
            endpoint_url: "http://127.0.0.1:11434/v1".to_owned(),
            model: "llama3".to_owned(),
            owner: "alice".to_owned(),
            rag: false,
            now: 1_000.0,
        })
        .await?;

    assert_eq!(meta.id.as_ref(), "task-1");
    assert_eq!(meta.name.as_ref(), "Task");
    assert_eq!(meta.model.as_ref(), "llama3");
    assert_eq!(meta.message_count, 0);
    assert!(!meta.archived && !meta.is_important);

    // And it is a real row, not a fiction.
    let stored = sessions.get("task-1").await?.expect("the session exists");
    assert_eq!(stored.id.as_ref(), "task-1");
    Ok(())
}

/// An existing task session is returned **unchanged**.
///
/// The Python's `ensure_task_session` (`core/session_manager.py:712-721`)
/// "checks the cache first and does NOT overwrite an existing in-memory
/// session". The difference from `create` is the whole point: a task
/// scheduler must not clobber a session the user has since edited.
#[tokio::test]
async fn an_existing_task_session_is_returned_unchanged() -> Result<(), Box<dyn std::error::Error>>
{
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store);
    create(&sessions, "task-1", "alice", 1_000.0).await?;
    sessions
        .rename("task-1", "renamed by the user", 1_500.0)
        .await?;
    sessions
        .set_model_and_endpoint("task-1", "alice", "qwen3", "http://127.0.0.1:9/v1", 1_600.0)
        .await?;
    sessions
        .set_folder("task-1", "alice", Some("work"), 1_700.0)
        .await?;

    let meta = sessions
        .ensure_task_session(NewSession {
            id: "task-1".to_owned(),
            name: "Task".to_owned(),
            endpoint_url: "http://127.0.0.1:11434/v1".to_owned(),
            model: "llama3".to_owned(),
            owner: "alice".to_owned(),
            rag: false,
            now: 9_000.0,
        })
        .await?;

    assert_eq!(
        meta.name.as_ref(),
        "renamed by the user",
        "the scheduler must not rename the session"
    );
    assert_eq!(meta.model.as_ref(), "qwen3", "nor repoint it");
    assert_eq!(meta.folder.as_ref(), "work", "nor refile it");
    assert_eq!(meta.endpoint_url.as_ref(), "http://127.0.0.1:9/v1");

    // The stored row is unchanged too, not just the returned copy.
    let stored = sessions.get("task-1").await?.expect("the session exists");
    assert_eq!(stored.name.as_ref(), "renamed by the user");
    assert_eq!(stored.model.as_ref(), "qwen3");
    Ok(())
}

/// The owner is set as given.
///
/// The Python's `ensure_task_session` passes its `owner` to `create_session`
/// (`core/session_manager.py:719`), and the created row carries it.
#[tokio::test]
async fn the_owner_of_a_new_task_session_is_the_one_given() -> Result<(), Box<dyn std::error::Error>>
{
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store);
    let meta = sessions
        .ensure_task_session(NewSession {
            id: "task-1".to_owned(),
            name: "Task".to_owned(),
            endpoint_url: "http://127.0.0.1:11434/v1".to_owned(),
            model: "llama3".to_owned(),
            owner: "bob".to_owned(),
            rag: false,
            now: 1_000.0,
        })
        .await?;
    assert_eq!(meta.owner.as_ref(), "bob");

    // And the row is in bob's list, not alice's.
    let alice = sessions.list_enriched("alice").await?;
    assert_eq!(alice.len(), 0, "the session is not alice's");
    let bob = sessions.list_enriched("bob").await?;
    assert_eq!(bob.len(), 1);
    Ok(())
}

/// Calling it twice does not create a second row and does not reset the first.
#[tokio::test]
async fn calling_it_twice_does_not_reset_the_session() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store);
    let new = NewSession {
        id: "task-1".to_owned(),
        name: "Task".to_owned(),
        endpoint_url: "http://127.0.0.1:11434/v1".to_owned(),
        model: "llama3".to_owned(),
        owner: "alice".to_owned(),
        rag: false,
        now: 1_000.0,
    };
    sessions.ensure_task_session(new.clone()).await?;
    sessions.rename("task-1", "renamed", 2_000.0).await?;
    let meta = sessions.ensure_task_session(new).await?;

    assert_eq!(meta.name.as_ref(), "renamed");
    let all = sessions.list_enriched("").await?;
    assert_eq!(all.len(), 1, "there is still exactly one row");
    Ok(())
}

// ---------------------------------------------------------------------------
// Reading a database the Python wrote
// ---------------------------------------------------------------------------

/// A session the Python wrote is readable.
///
/// The Python stores a naive-UTC `DateTime` as the **text**
/// `YYYY-MM-DD HH:MM:SS.ffffff`, and a reader that asks SQLite for an `f64`
/// gets `InvalidColumnType` back — which would make every read of a
/// Python-written database an error.
#[tokio::test]
async fn a_session_the_python_wrote_is_readable() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, store) = store()?;
    let sessions = SessionStore::new(store.clone());

    let conn = store.connect()?;
    conn.execute(
        "INSERT INTO sessions (id, name, endpoint_url, model, owner, created_at, updated_at)
         VALUES ('s1', 'n', 'http://x/v1', 'm', 'alice', ?1, ?1)",
        rusqlite::params![datetime::format_micros(1_757_937_600_123_456)],
    )?;
    drop(conn);

    let meta = sessions.get("s1").await?.expect("the session exists");
    assert_eq!(meta.owner.as_ref(), "alice");
    assert_eq!(
        meta.created.to_bits(),
        1_757_937_600.123_456_f64.to_bits(),
        "the Python's timestamp must read back as the same instant"
    );
    Ok(())
}
