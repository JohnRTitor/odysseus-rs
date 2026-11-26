//! Pure helpers for personal-document RAG, ported from `odysseus/src/rag_vector.py`.
//!
//! `SOURCE_MAPPING.md` §3.4 maps `rag_vector.py` (and `personal_docs.py`) here.
//! The Python class mixed three unrelated concerns in one file: document-id
//! derivation, path rewriting, chunking/scoring, and ChromaDB I/O. This module
//! owns the pure, side-effect-free half. The persistence half lives in
//! `odysseus_store::vectors::VectorStore`, whose `vec0` tables are owner-scoped
//! and whose embeddings are injected by the caller.
//!
//! # Dependency boundary
//!
//! `odysseus-services` currently declares no external crates, so everything
//! here is `std`-only. SHA-256 is the same FIPS 180-4 implementation already
//! used by `odysseus-llm` and `odysseus-agent`; it is not a placeholder and is
//! checked against the published vectors below. Callers that need the index
//! itself wire these helpers to `odysseus-store` at the composition root.
//!
//! # No fabricated embeddings and no relevance threshold
//!
//! This module never produces an embedding. A document id is derived from the
//! *text*, not from an embedding, and search scores are computed from a
//! distance supplied by the index. No distance is treated as "similar enough":
//! that threshold is the gated golden-set task F118 and has no validated
//! default here, exactly as in `odysseus-store::vectors`.

use std::{
    collections::{HashMap, HashSet},
    hash::BuildHasher,
};

/// Default chunk length used by `personal_docs.split_chunks` (`CHUNK_SIZE`).
pub const DEFAULT_CHUNK_SIZE: usize = 1000;
/// Default overlap used by `personal_docs.split_chunks` (`CHUNK_OVERLAP`).
pub const DEFAULT_CHUNK_OVERLAP: usize = 200;

/// Hybrid search weight for the vector component, from `rag_vector.py`.
const VECTOR_WEIGHT: f64 = 0.7;
/// Hybrid search weight for the keyword component, from `rag_vector.py`.
const KEYWORD_WEIGHT: f64 = 0.3;

/// The SHA-256 round constants (FIPS 180-4).
const ROUND_CONSTANTS: [u32; 64] = [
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

/// The SHA-256 initial state (FIPS 180-4).
const INITIAL_STATE: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

/// Lowercase hex encoding of a digest.
fn to_hex(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push(HEX[usize::from(*byte >> 4)] as char);
        out.push(HEX[usize::from(*byte & 0x0f)] as char);
    }
    out
}

