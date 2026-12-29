// SPDX-License-Identifier: GPL-3.0-or-later
//! Which engine runs a session: FreeRDP in this process, or, on Linux and macOS with
//! `TRANSOM_ENGINE=helper`, FreeRDP in a `transom-engine` process per session
//! (ADR 0009, ADR 0011).

use std::path::PathBuf;

use transom_view::core::config::SessionConfig;
use transom_view::core::engine::{EngineError, EngineHandle, EventSink, RdpEngine};
use transom_view_freerdp::FreeRdpEngine;

pub struct Engine {
    in_process: FreeRdpEngine,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    helper: Option<transom_view_ipc::HelperEngine>,
}

impl Engine {
    /// `config_dir`: FreeRDP's configuration folder.
    pub fn new(config_dir: PathBuf) -> Self {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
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
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            helper,
        }
    }
}

impl RdpEngine for Engine {
    fn connect(&self, config: SessionConfig, sink: EventSink) -> Result<EngineHandle, EngineError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(h) = &self.helper {
            match transom_view_ipc::HelperEngine::in_process_reason(&config) {
                None => return h.connect(config, sink),
                Some(why) => tracing::warn!("this session's engine runs in-process: {why}"),
            }
        }
        self.in_process.connect(config, sink)
    }
}
