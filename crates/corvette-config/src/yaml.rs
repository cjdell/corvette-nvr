//! One resource policy for native, imported and expanded YAML.
use crate::ConfigError;
use std::{
    io::{self, Read},
    path::Path,
};

/// Maximum UTF-8 bytes per source document and per expanded configuration.
pub const MAX_CONFIG_BYTES: usize = 1_048_576;

pub(crate) fn check_size(size: usize) -> Result<(), ConfigError> {
    if size > MAX_CONFIG_BYTES {
        return Err(ConfigError::TooLarge);
    }
    Ok(())
}

/// Read at most one byte beyond the limit, even if a file grows while being read.
pub fn read_config_text(path: impl AsRef<Path>) -> io::Result<String> {
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(MAX_CONFIG_BYTES as u64 + 1)
        .read_to_string(&mut text)?;
    check_size(text.len()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(text)
}

pub(crate) fn parse<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, ConfigError> {
    check_size(text.len())?;
    let options = serde_saphyr::options! {
        with_snippet: false,
        budget: serde_saphyr::budget! {
            max_depth: 32,
            flow_nesting_limit: 32,
            max_documents: 1,
            max_events: 65_536,
            max_nodes: 32_768,
            max_total_scalar_bytes: MAX_CONFIG_BYTES,
            max_aliases: 256,
            max_anchors: 256,
            max_recorded_anchor_events: 8_192,
            max_recorded_anchor_bytes: MAX_CONFIG_BYTES,
            max_merge_keys: 256,
        },
    };
    Ok(serde_saphyr::from_str_with_options(text, options)?)
}
