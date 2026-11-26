//! Behavioural tests for the pure email security decisions in
//! `odysseus_services::email_security`.
//!
//! Every value is injected: no socket, clock, database, session store or wall
//! clock sleep is used. The assertions are exact on purpose — a stub that
//! dropped the owner from a key, took locks in arrival order, accepted a
//! sessionless callback without a signed state, or used a 45/1800-second cache
//! would fail them.

use odysseus_services::email_security::{
    AccountRef, AccountRow, AiDecision, AiMode, AiRefusal, AiRequest, CacheDecision, CacheLayer,
    CacheUse, DEFAULT_INDEX_NAME, DefaultIndexViolation, EmailEndpoint, EndpointGuard,
    EndpointKind, IMAP_IDLE_MAX_SECS, IsolationDecision, IsolationDenial, LIST_TTL_SECS,
    OAuthCallbackDecision, OwnerLockPlan, PREFETCH_MAX_BYTES, PREFETCH_WARM_LIMIT, Principal,
    READ_TTL_SECS, RowOwner, SetDefaultDecision, SqlDialect, ai_decision, cache_decision,
    default_index_ddl, default_index_violation, endpoint_guard, endpoint_isolation,
    make_oauth_state, oauth_callback_decision, owner_lock_plan, prefetch_plan,
    set_default_decision, verify_oauth_state,
};

const KEY: &[u8] = b"test-only-oauth-state-key-32bytes!";

// ─── T1602 — partial unique index ──────────────────────────────────────────

fn account(id: &str, owner: Option<&str>, is_default: bool) -> AccountRow {
    AccountRow {
        id: id.to_owned(),
        owner: owner.map(ToOwned::to_owned),
        is_default,
    }
}

#[test]
fn index_name_and_sqlite_ddl_pin_owner_and_default_predicate() {
    assert_eq!(
        DEFAULT_INDEX_NAME,
        "ux_email_accounts_one_default_per_owner"
    );
    let ddl = default_index_ddl(SqlDialect::Sqlite);
    assert!(ddl.contains("CREATE UNIQUE INDEX IF NOT EXISTS"), "{ddl}");
    assert!(ddl.contains(DEFAULT_INDEX_NAME), "{ddl}");
    assert!(ddl.contains("COALESCE(owner, '')"), "{ddl}");
    assert!(ddl.contains("WHERE is_default = 1"), "{ddl}");
}

#[test]
fn postgresql_ddl_uses_functional_index_and_is_true() {
    let ddl = default_index_ddl(SqlDialect::Postgresql);
    assert!(ddl.contains("((COALESCE(owner, '')))"), "{ddl}");
    assert!(ddl.contains("WHERE is_default IS TRUE"), "{ddl}");
    assert!(!ddl.contains("WHERE is_default = 1"), "{ddl}");
}

#[test]
fn two_owners_may_each_hold_one_default() {
    let rows = [
        account("alice-default", Some("alice"), true),
        account("bob-default", Some("bob"), true),
    ];
    assert_eq!(default_index_violation(&rows), None);
}

#[test]
fn null_and_empty_owner_defaults_collide_on_the_legacy_scope() {
    let rows = [account("new", Some(""), true), account("old", None, true)];
    assert_eq!(
        default_index_violation(&rows),
        Some(DefaultIndexViolation {
            owner: String::new(),
            first_id: "new".to_owned(),
            duplicate_id: "old".to_owned(),
        })
    );
}

#[test]
fn duplicate_default_diagnostic_is_independent_of_row_order() {
    let rows = [
        account("newest", Some("carol"), true),
        account("zulu", Some("carol"), true),
        account("alpha", Some("carol"), true),
    ];
    let expected = DefaultIndexViolation {
        owner: "carol".to_owned(),
        first_id: "alpha".to_owned(),
        duplicate_id: "newest".to_owned(),
    };
    assert_eq!(default_index_violation(&rows), Some(expected.clone()));
    let mut reversed = rows;
    reversed.reverse();
    assert_eq!(default_index_violation(&reversed), Some(expected));
}

#[test]
fn set_default_is_scoped_to_the_callers_owner() {
    let rows = [
        account("alice-default", Some("alice"), true),
        account("bob-other", Some("bob"), false),
    ];
    // Alice's default does not conflict with Bob's mutation.
    assert_eq!(
        set_default_decision(&rows, "bob-other", Some("bob")),
        SetDefaultDecision::Allow
    );
    assert_eq!(
        set_default_decision(&rows, "bob-other", Some("alice")),
        SetDefaultDecision::InvalidTarget
    );
    assert_eq!(
        set_default_decision(&rows, "missing", Some("bob")),
        SetDefaultDecision::InvalidTarget
    );
}

