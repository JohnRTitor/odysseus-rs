//! T0312 — the model picker, and the favourites contract it shares with the
//! models list.
//!
//! The picker is rendered **server-side**, so these tests assert against real
//! markup rather than against the component's source. That matters for the
//! CSP rule the page runs under: `style-src 'self'` refuses a `style=`
//! attribute, and it refuses one **silently** — the browser drops the
//! attribute, the page still returns 200, and the element is left unstyled
//! with no error anywhere. A source-level check would not catch a `style=`
//! that the macro expands into the markup, so the rendered HTML is what is
//! checked here.
//!
//! `leptos/ssr` is enabled through a **dev-dependency** in `Cargo.toml`: it is
//! what turns on `tachys/ssr`, and without it `RenderHtml::to_html` panics
//! with "You are rendering `AnyAttribute` to HTML without the `ssr` feature
//! enabled". The crate's own `ssr` feature cannot be used for that, because it
//! also drags in the server half of Leptos, which the wasm hydrate build must
//! not have.
//!
//! **The crate-wide scans live here, not in the crate.** Both of them — the one
//! that proves the favourites key is defined exactly once, and the one that
//! proves no source file writes an inline `style=` — have to read *every* file
//! under `src/`, including the ones that do not exist yet: the models list is
//! still to come, and a scan with a hand-written list of files would not cover
//! it. A `#[cfg(test)]` module inside the crate cannot list a file that is not
//! there yet, so the scan is driven from the disk instead.

// `clippy.toml` sets `allow-expect-in-tests`, but clippy only treats a `#[test]`
// function as test code, not the fixture helpers below, which do trip
// `expect_used` (denied workspace-wide).
#![expect(
    clippy::expect_used,
    reason = "fixture helpers in an integration test; clippy does not class these as test code"
)]

use {
    leptos::prelude::*,
    odysseus_ui::{
        app::Models,
        models::{Favourites, MODEL_PICKER_DISABLED_REASON, ModelEntry, ModelId, ModelPicker},
    },
    std::{collections::BTreeSet, path::Path},
};

/// The favourites storage key, as the Python writes it.
///
/// The scan below looks for this literal. It is a *pin*, not a definition: the
/// only definition is the constant in `src/models.rs`, and the scan reads the
/// crate's `src/` directory, which this test file is not part of.
const FAVOURITES_KEY_LITERAL: &str = "odysseus-model-favorites";

/// The opening of a conditional-compilation attribute.
///
/// The `(` is the last byte, which is where the argument list starts.
const CFG_ATTRIBUTE: &[u8] = b"#[cfg(";

/// The crate's source files, as they must exist.
///
/// A scan that quietly reads fewer files than it should is worse than no scan
/// at all: it passes, and the file it missed is the one that drifted. So the
/// baseline is pinned here — every file the crate is known to have must be
/// among the ones that were read. A *new* file is not a failure; it is
/// scanned as well.
const EXPECTED_SOURCE_FILES: &[&str] = &[
    "app.rs",
    "hydrate.rs",
    "lib.rs",
    "loader.js",
    "models.rs",
    "pwa.rs",
    "prepaint.js",
    "theme.rs",
];

/// A model, with a display name in the shape the Python uses
/// (`provider/model`).
fn model(id: &str) -> ModelEntry {
    ModelEntry::new(id, format!("Provider/{id}"))
}

/// A model id.
fn id(id: &str) -> ModelId {
    ModelId::from(id)
}

/// The picker, rendered to HTML.
fn render(models: Vec<ModelEntry>, favourites: Favourites) -> String {
    view! { <ModelPicker models=models favourites=favourites /> }.to_html()
}

/// The picker, with a favourite on one of the models.
fn render_with_favourites(models: Vec<ModelEntry>, favourite: &str) -> String {
    render(models, Favourites::from_ids([id(favourite)]))
}

/// The number of elements carrying a `data-testid`.
fn count_testids(html: &str, testid: &str) -> usize {
    html.matches(&format!("data-testid=\"{testid}\"")).count()
}

/// The opening tag of the element carrying a `data-testid`.
///
/// The whole tag, and not just what follows the marker: the attributes a
/// test cares about (`disabled`, `aria-pressed`) are rendered *before* the
/// `data-testid`, so a search that started at the marker would miss them.
fn opening_tag(html: &str, testid: &str) -> Option<String> {
    let marker = format!("data-testid=\"{testid}\"");
    let at = html.find(&marker)?;
    let start = html[..at].rfind('<')?;
    let end = html[at..].find('>')? + at;
    Some(html[start..=end].to_owned())
}

