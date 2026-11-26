//! Behavioural tests for the pure email policies in
//! `odysseus_services::email_policy`.
//!
//! Every value is injected: no socket, clock, database or wall-clock sleep is
//! used. The assertions are deliberately exact — a stubbed policy that simply
//! picked a default, served a non-image, auto-sent an HTTPS link, or forgot a
//! checkpoint would fail them.

use odysseus_services::email_policy::{
    CleanupAction, CleanupRefusal, DefaultAccountRow, DefaultError, Delivery, InlineImageRefusal,
    MAX_THREAD_TEXT_BYTES, MimePartRef, QuoteBoundaryKind, SpamSignal, TriageCheckpoint,
    UnsubscribeMethod, UnsubscribeRefusal, UnsubscribeSelection, UnsubscribeSignals,
    cleanup_decision, dedupe_unsubscribe_candidates, execute_unsubscribe_decision,
    first_quote_boundary, is_html_quote_container, normalize_defaults,
    parse_list_unsubscribe_header, parse_text_thread, select_inline_image, triage_decision,
    triage_outcome, unsubscribe_candidate,
};

// ─── T1603 ──────────────────────────────────────────────────────────────────

fn account(
    id: &str,
    owner: Option<&str>,
    is_default: bool,
    created: Option<&str>,
) -> DefaultAccountRow {
    DefaultAccountRow {
        id: id.to_owned(),
        owner: owner.map(ToOwned::to_owned),
        is_default,
        created_at: created.map(ToOwned::to_owned),
    }
}

#[test]
fn one_default_per_owner_scope_is_normalized() {
    let rows = [
        account("alice-a", Some("alice"), true, Some("2024-01-01")),
        account("alice-b", Some("alice"), false, Some("2025-01-01")),
        account("bob-a", Some("bob"), true, Some("2024-06-01")),
        account("legacy", None, true, Some("2023-01-01")),
        account("legacy-empty", Some(""), false, None),
    ];

    let normalized = normalize_defaults(&rows).expect("one default per scope must normalize");
    assert_eq!(normalized.defaults.len(), 3);
    assert_eq!(normalized.defaults[""], "legacy");
    assert_eq!(normalized.defaults["alice"], "alice-a");
    assert_eq!(normalized.defaults["bob"], "bob-a");
}

#[test]
fn duplicate_default_in_one_normalized_scope_raises_instead_of_picking_one() {
    // `None` and `Some("")` are one SQL scope via COALESCE(owner, '').
    let rows = [
        account("legacy-new", Some(""), true, Some("2025-01-01")),
        account("legacy-old", None, true, Some("2024-01-01")),
    ];

    assert_eq!(
        normalize_defaults(&rows),
        Err(DefaultError::DuplicateDefault {
            owner: String::new(),
            first_id: "legacy-old".to_owned(),
            duplicate_id: "legacy-new".to_owned(),
        })
    );
    let message = normalize_defaults(&rows).unwrap_err().to_string();
    assert!(message.contains("legacy-old"), "{message}");
    assert!(message.contains("legacy-new"), "{message}");
}

#[test]
fn duplicate_default_error_uses_id_as_final_tiebreak() {
    let rows = [
        account("b", Some("alice"), true, None),
        account("a", Some("alice"), true, None),
    ];
    assert_eq!(
        normalize_defaults(&rows),
        Err(DefaultError::DuplicateDefault {
            owner: "alice".to_owned(),
            first_id: "a".to_owned(),
            duplicate_id: "b".to_owned(),
        })
    );
}

#[test]
fn a_missing_created_at_sorts_after_a_present_one() {
    let rows = [
        account("no-date", Some("alice"), true, None),
        account("dated", Some("alice"), true, Some("2020-01-01")),
    ];
    let error = normalize_defaults(&rows).unwrap_err();
    assert_eq!(
        error,
        DefaultError::DuplicateDefault {
            owner: "alice".to_owned(),
            first_id: "dated".to_owned(),
            duplicate_id: "no-date".to_owned(),
        }
    );
}

