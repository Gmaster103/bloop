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

use bloop_core::audio::{AudioChunk, AudioSource, AudioSourceError, StemKind};
use windows::core::{implement, Interface, HRESULT, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, E_NOINTERFACE, E_POINTER, HANDLE, MAX_PATH, WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, ActivateAudioInterfaceAsync,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM;
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    CreateEventW, OpenProcess, QueryFullProcessImageNameW, SetEvent, WaitForMultipleObjects,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::Variant::VT_BLOB;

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
    queue: Arc<Mutex<SharedQueue>>,
    worker: Option<CaptureWorker>,
}

impl WasapiAudioSource {
    /// Open the requested stem (`System`, `Mic`, or `App { pid, name }`) and
    /// immediately begin capturing into the internal chunk queue.
    pub fn open(kind: StemKind) -> Result<Self, AudioSourceError> {
        let queue = Arc::new(Mutex::new(SharedQueue {
            chunks: VecDeque::new(),
            error: None,
        }));
        let worker = spawn_worker(&kind, Arc::clone(&queue))?;
        Ok(Self {
            kind,
            queue,
            worker: Some(worker),
        })
    }

    /// Open system desktop loopback capture (Windows 10 2004+).
    pub fn open_system() -> Result<Self, AudioSourceError> {
        Self::open(StemKind::System)
    }

    /// Open default microphone capture (Windows 10 2004+).
    pub fn open_mic() -> Result<Self, AudioSourceError> {
        Self::open(StemKind::Mic)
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
        let worker = spawn_worker(&self.kind, Arc::clone(&self.queue))?;
        self.worker = Some(worker);
        Ok(())
    }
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

/// Spawn a WASAPI capture thread, waiting until stream startup succeeds or
/// fails synchronously so callers learn immediately if an endpoint is absent.
fn spawn_worker(
    kind: &StemKind,
    queue: Arc<Mutex<SharedQueue>>,
) -> Result<CaptureWorker, AudioSourceError> {
    // Waitable stop event owned by CaptureWorker.
    // SAFETY: creates an unnamed manual-reset event.
    let stop_handle = unsafe { CreateEventW(None, true, false, None) }
        .map_err(|_| AudioSourceError::Unavailable)?;
    let stop_raw = stop_handle.0 as usize;

    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop);
    let kind_clone = kind.clone();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), AudioSourceError>>();

    let join = thread::Builder::new()
        .name(format!("bloop-wasapi-{}", kind.label()))
        .spawn(move || {
            run_capture_thread(kind_clone, queue, stop_clone, stop_raw, ready_tx);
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
    kind: StemKind,
    queue: Arc<Mutex<SharedQueue>>,
    stop: Arc<AtomicBool>,
    stop_event_raw: usize,
    ready_tx: mpsc::Sender<Result<(), AudioSourceError>>,
) {
    // SAFETY: initializes COM on this worker thread and balances with CoUninitialize.
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_owned = com_hr.is_ok();

    let result = capture_loop(&kind, &queue, &stop, stop_event_raw, Some(ready_tx));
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
    kind: &StemKind,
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

    let (client, format) = match open_audio_client(kind) {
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

/// Open and initialize an `IAudioClient` for `kind`.
fn open_audio_client(kind: &StemKind) -> Result<(IAudioClient, StreamFormat), AudioSourceError> {
    match kind {
        StemKind::System => open_endpoint_client(false),
        StemKind::Mic => open_endpoint_client(true),
        StemKind::App { pid, .. } => open_process_loopback_client(*pid),
    }
}

/// Open the default render loopback (`is_mic == false`) or capture endpoint (`is_mic == true`).
fn open_endpoint_client(is_mic: bool) -> Result<(IAudioClient, StreamFormat), AudioSourceError> {
    // SAFETY: creates the system MMDeviceEnumerator COM object.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(map_hr_err)?;

    let flow = if is_mic { eCapture } else { eRender };
    // SAFETY: queries default console endpoint for capture or render loopback.
    let device =
        unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }.map_err(map_hr_err)?;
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

/// Open Windows 11 per-process loopback capture for `pid`.
fn open_process_loopback_client(
    pid: u32,
) -> Result<(IAudioClient, StreamFormat), AudioSourceError> {
    if !supports_process_loopback() {
        return Err(AudioSourceError::Unavailable);
    }

    let mut activation = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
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
}
