// Several public helpers in this module are exposed for future slash-command
// wiring (`/network allow <host>`, `/network deny <host>`) and for the
// approval-modal hook that v0.7.x adds incrementally. Dead-code warnings
// would otherwise be noisy until those call sites land.
#![allow(dead_code)]
// Audit-write failure must route through `tracing::*`, not raw stderr —
// a raw print interleaves with the REPL transcript, while the CLI's file
// log (`~/.codesmith/logs/codesmith.log`) records `tracing` events.
#![deny(clippy::print_stdout)]
#![deny(clippy::print_stderr)]

//! Per-domain network policy for outbound network calls (#135).
//!
//! Three small pieces:
//!
//! 1. [`Decision`] — `Allow | Deny | Prompt`.
//! 2. [`NetworkPolicy`] — a list of allow/deny hostnames + a default decision,
//!    with **deny-wins precedence**: a host that matches an entry in `deny`
//!    is denied even if it also matches `allow`.
//! 3. [`NetworkAuditor`] — appends one plaintext line per outbound call to
//!    `~/.codesmith/audit.log` in the format described below.
//!
//! In addition, [`NetworkSessionCache`] holds in-process "approve once for
//! this session" state for the `Prompt` flow, and [`NetworkDenied`] is the
//! structured error surfaced to callers when a host is blocked.
//!
//! # Host-matching rules
//!
//! * **Exact match** — an entry like `api.deepseek.com` matches only the host
//!   `api.deepseek.com` (case-insensitive).
//! * **Subdomain match** — an entry that **starts with a leading dot**, e.g.
//!   `.example.com`, matches any subdomain (`api.example.com`, `a.b.example.com`)
//!   but **not** the apex `example.com`. To match both, list both.
//!
//! Matching is case-insensitive and trims a single trailing dot from the host
//! (so `example.com.` and `example.com` are equivalent).
//!
//! # Audit-log format
//!
//! ```text
//! <RFC3339-timestamp> network <host> <tool> <Allow|Deny|Prompt-Approved|Prompt-Denied|TrustedProxyFakeIp-Allow>
//! ```
//!
//! Plaintext, one line per call, appended to `<audit_path>` (defaults to
//! `~/.codesmith/audit.log`). Best-effort: write failures are logged but do
//! not block the call.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// What the policy decided about an outbound network call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Allow the call without prompting.
    Allow,
    /// Deny the call. Surfaced to callers as [`NetworkDenied`].
    Deny,
    /// Defer to the user via an approval prompt.
    Prompt,
}

/// True when `host` is a loopback endpoint: `localhost` (case-insensitive,
/// optional trailing dot), any IPv4 address in `127.0.0.0/8`, `::1`, or an
/// IPv4-mapped loopback. Parsing-based, so look-alike names such as
/// `127.evil.com` or `localhost.evil.com` are **not** loopback — a
/// prefix/substring match here is the classic bypass.
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim().trim_end_matches('.');
    let unbracketed = trimmed.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
    let normalized = (unbracketed.unwrap_or(trimmed)).to_ascii_lowercase();
    if normalized == "localhost" {
        return true;
    }
    match normalized.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(IpAddr::V6(v6)) => {
            v6.is_loopback() || matches!(v6.to_ipv4_mapped(), Some(v4) if v4.is_loopback())
        }
        Err(_) => false,
    }
}

/// True when a URL authority (`host`, `host:port`, `[v6]:port`,
/// `user@host:port`) names a loopback host. Bracketed IPv6 literals are
/// accepted with or without the brackets.
#[must_use]
pub fn authority_is_loopback(authority: &str) -> bool {
    let host_part = authority.rsplit('@').next().unwrap_or_default();
    let host = if let Some(rest) = host_part.strip_prefix('[') {
        rest.split(']').next().unwrap_or_default()
    } else {
        host_part.split(':').next().unwrap_or_default()
    };
    is_loopback_host(host)
}

impl Decision {
    /// String form used in audit-log lines.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "Allow",
            Self::Deny => "Deny",
            Self::Prompt => "Prompt",
        }
    }

    /// Parse a decision from a TOML string. Unknown values fall back to
    /// `Prompt` so a typo never silently disables the policy.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "allow" => Self::Allow,
            "deny" | "block" => Self::Deny,
            _ => Self::Prompt,
        }
    }
}

