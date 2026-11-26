//! Integration tests for the DOM-free decisions behind the remaining panels.
//!
//! The Python specifications are `static/js/document.js`, `static/js/dragSort.js`,
//! `static/js/documentLibrary.js`, `static/js/gallery.js`,
//! `routes/mcp/mcp_routes.py`, `routes/admin_wipe/admin_wipe_routes.py` and
//! `static/js/compare/`. The five critical invariants are each checked against
//! an independent expectation list, so stubbing a decision, skipping a built-in
//! server or loosening the host/wipe checks fails a test.
//!
//! `src/panels_more.rs` is included by path rather than imported from the
//! library: the crate-root wiring is owned by the integrator, and these tests
//! must exercise the exact source file in this change either way. The two shim
//! modules below expose the existing crate decisions the module reuses.

#[path = "../src/panels_more.rs"]
pub mod panels_more;

/// The existing stream-mode decision, shared with `crate::stream_state`.
pub mod stream_state {
    pub use odysseus_ui::stream_state::{ChatRunMode, DetachDecision, detach_decision};
}

/// The existing palette, shared with `crate::theme`.
pub mod theme {
    pub use odysseus_ui::theme::{SyntaxVars, syntax_vars, theme};
}

use {
    odysseus_ui::{
        stream_state::{ChatRunMode, detach_decision},
        theme::{syntax_vars, theme},
    },
    panels_more::{
        AuthorizeResponse, BUILTIN_NATIVE_TOOLS, CompareLayout, EditorTab, GalleryMode,
        GallerySelection, HighlightGrammar, HighlightToken, LibrarySort, LibraryTab, NativeTool,
        Registration, TabId, TabStrip, TitleEdit, TitleEditKey, WIPE_KINDS, WipeDecision, WipeKind,
        WipeRefusal, WipeTarget, authorize_response, builtin_registration, close_library,
        compare_columns, compare_layout, gallery_fetch_limit, highlight_decision, oauth_route,
        open_library, paste_back_action, register_native_tools, reorder_tabs, search_terms,
        short_tab_title, title_edit_decision,
    },
    std::collections::BTreeSet,
};

// --- T0901: tab order and inline title edits -------------------------------

/// Every drag pair over four tabs is a permutation: no duplicate, no loss, and
/// the dragged tab lands at the target's original position.
#[test]
fn drag_reorder_is_a_stable_permutation_for_every_pair() {
    let ids: Vec<TabId> = ["a", "b", "c", "d"].map(TabId::from).to_vec();
    let mut sorted_before = ids.clone();
    sorted_before.sort();

    for dragged in &ids {
        for target in &ids {
            let result = reorder_tabs(&ids, dragged, target).expect("both ids are present");
            assert_eq!(result.len(), ids.len());
            let unique: BTreeSet<&TabId> = result.iter().collect();
            assert_eq!(unique.len(), ids.len(), "a tab was duplicated");
            let mut sorted_after = result.clone();
            sorted_after.sort();
            assert_eq!(sorted_after, sorted_before, "a tab was lost");

            let target_at = ids
                .iter()
                .position(|id| id == target)
                .expect("target present");
            let dragged_at = result
                .iter()
                .position(|id| id == dragged)
                .expect("dragged present");
            assert_eq!(dragged_at, target_at);
            if dragged == target {
                assert_eq!(result, ids, "dropping on itself is a no-op");
            }
        }
    }
}

