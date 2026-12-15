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