/// The text inside the element carrying a `data-testid`.
fn element_text(html: &str, testid: &str) -> Option<String> {
    let tag = opening_tag(html, testid)?;
    let after = html.find(&tag)? + tag.len();
    let rest = &html[after..];
    let end = rest.find("</").unwrap_or(rest.len());
    Some(rest[..end].to_owned())
}

/// The language a source file is written in.
///
/// The two differ in what a `'` means: in Rust it opens a char literal or is a
/// lifetime (`'static`), and in JavaScript it opens a string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Language {
    /// Rust.
    Rust,
    /// JavaScript.
    JavaScript,
}

/// The language a source file is written in, from its name.
fn language_of(name: &str) -> Language {
    if Path::new(name)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("js"))
    {
        Language::JavaScript
    } else {
        Language::Rust
    }
}

/// A source file, split into the parts a scan needs.
#[derive(Debug)]
struct Scanned {
    /// The source with its comments blanked out. **Strings are kept**: the
    /// crate writes `style=` inside an `innerHTML` string, and spells the
    /// favourites key inside a `localStorage` call, and those are exactly the
    /// things the scans are looking for.
    code: Vec<u8>,
    /// Which bytes of `code` are code, rather than string or comment.
    ///
    /// A brace inside a string is not a brace, so the `#[cfg(test)]` scan
    /// needs to know which is which.
    is_code: Vec<bool>,
}

impl Scanned {
    /// The scanned source, as text.
    fn text(&self) -> String {
        String::from_utf8(self.code.clone()).expect("the scan preserves UTF-8")
    }
}

/// Split a source file into code and everything else.
///
/// Comments are blanked out rather than removed, so the result has the same
/// length — and the same offsets — as the input, which is what lets the
/// `#[cfg(test)]` scan find the end of a module by counting braces.
fn scan(source: &str, language: Language) -> Scanned {
    let bytes = source.as_bytes();
    let mut code = Vec::with_capacity(bytes.len());
    let mut is_code = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        let current = bytes[index];
        let next = bytes.get(index + 1).copied();

        // A line comment: `// …` to the end of the line.
        if current == b'/' && next == Some(b'/') {
            index = blank_line_comment(bytes, index, &mut code, &mut is_code);
            continue;
        }

        // A block comment: `/* … */`, nested in Rust.
        if current == b'/' && next == Some(b'*') {
            index = blank_block_comment(bytes, index, &mut code, &mut is_code);
            continue;
        }

        // A Rust raw string: `r"…"`, `r#"…"#`, `r##"…"##`.
        if language == Language::Rust
            && current == b'r'
            && let Some(hashes) = raw_string_hashes(bytes, index)
        {
            index = copy_raw_string(bytes, index, hashes, &mut code, &mut is_code);
            continue;
        }

        // A quoted run: a string in either language, a template literal in
        // JavaScript.
        if current == b'"'
            || (language == Language::JavaScript && (current == b'\'' || current == b'`'))
        {
            index = copy_quoted(bytes, index, current, &mut code, &mut is_code);
            continue;
        }

        // A Rust char literal — or a lifetime, which is not a literal.
        if language == Language::Rust && current == b'\'' {
            if is_char_literal(bytes, index) {
                index = copy_quoted(bytes, index, b'\'', &mut code, &mut is_code);
                continue;
            }
            code.push(current);
            is_code.push(true);
            index += 1;
            continue;
        }

        code.push(current);
        is_code.push(true);
        index += 1;
    }

    Scanned { code, is_code }
}

/// Blank a line comment, keeping the newline so the offsets line up.
fn blank_line_comment(
    bytes: &[u8],
    index: usize,
    code: &mut Vec<u8>,
    is_code: &mut Vec<bool>,
) -> usize {
    let mut index = index;
    while index < bytes.len() {
        let current = bytes[index];
        index += 1;
        if current == b'\n' {
            code.push(b'\n');
            is_code.push(false);
            break;
        }
        code.push(b' ');
        is_code.push(false);
    }
    index
}

