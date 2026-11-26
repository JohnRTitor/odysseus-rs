//! Behavioural tests for the pure email lifecycle decisions in
//! `odysseus_services::email_lifecycle`.
//!
//! Every value is injected: no socket, clock, database, session store or file
//! is used. The assertions are exact on purpose — a stub that dropped a table,
//! swapped the wrong folder, skipped the signed OAuth state, published an
//! uncommitted urgency checkpoint, or polled before trying IDLE fails them.

use odysseus_services::{
    email_lifecycle::{
        AGENT_DRAFT_SEND_AT, ApprovalAction, ApprovalRefusal, AuthorizePlan, AuthorizeRefusal,
        BUILTIN_EMAIL_TOOLS, BodyPartKind, COMPOSE_UPLOAD_MAX_BYTES, COMPOSE_ZIP_MAX_ITEMS,
        CallbackDecision, ComposeMessage, ComposeStageKind, EMAIL_DATABASE_DECISION_REASON,
        EMAIL_DATABASE_LAYOUT, EMAIL_OWNER_LOCK_TABLE, EMAIL_TABLES, EmailDatabaseLayout,
        EmailMutation, EmailToolCategory, FlagChange, FlagName, FlagState, FolderRole,
        GOOGLE_OAUTH_SCOPE, IMAP_IDLE_RENEW_SECS, ImapCapabilities, ImapFolder, IndexFilter,
        IndexSearchScope, LEGACY_EMAIL_DB_PATH, ListFilter, MessageFlags, MimeLayout,
        OAUTH_AUTHORIZE_PATH, OAUTH_AUTHORIZE_STATUS, OAUTH_CALLBACK_PATH, POLLER_PREFERENCE,
        PollerMode, PollerPreference, RedirectStatus, SCHEDULED_POLL_SECS, ScheduleRefusal,
        ScheduledStatus, SearchRefusal, SearchScope, StageRefusal, StageRequest, StagedAttachment,
        Toggle, UNUSED_EMAIL_CACHE_DB_PATH, UrgencyCheckpoint, UrgencyDelivery, authorize_decision,
        bare_email_tool, callback_decision, compose_send_json, draft_approval_decision,
        email_tool_category, folder_from_list_line, folder_role_from_name, index_flag_update,
        index_matches, index_page_bounds, index_search_scope, is_builtin_email_tool,
        is_email_table, is_stage_id, list_criteria, message_shape, mutation_plan, poller_mode,
        reply_headers, route_auth, sanitize_compose_filename, schedule_decision,
        scheduled_send_due, search_plan, stage_attachment, summary_poll_interval,
        urgency_alert_plan, urgency_run, validate_email_tables, validate_email_tool_registry,
    },
    email_security::make_oauth_state,
};

const KEY: &[u8] = b"test-only-oauth-state-key-32bytes!";

fn list_folder(name: &str, flags: &str) -> ImapFolder {
    ImapFolder {
        name: name.to_owned(),
        flags: flags.to_owned(),
    }
}

// ─── T1600 — the recorded database decision ────────────────────────────────

#[test]
fn email_tables_are_folded_into_app_db_with_a_recorded_reason() {
    assert_eq!(EMAIL_DATABASE_LAYOUT, EmailDatabaseLayout::FoldIntoAppDb);
    assert_eq!(LEGACY_EMAIL_DB_PATH, "data/scheduled_emails.db");
    assert_eq!(UNUSED_EMAIL_CACHE_DB_PATH, "data/email_cache.db");
    assert!(!is_email_table(UNUSED_EMAIL_CACHE_DB_PATH));
    assert!(!is_email_table(EMAIL_OWNER_LOCK_TABLE));
    assert!(EMAIL_DATABASE_DECISION_REASON.contains("one backup"));
    assert!(EMAIL_DATABASE_DECISION_REASON.contains("transaction domain"));
}

// ─── T1601 — exact fifteen-table schema ────────────────────────────────────

#[test]
fn exactly_fifteen_email_tables_are_pinned() {
    assert_eq!(EMAIL_TABLES.len(), 15);
    let mut sorted = EMAIL_TABLES;
    sorted.sort_unstable();
    assert_eq!(
        sorted, EMAIL_TABLES,
        "the pinned set must stay deterministic"
    );
    assert_eq!(
        EMAIL_TABLES,
        [
            "email_accounts",
            "email_ai_replies",
            "email_attachment_metadata_cache",
            "email_away_replies",
            "email_body_preview_cache",
            "email_boundaries",
            "email_calendar_extractions",
            "email_event_seen",
            "email_message_index",
            "email_summaries",
            "email_tags",
            "email_translations",
            "email_urgency_alerts",
            "scheduled_emails",
            "sender_signatures",
        ]
    );
    assert_eq!(validate_email_tables(&EMAIL_TABLES), Ok(()));
    assert!(EMAIL_TABLES.iter().all(|name| is_email_table(name)));
}

