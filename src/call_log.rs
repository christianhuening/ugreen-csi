//! One line in the log for every CSI call.

use std::time::Instant;

use tonic::{Response, Status};

/// Writes one line to the log when a call ends. Never give it a whole request, because of the secrets in it.
pub struct CallLog {
    call: &'static str,
    /// Only for `CreateVolume`, which has no ID before it succeeds.
    pub name: String,
    pub volume: String,
    pub node: String,
    started: Instant,
}

impl CallLog {
    pub fn start(call: &'static str) -> Self {
        Self {
            call,
            name: String::new(),
            volume: String::new(),
            node: String::new(),
            started: Instant::now(),
        }
    }

    pub fn for_volume(call: &'static str, volume: &str) -> Self {
        let mut log = Self::start(call);
        log.volume = volume.to_string();
        log
    }

    pub fn finish<Answer>(
        self,
        result: Result<Answer, Status>,
    ) -> Result<Response<Answer>, Status> {
        let known = |text: String| Some(text).filter(|text| !text.is_empty());
        let (name, volume, node) = (known(self.name), known(self.volume), known(self.node));
        let duration_ms = self.started.elapsed().as_millis();
        match &result {
            Ok(_) => tracing::info!(name, volume, node, duration_ms, "{} succeeded", self.call),
            Err(status) => tracing::warn!(
                name,
                volume,
                node,
                duration_ms,
                code = ?status.code(),
                reason = status.message(),
                "{} failed",
                self.call
            ),
        }
        result.map(Response::new)
    }
}
