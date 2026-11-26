//! Pure replay and domain-dispatch decisions for resumed agent turns.
//!
//! Ported from the approval replay in `src/agent_loop.py` (`exact_approval`,
//! `_approved_result_injected`, the `round = 0` tool events and the
//! `round_num == 1 and not _approved_result_injected` branch) and from the
//! per-domain implementation modules in `src/tools/*.py` (re-exported by
//! `src/tools/__init__.py`).
//!
//! Both decisions here are **pure**: no database, network, clock or model call.
//! The sealed replay is planned *before* the first model round and only when
//! the proposed action still matches the exact sealed digest. Domain dispatch
//! is a total function: an unrecognised tool resolves to [`DomainHandler::Unknown`]
//! rather than to any domain that could be treated as a permissive default.

use crate::approval::{ClaimRequest, ExactToolApproval};

/// One ordered decision phase of a resumed agent turn.
///
/// The variant order in a [`TurnPlan`] is the execution order: a sealed replay,
/// when present, always precedes every model round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnPhase {
    /// Replay the exact sealed action at round 0, before any model call.
    ReplaySealed {
        /// Always `0`: the real result is injected before round 1.
        round: u32,
        /// The exact tool name taken from the sealed card.
        tool: String,
        /// The exact arguments taken from the sealed card.
        content: String,
    },
    /// Ask the model for the numbered round.
    ModelRound {
        /// The model round, numbered from 1.
        round: u32,
    },
}

/// Why a plan did or did not include a sealed replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayOutcome {
    /// No sealed approval was supplied; nothing is replayed.
    NoSeal,
    /// The seal matched exactly; its action is replayed before round 1.
    Replayed,
    /// The seal was mutated, already claimed, or bound to a different action.
    Refused,
}

/// The ordered phases of a resumed turn plus the decision that produced them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnPlan {
    /// Ordered decisions. [`TurnPhase::ReplaySealed`], when present, is first.
    pub phases: Vec<TurnPhase>,
    /// The replay decision that determined `phases`.
    pub outcome: ReplayOutcome,
}

impl TurnPlan {
    /// The index of the first model round in [`Self::phases`].
    ///
    /// With a replay this is `1`; without one it is `0`. Returning `None` means
    /// the plan had no model rounds at all.
    #[must_use]
    pub fn first_model_round_index(&self) -> Option<usize> {
        self.phases
            .iter()
            .position(|phase| matches!(phase, TurnPhase::ModelRound { .. }))
    }

    /// The sealed replay phase, if the plan contains one.
    #[must_use]
    pub fn sealed_replay(&self) -> Option<&TurnPhase> {
        match (self.outcome, self.phases.first()) {
            (ReplayOutcome::Replayed, Some(phase)) => Some(phase),
            _ => None,
        }
    }
}

/// Build the ordered decision sequence for a resumed turn.
///
/// When `seal` is `Some` and `claim` still matches the exact sealed action,
/// [`TurnPhase::ReplaySealed`] is pushed **before** the first model round so
/// the model sees the real result. A mutated payload, a different proposed
/// call, or an already-claimed seal yields [`ReplayOutcome::Refused`] and no
/// replay phase; the run still proceeds to round 1.
///
/// `max_rounds` bounds how many model rounds are planned. The function never
/// reads a clock or touches external state: the one-shot claim is performed at
/// execution time, after this decision has been made.
#[must_use]
pub fn plan_turn(
    seal: Option<&ExactToolApproval>,
    claim: &ClaimRequest<'_>,
    max_rounds: u32,
) -> TurnPlan {
    let (outcome, replay) = match seal {
        None => (ReplayOutcome::NoSeal, None),
        Some(approval) if approval.matches(claim) => {
            let pending = approval.pending();
            (
                ReplayOutcome::Replayed,
                Some((pending.tool_name.clone(), pending.content.clone())),
            )
        }
        Some(_) => (ReplayOutcome::Refused, None),
    };

    let mut phases =
        Vec::with_capacity(max_rounds as usize + usize::from(outcome == ReplayOutcome::Replayed));
    if let Some((tool, content)) = replay {
        phases.push(TurnPhase::ReplaySealed {
            round: 0,
            tool,
            content,
        });
    }
    phases.extend((1..=max_rounds).map(|round| TurnPhase::ModelRound { round }));
    TurnPlan { phases, outcome }
}

