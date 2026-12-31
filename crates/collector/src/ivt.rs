//! General-IVT (GIVT) labelling from externalizable data lists (`docs/TRAFFIC-QUALITY.md` Layer 2).
//!
//! Policy: **label and never drop**. IP addresses are checked in memory only and never persisted.

use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use sc_core::event::{client_signals, ivt_flags, DeviceClass, TrafficClass};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

const DEFAULT_BOT_UAS: &str = include_str!("../data/known_bots.txt");
const DEFAULT_DATACENTER_ASNS: &str = include_str!("../data/datacenter_asns.txt");
const DEFAULT_DATACENTER_CIDRS: &str = include_str!("../data/datacenter_cidrs.txt");

/// A production collector needs a real datacenter dataset: the embedded list is a hand-picked
/// sample of a few dozen cloud ranges and misses most hosting providers.
const MIN_PRODUCTION_CIDR_PREFIXES: usize = 500;

/// Substrings that only automation stacks emit in `User-Agent` (`HeadlessChrome`, Playwright,
/// Puppeteer, Selenium/WebDriver, PhantomJS).
const HEADLESS_UA_MARKERS: [&str; 6] = [
    "headlesschrome",
    "phantomjs",
    "playwright",
    "puppeteer",
    "selenium",
    "webdriver",
];

#[derive(Debug, Clone)]
pub struct IvtClassifier {
    bot_ua_substrings: Vec<String>,
    datacenter_asns: HashSet<u32>,
    datacenter_cidrs_v4: Vec<Ipv4Net>,
    datacenter_cidrs_v6: Vec<Ipv6Net>,
    cidr_prefix_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IvtResult {
    pub flags: u32,
    pub traffic_class: TrafficClass,
}

impl Default for IvtClassifier {
    fn default() -> Self {
        Self::from_raw(
            DEFAULT_BOT_UAS,
            DEFAULT_DATACENTER_ASNS,
            DEFAULT_DATACENTER_CIDRS,
        )
    }
}

impl IvtClassifier {
    pub fn from_env() -> anyhow::Result<Self> {
        let bots = load_optional_file("BOT_UA_LIST_PATH", DEFAULT_BOT_UAS)?;
        let asns = load_optional_file("DATACENTER_ASN_LIST_PATH", DEFAULT_DATACENTER_ASNS)?;
        let cidrs = load_optional_file("DATACENTER_CIDR_LIST_PATH", DEFAULT_DATACENTER_CIDRS)?;
        Ok(Self::from_raw(&bots, &asns, &cidrs))
    }

    pub fn from_paths(
        bots_path: Option<&Path>,
        asns_path: Option<&Path>,
        cidrs_path: Option<&Path>,
    ) -> anyhow::Result<Self> {
        let bots = read_path_or_default(bots_path, DEFAULT_BOT_UAS)?;
        let asns = read_path_or_default(asns_path, DEFAULT_DATACENTER_ASNS)?;
        let cidrs = read_path_or_default(cidrs_path, DEFAULT_DATACENTER_CIDRS)?;
        Ok(Self::from_raw(&bots, &asns, &cidrs))
    }

    pub async fn reload_from_env(target: &Arc<RwLock<Self>>) -> anyhow::Result<()> {
        let fresh = tokio::task::spawn_blocking(Self::from_env)
            .await
            .map_err(|err| anyhow::anyhow!("GIVT reload task panicked: {err}"))??;
        *target.write().await = fresh;
        Ok(())
    }

    /// Reloads from explicit paths, swapping the active classifier only when the new lists load
    /// cleanly. A malformed or unreadable replacement returns an error and leaves the last good
    /// list active (audit P0-02: "refresh with invalid data -> previous complete list stays
    /// active"). Exposed separately from `reload_from_env` so the guarantee is testable without
    /// mutating process-wide environment variables.
    pub async fn reload_from_paths(
        target: &Arc<RwLock<Self>>,
        bots_path: Option<PathBuf>,
        asns_path: Option<PathBuf>,
        cidrs_path: Option<PathBuf>,
    ) -> anyhow::Result<()> {
        let fresh = tokio::task::spawn_blocking(move || {
            Self::from_paths(
                bots_path.as_deref(),
                asns_path.as_deref(),
                cidrs_path.as_deref(),
            )
        })
        .await
        .map_err(|err| anyhow::anyhow!("GIVT reload task panicked: {err}"))??;
        *target.write().await = fresh;
        Ok(())
    }