/// Blank a block comment, keeping the newlines.
///
/// Rust nests block comments; JavaScript does not, but counting the nesting is
/// harmless there.
fn blank_block_comment(
    bytes: &[u8],
    index: usize,
    code: &mut Vec<u8>,
    is_code: &mut Vec<bool>,
) -> usize {
    let mut index = index + 2;
    let mut depth = 1usize;
    while index < bytes.len() {
        let current = bytes[index];
        let next = bytes.get(index + 1).copied();
        if current == b'/' && next == Some(b'*') {
            depth += 1;
            code.push(b' ');
            is_code.push(false);
            code.push(b' ');
            is_code.push(false);
            index += 2;
            continue;
        }
        if current == b'*' && next == Some(b'/') {
            depth -= 1;
            code.push(b' ');
            is_code.push(false);
            code.push(b' ');
            is_code.push(false);
            index += 2;
            if depth == 0 {
                break;
            }
            continue;
        }
        code.push(if current == b'\n' { b'\n' } else { b' ' });
        is_code.push(false);
        index += 1;
    }
    index
}

/// Copy a quoted run — a string, a char literal, a template literal — verbatim.
///
/// The contents are kept rather than blanked: the scans are looking for text
/// *inside* strings, and blanking them would hide the very thing they exist to
/// find.
fn copy_quoted(
    bytes: &[u8],
    index: usize,
    quote: u8,
    code: &mut Vec<u8>,
    is_code: &mut Vec<bool>,
) -> usize {
    // The opening quote.
    code.push(bytes[index]);
    is_code.push(false);
    let mut index = index + 1;
    while index < bytes.len() {
        let current = bytes[index];
        code.push(current);
        is_code.push(false);
        index += 1;
        if current == b'\\' {
            if let Some(escaped) = bytes.get(index) {
                code.push(*escaped);
                is_code.push(false);
                index += 1;
            }
            continue;
        }
        if current == quote {
            break;
        }
    }
    index
}

/// The number of `#`s in the raw string starting at `index`, if there is one.
fn raw_string_hashes(bytes: &[u8], index: usize) -> Option<usize> {
    let mut hashes = 0usize;
    let mut probe = index + 1;
    while bytes.get(probe) == Some(&b'#') {
        hashes += 1;
        probe += 1;
    }
    if bytes.get(probe) == Some(&b'"') {
        Some(hashes)
    } else {
        None
    }
}

/// Copy a Rust raw string — `r"…"`, `r#"…"#`, `r##"…"##` — verbatim.
///
/// A raw string ends at a `"` followed by as many `#` as it opened with, and
/// nothing inside it is an escape: the apostrophe in `r#"it's here"#` is an
/// apostrophe, not the start of a char literal.
///
/// A lexer that does not know about raw strings reads the `"` as an ordinary
/// string delimiter, ends the string at the wrong place, and then reads the
/// rest of the file as though it were inside a literal. That is how a `style=`
/// written after a raw string goes unnoticed — and the whole value of this
/// scan is that it cannot be fooled.
fn copy_raw_string(
    bytes: &[u8],
    index: usize,
    hashes: usize,
    code: &mut Vec<u8>,
    is_code: &mut Vec<bool>,
) -> usize {
    // The `r` and the `#`s are part of the literal's token.
    code.push(bytes[index]);
    is_code.push(false);
    let mut index = index + 1;
    while bytes.get(index) == Some(&b'#') {
        code.push(b'#');
        is_code.push(false);
        index += 1;
    }
    // The opening quote.
    code.push(b'"');
    is_code.push(false);
    index += 1;
    // The body, up to the closing quote and its `#`s.
    while index < bytes.len() {
        let current = bytes[index];
        code.push(current);
        is_code.push(false);
        index += 1;
        if current != b'"' {
            continue;
        }
        let matched = (0..hashes).all(|offset| bytes.get(index + offset) == Some(&b'#'));
        if matched {
            for _ in 0..hashes {
                code.push(b'#');
                is_code.push(false);
                index += 1;
            }
            break;
        }
    }
    index
}

/// Whether the `'` at `index` opens a char literal rather than a lifetime.
///
/// `'a'` is a char; `'static` is a lifetime. Getting this wrong hides the rest
/// of the file from the scan, because a lifetime read as a char literal never
/// closes — and `&'static str` is the ordinary way to spell a borrowed
/// string in Rust.
fn is_char_literal(bytes: &[u8], index: usize) -> bool {
    match bytes.get(index + 1) {
        Some(b'\\') => true,
        Some(_) => bytes.get(index + 2) == Some(&b'\''),
        None => false,
    }
}

