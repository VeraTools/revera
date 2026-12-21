//! Secret containment for every egress surface (model/provider requests,
//! GitHub comments, reports, state, logs): exact configured secret values
//! plus conservative detection of recognizable credential material.

use aho_corasick::{AhoCorasick, MatchKind};
use regex::Regex;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

pub const REDACTED: &str = "[REDACTED]";

/// Shorter values are too likely to collide with ordinary text.
const MIN_SECRET_LEN: usize = 8;

/// How long an expired credential stays masked, so output written after its
/// expiry (late logs, child process errors) still cannot show it.
const EXPIRED_GRACE: Duration = Duration::from_secs(3600);

/// Every registered value, plus a matcher compiled from them. Credentials
/// minted per request expire, so a long-running server holds only the
/// values that are still live (or recently expired) instead of every token
/// it ever minted.
#[derive(Default)]
struct Registry {
    permanent: HashSet<String>,
    expiring: HashMap<String, Instant>,
    scoped: HashMap<String, usize>,
    /// Dropped on every change and rebuilt on the next [`text`] call.
    matcher: Option<Arc<Matcher>>,
}

impl Registry {
    fn register(&mut self, value: &str) {
        let removed = self.expiring.remove(value).is_some();
        if self.permanent.insert(value.into()) || removed {
            self.matcher = None;
        }
    }

    fn register_until(&mut self, value: &str, until: Instant, now: Instant) {
        self.prune(now);
        if self.permanent.contains(value) {
            return;
        }
        let mut inserted = false;
        let entry = self.expiring.entry(value.into()).or_insert_with(|| {
            inserted = true;
            until
        });
        // Extending a live value keeps the compiled matcher: its secret set is
        // unchanged, and its validity uses the earlier expiry, so it is only
        // rebuilt sooner than needed.
        if *entry < until {
            *entry = until;
        }
        if inserted {
            self.matcher = None;
        }
    }

    fn add_scoped(&mut self, value: &str) {
        let count = self.scoped.entry(value.into()).or_default();
        *count += 1;
        if *count == 1 {
            self.matcher = None;
        }
    }

    fn remove_scoped(&mut self, value: &str) {
        if let Some(count) = self.scoped.get_mut(value) {
            *count -= 1;
            if *count == 0 {
                self.scoped.remove(value);
                self.matcher = None;
            }
        }
    }

    fn prune(&mut self, now: Instant) {
        let before = self.expiring.len();
        self.expiring.retain(|_, until| *until > now);
        if self.expiring.len() != before {
            self.matcher = None;
        }
    }

    fn matcher(&mut self, now: Instant) -> Arc<Matcher> {
        self.prune(now);
        if let Some(matcher) = self.matcher.as_ref().filter(|m| m.current(now)) {
            return matcher.clone();
        }
        let secrets = self
            .permanent
            .iter()
            .chain(self.expiring.keys())
            .chain(self.scoped.keys())
            .filter(|s| !s.is_empty())
            .cloned()
            .collect();
        let matcher = Arc::new(Matcher::new(secrets, self.expiring.values().min().copied()));
        self.matcher = Some(matcher.clone());
        matcher
    }
}

struct Matcher {
    automaton: Option<AhoCorasick>,
    /// Used only if the automaton cannot be built.
    secrets: Vec<String>,
    /// The earliest expiry among the compiled values.
    valid_until: Option<Instant>,
}

impl Matcher {
    fn new(mut secrets: Vec<String>, valid_until: Option<Instant>) -> Self {
        // longest first so a secret containing another is masked whole
        secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        secrets.dedup();
        let automaton = (!secrets.is_empty())
            .then(|| {
                AhoCorasick::builder()
                    .match_kind(MatchKind::Standard)
                    .build(&secrets)
                    .ok()
            })
            .flatten();
        Self {
            automaton,
            secrets,
            valid_until,
        }
    }

    fn current(&self, now: Instant) -> bool {
        self.valid_until.is_none_or(|until| now < until)
    }

