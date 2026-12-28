use super::*;
use std::cell::Cell;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;

const PASSWORD: &str = "local-fixture credential";

fn bootstrap(config: &Path, password: &str, success: bool) {
    provision(config, None, password, success);
}

fn provision(config: &Path, viewer: Option<&str>, password: &str, success: bool) {
    initialize(
        if viewer.is_some() {
            "init-viewer"
        } else {
            "init-admin"
        },
        config,
        viewer,
        password,
        success,
    );
}

fn initialize(command: &str, config: &Path, viewer: Option<&str>, password: &str, success: bool) {
    // Invalid arguments can cause an immediate exit without reading stdin.
    // Queue the short fixture first so that even those cases have a reader.
    let (reader, mut writer) = std::io::pipe().expect("pipe");
    writeln!(writer, "{password}").expect("password");
    drop(writer);
    let output = binary()
        .arg(command)
        .arg(config)
        .args(viewer)
        .stdin(reader)
        .output()
        .expect("bootstrap exited");
    let logs = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!logs.contains(password));
    assert_eq!(output.status.success(), success, "{logs}");
}

struct Client {
    addr: Cell<SocketAddr>,
    restream: Cell<Option<SocketAddr>>,
    roots: RootCertStore,
}
impl Client {
    async fn start(&self, config: &Path) -> Server {
        let ip = self.addr.get().ip();
        let restream_ip = self.restream.get().map(|addr| addr.ip());
        let roots = self.roots.clone();
        let ports = FixturePorts {
            https: Some(self.addr.get().port()),
            restream: self.restream.get().map(|addr| addr.port()),
        };
        let (server, ports) = Server::start_with_retry(config, ports, move |ports| {
            let roots = roots.clone();
            async move {
                let https_ready = ready(
                    SocketAddr::new(ip, ports.https.expect("HTTPS port")),
                    &roots,
                )
                .await;
                let restream_ready = match (restream_ip, ports.restream) {
                    (Some(ip), Some(port)) => {
                        crate::restream::ready(SocketAddr::new(ip, port), "door").await
                    }
                    _ => true,
                };
                https_ready && restream_ready
            }
        })
        .await;
        self.addr.set(SocketAddr::new(
            self.addr.get().ip(),
            ports.https.expect("HTTPS port"),
        ));
        self.restream.set(ports.restream.map(|port| {
            SocketAddr::new(self.restream.get().expect("restream address").ip(), port)
        }));
        server
    }