/// The domain implementation module that owns a tool in `src/tools/*.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DomainHandler {
    /// No domain module claims this tool; never a permissive fallback.
    Unknown,
    /// `src/tools/system.py`.
    System,
    /// `src/tools/cookbook.py`.
    Cookbook,
    /// `src/tools/search.py`.
    Search,
    /// `src/tools/notes.py`.
    Notes,
    /// `src/tools/calendar.py`.
    Calendar,
    /// `src/tools/image.py`.
    Image,
    /// `src/tools/research.py`.
    Research,
    /// `src/tools/contacts.py`.
    Contacts,
    /// `src/tools/vault.py`.
    Vault,
}

impl DomainHandler {
    /// Stable identifier of the owning module, matching the Python file stem.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::System => "system",
            Self::Cookbook => "cookbook",
            Self::Search => "search",
            Self::Notes => "notes",
            Self::Calendar => "calendar",
            Self::Image => "image",
            Self::Research => "research",
            Self::Contacts => "contacts",
            Self::Vault => "vault",
        }
    }
}

/// Every `(tool name, owning domain)` pair, in `src/tools/__init__.py`
/// re-export order.
///
/// The table is the single source of truth for [`domain_for_tool`] and is
/// public so callers and tests can verify that dispatch is total over exactly
/// these names.
pub static DOMAIN_HANDLERS: &[(&str, DomainHandler)] = &[
    ("manage_skills", DomainHandler::System),
    ("manage_tasks", DomainHandler::System),
    ("api_call", DomainHandler::System),
    ("app_api", DomainHandler::System),
    ("download_model", DomainHandler::Cookbook),
    ("serve_model", DomainHandler::Cookbook),
    ("list_served_models", DomainHandler::Cookbook),
    ("stop_served_model", DomainHandler::Cookbook),
    ("tail_serve_output", DomainHandler::Cookbook),
    ("list_downloads", DomainHandler::Cookbook),
    ("cancel_download", DomainHandler::Cookbook),
    ("search_hf_models", DomainHandler::Cookbook),
    ("adopt_served_model", DomainHandler::Cookbook),
    ("list_cookbook_servers", DomainHandler::Cookbook),
    ("list_serve_presets", DomainHandler::Cookbook),
    ("serve_preset", DomainHandler::Cookbook),
    ("list_cached_models", DomainHandler::Cookbook),
    ("search_chats", DomainHandler::Search),
    ("manage_notes", DomainHandler::Notes),
    ("manage_calendar", DomainHandler::Calendar),
    ("edit_image", DomainHandler::Image),
    ("manage_research", DomainHandler::Research),
    ("trigger_research", DomainHandler::Research),
    ("resolve_contact", DomainHandler::Contacts),
    ("manage_contact", DomainHandler::Contacts),
    ("vault_search", DomainHandler::Vault),
    ("vault_get", DomainHandler::Vault),
    ("vault_unlock", DomainHandler::Vault),
];

/// Resolve a tool name to the domain module that implements it.
///
/// The function is total and deterministic: it scans [`DOMAIN_HANDLERS`] in a
/// fixed order and returns [`DomainHandler::Unknown`] for any name not present,
/// so an unrecognised tool can never fall through to a permissive domain.
#[must_use]
pub fn domain_for_tool(name: &str) -> DomainHandler {
    DOMAIN_HANDLERS
        .iter()
        .find_map(|(tool, handler)| (*tool == name).then_some(*handler))
        .unwrap_or(DomainHandler::Unknown)
}
