//! WASAPI audio capture sources: desktop loopback, microphone, and Windows 11
//! per-process loopback.
//!
//! Each source runs a dedicated capture thread draining packets from
//! `IAudioCaptureClient` and stamping them on the shared QPC clock
//! (`pu64QPCPosition * 100` nanoseconds), matching WGC's
//! `SystemRelativeTime`. Endpoint invalidation surfaces as
//! [`AudioSourceError::DeviceLost`] without crashing video capture, and
//! [`AudioSource::reconnect`] re-opens the endpoint when audio hardware returns.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::{size_of, ManuallyDrop};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bloop_core::audio::{AudioChunk, AudioSource, AudioSourceError, StemKind};
use windows::core::{implement, Interface, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{
    CloseHandle, E_NOINTERFACE, E_POINTER, HANDLE, MAX_PATH, S_OK, WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, ActivateAudioInterfaceAsync, EDataFlow,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
    IAudioSessionControl2, IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    DEVICE_STATE_ACTIVE, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM;
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, StructuredStorage::PropVariantClear,
    CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    CreateEventW, OpenProcess, QueryFullProcessImageNameW, SetEvent, WaitForMultipleObjects,
    WaitForSingleObject, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::Variant::VT_BLOB;

use crate::system::find_root_process_pid;

/// Requested WASAPI shared buffer duration in 100-ns units (100 ms).
const BUFFER_DURATION_100NS: i64 = 1_000_000;
/// Timeout in ms between queue wakeups while waiting for WASAPI buffer events.
const WAIT_TIMEOUT_MS: u32 = 15;
/// Maximum queued chunks kept if the consumer stalls, bounding memory growth.
const MAX_QUEUED_CHUNKS: usize = 512;
/// `WAVE_FORMAT_EXTENSIBLE` tag (`0xFFFE`).
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
/// Windows 11 build number introducing `PROCESS_LOOPBACK` (per design spec §5).
const PROCESS_LOOPBACK_MIN_BUILD: u32 = 20348;
/// Poll interval for watching launch/exit/respawn of the excluded app in `ExcludeApp` mode.
const EXCLUDE_APP_POLL_INTERVAL_MS: u32 = 1500;
/// Emit interval for the lightweight Settings VU meter (~20 Hz).
const METER_EMIT_INTERVAL: Duration = Duration::from_millis(50);

/// Active WASAPI endpoint metadata returned by [`list_audio_devices`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// Active Windows output (`eRender`) and input (`eCapture`) WASAPI endpoints.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioDevicesList {
    pub outputs: Vec<AudioDeviceInfo>,
    pub inputs: Vec<AudioDeviceInfo>,
}

/// Live peak/RMS telemetry emitted by [`AudioMeter`] while Settings → Audio is open.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AudioMeterLevels {
    pub output_peak: f32,
    pub output_rms: f32,
    pub input_peak: f32,
    pub input_rms: f32,
    pub output_available: bool,
    pub input_available: bool,
}

/// Normalized target for a WASAPI capture worker thread.
#[derive(Debug, Clone)]
enum CaptureTarget {
    Endpoint {
        is_mic: bool,
        device_id: Option<String>,
        label: String,
    },
    ProcessLoopback {
        pid: u32,
        exclude: bool,
        label: String,
    },
}

impl CaptureTarget {
    fn from_stem(kind: &StemKind, device_id: Option<&str>) -> Self {
        let normalized_id = device_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        match kind {
            StemKind::System | StemKind::SystemExcludeApp { .. } => CaptureTarget::Endpoint {
                is_mic: false,
                device_id: normalized_id,
                label: kind.label().to_string(),
            },
            StemKind::Mic => CaptureTarget::Endpoint {
                is_mic: true,
                device_id: normalized_id,
                label: kind.label().to_string(),
            },
            StemKind::App { pid, name } => CaptureTarget::ProcessLoopback {
                pid: *pid,
                exclude: false,
                label: name.clone(),
            },
        }
    }

    fn label(&self) -> &str {
        match self {
            CaptureTarget::Endpoint { label, .. }
            | CaptureTarget::ProcessLoopback { label, .. } => label.as_str(),
        }
    }
}

/// Enumerate PIDs that currently own a Windows audio session (Volume Mixer)
/// on any active render endpoint, excluding System Sounds and this process.
pub fn active_audio_session_pids() -> std::collections::HashSet<u32> {
    let mut pids = std::collections::HashSet::new();
    let self_pid = std::process::id();

    // SAFETY: initializes COM MTA on this thread if not already initialized.
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_owned = com_hr.is_ok();

    let _ = (|| -> Option<()> {
        // SAFETY: creates the system MMDeviceEnumerator COM object.
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
        let collection =
            unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }.ok()?;
        let dev_count = unsafe { collection.GetCount() }.unwrap_or(0);
        for dev_idx in 0..dev_count {
            let Ok(device) = (unsafe { collection.Item(dev_idx) }) else {
                continue;
            };
            let Ok(manager): windows::core::Result<IAudioSessionManager2> =
                (unsafe { device.Activate(CLSCTX_ALL, None) })
            else {
                continue;
            };
            let Ok(sessions) = (unsafe { manager.GetSessionEnumerator() }) else {
                continue;
            };
            let sess_count = unsafe { sessions.GetCount() }.unwrap_or(0);
            for sess_idx in 0..sess_count {
                let Ok(ctrl) = (unsafe { sessions.GetSession(sess_idx) }) else {
                    continue;
                };
                let Ok(ctrl2): windows::core::Result<IAudioSessionControl2> = ctrl.cast() else {
                    continue;
                };
                if unsafe { ctrl2.IsSystemSoundsSession() } == S_OK {
                    continue;
                }
                if let Ok(pid) = unsafe { ctrl2.GetProcessId() } {
                    if pid != 0 && pid != self_pid {
                        pids.insert(pid);
                    }
                }
            }
        }
        Some(())
    })();

    if com_owned {
        // SAFETY: balanced with `CoInitializeEx` above on this exact thread.
        unsafe { CoUninitialize() };
    }
    pids
}

