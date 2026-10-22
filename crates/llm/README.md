# odysseus-llm

## Concern

LLM provider adapters, the streaming parsers that turn a byte stream into
tokens, and the fallback router that picks a provider when one fails.

**This crate now holds the request-shaping and call layer** (T0314, T0400–T0405):
the four provider payload builders (Anthropic, OpenAI-compatible, Ollama,
ChatGPT-Responses), the message sanitiser and system-message consolidation, the
call layer with the Python's retry policy, the local-model slot gate, the
dead-host cooldown, and the response cache.

The one boundary this crate does **not** yet use is `reqwest`: there is no HTTP
client in the workspace, so the call layer takes an **injected transport** and
the cache, the gate and the cooldown are all testable with no network. That is
also the right shape for a crate that must not import the store — the provider
identity is a parameter rather than a lookup.

No stream is parsed yet: the SSE parsers are Phase 4 (T0502+), and the event
vocabulary they will consume now lives in `odysseus-domain`.

## Must not import

- `axum`
- `leptos`
- business logic

Source of truth for this list: the architecture table in `AGENTS.md` §8.