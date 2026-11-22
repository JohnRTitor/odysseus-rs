//! Degenerate-stream guard (Python `src/llm_core.py:357-422`).
//!
//! Some self-hosted models fail by repeating one token forever. Left alone
//! they flood the UI, burn context and waste GPU time. The guard is
//! deliberately conservative: a long same-token run, a strongly dominant
//! token in the recent window, or many repeats of the same four-gram.
//!
//! The tokeniser is the source's `[A-Za-z0-9_\u0370-\u03ff\u0400-\u04ff]+`,
//! hand-rolled so no regex dependency enters the workspace.

use std::collections::HashMap;

use crate::stream::shared::guard_error;

/// A word character under the source's tokeniser.
fn is_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || ch == '_'
        || ('\u{0370}'..='\u{03ff}').contains(&ch)
        || ('\u{0400}'..='\u{04ff}').contains(&ch)
}

fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if is_word_char(ch) {
            current.push(ch);
        } else if !current.is_empty() {
            if current.chars().count() >= 2 {
                out.push(current.to_lowercase());
            }
            current.clear();
        }
    }
    if current.chars().count() >= 2 {
        out.push(current.to_lowercase());
    }
    out
}

/// The state machine across chunks of one generation.
#[derive(Debug, Clone)]
pub struct DegenerateGuard {
    model: String,
    last_token: String,
    same_run: usize,
    recent: Vec<String>,
    total_chars: usize,
}

impl DegenerateGuard {
    /// A guard labelled with the model it is watching.
    #[must_use]
    pub fn new(model: &str) -> Self {
        Self {
            model: if model.is_empty() {
                String::from("model")
            } else {
                model.to_owned()
            },
            last_token: String::new(),
            same_run: 0,
            recent: Vec::new(),
            total_chars: 0,
        }
    }

    /// Feed one chunk; returns an error frame when generation should stop.
    #[must_use]
    pub fn check(&mut self, text: &str) -> Option<String> {
        if text.is_empty() {
            return None;
        }
        self.total_chars += text.chars().count();
        let tokens = words(text);
        if tokens.is_empty() {
            return None;
        }
        for token in tokens {
            if token == self.last_token {
                self.same_run += 1;
            } else {
                self.last_token.clone_from(&token);
                self.same_run = 1;
            }
            self.recent.push(token);
            if self.recent.len() > 96 {
                let from = self.recent.len() - 96;
                self.recent.drain(..from);
            }
        }

        let reason = self.reason()?;
        let message = format!(
            "Stopped generation: {} started repeating tokens ({reason}). Try a different model or lower temperature.",
            self.model
        );
        Some(guard_error(&message))
    }

    fn reason(&self) -> Option<String> {
        if self.same_run >= 28 && self.total_chars >= 100 {
            return Some(format!(
                "repeated '{}' {} times",
                self.last_token, self.same_run
            ));
        }
        if self.recent.len() >= 72 {
            let (top, count) = most_common(&self.recent)?;
            // `count / len >= 0.78` as an exact integer comparison: both
            // sides are small (at most 96), so no precision is lost.
            if count >= 60 && count * 100 >= self.recent.len() * 78 {
                return Some(format!(
                    "repeated '{top}' {}/{} recent tokens",
                    count,
                    self.recent.len()
                ));
            }
        }
        if self.recent.len() >= 80 {
            let grams: Vec<[&str; 4]> = (0..self.recent.len() - 3)
                .map(|i| {
                    [
                        self.recent[i].as_str(),
                        self.recent[i + 1].as_str(),
                        self.recent[i + 2].as_str(),
                        self.recent[i + 3].as_str(),
                    ]
                })
                .collect();
            if let Some((gram, count)) = most_common(&grams)
                && count >= 10
            {
                return Some(format!(
                    "repeated phrase '{}' {count} times",
                    gram.join(" ")
                ));
            }
        }
        None
    }
}

/// Python's `max(set(items), key=items.count)`: the most frequent item. Ties
/// are broken by first occurrence, which keeps the decision deterministic.
fn most_common<T: Eq + std::hash::Hash + Clone>(items: &[T]) -> Option<(T, usize)> {
    let mut counts: HashMap<T, usize> = HashMap::new();
    for item in items.iter().cloned() {
        *counts.entry(item).or_default() += 1;
    }
    items
        .iter()
        .cloned()
        .map(|item| {
            let count = counts[&item];
            (item, count)
        })
        .max_by_key(|(_, count)| *count)
}

/// Run one guard over a sequence of chunks, returning one result each.
#[must_use]
pub fn checks(model: &str, chunks: &[String]) -> Vec<Option<String>> {
    let mut guard = DegenerateGuard::new(model);
    chunks.iter().map(|chunk| guard.check(chunk)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fires_on_a_long_same_token_run() {
        assert!(
            checks("looping-model", &["repeat ".repeat(100)])
                .into_iter()
                .flatten()
                .next()
                .is_some()
        );
    }

    #[test]
    fn does_not_fire_on_short_or_normal_text() {
        assert!(
            checks("m", &[String::new()])
                .into_iter()
                .flatten()
                .next()
                .is_none()
        );
        assert!(
            checks("m", &["repeat ".repeat(27)])
                .into_iter()
                .flatten()
                .next()
                .is_none()
        );
        assert!(
            checks("m", &["The quick brown fox jumps. ".repeat(3)])
                .into_iter()
                .flatten()
                .next()
                .is_none()
        );
    }

    #[test]
    fn guard_error_is_not_fallback_eligible() {
        let frame = checks("m", &["repeat ".repeat(100)])
            .into_iter()
            .flatten()
            .next()
            .unwrap_or_default();
        assert!(frame.contains("\"fallback_eligible\": false"));
        assert!(frame.starts_with("event: error\ndata: "));
    }
}
