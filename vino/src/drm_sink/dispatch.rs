// SPDX-License-Identifier: GPL-2.0

//! Publishing desired state to the asynchronous workers.
//!
//! Atomic callbacks run in contexts that may not sleep or touch USB, so they record what the
//! dock should be doing and wake a worker. Each operation class owns one slot, which makes an
//! update infallible and lets a stale cursor position or stream state be overwritten rather
//! than queued behind the state that replaced it.

use super::*;

impl VinoDrmData {
    /// Publish the latest desired operation for a connector and wake the async worker.
    ///
    /// Each operation class has one fixed slot, so updates cannot fail allocation and obsolete
    /// cursor positions or stream states do not build a backlog.
    pub(super) fn queue_cmd(&self, _dev: &VinoDrmDevice, cmd: KmsCmd) {
        let mut pending = self.pending_kms.lock();
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        pending.update(cmd);
        // Registration precedes the blocking encrypted setup and platform readiness interval.
        // Retain and coalesce commands that arrive there, but do not let them touch the dock.
        if !self.kms_activation_ready() {
            return;
        }
        // Enqueue while the queue lock still serializes us with `shutdown()`.
        self.cmd_work.enqueue();
        drop(pending);
    }

    /// Publish the end of bring-up and wake transport state retained while it ran.
    pub(crate) fn publish_kms_activation_ready(&self, dev: &VinoDrmDevice) {
        let pending = self.pending_kms.lock();
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        // Share `pending_kms` with `queue_cmd` as the readiness/wakeup handshake: either this sees
        // a retained command, or a later producer sees readiness and enqueues the work itself.
        self.kms_activation_ready.store(true, Ordering::Release);
        if !pending.is_empty() {
            self.cmd_work.enqueue();
        }
        drop(pending);
        // Plane state may also have arrived after CP engagement but before activation readiness.
        // Its worker gates on the same flag and leaves the coalesced frame in place until this
        // wake.
        self.enqueue_scanout_all(dev);
    }

    /// Tell `connector`'s scanout worker that its surface has new content.
    ///
    /// evdi has already copied the damaged rectangles into the connector's [`Surface`] and the
    /// strips they touch have been re-hashed, so there is nothing to snapshot: the worker compares
    /// every strip's hash with what the dock last accepted. The slot only says "look again", and a
    /// pending one is kept as it is -- the next pass reads the newest content either way. The clips
    /// are carried for diagnostics only.
    pub fn queue_scanout(&self, connector: u8, w: usize, h: usize, clips: &[DamageRect]) {
        let connector_index = connector as usize;
        if connector_index >= MAX_CONNECTORS || self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        // A real update carries newer content than an armed repaint.
        self.settle_repaint.lock()[connector_index] = None;
        let mut pending = self.pending_scanout.lock();
        let frame = match pending[connector_index].take() {
            Some(mut queued) if queued.w == w && queued.h == h => {
                for &c in clips {
                    if queued.nclips < MAX_DAMAGE_CLIPS {
                        queued.clips[queued.nclips] = c;
                        queued.nclips += 1;
                    }
                }
                queued
            }
            _ => {
                let mut frame = PendingScanout {
                    connector,
                    clips: [(0, 0, 0, 0); MAX_DAMAGE_CLIPS],
                    nclips: 0,
                    w,
                    h,
                };
                for &c in clips.iter().take(MAX_DAMAGE_CLIPS) {
                    frame.clips[frame.nclips] = c;
                    frame.nclips += 1;
                }
                frame
            }
        };
        pending[connector_index] = Some(frame);
        drop(pending);
        self.enqueue_scanout(self, connector_index);
    }

    /// Wake `connector`'s scanout worker. Enqueueing an already-pending item is a no-op, and
    /// enqueueing one that is currently running re-arms it, preserving an update that arrives
    /// during encoding for the worker's next pass.
    pub(super) fn enqueue_scanout(&self, _dev: &VinoDrmDevice, connector: usize) {
        if let Some(work) = self.scanout_work.get(connector) {
            work.enqueue();
        }
    }

