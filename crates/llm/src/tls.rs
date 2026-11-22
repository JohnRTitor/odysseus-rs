//! TLS verification for outbound LLM-provider requests.
//!
//! Ports `src/tls_overrides.py` (all 91 lines) into a pure decision. The Python
//! module reads `LLM_CA_BUNDLE` once at import time and builds an `ssl.SSLContext`
//! that trusts the operator's PEM bundle *on top of* the system trust store;
//! `llm_verify()` then hands that context to httpx, or plain `True` when there
//! is no bundle to load. This crate cannot depend on Python's `ssl` module, so
//! only the **decision** is ported: which env values become a bundle path, when
//! that path is used, and what the caller must do. The caller owns the real TLS
//! context.
//!
//! # What the Python actually decides
//!
//! `_extra_bundle_path` is `(os.environ.get("LLM_CA_BUNDLE") or "").strip() or
//! None` — an unset or whitespace-only value is "no bundle" (`None`), anything
//! else is a path with leading/trailing whitespace removed. `_build_ssl_context`
//! then takes three branches, in this order:
//!
//! 1. no path → no context (`llm_verify()` returns `True`);
//! 2. path is not a file → warn and no context (`True`);
//! 3. `load_verify_locations` raises `SSLError`/`OSError` → warn and no context
//!    (`True`); otherwise the extended context is returned.
//!
//! Every branch either keeps the default trust store or *adds* trust to it.
//! There is deliberately no "verify=off" setting.
//!
//! # Fail closed
//!
//! The module has no outcome that disables verification: an unset, empty,
//! whitespace-only, missing-file or unloadable-bundle input all resolve to
//! [`TlsVerifyMode::Default`] (verify with the system store). [`TlsVerifyMode`]
//! has no "ignore" variant, so a caller cannot represent "do not verify" with
//! this API at all. Ambiguous input is never treated as permission to weaken
//! TLS.
//!
//! # Why the inputs are injected
//!
//! The Python reads `os.environ`, `os.path.isfile` and `ssl` directly. This
//! crate does no IO and reads no globals (`AGENTS.md` §4): the env value and
//! the two facts the SSL layer reports are parameters. That keeps the decision
//! a pure function and lets a test drive every branch without touching the
//! filesystem or the network.

/// The verification policy for one outbound LLM-provider request.
///
/// Ports the two possible results of Python's `llm_verify()`: a bare `True`
/// (the default trust store) or an `ssl.SSLContext` with the operator's extra
/// bundle layered on top. Both verify; only the trust set differs.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TlsVerifyMode {
    /// Verify with the default (system / certifi) trust store.
    ///
    /// This is Python's `True` return: no `LLM_CA_BUNDLE` was configured, or
    /// the configured bundle could not be used, so httpx's built-in trust
    /// store applies unchanged.
    Default,
    /// Verify with the default trust store *plus* an operator-supplied CA.
    ///
    /// This is the `ssl.SSLContext` Python returns after successfully loading
    /// `LLM_CA_BUNDLE`. `bundle_path` is the exact path passed to
    /// `load_verify_locations` (whitespace already removed).
    Extended {
        /// The stripped `LLM_CA_BUNDLE` path that was loaded.
        bundle_path: Box<str>,
    },
}

/// The effective `LLM_CA_BUNDLE` path, or `None` when it is unset/blank.
///
/// Ports the module-level assignment
/// `(os.environ.get("LLM_CA_BUNDLE") or "").strip() or None`
/// (`src/tls_overrides.py:47`). An absent value and a value containing only
/// whitespace both mean "no bundle".
#[must_use]
pub fn extra_bundle_path(ca_bundle: Option<&str>) -> Option<&str> {
    let path = ca_bundle.map(py_strip).filter(|path| !path.is_empty())?;
    Some(path)
}

/// Decide what an outbound LLM request must pass as its TLS verification.
///
/// Ports `_build_ssl_context` (`src/tls_overrides.py:50`) and `llm_verify`
/// (`:86`) together. `bundle_is_file` stands in for `os.path.isfile`, and
/// `bundle_loads` stands in for whether `ctx.load_verify_locations` succeeded;
/// both are facts supplied by the caller, not checks performed here.
///
/// Returns [`TlsVerifyMode::Extended`] only when a non-blank path was given,
/// that path is a file, and the bundle loaded. Every other input — including
/// ambiguous ones — returns [`TlsVerifyMode::Default`], so verification is
/// never silently turned off.
#[must_use]
pub fn llm_verify_mode(
    ca_bundle: Option<&str>,
    bundle_is_file: bool,
    bundle_loads: bool,
) -> TlsVerifyMode {
    let Some(path) = extra_bundle_path(ca_bundle) else {
        return TlsVerifyMode::Default;
    };

    if !bundle_is_file || !bundle_loads {
        return TlsVerifyMode::Default;
    }

    TlsVerifyMode::Extended {
        bundle_path: path.into(),
    }
}