/// Enumerate active Windows render (output) and capture (input) WASAPI endpoints.
pub fn list_audio_devices() -> AudioDevicesList {
    // SAFETY: initializes COM on the caller thread if not already initialized.
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_owned = com_hr.is_ok();

    let list = (|| -> AudioDevicesList {
        // SAFETY: creates the system MMDeviceEnumerator COM object.
        let Ok(enumerator): windows::core::Result<IMMDeviceEnumerator> =
            (unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) })
        else {
            return AudioDevicesList::default();
        };
        AudioDevicesList {
            outputs: enumerate_flow_devices(&enumerator, eRender),
            inputs: enumerate_flow_devices(&enumerator, eCapture),
        }
    })();

    if com_owned {
        // SAFETY: balanced with `CoInitializeEx` above on this exact thread.
        unsafe { CoUninitialize() };
    }
    list
}

fn enumerate_flow_devices(enumerator: &IMMDeviceEnumerator, flow: EDataFlow) -> Vec<AudioDeviceInfo> {
    let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
        .ok()
        .and_then(|dev| read_device_id(&dev));

    let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) }) else {
        return Vec::new();
    };
    let count = unsafe { collection.GetCount() }.unwrap_or(0);
    let mut out = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let Ok(device) = (unsafe { collection.Item(idx) }) else {
            continue;
        };
        let Some(id) = read_device_id(&device) else {
            continue;
        };
        let name = read_device_friendly_name(&device).unwrap_or_else(|| id.clone());
        let is_default = default_id
            .as_deref()
            .is_some_and(|def| def.eq_ignore_ascii_case(&id));
        out.push(AudioDeviceInfo {
            id,
            name,
            is_default,
        });
    }
    sort_audio_devices(&mut out);
    out
}

fn sort_audio_devices(devices: &mut [AudioDeviceInfo]) {
    devices.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
}

fn read_device_id(device: &IMMDevice) -> Option<String> {
    // SAFETY: `GetId` returns a CoTaskMem-allocated UTF-16 string freed below.
    let pwstr = unsafe { device.GetId() }.ok()?;
    let id = unsafe { pwstr.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(pwstr.0.cast())) };
    id.filter(|s| !s.is_empty())
}

fn read_device_friendly_name(device: &IMMDevice) -> Option<String> {
    // SAFETY: opens read-only property store and reads `PKEY_Device_FriendlyName`.
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    let mut prop = unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.ok()?;
    let text = prop.to_string();
    unsafe {
        let _ = PropVariantClear(&mut prop);
    }
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Normalized PCM sample format negotiated with WASAPI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleEncoding {
    Float32,
    Int16,
    Int24Packed,
    Int32,
}

#[derive(Debug, Clone, Copy)]
struct StreamFormat {
    sample_rate: u32,
    channels: u16,
    encoding: SampleEncoding,
}

/// Shared queue + state between the WASAPI capture thread and pipeline caller.
struct SharedQueue {
    chunks: VecDeque<AudioChunk>,
    error: Option<AudioSourceError>,
}

/// Active WASAPI capture thread handle and shutdown signal.
struct CaptureWorker {
    stop: Arc<AtomicBool>,
    stop_event: usize,
    join: Option<JoinHandle<()>>,
}

impl CaptureWorker {
    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Release);
        if self.stop_event != 0 {
            // SAFETY: `stop_event` is an owned Win32 event handle kept alive until drop.
            unsafe {
                let _ = SetEvent(HANDLE(self.stop_event as *mut c_void));
            }
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
        if self.stop_event != 0 {
            // SAFETY: thread has joined and no longer touches `stop_event`.
            unsafe {
                let _ = CloseHandle(HANDLE(self.stop_event as *mut c_void));
            }
            self.stop_event = 0;
        }
    }
}

impl Drop for CaptureWorker {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// Live WASAPI audio capture source implementing [`AudioSource`].
pub struct WasapiAudioSource {
    kind: StemKind,
    device_id: Option<String>,
    queue: Arc<Mutex<SharedQueue>>,
    worker: Option<CaptureWorker>,
}

impl WasapiAudioSource {
    /// Open the requested stem (`System`, `Mic`, or `App { pid, name }`) using
    /// the Windows default endpoint and immediately begin capturing.
    pub fn open(kind: StemKind) -> Result<Self, AudioSourceError> {
        Self::open_with_device(kind, None)
    }

    /// Open the requested stem with an optional explicit WASAPI endpoint ID.
    pub fn open_with_device(
        kind: StemKind,
        device_id: Option<String>,
    ) -> Result<Self, AudioSourceError> {
        let clean_id = device_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let target = CaptureTarget::from_stem(&kind, clean_id.as_deref());
        let queue = Arc::new(Mutex::new(SharedQueue {
            chunks: VecDeque::new(),
            error: None,
        }));
        let worker = spawn_worker(&target, Arc::clone(&queue))?;
        Ok(Self {
            kind,
            device_id: clean_id,
            queue,
            worker: Some(worker),
        })
    }

    /// Open system desktop loopback capture (Windows 10 2004+).
    pub fn open_system() -> Result<Self, AudioSourceError> {
        Self::open(StemKind::System)
    }

    /// Open system desktop loopback capture for an explicit output endpoint ID
    /// (or the default Windows output when `None`).
    pub fn open_system_device(device_id: Option<&str>) -> Result<Self, AudioSourceError> {
        Self::open_with_device(StemKind::System, device_id.map(ToOwned::to_owned))
    }

    /// Open default microphone capture (Windows 10 2004+).
    pub fn open_mic() -> Result<Self, AudioSourceError> {
        Self::open(StemKind::Mic)
    }

    /// Open microphone capture for an explicit capture endpoint ID
    /// (or the default Windows microphone when `None`).
    pub fn open_mic_device(device_id: Option<&str>) -> Result<Self, AudioSourceError> {
        Self::open_with_device(StemKind::Mic, device_id.map(ToOwned::to_owned))
    }

