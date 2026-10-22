# odysseus-domain

## Concern

Pure domain types, the SSE event vocabulary, and shared error definitions — the
vocabulary every other crate speaks.

**This crate now holds the SSE event vocabulary** (T0500): `src/events.rs` defines
the typed event enum, 1:1 with the wire format the Python emits, and its
serialisation is **byte-identical** to Python's `json.dumps` — the same
separators, the same `ensure_ascii` escaping, and CPython's `float.__repr__` for
floating point. That last part is a hand-ported 60-line formatter, because
`serde_json`'s defaults differ from Python's on all three axes and the browser's
event handling is written against the Python's exact bytes.

The crate has two dependencies now, `serde` and `serde_json`. Both are pure
computation, so the "no IO" half of this boundary still holds — but it is no
longer free, it is defended, and the next type that lands has to keep it that
way.

The "no IO" half of this boundary is the part that costs something to keep:
because the crate has no IO dependencies today, that property is currently
cheap rather than free. It has to stay true as more types land.

## Must not import

- anything with IO

Source of truth for this list: the architecture table in `AGENTS.md` §8.