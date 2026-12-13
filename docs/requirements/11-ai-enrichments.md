# EPIC-11: Real-Time & Post-Event AI Enrichments (Lazy-Loaded)

- **Domain Label:** `domain:enrichments`
- **Primary Milestone:** `M6`
- **Summary:** Provide lazy-loaded audio event classification, Whisper speech transcription, Face Recognition, Licence Plate Recognition (LPR), bird classification, and local custom classification training.

---

## REQ-ENR-001: Lazy-Loaded Enrichment Supervisor & Priority Queue

- **Priority:** `P1`
- **Milestone:** `M6`
- **Labels:** `domain:enrichments`, `performance`, `compat:legacy-hw`, `scale:high-end`
- **Upstream Reference:** `frigate/data_processing/real_time/` & `frigate/data_processing/post/`
- **Elastic Hardware Behaviour:** Loads enrichment models strictly on first demand and unloads idle models after configurable TTLs on `EcoLegacy` hosts, while pinning weights in GPU/NPU memory on `HighThroughput` hosts.
- **Security Constraints:** Bounds enrichment queue depth to prevent backlog memory exhaustion; enforces model file path confinement.

### Behavioural Acceptance Criteria
- **Given** Face Recognition and LPR are disabled in configuration, **When** objects are tracked, **Then** zero enrichment model weights are loaded into RAM.
- **Given** multiple enrichment jobs arrive concurrently under load, **When** the priority queue fills beyond capacity, **Then** lower-priority post-processing jobs shed cleanly without delaying real-time object tracking.

---

## REQ-ENR-002: YAMNet Audio Event Classification

- **Priority:** `P1`
- **Milestone:** `M6`
- **Labels:** `domain:enrichments`, `compat:frigate`
- **Upstream Reference:** `frigate/events/audio.py` & `docs/docs/configuration/audio_detectors.md`
- **Elastic Hardware Behaviour:** Runs RMS dBFS volume gating before invoking the lightweight YAMNet audio model, skipping inference completely during quiet periods.
- **Security Constraints:** Processes audio buffers strictly in memory; discards raw PCM unless recording audio is explicitly enabled.

### Behavioural Acceptance Criteria
- **Given** a camera audio stream exceeding `min_volume` dBFS, **When** YAMNet classifies a `bark` or `glass_break` above threshold, **Then** an audio event is emitted and linked to the Review workflow.
- **Given** ambient audio below `min_volume` dBFS, **When** the audio gate evaluates the buffer, **Then** YAMNet inference is skipped entirely.

---

## REQ-ENR-003: Real-Time & Post-Event Whisper Speech Transcription

- **Priority:** `P2`
- **Milestone:** `M6`
- **Labels:** `domain:enrichments`, `compat:frigate`
- **Upstream Reference:** `frigate/data_processing/real_time/audio_transcription.py` & `post/audio_transcription.py`
- **Elastic Hardware Behaviour:** Supports tiny/base Whisper models on CPU (`EcoLegacy`) and accelerated larger models on GPU/ANE (`HighThroughput`), triggered only when speech is detected.
- **Security Constraints:** Runs transcription locally by default with zero external audio upload; enforces per-camera RBAC on transcript retrieval.

### Behavioural Acceptance Criteria
- **Given** speech is detected on an audio-enabled camera, **When** Whisper transcription completes, **Then** the transcribed text attaches to the tracked audio/object event metadata and is searchable.
- **Given** audio transcription is disabled for a camera, **When** speech occurs, **Then** no Whisper model is loaded or executed.

---

## REQ-ENR-004: Face Detection, Recognition & Face Library Management

- **Priority:** `P1`
- **Milestone:** `M6`
- **Labels:** `domain:enrichments`, `compat:frigate`, `security`
- **Upstream Reference:** `frigate/data_processing/common/face/` & `frigate/api/classification.py` (`v0.18` candidate rejection)
- **Elastic Hardware Behaviour:** Runs face detection and ArcFace embedding alignment only on confirmed `person` crops meeting `min_area`, keeping CPU/GPU load proportional to people rather than every frame.
- **Security Constraints:** Biometric face embeddings and training images stay strictly local; Face Library CRUD and retroactive reclassification require `admin` role.

### Behavioural Acceptance Criteria
- **Given** a confirmed `person` crop meeting minimum face quality and area thresholds, **When** the face recogniser matches a registered identity above confidence threshold, **Then** the tracked object updates its `sub_label` and confidence score.
- **Given** an admin adds or corrects face examples in the Face Library and triggers reclassification, **When** the job completes, **Then** updated embeddings are indexed and historical candidates are reclassified.

---

## REQ-ENR-005: Licence Plate Recognition (LPR) & OCR

- **Priority:** `P1`
- **Milestone:** `M6`
- **Labels:** `domain:enrichments`, `compat:frigate`
- **Upstream Reference:** `frigate/data_processing/common/license_plate/` (`v0.17` `small`/`large` OCR & `v0.18` MQTT plate bbox)
- **Elastic Hardware Behaviour:** Executes plate detection and keypoint-rectified OCR (`small` default for CPU/GPU efficiency, `large` optional for multi-line plates) strictly on `car`/`motorcycle` crops.
- **Security Constraints:** Normalises plate strings safely and publishes `recognized_license_plate` + plate bounding box coordinates only to authorised MQTT/WS/API consumers.

### Behavioural Acceptance Criteria
- **Given** a `car` crop containing a visible licence plate, **When** LPR detects and rectifies the plate, **Then** the OCR text and plate bounding box coordinates are attached to the tracked object and published in `tracked_object_update`.
- **Given** a detected plate matches a `known_plates` entry or regex alias, **When** matched, **Then** the friendly `sub_label` is applied to the vehicle event.

---

## REQ-ENR-006: Bird Species Classification & Local Custom Model Training

- **Priority:** `P2`
- **Milestone:** `M6`
- **Labels:** `domain:enrichments`, `compat:frigate`
- **Upstream Reference:** `frigate/data_processing/real_time/bird.py`, `custom_classification.py`, & `v0.17` MobileNetV2 training wizard
- **Elastic Hardware Behaviour:** Supports lightweight MobileNetV2 inference and local transfer-learning (`candle`/`burn`) for State Classification (e.g., gate open/closed) and Object Classification (e.g., specific pet or PPE).
- **Security Constraints:** Training datasets and resulting `.onnx`/`.safetensors` weights are validated and stored strictly inside the confined model/classification directory.

### Behavioural Acceptance Criteria
- **Given** a `bird` detection with bird classification enabled, **When** the classifier exceeds threshold, **Then** the species name is attached as `sub_label`.
- **Given** an admin labels positive/negative ROI or object examples in the Classification Wizard and runs training, **When** training completes, **Then** the resulting MobileNetV2 classifier activates without restarting Corvette NVR.
