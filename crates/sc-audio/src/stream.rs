//! Per-scanner audio capture stream, session state machine, and multi-scanner recorder manager.
//!
//! Ported from `audio/recorder.py:334-757` while strictly enforcing `AGENTS.md` §2 real-time
//! callback rules (zero allocation, zero locks, zero logging, zero syscalls inside `cpal` callbacks).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use sc_core::{AudioChannelMode, ScannerStatus};

use crate::devices::{resolve_input_device, resolve_output_device, resolved_device_name};
use crate::loopback::{fill_rt_output_callback, LoopbackMixer, PanMode, RtLoopbackShared};
use crate::preroll::PreRollRingBuffer;

fn sleep_interruptible(running: &AtomicBool, dur: Duration) {
    let deadline = Instant::now() + dur;
    while running.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let step = (deadline - now).min(Duration::from_millis(100));
        thread::sleep(step);
    }
}

fn make_stream_error_callback(
    xrun_count: Arc<AtomicU64>,
    err_count: Arc<AtomicU64>,
    fatal_flag: Arc<AtomicBool>,
) -> impl FnMut(cpal::Error) + Send + 'static {
    move |err: cpal::Error| {
        xrun_count.fetch_add(1, Ordering::Relaxed);
        err_count.fetch_add(1, Ordering::Relaxed);
        if matches!(
            err.kind(),
            cpal::ErrorKind::DeviceNotAvailable | cpal::ErrorKind::DeviceChanged
        ) {
            fatal_flag.store(true, Ordering::Relaxed);
        }
    }
}

/// Returns current UNIX epoch timestamp in seconds as `f64`.
#[must_use]
pub fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Returns `true` if `channel_name` is empty or a generic placeholder such as `"Scanning..."`.
///
/// Ported from `audio/recorder.py:356-362`.
#[must_use]
pub fn is_generic_channel(channel_name: &str) -> bool {
    matches!(
        channel_name.trim().to_ascii_lowercase().as_str(),
        "" | "scanning"
            | "scanning..."
            | "search"
            | "custom search"
            | "service search"
            | "none"
            | "blank"
            | "active call"
            | "channel"
            | "active channel"
            | "unknown channel"
    )
}

/// Returns `true` if `system_name` is empty or a generic placeholder such as `"Scanning..."`.
///
/// Ported from `audio/recorder.py:365-367`.
#[must_use]
pub fn is_generic_system(system_name: &str) -> bool {
    matches!(
        system_name.trim().to_ascii_lowercase().as_str(),
        "" | "scanning"
            | "scanning..."
            | "search"
            | "custom search"
            | "service search"
            | "none"
            | "blank"
    )
}

/// Returns `true` if `new_status` contains richer or non-generic metadata than `old_status`.
///
/// Ported from `audio/recorder.py:370-407`.
#[must_use]
pub fn should_update_session_status(
    old_status: &ScannerStatus,
    new_status: &ScannerStatus,
) -> bool {
    let old_ch_generic = is_generic_channel(&old_status.channel_name);
    let new_ch_generic = is_generic_channel(&new_status.channel_name);
    if old_ch_generic && !new_ch_generic {
        return true;
    }

    let old_sys_generic = is_generic_system(&old_status.system_name);
    let new_sys_generic = is_generic_system(&new_status.system_name);
    if old_sys_generic && !new_sys_generic {
        return true;
    }

    if old_status.tgid.as_deref().unwrap_or("").is_empty()
        && new_status.tgid.as_deref().is_some_and(|s| !s.is_empty())
    {
        return true;
    }

    if old_status.unit_id.as_deref().unwrap_or("").is_empty()
        && new_status.unit_id.as_deref().is_some_and(|s| !s.is_empty())
    {
        return true;
    }

    if old_status.frequency.is_none() && new_status.frequency.is_some() {
        return true;
    }

    if old_status.dept_name.trim().is_empty() && !new_status.dept_name.trim().is_empty() {
        return true;
    }

    false
}

/// Non-destructively merges richer fields from `incoming` into `existing` during an active call.
///
/// Captures late-arriving metadata (`unit_id`, `unit_id_name`, `dept_name`, `tgid`, `frequency`,
/// `tone`) without ever clobbering previously captured fields back to empty/`None`.
pub fn merge_session_status(existing: &mut ScannerStatus, incoming: &ScannerStatus) {
    if is_generic_channel(&existing.channel_name) && !is_generic_channel(&incoming.channel_name) {
        existing.channel_name.clone_from(&incoming.channel_name);
    }

    if is_generic_system(&existing.system_name) && !is_generic_system(&incoming.system_name) {
        existing.system_name.clone_from(&incoming.system_name);
    }

    if existing.dept_name.trim().is_empty() && !incoming.dept_name.trim().is_empty() {
        existing.dept_name.clone_from(&incoming.dept_name);
    }

    if existing.tgid.as_deref().unwrap_or("").is_empty()
        && incoming.tgid.as_deref().is_some_and(|s| !s.is_empty())
    {
        existing.tgid.clone_from(&incoming.tgid);
    }

    if existing.frequency.is_none() && incoming.frequency.is_some() {
        existing.frequency = incoming.frequency;
    }

    if let Some(uid) = incoming.unit_id.as_deref().filter(|s| !s.is_empty()) {
        let changed_uid = existing.unit_id.as_deref() != Some(uid);
        existing.unit_id = Some(uid.to_string());
        if changed_uid {
            existing.unit_id_name = incoming
                .unit_id_name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string);
        }
    }

    if let Some(name) = incoming
        .unit_id_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        existing.unit_id_name = Some(name.to_string());
    }

    if existing.tone.as_deref().unwrap_or("").is_empty()
        && incoming.tone.as_deref().is_some_and(|s| !s.is_empty())
    {
        existing.tone.clone_from(&incoming.tone);
    }

    if existing.modulation.trim().is_empty() && !incoming.modulation.trim().is_empty() {
        existing.modulation.clone_from(&incoming.modulation);
    }

    if incoming.rssi > existing.rssi {
        existing.rssi = incoming.rssi;
    }
}

fn names_conflict(a: &str, b: &str) -> bool {
    let a_norm = a.trim().to_ascii_lowercase();
    let b_norm = b.trim().to_ascii_lowercase();
    if a_norm.is_empty() || b_norm.is_empty() || a_norm == b_norm {
        return false;
    }
    // Uniden STS LCD lines truncate around 16 chars; tolerate long prefix truncations
    // while keeping short numeric distinctions like "Law 1" vs "Law 10" separate.
    if a_norm.len().min(b_norm.len()) >= 12
        && (a_norm.starts_with(&b_norm) || b_norm.starts_with(&a_norm))
    {
        return false;
    }
    true
}