/// Map a network-policy evaluation to the per-input tool-approval gate
/// requirement (P1-5).
///
/// `Prompt` → `ApprovalRequirement::Required`: the standard **inline**
/// approval gate (with approve-for-session fingerprint dedup) owns the ask.
/// This replaces the old dead-end error — "requires approval; re-run after
/// `/network allow <host>`" — which wrote the config file but never
/// refreshed the live engine's policy snapshot, so the immediate retry the
/// message promised would fail again.
///
/// `Allow` → `Auto` (nothing to ask). `Deny` → `Auto` as well: the call
/// will hard-fail at execute time inside the tool's own policy check, and
/// prompting the user to approve a call the policy forbids would be absurd.
/// No decider attached (embeds) → `Auto`, preserving the pre-P1-5 embed
/// behavior.
#[must_use]
pub fn network_approval_requirement(
    decider: Option<&NetworkPolicyDecider>,
    host: &str,
    tool: &str,
) -> codesmith_tools::ApprovalRequirement {
    let Some(decider) = decider else {
        return codesmith_tools::ApprovalRequirement::Auto;
    };
    match decider.evaluate(host, tool) {
        Decision::Prompt => codesmith_tools::ApprovalRequirement::Required,
        Decision::Allow | Decision::Deny => codesmith_tools::ApprovalRequirement::Auto,
    }
}

/// Per-domain allow/deny list with a default fallback.
///
/// See the module docs for [host-matching rules](self#host-matching-rules)
/// and [deny-wins precedence](self#deny-wins-precedence).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkPolicy {
    /// Decision for hosts that match neither `allow` nor `deny`.
    #[serde(default = "default_decision")]
    pub default: DecisionToml,
    /// Hosts that should be allowed without prompting.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Hosts that should always be denied.
    #[serde(default)]
    pub deny: Vec<String>,
    /// Hostnames whose DNS may resolve to fake-IP/private proxy ranges in an
    /// explicitly trusted proxy setup. This does not affect literal IP URLs.
    #[serde(default)]
    pub proxy: Vec<String>,
    /// Whether to record one audit-log line per network call. Defaults to true.
    #[serde(default = "default_audit")]
    pub audit: bool,
}

fn default_decision() -> DecisionToml {
    DecisionToml::Prompt
}

fn default_audit() -> bool {
    true
}

impl Default for NetworkPolicy {
    fn default() -> Self {
        Self {
            default: DecisionToml::Prompt,
            allow: Vec::new(),
            deny: Vec::new(),
            proxy: Vec::new(),
            audit: true,
        }
    }
}

/// Wire-format wrapper for [`Decision`] used in serde-derived TOML/JSON. The
/// runtime API exposes [`Decision`] directly; this type only exists so
/// `default = "prompt"` round-trips cleanly through TOML.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DecisionToml {
    Allow,
    Deny,
    Prompt,
}

impl From<DecisionToml> for Decision {
    fn from(value: DecisionToml) -> Self {
        match value {
            DecisionToml::Allow => Self::Allow,
            DecisionToml::Deny => Self::Deny,
            DecisionToml::Prompt => Self::Prompt,
        }
    }
}

impl From<Decision> for DecisionToml {
    fn from(value: Decision) -> Self {
        match value {
            Decision::Allow => Self::Allow,
            Decision::Deny => Self::Deny,
            Decision::Prompt => Self::Prompt,
        }
    }
}

impl NetworkPolicy {
    /// Decide what to do for a single outbound call to `host`.
    ///
    /// **Deny-wins precedence**: if `host` matches any entry in `deny`, the
    /// answer is [`Decision::Deny`] regardless of `allow`. This makes deny
    /// lists safe to combine with broad allow rules.
    #[must_use]
    pub fn decide(&self, host: &str) -> Decision {
        let normalized = normalize_host(host);
        if normalized.is_empty() {
            // We don't pretend we can audit a malformed host; treat it as the
            // default (prompt or deny).
            return self.default.into();
        }
        if self
            .deny
            .iter()
            .any(|entry| host_matches(entry, &normalized))
        {
            return Decision::Deny;
        }
        if self
            .allow
            .iter()
            .any(|entry| host_matches(entry, &normalized))
        {
            return Decision::Allow;
        }
        self.default.into()
    }

    /// Append `host` to the allow list (de-duplicated, case-insensitive).
    /// Used by the prompt flow when the user picks "always for this host".
    pub fn add_allow(&mut self, host: &str) {
        let normalized = normalize_host(host);
        if normalized.is_empty() {
            return;
        }
        if !self
            .allow
            .iter()
            .any(|existing| normalize_host(existing) == normalized)
        {
            self.allow.push(normalized);
        }
    }

    /// Whether audit logging is enabled.
    #[must_use]
    pub fn audit_enabled(&self) -> bool {
        self.audit
    }

    /// Whether `host` is explicitly trusted to resolve through a local
    /// fake-IP proxy. Deny entries still win over this list.
    #[must_use]
    pub fn trusts_proxy_fakeip_host(&self, host: &str) -> bool {
        let normalized = normalize_host(host);
        if normalized.is_empty() {
            return false;
        }
        if self
            .deny
            .iter()
            .any(|entry| host_matches(entry, &normalized))
        {
            return false;
        }
        self.proxy
            .iter()
            .any(|entry| host_matches(entry, &normalized))
    }
}