#[test]
fn a_missing_or_extra_table_fails_schema_validation() {
    let observed = &EMAIL_TABLES[1..];
    assert_eq!(
        validate_email_tables(observed),
        Err(odysseus_services::email_lifecycle::SchemaMismatch {
            missing: vec!["email_accounts"],
            unexpected: vec![],
        })
    );

    let mut with_extra = EMAIL_TABLES.to_vec();
    with_extra.push("email_ghost_table");
    let error = validate_email_tables(&with_extra).expect_err("an extra table must fail");
    assert_eq!(error.missing, Vec::<&str>::new());
    assert_eq!(error.unexpected, vec!["email_ghost_table".to_owned()]);

    let mut duplicated = EMAIL_TABLES.to_vec();
    duplicated.push("email_tags");
    let error = validate_email_tables(&duplicated).expect_err("a duplicate must fail");
    assert_eq!(error.unexpected, vec!["email_tags".to_owned()]);
}

// ─── T1605 — IMAP listing and search ───────────────────────────────────────

#[test]
fn gmail_inbox_swaps_to_all_mail_only_for_global_search() {
    let folders = [
        list_folder("INBOX", "\\HasNoChildren"),
        list_folder("Sent", "\\Sent"),
        list_folder("[Gmail]/All Mail", "\\All \\HasNoChildren"),
    ];
    let global = search_plan("invoice", "INBOX", SearchScope::All, &folders)
        .expect("a two-character query is searchable");
    assert_eq!(global.effective_folder, "[Gmail]/All Mail");
    let local = search_plan("invoice", "INBOX", SearchScope::Folder, &folders)
        .expect("folder scope is searchable");
    assert_eq!(local.effective_folder, "INBOX");
    let sent = search_plan("invoice", "Sent", SearchScope::All, &folders)
        .expect("a non-INBOX folder is unchanged");
    assert_eq!(sent.effective_folder, "Sent");
}

#[test]
fn gmail_swap_accepts_named_all_mail_and_uses_first_match() {
    let folders = [
        list_folder("All Mail", ""),
        list_folder("[Gmail]/All Mail", "\\All"),
    ];
    let plan = search_plan("hello", "inbox", SearchScope::All, &folders)
        .expect("case-insensitive INBOX comparison");
    assert_eq!(plan.effective_folder, "All Mail");

    let no_all_mail = [list_folder("Archive", "\\Archive")];
    let plan = search_plan("hello", "INBOX", SearchScope::All, &no_all_mail)
        .expect("plain IMAP accounts keep INBOX");
    assert_eq!(plan.effective_folder, "INBOX");
}

#[test]
fn short_and_crlf_queries_are_refused_before_imap() {
    assert_eq!(
        search_plan("a", "INBOX", SearchScope::All, &[]).err(),
        Some(SearchRefusal::QueryTooShort)
    );
    assert_eq!(
        search_plan("   ", "INBOX", SearchScope::All, &[]).err(),
        Some(SearchRefusal::QueryTooShort)
    );
    assert_eq!(
        search_plan("hi\r\nBAD", "INBOX", SearchScope::All, &[]).err(),
        Some(SearchRefusal::InvalidQuery)
    );
}

#[test]
fn search_criteria_searches_every_address_side_with_quoted_terms() {
    let plan =
        search_plan("hi", "INBOX", SearchScope::All, &[]).expect("two-character query is accepted");
    assert_eq!(
        plan.criteria,
        "((OR (OR (OR (OR (FROM \"hi\") (TO \"hi\")) (CC \"hi\")) (SUBJECT \"hi\")) (TEXT \"hi\")))"
    );

    let plan = search_plan("\"Yoko Honda\" insurance", "INBOX", SearchScope::All, &[])
        .expect("phrases and bare terms are accepted");
    assert_eq!(
        plan.criteria,
        concat!(
            "((OR (OR (OR (OR (FROM \"Yoko Honda\") (TO \"Yoko Honda\")) (CC \"Yoko Honda\")) ",
            "(SUBJECT \"Yoko Honda\")) (TEXT \"Yoko Honda\")) ",
            "(OR (OR (OR (OR (FROM \"insurance\") (TO \"insurance\")) (CC \"insurance\")) ",
            "(SUBJECT \"insurance\")) (TEXT \"insurance\")))"
        )
    );
}

#[test]
fn imap_list_line_yields_exact_folder_name_and_flags() {
    let folder = folder_from_list_line("* LIST (\\All \\HasNoChildren) \"/\" \"[Gmail]/All Mail\"")
        .expect("a LIST response line is parseable");
    assert_eq!(folder.name, "[Gmail]/All Mail");
    assert!(folder.is_all_mail());
    assert_eq!(
        folder_from_list_line("* LIST () \"/\" INBOX").map(|f| f.name),
        Some("INBOX".to_owned())
    );
    assert_eq!(folder_from_list_line("garbage"), None);
}

#[test]
fn list_filter_criteria_pin_every_filter() {
    assert_eq!(
        list_criteria(&ListFilter::All, None, "").as_deref(),
        Some("ALL")
    );
    assert_eq!(
        list_criteria(&ListFilter::All, Some("boss@example.com"), "").as_deref(),
        Some("(FROM \"boss@example.com\")")
    );
    assert_eq!(
        list_criteria(&ListFilter::Unread, Some("boss@example.com"), "").as_deref(),
        Some("(UNSEEN FROM \"boss@example.com\")")
    );
    assert_eq!(
        list_criteria(&ListFilter::Favorites, None, "").as_deref(),
        Some("(FLAGGED)")
    );
    assert_eq!(
        list_criteria(&ListFilter::Unanswered, None, "").as_deref(),
        Some("(UNSEEN UNANSWERED)")
    );
    assert_eq!(
        list_criteria(&ListFilter::Undone, None, "").as_deref(),
        Some("(UNANSWERED)")
    );
    assert!(
        list_criteria(&ListFilter::Reminders, None, "")
            .as_deref()
            .is_some_and(|value| value.contains("X-Odysseus-Kind"))
    );
    assert_eq!(
        list_criteria(&ListFilter::Pending30d, None, "01-Jun-2026").as_deref(),
        Some("(UNANSWERED SINCE \"01-Jun-2026\")")
    );
    assert_eq!(
        list_criteria(&ListFilter::Stale30d, None, "01-Jun-2026").as_deref(),
        Some("(UNANSWERED BEFORE \"01-Jun-2026\")")
    );
    assert_eq!(list_criteria(&ListFilter::Tag("urgent"), None, ""), None);
}

