//! macOS `pf` backend for Kill Switch.
//!
//! Uses a dedicated `pf` anchor (`com.peakpassvpn.ppvpn/killswitch`) and
//! `pfctl -E` / `pfctl -X <token>` reference counting without ever modifying
//! `/etc/pf.conf` on disk. The anchor hook is attached to the live filter
//! ruleset via `pfctl -Rf -` and removed cleanly on disarm or startup cleanup.
//!
//! Rule rendering and hook manipulation compile on all platforms so unit and
//! snapshot tests run in Linux CI as well as on macOS.

#![cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]

use crate::killswitch::policy::{
    is_valid_tun_interface, lan_v4_prefixes, lan_v6_prefixes, KillSwitchPolicy, TUN_V4_PREFIX,
    TUN_V6_PREFIX,
};
use anyhow::{anyhow, Result};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::net::IpAddr;

/// Dedicated macOS `pf` anchor name owned exclusively by PPVPN Kill Switch.
pub const PF_ANCHOR: &str = "com.peakpassvpn.ppvpn/killswitch";

/// Live main-ruleset filter line that delegates to [`PF_ANCHOR`].
const ANCHOR_HOOK_LINE: &str = r#"anchor "com.peakpassvpn.ppvpn/killswitch" all"#;

/// Renders the complete macOS `pf` anchor ruleset for `policy`.
///
/// Rule ordering (`quick` = first-match-wins):
/// 1. Loopback (`lo0`)
/// 2. Active TUN interface (`utunN`, only while the core is up)
/// 3. DHCPv4, DHCPv6, IPv6 NDP
/// 4. `ppvpn-service` process itself (`user root` TCP/UDP)
/// 5. Candidate ingress endpoints (`ip` + `port` TCP/UDP, and ICMP/ICMPv6 to `ip`)
/// 6. Explicit block of TUN's own subnets toward physical interfaces
/// 7. Block unmanaged DNS (TCP/UDP port 53 & 853) from non-service processes
/// 8. Private / LAN / link-local / multicast / broadcast prefixes (carved)
/// 9. Default-deny outbound IPv4 and IPv6 (`block return` for fast failure)
pub fn render_rules(policy: &KillSwitchPolicy) -> Result<String> {
    let mut out = String::new();
    writeln!(out, "# PPVPN Kill Switch ({PF_ANCHOR})")?;
    writeln!(out, "pass quick on lo0 all no state")?;

    if let Some(tun) = policy.tun_interface.as_deref() {
        if !is_valid_tun_interface(tun) {
            return Err(anyhow!("invalid TUN interface name for pf: {tun:?}"));
        }
        writeln!(out, "pass quick on {tun} all no state")?;
    }

    // DHCPv4, DHCPv6, and IPv6 Neighbor Discovery / Router Solicitation.
    writeln!(
        out,
        "pass out quick inet proto udp from any port 68 to any port 67 keep state"
    )?;
    writeln!(
        out,
        "pass in quick inet proto udp from any port 67 to any port 68 keep state"
    )?;
    writeln!(
        out,
        "pass out quick inet6 proto udp from any port 546 to any port 547 keep state"
    )?;
    writeln!(
        out,
        "pass in quick inet6 proto udp from any port 547 to any port 546 keep state"
    )?;
    writeln!(
        out,
        "pass quick inet6 proto icmp6 icmp6-type {{ routersol, routeradv, neighbrsol, neighbradv }}"
    )?;

    // Privileged service (runs as root): upstream handshakes, dns-local, .srs downloads.
    writeln!(
        out,
        "pass out quick proto {{ tcp, udp }} all user root keep state"
    )?;

    // Candidate ingress endpoints: allows client entrance probes and handshakes without deadlock.
    let mut ingress_ips = BTreeSet::new();
    for ep in &policy.ingresses {
        let family = match ep.ip {
            IpAddr::V4(_) => "inet",
            IpAddr::V6(_) => "inet6",
        };
        writeln!(
            out,
            "pass out quick {family} proto {{ tcp, udp }} to {} port {} keep state",
            ep.ip, ep.port
        )?;
        ingress_ips.insert(ep.ip);
    }
    for ip in ingress_ips {
        match ip {
            IpAddr::V4(v4) => {
                writeln!(out, "pass out quick inet proto icmp to {v4} keep state")?;
            }
            IpAddr::V6(v6) => {
                writeln!(out, "pass out quick inet6 proto icmp6 to {v6} keep state")?;
            }
        }
    }

    // Explicitly block TUN's own subnets from leaking onto physical interfaces.
    writeln!(out, "block return out quick inet to {TUN_V4_PREFIX}")?;
    writeln!(out, "block return out quick inet6 to {TUN_V6_PREFIX}")?;

    // Block unmanaged plaintext & encrypted DNS from non-service processes on physical NICs.
    writeln!(
        out,
        "block return out quick proto {{ tcp, udp }} to any port {{ 53, 853 }}"
    )?;

    // Carved LAN / private / link-local / multicast / broadcast prefixes.
    let v4_lan: Vec<String> = lan_v4_prefixes()
        .into_iter()
        .map(|c| c.format_cidr())
        .collect();
    if !v4_lan.is_empty() {
        writeln!(
            out,
            "pass out quick inet to {{ {} }} keep state",
            v4_lan.join(", ")
        )?;
    }
    let v6_lan: Vec<String> = lan_v6_prefixes()
        .into_iter()
        .map(|c| c.format_cidr())
        .collect();
    if !v6_lan.is_empty() {
        writeln!(
            out,
            "pass out quick inet6 to {{ {} }} keep state",
            v6_lan.join(", ")
        )?;
    }

    // Block all remaining outbound public IPv4/IPv6 traffic with fast-fail RST/ICMP unreachable.
    writeln!(out, "block return out quick inet all")?;
    writeln!(out, "block return out quick inet6 all")?;
    Ok(out)
}

