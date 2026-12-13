//! Typed configuration, Frigate YAML importer, and Profile override resolution for Corvette NVR.

use std::collections::BTreeMap;

use corvette_domain::{CameraId, DomainError, StreamRole};
use corvette_security::RedactedUrl;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default detection frame rate when omitted.
pub const DEFAULT_DETECT_FPS: u8 = 5;
/// Minimum allowed detection frame rate.
pub const MIN_DETECT_FPS: u8 = 1;
/// Maximum allowed detection frame rate.
pub const MAX_DETECT_FPS: u8 = 60;

/// Configuration parsing and semantic validation errors.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// YAML syntax or deserialisation failure.
    #[error("yaml parse error: {0}")]
    Yaml(#[from] serde_saphyr::Error),
    /// Domain value object validation failed.
    #[error("domain validation error: {0}")]
    Domain(#[from] DomainError),
    /// Camera `detect_fps` out of allowed `1..=60` range.
    #[error("camera '{camera}' has invalid detect_fps {fps} (expected 1..=60)")]
    InvalidDetectFps {
        /// Camera identifier.
        camera: String,
        /// Invalid FPS value.
        fps: u8,
    },
    /// Enabled camera has no configured streams.
    #[error("enabled camera '{0}' must define at least one stream input")]
    MissingStreams(String),
    /// Stream input has no assigned roles.
    #[error("camera '{camera}' stream '{url}' must assign at least one role")]
    MissingRoles {
        /// Camera identifier.
        camera: String,
        /// Redacted stream URL.
        url: String,
    },
    /// Referenced profile was not declared under top-level `profiles`.
    #[error("unknown profile '{0}'")]
    UnknownProfile(String),
    /// Unsafe upstream directive (such as `exec:`) rejected by security policy.
    #[error("unsafe directive in camera '{camera}': {reason}")]
    UnsafeDirective {
        /// Camera identifier.
        camera: String,
        /// Rejection reason.
        reason: String,
    },
}

/// Top-level Corvette NVR configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorvetteConfig {
    /// Named camera configurations keyed by validated camera ID.
    #[serde(default)]
    pub cameras: BTreeMap<String, CameraConfig>,
    /// Declared named profiles.
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileDefinition>,
    /// Currently active profile name, if any.
    #[serde(default)]
    pub active_profile: Option<String>,
}

/// Named profile metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileDefinition {
    /// Optional human-readable profile name.
    #[serde(default)]
    pub friendly_name: Option<String>,
}

/// Per-camera configuration supporting both native `streams` and Frigate `ffmpeg.inputs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraConfig {
    /// Whether the camera is enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Native Corvette stream inputs.
    #[serde(default)]
    pub streams: Vec<StreamInputConfig>,
    /// Optional upstream Frigate `ffmpeg` input block for compatibility import.
    #[serde(default)]
    pub ffmpeg: Option<FrigateFfmpegConfig>,
    /// Target detection FPS (`1..=60`).
    #[serde(default = "default_detect_fps")]
    pub detect_fps: u8,
    /// Whether idle periods decode only keyframes (`I`-frames) to save CPU.
    #[serde(default = "default_true")]
    pub eco_keyframe_idle: bool,
    /// Per-profile overrides for this camera.
    #[serde(default)]
    pub profile_overrides: BTreeMap<String, CameraProfileOverride>,
}

/// Upstream Frigate `ffmpeg` compatibility block.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrigateFfmpegConfig {
    /// Frigate-style `inputs` list.
    #[serde(default)]
    pub inputs: Vec<FrigateFfmpegInput>,
}

/// Upstream Frigate `ffmpeg.inputs` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrigateFfmpegInput {
    /// Stream path/URL.
    pub path: RedactedUrl,
    /// Assigned stream roles.
    #[serde(default)]
    pub roles: Vec<StreamRole>,
}

/// Native stream input definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamInputConfig {
    /// Redacted stream URL.
    pub url: RedactedUrl,
    /// Stream roles (`detect`, `record`, `audio`, `live`).
    pub roles: Vec<StreamRole>,
}

/// Per-camera overrides applied when a named profile is active.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraProfileOverride {
    /// Override camera enabled state.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Override target detection FPS (`1..=60`).
    #[serde(default)]
    pub detect_fps: Option<u8>,
    /// Override Eco keyframe-only idle decoding.
    #[serde(default)]
    pub eco_keyframe_idle: Option<bool>,
}

