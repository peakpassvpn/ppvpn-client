//! Profile-driven domain block notices (`routing.block_notices`, #1090).
//!
//! When the applied profile rejects a connection (`Routed` with
//! `action == "reject"`) or rejects a client DNS query via a TUN-mirrored rule
//! (`DnsExchange` with `source == "rule"`, `rcode == 5` / `REFUSED`, and
//! `!for_instance`), this tracker matches the target hostname against
//! `routing.block_notices` (exact domain or subdomain suffix, longest suffix
//! first) and emits at most one [`BlockNoticeEvent`] per matched rule `domain`
//! per [`BLOCK_NOTICE_COOLDOWN`] (10 minutes).
//!
//! Zero domains are hardcoded in the client: all rules, localized titles,
//! explanations, and optional `https://` help URLs come exclusively from
//! `proxy-profile`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::IpAddr;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::profile::{normalize_domain, BlockNotice};
use crate::runtime::{DnsExchange, Routed};

/// Per-rule-`domain` cooldown suppressing repeated user notices caused by
/// parallel browser DNS queries, subresources, or retries.
pub const BLOCK_NOTICE_COOLDOWN: Duration = Duration::from_secs(10 * 60);

/// Maximum undrained notices buffered in memory for `/v1/drain-block-notices`.
const MAX_PENDING_BLOCK_NOTICES: usize = 16;

/// DNS response code for rule-rejected queries (`RCODE = 5`, `REFUSED`).
const DNS_RCODE_REFUSED: u16 = 5;

/// One user-facing domain block notice emitted when a rejected request matches
/// an entry in `routing.block_notices`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockNoticeEvent {
    pub at: DateTime<Utc>,
    /// Canonical rule `domain` from `routing.block_notices` (the cooldown key).
    pub domain: String,
    /// Localized titles keyed by BCP 47 tag (`zh-CN`, `en`, `zh-Hant`).
    #[serde(default)]
    pub title: BTreeMap<String, String>,
    /// Localized explanations keyed by BCP 47 tag (`zh-CN`, `en`, `zh-Hant`).
    #[serde(default)]
    pub message: BTreeMap<String, String>,
    /// Optional validated `https://` help link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help_url: Option<String>,
}