/// Python `str.strip()` over a `&str`.
///
/// Rust's [`str::trim`] strips the Unicode `White_Space` set, which is almost
/// Python's `isspace()` set but omits U+001C–U+001F (the file/group/record/unit
/// separators) that Python does strip. Those four are added here so the
/// coercion matches the recorded Python behaviour exactly. NUL (U+0000) is
/// not whitespace in either language and is deliberately left in place.
fn py_strip(value: &str) -> &str {
    value.trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, '\u{001c}' | '\u{001d}' | '\u{001e}' | '\u{001f}')
    })
}

#[cfg(test)]
mod tests {
    use std::mem::size_of;

    use super::{TlsVerifyMode, extra_bundle_path, llm_verify_mode};

    /// Cases recorded from the real `src/tls_overrides.py` through the oracle
    /// adapter (`/tmp/opencode/probe_tls_worker/bridge_tls/cases.jsonl`).
    #[test]
    fn recorded_branch_outcomes() {
        // Unset / empty / whitespace-only: default trust, no path.
        for value in [None, Some(""), Some("   "), Some("\t\n\r")] {
            assert_eq!(
                llm_verify_mode(value, true, true),
                TlsVerifyMode::Default,
                "blank env value {value:?} must verify with the default store"
            );
            assert_eq!(extra_bundle_path(value), None);
        }

        // A path that is not a file fails closed, even though it looks set.
        assert_eq!(
            llm_verify_mode(Some("  /etc/ca.pem  "), false, true),
            TlsVerifyMode::Default
        );
        // A file whose bundle fails to load fails closed too.
        assert_eq!(
            llm_verify_mode(Some("  /etc/ca.pem  "), true, false),
            TlsVerifyMode::Default
        );

        // Only a real file that loads extends trust, with the stripped path.
        assert_eq!(
            llm_verify_mode(Some("  /etc/ca.pem  "), true, true),
            TlsVerifyMode::Extended {
                bundle_path: "/etc/ca.pem".into()
            }
        );
    }

    /// "false"/"off"/"0" are paths, not a "disable verification" flag: with a
    /// loadable file they all extend trust; without one they fall back to the
    /// default. Neither outcome disables verification.
    #[test]
    fn falsey_strings_are_paths_not_flags() {
        for value in [
            "0",
            "1",
            "true",
            "TRUE",
            "false",
            "no",
            "off",
            "on",
            "verify=False",
        ] {
            assert_eq!(
                llm_verify_mode(Some(value), true, true),
                TlsVerifyMode::Extended {
                    bundle_path: value.into()
                },
                "{value:?} is an ordinary path when it is a loadable file"
            );
            assert_eq!(
                llm_verify_mode(Some(value), false, false),
                TlsVerifyMode::Default,
                "{value:?} must fail closed when it is not a loadable file"
            );
        }
    }

    /// Recorded unicode/whitespace cases: the coercion is Python `str.strip()`,
    /// including the U+001C–U+001F separators Rust's `trim` alone would keep.
    #[test]
    fn stripping_matches_python() {
        for (input, expected) in [
            ("\x1c/ca.pem\x1c", Some("/ca.pem")),
            ("\x1d  /ca.pem  \x1e", Some("/ca.pem")),
            ("\x1f\x1f", None),
            ("\u{0085}/ca.pem\u{0085}", Some("/ca.pem")),
            ("\u{00a0}/ca.pem\u{00a0}", Some("/ca.pem")),
            ("\u{2007}/ca.pem\u{2007}", Some("/ca.pem")),
            ("\u{202f}/ca.pem\u{202f}", Some("/ca.pem")),
            ("\u{3000}/ca.pem\u{3000}", Some("/ca.pem")),
            ("\u{000b}/ca.pem\u{000b}", Some("/ca.pem")),
            // NUL is not whitespace in Python; it stays in the path.
            ("\0/ca.pem\0", Some("\0/ca.pem\0")),
        ] {
            assert_eq!(extra_bundle_path(Some(input)), expected, "input {input:?}");
        }
    }

    /// There is no input that disables verification: every combination of the
    /// injected facts verifies, either with the default or the extended store.
    #[test]
    fn fail_closed_for_every_input_combination() {
        for value in [
            None,
            Some(""),
            Some(" /ca.pem "),
            Some("off"),
            Some("日本語"),
        ] {
            for is_file in [false, true] {
                for loads in [false, true] {
                    let mode = llm_verify_mode(value, is_file, loads);
                    assert!(matches!(
                        mode,
                        TlsVerifyMode::Default | TlsVerifyMode::Extended { .. }
                    ));
                    if !is_file || !loads {
                        assert_eq!(mode, TlsVerifyMode::Default);
                    }
                }
            }
        }
    }

    /// The decision value is small enough to be passed by value freely.
    #[test]
    fn mode_is_small() {
        assert!(size_of::<TlsVerifyMode>() <= 24);
    }
}
