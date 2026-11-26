//! Sealed, one-shot tool approvals.
//!
//! Ported from `src/tool_approvals.py`, `src/tool_capabilities.py` (`ToolEffect`
//! and the declarative `_register` registry) and the approval assertions in
//! `tests/test_tool_approvals.py`, `tests/test_api_token_tool_authority.py` and
//! `tests/test_external_context_tool_gate.py`.
//!
//! The server seals the *exact* action it is asking about: a SHA-256 digest
//! over the canonical JSON of the 14-field binding payload. Browser-facing
//! fields are copies for display only; nothing read from a card is authority.
//! A consumed card can be claimed exactly once, and only when every bound
//! field still matches. Ownership is checked **before** the destructive pop,
//! and a delegated credential is refused **before** any owner comparison.
//!
//! All state is explicit: time comes from an injected [`Clock`], pending cards
//! live in a bounded `Mutex`-guarded map, and no task or process-global
//! singleton is involved (AGENTS.md §8).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, hash_map::RandomState},
    fmt::Write as _,
    hash::{BuildHasher, Hasher},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use crate::security::{
    ResultIntegrity, RunCredential, ToolCapabilities, ToolEffects, capabilities_for_action,
};

/// Default lifetime of a pending card, in seconds (Python's
/// `DEFAULT_APPROVAL_TTL_SECONDS`).
pub const DEFAULT_APPROVAL_TTL_SECONDS: u64 = 10 * 60;
/// Default bound on live pending cards (Python's
/// `DEFAULT_MAX_PENDING_APPROVALS`).
pub const DEFAULT_MAX_PENDING_APPROVALS: usize = 2048;

/// Server-owned wire values selecting an approval continuation scope.
pub mod decision {
    /// Approve and keep the gate open for the resumed task.
    pub const APPROVE_TASK: &str = "approve_task";
    /// Approve and keep the gate open for later turns of this chat.
    pub const APPROVE: &str = "approve";
    /// Refuse the action.
    pub const DENY: &str = "deny";
}

/// Time source for card creation, expiry and retirement.
///
/// Injected so tests can advance time without sleeping and without consulting
/// the wall clock (AGENTS.md §11).
pub trait Clock: Send + Sync + std::fmt::Debug {
    /// Whole seconds since the Unix epoch.
    fn now_secs(&self) -> u64;
}

/// Production clock, reading `SystemTime`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_secs(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs())
    }
}

/// The effect classes of `ToolEffect` in `src/tool_capabilities.py`.
///
/// The source enum has thirteen members. `ReadPublic` is deliberately mapped
/// to no gate effect: `ToolEffects` in `security.rs` models only effects the
/// post-external gate can block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ToolEffect {
    /// Reading public/non-sensitive data (`read_public`).
    ReadPublic,
    /// Reading server-stored private data (`read_private`).
    ReadPrivate,
    /// Reading workspace files (`read_workspace`).
    ReadWorkspace,
    /// Writing workspace files (`write_workspace`).
    WriteWorkspace,
    /// Writing server-stored private data (`write_private`).
    WritePrivate,
    /// Running arbitrary code (`execute_code`).
    ExecuteCode,
    /// A network read brokered by the server (`brokered_network_read`).
    BrokeredNetworkRead,
    /// Direct network egress (`network_egress`).
    NetworkEgress,
    /// An externally visible side effect (`external_side_effect`).
    ExternalSideEffect,
    /// A user-interface side effect (`ui_side_effect`).
    UiSideEffect,
    /// An administrative configuration change (`admin_change`).
    AdminChange,
    /// An irreversible or destructive action (`destructive`).
    Destructive,
    /// A prompt or plan update (`user_interaction`).
    UserInteraction,
}

impl ToolEffect {
    /// All effect classes, in Python's `sorted()` name order.
    pub const ALL: [Self; 13] = [
        Self::AdminChange,
        Self::BrokeredNetworkRead,
        Self::Destructive,
        Self::ExecuteCode,
        Self::ExternalSideEffect,
        Self::NetworkEgress,
        Self::ReadPrivate,
        Self::ReadPublic,
        Self::ReadWorkspace,
        Self::UiSideEffect,
        Self::UserInteraction,
        Self::WritePrivate,
        Self::WriteWorkspace,
    ];

    /// The Python enum value used in digests and denial reasons.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadPublic => "read_public",
            Self::ReadWorkspace => "read_workspace",
            Self::ReadPrivate => "read_private",
            Self::WriteWorkspace => "write_workspace",
            Self::WritePrivate => "write_private",
            Self::ExecuteCode => "execute_code",
            Self::BrokeredNetworkRead => "brokered_network_read",
            Self::NetworkEgress => "network_egress",
            Self::ExternalSideEffect => "external_side_effect",
            Self::UiSideEffect => "ui_side_effect",
            Self::AdminChange => "admin_change",
            Self::Destructive => "destructive",
            Self::UserInteraction => "user_interaction",
        }
    }

    /// The gate bit this class contributes, if the gate models it at all.
    #[must_use]
    pub const fn gate_effect(self) -> ToolEffects {
        match self {
            Self::ReadPublic => ToolEffects::NONE,
            Self::ReadWorkspace => ToolEffects::READ_WORKSPACE,
            Self::ReadPrivate => ToolEffects::READ_PRIVATE,
            Self::WriteWorkspace => ToolEffects::WRITE_WORKSPACE,
            Self::WritePrivate => ToolEffects::WRITE_PRIVATE,
            Self::ExecuteCode => ToolEffects::EXECUTE_CODE,
            Self::BrokeredNetworkRead => ToolEffects::BROKERED_NETWORK_READ,
            Self::NetworkEgress => ToolEffects::NETWORK_EGRESS,
            Self::ExternalSideEffect => ToolEffects::EXTERNAL_SIDE_EFFECT,
            Self::UiSideEffect => ToolEffects::UI_SIDE_EFFECT,
            Self::AdminChange => ToolEffects::ADMIN_CHANGE,
            Self::Destructive => ToolEffects::DESTRUCTIVE,
            Self::UserInteraction => ToolEffects::USER_INTERACTION,
        }
    }
}

