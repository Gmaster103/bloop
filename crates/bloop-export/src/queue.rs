//! Single-worker priority export queue that pauses behind an active capture
//! buffer by default (design spec §7.9).

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use crate::preset::ExportPreset;
use crate::runner::{
    export_clip_range_with_options, extract_poster_with_accel, generate_proxy_with_options,
    ExportAcceleration, JobProgress,
};
use crate::tonemap::TonemapConfig;
use crate::trim::{trim_clip_with_options, TrimMode, TrimRange};

/// Unique identifier for a queued background job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JobId(pub u64);

/// Scheduling priority (`Export` always runs ahead of `Proxy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobPriority {
    Export,
    Proxy,
}

/// Lifecycle state of a queued job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobStatus {
    Queued,
    PausedForBuffer,
    Running,
    Done(PathBuf),
    Failed(String),
}

/// Concrete background work item executed by [`ExportQueue`].
#[derive(Debug, Clone)]
pub enum ExportJobKind {
    Poster {
        input: PathBuf,
        output: PathBuf,
        is_hdr: bool,
        tonemap: TonemapConfig,
    },
    Proxy {
        input: PathBuf,
        output: PathBuf,
        is_hdr: bool,
        tonemap: TonemapConfig,
    },
    Export {
        input: PathBuf,
        output: PathBuf,
        preset: ExportPreset,
        range: Option<TrimRange>,
    },
    Trim {
        input: PathBuf,
        output: PathBuf,
        range: TrimRange,
        mode: TrimMode,
        sidecar_dir: Option<PathBuf>,
    },
}

impl ExportJobKind {
    fn input_path(&self) -> &Path {
        match self {
            ExportJobKind::Poster { input, .. }
            | ExportJobKind::Proxy { input, .. }
            | ExportJobKind::Export { input, .. }
            | ExportJobKind::Trim { input, .. } => input.as_path(),
        }
    }

    fn input_path_mut(&mut self) -> &mut PathBuf {
        match self {
            ExportJobKind::Poster { input, .. }
            | ExportJobKind::Proxy { input, .. }
            | ExportJobKind::Export { input, .. }
            | ExportJobKind::Trim { input, .. } => input,
        }
    }
}

/// Callback invoked whenever a job changes status (called outside the queue mutex).
pub type StatusListener = Arc<dyn Fn(JobId, &JobStatus) + Send + Sync>;

/// Callback invoked when a running job reports updated progress/ETA (called outside the queue mutex).
pub type ProgressListener = Arc<dyn Fn(JobId, &JobProgress) + Send + Sync>;

struct QueuedJob {
    id: JobId,
    kind: ExportJobKind,
}

struct QueueState {
    next_id: u64,
    buffer_active: bool,
    allow_while_buffering: bool,
    acceleration: ExportAcceleration,
    stop: bool,
    running_input: Option<PathBuf>,
    exports: VecDeque<QueuedJob>,
    proxies: VecDeque<QueuedJob>,
    statuses: HashMap<JobId, JobStatus>,
    progress: HashMap<JobId, JobProgress>,
    accel_meta: HashMap<JobId, (bool, Option<String>)>,
    on_change: Option<StatusListener>,
    on_progress: Option<ProgressListener>,
}

