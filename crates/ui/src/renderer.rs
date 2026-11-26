//! Pure decisions for incremental streaming replies and stream teardown.
//!
//! Ported from `static/js/streamingRenderer.js` (and the renderer-facing parts
//! of `static/js/chat.js`). This module deliberately owns **no DOM, no clock and
//! no network**: it answers what a caller must render, and the caller performs
//! the mutations. That split mirrors the JS's own comment that all safety logic
//! lives in the pure segmenter and the shell is "deliberately mechanical".
//!
//! # The five renderer behaviours
//!
//! 1. **Frozen blocks.** [`RenderSession::update`] returns only the newly
//!    frozen source slice; a block once frozen is never emitted again. Offsets
//!    come from [`crate::markdown::split_finalized`].
//! 2. **Fence append-mode.** An open trailing fence yields
//!    [`TailAction::AppendCode`] containing *only* the new code characters. The
//!    stable `<pre>` is the caller's job; no re-parse is requested here.
//! 3. **`token-new` spans.** [`fade_spans`] is a one-pass decision over the
//!    tail's text nodes. A span starts at the previously shown length, never at
//!    the start of the accumulated buffer, and code/thinking nodes are skipped.
//! 4. **Self-heal.** A [`MarkerStatus::Detached`] marker rebuilds the session
//!    (see `streamingRenderer.js:160-165`) instead of appending to a foreign DOM.
//! 5. **Degradation latch.** [`RenderSession::latch_degradation`] is
//!    irreversible within a stream; every later step is a full render.
//!
//! Also here are the two renderer-adjacent pure decisions: [`think_decision`]
//! (T0509 — it *calls* the domain stripper, never reimplements it) and
//! [`auto_document_decision`] (T0518 — the `>= 30` fenced-line threshold), plus
//! [`SubprocessRegistry`] for T0537's disconnect teardown.
//!
//! All lengths and offsets are **byte** offsets into the source or into a text
//! node. The JS original counts UTF-16 code units; the invariant is structural,
//! so byte offsets are equivalent as long as a caller slices only at boundaries
//! this module emits.

use std::{borrow::Cow, collections::BTreeSet};

use odysseus_domain::thinking::{StripOptions, normalize_thinking_markup, strip_think};

use crate::markdown::{describe_open_fence, has_unclosed_think_tag, split_finalized};

// ---------------------------------------------------------------------------
// T0509 — thinking detection and stray-closing-tag repair
// ---------------------------------------------------------------------------

/// Whether the model family emits reasoning that needs a thinking presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkCapability {
    /// The model streams reasoning tokens and may omit the opening tag.
    Reasoning,
    /// The model answers directly; a leading closer is ordinary text.
    Plain,
}

/// What the streamed text contains, as decided once per delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkDetection {
    /// No reasoning markup at all.
    Plain,
    /// A complete or still-open reasoning block is present.
    Thinking,
    /// A reasoning model opened its answer with a bare `</think>`.
    StrayClosingTag,
    /// A closer with no opener, outside the repairable first-delta shape.
    UnmatchedClosingTag,
}

/// The only markup mutation the renderer may request of its caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkRepair {
    /// Feed the source text through unchanged.
    None,
    /// Prepend a synthetic `<think>` opener to this first content delta.
    PrependOpen,
}

/// What to feed the renderer and what to show as the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThinkDecision<'a> {
    /// The detected shape.
    pub detection: ThinkDetection,
    /// Whether a synthetic opener must be prepended.
    pub repair: ThinkRepair,
    /// Source text with the repair applied (borrowed when none was needed).
    pub stream_text: Cow<'a, str>,
    /// Answer text with every reasoning block and orphan tag removed.
    pub visible: String,
}