/// The FIPS 180-4 SHA-256 digest of `data`.
///
/// Verified against the published vectors and against `hashlib.sha256`, which
/// is the exact function the Python source calls.
fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state = INITIAL_STATE;
    let (blocks, remainder) = data.as_chunks::<64>();
    for block in blocks {
        compress(&mut state, block);
    }

    let mut tail = [0u8; 128];
    tail[..remainder.len()].copy_from_slice(remainder);
    tail[remainder.len()] = 0x80;
    let padded_len = if remainder.len() + 9 <= 64 { 64 } else { 128 };
    let bit_len = (data.len() as u64).wrapping_mul(8);
    tail[padded_len - 8..padded_len].copy_from_slice(&bit_len.to_be_bytes());

    compress(&mut state, &tail[..64]);
    if padded_len == 128 {
        compress(&mut state, &tail[64..128]);
    }

    let mut digest = [0u8; 32];
    for (index, word) in state.iter().enumerate() {
        digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

/// One SHA-256 compression round over a 64-byte block.
///
/// The single-letter names follow the FIPS 180-4 specification.
#[expect(
    clippy::many_single_char_names,
    reason = "a, b, c, d, e, f, g and h are the round variables named by FIPS 180-4"
)]
fn compress(state: &mut [u32; 8], block: &[u8]) {
    let mut schedule = [0u32; 64];
    for (index, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
        schedule[index] = u32::from_be_bytes(*chunk);
    }
    for index in 16..64 {
        let previous = schedule[index - 15];
        let recent = schedule[index - 2];
        let s0 = previous.rotate_right(7) ^ previous.rotate_right(18) ^ (previous >> 3);
        let s1 = recent.rotate_right(17) ^ recent.rotate_right(19) ^ (recent >> 10);
        schedule[index] = schedule[index - 16]
            .wrapping_add(s0)
            .wrapping_add(schedule[index - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for index in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let choose = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(choose)
            .wrapping_add(ROUND_CONSTANTS[index])
            .wrapping_add(schedule[index]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let majority = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(majority);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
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

/// Derives the deterministic id of a document chunk.
///
/// Exact port of `_generate_doc_id`. When `owner` is empty the id is the legacy
/// text-only one so the unowned/base index keeps its existing ids; otherwise a
/// NUL-separated owner prefix makes byte-identical chunks distinct per owner.
/// The digest is truncated to 16 hex characters exactly as the Python does.
///
/// No embedding is involved: this hash is an identifier, not a semantic vector.
#[must_use]
pub fn generate_doc_id(text: &str, owner: &str) -> String {
    let key = if owner.is_empty() {
        text.to_owned()
    } else {
        format!("{owner}\0{text}")
    };
    let digest = to_hex(&sha256(key.as_bytes()));
    format!("doc_{}", &digest[..16])
}

/// Lexically normalises a POSIX path the way `posixpath.normpath` does.
///
/// Repeated separators and `.` components collapse; `..` pops the previous
/// component, except at the root of an absolute path. Symlinks are never
/// resolved — this matches `os.path.abspath`, not `Path::canonicalize`.
fn lexical_normpath(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut components: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if components.last().is_some_and(|previous| *previous != "..") {
                    components.pop();
                } else if !absolute {
                    components.push("..");
                }
            }
            other => components.push(other),
        }
    }
    let mut out = String::new();
    if absolute {
        out.push('/');
    }
    out.push_str(&components.join("/"));
    if out.is_empty() {
        out.push('.');
    }
    out
}

/// Absolute, lexically normalised form of `value`.
///
/// Falls back to the input when the current directory cannot be read, which
/// keeps the helper total; callers pass absolute paths in practice.
fn abspath(value: &str) -> String {
    if value.starts_with('/') {
        return lexical_normpath(value);
    }
    match std::env::current_dir() {
        Ok(cwd) => lexical_normpath(&format!("{}/{value}", cwd.display())),
        Err(_source) => lexical_normpath(value),
    }
}

/// Rewrites a stored path after an owner rename.
///
/// Exact port of `_rewrite_owner_path`. `path_map` keys are absolute paths and
/// are looked up directly (the Python `rename_owner` normalises them before
/// calling this helper); `path_prefixes` are raw prefixes normalised here. An
/// exact source-path mapping wins before prefix rules, and prefix matching is
/// done on a directory boundary so `/docs` never rewrites `/docs2`.
#[must_use]
pub fn rewrite_owner_path<S: BuildHasher>(
    value: &str,
    path_map: &HashMap<String, String, S>,
    path_prefixes: &[(String, String)],
) -> String {
    if value.is_empty() {
        return value.to_owned();
    }
    let abs_value = abspath(value);
    if let Some(mapped) = path_map.get(&abs_value) {
        return mapped.clone();
    }
    for (old_prefix, new_prefix) in path_prefixes {
        let old_abs = abspath(old_prefix);
        let new_abs = abspath(new_prefix);
        if abs_value == old_abs {
            return new_abs;
        }
        let boundary = format!("{old_abs}/");
        if abs_value.starts_with(&boundary) {
            let mut rewritten = new_abs;
            rewritten.push_str(&abs_value[old_abs.len()..]);
            return rewritten;
        }
    }
    value.to_owned()
}

/// Whether `source` is `directory` itself or sits beneath it.
///
/// This is the Python `remove_directory` boundary rule: `source == directory`
/// or `source` starts with `directory + os.sep`. Both arguments are
/// abspath-normalised so callers may pass relative paths. No other path is
/// touched — a plain substring match would over-delete `/docs2` when removing
/// `/docs`.
#[must_use]
pub fn is_under_directory(source: &str, directory: &str) -> bool {
    let source_abs = abspath(source);
    let directory_abs = abspath(directory);
    source_abs == directory_abs || source_abs.starts_with(&format!("{directory_abs}/"))
}

/// Rounds to four decimal places, matching the Python `round(x, 4)` calls used
/// for search result presentation.
fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

/// Components of the hybrid score reported for one search result.
#[derive(Debug, Clone, Copy, PartialEq)]
#[must_use]
pub struct HybridScore {
    /// The index distance, rounded to four decimals.
    pub distance: f64,
    /// Weighted vector/keyword similarity, rounded to four decimals.
    pub similarity: f64,
    /// `1 - distance`, rounded to four decimals.
    pub vector_similarity: f64,
    /// Fraction of query words present in the document, rounded to four decimals.
    pub keyword_score: f64,
}

/// Computes the hybrid search score from an index distance and two texts.
///
/// Mirrors the scoring in `VectorRAG.search`: `vector_sim = 1 - distance`,
/// `keyword_score = |query_words ∩ doc_words| / |query_words|`, and
/// `similarity = 0.7 * vector_sim + 0.3 * keyword_score`. Words are
/// whitespace-separated and compared case-insensitively. No threshold is
/// applied here; the caller receives the score and decides what to do with it.
pub fn hybrid_score(distance: f64, document: &str, query: &str) -> HybridScore {
    let query_words: HashSet<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let document_words: HashSet<String> =
        document.split_whitespace().map(str::to_lowercase).collect();
    let overlap = query_words.intersection(&document_words).count();
    #[expect(
        clippy::cast_precision_loss,
        reason = "word counts are bounded by the text length; an f64 mantissa is far wider than any realistic count"
    )]
    let keyword = if query_words.is_empty() {
        0.0
    } else {
        overlap as f64 / query_words.len() as f64
    };
    let vector = 1.0 - distance;
    HybridScore {
        distance: round4(distance),
        similarity: round4(VECTOR_WEIGHT * vector + KEYWORD_WEIGHT * keyword),
        vector_similarity: round4(vector),
        keyword_score: round4(keyword),
    }
}

