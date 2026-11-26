//! Mutation-verified tests for the pure replay/domain decisions and the two
//! Group A aggregate gates (T0717, T0619).
//!
//! Every assertion calls the real public API of the module it guards — no
//! copies of the decision logic — so weakening a constituent invariant fails
//! the corresponding gate here.

use std::{collections::BTreeSet, path::Path};

use odysseus_tools::{
    approval::{
        ApprovalCreate, ApprovalScope, CAPABILITY_RULES, CapabilityRegistry, ClaimRequest, Clock,
        ConsumeRequest, DocumentSnapshot, DocumentTarget, ExactToolApproval, PendingApproval,
        ToolApprovalStore, ToolEffect, decision as approval_decision, document_content_digest,
        document_target_matches, scope_for_decision,
    },
    path_guard::{
        Candidate, EntryKind, PathFacts, PathPolicy, PathVerdict, WorkspaceVerdict,
        classify_candidate, vet_workspace, within,
    },
    policy::{
        ToolName, email_tool_policy_names, is_public_blocked_tool, known_tool_names,
        plan_mode_disabled_tools,
    },
    replay::{
        DOMAIN_HANDLERS, DomainHandler, ReplayOutcome, TurnPhase, domain_for_tool, plan_turn,
    },
    security::{
        POST_EXTERNAL_BLOCKED_EFFECTS, ResultIntegrity, RunCredential, ToolEffects, ToolResultView,
        ToolRunSecurityContext, capabilities_for_action, capabilities_for_tool, should_arm_gate,
    },
    selection::{ALWAYS_AVAILABLE, DOMAIN_PACKS},
};

/// Deterministic clock: no wall clock and no sleeping in this suite.
#[derive(Debug)]
struct FixedClock(u64);

impl Clock for FixedClock {
    fn now_secs(&self) -> u64 {
        self.0
    }
}

fn seal_card(store: &ToolApprovalStore<FixedClock>, tool: &str, content: &str) -> PendingApproval {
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

#[expect(
    clippy::expect_used,
    reason = "test helper for the valid interactive approval asserted by every caller"
)]
fn make_grant(store: &ToolApprovalStore<FixedClock>, card: &PendingApproval) -> ExactToolApproval {
    let credential = RunCredential::interactive("alice", false);
    store
        .consume(ConsumeRequest {
            approval_id: &card.approval_id,
            decision: approval_decision::APPROVE,
            credential: &credential,
            session_id: &card.session_id,
            allow_continuation: true,
        })
        .expect("a valid interactive approval must resolve")
}

fn req<'a>(owner: &'a str, tool: &'a str, content: &'a str) -> ClaimRequest<'a> {
    ClaimRequest {
        owner,
        session_id: "session-1",
        tool_name: tool,
        content,
        workspace: None,
    }
}

// ---------------------------------------------------------------------------
// T0716 — sealed approval replay is a pure decision placed before round 1.
// ---------------------------------------------------------------------------

#[test]
fn sealed_replay_is_planned_before_the_first_model_round() {
    let store = ToolApprovalStore::with_clock(FixedClock(100));
    let card = seal_card(&store, "bash", "printf exact");
    let approval = make_grant(&store, &card);

    let plan = plan_turn(Some(&approval), &req("alice", "bash", "printf exact"), 3);

    assert_eq!(plan.outcome, ReplayOutcome::Replayed);
    assert_eq!(plan.phases.len(), 4);
    assert_eq!(
        plan.phases[0],
        TurnPhase::ReplaySealed {
            round: 0,
            tool: "bash".to_owned(),
            content: "printf exact".to_owned(),
        }
    );
    assert_eq!(plan.phases[1], TurnPhase::ModelRound { round: 1 });
    assert_eq!(plan.phases[2], TurnPhase::ModelRound { round: 2 });
    assert_eq!(plan.phases[3], TurnPhase::ModelRound { round: 3 });
    assert_eq!(plan.first_model_round_index(), Some(1));
    assert!(matches!(
        plan.sealed_replay(),
        Some(TurnPhase::ReplaySealed { .. })
    ));
}