// ─── T1607 — mutations ─────────────────────────────────────────────────────

#[test]
fn flag_mutations_map_to_exact_store_operations() {
    use odysseus_services::email_lifecycle::{FlagChange, ImapOperation, IndexEffect};

    let read = mutation_plan(&EmailMutation::MarkRead);
    assert_eq!(
        read.operations,
        vec![ImapOperation::Store {
            flag: FlagName::Seen,
            change: FlagChange::Add,
            expunge: false,
        }]
    );
    assert_eq!(
        read.index,
        IndexEffect::Flag {
            flag: FlagName::Seen,
            present: Toggle::On,
        }
    );

    let unread = mutation_plan(&EmailMutation::MarkUnread);
    assert_eq!(
        unread.operations,
        vec![ImapOperation::Store {
            flag: FlagName::Seen,
            change: FlagChange::Remove,
            expunge: false,
        }]
    );
    assert_eq!(FlagChange::Add.operator(), "+FLAGS");
    assert_eq!(FlagChange::Remove.operator(), "-FLAGS");

    for (mutation, flag, toggle) in [
        (
            EmailMutation::Flag(Toggle::On),
            FlagName::Flagged,
            Toggle::On,
        ),
        (
            EmailMutation::Flag(Toggle::Off),
            FlagName::Flagged,
            Toggle::Off,
        ),
        (EmailMutation::MarkAnswered, FlagName::Answered, Toggle::On),
        (
            EmailMutation::ClearAnswered,
            FlagName::Answered,
            Toggle::Off,
        ),
    ] {
        let plan = mutation_plan(&mutation);
        assert_eq!(plan.operations.len(), 1);
        assert_eq!(
            plan.index,
            IndexEffect::Flag {
                flag,
                present: toggle
            }
        );
    }
}

#[test]
fn moves_and_deletions_never_expunge_the_wrong_message() {
    use odysseus_services::email_lifecycle::{DeleteMode, ImapOperation, IndexEffect, SpamState};

    let archive = mutation_plan(&EmailMutation::Archive);
    assert_eq!(
        archive.operations,
        vec![ImapOperation::Move {
            destination: "Archive".to_owned(),
            role: Some(FolderRole::Archive),
        }]
    );
    assert_eq!(archive.index, IndexEffect::Delete);

    let moved = mutation_plan(&EmailMutation::Move("Projects".to_owned()));
    assert_eq!(
        moved.operations,
        vec![ImapOperation::Move {
            destination: "Projects".to_owned(),
            role: None,
        }]
    );

    let trashed = mutation_plan(&EmailMutation::Delete(DeleteMode::ToTrash));
    assert_eq!(
        trashed.operations,
        vec![ImapOperation::Move {
            destination: "Trash".to_owned(),
            role: Some(FolderRole::Trash),
        }]
    );

    let permanent = mutation_plan(&EmailMutation::Delete(DeleteMode::Permanent));
    assert_eq!(
        permanent.operations,
        vec![
            ImapOperation::Store {
                flag: FlagName::Deleted,
                change: FlagChange::Add,
                expunge: false,
            },
            ImapOperation::Expunge,
        ]
    );

    let spam = mutation_plan(&EmailMutation::Spam);
    assert_eq!(
        spam.index,
        IndexEffect::SpamVerdict {
            state: SpamState::Spam
        }
    );
    assert_eq!(
        spam.operations,
        vec![ImapOperation::Move {
            destination: "Spam".to_owned(),
            role: Some(FolderRole::Junk),
        }]
    );
}

#[test]
fn folder_roles_match_provider_specific_names() {
    assert_eq!(
        folder_role_from_name("[Gmail]/Trash"),
        Some(FolderRole::Trash)
    );
    assert_eq!(folder_role_from_name("Spam"), Some(FolderRole::Junk));
    assert_eq!(folder_role_from_name("All Mail"), Some(FolderRole::Archive));
    assert_eq!(folder_role_from_name("Projects"), None);
    assert!(
        FolderRole::Archive
            .candidates()
            .contains(&"[Gmail]/All Mail")
    );
    assert!(FolderRole::Junk.candidates().contains(&"[Gmail]/Spam"));
}

// ─── T1609 — SMTP message shape ────────────────────────────────────────────

fn compose<'a>() -> ComposeMessage<'a> {
    ComposeMessage {
        from: "me@example.com",
        to: "one@example.com, two@example.com",
        cc: None,
        bcc: None,
        subject: "Hello",
        plain_body: "body",
        html_body: None,
        in_reply_to: None,
        references: None,
        attachment_count: 0,
        date: "Mon, 01 Jun 2026 12:00:00 +0000",
        message_id: "<new@example.com>",
    }
}

