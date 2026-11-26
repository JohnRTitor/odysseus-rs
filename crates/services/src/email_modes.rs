//! Fixture-email and away-reply decisions from `routes/email_routes.py` and
//! `routes/email_pollers.py`. Pure: no files, no DB, no clock.

/// Whether fixture mode is enabled: Python checks only for the presence of
/// `DATA_DIR/fixture_email_messages.json` (`email_routes.py:1705-1708`).
/// The caller supplies that boolean so this decision never touches the FS.
#[must_use]
pub const fn fixture_mode_enabled(file_exists: bool) -> bool {
    file_exists
}

/// A fixture row's owner filter: an ownerless row is visible to every caller,
/// a named row only to its owner (`email_routes.py:1717-1721`).
#[must_use]
pub fn fixture_row_visible(row_owner: Option<&str>, caller: &str) -> bool {
    row_owner.is_none_or(|owner| owner.is_empty() || owner == caller)
}

/// Sort fixture rows by `date_epoch` descending, with a stable index
/// tie-break so equal timestamps keep file order.
#[must_use]
pub fn sort_fixture_rows(rows: &[(u64, usize)]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by(|a, b| {
        rows[*b]
            .0
            .cmp(&rows[*a].0)
            .then_with(|| rows[*a].1.cmp(&rows[*b].1))
    });
    order
}

/// Away-reply activation: global toggle and per-account override
/// (`email_pollers.py:146-165`). Either source enabling it is sufficient;
/// an explicit per-account `false` refuses even when the global is on.
#[must_use]
pub fn away_reply_active(global_enabled: bool, account_override: Option<bool>) -> bool {
    match account_override {
        Some(enabled) => enabled,
        None => global_enabled,
    }
}

/// A message qualifies only when it arrived after the away toggle was enabled
/// (`email_pollers.py:166-190`).
#[must_use]
pub fn message_after_away_enabled(message_epoch: u64, enabled_epoch: Option<u64>) -> bool {
    enabled_epoch.is_none_or(|enabled| message_epoch > enabled)
}

/// Cooldown decision (`email_pollers.py:247-286`): a per-message send is
/// suppressed if already sent; otherwise a per-sender/period send is suppressed
/// while its cooldown holds; otherwise a send is allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AwaySend {
    /// No reply is due.
    Suppressed,
    /// A reply may be sent and recorded.
    Send,
}

/// Applies the away-reply send/cooldown gate from `email_pollers.py:247`.
///
/// A message already replied to is always suppressed; a sender/period reply
/// is suppressed only while its cooldown is still active.
#[must_use]
pub fn away_send_decision(
    message_already_sent: bool,
    sender_period_already_sent: bool,
    cooldown_active: bool,
) -> AwaySend {
    if message_already_sent || (sender_period_already_sent && cooldown_active) {
        AwaySend::Suppressed
    } else {
        AwaySend::Send
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_mode_depends_only_on_file_presence() {
        assert!(fixture_mode_enabled(true));
        assert!(!fixture_mode_enabled(false));
    }

    #[test]
    fn fixture_rows_respect_owner_filters() {
        assert!(fixture_row_visible(None, "alice"));
        assert!(fixture_row_visible(Some(""), "alice"));
        assert!(fixture_row_visible(Some("alice"), "alice"));
        assert!(!fixture_row_visible(Some("bob"), "alice"));
    }

    #[test]
    fn fixture_rows_sort_by_date_descending_with_stable_ties() {
        let rows = [(10, 0), (30, 1), (30, 2), (5, 3)];
        assert_eq!(sort_fixture_rows(&rows), [1, 2, 0, 3]);
    }

    #[test]
    fn away_reply_override_wins_over_the_global_toggle() {
        assert!(away_reply_active(true, None));
        assert!(!away_reply_active(true, Some(false)));
        assert!(away_reply_active(false, Some(true)));
    }

    #[test]
    fn messages_before_the_toggle_do_not_get_replies() {
        assert!(message_after_away_enabled(200, Some(100)));
        assert!(!message_after_away_enabled(100, Some(100)));
        assert!(message_after_away_enabled(1, None));
    }

    #[test]
    fn away_sends_respect_message_and_sender_cooldowns() {
        assert_eq!(away_send_decision(true, false, false), AwaySend::Suppressed);
        assert_eq!(away_send_decision(false, true, true), AwaySend::Suppressed);
        assert_eq!(away_send_decision(false, true, false), AwaySend::Send);
        assert_eq!(away_send_decision(false, false, true), AwaySend::Send);
    }
}
