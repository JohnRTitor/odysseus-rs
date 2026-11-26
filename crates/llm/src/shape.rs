//! Request-shaping decisions ported from `src/llm_core.py`.
//!
//! Pure, dependency-free decisions: a caller applies them to the payload it
//! sends. Keeping them here means the gpt-5 tool quirk, the F094 stop tokens
//! and the Kimi coding-agent User-Agent pool are testable without an HTTP
//! client, a clock or the network (which stays with the transport).

/// The F094 stability stop tokens, in Python's exact order
/// (`llm_core.py:1090`, `payload.setdefault("stop", ...)`).
pub const STABILITY_STOP_TOKENS: [&str; 3] = ["<|im_end|>", "<|endoftext|>", "</s>"];

/// The Kimi Code User-Agent pool, in Python's exact order (`llm_core.py:799`).
/// A 403 `access_terminated_error` must be retried with the next candidate,
/// never with a single hard-coded UA.
pub const KIMI_CODE_USER_AGENTS: [&str; 6] = [
    "claude-code/0.1.0",
    "claude-code/1.0.0",
    "KimiCLI/1.0",
    "Kilo-Code/1.0",
    "Roo-Code/1.0",
    "Cursor/1.0",
];
/// The default UA is the first candidate (`llm_core.py:807`).
pub const KIMI_CODE_USER_AGENT: &str = KIMI_CODE_USER_AGENTS[0];

/// Whether a model disallows `reasoning_effort` together with chat tools.
///
/// Python matches `^(?:openai/)?gpt-5(?:[.\-]\d+)?(?:[-_:].*)?$` on the
/// lowercased, trimmed name — so `gpt-5`, `openai/gpt-5.2`,
/// `gpt-5.1-codex` and `GPT-5` all match, while `gpt-4o` and `gpt-5o`
/// (no separator after the digit) do not.
#[must_use]
pub fn model_disallows_reasoning_effort_with_chat_tools(model: &str) -> bool {
    let name = model.trim().to_ascii_lowercase();
    let rest = name.strip_prefix("openai/").unwrap_or(&name);
    let Some(after) = rest.strip_prefix("gpt-5") else {
        return false;
    };
    // Optional `.digit` or `-digit` version suffix.
    let after = if after.starts_with('.') || after.starts_with('-') {
        let tail = &after[1..];
        let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return false;
        }
        &tail[digits..]
    } else {
        after
    };
    // Then optionally a separator plus any suffix — but a bare letter is not
    // a separator (gpt-5o must not match).
    after.is_empty() || matches!(after.as_bytes()[0], b'-' | b'_' | b':')
}

/// Whether a URL is an OpenAI-hosted chat-completions endpoint.
///
/// Python checks the host contains `openai.com` and the path ends with
/// `/chat/completions` (`llm_core.py:1162-1168`). A URL is refused rather
/// than guessed when it cannot be parsed.
#[must_use]
pub fn is_openai_hosted_chat_url(url: &str) -> bool {
    let Some(scheme_end) = url.find("://") else {
        return false;
    };
    let rest = &url[scheme_end + 3..];
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host);
    let path = &rest[authority_end..];
    let path = path.trim_end_matches('/');
    host.to_ascii_lowercase().contains("openai.com")
        && path.to_ascii_lowercase().ends_with("/chat/completions")
}

/// The result of the gpt-5 + tools reasoning-effort scrub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningEffortDecision {
    /// Keep the caller's value unchanged.
    Keep,
    /// Force `reasoning_effort = "none"` for this payload.
    ForceNone,
}

/// Decides whether to scrub `reasoning_effort` for a native-tool payload.
///
/// All three Python conditions must hold: tools are present, the URL is an
/// OpenAI-hosted chat endpoint, and the model is a GPT-5.x variant. A missing
/// tool list or a different endpoint keeps the caller's value — a scrub that
/// fired on every request would silently change unrelated models' behaviour.
#[must_use]
pub fn scrub_openai_chat_tool_reasoning(
    has_tools: bool,
    target_url: &str,
    model: &str,
) -> ReasoningEffortDecision {
    if has_tools
        && is_openai_hosted_chat_url(target_url)
        && model_disallows_reasoning_effort_with_chat_tools(model)
    {
        ReasoningEffortDecision::ForceNone
    } else {
        ReasoningEffortDecision::Keep
    }
}