/// The source with its `#[cfg(test)]` items blanked out.
///
/// Test code is not shipped, so it cannot drift the shipped key — but it *does*
/// hold the key's literal (the test that pins the value) and it *does* talk
/// about `style=`. Excluding it is what lets the scans assert what they are
/// about without the crate's own tests counting as violations.
fn without_test_modules(scanned: &Scanned) -> String {
    let mut out = scanned.code.clone();
    let mut from = 0;
    while let Some(attribute) = find_test_attribute(&scanned.code, &scanned.is_code, from) {
        let end = test_item_end(&scanned.code, &scanned.is_code, attribute);
        for byte in &mut out[attribute..end] {
            *byte = b' ';
        }
        from = end;
    }
    String::from_utf8(out).expect("the scan preserves UTF-8")
}

/// The offset of the next `#[cfg(…)]` attribute that gates test code.
fn find_test_attribute(code: &[u8], is_code: &[bool], from: usize) -> Option<usize> {
    let mut cursor = from;
    while let Some(start) = find_bytes(code, CFG_ATTRIBUTE, cursor) {
        // The attribute has to be code, not a string.
        if !is_code.get(start).copied().unwrap_or(false) {
            cursor = start + 1;
            continue;
        }
        let open = start + CFG_ATTRIBUTE.len() - 1;
        let close = matching_paren(code, is_code, open)?;
        if mentions_test(&code[open + 1..close]) {
            return Some(start);
        }
        cursor = close + 1;
    }
    None
}

/// Whether an attribute's arguments gate test code.
///
/// `#[cfg(test)]`, `#[cfg(all(test, feature = "ssr"))]` and
/// `#[cfg(any(test, debug_assertions))]` all gate test code.
fn mentions_test(args: &[u8]) -> bool {
    args.split(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_')
        .any(|word| word == b"test")
}

/// The offset just past the item a test-gated attribute applies to.
///
/// A `mod` or a `fn` ends at the end of its body; anything else ends at the
/// end of its statement.
fn test_item_end(code: &[u8], is_code: &[bool], attribute: usize) -> usize {
    let open = attribute + CFG_ATTRIBUTE.len() - 1;
    let close = matching_paren(code, is_code, open).unwrap_or(code.len());
    item_end(code, is_code, close + 1)
}

/// The offset just past the item that starts at `start`.
fn item_end(code: &[u8], is_code: &[bool], start: usize) -> usize {
    let mut depth = 0usize;
    for offset in start..code.len() {
        if !is_code.get(offset).copied().unwrap_or(false) {
            continue;
        }
        match code[offset] {
            b'(' | b'[' => depth += 1,
            b'{' if depth == 0 => {
                return matching_brace(code, is_code, offset).map_or(code.len(), |close| close + 1);
            }
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b';' if depth == 0 => return offset + 1,
            _ => {}
        }
    }
    code.len()
}

/// The offset of the `)` that closes the `(` at `open`.
fn matching_paren(code: &[u8], is_code: &[bool], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, byte) in code.iter().enumerate().skip(open) {
        if !is_code.get(offset).copied().unwrap_or(false) {
            continue;
        }
        match byte {
            b'(' => depth += 1,
            b')' => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
                if depth == 0 {
                    return Some(offset);
                }
            }
            _ => {}
        }
    }
    None
}

/// The offset of the `}` that closes the `{` at `open`.
fn matching_brace(code: &[u8], is_code: &[bool], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, byte) in code.iter().enumerate().skip(open) {
        if !is_code.get(offset).copied().unwrap_or(false) {
            continue;
        }
        match byte {
            b'{' => depth += 1,
            b'}' => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
                if depth == 0 {
                    return Some(offset);
                }
            }
            _ => {}
        }
    }
    None
}

/// The offset of the next occurrence of `needle` at or after `from`.
fn find_bytes(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() || from >= haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| from + offset)
}

/// The number of times `needle` occurs in `haystack`.
fn count_occurrences(haystack: &[u8], needle: &[u8]) -> usize {
    let mut count = 0;
    let mut from = 0;
    while let Some(at) = find_bytes(haystack, needle, from) {
        count += 1;
        from = at + needle.len().max(1);
    }
    count
}