/// Normalize a host for matching: lowercase, trim whitespace, strip a single
/// trailing dot (FQDN form), and strip a leading `*.` or `.` for entries that
/// are written that way in config (we treat both as subdomain wildcards on
/// the *match* side, but on input normalization we keep the leading dot so
/// `host_matches` can detect the wildcard intent).
/// Normalize a host for comparison and storage: trim, drop the FQDN dot,
/// lowercase, and turn a `*.` wildcard prefix into the leading-dot form the
/// matcher keys on. Shared with the CLI's `/network` store so what it
/// writes is exactly what this module matches.
pub fn normalize_host(host: &str) -> String {
    let trimmed = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if let Some(rest) = trimmed.strip_prefix("*.") {
        format!(".{rest}")
    } else {
        trimmed
    }
}

/// Match a single allow/deny entry against an already-normalized host.
fn host_matches(entry: &str, normalized_host: &str) -> bool {
    let entry_norm = normalize_host(entry);
    if let Some(suffix) = entry_norm.strip_prefix('.') {
        // Wildcard subdomain rule. Match any host ending in `.suffix`, but
        // *not* the bare `suffix` itself (per spec).
        if suffix.is_empty() {
            return false;
        }
        normalized_host.ends_with(&format!(".{suffix}"))
    } else {
        entry_norm == normalized_host
    }
}

/// Parse an IPv4 CIDR string such as `"198.18.0.0/15"` into `(base, prefix)`.
/// Returns `None` for malformed input or a prefix length above 32.
fn parse_ipv4_cidr(cidr: &str) -> Option<(Ipv4Addr, u8)> {
    let (addr, prefix) = cidr.split_once('/')?;
    let base: Ipv4Addr = addr.trim().parse().ok()?;
    let prefix: u8 = prefix.trim().parse().ok()?;
    if prefix > 32 {
        return None;
    }
    Some((base, prefix))
}

/// Whether `ip` is contained in the `base/prefix` IPv4 CIDR block.
fn ipv4_in_cidr(ip: Ipv4Addr, base: Ipv4Addr, prefix: u8) -> bool {
    if prefix == 0 {
        return true;
    }
    let mask: u32 = u32::MAX << (32 - prefix);
    (u32::from(ip) & mask) == (u32::from(base) & mask)
}

/// Restricted IPv4 space that must never be trusted as a fake-IP
/// placeholder: this-host, RFC1918 private, CGNAT, loopback, and
/// link-local (which carries the 169.254.169.254 cloud-metadata IP).
const RESTRICTED_FAKEIP_RANGES: [([u8; 4], u8); 7] = [
    ([0, 0, 0, 0], 8),
    ([10, 0, 0, 0], 8),
    ([100, 64, 0, 0], 10),
    ([127, 0, 0, 0], 8),
    ([169, 254, 0, 0], 16),
    ([172, 16, 0, 0], 12),
    ([192, 168, 0, 0], 16),
];

/// Whether the `base/prefix` CIDR overlaps any restricted range: two
/// blocks overlap iff they share the shorter of the two prefixes.
fn cidr_overlaps_restricted_range(base: Ipv4Addr, prefix: u8) -> bool {
    RESTRICTED_FAKEIP_RANGES
        .iter()
        .any(|&(restricted, rprefix)| {
            let common = prefix.min(rprefix);
            ipv4_in_cidr(base, Ipv4Addr::from(restricted), common)
        })
}

/// Best-effort writer for the network audit log.
#[derive(Debug, Clone)]
pub struct NetworkAuditor {
    path: PathBuf,
    enabled: bool,
}

impl NetworkAuditor {
    /// New auditor that writes to `path`. `enabled = false` turns it into a no-op.
    #[must_use]
    pub fn new(path: PathBuf, enabled: bool) -> Self {
        Self { path, enabled }
    }

    /// Auditor pointing at `~/.codesmith/audit.log`. Returns `None` if the
    /// home directory can't be resolved.
    #[must_use]
    pub fn default_path(enabled: bool) -> Option<Self> {
        let home = codesmith_config::codesmith_home().ok()?;
        Some(Self::new(home.join("audit.log"), enabled))
    }

    /// Append one line. Best-effort: errors are logged via `tracing::warn!`
    /// but never bubble back to the caller.
    pub fn record(&self, host: &str, tool: &str, decision_label: &str) {
        if !self.enabled {
            return;
        }
        if let Err(err) = self.try_record(host, tool, decision_label) {
            // Routed through `tracing` (observed only when a subscriber is
            // installed) rather than `eprintln!`, so a failed audit write
            // never interleaves with the REPL transcript.
            tracing::warn!(target: "network_policy", ?err, host, tool, "network audit write failed");
        }
    }

    fn try_record(&self, host: &str, tool: &str, decision_label: &str) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        writeln!(
            file,
            "{ts} network {host} {tool} {decision}",
            ts = Utc::now().to_rfc3339(),
            host = sanitize_field(host),
            tool = sanitize_field(tool),
            decision = decision_label,
        )
    }

    /// Path the auditor would write to. Mostly useful for tests.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Replace whitespace in a token so the line stays parseable.