    /// Open per-process loopback capture for `pid` (Windows 11 build 20348+).
    pub fn open_app(pid: u32, name: Option<String>) -> Result<Self, AudioSourceError> {
        let label = name
            .filter(|s| !s.trim().is_empty())
            .or_else(|| process_name(pid))
            .unwrap_or_else(|| format!("PID {pid}"));
        Self::open(StemKind::App { pid, name: label })
    }
}

impl AudioSource for WasapiAudioSource {
    fn kind(&self) -> &StemKind {
        &self.kind
    }

    fn drain_chunks(&mut self) -> Result<Vec<AudioChunk>, AudioSourceError> {
        let mut guard = self
            .queue
            .lock()
            .map_err(|_| AudioSourceError::Unavailable)?;
        if !guard.chunks.is_empty() {
            return Ok(guard.chunks.drain(..).collect());
        }
        if let Some(error) = guard.error {
            return Err(error);
        }
        Ok(Vec::new())
    }

    fn reconnect(&mut self) -> Result<(), AudioSourceError> {
        if let Some(mut old) = self.worker.take() {
            old.stop_and_join();
        }
        if let Ok(mut guard) = self.queue.lock() {
            guard.chunks.clear();
            guard.error = None;
        }
        let target = CaptureTarget::from_stem(&self.kind, self.device_id.as_deref());
        let worker = spawn_worker(&target, Arc::clone(&self.queue))?;
        self.worker = Some(worker);
        Ok(())
    }
}

struct ExcludeAppInner {
    current_pid: Option<u32>,
    worker: Option<CaptureWorker>,
}

/// Windows 11 `System · Exclude 1 App` audio source with dynamic hot-switch.
///
/// Opens `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE` when `target_exe`
/// is running, or standard System Loopback when it is not. A lightweight watcher
/// thread polls running processes every ~1.5 s and swaps the capture worker
/// onto the same [`SharedQueue`] whenever the target app launches, exits, or
/// respawns under a new root PID — without resetting the ring buffer.
pub struct ExcludeAppAudioSource {
    kind: StemKind,
    target_exe: String,
    queue: Arc<Mutex<SharedQueue>>,
    inner: Arc<Mutex<ExcludeAppInner>>,
    watcher_stop: Arc<AtomicBool>,
    watcher_event: usize,
    watcher_join: Option<JoinHandle<()>>,
}

impl ExcludeAppAudioSource {
    /// Open dynamic `System` loopback excluding the process tree of `target_exe`.
    pub fn open(target_exe: impl Into<String>) -> Result<Self, AudioSourceError> {
        let exe = target_exe.into().trim().to_ascii_lowercase();
        if exe.is_empty() {
            return Err(AudioSourceError::Unavailable);
        }
        if !supports_process_loopback() {
            return Err(AudioSourceError::Unavailable);
        }

        let queue = Arc::new(Mutex::new(SharedQueue {
            chunks: VecDeque::new(),
            error: None,
        }));
        let (initial_pid, initial_worker) = open_exclude_or_system(&exe, Arc::clone(&queue))?;
        let inner = Arc::new(Mutex::new(ExcludeAppInner {
            current_pid: initial_pid,
            worker: Some(initial_worker),
        }));

        // SAFETY: manual-reset event to wake the watcher immediately on drop.
        let stop_handle = unsafe { CreateEventW(None, true, false, None) }
            .map_err(|_| AudioSourceError::Unavailable)?;
        let stop_raw = stop_handle.0 as usize;
        let watcher_stop = Arc::new(AtomicBool::new(false));

        let watch_stop_clone = Arc::clone(&watcher_stop);
        let inner_clone = Arc::clone(&inner);
        let queue_clone = Arc::clone(&queue);
        let exe_clone = exe.clone();
        let watcher_join = thread::Builder::new()
            .name("bloop-audio-exclude-watch".to_string())
            .spawn(move || {
                while !watch_stop_clone.load(Ordering::Acquire) {
                    // SAFETY: wait until stop event or 1.5 s polling interval.
                    let _ = unsafe {
                        WaitForSingleObject(
                            HANDLE(stop_raw as *mut c_void),
                            EXCLUDE_APP_POLL_INTERVAL_MS,
                        )
                    };
                    if watch_stop_clone.load(Ordering::Acquire) {
                        break;
                    }

                    let desired_pid = find_root_process_pid(&exe_clone);
                    let current_pid = inner_clone.lock().ok().and_then(|g| g.current_pid);
                    if desired_pid == current_pid {
                        continue;
                    }

                    if let Ok((actual_pid, new_worker)) =
                        open_exclude_or_system_for_pid(desired_pid, &exe_clone, Arc::clone(&queue_clone))
                    {
                        if let Ok(mut guard) = inner_clone.lock() {
                            if let Some(mut old) = guard.worker.take() {
                                old.stop_and_join();
                            }
                            if let Ok(mut q) = queue_clone.lock() {
                                q.error = None;
                            }
                            guard.current_pid = actual_pid;
                            guard.worker = Some(new_worker);
                        }
                    }
                }
            })
            .ok();

        if watcher_join.is_none() {
            // SAFETY: thread failed to spawn, so close the handle we own.
            unsafe {
                let _ = CloseHandle(HANDLE(stop_raw as *mut c_void));
            }
            return Err(AudioSourceError::Unavailable);
        }

        Ok(Self {
            kind: StemKind::SystemExcludeApp { name: exe.clone() },
            target_exe: exe,
            queue,
            inner,
            watcher_stop,
            watcher_event: stop_raw,
            watcher_join,
        })
    }
}

impl AudioSource for ExcludeAppAudioSource {
    fn kind(&self) -> &StemKind {
        &self.kind
    }

    fn drain_chunks(&mut self) -> Result<Vec<AudioChunk>, AudioSourceError> {
        let mut guard = self
            .queue
            .lock()
            .map_err(|_| AudioSourceError::Unavailable)?;
        if !guard.chunks.is_empty() {
            return Ok(guard.chunks.drain(..).collect());
        }
        if let Some(error) = guard.error {
            return Err(error);
        }
        Ok(Vec::new())
    }

