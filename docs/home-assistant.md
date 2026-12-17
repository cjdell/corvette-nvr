# Corvette for Home Assistant — native MQTT v1

**Design, not an installation guide.** [#148](https://github.com/luizbon/corvette-nvr/issues/148)
tracks the separately installable HA custom integration (`custom_components/corvette`).
[#89](https://github.com/luizbon/corvette-nvr/issues/89) tracks the NVR transport.
The alpha.5 NVR can **receive visibility hints only** in this contract. It does
not yet publish status or events. Stable 0.1.2 supports neither direction.

## What the operator configures

In HA, add **Corvette** under Devices & services. The integration uses HA's
configured MQTT integration. No NVR password, HA token, new camera connection,
second broker or generic event forwarder is part of this protocol.

For example, map an outdoor camera's **privacy switch** to the opaque NVR key
`k7`, set which state means private, and enable **stream status** and **motion
started** for the same key. Preview the three resulting topic directions before
saving. The user can then create an HA automation: *When this Corvette camera
reports motion started after sunset, turn on the porch light*. The automation
owns the light action. Neither Corvette nor MQTT needs the light's identity.

- Select an HA device and a specific compatible switch or binary sensor; never
  infer privacy from a device name or a privacy-zone setting. Use registry IDs
  locally so renames survive. A removed source becomes unavailable, not rebound
  by name. Apply inversion only to known binary values.
- Allow receive-only cameras with no local HA source. Each key can independently
  enable input, state and event capabilities, all off initially. Verify both ends
  against the same versioned capability table and fixture examples. No free-form
  topics, templates, service calls, arbitrary entity attributes or `#` listener.
- Use the [existing key grammar and limits](../README.md#read-only-home-assistant-privacy).
  Reserve keys uniquely across NVRs sharing a broker. Reject duplicate keys or
  sources, self-references to Corvette entities, unsupported versions and roles.
  Use stable device and entity IDs based on the entry, key and capability.
  A mapping never enrolls a camera, expands viewer grants or changes a switch.

## Shared wire contract

One exact topic per enabled key and capability. The direction is from the
publisher's perspective. All v1 messages are QoS 0, **not retained**. Never
queue old events for reconnect. Live notifications are best effort, not an audit
log. No discovery broadcast is required. `<key>` below is opaque, not an HA ID.

| Producer → consumer | Topic | Body and semantics |
| --- | --- | --- |
| HA → NVR | `corvette/visibility/v1/<key>` | Existing [advisory wire format, cadence and expiry](../README.md#origin-controlled-streaming-pilot). Only `on`, `off` or `unavailable`. |
| NVR → HA | `corvette/status/v1/<key>` | Plain `online`, `offline` or `unavailable`. Publish current stream health at connect, change and every 30 s. Update a connectivity binary sensor; `unavailable` means unknown, not offline. |
| NVR → HA | `corvette/events/v1/<key>` | A single new occurrence, never a state snapshot. v1 supports `motion_started` only. Expose through an HA event entity with a selectable event type for automations. |

Example synthetic event (compact UTF-8 JSON, at most 512 bytes):

```json
{"id":"evt_27","type":"motion_started","occurred_at_ms":1800000000000}
```

Require exactly those three fields, no duplicate keys. `id` is unique per
occurrence and uses the key grammar. The timestamp is a positive integer UTC
Unix millisecond value. Reject future timestamps and events more than 30 s old.
Match topic and mapped capability before parsing. Ignore retained events,
unsupported types, unknown keys, malformed bodies and other versions. Suppress
repeats of `(key, id)` for the full valid window within a running HA entry,
including across broker reconnects. Bound the cache to 256 live IDs per key;
drop excess rather than evict live IDs. Never derive events from a state change
or HA restoring an entity. Do not promise exactly-once across a process crash.

### Lifecycle and isolation

1. On HA setup and broker reconnect, subscribe only to selected exports and
   send the latest mapped hints. Refresh with one timer; a source change sends
   only its key. Unknown or missing source means `unavailable`. Never convert
   an advisory message into strict `corvette/privacy/...` authorization.
2. On remap or unload, stop old callbacks before sending a final `unavailable`
   for the old hint if connected. Otherwise let it expire. Detach MQTT listeners,
   timers and stale entity bindings. Reload must not multiply subscriptions.
3. On broker loss or 90 s without valid status, mark HA connectivity unavailable.
   Only fresh status restores it. The NVR stays independent: a stream cut means
   **Stream down** and retry, not a privacy signal. Local holds still apply.
4. Keep native and Frigate compatibility traffic separate. Do not subscribe to
   `frigate/#`, enable HA Statestream/Eventstream, or send native `/set` commands.
   Extend the typed contract and both implementations before adding capabilities
   such as objects, zones or review events. Incompatible wire changes need a new
   version; do not silently reinterpret existing topics.

## Delivery and acceptance

1. **Companion publisher (#148).** Package and version independently of the NVR.
   Include a manifest, config/options flows, redacted diagnostics and HA tests.
   Use shared positive and negative wire fixtures on the HA and Rust sides.
   With two mapped sources and one unrelated device, prove changes, inversion,
   rename, removal, expiry and reload with no cross-talk. Replace any manual
   YAML publisher for that key; never run both. Document install and rollback.
2. **NVR exports (#89).** Opt in per key and capability. Use bounded outbound
   queues independent of recording. Check resource limits on EcoLegacy and that
   stalled MQTT never interrupts RTSP. Emit motion only from actual detector
   transitions. Do not infer it from connectivity. Verify exact topic/payload
   contracts on a test broker, including status-only and disabled modes.
3. **HA consumers (#148).** Run real HA with an isolated broker and NVR fixture.
   Verify one automation action for one valid event and none for duplicate,
   expired, retained, invalid, unmapped or state messages. Check drop/reconnect,
   status expiry, repeated setup/unload and no publish feedback. Publish a
   compatibility table and checksums with the installable HA release.
4. **Field trial (#129).** Verify both ends from releases. Start with synthetic
   destinations and the advisory input only. Separately validate exports when
   available. Never put actual mappings, credentials, addresses or messages in
   public test evidence. Roll back by unloading the entry and restoring the
   previous NVR configuration; keep the authorized camera inventory intact.

**Permissions are a separate deployment gate.** An exact subscription limits
normal delivery, not what a credential could read. Use verified TLS and test
positive and negative ACLs. The input-only NVR identity remains subscribe-only;
exports require separately reviewed write access to just the enabled status and
event topics. HA needs the inverse permissions. Reusing HA MQTT does not narrow
its existing account. Do not broaden permissions, replace broker ACLs or create
a bridge as a side effect of installation. If isolation cannot be verified,
keep the field trial blocked; develop against an isolated broker instead.