fn sanitize_field(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_whitespace() { '_' } else { c })
        .collect()
}

/// In-process cache of "approve once for this session" decisions. Keyed by
/// normalized host. Thread-safe.
#[derive(Debug, Default, Clone)]
pub struct NetworkSessionCache {
    inner: Arc<Mutex<NetworkSessionCacheInner>>,
}

#[derive(Debug, Default)]
struct NetworkSessionCacheInner {
    approved: std::collections::HashSet<String>,
    denied: std::collections::HashSet<String>,
}

impl NetworkSessionCache {
    /// New empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Lock the inner state, recovering from poisoning instead of
    /// dropping the decision: the guarded data is two plain `HashSet`s,
    /// so a panic elsewhere in the process must not silently erase the
    /// user's session approvals/denials (the old `unwrap_or` fallbacks
    /// failed open and re-prompted forever).
    fn lock_inner(&self) -> std::sync::MutexGuard<'_, NetworkSessionCacheInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `true` if the host was previously approved this session.
    #[must_use]
    pub fn is_approved(&self, host: &str) -> bool {
        let normalized = normalize_host(host);
        self.lock_inner().approved.contains(&normalized)
    }

    /// `true` if the host was previously denied this session.
    #[must_use]
    pub fn is_denied(&self, host: &str) -> bool {
        let normalized = normalize_host(host);
        self.lock_inner().denied.contains(&normalized)
    }

    /// Mark the host as approved for the rest of this session.
    pub fn approve(&self, host: &str) {
        let normalized = normalize_host(host);
        let mut guard = self.lock_inner();
        guard.denied.remove(&normalized);
        guard.approved.insert(normalized);
    }

    /// Mark the host as denied for the rest of this session.
    pub fn deny(&self, host: &str) {
        let normalized = normalize_host(host);
        let mut guard = self.lock_inner();
        guard.approved.remove(&normalized);
        guard.denied.insert(normalized);
    }
}

/// Structured error surfaced to callers when an outbound call is blocked.
#[derive(Debug, Clone, Error)]
#[error("network call to '{0}' blocked by network policy")]
pub struct NetworkDenied(pub String);

impl NetworkDenied {
    /// The host that was denied.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.0
    }
}

/// Glue type that bundles a [`NetworkPolicy`] with a session cache and an
/// auditor. Tools call [`NetworkPolicyDecider::evaluate`] before any HTTP
/// transport is constructed; the result decides whether to proceed, deny,
/// or prompt the user.
#[derive(Debug, Clone)]
pub struct NetworkPolicyDecider {
    policy: NetworkPolicy,
    cache: NetworkSessionCache,
    auditor: Option<NetworkAuditor>,
    /// IPv4 CIDR ranges that are treated as benign fake-IP placeholders (e.g.
    /// a transparent-proxy / TUN setup running in `fake-ip` mode, where DNS
    /// resolves every hostname into a reserved range like `198.18.0.0/15`).
    /// A resolved IP inside one of these ranges bypasses the restricted-IP SSRF
    /// block; real private/loopback/link-local/metadata IPs are unaffected.
    trusted_fakeip_cidrs: Vec<(Ipv4Addr, u8)>,
}

impl NetworkPolicyDecider {
    /// Build a decider from a policy. The session cache starts empty.
    #[must_use]
    pub fn new(policy: NetworkPolicy, auditor: Option<NetworkAuditor>) -> Self {
        Self {
            policy,
            cache: NetworkSessionCache::new(),
            auditor,
            trusted_fakeip_cidrs: Vec::new(),
        }
    }

    /// Register IPv4 CIDR ranges to treat as benign fake-IP placeholders.
    /// Invalid CIDR strings are skipped. See [`Self::is_trusted_fakeip_addr`].
    ///
    /// CIDRs overlapping restricted IP space (this-host, private, CGNAT,
    /// loopback, link-local incl. the 169.254.169.254 metadata IP) are
    /// refused with a warning: trusting them would silently disable the
    /// restricted-IP SSRF block that `is_trusted_fakeip_addr` feeds, and
    /// this is user-editable config — the documented safety contract is
    /// enforced here, not assumed of the config author.
    #[must_use]
    pub fn with_trusted_fakeip_cidrs(mut self, cidrs: &[&str]) -> Self {
        for cidr in cidrs {
            let Some(parsed) = parse_ipv4_cidr(cidr) else {
                continue;
            };
            if cidr_overlaps_restricted_range(parsed.0, parsed.1) {
                tracing::warn!(
                    target: "network_policy",
                    cidr,
                    "refusing to trust fake-ip CIDR overlapping restricted IP space"
                );
                continue;
            }
            self.trusted_fakeip_cidrs.push(parsed);
        }
        self
    }