/// One declarative `_register(...)` call from `src/tool_capabilities.py`.
#[derive(Debug, Clone, Copy)]
pub struct CapabilityRule {
    /// Every tool name classified by this rule.
    pub names: &'static [&'static str],
    /// The effects assigned to each of those names.
    pub effects: &'static [ToolEffect],
    /// Integrity of results returned by those tools.
    pub integrity: ResultIntegrity,
}

/// The complete declarative capability table, in Python source order.
pub static CAPABILITY_RULES: &[CapabilityRule] = &[
    CapabilityRule {
        names: &["ask_user", "update_plan"],
        effects: &[ToolEffect::UserInteraction],
        integrity: ResultIntegrity::System,
    },
    CapabilityRule {
        names: &[
            "list_cached_models",
            "list_cookbook_servers",
            "list_downloads",
            "list_models",
            "list_serve_presets",
            "list_served_models",
        ],
        effects: &[ToolEffect::ReadPrivate],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
    CapabilityRule {
        names: &["search_hf_models"],
        effects: &[ToolEffect::BrokeredNetworkRead],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
    CapabilityRule {
        names: &["get_workspace", "glob", "grep", "ls", "read_file"],
        effects: &[ToolEffect::ReadWorkspace],
        integrity: ResultIntegrity::WorkspaceUntrusted,
    },
    CapabilityRule {
        names: &["web_search"],
        effects: &[ToolEffect::BrokeredNetworkRead],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
    CapabilityRule {
        names: &["web_fetch"],
        effects: &[ToolEffect::BrokeredNetworkRead, ToolEffect::NetworkEgress],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
    CapabilityRule {
        names: &[
            "list_email_accounts",
            "list_emails",
            "read_email",
            "resolve_contact",
            "scan_email_unsubscribes",
            "search_chats",
            "search_emails",
            "list_sessions",
            "tail_serve_output",
            "vault_get",
            "vault_search",
        ],
        effects: &[ToolEffect::ReadPrivate],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
    CapabilityRule {
        names: &["bash", "manage_bg_jobs", "python"],
        effects: &[ToolEffect::ExecuteCode],
        integrity: ResultIntegrity::WorkspaceUntrusted,
    },
    CapabilityRule {
        names: &["apply_patch", "edit_file", "write_file"],
        effects: &[ToolEffect::WriteWorkspace],
        integrity: ResultIntegrity::WorkspaceUntrusted,
    },
    CapabilityRule {
        names: &[
            "create_document",
            "manage_calendar",
            "manage_contact",
            "manage_documents",
            "manage_memory",
            "manage_notes",
            "manage_research",
            "manage_session",
            "manage_skills",
            "manage_tasks",
            "suggest_document",
            "todowrite",
        ],
        effects: &[ToolEffect::WritePrivate],
        integrity: ResultIntegrity::System,
    },
    CapabilityRule {
        names: &[
            "ai_draft_email_reply",
            "create_session",
            "draft_email",
            "draft_email_reply",
        ],
        effects: &[ToolEffect::WritePrivate],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
    CapabilityRule {
        names: &["edit_document", "update_document"],
        effects: &[ToolEffect::WritePrivate],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
    CapabilityRule {
        names: &["pipeline"],
        effects: &[ToolEffect::NetworkEgress],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
    CapabilityRule {
        names: &["send_to_session"],
        effects: &[ToolEffect::NetworkEgress, ToolEffect::WritePrivate],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
    CapabilityRule {
        names: &["chat_with_model", "ask_teacher"],
        effects: &[ToolEffect::NetworkEgress],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
    CapabilityRule {
        names: &["download_attachment"],
        effects: &[ToolEffect::ReadPrivate, ToolEffect::WriteWorkspace],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
    CapabilityRule {
        names: &["edit_image", "generate_image", "trigger_research"],
        effects: &[ToolEffect::NetworkEgress, ToolEffect::WritePrivate],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
    CapabilityRule {
        names: &[
            "archive_email",
            "bulk_email",
            "mark_email_read",
            "reply_to_email",
            "send_email",
            "unsubscribe_email",
        ],
        effects: &[ToolEffect::ExternalSideEffect],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
    CapabilityRule {
        names: &["delete_email"],
        effects: &[ToolEffect::ExternalSideEffect, ToolEffect::Destructive],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
    CapabilityRule {
        names: &["ui_control"],
        effects: &[ToolEffect::UiSideEffect],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
    CapabilityRule {
        names: &[
            "adopt_served_model",
            "cancel_download",
            "download_model",
            "serve_model",
            "serve_preset",
            "stop_served_model",
            "vault_unlock",
        ],
        effects: &[ToolEffect::AdminChange],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
    CapabilityRule {
        names: &[
            "api_call",
            "app_api",
            "manage_endpoints",
            "manage_mcp",
            "manage_settings",
            "manage_tokens",
            "manage_webhooks",
        ],
        effects: &[ToolEffect::AdminChange],
        integrity: ResultIntegrity::ExternalUntrusted,
    },
];

/// A tool classified twice by a declarative registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateCapability {
    /// The tool name that appeared in more than one rule.
    pub name: String,
}

impl std::fmt::Display for DuplicateCapability {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Duplicate tool capability classification: {}",
            self.name
        )
    }
}

impl std::error::Error for DuplicateCapability {}

/// Index built from declarative rules, rejecting duplicate classifications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityRegistry {
    entries: HashMap<&'static str, ToolCapabilities>,
}

impl CapabilityRegistry {
    /// Build a registry from rules, failing on the first repeated tool name.
    ///
    /// This is the Rust equivalent of `_register`'s
    /// `RuntimeError("Duplicate tool capability classification: …")`; a
    /// silently overwritten rule would weaken the gate for that tool.
    ///
    /// # Errors
    ///
    /// Returns [`DuplicateCapability`] when a tool name occurs in more than
    /// one rule.
    pub fn from_rules(rules: &[CapabilityRule]) -> Result<Self, DuplicateCapability> {
        let mut entries = HashMap::with_capacity(rules.iter().map(|rule| rule.names.len()).sum());
        for rule in rules {
            let mut effects = ToolEffects::NONE;
            for effect in rule.effects {
                effects = effects.union(effect.gate_effect());
            }
            let capabilities = ToolCapabilities {
                effects,
                result_integrity: rule.integrity,
                known: true,
            };
            for &name in rule.names {
                if entries.insert(name, capabilities).is_some() {
                    return Err(DuplicateCapability {
                        name: name.to_owned(),
                    });
                }
            }
        }
        Ok(Self { entries })
    }

    /// Classification for a statically known tool.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<ToolCapabilities> {
        self.entries.get(name).copied()
    }

    /// Number of distinct classified tool names.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the registry classifies no tools.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// The vetted registry built from [`CAPABILITY_RULES`], built once.
///
/// A duplicate is an authoring error and is surfaced to the caller as an
/// error rather than panicking or silently keeping the first rule.
///
/// # Errors
///
/// Returns [`DuplicateCapability`] when [`CAPABILITY_RULES`] classifies a tool
/// twice.
pub fn declared_capabilities() -> Result<&'static CapabilityRegistry, DuplicateCapability> {
    static REGISTRY: OnceLock<Result<CapabilityRegistry, DuplicateCapability>> = OnceLock::new();
    REGISTRY
        .get_or_init(|| CapabilityRegistry::from_rules(CAPABILITY_RULES))
        .as_ref()
        .map_err(Clone::clone)
}

fn integrity_name(integrity: ResultIntegrity) -> &'static str {
    match integrity {
        ResultIntegrity::System => "system",
        ResultIntegrity::WorkspaceUntrusted => "workspace_untrusted",
        ResultIntegrity::ExternalUntrusted => "external_untrusted",
    }
}

/// Sorted Python effect names for a gate effect set.
fn effect_names(effects: ToolEffects) -> Vec<String> {
    ToolEffect::ALL
        .iter()
        .filter(|effect| effects.intersects(effect.gate_effect()))
        .map(|effect| effect.as_str().to_owned())
        .collect()
}

/// Python's `_normalized_owner`: `str(owner or "").strip().casefold()`.
fn normalize_owner(owner: &str) -> String {
    owner
        .trim()
        .to_lowercase()
        .replace('ß', "ss")
        .replace('ς', "σ")
}

/// Python's `_normalized_continuation_query`: strip then cap at 4000 chars.
fn normalize_continuation_query(value: &str) -> String {
    value.trim().chars().take(4000).collect()
}

/// Python's `_normalized_workspace`: expand `~` and make the path absolute.
///
/// `os.path.realpath` additionally resolves symlinks; that succeeds here when
/// the path exists, and otherwise a lexical absolute path is used so a card
/// and a later claim still normalise identically.
fn normalize_workspace(value: Option<&str>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let expanded = if trimmed == "~" || trimmed.starts_with("~/") {
        match std::env::var_os("HOME") {
            Some(home) => format!("{}{}", home.to_string_lossy(), &trimmed[1..]),
            None => trimmed.to_owned(),
        }
    } else {
        trimmed.to_owned()
    };
    let path = std::path::Path::new(&expanded);
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical.to_string_lossy().into_owned();
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut clean = std::path::PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other.as_os_str()),
        }
    }
    clean.to_string_lossy().into_owned()
}

/// Python's `_normalized_selected_tools`: dedupe, trim, bound and sort.
fn normalize_selected_tools(selected: &[&str], required_tool: &str) -> Vec<String> {
    const MAX_TOOLS: usize = 512;
    const MAX_NAME_CHARS: usize = 512;
    let mut names: BTreeSet<String> = selected
        .iter()
        .filter_map(|name| {
            let trimmed = name.trim();
            (!trimmed.is_empty() && trimmed.chars().count() <= MAX_NAME_CHARS)
                .then(|| trimmed.to_owned())
        })
        .collect();
    let required = required_tool.trim();
    if !required.is_empty() && required.chars().count() <= MAX_NAME_CHARS {
        names.insert(required.to_owned());
    }
    let mut ordered: Vec<String> = names.into_iter().collect();
    if ordered.len() > MAX_TOOLS {
        ordered.truncate(MAX_TOOLS);
        // The sealed tool must remain bound even when the list is truncated.
        if !required.is_empty() && !ordered.iter().any(|name| name == required) {
            if let Some(last) = ordered.last_mut() {
                required.clone_into(last);
            }
            ordered.sort();
        }
    }
    ordered
}

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// SHA-256 of one byte slice (FIPS 180-4).
///
/// Kept in `std` only: this crate declares no crypto dependency and
/// `Cargo.toml` is outside this port's file scope. The module's own tests pin
/// FIPS vectors and a Python oracle digest.
#[expect(
    clippy::many_single_char_names,
    reason = "the eight working variables use the a..h notation of FIPS 180-4"
)]
fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_length = u64::try_from(data.len())
        .unwrap_or(u64::MAX)
        .wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len().saturating_add(72));
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_length.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut schedule = [0_u32; 64];
        for (index, word) in block.as_chunks::<4>().0.iter().enumerate() {
            schedule[index] = u32::from_be_bytes(*word);
        }
        for index in 16..64 {
            let x = schedule[index - 15];
            let y = schedule[index - 2];
            let small_sigma_0 = x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3);
            let small_sigma_1 = y.rotate_right(17) ^ y.rotate_right(19) ^ (y >> 10);
            schedule[index] = schedule[index - 16]
                .wrapping_add(small_sigma_0)
                .wrapping_add(schedule[index - 7])
                .wrapping_add(small_sigma_1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) = (
            state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7],
        );
        for (index, word) in schedule.iter().enumerate() {
            let big_sigma_1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choose = (e & f) ^ ((!e) & g);
            let temp_1 = h
                .wrapping_add(big_sigma_1)
                .wrapping_add(choose)
                .wrapping_add(SHA256_K[index])
                .wrapping_add(*word);
            let big_sigma_0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp_2 = big_sigma_0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp_1);
            d = c;
            c = b;
            b = a;
            a = temp_1.wrapping_add(temp_2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }
    let mut digest = [0_u8; 32];
    for (index, word) in state.iter().enumerate() {
        let offset = index * 4;
        digest[offset..offset + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

/// Lowercase hex encoding.
fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(DIGITS[(byte >> 4) as usize]));
        out.push(char::from(DIGITS[(byte & 0x0f) as usize]));
    }
    out
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0_u8;
    for (&a, &b) in left.as_bytes().iter().zip(right.as_bytes()) {
        difference |= a ^ b;
    }
    difference == 0
}

/// Stable server-side fingerprint of a document body.
///
/// Python: `sha256(str(content or "").encode("utf-8")).hexdigest()`.
#[must_use]
pub fn document_content_digest(content: &str) -> String {
    to_hex(&sha256(content.as_bytes()))
}

/// Python `json.dumps(value, ensure_ascii=False)` string escaping.
fn push_json_string(out: &mut String, text: &str) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            other if (other as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", other as u32);
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

fn push_json_string_array(out: &mut String, values: &[String]) {
    out.push('[');
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        push_json_string(out, value);
    }
    out.push(']');
}

/// The 14 fields sealed into an approval's digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingPayload {
    owner: String,
    session_id: String,
    origin_run_id: String,
    tool_name: String,
    content: String,
    workspace: String,
    document_id: String,
    document_version: Option<i64>,
    document_digest: String,
    external_untrusted_context_seen: bool,
    selected_tools: Vec<String>,
    continuation_query: String,
    effects: Vec<String>,
    result_integrity: String,
}

/// Borrowed inputs for [`BindingPayload::new`], mirroring Python's
/// `_binding_payload` keyword arguments.
#[derive(Debug, Clone)]
pub struct BindingInput<'a> {
    /// Caller identity, case-normalised before sealing.
    pub owner: &'a str,
    /// Chat session id.
    pub session_id: &'a str,
    /// Run that proposed the action.
    pub origin_run_id: &'a str,
    /// Sealed tool name.
    pub tool_name: &'a str,
    /// Sealed tool arguments, compared byte for byte.
    pub content: &'a str,
    /// Workspace path, normalised before sealing.
    pub workspace: Option<&'a str>,
    /// Sealed editor document id.
    pub document_id: &'a str,
    /// Sealed editor document version.
    pub document_version: Option<i64>,
    /// Sealed editor document content fingerprint.
    pub document_digest: &'a str,
    /// Whether external untrusted context had already influenced the run.
    pub external_untrusted_context_seen: bool,
    /// Tools the resumed task may use; the sealed tool is always included.
    pub selected_tools: &'a [&'a str],
    /// Server-derived continuation text, bounded before sealing.
    pub continuation_query: &'a str,
    /// Sorted effect names, as computed from the sealed action.
    pub effects: Vec<String>,
    /// Python result-integrity value of the sealed action.
    pub result_integrity: &'a str,
}

