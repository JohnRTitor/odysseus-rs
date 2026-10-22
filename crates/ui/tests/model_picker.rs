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
};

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

/// The source of the crate, with its comments removed.
///
/// Comments are stripped because the crate *talks* about `style=` in its
/// documentation and in its tests; what matters is whether the code writes one.
fn code_without_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut chars = source.chars().peekable();
    let mut in_block_comment = false;
    let mut in_string = false;
    let mut in_char = false;

    while let Some(c) = chars.next() {
        if in_block_comment {
            if c == '*' && chars.peek() == Some(&'/') {
                chars.next();
                in_block_comment = false;
            }
            continue;
        }
        if in_string || in_char {
            out.push(c);
            if c == '\\' {
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                }
                continue;
            }
            if (in_string && c == '"') || (in_char && c == '\'') {
                in_string = false;
                in_char = false;
            }
            continue;
        }
        match c {
            '/' if chars.peek() == Some(&'/') => {
                for skipped in chars.by_ref() {
                    if skipped == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                in_block_comment = true;
            }
            '"' => {
                in_string = true;
                out.push(c);
            }
            '\'' => {
                in_char = true;
                out.push(c);
            }
            _ => out.push(c),
        }
    }

    out
}

/// The crate's own source files, as `(name, contents)`.
///
/// Read from disk rather than `include_str!` so that a file added later is
/// covered without editing this list.
fn crate_sources() -> Vec<(String, String)> {
    let mut sources = Vec::new();
    for entry in std::fs::read_dir("src").expect("the crate's src directory") {
        let path = entry.expect("a directory entry").path();
        let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
            continue;
        };
        if !extension.eq_ignore_ascii_case("rs") && !extension.eq_ignore_ascii_case("js") {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        let contents = std::fs::read_to_string(&path).expect("a readable source file");
        sources.push((name, contents));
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
#[test]
fn no_source_file_in_the_crate_writes_an_inline_style_attribute() {
    let sources = crate_sources();
    assert!(
        sources.len() >= 4,
        "the scan must cover the crate's source files, found {}",
        sources.len()
    );

    for (name, source) in sources {
        // The test modules assert on `style=` themselves, so they are not
        // part of the code being scanned.
        let code = source
            .split_once("#[cfg(test)]")
            .map_or(source.as_str(), |(code, _tests)| code);
        let code = code_without_comments(code);

        for forbidden in ["style=", "cssText"] {
            assert!(
                !code.contains(forbidden),
                "{name} writes `{forbidden}`; CSP blocks a style attribute in markup \
                 parsed via innerHTML just as it does in server-rendered HTML"
            );
        }
    }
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
