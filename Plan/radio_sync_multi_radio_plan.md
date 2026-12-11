# ScanScribe Radio-Sync — Multi-Radio (N-Scanner) Roadmap

**ScanScribe Radio-Sync** evolves Scanner_Controller from a fixed dual-radio mutual-exclusion utility into the lightweight, cross-platform multi-radio capture, live LCD console, and ProScan-compatible recording front end for the **ScanScribe** ecosystem — positioned as the drop-in, low-overhead alternative to ProScan where **Mutual Exclusion Sync** is one optional module rather than the whole identity.

---

## Core Architectural Principles
1. **Backwards compatibility first:** Existing 2-scanner `config.json` files (`scanner_a` + `scanner_b`), REST payloads, WebSocket frames, golden fixtures (`fixtures/`), service unit names (`scanscribe-scanner`), and `scanner-controller` binary invocations continue working unchanged without manual migration.
2. **Every transmission preserved:** Adding or removing radios must never interrupt healthy pollers or drop completed calls (`AGENTS.md` Prime Directive 1).
3. **Byte-exact ScanScribe metadata:** Every recording across all N radios emits spec-compliant `pros` chunks, ID3v2.3/RIFF INFO tags, `%` templates, and optional JSON sidecars.
4. **Mutual Exclusion as a composable module:** Single-radio setups, independent N-radio logging setups, and N-way duplicate-call deduplication all share the same core engine, with Exclusion Sync toggleable on/off cleanly.

---

## Phase 1 — ScanScribe Radio-Sync Identity & N-Radio Config Foundation (`sc-core`)
*Establish the official branding (without breaking deployment paths) and generalize configuration & validation to support 1..N scanners cleanly.*

- [x] Publish `Plan/radio_sync_multi_radio_plan.md` 4-phase roadmap
- [x] Rebrand Web Dashboard (`static/index.html`), `sc-server` fallback HTML & startup log, and `scanner-controller` CLI description to **ScanScribe Radio-Sync**
- [x] Add `AppConfig::extra_scanners: Vec<ScannerConfig>` (`#[serde(default, skip_serializing_if = "Vec::is_empty")]`) so 2-radio configs remain byte-identical
- [x] Add `ScannerConfig::new_radio(...)` constructor plus `AppConfig` helpers (`all_scanners`, `all_scanners_mut`, `scanner_count`, `enabled_scanners`, `scanner_by_id`, `scanner_by_id_mut`, `next_scanner_id`, `next_scanner_name`, `add_scanner`, `remove_scanner`)
- [x] Add `ConfigError` variants (`EmptyScannerId`, `DuplicateScannerId`, `ProtectedScannerId`, `ScannerNotFound`) and enforce unique non-empty IDs + per-radio baud validation across all N scanners in `AppConfig::validate`
- [x] Add `sc-core` unit tests covering 2..4+ radio config round-trips, ID auto-generation, duplicate/empty ID rejection, protected slot removal guard, and golden fixture parity

**Exit Gate:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace --no-fail-fast` pass on Windows and Linux VM 123 with zero golden-fixture drift.

---

## Phase 2 — N-Radio Sync Engine & Generalized Mutual Exclusion (`sc-engine`)
*Replace fixed `scanner_a`/`scanner_b` tuples inside `SyncManager` with dynamic N-scanner driver slots and N-way exclusion arbitration.*

- [x] Refactor `SyncManager` hardware driver slots, status map, and `tokio::task::spawn_blocking` pollers from two fixed fields (`scanner_a`, `scanner_b`) to dynamic maps keyed by `scanner_id` while continuing independent per-radio polling (one stalled port never stalls N-1 healthy radios)
- [x] Generalize `ExclusionStateMachine` from 2-way comparison to N-way arbitration: any enabled active call holds `(tgid|freq) -> holder_id`; conflicting radios are suppressed/skipped according to configurable `PriorityMode` (`EqualPeers`, ordered priority list, or `DepartmentPriority`)
- [x] Expand `EngineStateSnapshot` to include `extra_scanners: Vec<ScannerStatus>` (with `all_statuses()` / `status_by_id()` helpers and `skip_serializing_if = "Vec::is_empty"`) while keeping legacy top-level `scanner_a` / `scanner_b` aliases during transition for existing API consumers
- [x] Update `sc-desktop::compute_recording_indicator` to scan `all_scanners()` dynamically

**Exit Gate:** Deterministic multi-radio simulation tests with 3+ simulated scanners (`BCD436HP`, `BCD996P2`, `SDS200`) proving independent polling, N-way duplicate call abort, and single-radio capture with Exclusion Sync disabled.

---

## Phase 3 — N-Channel Real-Time Audio Capture & Loopback Mixer (`sc-audio`)
*Scale low-latency `cpal` capture, VOX/squelch session tracking, and live loopback monitoring beyond two fixed ring buffers.*

- [ ] Replace fixed `RtLoopbackShared` `(cons_a, cons_b)` pairs with dynamic N-producer/consumer SPSC ring slots (`rtrb::Consumer<f32>`) preserving strict lock-free real-time callback safety (`AGENTS.md` §2)
- [ ] Support per-radio monitor pan/gain presets across N radios alongside unified call recording dispatch (`SingleScannerAudioStream` already keyed by `scanner_id`)
- [ ] Verify sustained multi-stream CPU footprint and PulseAudio latency headroom on VM 123

**Exit Gate:** Zero heap allocations/locks in `cpal` callbacks, multi-stream mix & mute ramp unit tests passing, and clean multi-radio audio hardware run.

---

## Phase 4 — Dynamic Multi-Radio Web Console & REST API (`sc-server` & `static/`)
*Turn the static 2-card UI into a responsive N-radio dashboard where users can add, configure, monitor, and remove radios live.*

- [ ] Add REST endpoints `POST /api/scanners` (create next slot via `next_scanner_id()`/`next_scanner_name()`) and `DELETE /api/scanners/:scanner_id` (remove `extra_scanners` entry, clean up poller/audio stream, persist `config.json`)
- [ ] Refactor `static/index.html` and `static/app.js` from hardcoded Card A/B DOM IDs to dynamic template-driven card rendering in a responsive CSS grid (`1..N` radios), including **Add Radio** action, per-radio Settings tabs, per-radio LCD mirrors (`lcd-density-*`), and per-radio `%` templates + cheatsheet
- [ ] Promote **Mutual Exclusion Engine** in the UI from fixed center-stage to an optional toggleable module banner/drawer (collapsed when only 1 radio is enabled or sync is off)
- [ ] Verify end-to-end 3-radio browser flow (Add Radio -> Configure -> Save -> Live State -> Remove Radio) with zero emojis and `Cache-Control: no-cache`

**Exit Gate:** Full workspace tests, browser workflow verification, and live 2+ radio cutover on VM 123.
