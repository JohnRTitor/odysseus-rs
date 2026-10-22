//! The llama.cpp slot-affinity fields must never reach a cloud provider.
//!
//! Ports Python's `tests/test_cache_affinity_local_only.py` (issue #3793).
//!
//! `_apply_local_cache_affinity` adds `session_id` + `cache_prompt` to outgoing
//! payloads for KV-cache slot affinity (issue #2927). The old gate treated any
//! unknown OpenAI-compatible host as self-hosted, so strict cloud APIs added as
//! custom endpoints (Mistral at `api.mistral.ai`) received the extra fields and
//! rejected every request with 422 `extra_forbidden`. Self-hosted now also
//! requires the endpoint to resolve as local: a loopback / private / link-local
//! / Tailscale host, or an endpoint whose kind is explicitly configured as
//! `local`.
//!
//! The Python asks the database for the endpoint's kind; here the decision is
//! injected, so the test needs no session and no schema.

use serde_json::{Value, json};

use odysseus_llm::cache_affinity::{
    SelfHosted, apply_local_cache_affinity, is_local_host, url_host,
};

/// The payload the Python's helper would have been handed.
fn empty_payload() -> Value {
    json!({})
}

/// The affinity fields, if the helper added them.
fn affinity_fields(payload: &Value) -> Value {
    let mut fields = json!({});
    for key in ["session_id", "cache_prompt"] {
        if let Some(value) = payload.get(key) {
            fields[key] = value.clone();
        }
    }
    fields
}

/// Applies the affinity hint and returns the fields it produced.
fn affinity_fields_for(url: &str, self_hosted: SelfHosted) -> Value {
    let mut payload = empty_payload();
    apply_local_cache_affinity(&mut payload, url, Some("sess-123"), self_hosted);
    affinity_fields(&payload)
}

#[test]
fn the_mistral_cloud_api_gets_no_affinity_fields() {
    // The #3793 repro: Mistral rejects unknown body fields with 422.
    assert_eq!(
        affinity_fields_for("https://api.mistral.ai/v1", SelfHosted::Auto),
        json!({})
    );
}

#[test]
fn the_openai_api_gets_no_affinity_fields() {
    assert_eq!(
        affinity_fields_for("https://api.openai.com/v1", SelfHosted::Auto),
        json!({})
    );
}

#[test]
fn an_unknown_public_host_gets_no_affinity_fields() {
    // Any strict cloud provider added as a custom endpoint, not just Mistral.
    assert_eq!(
        affinity_fields_for("https://llm.example-cloud.com/v1", SelfHosted::Auto),
        json!({})
    );
}

#[test]
fn a_private_looking_dns_host_gets_no_affinity_fields() {
    // The host is a public domain that merely starts with a private-looking
    // label; it is not a private address.
    for url in [
        "https://10.example-cloud.com/v1",
        "https://172.16.example-cloud.com/v1",
        "https://192.168.example-cloud.com/v1",
    ] {
        assert_eq!(
            affinity_fields_for(url, SelfHosted::Auto),
            json!({}),
            "{url}"
        );
    }
}

#[test]
fn a_localhost_server_gets_the_affinity_fields() {
    assert_eq!(
        affinity_fields_for("http://localhost:8080/v1", SelfHosted::Auto),
        json!({"session_id": "sess-123", "cache_prompt": true})
    );
}

#[test]
fn a_private_lan_server_gets_the_affinity_fields() {
    assert_eq!(
        affinity_fields_for("http://192.168.1.50:8000/v1", SelfHosted::Auto),
        json!({"session_id": "sess-123", "cache_prompt": true})
    );
}

#[test]
fn a_public_host_with_an_explicit_local_kind_gets_the_affinity_fields() {
    // The escape hatch: a self-hosted llama.cpp exposed through a tunnel keeps
    // the slot-affinity hint when its endpoint kind is configured as `local`.
    assert_eq!(
        affinity_fields_for("https://my-llama.example.com/v1", SelfHosted::Local),
        json!({"session_id": "sess-123", "cache_prompt": true})
    );
}

#[test]
fn no_session_id_is_a_no_op() {
    let mut payload = empty_payload();
    assert!(!apply_local_cache_affinity(
        &mut payload,
        "http://localhost:8080/v1",
        None,
        SelfHosted::Auto,
    ));
    assert_eq!(payload, json!({}));

    let mut empty = empty_payload();
    assert!(!apply_local_cache_affinity(
        &mut empty,
        "http://localhost:8080/v1",
        Some(""),
        SelfHosted::Auto,
    ));
    assert_eq!(empty, json!({}));
}

