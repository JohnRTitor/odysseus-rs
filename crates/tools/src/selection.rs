//! Pure, deterministic tool selection for one agent turn (T0613–T0617).
//!
//! Ported from `src/agent_loop.py` (`_TOOL_SELECTION_TIMEOUT_SECONDS` and the
//! four-layer funnel at `:3875-4070`) and `src/tool_index.py`
//! (`ALWAYS_AVAILABLE`, `_KEYWORD_HINTS`, `get_tools_for_query`).
//!
//! Nothing here reads a clock, touches the network, or sleeps. The 1.5 s
//! budget is a *policy* constant: the caller enforces it with a real timeout
//! and reports the result as [`RetrievalOutcome::TimedOut`]. A timeout
//! deliberately leaves the base set `None` so layer 3 (the keyword fallback)
//! still runs — assigning `ALWAYS_AVAILABLE` at the timeout site would skip
//! every deterministic keyword hint.
//!
//! The four layers, in order:
//!
//! 1. caller-provided tools or bounded tool-index retrieval;
//! 2. bounded MCP re-index (recorded, but it never changes the set);
//! 3. keyword fallback, which starts from [`ALWAYS_AVAILABLE`] and applies
//!    word-boundary hints;
//! 4. deterministic domain seeding from [`ToolDomain`].

use std::{collections::BTreeSet, time::Duration};

/// Wall-clock budget for tool-index initialization and retrieval.
///
/// Callers pass the observed outcome into [`select_tools`]; this module does
/// not own a timer. Both the initialization and MCP re-index paths use the
/// same budget in the Python source.
pub const TOOL_SELECTION_TIMEOUT: Duration = Duration::from_millis(1500);

/// The tools present on every turn, whatever retrieval returns.
///
/// This is an *exact* set: domain tools, email tools, and web tools are
/// selected by retrieval, keyword intent, or a domain pack instead. Adding a
/// tool here makes it impossible for the funnel to leave it out.
pub const ALWAYS_AVAILABLE: [&str; 3] = ["ask_user", "manage_memory", "update_plan"];

/// The irreducible loop primitives forced in on every path, including a
/// caller-provided or retrieved set (Python `_build_base_prompt`).
const LOOP_PRIMITIVES: [&str; 2] = ["ask_user", "update_plan"];

/// Which layer supplied the base tool set for a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseSource {
    /// Layer 0: the caller supplied a non-empty pre-computed set.
    CallerProvided,
    /// Layer 1: tool-index retrieval returned a non-empty set.
    Retrieval,
    /// Layer 3: retrieval timed out, was unavailable, or returned nothing.
    KeywordFallback,
}

/// Result of the bounded tool-index retrieval attempt (layer 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetrievalOutcome<'a> {
    /// Retrieval finished inside [`TOOL_SELECTION_TIMEOUT`].
    Completed(&'a [&'a str]),
    /// The budget elapsed. The base must stay unset so layer 3 still runs.
    TimedOut,
    /// No tool index could be built (Python `get_tool_index()` returned `None`).
    Unavailable,
    /// Retrieval was not attempted, e.g. a guide-only turn.
    Skipped,
}

/// Result of the bounded MCP re-index attempt (layer 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpReindex {
    /// Re-indexing finished inside the budget.
    Completed,
    /// Re-indexing exceeded the budget; selection continues without it.
    TimedOut,
}

/// One deterministic keyword-intent rule, ported from `_KEYWORD_HINTS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeywordHint {
    /// Lowercase phrasings; each is matched on Unicode word boundaries.
    pub keywords: &'static [&'static str],
    /// Tools force-included when any keyword in `keywords` matches.
    pub tools: &'static [&'static str],
}