    /// Periodically reloads external GIVT data lists from env-configured paths without restarting.
    pub async fn reload_loop(
        target: Arc<RwLock<Self>>,
        interval: Duration,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume the immediate initial tick since lists were just loaded at startup.
        tick.tick().await;
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    match Self::reload_from_env(&target).await {
                        Ok(()) => tracing::debug!("reloaded GIVT data lists"),
                        Err(err) => tracing::warn!(error = %err, "failed to reload GIVT data lists; keeping previous lists"),
                    }
                }
                res = shutdown.changed() => {
                    if res.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    }

    pub fn from_raw(bots_txt: &str, asns_txt: &str, cidrs_txt: &str) -> Self {
        let bot_ua_substrings = clean_lines(bots_txt)
            .map(|line| line.to_ascii_lowercase())
            .collect();

        let datacenter_asns = clean_lines(asns_txt)
            .filter_map(|line| line.split_whitespace().next()?.parse::<u32>().ok())
            .collect();

        let mut cidrs_v4: Vec<Ipv4Net> = Vec::new();
        let mut cidrs_v6: Vec<Ipv6Net> = Vec::new();
        let mut cidr_prefix_count = 0usize;
        let cidrs = clean_lines(cidrs_txt)
            .filter_map(|line| line.split_whitespace().next()?.parse::<IpNet>().ok());
        for cidr in cidrs {
            cidr_prefix_count += 1;
            match cidr {
                IpNet::V4(net) => cidrs_v4.push(net),
                IpNet::V6(net) => cidrs_v6.push(net),
            }
        }

        Self {
            bot_ua_substrings,
            datacenter_asns,
            datacenter_cidrs_v4: Ipv4Net::aggregate(&cidrs_v4),
            datacenter_cidrs_v6: Ipv6Net::aggregate(&cidrs_v6),
            cidr_prefix_count,
        }
    }

    /// Number of datacenter CIDR prefixes the active list was built from before aggregation.
    pub fn cidr_prefix_count(&self) -> usize {
        self.cidr_prefix_count
    }

    /// Refuses `APP_ENV=production` on a small datacenter list: a collector that silently misses
    /// most hosting providers under-counts GIVT and corrupts billing, so shipping the embedded
    /// sample (a few dozen hand-picked cloud ranges) must not happen by accident.
    pub fn validate_for_env(&self, app_env: &str) -> anyhow::Result<()> {
        if !app_env.trim().eq_ignore_ascii_case("production") {
            return Ok(());
        }
        if self.cidr_prefix_count >= MIN_PRODUCTION_CIDR_PREFIXES {
            return Ok(());
        }
        if allow_embedded_ivt_lists() {
            tracing::warn!(
                prefixes = self.cidr_prefix_count,
                "ALLOW_EMBEDDED_IVT_LISTS is set: production GIVT IP classification is degraded"
            );
            return Ok(());
        }
        anyhow::bail!(
            "refusing APP_ENV=production with a {}-prefix datacenter CIDR list: point \
             DATACENTER_CIDR_LIST_PATH at a list with at least {MIN_PRODUCTION_CIDR_PREFIXES} \
             prefixes, or set ALLOW_EMBEDDED_IVT_LISTS=true to accept degraded GIVT detection",
            self.cidr_prefix_count
        )
    }