    fn reconnect(&mut self) -> Result<(), AudioSourceError> {
        let (pid, worker) = open_exclude_or_system(&self.target_exe, Arc::clone(&self.queue))?;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| AudioSourceError::Unavailable)?;
        if let Some(mut old) = guard.worker.take() {
            old.stop_and_join();
        }
        if let Ok(mut q) = self.queue.lock() {
            q.chunks.clear();
            q.error = None;
        }
        guard.current_pid = pid;
        guard.worker = Some(worker);
        Ok(())
    }
}

impl Drop for ExcludeAppAudioSource {
    fn drop(&mut self) {
        self.watcher_stop.store(true, Ordering::Release);
        if self.watcher_event != 0 {
            // SAFETY: wake watcher thread waiting on stop handle.
            unsafe {
                let _ = SetEvent(HANDLE(self.watcher_event as *mut c_void));
            }
        }
        if let Some(handle) = self.watcher_join.take() {
            let _ = handle.join();
        }
        if self.watcher_event != 0 {
            // SAFETY: watcher thread has joined.
            unsafe {
                let _ = CloseHandle(HANDLE(self.watcher_event as *mut c_void));
            }
            self.watcher_event = 0;
        }
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(mut worker) = guard.worker.take() {
                worker.stop_and_join();
            }
        }
    }
}

fn open_exclude_or_system(
    target_exe: &str,
    queue: Arc<Mutex<SharedQueue>>,
) -> Result<(Option<u32>, CaptureWorker), AudioSourceError> {
    let pid = find_root_process_pid(target_exe);
    open_exclude_or_system_for_pid(pid, target_exe, queue)
}

fn open_exclude_or_system_for_pid(
    pid: Option<u32>,
    target_exe: &str,
    queue: Arc<Mutex<SharedQueue>>,
) -> Result<(Option<u32>, CaptureWorker), AudioSourceError> {
    if let Some(root_pid) = pid {
        let exclude_target = CaptureTarget::ProcessLoopback {
            pid: root_pid,
            exclude: true,
            label: format!("System-excl-{target_exe}"),
        };
        if let Ok(worker) = spawn_worker(&exclude_target, Arc::clone(&queue)) {
            return Ok((Some(root_pid), worker));
        }
    }
    let sys_target = CaptureTarget::Endpoint {
        is_mic: false,
        device_id: None,
        label: "System".to_string(),
    };
    let worker = spawn_worker(&sys_target, queue)?;
    Ok((None, worker))
}

/// Open the default Simple-mode sources (`System` + `Mic`) that are currently
/// available on this host, skipping endpoints that cannot be opened (e.g. a
/// desktop without a microphone attached).
pub fn available_audio_sources() -> Vec<Box<dyn AudioSource>> {
    let mut sources: Vec<Box<dyn AudioSource>> = Vec::new();
    if let Ok(system) = WasapiAudioSource::open_system() {
        sources.push(Box::new(system));
    }
    if let Ok(mic) = WasapiAudioSource::open_mic() {
        sources.push(Box::new(mic));
    }
    sources
}

/// Whether the running Windows build supports per-process loopback capture
/// (`PROCESS_LOOPBACK`, Windows 11 / build 20348+).
pub fn supports_process_loopback() -> bool {
    windows_build_number().is_some_and(|build| build >= PROCESS_LOOPBACK_MIN_BUILD)
}

/// Lightweight live peak/RMS meter active only while **Settings → Audio** is open.
pub struct AudioMeter {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    _out_worker: Option<CaptureWorker>,
    _in_worker: Option<CaptureWorker>,
}

impl AudioMeter {
    /// Start metering the selected output and/or input endpoints at ~20 Hz.
    pub fn start(
        output_device_id: Option<String>,
        input_device_id: Option<String>,
        monitor_output: bool,
        monitor_input: bool,
        on_levels: impl Fn(AudioMeterLevels) + Send + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);

        let out_queue = Arc::new(Mutex::new(SharedQueue {
            chunks: VecDeque::new(),
            error: None,
        }));
        let out_worker = if monitor_output {
            let target = CaptureTarget::Endpoint {
                is_mic: false,
                device_id: output_device_id.filter(|s| !s.trim().is_empty()),
                label: "meter-out".to_string(),
            };
            spawn_worker(&target, Arc::clone(&out_queue)).ok()
        } else {
            None
        };
        let output_available = out_worker.is_some();

        let in_queue = Arc::new(Mutex::new(SharedQueue {
            chunks: VecDeque::new(),
            error: None,
        }));
        let in_worker = if monitor_input {
            let target = CaptureTarget::Endpoint {
                is_mic: true,
                device_id: input_device_id.filter(|s| !s.trim().is_empty()),
                label: "meter-in".to_string(),
            };
            spawn_worker(&target, Arc::clone(&in_queue)).ok()
        } else {
            None
        };
        let input_available = in_worker.is_some();

        let join = thread::Builder::new()
            .name("bloop-audio-meter".to_string())
            .spawn(move || {
                let mut out_peak = 0.0_f32;
                let mut out_rms = 0.0_f32;
                let mut in_peak = 0.0_f32;
                let mut in_rms = 0.0_f32;
                let mut last_emit = Instant::now();
                while !stop_clone.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(20));
                    if output_available {
                        let (p, r) = drain_queue_levels(&out_queue);
                        out_peak = p.max(out_peak * 0.72);
                        out_rms = r.max(out_rms * 0.72);
                    }
                    if input_available {
                        let (p, r) = drain_queue_levels(&in_queue);
                        in_peak = p.max(in_peak * 0.72);
                        in_rms = r.max(in_rms * 0.72);
                    }
                    if last_emit.elapsed() >= METER_EMIT_INTERVAL {
                        last_emit = Instant::now();
                        on_levels(AudioMeterLevels {
                            output_peak: out_peak,
                            output_rms: out_rms,
                            input_peak: in_peak,
                            input_rms: in_rms,
                            output_available,
                            input_available,
                        });
                    }
                }
            })
            .ok();

        Self {
            stop,
            join,
            _out_worker: out_worker,
            _in_worker: in_worker,
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
        self._out_worker.take();
        self._in_worker.take();
    }
}