/// Returns `true` when `incoming` represents a different radio channel/talkgroup than `existing`,
/// indicating that an active or hang-time recording session must split before recording resumes.
#[must_use]
pub fn is_different_channel(existing: &ScannerStatus, incoming: &ScannerStatus) -> bool {
    let ex_tgid = existing
        .tgid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let in_tgid = incoming
        .tgid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let systems_differ = !is_generic_system(&existing.system_name)
        && !is_generic_system(&incoming.system_name)
        && names_conflict(&existing.system_name, &incoming.system_name);
    let channels_differ = !is_generic_channel(&existing.channel_name)
        && !is_generic_channel(&incoming.channel_name)
        && names_conflict(&existing.channel_name, &incoming.channel_name);

    // 1. Trunked talkgroup identity wins over voice-grant frequency hops on the same system.
    if let (Some(t1), Some(t2)) = (ex_tgid, in_tgid) {
        return !t1.eq_ignore_ascii_case(t2) || systems_differ;
    }

    // 2. Distinct RF frequency indicates a different conventional channel (or trunk <-> conv switch).
    if let (Some(f1), Some(f2)) = (existing.frequency, incoming.frequency) {
        if (f1 - f2).abs() > 0.0015 {
            return true;
        }
    }

    // 3. Fallback when TGID/frequency are missing or identical (e.g. different TGID vs conventional).
    if ex_tgid.is_some() != in_tgid.is_some() && (channels_differ || systems_differ) {
        return true;
    }

    channels_differ || systems_differ
}

/// Returns `true` if `status` contains valid channel/system or frequency/TGID metadata.
///
/// Ported from `audio/recorder.py:410-414`.
#[must_use]
pub fn is_valid_metadata_status(status: &ScannerStatus) -> bool {
    !is_generic_channel(&status.channel_name)
        || !is_generic_system(&status.system_name)
        || status.tgid.as_deref().is_some_and(|s| !s.is_empty())
        || status.frequency.is_some()
}