/// Detects reasoning markup and repairs the one broken shape the upstream
/// stream produces.
///
/// A *stray* closer is a bare `</think`-prefixed first content delta from a
/// reasoning model: the Python stream prepends `<think>` so the UI can open a
/// thinking section (`llm_core.py:3081`). Any *other* unmatched closer is not
/// repaired — it is simply removed from the visible answer by the domain
/// stripper, so fabricated markup never changes the streamed source.
///
/// `first_content` is the upstream `_first_content_sent` flag. It is load-bearing:
/// a bare closer in the middle of a reply is not the repair shape.
#[must_use]
pub fn think_decision(
    text: &str,
    capability: ThinkCapability,
    first_content: bool,
) -> ThinkDecision<'_> {
    let normalized = normalize_thinking_markup(text);
    let lowered = normalized.trim_start().to_ascii_lowercase();
    let leading_close = lowered.starts_with("</think");
    let has_opener = lowered.contains("<think");
    let has_closer = lowered.contains("</think");
    let unclosed = has_unclosed_think_tag(&normalized);

    if capability == ThinkCapability::Reasoning && first_content && leading_close {
        let mut repaired = String::with_capacity(text.len() + "<think>".len());
        repaired.push_str("<think>");
        repaired.push_str(text);
        let visible = strip_think(&repaired, StripOptions::default());
        return ThinkDecision {
            detection: ThinkDetection::StrayClosingTag,
            repair: ThinkRepair::PrependOpen,
            stream_text: Cow::Owned(repaired),
            visible,
        };
    }

    let detection = if unclosed || has_opener {
        ThinkDetection::Thinking
    } else if has_closer {
        ThinkDetection::UnmatchedClosingTag
    } else {
        ThinkDetection::Plain
    };
    ThinkDecision {
        detection,
        repair: ThinkRepair::None,
        stream_text: Cow::Borrowed(text),
        visible: strip_think(text, StripOptions::default()),
    }
}

// ---------------------------------------------------------------------------
// T0525 — the render decision state machine
// ---------------------------------------------------------------------------

/// State of the invisible tail marker, supplied by the caller each update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerStatus {
    /// The renderer has not installed a marker yet.
    Absent,
    /// The marker is still a child of the container; incremental work is safe.
    Attached,
    /// The container was replaced (thinking indicator, tool block, finalize).
    Detached,
}

/// The degradation latch: once latched, no update can leave the full-render path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DegradeState {
    /// Incremental rendering is still permitted.
    #[default]
    Active,
    /// A prior error latched the renderer into full re-rendering.
    Latched,
}

/// What the caller must do with the live tail nodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailAction<'a> {
    /// No live tail; clear whatever is after the marker.
    Empty,
    /// Re-render the tail, wrapping text past `fade_from` in `token-new`.
    Rerender(&'a str),
    /// Keep one stable `<pre>` and append only `new_code` to its text node.
    AppendCode {
        /// The fence's language, for the stable `<code class="language-…">`.
        lang: &'a str,
        /// Only the code characters not already appended.
        new_code: &'a str,
    },
    /// Discard all nodes and render the whole source (self-heal or latch).
    FullRender(&'a str),
}

/// One incremental update's complete decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderStep<'a> {
    /// Source slice to render once and freeze before the marker, if any.
    pub freeze: Option<&'a str>,
    /// Action for the live tail.
    pub tail: TailAction<'a>,
    /// Rendered-text length already shown; the start of any `token-new` span.
    pub fade_from: usize,
    /// Distinct source bytes inspected by this step's one-pass decisions.
    ///
    /// Frozen bytes are excluded: a step never scans the finalized prefix.
    pub scanned_bytes: usize,
    /// Whether this step rebuilt from scratch because the DOM was replaced.
    pub rebuilt: bool,
}

/// The decision at stream end: freeze the remainder, then flatten the marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizeStep<'a> {
    /// The remaining unfrozen source, rendered exactly once; `None` if empty.
    pub freeze: Option<&'a str>,
    /// Whether the caller must remove the tail marker.
    pub remove_marker: bool,
}

/// The DOM-free renderer state for one streaming message.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RenderSession {
    started: bool,
    committed: usize,
    tail_shown: usize,
    appended: usize,
    degrade: DegradeState,
}