#[test]
fn plain_send_is_multipart_alternative_without_bcc_header() {
    let mut message = compose();
    message.bcc = Some("hidden@example.com");
    let shape = message_shape(&message);
    assert_eq!(shape.layout, MimeLayout::Alternative);
    assert_eq!(
        shape.headers,
        vec![
            ("From".to_owned(), "me@example.com".to_owned()),
            (
                "To".to_owned(),
                "one@example.com, two@example.com".to_owned()
            ),
            ("Subject".to_owned(), "Hello".to_owned()),
            (
                "Date".to_owned(),
                "Mon, 01 Jun 2026 12:00:00 +0000".to_owned()
            ),
            ("Message-ID".to_owned(), "<new@example.com>".to_owned()),
        ]
    );
    assert_eq!(
        shape.parts,
        vec![
            (BodyPartKind::Plain, "body".to_owned()),
            (BodyPartKind::Html, "body".to_owned()),
        ]
    );
    assert_eq!(
        shape.envelope_recipients,
        vec!["one@example.com", "two@example.com", "hidden@example.com"]
    );
}

#[test]
fn attachments_switch_to_mixed_and_thread_headers_are_emitted() {
    let mut message = compose();
    message.cc = Some("cc@example.com");
    message.attachment_count = 2;
    message.in_reply_to = Some("<parent@example.com>");
    message.references = Some("<root@example.com> <parent@example.com>");
    message.html_body = Some("<p>body</p>");
    let shape = message_shape(&message);
    assert_eq!(shape.layout, MimeLayout::Mixed);
    assert_eq!(
        shape.headers[2],
        ("Cc".to_owned(), "cc@example.com".to_owned())
    );
    assert_eq!(
        shape.headers.last(),
        Some(&(
            "References".to_owned(),
            "<root@example.com> <parent@example.com>".to_owned()
        ))
    );
    assert!(shape.headers.iter().any(|(name, _)| name == "In-Reply-To"));
    assert_eq!(
        shape.parts[1],
        (BodyPartKind::Html, "<p>body</p>".to_owned())
    );
}

#[test]
fn envelope_recipients_keep_display_names_with_commas() {
    let mut message = compose();
    message.to = "\"Smith, John\" <john@corp.com>, jane@corp.com,";
    let shape = message_shape(&message);
    assert_eq!(
        shape.headers[1].1,
        "\"Smith, John\" <john@corp.com>, jane@corp.com"
    );
    assert_eq!(
        shape.envelope_recipients,
        vec!["john@corp.com", "jane@corp.com"]
    );
}

#[test]
fn reply_headers_prefix_once_and_extend_the_chain() {
    let reply = reply_headers("Re: hello", "<m1@example.com>", "<root@example.com>");
    assert_eq!(reply.subject, "Re: hello");
    assert_eq!(reply.in_reply_to, "<m1@example.com>");
    assert_eq!(reply.references, "<root@example.com> <m1@example.com>");
    let first = reply_headers("hello", "<m2@example.com>", "");
    assert_eq!(first.subject, "Re: hello");
    assert_eq!(first.references, "<m2@example.com>");
}

// ─── T1610 / T1611 — scheduling and approval ───────────────────────────────

#[test]
fn offsets_and_z_are_normalized_to_naive_utc_before_storage() {
    let now = "2026-06-01T14:00:00";
    let positive = schedule_decision(Some("2026-06-01T17:01:00+02:00"), now)
        .expect("a positive offset is in the future");
    assert_eq!(positive.send_at, "2026-06-01T15:01:00");
    assert_eq!(positive.status, ScheduledStatus::Pending);

    let negative = schedule_decision(Some("2026-06-01T13:00:00-05:00"), now)
        .expect("a negative offset is in the future");
    assert_eq!(negative.send_at, "2026-06-01T18:00:00");

    let zulu = schedule_decision(Some("2026-06-01T15:30:00Z"), now)
        .expect("a Z-suffixed timestamp is accepted");
    assert_eq!(zulu.send_at, "2026-06-01T15:30:00");

    let naive = schedule_decision(Some("2026-06-02T09:00:00.123000"), now)
        .expect("a naive timestamp is kept verbatim");
    assert_eq!(naive.send_at, "2026-06-02T09:00:00.123000");

    let fractional_offset = schedule_decision(Some("2026-06-01T17:01:00.250+02:00"), now)
        .expect("fractional seconds survive normalization");
    assert_eq!(fractional_offset.send_at, "2026-06-01T15:01:00.250000");
}

#[test]
fn past_missing_and_malformed_schedules_are_refused() {
    let now = "2026-06-01T14:00:00";
    assert_eq!(
        schedule_decision(None, now).err(),
        Some(ScheduleRefusal::MissingSendAt)
    );
    assert_eq!(
        schedule_decision(Some(""), now).err(),
        Some(ScheduleRefusal::MissingSendAt)
    );
    assert_eq!(
        schedule_decision(Some("tomorrow"), now).err(),
        Some(ScheduleRefusal::InvalidIso8601)
    );
    assert_eq!(
        schedule_decision(Some("2026-06-01T13:59:59"), now).err(),
        Some(ScheduleRefusal::InThePast)
    );
    assert_eq!(
        schedule_decision(Some("2026-06-01T16:00:00+03:00"), now).err(),
        Some(ScheduleRefusal::InThePast)
    );
    assert!(schedule_decision(Some("2026-06-01T14:00:00"), now).is_ok());
}