    /// Wait for any frame already in flight on a scanout worker to finish, after [`Self::cmd_busy`]
    /// has been published. A worker that has not yet started re-checks `cmd_busy` and backs off on
    /// its own; this only covers one that got past that check before the flag was set.
    ///
    /// Bounded, and it proceeds anyway on timeout: a mode-set that never reaches the dock is worse
    /// than one that races a frame, and this is the path cold activation depends on. The bound is
    /// generous against a worst-case frame (a ~3.19 MB keyframe: ~21 ms to encode plus its wire
    /// time), so exceeding it means something is genuinely wedged and the log line is the point.
    pub(super) fn wait_for_video_idle(&self) {
        use core::sync::atomic::Ordering::SeqCst;
        for _ in 0..500 {
            if !self.video_inflight.iter().any(|f| f.load(SeqCst)) {
                return;
            }
            fsleep(Delta::from_millis(1));
        }
        pr_warn!("vino: timed out waiting for in-flight scanout before a mode-set; proceeding\n");
    }

    /// Wake every connector's scanout worker. Used by `cmd_work` once its batch is done, since a
    /// command batch is exactly what makes the scanout workers bail (see [`run_scanout_worker`]).
    pub(crate) fn enqueue_scanout_all(&self, dev: &VinoDrmDevice) {
        for connector in 0..MAX_CONNECTORS {
            self.enqueue_scanout(dev, connector);
        }
    }

    /// Record that `connector` owes a full keyframe, and refill its settle-repaint budget.
    ///
    /// Mode sets, output enables, and gamma changes use this path. Training
    /// and settle repaints may re-raise the keyframe bit without refilling
    /// the budget, which bounds idle keyframe generation.
    pub(super) fn owe_keyframe(&self, connector: usize) {
        self.keyframe_pending
            .fetch_or(1u32 << connector, Ordering::Release);
        self.settle_budget[connector].store(SETTLE_REPAINTS, Ordering::Relaxed);
        // Whatever left the dock's framebuffer undefined left its cursor bitmap undefined too, so
        // the two invalidations are raised together. Keeping them in one place is deliberate:
        // their being separate is exactly how the cursor came to be dropped on a mode-set.
        self.cursor_epoch[connector].fetch_add(1, Ordering::Release);
        self.cursor_geometry.lock()[connector] = None;
    }

    /// Note a cursor command the dock has just accepted, so [`Self::rearm_cursor`] can replay it.
    pub(super) fn record_cursor(&self, cmd: &KmsCmd) {
        let connector = cmd.connector();
        if connector >= MAX_CONNECTORS {
            return;
        }
        let mut slots = self.cursor_shot.lock();
        match cmd {
            KmsCmd::CursorImage { w, h, bgra, .. } => {
                let mut copy = KVec::new();
                if copy.extend_from_slice(bgra, GFP_KERNEL).is_err() {
                    // A cursor that cannot be cached is still on the dock; it just will not be
                    // restored across the next mode set. Nothing else depends on this.
                    return;
                }
                match &mut slots[connector] {
                    Some(shot) => {
                        shot.w = *w;
                        shot.h = *h;
                        shot.bgra = copy;
                    }
                    slot @ None => {
                        *slot = Some(CursorShot {
                            w: *w,
                            h: *h,
                            bgra: copy,
                            x: 0,
                            y: 0,
                            visible: false,
                        })
                    }
                }
            }
            KmsCmd::CursorMove { x, y, visible, .. } => {
                if let Some(shot) = &mut slots[connector] {
                    shot.x = *x;
                    shot.y = *y;
                    shot.visible = *visible;
                }
            }
            _ => {}
        }
    }

    /// Re-upload the cursor on every connector in `connectors` after a mode set discarded it.
    ///
    /// `owe_keyframe` marks the dock's cursor stale, but only a compositor commit on the cursor
    /// plane acted on that mark -- and a pointer that is not moving never produces one, so the
    /// cursor stayed missing until it was moved. Replaying the cached shot closes that window
    /// without waiting for userspace.
    pub(super) fn rearm_cursor(&self, dev: &VinoDrmDevice, connectors: u32) {
        for connector in 0..MAX_CONNECTORS {
            if connectors & (1u32 << connector) == 0 {
                continue;
            }
            let (w, h, bgra, x, y, visible) = {
                let slots = self.cursor_shot.lock();
                let Some(shot) = &slots[connector] else {
                    continue;
                };
                let mut copy = KVec::new();
                if copy.extend_from_slice(&shot.bgra, GFP_KERNEL).is_err() {
                    continue;
                }
                (shot.w, shot.h, copy, shot.x, shot.y, shot.visible)
            };
            let connector = connector as u8;
            // The same order the plane callback uses, and the same order `cmd_work` drains them
            // in: geometry, then bitmap, then position.
            self.queue_cmd(dev, KmsCmd::CursorCreate { connector, w, h });
            self.queue_cmd(
                dev,
                KmsCmd::CursorImage {
                    connector,
                    w,
                    h,
                    bgra,
                },
            );
            self.queue_cmd(
                dev,
                KmsCmd::CursorMove {
                    connector,
                    x,
                    y,
                    visible,
                },
            );
        }
    }

