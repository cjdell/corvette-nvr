//! Rate limits use the socket peer, never client-controlled forwarding headers.
use std::{
    collections::HashMap,
    net::IpAddr,
    time::{Duration, Instant},
};

const IDLE: Duration = Duration::from_secs(900);
const MAX_PEERS: usize = 256;

struct Failure {
    count: u8,
    last: Instant,
}

impl Failure {
    fn current(&self, now: Instant) -> bool {
        now.duration_since(self.last) < IDLE
    }

    fn retry(&self, now: Instant) -> u64 {
        let delay: u64 = match self.count {
            0..=4 => 0,
            5 => 1,
            6 => 2,
            7 => 4,
            8 => 8,
            9 => 16,
            10 => 32,
            _ => 64,
        };
        delay.saturating_sub(now.duration_since(self.last).as_secs())
    }
}

/// Per-configured-account penalties, plus independent peer penalties (including unknown users).
#[derive(Default)]
pub(crate) struct Limits {
    peers: HashMap<IpAddr, Failure>,
    accounts: HashMap<String, Failure>,
}

fn strike(previous: Option<&Failure>, now: Instant) -> Failure {
    let count = previous
        .filter(|p| p.current(now))
        .map_or(1, |p| p.count.saturating_add(1));
    Failure { count, last: now }
}

impl Limits {
    fn has_slot(&mut self, peer: IpAddr, now: Instant) -> bool {
        self.peers.retain(|_, p| p.current(now));
        self.peers.len() < MAX_PEERS || self.peers.contains_key(&peer)
    }

    pub(crate) fn retry(&mut self, peer: IpAddr, user: Option<&str>, now: Instant) -> u64 {
        if !self.has_slot(peer, now) {
            return 64;
        }
        self.delay(peer, user, now)
    }

    fn delay(&self, peer: IpAddr, user: Option<&str>, now: Instant) -> u64 {
        let ip = self.peers.get(&peer).map_or(0, |p| p.retry(now));
        let account = user
            .and_then(|u| self.accounts.get(u))
            .map_or(0, |p| p.retry(now));
        ip.max(account)
    }

    pub(crate) fn failure(&mut self, peer: IpAddr, user: Option<&str>, now: Instant) -> u64 {
        if !self.has_slot(peer, now) {
            return 64;
        }
        if let Some(name) = user {
            self.accounts
                .insert(name.to_owned(), strike(self.accounts.get(name), now));
        }
        self.peers.insert(peer, strike(self.peers.get(&peer), now));
        self.delay(peer, user, now)
    }

    pub(crate) fn success(&mut self, peer: IpAddr, name: &str) {
        self.accounts.remove(name);
        self.peers.remove(&peer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ip(n: u8) -> IpAddr {
        [127, 0, 0, n].into()
    }

    // @REQ-SEC-003
    #[test]
    fn penalties_are_independent_exponential_and_expire() {
        let mut now = Instant::now();
        let mut limits = Limits::default();
        for delay in [0, 0, 0, 0, 1, 2, 4, 8, 16, 32, 64, 64] {
            assert_eq!(limits.retry(ip(1), Some("admin"), now), 0);
            assert_eq!(limits.failure(ip(1), Some("admin"), now), delay);
            assert_eq!(limits.retry(ip(2), Some("admin"), now), delay);
            assert_eq!(limits.retry(ip(1), None, now), delay);
            assert_eq!(limits.retry(ip(2), None, now), 0);
            now += Duration::from_secs(delay);
        }
        // Reset only after 15 minutes of inactivity.
        now += Duration::from_secs(835);
        assert_eq!(limits.failure(ip(1), Some("admin"), now), 64);
        now += Duration::from_secs(900);
        assert_eq!(limits.failure(ip(1), Some("admin"), now), 0);
        for _ in 0..4 {
            limits.failure(ip(1), Some("admin"), now);
        }
        assert_eq!(limits.retry(ip(1), Some("admin"), now), 1);
        limits.success(ip(1), "admin");
        assert_eq!(limits.retry(ip(1), Some("admin"), now), 0);
        for _ in 0..5 {
            limits.failure(ip(1), None, now);
        }
        assert_eq!(limits.retry(ip(2), Some("admin"), now), 0);
        assert_eq!(limits.retry(ip(1), Some("admin"), now), 1);
        limits.success(ip(2), "admin");
        assert_eq!(limits.retry(ip(1), Some("admin"), now), 1);
    }

    // @REQ-SEC-003 @REQ-SEC-006
    #[test]
    fn a_success_clears_only_its_own_account_penalty() {
        let mut limits = Limits::default();
        let now = Instant::now();
        for _ in 0..5 {
            limits.failure(ip(1), Some("guest"), now);
        }
        assert_eq!(limits.retry(ip(2), Some("admin"), now), 0);
        assert_eq!(limits.retry(ip(1), Some("admin"), now), 1);
        limits.success(ip(2), "admin");
        assert_eq!(limits.retry(ip(2), Some("guest"), now), 1);
        limits.success(ip(2), "guest");
        assert_eq!(limits.retry(ip(2), Some("guest"), now), 0);
    }

    #[test]
    fn bounded_peer_table_preserves_existing_penalties_until_expiry() {
        let now = Instant::now();
        let mut limits = Limits::default();
        for n in 0..=255 {
            assert_eq!(limits.failure(ip(n), None, now), 0);
        }
        let extra = [127, 0, 1, 1].into();
        assert_eq!(limits.retry(extra, None, now), 64);
        assert_eq!(limits.retry(ip(5), None, now), 0);
        assert_eq!(limits.failure(extra, None, now), 64);
        assert_eq!(limits.failure(ip(5), None, now), 0);
        assert_eq!(limits.retry(extra, Some("admin"), now + IDLE), 0);
        assert_eq!(limits.failure(extra, None, now + IDLE), 0);
    }
}
