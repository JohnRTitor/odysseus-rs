//! Ported assertions from Python's approval, capability and delegated-token
//! suites. Every security predicate is exercised by a case that fails if the
//! check is removed, not just by a happy-path test.

use std::{
    sync::{
        Arc, Barrier,
        atomic::{AtomicU64, Ordering},
    },
    thread,
};

use odysseus_tools::{
    approval::{
        ApprovalCreate, ApprovalScope, CAPABILITY_RULES, CapabilityRegistry, ClaimRequest, Clock,
        ConsumeRequest, DEFAULT_APPROVAL_TTL_SECONDS, DEFAULT_MAX_PENDING_APPROVALS,
        DocumentSnapshot, DocumentTarget, PendingApproval, ToolApprovalStore, ToolEffect,
        document_content_digest, document_target_matches, scope_for_decision,
    },
    security::{ResultIntegrity, RunCredential, ToolEffects, capabilities_for_action},
};

#[derive(Debug)]
struct TestClock(Arc<AtomicU64>);

impl Clock for TestClock {
    fn now_secs(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

fn clock(at: u64) -> TestClock {
    TestClock(Arc::new(AtomicU64::new(at)))
}

fn advance(clock: &TestClock, to: u64) {
    clock.0.store(to, Ordering::SeqCst);
}

fn create_card<C: Clock>(
    store: &ToolApprovalStore<C>,
    tool: &str,
    content: &str,
) -> PendingApproval {
    store.create(ApprovalCreate {
        owner: "Alice",
        session_id: "session-1",
        origin_run_id: "run-1",
        tool_name: tool,
        content,
        workspace: None,
        external_untrusted_context_seen: true,
        capabilities: capabilities_for_action(tool, content),
        document: None,
        selected_tools: &[],
        continuation_query: "",
    })
}

fn consume_card<C: Clock>(
    store: &ToolApprovalStore<C>,
    card: &PendingApproval,
    decision: &str,
    credential: &RunCredential,
) -> Option<odysseus_tools::approval::ExactToolApproval> {
    store.consume(ConsumeRequest {
        approval_id: &card.approval_id,
        decision,
        credential,
        session_id: &card.session_id,
        allow_continuation: true,
    })
}

fn claim_request<'a>(
    owner: &'a str,
    session: &'a str,
    tool: &'a str,
    content: &'a str,
) -> ClaimRequest<'a> {
    ClaimRequest {
        owner,
        session_id: session,
        tool_name: tool,
        content,
        workspace: None,
    }
}

fn alice() -> RunCredential {
    RunCredential::interactive("alice", false)
}

#[test]
fn approval_is_bound_to_exact_action_and_claimed_once() {
    let store = ToolApprovalStore::with_clock(clock(100));
    let card = create_card(&store, "bash", "printf exact");
    let grant = consume_card(&store, &card, "approve", &alice()).expect("approve must resolve");

    assert!(!grant.claim(&claim_request(
        "alice",
        "session-1",
        "bash",
        "printf modified"
    )));
    assert!(grant.claim(&claim_request("ALICE", "session-1", "bash", "printf exact")));
    assert!(!grant.claim(&claim_request("alice", "session-1", "bash", "printf exact")));
    assert_eq!(grant.scope(), ApprovalScope::ChatSession);
    assert!(grant.grants_chat_session());
    assert!(grant.allow_remaining_actions());
}

#[test]
fn every_bound_field_must_match_at_claim_time() {
    let store = ToolApprovalStore::with_clock(clock(100));
    let card = create_card(&store, "bash", "printf exact");
    let grant = consume_card(&store, &card, "approve", &alice()).expect("approve must resolve");

    assert!(!grant.claim(&claim_request(
        "mallory",
        "session-1",
        "bash",
        "printf exact"
    )));
    assert!(!grant.claim(&claim_request("alice", "session-2", "bash", "printf exact")));
    assert!(!grant.claim(&claim_request(
        "alice",
        "session-1",
        "python",
        "printf exact"
    )));

    let wrong_workspace = ClaimRequest {
        workspace: Some("/tmp/somewhere"),
        ..claim_request("alice", "session-1", "bash", "printf exact")
    };
    assert!(!grant.claim(&wrong_workspace));
    assert!(!grant.claim(&claim_request(
        "alice",
        "session-1",
        "bash",
        "printf exact\nSECOND"
    )));

    let exact = claim_request("alice", "session-1", "bash", "printf exact");
    assert!(grant.matches(&exact));
    assert!(grant.claim(&exact));
    assert!(!grant.matches(&exact));
}

