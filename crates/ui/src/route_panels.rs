//! Pure panel/navigation decisions for the remaining UI surfaces.
//!
//! These are the decision layers behind the search UI (T1110), research job
//! list (T1209), skills tab (T1514), email library (T1621), calendar views
//! (T1711), cookbook modules (T1914), MCP console (T2012) and approval card
//! (T0711). Rendering lives in the components; nothing here touches the DOM,
//! a clock, or the network. Every panel id is a static, closed set so a route
//! cannot silently fall through to a permissive default.

/// The shell that owns a panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    /// The main settings/workspace shell.
    Main,
    /// The memory modal hosts the skills tab.
    MemoryModal,
    /// The document editor shell.
    Editor,
    /// A standalone full-page view.
    Standalone,
}

/// Whether a viewer may open a panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Render normally.
    Allowed,
    /// Render disabled with a reason (AGENTS.md N2).
    Disabled {
        /// Why the panel is disabled, shown verbatim in the UI.
        reason: &'static str,
    },
    /// Do not render at all.
    Hidden,
}

/// An approval card's three display-only options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalOption {
    /// Allow this action once.
    AllowOnce,
    /// Allow every action in this batch.
    AllowBatch,
    /// Deny the action.
    Deny,
}

/// All approval cards expose exactly these three options; the payload is
/// display-only and carries no authority.
pub const APPROVAL_OPTIONS: [ApprovalOption; 3] = [
    ApprovalOption::AllowOnce,
    ApprovalOption::AllowBatch,
    ApprovalOption::Deny,
];

/// The search results panel id.
pub const SEARCH_PANEL: &str = "search-results";
/// The research job-list panel id.
pub const RESEARCH_JOBS_PANEL: &str = "research-jobs";
/// The skills tab lives in the memory modal, never as a top-level page.
pub const SKILLS_PANEL: &str = "memory-skills";
/// The email library panel id.
pub const EMAIL_LIBRARY_PANEL: &str = "email-library";
/// The calendar view panel id.
pub const CALENDAR_PANEL: &str = "calendar-view";
/// The cookbook panel id.
pub const COOKBOOK_PANEL: &str = "cookbook";
/// The MCP console panel id.
pub const MCP_PANEL: &str = "mcp-console";

/// The shell each panel belongs to.
#[must_use]
pub fn shell_for(panel: &str) -> Option<Shell> {
    if matches!(panel, SEARCH_PANEL | RESEARCH_JOBS_PANEL | MCP_PANEL) {
        return Some(Shell::Main);
    }
    if matches!(panel, EMAIL_LIBRARY_PANEL | CALENDAR_PANEL | COOKBOOK_PANEL) {
        return Some(Shell::Standalone);
    }
    if panel == SKILLS_PANEL {
        return Some(Shell::MemoryModal);
    }
    None
}

/// Skills are a tab in the memory modal; a top-level skills route is refused.
#[must_use]
pub fn skills_access(panel: &str) -> Access {
    if matches!(panel, SKILLS_PANEL) {
        Access::Allowed
    } else {
        Access::Hidden
    }
}

/// An admin-only panel is disabled with a reason for a non-admin, never
/// rendered as a plausible-looking stub (N2).
#[must_use]
pub fn admin_panel_access(panel: &str, is_admin: bool) -> Access {
    if !matches!(panel, MCP_PANEL | COOKBOOK_PANEL) {
        return Access::Allowed;
    }
    if is_admin {
        Access::Allowed
    } else {
        Access::Disabled {
            reason: "Admin access is required for this panel.",
        }
    }
}

/// Calendar views: month, week and year are the only supported views.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalendarView {
    /// The month grid.
    Month,
    /// The week agenda.
    Week,
    /// The year overview.
    Year,
}

/// Parses a calendar view id, refusing anything else.
#[must_use]
pub fn calendar_view(id: &str) -> Option<CalendarView> {
    // Byte comparisons on ASCII literals; no allocation and no Unicode traps.
    let bytes = id.as_bytes();
    if bytes == b"month" {
        Some(CalendarView::Month)
    } else if bytes == b"week" {
        Some(CalendarView::Week)
    } else if bytes == b"year" {
        Some(CalendarView::Year)
    } else {
        None
    }
}

/// The seven cookbook modules, in the order the UI lists them.
pub const COOKBOOK_MODULES: [&str; 7] = [
    "models",
    "downloads",
    "hardware",
    "dependencies",
    "recipes",
    "profiles",
    "diagnostics",
];

/// Whether a cookbook module is registered.
#[must_use]
pub fn is_cookbook_module(id: &str) -> bool {
    let mut i = 0;
    while i < COOKBOOK_MODULES.len() {
        let name = COOKBOOK_MODULES[i].as_bytes();
        if name == id.as_bytes() {
            return true;
        }
        i += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_approval_card_has_exactly_three_display_only_options() {
        assert_eq!(APPROVAL_OPTIONS.len(), 3);
        assert!(APPROVAL_OPTIONS.contains(&ApprovalOption::AllowOnce));
        assert!(APPROVAL_OPTIONS.contains(&ApprovalOption::AllowBatch));
        assert!(APPROVAL_OPTIONS.contains(&ApprovalOption::Deny));
    }

    #[test]
    fn skills_is_only_a_memory_modal_tab() {
        assert_eq!(shell_for(SKILLS_PANEL), Some(Shell::MemoryModal));
        assert_eq!(skills_access(SKILLS_PANEL), Access::Allowed);
        assert_eq!(skills_access("skills"), Access::Hidden);
    }

    #[test]
    fn admin_panels_are_disabled_with_a_reason_for_non_admins() {
        for panel in [MCP_PANEL, COOKBOOK_PANEL] {
            assert_eq!(
                admin_panel_access(panel, false),
                Access::Disabled {
                    reason: "Admin access is required for this panel."
                }
            );
            assert_eq!(admin_panel_access(panel, true), Access::Allowed);
        }
        assert_eq!(admin_panel_access(SEARCH_PANEL, false), Access::Allowed);
    }

    #[test]
    fn calendar_views_are_a_closed_set() {
        assert_eq!(calendar_view("month"), Some(CalendarView::Month));
        assert_eq!(calendar_view("week"), Some(CalendarView::Week));
        assert_eq!(calendar_view("year"), Some(CalendarView::Year));
        assert_eq!(calendar_view("day"), None);
    }

    #[test]
    fn every_panel_has_a_shell_and_unknown_panels_are_refused() {
        for panel in [
            SEARCH_PANEL,
            RESEARCH_JOBS_PANEL,
            SKILLS_PANEL,
            EMAIL_LIBRARY_PANEL,
            CALENDAR_PANEL,
            COOKBOOK_PANEL,
            MCP_PANEL,
        ] {
            assert!(shell_for(panel).is_some(), "{panel}");
        }
        assert_eq!(shell_for("does-not-exist"), None);
    }

    #[test]
    fn the_cookbook_has_exactly_seven_modules() {
        assert_eq!(COOKBOOK_MODULES.len(), 7);
        for module in COOKBOOK_MODULES {
            assert!(is_cookbook_module(module), "{module}");
        }
        assert!(!is_cookbook_module("unknown"));
    }
}