/// All keyword hints in Python registry order.
///
/// `tell` is intentionally absent: it matched a large fraction of unrelated
/// requests ("visit &lt;url&gt; and tell me the title") and force-included the
/// whole email set, drowning out the relevant tools (Python issue #1707).
pub const KEYWORD_HINTS: &[KeywordHint] = &[
    KeywordHint {
        keywords: &[
            "email",
            "emails",
            "mail",
            "mails",
            "gmail",
            "googlemail",
            "message",
            "messages",
            "send",
            "reply",
            "replies",
            "inbox",
            "unread",
        ],
        tools: &[
            "list_email_accounts",
            "list_emails",
            "read_email",
            "scan_email_unsubscribes",
            "unsubscribe_email",
            "send_email",
            "reply_to_email",
            "bulk_email",
            "delete_email",
            "archive_email",
            "mark_email_read",
            "resolve_contact",
            "ui_control",
        ],
    },
    KeywordHint {
        keywords: &["calendar", "event", "meeting", "schedule", "appointment"],
        tools: &["manage_calendar"],
    },
    KeywordHint {
        keywords: &[
            "background job",
            "background jobs",
            "bg job",
            "bg jobs",
            "background task",
            "is the job done",
            "check the job",
            "check on that job",
            "job output",
            "kill the job",
            "kill the background",
            "stop the background",
            "running job",
        ],
        tools: &["manage_bg_jobs"],
    },
    KeywordHint {
        keywords: &[
            "note",
            "todo",
            "reminder",
            "remind",
            "checklist",
            "remember to",
        ],
        tools: &["manage_notes"],
    },
    KeywordHint {
        keywords: &[
            "sessions",
            "my chats",
            "these chats",
            "those chats",
            "chat history",
            "rename chat",
            "rename session",
            "rename the chat",
            "rename my chat",
            "rename the session",
            "archive chat",
            "archive session",
            "delete chat",
            "delete session",
            "fork chat",
            "fork session",
            "name the chats",
            "name my chats",
            "rename them",
        ],
        tools: &["list_sessions", "manage_session"],
    },
    KeywordHint {
        keywords: &[
            "recurring",
            "every day",
            "every hour",
            "every morning",
            "every evening",
            "every night",
            "every week",
            "each morning",
            "daily task",
            "background task",
            "scheduled task",
            "schedule a",
            "automatically",
            "auto-summarize",
            "auto summarize",
            "cron",
            "periodically",
            "on a schedule",
            "set up a task",
            "create a task",
            "summarize my inbox every",
            "remind me every",
        ],
        tools: &["manage_tasks"],
    },
    KeywordHint {
        keywords: &["contact", "address", "phone", "who is"],
        tools: &["resolve_contact", "manage_contact"],
    },
    KeywordHint {
        keywords: &[
            "save contact",
            "add contact",
            "new contact",
            "update contact",
            "edit contact",
            "delete contact",
            "remove contact",
            "save this person",
            "add to contacts",
            "save to contacts",
            "to my contacts",
            "to contacts",
            "to address book",
            "save this for",
            "save it for",
            "save for",
            "save this one for",
            "save that for",
            "postal code",
            "zip code",
            "street address",
            "mailing address",
            "their address",
        ],
        tools: &["manage_contact"],
    },
    KeywordHint {
        keywords: &[
            "ask gpt",
            "ask claude",
            "ask gemini",
            "ask deepseek",
            "ask minimax",
            "ask qwen",
            "ask the",
            "ask another model",
            "what does",
            "what would",
            "second opinion",
            "other model",
            "different model",
            "compare answers",
            "compare models",
            "delegate to",
            "have model",
        ],
        tools: &["chat_with_model", "ask_teacher", "list_models"],
    },
    KeywordHint {
        keywords: &[
            "web search",
            "search the web",
            "search online",
            "look up",
            "find info online",
            "find information online",
            "find info",
            "find information",
            "online about",
            "on the internet",
            "google",
            "latest",
            "current",
            "news",
            "weather",
            "forecast",
            "stock price",
            "price of",
        ],
        tools: &["web_search", "web_fetch"],
    },
    KeywordHint {
        keywords: &[
            "research",
            "reserach",
            "reasearch",
            "look into",
            "investigate",
            "deep dive",
            "deep research",
            "find out about",
            "study up on",
            "report on",
            "do research",
            "look up everything",
        ],
        tools: &["trigger_research"],
    },
    KeywordHint {
        keywords: &[
            "change my",
            "set my",
            "use the voice",
            "change the voice",
            "my voice",
            "tts voice",
            "search engine",
            "default model",
            "teacher model",
            "task model",
            "background model",
            "image quality",
            "reminder channel",
            "send reminders to",
            "remind me by",
            "speak faster",
            "speak slower",
            "agent timeout",
            "token budget",
            "max tool calls",
            "use this model for",
            "use that model for",
            "my settings",
            "change setting",
            "change a setting",
            "set setting",
            "preference",
            "preferences",
            "configure",
        ],
        tools: &["manage_settings", "ui_control"],
    },
    KeywordHint {
        keywords: &[
            "api_call",
            "api call",
            "integration",
            "integrations",
            "home assistant",
            "homeassistant",
            "miniflux",
            "gitea",
            "linkding",
            "jellyfin",
        ],
        tools: &["api_call"],
    },
    KeywordHint {
        keywords: &[
            "my research",
            "the research",
            "research on",
            "open research",
            "read research",
            "find research",
            "delete research",
            "remove research",
            "list research",
            "my reports",
            "the report",
            "saved research",
            "research library",
            "past research",
            "research i did",
            "research about",
        ],
        tools: &["manage_research", "trigger_research"],
    },
    KeywordHint {
        keywords: &[
            "edit",
            "change",
            "fix",
            "rewrite",
            "update",
            "replace",
            "add a",
            "tweak",
            "modify",
            "rename",
            "paragraph",
            "section",
            "line",
            "the doc",
            "the docs",
            "the document",
            "the documents",
            "in the doc",
            "in the docs",
            "in document",
        ],
        tools: &[
            "edit_document",
            "update_document",
            "create_document",
            "suggest_document",
        ],
    },
    KeywordHint {
        keywords: &[
            "delete this doc",
            "delete the doc",
            "delete document",
            "remove document",
            "remove the doc",
            "trash",
            "list document",
            "list documents",
            "list doc",
            "list docs",
            "all my docs",
            "my document",
            "my documents",
            "my doc",
            "my docs",
            "my files",
            "open the",
            "open my",
            "open document",
            "open doc",
            "find the",
            "find my",
            "find document",
            "read the",
            "read my",
            "show me the",
            "show my",
            "the file",
            "my file",
            "the report",
            "the write-up",
            "the writeup",
            "saved document",
            "in my library",
            "in the library",
        ],
        tools: &["manage_documents", "edit_document"],
    },
    KeywordHint {
        keywords: &[
            "theme",
            "color scheme",
            "colors of the ui",
            "make it dark",
            "make it light",
            "make the ui",
            "switch theme",
            "change theme",
            "dark mode",
            "light mode",
            "toggle",
        ],
        tools: &["ui_control"],
    },
    KeywordHint {
        keywords: &[
            "cookbook",
            "kill cookbook",
            "stop cookbook",
            "stop the model",
            "kill the model",
            "kill my model",
            "what's running",
            "what is running",
            "whats running",
            "running models",
            "running model",
            "running server",
            "shut down vllm",
            "shutdown vllm",
            "stop vllm",
            "stop serving",
            "kill serve",
            "cancel serve",
        ],
        tools: &["list_served_models", "stop_served_model"],
    },
    KeywordHint {
        keywords: &[
            "serve",
            "launch",
            "spin up",
            "start the model",
            "run the model",
            "debug launch",
            "launch command",
            "drivers",
            "driver",
            "preset",
            "presets",
            "which server",
            "what servers",
            "gpu box",
            "cookbook server",
            "vllm",
            "sglang",
            "mlx",
            "llama.cpp",
            "on the server",
            "on the gpu",
        ],
        tools: &[
            "serve_preset",
            "serve_model",
            "list_serve_presets",
            "list_cookbook_servers",
            "list_cached_models",
        ],
    },
    KeywordHint {
        keywords: &[
            "download",
            "downloading",
            "downloads",
            "cancel download",
            "stop download",
            "kill download",
            "what's downloading",
            "download progress",
            "pull model",
            "grab model",
        ],
        tools: &[
            "list_downloads",
            "cancel_download",
            "download_model",
            "list_cookbook_servers",
        ],
    },
    KeywordHint {
        keywords: &[
            "huggingface",
            "hugging face",
            "hf search",
            "find a model",
            "search models",
            "search for a model",
            "models for",
            "best model for",
        ],
        tools: &["search_hf_models", "list_cached_models"],
    },
    KeywordHint {
        keywords: &[
            "cached models",
            "list models",
            "my models",
            "what models do i have",
            "is it downloaded",
            "do i have",
            "already downloaded",
            "on disk",
        ],
        tools: &["list_cached_models", "search_hf_models"],
    },
    KeywordHint {
        keywords: &[
            "turn off",
            "turn on",
            "disable",
            "enable",
            "shell off",
            "shell on",
            "search off",
            "search on",
            "research off",
            "research on",
            "incognito",
            "switch model",
            "change model",
            "set mode",
            "agent mode",
            "chat mode",
            "open library",
            "open documents",
            "open gallery",
            "open email",
            "open inbox",
            "open settings",
            "open memories",
            "open memory",
            "open skills",
            "open notes",
            "open chats",
            "open sessions",
            "show library",
            "show gallery",
            "show inbox",
            "show settings",
            "show memory",
            "show memories",
            "show skills",
            "show notes",
            "show chats",
            "show sessions",
            "show documents",
        ],
        tools: &["ui_control"],
    },
    KeywordHint {
        keywords: &[
            "write a",
            "create a doc",
            "draft",
            "compose",
            "poem",
            "story",
            "essay",
            "outline",
            "letter",
        ],
        tools: &["create_document", "edit_document", "update_document"],
    },
];