/// Validates and trims an optional `help_url`, keeping only well-formed
/// `https://` URLs free of control characters, whitespace, userinfo, or `#`
/// fragments.
pub fn sanitize_help_url(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty()
        || trimmed.contains('#')
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return None;
    }
    let rest = trimmed.strip_prefix("https://")?;
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = match authority.rsplit_once(':') {
        Some((h, port)) if !h.contains(':') && !port.is_empty() => {
            let parsed_port: u16 = port.parse().ok()?;
            if parsed_port == 0 {
                return None;
            }
            h
        }
        _ => authority,
    };
    let clean_host = host.trim_start_matches('[').trim_end_matches(']');
    if clean_host.is_empty()
        || clean_host.starts_with('.')
        || clean_host.ends_with('.')
        || clean_host.contains("..")
    {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Selects the localized string from `map` for `locale` (`zh-CN`, `zh-Hant`,
/// `en`, or regional variants such as `zh-TW` / `zh-HK` / `zh-Hans`), falling
/// back to `"en"` and then any non-empty value in `map`.
pub fn resolve_localized_text(map: &BTreeMap<String, String>, locale: &str) -> Option<String> {
    let normalized = locale.trim().replace('_', "-").to_ascii_lowercase();
    let candidates: &[&str] = if normalized.starts_with("zh") {
        let is_hant = normalized.contains("hant")
            || normalized.ends_with("-tw")
            || normalized.ends_with("-hk")
            || normalized.ends_with("-mo");
        if is_hant {
            &["zh-Hant", "zh-TW", "zh-HK", "zh-CN", "zh", "en"]
        } else {
            &["zh-CN", "zh-Hans", "zh", "zh-Hant", "en"]
        }
    } else {
        &["en", "zh-CN", "zh-Hant"]
    };

    if !normalized.is_empty() {
        for (key, value) in map {
            let trimmed = value.trim();
            if !trimmed.is_empty() && key.replace('_', "-").eq_ignore_ascii_case(&normalized) {
                return Some(trimmed.to_owned());
            }
        }
    }
    for candidate in candidates {
        for (key, value) in map {
            let trimmed = value.trim();
            if !trimmed.is_empty() && key.replace('_', "-").eq_ignore_ascii_case(candidate) {
                return Some(trimmed.to_owned());
            }
        }
    }
    map.values()
        .map(|v| v.trim())
        .find(|v| !v.is_empty())
        .map(str::to_owned)
}

#[derive(Debug, Clone)]
struct CompiledBlockNotice {
    domain: String,
    title: BTreeMap<String, String>,
    message: BTreeMap<String, String>,
    help_url: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct BlockNoticeTracker {
    rules: Vec<CompiledBlockNotice>,
    cooldowns: HashMap<String, Instant>,
    pending: VecDeque<BlockNoticeEvent>,
}

impl BlockNoticeTracker {
    /// Replaces the active `block_notices` rules from the newly applied
    /// profile while preserving unexpired cooldowns for domains that remain
    /// configured. Returns `true` when at least one valid notice rule is active.
    pub(crate) fn configure(&mut self, notices: &[BlockNotice]) -> bool {
        let mut by_domain: BTreeMap<String, CompiledBlockNotice> = BTreeMap::new();
        for item in notices {
            let Some(domain) = normalize_domain(&item.domain) else {
                continue;
            };
            let title = clean_locale_map(&item.title);
            let message = clean_locale_map(&item.message);
            if title.is_empty() && message.is_empty() {
                continue;
            };
            let help_url = sanitize_help_url(item.help_url.as_deref());
            by_domain.insert(
                domain.clone(),
                CompiledBlockNotice {
                    domain,
                    title,
                    message,
                    help_url,
                },
            );
        }
        let mut rules: Vec<CompiledBlockNotice> = by_domain.into_values().collect();
        // Most specific (longest) domain suffix matches first; ties sort
        // deterministically by domain name.
        rules.sort_by(|a, b| {
            b.domain
                .len()
                .cmp(&a.domain.len())
                .then_with(|| a.domain.cmp(&b.domain))
        });
        self.cooldowns
            .retain(|domain, _| rules.iter().any(|r| &r.domain == domain));
        self.rules = rules;
        !self.rules.is_empty()
    }

    pub(crate) fn on_routed(
        &mut self,
        routed: &Routed,
        now_inst: Instant,
        now_utc: DateTime<Utc>,
    ) -> Option<BlockNoticeEvent> {
        if self.rules.is_empty() || routed.action != "reject" {
            return None;
        }
        let candidates = [
            routed.domain.as_deref(),
            routed.request_destination.as_deref(),
            Some(routed.destination.as_str()),
        ];
        for raw in candidates.into_iter().flatten() {
            if let Some(host) = extract_candidate_domain(raw) {
                if let Some(event) = self.match_and_record(&host, now_inst, now_utc) {
                    return Some(event);
                }
            }
        }
        None
    }

    pub(crate) fn on_dns_exchange(
        &mut self,
        exchange: &DnsExchange,
        now_inst: Instant,
        now_utc: DateTime<Utc>,
    ) -> Option<BlockNoticeEvent> {
        if self.rules.is_empty()
            || exchange.for_instance
            || exchange.source != "rule"
            || (exchange.rcode != Some(DNS_RCODE_REFUSED)
                && !exchange
                    .rcode_name
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case("REFUSED")))
        {
            return None;
        }
        let host = extract_candidate_domain(&exchange.name)?;
        self.match_and_record(&host, now_inst, now_utc)
    }

    pub(crate) fn drain(&mut self) -> Vec<BlockNoticeEvent> {
        self.pending.drain(..).collect()
    }

    fn match_and_record(
        &mut self,
        normalized_host: &str,
        now_inst: Instant,
        now_utc: DateTime<Utc>,
    ) -> Option<BlockNoticeEvent> {
        let matched = self
            .rules
            .iter()
            .find(|rule| domain_matches(normalized_host, &rule.domain))?;
        if let Some(&last_at) = self.cooldowns.get(&matched.domain) {
            if now_inst.saturating_duration_since(last_at) < BLOCK_NOTICE_COOLDOWN {
                return None;
            }
        }
        self.cooldowns.insert(matched.domain.clone(), now_inst);
        let event = BlockNoticeEvent {
            at: now_utc,
            domain: matched.domain.clone(),
            title: matched.title.clone(),
            message: matched.message.clone(),
            help_url: matched.help_url.clone(),
        };
        if self.pending.len() >= MAX_PENDING_BLOCK_NOTICES {
            self.pending.pop_front();
        }
        self.pending.push_back(event.clone());
        Some(event)
    }
}

fn clean_locale_map(raw: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    raw.iter()
        .filter_map(|(k, v)| {
            let key = k.trim();
            let val = v.trim();
            (!key.is_empty() && !val.is_empty()).then(|| (key.to_owned(), val.to_owned()))
        })
        .collect()
}

fn extract_candidate_domain(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('[') {
        return None;
    }
    let host = match trimmed.rsplit_once(':') {
        Some((h, port)) if !h.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => trimmed,
    };
    let host = host.trim().trim_end_matches('.');
    if host.is_empty() || host.parse::<IpAddr>().is_ok() {
        return None;
    }
    normalize_domain(host)
}

fn domain_matches(host: &str, rule_domain: &str) -> bool {
    if host == rule_domain {
        return true;
    }
    host.len() > rule_domain.len()
        && host.ends_with(rule_domain)
        && host.as_bytes()[host.len() - rule_domain.len() - 1] == b'.'
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn sample_notice(domain: &str, help_url: Option<&str>) -> BlockNotice {
        let mut notice = BlockNotice::default();
        notice.domain = domain.into();
        notice.title = BTreeMap::from([
            ("zh-CN".into(), "已拦截风险检测域名".into()),
            ("zh-Hant".into(), "已攔截風險檢測網域".into()),
            ("en".into(), "Domain blocked by policy".into()),
        ]);
        notice.message = BTreeMap::from([
            ("zh-CN".into(), "该站点结果不准确，已按策略拦截。".into()),
            ("zh-Hant".into(), "該站點結果不準確，已按策略攔截。".into()),
            (
                "en".into(),
                "This site is blocked by the active profile.".into(),
            ),
        ]);
        notice.help_url = help_url.map(str::to_owned);
        notice
    }

    fn rejected_route(domain: Option<&str>, dest: &str) -> Routed {
        Routed {
            id: Some(1),
            network: "tcp".into(),
            inbound: "local-proxy".into(),
            source: "127.0.0.1:51000".into(),
            destination: dest.into(),
            domain: domain.map(str::to_owned),
            domain_source: domain.map(|_| "request".into()),
            protocol: None,
            rule: Some(0),
            action: "reject".into(),
            chain: Vec::new(),
            request_destination: Some(dest.into()),
            target: None,
            error: None,
            connect_ms: None,
        }
    }

    fn refused_dns(name: &str, for_instance: bool) -> DnsExchange {
        DnsExchange {
            name: name.into(),
            qtype: "A".into(),
            qtype_code: 1,
            server: None,
            source: "rule".into(),
            attempt: None,
            rcode: Some(5),
            rcode_name: Some("REFUSED".into()),
            error: None,
            answers: Vec::new(),
            answers_total: 0,
            ttl: None,
            duration_ms: Some(0),
            for_instance,
        }
    }

    #[test]
    fn matches_exact_and_subdomain_across_dns_and_routed_with_ten_minute_cooldown() {
        let mut tracker = BlockNoticeTracker::default();
        assert!(tracker.configure(&[sample_notice(
            "Example.COM.",
            Some("https://www.example.test/guides/domain-policy"),
        )]));

        let t0 = Instant::now();
        let utc0 = Utc.with_ymd_and_hms(2026, 12, 29, 6, 0, 0).unwrap();

        // Lookalike suffix (`badexample.com`) and non-reject outbound must never match.
        assert!(tracker
            .on_routed(
                &rejected_route(Some("badexample.com"), "badexample.com:443"),
                t0,
                utc0
            )
            .is_none());
        let mut allowed = rejected_route(Some("example.com"), "example.com:443");
        allowed.action = "outbound".into();
        assert!(tracker.on_routed(&allowed, t0, utc0).is_none());

        // Engine-internal DNS (`for_instance = true`) must not trigger user notices.
        assert!(tracker
            .on_dns_exchange(&refused_dns("api.example.com.", true), t0, utc0)
            .is_none());

        // Client TUN DNS rule rejection (`REFUSED`) triggers once for `sub.example.com.`.
        let first = tracker
            .on_dns_exchange(&refused_dns("sub.example.com.", false), t0, utc0)
            .expect("first subdomain DNS rejection should emit notice");
        assert_eq!(first.domain, "example.com");
        assert_eq!(
            first.help_url.as_deref(),
            Some("https://www.example.test/guides/domain-policy")
        );

        // Concurrent AAAA/HTTPS queries and direct rejected sockets within 10 minutes are suppressed.
        assert!(tracker
            .on_dns_exchange(
                &refused_dns("example.com", false),
                t0 + Duration::from_secs(2),
                utc0,
            )
            .is_none());
        assert!(tracker
            .on_routed(
                &rejected_route(Some("deep.sub.example.com"), "deep.sub.example.com:443"),
                t0 + Duration::from_secs(599),
                utc0,
            )
            .is_none());
        assert_eq!(tracker.drain().len(), 1);
        assert!(tracker.drain().is_empty());

        // After 10 minutes, a new rejected connection emits again.
        let second = tracker
            .on_routed(
                &rejected_route(None, "www.example.com:443"),
                t0 + BLOCK_NOTICE_COOLDOWN,
                utc0,
            )
            .expect("cooldown expired after 600s");
        assert_eq!(second.domain, "example.com");
    }

    #[test]
    fn longest_domain_suffix_wins_and_help_url_requires_clean_https() {
        let mut tracker = BlockNoticeTracker::default();
        assert!(tracker.configure(&[
            sample_notice("example.com", Some("http://insecure.example.test/help")),
            sample_notice(
                "special.example.com",
                Some("https://www.example.test/guides/special"),
            ),
        ]));

        let t0 = Instant::now();
        let utc0 = Utc.with_ymd_and_hms(2026, 12, 29, 6, 0, 0).unwrap();
        let special = tracker
            .on_routed(
                &rejected_route(Some("a.special.example.com"), "a.special.example.com:443"),
                t0,
                utc0,
            )
            .unwrap();
        assert_eq!(special.domain, "special.example.com");
        assert_eq!(
            special.help_url.as_deref(),
            Some("https://www.example.test/guides/special")
        );

        let root = tracker
            .on_routed(
                &rejected_route(Some("other.example.com"), "other.example.com:443"),
                t0,
                utc0,
            )
            .unwrap();
        assert_eq!(root.domain, "example.com");
        assert_eq!(root.help_url, None, "non-https help_url must be stripped");

        for bad in [
            None,
            Some(""),
            Some("   "),
            Some("http://www.example.test/a"),
            Some("javascript:alert(1)"),
            Some("https://user@www.example.test/a"),
            Some("https://www.example.test/a#frag"),
            Some("https://www.example.test/a b"),
            Some("https:///missing-host"),
        ] {
            assert_eq!(sanitize_help_url(bad), None, "expected None for {bad:?}");
        }
    }

    #[test]
    fn localized_text_resolves_zh_cn_zh_hant_and_en_fallbacks() {
        let notice = sample_notice("example.com", None);
        assert_eq!(
            resolve_localized_text(&notice.title, "zh-CN").as_deref(),
            Some("已拦截风险检测域名")
        );
        assert_eq!(
            resolve_localized_text(&notice.title, "zh_TW").as_deref(),
            Some("已攔截風險檢測網域")
        );
        assert_eq!(
            resolve_localized_text(&notice.title, "zh-HK").as_deref(),
            Some("已攔截風險檢測網域")
        );
        assert_eq!(
            resolve_localized_text(&notice.title, "en-US").as_deref(),
            Some("Domain blocked by policy")
        );

        let en_only = BTreeMap::from([("en".into(), "English fallback".into())]);
        assert_eq!(
            resolve_localized_text(&en_only, "zh-CN").as_deref(),
            Some("English fallback")
        );
    }
}