#[test]
fn a_second_default_in_the_same_scope_conflicts() {
    let rows = [
        account("old", Some("alice"), true),
        account("new", Some("alice"), false),
    ];
    assert_eq!(
        set_default_decision(&rows, "new", Some("alice")),
        SetDefaultDecision::Conflict {
            owner: "alice".to_owned(),
            existing_id: "old".to_owned(),
        }
    );
    // The already-default account is allowed to remain the sole default.
    assert_eq!(
        set_default_decision(&rows, "old", Some("alice")),
        SetDefaultDecision::Allow
    );
}

#[test]
fn legacy_scope_is_enforced_for_set_default_too() {
    let rows = [
        account("legacy", None, true),
        account("named", Some("alice"), false),
    ];
    assert_eq!(
        set_default_decision(&rows, "named", None),
        SetDefaultDecision::InvalidTarget
    );
    assert_eq!(
        set_default_decision(&rows, "legacy", Some("")),
        SetDefaultDecision::Allow
    );
}

// ─── T1604 — sorted owner locks ────────────────────────────────────────────

#[test]
fn sqlite_uses_one_immediate_writer_reservation() {
    assert_eq!(
        owner_lock_plan(SqlDialect::Sqlite, &[Some("zeta"), Some("alpha")]),
        OwnerLockPlan::SqliteImmediate
    );
}

#[test]
fn row_locks_are_sorted_deduplicated_and_normalized() {
    let plan = owner_lock_plan(
        SqlDialect::Postgresql,
        &[Some("zeta"), None, Some("alpha"), Some(""), Some("zeta")],
    );
    let expected = vec![String::new(), "alpha".to_owned(), "zeta".to_owned()];
    let keys: Vec<String> = match plan {
        OwnerLockPlan::RowLocks { owner_keys } => owner_keys.into_vec(),
        OwnerLockPlan::SqliteImmediate => Vec::new(),
    };
    assert_eq!(keys, expected);
}

#[test]
fn reversed_owner_input_yields_the_identical_lock_order() {
    let left = owner_lock_plan(
        SqlDialect::Postgresql,
        &[Some("beta"), Some("alpha"), Some("gamma")],
    );
    let right = owner_lock_plan(
        SqlDialect::Postgresql,
        &[Some("gamma"), Some("beta"), Some("alpha")],
    );
    assert_eq!(left, right);
}

#[test]
fn an_empty_owner_request_still_locks_the_legacy_scope() {
    let plan = owner_lock_plan(SqlDialect::Postgresql, &[]);
    let keys: Vec<String> = match plan {
        OwnerLockPlan::RowLocks { owner_keys } => owner_keys.into_vec(),
        OwnerLockPlan::SqliteImmediate => Vec::new(),
    };
    assert_eq!(keys, vec![String::new()]);
}

// ─── T1613 — AI mode decisions ─────────────────────────────────────────────

fn ai_request<'a>(mode: AiMode, body: &'a str, caller_owner: &'a str) -> AiRequest<'a> {
    AiRequest {
        mode,
        body,
        caller_owner,
        account: AccountRef::None,
        user_hint: "",
        message_id: "<msg@example.com>",
    }
}

fn cache_use(decision: AiDecision) -> Option<CacheUse> {
    match decision {
        AiDecision::Proceed {
            first_endpoint,
            cache,
        } => {
            assert_eq!(first_endpoint, EndpointKind::Utility);
            Some(cache)
        }
        AiDecision::Refused(_) => None,
    }
}

#[test]
fn ai_mode_parses_route_names_and_rejects_unknown_modes() {
    assert_eq!(AiMode::parse("summarize"), Some(AiMode::Summarize));
    assert_eq!(AiMode::parse("translate"), Some(AiMode::Translate));
    assert_eq!(AiMode::parse("ai-reply"), Some(AiMode::Reply));
    assert_eq!(AiMode::parse("extract-style"), Some(AiMode::ExtractStyle));
    assert_eq!(AiMode::parse("delete"), None);
    assert_eq!(AiMode::ALL.len(), 4);
}