/// Splits text on the two boundaries used by the Python regex
/// `(?<=[.!?])\s+|\n{2,}`.
///
/// Returned segments may be empty; [`split_into_chunks`] strips and drops them.
fn split_sentences(text: &str) -> Vec<&str> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut sentences = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    while index < chars.len() {
        let (byte, current) = chars[index];
        let mut consumed = None;
        // Alternative 1: whitespace following a sentence-ending punctuation.
        if index > 0 && current.is_whitespace() && matches!(chars[index - 1].1, '.' | '!' | '?') {
            let mut end = index;
            while end < chars.len() && chars[end].1.is_whitespace() {
                end += 1;
            }
            consumed = Some(end);
        // Alternative 2: a run of two or more newlines.
        } else if current == '\n' && index + 1 < chars.len() && chars[index + 1].1 == '\n' {
            let mut end = index;
            while end < chars.len() && chars[end].1 == '\n' {
                end += 1;
            }
            consumed = Some(end);
        }
        if let Some(end) = consumed {
            sentences.push(&text[start..byte]);
            start = if end == chars.len() {
                text.len()
            } else {
                chars[end].0
            };
            index = end;
        } else {
            index += 1;
        }
    }
    sentences.push(&text[start..]);
    sentences
}

/// Collects characters into an owned string without per-character allocation.
fn chars_to_string(chars: &[char]) -> String {
    chars.iter().collect()
}