    async fn request(&self, path: &str, cookie: &str, body: &str, expected: u16) -> String {
        let mut tls = connect(self.addr.get(), &self.roots, &version::TLS13).await;
        let method = if path == "profile" { "GET" } else { "POST" };
        let req = format!(
            "{method} /api/{path} HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-User: admin\r\nX-Forwarded-For: 203.0.113.42\r\nCookie: {cookie}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        tls.write_all(req.as_bytes()).await.expect("request");
        let mut bytes = Vec::new();
        while !bytes.windows(4).any(|chunk| chunk == b"\r\n\r\n") {
            assert_ne!(tls.read_buf(&mut bytes).await.expect("read"), 0);
        }
        let response = String::from_utf8(bytes).expect("headers");
        assert!(
            response.starts_with(&format!("HTTP/1.1 {expected} ")),
            "unexpected status: {:?}",
            response.lines().next()
        );
        assert!(!response.contains(PASSWORD));
        response
    }

    async fn session(&self) -> String {
        self.sign_in("admin", PASSWORD).await
    }

    async fn sign_in(&self, user: &str, password: &str) -> String {
        let login = self
            .request(
                "login",
                "",
                &serde_json::json!({"user":user,"password":password}).to_string(),
                204,
            )
            .await;
        let issued = login
            .lines()
            .find_map(|l| l.strip_prefix("set-cookie: "))
            .expect("cookie");
        let (cookie, attributes) = issued.split_once(';').expect("cookie attributes");
        assert_eq!(
            attributes,
            " Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=3600"
        );
        assert_eq!(
            cookie
                .strip_prefix("__Host-corvette=")
                .expect("host-only")
                .len(),
            43
        );
        assert!(login.contains("cache-control: no-store"));
        cookie.to_owned()
    }

    async fn login(&self, password: &str, expected: u16) -> String {
        self.request(
            "login",
            "",
            &format!(r#"{{"user":"admin","password":"{password}"}}"#),
            expected,
        )
        .await
    }
}

// @REQ-SEC-003
#[tokio::test]
async fn local_bootstrap_protects_routes_revokes_sessions_and_audits_throttling() {
    let root = tempfile::tempdir().expect("root");
    let dir = root.path();
    let config = dir.join("config.yml");
    let client = fixture(dir, https).await;
    timeout(Duration::from_secs(25), async {
        let fresh = client.start(&config).await;
        client.request("profile", "", "", 401).await;
        client.login(PASSWORD, 401).await;
        fresh.stop(Signal::TERM, true).await;
        bootstrap(&dir.join("missing.yml"), PASSWORD, false);
        bootstrap(&config, "too short", false);
        bootstrap(&config, PASSWORD, true);
        let file = dir.join("admin.phc");
        assert_eq!(
            fs::metadata(&file).expect("file").permissions().mode() & 0o777,
            0o600
        );
        let phc = fs::read_to_string(&file).expect("hash");
        assert!(phc.starts_with("$argon2id$v=19$"));
        assert!(!phc.contains(PASSWORD));
        bootstrap(&config, "second setup refused", false);
        assert_eq!(fs::read_to_string(&file).expect("unchanged"), phc);
        let server = client.start(&config).await;
        client
            .request("profile", "__Host-corvette=fake", "", 401)
            .await;
        client.request("login", "", "{", 400).await;
        client.request("login", "", &" ".repeat(4097), 413).await;
        client
            .request(
                "login",
                "",
                &format!(r#"{{"user":"other","password":"{PASSWORD}"}}"#),
                401,
            )
            .await;
        let cookie = client.session().await;
        client
            .request("profile", &format!("{cookie}; {cookie}"), "", 401)
            .await;
        client.request("profile", &cookie, "", 200).await;
        server.stop(Signal::TERM, true).await;
        let server = client.start(&config).await;
        client.request("profile", &cookie, "", 401).await;
        let fresh_cookie = client.session().await;
        let cookie = fresh_cookie.as_str();
        client
            .request("profile", &format!("other=1; {cookie}"), "", 200)
            .await;
        let logout = client.request("logout", cookie, "", 204).await;
        assert!(logout.contains("Max-Age=0"));
        client.request("profile", cookie, "", 401).await;
        for _ in 0..4 {
            client.login("invalid-password", 401).await;
        }
        let blocked = client.login("invalid-password", 429).await;
        assert!(blocked.contains("retry-after: 1\r\n"));
        client.login(PASSWORD, 429).await;
        let log = server.stop(Signal::TERM, true).await;
        assert!(log.contains("login_throttled"), "{log}");
        assert!(log.contains("127.0.0.1"));
        for secret in [PASSWORD, "invalid-password", cookie, &phc, "203.0.113.42"] {
            assert!(!log.contains(secret));
        }
    })
    .await
    .expect("auth deadline");
}

async fn fixture(dir: &Path, yaml: impl FnOnce(u16) -> String) -> Client {
    let addr = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("port")
        .local_addr()
        .expect("addr");
    let pair = identity();
    fs::write(dir.join("chain.pem"), pair.cert.pem()).expect("cert");
    fs::write(dir.join("key.pem"), pair.signing_key.serialize_pem()).expect("key");
    let text = yaml(addr.port());
    fs::write(dir.join("config.yml"), &text).expect("config");
    let restream = text
        .split_once("restream:")
        .and_then(|(_, section)| section.split_once("port:"))
        .and_then(|(_, port)| {
            port.trim_start()
                .split(|c: char| !c.is_ascii_digit())
                .next()
        })
        .and_then(|port| port.parse().ok())
        .map(|port| SocketAddr::new(addr.ip(), port));
    let mut roots = RootCertStore::empty();
    roots.add(pair.cert.der().clone()).expect("trust fixture");
    Client {
        addr: Cell::new(addr),
        restream: Cell::new(restream),
        roots,
    }
}

#[path = "api.rs"]
mod api;