/// Real-time safe (`AGENTS.md` §2) input callback demuxer and SPSC producer.
///
/// * **Zero heap allocations**
/// * **Zero `Mutex` / `RwLock`**
/// * **Zero logging or syscalls**
/// * Demuxes interleaved input frames according to `channel_mode`, computes the RMS VU meter
///   percentage into `live_level_pct`, and pushes mono `f32` samples into `producer`.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
pub fn push_rt_input_callback(
    interleaved: &[f32],
    channels: usize,
    channel_mode: AudioChannelMode,
    producer: &mut rtrb::Producer<f32>,
    live_level_pct: &AtomicU8,
    overflow_count: &AtomicU64,
) {
    if channels == 0 || interleaved.is_empty() {
        return;
    }

    let mut sum_sq = 0.0_f32;
    let mut frame_count = 0usize;

    for frame in interleaved.chunks_exact(channels) {
        let mono = if channels > 1 {
            match channel_mode {
                AudioChannelMode::Left => frame[0],
                AudioChannelMode::Right => frame[1],
                AudioChannelMode::Mono => f32::midpoint(frame[0], frame[1]),
            }
        } else {
            frame[0]
        };

        sum_sq += mono * mono;
        frame_count += 1;

        if producer.push(mono).is_err() {
            overflow_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    if frame_count > 0 {
        let rms = (sum_sq / (frame_count as f32)).sqrt();
        let pct = ((rms * 250.0) as u32).min(100) as u8;
        live_level_pct.store(pct, Ordering::Relaxed);
    }
}

/// Tracks an ongoing transmission's audio buffer and radio metadata snapshot.
///
/// Ported from `ActiveCallSession` in `audio/recorder.py:334-354`.
#[derive(Debug, Clone)]
pub struct ActiveCallSession {
    pub scanner_id: String,
    pub start_time: f64,
    pub last_active_time: f64,
    pub status: ScannerStatus,
    pub audio_chunks: Vec<Vec<u8>>,
    pub closed: bool,
}

impl ActiveCallSession {
    /// Creates a new `ActiveCallSession` initialized with `pre_buffer` PCM bytes.
    #[must_use]
    pub fn new(
        scanner_id: impl Into<String>,
        status_snapshot: ScannerStatus,
        pre_buffer: Vec<u8>,
    ) -> Self {
        let now = now_unix_secs();
        let audio_chunks = if pre_buffer.is_empty() {
            Vec::new()
        } else {
            vec![pre_buffer]
        };
        Self {
            scanner_id: scanner_id.into(),
            start_time: now,
            last_active_time: now,
            status: status_snapshot,
            audio_chunks,
            closed: false,
        }
    }

    /// Appends raw 16-bit little-endian PCM bytes to the active call session and refreshes `last_active_time`.
    pub fn append(&mut self, pcm_bytes: &[u8]) {
        if !pcm_bytes.is_empty() {
            self.audio_chunks.push(pcm_bytes.to_vec());
        }
        self.last_active_time = now_unix_secs();
    }

    /// Concatenates and returns all buffered PCM bytes for this call session.
    #[must_use]
    pub fn get_full_pcm(&self) -> Vec<u8> {
        let total_len: usize = self.audio_chunks.iter().map(Vec::len).sum();
        let mut out = Vec::with_capacity(total_len);
        for chunk in &self.audio_chunks {
            out.extend_from_slice(chunk);
        }
        out
    }

    /// Returns the transmission duration in seconds (`last_active_time - start_time`).
    #[must_use]
    pub fn duration(&self) -> f64 {
        (self.last_active_time - self.start_time).max(0.0)
    }
}

/// Completed transmission payload emitted when a recording session's hang time expires.
#[derive(Debug, Clone)]
pub struct CompletedCall {
    pub scanner_id: String,
    pub status: ScannerStatus,
    pub pcm_bytes: Vec<u8>,
    pub duration_seconds: f64,
    pub sample_rate: u32,
}

/// Callback signature invoked when a call transmission finishes hang time and is ready for dispatch.
pub type DispatchCallback = Arc<dyn Fn(CompletedCall) + Send + Sync>;

/// Internal mutable recording state shared between the per-scanner worker thread and control calls.
/// Never touched by the real-time `cpal` callback thread.
struct StreamSessionState {
    pre_buffer: PreRollRingBuffer,
    active_session: Option<ActiveCallSession>,
    pending_release: Option<ActiveCallSession>,
    recording_enabled: bool,
}

/// Dedicated audio capture stream and session state machine for a single scanner.
///
/// Ported from `SingleScannerAudioStream` (`audio/recorder.py:417-636`).
pub struct SingleScannerAudioStream {
    pub scanner_id: String,
    pub device_index: Option<u32>,
    pub device_name: Option<String>,
    pub channel_mode: AudioChannelMode,
    pub sample_rate: u32,
    active_sample_rate: Arc<AtomicU32>,
    pub hang_time_seconds: f64,
    pub min_duration_seconds: f64,
    pub enabled: bool,
    dispatch_callback: Option<DispatchCallback>,
    state: Arc<Mutex<StreamSessionState>>,
    live_level_pct: Arc<AtomicU8>,
    xrun_count: Arc<AtomicU64>,
    running: Arc<AtomicBool>,
    worker_handle: Option<JoinHandle<()>>,
}

impl SingleScannerAudioStream {
    /// Creates a new `SingleScannerAudioStream`.
    #[must_use]
    #[allow(
        clippy::too_many_arguments,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    pub fn new(
        scanner_id: impl Into<String>,
        device_index: Option<u32>,
        device_name: Option<String>,
        channel_mode: AudioChannelMode,
        sample_rate: u32,
        hang_time_seconds: f64,
        min_duration_seconds: f64,
        enabled: bool,
        dispatch_callback: Option<DispatchCallback>,
    ) -> Self {
        let sr = sample_rate.max(8000);
        let pre_cap = (f64::from(sr) * 2.0) as usize;
        Self {
            scanner_id: scanner_id.into(),
            device_index,
            device_name,
            channel_mode,
            sample_rate: sr,
            active_sample_rate: Arc::new(AtomicU32::new(sr)),
            hang_time_seconds,
            min_duration_seconds,
            enabled,
            dispatch_callback,
            state: Arc::new(Mutex::new(StreamSessionState {
                pre_buffer: PreRollRingBuffer::new(pre_cap),
                active_session: None,
                pending_release: None,
                recording_enabled: true,
            })),
            live_level_pct: Arc::new(AtomicU8::new(0)),
            xrun_count: Arc::new(AtomicU64::new(0)),
            running: Arc::new(AtomicBool::new(false)),
            worker_handle: None,
        }
    }

    /// Sets whether recording is enabled for this scanner stream.
    pub fn set_recording_enabled(&self, enabled: bool) {
        if let Ok(mut guard) = self.state.lock() {
            guard.recording_enabled = enabled;
        }
    }

    /// Returns the live VU meter percentage (`0..=100`).
    #[must_use]
    pub fn live_level_pct(&self) -> u8 {
        if self.enabled && self.running.load(Ordering::Relaxed) {
            self.live_level_pct.load(Ordering::Relaxed)
        } else {
            0
        }
    }

    /// Returns the number of callback buffer overflows or stream errors observed.
    #[must_use]
    pub fn xrun_count(&self) -> u64 {
        self.xrun_count.load(Ordering::Relaxed)
    }

    /// Returns `true` if an `ActiveCallSession` is currently open.
    #[must_use]
    pub fn has_active_session(&self) -> bool {
        self.state.lock().is_ok_and(|g| g.active_session.is_some())
    }

    /// Returns `true` if a session is waiting in its hang-time window (`pending_release`).
    #[must_use]
    pub fn has_pending_release(&self) -> bool {
        self.state.lock().is_ok_and(|g| g.pending_release.is_some())
    }

    /// Feeds raw 16-bit little-endian PCM bytes directly into the pre-roll buffer and active session
    /// (used by deterministic tests and worker threads).
    pub fn feed_pcm_bytes(&self, pcm_bytes: &[u8]) {
        if pcm_bytes.len() < 2 {
            return;
        }
        let mut samples = Vec::with_capacity(pcm_bytes.len() / 2);
        for pair in pcm_bytes.chunks_exact(2) {
            samples.push(i16::from_le_bytes([pair[0], pair[1]]));
        }
        if let Ok(mut guard) = self.state.lock() {
            if !guard.recording_enabled {
                return;
            }
            guard.pre_buffer.write(&samples);
            if let Some(session) = &mut guard.active_session {
                session.append(pcm_bytes);
            }
        }
    }

    /// Starts the hardware `cpal` input stream and its dedicated self-healing worker thread.
    #[allow(
        clippy::too_many_lines,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    pub fn start(
        &mut self,
        loopback_mixer: Option<Arc<Mutex<LoopbackMixer>>>,
        mut rt_loopback_producer: Option<rtrb::Producer<f32>>,
    ) {
        if self.running.load(Ordering::Relaxed) || !self.enabled {
            return;
        }

        let running_flag = Arc::clone(&self.running);
        running_flag.store(true, Ordering::SeqCst);

        let level_cb = Arc::clone(&self.live_level_pct);
        let xrun_cb = Arc::clone(&self.xrun_count);
        let ch_mode = self.channel_mode;
        let dev_name = self.device_name.clone();
        let dev_idx = self.device_index;
        let active_sr = Arc::clone(&self.active_sample_rate);

        // Spawn dedicated worker thread to own the cpal::Stream (!Send on WASAPI),
        // retry on transient failures/disconnects, and drain the SPSC ring.
        let worker_running = Arc::clone(&self.running);
        let worker_state = Arc::clone(&self.state);
        let scanner_id_clone = self.scanner_id.clone();
        let handle = thread::Builder::new()
            .name(format!("sc-audio-{}", self.scanner_id))
            .spawn(move || {
                let mut f32_batch = Vec::with_capacity(1024);
                let mut i16_batch = Vec::with_capacity(1024);
                let mut pcm_bytes = Vec::with_capacity(2048);
                let mut backoff_secs = 2_u64;

                while worker_running.load(Ordering::Relaxed) {
                    let Some(thread_dev) = resolve_input_device(dev_name.as_deref(), dev_idx)
                    else {
                        tracing::warn!(
                            scanner_id = %scanner_id_clone,
                            device_name = ?dev_name,
                            device_index = ?dev_idx,
                            backoff_secs,
                            "No audio input device available; retrying"
                        );
                        sleep_interruptible(&worker_running, Duration::from_secs(backoff_secs));
                        backoff_secs = (backoff_secs * 2).min(15);
                        continue;
                    };
                    let actual_dev_name = resolved_device_name(&thread_dev);
                    let default_cfg = match thread_dev.default_input_config() {
                        Ok(cfg) => cfg,
                        Err(err) => {
                            tracing::warn!(
                                scanner_id = %scanner_id_clone,
                                device = %actual_dev_name,
                                error = %err,
                                backoff_secs,
                                "Could not query default input config; retrying"
                            );
                            sleep_interruptible(&worker_running, Duration::from_secs(backoff_secs));
                            backoff_secs = (backoff_secs * 2).min(15);
                            continue;
                        }
                    };

                    let hw_rate = default_cfg.sample_rate();
                    let hw_channels = default_cfg.channels().clamp(1, 2);
                    let sample_format = default_cfg.sample_format();
                    active_sr.store(hw_rate, Ordering::Relaxed);

                    if let Ok(mut guard) = worker_state.lock() {
                        guard.pre_buffer =
                            PreRollRingBuffer::new((f64::from(hw_rate) * 2.0) as usize);
                    }

                    let ring_capacity = (hw_rate as usize) * 2;
                    let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(ring_capacity);
                    let ch_usize = usize::from(hw_channels);
                    let stream_err_count = Arc::new(AtomicU64::new(0));
                    let stream_fatal = Arc::new(AtomicBool::new(false));
                    let level_cb_inner = Arc::clone(&level_cb);
                    let xrun_cb_inner = Arc::clone(&xrun_cb);

                    let stream_cfg = StreamConfig {
                        channels: hw_channels,
                        sample_rate: hw_rate,
                        buffer_size: cpal::BufferSize::Default,
                    };
                    let err_cb = make_stream_error_callback(
                        Arc::clone(&xrun_cb),
                        Arc::clone(&stream_err_count),
                        Arc::clone(&stream_fatal),
                    );

                    let stream_res = match sample_format {
                        SampleFormat::F32 => thread_dev.build_input_stream(
                            stream_cfg,
                            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                                push_rt_input_callback(
                                    data,
                                    ch_usize,
                                    ch_mode,
                                    &mut producer,
                                    &level_cb_inner,
                                    &xrun_cb_inner,
                                );
                            },
                            err_cb,
                            None,
                        ),
                        SampleFormat::I16 => {
                            let mut f32_scratch = [0.0_f32; 4096];
                            thread_dev.build_input_stream(
                                stream_cfg,
                                move |data: &[i16], _: &cpal::InputCallbackInfo| {
                                    for chunk in data.chunks(f32_scratch.len()) {
                                        for (dst, &src) in f32_scratch.iter_mut().zip(chunk.iter())
                                        {
                                            *dst = f32::from(src) / 32768.0;
                                        }
                                        push_rt_input_callback(
                                            &f32_scratch[..chunk.len()],
                                            ch_usize,
                                            ch_mode,
                                            &mut producer,
                                            &level_cb_inner,
                                            &xrun_cb_inner,
                                        );
                                    }
                                },
                                err_cb,
                                None,
                            )
                        }
                        other => {
                            tracing::warn!(
                                scanner_id = %scanner_id_clone,
                                device = %actual_dev_name,
                                ?other,
                                backoff_secs,
                                "Unsupported input sample format; retrying"
                            );
                            sleep_interruptible(&worker_running, Duration::from_secs(backoff_secs));
                            backoff_secs = (backoff_secs * 2).min(15);
                            continue;
                        }
                    };

                    let stream = match stream_res {
                        Ok(s) => s,
                        Err(err) => {
                            tracing::warn!(
                                scanner_id = %scanner_id_clone,
                                device = %actual_dev_name,
                                error = %err,
                                backoff_secs,
                                "Could not build audio input stream; retrying"
                            );
                            sleep_interruptible(&worker_running, Duration::from_secs(backoff_secs));
                            backoff_secs = (backoff_secs * 2).min(15);
                            continue;
                        }
                    };

                    if let Err(err) = stream.play() {
                        tracing::warn!(
                            scanner_id = %scanner_id_clone,
                            device = %actual_dev_name,
                            error = %err,
                            backoff_secs,
                            "Could not play audio input stream; retrying"
                        );
                        sleep_interruptible(&worker_running, Duration::from_secs(backoff_secs));
                        backoff_secs = (backoff_secs * 2).min(15);
                        continue;
                    }

                    backoff_secs = 2;
                    tracing::info!(
                        scanner_id = %scanner_id_clone,
                        device = %actual_dev_name,
                        sample_rate = hw_rate,
                        channels = hw_channels,
                        channel_mode = ?ch_mode,
                        "Audio capture stream started"
                    );
                    let _stream_guard = stream;
                    let mut last_err_seen = 0_u64;
                    let mut last_err_log = Instant::now();

                    while worker_running.load(Ordering::Relaxed) {
                        if last_err_log.elapsed() >= Duration::from_secs(2) {
                            let cur_errs = stream_err_count.load(Ordering::Relaxed);
                            if cur_errs > last_err_seen {
                                tracing::warn!(
                                    scanner_id = %scanner_id_clone,
                                    device = %actual_dev_name,
                                    new_errors = cur_errs - last_err_seen,
                                    total_errors = cur_errs,
                                    "Audio input stream backend errors observed"
                                );
                                last_err_seen = cur_errs;
                            }
                            last_err_log = Instant::now();
                        }

                        if stream_fatal.load(Ordering::Relaxed) {
                            tracing::warn!(
                                scanner_id = %scanner_id_clone,
                                device = %actual_dev_name,
                                "Audio input device disconnected or changed; rebuilding stream"
                            );
                            break;
                        }

                        let avail = consumer.slots();
                        if avail == 0 {
                            thread::sleep(Duration::from_millis(5));
                            continue;
                        }

                        f32_batch.clear();
                        i16_batch.clear();
                        pcm_bytes.clear();

                        let to_pop = avail.min(2048);
                        for _ in 0..to_pop {
                            if let Ok(sample) = consumer.pop() {
                                f32_batch.push(sample);
                                let clamped = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
                                i16_batch.push(clamped);
                                pcm_bytes.extend_from_slice(&clamped.to_le_bytes());
                            }
                        }

                        if let Some(mixer_arc) = &loopback_mixer {
                            if let Ok(mut mixer) = mixer_arc.lock() {
                                let processed =
                                    mixer.push_audio(&scanner_id_clone, &f32_batch, hw_rate);
                                if let Some(rt_prod) = &mut rt_loopback_producer {
                                    for &s in &processed {
                                        let _ = rt_prod.push(s);
                                    }
                                }
                            }
                        }

                        if let Ok(mut guard) = worker_state.lock() {
                            if guard.recording_enabled {
                                guard.pre_buffer.write(&i16_batch);
                                if let Some(session) = &mut guard.active_session {
                                    session.append(&pcm_bytes);
                                }
                            }
                        }
                    }

                    level_cb.store(0, Ordering::Relaxed);
                    if worker_running.load(Ordering::Relaxed) {
                        sleep_interruptible(&worker_running, Duration::from_secs(backoff_secs));
                        backoff_secs = (backoff_secs * 2).min(15);
                    }
                }
            });

        if let Ok(h) = handle {
            self.worker_handle = Some(h);
        } else {
            self.running.store(false, Ordering::SeqCst);
        }
    }

    /// Stops the hardware stream and joins the worker thread cleanly.
    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(handle) = self.worker_handle.take() {
            // Worker exits within 5ms once running is false
            let _ = handle.join();
        }
        self.live_level_pct.store(0, Ordering::Relaxed);
    }

    /// Handles squelch open for this scanner (`audio/recorder.py:551-583`), splitting cleanly if
    /// the scanner jumped to a different channel/talkgroup during hang-time or mid-transmission.
    pub fn on_squelch_open(&self, status_snapshot: &ScannerStatus) {
        let to_dispatch = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            if !guard.recording_enabled {
                return;
            }

            if let Some(mut session) = guard.pending_release.take() {
                if is_different_channel(&session.status, status_snapshot) {
                    let pre_roll = guard.pre_buffer.get_preroll_bytes();
                    guard.pre_buffer.clear();
                    let new_session = ActiveCallSession::new(
                        self.scanner_id.clone(),
                        status_snapshot.clone(),
                        pre_roll,
                    );
                    guard.active_session = Some(new_session);
                    tracing::info!(
                        scanner_id = %self.scanner_id,
                        prev_channel = %session.status.channel_name,
                        prev_tgid = ?session.status.tgid,
                        new_channel = %status_snapshot.channel_name,
                        new_tgid = ?status_snapshot.tgid,
                        "Channel switch during hang-time -> Split recording"
                    );
                    Some(session)
                } else {
                    let gap_pcm = guard.pre_buffer.get_preroll_bytes();
                    guard.pre_buffer.clear();
                    session.append(&gap_pcm);
                    merge_session_status(&mut session.status, status_snapshot);
                    guard.active_session = Some(session);
                    None
                }
            } else if let Some(active) = &mut guard.active_session {
                if is_different_channel(&active.status, status_snapshot) {
                    let Some(mut prev_session) = guard.active_session.take() else {
                        return;
                    };
                    prev_session.last_active_time = now_unix_secs();
                    guard.pre_buffer.clear();
                    let new_session = ActiveCallSession::new(
                        self.scanner_id.clone(),
                        status_snapshot.clone(),
                        Vec::new(),
                    );
                    guard.active_session = Some(new_session);
                    tracing::info!(
                        scanner_id = %self.scanner_id,
                        prev_channel = %prev_session.status.channel_name,
                        prev_tgid = ?prev_session.status.tgid,
                        new_channel = %status_snapshot.channel_name,
                        new_tgid = ?status_snapshot.tgid,
                        "Channel switch while active -> Split recording"
                    );
                    Some(prev_session)
                } else {
                    merge_session_status(&mut active.status, status_snapshot);
                    None
                }
            } else {
                let pre_roll = guard.pre_buffer.get_preroll_bytes();
                guard.pre_buffer.clear();
                let session = ActiveCallSession::new(
                    self.scanner_id.clone(),
                    status_snapshot.clone(),
                    pre_roll,
                );
                guard.active_session = Some(session);
                tracing::info!(
                    scanner_id = %self.scanner_id,
                    channel = %status_snapshot.channel_name,
                    tgid = ?status_snapshot.tgid,
                    freq = ?status_snapshot.frequency,
                    "Squelch Open -> Started recording"
                );
                None
            }
        };

        if let Some(session) = to_dispatch {
            self.finalize_and_dispatch(session);
        }
    }

    /// Transitions an active call session into its hang-time window (`audio/recorder.py:584-590`)
    /// and clears the pre-roll buffer so prior channel tail audio cannot bleed into a new channel.
    pub fn on_squelch_close(&self, _status_snapshot: &ScannerStatus) {
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        if let Some(mut session) = guard.active_session.take() {
            session.last_active_time = now_unix_secs();
            guard.pending_release = Some(session);
        }
        guard.pre_buffer.clear();
    }

    /// Immediately cancels and discards any ongoing or pending recording session due to mutual exclusion
    /// (`audio/recorder.py:591-602`), clearing any buffered pre-roll from the aborted call.
    pub fn abort_session(&self) {
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        if guard.active_session.is_some() || guard.pending_release.is_some() {
            tracing::info!(
                scanner_id = %self.scanner_id,
                "Recording session aborted due to mutual exclusion"
            );
        }
        guard.active_session = None;
        guard.pending_release = None;
        guard.pre_buffer.clear();
    }

    /// Checks whether a pending session's hang time has elapsed and dispatches it if complete
    /// (`audio/recorder.py:603-635`).
    pub fn check_hang_time(&self) {
        let to_dispatch = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            if let Some(pending) = &guard.pending_release {
                if now_unix_secs() - pending.last_active_time >= self.hang_time_seconds {
                    guard.pending_release.take()
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some(session) = to_dispatch {
            self.finalize_and_dispatch(session);
        }
    }

    fn finalize_and_dispatch(&self, session: ActiveCallSession) {
        let pcm = session.get_full_pcm();
        let dur = session.duration();

        if dur < self.min_duration_seconds || pcm.len() < 1000 {
            tracing::debug!(
                scanner_id = %self.scanner_id,
                duration = dur,
                bytes = pcm.len(),
                "Discarded brief transmission"
            );
            return;
        }

        let actual_rate = self.active_sample_rate.load(Ordering::Relaxed);
        tracing::info!(
            scanner_id = %self.scanner_id,
            duration = dur,
            bytes = pcm.len(),
            sample_rate = actual_rate,
            "Transmission complete; dispatching recording"
        );

        if let Some(cb) = &self.dispatch_callback {
            cb(CompletedCall {
                scanner_id: session.scanner_id,
                status: session.status,
                pcm_bytes: pcm,
                duration_seconds: dur,
                sample_rate: actual_rate,
            });
        }
    }
}

impl Drop for SingleScannerAudioStream {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Multi-scanner audio recorder and real-time playback loopback monitor manager.
///
/// Ported from `ScannerAudioRecorder` (`audio/recorder.py:638-757`).
pub struct ScannerAudioRecorder {
    pub sample_rate: u32,
    pub hang_time_seconds: f64,
    pub min_duration_seconds: f64,
    dispatch_callback: Option<DispatchCallback>,
    pub streams: HashMap<String, SingleScannerAudioStream>,
    pub loopback_mixer: Arc<Mutex<LoopbackMixer>>,
    output_device_index: Option<u32>,
    output_device_name: Option<String>,
    output_running: Arc<AtomicBool>,
    output_handle: Option<JoinHandle<()>>,
    rt_loopback_shared: Arc<RtLoopbackShared>,
    pub recording_enabled: bool,
    running: bool,
}

impl ScannerAudioRecorder {
    /// Creates a new `ScannerAudioRecorder`.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        sample_rate: u32,
        hang_time_seconds: f64,
        min_duration_seconds: f64,
        dispatch_callback: Option<DispatchCallback>,
        loopback_output_device: Option<u32>,
        loopback_output_name: Option<String>,
        loopback_enabled: bool,
        loopback_volume: f32,
        loopback_pan_mode: &str,
    ) -> Self {
        let pan = PanMode::from_str_name(loopback_pan_mode);
        let sr = sample_rate.max(8000);
        Self {
            sample_rate: sr,
            hang_time_seconds,
            min_duration_seconds,
            dispatch_callback,
            streams: HashMap::new(),
            loopback_mixer: Arc::new(Mutex::new(LoopbackMixer::new(
                loopback_enabled,
                loopback_volume,
                pan,
                44_100,
            ))),
            output_device_index: loopback_output_device,
            output_device_name: loopback_output_name,
            output_running: Arc::new(AtomicBool::new(false)),
            output_handle: None,
            rt_loopback_shared: RtLoopbackShared::new(pan, 2048),
            recording_enabled: true,
            running: false,
        }
    }

    /// Configures or updates a scanner's capture stream (`scanner_a` or `scanner_b`).
    pub fn configure_scanner(
        &mut self,
        scanner_id: &str,
        device_index: Option<u32>,
        device_name: Option<String>,
        channel_mode: AudioChannelMode,
        enabled: bool,
    ) {
        if let Some(mut old) = self.streams.remove(scanner_id) {
            old.stop();
        }
        let stream = SingleScannerAudioStream::new(
            scanner_id.to_string(),
            device_index,
            device_name,
            channel_mode,
            self.sample_rate,
            self.hang_time_seconds,
            self.min_duration_seconds,
            enabled,
            self.dispatch_callback.clone(),
        );
        stream.set_recording_enabled(self.recording_enabled);
        self.streams.insert(scanner_id.to_string(), stream);
    }

    /// Updates loopback monitor configuration.
    pub fn configure_loopback(
        &mut self,
        output_device_index: Option<u32>,
        output_device_name: Option<String>,
        enabled: bool,
        volume: f32,
        pan_mode: &str,
    ) {
        let pan = PanMode::from_str_name(pan_mode);
        self.output_device_index = output_device_index;
        self.output_device_name = output_device_name;
        self.rt_loopback_shared
            .pan_mode
            .store(pan as u8, Ordering::Relaxed);
        if let Ok(mut mixer) = self.loopback_mixer.lock() {
            mixer.enabled = enabled;
            mixer.volume = volume.clamp(0.0, 1.0);
            mixer.pan_mode = pan;
        }
    }

    /// Mutes or unmutes a scanner in the loopback monitor with a 15 ms de-click gain ramp.
    pub fn mute_scanner(&self, scanner_id: &str, mute: bool) {
        if let Ok(mut mixer) = self.loopback_mixer.lock() {
            mixer.mute_scanner(scanner_id, mute);
        }
    }

    /// Enables or disables call recording across all scanner streams.
    pub fn set_recording_enabled(&mut self, enabled: bool) {
        self.recording_enabled = enabled;
        for stream in self.streams.values() {
            stream.set_recording_enabled(enabled);
        }
    }

    /// Starts hardware loopback output and per-scanner capture streams.
    #[allow(clippy::too_many_lines)]
    pub fn start(&mut self) {
        if self.running {
            return;
        }
        self.running = true;

        let (prod_a, mut cons_a) = rtrb::RingBuffer::<f32>::new(96_000);
        let (prod_b, mut cons_b) = rtrb::RingBuffer::<f32>::new(96_000);

        // Start loopback output stream if enabled and an output device is present
        let loopback_enabled = self.loopback_mixer.lock().is_ok_and(|m| m.enabled);
        if loopback_enabled {
            let shared = Arc::clone(&self.rt_loopback_shared);
            let out_name = self.output_device_name.clone();
            let out_idx = self.output_device_index;
            let out_run = Arc::clone(&self.output_running);
            let mixer_arc = Arc::clone(&self.loopback_mixer);
            out_run.store(true, Ordering::SeqCst);

            if let Ok(h) = thread::Builder::new()
                .name("sc-audio-loopback".to_string())
                .spawn(move || {
                    let mut backoff_secs = 2_u64;
                    let mut out_cons_pair = Some((cons_a, cons_b));

                    // Wait: rebuilds inside retry loop reuse cons_a / cons_b seamlessly via Option take+put back?
                    // Even simpler: cpal closure owns `cons_a` / `cons_b`, so only retry resolving the device
                    // BEFORE handing `cons_a` / `cons_b` to `build_output_stream` — or return early only if fatal?
                    // Wait: if build_output_stream or play fails, `Err` drops the closure (which would drop cons_a/b)!
                    // Instead, keep attempting resolve + default_output_config BEFORE consuming cons_a/cons_b!
                    let mut bound_dev: Option<(cpal::Device, String, u32, u16)> = None;
                    while out_run.load(Ordering::Relaxed) {
                        if let Some(dev) = resolve_output_device(out_name.as_deref(), out_idx) {
                            let actual_name = resolved_device_name(&dev);
                            match dev.default_output_config() {
                                Ok(def_out) => {
                                    let out_rate = def_out.sample_rate();
                                    let out_ch = def_out.channels().clamp(1, 2);
                                    bound_dev = Some((dev, actual_name, out_rate, out_ch));
                                    break;
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        device = %actual_name,
                                        error = %err,
                                        backoff_secs,
                                        "Could not query default output config; retrying"
                                    );
                                }
                            }
                        } else {
                            tracing::warn!(
                                device_name = ?out_name,
                                device_index = ?out_idx,
                                backoff_secs,
                                "No audio loopback output device available; retrying"
                            );
                        }
                        sleep_interruptible(&out_run, Duration::from_secs(backoff_secs));
                        backoff_secs = (backoff_secs * 2).min(15);
                    }

                    let Some((thread_out_dev, actual_name, out_rate, out_ch)) = bound_dev else {
                        out_run.store(false, Ordering::SeqCst);
                        return;
                    };

                    if let Ok(mut mixer) = mixer_arc.lock() {
                        mixer.samplerate = out_rate;
                    }
                    let cfg = StreamConfig {
                        channels: out_ch,
                        sample_rate: out_rate,
                        buffer_size: cpal::BufferSize::Default,
                    };
                    let ch_usize = usize::from(out_ch);
                    let err_xrun = Arc::new(AtomicU64::new(0));
                    let stream_err_count = Arc::new(AtomicU64::new(0));
                    let stream_fatal = Arc::new(AtomicBool::new(false));
                    let err_cb = make_stream_error_callback(
                        err_xrun,
                        Arc::clone(&stream_err_count),
                        Arc::clone(&stream_fatal),
                    );
                    if let Some((mut ca, mut cb)) = out_cons_pair.take() {
                        match thread_out_dev.build_output_stream(
                            cfg,
                            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                                fill_rt_output_callback(data, ch_usize, &mut ca, &mut cb, &shared);
                            },
                            err_cb,
                            None,
                        ) {
                            Ok(stream) => match stream.play() {
                                Ok(()) => {
                                    tracing::info!(
                                        device = %actual_name,
                                        sample_rate = out_rate,
                                        channels = out_ch,
                                        "Audio loopback output stream started"
                                    );
                                    let _stream_guard = stream;
                                    let mut last_err_seen = 0_u64;
                                    let mut last_err_log = Instant::now();
                                    while out_run.load(Ordering::Relaxed) {
                                        if last_err_log.elapsed() >= Duration::from_secs(2) {
                                            let cur = stream_err_count.load(Ordering::Relaxed);
                                            if cur > last_err_seen {
                                                tracing::warn!(
                                                    device = %actual_name,
                                                    new_errors = cur - last_err_seen,
                                                    total_errors = cur,
                                                    "Audio loopback stream backend errors observed"
                                                );
                                                last_err_seen = cur;
                                            }
                                            last_err_log = Instant::now();
                                        }
                                        if stream_fatal.load(Ordering::Relaxed) {
                                            tracing::warn!(
                                                device = %actual_name,
                                                "Audio loopback output device disconnected or changed"
                                            );
                                            break;
                                        }
                                        thread::sleep(Duration::from_millis(20));
                                    }
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        device = %actual_name,
                                        error = %err,
                                        "Could not play audio loopback output stream"
                                    );
                                }
                            },
                            Err(err) => {
                                tracing::warn!(
                                    device = %actual_name,
                                    error = %err,
                                    "Could not build audio loopback output stream"
                                );
                            }
                        }
                    }
                    out_run.store(false, Ordering::SeqCst);
                })
            {
                self.output_handle = Some(h);
            } else {
                self.output_running.store(false, Ordering::SeqCst);
            }
        } else {
            let _ = (&mut cons_a, &mut cons_b);
        }

        let mut opt_prod_a = Some(prod_a);
        let mut opt_prod_b = Some(prod_b);
        for (id, stream) in &mut self.streams {
            let prod = if id == "scanner_a" {
                opt_prod_a.take()
            } else {
                opt_prod_b.take()
            };
            stream.start(Some(Arc::clone(&self.loopback_mixer)), prod);
        }
    }

    /// Restarts active capture and loopback streams cleanly if currently running.
    pub fn restart_if_running(&mut self) {
        if self.running {
            self.stop();
            self.start();
        }
    }

    /// Stops all capture and playback streams cleanly.
    pub fn stop(&mut self) {
        self.running = false;
        self.output_running.store(false, Ordering::SeqCst);
        if let Some(h) = self.output_handle.take() {
            let _ = h.join();
        }
        for stream in self.streams.values_mut() {
            stream.stop();
        }
    }

    /// Notifies `scanner_id` that squelch opened with `status_snapshot`.
    pub fn on_squelch_open(&self, scanner_id: &str, status_snapshot: &ScannerStatus) {
        if let Some(stream) = self.streams.get(scanner_id) {
            stream.on_squelch_open(status_snapshot);
        }
    }

    /// Notifies `scanner_id` that squelch closed with `status_snapshot`.
    pub fn on_squelch_close(&self, scanner_id: &str, status_snapshot: &ScannerStatus) {
        if let Some(stream) = self.streams.get(scanner_id) {
            stream.on_squelch_close(status_snapshot);
        }
    }

    /// Aborts any active or pending recording session on `scanner_id` due to mutual exclusion.
    pub fn abort_session(&self, scanner_id: &str) {
        if let Some(stream) = self.streams.get(scanner_id) {
            stream.abort_session();
        }
    }

    /// Checks hang-time expirations across all configured scanner streams.
    pub fn check_hang_time_expirations(&self) {
        for stream in self.streams.values() {
            stream.check_hang_time();
        }
    }

    /// Returns a map of `scanner_id -> live_level_pct` (`0..=100`).
    #[must_use]
    pub fn get_levels(&self) -> HashMap<String, u8> {
        self.streams
            .iter()
            .map(|(id, s)| (id.clone(), s.live_level_pct()))
            .collect()
    }

    /// Returns the maximum live VU level (`0..=100`) across all streams.
    #[must_use]
    pub fn live_level_pct(&self) -> u8 {
        self.streams
            .values()
            .map(SingleScannerAudioStream::live_level_pct)
            .max()
            .unwrap_or(0)
    }
}

