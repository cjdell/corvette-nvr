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

/// One administrator, plus independent peer penalties (including unknown users).
#[derive(Default)]
pub(crate) struct Limits {
    peers: HashMap<IpAddr, Failure>,
    admin: Option<Failure>,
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

    pub(crate) fn retry(&mut self, peer: IpAddr, admin: bool, now: Instant) -> u64 {
        if !self.has_slot(peer, now) {
            return 64;
        }
        self.delay(peer, admin, now)
    }

    fn delay(&self, peer: IpAddr, admin: bool, now: Instant) -> u64 {
        let ip = self.peers.get(&peer).map_or(0, |p| p.retry(now));
        let account = self
            .admin
            .as_ref()
            .filter(|_| admin)
            .map_or(0, |p| p.retry(now));
        ip.max(account)
    }

    pub(crate) fn failure(&mut self, peer: IpAddr, admin: bool, now: Instant) -> u64 {
        if !self.has_slot(peer, now) {
            return 64;
        }
        if admin {
            self.admin = Some(strike(self.admin.as_ref(), now));
        }
        self.peers.insert(peer, strike(self.peers.get(&peer), now));
        self.delay(peer, admin, now)
    }

    pub(crate) fn success(&mut self, peer: IpAddr) {
        self.admin = None;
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
            assert_eq!(limits.retry(ip(1), true, now), 0);
            assert_eq!(limits.failure(ip(1), true, now), delay);
            assert_eq!(limits.retry(ip(2), true, now), delay);
            assert_eq!(limits.retry(ip(1), false, now), delay);
            assert_eq!(limits.retry(ip(2), false, now), 0);
            now += Duration::from_secs(delay);
        }
        // Reset only after 15 minutes of inactivity.
        now += Duration::from_secs(835);
        assert_eq!(limits.failure(ip(1), true, now), 64);
        now += Duration::from_secs(900);
        assert_eq!(limits.failure(ip(1), true, now), 0);
        for _ in 0..4 {
            limits.failure(ip(1), true, now);
        }
        assert_eq!(limits.retry(ip(1), true, now), 1);
        limits.success(ip(1));
        assert_eq!(limits.retry(ip(1), true, now), 0);
        for _ in 0..5 {
            limits.failure(ip(1), false, now);
        }
        assert_eq!(limits.retry(ip(2), true, now), 0);
        assert_eq!(limits.retry(ip(1), true, now), 1);
        limits.success(ip(2));
        assert_eq!(limits.retry(ip(1), true, now), 1);
    }

    #[test]
    fn bounded_peer_table_preserves_existing_penalties_until_expiry() {
        let now = Instant::now();
        let mut limits = Limits::default();
        for n in 0..=255 {
            assert_eq!(limits.failure(ip(n), false, now), 0);
        }
        let extra = [127, 0, 1, 1].into();
        assert_eq!(limits.retry(extra, false, now), 64);
        assert_eq!(limits.retry(ip(5), false, now), 0);
        assert_eq!(limits.failure(extra, false, now), 64);
        assert_eq!(limits.failure(ip(5), false, now), 0);
        assert_eq!(limits.retry(extra, true, now + IDLE), 0);
        assert_eq!(limits.failure(extra, false, now + IDLE), 0);
    }
}