#[test]
fn impossible_calendar_dates_are_not_schedules() {
    let now = "2026-06-01T14:00:00";
    for invalid in [
        "2026-02-30T10:00:00",
        "2026-13-01T10:00:00",
        "2026-06-01T24:00:00",
        "2026-06-01T10:60:00",
        "2026-06-01T10:00:00+25:00",
        "2026-06-01T10:00:00junk",
    ] {
        assert_eq!(
            schedule_decision(Some(invalid), now).err(),
            Some(ScheduleRefusal::InvalidIso8601),
            "{invalid} must be refused"
        );
    }
}

#[test]
fn draft_approval_and_rejection_are_one_shot_owner_scoped_transitions() {
    let now = "2026-06-01T14:00:00";
    let approved = draft_approval_decision(
        ScheduledStatus::AgentDraft,
        true,
        ApprovalAction::Approve,
        now,
    )
    .expect("a staged draft may be approved");
    assert_eq!(approved.status, ScheduledStatus::Pending);
    assert_eq!(approved.send_at, now);

    let rejected = draft_approval_decision(
        ScheduledStatus::AgentDraft,
        true,
        ApprovalAction::Reject,
        now,
    )
    .expect("a staged draft may be rejected");
    assert_eq!(rejected.status, ScheduledStatus::Cancelled);
    assert_eq!(rejected.send_at, AGENT_DRAFT_SEND_AT);

    assert_eq!(
        draft_approval_decision(ScheduledStatus::Pending, true, ApprovalAction::Approve, now).err(),
        Some(ApprovalRefusal::AlreadyHandled)
    );
    assert_eq!(
        draft_approval_decision(
            ScheduledStatus::Cancelled,
            true,
            ApprovalAction::Reject,
            now
        )
        .err(),
        Some(ApprovalRefusal::AlreadyHandled)
    );
    assert_eq!(
        draft_approval_decision(
            ScheduledStatus::AgentDraft,
            false,
            ApprovalAction::Approve,
            now
        )
        .err(),
        Some(ApprovalRefusal::NotFound)
    );
    assert_eq!(ScheduledStatus::AgentDraft.as_str(), "agent_draft");
    assert_eq!(ScheduledStatus::Pending.as_str(), "pending");
}

// ─── T1612 — compose staging ───────────────────────────────────────────────

fn stage(
    kind: ComposeStageKind,
    filename: &str,
    size: usize,
    items: usize,
) -> StageRequest<'static> {
    // The test owns every string literal, so the leaked-free lifetime is 'static.
    StageRequest {
        kind,
        filename: match filename {
            "report" => "report",
            "photo" => "photo.png",
            "traversal" => "../../etc/passwd",
            _ => "item",
        },
        size,
        item_count: items,
        stage_id: "0123456789abcdef0123456789abcdef",
    }
}

#[test]
fn all_four_compose_paths_stage_an_opaque_id() {
    for kind in [
        ComposeStageKind::Upload,
        ComposeStageKind::OdysseusItem,
        ComposeStageKind::OdysseusZip,
        ComposeStageKind::EmailAttachment,
    ] {
        let result = stage_attachment(&stage(kind, "photo", 128, 2)).expect("staging succeeds");
        assert_eq!(result.size, 128);
        assert_eq!(
            result.id,
            format!("0123456789abcdef0123456789abcdef_{}", result.filename)
        );
        assert!(is_stage_id(&result.id));
    }
    let zip = stage_attachment(&stage(ComposeStageKind::OdysseusZip, "photo", 128, 2))
        .expect("zip staging succeeds");
    assert_eq!(zip.filename, "odysseus-attachments.zip");
    let forwarded = stage_attachment(&stage(ComposeStageKind::EmailAttachment, "report", 10, 1))
        .expect("forwarded attachment staging succeeds");
    assert_eq!(forwarded.filename, "report");
}

#[test]
fn staging_rejects_oversize_empty_zip_and_too_many_items() {
    assert_eq!(
        stage_attachment(&stage(
            ComposeStageKind::Upload,
            "photo",
            COMPOSE_UPLOAD_MAX_BYTES + 1,
            1,
        ))
        .err(),
        Some(StageRefusal::TooLarge {
            limit: COMPOSE_UPLOAD_MAX_BYTES,
            actual: COMPOSE_UPLOAD_MAX_BYTES + 1,
        })
    );
    assert_eq!(
        stage_attachment(&stage(ComposeStageKind::OdysseusZip, "photo", 10, 0)).err(),
        Some(StageRefusal::EmptyZip)
    );
    assert_eq!(
        stage_attachment(&stage(
            ComposeStageKind::OdysseusZip,
            "photo",
            10,
            COMPOSE_ZIP_MAX_ITEMS + 1,
        ))
        .err(),
        Some(StageRefusal::TooManyItems {
            limit: COMPOSE_ZIP_MAX_ITEMS,
            actual: COMPOSE_ZIP_MAX_ITEMS + 1,
        })
    );
    assert_eq!(COMPOSE_UPLOAD_MAX_BYTES, 25 * 1024 * 1024);
    assert_eq!(COMPOSE_ZIP_MAX_ITEMS, 100);
}

