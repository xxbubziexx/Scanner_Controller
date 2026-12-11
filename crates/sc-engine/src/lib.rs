//! Dual-scanner mutual exclusion engine (`SyncManager`), independent scanner polling,
//! and bounded async `ScanScribe` dispatch worker pool.
//!
//! Ported from [`engine/sync_manager.py`](../../../../engine/sync_manager.py) and
//! [`Plan/phase_4_engine_and_feeder.md`](../../../Plan/phase_4_engine_and_feeder.md).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
pub use sc_audio::resample_pcm_int16;
use sc_audio::{CompletedCall, DispatchCallback, ScannerAudioRecorder};
use sc_core::{
    AppConfig, ExclusionMode, PriorityMode, ScannerConfig, ScannerModel, ScannerStatus,
    ALLOWED_SAMPLE_RATES,
};
use sc_drivers::{
    create_hardware_driver, driver_family_for_model, poll_slot_with_autodetect, AnyScannerDriver,
    HardwareTransport, Transport,
};
use sc_feeder::{CallTransmissionPayload, DispatchResult, ScanScribeFeeder};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Returns current UNIX epoch time in seconds.
#[must_use]
pub fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Formats a UNIX epoch timestamp (`f64`) as local `"%H:%M:%S"`.
#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub fn format_hms_local(timestamp: f64) -> String {
    let secs = timestamp.floor() as i64;
    if let chrono::LocalResult::Single(dt) | chrono::LocalResult::Ambiguous(dt, _) =
        Local.timestamp_opt(secs, 0)
    {
        dt.format("%H:%M:%S").to_string()
    } else {
        "00:00:00".to_string()
    }
}

/// Record of a mutual-exclusion skip event.
///
/// Matches `ExclusionEvent.to_dict()` in `engine/sync_manager.py:14-36`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExclusionEvent {
    pub timestamp: f64,
    pub time_str: String,
    pub primary_id: String,
    pub target_id: String,
    pub tgid: Option<String>,
    pub freq: Option<f64>,
    pub channel: String,
    pub reason: String,
    pub message: String,
}

impl ExclusionEvent {
    /// Creates a new `ExclusionEvent` stamped with `timestamp`.
    #[must_use]
    pub fn with_timestamp(
        timestamp: f64,
        primary_id: impl Into<String>,
        target_id: impl Into<String>,
        tgid: Option<String>,
        freq: Option<f64>,
        channel: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        let primary_id = primary_id.into();
        let target_id = target_id.into();
        let channel = channel.into();
        let reason = reason.into();
        let time_str = format_hms_local(timestamp);
        let tgid_or_freq = tgid.as_deref().filter(|s| !s.is_empty()).map_or_else(
            || freq.map_or_else(|| "None".to_string(), |f| f.to_string()),
            ToString::to_string,
        );
        let message = format!(
            "[{time_str}] EXCLUDED: {} skipped TGID {tgid_or_freq} ({channel}) because {} is active.",
            target_id.to_ascii_uppercase(),
            primary_id.to_ascii_uppercase()
        );
        Self {
            timestamp,
            time_str,
            primary_id,
            target_id,
            tgid,
            freq,
            channel,
            reason,
            message,
        }
    }
}

/// Active hold entry in `active_exclusions` (`engine/sync_manager.py:68-69, 386-390`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveExclusionHold {
    pub holder: String,
    pub release_at: f64,
    pub channel: String,
    #[serde(skip)]
    pub created_at: f64,
}

/// Full engine state snapshot broadcast over `/api/state` and `/ws` (`engine/sync_manager.py:410-419`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineStateSnapshot {
    pub scanner_a: ScannerStatus,
    pub scanner_b: ScannerStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_scanners: Vec<ScannerStatus>,
    pub config: AppConfig,
    pub active_exclusions: HashMap<String, ActiveExclusionHold>,
    pub event_log: Vec<ExclusionEvent>,
    pub audio_levels: HashMap<String, u8>,
    pub audio_level: u8,
}

impl EngineStateSnapshot {
    /// Returns all scanner statuses in canonical order (`scanner_a`, `scanner_b`, `extra_scanners...`).
    #[must_use]
    pub fn all_statuses(&self) -> Vec<&ScannerStatus> {
        let mut list = Vec::with_capacity(2 + self.extra_scanners.len());
        list.push(&self.scanner_a);
        list.push(&self.scanner_b);
        for extra in &self.extra_scanners {
            list.push(extra);
        }
        list
    }

    /// Looks up a scanner status by its ID across primary and extra scanners.
    #[must_use]
    pub fn status_by_id(&self, scanner_id: &str) -> Option<&ScannerStatus> {
        self.all_statuses()
            .into_iter()
            .find(|s| s.scanner_id == scanner_id)
    }
}

/// Pure function checking whether `status1` and `status2` collide under `mode`
/// (`engine/sync_manager.py:223-237`).
#[must_use]
pub fn should_exclude(
    mode: ExclusionMode,
    status1: &ScannerStatus,
    status2: &ScannerStatus,
) -> bool {
    if matches!(mode, ExclusionMode::TgidAndFreq | ExclusionMode::TgidOnly) {
        if let (Some(t1), Some(t2)) = (
            status1.tgid.as_deref().filter(|s| !s.is_empty()),
            status2.tgid.as_deref().filter(|s| !s.is_empty()),
        ) {
            if t1 == t2 {
                return true;
            }
        }
    }

    if matches!(mode, ExclusionMode::TgidAndFreq | ExclusionMode::FreqOnly) {
        if let (Some(f1), Some(f2)) = (status1.frequency, status2.frequency) {
            if (f1 - f2).abs() < 0.001 {
                return true;
            }
        }
    }

    false
}

fn exclusion_key(status: &ScannerStatus) -> Option<String> {
    if let Some(tgid) = status.tgid.as_deref().filter(|s| !s.is_empty()) {
        return Some(tgid.to_string());
    }
    status.frequency.map(|f| format!("{f:.4}"))
}

/// Hardware or recording actions produced by a single pure mutual-exclusion evaluation tick.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyncCycleActions {
    /// Scanners (`"scanner_a"` / `"scanner_b"`) whose in-flight recording session must be aborted immediately.
    pub abort_sessions: Vec<String>,
    /// Scanners (`"scanner_a"` / `"scanner_b"`) that must be sent a hardware `send_skip()` command.
    pub send_skips: Vec<String>,
    /// Scanners that should have `on_squelch_open` triggered on the audio recorder.
    pub squelch_opens: Vec<String>,
    /// Scanners that should have `on_squelch_close` triggered on the audio recorder.
    pub squelch_closes: Vec<String>,
    /// Loopback mute state (`(scanner_id, mute)`).
    pub loopback_mutes: Vec<(String, bool)>,
}

/// Pure, deterministic mutual-exclusion state machine (`engine/sync_manager.py:253-399`).
#[derive(Debug, Clone, Default)]
pub struct ExclusionStateMachine {
    pub active_exclusions: HashMap<String, ActiveExclusionHold>,
    pub event_log: Vec<ExclusionEvent>,
    prev_receiving: HashMap<String, bool>,
    last_skip_time: HashMap<String, f64>,
}

impl ExclusionStateMachine {
    /// Creates a new `ExclusionStateMachine`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends an [`ExclusionEvent`] and caps `event_log` at 100 entries (`engine/sync_manager.py:217-220`).
    pub fn log_event(&mut self, event: ExclusionEvent) {
        tracing::warn!(message = %event.message, "Mutual exclusion skip triggered");
        self.event_log.push(event);
        if self.event_log.len() > 100 {
            self.event_log.remove(0);
        }
    }

    fn exclude_victim(
        &mut self,
        actions: &mut SyncCycleActions,
        currently_excluded: &mut HashSet<String>,
        now: f64,
        primary_id: &str,
        victim: &ScannerStatus,
        message: String,
    ) {
        let target_id = victim.scanner_id.clone();
        currently_excluded.insert(target_id.clone());
        actions.abort_sessions.push(target_id.clone());

        let last_skip = self.last_skip_time.get(&target_id).copied().unwrap_or(0.0);
        if now - last_skip >= 1.0 {
            self.last_skip_time.insert(target_id.clone(), now);
            actions.send_skips.push(target_id);
            self.log_event(ExclusionEvent::with_timestamp(
                now,
                primary_id,
                victim.scanner_id.clone(),
                victim.tgid.clone(),
                victim.frequency,
                victim.channel_name.clone(),
                message,
            ));
        }
    }

