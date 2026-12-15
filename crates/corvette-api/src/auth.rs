//! Deny by default. Only the password exchange is outside session middleware.
use crate::{
    limits::Limits,
    sessions::{self, DigestId, Sessions},
};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Request, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use corvette_security::{SecretValue, admin::Admin};
use serde::Deserialize;
use std::{net::IpAddr, sync::Arc, time::Instant};
use tokio::sync::Mutex;

const ADMIN: &str = "admin";
const COOKIE: &str = "__Host-corvette=";
const DENIED: StatusCode = StatusCode::UNAUTHORIZED;
const BUSY: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

#[derive(Clone)]
struct Auth {
    admin: Option<Arc<Admin>>,
    limits: Arc<Mutex<Limits>>,
    sessions: Arc<Mutex<Sessions>>,
}

pub(crate) fn routes(admin: Option<Admin>) -> Router {
    let auth = Auth::new(admin);
    crate::rest::routes()
        .route(
            "/ws",
            get(crate::ws::upgrade).layer(Extension(Arc::new(tokio::sync::Semaphore::new(32)))),
        )
        .route(
            "/api/profile",
            get(|| async { Json(Profile { username: ADMIN }) }),
        )
        .route("/api/logout", post(logout))
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(middleware::from_fn_with_state(
            auth.clone(),
            require_session,
        ))
        .route("/api/login", post(login).layer(DefaultBodyLimit::max(4096)))
        .with_state(auth)
}

#[derive(serde::Serialize)]
struct Profile {
    username: &'static str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    user: String,
    password: SecretValue,
}

enum Outcome {
    Granted,
    Rejected,
    Throttled(u64),
}

impl Auth {
    fn new(admin: Option<Admin>) -> Self {
        Self {
            admin: admin.map(Arc::new),
            limits: Arc::default(),
            sessions: Arc::default(),
        }
    }

    async fn verify(&self, peer: IpAddr, input: Login) -> Result<Outcome, StatusCode> {
        let admin = self.admin.clone().ok_or(DENIED)?;
        // Hold the sole verification slot through failure accounting, even if the
        // HTTP request is cancelled. Never queue passwords behind other hashes.
        let Ok(mut limits) = self.limits.clone().try_lock_owned() else {
            return Ok(Outcome::Throttled(1));
        };
        let known = input.user == ADMIN;
        let delay = limits.retry(peer, known, Instant::now());
        if delay != 0 {
            return Ok(Outcome::Throttled(delay));
        }
        tokio::task::spawn_blocking(move || {
            // Always verify, including unknown usernames.
            if admin.accepts(&input.password) && known {
                limits.success(peer);
                return Outcome::Granted;
            }
            match limits.failure(peer, known, Instant::now()) {
                0 => Outcome::Rejected,
                seconds => Outcome::Throttled(seconds),
            }
        })
        .await
        .map_err(|_| BUSY)
    }
}

async fn login(
    State(auth): State<Auth>,
    Extension(peer): Extension<IpAddr>,
    body: Result<Json<Login>, JsonRejection>,
) -> Result<Response, StatusCode> {
    // Do not reflect parser diagnostics (which may include user input).
    let Json(input) = body.map_err(|error| error.status())?;
    match auth.verify(peer, input).await? {
        Outcome::Granted => {
            let token = auth
                .sessions
                .lock()
                .await
                .issue(Instant::now())
                .map_err(|_| BUSY)?;
            Ok(set_cookie(&token, sessions::LIFETIME.as_secs()))
        }
        Outcome::Rejected => Err(DENIED),
        Outcome::Throttled(seconds) => {
            tracing::warn!(target:"audit", %peer, retry_seconds=seconds, "login_throttled");
            Ok((
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, seconds.to_string())],
            )
                .into_response())
        }
    }
}

fn set_cookie(token: &str, seconds: u64) -> Response {
    let value =
        format!("{COOKIE}{token}; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age={seconds}");
    let Ok(mut value) = HeaderValue::from_maybe_shared(value) else {
        return BUSY.into_response();
    };
    value.set_sensitive(true);
    (
        StatusCode::NO_CONTENT,
        [
            (header::SET_COOKIE, value),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
    )
        .into_response()
}

fn session_id(headers: &HeaderMap) -> Option<DigestId> {
    let mut tokens = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|line| line.split(';'))
        .filter_map(|kv| kv.trim().strip_prefix(COOKIE));
    let token = tokens.next()?;
    tokens.next().is_none().then(|| sessions::digest(token))
}

#[derive(Clone)]
pub(crate) struct Session {
    id: DigestId,
    sessions: Arc<Mutex<Sessions>>,
}
impl Session {
    pub(crate) async fn valid(&self) -> bool {
        self.sessions.lock().await.valid(self.id, Instant::now())
    }
}

async fn require_session(
    State(auth): State<Auth>,
    mut request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let id = session_id(request.headers()).ok_or(DENIED)?;
    let session = Session {
        id,
        sessions: auth.sessions,
    };
    if !session.valid().await {
        return Err(DENIED);
    }
    request.headers_mut().remove(header::COOKIE);
    request.extensions_mut().insert(session);
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn logout(Extension(session): Extension<Session>) -> Response {
    session.sessions.lock().await.revoke(session.id);
    set_cookie("", 0)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use corvette_domain::HardwareTier;

    // @REQ-SEC-003
    #[tokio::test]
    async fn busy_verifier_rejects_immediately_instead_of_queuing_passwords() {
        let base = tempfile::tempdir().expect("directory");
        let password = SecretValue::new("fixture password").expect("password");
        Admin::create(base.path(), &password, HardwareTier::EcoLegacy).expect("admin");
        let auth = Auth::new(Admin::load(base.path()).expect("verifier"));
        let _held = auth.limits.lock().await;
        let result = auth
            .verify(
                [127, 0, 0, 1].into(),
                Login {
                    user: ADMIN.into(),
                    password,
                },
            )
            .await;
        assert!(matches!(result, Ok(Outcome::Throttled(1))));
    }

    // @REQ-SEC-005
    #[test]
    fn session_headers_are_sensitive() {
        let response = set_cookie("not-for-debug", 3600);
        let header = &response.headers()[header::SET_COOKIE];
        assert!(header.is_sensitive());
        assert!(!format!("{header:?}").contains("not-for-debug"));
    }
}