/// Whether a keyword occurs as a whole word in `query`.
///
/// This is Python's `re.search(r"\b{keyword}\b", query.lower())`: a substring
/// match is not enough. `tell` does not match `telling`, `fix` does not match
/// `prefix`, `note` does not match `notebook`, and `serve` does not match
/// `observe`. The comparison is case-insensitive and word boundaries follow
/// Unicode alphanumerics plus `_`, as in Python.
#[must_use]
pub fn keyword_matches(query: &str, keyword: &str) -> bool {
    let query = query.to_lowercase();
    let keyword = keyword.to_lowercase();
    find_word(&query, &keyword, 0).is_some()
}

/// The tool names selected by layer 3 for `query`.
///
/// Starts from exactly [`ALWAYS_AVAILABLE`], adds every hint whose phrase
/// matches a word boundary, and force-includes web tools for an explicit URL
/// (Python's structural `_WEB_RE`, needed when embeddings are unavailable).
#[must_use]
pub fn keyword_fallback(query: &str) -> BTreeSet<&'static str> {
    let mut names: BTreeSet<&'static str> = ALWAYS_AVAILABLE.into_iter().collect();
    let lowered = query.to_lowercase();
    for hint in KEYWORD_HINTS {
        if hint
            .keywords
            .iter()
            .any(|keyword| find_word(&lowered, keyword, 0).is_some())
        {
            names.extend(hint.tools.iter().copied());
        }
    }
    if has_web_reference(&lowered) {
        names.insert("web_search");
        names.insert("web_fetch");
    }
    names
}