impl BindingPayload {
    /// Normalise inputs into the exact payload the Python seals.
    #[must_use]
    pub fn new(input: BindingInput<'_>) -> Self {
        Self {
            owner: normalize_owner(input.owner),
            session_id: input.session_id.to_owned(),
            origin_run_id: input.origin_run_id.to_owned(),
            tool_name: input.tool_name.to_owned(),
            content: input.content.to_owned(),
            workspace: normalize_workspace(input.workspace),
            document_id: input.document_id.to_owned(),
            document_version: input.document_version,
            document_digest: input.document_digest.trim().to_lowercase(),
            external_untrusted_context_seen: input.external_untrusted_context_seen,
            selected_tools: normalize_selected_tools(input.selected_tools, input.tool_name),
            continuation_query: normalize_continuation_query(input.continuation_query),
            effects: input.effects,
            result_integrity: input.result_integrity.to_owned(),
        }
    }

    /// Canonical JSON: `sort_keys=True`, compact separators, `ensure_ascii=False`.
    #[must_use]
    pub fn canonical_json(&self) -> String {
        let mut out = String::with_capacity(256 + self.content.len());
        out.push_str("{\"content\":");
        push_json_string(&mut out, &self.content);
        out.push_str(",\"continuation_query\":");
        push_json_string(&mut out, &self.continuation_query);
        out.push_str(",\"document_digest\":");
        push_json_string(&mut out, &self.document_digest);
        out.push_str(",\"document_id\":");
        push_json_string(&mut out, &self.document_id);
        out.push_str(",\"document_version\":");
        match self.document_version {
            Some(version) => {
                let _ = write!(out, "{version}");
            }
            None => out.push_str("null"),
        }
        out.push_str(",\"effects\":");
        push_json_string_array(&mut out, &self.effects);
        out.push_str(",\"external_untrusted_context_seen\":");
        out.push_str(if self.external_untrusted_context_seen {
            "true"
        } else {
            "false"
        });
        out.push_str(",\"origin_run_id\":");
        push_json_string(&mut out, &self.origin_run_id);
        out.push_str(",\"owner\":");
        push_json_string(&mut out, &self.owner);
        out.push_str(",\"result_integrity\":");
        push_json_string(&mut out, &self.result_integrity);
        out.push_str(",\"selected_tools\":");
        push_json_string_array(&mut out, &self.selected_tools);
        out.push_str(",\"session_id\":");
        push_json_string(&mut out, &self.session_id);
        out.push_str(",\"tool_name\":");
        push_json_string(&mut out, &self.tool_name);
        out.push_str(",\"workspace\":");
        push_json_string(&mut out, &self.workspace);
        out.push('}');
        out
    }