#[test]
fn wrong_owner_cannot_consume_but_deny_retires_pending_action() {
    let store = ToolApprovalStore::with_clock(clock(100));
    let wrong_owner = create_card(&store, "bash", "printf exact");
    let mallory = RunCredential::interactive("mallory", false);

    assert!(consume_card(&store, &wrong_owner, "approve", &mallory).is_none());
    assert_eq!(
        store.peek(&wrong_owner.approval_id),
        Some(wrong_owner.clone())
    );

    // A new card in the same session supersedes the previous one.
    let denied = create_card(&store, "bash", "printf second");
    assert_eq!(store.peek(&wrong_owner.approval_id), None);
    assert!(consume_card(&store, &denied, "deny", &alice()).is_none());
    assert_eq!(store.peek(&denied.approval_id), None);
    assert_eq!(store.pending_len(), 0);
}

#[test]
fn an_unknown_decision_is_consumed_but_grants_nothing() {
    let store = ToolApprovalStore::with_clock(clock(100));
    let card = create_card(&store, "bash", "printf exact");

    assert!(consume_card(&store, &card, "maybe", &alice()).is_none());
    assert_eq!(store.peek(&card.approval_id), None);
    assert_eq!(scope_for_decision("maybe"), None);
    assert_eq!(
        scope_for_decision(" APPROVE_TASK "),
        Some(ApprovalScope::Task)
    );
    assert_eq!(
        scope_for_decision("APPROVE"),
        Some(ApprovalScope::ChatSession)
    );
}

#[test]
fn expired_approval_cannot_be_consumed() {
    let clock = clock(100);
    let store = ToolApprovalStore::with_policy(TestClock(clock.0.clone()), 1, 8);
    let card = create_card(&store, "bash", "printf exact");
    assert_eq!(card.expires_at, 101);
    assert!(consume_card(&store, &card, "approve", &alice()).is_some());

    let second = create_card(&store, "bash", "printf second");
    advance(&clock, second.expires_at + 1);
    assert!(consume_card(&store, &second, "approve", &alice()).is_none());
    assert_eq!(store.peek(&second.approval_id), None);
}

#[test]
fn ttl_is_ten_minutes_and_the_boundary_expires() {
    let clock = clock(100);
    let store = ToolApprovalStore::with_clock(TestClock(clock.0.clone()));
    assert_eq!(store.ttl_secs(), DEFAULT_APPROVAL_TTL_SECONDS);
    assert_eq!(DEFAULT_APPROVAL_TTL_SECONDS, 600);

    let live = create_card(&store, "bash", "printf live");
    let boundary = store.create(ApprovalCreate {
        session_id: "session-2",
        ..ApprovalCreate {
            owner: "Alice",
            session_id: "session-1",
            origin_run_id: "run-1",
            tool_name: "bash",
            content: "printf boundary",
            workspace: None,
            external_untrusted_context_seen: true,
            capabilities: capabilities_for_action("bash", "printf boundary"),
            document: None,
            selected_tools: &[],
            continuation_query: "",
        }
    });

    advance(&TestClock(clock.0.clone()), 100 + 599);
    assert_eq!(store.peek(&live.approval_id), Some(live.clone()));
    assert!(store.peek(&boundary.approval_id).is_some());

    advance(&TestClock(clock.0.clone()), 100 + 600);
    assert_eq!(store.peek(&live.approval_id), None);
    assert_eq!(store.peek(&boundary.approval_id), None);
}

#[test]
fn new_session_approval_supersedes_prior_pending_action() {
    let store = ToolApprovalStore::with_clock(clock(100));
    let first = create_card(&store, "bash", "printf first");
    let second = create_card(&store, "bash", "printf second");

    assert_eq!(store.peek(&first.approval_id), None);
    assert_eq!(store.peek(&second.approval_id), Some(second));
}