    pub fn classify(
        &self,
        user_agent: Option<&str>,
        client_ip: Option<IpAddr>,
        client_asn: Option<u32>,
        clock_skewed: bool,
        client_signals: u32,
    ) -> IvtResult {
        let mut flags = ivt_flags::NONE;

        // A browser always sends a User-Agent on `POST /v1/e`; an absent or blank one means a
        // scripted client. Never dropped, only labelled (`AGENTS.md` §4).
        let ua = user_agent.map(str::trim).unwrap_or("");
        let mut ua_headless = false;
        if ua.is_empty() {
            flags |= ivt_flags::HEADLESS_SIGNAL;
            ua_headless = true;
        } else {
            let ua_lower = ua.to_ascii_lowercase();
            if HEADLESS_UA_MARKERS
                .iter()
                .any(|marker| ua_lower.contains(marker))
            {
                flags |= ivt_flags::HEADLESS_SIGNAL;
                ua_headless = true;
            }
            if self.bot_ua_substrings.iter().any(|p| ua_lower.contains(p)) {
                flags |= ivt_flags::KNOWN_BOT_UA;
            }
        }

        // Client-reported automation bitmask (`01d`): label only, never drop. `webdriver` is a
        // deterministic automation signal (GIVT); a zero viewport together with a hidden render
        // surface is only suspect. `HIDDEN_AT_RENDER` alone must never flag a real shopper who
        // opened a product link in a background tab.
        let webdriver = client_signals & client_signals::WEBDRIVER != 0;
        let zero_viewport_hidden = client_signals
            & (client_signals::ZERO_VIEWPORT | client_signals::HIDDEN_AT_RENDER)
            == (client_signals::ZERO_VIEWPORT | client_signals::HIDDEN_AT_RENDER);
        if webdriver || zero_viewport_hidden {
            flags |= ivt_flags::HEADLESS_SIGNAL;
        }

        if let Some(asn) = client_asn {
            if self.datacenter_asns.contains(&asn) {
                flags |= ivt_flags::DATACENTER_ASN;
            }
        }

        if let Some(ip) = client_ip {
            if cidr_lists_contain(&self.datacenter_cidrs_v4, &self.datacenter_cidrs_v6, ip) {
                flags |= ivt_flags::DATACENTER_IP;
            }
        }

        if clock_skewed {
            flags |= ivt_flags::CLOCK_SKEW;
        }

        let traffic_class = if ua_headless
            || webdriver
            || flags & (ivt_flags::KNOWN_BOT_UA | ivt_flags::IMPOSSIBLE_SEQUENCE) != 0
        {
            TrafficClass::Givt
        } else if zero_viewport_hidden
            || flags
                & (ivt_flags::DATACENTER_IP | ivt_flags::DATACENTER_ASN | ivt_flags::CLOCK_SKEW)
                != 0
        {
            TrafficClass::Suspect
        } else {
            TrafficClass::Valid
        };

        IvtResult {
            flags,
            traffic_class,
        }
    }
}

pub fn derive_device_class(
    user_agent: Option<&str>,
    viewport_w: u16,
    ivt_flags: u32,
) -> DeviceClass {
    if ivt_flags & ivt_flags::KNOWN_BOT_UA != 0 {
        return DeviceClass::Bot;
    }
    if let Some(ua) = user_agent {
        let lower = ua.to_ascii_lowercase();
        if lower.contains("ipad") || lower.contains("tablet") {
            return DeviceClass::Tablet;
        }
        if lower.contains("mobile") || lower.contains("iphone") || lower.contains("android") {
            return DeviceClass::Mobile;
        }
        if !lower.is_empty() {
            return DeviceClass::Desktop;
        }
    }
    match viewport_w {
        0 => DeviceClass::Unknown,
        1..=767 => DeviceClass::Mobile,
        768..=1024 => DeviceClass::Tablet,
        _ => DeviceClass::Desktop,
    }
}

/// Aggregated, network-sorted CIDR lists are searched in `O(log n)`: a datacenter list with
/// hundreds of thousands of prefixes stays cheap on the hot `POST /v1/e` path.
fn cidr_lists_contain(v4_nets: &[Ipv4Net], v6_nets: &[Ipv6Net], ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => contains_v4(v4_nets, v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => contains_v4(v4_nets, v4),
            None => contains_v6(v6_nets, v6),
        },
    }
}