#[test]
fn staging_ids_are_json_not_multipart_and_cannot_traverse_paths() {
    assert_eq!(sanitize_compose_filename("../../etc/passwd"), "passwd");
    assert_eq!(sanitize_compose_filename("a/b\\c?.txt"), "b_c_.txt");
    assert_eq!(sanitize_compose_filename("///"), "attachment");
    assert!(!is_stage_id("short_name.txt"));
    assert!(!is_stage_id("0123456789abcdef0123456789abcdef_../../x"));
    let mut request = stage(ComposeStageKind::Upload, "photo", 5, 1);
    request.stage_id = "bad";
    assert_eq!(
        stage_attachment(&request).err(),
        Some(StageRefusal::InvalidStageId)
    );

    let one = StagedAttachment {
        id: "abc\"def".to_owned(),
        filename: "x".to_owned(),
        size: 1,
    };
    assert_eq!(compose_send_json(&[one]), "[\"abc\\\"def\"]");
    assert_eq!(compose_send_json(&[]), "[]");
}

// ─── T1615 — local index and unread state ──────────────────────────────────

#[test]
fn cached_flags_drive_read_and_unanswered_state_without_imap() {
    let flags = MessageFlags::parse("\\Answered \\Flagged \\Seen custom");
    assert_eq!(flags.read, FlagState::Set);
    assert_eq!(flags.answered, FlagState::Set);
    assert_eq!(flags.flagged, FlagState::Set);
    assert_eq!(flags.to_text(), "\\Answered \\Flagged \\Seen");
    assert_eq!(MessageFlags::parse("").to_text(), "");
    assert!(!index_matches(IndexFilter::Unread, "\\Seen", false, false));
    assert!(index_matches(IndexFilter::Unread, "", false, false));
    assert!(index_matches(
        IndexFilter::Unanswered,
        "\\Seen",
        false,
        false
    ));
    assert!(index_matches(
        IndexFilter::Favorites,
        "\\Flagged",
        true,
        true
    ));
    assert!(!index_matches(IndexFilter::All, "", false, true));
}

#[test]
fn flag_updates_are_sorted_and_pagination_is_bounded() {
    assert_eq!(
        index_flag_update("\\Seen", FlagName::Answered, FlagChange::Add),
        "\\Answered \\Seen"
    );
    assert_eq!(
        index_flag_update("\\Seen", FlagName::Seen, FlagChange::Remove),
        ""
    );
    assert_eq!(
        index_flag_update("\\Seen \\Seen", FlagName::Flagged, FlagChange::Add),
        "\\Flagged \\Seen"
    );
    assert_eq!(index_page_bounds(0, -5), (1, 0));
    assert_eq!(index_page_bounds(500, 3), (200, 3));
    assert_eq!(index_page_bounds(50, 7), (50, 7));
}

#[test]
fn index_search_scope_is_global_only_from_inbox() {
    assert_eq!(
        index_search_scope("INBOX", SearchScope::All),
        IndexSearchScope::AllFolders
    );
    assert_eq!(
        index_search_scope("INBOX", SearchScope::Folder),
        IndexSearchScope::Folder("INBOX".to_owned())
    );
    assert_eq!(
        index_search_scope("Archive", SearchScope::All),
        IndexSearchScope::Folder("Archive".to_owned())
    );
}

// ─── T1616 — OAuth with auth-exempt callback and signed state ──────────────

#[test]
fn only_the_callback_bypasses_the_auth_gate() {
    assert_eq!(
        route_auth(OAUTH_CALLBACK_PATH),
        odysseus_services::email_lifecycle::RouteAuth::Exempt
    );
    assert_eq!(
        route_auth(&format!("{OAUTH_CALLBACK_PATH}?code=abc&state=xyz")),
        odysseus_services::email_lifecycle::RouteAuth::Exempt
    );
    assert_eq!(
        route_auth(&format!("{OAUTH_CALLBACK_PATH}/")),
        odysseus_services::email_lifecycle::RouteAuth::Exempt
    );
    assert_eq!(
        route_auth(OAUTH_AUTHORIZE_PATH),
        odysseus_services::email_lifecycle::RouteAuth::Required
    );
    assert_eq!(
        route_auth("/api/email/mark-read/42"),
        odysseus_services::email_lifecycle::RouteAuth::Required
    );
}

#[test]
fn authorize_returns_a_302_target_with_a_signed_state() {
    assert_eq!(OAUTH_AUTHORIZE_STATUS, RedirectStatus::Found302);
    let plan: AuthorizePlan = authorize_decision(
        Some("client-1"),
        "acct-1",
        "alice",
        "nonce-abcdefghijklmnop",
        "https://app.example/cb",
        KEY,
    )
    .expect("a configured client id authorizes");
    assert!(
        plan.location
            .starts_with("https://accounts.google.com/o/oauth2/v2/auth?")
    );
    assert!(
        plan.location
            .contains("redirect_uri=https%3A%2F%2Fapp.example%2Fcb")
    );
    assert!(plan.location.contains(&urlencoded_scope()));
    assert!(plan.location.contains("prompt=consent"));
    assert!(plan.location.contains("access_type=offline"));
    assert!(plan.location.contains("response_type=code"));
    let encoded_state = query_value(&plan.location, "state").expect("state is in the query");
    assert_eq!(percent_decode(encoded_state), plan.state);
    assert_eq!(
        callback_decision(Some("code"), Some(&plan.state), None, Some("alice"), KEY),
        CallbackDecision::Accepted {
            account_id: "acct-1".to_owned(),
            owner: "alice".to_owned(),
        }
    );
    assert_eq!(
        authorize_decision(
            None,
            "acct-1",
            "alice",
            "nonce-abcdefghijklmnop",
            "https://x/cb",
            KEY
        )
        .err(),
        Some(AuthorizeRefusal::MissingClientId)
    );
    assert_eq!(
        authorize_decision(
            Some("id"),
            "",
            "alice",
            "nonce-abcdefghijklmnop",
            "https://x/cb",
            KEY
        )
        .err(),
        Some(AuthorizeRefusal::MissingAccount)
    );
}