    /// Lowercase hex SHA-256 of [`Self::canonical_json`].
    #[must_use]
    pub fn digest(&self) -> String {
        to_hex(&sha256(self.canonical_json().as_bytes()))
    }
}

/// A server-sealed editor document target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentTarget {
    /// The document id the card may edit.
    pub document_id: String,
    /// Expected `version_count`, when sealed.
    pub expected_version: Option<i64>,
    /// Expected content fingerprint, empty when unsealed.
    pub expected_digest: String,
}

impl DocumentTarget {
    /// Seal both version and content fingerprint.
    #[must_use]
    pub fn new(
        document_id: impl Into<String>,
        version: i64,
        content_digest: impl Into<String>,
    ) -> Self {
        Self {
            document_id: document_id.into(),
            expected_version: Some(version),
            expected_digest: content_digest.into().trim().to_lowercase(),
        }
    }

    /// Compute the fingerprint from the document body seen when sealing.
    #[must_use]
    pub fn from_content(document_id: impl Into<String>, version: i64, content: &str) -> Self {
        Self::new(document_id, version, document_content_digest(content))
    }
}

/// The live document observed at click time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentSnapshot<'a> {
    /// The document's id.
    pub document_id: &'a str,
    /// The document's current `version_count`.
    pub version: i64,
    /// The document's current body.
    pub content: &'a str,
}

