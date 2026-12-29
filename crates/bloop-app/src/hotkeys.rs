//! App-wide global hotkey lifecycle and live-reload manager.

use std::sync::Arc;
use std::thread::{self, JoinHandle};

use bloop_hotkeys::HotkeyListener;

use crate::settings::{HotkeyConflictDto, HotkeySettings};
use crate::state::AppState;

pub struct AppHotkeyManager {
    listener: Option<HotkeyListener>,
    dispatch_thread: Option<JoinHandle<()>>,
}

impl AppHotkeyManager {
    pub fn new() -> Self {
        Self {
            listener: None,
            dispatch_thread: None,
        }
    }

    /// Tear down any active global hook and install the bindings from `settings`.
    pub fn reload(
        &mut self,
        settings: &HotkeySettings,
        state: Arc<AppState>,
    ) -> Result<Vec<HotkeyConflictDto>, String> {
        let mut normalized = settings.clone();
        let conflicts = normalized.normalize_all()?;
        let binds = normalized.to_action_binds()?;

        self.stop();

        if binds.is_empty() {
            return Ok(conflicts);
        }

        let (listener, receiver) = HotkeyListener::start_events(binds)
            .map_err(|e| format!("global hotkeys unavailable: {e}"))?;

        let dispatch_thread = thread::Builder::new()
            .name("bloop-hotkey-dispatch".to_string())
            .spawn(move || {
                while let Ok(event) = receiver.recv() {
                    state.dispatch_hotkey_event(event);
                }
            })
            .map_err(|e| format!("failed to spawn hotkey dispatcher: {e}"))?;

        self.listener = Some(listener);
        self.dispatch_thread = Some(dispatch_thread);
        Ok(conflicts)
    }

    pub fn stop(&mut self) {
        // Dropping `HotkeyListener` closes its hook thread and disconnects the channel,
        // causing `dispatch_thread` to exit cleanly.
        drop(self.listener.take());
        if let Some(handle) = self.dispatch_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AppHotkeyManager {
    fn drop(&mut self) {
        self.stop();
    }
}