#[test]
fn non_default_rows_cannot_create_a_default() {
    let rows = [
        account("a", Some("alice"), false, None),
        account("b", None, false, Some("2020-01-01")),
    ];
    assert!(
        normalize_defaults(&rows)
            .expect("no defaults is valid")
            .defaults
            .is_empty()
    );
    assert!(
        normalize_defaults(&[])
            .expect("empty input is valid")
            .defaults
            .is_empty()
    );
}

// ─── T1606 ──────────────────────────────────────────────────────────────────

#[test]
fn gmail_attribution_is_detected_with_sender_and_date_meta() {
    let boundary =
        first_quote_boundary("Thanks.\nOn May 5, 2026, Alice <a@example.com> wrote:\n> quoted")
            .expect("an attribution line is a quote boundary");
    assert_eq!(boundary.kind, QuoteBoundaryKind::Attribution);
    assert_eq!(boundary.line, 1);
    assert_eq!(boundary.depth, 0);
    assert_eq!(
        boundary.meta.as_deref(),
        Some("Alice <a@example.com> · May 5, 2026")
    );
}

#[test]
fn original_message_and_outlook_headers_are_quote_boundaries() {
    let original = first_quote_boundary("Reply.\n-----Original Message-----\nFrom: Bob")
        .expect("original message delimiter");
    assert_eq!(original.kind, QuoteBoundaryKind::OriginalMessage);
    assert_eq!(original.line, 1);

    let outlook = first_quote_boundary(
        "From: Alice <a@example.com>\nSent: May 5, 2026\nSubject: Re: Hi\n\nBody",
    )
    .expect("outlook header block");
    assert_eq!(outlook.kind, QuoteBoundaryKind::OutlookHeader);
    assert_eq!(outlook.line, 0);
    assert_eq!(
        outlook.meta.as_deref(),
        Some("Alice <a@example.com> · May 5, 2026")
    );
}

#[test]
fn a_quote_prefix_is_a_boundary_and_counts_nested_markers() {
    let one = first_quote_boundary("Latest.\n> quoted").expect("quote prefix boundary");
    assert_eq!(one.kind, QuoteBoundaryKind::QuotePrefix);
    assert_eq!(one.line, 1);
    assert_eq!(one.depth, 1);
    assert_eq!(one.meta, None);

    let two = first_quote_boundary("Latest.\n> > nested").expect("nested quote boundary");
    assert_eq!(two.depth, 2);
}

#[test]
fn cjk_attribution_is_detected() {
    let boundary =
        first_quote_boundary("返信です。\n2026年5月11日 21:28 <alice@example.com> のメッセージ:")
            .expect("CJK attribution");
    assert_eq!(boundary.kind, QuoteBoundaryKind::CjkAttribution);
    assert_eq!(boundary.line, 1);
}

#[test]
fn unquoted_and_oversized_bodies_have_no_thread() {
    assert_eq!(parse_text_thread("Just one ordinary message."), None);
    assert_eq!(parse_text_thread(""), None);
    assert_eq!(
        parse_text_thread(&"x".repeat(MAX_THREAD_TEXT_BYTES + 1)),
        None
    );
    assert_eq!(
        first_quote_boundary(&"x".repeat(MAX_THREAD_TEXT_BYTES + 1)),
        None
    );
}

#[test]
fn gmail_reply_splits_into_two_turns_without_double_counting() {
    let turns = parse_text_thread("New reply text.\nOn May 5, 2026, Alice wrote:\n> Quoted line.")
        .expect("thread with quoted material");
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].level, 0);
    assert_eq!(turns[0].body_html, "New reply text.");
    assert_eq!(turns[0].meta, None);
    assert_eq!(turns[1].level, 1);
    assert_eq!(turns[1].body_html, "Quoted line.");
    assert_eq!(turns[1].meta.as_deref(), Some("Alice · May 5, 2026"));
}

#[test]
fn attribution_without_a_deeper_quote_is_its_own_step() {
    let turns =
        parse_text_thread("Reply.\nOn May 5, 2026, Bob wrote:\nOlder content.").expect("thread");
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].level, 0);
    assert_eq!(turns[0].body_html, "Reply.");
    assert_eq!(turns[1].level, 1);
    assert_eq!(turns[1].body_html, "Older content.");
    assert_eq!(turns[1].meta.as_deref(), Some("Bob · May 5, 2026"));
}