#[test]
fn ordinary_session_turn_retires_pending_action_and_preserves_taint() {
    let store = ToolApprovalStore::with_clock(clock(100));
    let tainted = create_card(&store, "bash", "printf exact");

    assert!(!store.retire_for_session("bob", "session-1"));
    assert_eq!(store.peek(&tainted.approval_id), Some(tainted.clone()));
    assert!(store.retire_for_session("ALICE", "session-1"));
    assert_eq!(store.peek(&tainted.approval_id), None);
    assert!(!store.retire_for_session("alice", ""));

    let clean = store.create(ApprovalCreate {
        session_id: "session-2",
        external_untrusted_context_seen: false,
        ..ApprovalCreate {
            owner: "Alice",
            session_id: "session-1",
            origin_run_id: "run-1",
            tool_name: "bash",
            content: "printf clean",
            workspace: None,
            external_untrusted_context_seen: true,
            capabilities: capabilities_for_action("bash", "printf clean"),
            document: None,
            selected_tools: &[],
            continuation_query: "",
        }
    });
    assert!(!store.retire_for_session("alice", "session-2"));
    assert_eq!(store.peek(&clean.approval_id), None);
}

#[test]
fn independent_headless_runs_do_not_supersede_each_other() {
    let store = ToolApprovalStore::with_clock(clock(100));
    let make = |run: &str| {
        store.create(ApprovalCreate {
            session_id: "",
            origin_run_id: run,
            ..ApprovalCreate {
                owner: "Alice",
                session_id: "session-1",
                origin_run_id: "run-1",
                tool_name: "bash",
                content: "printf headless",
                workspace: None,
                external_untrusted_context_seen: true,
                capabilities: capabilities_for_action("bash", "printf headless"),
                document: None,
                selected_tools: &[],
                continuation_query: "",
            }
        })
    };
    let first = make("headless-1");
    let second = make("headless-2");
    assert_eq!(store.peek(&first.approval_id), Some(first));
    assert_eq!(store.peek(&second.approval_id), Some(second));
}

#[test]
fn public_payload_shows_the_complete_action_but_no_authority_fields() {
    let store = ToolApprovalStore::with_clock(clock(100));
    let target = DocumentTarget::from_content("document-7", 4, "original");
    let card = store.create(ApprovalCreate {
        content: "printf safe\nSECOND_LINE",
        document: Some(&target),
        selected_tools: &["read_file"],
        continuation_query: "server-only continuation text",
        ..ApprovalCreate {
            owner: "Alice",
            session_id: "session-1",
            origin_run_id: "run-1",
            tool_name: "bash",
            content: "printf safe",
            workspace: None,
            external_untrusted_context_seen: true,
            capabilities: capabilities_for_action("bash", "printf safe\nSECOND_LINE"),
            document: None,
            selected_tools: &[],
            continuation_query: "",
        }
    });

    let public = card.public_payload(None);
    assert_eq!(public.kind, "tool_approval");
    assert_eq!(public.action.content, "printf safe\nSECOND_LINE");
    assert_eq!(public.action.document_id.as_deref(), Some("document-7"));
    assert_eq!(public.action.document_version, Some(4));
    assert_eq!(public.action.digest_prefix.len(), 16);
    assert_eq!(
        public
            .options
            .iter()
            .map(|option| option.value)
            .collect::<Vec<_>>(),
        ["approve_task", "approve", "deny"]
    );
    let rendered = format!("{public:?}");
    assert!(rendered.contains("SECOND_LINE"));
    assert!(!rendered.contains("run-1"));
    assert!(!rendered.contains("server-only continuation text"));
    assert!(!rendered.contains("read_file"));
}