/// Resolved effective runtime state for a camera after applying any active profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveCameraConfig {
    /// Validated camera identifier.
    pub id: CameraId,
    /// Effective enabled state.
    pub enabled: bool,
    /// Effective stream inputs.
    pub streams: Vec<StreamInputConfig>,
    /// Effective detection FPS.
    pub detect_fps: u8,
    /// Effective Eco keyframe-idle mode.
    pub eco_keyframe_idle: bool,
}

impl CorvetteConfig {
    /// Parses, normalises (importing Frigate `ffmpeg.inputs` if present), and validates YAML.
    pub fn from_yaml_str(yaml: &str) -> Result<Self, ConfigError> {
        let mut cfg: Self = serde_saphyr::from_str(yaml)?;
        cfg.normalise_and_validate()?;
        Ok(cfg)
    }

    /// Resolves the effective camera configuration under the current `active_profile`.
    #[must_use]
    pub fn effective_camera_state(&self, id: &CameraId) -> Option<EffectiveCameraConfig> {
        let cam = self.cameras.get(id.as_str())?;
        let override_cfg = self
            .active_profile
            .as_deref()
            .and_then(|profile| cam.profile_overrides.get(profile));

        Some(EffectiveCameraConfig {
            id: id.clone(),
            enabled: override_cfg.and_then(|o| o.enabled).unwrap_or(cam.enabled),
            streams: cam.streams.clone(),
            detect_fps: override_cfg
                .and_then(|o| o.detect_fps)
                .unwrap_or(cam.detect_fps),
            eco_keyframe_idle: override_cfg
                .and_then(|o| o.eco_keyframe_idle)
                .unwrap_or(cam.eco_keyframe_idle),
        })
    }

    fn normalise_and_validate(&mut self) -> Result<(), ConfigError> {
        if let Some(active) = &self.active_profile
            && !self.profiles.contains_key(active)
        {
            return Err(ConfigError::UnknownProfile(active.clone()));
        }

        for (name, cam) in &mut self.cameras {
            CameraId::new(name)?;
            import_frigate_inputs(name, cam)?;
            validate_camera(name, cam, &self.profiles)?;
        }
        Ok(())
    }
}

fn import_frigate_inputs(name: &str, cam: &mut CameraConfig) -> Result<(), ConfigError> {
    let Some(ffmpeg) = cam.ffmpeg.take() else {
        return Ok(());
    };
    if cam.streams.is_empty() {
        for input in ffmpeg.inputs {
            if input.path.expose_unredacted().starts_with("exec:") {
                return Err(ConfigError::UnsafeDirective {
                    camera: name.to_owned(),
                    reason: "exec: stream sources are forbidden".to_owned(),
                });
            }
            cam.streams.push(StreamInputConfig {
                url: input.path,
                roles: input.roles,
            });
        }
    }
    Ok(())
}

fn validate_camera(
    name: &str,
    cam: &CameraConfig,
    profiles: &BTreeMap<String, ProfileDefinition>,
) -> Result<(), ConfigError> {
    validate_fps(name, cam.detect_fps)?;
    if cam.enabled && cam.streams.is_empty() {
        return Err(ConfigError::MissingStreams(name.to_owned()));
    }
    for stream in &cam.streams {
        if stream.url.expose_unredacted().starts_with("exec:") {
            return Err(ConfigError::UnsafeDirective {
                camera: name.to_owned(),
                reason: "exec: stream sources are forbidden".to_owned(),
            });
        }
        if stream.roles.is_empty() {
            return Err(ConfigError::MissingRoles {
                camera: name.to_owned(),
                url: stream.url.redacted().to_owned(),
            });
        }
    }
    for (profile_name, over) in &cam.profile_overrides {
        if !profiles.contains_key(profile_name) {
            return Err(ConfigError::UnknownProfile(profile_name.clone()));
        }
        if let Some(fps) = over.detect_fps {
            validate_fps(name, fps)?;
        }
    }
    Ok(())
}

fn validate_fps(camera: &str, fps: u8) -> Result<(), ConfigError> {
    if !(MIN_DETECT_FPS..=MAX_DETECT_FPS).contains(&fps) {
        return Err(ConfigError::InvalidDetectFps {
            camera: camera.to_owned(),
            fps,
        });
    }
    Ok(())
}

const fn default_true() -> bool {
    true
}

