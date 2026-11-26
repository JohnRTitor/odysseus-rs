//! Integration tests for the DOM-free streaming renderer decisions.
//!
//! The Python specification is `static/js/streamingRenderer.js` with the
//! structural fuzz in `tests/streaming/invariant.test.mjs`; the teardown case is
//! `tests/test_tool_task_cancelled_on_disconnect.py`. Here a tiny model DOM
//! records the operations a browser caller would perform, so every invariant
//! can be checked without a DOM, a clock or a network.

use {
    odysseus_domain::thinking::strip_thinking,
    odysseus_ui::renderer::{
        AUTO_DOCUMENT_MIN_LINES, AutoDocumentContext, DegradeState, EndReason, FadeSpan,
        MarkerStatus, RenderSession, SubprocessId, SubprocessRegistry, TailAction,
        TeardownDecision, TextKind, TextNode, ThinkCapability, ThinkDetection, ThinkRepair,
        auto_document_decision, fade_spans, fenced_line_count, think_decision,
    },
};

/// A stand-in for the container: frozen nodes precede the marker, live nodes
/// follow it. Every mutation a browser would make is recorded here.
#[derive(Debug, Default)]
struct ModelDom {
    /// Source deltas frozen once, in order.
    frozen: Vec<String>,
    /// Rendered-text lengths observed for each frozen delta.
    frozen_ids: Vec<u64>,
    /// Nodes after the tail marker.
    tail: Vec<String>,
    /// Stable identity of the `<pre>` created for the current open fence.
    fence_node: Option<u64>,
    /// Number of whole-container renders (the degraded path).
    full_renders: usize,
    /// Monotonic id source for stable node identities.
    next_id: u64,
    /// Whether the marker is still a child of the container.
    marker: bool,
}

impl ModelDom {
    fn fresh_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn frozen_text(&self) -> String {
        self.frozen.concat()
    }

    fn apply(&mut self, step: &odysseus_ui::renderer::RenderStep<'_>) {
        if step.rebuilt {
            self.frozen.clear();
            self.frozen_ids.clear();
            self.tail.clear();
            self.fence_node = None;
            self.next_id = 0;
        }
        if let Some(freeze) = step.freeze {
            self.frozen.push(freeze.to_owned());
            let id = self.fresh_id();
            self.frozen_ids.push(id);
            self.tail.clear();
            self.fence_node = None;
        }
        match &step.tail {
            odysseus_ui::renderer::TailAction::Empty => {
                self.tail.clear();
                self.fence_node = None;
            }
            TailAction::Rerender(text) => {
                self.tail.clear();
                self.tail.push((*text).to_owned());
                self.fence_node = None;
            }
            TailAction::AppendCode { new_code, .. } => {
                if self.fence_node.is_none() {
                    self.fence_node = Some(self.fresh_id());
                    self.tail.clear();
                    self.tail.push(String::new());
                }
                let Some(node) = self.tail.first_mut() else {
                    unreachable!("append mode owns a text node");
                };
                node.push_str(new_code);
            }
            TailAction::FullRender(text) => {
                self.frozen.clear();
                self.frozen_ids.clear();
                self.tail.clear();
                self.fence_node = None;
                self.frozen.push((*text).to_owned());
                let id = self.fresh_id();
                self.frozen_ids.push(id);
                self.full_renders += 1;
            }
        }
        if !self.marker || step.rebuilt {
            self.marker = true;
        }
    }

    fn finalize(&mut self, step: &odysseus_ui::renderer::FinalizeStep<'_>) {
        if let Some(freeze) = step.freeze {
            self.frozen.push(freeze.to_owned());
            let id = self.fresh_id();
            self.frozen_ids.push(id);
        }
        self.tail.clear();
        self.fence_node = None;
        if step.remove_marker {
            self.marker = false;
        }
    }
}

// -- Invariant 1: frozen blocks are never re-rendered ------------------------