/// An unknown id cannot reorder anything, and a strip cannot be desynchronised.
#[test]
fn an_unknown_tab_id_is_refused_by_reorder() {
    let ids = [TabId::from("a"), TabId::from("b")];
    assert_eq!(reorder_tabs(&ids, &TabId::from("missing"), &ids[0]), None);
    assert_eq!(reorder_tabs(&ids, &ids[0], &TabId::from("missing")), None);

    let mut strip = TabStrip::new();
    assert!(strip.open(EditorTab::new("a".into(), "A")));
    assert!(strip.open(EditorTab::new("b".into(), "B")));
    assert!(!strip.reorder(&TabId::from("missing"), &TabId::from("a")));
    assert_eq!(
        strip.ids().map(TabId::as_str).collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert!(strip.reorder(&ids[0], &ids[1]));
    assert_eq!(
        strip.ids().map(TabId::as_str).collect::<Vec<_>>(),
        ["b", "a"]
    );
    assert_eq!(strip.tabs()[0].title(), "B");
    assert_eq!(strip.tabs()[1].title(), "A");
}

/// The strip never keeps an active id that is not open, and rename trims.
#[test]
fn tab_strip_keeps_active_tab_and_titles_consistent() {
    let mut strip = TabStrip::new();
    assert!(strip.open(EditorTab::new("a".into(), "First")));
    assert_eq!(strip.active().map(TabId::as_str), Some("a"));
    assert!(strip.open(EditorTab::new("b".into(), "Second")));
    assert!(strip.open(EditorTab::new("c".into(), "Third")));
    assert!(!strip.open(EditorTab::new("a".into(), "Duplicate")));
    assert!(strip.activate(&TabId::from("b")));
    assert!(!strip.activate(&TabId::from("missing")));
    assert!(strip.rename(&TabId::from("b"), "  Renamed  "));
    assert_eq!(strip.tabs()[1].title(), "Renamed");

    assert!(strip.close(&TabId::from("b")));
    assert_eq!(strip.active().map(TabId::as_str), Some("c"));
    assert!(!strip.close(&TabId::from("b")));
    assert!(strip.close(&TabId::from("c")));
    assert_eq!(strip.active().map(TabId::as_str), Some("a"));
    assert_eq!(strip.tabs().len(), 1);
}

/// The tab's display title and 24/22 truncation come from `document.js:302-303`.
#[test]
fn tab_titles_fall_back_to_untitled_and_truncate() {
    assert_eq!(short_tab_title("A short title"), "A short title");
    assert_eq!(
        short_tab_title("1234567890123456789012345678"),
        "1234567890123456789012..."
    );
    let blank = EditorTab::new("a".into(), "   ");
    assert_eq!(blank.display_title(), "Untitled");

    let mut strip = TabStrip::new();
    strip.open(EditorTab::new("a".into(), "A"));
    assert!(!strip.rename(&TabId::from("missing"), "Nope"));
}

/// Enter and blur commit a trimmed title; Escape keeps the old one.
#[test]
fn inline_title_edit_commits_or_cancels() {
    assert_eq!(
        title_edit_decision("  New title  ", TitleEditKey::Enter),
        TitleEdit::Commit {
            title: "New title".to_owned()
        }
    );
    assert_eq!(
        title_edit_decision("  New title  ", TitleEditKey::Blur),
        TitleEdit::Commit {
            title: "New title".to_owned()
        }
    );
    assert_eq!(
        title_edit_decision("  New title  ", TitleEditKey::Escape),
        TitleEdit::Cancel
    );
    assert_eq!(
        title_edit_decision("   ", TitleEditKey::Enter),
        TitleEdit::Commit {
            title: String::new()
        }
    );
}

// --- T0902: grammar and theme variables -----------------------------------

/// Unknown languages do not invent a grammar; `svg` highlights as `xml`.
#[test]
fn highlight_grammar_is_a_closed_set() {
    for (language, grammar, class) in [
        ("", HighlightGrammar::Plain, ""),
        ("text", HighlightGrammar::Plain, ""),
        ("md", HighlightGrammar::Markdown, "markdown"),
        ("MARKDOWN", HighlightGrammar::Markdown, "markdown"),
        ("html", HighlightGrammar::Html, "html"),
        ("svg", HighlightGrammar::Html, "xml"),
        ("xml", HighlightGrammar::Html, "xml"),
        ("csv", HighlightGrammar::Csv, "csv"),
        ("shell", HighlightGrammar::Code, "bash"),
        ("python", HighlightGrammar::Code, "python"),
        ("not-a-grammar", HighlightGrammar::Plain, ""),
    ] {
        let decision = highlight_decision(language);
        assert_eq!(decision.grammar(), grammar, "{language}");
        assert_eq!(decision.language_class(), class, "{language}");
        if grammar == HighlightGrammar::Plain {
            assert!(decision.tokens().is_empty(), "{language}");
        }
    }
}

/// Markdown, HTML, CSV and code each request their own token classes.
#[test]
fn token_classes_match_the_python_language_paths() {
    let markdown = highlight_decision("markdown");
    assert!(markdown.tokens().contains(&HighlightToken::HeadingMarker));
    assert!(markdown.tokens().contains(&HighlightToken::Bracket));

    let html = highlight_decision("html");
    assert!(html.tokens().contains(&HighlightToken::Tag));
    assert!(html.tokens().contains(&HighlightToken::Attribute));
    assert!(html.tokens().contains(&HighlightToken::Comment));

    let csv = highlight_decision("csv");
    assert!(csv.tokens().contains(&HighlightToken::HeaderCell));
    assert!(csv.tokens().contains(&HighlightToken::Field));

    let code = highlight_decision("python");
    for token in [
        HighlightToken::Keyword,
        HighlightToken::String,
        HighlightToken::Comment,
        HighlightToken::Number,
        HighlightToken::Function,
        HighlightToken::Builtin,
        HighlightToken::Variable,
        HighlightToken::Parameter,
    ] {
        assert!(code.tokens().contains(&token), "{token:?}");
    }
}

/// Every variable a token names is one `theme.rs` actually publishes.
#[test]
fn every_token_var_exists_in_the_theme() {
    let theme = theme("dark").expect("the dark theme is built in");
    let vars = syntax_vars(theme).expect("the dark theme parses");
    for token in [
        HighlightToken::Keyword,
        HighlightToken::String,
        HighlightToken::Comment,
        HighlightToken::Function,
        HighlightToken::Number,
        HighlightToken::Builtin,
        HighlightToken::Variable,
        HighlightToken::Parameter,
        HighlightToken::HeadingMarker,
        HighlightToken::Bracket,
        HighlightToken::Tag,
        HighlightToken::Attribute,
        HighlightToken::HeaderCell,
        HighlightToken::Field,
    ] {
        let var = token.theme_var();
        assert!(
            vars.iter().any(|(name, _)| name == var),
            "{var} is not a theme variable"
        );
    }
}

/// The colours a render receives are looked up from the theme, never invented.
#[test]
fn resolved_colours_come_from_the_theme() {
    let theme = theme("dark").expect("the dark theme is built in");
    let vars = syntax_vars(theme).expect("the dark theme parses");
    let resolved = highlight_decision("svg").resolve(&vars);
    assert_eq!(resolved.len(), highlight_decision("svg").tokens().len());
    for (token, var, value) in resolved {
        let from_theme = vars
            .iter()
            .find(|(name, _)| *name == var)
            .map(|(_, value)| value)
            .expect("the variable was just found");
        assert_eq!(value, from_theme, "{token:?}");
        assert!(from_theme.starts_with('#'), "{token:?}");
    }
}

// --- T0903: the library modal ---------------------------------------------

/// Opening resets filters; closing twice is a no-op the second time.
#[test]
fn library_open_resets_filters_and_close_is_idempotent() {
    let mut view = open_library(LibraryTab::Documents);
    view.set_search("report");
    view.set_language(Some("python"));
    view.set_sort(LibrarySort::Oldest);
    view.switch_tab(LibraryTab::Research);
    assert!(view.is_open());

    let reopened = open_library(LibraryTab::Chats);
    assert!(reopened.is_open());
    assert_eq!(reopened.tab(), LibraryTab::Chats);
    assert_eq!(
        reopened.query_params(0, 50),
        vec![
            ("sort", "recent".to_owned()),
            ("offset", "0".to_owned()),
            ("limit", "50".to_owned()),
        ]
    );

    assert!(close_library(&mut view));
    assert!(!close_library(&mut view));
    assert!(!view.is_open());
}

/// Query parameters keep Python's order and derive `archived` from the tab.
#[test]
fn library_query_params_keep_the_python_order() {
    let mut view = open_library(LibraryTab::Documents);
    view.set_search("two words");
    view.set_language(Some("csv"));
    view.set_sort(LibrarySort::Edits);
    assert_eq!(
        view.query_params(20, 50),
        vec![
            ("sort", "edits".to_owned()),
            ("offset", "20".to_owned()),
            ("limit", "50".to_owned()),
            ("search", "two words".to_owned()),
            ("language", "csv".to_owned()),
        ]
    );
    view.switch_tab(LibraryTab::Archive);
    assert_eq!(
        view.query_params(0, 50)
            .last()
            .map(|(key, value)| (*key, value.as_str())),
        Some(("archived", "true"))
    );
}

/// Search terms are deduplicated and longest first, with stable ties.
#[test]
fn library_search_terms_are_deduplicated_and_longest_first() {
    assert_eq!(
        search_terms("  cat category cat  "),
        vec!["category".to_owned(), "cat".to_owned()]
    );
    assert_eq!(search_terms("   "), Vec::<String>::new());
    for tab in [
        LibraryTab::Chats,
        LibraryTab::Documents,
        LibraryTab::Research,
        LibraryTab::Archive,
    ] {
        assert_eq!(LibraryTab::parse(tab.as_str()), Some(tab));
        assert_ne!(tab.header_label(), "");
    }
    assert_eq!(LibraryTab::parse("unknown"), None);
    assert_eq!(LibrarySort::MostMessages.as_str(), "most-messages");
}

// --- T1816: gallery grid and selection ------------------------------------

/// The fetch limit mirrors `_computeFetchLimit`, including both clamps.
#[test]
fn gallery_fetch_limit_uses_columns_rows_and_both_clamps() {
    // 1100 / 168 = 6 columns; ceil(900 / 200) + 2 = 7 rows.
    assert_eq!(gallery_fetch_limit(1100, 900), 42);
    assert_eq!(gallery_fetch_limit(0, 0), 24);
    assert_eq!(gallery_fetch_limit(100_000, 100_000), 100);
    assert_eq!(gallery_fetch_limit(168, 200), 24);
}

/// Browse clicks never select; leaving select mode clears every selection.
#[test]
fn gallery_selection_is_closed_outside_select_mode() {
    let mut selection = GallerySelection::default();
    assert_eq!(selection.mode(), GalleryMode::Browse);
    assert!(!selection.toggle("one"));
    assert_eq!(selection.count(), 0);

    selection.enter_select_mode();
    assert_eq!(selection.mode(), GalleryMode::Select);
    assert!(selection.toggle("one"));
    assert!(selection.toggle("two"));
    assert!(selection.is_selected("one"));
    assert_eq!(selection.count(), 2);

    selection.select_all(&["three", "four", "three"]);
    assert_eq!(selection.count(), 2);
    assert!(!selection.is_selected("one"));
    assert!(selection.is_selected("three"));

    selection.exit_select_mode();
    assert_eq!(selection.mode(), GalleryMode::Browse);
    assert_eq!(selection.count(), 0);
    assert!(!selection.toggle("three"));
}

// --- T2010: MCP routes and the authorize response -------------------------

/// Only the three OAuth paths classify; a typo lands in `Other`.
#[test]
fn mcp_oauth_routes_are_a_closed_set() {
    use panels_more::McpOAuthRoute;
    assert_eq!(
        oauth_route("GET", "/api/mcp/oauth/authorize/server-1"),
        McpOAuthRoute::Authorize
    );
    assert_eq!(
        oauth_route("GET", "/api/mcp/oauth/callback"),
        McpOAuthRoute::Callback
    );
    assert_eq!(
        oauth_route("POST", "/api/mcp/oauth/exchange/server-1"),
        McpOAuthRoute::Exchange
    );
    for (method, path) in [
        ("POST", "/api/mcp/oauth/authorize/server-1"),
        ("GET", "/api/mcp/oauth/exchange/server-1"),
        ("GET", "/api/mcp/oauth/authorize/"),
        ("GET", "/api/mcp/oauth/authorize/a/b"),
        ("GET", "/api/mcp/servers"),
    ] {
        assert_eq!(oauth_route(method, path), McpOAuthRoute::Other, "{path}");
    }
}

/// 302 only for an exact loopback authority; every other host gets paste-back.
///
/// The Python's `startswith` also called `localhost.example.com` local, which
/// redirected a remote user to a callback their machine could never receive.
#[test]
fn authorize_redirects_only_for_exact_local_hosts() {
    for host in [
        "localhost",
        "LOCALHOST",
        "localhost:8000",
        "127.0.0.1",
        "127.0.0.1:8080",
        "[::1]",
        "[::1]:3000",
    ] {
        assert_eq!(
            authorize_response(host),
            AuthorizeResponse::Redirect302,
            "{host} is the local machine"
        );
    }
    for host in [
        "",
        "odysseus.example",
        "localhost.example.com",
        "127.0.0.1.evil.com",
        "user@localhost",
        "localhost/path",
        "localhost?code=x",
        "local host",
        "::1",
        "[::1]extra",
        "127.0.0.1.",
        "localhost.example.com:443",
    ] {
        assert_eq!(
            authorize_response(host),
            AuthorizeResponse::HtmlPasteBack,
            "{host} must not get a redirect"
        );
    }
}

/// The paste-back form stays relative and escapes the server id in the action.
#[test]
fn paste_back_action_is_relative_and_escaped() {
    assert_eq!(
        paste_back_action("server-1"),
        "/api/mcp/oauth/exchange/server-1"
    );
    assert_eq!(
        paste_back_action("a\" onmouseover=\"bad()"),
        "/api/mcp/oauth/exchange/a&quot; onmouseover=&quot;bad()"
    );
    assert!(paste_back_action("x").starts_with("/api/"));
}

// --- T2011: built-in servers as native tools ------------------------------

/// Every built-in server in the Python tool map registers a native tool.
///
/// The expected ids and names are pinned here independently of the constant in
/// the module, so dropping a server from the registry fails this test.
#[test]
fn every_builtin_server_registers_a_native_tool() {
    let expected: [(&str, &str); 5] = [
        ("bash", "bash"),
        ("python", "python"),
        ("filesystem", "read_file"),
        ("web_search", "web_search"),
        ("web_fetch", "web_fetch"),
    ];
    // T1809: generate_image has no Rust backend and must never be registered.
    assert_eq!(builtin_registration("image_gen"), Registration::External);
    assert_eq!(
        register_native_tools(&["image_gen"]),
        Vec::<&NativeTool>::new()
    );
    assert_eq!(BUILTIN_NATIVE_TOOLS.len(), expected.len());
    for (server_id, tool_name) in expected {
        let registration = builtin_registration(server_id);
        assert!(
            matches!(registration, Registration::Native(tool) if tool.server_id == server_id && tool.tool_name == tool_name),
            "{server_id} must register as {tool_name}"
        );
        let registered = register_native_tools(&[server_id, server_id]);
        assert_eq!(registered.len(), 1, "{server_id} must register once");
        assert_eq!(registered[0].name(), tool_name);
    }
}

/// A non-built-in id is not silently registered as a native tool.
#[test]
fn user_servers_and_unknown_ids_are_not_native_tools() {
    for id in ["custom_server", "builtin_browser", "", "memory"] {
        assert_eq!(builtin_registration(id), Registration::External, "{id}");
    }
    assert!(register_native_tools(&["custom_server", "bash"]).contains(&&BUILTIN_NATIVE_TOOLS[0]));
    assert_eq!(register_native_tools(&["custom_server"]).len(), 0);
}

// --- T2303: side-by-side compare ------------------------------------------

/// The compare layout reuses the existing attachment decision for every count.
#[test]
fn compare_is_side_by_side_and_never_detached() {
    for pane_count in 1..=8 {
        let layout: CompareLayout = compare_layout(pane_count).expect("1..=8 panes are valid");
        assert_eq!(layout.pane_count, pane_count);
        assert_eq!(layout.columns, pane_count.min(4));
        assert_eq!(layout.run_mode, ChatRunMode::Compare);
        assert_eq!(layout.detach, detach_decision(ChatRunMode::Compare));
        assert_eq!(
            layout.detach,
            odysseus_ui::stream_state::DetachDecision::AttachedOnly
        );
        assert_ne!(layout.run_mode, ChatRunMode::Single);
    }
    assert_eq!(compare_columns(0), None);
    assert_eq!(compare_columns(9), None);
    assert_eq!(compare_layout(0), None);
    assert_eq!(compare_layout(9), None);
}

// --- T2308: danger-zone wipes ---------------------------------------------

/// An exact typed target name is the only way to confirm a wipe.
#[test]
fn a_wipe_requires_the_exact_typed_target_name() {
    for kind in WIPE_KINDS {
        let target = WipeTarget::Category(kind);
        assert_eq!(WipeKind::parse(kind.as_str()), Some(kind));
        assert_eq!(WipeTarget::parse(kind.as_str()), Some(target));
        assert_eq!(target.confirmation_name(), kind.as_str());
        assert_eq!(target.kinds(), vec![kind]);

        let armed = panels_more::arm_wipe(target);
        let decision = armed.confirm(kind.as_str());
        assert!(
            matches!(decision, WipeDecision::Confirmed(confirmed) if confirmed.target() == target && confirmed.kinds() == vec![kind]),
            "{kind:?} must be wipable with its exact name"
        );

        for wrong in ["", "Gallery", "gallery ", "gallery images", "chats", "all"] {
            if wrong == kind.as_str() {
                continue;
            }
            assert_eq!(
                panels_more::arm_wipe(target).confirm(wrong),
                WipeDecision::Refused(WipeRefusal::NameMismatch {
                    expected: kind.as_str()
                }),
                "{wrong} must refuse to wipe {kind:?}"
            );
        }
    }
}

/// The all-category target requires its own exact name and covers every kind.
#[test]
fn the_all_target_requires_its_own_name_and_covers_every_kind() {
    let target = WipeTarget::parse("__all__").expect("__all__ is a target");
    assert_eq!(target, WipeTarget::All);
    assert_eq!(target.confirmation_name(), "__all__");
    assert_eq!(target.kinds(), WIPE_KINDS.to_vec());

    let decision = panels_more::arm_wipe(target).confirm("__all__");
    let confirmed_kinds = match decision {
        WipeDecision::Confirmed(confirmed) => confirmed.kinds(),
        WipeDecision::Refused(_) => Vec::new(),
    };
    assert_eq!(confirmed_kinds, WIPE_KINDS.to_vec());
    for wrong in ["all", "__ALL__x", "chats", ""] {
        assert!(matches!(
            panels_more::arm_wipe(target).confirm(wrong),
            WipeDecision::Refused(_)
        ));
    }
    assert_eq!(WipeTarget::parse("nope"), None);
    assert_eq!(WipeKind::parse("unknown"), None);
}