/// Every source file in the crate, as `(path under `src/`, contents)`.
///
/// Read from disk rather than `include_str!` so that a file added later is
/// covered without editing a list: the scans' whole value is that a new
/// module cannot reintroduce the drift they exist to prevent.
fn crate_sources() -> Vec<(String, String)> {
    let mut sources = Vec::new();
    collect_sources(Path::new("src"), "", &mut sources);
    sources.sort_by(|left, right| left.0.cmp(&right.0));
    sources
}

/// The source files under one directory, recursively.
fn collect_sources(directory: &Path, prefix: &str, sources: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(directory).expect("a readable source directory") {
        let entry = entry.expect("a directory entry");
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if path.is_dir() {
            collect_sources(&path, &relative, sources);
            continue;
        }
        let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
            continue;
        };
        if !extension.eq_ignore_ascii_case("rs") && !extension.eq_ignore_ascii_case("js") {
            continue;
        }
        let contents = std::fs::read_to_string(&path).expect("a readable source file");
        sources.push((relative, contents));
    }
}

/// The crate's source files, and a check that the expected ones were read.
///
/// The check is what makes the scans trustworthy: a scan that read fewer files
/// than it should would pass, and the file it missed is the one that drifted.
fn scanned_sources() -> Vec<(String, String)> {
    let sources = crate_sources();
    let names: BTreeSet<&str> = sources.iter().map(|(name, _)| name.as_str()).collect();
    for expected in EXPECTED_SOURCE_FILES {
        assert!(
            names.contains(expected),
            "the scan must cover {expected}; it read {names:?}"
        );
    }
    sources
}

/// N2 plus the CSP: the picker says the models list is not built, and it says
/// it in the markup rather than only in a comment.
#[test]
fn the_picker_says_the_models_list_is_not_built_yet() {
    let html = render(vec![model("gpt-4o")], Favourites::default());
    assert!(
        html.contains(MODEL_PICKER_DISABLED_REASON),
        "the picker must state why it is disabled; html was: {html}"
    );
    assert!(
        html.contains("not built yet"),
        "the reason must say the models list is not built; html was: {html}"
    );
}

/// The disabled control, not an empty dropdown that looks like a working one.
#[test]
fn the_picker_control_is_disabled() {
    let html = render(vec![model("gpt-4o")], Favourites::default());
    let control = opening_tag(&html, "model-picker-control").expect("the control is rendered");
    assert!(
        control.contains("disabled"),
        "the control must be disabled, not a live button; html was: {html}"
    );
}