    /// Masks every byte covered by any occurrence of any secret; overlapping
    /// occurrences become a single marker, so no part of either is visible.
    /// Overlapping spans are merged incrementally so retained state stays
    /// bounded by disjoint masked regions rather than raw overlap count.
    fn mask<'a>(&self, s: &'a str) -> Cow<'a, str> {
        let mut spans: Vec<(usize, usize)> = Vec::new();
        match &self.automaton {
            Some(automaton) => {
                // `find_overlapping_iter` yields matches in non-decreasing `end`
                // order, so any previously retained span with `pe > start`
                // overlaps `(start, end)` and can be merged on the stack.
                for m in automaton.find_overlapping_iter(s) {
                    let mut start = m.start();
                    let end = m.end();
                    while let Some(&(ps, pe)) = spans.last() {
                        if pe > start {
                            start = start.min(ps);
                            spans.pop();
                        } else {
                            break;
                        }
                    }
                    spans.push((start, end));
                }
            }
            None => {
                for secret in &self.secrets {
                    let mut from = 0;
                    while let Some(found) =
                        s.get(from..).and_then(|rest| rest.find(secret.as_str()))
                    {
                        let start = from + found;
                        spans.push((start, start + secret.len()));
                        // Next char boundary, so overlapping occurrences are found too.
                        from = start + s[start..].chars().next().map_or(1, char::len_utf8);
                    }
                    if spans.len() > 1 {
                        merge_spans(&mut spans);
                    }
                }
            }
        }
        if spans.is_empty() {
            return Cow::Borrowed(s);
        }
        let mut out = String::with_capacity(s.len());
        let mut copied = 0;
        for (start, end) in spans {
            out.push_str(&s[copied..start]);
            out.push_str(REDACTED);
            copied = end;
        }
        out.push_str(&s[copied..]);
        Cow::Owned(out)
    }
}

fn merge_spans(spans: &mut Vec<(usize, usize)>) {
    spans.sort_unstable_by_key(|&(start, _)| start);
    let mut write = 0;
    for read in 0..spans.len() {
        let (start, end) = spans[read];
        if write > 0 && spans[write - 1].1 > start {
            spans[write - 1].1 = spans[write - 1].1.max(end);
        } else {
            spans[write] = (start, end);
            write += 1;
        }
    }
    spans.truncate(write);
}

fn registry() -> &'static RwLock<Registry> {
    static R: OnceLock<RwLock<Registry>> = OnceLock::new();
    R.get_or_init(|| RwLock::new(Registry::default()))
}

fn read_registry() -> std::sync::RwLockReadGuard<'static, Registry> {
    registry().read().unwrap_or_else(PoisonError::into_inner)
}

fn write_registry() -> std::sync::RwLockWriteGuard<'static, Registry> {
    registry().write().unwrap_or_else(PoisonError::into_inner)
}

fn matcher() -> Arc<Matcher> {
    let now = Instant::now();
    if let Some(matcher) = registry()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .matcher
        .as_ref()
        .filter(|m| m.current(now))
    {
        return matcher.clone();
    }
    write_registry().matcher(now)
}

/// Keep a short-lived credential redacted without retaining it after its use.
pub struct ScopedSecret(Option<String>);
impl ScopedSecret {
    pub fn new(value: &str) -> Self {
        let v = value.trim();
        if v.len() < MIN_SECRET_LEN {
            return Self(None);
        }
        write_registry().add_scoped(v);
        Self(Some(v.into()))
    }
}
impl Drop for ScopedSecret {
    fn drop(&mut self) {
        if let Some(v) = &self.0 {
            write_registry().remove_scoped(v);
        }
    }
}

fn pattern_set() -> &'static (regex::RegexSet, Vec<Regex>) {
    static P: OnceLock<(regex::RegexSet, Vec<Regex>)> = OnceLock::new();
    P.get_or_init(|| {
        let raw = [
            // PEM private keys (whole block)
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)",
            // GitHub tokens
            r"\b(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{40,})\b",
            // OpenAI / Anthropic / OpenRouter style keys
            r"\bsk-(?:ant-|or-v1-|proj-)?[A-Za-z0-9_\-]{20,}\b",
            // AWS access key id
            r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
            // Google API key (may end in `-`, so do not require trailing `\b`)
            r"\bAIza[0-9A-Za-z_\-]{35}",
            // Slack tokens
            r"\bxox[abposr]-[A-Za-z0-9-]{10,}\b",
            // HTTP bearer credentials
            r"(?i)\bbearer\s+[A-Za-z0-9._~+/\-]{20,}=*",
        ];
        let set = regex::RegexSet::new(raw).expect("valid redaction pattern set");
        let list = raw
            .iter()
            .map(|p| Regex::new(p).expect("valid redaction pattern"))
            .collect();
        (set, list)
    })
}