impl RenderSession {
    /// Decides how to apply one append-only `full_text` snapshot.
    ///
    /// The caller must guarantee that each snapshot extends the previous one
    /// with the prefix unchanged — frozen blocks are never revisited.
    #[must_use]
    pub fn update<'a>(&mut self, full_text: &'a str, marker: MarkerStatus) -> RenderStep<'a> {
        if self.degrade == DegradeState::Latched {
            return RenderStep {
                freeze: None,
                tail: TailAction::FullRender(full_text),
                fade_from: 0,
                scanned_bytes: full_text.len(),
                rebuilt: false,
            };
        }

        // Self-heal: a replaced container invalidates every offset and node we
        // owned. Reset first, then let the normal path freeze from zero again.
        let rebuilt = !self.started || marker == MarkerStatus::Detached;
        if rebuilt {
            self.started = true;
            self.committed = 0;
            self.tail_shown = 0;
            self.appended = 0;
        }

        let committed = self.committed.min(full_text.len());
        let next = split_finalized(full_text, committed);
        let freeze = if next > committed {
            Some(&full_text[committed..next])
        } else {
            None
        };
        if freeze.is_some() {
            // Whatever was streaming is now frozen; a new fence must start a
            // fresh `<pre>`, and prose after the fence fades from scratch.
            self.committed = next;
            self.appended = 0;
            self.tail_shown = 0;
        }

        let tail = &full_text[next..];
        let action = if let Some(fence) = describe_open_fence(tail) {
            let lang = fence_language(tail);
            let body = &tail[fence.content_start..];
            if self.appended > body.len() {
                self.appended = 0;
            }
            let new_code = &body[self.appended..];
            self.appended = body.len();
            // Code is never faded; prose after the fence starts fresh.
            self.tail_shown = 0;
            TailAction::AppendCode { lang, new_code }
        } else {
            self.appended = 0;
            if tail.is_empty() {
                self.tail_shown = 0;
                TailAction::Empty
            } else {
                TailAction::Rerender(tail)
            }
        };
        let fade_from = self.tail_shown;

        RenderStep {
            freeze,
            tail: action,
            fade_from,
            scanned_bytes: tail.len().saturating_add(next - committed),
            rebuilt,
        }
    }

    /// Records the rendered-text length of the tail after a
    /// [`TailAction::Rerender`], so the next token-new span starts there.
    pub fn note_tail_rendered(&mut self, rendered_len: usize) {
        self.tail_shown = rendered_len;
    }

    /// Irreversibly switches this stream to full re-rendering.
    pub fn latch_degradation(&mut self) {
        self.degrade = DegradeState::Latched;
    }

    /// The current degrade state, for callers that must not retry after an error.
    #[must_use]
    pub const fn degrade_state(&self) -> DegradeState {
        self.degrade
    }

    /// Bytes of source already frozen.
    #[must_use]
    pub const fn committed_len(&self) -> usize {
        self.committed
    }

    /// Decides the final freeze of an append-only stream.
    #[must_use]
    pub fn finalize<'a>(&mut self, full_text: &'a str) -> FinalizeStep<'a> {
        if self.degrade == DegradeState::Latched {
            return FinalizeStep {
                freeze: None,
                remove_marker: false,
            };
        }
        self.started = true;
        let committed = self.committed.min(full_text.len());
        let rest = &full_text[committed..];
        let freeze = (!rest.trim().is_empty()).then_some(rest);
        self.committed = full_text.len();
        self.appended = 0;
        self.tail_shown = 0;
        FinalizeStep {
            freeze,
            remove_marker: true,
        }
    }
}

/// The language of an opener already known to be open, borrowed from the tail.
///
/// `describe_open_fence` owns its `lang`, which cannot be borrowed into a
/// returned [`RenderStep`]. This only re-reads the opener's first line; the
/// close scan that decides *whether* the fence is open stays in the segmenter.
fn fence_language(tail: &str) -> &str {
    let Some(newline) = tail.find('\n') else {
        return "";
    };
    let opener = &tail[..newline];
    let leading = opener.len() - opener.trim_start_matches(' ').len();
    let body = &opener[leading..];
    let marker_char = *body.as_bytes().first().unwrap_or(&b'`');
    let count = body.bytes().take_while(|byte| *byte == marker_char).count();
    body[count..].split_whitespace().next().unwrap_or("")
}

// ---------------------------------------------------------------------------
// T0525 / T0536 — token-new spans, decided in one pass
// ---------------------------------------------------------------------------

/// Why a text node must never receive a `token-new` span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextKind {
    /// Ordinary prose: eligible for a fade span.
    Prose,
    /// Fenced code: excluded, even while it streams.
    Code,
    /// Thinking markup: excluded — it has its own presentation.
    Thinking,
}

/// One rendered text node, with the length the fade walk will count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextNode<'a> {
    /// The node's text.
    pub text: &'a str,
    /// Whether a fade span may wrap part of it.
    pub kind: TextKind,
}