    /// Choose the next frame or delay for `connector`.
    ///
    /// Neither means this connector is idle and its worker can exit.
    pub(super) fn select_scanout(&self, connector: usize) -> (Option<PendingScanout>, Option<i64>) {
        let socket = connector + 1;
        // Keep a frame that arrived before the cadence deadline in the
        // coalescing slot. Userspace may stop committing after that flip, so
        // discarding it could leave the newest image unsent.
        // A dock with a sustained budget is held to it ahead of everything else, including an owed
        // keyframe: the frame that overruns it costs the session, not a repaint. The coalescing
        // slot keeps the newest image meanwhile, so waiting here drops intermediate frames rather
        // than delaying the desktop.
        if let Some(us) = self.stream_budget_wait_us() {
            return (None, Some(us));
        }
        let mut pending = self.pending_scanout.lock();
        let mut selected = None;
        let mut wait_us: Option<i64> = None;
        if self.modeset_requested[connector].load(Ordering::Acquire) != 0
            && pending[connector].is_some()
        {
            let owes_keyframe =
                self.keyframe_pending.load(Ordering::Acquire) & (1u32 << connector) != 0;
            let elapsed_us = self.last_frame.lock()[connector]
                .map_or(self.frame_period_us(), |t| t.elapsed().as_micros_ceil());
            // An owed keyframe normally jumps the cadence queue, because it is the frame that makes
            // the output correct and a compositor may not send another. A dock sharing the control
            // pipe cannot grant that: a keyframe is its largest frame, and anything that re-raises
            // the keyframe bit would let it bypass the interval repeatedly and hold the endpoint
            // for as long as it keeps being raised. There the interval binds every frame.
            let urgent = owes_keyframe && !self.video_on_ctrl_pipe();
            if urgent || elapsed_us >= self.frame_period_us() {
                selected = pending[connector].take();
                // A busy compositor continuously replaces `settle_repaint`.
                // Force cadence-selected frames to be keyframes while training;
                // the elapsed check above still applies the cadence limit.
                let sustaining = self.sustain_until.lock()[connector]
                    .is_some_and(|until| (until - Instant::<Monotonic>::now()).as_millis() > 0);
                if sustaining {
                    self.keyframe_pending
                        .fetch_or(1u32 << connector, Ordering::Release);
                }
            } else {
                wait_us = Some(self.frame_period_us() - elapsed_us);
            }
        }
        // Nothing flipped in. Fall back to the one-shot settle repaint if one is due, so a
        // compositor that went idle straight after enabling the output still ends up with its real
        // desktop on the panel rather than the buffer that happened to be current when the
        // mode-set's keyframe went out.
        if selected.is_none() {
            let mut settle = self.settle_repaint.lock();
            if self.modeset_requested[connector].load(Ordering::Acquire) == 0 {
                settle[connector] = None;
            } else if let Some((due, _, _)) = settle[connector].as_ref() {
                let remaining = *due - Instant::<Monotonic>::now();
                if remaining.as_millis() <= 0 {
                    let taken = settle[connector].take();
                    let as_keyframe = taken.as_ref().is_some_and(|(_, _, kf)| *kf);
                    selected = taken.map(|(_, f, _)| f);
                    if as_keyframe {
                        self.keyframe_pending
                            .fetch_or(1u32 << connector, Ordering::Release);
                    }
                    let kind = if as_keyframe {
                        "settle repaint (compositor idle after mode-set)"
                    } else {
                        "debt repaint (retransmissions owed, compositor idle)"
                    };
                    vino_debug!("vino: socket {socket} {kind}\n");
                } else {
                    let remaining = remaining.as_micros_ceil().max(1);
                    wait_us = Some(wait_us.map_or(remaining, |old| old.min(remaining)));
                }
            }
        }
        (selected, wait_us)
    }
}