#[test]
fn every_ai_mode_prefers_the_utility_endpoint() {
    for mode in AiMode::ALL {
        assert_eq!(
            cache_use(ai_decision(&ai_request(mode, "Some email body", "alice"))),
            Some(CacheUse::Consult),
            "mode {mode:?}"
        );
    }
}

#[test]
fn every_ai_mode_refuses_a_blank_body() {
    for mode in AiMode::ALL {
        assert_eq!(
            ai_decision(&ai_request(mode, "  \n\t ", "alice")),
            AiDecision::Refused(AiRefusal::MissingBody),
            "mode {mode:?}"
        );
    }
}

#[test]
fn every_ai_mode_refuses_an_account_owned_by_someone_else() {
    for mode in AiMode::ALL {
        let mut request = ai_request(mode, "Body", "bob");
        request.account = AccountRef::Named {
            id: "acct-alice",
            owner: Some("alice"),
        };
        assert_eq!(
            ai_decision(&request),
            AiDecision::Refused(AiRefusal::ForbiddenAccount),
            "mode {mode:?}"
        );
    }
}

#[test]
fn a_named_account_in_the_callers_scope_proceeds() {
    let mut request = ai_request(AiMode::Summarize, "Body", "alice");
    request.account = AccountRef::Named {
        id: "acct-alice",
        owner: Some("alice"),
    };
    assert_eq!(cache_use(ai_decision(&request)), Some(CacheUse::Consult));
}

#[test]
fn reply_bypasses_the_cache_for_hints_account_scopes_and_missing_message_id() {
    let mut hinted = ai_request(AiMode::Reply, "Body", "alice");
    hinted.user_hint = "Make it shorter";
    assert_eq!(cache_use(ai_decision(&hinted)), Some(CacheUse::Bypass));

    let mut scoped = ai_request(AiMode::Reply, "Body", "alice");
    scoped.account = AccountRef::Named {
        id: "acct-alice",
        owner: Some("alice"),
    };
    assert_eq!(cache_use(ai_decision(&scoped)), Some(CacheUse::Bypass));

    let mut no_id = ai_request(AiMode::Reply, "Body", "alice");
    no_id.message_id = "";
    assert_eq!(cache_use(ai_decision(&no_id)), Some(CacheUse::Bypass));
}

#[test]
fn summary_without_a_message_id_has_no_cache_key_but_translation_does() {
    let mut no_id = ai_request(AiMode::Summarize, "Body", "alice");
    no_id.message_id = "";
    assert_eq!(cache_use(ai_decision(&no_id)), Some(CacheUse::Bypass));

    let mut translation = ai_request(AiMode::Translate, "Body", "alice");
    translation.message_id = "";
    assert_eq!(
        cache_use(ai_decision(&translation)),
        Some(CacheUse::Consult)
    );
}

// ─── T1614 — four-layer cache ──────────────────────────────────────────────

#[test]
fn cache_lifetimes_are_exactly_eight_and_sixty_seconds() {
    assert_eq!(LIST_TTL_SECS, 8);
    assert_eq!(READ_TTL_SECS, 60);
    assert_eq!(CacheLayer::List.lifetime_secs(), 8);
    assert_eq!(CacheLayer::Read.lifetime_secs(), 60);
    assert_eq!(CacheLayer::Prefetch.lifetime_secs(), 60);
    assert_eq!(CacheLayer::ImapPool.lifetime_secs(), IMAP_IDLE_MAX_SECS);
    assert_eq!(CacheLayer::ALL.len(), 4);
}

#[test]
fn list_entries_expire_at_eight_seconds() {
    assert_eq!(
        cache_decision(CacheLayer::List, true, 7),
        CacheDecision::Hit
    );
    assert_eq!(
        cache_decision(CacheLayer::List, true, 8),
        CacheDecision::Expired
    );
    assert_eq!(
        cache_decision(CacheLayer::List, false, 0),
        CacheDecision::Miss
    );
}

#[test]
fn read_entries_expire_at_sixty_seconds() {
    assert_eq!(
        cache_decision(CacheLayer::Read, true, 59),
        CacheDecision::Hit
    );
    assert_eq!(
        cache_decision(CacheLayer::Read, true, 60),
        CacheDecision::Expired
    );
    assert_eq!(
        cache_decision(CacheLayer::Prefetch, true, 60),
        CacheDecision::Expired
    );
}

