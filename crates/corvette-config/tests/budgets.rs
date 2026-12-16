//! Native and Frigate configuration share the same decoding limits.
use corvette_config::{ConfigError, CorvetteConfig, MapSecretResolver, import_frigate_yaml};
use corvette_domain::HardwareTier;

const LIMIT: usize = 1_048_576;

fn parse_both(input: &str) -> [Result<(), ConfigError>; 2] {
    [
        CorvetteConfig::from_yaml_str(input).map(drop),
        import_frigate_yaml(input, HardwareTier::Balanced).map(drop),
    ]
}

// @REQ-SEC-009
#[test]
fn parser_contract_yaml_exact_bytes_and_multibyte_overflow() {
    let mut input = String::from("cameras: {}\n#");
    input.push_str(&"x".repeat(LIMIT - input.len() - 2));
    input.push('é');
    assert!(parse_both(&input).iter().all(Result::is_ok));
    input.push('x');
    for result in parse_both(&input) {
        assert!(matches!(result, Err(ConfigError::TooLarge)));
    }
}

// @REQ-SEC-009
#[test]
fn parser_contract_yaml_depth_includes_unknown_fields_not_quoted_brackets() {
    let brackets = "[".repeat(40) + &"]".repeat(40);
    let quoted = format!("cameras: {{}}\nnotes: '{brackets}'");
    assert!(parse_both(&quoted).iter().all(Result::is_ok));
    let flow = format!("cameras: {{}}\nnotes: {brackets}");
    let mut block = String::from("cameras: {}\n");
    for depth in 0..40 {
        block.push_str(&format!("{}notes:\n", "  ".repeat(depth)));
    }
    for input in [block, flow] {
        for result in parse_both(&input) {
            assert!(matches!(result, Err(ConfigError::Yaml(_))));
        }
    }
}

// @REQ-SEC-009
#[test]
fn parser_contract_template_stops_before_resolving_later_placeholders() {
    let resolver = MapSecretResolver::new([("FRIGATE_TEST".into(), "x".repeat(LIMIT / 2))].into());
    let expanded = "cameras: {}\n#${FRIGATE_TEST}${FRIGATE_TEST}${FRIGATE_MISSING}";
    let raw = format!("#${{FRIGATE_MISSING}}{}", "x".repeat(LIMIT));
    for input in [&raw[..], expanded] {
        assert!(matches!(
            CorvetteConfig::from_yaml_template(input, &resolver),
            Err(ConfigError::TooLarge)
        ));
    }
}

// @REQ-SEC-009
#[test]
fn parser_contract_yaml_aliases_and_document_count() {
    // Keep the alias-to-anchor ratio below the parser's independent ratio limit.
    let mut yaml = String::from("cameras: {}\nlabels:\n");
    for i in 0..32 {
        yaml.push_str(&format!("  - &name{i} door\n"));
    }
    for i in 0..32 {
        yaml.push_str(&format!("  - *name{i}\n").repeat(8));
    }
    for result in parse_both(&yaml) {
        assert!(result.is_ok(), "{result:?}");
    }
    yaml.push_str("  - *name0\n");
    for input in [yaml.as_str(), "cameras: {}\n---\ncameras: {}"] {
        for result in parse_both(input) {
            assert!(matches!(result, Err(ConfigError::Yaml(_))));
        }
    }
}