impl Drop for AudioMeter {
    fn drop(&mut self) {
        self.stop();
    }
}

fn drain_queue_levels(queue: &Arc<Mutex<SharedQueue>>) -> (f32, f32) {
    let Ok(mut guard) = queue.lock() else {
        return (0.0, 0.0);
    };
    let mut peak = 0.0_f32;
    let mut sum_sq = 0.0_f64;
    let mut count = 0_u64;
    for chunk in guard.chunks.drain(..) {
        for &s in &chunk.samples {
            if s.is_finite() {
                let abs = s.abs();
                if abs > peak {
                    peak = abs;
                }
                sum_sq += f64::from(s) * f64::from(s);
                count += 1;
            }
        }
    }
    let rms = if count > 0 {
        (sum_sq / count as f64).sqrt() as f32
    } else {
        0.0
    };
    (peak.clamp(0.0, 1.0), rms.clamp(0.0, 1.0))
}

/// Spawn a WASAPI capture thread, waiting until stream startup succeeds or
/// fails synchronously so callers learn immediately if an endpoint is absent.
fn spawn_worker(
    target: &CaptureTarget,
    queue: Arc<Mutex<SharedQueue>>,
) -> Result<CaptureWorker, AudioSourceError> {
    // Waitable stop event owned by CaptureWorker.
    // SAFETY: creates an unnamed manual-reset event.
    let stop_handle = unsafe { CreateEventW(None, true, false, None) }
        .map_err(|_| AudioSourceError::Unavailable)?;
    let stop_raw = stop_handle.0 as usize;

    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop);
    let target_clone = target.clone();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), AudioSourceError>>();

    let join = thread::Builder::new()
        .name(format!("bloop-wasapi-{}", target.label()))
        .spawn(move || {
            run_capture_thread(target_clone, queue, stop_clone, stop_raw, ready_tx);
        })
        .map_err(|_| {
            // SAFETY: worker failed to spawn, so close the handle we own.
            unsafe {
                let _ = CloseHandle(HANDLE(stop_raw as *mut c_void));
            }
            AudioSourceError::Unavailable
        })?;

    match ready_rx.recv() {
        Ok(Ok(())) => Ok(CaptureWorker {
            stop,
            stop_event: stop_raw,
            join: Some(join),
        }),
        Ok(Err(err)) => {
            stop.store(true, Ordering::Release);
            let _ = join.join();
            // SAFETY: worker exited; close stop event.
            unsafe {
                let _ = CloseHandle(HANDLE(stop_raw as *mut c_void));
            }
            Err(err)
        }
        Err(_) => {
            stop.store(true, Ordering::Release);
            let _ = join.join();
            unsafe {
                let _ = CloseHandle(HANDLE(stop_raw as *mut c_void));
            }
            Err(AudioSourceError::Unavailable)
        }
    }
}

/// Dedicated COM MTA thread owning `IAudioClient`, `IAudioCaptureClient`, and
/// the audio event handle.
fn run_capture_thread(
    target: CaptureTarget,
    queue: Arc<Mutex<SharedQueue>>,
    stop: Arc<AtomicBool>,
    stop_event_raw: usize,
    ready_tx: mpsc::Sender<Result<(), AudioSourceError>>,
) {
    // SAFETY: initializes COM on this worker thread and balances with CoUninitialize.
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_owned = com_hr.is_ok();

    let result = capture_loop(&target, &queue, &stop, stop_event_raw, Some(ready_tx));
    if let Err(err) = result {
        if let Ok(mut guard) = queue.lock() {
            guard.error = Some(err);
        }
    }

    if com_owned {
        // SAFETY: matched to `CoInitializeEx` above on this exact thread.
        unsafe { CoUninitialize() };
    }
}

fn capture_loop(
    target: &CaptureTarget,
    queue: &Arc<Mutex<SharedQueue>>,
    stop: &Arc<AtomicBool>,
    stop_event_raw: usize,
    ready_tx: Option<mpsc::Sender<Result<(), AudioSourceError>>>,
) -> Result<(), AudioSourceError> {
    let mut ready_tx = ready_tx;
    let notify_ready = |tx: &mut Option<mpsc::Sender<Result<(), AudioSourceError>>>,
                        res: Result<(), AudioSourceError>| {
        if let Some(sender) = tx.take() {
            let _ = sender.send(res);
        }
    };

    let (client, format) = match open_audio_client(target) {
        Ok(pair) => pair,
        Err(err) => {
            notify_ready(&mut ready_tx, Err(err));
            return Err(err);
        }
    };

    // SAFETY: creates an unnamed auto-reset event for WASAPI buffer readiness.
    let audio_event = match unsafe { CreateEventW(None, false, false, None) } {
        Ok(ev) => ev,
        Err(_) => {
            notify_ready(&mut ready_tx, Err(AudioSourceError::Unavailable));
            return Err(AudioSourceError::Unavailable);
        }
    };

    let setup_res = (|| -> Result<IAudioCaptureClient, AudioSourceError> {
        // SAFETY: `audio_event` is valid and owned on this thread.
        unsafe { client.SetEventHandle(audio_event) }.map_err(map_hr_err)?;
        // SAFETY: `client` is initialized in shared capture mode.
        let capture: IAudioCaptureClient = unsafe { client.GetService() }.map_err(map_hr_err)?;
        // SAFETY: starts the WASAPI stream.
        unsafe { client.Start() }.map_err(map_hr_err)?;
        Ok(capture)
    })();

    let capture = match setup_res {
        Ok(capture) => {
            notify_ready(&mut ready_tx, Ok(()));
            capture
        }
        Err(err) => {
            // SAFETY: clean up local event before exiting.
            unsafe {
                let _ = CloseHandle(audio_event);
            }
            notify_ready(&mut ready_tx, Err(err));
            return Err(err);
        }
    };

    let handles = [audio_event, HANDLE(stop_event_raw as *mut c_void)];
    let mut loop_err: Option<AudioSourceError> = None;

    while !stop.load(Ordering::Acquire) {
        // SAFETY: waits for either WASAPI packet event, stop signal, or timeout.
        let _wait = unsafe { WaitForMultipleObjects(&handles, false, WAIT_TIMEOUT_MS) };
        if stop.load(Ordering::Acquire) {
            break;
        }
        if _wait == WAIT_OBJECT_0 {
            // Normal audio buffer ready.
        }

        if let Err(err) = drain_client(&capture, format, queue) {
            loop_err = Some(err);
            break;
        }
    }

    // SAFETY: stop WASAPI stream and release local event handle.
    unsafe {
        let _ = client.Stop();
        let _ = CloseHandle(audio_event);
    }

    if let Some(err) = loop_err {
        return Err(err);
    }
    Ok(())
}

