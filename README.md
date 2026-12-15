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

## Record an RTSP camera

Save a `config.yml` beside the directory where you want recordings. Replace the
example LAN address and stream path. Supply `CORVETTE_CAMERA_PASSWORD` through
the environment or a file of that name under `/run/secrets`.

```yaml
storage:
  directory: recordings
  queue_packets: 32
  segment_seconds: 10
cameras:
  driveway:
    record: {enabled: true, continuous_days: 3}
    streams:
      - url: 'rtsp://camera:${CORVETTE_CAMERA_PASSWORD}@192.168.1.20:554/stream1'
        roles: [record]
```

```bash
cargo run --release --bin corvette-nvr -- serve config.yml
```

Use a trusted network: this version records video over plain RTSP/TCP, not
RTSPS. Use H.264 or H.265 without reordered frames. No external media process is
required. Recording needs one distinct `record` URL per enabled camera and
positive continuous retention. Detect-only streams stay idle. This example starts
no web listener or analytics.

`storage` is optional; the example shows the defaults. Use a directory beneath
the config directory, 1–128 queued packets per camera and a target of 1–60
seconds per segment. An exclusive writer stores fMP4 files per camera and a
shared `index.sqlite` there. Unprotected footage expires by policy; on Unix,
free space below 256 MiB also triggers emergency cleanup towards 512 MiB free.
Stop with Ctrl-C or SIGTERM on Unix. A timed-out or failed flush exits nonzero.

## Optional loopback HTTPS

To enable the transport, add this top-level section to `config.yml`:

```yaml
https:
  port: 8971
  certificate: tls/chain.pem
  private_key: tls/key.pem
```

`serve` binds **127.0.0.1 only**, with TLS 1.3 or 1.2 and no plaintext port.
Until authentication is implemented, the Axum fallback returns **401**; there
is no public configuration, camera endpoint or dashboard. This listener does
not encrypt the separate RTSP camera connection.

Use regular files smaller than 1 MiB each beneath the configuration directory.
Supply the PEM chain leaf first and the matching unencrypted PEM key. Restrict
key and directory permissions to the NVR operator. `validate-config` checks the
schema; `serve` checks the files and fails startup on an invalid identity or a
port conflict. Clients must trust the issuing CA and verify the hostname.

For renewal, stage complete files and rename them into place. The NVR checks the
certificate chain every 500 ms, reading the key only when the chain changes.
A missing, unreadable or mismatched replacement leaves the previous identity
active and is retried. New connections use the replacement once loaded;
established connections and recording sessions continue. Restart to change the
port or file paths.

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