impl Drop for ScannerAudioRecorder {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use sc_core::AudioChannelMode;

    #[test]
    fn test_merge_session_status_preserves_and_captures_late_uid() {
        let stream = SingleScannerAudioStream::new(
            "scanner_a",
            None,
            None,
            AudioChannelMode::Mono,
            16_000,
            2.0,
            0.5,
            true,
            None,
        );

        // Poll 1: squelch opens with channel & TGID, before UID decodes
        let mut s1 = ScannerStatus::new("scanner_a", "Scanner A", "BCD436HP");
        s1.receiving = true;
        s1.system_name = "MOSWIN".to_string();
        s1.channel_name = "Dispatch 1".to_string();
        s1.tgid = Some("155".to_string());
        s1.rssi = 3;
        stream.on_squelch_open(&s1);

        // Poll 2: UID decodes mid-call
        let mut s2 = s1.clone();
        s2.unit_id = Some("3210085".to_string());
        s2.unit_id_name = Some("Engine 12".to_string());
        s2.rssi = 5;
        stream.on_squelch_open(&s2);

        // Poll 3: later poll fills dept_name + frequency while unit_id happens to be None
        let mut s3 = ScannerStatus::new("scanner_a", "Scanner A", "BCD436HP");
        s3.receiving = true;
        s3.system_name = "MOSWIN".to_string();
        s3.dept_name = "Troop I".to_string();
        s3.channel_name = "Dispatch 1".to_string();
        s3.tgid = Some("155".to_string());
        s3.frequency = Some(170.3875);
        s3.unit_id = None;
        s3.unit_id_name = None;
        s3.rssi = 2;
        stream.on_squelch_open(&s3);

        let guard = stream.state.lock().unwrap();
        let active = guard.active_session.as_ref().unwrap();
        assert_eq!(active.status.unit_id.as_deref(), Some("3210085"));
        assert_eq!(active.status.unit_id_name.as_deref(), Some("Engine 12"));
        assert_eq!(active.status.dept_name, "Troop I");
        assert_eq!(active.status.frequency, Some(170.3875));
        assert_eq!(active.status.rssi, 5);
    }