    /// Evaluates one poll tick for two scanners (`scanner_a` and `scanner_b`).
    pub fn step(
        &mut self,
        config: &AppConfig,
        status_a: &ScannerStatus,
        status_b: &ScannerStatus,
        now: f64,
    ) -> SyncCycleActions {
        self.step_all(config, &[status_a.clone(), status_b.clone()], now)
    }

    fn resolve_sync_conflicts(
        &mut self,
        config: &AppConfig,
        statuses: &[ScannerStatus],
        now: f64,
        actions: &mut SyncCycleActions,
        currently_excluded: &mut HashSet<String>,
    ) {
        let p_mode = config.sync.priority_mode;
        let p_mode_str = match p_mode {
            PriorityMode::EqualPeers => "EQUAL_PEERS",
            PriorityMode::PrimarySecondary => "PRIMARY_SECONDARY",
            PriorityMode::DepartmentPriority => "DEPARTMENT_PRIORITY",
        };

        let mut ordered_indices: Vec<usize> = (0..statuses.len()).collect();
        if p_mode == PriorityMode::PrimarySecondary {
            ordered_indices.sort_by_key(|&i| {
                let rank = usize::from(statuses[i].scanner_id != config.sync.primary_scanner_id);
                (rank, i)
            });
        }

        // Pass A: Simultaneous active receiving collisions across all N pairs
        for pos_i in 0..ordered_indices.len() {
            let holder = &statuses[ordered_indices[pos_i]];
            if !holder.receiving || currently_excluded.contains(&holder.scanner_id) {
                continue;
            }
            for &idx_j in &ordered_indices[(pos_i + 1)..] {
                let victim = &statuses[idx_j];
                if !victim.receiving || currently_excluded.contains(&victim.scanner_id) {
                    continue;
                }
                if should_exclude(config.sync.exclusion_mode, holder, victim) {
                    self.exclude_victim(
                        actions,
                        currently_excluded,
                        now,
                        &holder.scanner_id,
                        victim,
                        format!("Mutual exclusion conflict under {p_mode_str}"),
                    );
                }
            }
        }

        // Pass B: Hang-time exclusion holds from non-receiving holders
        let receiving_ids: HashSet<&str> = statuses
            .iter()
            .filter(|s| s.receiving)
            .map(|s| s.scanner_id.as_str())
            .collect();
        let status_map: HashMap<&str, &ScannerStatus> = statuses
            .iter()
            .map(|s| (s.scanner_id.as_str(), s))
            .collect();

        for &idx in &ordered_indices {
            let st = &statuses[idx];
            if !st.receiving || currently_excluded.contains(&st.scanner_id) {
                continue;
            }
            let Some(key) = exclusion_key(st) else {
                continue;
            };
            let Some(hold) = self.active_exclusions.get(&key).cloned() else {
                continue;
            };
            if hold.holder == st.scanner_id || receiving_ids.contains(hold.holder.as_str()) {
                continue;
            }

            if p_mode == PriorityMode::PrimarySecondary
                && st.scanner_id == config.sync.primary_scanner_id
            {
                if let Some(&holder_status) = status_map.get(hold.holder.as_str()) {
                    self.exclude_victim(
                        actions,
                        currently_excluded,
                        now,
                        &st.scanner_id,
                        holder_status,
                        format!("{} (Primary) pre-empted {}", st.name, holder_status.name),
                    );
                } else {
                    self.active_exclusions.remove(&key);
                }
            } else {
                self.exclude_victim(
                    actions,
                    currently_excluded,
                    now,
                    &hold.holder,
                    st,
                    format!("Channel active in {} exclusion registry", hold.holder),
                );
            }
        }
    }

    /// Evaluates one poll tick across an arbitrary slice of scanner statuses and returns all
    /// side-effect actions to execute.
    pub fn step_all(
        &mut self,
        config: &AppConfig,
        statuses: &[ScannerStatus],
        now: f64,
    ) -> SyncCycleActions {
        let mut actions = SyncCycleActions::default();
        let mut currently_excluded: HashSet<String> = HashSet::new();

        // 1. Cleanup expired active exclusions (and enforce auto_release_seconds ceiling)
        let auto_release = config.sync.auto_release_seconds.max(1.0);
        self.active_exclusions.retain(|k, hold| {
            let expired = now > hold.release_at || (now - hold.created_at) > auto_release;
            if expired {
                tracing::info!(key = %k, "Exclusion expired");
            }
            !expired
        });

        // 2. Process Mutual Exclusion Logic if Sync Enabled
        if config.sync.enable_sync && !statuses.is_empty() {
            self.resolve_sync_conflicts(
                config,
                statuses,
                now,
                &mut actions,
                &mut currently_excluded,
            );
        }

        // 3-5. Audio recording transitions, loopback mutes, and exclusion holds for all scanners
        for st in statuses {
            let excluded = currently_excluded.contains(&st.scanner_id);
            let prev_rec = self
                .prev_receiving
                .get(&st.scanner_id)
                .copied()
                .unwrap_or(false);
            if st.receiving && !excluded {
                actions.squelch_opens.push(st.scanner_id.clone());
            } else if !st.receiving && prev_rec {
                actions.squelch_closes.push(st.scanner_id.clone());
            }
            self.prev_receiving
                .insert(st.scanner_id.clone(), st.receiving && !excluded);

            actions
                .loopback_mutes
                .push((st.scanner_id.clone(), excluded || st.avoided));

            if st.receiving && !excluded {
                if let Some(key) = exclusion_key(st) {
                    let created_at = self
                        .active_exclusions
                        .get(&key)
                        .filter(|h| h.holder == st.scanner_id)
                        .map_or(now, |h| h.created_at);
                    self.active_exclusions.insert(
                        key,
                        ActiveExclusionHold {
                            holder: st.scanner_id.clone(),
                            release_at: now + config.sync.hang_time_seconds,
                            channel: st.channel_name.clone(),
                            created_at,
                        },
                    );
                }
            }
        }

        actions
    }
}

/// Resamples a [`CompletedCall`] from its capture sample rate to `feeder.sample_rate`
/// and constructs the [`CallTransmissionPayload`] (`engine/sync_manager.py:143-175`).
#[must_use]
pub fn build_dispatch_payload(
    config: &AppConfig,
    call: &CompletedCall,
    now_ts: f64,
) -> CallTransmissionPayload {
    let in_rate = if call.sample_rate > 0 {
        call.sample_rate
    } else {
        44_100
    };
    let mut target_rate = if config.feeder.sample_rate > 0 {
        config.feeder.sample_rate
    } else {
        16_000
    };
    if !ALLOWED_SAMPLE_RATES.contains(&target_rate) {
        tracing::warn!(
            requested_rate = target_rate,
            "feeder.sample_rate not in ALLOWED_SAMPLE_RATES; falling back to 16000 Hz"
        );
        target_rate = 16_000;
    }

    let dispatch_pcm = resample_pcm_int16(&call.pcm_bytes, in_rate, target_rate)
        .unwrap_or_else(|_| call.pcm_bytes.clone());

    let sc_cfg = config
        .scanner_by_id(&call.scanner_id)
        .unwrap_or(&config.scanner_b);

    CallTransmissionPayload {
        scanner_id: call.scanner_id.clone(),
        scanner_model: call.status.model.clone(),
        system_name: call.status.system_name.clone(),
        department_name: call.status.dept_name.clone(),
        channel_name: call.status.channel_name.clone(),
        tgid: call.status.tgid.clone(),
        frequency: call.status.frequency,
        modulation: call.status.modulation.clone(),
        unit_id: call.status.unit_id.clone(),
        unit_id_name: call.status.unit_id_name.clone(),
        tone: call.status.tone.clone(),
        rssi: call.status.rssi,
        timestamp: now_ts,
        duration_seconds: call.duration_seconds,
        audio_pcm: Some(dispatch_pcm),
        filename_template: sc_cfg.filename_template.clone(),
        tit2_template: sc_cfg.tit2_template.clone(),
    }
}

type DriverFactory<T> = Arc<dyn Fn(ScannerConfig) -> AnyScannerDriver<T> + Send + Sync>;