#[test]
fn no_seal_starts_directly_at_round_one() {
    let plan = plan_turn(None, &req("alice", "bash", "printf exact"), 2);

    assert_eq!(plan.outcome, ReplayOutcome::NoSeal);
    assert_eq!(plan.phases.len(), 2);
    assert_eq!(plan.phases[0], TurnPhase::ModelRound { round: 1 });
    assert_eq!(plan.phases[1], TurnPhase::ModelRound { round: 2 });
    assert_eq!(plan.first_model_round_index(), Some(0));
    assert_eq!(plan.sealed_replay(), None);
}

#[test]
fn a_mutated_or_different_action_refuses_the_replay() {
    let store = ToolApprovalStore::with_clock(FixedClock(100));
    let card = seal_card(&store, "bash", "printf exact");
    let approval = make_grant(&store, &card);

    // A single changed byte in the payload must not replay a different call.
    let mutated = plan_turn(Some(&approval), &req("alice", "bash", "printf tampered"), 2);
    assert_eq!(mutated.outcome, ReplayOutcome::Refused);
    assert_eq!(mutated.first_model_round_index(), Some(0));
    assert_eq!(mutated.sealed_replay(), None);
    assert!(
        mutated
            .phases
            .iter()
            .all(|phase| matches!(phase, TurnPhase::ModelRound { .. })),
        "a refused seal must not leave a replay phase behind: {:?}",
        mutated.phases
    );

    // Tool, owner and workspace are all bound into the digest.
    for proposed in [
        req("alice", "python", "printf exact"),
        req("mallory", "bash", "printf exact"),
    ] {
        let plan = plan_turn(Some(&approval), &proposed, 1);
        assert_eq!(plan.outcome, ReplayOutcome::Refused, "{proposed:?}");
    }
    let wrong_workspace = ClaimRequest {
        owner: "alice",
        session_id: "session-1",
        tool_name: "bash",
        content: "printf exact",
        workspace: Some("/elsewhere"),
    };
    assert_eq!(
        plan_turn(Some(&approval), &wrong_workspace, 1).outcome,
        ReplayOutcome::Refused
    );

    // A one-shot grant stops replaying once claimed. `matches` must observe
    // the same lock state that `claim` sets.
    assert!(approval.claim(&req("alice", "bash", "printf exact")));
    assert_eq!(
        plan_turn(Some(&approval), &req("alice", "bash", "printf exact"), 1).outcome,
        ReplayOutcome::Refused
    );
}

// ---------------------------------------------------------------------------
// T0618 — total, deterministic tool-name → domain-handler dispatch.
// ---------------------------------------------------------------------------

#[test]
fn domain_dispatch_is_total_and_deterministic() {
    assert_eq!(DOMAIN_HANDLERS.len(), 28);

    for (tool, expected) in DOMAIN_HANDLERS {
        assert_eq!(domain_for_tool(tool), *expected, "{tool}");
        assert_eq!(domain_for_tool(tool), *expected, "{tool} not deterministic");
        assert_ne!(*expected, DomainHandler::Unknown, "{tool}");
    }

    let ids: BTreeSet<&str> = DOMAIN_HANDLERS
        .iter()
        .map(|(_, handler)| handler.as_str())
        .collect();
    assert_eq!(ids.len(), 9, "{ids:?}");
    assert!(!ids.contains("unknown"));

    for unknown in [
        "",
        "bash",
        "web_search",
        "send_email",
        "mcp__evil__tool",
        "manage_notes ",
        "MANAGE_NOTES",
    ] {
        assert_eq!(
            domain_for_tool(unknown),
            DomainHandler::Unknown,
            "{unknown}"
        );
    }
    assert_eq!(DomainHandler::Unknown.as_str(), "unknown");
}

// ---------------------------------------------------------------------------
// T0717 — Group A approval / policy / capability aggregate gate.
// ---------------------------------------------------------------------------

