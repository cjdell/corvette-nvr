# EPIC-12: Semantic Search, Vector Store & Multi-Provider GenAI / Agentic Chat

- **Domain Label:** `domain:genai`
- **Primary Milestone:** `M7`
- **Summary:** Power local/remote CLIP semantic embeddings in `sqlite-vec`, natural-language search, Semantic Triggers, role-routed multi-provider GenAI, VLM live watch, and tool-calling Agentic Chat.

---

## REQ-GAI-001: Multimodal CLIP & Remote Embeddings in `sqlite-vec`

- **Priority:** `P1`
- **Milestone:** `M7`
- **Labels:** `domain:genai`, `compat:frigate`, `performance`
- **Upstream Reference:** `frigate/embeddings/` & `frigate/db/sqlitevecq.py` (`v0.18` remote embeddings)
- **Elastic Hardware Behaviour:** Supports local Jina CLIP v1/v2 ONNX embeddings on capable hosts or offloading embeddings to a configured remote GenAI provider on `EcoLegacy` hosts with low RAM.
- **Security Constraints:** Validates vector dimensions and enforces SSRF + TLS verification when calling remote embedding endpoints.

### Behavioural Acceptance Criteria
- **Given** semantic search enabled with either local CLIP or a remote embedding provider, **When** a tracked object completes, **Then** its image embedding and optional description embedding are indexed in `sqlite-vec`.
- **Given** semantic search is disabled, **When** objects complete, **Then** zero CLIP model memory is allocated and zero embedding rows are written.

---

## REQ-GAI-002: Natural-Language Text & Image Similarity Search

- **Priority:** `P1`
- **Milestone:** `M7`
- **Labels:** `domain:genai`, `compat:frigate`
- **Upstream Reference:** `frigate/api/event.py` (`GET /api/events/search`) & `web/src/pages/Explore.tsx`
- **Elastic Hardware Behaviour:** Executes cosine-similarity `sqlite-vec` queries combined with indexed SQLite metadata filters (`camera`, `label`, `zone`, `time_range`) in milliseconds.
- **Security Constraints:** Enforces per-camera RBAC filtering on vector search results so unauthorised cameras never leak in Explore or similarity results.

### Behavioural Acceptance Criteria
- **Given** indexed tracked objects in `sqlite-vec`, **When** a user submits a text query (e.g. `"delivery driver with brown box"`) or an exemplar event ID, **Then** matching events are returned ranked by combined semantic and metadata relevance.
- **Given** a `viewer` restricted to `front_door`, **When** they run a semantic search, **Then** embeddings belonging to restricted cameras are excluded from results.

---

## REQ-GAI-003: Semantic Triggers

- **Priority:** `P2`
- **Milestone:** `M7`
- **Labels:** `domain:genai`, `compat:frigate`
- **Upstream Reference:** `frigate/data_processing/post/semantic_trigger.py` (`v0.17` Semantic Triggers)
- **Elastic Hardware Behaviour:** Evaluates cosine similarity between incoming tracked-object embeddings and small precomputed trigger vectors in microseconds.
- **Security Constraints:** Validates trigger similarity thresholds (`0.0..=1.0`) and restricts trigger CRUD to `admin` users.

### Behavioural Acceptance Criteria
- **Given** a Semantic Trigger configured on `driveway` matching `"person carrying ladder"` with threshold `0.78`, **When** a tracked object exceeds `0.78` similarity, **Then** the configured action (alert promotion / notification / MQTT trigger) fires.
- **Given** a tracked object scores below the configured trigger threshold, **When** evaluated, **Then** no trigger action fires.

---

## REQ-GAI-004: Role-Routed Multi-Provider GenAI Gateway

- **Priority:** `P1`
- **Milestone:** `M7`
- **Labels:** `domain:genai`, `compat:frigate`, `security`
- **Upstream Reference:** `frigate/genai/manager.py` & `frigate/genai/plugins/` (`v0.18` `openai`, `gemini`, `ollama`, `azure-openai`, `llama.cpp`)
- **Elastic Hardware Behaviour:** Routes distinct GenAI roles (`object_description`, `review_summary`, `embeddings`, `chat`, `vlm_watch`) to local (`ollama`/`llama.cpp`) or cloud providers without loading local LLMs inside the NVR process.
- **Security Constraints:** Wraps all provider API keys in `SecretValue`, validates base URLs with the SSRF guard, and logs outbound data transmission clearly per provider.

### Behavioural Acceptance Criteria
- **Given** multiple GenAI providers configured with distinct role mappings, **When** an object description or chat request executes, **Then** the gateway routes the request to the provider assigned to that role.
- **Given** a provider API key in configuration, **When** configs or errors are serialised to logs or UI, **Then** the API key is always redacted.

---

## REQ-GAI-005: Automated Object Descriptions, Review Summaries & VLM Watch

- **Priority:** `P2`
- **Milestone:** `M7`
- **Labels:** `domain:genai`, `compat:frigate`
- **Upstream Reference:** `frigate/data_processing/post/object_descriptions.py`, `review_descriptions.py`, & `frigate/jobs/vlm_watch.py`
- **Elastic Hardware Behaviour:** Rate-limits VLM image submissions using configurable cooldowns and frame caps so cloud bills and local GPU queues stay bounded.
- **Security Constraints:** Sanitises model-generated text before rendering in UI/MQTT and enforces explicit opt-in per camera before sending frames to external providers.

### Behavioural Acceptance Criteria
- **Given** `objects.genai` enabled on `front_porch`, **When** a tracked `person` completes or triggers an update, **Then** the configured VLM produces a concise description stored on the event record.
- **Given** a VLM watch job started on a camera, **When** the watch condition triggers or the user/timeout stops it, **Then** the loop terminates cleanly and emits a structured notification.

---

## REQ-GAI-006: Streaming Tool-Calling Agentic Chat Assistant

- **Priority:** `P2`
- **Milestone:** `M7`
- **Labels:** `domain:genai`, `compat:frigate`, `security`
- **Upstream Reference:** `frigate/api/chat.py` & `web/src/pages/Chat.tsx` (`v0.18` Agentic Chat)
- **Elastic Hardware Behaviour:** Streams SSE/WebSocket token chunks and tool-call progress asynchronously without blocking video or detection tasks.
- **Security Constraints:** Every tool invoked by the LLM (`search_events`, `semantic_search`, `live_context`, `toggle_feature`, `start_vlm_watch`, `recap`) executes strictly under the authenticated caller's RBAC permissions!

### Behavioural Acceptance Criteria
- **Given** an authenticated user asking `"Were any parcels delivered at the front door today?"`, **When** the Chat agent runs, **Then** it streams tool-call invocations, queries authorised events/semantic search, and returns linked event cards.
- **Given** a `viewer` without permission to `garage` or feature-toggle privileges, **When** the LLM attempts a tool call targeting `garage` or toggling detection, **Then** the tool executor enforces RBAC and denies the unauthorised action.