/// A deterministic tool pack seeded after the base set is chosen (layer 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ToolDomain {
    /// Editor documents (`src/agent_tools/document_tools.py`).
    Document,
    /// Config and integrations (`src/agent_tools/admin_tools.py`).
    Admin,
    /// Chats/sessions (`src/agent_tools/session_tools.py`).
    Session,
    /// Shell and Python (`src/agent_tools/subprocess_tools.py`).
    Subprocess,
    /// Web search and fetch (`src/agent_tools/web_tools.py`).
    Web,
    /// Other-model interaction (`src/agent_tools/model_interaction_tools.py`).
    Model,
    /// User prompts and plans (`src/agent_tools/interaction_tools.py`).
    Interaction,
    /// Coding-session todos (`src/agent_tools/coding_tools.py`).
    Coding,
    /// Detached `#!bg` jobs (`src/agent_tools/bg_job_tools.py`).
    BgJob,
}

impl ToolDomain {
    /// The tool names in this pack, in Python registry order.
    #[must_use]
    pub const fn tools(self) -> &'static [&'static str] {
        match self {
            Self::Document => &[
                "create_document",
                "update_document",
                "edit_document",
                "suggest_document",
                "manage_documents",
            ],
            Self::Admin => &[
                "manage_endpoints",
                "manage_mcp",
                "manage_webhooks",
                "manage_tokens",
                "manage_settings",
            ],
            Self::Session => &[
                "create_session",
                "list_sessions",
                "send_to_session",
                "manage_session",
            ],
            Self::Subprocess => &["bash", "python"],
            Self::Web => &["web_search", "web_fetch"],
            Self::Model => &["chat_with_model", "ask_teacher", "list_models"],
            Self::Interaction => &["ask_user", "update_plan"],
            Self::Coding => &["todowrite"],
            Self::BgJob => &["manage_bg_jobs"],
        }
    }
}