const fn default_detect_fps() -> u8 {
    DEFAULT_DETECT_FPS
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    // @REQ-CFG-001 @REQ-CFG-005
    #[test]
    fn parses_native_config_and_applies_profile_overrides() {
        let yaml = r#"
active_profile: night
profiles:
  night:
    friendly_name: Night Mode
cameras:
  front_door:
    detect_fps: 5
    eco_keyframe_idle: true
    streams:
      - url: rtsp://admin:secret123@192.168.1.10:554/main
        roles: [record, detect]
    profile_overrides:
      night:
        detect_fps: 10
        eco_keyframe_idle: false
"#;
        let cfg = CorvetteConfig::from_yaml_str(yaml).expect("valid native config");
        assert!(!format!("{cfg:?}").contains("secret123"));

        let id = CameraId::new("front_door").expect("valid id");
        let effective = cfg.effective_camera_state(&id).expect("camera exists");
        assert!(effective.enabled);
        assert_eq!(effective.detect_fps, 10);
        assert!(!effective.eco_keyframe_idle);
        assert_eq!(
            effective.streams[0].url.redacted(),
            "rtsp://***@192.168.1.10:554/main"
        );

        let missing_id = CameraId::new("unknown_cam").expect("valid id");
        assert!(cfg.effective_camera_state(&missing_id).is_none());
    }

    // @REQ-CFG-002
    #[test]
    fn imports_frigate_ffmpeg_inputs_and_rejects_exec_directives() {
        let frigate_yaml = r#"
cameras:
  driveway:
    ffmpeg:
      inputs:
        - path: rtsp://user:pass@10.0.0.5:554/h264
          roles: [detect, record]
"#;
        let cfg = CorvetteConfig::from_yaml_str(frigate_yaml).expect("frigate yaml imports");
        let id = CameraId::new("driveway").expect("valid id");
        let effective = cfg.effective_camera_state(&id).expect("camera exists");
        assert_eq!(effective.streams.len(), 1);
        assert_eq!(effective.detect_fps, DEFAULT_DETECT_FPS);
        assert!(effective.eco_keyframe_idle);

        let unsafe_yaml = r#"
cameras:
  bad_cam:
    ffmpeg:
      inputs:
        - path: exec://bin/sh
          roles: [detect]
"#;
        assert!(matches!(
            CorvetteConfig::from_yaml_str(unsafe_yaml),
            Err(ConfigError::UnsafeDirective { .. })
        ));

        let unsafe_native = r#"
cameras:
  bad_cam:
    streams:
      - url: exec://bin/sh
        roles: [detect]
"#;
        assert!(matches!(
            CorvetteConfig::from_yaml_str(unsafe_native),
            Err(ConfigError::UnsafeDirective { .. })
        ));
    }

    // @REQ-CFG-001 @REQ-CFG-005
    #[test]
    fn rejects_invalid_fps_missing_streams_and_unknown_profiles() {
        let fps_1 = r#"
cameras:
  cam1:
    detect_fps: 1
    streams:
      - url: rtsp://10.0.0.1/s
        roles: [detect]
"#;
        assert!(CorvetteConfig::from_yaml_str(fps_1).is_ok());

        let fps_60 = fps_1.replace("detect_fps: 1", "detect_fps: 60");
        assert!(CorvetteConfig::from_yaml_str(&fps_60).is_ok());

        let fps_0 = fps_1.replace("detect_fps: 1", "detect_fps: 0");
        assert!(matches!(
            CorvetteConfig::from_yaml_str(&fps_0),
            Err(ConfigError::InvalidDetectFps { fps: 0, .. })
        ));

        let fps_61 = fps_1.replace("detect_fps: 1", "detect_fps: 61");
        assert!(matches!(
            CorvetteConfig::from_yaml_str(&fps_61),
            Err(ConfigError::InvalidDetectFps { fps: 61, .. })
        ));

        let missing_streams = r#"
cameras:
  cam1:
    enabled: true
"#;
        assert!(matches!(
            CorvetteConfig::from_yaml_str(missing_streams),
            Err(ConfigError::MissingStreams(_))
        ));

        let unknown_active = r#"
active_profile: missing
cameras: {}
"#;
        assert!(matches!(
            CorvetteConfig::from_yaml_str(unknown_active),
            Err(ConfigError::UnknownProfile(_))
        ));

        let unknown_override = r#"
profiles: {}
cameras:
  cam1:
    streams:
      - url: rtsp://10.0.0.1/s
        roles: [detect]
    profile_overrides:
      ghost:
        detect_fps: 8
"#;
        assert!(matches!(
            CorvetteConfig::from_yaml_str(unknown_override),
            Err(ConfigError::UnknownProfile(_))
        ));
    }
}