#[test]
fn pooled_imap_connections_expire_at_the_idle_limit() {
    assert_eq!(
        cache_decision(CacheLayer::ImapPool, true, IMAP_IDLE_MAX_SECS - 1),
        CacheDecision::Hit
    );
    assert_eq!(
        cache_decision(CacheLayer::ImapPool, true, IMAP_IDLE_MAX_SECS),
        CacheDecision::Expired
    );
}

#[test]
fn prefetch_respects_limit_cached_uids_and_byte_budget() {
    let visible = ["1", "2", "3", "4", "5", "6", "7", "8"];
    let sizes = [10, 10, PREFETCH_MAX_BYTES, 10, 10, 10, 10, 10];
    let plan = prefetch_plan(&visible, &["4"], &sizes);
    let expected = vec![
        "1".to_owned(),
        "2".to_owned(),
        "5".to_owned(),
        "6".to_owned(),
        "7".to_owned(),
        "8".to_owned(),
    ];
    assert_eq!(plan.uids.as_ref(), expected.as_slice());

    // With no cached UIDs and no byte pressure the warm limit is the binding
    // constraint: eight visible UIDs produce at most six prefetches.
    let small_sizes = [10; 8];
    let limited = prefetch_plan(&visible, &[], &small_sizes);
    assert_eq!(limited.uids.len(), PREFETCH_WARM_LIMIT);
    assert_eq!(PREFETCH_WARM_LIMIT, 6);
    assert_eq!(PREFETCH_MAX_BYTES, 192 * 1024);
}

// ─── T1622 — owner isolation on every endpoint ─────────────────────────────