/// Register a resolved secret value; every later [`text`] call masks it.
pub fn register(value: &str) {
    let v = value.trim();
    if v.len() < MIN_SECRET_LEN {
        return;
    }
    if read_registry().permanent.contains(v) {
        return;
    }
    write_registry().register(v);
}

/// Register a credential that stops working after `valid_for`, such as a
/// GitHub App JWT or installation token. It stays masked for that long plus
/// a grace period, then is forgotten so a long-running server does not keep
/// (and scan for) every credential it ever minted.
pub fn register_expiring(value: &str, valid_for: Duration) {
    let v = value.trim();
    if v.len() < MIN_SECRET_LEN {
        return;
    }
    let now = Instant::now();
    let until = now + valid_for + EXPIRED_GRACE;
    {
        let reg = read_registry();
        if reg.permanent.contains(v)
            || reg
                .expiring
                .get(v)
                .is_some_and(|existing| *existing >= until)
        {
            return;
        }
    }
    write_registry().register_until(v, until, now);
}

/// Read an environment variable holding a credential and register it.
pub fn secret_env(name: &str) -> Option<String> {
    let v = std::env::var(name).ok()?;
    let trimmed = v.trim();
    if trimmed.is_empty() {
        return None;
    }
    register(trimmed);
    Some(trimmed.to_string())
}

/// Length in bytes of the longest currently registered secret.
pub fn max_secret_len() -> usize {
    matcher().secrets.first().map_or(0, String::len)
}

/// Mask registered secrets and recognizable credential material across `s`,
/// returning only the redacted rendering of `s[..prefix_len]`. Matches that
/// straddle `prefix_len` are masked as `[REDACTED]` without leaking any bytes
/// from `s[prefix_len..]`.
pub fn text_prefix(s: &str, prefix_len: usize) -> String {
    let prefix_len = prefix_len.min(s.len());
    if prefix_len == 0 {
        return String::new();
    }
    debug_assert!(s.is_char_boundary(prefix_len));
    let m = matcher();
    let mut reach: Vec<usize> = Vec::new();
    let mut cover = |start: usize, end: usize| {
        if start >= prefix_len {
            return;
        }
        if reach.is_empty() {
            reach.resize(prefix_len, 0);
        }
        reach[start] = reach[start].max(end.min(prefix_len));
    };
    match &m.automaton {
        Some(automaton) => {
            for hit in automaton.find_overlapping_iter(s) {
                cover(hit.start(), hit.end());
            }
        }
        None => {
            for secret in &m.secrets {
                let mut from = 0;
                while let Some(found) = s.get(from..).and_then(|rest| rest.find(secret.as_str())) {
                    let start = from + found;
                    if start >= prefix_len {
                        break;
                    }
                    cover(start, start + secret.len());
                    from = start + s[start..].chars().next().map_or(1, char::len_utf8);
                }
            }
        }
    }
    for p in patterns() {
        for hit in p.find_iter(s) {
            cover(hit.start(), hit.end());
        }
    }
    if reach.is_empty() {
        return s[..prefix_len].to_owned();
    }
    let mut out = String::with_capacity(prefix_len);
    let mut copied = 0;
    let mut start = 0;
    while start < prefix_len {
        if reach[start] == 0 {
            start += 1;
            continue;
        }
        let mut end = reach[start];
        let mut i = start + 1;
        while i < end {
            end = end.max(reach[i]);
            i += 1;
        }
        out.push_str(&s[copied..start]);
        out.push_str(REDACTED);
        copied = end;
        start = end;
    }
    out.push_str(&s[copied..prefix_len]);
    out
}

/// Mask registered secrets and recognizable credential material.
pub fn text(s: &str) -> Cow<'_, str> {
    let mut out = matcher().mask(s);
    let (set, list) = pattern_set();
    let matched = set.matches(&out);
    if matched.matched_any() {
        for idx in matched {
            out = Cow::Owned(list[idx].replace_all(&out, REDACTED).into_owned());
        }
    }
    out
}