    /// Whether `ip` falls inside a configured fake-IP placeholder range.
    ///
    /// In `fake-ip` proxy/TUN setups the local resolver maps every hostname to
    /// a reserved range (commonly `198.18.0.0/15`), so the DNS-resolution SSRF
    /// check would otherwise reject every request. This narrowly trusts only
    /// those placeholder addresses — real private/loopback/link-local/cloud-
    /// metadata IPs are *not* matched and stay blocked.
    #[must_use]
    pub fn is_trusted_fakeip_addr(&self, ip: &IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => self
                .trusted_fakeip_cidrs
                .iter()
                .any(|(base, prefix)| ipv4_in_cidr(*v4, *base, *prefix)),
            // fake-ip placeholders are IPv4-only in practice.
            IpAddr::V6(_) => false,
        }
    }

    /// Convenience: build a decider with default audit logging at
    /// `~/.codesmith/audit.log`, if `policy.audit` is true.
    #[must_use]
    pub fn with_default_audit(policy: NetworkPolicy) -> Self {
        let audit_enabled = policy.audit_enabled();
        let auditor = if audit_enabled {
            NetworkAuditor::default_path(true)
        } else {
            None
        };
        Self::new(policy, auditor)
    }

    /// Inspect the policy.
    #[must_use]
    pub fn policy(&self) -> &NetworkPolicy {
        &self.policy
    }

    /// Inspect the session cache.
    #[must_use]
    pub fn cache(&self) -> &NetworkSessionCache {
        &self.cache
    }

    /// Decide for `host`, consulting the session cache first.
    ///
    /// Audit logging happens **only** for terminal decisions (Allow / Deny).
    /// `Prompt` is intentionally not logged here — the caller is responsible
    /// for recording the user's eventual answer with `record_prompt_outcome`.
    #[must_use]
    pub fn evaluate(&self, host: &str, tool: &str) -> Decision {
        let normalized = normalize_host(host);
        if normalized.is_empty() {
            return self.policy.default.into();
        }
        if self.cache.is_denied(&normalized) {
            self.audit_record(&normalized, tool, "Deny");
            return Decision::Deny;
        }
        if self.cache.is_approved(&normalized) {
            self.audit_record(&normalized, tool, "Allow");
            return Decision::Allow;
        }
        let decision = self.policy.decide(&normalized);
        match decision {
            Decision::Allow => self.audit_record(&normalized, tool, "Allow"),
            Decision::Deny => self.audit_record(&normalized, tool, "Deny"),
            Decision::Prompt => {}
        }
        decision
    }

    /// Approve `host` for the rest of the session (one-shot). Audit log gets
    /// `Prompt-Approved`.
    pub fn approve_session(&self, host: &str, tool: &str) {
        self.cache.approve(host);
        self.audit_record(host, tool, "Prompt-Approved");
    }

    /// Deny `host` for the rest of the session. Audit log gets `Prompt-Denied`.
    pub fn deny_session(&self, host: &str, tool: &str) {
        self.cache.deny(host);
        self.audit_record(host, tool, "Prompt-Denied");
    }

    /// Persist `host` into the policy's allow list (so it survives the session)
    /// **and** approve it in-session. Returns the updated policy so callers can
    /// write it back to disk.
    pub fn approve_persistent(&mut self, host: &str, tool: &str) -> &NetworkPolicy {
        self.policy.add_allow(host);
        self.cache.approve(host);
        self.audit_record(host, tool, "Prompt-Approved");
        &self.policy
    }

    /// Whether this host is explicitly configured for trusted proxy fake-IP
    /// DNS handling.
    #[must_use]
    pub fn trusts_proxy_fakeip_host(&self, host: &str) -> bool {
        self.policy.trusts_proxy_fakeip_host(host)
    }

    /// Record that a restricted DNS result was allowed because the host is in
    /// the trusted proxy fake-IP list.
    pub fn record_trusted_proxy_fakeip_allow(&self, host: &str, tool: &str) {
        self.audit_record(host, tool, "TrustedProxyFakeIp-Allow");
    }

    fn audit_record(&self, host: &str, tool: &str, label: &str) {
        if let Some(auditor) = self.auditor.as_ref() {
            auditor.record(host, tool, label);
        }
    }
}

