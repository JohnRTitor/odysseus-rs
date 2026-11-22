//! Provider stream parsers: the wire half of `stream_llm`.
//!
//! Each parser turns provider SSE/NDJSON lines into the exact chunk strings
//! the Python yields, without touching the network or the agent loop.

pub(crate) mod shared;

pub mod anthropic;
pub mod chatgpt;
pub mod fallback;
pub mod guard;
pub mod harmony;
pub mod ollama;
pub mod openai;