/// Background export & proxy worker respecting capture-buffer contention policy.
pub struct ExportQueue {
    inner: Arc<(Mutex<QueueState>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl ExportQueue {
    /// Start a single-worker export queue.
    pub fn new(allow_while_buffering: bool) -> Self {
        let inner = Arc::new((
            Mutex::new(QueueState {
                next_id: 1,
                buffer_active: false,
                allow_while_buffering,
                acceleration: ExportAcceleration::Auto,
                stop: false,
                running_input: None,
                exports: VecDeque::new(),
                proxies: VecDeque::new(),
                statuses: HashMap::new(),
                progress: HashMap::new(),
                accel_meta: HashMap::new(),
                on_change: None,
                on_progress: None,
            }),
            Condvar::new(),
        ));

        let shared = Arc::clone(&inner);
        let worker = thread::Builder::new()
            .name("bloop-export-worker".to_string())
            .spawn(move || worker_loop(shared))
            .expect("spawn export worker thread");

        Self {
            inner,
            worker: Some(worker),
        }
    }

    /// Register a callback invoked on every job status transition.
    pub fn set_on_change<F>(&self, callback: F)
    where
        F: Fn(JobId, &JobStatus) + Send + Sync + 'static,
    {
        let (lock, _) = &*self.inner;
        let mut state = lock.lock().expect("queue lock");
        state.on_change = Some(Arc::new(callback));
    }

    /// Register a callback invoked when a running job reports live progress.
    pub fn set_on_progress<F>(&self, callback: F)
    where
        F: Fn(JobId, &JobProgress) + Send + Sync + 'static,
    {
        let (lock, _) = &*self.inner;
        let mut state = lock.lock().expect("queue lock");
        state.on_progress = Some(Arc::new(callback));
    }

    /// Snapshot the latest [`JobProgress`] for a currently running job.
    pub fn progress(&self, id: JobId) -> Option<JobProgress> {
        let (lock, _) = &*self.inner;
        let state = lock.lock().expect("queue lock");
        state.progress.get(&id).cloned()
    }

    /// Whether the capture buffer is currently reported as active.
    pub fn is_buffer_active(&self) -> bool {
        let (lock, _) = &*self.inner;
        let state = lock.lock().expect("queue lock");
        state.buffer_active
    }

    /// Whether exports and proxies are allowed to run while buffering.
    pub fn allow_while_buffering(&self) -> bool {
        let (lock, _) = &*self.inner;
        let state = lock.lock().expect("queue lock");
        state.allow_while_buffering
    }

    /// Notify the queue whether the replay capture buffer is actively encoding.
    pub fn set_buffer_active(&self, active: bool) {
        let (listener, updates) = {
            let (lock, cv) = &*self.inner;
            let mut state = lock.lock().expect("queue lock");
            state.buffer_active = active;
            let updates = refresh_paused_statuses(&mut state);
            let listener = state.on_change.clone();
            cv.notify_all();
            (listener, updates)
        };
        notify_listener(listener.as_ref(), &updates);
    }

    /// Update whether exports and proxies may run concurrently with an active buffer.
    pub fn set_allow_while_buffering(&self, allow: bool) {
        let (listener, updates) = {
            let (lock, cv) = &*self.inner;
            let mut state = lock.lock().expect("queue lock");
            state.allow_while_buffering = allow;
            let updates = refresh_paused_statuses(&mut state);
            let listener = state.on_change.clone();
            cv.notify_all();
            (listener, updates)
        };
        notify_listener(listener.as_ref(), &updates);
    }

    /// Update the GPU/CPU acceleration mode used for newly started jobs.
    pub fn set_acceleration(&self, acceleration: ExportAcceleration) {
        let (lock, _) = &*self.inner;
        let mut state = lock.lock().expect("queue lock");
        state.acceleration = acceleration;
    }

    /// Read the currently configured GPU/CPU acceleration mode.
    pub fn acceleration(&self) -> ExportAcceleration {
        let (lock, _) = &*self.inner;
        let state = lock.lock().expect("queue lock");
        state.acceleration
    }

    /// Return `(used_gpu, fallback_reason)` recorded when `id` completed, if any.
    pub fn job_accel_meta(&self, id: JobId) -> Option<(bool, Option<String>)> {
        let (lock, _) = &*self.inner;
        let state = lock.lock().expect("queue lock");
        state.accel_meta.get(&id).cloned()
    }

    /// Queue a job and return its [`JobId`].
    pub fn enqueue(&self, priority: JobPriority, kind: ExportJobKind) -> JobId {
        let (id, initial_status, listener) = {
            let (lock, cv) = &*self.inner;
            let mut state = lock.lock().expect("queue lock");
            let id = JobId(state.next_id);
            state.next_id += 1;

            let initial_status = if state.buffer_active && !state.allow_while_buffering {
                JobStatus::PausedForBuffer
            } else {
                JobStatus::Queued
            };
            state.statuses.insert(id, initial_status.clone());

            let job = QueuedJob { id, kind };
            match priority {
                JobPriority::Export => state.exports.push_back(job),
                JobPriority::Proxy => state.proxies.push_back(job),
            }
            let listener = state.on_change.clone();
            cv.notify_all();
            (id, initial_status, listener)
        };
        if let Some(cb) = listener {
            cb(id, &initial_status);
        }
        id
    }

    /// Snapshot the current [`JobStatus`] for `id`.
    pub fn status(&self, id: JobId) -> Option<JobStatus> {
        let (lock, _) = &*self.inner;
        let state = lock.lock().expect("queue lock");
        state.statuses.get(&id).cloned()
    }

    /// Block until `id` reaches `Done` or `Failed`.
    pub fn wait_for(&self, id: JobId) -> JobStatus {
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().expect("queue lock");
        loop {
            match state.statuses.get(&id) {
                Some(status @ (JobStatus::Done(_) | JobStatus::Failed(_))) => {
                    return status.clone();
                }
                None => return JobStatus::Failed("unknown job id".to_string()),
                _ => {
                    state = cv.wait(state).expect("queue wait");
                }
            }
        }
    }

    /// Run `rename_op` while holding the queue mutex, refusing if a job is
    /// currently running on `old_path`, and rewriting any queued/paused jobs
    /// that still reference `old_path` to `new_path`.
    pub fn with_idle_input_rename<T, E, B, F>(
        &self,
        old_path: &Path,
        new_path: &Path,
        on_busy: B,
        rename_op: F,
    ) -> Result<T, E>
    where
        B: FnOnce() -> E,
        F: FnOnce() -> Result<T, E>,
    {
        let (lock, _) = &*self.inner;
        let mut state = lock.lock().expect("queue lock");
        if state
            .running_input
            .as_deref()
            .is_some_and(|p| paths_match(p, old_path))
        {
            return Err(on_busy());
        }
        let out = rename_op()?;
        let state = &mut *state;
        for job in state.exports.iter_mut().chain(state.proxies.iter_mut()) {
            if paths_match(job.kind.input_path(), old_path) {
                *job.kind.input_path_mut() = new_path.to_path_buf();
            }
        }
        Ok(out)
    }
}

fn paths_match(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let na = a.to_string_lossy().replace('/', "\\");
        let nb = b.to_string_lossy().replace('/', "\\");
        na.eq_ignore_ascii_case(&nb)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

impl Drop for ExportQueue {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.inner;
            let mut state = lock.lock().expect("queue lock");
            state.stop = true;
            cv.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn notify_listener(listener: Option<&StatusListener>, updates: &[(JobId, JobStatus)]) {
    if let Some(cb) = listener {
        for (id, status) in updates {
            cb(*id, status);
        }
    }
}

fn refresh_paused_statuses(state: &mut QueueState) -> Vec<(JobId, JobStatus)> {
    let blocked = state.buffer_active && !state.allow_while_buffering;
    let target = if blocked {
        JobStatus::PausedForBuffer
    } else {
        JobStatus::Queued
    };
    let mut updates = Vec::new();
    for job in state.exports.iter().chain(state.proxies.iter()) {
        if let Some(status) = state.statuses.get_mut(&job.id) {
            if matches!(status, JobStatus::Queued | JobStatus::PausedForBuffer) && *status != target
            {
                *status = target.clone();
                updates.push((job.id, target.clone()));
            }
        }
    }
    updates
}

fn worker_loop(shared: Arc<(Mutex<QueueState>, Condvar)>) {
    let (lock, cv) = &*shared;
    loop {
        let (job, accel, listener_on_start) = {
            let mut state = lock.lock().expect("queue lock");
            loop {
                if state.stop {
                    return;
                }
                let blocked = state.buffer_active && !state.allow_while_buffering;
                let has_work = !state.exports.is_empty() || !state.proxies.is_empty();
                if has_work && !blocked {
                    let next = state
                        .exports
                        .pop_front()
                        .or_else(|| state.proxies.pop_front())
                        .expect("has_work checked");
                    state.running_input = Some(next.kind.input_path().to_path_buf());
                    state.statuses.insert(next.id, JobStatus::Running);
                    let listener = state.on_change.clone();
                    let accel = state.acceleration;
                    break (next, accel, listener);
                }
                if has_work && blocked {
                    let updates = refresh_paused_statuses(&mut state);
                    let listener = state.on_change.clone();
                    if !updates.is_empty() {
                        drop(state);
                        notify_listener(listener.as_ref(), &updates);
                        state = lock.lock().expect("queue lock");
                        continue;
                    }
                }
                state = cv.wait(state).expect("queue condvar wait");
            }
        };

        if let Some(cb) = listener_on_start {
            cb(job.id, &JobStatus::Running);
        }

        let job_id = job.id;
        let shared_for_progress = Arc::clone(&shared);
        let on_progress_cb = move |prog: JobProgress| {
            let listener = {
                let (lock, _) = &*shared_for_progress;
                let mut state = lock.lock().expect("queue lock");
                state.progress.insert(job_id, prog.clone());
                state.on_progress.clone()
            };
            if let Some(cb) = listener {
                cb(job_id, &prog);
            }
        };

        let mut accel_meta: Option<(bool, Option<String>)> = None;
        let outcome = match job.kind {
            ExportJobKind::Poster {
                input,
                output,
                is_hdr,
                tonemap,
            } => extract_poster_with_accel(&input, &output, is_hdr, &tonemap, accel)
                .map(JobStatus::Done)
                .unwrap_or_else(|e| JobStatus::Failed(e.to_string())),
            ExportJobKind::Proxy {
                input,
                output,
                is_hdr,
                tonemap,
            } => generate_proxy_with_options(
                &input,
                &output,
                is_hdr,
                &tonemap,
                accel,
                Some(&on_progress_cb),
            )
            .map(|(path, used_gpu, fallback_reason)| {
                accel_meta = Some((used_gpu, fallback_reason));
                JobStatus::Done(path)
            })
            .unwrap_or_else(|e| JobStatus::Failed(e.to_string())),
            ExportJobKind::Export {
                input,
                output,
                preset,
                range,
            } => export_clip_range_with_options(
                &input,
                &output,
                &preset,
                range,
                accel,
                Some(&on_progress_cb),
            )
            .map(|r| {
                accel_meta = Some((r.used_gpu, r.fallback_reason));
                JobStatus::Done(r.path)
            })
            .unwrap_or_else(|e| JobStatus::Failed(e.to_string())),
            ExportJobKind::Trim {
                input,
                output,
                range,
                mode,
                sidecar_dir,
            } => trim_clip_with_options(
                &input,
                &output,
                range,
                mode,
                sidecar_dir.as_deref(),
                Some(&on_progress_cb),
            )
            .map(|r| JobStatus::Done(r.path))
            .unwrap_or_else(|e| JobStatus::Failed(e.to_string())),
        };

        let listener_on_done = {
            let mut state = lock.lock().expect("queue lock");
            state.running_input = None;
            state.progress.remove(&job_id);
            if let Some(meta) = accel_meta {
                state.accel_meta.insert(job.id, meta);
            }
            state.statuses.insert(job.id, outcome.clone());
            let listener = state.on_change.clone();
            cv.notify_all();
            listener
        };
        if let Some(cb) = listener_on_done {
            cb(job.id, &outcome);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_idle_input_rename_rewrites_queued_jobs_and_rejects_running_input() {
        let queue = ExportQueue::new(false);
        queue.set_buffer_active(true);

        let old_path = PathBuf::from("D:\\clips\\old.mkv");
        let new_path = PathBuf::from("D:\\clips\\new.mkv");

        let _job_id = queue.enqueue(
            JobPriority::Proxy,
            ExportJobKind::Proxy {
                input: old_path.clone(),
                output: PathBuf::from("D:\\clips\\.cache\\proxies\\clip-1.mp4"),
                is_hdr: false,
                tonemap: TonemapConfig::default(),
            },
        );

        queue
            .with_idle_input_rename(&old_path, &new_path, || "busy", || Ok(()))
            .expect("rename succeeds while queued job is paused");

        {
            let (lock, _) = &*queue.inner;
            let state = lock.lock().expect("queue lock");
            assert_eq!(state.proxies.len(), 1);
            assert_eq!(state.proxies[0].kind.input_path(), new_path.as_path());
        }

        // Simulate a running job on `new_path` and verify busy rejection.
        {
            let (lock, _) = &*queue.inner;
            let mut state = lock.lock().expect("queue lock");
            state.running_input = Some(new_path.clone());
        }

        let err = queue
            .with_idle_input_rename(&new_path, &old_path, || "busy", || Ok(()))
            .expect_err("rename should be rejected while job is running");
        assert_eq!(err, "busy");

        {
            let (lock, _) = &*queue.inner;
            let mut state = lock.lock().expect("queue lock");
            state.running_input = None;
        }
    }
}