/// A span to wrap, addressed by node index and byte offset within that node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FadeSpan {
    /// Index into the node list passed to [`fade_spans`].
    pub node: usize,
    /// Byte offset at which the newly committed text begins.
    pub start: usize,
}

/// Decides which parts of a freshly rendered tail are new since the last render.
///
/// Mirrors `fadeNewText`: every text node counts toward `prev_rendered_len`
/// (including code and thinking), but only prose nodes are wrapped. A zero
/// previous length wraps nothing — the first render is not "new" text. Each
/// node is inspected exactly once, so the walk is linear in the node count.
#[must_use]
pub fn fade_spans(nodes: &[TextNode<'_>], prev_rendered_len: usize) -> Vec<FadeSpan> {
    if prev_rendered_len == 0 {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let mut seen: usize = 0;
    for (index, node) in nodes.iter().enumerate() {
        let len = node.text.len();
        if seen.saturating_add(len) <= prev_rendered_len {
            seen = seen.saturating_add(len);
            continue;
        }
        if node.kind == TextKind::Prose {
            let mut start = prev_rendered_len.saturating_sub(seen);
            while !node.text.is_char_boundary(start) {
                start += 1;
            }
            spans.push(FadeSpan { node: index, start });
        }
        seen = seen.saturating_add(len);
    }
    spans
}

// ---------------------------------------------------------------------------
// T0518 — auto-create a document for a large non-tool code fence
// ---------------------------------------------------------------------------

/// The exact threshold from `agent_loop.py:5405`: Python tests
/// `code_body.count('\n') < 30`, so a body needs at least 30 NEWLINE
/// characters — i.e. at least 31 physical lines. The old port fired at 30
/// lines (29 newlines), one line early (critic finding).
pub const AUTO_DOCUMENT_MIN_LINES: usize = 30;

/// Gates from the caller that must all pass before a document is created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoDocumentContext {
    /// A `create_document`/`update_document` tool already ran this round.
    pub has_document_tool: bool,
    /// The caller disabled document tools for this session.
    pub document_tools_disabled: bool,
    /// No session id means there is nowhere to persist the document.
    pub has_session: bool,
}

/// The first eligible fenced code block in a round's reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoDocument<'a> {
    /// The lowercased fence language tag (empty when untagged). Python does
    /// `m.group(1).lower()` before BOTH the tool-tag denylist check and the
    /// title alias map, so callers never see the model's original casing.
    pub language: String,
    /// The Python title, e.g. `Code (javascript)` for a `js` fence.
    pub title: String,
    /// The trimmed code body, borrowed from the source.
    pub body: &'a str,
}

/// Number of NEWLINE characters in a fenced code body, after the Python's
/// `.strip()`. A body with N physical lines has N-1 newlines; Python requires
/// at least [`AUTO_DOCUMENT_MIN_LINES`] newlines, so the caller compares with
/// `fenced_line_count(body) >= AUTO_DOCUMENT_MIN_LINES` against a NEWLINE
/// count, not a line count.
#[must_use]
pub fn fenced_line_count(code_body: &str) -> usize {
    code_body
        .trim()
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count()
}

/// Decides whether a round's reply should auto-create a document.
///
/// The scan is forward-only: every line is visited at most once, and the first
/// eligible closed fence wins, matching the Python's `break` after one document.
/// `is_tool_language` is supplied by the caller because the canonical tool-tag
/// set belongs to `odysseus-tools`, which this crate may not import.
#[must_use]
pub fn auto_document_decision(
    text: &str,
    context: AutoDocumentContext,
    is_tool_language: impl Fn(&str) -> bool,
) -> Option<AutoDocument<'_>> {
    if context.has_document_tool || context.document_tools_disabled || !context.has_session {
        return None;
    }

    let bytes = text.as_bytes();
    let mut at = 0;
    while at < text.len() {
        let newline = bytes[at..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|offset| at + offset);
        let line_end = newline.unwrap_or(text.len());
        let line = &text[at..line_end];

        if let Some((marker, info)) = fence_line(line) {
            // Python lowercases the captured tag before the tool-tag check
            // and the title alias map (agent_loop.py:5402). An uppercase
            // ```BASH must still be recognised as a tool fence, and ```PY
            // must map to `python`.
            let language = info
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            let body_start = newline.map_or(text.len(), |index| index + 1);
            let mut close_at = None;
            let mut scan = body_start;
            while scan < text.len() {
                let next_nl = bytes[scan..]
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map(|offset| scan + offset);
                let end = next_nl.unwrap_or(text.len());
                let candidate = &text[scan..end];
                if let Some((close_marker, close_info)) = fence_line(candidate)
                    && close_marker.as_bytes()[0] == marker.as_bytes()[0]
                    && close_marker.len() >= marker.len()
                    && close_info.trim().is_empty()
                {
                    close_at = Some(scan);
                    break;
                }
                scan = next_nl.map_or(text.len(), |index| index + 1);
            }

            let Some(close) = close_at else {
                break; // an unterminated fence cannot be a completed document
            };
            // Python takes `m.group(2).strip()`: a trailing newline before the
            // closing fence is not part of the document body.
            let body = text[body_start..close].trim();
            if !is_tool_language(&language) && fenced_line_count(body) >= AUTO_DOCUMENT_MIN_LINES {
                let doc_language = document_language(&language);
                return Some(AutoDocument {
                    language: language.clone(),
                    title: format!("Code ({doc_language})"),
                    body,
                });
            }
            at = close + 1;
            continue;
        }

        at = newline.map_or(text.len(), |index| index + 1);
    }
    None
}

