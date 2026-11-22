//! Outbound network policy helpers.
//!
//! [`ssrf`] is the single configurable SSRF guard that replaces the two Python
//! policies (`url_safety.py` and `url_security.py`). It is pure policy: it never
//! opens a socket.

/// Configurable SSRF policy for user-supplied outbound URLs.
pub mod ssrf;