/// Whether a Kimi Code URL needs a whitelisted coding-agent User-Agent
/// (`llm_core.py:811-817`): host contains `kimi.com` and the path contains
/// `/coding`.
#[must_use]
pub fn is_kimi_code_url(url: &str) -> bool {
    let Some(scheme_end) = url.find("://") else {
        return false;
    };
    let rest = &url[scheme_end + 3..];
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host);
    host.to_ascii_lowercase().contains("kimi.com")
        && rest[authority_end..]
            .to_ascii_lowercase()
            .contains("/coding")
}

/// The User-Agent candidates for one request: a remembered working UA first,
/// then the rest of the pool, with no duplicates (`llm_core.py:843-850`).
#[must_use]
pub fn kimi_code_ua_candidates(remembered: Option<&str>, url: &str) -> Vec<&'static str> {
    if !is_kimi_code_url(url) {
        return Vec::new();
    }
    let remembered_static = remembered.and_then(|ua| {
        KIMI_CODE_USER_AGENTS
            .iter()
            .copied()
            .find(|candidate| *candidate == ua)
    });
    match remembered_static {
        Some(ua) => std::iter::once(ua)
            .chain(
                KIMI_CODE_USER_AGENTS
                    .iter()
                    .copied()
                    .filter(|candidate| *candidate != ua),
            )
            .collect(),
        None => KIMI_CODE_USER_AGENTS.to_vec(),
    }
}

/// The F094 stop tokens, or the caller's non-empty value.
#[must_use]
pub fn stability_stop_tokens(existing: Option<&[String]>) -> Vec<String> {
    match existing {
        Some(tokens) if !tokens.is_empty() => tokens.to_vec(),
        _ => STABILITY_STOP_TOKENS
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpt5_variants_match_but_other_models_do_not() {
        for model in [
            "gpt-5",
            "GPT-5",
            "openai/gpt-5.2",
            "gpt-5.1-codex",
            "gpt-5:preview",
        ] {
            assert!(
                model_disallows_reasoning_effort_with_chat_tools(model),
                "{model}"
            );
        }
        for model in ["gpt-4o", "gpt-5o", "gpt-35-turbo", "o1", "claude-3"] {
            assert!(
                !model_disallows_reasoning_effort_with_chat_tools(model),
                "{model}"
            );
        }
    }

    #[test]
    fn reasoning_effort_is_scrubbed_only_for_openai_gpt5_with_tools() {
        let url = "https://api.openai.com/v1/chat/completions/";
        assert_eq!(
            scrub_openai_chat_tool_reasoning(true, url, "gpt-5.2"),
            ReasoningEffortDecision::ForceNone
        );
        assert_eq!(
            scrub_openai_chat_tool_reasoning(false, url, "gpt-5.2"),
            ReasoningEffortDecision::Keep
        );
        assert_eq!(
            scrub_openai_chat_tool_reasoning(
                true,
                "https://localhost/v1/chat/completions",
                "gpt-5"
            ),
            ReasoningEffortDecision::Keep
        );
        assert_eq!(
            scrub_openai_chat_tool_reasoning(true, url, "gpt-4o"),
            ReasoningEffortDecision::Keep
        );
    }

    #[test]
    fn stability_stop_tokens_are_exactly_three_and_caller_wins() {
        assert_eq!(
            STABILITY_STOP_TOKENS,
            ["<|im_end|>", "<|endoftext|>", "</s>"]
        );
        let defaults = stability_stop_tokens(None);
        assert_eq!(defaults, ["<|im_end|>", "<|endoftext|>", "</s>"]);
        let custom = vec!["STOP".to_owned()];
        assert_eq!(stability_stop_tokens(Some(&custom)), custom);
        assert_eq!(stability_stop_tokens(Some(&[])), defaults);
    }

    #[test]
    fn kimi_ua_pool_is_exact_and_candidates_are_unique() {
        assert_eq!(KIMI_CODE_USER_AGENTS.len(), 6);
        assert_eq!(KIMI_CODE_USER_AGENT, "claude-code/0.1.0");
        let url = "https://api.kimi.com/coding/v1/chat/completions";
        assert!(is_kimi_code_url(url));
        assert!(!is_kimi_code_url("https://api.kimi.com/v1/models"));
        let all = kimi_code_ua_candidates(None, url);
        assert_eq!(all, KIMI_CODE_USER_AGENTS);
        let remembered = kimi_code_ua_candidates(Some("Cursor/1.0"), url);
        assert_eq!(remembered.len(), 6);
        assert_eq!(remembered[0], "Cursor/1.0");
        let mut seen = std::collections::BTreeSet::new();
        for ua in remembered {
            assert!(seen.insert(ua), "duplicate UA");
        }
        assert_eq!(
            kimi_code_ua_candidates(Some("Cursor/1.0"), "https://other.com/coding"),
            Vec::<&str>::new()
        );
    }
}