fn urlencoded_scope() -> String {
    GOOGLE_OAUTH_SCOPE
        .replace(':', "%3A")
        .replace('/', "%2F")
        .replace(' ', "%20")
}

fn query_value<'a>(url: &'a str, key: &str) -> Option<&'a str> {
    url.split_once('?')?.1.split('&').find_map(|pair| {
        pair.split_once('=')
            .filter(|(name, _)| *name == key)
            .map(|(_, value)| value)
    })
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &value[index + 1..index + 3];
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[test]
fn auth_exempt_callback_still_refuses_unsigned_tampered_and_foreign_states() {
    let state = make_oauth_state("acct-1", "alice", "nonce-abcdefghijklmnop", KEY);
    assert_eq!(
        callback_decision(None, Some(&state), None, Some("alice"), KEY),
        CallbackDecision::MissingCodeOrState
    );
    assert_eq!(
        callback_decision(Some("code"), None, None, Some("alice"), KEY),
        CallbackDecision::MissingCodeOrState
    );
    assert_eq!(
        callback_decision(
            Some("code"),
            Some(&state),
            Some("access_denied"),
            Some("alice"),
            KEY
        ),
        CallbackDecision::ProviderError
    );
    assert_eq!(
        callback_decision(Some("code"), Some("not-a-state"), None, Some("alice"), KEY),
        CallbackDecision::InvalidState
    );
    assert_eq!(
        callback_decision(
            Some("code"),
            Some(&state),
            None,
            Some("alice"),
            b"another-key"
        ),
        CallbackDecision::InvalidState
    );
    assert_eq!(
        callback_decision(Some("code"), Some(&state), None, Some("bob"), KEY),
        CallbackDecision::OwnerMismatch
    );
    let mut tampered = state.clone();
    tampered.push('A');
    assert_eq!(
        callback_decision(Some("code"), Some(&tampered), None, Some("alice"), KEY),
        CallbackDecision::InvalidState
    );
}

// ─── T1618 — atomic urgency checkpoint ─────────────────────────────────────

#[test]
fn a_crash_before_commit_does_not_lose_the_alert() {
    let prior = UrgencyCheckpoint::default();
    let plan = urgency_alert_plan(&prior, &["acct:42", "acct:43"]);
    assert_eq!(plan.alerts(), ["acct:42", "acct:43"]);
    // Simulated crash: the plan is dropped without a commit.
    drop(plan);
    assert_eq!(prior.alerted().count(), 0);
    let retry = urgency_alert_plan(&prior, &["acct:42", "acct:43"]);
    assert_eq!(retry.alerts(), ["acct:42", "acct:43"]);
}

#[test]
fn committed_alerts_are_not_repeated_after_a_resume() {
    let prior = UrgencyCheckpoint::default();
    let plan = urgency_alert_plan(&prior, &["acct:42"]);
    let committed = urgency_run(&prior, plan, UrgencyDelivery::Delivered);
    assert!(committed.has_alerted("acct:42"));
    assert_eq!(committed.alerted().collect::<Vec<_>>(), vec!["acct:42"]);
    let resumed = urgency_alert_plan(&committed, &["acct:42", "acct:43"]);
    assert_eq!(resumed.alerts(), ["acct:43"]);
}

#[test]
fn failed_delivery_leaves_the_checkpoint_for_retry() {
    let prior = UrgencyCheckpoint::from_persisted(["old".to_owned()]);
    let plan = urgency_alert_plan(&prior, &["new"]);
    let after_failure = urgency_run(&prior, plan, UrgencyDelivery::Failed);
    assert_eq!(after_failure, prior);
    assert!(!after_failure.has_alerted("new"));
    assert_eq!(
        urgency_alert_plan(&after_failure, &["new"]).alerts(),
        ["new"]
    );
}

// ─── T1619 — pollers ───────────────────────────────────────────────────────

#[test]
fn imap_idle_is_preferred_and_polling_is_only_a_fallback() {
    assert_eq!(POLLER_PREFERENCE, PollerPreference::IdleThenPolling);
    let capable = ImapCapabilities {
        idle_advertised: true,
        idle_enabled: true,
        idle_failed: false,
    };
    assert_eq!(
        poller_mode(capable),
        PollerMode::ImapIdle {
            renew_secs: IMAP_IDLE_RENEW_SECS
        }
    );
    assert_eq!(IMAP_IDLE_RENEW_SECS, 60);

    let no_extension = ImapCapabilities {
        idle_advertised: false,
        ..capable
    };
    assert_eq!(
        poller_mode(no_extension),
        PollerMode::Polling {
            interval_secs: SCHEDULED_POLL_SECS
        }
    );
    let disabled = ImapCapabilities {
        idle_enabled: false,
        ..capable
    };
    let failed = ImapCapabilities {
        idle_failed: true,
        ..capable
    };
    assert!(matches!(poller_mode(disabled), PollerMode::Polling { .. }));
    assert!(matches!(poller_mode(failed), PollerMode::Polling { .. }));
}

