//! Adaptive input-token budget for the agent loop (Python issue #1170).
//!
//! The old `min(context_length or budget, budget)` made the 6000 default a
//! hard ceiling for every model: a 128K model was silently capped at 6000
//! input tokens. This computes the effective budget from the model's
//! discovered window when the user has not set an explicit budget, while an
//! explicit choice is honoured exactly (clamped to a known window only).

/// Ceiling for an *auto* budget, so a 1M-context model gets a large but
/// bounded prompt rather than a pathological one every turn.
pub const DEFAULT_HARD_MAX: i64 = 200_000;
/// The default budget and the "auto" sentinel value.
pub const DEFAULT_BUDGET: i64 = 6_000;
/// Fraction of the context window used by the auto budget.
pub const DEFAULT_HEADROOM: f64 = 0.85;

/// Compute the effective soft input-token budget.
///
/// `explicit` means the user chose a non-default budget; the default value is
/// the auto sentinel. Pass `context_length = 0` when the window is unknown —
/// auto-scaling then stays conservative instead of trusting a bare fallback.
///
/// # Errors
///
/// A non-finite `headroom` reproduces Python's `int(float)` failure on the
/// auto-scaling branch: `NaN` yields a `ValueError`, an infinity an
/// `OverflowError`. The source raises those too; it does not swallow them.
pub fn compute_input_token_budget(
    configured: i64,
    context_length: i64,
    explicit: bool,
    default: Option<i64>,
    headroom: Option<f64>,
    hard_max: Option<i64>,
) -> Result<i64, String> {
    if explicit && configured > 0 {
        return Ok(if context_length > 0 {
            configured.min(context_length)
        } else {
            configured
        });
    }

    if context_length > 0 {
        let headroom = headroom.unwrap_or(DEFAULT_HEADROOM);
        if headroom.is_nan() {
            return Err(String::from(
                "ValueError: cannot convert float NaN to integer",
            ));
        }
        if headroom.is_infinite() {
            return Err(String::from(
                "OverflowError: cannot convert float infinity to integer",
            ));
        }
        // `.trunc()` is Python's `int()` rule for floats: toward zero.
        #[expect(
            clippy::cast_possible_truncation,
            reason = "explicit .trunc() reproduces Python's int(float) rule; the result is then clamped"
        )]
        let scaled = (window_as_f64(context_length) * headroom).trunc() as i64;
        return Ok(scaled.min(hard_max.unwrap_or(DEFAULT_HARD_MAX)).max(1));
    }

    Ok(if configured > 0 {
        configured
    } else {
        default.unwrap_or(DEFAULT_BUDGET)
    })
}

/// Whether a saved budget is a deliberate, explicit cap.
///
/// The settings-save path materialises every default into `settings.json`, so
/// this keys off the **value**, not the presence of the key: a persisted
/// default must still read as auto.
#[must_use]
pub fn budget_is_explicit(configured: i64, default: Option<i64>) -> bool {
    configured > 0 && configured != default.unwrap_or(DEFAULT_BUDGET)
}

/// `i64 -> f64` conversion for the scaling path. Python multiplies the window
/// as a float too, so both sides lose precision above 2^53 identically.
#[expect(
    clippy::cast_precision_loss,
    reason = "Python multiplies the window as a float too; both lose precision above 2^53 identically"
)]
fn window_as_f64(value: i64) -> f64 {
    value as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auto(configured: i64, window: i64) -> i64 {
        compute_input_token_budget(configured, window, false, None, None, None).unwrap_or_default()
    }

    fn explicit(configured: i64, window: i64) -> i64 {
        compute_input_token_budget(configured, window, true, None, None, None).unwrap_or_default()
    }

    #[test]
    fn default_scales_to_the_context_window() {
        assert_eq!(auto(6000, 128_000), 108_800);
        assert_eq!(auto(6000, 1_000_000), DEFAULT_HARD_MAX);
    }

    #[test]
    fn an_explicit_budget_is_honoured_and_only_clamped_to_a_known_window() {
        assert_eq!(explicit(6000, 128_000), 6000);
        assert_eq!(explicit(50_000, 128_000), 50_000);
        assert_eq!(explicit(200_000, 32_000), 32_000);
        // hard_max is an auto-only ceiling; it must not cap an explicit choice.
        assert_eq!(
            compute_input_token_budget(900_000, 1_000_000, true, None, None, Some(100_000))
                .unwrap_or_default(),
            900_000
        );
    }

    #[test]
    fn an_unknown_window_uses_the_conservative_budget() {
        assert_eq!(auto(6000, 0), 6000);
        assert_eq!(auto(0, 0), DEFAULT_BUDGET);
        assert_eq!(explicit(7000, 0), 7000);
    }

    #[test]
    fn hard_max_overrides_the_auto_branch_in_both_directions() {
        assert_eq!(
            compute_input_token_budget(6000, 1_000_000, false, None, None, Some(900_000))
                .unwrap_or_default(),
            850_000
        );
        assert_eq!(
            compute_input_token_budget(6000, 128_000, false, None, None, Some(50_000))
                .unwrap_or_default(),
            50_000
        );
    }

    #[test]
    fn headroom_and_default_are_overridable() {
        assert_eq!(
            compute_input_token_budget(6000, 128_000, false, None, Some(0.5), None)
                .unwrap_or_default(),
            64_000
        );
        assert_eq!(
            compute_input_token_budget(0, 0, false, Some(8000), None, None).unwrap_or_default(),
            8000
        );
    }

    #[test]
    fn a_non_finite_headroom_is_an_error_not_a_silent_budget() {
        let nan = compute_input_token_budget(1, 128_000, false, None, Some(f64::NAN), None);
        assert_eq!(
            nan,
            Err(String::from(
                "ValueError: cannot convert float NaN to integer"
            ))
        );
        let inf = compute_input_token_budget(1, 128_000, false, None, Some(f64::INFINITY), None);
        assert_eq!(
            inf,
            Err(String::from(
                "OverflowError: cannot convert float infinity to integer"
            ))
        );
    }

    #[test]
    fn the_default_value_is_the_auto_sentinel() {
        assert!(!budget_is_explicit(6000, None));
        assert!(!budget_is_explicit(6000, Some(6000)));
        assert!(budget_is_explicit(12000, None));
        assert!(!budget_is_explicit(12000, Some(12000)));
        assert!(!budget_is_explicit(0, None));
        assert!(!budget_is_explicit(-1, None));
    }
}
