//! HTTPS is opt-in; the recording-only configuration has no API socket.
#![allow(clippy::expect_used)]
use corvette_config::CorvetteConfig;

// @REQ-SEC-002
#[test]
fn https_requires_an_explicit_port_and_both_paths_and_forbids_address_overrides() {
    for fields in [
        "port: 8971",
        "port: 0, certificate: chain.pem, private_key: key.pem",
        "port: 8971, certificate: chain.pem, private_key: key.pem, listen: '0.0.0.0'",
    ] {
        assert!(
            CorvetteConfig::from_yaml_str(&format!("https: {{{fields}}}")).is_err(),
            "{fields}"
        );
    }
    let config = CorvetteConfig::from_yaml_str(
        "https: {port: 8971, certificate: chain.pem, private_key: key.pem}",
    )
    .expect("valid HTTPS config");
    assert!(config.cameras.is_empty());
    assert!(
        CorvetteConfig::json_schema()["properties"]
            .get("https")
            .is_some()
    );
}

// @REQ-SEC-006
#[test]
fn camera_scope_cannot_silently_expand_on_invalid_input() {
    let parse = |scope: &str| {
        CorvetteConfig::from_yaml_str(&format!(
            "https: {{port: 8971, certificate: chain.pem, private_key: key.pem, allowed_cameras: {scope}}}\ncameras: {{door: {{enabled: false}}}}"
        ))
    };
    for bad in ["null", "[missing]", "['*']", "door"] {
        assert!(parse(bad).is_err(), "{bad}");
    }
    for valid in ["[]", "[door]"] {
        assert!(parse(valid).is_ok(), "{valid}");
    }
}

// @REQ-SEC-006
#[test]
fn viewer_names_are_path_safe_and_every_grant_is_explicit() {
    let parse = |map: &str| {
        CorvetteConfig::from_yaml_str(&format!(
            "https: {{port: 8971, certificate: a, private_key: b, viewers: {map}}}\ncameras: {{door: {{enabled: false}}}}"
        ))
    };
    for bad in [
        "{admin: []}",
        "{Admin: []}",
        "{'../escape': []}",
        "{'': []}",
        "{guest: [missing]}",
        "{guest: null}",
        "{guest: ['*']}",
        "{guest: [], guest: [door]}",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
    assert!(parse("{guest: [], desk_2: [door]}").is_ok());
}