/// Whether a live document still matches a sealed target.
///
/// Ported from `_approved_document_version_error`: a missing document or any
/// mismatched seal refuses the edit. The id check is defence in depth on top
/// of the version and content checks.
#[must_use]
pub fn document_target_matches(
    target: &DocumentTarget,
    observed: Option<&DocumentSnapshot<'_>>,
) -> bool {
    if target.expected_version.is_none() && target.expected_digest.is_empty() {
        return true;
    }
    let Some(observed) = observed else {
        return false;
    };
    if !target.document_id.is_empty() && target.document_id != observed.document_id {
        return false;
    }
    let version_ok = target
        .expected_version
        .is_none_or(|expected| expected == observed.version);
    let digest_ok = target.expected_digest.is_empty()
        || constant_time_eq(
            &target.expected_digest,
            &document_content_digest(observed.content),
        );
    version_ok && digest_ok
}

/// A pending card as returned by `ToolApprovalStore::create` and `peek`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingApproval {
    /// Opaque server-minted id; displayable but never authority by itself.
    pub approval_id: String,
    /// Normalised owner of the card.
    pub owner: String,
    /// Chat session the card is bound to.
    pub session_id: String,
    /// Run that proposed the sealed action.
    pub origin_run_id: String,
    /// Sealed tool name.
    pub tool_name: String,
    /// Complete sealed arguments, including any later lines.
    pub content: String,
    /// Normalised workspace path.
    pub workspace: String,
    /// Sealed document id.
    pub document_id: String,
    /// Sealed document version.
    pub document_version: Option<i64>,
    /// Sealed document content fingerprint.
    pub document_digest: String,
    /// Whether external untrusted context was present when sealing.
    pub external_untrusted_context_seen: bool,
    /// Sorted sealed effect names.
    pub effects: Vec<String>,
    /// Sealed result-integrity value.
    pub result_integrity: String,
    /// Hex digest over the 14-field binding payload.
    pub digest: String,
    /// Creation time from the injected clock.
    pub created_at: u64,
    /// First instant at which the card is expired.
    pub expires_at: u64,
    /// Resumable tools bound into the digest; never exposed in the card.
    pub selected_tools: Vec<String>,
    /// Continuation text bound into the digest; never exposed in the card.
    pub continuation_query: String,
}

impl PendingApproval {
    /// The 14-field payload this card sealed.
    #[must_use]
    pub fn binding_payload(&self) -> BindingPayload {
        BindingPayload::new(BindingInput {
            owner: &self.owner,
            session_id: &self.session_id,
            origin_run_id: &self.origin_run_id,
            tool_name: &self.tool_name,
            content: &self.content,
            workspace: Some(&self.workspace),
            document_id: &self.document_id,
            document_version: self.document_version,
            document_digest: &self.document_digest,
            external_untrusted_context_seen: self.external_untrusted_context_seen,
            selected_tools: &self
                .selected_tools
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            continuation_query: &self.continuation_query,
            effects: self.effects.clone(),
            result_integrity: &self.result_integrity,
        })
    }

    /// The sealed document target, when the card carries one.
    #[must_use]
    pub fn document_target(&self) -> DocumentTarget {
        DocumentTarget {
            document_id: self.document_id.clone(),
            expected_version: self.document_version,
            expected_digest: self.document_digest.clone(),
        }
    }

    /// Display-only projection of the card for the browser.
    ///
    /// Authority fields (`origin_run_id`, `selected_tools`,
    /// `continuation_query`, full digest and provenance) are deliberately
    /// absent: a client can edit this copy without changing a decision.
    #[must_use]
    pub fn public_payload(&self, reason: Option<&str>) -> PublicApprovalCard {
        const DEFAULT_REASON: &str = "Untrusted context influenced this run, so continuing with otherwise-gated actions needs your explicit approval.";
        PublicApprovalCard {
            kind: "tool_approval",
            approval_id: self.approval_id.clone(),
            session_id: self.session_id.clone(),
            question: "Allow this task to continue?",
            description: reason.unwrap_or(DEFAULT_REASON).to_owned(),
            options: [
                ApprovalOption {
                    label: "Allow for this task",
                    value: decision::APPROVE_TASK,
                    description: "Execute the sealed action and allow every otherwise-gated action needed to finish this request. Current tool, account, workspace, and sandbox restrictions still apply.",
                },
                ApprovalOption {
                    label: "Allow for this chat session",
                    value: decision::APPROVE,
                    description: "Execute the sealed action and stop asking at this gate for later requests in this chat. Current tool, account, workspace, and sandbox restrictions still apply.",
                },
                ApprovalOption {
                    label: "Deny",
                    value: decision::DENY,
                    description: "Do not execute the proposed action.",
                },
            ],
            action: PublicAction {
                tool: self.tool_name.clone(),
                content: self.content.clone(),
                digest_prefix: self.digest.chars().take(16).collect(),
                effects: self.effects.clone(),
                workspace: (!self.workspace.is_empty()).then(|| self.workspace.clone()),
                document_id: (!self.document_id.is_empty()).then(|| self.document_id.clone()),
                document_version: self.document_version,
            },
        }
    }
}

/// One option shown on an approval card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalOption {
    /// Human-readable button label.
    pub label: &'static str,
    /// Wire value submitted when the option is chosen.
    pub value: &'static str,
    /// Human-readable explanation of the option's reach.
    pub description: &'static str,
}

/// The sealed action as shown to the approver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicAction {
    /// Tool that will run.
    pub tool: String,
    /// Complete sealed arguments.
    pub content: String,
    /// First 16 hex characters of the digest.
    pub digest_prefix: String,
    /// Effect names of the sealed action.
    pub effects: Vec<String>,
    /// Workspace, when one was bound.
    pub workspace: Option<String>,
    /// Editor document, when one was bound.
    pub document_id: Option<String>,
    /// Editor document version, when one was bound.
    pub document_version: Option<i64>,
}

/// Browser-facing copy of a pending card; display data only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicApprovalCard {
    /// Always `tool_approval`.
    pub kind: &'static str,
    /// Opaque approval id echoed back by the browser.
    pub approval_id: String,
    /// Chat id the card belongs to.
    pub session_id: String,
    /// Prompt heading.
    pub question: &'static str,
    /// Explanation of why approval is needed.
    pub description: String,
    /// The three choices, in display order.
    pub options: [ApprovalOption; 3],
    /// The complete sealed action.
    pub action: PublicAction,
}