#[test]
fn poller_intervals_and_due_checks_are_exact() {
    assert_eq!(summary_poll_interval(true), 60);
    assert_eq!(summary_poll_interval(false), 1800);
    assert_eq!(SCHEDULED_POLL_SECS, 30);
    assert!(scheduled_send_due(
        "2026-06-01T14:00:00",
        "2026-06-01T14:00:01"
    ));
    assert!(scheduled_send_due(
        "2026-06-01T14:00:00",
        "2026-06-01T14:00:00"
    ));
    assert!(!scheduled_send_due(
        "2026-06-01T14:00:01",
        "2026-06-01T14:00:00"
    ));
    assert!(!scheduled_send_due("garbage", "2026-06-01T14:00:00"));
}

// ─── T1620 — the sixteen agent email tools ─────────────────────────────────

#[test]
fn exactly_sixteen_email_tools_are_the_single_source_of_truth() {
    assert_eq!(BUILTIN_EMAIL_TOOLS.len(), 16);
    let mut sorted = BUILTIN_EMAIL_TOOLS;
    sorted.sort_unstable();
    let from_python = [
        "ai_draft_email_reply",
        "archive_email",
        "bulk_email",
        "delete_email",
        "draft_email",
        "draft_email_reply",
        "download_attachment",
        "list_email_accounts",
        "list_emails",
        "mark_email_read",
        "read_email",
        "reply_to_email",
        "scan_email_unsubscribes",
        "search_emails",
        "send_email",
        "unsubscribe_email",
    ];
    assert_eq!(sorted.len(), 16);
    assert!(sorted.iter().all(|name| from_python.contains(name)));
    assert_eq!(validate_email_tool_registry(&BUILTIN_EMAIL_TOOLS), Ok(()));
}

#[test]
fn tool_registry_rejects_missing_extra_and_duplicate_names() {
    let observed = &BUILTIN_EMAIL_TOOLS[1..];
    let error = validate_email_tool_registry(observed).expect_err("a missing tool must fail");
    assert_eq!(error.missing, vec![BUILTIN_EMAIL_TOOLS[0]]);
    let mut extra = BUILTIN_EMAIL_TOOLS.to_vec();
    extra.push("send_email_twice");
    let error = validate_email_tool_registry(&extra).expect_err("an extra tool must fail");
    assert_eq!(error.unexpected, vec!["send_email_twice".to_owned()]);
    let mut duplicate = BUILTIN_EMAIL_TOOLS.to_vec();
    duplicate.push("send_email");
    let error = validate_email_tool_registry(&duplicate).expect_err("a duplicate must fail");
    assert_eq!(error.duplicates, vec!["send_email".to_owned()]);
}

#[test]
fn both_tool_spellings_are_classified_and_gated() {
    assert_eq!(
        bare_email_tool("mcp__email__send_email"),
        Some("send_email")
    );
    assert_eq!(bare_email_tool("send_email"), None);
    for name in BUILTIN_EMAIL_TOOLS {
        assert!(is_builtin_email_tool(name));
        assert!(is_builtin_email_tool(&format!("mcp__email__{name}")));
        assert!(
            email_tool_category(name).is_some(),
            "{name} must be classified"
        );
    }
    assert!(!is_builtin_email_tool("bash"));
    assert!(!is_builtin_email_tool("mcp__email__bash"));
    assert_eq!(
        email_tool_category("read_email"),
        Some(EmailToolCategory::ReadOnly)
    );
    assert_eq!(
        email_tool_category("mcp__email__send_email"),
        Some(EmailToolCategory::Mutating)
    );
    assert_eq!(email_tool_category("bash"), None);
}

#[test]
fn a_weak_or_empty_oauth_key_or_nonce_is_refused_before_minting() {
    // The security critic's finding: an unset config key (&[]) or a constant
    // nonce makes the state forgeable on the auth-exempt callback.
    assert_eq!(
        authorize_decision(
            Some("id"),
            "acct",
            "alice",
            "nonce-abcdefghijklmnop",
            "https://x/cb",
            &[]
        ),
        Err(AuthorizeRefusal::WeakSigningKey)
    );
    assert_eq!(
        authorize_decision(Some("id"), "acct", "alice", "n", "https://x/cb", KEY),
        Err(AuthorizeRefusal::WeakNonce)
    );
    // A callback verified with a weak key fails closed even with a state that
    // was legitimately minted under a strong one.
    let plan = authorize_decision(
        Some("id"),
        "acct",
        "alice",
        "nonce-abcdefghijklmnop",
        "https://x/cb",
        KEY,
    )
    .expect("strong key authorizes");
    assert_eq!(
        callback_decision(Some("code"), Some(&plan.state), None, Some("alice"), &[]),
        CallbackDecision::InvalidState
    );
}