/// Drain every currently available packet from `IAudioCaptureClient`.
fn drain_client(
    capture: &IAudioCaptureClient,
    format: StreamFormat,
    queue: &Arc<Mutex<SharedQueue>>,
) -> Result<(), AudioSourceError> {
    loop {
        // SAFETY: returns number of frames in the next queued packet.
        let packet_frames = unsafe { capture.GetNextPacketSize() }.map_err(map_hr_err)?;
        if packet_frames == 0 {
            break;
        }

        let mut data_ptr: *mut u8 = ptr::null_mut();
        let mut frames_read = 0_u32;
        let mut flags = 0_u32;
        let mut qpc_pos = 0_u64;

        // SAFETY: passes valid pointers matching `IAudioCaptureClient::GetBuffer`.
        unsafe {
            capture.GetBuffer(
                &mut data_ptr,
                &mut frames_read,
                &mut flags,
                None,
                Some(&mut qpc_pos),
            )
        }
        .map_err(map_hr_err)?;

        let chunk = if frames_read > 0 {
            let pts_ns = if qpc_pos > 0 {
                qpc_pos.saturating_mul(100).min(i64::MAX as u64) as i64
            } else {
                current_qpc_ns()
            };
            let is_silent =
                (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null();
            let samples = if is_silent {
                vec![0.0_f32; frames_read as usize * usize::from(format.channels)]
            } else {
                // SAFETY: `data_ptr` covers `frames_read * channels * sample_bytes` while buffer is locked.
                unsafe { decode_samples(data_ptr, frames_read as usize, format) }
            };
            Some(AudioChunk {
                pts_ns,
                samples,
                sample_rate: format.sample_rate,
                channels: format.channels,
            })
        } else {
            None
        };

        // SAFETY: always release the locked WASAPI packet buffer before continuing.
        let release_res = unsafe { capture.ReleaseBuffer(frames_read) };

        if let Some(chunk) = chunk {
            if let Ok(mut guard) = queue.lock() {
                while guard.chunks.len() >= MAX_QUEUED_CHUNKS {
                    guard.chunks.pop_front();
                }
                guard.chunks.push_back(chunk);
            }
        }
        release_res.map_err(map_hr_err)?;
    }

    Ok(())
}

/// Open and initialize an `IAudioClient` for `target`.
fn open_audio_client(
    target: &CaptureTarget,
) -> Result<(IAudioClient, StreamFormat), AudioSourceError> {
    match target {
        CaptureTarget::Endpoint {
            is_mic, device_id, ..
        } => open_endpoint_client(*is_mic, device_id.as_deref()),
        CaptureTarget::ProcessLoopback { pid, exclude, .. } => {
            open_process_loopback_client(*pid, *exclude)
        }
    }
}

/// Open render loopback (`is_mic == false`) or capture endpoint (`is_mic == true`),
/// optionally targeting an explicit WASAPI endpoint ID.
fn open_endpoint_client(
    is_mic: bool,
    device_id: Option<&str>,
) -> Result<(IAudioClient, StreamFormat), AudioSourceError> {
    // SAFETY: creates the system MMDeviceEnumerator COM object.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(map_hr_err)?;

    let flow = if is_mic { eCapture } else { eRender };
    let device = match device_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => {
            let mut wide: Vec<u16> = id.encode_utf16().collect();
            wide.push(0);
            // SAFETY: `wide` is a NUL-terminated WASAPI endpoint ID string.
            unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) }.map_err(map_hr_err)?
        }
        None => {
            // SAFETY: queries default console endpoint for capture or render loopback.
            unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }.map_err(map_hr_err)?
        }
    };
    // SAFETY: activates `IAudioClient` on the chosen endpoint.
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(map_hr_err)?;

    // SAFETY: retrieves the endpoint's shared-mode mix format allocated by CoTaskMem.
    let mix_ptr = unsafe { client.GetMixFormat() }.map_err(map_hr_err)?;
    let parse_res = unsafe { parse_wave_format(mix_ptr) };

    let stream_flags = if is_mic {
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK
    } else {
        AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
    };

    // SAFETY: initializes shared-mode stream using the device's own mix format.
    let init_res = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            stream_flags,
            BUFFER_DURATION_100NS,
            0,
            mix_ptr,
            None,
        )
    };

    // SAFETY: `mix_ptr` was allocated by `GetMixFormat` via CoTaskMem.
    unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };

    init_res.map_err(map_hr_err)?;
    let format = parse_res?;
    Ok((client, format))
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct ProcessActivationHandler {
    tx: mpsc::Sender<windows::core::Result<IAudioClient>>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ProcessActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        operation: Option<&IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let Some(operation) = operation else {
            let _ = self.tx.send(Err(windows::core::Error::from(E_POINTER)));
            return Ok(());
        };
        let mut activate_hr = HRESULT(0);
        let mut unknown = None;
        // SAFETY: retrieves the result of `ActivateAudioInterfaceAsync`.
        if let Err(err) = unsafe { operation.GetActivateResult(&mut activate_hr, &mut unknown) } {
            let _ = self.tx.send(Err(err));
            return Ok(());
        }
        if activate_hr.is_err() {
            let _ = self.tx.send(Err(windows::core::Error::from(activate_hr)));
            return Ok(());
        }
        let client = unknown
            .ok_or_else(|| windows::core::Error::from(E_NOINTERFACE))
            .and_then(|obj| obj.cast::<IAudioClient>());
        let _ = self.tx.send(client);
        Ok(())
    }
}

