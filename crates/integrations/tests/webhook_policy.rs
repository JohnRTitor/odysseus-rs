//! Pure-policy regressions for webhook delivery, SSRF pinning, integration
//! presets, response truncation and API result provenance.
//!
//! Every case mirrors the Python specification in `src/webhook_manager.py`,
//! `src/integrations.py`, `src/url_safety.py` and their tests. No socket, clock,
//! cipher key or task scheduler is involved: DNS answers, secrets and task
//! identities are injected so the security decisions are deterministic.

use std::{cell::Cell, fmt::Write as _};

use odysseus_integrations::webhook_policy::{
    ALLOWED_WEBHOOK_EVENTS, ApiCallResult, ApiKey, AuthType, BackendOverride, CONNECT_PIN_OVERRIDE,
    DictTruncation, ENCRYPTED_PREFIX, ExactBody, FailureSource, HostResolver, IpBlockReason,
    IpVerdict, ListTruncation, PRESETS, PinnedConnect, PrivatePolicy, RESPONSE_LIMIT,
    RecordingResolver, SecretCipher, SecretError, SerializedEntry, SerializedItem, StoredSecret,
    TaskRegistry, TruncationMarker, UrlError, ValidatedWebhookTarget, WebhookUrl, WebhookUrlError,
    api_call_connect_plan, check_outbound_url, classify_outbound_ip, classify_webhook_ip,
    decrypt_api_key, delivery_headers, encrypt_api_key, fire_and_forget, hmac_sha256_hex,
    hostname_is_forbidden, is_allowed_event, join_integration_url, mask_api_key, masked_for_read,
    needs_encryption, normalize_base_url, parse_ip_address, preset_for_key, render_list,
    sign_webhook_body, signature_matches, status_class, truncate_dict, truncate_list,
    truncate_plain_text, validate_api_path, validate_events, validate_webhook_url,
    validated_connect_ips,
};

// ── Test doubles ──────────────────────────────────────────────────────────────

/// A fixed DNS answer set, injected instead of a real resolver.
struct Answers(Vec<String>);

impl HostResolver for Answers {
    fn resolve(&self, _host: &str) -> Vec<String> {
        self.0.clone()
    }
}

/// A resolver that can flip its answer to model DNS rebinding after the guard.
struct FlippingResolver {
    first: Vec<String>,
    second: Vec<String>,
    calls: Cell<usize>,
}

impl HostResolver for FlippingResolver {
    fn resolve(&self, _host: &str) -> Vec<String> {
        let call = self.calls.get();
        self.calls.set(call + 1);
        if call == 0 {
            self.first.clone()
        } else {
            self.second.clone()
        }
    }
}

/// Deterministic stand-in for the app-key cipher. It is reversible, but the
/// stored form is visibly encrypted so the at-rest decision can be asserted.
struct TestCipher;

impl SecretCipher for TestCipher {
    fn encrypt(&self, plaintext: &str) -> String {
        let mut encoded = String::with_capacity(plaintext.len() * 2);
        for byte in plaintext.bytes() {
            let _ = write!(encoded, "{byte:02x}");
        }
        format!("{ENCRYPTED_PREFIX}{encoded}")
    }

    fn decrypt(&self, ciphertext: &str) -> Result<String, SecretError> {
        let bytes = ciphertext.as_bytes();
        if !bytes.len().is_multiple_of(2) || !bytes.iter().all(u8::is_ascii_hexdigit) {
            return Err(SecretError::DecryptionFailed);
        }
        let mut out = Vec::with_capacity(bytes.len() / 2);
        for pair in bytes.chunks(2) {
            let text = std::str::from_utf8(pair).map_err(|_| SecretError::DecryptionFailed)?;
            let byte = u8::from_str_radix(text, 16).map_err(|_| SecretError::DecryptionFailed)?;
            out.push(byte);
        }
        String::from_utf8(out).map_err(|_| SecretError::DecryptionFailed)
    }
}

fn hosted(answers: &[&str]) -> Answers {
    Answers(answers.iter().map(|ip| (*ip).to_owned()).collect())
}

// ── T2200: HMAC over exact serialized bytes ──────────────────────────────────

