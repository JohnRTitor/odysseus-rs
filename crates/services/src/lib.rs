//! Application services: chat, research, email, calendar, documents, memory, search, tasks.
//!
//! **Boundary** (see `AGENTS.md` §4 and `SOURCE_MAPPING.md` §9). This crate must
//! not import: axum, leptos
//!
//! Violating this is an architectural defect, not a style preference.

#![deny(missing_docs)]

/// Outbound network policy helpers (SSRF guard).
pub mod memory;
pub mod net;

/// Server-side mirror of the built-in reminder-synthesis personas.
pub mod reminder_personas;

/// Shared directory-walk pruning for personal-document indexing.
pub mod walk;

/// Owner-scoped topic keyword analysis for conversation histories.
pub mod topic;

/// Pure helpers for personal-document RAG, ported from `rag_vector.py`.
pub mod personal_docs;

/// Pure email decisions.
pub mod email_policy;

/// Pure calendar and CalDAV decisions.
pub mod calendar_policy;

/// Vault invocation hygiene: secrets never enter process argv.
pub mod vault;

/// Control-flow outcomes for scheduled-task actions, ported from `builtin_actions.py`.
pub mod task_control;
pub mod task_policy;

/// Pure scheduling decisions for scheduled tasks, ported from `task_scheduler.py`.
pub mod tasks;

/// Pure skills relevance and confidence helpers, ported from `services/memory/skills.py`.
pub mod skills;

/// Pure search-result scoring, ported from `services/search/ranking.py`.
pub mod search;
pub mod skill_policy;

/// Pure settings, toggle and registry decisions.
pub mod settings_policy;

/// More pure task decisions: drafts, webhook guards and admission.
pub mod task_more;

/// Pure research lifecycle and report decisions.
pub mod research_policy;

/// Pure cookbook validation and model-fit decisions.
pub mod cookbook_policy;

/// Pure document edit, tidy and concurrency decisions.
pub mod document_policy;

/// Pure upload policy decisions.
pub mod upload_policy;

/// Pure RAG and memory import decisions.
pub mod rag_policy;

/// Pure tail utilities: backup dedup, cleanup, TTS/STT and signatures.
pub mod tail_policy;

/// Pure shell and background-job decisions.
pub mod shell_policy;

/// Pure email security and lifecycle decisions.
pub mod email_security;

/// Pure document CRUD, streaming bridge and export decisions.
pub mod document_more;

/// Pure email lifecycle and protocol decisions.
pub mod email_lifecycle;

/// Pure upload and vision decisions.
pub mod upload_more;

/// Pure settings registry and admin decisions.
pub mod settings_more;

/// Pure cookbook serving and hardware decisions.
pub mod cookbook_more;

/// Pure skills, slash commands and audit decisions.
pub mod skills_more;

/// Pure calendar CRUD, sync and reminder decisions.
pub mod calendar_more;

/// Pure notes panel and AI-generation decisions.
pub mod notes_policy;

/// Pure tail utilities and compare decisions.
pub mod tail_more;

/// Pure PDF and document editor decisions.
pub mod document_pdf;

/// Pure vector collection and golden-set decisions.
pub mod vec_policy;

/// Pure memory-extraction and vector-lane decisions.
pub mod memory_extract;

/// URL redaction for logs.
pub mod log_safety;

/// Pure search analytics and task-endpoint decisions.
pub mod search_ops;

/// Pure upload-limit and document-guard decisions.
pub mod upload_limits;

/// Pure calendar/email sync decisions.
pub mod email_sync;

/// Pure chat/history backend decisions.
pub mod chat_backend;

/// Pure fixture-email and away-reply decisions.
pub mod email_modes;

pub mod auth_ops;
pub mod doc_ops;
pub mod ops_extra;
pub mod tail_ops;

/// Pure history and post-response decisions.
pub mod history_ops;

pub mod email_more;

pub mod core_wiring;

pub mod final_ops;
