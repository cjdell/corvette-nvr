//! Bounded, process-local, revocable user sessions. Store digests only.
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
pub(crate) struct Sessions(VecDeque<(DigestId, Instant, String)>);

impl Sessions {
    pub(crate) fn issue(
        &mut self,
        now: Instant,
        user: String,
    ) -> Result<Zeroizing<String>, getrandom::Error> {
        let mut random = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *random)?;
        let token = Zeroizing::new(URL_SAFE_NO_PAD.encode(random.as_slice()));
        if self.0.len() == CAPACITY {
            self.0.pop_front();
        }
        self.0.push_back((digest(&token), now, user));
        Ok(token)
    }

    pub(crate) fn owner(&self, id: DigestId, now: Instant) -> Option<&str> {
        self.0
            .iter()
            .find(|(saved, created, _)| *saved == id && now.duration_since(*created) < LIFETIME)
            .map(|(_, _, name)| name.as_str())
    }

    pub(crate) fn revoke(&mut self, id: DigestId) {
        self.0.retain(|(saved, ..)| *saved != id);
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
            .map(|_| digest(&sessions.issue(now, "guest".into()).expect("entropy")))
            .collect();
        for id in &ids {
            assert_eq!(
                sessions.owner(*id, now + Duration::from_secs(3599)),
                Some("guest")
            );
        }
        assert!(
            sessions
                .owner(ids[1], now + Duration::from_secs(3600))
                .is_none()
        );
        let next = digest(&sessions.issue(now, "admin".into()).expect("entropy"));
        assert!(sessions.owner(ids[0], now).is_none());
        assert_eq!(sessions.owner(ids[1], now), Some("guest"));
        sessions.revoke(ids[1]);
        assert!(sessions.owner(ids[1], now).is_none());
        assert_eq!(sessions.owner(next, now), Some("admin"));
        assert!(sessions.owner(digest("forged"), now).is_none());
        assert!(Sessions::default().owner(next, now).is_none());
    }
}