#[test]
fn frozen_blocks_are_emitted_once_and_never_reappear_in_the_tail() {
    let mut session = RenderSession::default();
    let mut dom = ModelDom::default();

    let first = "First paragraph.\n\n";
    let step = session.update("First paragraph.\n\nSecond growth", MarkerStatus::Absent);
    assert_eq!(step.freeze, Some(first));
    assert_eq!(step.tail, TailAction::Rerender("Second growth"));
    dom.apply(&step);

    for suffix in [
        "Second growing",
        "Second growing more",
        "Second grown fully",
    ] {
        let full = format!("{first}{suffix}");
        let step = session.update(&full, MarkerStatus::Attached);
        assert_eq!(step.freeze, None, "a frozen block was re-frozen: {full:?}");
        match step.tail {
            TailAction::Rerender(tail) => {
                assert!(
                    !tail.contains("First paragraph"),
                    "full-buffer rerender: {tail:?}"
                );
                assert_eq!(tail, suffix);
            }
            other => unreachable!("unexpected tail action in prose: {other:?}"),
        }
        dom.apply(&step);
    }

    let full = format!("{first}Second grown fully End");
    let step = session.finalize(&full);
    assert_eq!(step.freeze, Some("Second grown fully End"));
    dom.finalize(&step);
    assert_eq!(dom.frozen_ids.len(), 2);
    assert_eq!(dom.frozen_text(), full);
}

#[test]
fn a_fence_is_frozen_once_and_not_reparsed_while_it_closes() {
    let mut session = RenderSession::default();
    let mut dom = ModelDom::default();
    let prefix = "Intro.\n\n";

    let first_text = format!("{prefix}```rust\nfn main() {{}}");
    let step = session.update(&first_text, MarkerStatus::Absent);
    assert_eq!(step.freeze, Some(prefix));
    assert!(matches!(step.tail, TailAction::AppendCode { .. }));
    dom.apply(&step);
    let pre_id = dom.fence_node.expect("stable pre was created");

    let mut text = format!("{prefix}```rust\nfn main() {{}}");
    for extra in ["\nlet x = 1;", "\nlet y = 2;", "\nlet z = 3;"] {
        text.push_str(extra);
        let step = session.update(&text, MarkerStatus::Attached);
        assert_eq!(step.freeze, None);
        let TailAction::AppendCode { lang, new_code } = step.tail else {
            unreachable!("open fence must stay in append mode: {:?}", step.tail);
        };
        assert_eq!(lang, "rust");
        assert_eq!(new_code, extra);
        dom.apply(&step);
        assert_eq!(dom.fence_node, Some(pre_id), "the <pre> identity changed");
    }

    // Closing the fence freezes the code once; it is never re-parsed as prose.
    text.push_str("\n```");
    text.push_str("\n\nAfter.");
    let step = session.update(&text, MarkerStatus::Attached);
    assert_eq!(
        step.freeze,
        Some("```rust\nfn main() {}\nlet x = 1;\nlet y = 2;\nlet z = 3;\n```\n\n")
    );
    dom.apply(&step);
    assert_eq!(
        dom.frozen_text(),
        text[..text.len() - "After.".len()].to_owned()
    );
}

// -- Invariant 2: token-new wraps only newly committed text ------------------

#[test]
fn fade_spans_start_at_the_previous_length_not_at_zero() {
    let nodes = [TextNode {
        text: "abcdefghij",
        kind: TextKind::Prose,
    }];
    assert_eq!(fade_spans(&nodes, 4), vec![FadeSpan { node: 0, start: 4 }]);
    assert_eq!(fade_spans(&nodes, 10), Vec::<FadeSpan>::new());
    assert_eq!(fade_spans(&nodes, 11), Vec::<FadeSpan>::new());
}

#[test]
fn fade_spans_skip_code_and_thinking_but_still_count_their_length() {
    let nodes = [
        TextNode {
            text: "old prose ",
            kind: TextKind::Prose,
        },
        TextNode {
            text: "code1234",
            kind: TextKind::Code,
        },
        TextNode {
            text: "thinking9999",
            kind: TextKind::Thinking,
        },
        TextNode {
            text: "new prose tail",
            kind: TextKind::Prose,
        },
    ];
    // Nodes 0-2 hold 30 bytes. When the boundary falls inside a skipped node
    // (20 or 24 bytes), every later prose byte is new: start stays 0, exactly
    // as the JS walk's negative `splitAt` collapses to 0.
    assert_eq!(fade_spans(&nodes, 20), vec![FadeSpan { node: 3, start: 0 }]);
    assert_eq!(fade_spans(&nodes, 24), vec![FadeSpan { node: 3, start: 0 }]);
}