/// Every deterministic domain pack, in registry order.
pub const DOMAIN_PACKS: [ToolDomain; 9] = [
    ToolDomain::Document,
    ToolDomain::Admin,
    ToolDomain::Session,
    ToolDomain::Subprocess,
    ToolDomain::Web,
    ToolDomain::Model,
    ToolDomain::Interaction,
    ToolDomain::Coding,
    ToolDomain::BgJob,
];

/// All inputs to the funnel that a caller must resolve before selection.
#[derive(Debug, Clone, Copy)]
pub struct FunnelInput<'a> {
    /// The user query, used by the keyword hints (case-insensitive).
    pub query: &'a str,
    /// Pre-computed tools from the caller; non-empty skips layers 1 and 3.
    pub provided: &'a [&'a str],
    /// The outcome of the bounded tool-index retrieval attempt.
    pub retrieval: RetrievalOutcome<'a>,
    /// The outcome of the bounded MCP re-index attempt.
    pub mcp_reindex: McpReindex,
    /// Domains detected deterministically by the caller (layer 4).
    pub domains: &'a [ToolDomain],
}

impl<'a> FunnelInput<'a> {
    /// Build an input for `query` with no provided tools, no domains, no
    /// retrieval attempt, and a completed MCP re-index.
    #[must_use]
    pub const fn new(query: &'a str) -> Self {
        Self {
            query,
            provided: &[],
            retrieval: RetrievalOutcome::Skipped,
            mcp_reindex: McpReindex::Completed,
            domains: &[],
        }
    }
}

/// The selected tool names and a record of which layer supplied the base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedTools<'a> {
    names: BTreeSet<&'a str>,
    base: BaseSource,
    mcp_reindex: McpReindex,
}

impl<'a> SelectedTools<'a> {
    /// The selected names, sorted as Python's `sorted()` output.
    pub fn names(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.names.iter().copied()
    }

    /// Whether a tool name is in the selected set.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    /// Which layer supplied the base set.
    #[must_use]
    pub const fn base(&self) -> BaseSource {
        self.base
    }

    /// Whether the MCP re-index hit its budget.
    #[must_use]
    pub const fn mcp_reindex(&self) -> McpReindex {
        self.mcp_reindex
    }
}