/// Error text from providers and Vera may echo endpoint URLs whose query
/// values or userinfo are credentials, in any path or encoding: drop every URL
/// userinfo and query, and mask the rest. Only for diagnostics, never for model
/// input or output.
pub fn diagnostic(s: &str) -> String {
    static USERINFO_RE: OnceLock<Regex> = OnceLock::new();
    static QUERY_RE: OnceLock<Regex> = OnceLock::new();
    let userinfo_re = USERINFO_RE
        .get_or_init(|| Regex::new(r#"(https?://)[^\s/@?#"'<>]+@([^\s?#"'<>]+)"#).unwrap());
    let query_re = QUERY_RE.get_or_init(|| Regex::new(r#"(https?://[^\s?#"'<>]+)\?"#).unwrap());
    let stripped_userinfo = userinfo_re.replace_all(s, "$1[credentials-removed]@$2");
    let stripped_query = strip_url_queries(&stripped_userinfo, query_re);
    text(&stripped_query).into_owned()
}

/// Replace every URL query with `?[query removed]`, respecting an enclosing
/// quote (`'` or `"`) immediately before the URL while still stripping quotes
/// embedded inside an unquoted or differently-quoted URL query.
fn strip_url_queries(s: &str, query_re: &Regex) -> String {
    let mut out = String::with_capacity(s.len());
    let mut cursor = 0;
    while let Some(m) = query_re.find_at(s, cursor) {
        out.push_str(&s[cursor..m.end()]);
        out.push_str("[query removed]");
        let opener = s.as_bytes()[..m.start()]
            .last()
            .copied()
            .filter(|&b| b == b'\'' || b == b'"');
        let tail = &s[m.end()..];
        let end_rel = tail
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(c, '#' | '<' | '>')
                    || opener.is_some_and(|q| c == q as char)
            })
            .unwrap_or(tail.len());
        cursor = m.end() + end_rel;
    }
    out.push_str(&s[cursor..]);
    out
}

/// Redact every string inside a JSON value in place.
pub fn json(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::String(s) => {
            if let Cow::Owned(r) = text(s) {
                *s = r;
            }
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(json),
        serde_json::Value::Object(o) => o.values_mut().for_each(json),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn diagnostic_strips_queries_even_with_parentheses() {
        let out = super::diagnostic("error (url: https://h/v1?key=a(b)c&x=1) end");
        assert!(!out.contains("a(b)c"), "{out}");
        assert!(!out.contains("x=1"), "{out}");
        assert!(out.contains("https://h/v1?[query removed]"), "{out}");

        let quoted_value = super::diagnostic("failed https://api.example/v1?token='secret' end");
        assert!(!quoted_value.contains("secret"), "{quoted_value}");
        assert_eq!(
            quoted_value,
            "failed https://api.example/v1?[query removed] end"
        );

        let wrapped =
            super::diagnostic(r#"{"url":"https://api.example/v1?token='secret'","ok":1}"#);
        assert!(!wrapped.contains("secret"), "{wrapped}");
        assert_eq!(
            wrapped,
            r#"{"url":"https://api.example/v1?[query removed]","ok":1}"#
        );
    }

    #[test]
    fn diagnostic_strips_url_userinfo_and_google_key_ending_in_hyphen() {
        let out = super::diagnostic("failed https://alice:topsecret@api.example.com/v1?k=1");
        assert!(!out.contains("topsecret"), "{out}");
        assert!(!out.contains("alice"), "{out}");
        assert!(out.contains("https://[credentials-removed]@api.example.com/v1?[query removed]"));

        let gkey = "AIzaSyA1234567890123456789012345678901-";
        assert_eq!(gkey.len(), 39);
        assert_eq!(super::text(&format!("key={gkey} ok")), "key=[REDACTED] ok");
    }

    fn masked(registry: &mut super::Registry, s: &str) -> String {
        registry
            .matcher(std::time::Instant::now())
            .mask(s)
            .into_owned()
    }

    #[test]
    fn overlapping_and_nested_secrets_are_masked_whole() {
        let mut registry = super::Registry::default();
        registry.register("xxabcdefgh");
        registry.register("abcdefghijklmn");
        registry.register("cdefgh12");
        assert_eq!(masked(&mut registry, "<xxabcdefghijklmn>"), "<[REDACTED]>");
        assert_eq!(
            masked(&mut registry, "abcdefghijklmn abcdefghijklmn"),
            "[REDACTED] [REDACTED]"
        );
        assert_eq!(
            masked(&mut registry, "xxabcdefghxxabcdefgh"),
            "[REDACTED][REDACTED]"
        );
        assert_eq!(masked(&mut registry, "é cdefgh12 ü"), "é [REDACTED] ü");
        assert_eq!(masked(&mut registry, "nothing here"), "nothing here");
    }

    #[test]
    fn fallback_without_an_automaton_masks_the_same_spans() {
        let secrets = ["xxabcdefgh", "abcdefghijklmn", "cdefgh12", "aaaaaaaa"];
        let compiled = super::Matcher::new(secrets.map(String::from).to_vec(), None);
        let fallback = super::Matcher {
            automaton: None,
            ..super::Matcher::new(secrets.map(String::from).to_vec(), None)
        };
        for text in [
            "<xxabcdefghijklmn>",
            "abcdefghijklmn abcdefghijklmn",
            "xxabcdefghxxabcdefgh",
            "é cdefgh12 ü",
            "aaaaaaaaa",
            "nothing here",
        ] {
            assert_eq!(fallback.mask(text), compiled.mask(text), "{text}");
        }
        assert_eq!(fallback.mask("<xxabcdefghijklmn>"), "<[REDACTED]>");
        let repetitive = "a".repeat(100_000);
        assert_eq!(compiled.mask(&repetitive), "[REDACTED]");
        assert_eq!(fallback.mask(&repetitive), "[REDACTED]");
    }

    #[test]
    fn expiring_secrets_are_forgotten_after_expiry_and_matcher_rebuilds() {
        use std::time::{Duration, Instant};
        let mut registry = super::Registry::default();
        let now = Instant::now();
        registry.register("permanent-secret");
        registry.register_until("short-lived-token", now + Duration::from_secs(60), now);
        let text = "permanent-secret short-lived-token";
        assert_eq!(registry.matcher(now).mask(text), "[REDACTED] [REDACTED]");
        let later = now + Duration::from_secs(61);
        assert_eq!(
            registry.matcher(later).mask(text),
            "[REDACTED] short-lived-token"
        );
        assert!(registry.expiring.is_empty());
        // Re-registering a value permanently promotes it and is never pruned.
        registry.register_until("permanent-secret", later, later);
        assert!(registry.expiring.is_empty());
    }

    #[test]
    fn extending_a_live_expiry_keeps_the_matcher_and_the_later_expiry() {
        use std::time::{Duration, Instant};
        let mut registry = super::Registry::default();
        let now = Instant::now();
        registry.register_until("extended-token", now + Duration::from_secs(60), now);
        registry.matcher(now);
        registry.register_until("extended-token", now + Duration::from_secs(120), now);
        assert!(
            registry.matcher.is_some(),
            "extension must not force a rebuild"
        );
        // The stale matcher expires at the first deadline, then a rebuild keeps the value.
        let later = now + Duration::from_secs(90);
        assert_eq!(registry.matcher(later).mask("extended-token"), "[REDACTED]");
        let expired = now + Duration::from_secs(121);
        assert_eq!(
            registry.matcher(expired).mask("extended-token"),
            "extended-token"
        );
    }

    #[test]
    fn registering_many_expiring_tokens_stays_bounded() {
        use std::time::{Duration, Instant};
        let mut registry = super::Registry::default();
        let start = Instant::now();
        for i in 0..10_000u64 {
            let now = start + Duration::from_secs(i);
            registry.register_until(
                &format!("token-{i:08}"),
                now + Duration::from_secs(100),
                now,
            );
        }
        assert!(
            registry.expiring.len() <= 101,
            "{}",
            registry.expiring.len()
        );
    }

    #[test]
    fn scoped_secrets_are_masked_only_while_held() {
        let mut registry = super::Registry::default();
        registry.add_scoped("oauth-user-token");
        registry.add_scoped("oauth-user-token");
        assert_eq!(masked(&mut registry, "oauth-user-token"), "[REDACTED]");
        registry.remove_scoped("oauth-user-token");
        assert_eq!(masked(&mut registry, "oauth-user-token"), "[REDACTED]");
        registry.remove_scoped("oauth-user-token");
        assert_eq!(
            masked(&mut registry, "oauth-user-token"),
            "oauth-user-token"
        );
    }

    #[test]
    fn global_text_masks_registered_and_expiring_values() {
        super::register("redact-module-permanent-test-secret");
        super::register_expiring(
            "redact-module-expiring-test-secret",
            std::time::Duration::from_secs(60),
        );
        let out = super::text(
            "a redact-module-permanent-test-secret b redact-module-expiring-test-secret c",
        );
        assert_eq!(out, "a [REDACTED] b [REDACTED] c");
    }
}