/// The models it is given are the models it renders.
#[test]
fn the_picker_lists_the_models_it_is_given() {
    let html = render(
        vec![model("gpt-4o"), model("claude-3")],
        Favourites::default(),
    );
    assert_eq!(
        count_testids(&html, "model-picker-model"),
        2,
        "both models must be listed; html was: {html}"
    );
    assert!(
        html.contains("Provider/gpt-4o") && html.contains("Provider/claude-3"),
        "each model's display name must be rendered; html was: {html}"
    );
    assert!(
        html.contains(r#"data-model-id="gpt-4o""#) && html.contains(r#"data-model-id="claude-3""#),
        "each model's id must be on its row; html was: {html}"
    );
}

/// The favourite state is shown the way the Python shows it: `aria-pressed`
/// on the dot, and the label saying what the click would do.
#[test]
fn the_picker_marks_the_favourites() {
    let html = render_with_favourites(vec![model("gpt-4o"), model("claude-3")], "gpt-4o");

    assert_eq!(
        count_testids(&html, "model-picker-favourite"),
        1,
        "only the favourite belongs in the favourites section; html was: {html}"
    );
    assert!(
        html.contains(r#"data-model-id="gpt-4o""#) && html.contains("Favorites"),
        "the favourites section must show the favourite; html was: {html}"
    );
    assert!(
        html.contains(r#"aria-pressed="true""#),
        "the favourite's toggle must be marked as pressed; html was: {html}"
    );
    assert!(
        html.contains(r#"aria-pressed="false""#),
        "a model that is not a favourite must be marked as not pressed; html was: {html}"
    );
    assert!(
        html.contains("Remove from favorites") && html.contains("Add to favorites"),
        "the toggle must say what it would do, as the Python's does; html was: {html}"
    );
}

/// A favourite for a model that is no longer offered is neither rendered nor
/// counted — the Python drops it too (`filter(Boolean)` in the picker, and
/// `if (favModels.length > 0)` in the models list).
#[test]
fn a_favourite_that_is_not_in_the_list_is_neither_rendered_nor_counted() {
    let html = render_with_favourites(vec![model("gpt-4o")], "retired-model");

    assert_eq!(
        count_testids(&html, "model-picker-favourite"),
        0,
        "a favourite that is not offered must not render; html was: {html}"
    );
    assert!(
        !html.contains("retired-model"),
        "the unknown favourite must not appear anywhere; html was: {html}"
    );
    let count =
        element_text(&html, "model-picker-favourites-count").expect("the count is rendered");
    assert!(
        count.contains('0'),
        "the count must exclude the favourite that is not offered; html was: {html}"
    );
}

/// The count is the number of favourites that can actually be shown.
#[test]
fn the_favourites_count_matches_the_favourites_that_are_offered() {
    let html = render_with_favourites(vec![model("gpt-4o"), model("claude-3")], "gpt-4o");
    let count =
        element_text(&html, "model-picker-favourites-count").expect("the count is rendered");
    assert!(
        count.contains('1'),
        "one favourite is offered, so the count must be one; html was: {html}"
    );
}

/// The CSP trap. `style-src 'self'` refuses a `style=` attribute, and it
/// refuses one silently: the attribute is dropped and the element is left
/// unstyled, with no error in the console and no failed request.
#[test]
fn the_picker_renders_without_an_inline_style_attribute() {
    let html = render(
        vec![model("gpt-4o"), model("claude-3")],
        Favourites::from_ids([id("gpt-4o")]),
    );
    assert!(
        !html.contains("style="),
        "the picker must not use markup style attributes under `style-src 'self'`; \
         html was: {html}"
    );
    assert!(
        !html.contains("<style"),
        "the picker must not emit an inline <style> block; html was: {html}"
    );
}

/// The rule is not about the picker alone: no route of the shell may write
/// one, and the shell is rendered by the same server.
#[test]
fn no_route_of_the_shell_writes_an_inline_style_attribute() {
    for (name, html) in [
        ("models", view! { <Models/> }.to_html()),
        ("home", view! { <odysseus_ui::app::Home/> }.to_html()),
        (
            "settings",
            view! { <odysseus_ui::app::Settings/> }.to_html(),
        ),
    ] {
        assert!(
            !html.contains("style="),
            "the {name} route must not use markup style attributes; html was: {html}"
        );
    }
}

/// And no source file may smuggle one in — through an `innerHTML` string, or
/// through `cssText`, which is the other way to write an inline style block.
///
/// The scan covers the *code* of every file in the crate, with the comments
/// and the test modules removed: the crate talks about `style=` in both, and
/// what matters is whether the code writes one.
///
/// The lexer has to be right for that to mean anything. A file it mis-reads is
/// a file it does not scan, so a `style=` after a Rust raw string, or after a
/// lifetime like `&'static str`, would go unnoticed — and the whole value of
/// this test is that it cannot be fooled.
#[test]
fn no_source_file_in_the_crate_writes_an_inline_style_attribute() {
    for (name, source) in scanned_sources() {
        let code = without_test_modules(&scan(&source, language_of(&name)));
        for forbidden in ["style=", "cssText"] {
            assert!(
                !code.contains(forbidden),
                "{name} writes `{forbidden}`; CSP blocks a style attribute in markup \
                 parsed via innerHTML just as it does in server-rendered HTML"
            );
        }
    }
}

/// The lexer the scan above depends on, checked directly.
///
/// A scan that cannot be fooled is only as good as the lexer that feeds it, so
/// the lexer's blind spots are asserted here rather than left to be
/// discovered by the file that happens to trip them.
#[test]
fn the_source_scanner_reads_raw_strings_and_lifetimes() {
    // A raw string with an apostrophe in it, and a `style=` after it: the
    // apostrophe must not flip the lexer into "inside a string" and hide the
    // rest of the file.
    let source = "const A: &str = r#\"it's here\"#;\nconst B: &str = \"x\";\nstyle=1;\n";
    let code = scan(source, Language::Rust).text();
    assert!(
        code.contains("style=1;"),
        "a style attribute after a raw string must still be seen; code was: {code}"
    );

    // The hash count decides where the raw string ends: `r#"…"#` ends at the
    // quote followed by one `#`, so a `"` inside the body does not end it.
    let source = "const A: &str = r#\"a \" b\"#;\nstyle=1;\n";
    let code = scan(source, Language::Rust).text();
    assert!(
        code.contains("style=1;"),
        "a style attribute after a raw string with a quote in it must still be \
         seen; code was: {code}"
    );

    // The worst case: a raw string whose body holds a quote and *then* an
    // apostrophe. A lexer that reads the `"` as an ordinary string delimiter
    // ends the string early, and the apostrophe then opens a char literal
    // that never closes — so everything after it is missing from the scan.
    let source = "const A: &str = r#\"a \"b' c\"#;\nstyle=1;\n";
    let code = scan(source, Language::Rust).text();
    assert!(
        code.contains("style=1;"),
        "a style attribute after a raw string with a quote and an apostrophe in \
         it must still be seen; code was: {code}"
    );

    // A lifetime is not a char literal: `&'static str` must not swallow the
    // rest of the file.
    let source = "fn f(x: &'static str) -> &str { x }\nstyle=1;\n";
    let code = scan(source, Language::Rust).text();
    assert!(
        code.contains("style=1;"),
        "a style attribute after a lifetime must still be seen; code was: {code}"
    );
}

/// The whole point of the constant: **one** definition.
///
/// The Python spells the key out in two files, and the comment above the first
/// one says they have to agree. A second literal here would be the same drift:
/// the picker and the models list would each keep their own favourites, the
/// user's would be gone from one of them, and nothing would report an error.
///
/// The scan covers **every file under `src/`** — Rust and JavaScript alike —
/// so a module added later cannot reintroduce the second definition. Comments
/// and doc text are excluded, because a *mention* of the key is not a
/// definition of it; so is the crate's own test code, which pins the value.
#[test]
fn the_favourites_key_is_defined_exactly_once_in_the_crate() {
    let sources = scanned_sources();
    let mut found: Vec<(&str, usize)> = Vec::new();
    for (name, source) in &sources {
        let code = without_test_modules(&scan(source, language_of(name)));
        let occurrences = count_occurrences(code.as_bytes(), FAVOURITES_KEY_LITERAL.as_bytes());
        if occurrences > 0 {
            found.push((name.as_str(), occurrences));
        }
    }

    assert_eq!(
        found.len(),
        1,
        "the favourites key must be defined in exactly one file of the crate; \
         it was found in {found:?}"
    );
    assert_eq!(
        found[0].1, 1,
        "the favourites key must be defined exactly once; {} holds it {} time(s)",
        found[0].0, found[0].1
    );
}

/// The picker at the scale the models list will reach.
///
/// 500 models and 50 favourites is the case the lookup map exists for:
/// resolving each favourite with a linear scan of the list is 25,000 string
/// comparisons per render, and asking the favourites whether each model is one
/// of theirs is the same 25,000 again — against 550 for each of the two once
/// the list is indexed and the favourites are a set.
///
/// The assertions are about what the picker *shows*, because that is what a
/// broken index would break: every model listed, every favourite resolved,
/// and every model's own state — 50 pressed and 450 not.
#[test]
fn the_picker_resolves_the_favourites_at_the_scale_of_a_real_models_list() {
    let models: Vec<ModelEntry> = (0..500).map(|n| model(&format!("model-{n}"))).collect();
    let favourites = Favourites::from_ids((0..50).map(|n| id(&format!("model-{n}"))));

    let html = render(models, favourites);

    assert_eq!(
        count_testids(&html, "model-picker-model"),
        500,
        "every model must be listed"
    );
    assert_eq!(
        count_testids(&html, "model-picker-favourite"),
        50,
        "every favourite must resolve to a row"
    );
    assert_eq!(
        html.matches(r#"aria-pressed="true""#).count(),
        50,
        "exactly the favourited models are marked as pressed"
    );
    assert_eq!(
        html.matches(r#"aria-pressed="false""#).count(),
        450,
        "every other model is marked as not pressed"
    );
}

/// The picker is reachable: the shell has a route for it, and that route
/// renders it.
#[test]
fn the_picker_is_reachable_from_the_shell() {
    let source = include_str!("../src/app.rs");
    assert!(
        source.contains(r#"path!("/models")"#),
        "the shell must route /models to the picker"
    );

    let html = view! { <Models/> }.to_html();
    assert!(
        html.contains(r#"data-testid="model-picker""#),
        "the /models route must render the picker; html was: {html}"
    );
}