fn mark_status_disabled(status: &mut ScannerStatus) {
    status.connected = false;
    status.receiving = false;
    status.avoided = false;
    status.rssi = 0;
    status.tgid = None;
    status.frequency = None;
    status.unit_id = None;
    status.unit_id_name = None;
    status.tone = None;
    status.system_name.clear();
    status.dept_name.clear();
    status.channel_name.clear();
    status.display_lines.clear();
    status.status_line = "DISABLED".to_string();
}

fn default_status_for(sc: &ScannerConfig) -> ScannerStatus {
    ScannerStatus::new(&sc.id, &sc.name, sc.model.as_str())
}

fn apply_detected_model(
    cfg_arc: &Arc<Mutex<AppConfig>>,
    feeder_arc: &Arc<Mutex<ScanScribeFeeder>>,
    scanner_id: &str,
    detected: ScannerModel,
) {
    let updated_map = if let Ok(mut cfg) = cfg_arc.lock() {
        if let Some(sc) = cfg.scanner_by_id_mut(scanner_id) {
            sc.model = detected;
        }
        let map: HashMap<String, ScannerConfig> = cfg
            .all_scanners()
            .into_iter()
            .map(|sc| (sc.id.clone(), sc.clone()))
            .collect();
        Some(map)
    } else {
        None
    };

    if let Some(map) = updated_map {
        if let Ok(mut fdr) = feeder_arc.lock() {
            fdr.update_scanner_configs(map);
        }
    }
}

fn scanner_driver_settings_changed(old: &ScannerConfig, new: &ScannerConfig) -> bool {
    old.enabled != new.enabled
        || old.connection_mode != new.connection_mode
        || old.port != new.port
        || old.baud_rate != new.baud_rate
        || old.ip_host != new.ip_host
        || old.ip_port != new.ip_port
        || driver_family_for_model(old.model) != driver_family_for_model(new.model)
}

struct ScannerSlot<T: Transport> {
    driver: Arc<Mutex<Option<AnyScannerDriver<T>>>>,
    status: Arc<Mutex<ScannerStatus>>,
}

struct SlotPollSpec<T: Transport> {
    id: String,
    enabled: bool,
    driver: Arc<Mutex<Option<AnyScannerDriver<T>>>>,
    status: Arc<Mutex<ScannerStatus>>,
}

/// Multi-radio synchronization and recording engine (`engine/sync_manager.py:58-419`).
///
/// Supports both generic transports (such as [`sc_drivers::ReplayTransport`] for deterministic
/// multi-scanner simulations and fault-injection tests) and hardware serial/LAN transports.
pub struct SyncManager<T: Transport = HardwareTransport> {
    config: Arc<Mutex<AppConfig>>,
    slots: Arc<Mutex<HashMap<String, ScannerSlot<T>>>>,
    driver_builder: Option<DriverFactory<T>>,
    state_machine: Arc<Mutex<ExclusionStateMachine>>,
    pub feeder: Arc<Mutex<ScanScribeFeeder>>,
    pub audio_recorder: Arc<Mutex<ScannerAudioRecorder>>,
    dispatch_tx: mpsc::Sender<CompletedCall>,
    dispatch_rx: Option<mpsc::Receiver<CompletedCall>>,
    state_tx: watch::Sender<EngineStateSnapshot>,
    state_rx: watch::Receiver<EngineStateSnapshot>,
    cancel_token: CancellationToken,
    tasks: JoinSet<()>,
}

impl SyncManager<HardwareTransport> {
    /// Creates a new hardware-backed `SyncManager` from `config` for all configured radios.
    #[must_use]
    pub fn new_hardware(config: AppConfig) -> Self {
        let mut drivers = HashMap::new();
        for sc in config.all_scanners() {
            drivers.insert(sc.id.clone(), create_hardware_driver(sc.clone()));
        }
        let mut mgr = Self::with_driver_map(config, drivers);
        mgr.driver_builder = Some(Arc::new(create_hardware_driver));
        mgr
    }
}

