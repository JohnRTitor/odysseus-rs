//! The local-host predicate, pinned rule by rule.
//!
//! `is_local_host` decides whether a configured endpoint may be probed at all,
//! so the rules it applies are a security decision, not a convenience. This
//! file pins each rule on its own, because the predicate has a second copy in
//! `odysseus-llm` (`src/cache_affinity.rs`) that has to be kept in step by hand
//! — `AGENTS.md` §8 forbids `odysseus-llm` from importing the store crate — and
//! a rule that only one copy has is a rule that drifts.
//!
//! The IPv6 link-local case is the one that drifted: the IPv4 arm has always
//! covered `169.254.0.0/16`, and the IPv6 arm covered only `::1` and the
//! unique-local block, so `fe80::/10` was not local on one family while its
//! IPv4 counterpart was. The doc comment claimed link-local was handled.

use odysseus_store::model_endpoints_capabilities::is_local_host;

/// The named hosts that are local.
#[test]
fn the_named_and_dotless_hosts_are_local() {
    for local in [
        // The two names the Python names outright.
        "localhost",
        "host.docker.internal",
        // An mDNS suffix, not a file extension.
        "my-box.local",
        // A container or service name: a dotless name is not a public domain.
        "some-service",
        "n8n",
    ] {
        assert!(is_local_host(local), "{local} must be local");
    }
}

/// Loopback, on both families.
#[test]
fn loopback_is_local_on_both_families() {
    for local in ["127.0.0.1", "127.1.2.3", "::1"] {
        assert!(is_local_host(local), "{local} must be local");
    }
}

/// The private ranges, on both families.
#[test]
fn private_ranges_are_local_on_both_families() {
    for local in [
        "192.168.1.5",
        "10.0.0.7",
        "172.16.4.4",
        "fd00::1",
        "fc00::1",
    ] {
        assert!(is_local_host(local), "{local} must be local");
    }
}

/// Link-local, on both families.
///
/// `169.254.0.0/16` and `fe80::/10` are the same idea: an address that is only
/// meaningful on the link it was assigned on. The IPv4 arm covered it and the
/// IPv6 arm did not, which is the asymmetry this file exists to pin shut.
#[test]
fn link_local_is_local_on_both_families() {
    for local in ["169.254.1.1", "fe80::1", "fe80::abcd:1234"] {
        assert!(is_local_host(local), "{local} must be local");
    }
}

/// The Tailscale CGNAT block, and only that block.
#[test]
fn the_tailscale_block_is_local_and_its_neighbours_are_not() {
    for local in ["100.64.0.1", "100.127.255.254"] {
        assert!(is_local_host(local), "{local} must be local");
    }
    for remote in ["100.63.255.255", "100.128.0.1", "100.0.0.1"] {
        assert!(!is_local_host(remote), "{remote} must not be local");
    }
}

/// A public address is not local, on either family.
#[test]
fn public_addresses_are_not_local() {
    for remote in [
        "api.openai.com",
        "example.com",
        "8.8.8.8",
        "203.0.113.7",
        "2001:db8::1",
        // A multicast address is not a host address either.
        "ff02::1",
    ] {
        assert!(!is_local_host(remote), "{remote} must not be local");
    }
}

/// An empty host is not local, and neither is a host that is only whitespace.
#[test]
fn an_empty_host_is_not_local() {
    assert!(!is_local_host(""));
    assert!(!is_local_host("   "));
}
