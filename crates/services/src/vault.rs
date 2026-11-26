//! Vault invocation hygiene: a password can never appear in process argv.
//!
//! Ported from `src/tools/vault.py:27,162` and pinned by
//! `tests/test_vault_password_not_in_argv.py`. The Python route was once
//! vulnerable to `bw unlock <password> --raw`, which exposes the master password
//! to every process on the host via `/proc`. The fix feeds it on stdin instead.
//!
//! Rust makes this unrepresentable rather than merely checking at runtime:
//! [`BwInvocation`] stores its argv and its password in separate fields, and the
//! only constructor that carries a password (`unlock`) puts it in `input_text`.
//! `VaultPassword::as_secret` is deliberately crate-private, so a caller
//! outside this module cannot turn a secret into an argv element for
//! [`BwInvocation::without_password`]. The environment-based path
//! (`--passwordenv`) uses the fixed name `BW_PASSWORD`; its constructor takes
//! no caller-supplied string, so the variable NAME in argv cannot be a secret
//! either.

use std::fmt;

/// A vault master password. Its `Debug` never prints the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct VaultPassword(String);

impl VaultPassword {
    /// Wraps a password read from a secure source (stdin, a prompt, or env).
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The secret bytes, for the `unlock` constructor that owns the stdin payload.
    ///
    /// Crate-private on purpose: exposing this to callers would let a secret be
    /// passed to [`BwInvocation::without_password`] as an argv element, which
    /// is the exact vulnerability this module exists to prevent.
    #[must_use]
    pub(crate) fn as_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for VaultPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VaultPassword([redacted])")
    }
}

/// How the password reaches the `bw` child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasswordChannel {
    /// Feed the secret plus a newline on the child's stdin.
    Stdin,
    /// Set `BW_PASSWORD` in the child's environment and pass
    /// `--passwordenv BW_PASSWORD` in argv (the NAME, never the secret).
    Environment {
        /// The environment variable name, never its value.
        variable: String,
    },
}

/// A fully constructed `bw` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BwInvocation {
    args: Vec<String>,
    channel: Option<PasswordChannel>,
}

/// The environment variable the Python `--passwordenv` path uses.
pub const PASSWORD_ENV: &str = "BW_PASSWORD";

impl BwInvocation {
    /// `bw unlock --raw`, with the password on stdin.
    ///
    /// The Python route's vulnerable shape was `["unlock", master_password,
    /// "--raw"]`; the safe shape is `["unlock", "--raw"]` with
    /// `input_text = master_password + "\n"`.
    #[must_use]
    pub fn unlock(password: &VaultPassword) -> (Self, String) {
        let invocation = Self {
            args: vec!["unlock".to_owned(), "--raw".to_owned()],
            channel: Some(PasswordChannel::Stdin),
        };
        // The newline is part of the stdin payload, not of any argv element.
        (invocation, format!("{}\n", password.as_secret()))
    }

    /// `bw unlock --raw` with the secret in the child's environment.
    ///
    /// Only the fixed variable NAME `BW_PASSWORD` enters argv (the Python
    /// route's spelling); the caller sets the environment itself. The function
    /// takes no string argument precisely so a caller cannot smuggle a secret
    /// into argv as an invented variable name.
    #[must_use]
    pub fn unlock_via_environment() -> Self {
        Self {
            args: vec![
                "unlock".to_owned(),
                "--raw".to_owned(),
                "--passwordenv".to_owned(),
                PASSWORD_ENV.to_owned(),
            ],
            channel: Some(PasswordChannel::Environment {
                variable: PASSWORD_ENV.to_owned(),
            }),
        }
    }

    /// A command that needs no secret (list, get, lock, sync).
    ///
    /// # A secret must never enter argv
    ///
    /// The vulnerable shape is unconstructible through the public API: the
    /// secret is crate-private and is never returned for placement in argv.
    /// Re-opening `VaultPassword::as_secret` would make this compile and
    /// therefore fail the doctest:
    ///
    /// ```compile_fail
    /// use odysseus_services::vault::{BwInvocation, VaultPassword};
    /// let password = VaultPassword::new("correct horse battery staple");
    /// let _ = BwInvocation::without_password(&["unlock", password.as_secret(), "--raw"]);
    /// ```
    #[must_use]
    pub fn without_password(args: &[&str]) -> Self {
        Self {
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            channel: None,
        }
    }