/// The cloud-host sweep absorbed from #3839: every cloud API that falls through
/// provider detection to the OpenAI-compatible default must stay clean, not
/// just the Mistral host from the original report.
#[test]
fn every_cloud_openai_compatible_host_gets_no_affinity_fields() {
    for url in [
        "https://api.mistral.ai/v1/chat/completions",
        "https://api.deepseek.com/v1/chat/completions",
        "https://api.x.ai/v1/chat/completions",
        "https://api.together.xyz/v1/chat/completions",
        "https://api.fireworks.ai/inference/v1/chat/completions",
        "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
    ] {
        assert_eq!(
            affinity_fields_for(url, SelfHosted::Auto),
            json!({}),
            "{url}"
        );
    }
}

/// Only `100.64.0.0/10` is Tailscale. The rest of `100.0.0.0/8` contains public
/// ranges, and a strict provider addressed by one must not receive the
/// llama.cpp extras.
#[test]
fn a_host_just_below_the_cgnat_range_gets_no_affinity_fields() {
    assert_eq!(
        affinity_fields_for("http://100.63.255.255/v1", SelfHosted::Auto),
        json!({})
    );
}

#[test]
fn a_host_just_above_the_cgnat_range_gets_no_affinity_fields() {
    assert_eq!(
        affinity_fields_for("http://100.128.0.1/v1", SelfHosted::Auto),
        json!({})
    );
}

#[test]
fn a_host_inside_the_cgnat_range_gets_the_affinity_fields() {
    for host in ["100.64.0.1", "100.100.50.2", "100.127.255.254"] {
        assert_eq!(
            affinity_fields_for(&format!("http://{host}:8080/v1"), SelfHosted::Auto),
            json!({"session_id": "sess-123", "cache_prompt": true}),
            "{host}"
        );
    }
}

#[test]
fn a_cloud_endpoint_never_gets_the_affinity_fields() {
    // The caller's answer is authoritative: a cloud endpoint stays clean even
    // when its URL looks local.
    assert_eq!(
        affinity_fields_for("http://localhost:8080/v1", SelfHosted::Cloud),
        json!({})
    );
}

#[test]
fn the_fields_are_not_overwritten_when_the_caller_set_them() {
    // `setdefault` semantics: a payload that already carries the fields keeps
    // its own values.
    let mut payload = json!({"session_id": "other", "cache_prompt": false});
    assert!(apply_local_cache_affinity(
        &mut payload,
        "http://localhost:8080/v1",
        Some("sess-123"),
        SelfHosted::Auto,
    ));
    assert_eq!(
        payload,
        json!({"session_id": "other", "cache_prompt": false})
    );
}

#[test]
fn the_local_host_predicate_agrees_with_the_documented_rules() {
    for host in [
        "localhost",
        "host.docker.internal",
        "my-service",
        "printer.local",
        "127.0.0.1",
        "127.0.0.53",
        "10.1.2.3",
        "172.16.0.1",
        "192.168.1.50",
        "169.254.10.10",
        "100.64.0.1",
        "100.127.255.254",
        "::1",
        "fd00::1",
    ] {
        assert!(is_local_host(host), "{host} must be local");
    }

    for host in [
        "",
        "api.openai.com",
        "api.mistral.ai",
        "10.example-cloud.com",
        "example.com",
        "8.8.8.8",
        "100.63.255.255",
        "100.128.0.1",
        "172.32.0.1",
        "203.0.113.7",
    ] {
        assert!(!is_local_host(host), "{host} must not be local");
    }
}

#[test]
fn the_url_host_is_extracted_without_the_port_or_the_userinfo() {
    assert_eq!(
        url_host("http://localhost:8080/v1"),
        Some("localhost".to_owned())
    );
    assert_eq!(
        url_host("https://user:pw@api.example.com/v1"),
        Some("api.example.com".to_owned())
    );
    assert_eq!(
        url_host("https://API.Example.com./v1"),
        Some("api.example.com".to_owned())
    );
    assert_eq!(url_host("http://[::1]:11434/api"), Some("::1".to_owned()));
    assert_eq!(url_host("localhost:11434"), None, "a bare word has no host");
    assert_eq!(url_host(""), None);
}
