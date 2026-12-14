// SPDX-License-Identifier: GPL-2.0

//! A kernel work item, as a thread.
//!
//! Upstream's `cmd_work`, per-connector scanout work and control watchdog are workqueue items. The
//! properties the driver relies on are kept: an item never runs concurrently with itself, enqueueing
//! an item that is already pending does nothing, enqueueing one that is running makes it run once
//! more afterwards (so no wakeup is lost), and a delayed enqueue of a pending item is ignored.

use kernel::time::Delta;
use std::sync::{Condvar, Mutex};
use std::time::Instant;

#[derive(Default)]
struct State {
    /// Queued to run once `due` has passed (immediately when `None`).
    pending: bool,
    due: Option<Instant>,
    running: bool,
    stopped: bool,
}

/// One work item. [`WorkSlot::serve`] runs it on the calling thread until [`WorkSlot::stop`].
pub struct WorkSlot {
    name: &'static str,
    state: Mutex<State>,
    cv: Condvar,
}

impl WorkSlot {
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
        }
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue the item to run now. Returns whether it was newly queued.
    pub fn enqueue(&self) -> bool {
        let mut s = self.lock();
        if s.stopped {
            return false;
        }
        let newly = !s.pending;
        s.pending = true;
        // An immediate enqueue overrides a pending delay, as `mod_delayed_work(.., 0)` would; a
        // plain kernel `queue_work` on a delayed item does the same by running it now.
        s.due = None;
        self.cv.notify_all();
        newly
    }

    /// Queue the item to run after `delay`, unless it is already pending.
    pub fn enqueue_delayed(&self, delay: Delta) -> bool {
        let mut s = self.lock();
        if s.stopped || s.pending {
            return false;
        }
        s.pending = true;
        s.due = Some(Instant::now() + delay.to_std());
        self.cv.notify_all();
        true
    }

    /// Drop a pending run (the running one, if any, finishes).
    pub fn cancel(&self) {
        let mut s = self.lock();
        s.pending = false;
        s.due = None;
    }

    /// Stop serving: cancel anything pending and wait (bounded) for a running pass to finish.
    pub fn stop(&self) {
        let mut s = self.lock();
        s.stopped = true;
        s.pending = false;
        self.cv.notify_all();
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while s.running {
            let now = Instant::now();
            if now >= deadline {
                kernel::pr_warn!("hardcore_benz: work item {} still running at stop\n", self.name);
                break;
            }
            s = self
                .cv
                .wait_timeout(s, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.lock().stopped
    }

    /// Run the item each time it is queued, until stopped. Call from the item's own thread.
    pub fn serve(&self, mut run: impl FnMut()) {
        loop {
            {
                let mut s = self.lock();
                loop {
                    if s.stopped {
                        return;
                    }
                    if s.pending {
                        match s.due {
                            None => break,
                            Some(due) => {
                                let now = Instant::now();
                                if now >= due {
                                    break;
                                }
                                s = self
                                    .cv
                                    .wait_timeout(s, due - now)
                                    .unwrap_or_else(|e| e.into_inner())
                                    .0;
                                continue;
                            }
                        }
                    }
                    s = self.cv.wait(s).unwrap_or_else(|e| e.into_inner());
                }
                s.pending = false;
                s.due = None;
                s.running = true;
            }
            run();
            let mut s = self.lock();
            s.running = false;
            self.cv.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    #[test]
    fn an_enqueue_during_a_run_runs_it_once_more() {
        let slot = Arc::new(WorkSlot::new("t"));
        let runs = Arc::new(AtomicU32::new(0));
        let (s2, r2) = (slot.clone(), runs.clone());
        let t = std::thread::spawn(move || {
            s2.serve(|| {
                let n = r2.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Enqueued twice while running: coalesces into one more run.
                    s2.enqueue();
                    s2.enqueue();
                }
            })
        });
        slot.enqueue();
        std::thread::sleep(std::time::Duration::from_millis(100));
        slot.stop();
        t.join().unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_delayed_enqueue_waits_and_an_immediate_one_overrides_it() {
        let slot = Arc::new(WorkSlot::new("t"));
        let runs = Arc::new(AtomicU32::new(0));
        let (s2, r2) = (slot.clone(), runs.clone());
        let t = std::thread::spawn(move || s2.serve(|| { r2.fetch_add(1, Ordering::SeqCst); }));
        slot.enqueue_delayed(Delta::from_millis(200));
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        slot.enqueue();
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        slot.stop();
        t.join().unwrap();
    }
}
