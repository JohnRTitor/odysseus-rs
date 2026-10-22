//! The `think: false` field, and the URL rule that decides where it goes.
//!
//! Ports the assertions of Python's `tests/test_llm_core_ollama_thinking.py`:
//! the `_is_ollama_openai_compat_url` classification and the `think: false`
//! injection that keeps a tool call from being swallowed inside a `<think>`
//! block.
//!
//! No network, no clock, no database.

use serde_json::json;

use odysseus_llm::payloads::{
    build_openai_payload, is_ollama_openai_compat_url, supports_thinking,
};

/// A local Ollama's OpenAI-compatible surface.
const OLLAMA_V1: &str = "http://127.0.0.1:11434/v1/chat/completions";

/// The body a case builds: no streaming, and the given endpoint.
fn body(model: &str, url: &str) -> serde_json::Value {
    build_openai_payload(
        "openai",
        model,
        &[json!({"role": "user", "content": "hi"})],
        Some(0.7),
        Some(512),
        false,
        url,
    )
}

/// The endpoint is a local Ollama's OpenAI-compatible surface.
#[test]
fn a_local_ollama_v1_surface_is_recognised() {
    for url in [
        "http://127.0.0.1:11434/v1",
        "http://127.0.0.1:11434/v1/chat/completions",
        "http://localhost:11434/v1",
        "http://localhost:11434/v1/chat/completions",
        "http://[::1]:11434/v1",
        "http://0.0.0.0:11434/v1",
    ] {
        assert!(is_ollama_openai_compat_url(url), "{url}");
    }
}

/// A local Ollama on a non-default port is recognised too.
///
/// That is the regression the Python's host-set check guards: a custom
/// `OLLAMA_HOST`, a reverse proxy or a container port remap must be treated
/// the same way as the default port.
#[test]
fn a_local_ollama_on_another_port_is_recognised() {
    for url in [
        "http://127.0.0.1:11435/v1",
        "http://localhost:8080/v1/chat/completions",
    ] {
        assert!(is_ollama_openai_compat_url(url), "{url}");
    }
}

/// Nothing else is.
#[test]
fn nothing_else_is_a_local_ollama_v1_surface() {
    for url in [
        "https://api.openai.com/v1",
        "https://api.openai.com/v1/chat/completions",
        "http://localhost:11434/api",
        "http://localhost:11434/api/chat",
        "https://openrouter.ai/api/v1",
        "",
    ] {
        assert!(!is_ollama_openai_compat_url(url), "{url}");
    }
}

/// The thinking models the Python's list names.
#[test]
fn the_thinking_models_are_recognised() {
    for model in [
        "qwen3:14b",
        "qwq-32b",
        "deepseek-r1:70b",
        "deepseek-reasoner",
        "deepseek-v4",
        "minimax-m2",
        "m2-reap",
        "gemma-4",
        "stepfun-step-3",
        "step3",
        "magistral-medium",
        "mistral-small",
        "mistral-medium",
    ] {
        assert!(supports_thinking(model), "{model}");
    }
}

/// The models that do not think.
#[test]
fn the_other_models_do_not_think() {
    for model in ["llama3.2:3b", "gpt-4o", "claude-3-5-sonnet", ""] {
        assert!(!supports_thinking(model), "{model}");
    }
}

/// A thinking model on Ollama's `/v1` surface is told not to think.
#[test]
fn a_thinking_model_on_ollama_v1_is_told_not_to_think() {
    let payload = body("qwen3:14b", OLLAMA_V1);

    assert_eq!(payload["think"], json!(false), "{payload}");
}

/// A plain model on the same surface gets no `think` field.
#[test]
fn a_plain_model_on_ollama_v1_gets_no_think_field() {
    let payload = body("llama3.2:3b", OLLAMA_V1);

    assert!(payload.get("think").is_none(), "{payload}");
}

/// The field never leaks to a real provider.
///
/// The URL guard is what matters: a model whose *name* matches a thinking
/// pattern is still an ordinary request at `api.openai.com`.
#[test]
fn the_think_field_never_leaks_to_a_real_provider() {
    let payload = body("qwen3:14b", "https://api.openai.com/v1/chat/completions");

    assert!(payload.get("think").is_none(), "{payload}");
}

/// A custom-port Ollama gets the field too.
#[test]
fn a_custom_port_ollama_gets_the_think_field() {
    let payload = body("qwen3:14b", "http://127.0.0.1:11435/v1/chat/completions");

    assert_eq!(payload["think"], json!(false), "{payload}");
}
