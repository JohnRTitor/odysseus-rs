//! Chat/history backend decisions from `routes/chat_routes.py`,
//! `src/chat_handler.py` and `src/app_initializer.py`.
//! Pure: no store, no LLM call, no filesystem.

/// Whether an inline memory command may short-circuit before context assembly
/// (`chat_routes.py:815-820`): the policy must not block `manage_memory`.
#[must_use]
pub fn memory_command_short_circuit(memory_tool_blocked: bool, is_memory_command: bool) -> bool {
    !memory_tool_blocked && is_memory_command
}

/// The response for an accepted inline memory command (`chat_handler.py:330`).
/// A duplicate is still acknowledged identically, so the caller cannot tell
/// whether a new row was written.
#[must_use]
pub fn memory_command_response(text: &str) -> String {
    format!("Saved to memory: {text}")
}

/// The `/api/rewrite` input gate (`chat_routes.py:2719-2735`): all three
/// fields are required; an empty instruction cannot produce a rewrite.
#[must_use]
pub fn rewrite_input_valid(session_id: Option<&str>, original: &str, instruction: &str) -> bool {
    session_id.is_some_and(|id| !id.is_empty()) && !original.is_empty() && !instruction.is_empty()
}

/// Workspace-symlink invariant (`app_initializer.py:35-61`). The model-
/// controlled workspace must be a fixed-name, canonical child of `DATA_DIR`,
/// must not itself be a symlink, and must be mode 0700.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceVerdict {
    /// A fresh directory may be created with mode 0700.
    Create,
    /// An existing real directory is acceptable (and 0700 is enforced).
    Accept,
    /// A symlink, a wrong basename or an escaping path is refused.
    Refuse,
}

/// Classifies a workspace path against the canonical-child invariant.
///
/// The caller supplies `is_symlink`/`is_directory` from `lstat` so this
/// decision never touches the filesystem (and cannot race a symlink swap).
#[must_use]
pub fn workspace_verdict(
    data_root: &str,
    workspace: &str,
    basename: &str,
    is_symlink: bool,
    is_directory: bool,
    exists: bool,
) -> WorkspaceVerdict {
    if basename != "agent_workspace" || is_symlink {
        return WorkspaceVerdict::Refuse;
    }
    // Python refuses an existing entry that is not a directory — a plain
    // file at this path must not be treated as a fresh create target.
    if exists && !is_directory {
        return WorkspaceVerdict::Refuse;
    }
    // Component-wise containment: the workspace's parent must be exactly the
    // resolved data root, not merely start with its string prefix.
    if !workspace.starts_with(data_root) || !workspace.ends_with("/agent_workspace") {
        return WorkspaceVerdict::Refuse;
    }
    let parent = workspace.strip_suffix("/agent_workspace").unwrap_or("");
    if parent != data_root {
        return WorkspaceVerdict::Refuse;
    }
    if is_directory {
        WorkspaceVerdict::Accept
    } else {
        WorkspaceVerdict::Create
    }
}

/// History display-media omission: an inline data URL is replaced with a
/// compact marker, never persisted. The caller owns the actual string write.
#[must_use]
pub fn omit_inline_media(text: &str) -> String {
    if !text.contains(";base64,") {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("data:") {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let Some(comma) = after.find(";base64,") else {
            out.push_str(after);
            return out;
        };
        let after_comma = &after[comma + ";base64,".len()..];
        let consumed = comma
            + ";base64,".len()
            + after_comma
                .bytes()
                .take_while(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(b, b'+' | b'/' | b'=' | b'\n' | b'\r' | b' ' | b'\t')
                })
                .count();
        out.push_str("[inline media omitted]");
        rest = &after[consumed..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_command_short_circuits_only_when_allowed() {
        assert!(memory_command_short_circuit(false, true));
        assert!(!memory_command_short_circuit(true, true));
        assert!(!memory_command_short_circuit(false, false));
        assert_eq!(memory_command_response("x"), "Saved to memory: x");
    }

    #[test]
    fn rewrite_requires_all_three_fields() {
        assert!(rewrite_input_valid(Some("s1"), "original", "shorter"));
        assert!(!rewrite_input_valid(None, "original", "shorter"));
        assert!(!rewrite_input_valid(Some(""), "original", "shorter"));
        assert!(!rewrite_input_valid(Some("s1"), "", "shorter"));
        assert!(!rewrite_input_valid(Some("s1"), "original", ""));
    }

    #[test]
    fn workspace_must_be_a_canonical_non_symlink_child() {
        let root = "/data";
        assert_eq!(
            workspace_verdict(
                root,
                "/data/agent_workspace",
                "agent_workspace",
                false,
                false,
                false
            ),
            WorkspaceVerdict::Create
        );
        assert_eq!(
            workspace_verdict(
                root,
                "/data/agent_workspace",
                "agent_workspace",
                false,
                true,
                true
            ),
            WorkspaceVerdict::Accept
        );
        assert_eq!(
            workspace_verdict(
                root,
                "/data/agent_workspace",
                "agent_workspace",
                true,
                true,
                true
            ),
            WorkspaceVerdict::Refuse
        );
        assert_eq!(
            workspace_verdict(root, "/data/other", "other", false, false, false),
            WorkspaceVerdict::Refuse
        );
        assert_eq!(
            workspace_verdict(
                root,
                "/dataX/agent_workspace",
                "agent_workspace",
                false,
                false,
                false
            ),
            WorkspaceVerdict::Refuse
        );
    }

    #[test]
    fn inline_media_is_omitted_without_dropping_surrounding_text() {
        let text = "before data:image/png;base64,AAAA!after";
        assert_eq!(
            omit_inline_media(text),
            "before [inline media omitted]!after"
        );
        let wrapped = "x data:image/png;base64,AAAA\nBBBB!y";
        assert_eq!(omit_inline_media(wrapped), "x [inline media omitted]!y");
        let plain = "no media here";
        assert_eq!(omit_inline_media(plain), plain);
    }
}