#[test]
fn group_a_approval_policy_capability_gate() {
    // T0702 — ambiguity fails high on every accepted malformed shape.
    let both = ToolEffects::READ_PRIVATE.union(ToolEffects::WRITE_PRIVATE);
    for arguments in ["not json", r#"{"action":"mystery"}"#] {
        let caps = capabilities_for_action("manage_notes", arguments);
        assert_eq!(caps.effects, both, "{arguments}");
        assert_eq!(caps.result_integrity, ResultIntegrity::ExternalUntrusted);
        assert!(caps.known);
    }
    assert_eq!(
        capabilities_for_action("manage_notes", r#"{"action":"list"}"#).effects,
        ToolEffects::READ_PRIVATE
    );

    // T0703 — an unclassified tool keeps the whole post-external blocked set.
    for tool in ["", "mcp__third_party__surprise", "not_a_tool"] {
        let caps = capabilities_for_tool(tool);
        assert!(!caps.known, "{tool}");
        assert_eq!(caps.result_integrity, ResultIntegrity::ExternalUntrusted);
        assert_eq!(caps.effects, POST_EXTERNAL_BLOCKED_EFFECTS);
    }

    // §7 — delegation is capped before any owner/admin lookup, and a chat-scope
    // grant cannot lift the denial.
    let token = RunCredential::delegated(Some("admin"), true);
    assert!(token.is_delegated());
    assert!(!token.is_admin());
    assert_eq!(token.owner(), Some("admin"));
    let mut token_run = ToolRunSecurityContext::new(token);
    token_run.observe_chat_scope_grant(true);
    assert!(!token_run.decision_for("bash", "id").is_allowed());

    // T0705 — external untrusted context blocks high-impact effects.
    let tainted =
        ToolRunSecurityContext::new(RunCredential::single_user()).with_external_context_seen();
    assert!(!tainted.decision_for("bash", "id").is_allowed());
    assert!(!tainted.decision_for("send_email", "{}").is_allowed());
    assert!(tainted.decision_for("ask_user", "question").is_allowed());

    // T0704 — failure status cannot make external content trusted; blocked and
    // approval placeholders must not arm the gate.
    let web = capabilities_for_action("web_search", "{}");
    assert!(should_arm_gate(&ToolResultView::failed("offline", 1), web));
    let blocked = ToolResultView {
        blocked: true,
        ..ToolResultView::failed("no", 1)
    };
    assert!(!should_arm_gate(&blocked, web));
    let awaiting = ToolResultView {
        approval_required: true,
        ..ToolResultView::failed("wait", 1)
    };
    assert!(!should_arm_gate(&awaiting, web));
    let system = capabilities_for_tool("update_plan");
    assert_eq!(system.result_integrity, ResultIntegrity::System);
    assert!(!should_arm_gate(
        &ToolResultView::failed("offline", 1),
        system
    ));

    // §7 / T0713 — both spellings of a built-in email tool must be denylisted.
    let bare = email_tool_policy_names("send_email");
    assert!(bare.contains("send_email"));
    assert!(bare.contains("mcp__email__send_email"));
    assert_eq!(bare, email_tool_policy_names("mcp__email__send_email"));
    assert!(is_public_blocked_tool(ToolName::Text("mcp__anything")));
    assert!(is_public_blocked_tool(ToolName::Invalid));

    // T0714 — plan mode is the denylist, disjoint from the readonly tools.
    assert_eq!(known_tool_names().len(), 81);
    let plan = plan_mode_disabled_tools();
    assert_eq!(plan.len(), 51);
    assert!(plan.contains("bash"));
    assert!(!plan.contains("read_file"));

    // §7 — an unknown decision grants no continuation scope.
    assert_eq!(scope_for_decision("garbage"), None);
    assert_eq!(
        scope_for_decision(approval_decision::APPROVE),
        Some(ApprovalScope::ChatSession)
    );

    // T0700 — the declarative capability table has no duplicate tool name.
    let registry = CapabilityRegistry::from_rules(CAPABILITY_RULES).expect("vetted table");
    assert_eq!(registry.len(), 81);
    assert_eq!(ToolEffect::ALL.len(), 13);

    // T0706/T0707/T0710 — exact one-shot claim, mutated claim refused, and a
    // document mutated after sealing invalidates the approval.
    let store = ToolApprovalStore::with_clock(FixedClock(100));
    let card = seal_card(&store, "bash", "printf exact");
    let grant = make_grant(&store, &card);
    assert!(!grant.claim(&req("mallory", "bash", "printf exact")));
    assert!(!grant.claim(&req("alice", "bash", "printf different")));
    assert!(grant.claim(&req("ALICE", "bash", "printf exact")));
    assert!(!grant.claim(&req("alice", "bash", "printf exact")));

    let target = DocumentTarget::from_content("doc-1", 2, "body v2");
    let live = DocumentSnapshot {
        document_id: "doc-1",
        version: 2,
        content: "body v2",
    };
    assert!(document_target_matches(&target, Some(&live)));
    let mutated = DocumentSnapshot {
        document_id: "doc-1",
        version: 2,
        content: "body v3",
    };
    assert!(!document_target_matches(&target, Some(&mutated)));
    assert!(!document_target_matches(&target, None));
    assert_eq!(
        document_content_digest("body v2"),
        document_content_digest("body v2")
    );
    assert_ne!(
        document_content_digest("body v2"),
        document_content_digest("body v3")
    );
}

// ---------------------------------------------------------------------------
// T0619 — Group A tool-confined aggregate gate.
// ---------------------------------------------------------------------------

#[test]
fn group_a_tool_confined_gate() {
    // T0615 — the always-available set is exactly these three tools.
    assert_eq!(
        ALWAYS_AVAILABLE,
        ["ask_user", "manage_memory", "update_plan"]
    );

    // T0617 — every domain pack is non-empty, declared, and unique across packs.
    assert_eq!(DOMAIN_PACKS.len(), 9);
    let known = known_tool_names();
    let mut packed = BTreeSet::new();
    for domain in DOMAIN_PACKS {
        let tools = domain.tools();
        assert!(!tools.is_empty(), "{domain:?}");
        for tool in tools {
            assert!(known.contains(tool), "{tool} in {domain:?} is undeclared");
            assert!(packed.insert(*tool), "duplicate pack tool {tool}");
        }
    }

    // T0618 — dispatch stays total for every declared domain tool and fails
    // closed for names outside the registry.
    for (tool, handler) in DOMAIN_HANDLERS {
        assert_eq!(domain_for_tool(tool), *handler, "{tool}");
    }
    assert_eq!(domain_for_tool("not_a_domain_tool"), DomainHandler::Unknown);

    // T0610/T0611 — path decisions are pure and fail closed at the boundary.
    let policy = PathPolicy {
        roots: &[],
        app_state_roots: &[],
        readable_roots: &[],
        home_dir: None,
    };
    assert_eq!(vet_workspace("", None, &policy), WorkspaceVerdict::Empty);
    assert_eq!(
        vet_workspace("../escape", None, &policy),
        WorkspaceVerdict::Traversal
    );
    assert_eq!(
        vet_workspace("/", None, &policy),
        WorkspaceVerdict::FilesystemRoot
    );
    assert!(
        !within(Path::new("/ab"), Path::new("/a")),
        "component-boundary containment must not match a sibling prefix"
    );
    assert!(within(Path::new("/a/b"), Path::new("/a")));

    // An uninspectable inode is treated as hard-linked: fail closed.
    assert!(
        PathFacts {
            kind: EntryKind::File,
            link_count: None,
        }
        .is_hardlinked_file()
    );
    assert!(
        !PathFacts {
            kind: EntryKind::Directory,
            link_count: Some(2),
        }
        .is_hardlinked_file()
    );
    assert_eq!(classify_candidate(None, &policy), PathVerdict::Unverifiable);
    assert_eq!(
        classify_candidate(
            Some(Candidate {
                canonical: Path::new("relative").to_path_buf(),
                facts: None,
            }),
            &policy,
        ),
        PathVerdict::Unverifiable
    );
}