/// Continuation scope carried by a consumed grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalScope {
    /// One sealed action; the gate re-arms immediately afterwards.
    SingleAction,
    /// All otherwise-gated actions of the resumed task.
    Task,
    /// All later turns of this chat session.
    ChatSession,
}

impl ApprovalScope {
    /// The Python wire value for this scope.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SingleAction => "single_action",
            Self::Task => "task",
            Self::ChatSession => "chat_session",
        }
    }
}

/// Resolve a submitted decision to a scope; unknown values grant nothing.
#[must_use]
pub fn scope_for_decision(decision: &str) -> Option<ApprovalScope> {
    match decision.trim().to_lowercase().as_str() {
        decision::APPROVE_TASK => Some(ApprovalScope::Task),
        decision::APPROVE => Some(ApprovalScope::ChatSession),
        _ => None,
    }
}

/// Inputs to `ToolApprovalStore::create`.
#[derive(Debug, Clone, Copy)]
pub struct ApprovalCreate<'a> {
    /// Human owner; normalised before sealing.
    pub owner: &'a str,
    /// Chat session id.
    pub session_id: &'a str,
    /// Run that proposed the action.
    pub origin_run_id: &'a str,
    /// Sealed tool name.
    pub tool_name: &'a str,
    /// Complete sealed arguments.
    pub content: &'a str,
    /// Workspace path, when one is bound.
    pub workspace: Option<&'a str>,
    /// Whether external untrusted context was already present.
    pub external_untrusted_context_seen: bool,
    /// Capabilities of the sealed action, from the fail-high classifier.
    pub capabilities: ToolCapabilities,
    /// Editor document target, when the action seals one.
    pub document: Option<&'a DocumentTarget>,
    /// Additional tools the resumed task may use.
    pub selected_tools: &'a [&'a str],
    /// Server-derived continuation text.
    pub continuation_query: &'a str,
}

/// Inputs to `ExactToolApproval::matches` and `claim`.
#[derive(Debug, Clone, Copy)]
pub struct ClaimRequest<'a> {
    /// Effective human owner, normalised before comparison.
    pub owner: &'a str,
    /// Chat session id.
    pub session_id: &'a str,
    /// Tool about to run.
    pub tool_name: &'a str,
    /// Arguments about to be handed to the tool.
    pub content: &'a str,
    /// Workspace the tool would use.
    pub workspace: Option<&'a str>,
}

/// A consumed grant: one sealed action plus its continuation scope.
#[derive(Debug)]
pub struct ExactToolApproval {
    pending: PendingApproval,
    scope: ApprovalScope,
    allow_remaining_actions: bool,
    claimed: Mutex<bool>,
}

impl ExactToolApproval {
    /// The card this grant came from.
    #[must_use]
    pub fn pending(&self) -> &PendingApproval {
        &self.pending
    }

    /// Continuation scope selected by the click.
    #[must_use]
    pub const fn scope(&self) -> ApprovalScope {
        self.scope
    }

    /// Whether the grant may relax the gate for later actions.
    #[must_use]
    pub const fn allow_remaining_actions(&self) -> bool {
        self.allow_remaining_actions
    }

    /// Whether this grant is a signed-off chat-session grant.
    #[must_use]
    pub const fn grants_chat_session(&self) -> bool {
        matches!(self.scope, ApprovalScope::ChatSession)
    }

    /// Whether the live document still matches the sealed target.
    #[must_use]
    pub fn document_matches(&self, observed: Option<&DocumentSnapshot<'_>>) -> bool {
        document_target_matches(&self.pending.document_target(), observed)
    }

    /// Whether the exact action is still available to claim.
    #[must_use]
    pub fn matches(&self, request: &ClaimRequest<'_>) -> bool {
        // Hold the same lock as `claim` so a concurrent winner is observed
        // atomically, matching Python's `with self._lock` in `matches`.
        let Ok(claimed) = self.claimed.lock() else {
            return false;
        };
        !*claimed && self.matches_unlocked(request)
    }

    /// Atomically test and consume the one claim this grant allows.
    #[must_use]
    pub fn claim(&self, request: &ClaimRequest<'_>) -> bool {
        let Ok(mut claimed) = self.claimed.lock() else {
            return false;
        };
        if *claimed || !self.matches_unlocked(request) {
            return false;
        }
        *claimed = true;
        true
    }

    /// Caller must hold the claim lock; see Python `_matches_unlocked`.
    fn matches_unlocked(&self, request: &ClaimRequest<'_>) -> bool {
        let capabilities = capabilities_for_action(request.tool_name, request.content);
        let effects = effect_names(capabilities.effects);
        if effects != self.pending.effects
            || integrity_name(capabilities.result_integrity) != self.pending.result_integrity
        {
            return false;
        }
        let expected = self.pending.binding_payload_with(request);
        constant_time_eq(&expected.digest(), &self.pending.digest)
    }
}

impl PendingApproval {
    /// Rebuild the binding payload with a proposed action substituted in.
    fn binding_payload_with(&self, request: &ClaimRequest<'_>) -> BindingPayload {
        BindingPayload::new(BindingInput {
            owner: request.owner,
            session_id: request.session_id,
            origin_run_id: &self.origin_run_id,
            tool_name: request.tool_name,
            content: request.content,
            workspace: request.workspace,
            document_id: &self.document_id,
            document_version: self.document_version,
            document_digest: &self.document_digest,
            external_untrusted_context_seen: self.external_untrusted_context_seen,
            selected_tools: &self
                .selected_tools
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            continuation_query: &self.continuation_query,
            effects: self.effects.clone(),
            result_integrity: &self.result_integrity,
        })
    }
}

/// Inputs to `ToolApprovalStore::consume`.
#[derive(Debug, Clone, Copy)]
pub struct ConsumeRequest<'a> {
    /// Opaque card id submitted by the browser.
    pub approval_id: &'a str,
    /// Submitted decision (`approve_task`, `approve`, `deny`, …).
    pub decision: &'a str,
    /// Caller's credential. Delegated credentials are refused first.
    pub credential: &'a RunCredential,
    /// Chat session submitting the decision.
    pub session_id: &'a str,
    /// Whether the caller owns a conversation the scope can apply to.
    pub allow_continuation: bool,
}