#[test]
fn fade_spans_never_split_a_multibyte_character() {
    let nodes = [TextNode {
        text: "αβγδ",
        kind: TextKind::Prose,
    }];
    // Byte 3 is inside `γ`; the span must start at the next boundary (byte 4).
    assert_eq!(fade_spans(&nodes, 3), vec![FadeSpan { node: 0, start: 4 }]);
}

#[test]
fn every_rerender_step_reports_the_rendered_length_as_the_fade_boundary() {
    let mut session = RenderSession::default();
    let step = session.update("a single growing paragraph", MarkerStatus::Absent);
    let TailAction::Rerender(tail) = step.tail else {
        unreachable!("expected prose tail: {:?}", step.tail);
    };
    assert_eq!(step.fade_from, 0);
    // The caller renders the tail and reports its rendered-text length.
    session.note_tail_rendered(tail.len());

    let next = session.update(
        "a single growing paragraph now longer",
        MarkerStatus::Attached,
    );
    assert_eq!(next.fade_from, "a single growing paragraph".len());
    let TailAction::Rerender(tail) = next.tail else {
        unreachable!("expected prose tail: {:?}", next.tail);
    };
    let nodes = [TextNode {
        text: tail,
        kind: TextKind::Prose,
    }];
    let spans = fade_spans(&nodes, next.fade_from);
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].start, next.fade_from);
    assert_eq!(&tail[spans[0].start..], " now longer");
}

// -- Invariant 3: degradation latch never un-trips ---------------------------

#[test]
fn degradation_latch_is_one_way_across_updates_and_finalize() {
    let mut session = RenderSession::default();
    assert_eq!(session.degrade_state(), DegradeState::Active);
    let _ = session.update("one\n\ntwo", MarkerStatus::Absent);
    session.latch_degradation();
    assert_eq!(session.degrade_state(), DegradeState::Latched);

    for text in ["one\n\ntwo A", "one\n\ntwo AB", "one\n\ntwo ABC"] {
        let step = session.update(text, MarkerStatus::Attached);
        assert_eq!(step.tail, TailAction::FullRender(text));
        assert_eq!(step.freeze, None);
        assert_eq!(session.degrade_state(), DegradeState::Latched);
    }
    // A DOM replacement cannot reset the latch; it only reports no rebuild.
    let step = session.update("one\n\ntwo ABCD", MarkerStatus::Detached);
    assert!(!step.rebuilt);
    assert_eq!(step.tail, TailAction::FullRender("one\n\ntwo ABCD"));
    let end = session.finalize("one\n\ntwo ABCD");
    assert_eq!(end.freeze, None);
    assert!(!end.remove_marker);
    assert_eq!(session.degrade_state(), DegradeState::Latched);
}

// -- Invariant 4: stray closing tag repaired, other closers not --------------

#[test]
fn only_a_first_delta_stray_closer_gets_a_synthetic_opener() {
    let repaired = think_decision("</think>Answer", ThinkCapability::Reasoning, true);
    assert_eq!(repaired.detection, ThinkDetection::StrayClosingTag);
    assert_eq!(repaired.repair, ThinkRepair::PrependOpen);
    assert_eq!(repaired.stream_text, "<think></think>Answer");
    assert_eq!(repaired.visible, "Answer");

    for text in [
        "</think>Answer",
        "text </think> tail",
        "<think>done</think></think>",
    ] {
        let decision = think_decision(text, ThinkCapability::Reasoning, false);
        assert_eq!(decision.repair, ThinkRepair::None, "{text:?}");
        assert_eq!(decision.stream_text.as_ref(), text);
    }
    let plain = think_decision("</think>Answer", ThinkCapability::Plain, true);
    assert_eq!(plain.detection, ThinkDetection::UnmatchedClosingTag);
    assert_eq!(plain.repair, ThinkRepair::None);
    assert_eq!(plain.stream_text, "</think>Answer");
    assert_eq!(plain.visible, strip_thinking("</think>Answer"));

    // A closer that is not at the start is not the repair shape even when it
    // arrives in the very first delta.
    for text in ["hello </think> there", "<think>done</think></think>"] {
        let mid = think_decision(text, ThinkCapability::Reasoning, true);
        assert_eq!(mid.repair, ThinkRepair::None, "{text:?}");
        assert_eq!(mid.stream_text.as_ref(), text);
    }
}