/// A `CommonMark` fence delimiter line: up to three spaces, three or more of one
/// marker character, and an optional info string.
fn fence_line(line: &str) -> Option<(&str, &str)> {
    let leading = line.len() - line.trim_start_matches(' ').len();
    if leading > 3 {
        return None;
    }
    let body = &line[leading..];
    let marker_char = *body.as_bytes().first()?;
    if marker_char != b'`' && marker_char != b'~' {
        return None;
    }
    let length = body.bytes().take_while(|byte| *byte == marker_char).count();
    if length < 3 {
        return None;
    }
    let info = &body[length..];
    if marker_char == b'`' && info.as_bytes().contains(&b'`') {
        return None;
    }
    Some((&body[..length], info))
}

/// The `agent_loop.py` language aliases for document titles.
fn document_language(language: &str) -> &str {
    match language {
        "py" => "python",
        "js" => "javascript",
        "ts" => "typescript",
        "" => "text",
        other => other,
    }
}

// ---------------------------------------------------------------------------
// T0537 — disconnect teardown decision
// ---------------------------------------------------------------------------

/// Identity of one in-flight subprocess owned by a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SubprocessId(pub u64);

/// Why a stream ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// The SSE consumer stopped draining (client disconnected).
    Disconnect,
    /// The tool completed normally; the subprocess is already reaped.
    Completed,
    /// A newer send superseded this one.
    Superseded,
    /// The stream failed.
    Error,
}

/// Whether the caller must cancel a subprocess identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TeardownDecision {
    /// Nothing is live; no cancellation is needed.
    None,
    /// Cancel and await this identity before returning.
    Cancel(SubprocessId),
}

/// Tracks subprocess identities so an early exit can never leave an orphan.
///
/// This is the pure half of the Python `try/finally` around the tool-progress
/// drain: the identity is removed **in the same decision that requests the
/// cancellation**, so a caller that follows the decisions cannot leave a live
/// entry behind. Repeating a teardown is harmless (`None`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SubprocessRegistry {
    live: BTreeSet<SubprocessId>,
}

impl SubprocessRegistry {
    /// Registers a subprocess identity; returns `false` if it was already live.
    pub fn track(&mut self, id: SubprocessId) -> bool {
        self.live.insert(id)
    }

    /// Whether `id` is still owned by a live stream.
    #[must_use]
    pub fn is_live(&self, id: SubprocessId) -> bool {
        self.live.contains(&id)
    }