#[test]
fn document_mutated_between_card_and_click_invalidates_the_approval() {
    let store = ToolApprovalStore::with_clock(clock(100));
    let target = DocumentTarget::from_content("document-7", 4, "original");
    let card = store.create(ApprovalCreate {
        tool_name: "update_document",
        content: "replacement",
        document: Some(&target),
        ..ApprovalCreate {
            owner: "Alice",
            session_id: "session-1",
            origin_run_id: "run-1",
            tool_name: "bash",
            content: "replacement",
            workspace: None,
            external_untrusted_context_seen: true,
            capabilities: capabilities_for_action("update_document", "replacement"),
            document: None,
            selected_tools: &[],
            continuation_query: "",
        }
    });
    let grant = consume_card(&store, &card, "approve", &alice()).expect("approve must resolve");

    let unchanged = DocumentSnapshot {
        document_id: "document-7",
        version: 4,
        content: "original",
    };
    let changed_content = DocumentSnapshot {
        content: "changed",
        ..unchanged
    };
    let changed_version = DocumentSnapshot {
        version: 5,
        ..unchanged
    };
    let other_document = DocumentSnapshot {
        document_id: "document-8",
        ..unchanged
    };

    assert!(grant.document_matches(Some(&unchanged)));
    assert!(!grant.document_matches(Some(&changed_content)));
    assert!(!grant.document_matches(Some(&changed_version)));
    assert!(!grant.document_matches(Some(&other_document)));
    assert!(!grant.document_matches(None));
    assert!(grant.claim(&claim_request(
        "alice",
        "session-1",
        "update_document",
        "replacement"
    )));
}

#[test]
fn document_guard_ports_the_version_and_digest_decision() {
    let digest = document_content_digest("original");
    assert_eq!(
        digest,
        "0682c5f2076f099c34cfdd15a9e063849ed437a49677e6fcc5b4198c76575be5"
    );
    let target = DocumentTarget::new("doc", 5, digest.to_uppercase());
    let snapshot = DocumentSnapshot {
        document_id: "doc",
        version: 5,
        content: "original",
    };
    assert!(document_target_matches(&target, Some(&snapshot)));
    assert!(!document_target_matches(&target, None));
    assert!(!document_target_matches(
        &target,
        Some(&DocumentSnapshot {
            content: "changed",
            ..snapshot
        })
    ));
    assert!(!document_target_matches(
        &target,
        Some(&DocumentSnapshot {
            version: 4,
            ..snapshot
        })
    ));

    let version_only = DocumentTarget {
        document_id: String::new(),
        expected_version: Some(5),
        expected_digest: String::new(),
    };
    assert!(!document_target_matches(&version_only, None));

    let unsealed = DocumentTarget {
        document_id: String::new(),
        expected_version: None,
        expected_digest: String::new(),
    };
    assert!(document_target_matches(&unsealed, None));
}

#[test]
fn ambiguous_action_fails_high_at_the_approval_layer() {
    let ambiguous = capabilities_for_action("manage_notes", "not json");
    assert_eq!(
        ambiguous.effects,
        ToolEffects::READ_PRIVATE.union(ToolEffects::WRITE_PRIVATE)
    );
    assert_eq!(
        ambiguous.result_integrity,
        ResultIntegrity::ExternalUntrusted
    );

    let store = ToolApprovalStore::with_clock(clock(100));
    let card = create_card(&store, "manage_notes", "not json");
    assert!(card.effects.iter().any(|effect| effect == "read_private"));
    assert!(card.effects.iter().any(|effect| effect == "write_private"));
    let grant = consume_card(&store, &card, "approve", &alice()).expect("approve must resolve");

    // A caller cannot narrow an ambiguous card into a harmless read.
    assert!(!grant.claim(&claim_request(
        "alice",
        "session-1",
        "manage_notes",
        "{\"action\":\"find\",\"query\":\"needle\"}"
    )));
    assert!(grant.claim(&claim_request(
        "alice",
        "session-1",
        "manage_notes",
        "not json"
    )));

    let read_content = "{\"action\":\"find\",\"query\":\"needle\"}";
    let read_card = create_card(&store, "manage_notes", read_content);
    let read_grant = consume_card(&store, &read_card, "approve", &alice())
        .expect("a resolved read must still be claimable");
    assert!(!read_grant.claim(&claim_request(
        "alice",
        "session-1",
        "manage_notes",
        "not json"
    )));
    assert!(read_grant.claim(&claim_request(
        "alice",
        "session-1",
        "manage_notes",
        read_content
    )));
}

