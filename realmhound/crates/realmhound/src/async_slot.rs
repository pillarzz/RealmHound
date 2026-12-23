//! Lightweight single-slot background worker for UI panels.
//!
//! Spawns a short-lived thread for an async read/parse task (e.g., SQLite
//! queries or chat log file loads), wakes the egui context when the result is
//! ready, and uses a monotonic generation counter to discard stale results
//! without holding persistent database handles across account switches or
//! deletions.

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use eframe::egui;

/// A single in-flight background computation with generation-based cancellation.
pub struct AsyncSlot<T: Send + 'static> {
    generation: u64,
    pending: Option<(u64, Receiver<T>)>,
}

impl<T: Send + 'static> Default for AsyncSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Send + 'static> AsyncSlot<T> {
    pub const fn new() -> Self {
        Self {
            generation: 0,
            pending: None,
        }
    }

    /// Returns true if a background task is currently in flight.
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Invalidate any in-flight work so its result will be ignored on arrival.
    pub fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending = None;
    }

    /// Spawn a background task under a fresh generation, waking `ctx` on completion.
    pub fn spawn(
        &mut self,
        name: &str,
        ctx: egui::Context,
        work: impl FnOnce() -> T + Send + 'static,
    ) {
        self.generation = self.generation.wrapping_add(1);
        let gen = self.generation;
        let (tx, rx) = mpsc::channel();
        self.pending = Some((gen, rx));

        let spawn_res = thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                let value = work();
                if tx.send(value).is_ok() {
                    ctx.request_repaint();
                }
            });
        if let Err(err) = spawn_res {
            tracing::warn!("[ASYNC_SLOT] failed to spawn {name}: {err}");
            self.pending = None;
        }
    }

    /// Poll for a completed result matching the current generation.
    pub fn poll(&mut self) -> Option<T> {
        let (gen, rx) = self.pending.as_ref()?;
        match rx.try_recv() {
            Ok(value) => {
                let gen = *gen;
                self.pending = None;
                (gen == self.generation).then_some(value)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.pending = None;
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn delivers_latest_generation_and_discards_stale() {
        let ctx = egui::Context::default();
        let mut slot: AsyncSlot<u32> = AsyncSlot::new();
        slot.spawn("test-1", ctx.clone(), || {
            thread::sleep(Duration::from_millis(20));
            1
        });
        slot.spawn("test-2", ctx, || 2);

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut got = None;
        while Instant::now() < deadline {
            if let Some(v) = slot.poll() {
                got = Some(v);
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(got, Some(2));
        assert!(!slot.is_pending());
    }
}
