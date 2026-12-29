// SPDX-License-Identifier: GPL-3.0-or-later
//! Which engine runs a session: FreeRDP in this process, or, on Linux, macOS and
//! Windows with `TRANSOM_ENGINE=helper`, FreeRDP in a `transom-engine` process per
//! session (ADR 0009; macOS: ADR 0011; Windows, in an AppContainer: ADR 0010).

use std::path::PathBuf;

use transom_view::core::config::SessionConfig;
use transom_view::core::engine::{EngineError, EngineHandle, EventSink, RdpEngine};
use transom_view_freerdp::FreeRdpEngine;

pub struct Engine {
    in_process: FreeRdpEngine,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    helper: Option<transom_view_ipc::HelperEngine>,
}

impl Engine {
    /// `config_dir`: FreeRDP's configuration folder.
    pub fn new(config_dir: PathBuf) -> Self {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let helper = match std::env::var("TRANSOM_ENGINE").ok().as_deref() {
            Some("helper") => {
                let h = transom_view_ipc::HelperEngine::new(config_dir.clone());
                match h.helper_path() {
                    Ok(p) => {
                        tracing::info!(helper = %p.display(), "sessions run in a helper process")
                    }
                    Err(e) => tracing::warn!("finding the engine helper: {e}"),
                }
                Some(h)
            }
            None | Some("" | "in-process") => None,
            Some(other) => {
                tracing::warn!(
                    "TRANSOM_ENGINE={other:?}: not \"helper\" or \"in-process\"; in-process"
                );
                None
            }
        };
        Self {
            in_process: FreeRdpEngine::new(config_dir),
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            helper,
        }
    }
}

impl RdpEngine for Engine {
    fn connect(&self, config: SessionConfig, sink: EventSink) -> Result<EngineHandle, EngineError> {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if let Some(h) = &self.helper {
            match transom_view_ipc::HelperEngine::in_process_reason(&config) {
                None => {
                    // The helper's AppContainer can't read the permissions of all the
                    // folders FreeRDP's system configuration is in (ADR 0010).
                    #[cfg(windows)]
                    transom_view_freerdp::check_system_config().map_err(EngineError::Init)?;
                    return h.connect(config, sink);
                }
                Some(why) => tracing::warn!("this session's engine runs in-process: {why}"),
            }
        }
        self.in_process.connect(config, sink)
    }
}
