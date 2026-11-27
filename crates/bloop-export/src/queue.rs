//! Single-worker priority export queue that pauses behind an active capture
//! buffer by default (design spec §7.9).

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use crate::preset::ExportPreset;
use crate::runner::{export_clip_range, extract_poster, generate_proxy};
use crate::tonemap::TonemapConfig;
use crate::trim::{trim_clip, TrimMode, TrimRange};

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
    },
}

/// Callback invoked whenever a job changes status (called outside the queue mutex).
pub type StatusListener = Arc<dyn Fn(JobId, &JobStatus) + Send + Sync>;

struct QueuedJob {
    id: JobId,
    kind: ExportJobKind,
}

struct QueueState {
    next_id: u64,
    buffer_active: bool,
    allow_while_buffering: bool,
    stop: bool,
    exports: VecDeque<QueuedJob>,
    proxies: VecDeque<QueuedJob>,
    statuses: HashMap<JobId, JobStatus>,
    on_change: Option<StatusListener>,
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
                stop: false,
                exports: VecDeque::new(),
                proxies: VecDeque::new(),
                statuses: HashMap::new(),
                on_change: None,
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
        let (job, listener_on_start) = {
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
                    state.statuses.insert(next.id, JobStatus::Running);
                    let listener = state.on_change.clone();
                    break (next, listener);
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

        let outcome = match job.kind {
            ExportJobKind::Poster {
                input,
                output,
                is_hdr,
                tonemap,
            } => extract_poster(&input, &output, is_hdr, &tonemap)
                .map(JobStatus::Done)
                .unwrap_or_else(|e| JobStatus::Failed(e.to_string())),
            ExportJobKind::Proxy {
                input,
                output,
                is_hdr,
                tonemap,
            } => generate_proxy(&input, &output, is_hdr, &tonemap)
                .map(JobStatus::Done)
                .unwrap_or_else(|e| JobStatus::Failed(e.to_string())),
            ExportJobKind::Export {
                input,
                output,
                preset,
                range,
            } => export_clip_range(&input, &output, &preset, range)
                .map(|r| JobStatus::Done(r.path))
                .unwrap_or_else(|e| JobStatus::Failed(e.to_string())),
            ExportJobKind::Trim {
                input,
                output,
                range,
                mode,
            } => trim_clip(&input, &output, range, mode)
                .map(|r| JobStatus::Done(r.path))
                .unwrap_or_else(|e| JobStatus::Failed(e.to_string())),
        };

        let listener_on_done = {
            let mut state = lock.lock().expect("queue lock");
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
