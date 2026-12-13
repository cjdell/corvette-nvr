# EPIC-13: Camera Control — ONVIF, PTZ & Autotracking

- **Domain Label:** `domain:ptz`
- **Primary Milestone:** `M5`
- **Summary:** Implement native ONVIF profile discovery, PTZ manual/preset/FOV controls, closed-loop object autotracking, and camera movement motion suppression.

---

## REQ-PTZ-001: ONVIF Discovery, Profile Selection & Hot-Reload

- **Priority:** `P1`
- **Milestone:** `M5`
- **Labels:** `domain:ptz`, `compat:frigate`, `security`
- **Upstream Reference:** `frigate/ptz/onvif.py` (`v0.18` ONVIF refactor & profile selection)
- **Elastic Hardware Behaviour:** Uses lightweight async SOAP/HTTP clients with WS-UsernameToken auth, consuming negligible memory when idle.
- **Security Constraints:** Wraps ONVIF credentials in `SecretValue`, enforces SSRF/endpoint validation, and restricts PTZ configuration changes to `admin` users.

### Behavioural Acceptance Criteria
- **Given** an ONVIF-capable camera configured with host, credentials, and optional profile token, **When** Corvette NVR connects, **Then** it discovers supported media profiles, presets, and pan/tilt/zoom capabilities.
- **Given** ONVIF settings are updated in the Settings UI, **When** hot-reload applies, **Then** the ONVIF client re-binds without restarting the NVR.

---

## REQ-PTZ-002: Continuous, Relative, Preset & FOV Click-to-Move PTZ Controls

- **Priority:** `P1`
- **Milestone:** `M5`
- **Labels:** `domain:ptz`, `compat:frigate`
- **Upstream Reference:** `frigate/ptz/onvif.py` & `frigate/comms/mqtt.py` (`frigate/<camera>/ptz`)
- **Elastic Hardware Behaviour:** Dispatches non-blocking PTZ commands over HTTP/REST, WebSocket, and MQTT with calibrated movement timeouts.
- **Security Constraints:** Enforces per-camera PTZ control permissions (`admin` or explicit `ptz` capability) before forwarding commands to the camera.

### Behavioural Acceptance Criteria
- **Given** an authorised user clicks a point in the Live view or sends a `preset_<name>` MQTT command, **When** the PTZ controller processes it, **Then** the camera executes FOV relative move or navigates to the named preset.
- **Given** a `viewer` without PTZ permissions sends a PTZ move command, **When** the API/MQTT handler checks permissions, **Then** the command is rejected.

---

## REQ-PTZ-003: Closed-Loop Object Autotracking & Return-to-Home

- **Priority:** `P2`
- **Milestone:** `M5`
- **Labels:** `domain:ptz`, `compat:frigate`
- **Upstream Reference:** `frigate/ptz/autotrack.py` & `docs/docs/configuration/autotracking.md`
- **Elastic Hardware Behaviour:** Runs a deterministic PID/proportional tracking loop from tracked object bounding-box centres without extra inference models.
- **Security Constraints:** Honours configured `required_zones` and physical pan/tilt limits; returns to `return_preset` after target departure.

### Behavioural Acceptance Criteria
- **Given** autotracking enabled with `track: [person]` and `required_zones: [yard]`, **When** a `person` enters `yard` and moves laterally, **Then** the autotracker issues calibrated pan/tilt/zoom commands to keep the subject centred.
- **Given** the tracked subject disappears past `timeout` seconds, **When** the autotracker resets, **Then** the camera returns to its configured home preset.

---

## REQ-PTZ-004: PTZ Camera Movement Motion Suppression

- **Priority:** `P2`
- **Milestone:** `M5`
- **Labels:** `domain:ptz`, `compat:frigate`, `performance`
- **Upstream Reference:** `frigate/ptz/autotrack.py` (camera movement estimation & motion pause)
- **Elastic Hardware Behaviour:** Uses fast optical-flow / global shift estimation or PTZ motor-active windows to suppress whole-frame motion bursts during camera pans, saving unnecessary object detection cycles on `EcoLegacy` CPUs.
- **Security Constraints:** Ensures stationary recording continues uninterrupted even while motion-triggered inference is temporarily suppressed during PTZ slewing.

### Behavioural Acceptance Criteria
- **Given** a PTZ camera actively slewing between presets or autotracking, **When** whole-frame pixel shift occurs during movement, **Then** false motion-triggered detection bursts are suppressed until the camera settles.
- **Given** the PTZ camera settles at its target position, **When** settling delay elapses, **Then** normal luma motion detection resumes automatically.