#[test]
fn the_domain_stripper_is_the_visible_text_oracle() {
    for text in [
        "<think>why</think>Answer",
        "<thought>why</thought>Answer",
        "</think>Answer",
        "no markup at all",
        "<think>unclosed reasoning",
    ] {
        let decision = think_decision(text, ThinkCapability::Plain, true);
        assert_eq!(decision.visible, strip_thinking(text), "{text:?}");
    }
    let vendor = think_decision(
        "<|channel>thought\nwhy<channel|>Answer",
        ThinkCapability::Plain,
        true,
    );
    assert_eq!(
        vendor.visible,
        strip_thinking("<|channel>thought\nwhy<channel|>Answer")
    );
    assert_eq!(vendor.detection, ThinkDetection::Thinking);
}

// -- Invariant 5: the auto-document threshold is exactly 30 ------------------

#[test]
fn auto_document_fires_at_exactly_thirty_fenced_newlines() {
    let context = AutoDocumentContext {
        has_document_tool: false,
        document_tools_disabled: false,
        has_session: true,
    };
    let no_tool = |_lang: &str| false;
    // Python counts NEWLINES, not lines: 30 physical lines = 29 newlines.
    for lines in [1, 28, AUTO_DOCUMENT_MIN_LINES] {
        let body = (1..=lines)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(fenced_line_count(&body), lines - 1);
        let text = format!("Here:\n\n```rust\n{body}\n```\n\nafter");
        assert_eq!(
            auto_document_decision(&text, context, no_tool),
            None,
            "lines={lines}"
        );
    }
    for lines in [AUTO_DOCUMENT_MIN_LINES + 1, AUTO_DOCUMENT_MIN_LINES + 2, 80] {
        let body = (1..=lines)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!("Here:\n\n```rust\n{body}\n```\n\nafter");
        let found = auto_document_decision(&text, context, no_tool).expect("lines={lines}");
        assert_eq!(found.language, "rust");
        assert_eq!(found.title, "Code (rust)");
        assert_eq!(found.body, body);
    }
    // 30 lines = 29 newlines (below); 31 lines = 30 newlines (at threshold).
    let thirty_lines = (1..=30)
        .map(|n| format!("l{n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let below = format!("```text\n{thirty_lines}\n\n```");
    assert_eq!(fenced_line_count(&thirty_lines), 29);
    assert_eq!(auto_document_decision(&below, context, no_tool), None);
    let thirty_one = format!("{thirty_lines}\nl31");
    let at = format!("```text\n{thirty_one}\n\n```");
    assert_eq!(fenced_line_count(&thirty_one), 30);
    assert!(auto_document_decision(&at, context, no_tool).is_some());
}

#[test]
fn auto_document_honours_gates_tool_tags_and_language_aliases() {
    let body = (1..=31)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let open = AutoDocumentContext {
        has_document_tool: false,
        document_tools_disabled: false,
        has_session: true,
    };
    let text = format!("```js\n{body}\n```");
    let found = auto_document_decision(&text, open, |_| false).expect("js fence");
    assert_eq!(found.title, "Code (javascript)");
    assert_eq!(found.language, "js");
    for (tag, title) in [
        ("py", "Code (python)"),
        ("ts", "Code (typescript)"),
        ("", "Code (text)"),
        ("sql", "Code (sql)"),
    ] {
        let text = format!("```{tag}\n{body}\n```");
        let found = auto_document_decision(&text, open, |_| false).expect("fence");
        assert_eq!(found.title, title);
    }
    // A tool language is already handled elsewhere.
    assert_eq!(
        auto_document_decision(&format!("```bash\n{body}\n```"), open, |lang| lang
            == "bash"),
        None
    );
    for blocked in [
        AutoDocumentContext {
            has_document_tool: true,
            ..open
        },
        AutoDocumentContext {
            document_tools_disabled: true,
            ..open
        },
        AutoDocumentContext {
            has_session: false,
            ..open
        },
    ] {
        assert_eq!(auto_document_decision(&text, blocked, |_| false), None);
    }
    // An unterminated fence cannot be a completed document.
    assert_eq!(
        auto_document_decision(&format!("```rust\n{body}"), open, |_| false),
        None
    );
    // Python lowercases the tag: uppercase PY/JS/TS must map to the same
    // titles as their lowercase spellings (critic finding).
    for (tag, title) in [
        ("PY", "Code (python)"),
        ("JS", "Code (javascript)"),
        ("TS", "Code (typescript)"),
    ] {
        let text = format!("```{tag}\n{body}\n```");
        let found =
            auto_document_decision(&text, open, |_| false).expect("uppercase tag still eligible");
        assert_eq!(found.language, tag.to_ascii_lowercase());
        assert_eq!(found.title, title);
    }
    // An uppercase BASH must still be recognised as a tool fence.
    assert_eq!(
        auto_document_decision(&format!("```BASH\n{body}\n```"), open, |lang| lang
            == "bash"),
        None
    );
    // The first eligible fence wins, and an earlier short one is skipped.
    let two = format!("```rust\nshort\n```\n\n```ts\n{body}\n```");
    let found = auto_document_decision(&two, open, |_| false).expect("second fence");
    assert_eq!(found.language, "ts");
}

// -- Invariant 6: disconnect tears down every subprocess identity ------------

#[test]
fn disconnect_cancels_every_live_identity_and_leaves_no_orphan() {
    let mut registry = SubprocessRegistry::default();
    for id in [1, 2, 3] {
        assert!(registry.track(SubprocessId(id)));
    }
    assert!(!registry.track(SubprocessId(2)));

    let mut decisions = registry.teardown_all(EndReason::Disconnect);
    decisions.sort_unstable();
    assert_eq!(
        decisions,
        vec![
            TeardownDecision::Cancel(SubprocessId(1)),
            TeardownDecision::Cancel(SubprocessId(2)),
            TeardownDecision::Cancel(SubprocessId(3)),
        ]
    );
    assert!(registry.is_empty());
    for id in [1, 2, 3] {
        assert!(!registry.is_live(SubprocessId(id)), "orphan {id}");
    }
    // A second teardown cannot double-cancel an already reaped identity.
    assert_eq!(
        registry.teardown_all(EndReason::Disconnect),
        Vec::<TeardownDecision>::new()
    );
}

#[test]
fn a_normal_completion_reaps_the_identity_without_a_cancellation() {
    let mut registry = SubprocessRegistry::default();
    registry.track(SubprocessId(7));
    assert_eq!(
        registry.finish(SubprocessId(7), EndReason::Completed),
        TeardownDecision::None
    );
    assert!(registry.is_empty());
    assert_eq!(
        registry.finish(SubprocessId(7), EndReason::Disconnect),
        TeardownDecision::None
    );

    registry.track(SubprocessId(8));
    assert_eq!(
        registry.finish(SubprocessId(8), EndReason::Disconnect),
        TeardownDecision::Cancel(SubprocessId(8))
    );
    assert!(registry.is_empty());

    registry.track(SubprocessId(9));
    assert_eq!(
        registry.finish(SubprocessId(9), EndReason::Superseded),
        TeardownDecision::Cancel(SubprocessId(9))
    );
    registry.track(SubprocessId(10));
    assert_eq!(
        registry.finish(SubprocessId(10), EndReason::Error),
        TeardownDecision::Cancel(SubprocessId(10))
    );
    assert!(registry.is_empty());
}

// -- Invariant family T0536: bounded, one-pass decisions under a fuzz --------

/// One byte per character boundary: the harshest legal prefix sequence.
fn char_chunks(text: &str) -> Vec<usize> {
    let mut previous = 0;
    let mut lengths = Vec::new();
    for boundary in (1..=text.len()).filter(|at| text.is_char_boundary(*at)) {
        lengths.push(boundary - previous);
        previous = boundary;
    }
    lengths
}

/// Deterministic chunking, so the fuzz is reproducible without a clock or RNG seed.
fn chunks(text: &str, seed: u64) -> Vec<usize> {
    let boundaries = (0..=text.len())
        .filter(|at| text.is_char_boundary(*at))
        .collect::<Vec<_>>();
    let mut state = seed | 1;
    let mut lengths = Vec::new();
    let mut previous = 0;
    for boundary in boundaries.into_iter().skip(1) {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        if state.is_multiple_of(3) || boundary == text.len() {
            lengths.push(boundary - previous);
            previous = boundary;
        }
    }
    if lengths.is_empty() {
        vec![text.len()]
    } else {
        lengths
    }
}

fn drive(text: &str, chunks: &[usize]) -> ModelDom {
    let mut session = RenderSession::default();
    let mut dom = ModelDom::default();
    let mut consumed = 0;
    for (index, size) in chunks.iter().enumerate() {
        consumed += size;
        let prefix = &text[..consumed];
        let committed_before = session.committed_len();
        let frozen_before = dom.frozen_text().len();
        assert_eq!(committed_before, frozen_before);

        let marker = if index == 0 {
            MarkerStatus::Absent
        } else {
            MarkerStatus::Attached
        };
        let step = session.update(prefix, marker);
        // The source tail is what the one-pass scans inspect. In append mode
        // only `new_code` is appended, but the open fence was still inspected
        // to decide that, so the source tail length is the right measure.
        let tail_source_len = prefix.len() - session.committed_len();
        let delta = step.freeze.map_or(0, str::len);
        // A step inspects the newly committed delta and the live tail only.
        // It never scans the already-frozen prefix.
        assert_eq!(
            step.scanned_bytes,
            delta + tail_source_len,
            "a step scanned the frozen prefix at prefix {consumed}"
        );
        assert!(step.scanned_bytes <= prefix.len());
        if let Some(freeze) = step.freeze {
            assert_eq!(
                &prefix[committed_before..committed_before + freeze.len()],
                freeze
            );
        }
        dom.apply(&step);
        assert_eq!(session.committed_len(), dom.frozen_text().len());
        assert_eq!(dom.frozen_ids.len(), dom.frozen.len());

        if let TailAction::Rerender(tail) = step.tail {
            session.note_tail_rendered(tail.len());
        }
    }

    // Finish: no live tail node may remain after the marker is flattened.
    let end = session.finalize(text);
    if let Some(rest) = end.freeze {
        assert_eq!(rest, &text[session.committed_len() - rest.len()..]);
    }
    dom.finalize(&end);
    assert!(dom.tail.is_empty(), "orphaned tail nodes after finalize");
    assert_eq!(dom.frozen_text(), text);
    assert_eq!(dom.full_renders, 0);
    dom
}

#[test]
fn token_by_token_streaming_of_the_corpus_keeps_the_structural_invariant() {
    const CORPUS: &[&str] = &[
        "Just a single sentence of text.",
        "First paragraph here.\n\nSecond paragraph here.",
        "Alpha block.\n\nBravo block.\n\nCharlie block.",
        "# Title\n\nIntro line.\n\n## Section\n\nBody text.",
        "- one\n- two\n- three\n\ndone",
        "Data:\n\n| A | B |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n\nafter table",
        "Run this:\n\n```python\nprint(\"hi\")\nfor i in range(3):\n    print(i)\n```\n\nThat prints numbers.",
        "```js\nconst a = 1;\n\nconst b = 2;\n```\n\nafter the code",
        "```\nfirst block\n```\n\n```\nsecond block\n```\n\ntail",
        "<think>reasoning here</think>\n\nThe answer follows.\n\nFinal words.",
        "A paragraph with a snowman ☃ and more text.\n\nA second one.",
    ];
    for text in CORPUS {
        // Character-by-character is the harshest chunking and the JS fuzz's
        // first mode. The seeded chunkings are the whitespace-ish mode.
        drive(text, &char_chunks(text));
        for seed in [1, 7, 42, 1024] {
            drive(text, &chunks(text, seed));
        }
    }
}

#[test]
fn a_self_heal_rebuild_discards_stale_nodes_once_then_resumes_incrementally() {
    let mut session = RenderSession::default();
    let mut dom = ModelDom::default();
    let step = session.update("one\n\ntwo", MarkerStatus::Absent);
    assert!(step.rebuilt);
    dom.apply(&step);

    // Something else replaced the container's children and removed the marker.
    dom.marker = false;
    dom.tail.push("foreign content".to_owned());
    let rebuilt = session.update("one\n\ntwo three", MarkerStatus::Detached);
    assert!(rebuilt.rebuilt);
    assert_eq!(rebuilt.freeze, Some("one\n\n"));
    dom.apply(&rebuilt);
    assert_eq!(dom.frozen_text(), "one\n\n");
    assert_eq!(dom.tail, vec!["two three".to_owned()]);

    let next = session.update("one\n\ntwo three four", MarkerStatus::Attached);
    assert!(!next.rebuilt);
    assert_eq!(next.freeze, None);
    dom.apply(&next);
    assert_eq!(
        dom.tail.len(),
        1,
        "tail nodes accumulated instead of being replaced"
    );
    assert_eq!(dom.frozen_ids.len(), 1, "a frozen node was rendered twice");
}