impl<T: Transport + 'static> SyncManager<T> {
    /// Creates a new `SyncManager` with explicit `scanner_a` and `scanner_b` driver instances.
    #[must_use]
    pub fn with_drivers(
        config: AppConfig,
        driver_a: Option<AnyScannerDriver<T>>,
        driver_b: Option<AnyScannerDriver<T>>,
    ) -> Self {
        let mut drivers = HashMap::new();
        if let Some(drv_a) = driver_a {
            drivers.insert("scanner_a".to_string(), drv_a);
        }
        if let Some(drv_b) = driver_b {
            drivers.insert("scanner_b".to_string(), drv_b);
        }
        Self::with_driver_map(config, drivers)
    }

    /// Creates a new `SyncManager` with explicit drivers keyed by scanner ID (`scanner_a`,
    /// `scanner_b`, or extra scanner IDs).
    #[must_use]
    pub fn with_driver_map(
        config: AppConfig,
        mut drivers: HashMap<String, AnyScannerDriver<T>>,
    ) -> Self {
        let mut slots_map = HashMap::new();
        let mut ordered_statuses = Vec::new();
        let mut sc_configs = HashMap::new();

        for sc in config.all_scanners() {
            let drv = drivers.remove(&sc.id);
            let mut initial_status = drv
                .as_ref()
                .map_or_else(|| default_status_for(sc), |d| d.status().clone());
            if !sc.enabled {
                mark_status_disabled(&mut initial_status);
            }
            ordered_statuses.push(initial_status.clone());
            sc_configs.insert(sc.id.clone(), sc.clone());
            slots_map.insert(
                sc.id.clone(),
                ScannerSlot {
                    driver: Arc::new(Mutex::new(drv)),
                    status: Arc::new(Mutex::new(initial_status)),
                },
            );
        }

        let feeder = Arc::new(Mutex::new(ScanScribeFeeder::new(
            config.feeder.clone(),
            sc_configs,
        )));

        let (dispatch_tx, dispatch_rx) = mpsc::channel::<CompletedCall>(64);
        let tx_clone = dispatch_tx.clone();
        let feeder_for_cb = Arc::clone(&feeder);
        let cfg_arc = Arc::new(Mutex::new(config.clone()));
        let cfg_for_cb = Arc::clone(&cfg_arc);

        let dispatch_cb: DispatchCallback = Arc::new(move |call: CompletedCall| {
            // Non-blocking enqueue to bounded dispatch channel; if full or closed, fallback to thread
            if tx_clone.try_send(call.clone()).is_err() {
                let feeder_inner = Arc::clone(&feeder_for_cb);
                let cfg_inner = Arc::clone(&cfg_for_cb);
                std::thread::spawn(move || {
                    if let (Ok(cfg_guard), Ok(fdr_guard)) = (cfg_inner.lock(), feeder_inner.lock())
                    {
                        let payload = build_dispatch_payload(&cfg_guard, &call, now_unix_secs());
                        let _ = fdr_guard.dispatch_call(payload);
                    }
                });
            }
        });

        #[allow(clippy::cast_possible_truncation, clippy::unnecessary_cast)]
        let mut recorder = ScannerAudioRecorder::new(
            config.feeder.sample_rate,
            config.sync.hang_time_seconds,
            0.4,
            Some(dispatch_cb),
            config.audio_loopback.output_device_index,
            config.audio_loopback.output_device_name.clone(),
            config.audio_loopback.enabled,
            config.audio_loopback.volume as f32,
            &config.audio_loopback.pan_mode,
        );
        Self::apply_audio_stream_config(&mut recorder, &config);

        let scanner_a = ordered_statuses
            .first()
            .cloned()
            .unwrap_or_else(|| default_status_for(&config.scanner_a));
        let scanner_b = ordered_statuses
            .get(1)
            .cloned()
            .unwrap_or_else(|| default_status_for(&config.scanner_b));
        let extra_scanners = if ordered_statuses.len() > 2 {
            ordered_statuses[2..].to_vec()
        } else {
            Vec::new()
        };

        let initial_snapshot = EngineStateSnapshot {
            scanner_a,
            scanner_b,
            extra_scanners,
            config,
            active_exclusions: HashMap::new(),
            event_log: Vec::new(),
            audio_levels: recorder.get_levels(),
            audio_level: recorder.live_level_pct(),
        };
        let (state_tx, state_rx) = watch::channel(initial_snapshot);

        Self {
            config: cfg_arc,
            slots: Arc::new(Mutex::new(slots_map)),
            driver_builder: None,
            state_machine: Arc::new(Mutex::new(ExclusionStateMachine::new())),
            feeder,
            audio_recorder: Arc::new(Mutex::new(recorder)),
            dispatch_tx,
            dispatch_rx: Some(dispatch_rx),
            state_tx,
            state_rx,
            cancel_token: CancellationToken::new(),
            tasks: JoinSet::new(),
        }
    }

    fn apply_audio_stream_config(recorder: &mut ScannerAudioRecorder, config: &AppConfig) {
        let all = config.all_scanners();
        let active_ids: HashSet<&str> = all.iter().map(|s| s.id.as_str()).collect();
        let stale_ids: Vec<String> = recorder
            .streams
            .keys()
            .filter(|id| !active_ids.contains(id.as_str()))
            .cloned()
            .collect();
        for stale_id in stale_ids {
            if let Some(mut stream) = recorder.streams.remove(&stale_id) {
                stream.stop();
            }
        }

        for sc in all {
            let enabled = sc.enabled && sc.audio_enabled;
            recorder.configure_scanner(
                &sc.id,
                sc.audio_device_index,
                sc.audio_device_name.clone(),
                sc.audio_channel,
                enabled,
            );
            recorder.mute_scanner(&sc.id, !enabled);
        }

        #[allow(clippy::cast_possible_truncation, clippy::unnecessary_cast)]
        recorder.configure_loopback(
            config.audio_loopback.output_device_index,
            config.audio_loopback.output_device_name.clone(),
            config.audio_loopback.enabled,
            config.audio_loopback.volume as f32,
            &config.audio_loopback.pan_mode,
        );
        recorder.set_recording_enabled(config.feeder.enable_feeder);
    }

    fn collect_ordered_statuses(
        cfg: &AppConfig,
        slots_arc: &Arc<Mutex<HashMap<String, ScannerSlot<T>>>>,
    ) -> Vec<ScannerStatus> {
        let status_handles: Vec<(ScannerConfig, Option<Arc<Mutex<ScannerStatus>>>)> = {
            let slots_guard = slots_arc.lock().ok();
            cfg.all_scanners()
                .into_iter()
                .map(|sc| {
                    let st_arc = slots_guard
                        .as_ref()
                        .and_then(|map| map.get(&sc.id))
                        .map(|slot| Arc::clone(&slot.status));
                    (sc.clone(), st_arc)
                })
                .collect()
        };

        status_handles
            .into_iter()
            .map(|(sc, st_arc)| {
                st_arc
                    .and_then(|arc| arc.lock().ok().map(|s| s.clone()))
                    .unwrap_or_else(|| default_status_for(&sc))
            })
            .collect()
    }

    fn collect_slot_specs(
        cfg: &AppConfig,
        slots_arc: &Arc<Mutex<HashMap<String, ScannerSlot<T>>>>,
    ) -> Vec<SlotPollSpec<T>> {
        let Ok(slots_guard) = slots_arc.lock() else {
            return Vec::new();
        };
        cfg.all_scanners()
            .into_iter()
            .filter_map(|sc| {
                slots_guard.get(&sc.id).map(|slot| SlotPollSpec {
                    id: sc.id.clone(),
                    enabled: sc.enabled,
                    driver: Arc::clone(&slot.driver),
                    status: Arc::clone(&slot.status),
                })
            })
            .collect()
    }

    fn assemble_snapshot(
        cfg: AppConfig,
        ordered_statuses: &[ScannerStatus],
        sm_arc: &Arc<Mutex<ExclusionStateMachine>>,
        rec_arc: &Arc<Mutex<ScannerAudioRecorder>>,
    ) -> EngineStateSnapshot {
        let scanner_a = ordered_statuses
            .first()
            .cloned()
            .unwrap_or_else(|| default_status_for(&cfg.scanner_a));
        let scanner_b = ordered_statuses
            .get(1)
            .cloned()
            .unwrap_or_else(|| default_status_for(&cfg.scanner_b));
        let extra_scanners = if ordered_statuses.len() > 2 {
            ordered_statuses[2..].to_vec()
        } else {
            Vec::new()
        };

        let (active_exclusions, event_log) = sm_arc
            .lock()
            .map(|sm| {
                let tail_start = sm.event_log.len().saturating_sub(20);
                (
                    sm.active_exclusions.clone(),
                    sm.event_log[tail_start..].to_vec(),
                )
            })
            .unwrap_or_default();
        let (audio_levels, audio_level) = rec_arc
            .lock()
            .map(|r| (r.get_levels(), r.live_level_pct()))
            .unwrap_or_default();

        EngineStateSnapshot {
            scanner_a,
            scanner_b,
            extra_scanners,
            config: cfg,
            active_exclusions,
            event_log,
            audio_levels,
            audio_level,
        }
    }

    /// Returns a `watch::Receiver` that receives every [`EngineStateSnapshot`] update.
    #[must_use]
    pub fn subscribe_state(&self) -> watch::Receiver<EngineStateSnapshot> {
        self.state_rx.clone()
    }

    /// Computes and returns the current [`EngineStateSnapshot`].
    #[must_use]
    pub fn get_full_state(&self) -> EngineStateSnapshot {
        let cfg = self.config.lock().map(|c| c.clone()).unwrap_or_default();
        let ordered = Self::collect_ordered_statuses(&cfg, &self.slots);
        Self::assemble_snapshot(cfg, &ordered, &self.state_machine, &self.audio_recorder)
    }

    /// Globally toggles call recording on or off (`engine/sync_manager.py:130-135`).
    pub fn set_recording_enabled(&self, enabled: bool) {
        if let Ok(mut cfg) = self.config.lock() {
            cfg.feeder.enable_feeder = enabled;
        }
        if let Ok(mut fdr) = self.feeder.lock() {
            fdr.config.enable_feeder = enabled;
        }
        if let Ok(mut rec) = self.audio_recorder.lock() {
            rec.set_recording_enabled(enabled);
        }
        let _ = self.state_tx.send(self.get_full_state());
        tracing::info!(enabled, "Master call audio recording toggled");
    }

    /// Hot-reloads configuration, updating hardware drivers cleanly if ports/enable flags changed
    /// (including newly added or removed extra radios) and restarting audio streams only if audio
    /// devices, channels, loopback, or enable flags changed.
    #[allow(clippy::needless_pass_by_value, clippy::too_many_lines)]
    pub fn update_config(&self, new_config: AppConfig) {
        let new_scanners: Vec<ScannerConfig> =
            new_config.all_scanners().into_iter().cloned().collect();
        let new_ids: HashSet<String> = new_scanners.iter().map(|s| s.id.clone()).collect();

        let (old_scanners_map, audio_restart_needed) = self.config.lock().map_or_else(
            |_| (HashMap::new(), true),
            |old| {
                let old_map: HashMap<String, ScannerConfig> = old
                    .all_scanners()
                    .into_iter()
                    .map(|s| (s.id.clone(), s.clone()))
                    .collect();
                let mut audio_changed = old_map.len() != new_scanners.len()
                    || old.audio_loopback.enabled != new_config.audio_loopback.enabled
                    || old.audio_loopback.output_device_index
                        != new_config.audio_loopback.output_device_index
                    || old.audio_loopback.output_device_name
                        != new_config.audio_loopback.output_device_name;
                if !audio_changed {
                    for sc in &new_scanners {
                        let Some(old_sc) = old_map.get(&sc.id) else {
                            audio_changed = true;
                            break;
                        };
                        if old_sc.audio_device_index != sc.audio_device_index
                            || old_sc.audio_device_name != sc.audio_device_name
                            || old_sc.audio_channel != sc.audio_channel
                            || (old_sc.enabled && old_sc.audio_enabled)
                                != (sc.enabled && sc.audio_enabled)
                        {
                            audio_changed = true;
                            break;
                        }
                    }
                }
                (old_map, audio_changed)
            },
        );

        if let Ok(mut cfg) = self.config.lock() {
            *cfg = new_config.clone();
        }

        // Remove and disconnect slots for radios removed from config
        let removed_drivers: Vec<Arc<Mutex<Option<AnyScannerDriver<T>>>>> = self
            .slots
            .lock()
            .map(|mut map| {
                let removed_ids: Vec<String> = map
                    .keys()
                    .filter(|id| !new_ids.contains(id.as_str()))
                    .cloned()
                    .collect();
                removed_ids
                    .into_iter()
                    .filter_map(|id| map.remove(&id).map(|slot| slot.driver))
                    .collect()
            })
            .unwrap_or_default();
        for drv_arc in removed_drivers {
            if let Ok(mut guard) = drv_arc.lock() {
                if let Some(drv) = guard.as_mut() {
                    drv.disconnect();
                }
                *guard = None;
            }
        }

        // Add new slots or rebuild existing slots whose transport/model/enable flags changed
        for sc in &new_scanners {
            let existing = self.slots.lock().ok().and_then(|map| {
                map.get(&sc.id)
                    .map(|slot| (Arc::clone(&slot.driver), Arc::clone(&slot.status)))
            });

            if let Some((drv_arc, st_arc)) = existing {
                let rebuild = old_scanners_map
                    .get(&sc.id)
                    .is_none_or(|old_sc| scanner_driver_settings_changed(old_sc, sc));
                if rebuild {
                    if let Ok(mut guard) = drv_arc.lock() {
                        if let Some(old_drv) = guard.as_mut() {
                            old_drv.disconnect();
                        }
                        if let Some(ref build) = self.driver_builder {
                            let fresh = build(sc.clone());
                            let st = fresh.status().clone();
                            *guard = Some(fresh);
                            if let Ok(mut s_guard) = st_arc.lock() {
                                *s_guard = st;
                            }
                        }
                    }
                    if !sc.enabled {
                        if let Ok(mut s_guard) = st_arc.lock() {
                            mark_status_disabled(&mut s_guard);
                        }
                    }
                }
            } else {
                let fresh_drv = self.driver_builder.as_ref().map(|build| build(sc.clone()));
                let mut initial_status = fresh_drv
                    .as_ref()
                    .map_or_else(|| default_status_for(sc), |d| d.status().clone());
                if !sc.enabled {
                    mark_status_disabled(&mut initial_status);
                }
                if let Ok(mut map) = self.slots.lock() {
                    map.insert(
                        sc.id.clone(),
                        ScannerSlot {
                            driver: Arc::new(Mutex::new(fresh_drv)),
                            status: Arc::new(Mutex::new(initial_status)),
                        },
                    );
                }
            }
        }

        if let Ok(mut fdr) = self.feeder.lock() {
            fdr.update_config(new_config.feeder.clone());
            let map: HashMap<String, ScannerConfig> = new_scanners
                .iter()
                .map(|sc| (sc.id.clone(), sc.clone()))
                .collect();
            fdr.update_scanner_configs(map);
        }
        if let Ok(mut rec) = self.audio_recorder.lock() {
            rec.hang_time_seconds = new_config.sync.hang_time_seconds;
            #[allow(clippy::cast_possible_truncation, clippy::unnecessary_cast)]
            rec.configure_loopback(
                new_config.audio_loopback.output_device_index,
                new_config.audio_loopback.output_device_name.clone(),
                new_config.audio_loopback.enabled,
                new_config.audio_loopback.volume as f32,
                &new_config.audio_loopback.pan_mode,
            );
            rec.set_recording_enabled(new_config.feeder.enable_feeder);
            if audio_restart_needed {
                Self::apply_audio_stream_config(&mut rec, &new_config);
                rec.restart_if_running();
            }
        }
        let _ = self.state_tx.send(self.get_full_state());
    }

    /// Synchronously executes a single poll + mutual-exclusion evaluation cycle at `now`.
    ///
    /// **Intentional Deviation from Python (`ACTIVE_CONTEXT.md` §3.4):**
    /// Polls every configured scanner independently so an error or timeout on one radio
    /// never discards the status or stalls mutual-exclusion/recording for healthy radios.
    #[must_use]
    pub fn poll_once_sync(&self, now: f64) -> EngineStateSnapshot {
        let cfg = self.config.lock().map(|c| c.clone()).unwrap_or_default();
        let specs = Self::collect_slot_specs(&cfg, &self.slots);

        for spec in specs {
            if !spec.enabled {
                if let Ok(mut st) = spec.status.lock() {
                    mark_status_disabled(&mut st);
                }
            } else if let Ok(mut drv_guard) = spec.driver.lock() {
                if let Some((status, detected_opt)) = poll_slot_with_autodetect(&mut drv_guard) {
                    if let Ok(mut st) = spec.status.lock() {
                        *st = status;
                    }
                    if let Some(detected) = detected_opt {
                        apply_detected_model(&self.config, &self.feeder, &spec.id, detected);
                    }
                }
            }
        }

        let cfg = self.config.lock().map(|c| c.clone()).unwrap_or_default();
        let ordered_statuses = Self::collect_ordered_statuses(&cfg, &self.slots);
        let actions = self
            .state_machine
            .lock()
            .map(|mut sm| sm.step_all(&cfg, &ordered_statuses, now))
            .unwrap_or_default();

        // Apply recording aborts first (Duplicate-abort before any save/dispatch)
        if let Ok(rec) = self.audio_recorder.lock() {
            for target_id in &actions.abort_sessions {
                rec.abort_session(target_id);
            }
        }

        // Send hardware skips
        for target_id in &actions.send_skips {
            let drv_arc = self
                .slots
                .lock()
                .ok()
                .and_then(|map| map.get(target_id).map(|s| Arc::clone(&s.driver)));
            if let Some(drv_arc) = drv_arc {
                if let Ok(mut g) = drv_arc.lock() {
                    if let Some(drv) = g.as_mut() {
                        let _ = drv.send_skip();
                    }
                }
            }
        }

        // Apply squelch open/close, hang-time expirations, and loopback mutes
        let status_map: HashMap<&str, &ScannerStatus> = ordered_statuses
            .iter()
            .map(|s| (s.scanner_id.as_str(), s))
            .collect();
        if let Ok(rec) = self.audio_recorder.lock() {
            for id in &actions.squelch_opens {
                if let Some(&st) = status_map.get(id.as_str()) {
                    rec.on_squelch_open(id, st);
                }
            }
            for id in &actions.squelch_closes {
                if let Some(&st) = status_map.get(id.as_str()) {
                    rec.on_squelch_close(id, st);
                }
            }
            rec.check_hang_time_expirations();
            for (id, mute) in &actions.loopback_mutes {
                rec.mute_scanner(id, *mute);
            }
        }

        let snapshot = Self::assemble_snapshot(
            cfg,
            &ordered_statuses,
            &self.state_machine,
            &self.audio_recorder,
        );
        let _ = self.state_tx.send(snapshot.clone());
        snapshot
    }

    /// Manually triggers a hardware skip on `scanner_id` (`POST /api/skip/{scanner_id}`).
    #[must_use]
    pub fn manual_skip(&self, scanner_id: &str) -> bool {
        let drv_arc = self
            .slots
            .lock()
            .ok()
            .and_then(|map| map.get(scanner_id).map(|s| Arc::clone(&s.driver)));
        if let Some(drv_arc) = drv_arc {
            if let Ok(mut g) = drv_arc.lock() {
                if let Some(drv) = g.as_mut() {
                    return drv.send_skip();
                }
            }
        }
        false
    }

    /// Synchronously resamples and dispatches a completed call (exposed for deterministic testing).
    #[must_use]
    pub fn dispatch_completed_call_sync(&self, call: &CompletedCall) -> DispatchResult {
        let cfg = self.config.lock().map(|c| c.clone()).unwrap_or_default();
        let payload = build_dispatch_payload(&cfg, call, now_unix_secs());
        if let Ok(fdr) = self.feeder.lock() {
            fdr.dispatch_call(payload)
        } else {
            DispatchResult {
                status: "error".to_string(),
                mode: None,
                audio_file: None,
                sidecar_file: None,
                message: None,
                warning: None,
                error: Some("Feeder mutex poisoned".to_string()),
                response: None,
            }
        }
    }

    /// Enqueues a completed call onto the async background dispatch worker pool without blocking.
    pub fn submit_completed_call(&self, call: CompletedCall) {
        if self.dispatch_tx.try_send(call.clone()).is_err() {
            let feeder = Arc::clone(&self.feeder);
            let cfg_arc = Arc::clone(&self.config);
            tokio::task::spawn_blocking(move || {
                if let (Ok(cfg), Ok(fdr)) = (cfg_arc.lock(), feeder.lock()) {
                    let payload = build_dispatch_payload(&cfg, &call, now_unix_secs());
                    let _ = fdr.dispatch_call(payload);
                }
            });
        }
    }

    /// Starts the background dispatch worker pool and independent scanner poll tasks,
    /// tracked via `JoinSet` and controlled by `CancellationToken` (`AGENTS.md` §2).
    #[allow(clippy::too_many_lines, clippy::similar_names)]
    pub fn start(&mut self) {
        self.cancel_token = CancellationToken::new();

        if let Ok(mut rec) = self.audio_recorder.lock() {
            rec.start();
        }

        // 1. Spawn bounded dispatch worker task
        if let Some(mut rx) = self.dispatch_rx.take() {
            let token = self.cancel_token.clone();
            let feeder = Arc::clone(&self.feeder);
            let cfg_arc = Arc::clone(&self.config);
            self.tasks.spawn(async move {
                loop {
                    tokio::select! {
                        () = token.cancelled() => {
                            // Drain any remaining completed calls before exit (Prime Directive 1: never lose a call)
                            while let Ok(call) = rx.try_recv() {
                                let fdr_c = Arc::clone(&feeder);
                                let cfg_c = Arc::clone(&cfg_arc);
                                let _ = tokio::task::spawn_blocking(move || {
                                    if let (Ok(cfg), Ok(fdr)) = (cfg_c.lock(), fdr_c.lock()) {
                                        let payload = build_dispatch_payload(&cfg, &call, now_unix_secs());
                                        let _ = fdr.dispatch_call(payload);
                                    }
                                }).await;
                            }
                            break;
                        }
                        Some(call) = rx.recv() => {
                            let fdr_c = Arc::clone(&feeder);
                            let cfg_c = Arc::clone(&cfg_arc);
                            let _ = tokio::task::spawn_blocking(move || {
                                if let (Ok(cfg), Ok(fdr)) = (cfg_c.lock(), fdr_c.lock()) {
                                    let payload = build_dispatch_payload(&cfg, &call, now_unix_secs());
                                    let _ = fdr.dispatch_call(payload);
                                }
                            }).await;
                        }
                    }
                }
            });
        }

        // 2. Spawn independent N-radio coordinator loop (polls each radio on its own blocking thread)
        let token = self.cancel_token.clone();
        let cfg_arc = Arc::clone(&self.config);
        let slots_arc = Arc::clone(&self.slots);
        let sm_arc = Arc::clone(&self.state_machine);
        let rec_arc = Arc::clone(&self.audio_recorder);
        let fdr_arc = Arc::clone(&self.feeder);
        let state_tx = self.state_tx.clone();

        self.tasks.spawn(async move {
            loop {
                let poll_ms = cfg_arc
                    .lock()
                    .map_or(150, |c| {
                        c.all_scanners()
                            .iter()
                            .map(|s| s.poll_interval_ms)
                            .min()
                            .unwrap_or(150)
                    })
                    .max(20);

                tokio::select! {
                    () = token.cancelled() => break,
                    () = tokio::time::sleep(Duration::from_millis(poll_ms)) => {
                        let cfg = cfg_arc.lock().map(|c| c.clone()).unwrap_or_default();
                        let specs = Self::collect_slot_specs(&cfg, &slots_arc);

                        let mut poll_tasks = JoinSet::new();
                        for spec in specs {
                            let cfg_c = Arc::clone(&cfg_arc);
                            let fdr_c = Arc::clone(&fdr_arc);
                            poll_tasks.spawn_blocking(move || {
                                if !spec.enabled {
                                    if let Ok(mut out) = spec.status.lock() {
                                        mark_status_disabled(&mut out);
                                    }
                                } else if let Ok(mut g) = spec.driver.lock() {
                                    if let Some((s, detected_opt)) = poll_slot_with_autodetect(&mut g) {
                                        if let Ok(mut out) = spec.status.lock() {
                                            *out = s;
                                        }
                                        if let Some(detected) = detected_opt {
                                            apply_detected_model(&cfg_c, &fdr_c, &spec.id, detected);
                                        }
                                    }
                                }
                            });
                        }
                        while poll_tasks.join_next().await.is_some() {}

                        let now = now_unix_secs();
                        let cfg = cfg_arc.lock().map(|c| c.clone()).unwrap_or_default();
                        let ordered_statuses = Self::collect_ordered_statuses(&cfg, &slots_arc);

                        let actions = sm_arc
                            .lock()
                            .map(|mut sm| sm.step_all(&cfg, &ordered_statuses, now))
                            .unwrap_or_default();

                        if let Ok(rec) = rec_arc.lock() {
                            for target_id in &actions.abort_sessions {
                                rec.abort_session(target_id);
                            }
                        }

                        let mut skip_tasks = JoinSet::new();
                        for target_id in &actions.send_skips {
                            let drv_skip = slots_arc
                                .lock()
                                .ok()
                                .and_then(|map| map.get(target_id).map(|s| Arc::clone(&s.driver)));
                            if let Some(drv_skip) = drv_skip {
                                skip_tasks.spawn_blocking(move || {
                                    if let Ok(mut g) = drv_skip.lock() {
                                        if let Some(drv) = g.as_mut() {
                                            let _ = drv.send_skip();
                                        }
                                    }
                                });
                            }
                        }
                        while skip_tasks.join_next().await.is_some() {}

                        let status_map: HashMap<&str, &ScannerStatus> = ordered_statuses
                            .iter()
                            .map(|s| (s.scanner_id.as_str(), s))
                            .collect();
                        if let Ok(rec) = rec_arc.lock() {
                            for id in &actions.squelch_opens {
                                if let Some(&st) = status_map.get(id.as_str()) {
                                    rec.on_squelch_open(id, st);
                                }
                            }
                            for id in &actions.squelch_closes {
                                if let Some(&st) = status_map.get(id.as_str()) {
                                    rec.on_squelch_close(id, st);
                                }
                            }
                            rec.check_hang_time_expirations();
                            for (id, mute) in &actions.loopback_mutes {
                                rec.mute_scanner(id, *mute);
                            }
                        }

                        let snapshot = Self::assemble_snapshot(
                            cfg,
                            &ordered_statuses,
                            &sm_arc,
                            &rec_arc,
                        );
                        let _ = state_tx.send(snapshot);
                    }
                }
            }
        });
    }

    /// Gracefully stops all background tasks, flushes in-flight dispatches, and disconnects drivers.
    pub async fn stop(&mut self) {
        self.cancel_token.cancel();
        while self.tasks.join_next().await.is_some() {}
        if let Ok(mut rec) = self.audio_recorder.lock() {
            rec.stop();
        }
        let drivers: Vec<Arc<Mutex<Option<AnyScannerDriver<T>>>>> = self
            .slots
            .lock()
            .map(|map| map.values().map(|slot| Arc::clone(&slot.driver)).collect())
            .unwrap_or_default();
        for drv_arc in drivers {
            if let Ok(mut g) = drv_arc.lock() {
                if let Some(drv) = g.as_mut() {
                    drv.disconnect();
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::float_cmp)]
mod tests {
    use super::*;
    use sc_core::{ExclusionMode, PriorityMode, ScannerModel};
    use sc_drivers::{create_driver_for_model, ReplayTransport};

    fn make_dma_active_transcript(tgid: &str, sys: &str, dept: &str, chan: &str) -> String {
        format!(
            "MDL,BCD996P2\rPWR,220,00851250\rGLG,{tgid},NFM,0,0,{sys},{dept},{chan},1,0,NONE,NONE,4\rSTS,011000,HOLD,{sys}        ,{dept}        ,{chan}        ,S0:----------   ,G:----------    \r"
        )
    }

    fn make_dma_conv_transcript(freq_str: &str, sys: &str, dept: &str, chan: &str) -> String {
        format!(
            "MDL,BCD996P2\rPWR,180,01557975\rGLG,{freq_str},NFM,0,0,{sys},{dept},{chan},1,0,NONE,NONE,3\rSTS,011000,SCAN,{sys}        ,{dept}        ,{chan}        ,S0:----------   ,G:----------    \r"
        )
    }

    #[test]
    fn test_two_scanner_mutual_exclusion_all_modes_and_duplicate_abort() {
        let mut config = AppConfig::default();
        config.scanner_a.model = ScannerModel::BCD996P2;
        config.scanner_b.model = ScannerModel::BCD996P2;
        config.sync.enable_sync = true;
        config.sync.exclusion_mode = ExclusionMode::TgidAndFreq;
        config.sync.priority_mode = PriorityMode::EqualPeers;
        config.sync.hang_time_seconds = 2.0;

        let resp_same_tgid =
            make_dma_active_transcript("10401", "Metro P25", "Fire", "Fire Dispatch");
        let resp_conv_same_freq =
            make_dma_conv_transcript("01557975", "St Francois", "EMS", "EMS 1");

        let transport_a = ReplayTransport::from_responses(vec![
            resp_same_tgid.clone(),
            resp_conv_same_freq.clone(),
            "KEY,SCAN,P,OK".to_string(),
        ]);
        let transport_b = ReplayTransport::from_responses(vec![
            resp_same_tgid.clone(),
            "KEY,SCAN,P,OK".to_string(),
            resp_conv_same_freq.clone(),
        ]);

        let drv_a = create_driver_for_model(config.scanner_a.clone(), transport_a);
        let drv_b = create_driver_for_model(config.scanner_b.clone(), transport_b);

        let engine = SyncManager::with_drivers(config.clone(), Some(drv_a), Some(drv_b));

        // Simulate Scanner B already having an active recording session before collision
        let dummy_status_b = ScannerStatus::new("scanner_b", "Scanner B", "BCD996P2");
        engine
            .audio_recorder
            .lock()
            .unwrap()
            .on_squelch_open("scanner_b", &dummy_status_b);
        assert!(engine.audio_recorder.lock().unwrap().streams["scanner_b"].has_active_session());

        // Tick 1 (t = 100.0): Both land on TGID 10401 -> Scanner B is skipped & its session is duplicate-aborted!
        let snap1 = engine.poll_once_sync(100.0);
        assert!(snap1.scanner_a.receiving);
        assert!(snap1.scanner_b.receiving);
        assert_eq!(snap1.event_log.len(), 1);
        assert_eq!(snap1.event_log[0].primary_id, "scanner_a");
        assert_eq!(snap1.event_log[0].target_id, "scanner_b");
        assert_eq!(snap1.event_log[0].tgid.as_deref(), Some("10401"));

        // Verify duplicate-abort cancelled Scanner B's recording while Scanner A started recording
        assert!(engine.audio_recorder.lock().unwrap().streams["scanner_a"].has_active_session());
        assert!(!engine.audio_recorder.lock().unwrap().streams["scanner_b"].has_active_session());

        // Verify active_exclusions holds 10401 for scanner_a
        assert_eq!(snap1.active_exclusions["10401"].holder, "scanner_a");

        // Tick 2 (t = 102.0): Test FREQ_ONLY mode on 155.7975 MHz with PRIMARY_SECONDARY (Scanner B primary)
        let mut cfg2 = config;
        cfg2.sync.exclusion_mode = ExclusionMode::FreqOnly;
        cfg2.sync.priority_mode = PriorityMode::PrimarySecondary;
        cfg2.sync.primary_scanner_id = "scanner_b".to_string();
        engine.update_config(cfg2);

        let snap2 = engine.poll_once_sync(102.0);
        assert_eq!(snap2.event_log.len(), 2);
        assert_eq!(snap2.event_log[1].primary_id, "scanner_b");
        assert_eq!(snap2.event_log[1].target_id, "scanner_a");
        assert!((snap2.event_log[1].freq.unwrap() - 155.7975).abs() < 0.0001);
    }

    #[test]
    fn test_fault_injection_one_scanner_disconnected_does_not_stall_healthy_scanner() {
        let mut config = AppConfig::default();
        config.scanner_a.model = ScannerModel::BCD996P2;
        config.scanner_b.model = ScannerModel::BCD996P2;

        // Scanner A is disconnected (fail_connect = true),
        // while Scanner B is connected and receiving an active call!
        let transport_a = ReplayTransport::new_disconnected(true);
        let transport_b = ReplayTransport::from_responses(vec![make_dma_active_transcript(
            "20202",
            "County P25",
            "Sheriff",
            "Sheriff Dispatch",
        )]);

        let drv_a = create_driver_for_model(config.scanner_a.clone(), transport_a);
        let drv_b = create_driver_for_model(config.scanner_b.clone(), transport_b);
        let engine = SyncManager::with_drivers(config, Some(drv_a), Some(drv_b));

        let snap = engine.poll_once_sync(500.0);
        assert!(!snap.scanner_a.connected);
        assert!(snap.scanner_b.connected);
        assert!(snap.scanner_b.receiving);
        assert_eq!(snap.scanner_b.tgid.as_deref(), Some("20202"));
        // Verify Scanner B opened squelch and started recording normally despite Scanner A failing!
        assert!(engine.audio_recorder.lock().unwrap().streams["scanner_b"].has_active_session());
    }

    #[test]
    fn test_disabled_scanner_status_line_and_skip_polling() {
        let mut config = AppConfig::default();
        config.scanner_b.enabled = false;

        let transport_a = ReplayTransport::from_responses(vec![make_dma_active_transcript(
            "10401",
            "County P25",
            "Fire",
            "Fire Dispatch",
        )]);
        let transport_b = ReplayTransport::new_disconnected(false);

        let driver_a = create_driver_for_model(config.scanner_a.clone(), transport_a);
        let driver_b = create_driver_for_model(config.scanner_b.clone(), transport_b);

        let engine = SyncManager::with_drivers(config, Some(driver_a), Some(driver_b));
        let snap = engine.poll_once_sync(100.0);

        assert!(snap.scanner_a.connected);
        assert!(!snap.scanner_b.connected);
        assert_eq!(snap.scanner_b.status_line, "DISABLED");
        assert_eq!(snap.scanner_b.system_name, "");
        assert_eq!(snap.scanner_b.channel_name, "");
    }

    #[test]
    fn test_hardware_samplerate_resampling_to_feeder_rate() {
        let mut config = AppConfig::default();
        config.feeder.sample_rate = 16_000;

        let mut status = ScannerStatus::new("scanner_a", "Scanner A", "BCD436HP");
        status.channel_name = "Dispatch 1".to_string();
        status.tgid = Some("10401".to_string());

        // 1.0 second of 48000 Hz 16-bit mono PCM = 48000 samples = 96000 bytes
        let input_pcm = vec![0_u8; 96_000];
        let call = CompletedCall {
            scanner_id: "scanner_a".to_string(),
            status,
            pcm_bytes: input_pcm,
            duration_seconds: 1.0,
            sample_rate: 48_000,
        };

        let payload = build_dispatch_payload(&config, &call, 1_790_184_600.0);
        let out_pcm = payload.audio_pcm.unwrap();
        // 1.0 second of 16000 Hz 16-bit mono PCM = 16000 samples = 32000 bytes
        assert_eq!(out_pcm.len(), 32_000);
    }

    #[test]
    fn test_completed_call_uid_reaches_pros_chunk() {
        let temp_dir = std::env::temp_dir().join(format!(
            "sc_engine_uid_e2e_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let mut config = AppConfig::default();
        config.feeder.enable_feeder = true;
        config.feeder.feeder_mode = sc_core::FeederMode::DirectoryDrop;
        config.feeder.inbox_directory = temp_dir.to_string_lossy().into_owned();
        config.feeder.audio_format = "MP3".to_string();
        config.feeder.enable_sidecar_json = true;
        config.feeder.sample_rate = 16_000;
        config.scanner_a.filename_template = Some("%TT %D %F %U2".to_string());
        config.scanner_a.tit2_template = Some("%S %TG %G %C %U1".to_string());

        let mut status = ScannerStatus::new("scanner_a", "Scanner A", "BCD436HP");
        status.system_name = "MOSWIN".to_string();
        status.dept_name = "Troop I".to_string();
        status.channel_name = "Dispatch 1".to_string();
        status.tgid = Some("155".to_string());
        status.frequency = Some(170.3875);
        status.unit_id = Some("720101".to_string());
        status.tone = Some("N 293".to_string());

        let call = CompletedCall {
            scanner_id: "scanner_a".to_string(),
            status,
            pcm_bytes: vec![0_u8; 32_000],
            duration_seconds: 1.0,
            sample_rate: 16_000,
        };

        let payload = build_dispatch_payload(&config, &call, 1_790_184_600.0);
        assert_eq!(payload.unit_id.as_deref(), Some("720101"));
        assert_eq!(payload.tone.as_deref(), Some("N 293"));

        let mut sc_configs = HashMap::new();
        sc_configs.insert("scanner_a".to_string(), config.scanner_a.clone());
        let feeder = ScanScribeFeeder::new(config.feeder.clone(), sc_configs);
        let res = feeder.dispatch_call(payload);
        assert_eq!(res.status, "success");

        let audio_path = std::path::PathBuf::from(res.audio_file.unwrap());
        assert!(audio_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("720101"));
        let mp3_bytes = std::fs::read(&audio_path).unwrap();
        let (pros_meta, _) = sc_metadata::parse_pros_chunk(&mp3_bytes).expect("pros chunk present");
        assert_eq!(pros_meta.uid, "720101");
        assert_eq!(pros_meta.uid_number, "720101");
        assert_eq!(pros_meta.tone, "N 293");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_three_scanner_n_way_mutual_exclusion_and_sync_disabled_mode() {
        let mut config = AppConfig::default();
        config.scanner_a.model = ScannerModel::BCD996P2;
        config.scanner_b.model = ScannerModel::BCD996P2;
        let mut radio_c = sc_core::ScannerConfig::new_radio("scanner_c", "Scanner C");
        radio_c.model = ScannerModel::BCD996P2;
        config.extra_scanners.push(radio_c.clone());

        config.sync.enable_sync = true;
        config.sync.exclusion_mode = ExclusionMode::TgidAndFreq;
        config.sync.priority_mode = PriorityMode::EqualPeers;
        config.sync.hang_time_seconds = 2.0;

        let resp_collision =
            make_dma_active_transcript("30301", "Region P25", "EMS", "EMS Dispatch");
        let resp_parallel = make_dma_active_transcript("30302", "Region P25", "Fire", "Fire Tac 1");

        let transport_a =
            ReplayTransport::from_responses(vec![resp_collision.clone(), resp_parallel.clone()]);
        let transport_b = ReplayTransport::from_responses(vec![
            resp_collision.clone(),
            "KEY,SCAN,P,OK".to_string(),
            resp_parallel.clone(),
        ]);
        let transport_c = ReplayTransport::from_responses(vec![
            resp_collision,
            "KEY,SCAN,P,OK".to_string(),
            resp_parallel,
            "KEY,SCAN,P,OK".to_string(),
        ]);

        let mut drivers = HashMap::new();
        drivers.insert(
            "scanner_a".to_string(),
            create_driver_for_model(config.scanner_a.clone(), transport_a),
        );
        drivers.insert(
            "scanner_b".to_string(),
            create_driver_for_model(config.scanner_b.clone(), transport_b),
        );
        drivers.insert(
            "scanner_c".to_string(),
            create_driver_for_model(radio_c, transport_c),
        );

        let engine = SyncManager::with_driver_map(config.clone(), drivers);

        // Pre-seed active recording on scanner_c to ensure N-way collision duplicate-aborts it
        let dummy_c = ScannerStatus::new("scanner_c", "Scanner C", "BCD996P2");
        engine
            .audio_recorder
            .lock()
            .unwrap()
            .on_squelch_open("scanner_c", &dummy_c);
        assert!(engine.audio_recorder.lock().unwrap().streams["scanner_c"].has_active_session());

        // Tick 1: All 3 radios land on TGID 30301 -> scanner_a keeps it, scanner_b and scanner_c skip & abort
        let snap1 = engine.poll_once_sync(100.0);
        assert_eq!(snap1.extra_scanners.len(), 1);
        assert_eq!(snap1.extra_scanners[0].scanner_id, "scanner_c");
        assert_eq!(snap1.active_exclusions["30301"].holder, "scanner_a");
        assert_eq!(snap1.event_log.len(), 2);
        let targets: HashSet<&str> = snap1
            .event_log
            .iter()
            .map(|e| e.target_id.as_str())
            .collect();
        assert!(targets.contains("scanner_b"));
        assert!(targets.contains("scanner_c"));

        {
            let rec = engine.audio_recorder.lock().unwrap();
            assert!(rec.streams["scanner_a"].has_active_session());
            assert!(!rec.streams["scanner_b"].has_active_session());
            assert!(!rec.streams["scanner_c"].has_active_session());
        }

        // Tick 2: Disable mutual exclusion engine -> all 3 radios record simultaneous traffic
        let mut cfg_no_sync = config;
        cfg_no_sync.sync.enable_sync = false;
        engine.update_config(cfg_no_sync);

        let snap2 = engine.poll_once_sync(105.0);
        assert_eq!(snap2.event_log.len(), 2);
        {
            let rec = engine.audio_recorder.lock().unwrap();
            assert!(rec.streams["scanner_a"].has_active_session());
            assert!(rec.streams["scanner_b"].has_active_session());
            assert!(rec.streams["scanner_c"].has_active_session());
        }
        assert!(engine.manual_skip("scanner_c"));
    }

    #[test]
    fn test_extra_scanner_templates_fault_isolation_and_dynamic_update_config() {
        let mut config = AppConfig::default();
        config.scanner_a.model = ScannerModel::BCD996P2;
        config.scanner_b.model = ScannerModel::BCD996P2;

        let mut radio_c = sc_core::ScannerConfig::new_radio("scanner_c", "Traffic Spotter");
        radio_c.model = ScannerModel::BCD996P2;
        radio_c.filename_template = Some("CUSTOM_C_%TG_%U2".to_string());
        radio_c.tit2_template = Some("C_%S_%C".to_string());
        config.extra_scanners.push(radio_c.clone());

        // Scanner B fails to connect, while A (155.7975 MHz) and C (TGID 40404 / 851.25 MHz) remain healthy
        let transport_a = ReplayTransport::from_responses(vec![make_dma_conv_transcript(
            "01557975",
            "State VHF",
            "Troop A",
            "Dispatch A",
        )]);
        let transport_b = ReplayTransport::new_disconnected(true);
        let transport_c = ReplayTransport::from_responses(vec![make_dma_active_transcript(
            "40404",
            "State P25",
            "Troop C",
            "Dispatch C",
        )]);

        let mut drivers = HashMap::new();
        drivers.insert(
            "scanner_a".to_string(),
            create_driver_for_model(config.scanner_a.clone(), transport_a),
        );
        drivers.insert(
            "scanner_b".to_string(),
            create_driver_for_model(config.scanner_b.clone(), transport_b),
        );
        drivers.insert(
            "scanner_c".to_string(),
            create_driver_for_model(radio_c, transport_c),
        );

        let engine = SyncManager::with_driver_map(config.clone(), drivers);
        let snap = engine.poll_once_sync(200.0);
        assert!(snap.scanner_a.receiving);
        assert!(!snap.scanner_b.connected);
        assert_eq!(snap.extra_scanners.len(), 1);
        assert!(snap.extra_scanners[0].receiving);
        assert!(engine.audio_recorder.lock().unwrap().streams["scanner_c"].has_active_session());

        // Verify per-radio custom templates resolve for extra_scanners IDs
        let mut st_c = ScannerStatus::new("scanner_c", "Traffic Spotter", "BCD996P2");
        st_c.system_name = "State P25".to_string();
        st_c.channel_name = "Dispatch C".to_string();
        st_c.tgid = Some("40404".to_string());
        let call_c = CompletedCall {
            scanner_id: "scanner_c".to_string(),
            status: st_c,
            pcm_bytes: vec![0_u8; 3200],
            duration_seconds: 0.1,
            sample_rate: 16_000,
        };
        let payload = build_dispatch_payload(&config, &call_c, 200.0);
        assert_eq!(
            payload.filename_template.as_deref(),
            Some("CUSTOM_C_%TG_%U2")
        );
        assert_eq!(payload.tit2_template.as_deref(), Some("C_%S_%C"));

        // Dynamically add a 4th radio and verify slot + stream registration
        let mut cfg_four = config.clone();
        cfg_four
            .extra_scanners
            .push(sc_core::ScannerConfig::new_radio("scanner_d", "Backup 4"));
        engine.update_config(cfg_four);
        let snap_four = engine.get_full_state();
        assert_eq!(snap_four.extra_scanners.len(), 2);
        assert!(engine
            .audio_recorder
            .lock()
            .unwrap()
            .streams
            .contains_key("scanner_d"));

        // Dynamically remove both extra radios and verify stream cleanup + wire JSON omission
        let mut cfg_two = config;
        cfg_two.extra_scanners.clear();
        engine.update_config(cfg_two);
        let snap_two = engine.get_full_state();
        assert_eq!(snap_two.extra_scanners, Vec::<ScannerStatus>::new());
        {
            let rec = engine.audio_recorder.lock().unwrap();
            assert!(!rec.streams.contains_key("scanner_c"));
            assert!(!rec.streams.contains_key("scanner_d"));
        }
        let encoded = serde_json::to_value(&snap_two).unwrap();
        assert!(encoded.get("extra_scanners").is_none());
    }
}