fn contains_v4(nets: &[Ipv4Net], ip: Ipv4Addr) -> bool {
    nets.binary_search_by(|net| {
        if net.contains(&ip) {
            Ordering::Equal
        } else {
            net.network().cmp(&ip)
        }
    })
    .is_ok()
}

fn contains_v6(nets: &[Ipv6Net], ip: Ipv6Addr) -> bool {
    nets.binary_search_by(|net| {
        if net.contains(&ip) {
            Ordering::Equal
        } else {
            net.network().cmp(&ip)
        }
    })
    .is_ok()
}

fn allow_embedded_ivt_lists() -> bool {
    match std::env::var("ALLOW_EMBEDDED_IVT_LISTS") {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        ),
        Err(_) => false,
    }
}

fn clean_lines(raw: &str) -> impl Iterator<Item = &str> {
    raw.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
}

fn load_optional_file(env_var: &str, fallback: &str) -> anyhow::Result<String> {
    match std::env::var(env_var) {
        Ok(path) if !path.trim().is_empty() => Ok(std::fs::read_to_string(Path::new(&path))?),
        _ => Ok(fallback.to_string()),
    }
}

fn read_path_or_default(path: Option<&Path>, fallback: &str) -> anyhow::Result<String> {
    match path {
        Some(p) => Ok(std::fs::read_to_string(p)?),
        None => Ok(fallback.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn embedded() -> IvtClassifier {
        IvtClassifier::default()
    }

    #[test]
    fn classifies_known_bots_as_givt_and_datacenters_as_suspect() {
        let clf = embedded();

        let bot = clf.classify(
            Some("Mozilla/5.0 (compatible; Googlebot/2.1)"),
            None,
            None,
            false,
            0,
        );
        assert_eq!(bot.traffic_class, TrafficClass::Givt);
        assert_ne!(bot.flags & ivt_flags::KNOWN_BOT_UA, 0);

        let dc_asn = clf.classify(Some("Mozilla/5.0 Chrome/130"), None, Some(16509), false, 0);
        assert_eq!(dc_asn.traffic_class, TrafficClass::Suspect);
        assert_ne!(dc_asn.flags & ivt_flags::DATACENTER_ASN, 0);

        let dc_ip = clf.classify(
            Some("Mozilla/5.0 Chrome/130"),
            Some(IpAddr::V4(Ipv4Addr::new(65, 21, 0, 10))),
            None,
            false,
            0,
        );
        assert_eq!(dc_ip.traffic_class, TrafficClass::Suspect);
        assert_ne!(dc_ip.flags & ivt_flags::DATACENTER_IP, 0);

        let human = clf.classify(Some("Mozilla/5.0 Chrome/130"), None, Some(6830), false, 0);
        assert_eq!(human.traffic_class, TrafficClass::Valid);
        assert_eq!(human.flags, ivt_flags::NONE);
    }

    #[test]
    fn aggregated_cidr_lookup_matches_inside_and_outside_the_ranges() {
        let clf = embedded();

        for datacenter in ["65.21.12.34", "3.10.20.30", "2a01:4f8:1c1c::1"] {
            let ip: IpAddr = datacenter.parse().expect("parse ip");
            let result = clf.classify(Some("Mozilla/5.0 Chrome/130"), Some(ip), None, false, 0);
            assert_eq!(
                result.traffic_class,
                TrafficClass::Suspect,
                "{datacenter} must be datacenter IP"
            );
            assert_ne!(result.flags & ivt_flags::DATACENTER_IP, 0);
        }

        for human in ["8.8.8.8", "198.51.100.10", "2c0f:f248::1"] {
            let ip: IpAddr = human.parse().expect("parse ip");
            let result = clf.classify(Some("Mozilla/5.0 Chrome/130"), Some(ip), None, false, 0);
            assert_eq!(
                result.traffic_class,
                TrafficClass::Valid,
                "{human} must not be datacenter IP"
            );
        }
    }

    #[test]
    fn aggregation_merges_adjacent_prefixes_and_keeps_lookups_correct() {
        let clf = IvtClassifier::from_raw("", "", "10.0.0.0/24\n10.0.1.0/24\n192.168.1.0/24\n");
        assert_eq!(clf.cidr_prefix_count, 3);
        assert_eq!(clf.datacenter_cidrs_v4.len(), 2);

        let inside: IpAddr = "10.0.1.7".parse().expect("parse ip");
        assert!(cidr_lists_contain(
            &clf.datacenter_cidrs_v4,
            &clf.datacenter_cidrs_v6,
            inside
        ));
        let outside: IpAddr = "10.0.2.7".parse().expect("parse ip");
        assert!(!cidr_lists_contain(
            &clf.datacenter_cidrs_v4,
            &clf.datacenter_cidrs_v6,
            outside
        ));
    }

    #[test]
    fn missing_or_headless_user_agents_are_labelled_givt() {
        let clf = embedded();

        for ua in [
            None,
            Some(""),
            Some("   "),
            Some("Mozilla/5.0 HeadlessChrome/120.0.0.0"),
            Some("Mozilla/5.0 (X11) AppleWebKit/537.36 Playwright/1.40"),
            Some("Puppeteer/21.0"),
            Some("Selenium/4.1"),
            Some("webdriver-agent"),
            Some("PhantomJS/2.1"),
        ] {
            let result = clf.classify(ua, None, Some(6830), false, 0);
            assert_ne!(
                result.flags & ivt_flags::HEADLESS_SIGNAL,
                0,
                "{ua:?} must set HEADLESS_SIGNAL"
            );
            assert_eq!(
                result.traffic_class,
                TrafficClass::Givt,
                "{ua:?} must be labelled GIVT, never dropped"
            );
        }

        let plain = clf.classify(
            Some("Mozilla/5.0 (Windows NT 10.0) Chrome/130"),
            None,
            None,
            false,
            0,
        );
        assert_eq!(plain.flags & ivt_flags::HEADLESS_SIGNAL, 0);
        assert_eq!(plain.traffic_class, TrafficClass::Valid);
    }

    #[test]
    fn webdriver_client_signal_is_labelled_headless_givt_not_dropped() {
        let clf = embedded();
        let result = clf.classify(
            Some("Mozilla/5.0 (Windows NT 10.0) Chrome/130"),
            None,
            Some(6830),
            false,
            client_signals::WEBDRIVER,
        );
        assert_ne!(result.flags & ivt_flags::HEADLESS_SIGNAL, 0);
        assert_eq!(result.traffic_class, TrafficClass::Givt);
    }

    #[test]
    fn zero_viewport_plus_hidden_client_signal_is_labelled_suspect() {
        let clf = embedded();
        let result = clf.classify(
            Some("Mozilla/5.0 (Windows NT 10.0) Chrome/130"),
            None,
            Some(6830),
            false,
            client_signals::ZERO_VIEWPORT | client_signals::HIDDEN_AT_RENDER,
        );
        assert_ne!(result.flags & ivt_flags::HEADLESS_SIGNAL, 0);
        assert_eq!(result.traffic_class, TrafficClass::Suspect);

        // A concurrent GIVT signal is never downgraded to Suspect.
        let bot = clf.classify(
            Some("Mozilla/5.0 (compatible; Googlebot/2.1)"),
            None,
            None,
            false,
            client_signals::ZERO_VIEWPORT | client_signals::HIDDEN_AT_RENDER,
        );
        assert_eq!(bot.traffic_class, TrafficClass::Givt);
    }

    #[test]
    fn hidden_at_render_alone_never_flags_a_background_tab_shopper() {
        let clf = embedded();
        for signals in [
            client_signals::HIDDEN_AT_RENDER,
            client_signals::ZERO_VIEWPORT,
            client_signals::NONE,
        ] {
            let result = clf.classify(
                Some("Mozilla/5.0 (Windows NT 10.0) Chrome/130"),
                None,
                Some(6830),
                false,
                signals,
            );
            assert_eq!(result.flags, ivt_flags::NONE, "signals={signals}");
            assert_eq!(
                result.traffic_class,
                TrafficClass::Valid,
                "signals={signals}"
            );
        }
    }

    #[test]
    fn production_guard_refuses_the_embedded_cidr_list() {
        let clf = embedded();
        assert!(clf.cidr_prefix_count < MIN_PRODUCTION_CIDR_PREFIXES);
        assert!(clf.validate_for_env("production").is_err());
        assert!(clf.validate_for_env("prod-like-dev").is_ok());
        assert!(clf.validate_for_env("dev").is_ok());
        assert!(clf.validate_for_env("staging").is_ok());
    }

    #[test]
    fn production_guard_accepts_a_large_external_cidr_list() {
        let path = std::env::temp_dir().join(format!("sc-cidr-{}.txt", uuid::Uuid::now_v7()));
        let mut body = String::new();
        for second in 0..MIN_PRODUCTION_CIDR_PREFIXES {
            body.push_str(&format!("10.{}.{}.0/24\n", second / 256, second % 256));
        }
        std::fs::write(&path, &body).expect("write cidr list");

        let clf = IvtClassifier::from_paths(None, None, Some(&path)).expect("load cidr list");
        assert!(clf.cidr_prefix_count >= MIN_PRODUCTION_CIDR_PREFIXES);
        assert!(clf.validate_for_env("production").is_ok());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn production_guard_refuses_a_small_external_cidr_list() {
        let clf = IvtClassifier::from_raw("", "", "65.21.0.0/16\n95.216.0.0/15\n");
        assert_eq!(clf.cidr_prefix_count, 2);
        assert!(clf.validate_for_env("production").is_err());
    }

    #[tokio::test]
    async fn reload_preserves_last_good_list_on_malformed_replacement() {
        let dir = std::env::temp_dir().join(format!("sc-ivt-reload-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let cidrs_path = dir.join("datacenter_cidrs.txt");

        let mut body = String::new();
        for second in 0..MIN_PRODUCTION_CIDR_PREFIXES {
            body.push_str(&format!("10.{}.{}.0/24\n", second / 256, second % 256));
        }
        std::fs::write(&cidrs_path, &body).expect("write valid cidr list");

        let initial = IvtClassifier::from_paths(None, None, Some(&cidrs_path)).expect("init");
        let target = Arc::new(RwLock::new(initial));
        let good_count = target.read().await.cidr_prefix_count();
        assert!(good_count >= MIN_PRODUCTION_CIDR_PREFIXES);

        // A replacement that cannot be read fails the reload; the swap never happens, so the
        // last good list stays active (audit P0-02: invalid refresh keeps the previous list).
        std::fs::remove_file(&cidrs_path).expect("remove cidr list");
        let res =
            IvtClassifier::reload_from_paths(&target, None, None, Some(cidrs_path.clone())).await;
        assert!(res.is_err(), "reload from a missing file must fail");
        assert_eq!(target.read().await.cidr_prefix_count(), good_count);

        // A healthy replacement still swaps in the new list.
        std::fs::write(&cidrs_path, "192.0.2.0/24\n").expect("write replacement cidr list");
        let res =
            IvtClassifier::reload_from_paths(&target, None, None, Some(cidrs_path.clone())).await;
        assert!(res.is_ok(), "reload from a readable file must succeed");
        assert_eq!(target.read().await.cidr_prefix_count(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn derives_device_class_from_ua_and_viewport() {
        assert_eq!(
            derive_device_class(Some("Googlebot/2.1"), 1200, ivt_flags::KNOWN_BOT_UA),
            DeviceClass::Bot
        );
        assert_eq!(
            derive_device_class(Some("Mozilla/5.0 (iPhone; CPU iPhone OS 18_0)"), 390, 0),
            DeviceClass::Mobile
        );
        assert_eq!(derive_device_class(None, 1440, 0), DeviceClass::Desktop);
    }
}