/// Raw `VT_BLOB` `PROPVARIANT` layout avoiding `Drop` -> `PropVariantClear` on
/// stack-allocated activation params.
#[repr(C)]
struct RawBlob {
    cb_size: u32,
    p_blob_data: *mut u8,
}

#[repr(C)]
struct RawBlobPropVariant {
    vt: u16,
    reserved: [u16; 3],
    blob: RawBlob,
}

/// Open Windows 11 per-process loopback capture for `pid` (include or exclude tree).
fn open_process_loopback_client(
    pid: u32,
    exclude: bool,
) -> Result<(IAudioClient, StreamFormat), AudioSourceError> {
    if !supports_process_loopback() {
        return Err(AudioSourceError::Unavailable);
    }

    let mode = if exclude {
        PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
    } else {
        PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
    };

    let mut activation = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: mode,
            },
        },
    };

    let raw_pv = ManuallyDrop::new(RawBlobPropVariant {
        vt: VT_BLOB.0,
        reserved: [0; 3],
        blob: RawBlob {
            cb_size: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            p_blob_data: (&mut activation as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast::<u8>(),
        },
    });
    const _: () =
        assert!(size_of::<RawBlobPropVariant>() == size_of::<windows::core::PROPVARIANT>());

    let (tx, rx) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = ProcessActivationHandler { tx }.into();

    // SAFETY: `raw_pv` matches `PROPVARIANT` ABI (`VT_BLOB`) and outlives the sync parameter copy.
    let _op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some((&*raw_pv as *const RawBlobPropVariant).cast()),
            &handler,
        )
    }
    .map_err(map_hr_err)?;

    let client = rx
        .recv()
        .map_err(|_| AudioSourceError::Unavailable)?
        .map_err(map_hr_err)?;

    // Process loopback clients do not implement `GetMixFormat`; request 48 kHz stereo float PCM.
    let wfx = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: 2,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 48_000 * 2 * 4,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    };

    // SAFETY: initializes process loopback with 48 kHz stereo f32 and event callback.
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            BUFFER_DURATION_100NS,
            0,
            &wfx,
            None,
        )
    }
    .map_err(map_hr_err)?;

    Ok((
        client,
        StreamFormat {
            sample_rate: 48_000,
            channels: 2,
            encoding: SampleEncoding::Float32,
        },
    ))
}

/// Inspect a `WAVEFORMATEX` (and `WAVEFORMATEXTENSIBLE` if `0xFFFE`) to extract
/// sample rate, channel count, and sample encoding.
///
/// # Safety
/// `ptr` must point to a valid `WAVEFORMATEX` returned by `IAudioClient::GetMixFormat`.
unsafe fn parse_wave_format(ptr: *const WAVEFORMATEX) -> Result<StreamFormat, AudioSourceError> {
    if ptr.is_null() {
        return Err(AudioSourceError::Unavailable);
    }
    let wfx = *ptr;
    let tag = wfx.wFormatTag;
    let encoding = if tag == WAVE_FORMAT_IEEE_FLOAT as u16 && wfx.wBitsPerSample == 32 {
        SampleEncoding::Float32
    } else if tag == WAVE_FORMAT_PCM as u16 {
        match wfx.wBitsPerSample {
            16 => SampleEncoding::Int16,
            24 => SampleEncoding::Int24Packed,
            32 => SampleEncoding::Int32,
            _ => return Err(AudioSourceError::Unavailable),
        }
    } else if tag == WAVE_FORMAT_EXTENSIBLE_TAG {
        let ext = &*ptr.cast::<WAVEFORMATEXTENSIBLE>();
        let sub = ext.SubFormat;
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && wfx.wBitsPerSample == 32 {
            SampleEncoding::Float32
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            match wfx.wBitsPerSample {
                16 => SampleEncoding::Int16,
                24 => SampleEncoding::Int24Packed,
                32 => SampleEncoding::Int32,
                _ => return Err(AudioSourceError::Unavailable),
            }
        } else {
            return Err(AudioSourceError::Unavailable);
        }
    } else {
        return Err(AudioSourceError::Unavailable);
    };

    if wfx.nSamplesPerSec == 0 || wfx.nChannels == 0 {
        return Err(AudioSourceError::Unavailable);
    }

    Ok(StreamFormat {
        sample_rate: wfx.nSamplesPerSec,
        channels: wfx.nChannels,
        encoding,
    })
}

/// Decode `frames` interleaved multi-channel WASAPI frames into `f32` PCM.
///
/// # Safety
/// `data_ptr` must cover `frames * format.channels` samples in `format.encoding`.
unsafe fn decode_samples(data_ptr: *const u8, frames: usize, format: StreamFormat) -> Vec<f32> {
    let total = frames * usize::from(format.channels);
    match format.encoding {
        SampleEncoding::Float32 => {
            std::slice::from_raw_parts(data_ptr.cast::<f32>(), total).to_vec()
        }
        SampleEncoding::Int16 => std::slice::from_raw_parts(data_ptr.cast::<i16>(), total)
            .iter()
            .map(|&s| f32::from(s) / 32_768.0)
            .collect(),
        SampleEncoding::Int32 => std::slice::from_raw_parts(data_ptr.cast::<i32>(), total)
            .iter()
            .map(|&s| (s as f64 / 2_147_483_648.0) as f32)
            .collect(),
        SampleEncoding::Int24Packed => {
            let bytes = std::slice::from_raw_parts(data_ptr, total * 3);
            let mut out = Vec::with_capacity(total);
            for chunk in bytes.as_chunks::<3>().0 {
                let raw = ((i32::from(chunk[2] as i8)) << 16)
                    | (i32::from(chunk[1]) << 8)
                    | i32::from(chunk[0]);
                out.push(raw as f32 / 8_388_608.0);
            }
            out
        }
    }
}

