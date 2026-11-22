//! OpenAI Harmony channel router (Python `src/llm_core.py:280-347`).
//!
//! gpt-oss models emit `<|channel|>analysis|commentary|final` markers around
//! their output. The router keeps analysis/commentary out of the visible
//! answer (they are streamed as thinking) and holds a trailing prefix that
//! might be the start of a split marker, so a marker spanning two chunks is
//! never leaked as text.
//!
//! Hand-rolled scanning keeps this linear and avoids a regex dependency; all
//! markers are ASCII literals.

/// The markers the suffix-hold guard considers.
const MARKERS: [&str; 12] = [
    "<|channel|>analysis",
    "<|channel|>commentary",
    "<|channel|>final",
    "<|start|>assistant",
    "<|start|>system",
    "<|start|>user",
    "<|start|>tool",
    "<|start|>",
    "<|message|>",
    "<|end|>",
    "<|return|>",
    "<|call|>",
];

/// A recognised marker and the channel name it carries, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Marker {
    Channel(&'static str),
    Start,
    Message,
    End,
    Return,
    Call,
}

/// The first marker in `text`, with its byte span.
///
/// Literals are static and ordered longest-first so a prefixed marker such as
/// `<|start|>assistant` wins over bare `<|start|>` without allocating.
fn first_marker(text: &str) -> Option<(usize, usize, Marker)> {
    let bytes = text.as_bytes();
    let mut at = 0;
    while at + 2 <= bytes.len() {
        if bytes[at] != b'<' || bytes[at + 1] != b'|' {
            at += 1;
            continue;
        }
        for (literal, marker) in [
            ("<|channel|>analysis", Marker::Channel("analysis")),
            ("<|channel|>commentary", Marker::Channel("commentary")),
            ("<|channel|>final", Marker::Channel("final")),
            ("<|start|>assistant", Marker::Start),
            ("<|start|>system", Marker::Start),
            ("<|start|>user", Marker::Start),
            ("<|start|>tool", Marker::Start),
            ("<|message|>", Marker::Message),
            ("<|end|>", Marker::End),
            ("<|return|>", Marker::Return),
            ("<|call|>", Marker::Call),
            ("<|start|>", Marker::Start),
        ] {
            if text[at..].starts_with(literal) {
                return Some((at, at + literal.len(), marker));
            }
        }
        at += 1;
    }
    None
}

/// How many trailing *bytes* must be held because they could start a marker.
fn suffix_hold(text: &str) -> usize {
    let max_chars = MARKERS
        .iter()
        .map(|marker| marker.chars().count())
        .max()
        .unwrap_or(0)
        - 1;
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let limit = chars.len().min(max_chars);
    for n in (1..=limit).rev() {
        let start_byte = chars[chars.len() - n].0;
        let suffix = &text[start_byte..];
        if MARKERS.iter().any(|marker| marker.starts_with(suffix)) {
            return text.len() - start_byte;
        }
    }
    0
}

/// One routed fragment: its text and whether it is internal reasoning.
type Part = (String, bool);

/// The router's state across chunks of one stream.
#[derive(Debug, Clone, Default)]
pub struct HarmonyRouter {
    buffer: String,
    seen_harmony: bool,
    channel: Option<String>,
    in_message: bool,
}

impl HarmonyRouter {
    /// An empty router.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one chunk and return the fragments it made available.
    #[must_use]
    pub fn feed(&mut self, text: &str) -> Vec<Part> {
        if text.is_empty() {
            return Vec::new();
        }
        self.buffer.push_str(text);
        self.drain(false)
    }

    /// Drain the router at end of stream, releasing any held suffix.
    #[must_use]
    pub fn flush(&mut self) -> Vec<Part> {
        self.drain(true)
    }

    fn append(&self, out: &mut Vec<Part>, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self.seen_harmony {
            out.push((text.to_owned(), false));
        } else if self.in_message {
            let thinking = self
                .channel
                .as_deref()
                .is_some_and(|c| c == "analysis" || c == "commentary");
            out.push((text.to_owned(), thinking));
        }
    }

    fn handle(&mut self, marker: Marker) {
        self.seen_harmony = true;
        match marker {
            Marker::Channel(name) => {
                self.channel = Some(name.to_owned());
                self.in_message = false;
            }
            Marker::Message => self.in_message = true,
            Marker::End | Marker::Return | Marker::Call => {
                self.in_message = false;
                self.channel = None;
            }
            Marker::Start => self.in_message = false,
        }
    }

    fn drain(&mut self, final_call: bool) -> Vec<Part> {
        let mut out = Vec::new();
        while let Some((start, end, marker)) = first_marker(&self.buffer) {
            let before: String = self.buffer.drain(..start).collect();
            self.append(&mut out, &before);
            let consumed: String = self.buffer.drain(..end - start).collect();
            debug_assert!(consumed.starts_with("<|"));
            self.handle(marker);
        }
        let hold = if final_call {
            0
        } else {
            suffix_hold(&self.buffer)
        };
        let cut = self.buffer.len() - hold;
        let emit: String = self.buffer.drain(..cut).collect();
        self.append(&mut out, &emit);
        out
    }
}

/// Feed every chunk, then flush, returning the routed fragments per call.
#[must_use]
pub fn route(chunks: &[String]) -> Vec<Vec<Part>> {
    let mut router = HarmonyRouter::new();
    let mut out: Vec<Vec<Part>> = chunks.iter().map(|chunk| router.feed(chunk)).collect();
    out.push(router.flush());
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_split_call_marker_is_held_not_leaked() {
        let parts = route(&[
            String::from("<|ca"),
            String::from("ll|>assistant<|message|>hi"),
        ]);
        assert_eq!(parts[0], vec![]);
        assert_eq!(parts[1], vec![(String::from("hi"), false)]);
        assert_eq!(parts[2], vec![]);
    }

    use super::*;

    #[test]
    fn analysis_is_thinking_and_final_is_visible() {
        let chunks = vec![
            String::from("<|channel|>analysis<|message|>secret reasoning<|end|>"),
            String::from("<|channel|>final<|message|>The answer.<|end|>"),
        ];
        assert_eq!(
            route(&chunks),
            vec![
                vec![(String::from("secret reasoning"), true)],
                vec![(String::from("The answer."), false)],
                vec![],
            ]
        );
    }

    #[test]
    fn split_markers_are_held_not_leaked() {
        let chunks = vec![
            String::from("<|chan"),
            String::from("nel|>analysis<|mess"),
            String::from("age|>reason<|end|>"),
        ];
        assert_eq!(
            route(&chunks),
            vec![vec![], vec![], vec![(String::from("reason"), true)], vec![]]
        );
    }

    #[test]
    fn plain_text_passes_through_unchanged() {
        let chunks = vec![String::from("Hello "), String::from("world")];
        assert_eq!(
            route(&chunks),
            vec![
                vec![(String::from("Hello "), false)],
                vec![(String::from("world"), false)],
                vec![],
            ]
        );
    }
}