/// Bounded, thread-safe registry of pending exact-action approvals.
///
/// Cards expire under an injected clock. A wrong owner cannot even pop a
/// card: ownership is verified before `BTreeMap::remove`.
#[derive(Debug)]
pub struct ToolApprovalStore<C: Clock = SystemClock> {
    clock: C,
    ttl_secs: u64,
    max_pending: usize,
    pending: Mutex<BTreeMap<String, PendingApproval>>,
    ids: ApprovalIds,
}

impl Default for ToolApprovalStore<SystemClock> {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolApprovalStore<SystemClock> {
    /// A store with the system clock and Python's default TTL and bound.
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock(SystemClock)
    }
}

impl<C: Clock> ToolApprovalStore<C> {
    /// A store using the given clock with Python's default policy.
    #[must_use]
    pub fn with_clock(clock: C) -> Self {
        Self::with_policy(
            clock,
            DEFAULT_APPROVAL_TTL_SECONDS,
            DEFAULT_MAX_PENDING_APPROVALS,
        )
    }

    /// A store with explicit policy; TTL and bound are each at least one.
    #[must_use]
    pub fn with_policy(clock: C, ttl_secs: u64, max_pending: usize) -> Self {
        Self {
            clock,
            ttl_secs: ttl_secs.max(1),
            max_pending: max_pending.max(1),
            pending: Mutex::new(BTreeMap::new()),
            ids: ApprovalIds::new(),
        }
    }

    /// The configured card lifetime in seconds.
    #[must_use]
    pub const fn ttl_secs(&self) -> u64 {
        self.ttl_secs
    }

    /// The configured maximum number of live cards.
    #[must_use]
    pub const fn max_pending(&self) -> usize {
        self.max_pending
    }

    /// Seal, store and return a new pending card.
    #[must_use]
    pub fn create(&self, input: ApprovalCreate<'_>) -> PendingApproval {
        let now = self.clock.now_secs();
        let payload = BindingPayload::new(BindingInput {
            owner: input.owner,
            session_id: input.session_id,
            origin_run_id: input.origin_run_id,
            tool_name: input.tool_name,
            content: input.content,
            workspace: input.workspace,
            document_id: input
                .document
                .map_or("", |document| document.document_id.as_str()),
            document_version: input
                .document
                .and_then(|document| document.expected_version),
            document_digest: input
                .document
                .map_or("", |document| document.expected_digest.as_str()),
            external_untrusted_context_seen: input.external_untrusted_context_seen,
            selected_tools: input.selected_tools,
            continuation_query: input.continuation_query,
            effects: effect_names(input.capabilities.effects),
            result_integrity: integrity_name(input.capabilities.result_integrity),
        });
        let pending = PendingApproval {
            approval_id: self.ids.next(now),
            owner: payload.owner.clone(),
            session_id: payload.session_id.clone(),
            origin_run_id: payload.origin_run_id.clone(),
            tool_name: payload.tool_name.clone(),
            content: payload.content.clone(),
            workspace: payload.workspace.clone(),
            document_id: payload.document_id.clone(),
            document_version: payload.document_version,
            document_digest: payload.document_digest.clone(),
            external_untrusted_context_seen: payload.external_untrusted_context_seen,
            effects: payload.effects.clone(),
            result_integrity: payload.result_integrity.clone(),
            digest: payload.digest(),
            created_at: now,
            expires_at: now.saturating_add(self.ttl_secs),
            selected_tools: payload.selected_tools.clone(),
            continuation_query: payload.continuation_query.clone(),
        };
        if let Ok(mut store) = self.pending.lock() {
            purge_expired(&mut store, now);
            let superseded: Vec<String> = store
                .iter()
                .filter(|(_, existing)| {
                    existing.owner == pending.owner
                        && existing.session_id == pending.session_id
                        && (!pending.session_id.is_empty()
                            || existing.origin_run_id == pending.origin_run_id)
                })
                .map(|(id, _)| id.clone())
                .collect();
            for id in superseded {
                store.remove(&id);
            }
            while store.len() >= self.max_pending {
                let oldest = store
                    .iter()
                    .min_by(|(id_a, a), (id_b, b)| {
                        a.created_at.cmp(&b.created_at).then_with(|| id_a.cmp(id_b))
                    })
                    .map(|(id, _)| id.clone());
                let Some(oldest) = oldest else {
                    break;
                };
                store.remove(&oldest);
            }
            store.insert(pending.approval_id.clone(), pending.clone());
        }
        pending
    }

    /// Consume a card into a grant, or retire it for a `deny`.
    ///
    /// Delegation is refused before owner lookup, and ownership is checked
    /// before the destructive pop, so a guessed id cannot invalidate a card
    /// owned by someone else.
    #[must_use]
    pub fn consume(&self, request: ConsumeRequest<'_>) -> Option<ExactToolApproval> {
        if request.credential.is_delegated() {
            return None;
        }
        let owner = normalize_owner(request.credential.owner()?);
        let session_id = request.session_id.to_owned();
        let now = self.clock.now_secs();
        let pending = {
            let Ok(mut store) = self.pending.lock() else {
                return None;
            };
            purge_expired(&mut store, now);
            let key = request.approval_id.trim();
            let pending = store.get(key)?;
            if pending.owner != owner || pending.session_id != session_id {
                return None;
            }
            store.remove(key)?
        };
        let scope = scope_for_decision(request.decision)?;
        let (scope, allow_remaining_actions) = if request.allow_continuation {
            (scope, true)
        } else {
            (ApprovalScope::SingleAction, false)
        };
        Some(ExactToolApproval {
            pending,
            scope,
            allow_remaining_actions,
            claimed: Mutex::new(false),
        })
    }

    /// A live card by id, if one is still pending.
    #[must_use]
    pub fn peek(&self, approval_id: &str) -> Option<PendingApproval> {
        let Ok(mut store) = self.pending.lock() else {
            return None;
        };
        purge_expired(&mut store, self.clock.now_secs());
        store.get(approval_id.trim()).cloned()
    }

