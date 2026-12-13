# Corvette NVR

A high-efficiency, security-first **Network Video Recorder (NVR)** and real-time local AI video analytics platform written in **Rust**, designed as an integration-compatible, single-binary re-implementation of [Frigate NVR](https://github.com/blakeblackshear/frigate) (`v0.18.4` parity).

Corvette NVR is engineered to run reliably on **10+ year-old legacy hardware** (pre-AVX2 x86_64, low-RAM SBCs, spinning HDDs) while scaling seamlessly to **modern high-throughput multi-GPU/NPU servers**.

---

## Core Pillars

1. **Elastic Hardware Scaling (Legacy Floor → High-End Ceiling)**
   - **Luma (`Y`-plane) Runtime-SIMD Motion:** Operates directly on decoded `Y`-plane buffers with runtime SIMD dispatch (`SSE2` baseline, `SSE4.2`, `AVX2`, `AVX-512`, `NEON`) — zero mandatory `AVX2`, preventing `SIGILL` on older CPUs.
   - **Adaptive Eco Keyframe Decode:** Idles on keyframe-only (`I`-frame) probing and bursts to full `detect` FPS only on motion or active tracks.
   - **Zero-Cost Disabled Subsystems:** Lazy-loaded AI enrichments (Face, LPR, Audio, Whisper, CLIP, GenAI) consume **0 MB RAM** when disabled, targeting a **< 50 MB idle RSS** baseline on core 4-camera deployments.
   - **High-End Acceleration:** Unlocks `NVDEC`, `QSV`, `VAAPI` (including Intel Battlemage), `VideoToolbox`, `TensorRT` CUDA Graphs, `OpenVINO` NPU, `CoreML`/ANE, and `ROCm` on modern hardware.

2. **Zero-Trust Security by Design**
   - `#![deny(unsafe_code)]` across all domain, security, config, tracking, storage, integration, and API crates (FFI strictly isolated to audited codec/inference adapters).
   - Pure-Rust `rustls` TLS 1.3 transport, authenticated-by-default bootstrap, Argon2id hashing, Passkeys/TOTP MFA, and granular per-camera RBAC.
   - **Zero shell execution:** Eliminates external `go2rtc exec` and raw `ffmpeg` CLI flag injection classes of vulnerabilities.
   - Automatic credential zeroisation (`zeroize`) and URL redaction (`RedactedUrl`) across logs, errors, and APIs.

3. **Single-Binary Native Rust Media Engine**
   - Native RTSP/RTP ingestion (`retina`) with zero-copy `Arc<EncodedPacket>` fan-out to pre-capture ring buffers, direct-to-disk fMP4 segments, MSE/WebRTC/RTSP restreaming, and an embedded React/TypeScript PWA (`rust-embed`).
   - Integration-compatible with **Home Assistant** (MQTT contract + REST/WebSocket APIs) and includes a **Frigate `config.yml` importer**.

4. **Requirements-Driven Behavioural Verification**
   - Every feature requirement (`REQ-*`) is source-controlled in [`docs/requirements/`](docs/requirements/README.md) with Given/When/Then acceptance criteria and verified via `@REQ-*` test annotations.

---

## Quickstart Developer Commands

```bash
# Run formatting, strict clippy, unit/integration tests, supply-chain audit, requirements verification, and CRAP <= 30 gate
just preflight

# Run Change Risk Anti-Patterns (CRAP <= 30.0) analysis
just crap

# Run mutation testing (0 surviving mutants target)
just mutation

# Verify requirements specification and @REQ-* test traceability
just verify-requirements
```

## Documentation

- [Architecture Specification](docs/architecture.md)
- [Requirements Specification & Schema](docs/requirements/README.md)
- [Requirements Traceability Matrix](docs/requirements/traceability-matrix.md)
