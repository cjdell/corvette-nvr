# EPIC-10: Review Workflow — Alerts, Detections & Triage

- **Domain Label:** `domain:review`
- **Primary Milestone:** `M3`
- **Summary:** Aggregate overlapping tracked objects, zones, and audio events into Alert, Detection, and Motion review items with state management, bulk triage, and threat summaries.

---

## REQ-REV-001: Two-Tier Severity Classification Engine (`Alert`, `Detection`, `Motion`)

- **Priority:** `P0`
- **Milestone:** `M3`
- **Labels:** `domain:review`, `compat:frigate`
- **Upstream Reference:** `frigate/review/severity.py` & `frigate/config/camera/review.py`
- **Elastic Hardware Behaviour:** Evaluates severity rules purely in memory against domain events with negligible CPU cost.
- **Security Constraints:** Enforces per-camera RBAC when querying or mutating review items.

### Behavioural Acceptance Criteria
- **Given** a camera configured with `alerts.labels: [person]` in `required_zones: [front_porch]` and `detections.labels: [car]`, **When** a `person` enters `front_porch`, **Then** the review item is classified as `Alert`; when a `car` appears outside `front_porch`, it is classified as `Detection`.
- **Given** an `Alert` review item is also matched by a `Detection` object during the same window, **When** severity is resolved, **Then** the higher severity (`Alert`) wins.

---

## REQ-REV-002: Temporal Multi-Object & Multi-Zone Review Aggregation

- **Priority:** `P0`
- **Milestone:** `M3`
- **Labels:** `domain:review`, `compat:frigate`
- **Upstream Reference:** `frigate/review/maintainer.py` & `frigate/review/review.py`
- **Elastic Hardware Behaviour:** Maintains a single active review state machine per camera in memory, batching DB updates rather than creating noisy duplicate rows per frame.
- **Security Constraints:** Validates clip start/end bounds and prevents unbounded review duration growth via configurable segment timeouts.

### Behavioural Acceptance Criteria
- **Given** a `person` and a `dog` appear within overlapping timestamps on `driveway`, **When** the review maintainer aggregates activity, **Then** both tracked objects are grouped into one cohesive review item spanning the combined `[start_time, end_time]` window.
- **Given** an active review item ends and no new objects appear past the cooldown window, **When** finalised, **Then** a `review` completion event is published to MQTT and WebSockets.

---

## REQ-REV-003: Review Inbox State Workflow, Filtering & Bulk Actions

- **Priority:** `P1`
- **Milestone:** `M3`
- **Labels:** `domain:review`, `compat:frigate`
- **Upstream Reference:** `frigate/api/review.py` & `web/src/pages/Events.tsx`
- **Elastic Hardware Behaviour:** Uses indexed SQLite queries on `(camera, severity, start_time, has_been_reviewed)` so inbox pagination stays instant on large databases.
- **Security Constraints:** Restricts `has_been_reviewed` mutations and bulk deletions to authorised roles with per-camera ACL checks.

### Behavioural Acceptance Criteria
- **Given** a user filters the Review API by `cameras`, `severity=alert`, `reviewed=false`, and a time range, **When** queried, **Then** matching review items are returned in reverse chronological order with associated object/zone metadata.
- **Given** a user selects multiple review items and marks them reviewed or triggers single-click export, **When** submitted, **Then** all authorised items update atomically and broadcast state updates over WebSocket.

---

## REQ-REV-004: Threat-Level Annotation & GenAI Review Summary Hooks

- **Priority:** `P2`
- **Milestone:** `M7`
- **Labels:** `domain:review`, `compat:frigate`
- **Upstream Reference:** `frigate/data_processing/post/review_annotations.py` & `review_descriptions.py`
- **Elastic Hardware Behaviour:** Dispatches review summary hooks asynchronously only when a GenAI review role is enabled, adding zero overhead otherwise.
- **Security Constraints:** Strips credentials and restricts prompt context strictly to authorised camera metadata.

### Behavioural Acceptance Criteria
- **Given** a GenAI review summary provider is configured, **When** an `Alert` review item completes, **Then** its generated title, description, and threat level attach to the review record and emit an update event.
- **Given** GenAI review summaries are disabled, **When** an `Alert` completes, **Then** no external or local VLM job is queued.