/// The Python `' '.join(current_chunk)`: sentences are separated by one space.
fn join_sentences(sentences: &[Vec<char>]) -> String {
    let capacity =
        sentences.iter().map(Vec::len).sum::<usize>() + sentences.len().saturating_sub(1);
    let mut out = String::with_capacity(capacity);
    for (index, sentence) in sentences.iter().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        out.extend(sentence.iter().copied());
    }
    out
}

/// Sentence-boundary-aware chunking, ported from `VectorRAG._split_into_chunks`.
///
/// Sentences are preferred as chunk boundaries; a sentence larger than
/// `chunk_size` is hard-split with `overlap` characters of look-back, and the
/// last few sentences of a full chunk are carried over for the same reason.
/// Lengths are counted in Unicode scalar values, matching Python's code-point
/// `len()`. Invalid configurations (`chunk_size == 0` or `overlap >=
/// chunk_size`) return the text as a single chunk rather than stalling the
/// hard-split loop.
#[must_use]
pub fn split_into_chunks(text: &str, chunk_size: usize, overlap: usize) -> Vec<String> {
    let length = text.chars().count();
    if length == 0 {
        return Vec::new();
    }
    if chunk_size == 0 || overlap >= chunk_size || length <= chunk_size {
        return vec![text.to_owned()];
    }

    let sentences: Vec<Vec<char>> = split_sentences(text)
        .into_iter()
        .map(|sentence| sentence.trim().chars().collect())
        .filter(|sentence: &Vec<char>| !sentence.is_empty())
        .collect();

    let mut chunks: Vec<String> = Vec::new();
    let mut current: Vec<Vec<char>> = Vec::new();
    for sentence in sentences {
        let sent_len = sentence.len();
        if sent_len > chunk_size {
            if !current.is_empty() {
                chunks.push(join_sentences(&current));
                current.clear();
            }
            let step = chunk_size - overlap;
            let mut start = 0usize;
            while start < sent_len {
                let end = (start + chunk_size).min(sent_len);
                chunks.push(chars_to_string(&sentence[start..end]));
                start += step;
            }
            continue;
        }

        let current_len =
            current.iter().map(Vec::len).sum::<usize>() + current.len().saturating_sub(1);
        if current_len + sent_len + 1 > chunk_size && !current.is_empty() {
            chunks.push(join_sentences(&current));
            let mut carried: Vec<Vec<char>> = Vec::new();
            let mut carried_len = 0usize;
            for sentence in current.iter().rev() {
                if carried_len + sentence.len() > overlap {
                    break;
                }
                carried.insert(0, sentence.clone());
                carried_len += sentence.len() + 1;
            }
            current = carried;
        }
        current.push(sentence);
    }
    if !current.is_empty() {
        chunks.push(join_sentences(&current));
    }
    if chunks.is_empty() {
        vec![text.to_owned()]
    } else {
        chunks
    }
}

/// Character-based overlapping chunking, ported from `personal_docs.split_chunks`.
///
/// This is the chunker used when indexing personal documents, distinct from the
/// sentence-aware [`split_into_chunks`] above. Lengths and slice positions are
/// counted in Unicode scalar values, matching Python's code-point `len()` and
/// `str[i:j]`. The input is trimmed first, so whitespace-only text yields no
/// chunks.
///
/// The `j >= n` break is the load-bearing part: without it the next start
/// `j - overlap` is still greater than `i` on the final iteration, emitting one
/// extra chunk that duplicates the last `overlap` characters — which the index
/// then scores twice.
///
/// A zero `size` would spin forever in the Python loop; here it returns no
/// chunks rather than reproducing that hang. An `overlap` at or above `size`
/// simply yields non-overlapping chunks, as in Python.
#[must_use]
pub fn split_chunks(text: &str, size: usize, overlap: usize) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || size == 0 {
        return Vec::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let n = chars.len();
    let mut chunks: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < n {
        let j = (i + size).min(n);
        chunks.push(chars[i..j].iter().collect());
        if j >= n {
            break;
        }
        i = j
            .checked_sub(overlap)
            .filter(|start| *start > i)
            .unwrap_or(j);
    }
    chunks
}