    #[test]
    fn test_is_different_channel_detection_cases() {
        let mut a = ScannerStatus::new("scanner_a", "Scanner A", "BCD436HP");
        a.system_name = "MOSWIN".to_string();
        a.channel_name = "Troop C Dispatch".to_string();
        a.tgid = Some("155".to_string());
        a.frequency = Some(170.3875);

        // 1. Different TGID -> different channel
        let mut b = a.clone();
        b.tgid = Some("209".to_string());
        b.channel_name = "Fire Dispatch".to_string();
        assert!(is_different_channel(&a, &b));

        // 2. Same TGID & system, different trunked voice frequency -> same channel (voice freq hop)
        let mut c = a.clone();
        c.frequency = Some(171.1125);
        assert!(!is_different_channel(&a, &c));

        // 3. Same TGID, different non-generic system -> different channel
        let mut d = a.clone();
        d.system_name = "SLATER".to_string();
        assert!(is_different_channel(&a, &d));

        // 4. Conventional channels with different frequencies -> different channel
        let mut conv1 = ScannerStatus::new("scanner_b", "Scanner B", "BCD996P2");
        conv1.system_name = "St Francois".to_string();
        conv1.channel_name = "Law 1".to_string();
        conv1.frequency = Some(155.7975);

        let mut conv2 = conv1.clone();
        conv2.channel_name = "EMS 1".to_string();
        conv2.frequency = Some(155.1600);
        assert!(is_different_channel(&conv1, &conv2));

        // 5. Same frequency, short distinct channel names ("Law 1" vs "Law 10") -> different channel
        let mut conv_same_freq = conv1.clone();
        conv_same_freq.channel_name = "Law 10".to_string();
        assert!(is_different_channel(&conv1, &conv_same_freq));

        // 6. Long Uniden STS truncation prefix match -> same channel
        let mut trunc_long = a.clone();
        trunc_long.channel_name = "St Francois Coun".to_string();
        trunc_long.tgid = None;
        trunc_long.frequency = None;
        let mut full_long = trunc_long.clone();
        full_long.channel_name = "St Francois County Dispatch".to_string();
        assert!(!is_different_channel(&trunc_long, &full_long));

        // 7. Generic initial metadata filling in with concrete metadata -> same channel
        let mut generic = ScannerStatus::new("scanner_a", "Scanner A", "BCD436HP");
        generic.channel_name = "Scanning...".to_string();
        generic.system_name = String::new();
        assert!(!is_different_channel(&generic, &a));
    }

