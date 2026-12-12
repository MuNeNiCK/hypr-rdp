use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::time::{Duration, Instant};

/// Matches IronRDP's `CANDIDATE_NEGOTIATION_TIMEOUT` (10 s) so a single peer
/// cannot keep opening silent connections faster than stalled candidates expire.
pub(super) const ACCEPT_WINDOW: Duration = Duration::from_secs(10);

/// Strictly below IronRDP's 8-slot concurrent preemption candidate pool, while
/// leaving headroom for ordinary retries and reconnects from one host.
pub(super) const MAX_ACCEPTS_PER_IP_PER_WINDOW: usize = 6;

/// Upper bound on distinct peer IPs retained in memory at once.
const MAX_TRACKED_IPS: usize = 1024;

/// Sliding-window per-IP admission limiter for `ConnectionHandler::on_accept`.
///
/// IronRDP invokes `on_accept` once per incoming TCP connection and does not
/// invoke `on_disconnected` for failed or timed-out preemption candidates, so
/// window expiry rather than disconnect pairing bounds each peer.
pub(super) struct PerIpAcceptLimiter {
    window: Duration,
    max_accepts: usize,
    max_tracked_ips: usize,
    recent: HashMap<IpAddr, VecDeque<Instant>>,
}

impl PerIpAcceptLimiter {
    pub(super) fn new() -> Self {
        Self::with_limits(
            ACCEPT_WINDOW,
            MAX_ACCEPTS_PER_IP_PER_WINDOW,
            MAX_TRACKED_IPS,
        )
    }

    fn with_limits(window: Duration, max_accepts: usize, max_tracked_ips: usize) -> Self {
        Self {
            window,
            max_accepts,
            max_tracked_ips,
            recent: HashMap::new(),
        }
    }

    pub(super) fn allow(&mut self, ip: IpAddr, now: Instant) -> bool {
        let key = canonical_ip(ip);

        if let Some(timestamps) = self.recent.get_mut(&key) {
            prune_timestamps(timestamps, self.window, now);
            if timestamps.len() >= self.max_accepts {
                return false;
            }
            timestamps.push_back(now);
            return true;
        }

        if self.recent.len() >= self.max_tracked_ips {
            self.evict_for_capacity(now);
        }

        if self.max_accepts == 0 || self.max_tracked_ips == 0 {
            return false;
        }

        let mut timestamps = VecDeque::with_capacity(self.max_accepts);
        timestamps.push_back(now);
        self.recent.insert(key, timestamps);
        true
    }

    fn evict_for_capacity(&mut self, now: Instant) {
        self.recent.retain(|_, timestamps| {
            prune_timestamps(timestamps, self.window, now);
            !timestamps.is_empty()
        });

        if self.recent.len() < self.max_tracked_ips {
            return;
        }

        if let Some(oldest_ip) = self
            .recent
            .iter()
            .filter_map(|(&ip, timestamps)| timestamps.back().copied().map(|last| (ip, last)))
            .min_by_key(|&(_, last)| last)
            .map(|(ip, _)| ip)
        {
            self.recent.remove(&oldest_ip);
        }
    }
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

fn prune_timestamps(timestamps: &mut VecDeque<Instant>, window: Duration, now: Instant) {
    while let Some(&oldest) = timestamps.front() {
        if now.saturating_duration_since(oldest) >= window {
            timestamps.pop_front();
        } else {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn enforces_per_ip_window_cap_and_recovers_after_expiry() {
        let mut limiter = PerIpAcceptLimiter::new();
        let start = Instant::now();
        let peer = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));

        for step in 0..MAX_ACCEPTS_PER_IP_PER_WINDOW {
            assert!(
                limiter.allow(peer, start + Duration::from_millis(step as u64 * 10)),
                "accept #{step} must be allowed"
            );
        }
        assert!(
            !limiter.allow(peer, start + Duration::from_secs(1)),
            "accept above window cap must be rejected"
        );
        assert!(
            limiter.allow(peer, start + ACCEPT_WINDOW),
            "peer must recover once the oldest timestamp expires"
        );
    }

    #[test]
    fn saturating_one_ip_does_not_affect_other_ips() {
        let mut limiter = PerIpAcceptLimiter::new();
        let now = Instant::now();
        let flooder = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let legitimate = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));

        for _ in 0..MAX_ACCEPTS_PER_IP_PER_WINDOW {
            assert!(limiter.allow(flooder, now));
        }
        assert!(!limiter.allow(flooder, now));
        assert!(limiter.allow(legitimate, now));
    }

    #[test]
    fn ipv4_mapped_ipv6_shares_the_ipv4_bucket() {
        let mut limiter = PerIpAcceptLimiter::with_limits(Duration::from_secs(10), 2, 16);
        let now = Instant::now();
        let v4 = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7));
        let v6_mapped = IpAddr::V6(Ipv4Addr::new(198, 51, 100, 7).to_ipv6_mapped());
        let plain_v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);

        assert!(limiter.allow(v4, now));
        assert!(limiter.allow(v6_mapped, now));
        assert!(!limiter.allow(v4, now));
        assert!(!limiter.allow(v6_mapped, now));
        assert!(limiter.allow(plain_v6, now));
    }

    #[test]
    fn tracked_ip_table_stays_bounded_by_pruning_and_evicting_oldest() {
        let mut limiter = PerIpAcceptLimiter::with_limits(Duration::from_secs(10), 2, 2);
        let start = Instant::now();
        let ip1 = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let ip2 = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));
        let ip3 = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3));

        assert!(limiter.allow(ip1, start));
        assert!(limiter.allow(ip2, start + Duration::from_secs(1)));
        assert!(limiter.allow(ip3, start + Duration::from_secs(2)));
        assert_eq!(limiter.recent.len(), 2);
        assert!(!limiter.recent.contains_key(&ip1));
        assert!(limiter.recent.contains_key(&ip2));
        assert!(limiter.recent.contains_key(&ip3));
    }
}