#[cfg(test)]
mod tests {
    use {
        super::{
            DEFAULT_CHUNK_OVERLAP, DEFAULT_CHUNK_SIZE, HybridScore, generate_doc_id, hybrid_score,
            is_under_directory, rewrite_owner_path, sha256, split_chunks, split_into_chunks,
            to_hex,
        },
        std::{collections::HashMap, mem::size_of},
    };

    /// The digest is the one the Python computes with `hashlib.sha256`, which
    /// is the exact function `_generate_doc_id` calls.
    #[test]
    fn sha256_matches_the_published_vectors() {
        let cases: [(&str, &str); 5] = [
            (
                "",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                "abc",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
                "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
            ),
            (
                "abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu",
                "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1",
            ),
            (
                "abcdefghijklmnopqrstuvwxyz",
                "71c480df93d6ae2f1efad1447c66c9525e316218cf51fc8d9ed832f2daf18b73",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(to_hex(&sha256(input.as_bytes())), expected, "{input}");
        }
    }

    /// Oracle: the Python `_generate_doc_id` from `rag_vector.py`, evaluated
    /// with `hashlib.sha256`. Covers the legacy empty owner, owner separation,
    /// case sensitivity, a NUL in the text, and UTF-8 inputs.
    #[test]
    fn doc_ids_match_the_python_oracle_and_are_owner_scoped() {
        let cases: [(&str, &str, &str); 11] = [
            ("hello world", "", "doc_b94d27b9934d3e08"),
            ("hello world", "alice", "doc_6ee3b1bc4aa9019f"),
            ("hello world", "bob", "doc_c0c0142b6fb1e974"),
            ("", "", "doc_e3b0c44298fc1c14"),
            ("", "alice", "doc_bfebef88e4b36874"),
            ("chunk 0", "owner with spaces", "doc_841c6d39ce545e35"),
            ("snowman \u{2603}", "ol\u{e1}", "doc_50f83dc21d22a43e"),
            ("a\0b", "o", "doc_6f534fe35b4e5810"),
            ("tab\tnewline\n", "owner", "doc_265058587b85fbe5"),
            ("identical", "Owner", "doc_e800065207482599"),
            ("identical", "owner", "doc_c8e8fb2f7b48bc84"),
        ];
        for (text, owner, expected) in cases {
            assert_eq!(generate_doc_id(text, owner), expected, "{text:?}/{owner:?}");
        }

        // Two owners indexing byte-identical chunks must not collide, and the
        // same owner must always get the same id.
        assert_ne!(
            generate_doc_id("same bytes", "alice"),
            generate_doc_id("same bytes", "bob")
        );
        assert_eq!(
            generate_doc_id("same bytes", "alice"),
            generate_doc_id("same bytes", "alice")
        );
    }

    /// Oracle: the Python `_rewrite_owner_path` with a fixed path map and two
    /// prefix rules, evaluated on Linux where `os.sep == '/'`.
    #[test]
    fn owner_path_rewrite_matches_the_python_oracle() {
        let mut path_map = HashMap::new();
        path_map.insert(
            "/data/old/notes.txt".to_owned(),
            "/new/exact.txt".to_owned(),
        );
        let prefixes: Vec<(String, String)> = vec![
            ("/data/old".into(), "/data/new".into()),
            ("/srv/docs".into(), "/srv/archive".into()),
        ];
        let cases: [(&str, &str); 7] = [
            ("/data/old/notes.txt", "/new/exact.txt"),
            ("/data/old/sub/a.txt", "/data/new/sub/a.txt"),
            ("/data/older/a.txt", "/data/older/a.txt"),
            ("/data/old", "/data/new"),
            ("relative/notes.txt", "relative/notes.txt"),
            ("/unrelated/file.txt", "/unrelated/file.txt"),
            ("", ""),
        ];
        for (value, expected) in cases {
            assert_eq!(
                rewrite_owner_path(value, &path_map, &prefixes),
                expected,
                "{value}"
            );
        }
    }

    #[test]
    fn directory_boundary_matches_the_python_remove_directory_rule() {
        assert!(is_under_directory("/docs", "/docs"));
        assert!(is_under_directory("/docs/a.txt", "/docs"));
        assert!(is_under_directory("/docs/sub/a.txt", "/docs"));
        assert!(!is_under_directory("/docs2/a.txt", "/docs"));
        assert!(!is_under_directory("/docs_personal/a.txt", "/docs"));
        assert!(!is_under_directory("/other", "/docs"));
    }

    /// Oracle: `VectorRAG.search`'s hybrid scoring for representative pairs.
    #[test]
    fn hybrid_scores_match_the_python_oracle() {
        let cases: [(f64, &str, &str, HybridScore); 5] = [
            (
                0.1,
                "the quick brown fox",
                "quick fox",
                HybridScore {
                    distance: 0.1,
                    similarity: 0.93,
                    vector_similarity: 0.9,
                    keyword_score: 1.0,
                },
            ),
            (
                0.25,
                "alpha beta gamma",
                "ALPHA delta",
                HybridScore {
                    distance: 0.25,
                    similarity: 0.675,
                    vector_similarity: 0.75,
                    keyword_score: 0.5,
                },
            ),
            (
                1.0,
                "unrelated words",
                "query terms",
                HybridScore {
                    distance: 1.0,
                    similarity: 0.0,
                    vector_similarity: 0.0,
                    keyword_score: 0.0,
                },
            ),
            (
                0.0,
                "",
                "anything",
                HybridScore {
                    distance: 0.0,
                    similarity: 0.7,
                    vector_similarity: 1.0,
                    keyword_score: 0.0,
                },
            ),
            (
                0.3,
                "a a a b",
                "a b c",
                HybridScore {
                    distance: 0.3,
                    similarity: 0.69,
                    vector_similarity: 0.7,
                    keyword_score: 0.6667,
                },
            ),
        ];
        for (distance, document, query, expected) in cases {
            assert_eq!(hybrid_score(distance, document, query), expected, "{query}");
        }
    }

    /// Oracle: `VectorRAG._split_into_chunks` over edge cases, including a
    /// long single token and overlapping sentence carry-over.
    #[test]
    fn chunking_matches_the_python_oracle() {
        assert_eq!(split_into_chunks("", 1000, 200).len(), 0);
        assert_eq!(
            split_into_chunks("hello world", 1000, 200),
            vec!["hello world"]
        );
        assert_eq!(
            split_into_chunks(&"x".repeat(1000), 1000, 200),
            vec!["x".repeat(1000)]
        );
        assert_eq!(
            split_into_chunks("First sentence. Second sentence.", 1000, 200),
            vec!["First sentence. Second sentence."]
        );
        assert_eq!(
            split_into_chunks("para one here\n\npara two here\n\npara three", 1000, 200),
            vec!["para one here\n\npara two here\n\npara three"]
        );

        let text = (1..=39)
            .map(|number| format!("Sentence number {number}."))
            .collect::<Vec<_>>()
            .join(" ");
        let chunks = split_into_chunks(&text, 100, 20);
        let expected: [&str; 10] = [
            "Sentence number 1. Sentence number 2. Sentence number 3. Sentence number 4. Sentence number 5.",
            "Sentence number 5. Sentence number 6. Sentence number 7. Sentence number 8. Sentence number 9.",
            "Sentence number 9. Sentence number 10. Sentence number 11. Sentence number 12. Sentence number 13.",
            "Sentence number 13. Sentence number 14. Sentence number 15. Sentence number 16. Sentence number 17.",
            "Sentence number 17. Sentence number 18. Sentence number 19. Sentence number 20. Sentence number 21.",
            "Sentence number 21. Sentence number 22. Sentence number 23. Sentence number 24. Sentence number 25.",
            "Sentence number 25. Sentence number 26. Sentence number 27. Sentence number 28. Sentence number 29.",
            "Sentence number 29. Sentence number 30. Sentence number 31. Sentence number 32. Sentence number 33.",
            "Sentence number 33. Sentence number 34. Sentence number 35. Sentence number 36. Sentence number 37.",
            "Sentence number 37. Sentence number 38. Sentence number 39.",
        ];
        assert_eq!(chunks, expected);

        let long = "a".repeat(250);
        let lengths: Vec<usize> = split_into_chunks(&long, 100, 20)
            .into_iter()
            .map(|chunk| chunk.len())
            .collect();
        assert_eq!(lengths, vec![100, 100, 90, 10]);
    }

    /// Oracle: `tests/test_split_chunks_no_duplicate_tail.py`. The buggy Python
    /// loop appended a final duplicate-tail chunk; these literals fail on it.
    #[test]
    fn char_chunking_has_no_duplicate_tail_chunk() {
        let text = "x".repeat(1100);
        let chunks = split_chunks(&text, DEFAULT_CHUNK_SIZE, DEFAULT_CHUNK_OVERLAP);
        assert_eq!(
            chunks.iter().map(String::len).collect::<Vec<_>>(),
            vec![1000, 300]
        );
        assert_eq!(chunks.len(), 2, "a third chunk would duplicate the tail");
        // The second chunk starts 200 chars before the first ended (offset 800).
        assert_eq!(chunks[1], &text[800..1100]);
    }

    #[test]
    fn char_chunking_never_contains_a_chunk_in_another() {
        let text = (0..300)
            .map(|k| {
                format!(
                    "unique-line-{k:04}-square-{:08}-cube-{:012}",
                    k * k,
                    k * k * k
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let chunks = split_chunks(&text, 1000, 200);
        for (a, first) in chunks.iter().enumerate() {
            for (b, second) in chunks.iter().enumerate() {
                if a != b {
                    assert!(!second.contains(first.as_str()), "chunk {a} is inside {b}");
                }
            }
        }
    }

    #[test]
    fn char_chunking_matches_python_edge_cases() {
        assert_eq!(split_chunks("   ", 1000, 200).len(), 0);
        assert_eq!(split_chunks("hello world", 1000, 200), vec!["hello world"]);
        assert_eq!(split_chunks("  hi  ", 1000, 200), vec!["hi"]);
        assert_eq!(split_chunks(&"x".repeat(1000), 1000, 200).len(), 1);
        assert_eq!(
            split_chunks(&"x".repeat(1200), 1000, 200)
                .iter()
                .map(String::len)
                .collect::<Vec<_>>(),
            vec![1000, 400]
        );
        assert_eq!(split_chunks("abc", 1, 0), vec!["a", "b", "c"]);
        // An overlap at or above the size has no look-back, as in Python.
        assert_eq!(
            split_chunks("abcdefghij", 3, 5)
                .iter()
                .map(String::len)
                .collect::<Vec<_>>(),
            vec![3, 3, 3, 1]
        );
        // A zero size would hang the Python loop; it must not hang here.
        assert_eq!(split_chunks("abc", 0, 0).len(), 0);
    }

    #[test]
    fn char_chunking_counts_unicode_code_points_not_bytes() {
        let chunks = split_chunks(&"😀".repeat(3), 2, 1);
        assert_eq!(chunks, vec!["😀😀", "😀😀"]);
        assert!(chunks.iter().all(|chunk| chunk.chars().count() == 2));
    }

    #[test]
    fn invalid_chunking_configuration_cannot_stall() {
        let text = "a b c d e f g h i j";
        assert_eq!(split_into_chunks(text, 0, 0), vec![text]);
        assert_eq!(split_into_chunks(text, 4, 4), vec![text]);
        let chunks = split_into_chunks(&"x".repeat(50), 10, 10);
        assert_ne!(chunks.len(), 0);
    }

    #[test]
    fn score_type_has_a_bounded_layout() {
        // Four f64 values, the shape returned for every search hit.
        assert!(size_of::<HybridScore>() <= 32);
    }
}