#[test]
fn hmac_matches_rfc_4231_vectors() {
    // RFC 4231 test cases 1, 2 and 4 (the long-key case).
    assert_eq!(
        hmac_sha256_hex(&[0x0b; 20], b"Hi There"),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    assert_eq!(
        hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    assert_eq!(
        hmac_sha256_hex(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        ),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );
}

#[test]
fn a_signature_is_over_the_exact_body_and_a_whitespace_change_invalidates_it() {
    // Mutation guard: signing a reserialized/normalized body cannot produce
    // this digest. The space after the colon is part of the signed bytes.
    let body = ExactBody::new(
        br#"{"event":"webhook.test","timestamp":"2026-01-01T00:00:00","data":{"ok": true}}"#
            .to_vec(),
    );
    let signature = sign_webhook_body("s3cret", &body);
    assert_eq!(
        signature,
        "52f047ca146bc1aa50b22fd42183f4c477e3b66577265945a2e0187082cb1ed4"
    );

    let normalized = ExactBody::new(
        br#"{"event":"webhook.test","timestamp":"2026-01-01T00:00:00","data":{"ok":true}}"#
            .to_vec(),
    );
    assert_ne!(sign_webhook_body("s3cret", &normalized), signature);
    assert!(!signature_matches(
        &signature,
        &sign_webhook_body("s3cret", &normalized)
    ));
    assert!(signature_matches(&signature, &signature));
}

#[test]
fn delivery_headers_sign_the_body_that_will_be_sent() {
    let body = ExactBody::new(br#"{"data":{"ok": true}}"#.to_vec());
    let headers = delivery_headers("webhook.test", &body, Some("s3cret"));

    assert_eq!(headers.content_type, "application/json");
    assert_eq!(headers.user_agent, "Odysseus-Webhook/1.0");
    assert_eq!(headers.event, "webhook.test");
    assert_eq!(
        headers.signature.as_deref(),
        Some(sign_webhook_body("s3cret", &body).as_str())
    );

    let unsigned = delivery_headers("webhook.test", &body, Some(""));
    assert!(unsigned.signature.is_none());
    assert!(
        delivery_headers("webhook.test", &body, None)
            .signature
            .is_none()
    );
}

#[test]
fn delivery_policy_disables_redirects_and_uses_one_client_per_delivery() {
    let policy = odysseus_integrations::webhook_policy::WEBHOOK_DELIVERY_POLICY;
    assert_eq!(policy.timeout_secs, 10);
    assert_eq!(
        policy.redirects,
        odysseus_integrations::webhook_policy::RedirectPolicy::Disabled
    );
    assert_eq!(
        policy.client,
        odysseus_integrations::webhook_policy::ClientScope::PerDelivery
    );
}

#[test]
fn event_registration_accepts_known_names_and_rejects_unknown_ones() {
    assert_eq!(ALLOWED_WEBHOOK_EVENTS.len(), 4);
    for event in ALLOWED_WEBHOOK_EVENTS {
        assert!(is_allowed_event(event), "{event}");
    }
    assert_eq!(
        validate_events(" session.created , chat.completed "),
        Ok("session.created,chat.completed".to_owned())
    );
    assert!(validate_events("  ,  ").is_err());
    assert!(validate_events("session.created,run.bash").is_err());
    assert!(!is_allowed_event("webhook.test.extra"));
}

// ── T2201 / T2214: SSRF refusal and pinning ──────────────────────────────────

#[test]
fn loopback_and_metadata_literals_are_refused() {
    for url in [
        "http://127.0.0.1/",
        "http://127.42.1.9:8080/hook",
        "http://169.254.169.254/latest/meta-data/",
        "http://[::1]/",
        "http://[::]/",
        "http://[::ffff:127.0.0.1]/",
        "http://[::ffff:169.254.169.254]/",
        "http://0.0.0.0/",
        "http://10.1.2.3/",
        "http://192.168.0.1/",
        "http://[fc00::1]/",
        "http://[fe80::1]/",
    ] {
        let result = validate_webhook_url(url, &hosted(&[]));
        assert!(result.is_err(), "{url} must be refused");
    }
    // The reason is stable and does not leak the URL into error text.
    let error = validate_webhook_url("http://169.254.169.254/", &hosted(&[])).unwrap_err();
    assert_eq!(
        error,
        WebhookUrlError::UnsafeAddress(IpBlockReason::LinkLocalMetadata)
    );
}

#[test]
fn public_literal_is_accepted_and_pinned_to_itself() {
    let target = validate_webhook_url("http://93.184.216.34/hook", &hosted(&[])).unwrap();
    let ip = target.first_ip().unwrap();
    assert_eq!(ip.ip().to_string(), "93.184.216.34");
    let plan = PinnedConnect::for_target(&target).unwrap();
    assert_eq!(plan.socket_destination().to_string(), "93.184.216.34");
}

#[test]
fn a_hostname_resolving_to_loopback_or_metadata_is_refused() {
    // The rebinding shape: an innocuous-looking name whose answer is internal.
    for answer in ["127.0.0.1", "169.254.169.254", "10.0.0.9"] {
        let url = "http://hooks.example.test:8443/cb?key=1".to_owned();
        let result = validate_webhook_url(&url, &hosted(&[answer]));
        assert!(result.is_err(), "{answer} must be refused");
    }
    // One bad record in an otherwise public set still fails closed.
    let result = validate_webhook_url(
        "http://hooks.example.test/cb",
        &hosted(&["93.184.216.34", "169.254.169.254"]),
    );
    assert!(result.is_err());

    // No answer at all is also a refusal, never an empty pin list.
    let result = validate_webhook_url("http://hooks.example.test/cb", &hosted(&[]));
    assert_eq!(result.unwrap_err(), WebhookUrlError::NoAddresses);
}

#[test]
fn internal_hostnames_are_refused_without_a_dns_answer() {
    for host in [
        "localhost",
        "metadata",
        "metadata.google.internal",
        "printer.local",
        "vault.internal",
        "box.lan",
        "corp.intranet",
        "dev.localhost",
        "LOCALHOST",
    ] {
        assert!(hostname_is_forbidden(host), "{host}");
        let url = format!("http://{host}/hook");
        assert!(validate_webhook_url(&url, &hosted(&["93.184.216.34"])).is_err());
    }
    assert!(!hostname_is_forbidden("hooks.example.test"));
}

#[test]
fn the_pinned_ip_is_the_validated_ip_and_host_stays_the_original_hostname() {
    let answers = hosted(&["198.51.100.7", "198.51.100.7", "203.0.113.9"]);
    let target: ValidatedWebhookTarget =
        validate_webhook_url("http://hooks.example.test:8443/cb", &answers).unwrap();
    // getaddrinfo duplicates collapse; the validated order is preserved.
    let validated: Vec<String> = target
        .validated_ips()
        .iter()
        .map(|ip| ip.ip().to_string())
        .collect();
    assert_eq!(validated, ["198.51.100.7", "203.0.113.9"]);

    let plan = PinnedConnect::for_target(&target).unwrap();
    assert_eq!(plan.socket_destination().to_string(), "198.51.100.7");
    assert_eq!(plan.connect_tcp_target().0.to_string(), "198.51.100.7");
    assert_eq!(plan.connect_tcp_target().1, 8443);

    // Mutation guards: a backend that pins Host or SNI to the IP fails these.
    assert_eq!(plan.sni_hostname(), "hooks.example.test");
    assert_eq!(plan.host_header(), "hooks.example.test");
    assert!(!plan.host_header().contains("198.51.100.7"));
    assert_eq!(target.url().host_header(), "hooks.example.test:8443");
    assert_eq!(CONNECT_PIN_OVERRIDE, BackendOverride::ConnectTcpOnly);
}

#[test]
fn classification_fails_closed_for_internal_ranges_and_honours_private_policy() {
    assert_eq!(
        classify_webhook_ip("192.168.1.50".parse().unwrap()),
        IpVerdict::Blocked(IpBlockReason::PrivateOrReserved)
    );
    assert_eq!(
        classify_outbound_ip("192.168.1.50".parse().unwrap(), PrivatePolicy::Allow),
        IpVerdict::Allowed
    );
    assert_eq!(
        classify_outbound_ip("192.168.1.50".parse().unwrap(), PrivatePolicy::Block),
        IpVerdict::Blocked(IpBlockReason::PrivateOrReserved)
    );
    // Metadata is blocked under BOTH policies.
    for policy in [PrivatePolicy::Allow, PrivatePolicy::Block] {
        assert_eq!(
            classify_outbound_ip("169.254.169.254".parse().unwrap(), policy),
            IpVerdict::Blocked(IpBlockReason::LinkLocalMetadata)
        );
    }
    assert!(classify_webhook_ip("93.184.216.34".parse().unwrap()).is_allowed());
    assert_eq!(
        parse_ip_address("fe80::1%eth0").unwrap().to_string(),
        "fe80::1"
    );
    assert!(parse_ip_address("not-an-ip").is_none());
}

#[test]
fn malformed_urls_are_rejected_before_any_resolution() {
    for url in [
        "",
        "   ",
        "ftp://hooks.example.test/",
        "//hooks.example.test/",
        "http:///hook",
        "http://hooks.example.test:70000/",
        "http://hooks.example.test:abc/",
        "http://[::1/",
    ] {
        assert!(
            validate_webhook_url(url, &hosted(&["93.184.216.34"])).is_err(),
            "{url}"
        );
    }
    let long = format!("http://hooks.example.test/{}", "x".repeat(3000));
    assert_eq!(
        validate_webhook_url(&long, &hosted(&[])).unwrap_err(),
        WebhookUrlError::Invalid(UrlError::TooLong)
    );
    assert_eq!(
        WebhookUrl::parse("http://hooks.example.test")
            .unwrap()
            .port(),
        80
    );
    assert_eq!(
        WebhookUrl::parse("https://hooks.example.test")
            .unwrap()
            .port(),
        443
    );
}

// ── T2203: strong-reference task registry ────────────────────────────────────

#[test]
fn a_tracked_delivery_is_held_until_it_is_finished() {
    let mut registry = TaskRegistry::new();
    let id = registry.track();
    assert!(registry.contains(id));
    assert_eq!(registry.live_count(), 1);
    assert!(!registry.is_empty());

    assert!(registry.finish(id));
    assert!(!registry.contains(id));
    assert_eq!(registry.live_count(), 0);
    assert!(registry.is_empty());
    assert!(
        !registry.finish(id),
        "finishing twice cannot release a second task"
    );
}

#[test]
fn fire_and_forget_tracks_only_allowed_events() {
    let mut registry = TaskRegistry::new();
    for event in ALLOWED_WEBHOOK_EVENTS {
        assert!(fire_and_forget(&mut registry, event).is_some(), "{event}");
    }
    assert_eq!(registry.live_count(), ALLOWED_WEBHOOK_EVENTS.len());
    assert!(fire_and_forget(&mut registry, "chat.deleted").is_none());
    assert_eq!(registry.live_count(), ALLOWED_WEBHOOK_EVENTS.len());
}

// ── T2204: presets and secret-at-rest decisions ──────────────────────────────

#[test]
fn all_eight_presets_have_stable_metadata() {
    assert_eq!(PRESETS.len(), 8);
    let keys: Vec<&str> = PRESETS.iter().map(|preset| preset.key()).collect();
    assert_eq!(
        keys,
        [
            "miniflux",
            "gitea",
            "linkding",
            "homeassistant",
            "ntfy",
            "discord_webhook",
            "vaultwarden",
            "freshrss"
        ]
    );
    for preset in PRESETS {
        assert_eq!(preset_for_key(preset.key()), Some(preset));
        assert_ne!(preset.name(), "");
        assert!(preset.description().len() > 40, "{}", preset.key());
    }
    assert!(preset_for_key("missing").is_none());
    assert_eq!(
        preset_for_key("homeassistant").unwrap().auth_type(),
        AuthType::Bearer
    );
    assert_eq!(preset_for_key("ntfy").unwrap().auth_type(), AuthType::None);
    assert_eq!(
        preset_for_key("miniflux").unwrap().auth_header(),
        Some("X-Auth-Token")
    );
    assert_eq!(
        preset_for_key("discord_webhook").unwrap().auth_type(),
        AuthType::None
    );
}

#[test]
fn an_api_key_is_encrypted_at_rest_masked_on_read_and_never_in_debug() {
    let cipher = TestCipher;
    let key = ApiKey::new("secret-token");
    assert!(format!("{key:?}").contains("redacted"));
    assert!(!format!("{key:?}").contains("secret-token"));

    let stored = encrypt_api_key(&cipher, &key);
    assert!(stored.as_str().starts_with(ENCRYPTED_PREFIX));
    assert!(!stored.as_str().contains("secret-token"));
    assert_eq!(decrypt_api_key(&cipher, &stored).reveal(), "secret-token");
    assert_eq!(masked_for_read(&cipher, &stored), "secr****");
    assert_eq!(mask_api_key(&key), "secr****");

    // Re-saving is idempotent; legacy plaintext is detected and migrated.
    let re_saved = encrypt_api_key(&cipher, &decrypt_api_key(&cipher, &stored));
    assert_eq!(re_saved, stored);
    let legacy = StoredSecret::new("legacy-secret");
    assert!(needs_encryption(&cipher, &legacy));
    assert!(!needs_encryption(&cipher, &stored));
    assert_eq!(decrypt_api_key(&cipher, &legacy).reveal(), "legacy-secret");
    assert_eq!(masked_for_read(&cipher, &StoredSecret::new("")), "");

    // A corrupt token degrades to "unconfigured", never a 500 or a leak.
    let corrupt = StoredSecret::new(format!("{ENCRYPTED_PREFIX}zzzz"));
    assert!(decrypt_api_key(&cipher, &corrupt).is_empty());
}

// ── T2205: recording resolver pins the validated IPs ─────────────────────────

#[test]
fn validated_ips_strip_zones_drop_junk_and_keep_first_seen_order() {
    let raw: Vec<String> = [
        "93.184.216.34",
        "93.184.216.34",
        "not-an-ip",
        "2001:db8::5",
        "2001:db8::5",
    ]
    .iter()
    .map(|text| (*text).to_owned())
    .collect();
    let ips = validated_connect_ips(&raw, PrivatePolicy::Allow);
    let rendered: Vec<String> = ips.iter().map(|ip| ip.ip().to_string()).collect();
    assert_eq!(rendered, ["93.184.216.34", "2001:db8::5"]);

    let zones: Vec<String> = ["fe80::1%eth0", "fe80::1%eth1", "fe80::1"]
        .iter()
        .map(|text| (*text).to_owned())
        .collect();
    // Link-local is never a valid connect target under either policy.
    assert_eq!(validated_connect_ips(&zones, PrivatePolicy::Allow).len(), 0);
}

#[test]
fn the_recording_resolver_pins_the_guard_answer_not_a_later_rebind() {
    let flipping = FlippingResolver {
        first: vec!["93.184.216.34".to_owned()],
        second: vec!["169.254.169.254".to_owned()],
        calls: Cell::new(0),
    };
    let mut recording = RecordingResolver::new(flipping);
    assert_eq!(recording.resolve("rebinding.example"), ["93.184.216.34"]);
    assert_eq!(recording.recorded(), ["93.184.216.34"]);

    let url = WebhookUrl::parse("http://rebinding.example/v1/items").unwrap();
    let plans = api_call_connect_plan(&url, &recording, PrivatePolicy::Block);
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].socket_destination().to_string(), "93.184.216.34");
    assert_eq!(plans[0].sni_hostname(), "rebinding.example");
    // A second resolution by the transport would be the vulnerability.
    assert_eq!(recording.recorded(), ["93.184.216.34"]);
}

#[test]
fn outbound_guard_allows_private_by_default_but_never_metadata() {
    let url = "http://192.168.1.50/api";
    let private = hosted(&["192.168.1.50"]);
    assert!(check_outbound_url(url, &private, PrivatePolicy::Allow).is_ok());
    assert!(check_outbound_url(url, &private, PrivatePolicy::Block).is_err());

    let metadata = hosted(&["169.254.169.254"]);
    for policy in [PrivatePolicy::Allow, PrivatePolicy::Block] {
        assert!(check_outbound_url("http://internal.example/api", &metadata, policy).is_err());
    }
    let public = hosted(&["93.184.216.34"]);
    assert!(check_outbound_url("http://api.example/api", &public, PrivatePolicy::Block).is_ok());
}

#[test]
fn base_urls_and_paths_are_joined_without_host_escape() {
    assert!(validate_api_path("/v1/items?limit=1").is_ok());
    assert!(validate_api_path("https://evil.test/x").is_err());
    assert!(validate_api_path("items").is_err());
    assert!(validate_api_path("/items#frag").is_err());

    let base = normalize_base_url("  HTTPS://Example.Test/root/  ").unwrap();
    assert_eq!(base.as_str(), "HTTPS://Example.Test/root");
    assert!(normalize_base_url("http://example.test/api?token=abc").is_err());
    assert!(normalize_base_url("http://example.test/api#frag").is_err());
    assert_eq!(
        join_integration_url(base.as_str(), "/v1/items"),
        "HTTPS://Example.Test/root/v1/items"
    );
    // A bare slash must not append a trailing slash to a POST-to-base URL.
    assert_eq!(
        join_integration_url("https://discord.test/webhook", "/"),
        "https://discord.test/webhook"
    );
}

// ── T2206: truncation decisions ──────────────────────────────────────────────

fn big_list() -> Vec<SerializedItem> {
    (0..120)
        .map(|index| {
            SerializedItem::new(format!(
                "{{\n  \"id\": {index},\n  \"name\": \"item_{index}\",\n  \"data\": \"{}\"\n}}",
                "x".repeat(80)
            ))
        })
        .collect()
}

#[test]
fn a_large_json_list_is_binary_search_truncated_with_a_sentinel() {
    let items = big_list();
    let full = render_list(&items, None);
    assert!(full.len() > RESPONSE_LIMIT);

    let result: ListTruncation = truncate_list(&items, RESPONSE_LIMIT);
    assert!(result.truncated);
    assert!(result.shown_items < result.total_items);
    assert_eq!(result.total_items, 120);
    assert!(result.rendered.len() <= RESPONSE_LIMIT);
    assert!(result.rendered.starts_with("[\n"));
    assert!(result.rendered.ends_with("\n]"));
    assert!(result.rendered.contains("\"_truncated\": true"));
    assert!(
        result
            .rendered
            .contains(&format!("\"total_items\": {}", result.total_items))
    );
    assert!(
        result
            .rendered
            .contains(&format!("\"shown_items\": {}", result.shown_items))
    );
    // The kept items appear in order and none of the dropped ones survive.
    // Matching on the name field avoids depending on the array's indentation.
    let mut previous = 0;
    for index in 0..result.shown_items {
        let needle = format!("\"name\": \"item_{index}\"");
        let position = result.rendered.find(&needle).unwrap();
        assert!(position > previous, "item {index} is out of order");
        previous = position;
    }
    assert!(
        !result
            .rendered
            .contains(&format!("\"name\": \"item_{}\"", result.shown_items))
    );
    assert_eq!(result.rendered.matches("\"_truncated\": true").count(), 1);

    let small = truncate_list(&items[..5], RESPONSE_LIMIT);
    assert!(!small.truncated);
    assert_eq!(small.shown_items, 5);
    assert_eq!(small.rendered, render_list(&items[..5], None));
}

#[test]
fn the_list_prefix_is_the_largest_one_that_fits_with_the_sentinel() {
    // Independent linear oracle: binary search must not overshoot or stop early.
    let items = big_list();
    let limit = RESPONSE_LIMIT;
    let total = items.len();
    let empty_marker = format!(
        "{{\n  \"_truncated\": true,\n  \"total_items\": {total},\n  \"shown_items\": 0\n}}"
    );
    let budget = limit.saturating_sub(empty_marker.len().saturating_add(6));
    let expected = (0..=total)
        .rev()
        .find(|count| render_list(&items[..*count], None).len() < budget)
        .unwrap();
    let result = truncate_list(&items, limit);
    assert_eq!(result.shown_items, expected);
    assert!(render_list(&items[..=expected], None).len() >= budget);

    // Explicit marker shown_items is part of the computed budget, so the
    // rendered result with that number still fits.
    assert!(result.rendered.len() <= limit);
    let with_expected_marker = render_list(
        &items[..expected],
        Some(TruncationMarker {
            total_items: total,
            shown_items: expected,
        }),
    );
    assert_eq!(result.rendered, with_expected_marker);
}

fn big_dict() -> Vec<SerializedEntry> {
    (0..100)
        .map(|index| SerializedEntry {
            key: format!("key_{index}"),
            value: format!("\"{}\"", "v".repeat(200)),
        })
        .collect()
}

#[test]
fn a_large_json_dict_is_truncated_in_insertion_order() {
    let entries = big_dict();
    let result: DictTruncation = truncate_dict(&entries, RESPONSE_LIMIT);
    assert!(result.truncated);
    assert!(result.rendered.len() <= RESPONSE_LIMIT);
    assert!(result.rendered.contains("\"_truncated\": true"));
    assert!(result.kept.len() < entries.len());
    let kept_keys: Vec<&str> = result.kept.iter().map(|entry| entry.key.as_str()).collect();
    let expected: Vec<&str> = entries[..kept_keys.len()]
        .iter()
        .map(|entry| entry.key.as_str())
        .collect();
    assert_eq!(kept_keys, expected, "insertion order must be preserved");
    for entry in &result.kept {
        assert!(
            result
                .rendered
                .contains(&format!("\"{}\": {}", entry.key, entry.value))
        );
    }
    assert!(!result.rendered.contains("\"key_99\""));

    let small = truncate_dict(&entries[..3], RESPONSE_LIMIT);
    assert!(!small.truncated);
    assert_eq!(small.kept.len(), 3);
    assert!(!small.rendered.contains("_truncated"));
}

#[test]
fn dict_truncation_stops_at_the_first_member_that_does_not_fit() {
    let entries = vec![
        SerializedEntry {
            key: "first".to_owned(),
            value: "\"ok\"".to_owned(),
        },
        SerializedEntry {
            key: "huge".to_owned(),
            value: format!("\"{}\"", "z".repeat(400)),
        },
        SerializedEntry {
            key: "later".to_owned(),
            value: "\"small\"".to_owned(),
        },
    ];
    let result = truncate_dict(&entries, 100);
    let keys: Vec<&str> = result.kept.iter().map(|entry| entry.key.as_str()).collect();
    assert_eq!(keys, ["first"]);
    assert!(result.truncated);
    assert!(!result.rendered.contains("\"later\""));
}

#[test]
fn plain_text_truncation_counts_characters_and_marks_the_total() {
    assert_eq!(truncate_plain_text("hello", 10), "hello");
    assert_eq!(
        truncate_plain_text(&"é".repeat(10), 4),
        format!("{}\n... (truncated, 10 chars total)", "é".repeat(4))
    );
}

// ── T2207: HTTP failure provenance ───────────────────────────────────────────

#[test]
fn a_sub_400_response_is_success_without_a_failure_marker() {
    for status in [200, 301, 399] {
        let result = ApiCallResult::from_http_response(status, "ignored");
        assert_eq!(
            status_class(status),
            odysseus_integrations::webhook_policy::StatusClass::Success
        );
        assert_eq!(result.exit_code(), 0);
        assert!(!result.untrusted_content());
        assert!(
            matches!(result, ApiCallResult::Success(success) if success.output == format!("HTTP {status}\nignored"))
        );
    }
}

#[test]
fn every_http_error_explicitly_marks_the_response_body_untrusted() {
    for status in [400, 401, 404, 429, 500, 503] {
        let result = ApiCallResult::from_http_response(status, "{\"error\":\"denied\"}");
        assert_eq!(
            status_class(status),
            odysseus_integrations::webhook_policy::StatusClass::Failure
        );
        assert_eq!(result.exit_code(), 1, "{status}");
        assert!(result.untrusted_content(), "{status}");
        let (error, untrusted, source) = match &result {
            ApiCallResult::Failure(failure) => (
                failure.error.as_str(),
                failure.untrusted_content,
                failure.source,
            ),
            ApiCallResult::Success(success) => (
                success.output.as_str(),
                false,
                FailureSource::RemoteHttpError,
            ),
        };
        assert_eq!(error, format!("HTTP {status}\n{{\"error\":\"denied\"}}"));
        assert!(untrusted, "{status}");
        assert_eq!(source, FailureSource::RemoteHttpError);
    }
}