/// Run the four-layer selection funnel.
///
/// A non-empty caller set wins; otherwise a non-empty retrieval result wins.
/// Every other [`RetrievalOutcome`] — including a timeout and an empty result
/// — leaves the base unset so the keyword fallback still runs. Layer 2 is
/// observed but does not alter the set. Layer 4 always unions the seeded
/// domain packs into whichever base was selected.
#[must_use]
pub fn select_tools<'a>(input: FunnelInput<'a>) -> SelectedTools<'a> {
    let (mut names, base): (BTreeSet<&'a str>, BaseSource) = if input.provided.is_empty() {
        match input.retrieval {
            RetrievalOutcome::Completed(retrieved) if !retrieved.is_empty() => (
                retrieved.iter().copied().chain(LOOP_PRIMITIVES).collect(),
                BaseSource::Retrieval,
            ),
            // A timeout must leave the base None: the keyword fallback below
            // is the only path that honours deterministic intent hints.
            _ => (keyword_fallback(input.query), BaseSource::KeywordFallback),
        }
    } else {
        (
            input
                .provided
                .iter()
                .copied()
                .chain(LOOP_PRIMITIVES)
                .collect(),
            BaseSource::CallerProvided,
        )
    };

    for domain in input.domains {
        names.extend(domain.tools().iter().copied());
    }

    SelectedTools {
        names,
        base,
        mcp_reindex: input.mcp_reindex,
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn boundary_before(text: &str, at: usize) -> bool {
    text[..at]
        .chars()
        .next_back()
        .is_none_or(|ch| !is_word_char(ch))
}

fn boundary_after(text: &str, at: usize) -> bool {
    text[at..].chars().next().is_none_or(|ch| !is_word_char(ch))
}

/// Locate a lowercase whole-word occurrence at or after `from`.
fn find_word(haystack: &str, word: &str, from: usize) -> Option<(usize, usize)> {
    if word.is_empty()
        || !word.chars().next().is_some_and(is_word_char)
        || !word.chars().next_back().is_some_and(is_word_char)
    {
        return None;
    }

    let mut search_from = from;
    while let Some(tail) = haystack.get(search_from..) {
        let offset = tail.find(word)?;
        let start = search_from + offset;
        let end = start + word.len();
        if boundary_before(haystack, start) && boundary_after(haystack, end) {
            return Some((start, end));
        }
        search_from = start + haystack[start..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

/// Leading words of the structural web phrase in Python's `_WEB_RE`.
const WEB_VERBS: [&str; 5] = ["visit", "open", "fetch", "check", "read"];

/// Trailing words of the structural web phrase in Python's `_WEB_RE`.
const WEB_NOUNS: [&str; 5] = ["url", "link", "site", "website", "page"];

/// Python's `_WEB_RE` without a regex dependency: a URL, `www.`, or a
/// "visit/open/fetch/check/read [this] url/link/site/website/page" phrase.
fn has_web_reference(lowered: &str) -> bool {
    if lowered.contains("http://") || lowered.contains("https://") || lowered.contains("www.") {
        return true;
    }

    for verb in WEB_VERBS {
        let mut from = 0;
        while let Some((_start, end)) = find_word(lowered, verb, from) {
            from = end;
            let Some(after_verb) = after_whitespace(&lowered[end..]) else {
                continue;
            };
            let after_this = if let Some(rest) = after_verb.strip_prefix("this") {
                let Some(next) = after_whitespace(rest) else {
                    continue;
                };
                next
            } else {
                after_verb
            };
            if WEB_NOUNS
                .iter()
                .any(|noun| boundary_after(after_this, noun.len()) && after_this.starts_with(noun))
            {
                return true;
            }
        }
    }
    false
}

/// Consume at least one whitespace character, then any remaining whitespace.
fn after_whitespace(text: &str) -> Option<&str> {
    let first = text.chars().next()?;
    if first.is_whitespace() {
        Some(text[first.len_utf8()..].trim_start_matches(char::is_whitespace))
    } else {
        None
    }
}
