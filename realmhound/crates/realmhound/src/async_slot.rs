//! Lightweight single-slot background worker for UI panels.
//!
//! Enforces at most one running background thread per slot (coalescing
//! superseded requests into a single queued latest task), tracks the worker's
//! [`JoinHandle`] so callers can explicitly [`AsyncSlot::drain`] open database
//! or file readers before teardown / Windows account deletion, and uses a
//! monotonic generation counter to discard stale results.

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread::{self, JoinHandle};

use eframe::egui;

type QueuedWork<T> = (
    String,
    egui::Context,
    Box<dyn FnOnce() -> T + Send + 'static>,
);

struct InFlight<T> {
    generation: u64,
    rx: Receiver<T>,
    handle: JoinHandle<()>,
}

/// A single-concurrency background computation slot with generation-based
/// cancellation, latest-request coalescing, and explicit teardown draining.
pub struct AsyncSlot<T: Send + 'static> {
    generation: u64,
    in_flight: Option<InFlight<T>>,
    queued: Option<QueuedWork<T>>,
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
            in_flight: None,
            queued: None,
        }
    }

    /// Returns true if a background task is currently running or queued.
    pub fn is_pending(&self) -> bool {
        self.in_flight.is_some() || self.queued.is_some()
    }

    /// Invalidate any in-flight or queued work so its result will be ignored.
    /// Keeps tracking any running worker's `JoinHandle` so concurrency stays
    /// bounded and [`Self::drain`] can still wait for it to close resources.
    pub fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.queued = None;
    }

    /// Schedule a background task under a fresh generation, waking `ctx` on
    /// completion. If a worker is already running, the new task is queued
    /// (overwriting any earlier queued task) and launched once the current
    /// worker finishes, preventing overlapping DB/file workers.
    pub fn spawn(
        &mut self,
        name: &str,
        ctx: egui::Context,
        work: impl FnOnce() -> T + Send + 'static,
    ) {
        self.generation = self.generation.wrapping_add(1);
        if self.in_flight.is_some() {
            self.queued = Some((name.to_string(), ctx, Box::new(work)));
            return;
        }
        self.start_worker(name, ctx, Box::new(work));
    }

    fn start_worker(
        &mut self,
        name: &str,
        ctx: egui::Context,
        work: Box<dyn FnOnce() -> T + Send + 'static>,
    ) {
        let gen = self.generation;
        let (tx, rx) = mpsc::channel();
        let spawn_res = thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                let value = work();
                let _ = tx.send(value);
                ctx.request_repaint();
            });
        match spawn_res {
            Ok(handle) => {
                self.in_flight = Some(InFlight {
                    generation: gen,
                    rx,
                    handle,
                });
            }
            Err(err) => {
                tracing::warn!("[ASYNC_SLOT] failed to spawn {name}: {err}");
            }
        }
    }

    /// Poll for a completed result matching the current generation.
    /// When an in-flight worker completes, joins its handle and launches any
    /// queued replacement task.
    pub fn poll(&mut self) -> Option<T> {
        let recv_result = match self.in_flight.as_ref() {
            Some(flight) => match flight.rx.try_recv() {
                Ok(v) => Some(Ok(v)),
                Err(TryRecvError::Disconnected) => Some(Err(())),
                Err(TryRecvError::Empty) => None,
            },
            None => None,
        };

        let Some(outcome) = recv_result else {
            return None;
        };

        let flight = self.in_flight.take().expect("checked Some above");
        let _ = flight.handle.join();

        if let Some((name, ctx, work)) = self.queued.take() {
            self.start_worker(&name, ctx, work);
            return None;
        }

        match outcome {
            Ok(value) if flight.generation == self.generation => Some(value),
            _ => None,
        }
    }

    /// Cancel queued work and block until any running worker thread finishes
    /// and releases its file/database handles.
    pub fn drain(&mut self) {
        self.cancel();
        if let Some(flight) = self.in_flight.take() {
            drop(flight.rx);
            let _ = flight.handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[test]
    fn coalesces_queued_work_and_bounds_concurrency_to_one() {
        let ctx = egui::Context::default();
        let mut slot: AsyncSlot<u32> = AsyncSlot::new();
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));

        for val in 1..=3u32 {
            let a = Arc::clone(&active);
            let m = Arc::clone(&max_active);
            slot.spawn(&format!("test-{val}"), ctx.clone(), move || {
                let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
                m.fetch_max(cur, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(15));
                a.fetch_sub(1, Ordering::SeqCst);
                val
            });
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut got = None;
        while Instant::now() < deadline {
            if let Some(v) = slot.poll() {
                got = Some(v);
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(got, Some(3), "only the latest coalesced task is delivered");
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            1,
            "no overlapping workers"
        );
        assert!(!slot.is_pending());
    }

    #[test]
    fn drain_waits_for_in_flight_worker_and_drops_queued() {
        let ctx = egui::Context::default();
        let mut slot: AsyncSlot<u32> = AsyncSlot::new();
        let finished = Arc::new(AtomicUsize::new(0));
        let f1 = Arc::clone(&finished);
        slot.spawn("drain-1", ctx.clone(), move || {
            thread::sleep(Duration::from_millis(20));
            f1.fetch_add(1, Ordering::SeqCst);
            1
        });
        let f2 = Arc::clone(&finished);
        slot.spawn("drain-2", ctx, move || {
            f2.fetch_add(10, Ordering::SeqCst);
            2
        });

        slot.drain();
        assert_eq!(finished.load(Ordering::SeqCst), 1);
        assert!(!slot.is_pending());
        assert_eq!(slot.poll(), None);
    }
}