/// Map a Windows COM/WASAPI error to [`AudioSourceError`].
fn map_hr_err(err: windows::core::Error) -> AudioSourceError {
    let hr = err.code();
    if hr == AUDCLNT_E_DEVICE_INVALIDATED
        || hr == AUDCLNT_E_RESOURCES_INVALIDATED
        || hr == AUDCLNT_E_SERVICE_NOT_RUNNING
    {
        AudioSourceError::DeviceLost
    } else {
        AudioSourceError::Unavailable
    }
}

/// Query QPC converted to nanoseconds (100-ns units * 100), matching WASAPI
/// `pu64QPCPosition * 100` when a driver returns `0`.
fn current_qpc_ns() -> i64 {
    let mut freq = 0_i64;
    let mut counter = 0_i64;
    // SAFETY: valid pointers to stack `i64`s.
    unsafe {
        if QueryPerformanceFrequency(&mut freq).is_err()
            || QueryPerformanceCounter(&mut counter).is_err()
            || freq <= 0
        {
            return 0;
        }
    }
    ((i128::from(counter) * 1_000_000_000) / i128::from(freq)) as i64
}

/// Resolve the executable stem name for a target PID (used as Matroska track title).
fn process_name(pid: u32) -> Option<String> {
    // SAFETY: queries image path of `pid` if permitted.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = [0_u16; MAX_PATH as usize];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    ok.ok()?;
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    std::path::Path::new(&path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
}

/// Read the OS build number via `ntdll!RtlGetVersion` (unaffected by manifest shims).
fn windows_build_number() -> Option<u32> {
    #[repr(C)]
    struct OsVersionInfoW {
        os_version_info_size: u32,
        major_version: u32,
        minor_version: u32,
        build_number: u32,
        platform_id: u32,
        csd_version: [u16; 128],
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn RtlGetVersion(lp_version_information: *mut OsVersionInfoW) -> i32;
    }

    let mut info = OsVersionInfoW {
        os_version_info_size: size_of::<OsVersionInfoW>() as u32,
        major_version: 0,
        minor_version: 0,
        build_number: 0,
        platform_id: 0,
        csd_version: [0; 128],
    };
    // SAFETY: `os_version_info_size` is initialized to the exact struct size.
    let status = unsafe { RtlGetVersion(&mut info) };
    (status == 0).then_some(info.build_number)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pcm_and_extensible_wave_formats() {
        let f32_wfx = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
            nChannels: 2,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 384_000,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let parsed = unsafe { parse_wave_format(&f32_wfx) }.expect("f32 format");
        assert_eq!(parsed.sample_rate, 48_000);
        assert_eq!(parsed.channels, 2);
        assert_eq!(parsed.encoding, SampleEncoding::Float32);

        let ext = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE_TAG,
                nChannels: 6,
                nSamplesPerSec: 44_100,
                nAvgBytesPerSec: 44_100 * 6 * 2,
                nBlockAlign: 12,
                wBitsPerSample: 16,
                cbSize: 22,
            },
            Samples: windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 16,
            },
            dwChannelMask: 0x3f,
            SubFormat: KSDATAFORMAT_SUBTYPE_PCM,
        };
        let parsed_ext =
            unsafe { parse_wave_format(&raw const ext.Format) }.expect("extensible pcm16");
        assert_eq!(parsed_ext.sample_rate, 44_100);
        assert_eq!(parsed_ext.channels, 6);
        assert_eq!(parsed_ext.encoding, SampleEncoding::Int16);
    }

    #[test]
    fn decodes_pcm_bit_depths_to_normalized_f32() {
        let i16_data = [i16::MAX, i16::MIN];
        let f32_i16 = unsafe {
            decode_samples(
                i16_data.as_ptr().cast::<u8>(),
                1,
                StreamFormat {
                    sample_rate: 48_000,
                    channels: 2,
                    encoding: SampleEncoding::Int16,
                },
            )
        };
        assert!((f32_i16[0] - 1.0).abs() < 1e-4);
        assert!((f32_i16[1] + 1.0).abs() < 1e-4);

        // +8388607 (0x7FFFFF) and -8388608 (0x800000) in little-endian 24-bit packed.
        let i24_bytes = [0xFF_u8, 0xFF, 0x7F, 0x00, 0x00, 0x80];
        let f32_i24 = unsafe {
            decode_samples(
                i24_bytes.as_ptr(),
                1,
                StreamFormat {
                    sample_rate: 48_000,
                    channels: 2,
                    encoding: SampleEncoding::Int24Packed,
                },
            )
        };
        assert!((f32_i24[0] - 1.0).abs() < 1e-5);
        assert!((f32_i24[1] + 1.0).abs() < 1e-5);
    }

    #[test]
    fn sorts_audio_devices_default_first_then_alphabetical() {
        let mut list = vec![
            AudioDeviceInfo {
                id: "2".to_string(),
                name: "Speakers (Realtek)".to_string(),
                is_default: false,
            },
            AudioDeviceInfo {
                id: "1".to_string(),
                name: "Headphones (USB)".to_string(),
                is_default: true,
            },
            AudioDeviceInfo {
                id: "3".to_string(),
                name: "Monitor HDMI".to_string(),
                is_default: false,
            },
        ];
        sort_audio_devices(&mut list);
        assert_eq!(list[0].id, "1");
        assert_eq!(list[1].id, "3");
        assert_eq!(list[2].id, "2");
    }

    #[test]
    fn capture_target_normalizes_empty_device_id_to_none() {
        let target = CaptureTarget::from_stem(&StemKind::System, Some("   "));
        match target {
            CaptureTarget::Endpoint {
                is_mic, device_id, ..
            } => {
                assert!(!is_mic);
                assert_eq!(device_id, None);
            }
            _ => panic!("expected endpoint target"),
        }
    }
}