fn principal_for(endpoint: EmailEndpoint, owner: &'static str) -> Principal<'static> {
    if endpoint == EmailEndpoint::OAuthCallback {
        Principal::ValidatedState { owner }
    } else {
        Principal::User(owner)
    }
}

#[test]
fn every_endpoint_requires_row_owner_isolation_not_bare_authentication() {
    assert_eq!(EmailEndpoint::ALL.len(), 16);
    for endpoint in EmailEndpoint::ALL {
        assert_eq!(
            endpoint_guard(endpoint),
            EndpointGuard::OwnerIsolated,
            "{endpoint:?}"
        );
    }
}

#[test]
fn every_endpoint_denies_a_row_owned_by_another_user() {
    for endpoint in EmailEndpoint::ALL {
        let row = RowOwner {
            owner: Some("alice"),
            mailbox_logins: &["alice@example.com"],
        };
        assert_eq!(
            endpoint_isolation(endpoint, &principal_for(endpoint, "bob"), &row),
            IsolationDecision::Deny(IsolationDenial::NotOwner {
                owner: "alice".to_owned(),
            }),
            "{endpoint:?}"
        );
    }
}

#[test]
fn every_endpoint_denies_an_ownerless_row_to_an_unrelated_named_user() {
    // The stricter-than-require_user invariant: a named caller with NO
    // mailbox match must never see a shared legacy row. Python DOES grant a
    // match on the row's imap_user/from_address, so the non-match is the case
    // to deny here (a critic found that denying the match locked out real
    // owners of legacy accounts).
    for endpoint in EmailEndpoint::ALL {
        let row = RowOwner {
            owner: None,
            mailbox_logins: &["carol@example.com"],
        };
        assert_eq!(
            endpoint_isolation(endpoint, &principal_for(endpoint, "bob"), &row),
            IsolationDecision::Deny(IsolationDenial::NotOwner {
                owner: String::new(),
            }),
            "{endpoint:?}"
        );
    }
}

#[test]
fn authenticated_users_can_reach_their_own_rows_and_single_user_can_reach_shared_rows() {
    for endpoint in EmailEndpoint::ALL {
        if endpoint == EmailEndpoint::OAuthCallback {
            continue;
        }
        let owned = RowOwner {
            owner: Some("alice"),
            mailbox_logins: &[],
        };
        assert_eq!(
            endpoint_isolation(endpoint, &Principal::User("alice"), &owned),
            IsolationDecision::Allow,
            "{endpoint:?}"
        );
        let shared = RowOwner {
            owner: Some(""),
            mailbox_logins: &[],
        };
        assert_eq!(
            endpoint_isolation(endpoint, &Principal::SingleUser, &shared),
            IsolationDecision::Allow,
            "{endpoint:?}"
        );
    }
}

#[test]
fn a_signed_state_is_not_a_session_on_any_other_endpoint() {
    let row = RowOwner {
        owner: Some("alice"),
        mailbox_logins: &["alice@example.com"],
    };
    for endpoint in EmailEndpoint::ALL {
        if endpoint == EmailEndpoint::OAuthCallback {
            continue;
        }
        assert_eq!(
            endpoint_isolation(
                endpoint,
                &Principal::ValidatedState { owner: "alice" },
                &row
            ),
            IsolationDecision::Deny(IsolationDenial::NoSession),
            "{endpoint:?}"
        );
    }
    assert_eq!(
        endpoint_isolation(
            EmailEndpoint::OAuthCallback,
            &Principal::ValidatedState { owner: "alice" },
            &row
        ),
        IsolationDecision::Allow
    );
    assert_eq!(
        endpoint_isolation(
            EmailEndpoint::OAuthCallback,
            &Principal::User("alice"),
            &row
        ),
        IsolationDecision::Deny(IsolationDenial::NoSession)
    );
}

// ─── T1623 — sessionless OAuth callback ────────────────────────────────────

#[test]
fn oauth_state_round_trips_account_owner_and_nonce() {
    let token = make_oauth_state("acct-123", "user@example.com", "nonce-1", KEY);
    let decoded = verify_oauth_state(&token, KEY).expect("valid state must decode");
    assert_eq!(decoded.account_id, "acct-123");
    assert_eq!(decoded.owner, "user@example.com");
    assert_eq!(decoded.nonce, "nonce-1");
}

#[test]
fn oauth_state_nonce_is_unique_per_call() {
    let first = make_oauth_state("acct", "alice", "nonce-a", KEY);
    let second = make_oauth_state("acct", "alice", "nonce-b", KEY);
    assert_ne!(first, second);
    assert_eq!(
        verify_oauth_state(&first, KEY).expect("first state").nonce,
        "nonce-a"
    );
    assert_eq!(
        verify_oauth_state(&second, KEY)
            .expect("second state")
            .nonce,
        "nonce-b"
    );
}

#[test]
fn oauth_state_round_trips_separator_rich_fields() {
    let token = make_oauth_state("acct|1:2", "alice|:bob", "n|once", KEY);
    let decoded = verify_oauth_state(&token, KEY).expect("separator-rich state must decode");
    assert_eq!(decoded.account_id, "acct|1:2");
    assert_eq!(decoded.owner, "alice|:bob");
    assert_eq!(decoded.nonce, "n|once");
}

#[test]
fn oauth_state_rejects_tampering_forgery_and_garbage() {
    let token = make_oauth_state("acct-123", "alice", "nonce", KEY);
    let mut tampered = token.as_bytes().to_vec();
    tampered[0] = if tampered[0] == b'A' { b'B' } else { b'A' };
    let tampered = String::from_utf8(tampered).expect("base64url is ASCII");
    assert_eq!(verify_oauth_state(&tampered, KEY), None);
    assert_eq!(verify_oauth_state(&token, b"another-key"), None);
    assert_eq!(verify_oauth_state("", KEY), None);
    assert_eq!(verify_oauth_state("not base64!!", KEY), None);
    assert_eq!(verify_oauth_state("AAAA", KEY), None);
}

#[test]
fn callback_needs_no_session_and_accepts_a_valid_state() {
    let token = make_oauth_state("acct-1", "alice", "nonce", KEY);
    // No session, principal or cookie is part of this call at all.
    assert_eq!(
        oauth_callback_decision(Some("code"), Some(&token), None, Some("alice"), KEY),
        OAuthCallbackDecision::Accepted {
            account_id: "acct-1".to_owned(),
            owner: "alice".to_owned(),
        }
    );
}

#[test]
fn callback_refuses_missing_or_invalid_state() {
    assert_eq!(
        oauth_callback_decision(Some("code"), None, None, Some("alice"), KEY),
        OAuthCallbackDecision::MissingCodeOrState
    );
    assert_eq!(
        oauth_callback_decision(None, Some("state"), None, Some("alice"), KEY),
        OAuthCallbackDecision::MissingCodeOrState
    );
    let token = make_oauth_state("acct", "alice", "nonce", KEY);
    assert_eq!(
        oauth_callback_decision(
            Some("code"),
            Some(&token),
            None,
            Some("alice"),
            b"wrong-key"
        ),
        OAuthCallbackDecision::InvalidState
    );
    assert_eq!(
        oauth_callback_decision(Some("code"), Some("garbage"), None, Some("alice"), KEY),
        OAuthCallbackDecision::InvalidState
    );
}

#[test]
fn callback_refuses_a_state_from_another_owner_and_ownerless_rows_for_named_users() {
    let token = make_oauth_state("acct-x", "bob", "nonce", KEY);
    assert_eq!(
        oauth_callback_decision(Some("code"), Some(&token), None, Some("alice"), KEY),
        OAuthCallbackDecision::OwnerMismatch
    );
    // Python rejects only when BOTH owners are set and differ. An ownerless
    // row falls through to the signed state + mailbox identity safeguard.
    assert_eq!(
        oauth_callback_decision(Some("code"), Some(&token), None, None, KEY),
        OAuthCallbackDecision::Accepted {
            account_id: "acct-x".to_owned(),
            owner: "bob".to_owned(),
        }
    );
    let single_user = make_oauth_state("acct-legacy", "", "nonce", KEY);
    assert_eq!(
        oauth_callback_decision(Some("code"), Some(&single_user), None, Some(""), KEY),
        OAuthCallbackDecision::Accepted {
            account_id: "acct-legacy".to_owned(),
            owner: String::new(),
        }
    );
}

#[test]
fn provider_error_and_empty_code_are_refused_before_state_use() {
    let token = make_oauth_state("acct", "alice", "nonce", KEY);
    assert_eq!(
        oauth_callback_decision(
            Some("code"),
            Some(&token),
            Some("access_denied"),
            Some("alice"),
            KEY
        ),
        OAuthCallbackDecision::ProviderError
    );
    assert_eq!(
        oauth_callback_decision(Some(""), Some(&token), None, Some("alice"), KEY),
        OAuthCallbackDecision::MissingCodeOrState
    );
}

#[test]
fn a_legacy_ownerless_row_is_visible_to_its_mailbox_owner() {
    // Python's test_email_ownerless_account_owner_scope.py:73 pins this:
    // _assert_owns_account allows a named caller equal to imap_user/from_address.
    for endpoint in EmailEndpoint::ALL {
        let row = RowOwner {
            owner: None,
            mailbox_logins: &["alice@corp.com"],
        };
        assert_eq!(
            endpoint_isolation(endpoint, &principal_for(endpoint, "alice@corp.com"), &row),
            IsolationDecision::Allow,
            "{endpoint:?}: the legacy mailbox owner must be able to read their account"
        );
    }
}

#[test]
fn an_ownerless_row_denies_a_named_caller_without_a_mailbox_match() {
    // T4479 resolves the doc/code contradiction in favour of Python's
    // `_account_visible_to_owner` (routes/email_helpers.py:488-505): a mailbox
    // match is the ONLY grant for a legacy row, but it IS a grant.
    let row = RowOwner {
        owner: None,
        mailbox_logins: &["alice@corp.com"],
    };
    for endpoint in EmailEndpoint::ALL {
        let stranger = principal_for(endpoint, "bob@corp.com");
        assert_eq!(
            endpoint_isolation(endpoint, &stranger, &row),
            IsolationDecision::Deny(IsolationDenial::NotOwner {
                owner: String::new()
            }),
            "{endpoint:?}: no mailbox match must stay denied"
        );
        // The single-user caller still sees legacy rows (Python's owner == "").
        let single_user = principal_for(endpoint, "");
        assert_eq!(
            endpoint_isolation(endpoint, &single_user, &row),
            IsolationDecision::Allow,
            "{endpoint:?}: single-user mode must keep legacy access"
        );
    }
}

#[test]
fn the_twin_callback_also_refuses_a_weak_signing_key() {
    // A security critic found that this callback lacked the guard present in
    // email_lifecycle::callback_decision, so an empty key let anyone forge a
    // state on the auth-exempt route.
    use odysseus_services::email_security::{
        OAUTH_KEY_MIN_BYTES, OAuthCallbackDecision, make_oauth_state, oauth_callback_decision,
    };
    assert!(KEY.len() >= OAUTH_KEY_MIN_BYTES);
    let forged = make_oauth_state("victim-acct", "victim", "nonce-000000000000", b"");
    assert_eq!(
        oauth_callback_decision(Some("code"), Some(&forged), None, Some("victim"), b""),
        OAuthCallbackDecision::InvalidState
    );
    let strong = make_oauth_state("victim-acct", "victim", "nonce-000000000000", KEY);
    assert_eq!(
        oauth_callback_decision(Some("code"), Some(&strong), None, Some("victim"), KEY),
        OAuthCallbackDecision::Accepted {
            account_id: "victim-acct".to_owned(),
            owner: "victim".to_owned(),
        }
    );
}
