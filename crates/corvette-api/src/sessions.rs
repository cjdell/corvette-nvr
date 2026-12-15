//! Bounded, process-local, revocable administrator sessions. Store digests only.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub(crate) const LIFETIME: Duration = Duration::from_secs(3600);
const CAPACITY: usize = 16;
pub(crate) type DigestId = [u8; 32];

pub(crate) fn digest(token: &str) -> DigestId {
    Sha256::digest(token.as_bytes()).into()
}

#[derive(Default)]
pub(crate) struct Sessions(VecDeque<(DigestId, Instant)>);

impl Sessions {
    pub(crate) fn issue(&mut self, now: Instant) -> Result<Zeroizing<String>, getrandom::Error> {
        let mut random = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *random)?;
        let token = Zeroizing::new(URL_SAFE_NO_PAD.encode(random.as_slice()));
        if self.0.len() == CAPACITY {
            self.0.pop_front();
        }
        self.0.push_back((digest(&token), now));
        Ok(token)
    }

    pub(crate) fn valid(&self, id: DigestId, now: Instant) -> bool {
        self.0
            .iter()
            .any(|(saved, created)| *saved == id && now.duration_since(*created) < LIFETIME)
    }

    pub(crate) fn revoke(&mut self, id: DigestId) {
        self.0.retain(|(saved, _)| *saved != id);
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    // @REQ-SEC-004
    #[test]
    fn only_live_sessions_are_accepted_and_logout_is_individual() {
        let mut sessions = Sessions::default();
        let now = Instant::now();
        let ids: Vec<_> = (0..16)
            .map(|_| digest(&sessions.issue(now).expect("entropy")))
            .collect();
        for id in &ids {
            assert!(sessions.valid(*id, now + Duration::from_secs(3599)));
        }
        assert!(!sessions.valid(ids[1], now + Duration::from_secs(3600)));
        let next = digest(&sessions.issue(now).expect("entropy"));
        assert!(!sessions.valid(ids[0], now));
        assert!(sessions.valid(ids[1], now));
        sessions.revoke(ids[1]);
        assert!(!sessions.valid(ids[1], now));
        assert!(sessions.valid(next, now));
        assert!(!sessions.valid(digest("forged"), now));
        assert!(!Sessions::default().valid(next, now));
    }
}