    /// Whether no subprocess identity remains.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.live.is_empty()
    }

    /// Ends one identity. Only an abnormal end requests a cancellation.
    pub fn finish(&mut self, id: SubprocessId, reason: EndReason) -> TeardownDecision {
        if !self.live.remove(&id) {
            return TeardownDecision::None;
        }
        match reason {
            EndReason::Completed => TeardownDecision::None,
            EndReason::Disconnect | EndReason::Superseded | EndReason::Error => {
                TeardownDecision::Cancel(id)
            }
        }
    }

    /// Ends every identity — the generator-close path. The returned decisions
    /// name every identity that was live, and the registry is empty afterwards.
    pub fn teardown_all(&mut self, reason: EndReason) -> Vec<TeardownDecision> {
        let taken = std::mem::take(&mut self.live);
        if reason == EndReason::Completed {
            return Vec::new();
        }
        taken.into_iter().map(TeardownDecision::Cancel).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stray_leading_closer_is_repaired_only_for_a_thinking_model() {
        let decision = think_decision(
            "</think>Here is my answer",
            ThinkCapability::Reasoning,
            true,
        );
        assert_eq!(decision.detection, ThinkDetection::StrayClosingTag);
        assert_eq!(decision.repair, ThinkRepair::PrependOpen);
        assert_eq!(decision.stream_text, "<think></think>Here is my answer");
        assert_eq!(decision.visible, "Here is my answer");

        let plain = think_decision("</think>Here is my answer", ThinkCapability::Plain, true);
        assert_eq!(plain.repair, ThinkRepair::None);
        assert_eq!(plain.detection, ThinkDetection::UnmatchedClosingTag);
        assert_eq!(plain.stream_text, "</think>Here is my answer");

        let later = think_decision("hello </think> there", ThinkCapability::Reasoning, true);
        assert_eq!(later.detection, ThinkDetection::UnmatchedClosingTag);
        assert_eq!(later.repair, ThinkRepair::None);
    }

    #[test]
    fn an_unmatched_closer_is_never_prepended_with_an_opener() {
        for text in ["body </think> tail", "<think>done</think></think>"] {
            let decision = think_decision(text, ThinkCapability::Reasoning, true);
            assert_eq!(decision.repair, ThinkRepair::None, "{text:?}");
            assert!(!decision.stream_text.starts_with("<think><"), "{text:?}");
        }
        // The Python uses `startswith("</think")`, so `</thinking>` is the
        // same repairable shape after leading whitespace and case folding.
        let thinking_spelling = think_decision(" </THINKING> ", ThinkCapability::Reasoning, true);
        assert_eq!(thinking_spelling.repair, ThinkRepair::PrependOpen);
        assert_eq!(thinking_spelling.stream_text, "<think> </THINKING> ");
        let second_delta = think_decision("</think>late", ThinkCapability::Reasoning, false);
        assert_eq!(second_delta.repair, ThinkRepair::None);
    }

    #[test]
    fn thinking_markup_is_detected_without_rewriting_the_source() {
        let decision = think_decision("<thought>why</thought>Answer", ThinkCapability::Plain, true);
        assert_eq!(decision.detection, ThinkDetection::Thinking);
        assert_eq!(decision.repair, ThinkRepair::None);
        assert_eq!(decision.stream_text, "<thought>why</thought>Answer");
        let open = think_decision(
            "reasoning still going <think>step",
            ThinkCapability::Plain,
            true,
        );
        assert_eq!(open.detection, ThinkDetection::Thinking);
        let none = think_decision("A plain answer.", ThinkCapability::Plain, true);
        assert_eq!(none.detection, ThinkDetection::Plain);
        assert_eq!(none.visible, "A plain answer.");
    }

    #[test]
    fn a_latched_session_never_leaves_the_full_render_path() {
        let mut session = RenderSession::default();
        let _ = session.update("first\n\nsecond", MarkerStatus::Absent);
        session.latch_degradation();
        for text in ["first\n\nsecond+", "first\n\nsecond++"] {
            let step = session.update(text, MarkerStatus::Attached);
            assert_eq!(step.freeze, None);
            assert_eq!(step.tail, TailAction::FullRender(text));
            assert_eq!(session.degrade_state(), DegradeState::Latched);
        }
        // Self-heal cannot unlatch either.
        let step = session.update("first\n\nsecond+++", MarkerStatus::Detached);
        assert_eq!(step.tail, TailAction::FullRender("first\n\nsecond+++"));
        assert!(!step.rebuilt);
        assert_eq!(
            session.finalize("first\n\nsecond+++"),
            FinalizeStep {
                freeze: None,
                remove_marker: false,
            }
        );
        assert_eq!(session.degrade_state(), DegradeState::Latched);
    }

    #[test]
    fn zero_prev_length_wraps_no_node() {
        let nodes = [TextNode {
            text: "hello",
            kind: TextKind::Prose,
        }];
        assert_eq!(fade_spans(&nodes, 0), Vec::<FadeSpan>::new());
    }
}
