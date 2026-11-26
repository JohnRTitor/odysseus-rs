//! History, assistant and post-response decisions from
//! `routes/history/history_routes.py`, `routes/assistant_routes.py` and
//! `routes/chat_routes.py`. Pure: no store, no clock, no HTTP.

/// The 12 history endpoints in Python order (`history_routes.py:144-713`).
pub const HISTORY_ROUTES: [(&str, &str); 12] = [
    ("GET", "/api/history/{session_id}"),
    ("POST", "/api/session/{session_id}/truncate"),
    ("POST", "/api/session/{session_id}/message"),
    ("POST", "/api/session/{session_id}/delete-messages"),
    ("POST", "/api/session/{session_id}/edit-message"),
    ("POST", "/api/session/{session_id}/mark-stopped"),
    ("POST", "/api/session/{session_id}/update-last-meta"),
    ("POST", "/api/session/{session_id}/merge-last-assistant"),
    ("POST", "/api/session/{session_id}/fork"),
    ("GET", "/api/conversations/topics"),
    ("GET", "/api/session/{session_id}/context"),
    ("POST", "/api/session/{session_id}/compact"),
];

/// The "interrupted" single-row deletion (`history_routes.py:84-101`):
/// deleting the only message row must remove the session marker too, rather
/// than leaving an empty transcript that looks like a successful turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SingleRowDelete {
    /// Keep the session; other rows remain.
    KeepSession,
    /// The session becomes empty and must be removed.
    RemoveSession,
}

/// Decides whether an empty transcript should also remove its session.
#[must_use]
pub const fn single_row_delete(remaining_rows: usize) -> SingleRowDelete {
    if remaining_rows == 0 {
        SingleRowDelete::RemoveSession
    } else {
        SingleRowDelete::KeepSession
    }
}

/// The six assistant endpoints in Python order (`assistant_routes.py`).
pub const ASSISTANT_ROUTES: [(&str, &str); 6] = [
    ("GET", "/api/assistant/session"),
    ("GET", "/api/assistant/settings"),
    ("PUT", "/api/assistant/settings"),
    ("POST", "/api/assistant/run/{task_id}"),
    ("GET", "/api/assistant/run-status/{task_id}"),
    ("GET", "/api/assistant/available-timezones"),
];

/// Run-status owner rule: a foreign or null-owner row is 404, never 403
/// (`assistant_routes.py` and AGENTS.md §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatusAccess {
    /// The caller owns the row.
    Allowed,
    /// The row is foreign or ownerless — a 404-equivalent.
    NotFound,
}

/// Checks the 404-equivalent owner gate for an assistant run-status row.
#[must_use]
pub fn run_status_access(row_owner: Option<&str>, caller: &str) -> RunStatusAccess {
    if row_owner == Some(caller) {
        RunStatusAccess::Allowed
    } else {
        RunStatusAccess::NotFound
    }
}

/// The post-response tasks in Python order: `chat.message`/`chat.completed`
/// webhooks, the `message_sent` event and the memory/title follow-ups.
pub const POST_RESPONSE_TASKS: [&str; 5] = [
    "webhook.chat.message",
    "webhook.chat.completed",
    "event.message_sent",
    "memory.extract",
    "session.title_update",
];

/// Decides whether a post-response task may run after a refused turn.
/// A failed or blocked turn emits no completion event — only the explicit
/// refusal response — so no webhook can fire on a turn the model never took.
#[must_use]
pub const fn post_response_allowed(turn_completed: bool, tool_blocked: bool) -> bool {
    turn_completed && !tool_blocked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_route_table_is_python_exact() {
        assert_eq!(HISTORY_ROUTES.len(), 12);
        assert_eq!(HISTORY_ROUTES[0], ("GET", "/api/history/{session_id}"));
        assert_eq!(HISTORY_ROUTES[11].0, "POST");
    }

    #[test]
    fn deleting_the_last_row_removes_the_session() {
        assert_eq!(single_row_delete(0), SingleRowDelete::RemoveSession);
        assert_eq!(single_row_delete(3), SingleRowDelete::KeepSession);
    }

    #[test]
    fn assistant_routes_and_owner_gate_are_exact() {
        assert_eq!(ASSISTANT_ROUTES.len(), 6);
        assert_eq!(
            run_status_access(Some("alice"), "alice"),
            RunStatusAccess::Allowed
        );
        assert_eq!(
            run_status_access(Some("bob"), "alice"),
            RunStatusAccess::NotFound
        );
        assert_eq!(run_status_access(None, "alice"), RunStatusAccess::NotFound);
    }

    #[test]
    fn post_response_tasks_do_not_fire_on_a_refused_turn() {
        assert_eq!(POST_RESPONSE_TASKS.len(), 5);
        assert!(post_response_allowed(true, false));
        assert!(!post_response_allowed(false, false));
        assert!(!post_response_allowed(true, true));
    }
}