/// Extract the host portion of a URL, lowercased. Returns `None` if the URL
/// can't be parsed or has no host.
#[must_use]
pub fn host_from_url(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url.trim()).ok()?;
    parsed.host_str().map(str::to_ascii_lowercase)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn mk(default: Decision, allow: &[&str], deny: &[&str]) -> NetworkPolicy {
        NetworkPolicy {
            default: default.into(),
            allow: allow.iter().map(|s| (*s).to_string()).collect(),
            deny: deny.iter().map(|s| (*s).to_string()).collect(),
            proxy: Vec::new(),
            audit: false,
        }
    }

    #[test]
    fn exact_match_in_allow_returns_allow() {
        let p = mk(Decision::Deny, &["api.deepseek.com"], &[]);
        assert_eq!(p.decide("api.deepseek.com"), Decision::Allow);
    }

    #[test]
    fn unknown_host_returns_default() {
        let p = mk(Decision::Deny, &["api.deepseek.com"], &[]);
        assert_eq!(p.decide("evil.example.com"), Decision::Deny);

        let p2 = mk(Decision::Prompt, &[], &[]);
        assert_eq!(p2.decide("anything.example"), Decision::Prompt);
    }

    #[test]
    fn deny_wins_precedence() {
        // Acceptance criterion: a host in both allow and deny is denied.
        let p = mk(Decision::Prompt, &["api.example.com"], &["api.example.com"]);
        assert_eq!(p.decide("api.example.com"), Decision::Deny);
    }

    #[test]
    fn deny_wins_with_subdomain_rules() {
        // Deny-wins applies even when the deny is a wildcard and the allow is exact.
        let p = mk(Decision::Allow, &["api.example.com"], &[".example.com"]);
        assert_eq!(p.decide("api.example.com"), Decision::Deny);
    }

    #[test]
    fn loopback_host_accepts_only_real_loopback() {
        for host in [
            "localhost",
            "LOCALHOST",
            "localhost.",
            "127.0.0.1",
            "127.1.2.3",
            "::1",
            "[::1]",
            "::ffff:127.0.0.1",
        ] {
            assert!(is_loopback_host(host), "{host:?} should be loopback");
        }
        // Prefix/substring look-alikes are the classic bypass.
        for host in [
            "127.evil.com",
            "localhost.evil.com",
            "127.0.0.1.evil.com",
            "localhostss",
            "::1.evil.com",
            "evil.com",
            "",
        ] {
            assert!(!is_loopback_host(host), "{host:?} must not be loopback");
        }
    }

    #[test]
    fn loopback_authority_handles_ports_userinfo_and_brackets() {
        for authority in [
            "localhost:8080",
            "127.0.0.1:8080",
            "user@127.0.0.1:8080",
            "[::1]:8080",
            "127.0.0.1",
        ] {
            assert!(
                authority_is_loopback(authority),
                "{authority:?} should be loopback"
            );
        }
        for authority in [
            "127.evil.com:8080",
            "user@127.evil.com",
            "localhost.evil.com:80",
        ] {
            assert!(
                !authority_is_loopback(authority),
                "{authority:?} must not be loopback"
            );
        }
    }

    #[test]
    fn subdomain_wildcard_matches_subdomain_only() {
        let p = mk(Decision::Deny, &[".example.com"], &[]);
        assert_eq!(p.decide("api.example.com"), Decision::Allow);
        assert_eq!(p.decide("a.b.example.com"), Decision::Allow);
        // The bare apex is *not* matched by `.example.com` per the rule.
        assert_eq!(p.decide("example.com"), Decision::Deny);
    }

    #[test]
    fn star_dot_subdomain_alias_is_accepted() {
        let p = mk(Decision::Deny, &["*.example.com"], &[]);
        assert_eq!(p.decide("api.example.com"), Decision::Allow);
        assert_eq!(p.decide("example.com"), Decision::Deny);
    }

    #[test]
    fn host_match_is_case_insensitive() {
        let p = mk(Decision::Deny, &["API.DeepSeek.com"], &[]);
        assert_eq!(p.decide("api.deepseek.com"), Decision::Allow);
    }

    #[test]
    fn trailing_dot_is_ignored() {
        let p = mk(Decision::Deny, &["api.deepseek.com"], &[]);
        assert_eq!(p.decide("api.deepseek.com."), Decision::Allow);
    }

    #[test]
    fn empty_host_uses_default() {
        let p = mk(Decision::Deny, &["api.example.com"], &[]);
        assert_eq!(p.decide(""), Decision::Deny);
        assert_eq!(p.decide("   "), Decision::Deny);
    }

    #[test]
    fn add_allow_dedupes_case_insensitively() {
        let mut p = mk(Decision::Deny, &[], &[]);
        p.add_allow("Example.COM");
        p.add_allow("example.com");
        assert_eq!(p.allow.len(), 1);
        assert_eq!(p.allow[0], "example.com");
    }

    #[test]
    fn trusted_proxy_fakeip_hosts_match_exact_and_subdomains() {
        let mut p = mk(Decision::Deny, &[], &[]);
        p.proxy = vec![
            "github.com".to_string(),
            ".githubusercontent.com".to_string(),
        ];

        assert!(p.trusts_proxy_fakeip_host("github.com"));
        assert!(p.trusts_proxy_fakeip_host("raw.githubusercontent.com"));
        assert!(!p.trusts_proxy_fakeip_host("githubusercontent.com"));
        assert!(!p.trusts_proxy_fakeip_host("example.com"));
    }

    #[test]
    fn trusted_proxy_fakeip_hosts_respect_deny_precedence() {
        let mut p = mk(Decision::Allow, &[], &["raw.githubusercontent.com"]);
        p.proxy = vec![".githubusercontent.com".to_string()];

        assert!(!p.trusts_proxy_fakeip_host("raw.githubusercontent.com"));
        assert!(p.trusts_proxy_fakeip_host("avatars.githubusercontent.com"));
    }

    #[test]
    fn trusted_fakeip_cidr_allows_placeholder_but_not_real_private() {
        let decider = NetworkPolicyDecider::new(NetworkPolicy::default(), None)
            .with_trusted_fakeip_cidrs(&["198.18.0.0/15"]);

        // fake-ip placeholder range (clash default / IETF benchmark) is trusted
        assert!(decider.is_trusted_fakeip_addr(&"198.18.0.5".parse::<std::net::IpAddr>().unwrap()));
        assert!(
            decider.is_trusted_fakeip_addr(&"198.19.255.255".parse::<std::net::IpAddr>().unwrap())
        );

        // real private / loopback / link-local / cloud-metadata are NOT trusted
        for ip in ["192.168.1.1", "10.0.0.1", "127.0.0.1", "169.254.169.254"] {
            assert!(
                !decider.is_trusted_fakeip_addr(&ip.parse::<std::net::IpAddr>().unwrap()),
                "{ip} must not be treated as a fake-ip placeholder"
            );
        }

        // no ranges configured → nothing trusted
        let bare = NetworkPolicyDecider::new(NetworkPolicy::default(), None);
        assert!(!bare.is_trusted_fakeip_addr(&"198.18.0.5".parse::<std::net::IpAddr>().unwrap()));
    }

    #[test]
    fn fakeip_cidrs_overlapping_restricted_space_are_refused() {
        // Config entries covering restricted ranges must not disable the
        // restricted-IP SSRF block — the documented contract is enforced
        // in code, not trusted of the config author.
        let decider = NetworkPolicyDecider::new(NetworkPolicy::default(), None)
            .with_trusted_fakeip_cidrs(&[
                "0.0.0.0/0",
                "10.0.0.0/8",
                "192.168.0.0/16",
                "169.254.0.0/16",
                "127.0.0.0/8",
            ]);
        for ip in ["192.168.1.1", "10.0.0.1", "127.0.0.1", "169.254.169.254"] {
            assert!(
                !decider.is_trusted_fakeip_addr(&ip.parse::<std::net::IpAddr>().unwrap()),
                "{ip} must stay blocked despite the overlapping config entry"
            );
        }

        // The legitimate placeholder range still works alongside refusals.
        let mixed = NetworkPolicyDecider::new(NetworkPolicy::default(), None)
            .with_trusted_fakeip_cidrs(&["0.0.0.0/0", "198.18.0.0/15"]);
        assert!(mixed.is_trusted_fakeip_addr(&"198.18.0.5".parse::<std::net::IpAddr>().unwrap()));
    }

    #[test]
    fn host_from_url_extracts_host() {
        assert_eq!(
            host_from_url("https://api.deepseek.com/health"),
            Some("api.deepseek.com".to_string())
        );
        assert_eq!(
            host_from_url("http://Example.COM:8080/x"),
            Some("example.com".to_string())
        );
        assert_eq!(host_from_url("not a url"), None);
    }

    #[test]
    fn auditor_writes_one_line_per_call() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("audit.log");
        let auditor = NetworkAuditor::new(path.clone(), true);
        auditor.record("api.example.com", "fetch_url", "Allow");
        auditor.record("evil.example.com", "fetch_url", "Deny");
        let body = std::fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 2);
        for line in &lines {
            // <ts> network <host> <tool> <decision>
            let parts: Vec<&str> = line.split_whitespace().collect();
            assert!(parts.len() >= 5, "line shape: {line}");
            assert_eq!(parts[1], "network");
        }
        assert!(lines[0].contains("api.example.com"));
        assert!(lines[0].ends_with("Allow"));
        assert!(lines[1].contains("evil.example.com"));
        assert!(lines[1].ends_with("Deny"));
    }

    #[test]
    fn auditor_disabled_writes_nothing() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("audit.log");
        let auditor = NetworkAuditor::new(path.clone(), false);
        auditor.record("api.example.com", "fetch_url", "Allow");
        assert!(!path.exists() || std::fs::read_to_string(&path).unwrap().is_empty());
    }

    #[test]
    fn session_cache_short_circuits_evaluate() {
        let policy = mk(Decision::Prompt, &[], &[]);
        let decider = NetworkPolicyDecider::new(policy, None);
        // First call returns Prompt.
        assert_eq!(
            decider.evaluate("api.example.com", "fetch_url"),
            Decision::Prompt
        );
        decider.approve_session("api.example.com", "fetch_url");
        // After approve_session, the same host returns Allow without prompting.
        assert_eq!(
            decider.evaluate("api.example.com", "fetch_url"),
            Decision::Allow
        );
    }

    #[test]
    fn approve_persistent_writes_back_to_policy() {
        let policy = mk(Decision::Prompt, &[], &[]);
        let mut decider = NetworkPolicyDecider::new(policy, None);
        decider.approve_persistent("api.example.com", "fetch_url");
        assert!(
            decider
                .policy()
                .allow
                .iter()
                .any(|h| h == "api.example.com")
        );
        // And the session cache also got updated, so fresh evaluate returns Allow.
        assert_eq!(
            decider.evaluate("api.example.com", "fetch_url"),
            Decision::Allow
        );
    }

    #[test]
    fn deny_session_blocks_subsequent_evaluate() {
        let policy = mk(Decision::Allow, &[], &[]);
        let decider = NetworkPolicyDecider::new(policy, None);
        decider.deny_session("evil.example.com", "fetch_url");
        assert_eq!(
            decider.evaluate("evil.example.com", "fetch_url"),
            Decision::Deny
        );
    }

    #[test]
    fn audit_records_terminal_decisions_through_decider() {
        let dir = tempdir().expect("tempdir");
        let auditor = NetworkAuditor::new(dir.path().join("audit.log"), true);
        let policy = mk(Decision::Deny, &["api.deepseek.com"], &[]);
        let decider = NetworkPolicyDecider::new(policy, Some(auditor));

        let allow = decider.evaluate("api.deepseek.com", "fetch_url");
        let deny = decider.evaluate("evil.example.com", "fetch_url");
        assert_eq!(allow, Decision::Allow);
        assert_eq!(deny, Decision::Deny);

        let body = std::fs::read_to_string(dir.path().join("audit.log")).expect("read");
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ends_with("Allow"));
        assert!(lines[1].ends_with("Deny"));
    }

    #[test]
    fn decision_parse_unknown_falls_back_to_prompt() {
        assert_eq!(Decision::parse("allow"), Decision::Allow);
        assert_eq!(Decision::parse("Deny"), Decision::Deny);
        assert_eq!(Decision::parse("BLOCK"), Decision::Deny);
        assert_eq!(Decision::parse("prompt"), Decision::Prompt);
        assert_eq!(Decision::parse("garbage"), Decision::Prompt);
    }

    #[test]
    fn network_denied_carries_host() {
        let err = NetworkDenied("api.example.com".to_string());
        assert_eq!(err.host(), "api.example.com");
        assert!(format!("{err}").contains("api.example.com"));
    }

    // === P1-5: per-input approval mapping ================================

    use codesmith_tools::ApprovalRequirement;

    fn decider_for(default: Decision, allow: &[&str], deny: &[&str]) -> NetworkPolicyDecider {
        NetworkPolicyDecider::new(mk(default, allow, deny), None)
    }

    #[test]
    fn approval_requirement_prompt_maps_to_required() {
        let d = decider_for(Decision::Prompt, &[], &[]);
        assert_eq!(
            network_approval_requirement(Some(&d), "news.example.com", "fetch_url"),
            ApprovalRequirement::Required
        );
    }

    #[test]
    fn approval_requirement_allow_maps_to_auto() {
        let d = decider_for(Decision::Prompt, &["api.example.com"], &[]);
        assert_eq!(
            network_approval_requirement(Some(&d), "api.example.com", "fetch_url"),
            ApprovalRequirement::Auto
        );
    }

    #[test]
    fn approval_requirement_deny_maps_to_auto() {
        // Deny never raises the approval gate — the execute-time check inside
        // the tool hard-fails; asking the user to approve a forbidden call
        // would be absurd.
        let d = decider_for(Decision::Prompt, &[], &["evil.example.com"]);
        assert_eq!(
            network_approval_requirement(Some(&d), "evil.example.com", "fetch_url"),
            ApprovalRequirement::Auto
        );
    }

    #[test]
    fn approval_requirement_no_decider_maps_to_auto() {
        // Embeds that don't attach a decider keep the pre-P1-5 behavior.
        assert_eq!(
            network_approval_requirement(None, "any.example.com", "fetch_url"),
            ApprovalRequirement::Auto
        );
    }

    #[test]
    fn approval_requirement_prompt_after_session_approval_maps_to_auto() {
        // The approve-for-session flow is the approval gate's fingerprint
        // dedup, but the decider's session cache covers embeds too: once a
        // host is session-approved, evaluate returns Allow.
        let d = decider_for(Decision::Prompt, &[], &[]);
        d.approve_session("api.example.com", "test");
        assert_eq!(
            network_approval_requirement(Some(&d), "api.example.com", "fetch_url"),
            ApprovalRequirement::Auto
        );
    }
}