    /// Drop all cards for one owner and session.
    ///
    /// Returns whether any retired card carried external provenance, so the
    /// caller can keep the security state tainted after an ordinary user turn.
    #[must_use]
    pub fn retire_for_session(&self, owner: &str, session_id: &str) -> bool {
        if session_id.is_empty() {
            return false;
        }
        let owner = normalize_owner(owner);
        let Ok(mut store) = self.pending.lock() else {
            return false;
        };
        purge_expired(&mut store, self.clock.now_secs());
        let retired: Vec<String> = store
            .iter()
            .filter(|(_, pending)| pending.owner == owner && pending.session_id == session_id)
            .map(|(id, _)| id.clone())
            .collect();
        let carried_taint = retired.iter().any(|id| {
            store
                .get(id)
                .is_some_and(|pending| pending.external_untrusted_context_seen)
        });
        for id in retired {
            store.remove(&id);
        }
        carried_taint
    }

    /// Number of live cards, after expiring stale ones.
    #[must_use]
    pub fn pending_len(&self) -> usize {
        let Ok(mut store) = self.pending.lock() else {
            return 0;
        };
        purge_expired(&mut store, self.clock.now_secs());
        store.len()
    }
}

fn purge_expired(store: &mut BTreeMap<String, PendingApproval>, now: u64) {
    let expired: Vec<String> = store
        .iter()
        .filter(|(_, pending)| pending.expires_at <= now)
        .map(|(id, _)| id.clone())
        .collect();
    for id in expired {
        store.remove(&id);
    }
}

/// Server-minted opaque card ids.
///
/// The OS-seeded `RandomState` supplies the randomness available without a
/// new dependency; the counter keeps ids unique within a store. An id alone
/// is never authority: consumption always checks owner and session first.
#[derive(Debug)]
struct ApprovalIds {
    seed: [u64; 2],
    counter: AtomicU64,
}

impl ApprovalIds {
    fn new() -> Self {
        let state = RandomState::new();
        Self {
            seed: [state.build_hasher().finish(), state.build_hasher().finish()],
            counter: AtomicU64::new(0),
        }
    }

    fn next(&self, now: u64) -> String {
        let counter = self.counter.fetch_add(1, Ordering::Relaxed);
        let mut material = Vec::with_capacity(32);
        material.extend_from_slice(&self.seed[0].to_be_bytes());
        material.extend_from_slice(&self.seed[1].to_be_bytes());
        material.extend_from_slice(&counter.to_be_bytes());
        material.extend_from_slice(&now.to_be_bytes());
        to_hex(&material)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_fips_vectors() {
        let vector =
            |data: &str, expected: &str| assert_eq!(to_hex(&sha256(data.as_bytes())), expected);
        vector(
            "",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        );
        vector(
            "abc",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        );
        vector(
            "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
        );
    }

    #[test]
    fn canonical_digest_matches_python_oracle() {
        let payload = BindingPayload::new(BindingInput {
            owner: " Alice ",
            session_id: "session-1",
            origin_run_id: "run-1",
            tool_name: "bash",
            content: "printf exact",
            workspace: None,
            document_id: "",
            document_version: None,
            document_digest: "",
            external_untrusted_context_seen: true,
            selected_tools: &[],
            continuation_query: "",
            effects: effect_names(ToolEffects::EXECUTE_CODE),
            result_integrity: "workspace_untrusted",
        });
        assert_eq!(
            payload.canonical_json(),
            "{\"content\":\"printf exact\",\"continuation_query\":\"\",\"document_digest\":\"\",\"document_id\":\"\",\"document_version\":null,\"effects\":[\"execute_code\"],\"external_untrusted_context_seen\":true,\"origin_run_id\":\"run-1\",\"owner\":\"alice\",\"result_integrity\":\"workspace_untrusted\",\"selected_tools\":[\"bash\"],\"session_id\":\"session-1\",\"tool_name\":\"bash\",\"workspace\":\"\"}"
        );
        assert_eq!(
            payload.digest(),
            "21e80c3377c6eaaeafb63b0dd80ff3be074bcca723557efa6958b7d3be5f1b7d"
        );
    }

    #[test]
    fn canonical_json_escapes_like_python_with_ensure_ascii_false() {
        let payload = BindingPayload::new(BindingInput {
            owner: "  Ãliceß  ",
            session_id: "s\n\"q\",",
            origin_run_id: "r",
            tool_name: "bash",
            content: "printf 'é\t\\x'\nsecond",
            workspace: Some(""),
            document_id: "doc-7",
            document_version: Some(4),
            document_digest: "ABCDEF",
            external_untrusted_context_seen: false,
            selected_tools: &["z", "bash", "é"],
            continuation_query: " query \n ü ",
            effects: vec!["execute_code".to_owned(), "write_private".to_owned()],
            result_integrity: "external_untrusted",
        });
        assert_eq!(
            payload.digest(),
            "33942ae91cd540b7144619444aa78008089b7cd3463e88e681b91ca2b37a82d4"
        );
    }

    #[test]
    fn document_digest_matches_python_oracle() {
        assert_eq!(
            document_content_digest("original"),
            "0682c5f2076f099c34cfdd15a9e063849ed437a49677e6fcc5b4198c76575be5"
        );
        assert_eq!(
            document_content_digest("changed"),
            "d67e2e944994496c8d8ec76eed0cf9f09679448d584b532bebf941852a37f5ed"
        );
    }

    #[test]
    fn declared_registry_has_no_duplicates() {
        let registry = declared_capabilities().expect("the declarative table must be unique");
        // Python's `len(TOOL_CAPABILITIES)` is 81.
        assert_eq!(registry.len(), 81);
        assert_eq!(
            registry.get("bash"),
            Some(ToolCapabilities {
                effects: ToolEffects::EXECUTE_CODE,
                result_integrity: ResultIntegrity::WorkspaceUntrusted,
                known: true,
            })
        );
    }

    #[test]
    fn duplicate_registry_rule_is_rejected() {
        let duplicate = CapabilityRule {
            names: &["bash"],
            effects: &[ToolEffect::ReadPublic],
            integrity: ResultIntegrity::System,
        };
        let mut rules = CAPABILITY_RULES.to_vec();
        rules.push(duplicate);
        assert_eq!(
            CapabilityRegistry::from_rules(&rules),
            Err(DuplicateCapability {
                name: "bash".to_owned()
            })
        );
    }
}