    /// The argv slice to hand to `Command::new("bw").args(...)`.
    ///
    /// This type makes it structurally impossible for a password to appear
    /// here: [`VaultPassword`] is only ever stored in the returned stdin
    /// string or as an environment variable NAME.
    #[must_use]
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Where the secret goes, if this command needs one.
    #[must_use]
    pub const fn channel(&self) -> Option<&PasswordChannel> {
        self.channel.as_ref()
    }

    /// `true` when this invocation carries a secret channel.
    #[must_use]
    pub const fn needs_password(&self) -> bool {
        self.channel.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unlock_argv_never_contains_the_password() {
        let password = VaultPassword::new("correct horse battery staple");
        let (invocation, stdin) = BwInvocation::unlock(&password);
        assert_eq!(invocation.args(), ["unlock", "--raw"]);
        assert!(
            invocation
                .args()
                .iter()
                .all(|arg| !arg.contains("correct horse"))
        );
        assert_eq!(stdin, "correct horse battery staple\n");
    }

    #[test]
    fn the_password_is_fed_on_stdin_not_as_a_positional_arg() {
        // The exact Python source-level assertions ported as a behavioural
        // test: ["unlock", "--raw"] must exist and the secret must only appear
        // in the stdin payload.
        let password = VaultPassword::new("s3cret");
        let (invocation, stdin) = BwInvocation::unlock(&password);
        assert_eq!(
            invocation.args(),
            ["unlock", "--raw"],
            "the vulnerable [\"unlock\", password] shape must not be constructible"
        );
        assert!(stdin.ends_with('\n'));
        assert_eq!(invocation.channel(), Some(&PasswordChannel::Stdin));
    }

    #[test]
    fn the_password_environment_path_puts_only_the_fixed_name_in_argv() {
        let invocation = BwInvocation::unlock_via_environment();
        assert_eq!(
            invocation.args(),
            ["unlock", "--raw", "--passwordenv", "BW_PASSWORD"]
        );
        assert_eq!(
            invocation.channel(),
            Some(&PasswordChannel::Environment {
                variable: PASSWORD_ENV.to_owned()
            })
        );
    }

    #[test]
    fn no_public_path_puts_a_vault_password_into_argv() {
        // The secret reached by `as_secret` is crate-private; every public
        // constructor either emits it on stdin or emits only a fixed name.
        let password = VaultPassword::new("correct horse battery staple");
        let (unlock, stdin) = BwInvocation::unlock(&password);
        let environment = BwInvocation::unlock_via_environment();
        let plain = BwInvocation::without_password(&["list", "items", "--search", "notes"]);
        for invocation in [&unlock, &environment, &plain] {
            assert!(
                invocation
                    .args()
                    .iter()
                    .all(|arg| !arg.contains("correct horse battery staple")),
                "a public constructor leaked the secret into argv: {:?}",
                invocation.args()
            );
        }
        // The only place the secret appears is the stdin payload.
        assert_eq!(stdin, "correct horse battery staple\n");
    }

    #[test]
    fn commands_without_a_secret_have_no_channel() {
        let invocation = BwInvocation::without_password(&["list", "items", "--search", "notes"]);
        assert_eq!(invocation.args(), ["list", "items", "--search", "notes"]);
        assert!(!invocation.needs_password());
        assert_eq!(invocation.channel(), None);
    }

    #[test]
    fn debug_of_a_password_never_leaks_the_secret() {
        let password = VaultPassword::new("hunter2");
        let debug = format!("{password:?}");
        assert!(!debug.contains("hunter2"));
        assert!(debug.contains("redacted"));
    }

    #[test]
    fn an_empty_password_still_uses_stdin() {
        let (invocation, stdin) = BwInvocation::unlock(&VaultPassword::new(""));
        assert_eq!(invocation.args(), ["unlock", "--raw"]);
        assert_eq!(stdin, "\n");
    }
}