    #[test]
    fn test_channel_switch_during_hang_time_splits_recordings_without_bleed() {
        let dispatched: Arc<Mutex<Vec<CompletedCall>>> = Arc::new(Mutex::new(Vec::new()));
        let disp_clone = Arc::clone(&dispatched);
        let cb: DispatchCallback = Arc::new(move |call| {
            disp_clone.lock().unwrap().push(call);
        });

        let stream = SingleScannerAudioStream::new(
            "scanner_a",
            None,
            None,
            AudioChannelMode::Mono,
            16_000,
            2.0, // long hang time so Channel B arrives before hang expires
            0.0,
            true,
            Some(cb),
        );

        let mut ch_a = ScannerStatus::new("scanner_a", "Scanner A", "BCD996P2");
        ch_a.receiving = true;
        ch_a.system_name = "County".to_string();
        ch_a.channel_name = "Law Dispatch".to_string();
        ch_a.frequency = Some(155.7975);

        let mut ch_b = ScannerStatus::new("scanner_a", "Scanner A", "BCD996P2");
        ch_b.receiving = true;
        ch_b.system_name = "County".to_string();
        ch_b.channel_name = "Fire Dispatch".to_string();
        ch_b.frequency = Some(154.2800);

        // Channel A transmits 0x11 bytes, then squelch closes (enters hang-time)
        stream.on_squelch_open(&ch_a);
        stream.feed_pcm_bytes(&vec![0x11_u8; 2000]);
        stream.on_squelch_close(&ch_a);

        // Radio immediately switches to Channel B (0x22 gap pre-roll) within hang-time
        stream.feed_pcm_bytes(&vec![0x22_u8; 1200]);
        stream.on_squelch_open(&ch_b);

        // Channel A must already be flushed as its own track with zero 0x22 bytes
        {
            let calls = dispatched.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].status.channel_name, "Law Dispatch");
            assert_eq!(calls[0].pcm_bytes.len(), 2000);
            assert!(calls[0].pcm_bytes.iter().all(|&b| b == 0x11));
        }

        // Continue Channel B and close
        stream.feed_pcm_bytes(&vec![0x22_u8; 1000]);
        stream.on_squelch_close(&ch_b);
        std::thread::sleep(std::time::Duration::from_millis(20));

        // Force hang expiration check after setting short hang for test completion:
        // finalize Channel B by verifying a 3rd channel split or calling finalize directly
        let mut ch_c = ScannerStatus::new("scanner_a", "Scanner A", "BCD996P2");
        ch_c.receiving = true;
        ch_c.system_name = "County".to_string();
        ch_c.channel_name = "EMS 1".to_string();
        ch_c.frequency = Some(155.1600);
        stream.on_squelch_open(&ch_c);

        let calls = dispatched.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].status.channel_name, "Fire Dispatch");
        assert_eq!(calls[1].pcm_bytes.len(), 2200);
        assert!(calls[1].pcm_bytes.iter().all(|&b| b == 0x22));
    }

    #[test]
    fn test_back_to_back_channel_switch_while_active_splits_recordings_cleanly() {
        let dispatched: Arc<Mutex<Vec<CompletedCall>>> = Arc::new(Mutex::new(Vec::new()));
        let disp_clone = Arc::clone(&dispatched);
        let cb: DispatchCallback = Arc::new(move |call| {
            disp_clone.lock().unwrap().push(call);
        });

        let stream = SingleScannerAudioStream::new(
            "scanner_a",
            None,
            None,
            AudioChannelMode::Mono,
            16_000,
            0.03,
            0.0,
            true,
            Some(cb),
        );

        let mut tgid_101 = ScannerStatus::new("scanner_a", "Scanner A", "BCD436HP");
        tgid_101.receiving = true;
        tgid_101.system_name = "Metro P25".to_string();
        tgid_101.channel_name = "Ops 1".to_string();
        tgid_101.tgid = Some("101".to_string());

        let mut tgid_202 = ScannerStatus::new("scanner_a", "Scanner A", "BCD436HP");
        tgid_202.receiving = true;
        tgid_202.system_name = "Metro P25".to_string();
        tgid_202.channel_name = "Fire 2".to_string();
        tgid_202.tgid = Some("202".to_string());

        // Receive TGID 101, then radio jumps directly to TGID 202 on next poll without closing squelch
        stream.on_squelch_open(&tgid_101);
        stream.feed_pcm_bytes(&vec![0x1A_u8; 2000]);
        stream.on_squelch_open(&tgid_202);
        stream.feed_pcm_bytes(&vec![0x2B_u8; 2000]);
        stream.on_squelch_close(&tgid_202);

        std::thread::sleep(std::time::Duration::from_millis(50));
        stream.check_hang_time();

        let calls = dispatched.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].status.tgid.as_deref(), Some("101"));
        assert_eq!(calls[0].pcm_bytes.len(), 2000);
        assert!(calls[0].pcm_bytes.iter().all(|&b| b == 0x1A));

        assert_eq!(calls[1].status.tgid.as_deref(), Some("202"));
        assert_eq!(calls[1].pcm_bytes.len(), 2000);
        assert!(calls[1].pcm_bytes.iter().all(|&b| b == 0x2B));
    }

    #[test]
    fn test_same_channel_resume_during_hang_time_merges_single_track() {
        let dispatched: Arc<Mutex<Vec<CompletedCall>>> = Arc::new(Mutex::new(Vec::new()));
        let disp_clone = Arc::clone(&dispatched);
        let cb: DispatchCallback = Arc::new(move |call| {
            disp_clone.lock().unwrap().push(call);
        });

        let stream = SingleScannerAudioStream::new(
            "scanner_a",
            None,
            None,
            AudioChannelMode::Mono,
            16_000,
            0.03,
            0.0,
            true,
            Some(cb),
        );

        let mut reply1 = ScannerStatus::new("scanner_a", "Scanner A", "BCD436HP");
        reply1.receiving = true;
        reply1.system_name = "MOSWIN".to_string();
        reply1.channel_name = "Troop C".to_string();
        reply1.tgid = Some("5008".to_string());
        reply1.frequency = Some(851.3750);

        let mut reply2 = reply1.clone();
        reply2.frequency = Some(852.6250); // trunked grant frequency hop on same TGID

        stream.on_squelch_open(&reply1);
        stream.feed_pcm_bytes(&vec![0x11_u8; 1600]);
        stream.on_squelch_close(&reply1);
        stream.feed_pcm_bytes(&vec![0x33_u8; 800]);
        stream.on_squelch_open(&reply2);
        stream.feed_pcm_bytes(&vec![0x44_u8; 1600]);
        stream.on_squelch_close(&reply2);

        std::thread::sleep(std::time::Duration::from_millis(50));
        stream.check_hang_time();

        let calls = dispatched.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].status.tgid.as_deref(), Some("5008"));
        assert_eq!(calls[0].pcm_bytes.len(), 4000);
        assert!(calls[0].pcm_bytes[..1600].iter().all(|&b| b == 0x11));
        assert!(calls[0].pcm_bytes[1600..2400].iter().all(|&b| b == 0x33));
        assert!(calls[0].pcm_bytes[2400..].iter().all(|&b| b == 0x44));
    }
}