/// Inserts [`ANCHOR_HOOK_LINE`] into the live filter ruleset returned by
/// `pfctl -sr` after any `scrub*` lines and before other filter rules,
/// deduplicating any existing PPVPN killswitch anchor line.
pub fn insert_anchor_hook(current_rules: &str) -> String {
    let mut scrub_lines = Vec::new();
    let mut filter_lines = Vec::new();
    for line in current_rules.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_our_anchor_line(trimmed) {
            continue;
        }
        if trimmed.starts_with("scrub") {
            scrub_lines.push(line);
        } else {
            filter_lines.push(line);
        }
    }
    let mut out = String::new();
    for line in scrub_lines {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(ANCHOR_HOOK_LINE);
    out.push('\n');
    for line in filter_lines {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Removes any PPVPN killswitch anchor hook line from `current_rules`.
/// Returns `Some(updated)` if a hook line was present, `None` otherwise.
pub fn remove_anchor_hook(current_rules: &str) -> Option<String> {
    let mut found = false;
    let mut out = String::new();
    for line in current_rules.lines() {
        if is_our_anchor_line(line.trim()) {
            found = true;
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    found.then_some(out)
}

fn is_our_anchor_line(line: &str) -> bool {
    line.starts_with("anchor ") && line.contains(PF_ANCHOR)
}

/// Extracts the reference token printed by `pfctl -E` (e.g. `Token : 12345`).
pub fn parse_pf_token(output: &str) -> Option<String> {
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Token") {
            let token = rest.trim_start_matches([' ', ':', '\t']).trim();
            if !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit()) {
                return Some(token.to_string());
            }
        }
    }
    None
}

/// Output of one `pfctl` invocation.
#[derive(Debug, Clone)]
pub struct PfOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Abstraction over `pfctl` for unit testing without root privileges.
pub trait PfRunner: Send + Sync {
    fn run(&self, args: &[&str], stdin: Option<&str>) -> Result<PfOutput>;
}

/// Real macOS `/sbin/pfctl` runner.
#[cfg(target_os = "macos")]
pub struct SystemPfRunner;

#[cfg(target_os = "macos")]
impl PfRunner for SystemPfRunner {
    fn run(&self, args: &[&str], stdin: Option<&str>) -> Result<PfOutput> {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let mut child = Command::new("/sbin/pfctl")
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow!("spawn /sbin/pfctl {:?}: {e}", args))?;

        if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(input.as_bytes())
                .map_err(|e| anyhow!("write stdin to /sbin/pfctl {:?}: {e}", args))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|e| anyhow!("wait /sbin/pfctl {:?}: {e}", args))?;
        Ok(PfOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// macOS `pf` Kill Switch backend.
pub struct PfFirewall {
    runner: Box<dyn PfRunner>,
    token: Option<String>,
    hooked: bool,
}

impl PfFirewall {
    #[cfg(target_os = "macos")]
    pub fn system() -> Self {
        Self::with_runner(Box::new(SystemPfRunner))
    }

    pub fn with_runner(runner: Box<dyn PfRunner>) -> Self {
        Self {
            runner,
            token: None,
            hooked: false,
        }
    }

    fn ensure_enabled(&mut self) -> Result<bool> {
        if self.token.is_some() {
            return Ok(false);
        }
        let out = self.runner.run(&["-E"], None)?;
        if !out.success {
            return Err(anyhow!("pfctl -E failed: {}", out.stderr.trim()));
        }
        let combined = format!("{}\n{}", out.stdout, out.stderr);
        let token = parse_pf_token(&combined)
            .ok_or_else(|| anyhow!("pfctl -E did not return a reference token"))?;
        self.token = Some(token);
        Ok(true)
    }

    fn ensure_hooked(&mut self) -> Result<bool> {
        let current = self.runner.run(&["-sr"], None)?;
        if !current.success {
            return Err(anyhow!("pfctl -sr failed: {}", current.stderr.trim()));
        }
        if current
            .stdout
            .lines()
            .any(|line| is_our_anchor_line(line.trim()))
        {
            self.hooked = true;
            return Ok(false);
        }
        let updated = insert_anchor_hook(&current.stdout);
        let load = self.runner.run(&["-Rf", "-"], Some(&updated))?;
        if !load.success {
            return Err(anyhow!(
                "pfctl -Rf - failed to attach anchor: {}",
                load.stderr.trim()
            ));
        }
        self.hooked = true;
        Ok(true)
    }

    fn unhook(&mut self) -> Result<()> {
        let current = self.runner.run(&["-sr"], None)?;
        if current.success {
            if let Some(updated) = remove_anchor_hook(&current.stdout) {
                let load = self.runner.run(&["-Rf", "-"], Some(&updated))?;
                if !load.success {
                    return Err(anyhow!(
                        "pfctl -Rf - failed to detach anchor: {}",
                        load.stderr.trim()
                    ));
                }
            }
        }
        self.hooked = false;
        Ok(())
    }

    fn release_token(&mut self) -> Result<()> {
        if let Some(token) = self.token.take() {
            let out = self.runner.run(&["-X", &token], None)?;
            if !out.success {
                return Err(anyhow!("pfctl -X {token} failed: {}", out.stderr.trim()));
            }
        }
        Ok(())
    }
}

impl super::FirewallBackend for PfFirewall {
    fn apply(&mut self, policy: &KillSwitchPolicy) -> Result<()> {
        let rules = render_rules(policy)?;
        let newly_enabled = self.ensure_enabled()?;
        let newly_hooked = match self.ensure_hooked() {
            Ok(v) => v,
            Err(err) => {
                if newly_enabled {
                    let _ = self.release_token();
                }
                return Err(err);
            }
        };
        let loaded = self.runner.run(&["-a", PF_ANCHOR, "-f", "-"], Some(&rules));
        match loaded {
            Ok(out) if out.success => Ok(()),
            Ok(out) => {
                let err = anyhow!("pfctl -a {PF_ANCHOR} -f - failed: {}", out.stderr.trim());
                // Rollback cleanly if this was the initial arm.
                let _ = self.runner.run(&["-a", PF_ANCHOR, "-F", "all"], None);
                if newly_hooked {
                    let _ = self.unhook();
                }
                if newly_enabled {
                    let _ = self.release_token();
                }
                Err(err)
            }
            Err(err) => {
                let _ = self.runner.run(&["-a", PF_ANCHOR, "-F", "all"], None);
                if newly_hooked {
                    let _ = self.unhook();
                }
                if newly_enabled {
                    let _ = self.release_token();
                }
                Err(err)
            }
        }
    }

    fn disarm(&mut self) -> Result<()> {
        let mut first_err: Option<anyhow::Error> = None;
        match self.runner.run(&["-a", PF_ANCHOR, "-F", "all"], None) {
            Ok(out) if !out.success => {
                first_err = Some(anyhow!(
                    "pfctl -a {PF_ANCHOR} -F all failed: {}",
                    out.stderr.trim()
                ));
            }
            Err(err) => first_err = Some(err),
            _ => {}
        }
        if let Err(err) = self.unhook() {
            first_err.get_or_insert(err);
        }
        if let Err(err) = self.release_token() {
            first_err.get_or_insert(err);
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

/// Idempotent cleanup of any leftover macOS `pf` anchor rules/hooks from a
/// crashed previous service process (called at service start and uninstall).
pub fn cleanup_leftover_with(runner: &dyn PfRunner, when: &str) {
    if let Ok(out) = runner.run(&["-a", PF_ANCHOR, "-F", "all"], None) {
        if !out.success && !out.stderr.trim().is_empty() {
            log::debug!("{when}: pfctl flush {PF_ANCHOR}: {}", out.stderr.trim());
        }
    }
    if let Ok(current) = runner.run(&["-sr"], None) {
        if current.success {
            if let Some(updated) = remove_anchor_hook(&current.stdout) {
                match runner.run(&["-Rf", "-"], Some(&updated)) {
                    Ok(out) if out.success => {
                        log::warn!("{when}: removed leftover pf killswitch anchor hook");
                    }
                    Ok(out) => {
                        log::error!(
                            "{when}: failed to detach leftover pf killswitch anchor: {}",
                            out.stderr.trim()
                        );
                    }
                    Err(err) => {
                        log::error!(
                            "{when}: failed to detach leftover pf killswitch anchor: {err}"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub fn cleanup_leftover(when: &str) {
    cleanup_leftover_with(&SystemPfRunner, when);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::killswitch::policy::IngressEndpoint;
    use crate::killswitch::FirewallBackend;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct FakePf {
        calls: Mutex<Vec<(Vec<String>, Option<String>)>>,
        main_rules: Mutex<String>,
        anchor_rules: Mutex<String>,
        fail_anchor_load: Mutex<bool>,
    }

    impl FakePf {
        fn new(initial_main: &str) -> Arc<Self> {
            Arc::new(Self {
                main_rules: Mutex::new(initial_main.to_string()),
                ..Default::default()
            })
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|(args, _)| args.clone())
                .collect()
        }
    }

    struct SharedPf(Arc<FakePf>);

    impl PfRunner for SharedPf {
        fn run(&self, args: &[&str], stdin: Option<&str>) -> Result<PfOutput> {
            let owned_args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            self.0
                .calls
                .lock()
                .unwrap()
                .push((owned_args.clone(), stdin.map(str::to_string)));
            match args {
                ["-E"] => Ok(PfOutput {
                    success: true,
                    stdout: "pf enabled\nToken : 987654321\n".into(),
                    stderr: String::new(),
                }),
                ["-X", _] => Ok(PfOutput {
                    success: true,
                    stdout: String::new(),
                    stderr: String::new(),
                }),
                ["-sr"] => Ok(PfOutput {
                    success: true,
                    stdout: self.0.main_rules.lock().unwrap().clone(),
                    stderr: String::new(),
                }),
                ["-Rf", "-"] => {
                    *self.0.main_rules.lock().unwrap() = stdin.unwrap_or_default().to_string();
                    Ok(PfOutput {
                        success: true,
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                }
                ["-a", _, "-f", "-"] => {
                    if *self.0.fail_anchor_load.lock().unwrap() {
                        return Ok(PfOutput {
                            success: false,
                            stdout: String::new(),
                            stderr: "syntax error".into(),
                        });
                    }
                    *self.0.anchor_rules.lock().unwrap() = stdin.unwrap_or_default().to_string();
                    Ok(PfOutput {
                        success: true,
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                }
                ["-a", _, "-F", "all"] => {
                    self.0.anchor_rules.lock().unwrap().clear();
                    Ok(PfOutput {
                        success: true,
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                }
                _ => Ok(PfOutput {
                    success: true,
                    stdout: String::new(),
                    stderr: String::new(),
                }),
            }
        }
    }

    #[test]
    fn render_rules_snapshot_contains_all_exemptions_and_blocks_in_order() {
        let policy = KillSwitchPolicy {
            tun_interface: Some("utun5".into()),
            ingresses: vec![
                IngressEndpoint {
                    ip: "203.0.113.10".parse().unwrap(),
                    port: 443,
                },
                IngressEndpoint {
                    ip: "2001:db8::10".parse().unwrap(),
                    port: 8443,
                },
            ],
        };
        let rules = render_rules(&policy).unwrap();
        let pos = |needle: &str| {
            rules
                .find(needle)
                .unwrap_or_else(|| panic!("missing rule {needle:?} in:\n{rules}"))
        };

        let p_lo = pos("pass quick on lo0 all no state");
        let p_tun = pos("pass quick on utun5 all no state");
        let p_dhcp =
            pos("pass out quick inet proto udp from any port 68 to any port 67 keep state");
        let p_ndp = pos("icmp6-type { routersol, routeradv, neighbrsol, neighbradv }");
        let p_root = pos("pass out quick proto { tcp, udp } all user root keep state");
        let p_ing_v4 =
            pos("pass out quick inet proto { tcp, udp } to 203.0.113.10 port 443 keep state");
        let p_ing_v6 =
            pos("pass out quick inet6 proto { tcp, udp } to 2001:db8::10 port 8443 keep state");
        let p_blk_tun4 = pos("block return out quick inet to 10.60.159.88/30");
        let p_blk_tun6 = pos("block return out quick inet6 to fde2:ec40:9312:c7fd::/126");
        let p_blk_dns = pos("block return out quick proto { tcp, udp } to any port { 53, 853 }");
        let p_lan4 = pos("pass out quick inet to {");
        let p_lan6 = pos("pass out quick inet6 to {");
        let p_blk_v4 = pos("block return out quick inet all");
        let p_blk_v6 = pos("block return out quick inet6 all");

        assert!(p_lo < p_tun);
        assert!(p_tun < p_dhcp);
        assert!(p_dhcp < p_ndp);
        assert!(p_ndp < p_root);
        assert!(p_root < p_ing_v4);
        assert!(p_ing_v4 < p_ing_v6);
        assert!(p_ing_v6 < p_blk_tun4);
        assert!(p_blk_tun4 < p_blk_tun6);
        assert!(p_blk_tun6 < p_blk_dns);
        assert!(p_blk_dns < p_lan4);
        assert!(p_lan4 < p_lan6);
        assert!(p_lan6 < p_blk_v4);
        assert!(p_blk_v4 < p_blk_v6);
    }

    #[test]
    fn anchor_hook_preserves_scrub_and_existing_anchors() {
        let existing =
            "scrub-anchor \"com.apple/*\" all fragment reassemble\nanchor \"com.apple/*\" all\n";
        let hooked = insert_anchor_hook(existing);
        assert_eq!(
            hooked,
            "scrub-anchor \"com.apple/*\" all fragment reassemble\nanchor \"com.peakpassvpn.ppvpn/killswitch\" all\nanchor \"com.apple/*\" all\n"
        );
        let removed = remove_anchor_hook(&hooked).unwrap();
        assert_eq!(removed, existing);
        assert_eq!(remove_anchor_hook(&removed), None);
    }

    #[test]
    fn pf_firewall_arm_update_disarm_and_rollback_on_failure() {
        let fake = FakePf::new("scrub-anchor \"com.apple/*\" all\nanchor \"com.apple/*\" all\n");
        let mut fw = PfFirewall::with_runner(Box::new(SharedPf(fake.clone())));

        let policy = KillSwitchPolicy {
            tun_interface: None,
            ingresses: vec![IngressEndpoint {
                ip: "203.0.113.1".parse().unwrap(),
                port: 443,
            }],
        };
        fw.apply(&policy).unwrap();
        assert!(fake.main_rules.lock().unwrap().contains(PF_ANCHOR));
        assert!(fake
            .anchor_rules
            .lock()
            .unwrap()
            .contains("block return out quick inet all"));
        assert!(!fake.anchor_rules.lock().unwrap().contains("utun"));

        // Update with active TUN interface does not re-enable pf or re-hook.
        let with_tun = KillSwitchPolicy {
            tun_interface: Some("utun4".into()),
            ..policy.clone()
        };
        fw.apply(&with_tun).unwrap();
        assert!(fake
            .anchor_rules
            .lock()
            .unwrap()
            .contains("pass quick on utun4 all no state"));

        // Disarm flushes anchor, removes hook, releases token.
        fw.disarm().unwrap();
        assert!(fake.anchor_rules.lock().unwrap().is_empty());
        assert!(!fake.main_rules.lock().unwrap().contains(PF_ANCHOR));
        assert!(fake.calls().iter().any(|c| c == &["-X", "987654321"]));

        // Failure on initial arm rolls back hook and token cleanly.
        *fake.fail_anchor_load.lock().unwrap() = true;
        let err = fw.apply(&policy).unwrap_err();
        assert!(err.to_string().contains("syntax error"));
        assert!(!fake.main_rules.lock().unwrap().contains(PF_ANCHOR));
        assert!(fake.anchor_rules.lock().unwrap().is_empty());
    }
}