#[test]
fn nested_quote_levels_are_preserved() {
    let turns =
        parse_text_thread("Top.\n> First quote.\n> On May 5, 2026, Alice wrote:\n>> Second quote.")
            .expect("nested thread");
    assert_eq!(turns.len(), 3);
    assert_eq!(
        turns.iter().map(|turn| turn.level).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert_eq!(turns[1].body_html, "First quote.");
    assert_eq!(turns[2].body_html, "Second quote.");
    assert_eq!(turns[2].meta.as_deref(), Some("Alice · May 5, 2026"));
}

#[test]
fn thread_bodies_are_escaped_and_urls_are_linkified() {
    let turns = parse_text_thread(
        "See https://example.com/x <b>now</b>\nOn May 5, 2026, Alice wrote:\n> old",
    )
    .expect("thread");
    let html = &turns[0].body_html;
    assert!(html.contains("&lt;b&gt;now&lt;/b&gt;"), "{html}");
    assert!(html.contains("<a href=\"https://example.com/x\""), "{html}");
    assert!(html.contains("rel=\"noopener\""), "{html}");
}

#[test]
fn html_quote_wrappers_are_recognized() {
    assert!(is_html_quote_container("blockquote", &[], None, None));
    assert!(is_html_quote_container(
        "div",
        &["gmail_quote", "mime"],
        None,
        None
    ));
    assert!(is_html_quote_container(
        "div",
        &["yahoo_quoted"],
        None,
        None
    ));
    assert!(is_html_quote_container(
        "div",
        &[],
        Some("divRplyFwdMsg"),
        None
    ));
    assert!(is_html_quote_container("DIV", &[], None, Some("CITE")));
    assert!(!is_html_quote_container("div", &["signature"], None, None));
    assert!(!is_html_quote_container("span", &[], None, Some("cite")));
}

// ─── T1608 ──────────────────────────────────────────────────────────────────

fn part(cid: Option<&str>, content_type: &str) -> MimePartRef {
    MimePartRef {
        content_id: cid.map(ToOwned::to_owned),
        content_type: content_type.to_owned(),
        is_multipart: false,
        disposition: String::new(),
        has_filename: false,
    }
}

#[test]
fn matching_image_is_selected_with_its_candidate_index() {
    let mut container = part(None, "multipart/related");
    container.is_multipart = true;
    let parts = [
        part(Some("ignored"), "text/plain"),
        container,
        part(Some("other@example.com"), "image/jpeg"),
        part(Some("<logo@example.com>"), "image/png"),
    ];
    let selected =
        select_inline_image(&parts, " <logo@example.com> ").expect("matching inline image");
    assert_eq!(selected.part_index, 1);
    assert_eq!(selected.content_type, "image/png");
}

#[test]
fn a_non_image_with_a_matching_content_id_is_refused() {
    let parts = [part(Some("cid-1"), "application/pdf")];
    assert_eq!(
        select_inline_image(&parts, "cid-1"),
        Err(InlineImageRefusal::NotAnImage)
    );

    let mut attached_text = part(Some("cid-1"), "text/plain");
    attached_text.disposition = "attachment; filename=note.txt".to_owned();
    assert_eq!(
        select_inline_image(&[attached_text], "cid-1"),
        Err(InlineImageRefusal::NotAnImage)
    );
}

#[test]
fn missing_and_unknown_content_ids_have_distinct_refusals() {
    let parts = [part(Some("cid-1"), "image/png")];
    assert_eq!(
        select_inline_image(&parts, ""),
        Err(InlineImageRefusal::MissingContentId)
    );
    assert_eq!(
        select_inline_image(&parts, "<>"),
        Err(InlineImageRefusal::MissingContentId)
    );
    assert_eq!(
        select_inline_image(&parts, "nope"),
        Err(InlineImageRefusal::NotFound)
    );
}

#[test]
fn media_type_check_is_case_insensitive() {
    let parts = [part(Some("cid-1"), "IMAGE/PNG")];
    assert!(select_inline_image(&parts, "cid-1").is_ok());
}

#[test]
fn attached_message_containers_are_considered_but_plain_multipart_is_skipped() {
    let mut attached = part(Some("cid-1"), "message/rfc822");
    attached.is_multipart = true;
    attached.disposition = "attachment".to_owned();
    assert_eq!(
        select_inline_image(&[attached.clone()], "cid-1"),
        Err(InlineImageRefusal::NotAnImage)
    );

    let mut container = part(Some("cid-1"), "multipart/related");
    container.is_multipart = true;
    assert_eq!(
        select_inline_image(&[container], "cid-1"),
        Err(InlineImageRefusal::NotFound)
    );
}

// ─── T1617 ──────────────────────────────────────────────────────────────────

#[test]
fn list_unsubscribe_header_parses_mailto_and_url_only() {
    let methods = parse_list_unsubscribe_header(Some(
        "<mailto:list@example.com?subject=unsubscribe&body=remove%20me>, \
         <https://example.com/unsubscribe/token>, <ftp://example.com/x>",
    ));
    assert_eq!(
        methods,
        vec![
            UnsubscribeMethod::Mailto {
                target: "list@example.com".to_owned(),
                subject: "unsubscribe".to_owned(),
                body: "remove me".to_owned(),
            },
            UnsubscribeMethod::Url {
                target: "https://example.com/unsubscribe/token".to_owned(),
            },
        ]
    );
    assert!(methods[0].executable());
    assert!(!methods[1].executable());
    assert_eq!(methods[0].kind(), "mailto");
    assert_eq!(methods[1].kind(), "url");
}

#[test]
fn list_unsubscribe_drops_injected_addresses_and_duplicate_targets() {
    let methods = parse_list_unsubscribe_header(Some(
        "<mailto:ok@example.com>, <mailto:ok@example.com>, <mailto:bad%0Acc@example.com>",
    ));
    assert_eq!(methods.len(), 1);
    assert_eq!(methods[0].target(), "ok@example.com");
    assert_eq!(parse_list_unsubscribe_header(None), Vec::new());
    assert_eq!(parse_list_unsubscribe_header(Some("   ")), Vec::new());
}

#[test]
fn mailto_query_values_are_decoded_sanitized_and_bounded() {
    let methods = parse_list_unsubscribe_header(Some(
        "<mailto:list@example.com?subject=Hello+there%0D%0AWorld&body=line1%0Aline2>",
    ));
    assert_eq!(methods.len(), 1);
    assert_eq!(methods[0].kind(), "mailto");
    let UnsubscribeMethod::Mailto { subject, body, .. } = &methods[0] else {
        return;
    };
    assert_eq!(subject, "Hello there World");
    assert_eq!(body, "line1\nline2");

    let long_body = "x".repeat(1_100);
    let methods =
        parse_list_unsubscribe_header(Some(&format!("<mailto:l@example.com?body={long_body}>")));
    assert_eq!(methods.len(), 1);
    assert_eq!(methods[0].kind(), "mailto");
    let UnsubscribeMethod::Mailto { body, .. } = &methods[0] else {
        return;
    };
    assert_eq!(body.chars().count(), 1000);
}

#[test]
fn candidate_requires_a_list_unsubscribe_header() {
    let signals = UnsubscribeSignals {
        uid: "12",
        folder: "INBOX",
        subject: "Limited time discount",
        precedence: "bulk",
        ..UnsubscribeSignals::default()
    };
    assert!(unsubscribe_candidate(signals, None).is_none());
}

#[test]
fn candidate_scores_bulk_newsletter_and_prefers_mailto() {
    let signals = UnsubscribeSignals {
        uid: "12",
        folder: "INBOX",
        message_id: "<m@example.com>",
        subject: "Limited time discount",
        from: "Shop <deals@example.com>",
        list_id: "Shop Deals <deals.example.com>",
        precedence: "bulk",
        auto_submitted: "auto-generated",
        spam: Some(SpamSignal {
            is_spam: true,
            reason: "marketing blast",
        }),
    };
    let candidate = unsubscribe_candidate(
        signals,
        Some("<mailto:unsubscribe@example.com?subject=unsubscribe>"),
    )
    .expect("bulk newsletter candidate");
    assert_eq!(candidate.uid, "12");
    assert_eq!(candidate.score, 100);
    assert!(candidate.can_execute);
    assert!(
        candidate
            .reasons
            .iter()
            .any(|reason| reason == "marketing blast")
    );
    assert!(
        candidate
            .reasons
            .iter()
            .any(|reason| reason == "precedence=bulk")
    );
    assert_eq!(
        candidate
            .recommended_method
            .as_ref()
            .map(UnsubscribeMethod::kind),
        Some("mailto")
    );
    assert_eq!(candidate.from_address, "deals@example.com");
    assert_eq!(candidate.from_name, "Shop");
    assert_eq!(candidate.spam_reason, "marketing blast");
}

#[test]
fn web_only_candidate_is_never_executable() {
    let candidate = unsubscribe_candidate(
        UnsubscribeSignals {
            uid: "9",
            subject: "Newsletter",
            ..UnsubscribeSignals::default()
        },
        Some("<https://example.com/unsubscribe/token>"),
    )
    .expect("web candidate");
    assert!(!candidate.can_execute);
    assert_eq!(candidate.score, 55);
    assert_eq!(
        candidate
            .recommended_method
            .as_ref()
            .map(UnsubscribeMethod::kind),
        Some("url")
    );
}

#[test]
fn dedupe_collapses_one_list_and_keeps_the_highest_scoring_fields() {
    let first = unsubscribe_candidate(
        UnsubscribeSignals {
            uid: "12",
            subject: "Sale one",
            list_id: "deals.example.com",
            ..UnsubscribeSignals::default()
        },
        Some("<mailto:unsubscribe@example.com>"),
    )
    .expect("first candidate");
    let second = unsubscribe_candidate(
        UnsubscribeSignals {
            uid: "13",
            subject: "Sale two",
            list_id: "deals.example.com",
            precedence: "bulk",
            ..UnsubscribeSignals::default()
        },
        Some("<mailto:unsubscribe@example.com>"),
    )
    .expect("second candidate");

    let deduped = dedupe_unsubscribe_candidates(&[first, second]);
    assert_eq!(deduped.len(), 1);
    assert_eq!(deduped[0].duplicate_count, 2);
    assert_eq!(deduped[0].duplicate_uids, ["12", "13"]);
    assert_eq!(deduped[0].candidate.subject, "Sale two");
    // 45 (header) + 20 (list id) + 20 (bulk precedence) + 10 ("Sale" subject).
    assert_eq!(deduped[0].candidate.score, 95);
}

#[test]
fn web_only_header_is_never_auto_executed() {
    assert_eq!(
        execute_unsubscribe_decision(
            Some("<https://example.com/unsubscribe/token>"),
            Some("<https://example.com/unsubscribe/token>"),
            UnsubscribeSelection { method_index: 0 },
        ),
        Err(UnsubscribeRefusal::WebOnly)
    );
}

#[test]
fn a_header_changed_between_scan_and_reread_fails_closed() {
    assert_eq!(
        execute_unsubscribe_decision(
            Some("<mailto:old@example.com>"),
            Some("<mailto:attacker@evil.example>"),
            UnsubscribeSelection { method_index: 0 },
        ),
        Err(UnsubscribeRefusal::HeaderChanged)
    );
    assert_eq!(
        execute_unsubscribe_decision(
            Some("<mailto:old@example.com>"),
            None,
            UnsubscribeSelection { method_index: 0 },
        ),
        Err(UnsubscribeRefusal::HeaderChanged)
    );
}

#[test]
fn execute_uses_only_the_fresh_header_and_mailto_methods() {
    let header = "<https://example.com/unsubscribe>, <mailto:list@example.com?subject=Please%20remove&body=stop>";
    let send = execute_unsubscribe_decision(
        Some(header),
        Some(header),
        // Out-of-range index falls back to the first mailto, not the URL.
        UnsubscribeSelection { method_index: 7 },
    )
    .expect("mailto send from the re-read header");
    assert_eq!(send.target, "list@example.com");
    assert_eq!(send.subject, "Please remove");
    assert_eq!(send.body, "stop");
    assert!(!send.target.contains("example.com/unsubscribe"));
}

#[test]
fn execute_without_a_header_refuses() {
    assert_eq!(
        execute_unsubscribe_decision(None, None, UnsubscribeSelection { method_index: 0 },),
        Err(UnsubscribeRefusal::NoHeader)
    );
}

#[test]
fn cleanup_accepts_only_junk_or_delete_and_numeric_unique_uids() {
    let plan = cleanup_decision(" JUNK ", &["12", "", "abc", "12", " 13 "])
        .expect("junk cleanup with deduped numeric UIDs");
    assert_eq!(plan.action, CleanupAction::Junk);
    assert_eq!(plan.action.folder(), "Junk");
    assert_eq!(plan.action.role(), "junk");
    assert_eq!(plan.uids, ["12", "13"]);

    let plan = cleanup_decision("delete", &["42"]).expect("trash cleanup");
    assert_eq!(plan.action, CleanupAction::Trash);
    assert_eq!(plan.action.folder(), "Trash");
    assert_eq!(plan.action.role(), "trash");

    assert_eq!(
        cleanup_decision("archive", &["1"]),
        Err(CleanupRefusal::UnsupportedAction)
    );
    assert_eq!(
        cleanup_decision("junk", &["", "abc"]),
        Err(CleanupRefusal::NoUids)
    );
}

// ─── T1624 ──────────────────────────────────────────────────────────────────

#[test]
fn a_resumed_run_after_a_crash_does_not_re_alert() {
    let prior = TriageCheckpoint::default();
    let urgent = ["acct-a:1", "acct-a:2"];

    let decision = triage_decision(&prior, &urgent);
    assert_eq!(decision.alert(), ["acct-a:1", "acct-a:2"]);
    // A crash happens after delivery: the only surviving value is the
    // checkpoint committed atomically with the decision.
    let persisted: Vec<String> = decision
        .clone()
        .commit()
        .notified()
        .map(ToOwned::to_owned)
        .collect();
    let after_crash = TriageCheckpoint::from_persisted(persisted);
    assert!(after_crash.has_alerted("acct-a:1"));
    assert!(after_crash.has_alerted("acct-a:2"));

    let resumed = triage_decision(&after_crash, &urgent);
    assert!(resumed.is_noop());
    assert_eq!(resumed.alert(), [] as [String; 0]);
    assert_eq!(resumed, triage_decision(&after_crash, &urgent));
}

#[test]
fn a_failed_delivery_leaves_the_checkpoint_for_a_retry() {
    let prior = TriageCheckpoint::default();
    let decision = triage_decision(&prior, &["acct-a:1"]);
    let unchanged = triage_outcome(&prior, decision, Delivery::Failed);
    assert_eq!(unchanged, prior);
    assert!(!unchanged.has_alerted("acct-a:1"));

    let retry = triage_decision(&unchanged, &["acct-a:1"]);
    assert_eq!(retry.alert(), ["acct-a:1"]);
    let committed = triage_outcome(&unchanged, retry, Delivery::Delivered);
    assert!(committed.has_alerted("acct-a:1"));
    assert!(triage_decision(&committed, &["acct-a:1"]).is_noop());
}

#[test]
fn computing_a_decision_never_advances_the_prior_checkpoint() {
    let prior = TriageCheckpoint::from_persisted(["acct-a:1".to_owned()]);
    let decision = triage_decision(&prior, &["acct-a:2"]);
    assert!(!prior.has_alerted("acct-a:2"));
    assert_eq!(prior.notified().collect::<Vec<_>>(), ["acct-a:1"]);

    let after = decision.commit();
    assert!(after.has_alerted("acct-a:1"));
    assert!(after.has_alerted("acct-a:2"));
    assert_eq!(
        after.notified().collect::<Vec<_>>(),
        ["acct-a:1", "acct-a:2"]
    );
}

#[test]
fn one_urgent_key_is_alerted_only_once_within_a_run() {
    let decision = triage_decision(
        &TriageCheckpoint::default(),
        &["acct:1", "acct:1", "acct:2"],
    );
    assert_eq!(decision.alert(), ["acct:1", "acct:2"]);
    assert_eq!(
        decision.commit().notified().collect::<Vec<_>>(),
        ["acct:1", "acct:2"]
    );
}

#[test]
fn alert_order_follows_urgent_keys_and_checkpoint_is_sorted() {
    let decision = triage_decision(&TriageCheckpoint::default(), &["acct:9", "acct:1"]);
    assert_eq!(decision.alert(), ["acct:9", "acct:1"]);
    assert_eq!(
        decision.commit().notified().collect::<Vec<_>>(),
        ["acct:1", "acct:9"]
    );
}