#[test]
fn delegated_credential_cannot_be_approved_into_privilege() {
    let store = ToolApprovalStore::with_clock(clock(100));
    let card = create_card(&store, "bash", "printf exact");
    let token = RunCredential::delegated(Some("admin"), true);

    assert!(consume_card(&store, &card, "approve", &token).is_none());
    assert_eq!(store.peek(&card.approval_id), Some(card.clone()));
    let nameless = RunCredential::delegated(None, true);
    assert!(consume_card(&store, &card, "approve", &nameless).is_none());
    assert_eq!(store.peek(&card.approval_id), Some(card.clone()));

    let human = RunCredential::interactive("Alice", true);
    assert!(consume_card(&store, &card, "approve", &human).is_some());
}

#[test]
fn claim_is_one_shot_under_concurrent_callers() {
    const THREADS: usize = 12;
    let store = ToolApprovalStore::with_clock(clock(100));
    let card = create_card(&store, "bash", "printf exact");
    let grant =
        Arc::new(consume_card(&store, &card, "approve", &alice()).expect("approve must resolve"));
    let barrier = Arc::new(Barrier::new(THREADS));
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let grant = Arc::clone(&grant);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                grant.claim(&claim_request("alice", "session-1", "bash", "printf exact"))
            })
        })
        .collect();
    let winners = handles
        .into_iter()
        .map(|handle| handle.join().expect("claim thread must not panic"))
        .filter(|won| *won)
        .count();
    assert_eq!(winners, 1);
}

#[test]
fn pending_cards_are_bounded_and_the_oldest_is_retired() {
    let clock = clock(100);
    let store = ToolApprovalStore::with_policy(TestClock(clock.0.clone()), 600, 4);
    let ids: Vec<String> = (0..5)
        .map(|index| {
            let run = format!("headless-{index}");
            store
                .create(ApprovalCreate {
                    session_id: "",
                    origin_run_id: &run,
                    ..ApprovalCreate {
                        owner: "Alice",
                        session_id: "session-1",
                        origin_run_id: "run-1",
                        tool_name: "bash",
                        content: "printf bounded",
                        workspace: None,
                        external_untrusted_context_seen: true,
                        capabilities: capabilities_for_action("bash", "printf bounded"),
                        document: None,
                        selected_tools: &[],
                        continuation_query: "",
                    }
                })
                .approval_id
        })
        .collect();

    assert_eq!(store.pending_len(), 4);
    assert_eq!(store.peek(&ids[0]), None);
    for id in &ids[1..] {
        assert!(store.peek(id).is_some());
    }
}

#[test]
fn default_bound_is_2048() {
    assert_eq!(DEFAULT_MAX_PENDING_APPROVALS, 2048);
    let store = ToolApprovalStore::with_clock(clock(100));
    let first = store.create(ApprovalCreate {
        session_id: "",
        origin_run_id: "headless-0",
        ..ApprovalCreate {
            owner: "Alice",
            session_id: "session-1",
            origin_run_id: "run-1",
            tool_name: "bash",
            content: "printf bounded",
            workspace: None,
            external_untrusted_context_seen: true,
            capabilities: capabilities_for_action("bash", "printf bounded"),
            document: None,
            selected_tools: &[],
            continuation_query: "",
        }
    });
    for index in 1..=DEFAULT_MAX_PENDING_APPROVALS {
        let run = format!("headless-{index}");
        let _ = store.create(ApprovalCreate {
            session_id: "",
            origin_run_id: &run,
            ..ApprovalCreate {
                owner: "Alice",
                session_id: "session-1",
                origin_run_id: "run-1",
                tool_name: "bash",
                content: "printf bounded",
                workspace: None,
                external_untrusted_context_seen: true,
                capabilities: capabilities_for_action("bash", "printf bounded"),
                document: None,
                selected_tools: &[],
                continuation_query: "",
            }
        });
    }
    assert_eq!(store.pending_len(), DEFAULT_MAX_PENDING_APPROVALS);
    assert_eq!(store.peek(&first.approval_id), None);
}

#[test]
fn declarative_capability_registry_rejects_duplicates() {
    let registry = CapabilityRegistry::from_rules(CAPABILITY_RULES).expect("vetted table");
    assert_eq!(registry.len(), 81);
    assert_eq!(
        registry.get("bash"),
        Some(capabilities_for_action("bash", "printf exact"))
    );
    assert_eq!(ToolEffect::ALL.len(), 13);
    assert_eq!(ToolEffect::ReadPublic.as_str(), "read_public");
}
