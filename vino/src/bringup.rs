// SPDX-License-Identifier: GPL-2.0
// SPDX-FileCopyrightText: Copyright (C) 2026 Mike Lothian

//! Bring a dock's control session up and keep it alive: upstream's `BringUp` work item, run on a
//! thread of the daemon instead of the device's session workqueue.

use super::*;

/// How often one connector's sink has flapped, and how often vino has repaired it.
///
/// A sink that drops and returns within a second or two heals on its own, and a repair costs a
/// dock-wide re-activation, so a single flap is absorbed. One that keeps flapping is not settling:
/// after the dock is handed to another host and back it reports a connector present while nothing
/// drives its sink, and the panel stays dark through a bring-up that reports success. Measured on a
/// lit dock, no flap at all over seventy seconds; on one left dark that way, nine a minute on both
/// connectors.
#[derive(Copy, Clone)]
struct FlapTracker {
    seen: u32,
    since: Option<Instant<Monotonic>>,
    repairs: u32,
}

impl FlapTracker {
    /// Flaps inside [`Self::WINDOW`] after which the sink is repaired rather than absorbed.
    const REPAIR_COUNT: u32 = 3;
    const WINDOW_MS: i64 = 60_000;
    /// Repairs one connector may take before vino leaves it alone.
    ///
    /// A dock that flaps as a matter of course must not be able to hold vino in a loop of
    /// re-activations: a bounded few and then silence is recoverable, an unbounded stream is worse
    /// than the fault it is answering.
    const REPAIR_LIMIT: u32 = 3;

    const fn new() -> Self {
        Self {
            seen: 0,
            since: None,
            repairs: 0,
        }
    }

    /// Record a flap that healed on its own, and say whether this is the one to repair on.
    fn healed(&mut self, now: Instant<Monotonic>) -> bool {
        if self
            .since
            .is_none_or(|t| (now - t).as_millis() >= Self::WINDOW_MS)
        {
            self.since = Some(now);
            self.seen = 0;
        }
        self.seen += 1;
        if self.seen < Self::REPAIR_COUNT || self.repairs >= Self::REPAIR_LIMIT {
            return false;
        }
        self.seen = 0;
        self.since = None;
        self.repairs += 1;
        true
    }
}

/// Establish the transport, authenticate the link, configure the encrypted control session,
/// publish the connectors, then run the control keepalive until the device shuts down.
///
/// Blocks for the life of the session.
pub fn run_session(ddev: &drm_sink::VinoDrmData, profile: &'static DockProfile) {
    {
        let data: &drm_sink::VinoDrmData = ddev;
        // Naming the interface needs no I/O token, so the retry loop below can log without
        // holding one.
        let cdev = data.io.interface();
        // Establish the transport, authenticate the link and configure the encrypted control
        // session before publishing the connectors. A transient failure must not leave an
        // otherwise bound device inert until it is physically replugged.
        // A dock can refuse a session outright: it answers every control request while NAKing the
        // first EP02 bulk write until it times out. Back off to about half a minute before giving
        // the device up.
        const SESSION_ATTEMPTS: usize = 8;
        let mut established = false;
        for attempt in 1..=SESSION_ATTEMPTS {
            if data.is_shutting_down() {
                return;
            }
            // The token is taken per attempt and dropped before the backoff. Holding one across a
            // sleep that reaches seconds means a device reset cannot quiesce the driver: the USB
            // core's pre-reset waits for the last token, the reset that would recover a dock which
            // has stopped answering waits behind this loop, and an unbind waits behind the reset.
            let Ok(link) = UsbLink::open(&data.io, data.endpoints) else {
                return;
            };
            let dev = &link;
            let result = (|| -> Result {
                VinoDriver::bring_up(dev, profile)?;
                vino_dev_debug!(cdev, "plaintext session initialized\n");
                let mut session = VinoDriver::run_ake(dev)?;
                vino_dev_debug!(cdev, "HDCP AKE + LC + SKE complete\n");
                data.note_control_key(&session.ks, &session.riv);

                let mut edid_out: Option<KVec<u8>> = None;
                let mut edid_connectors: [Option<KVec<u8>>; VinoDriver::CP_SETUP_CONNECTORS] =
                    core::array::from_fn(|_| None);
                let mut video_keys = core::array::from_fn(|_| kernel::crypto::Secret::zeroed());
                let mut connectors_present = [false; VinoDriver::CP_SETUP_CONNECTORS];
                let mut discovery_deferred = [false; VinoDriver::CP_SETUP_CONNECTORS];
                let mut stream_opened = 0u32;
                let (n, wseq_end, ctr_end) = VinoDriver::send_cp_setup(
                    dev,
                    profile,
                    &mut session,
                    &mut edid_out,
                    &mut edid_connectors,
                    &mut video_keys,
                    &mut connectors_present,
                    &mut discovery_deferred,
                    &mut stream_opened,
                )?;
                vino_dev_debug!(cdev, "encrypted control setup complete ({n} messages)\n");

                // `send_cp_setup` only returns after an authenticated reply proves that the dock
                // engaged the session. Publish it before connector state so runtime recovery can
                // immediately finish any per-connector discovery transaction that was deferred.
                let drm_dev: &drm_sink::VinoDrmDevice = ddev;
                let data: &drm_sink::VinoDrmData = drm_dev;
                data.set_port_map(session.ports);
                data.set_cp_engaged(true);
                data.publish_session(
                    dev,
                    cp::SessionKey::new(*session.ks.raw())?,
                    &session.riv,
                    wseq_end,
                    ctr_end,
                    profile.protocol.ep84_queue_depth,
                );
                // Only the connectors whose stream this burst actually opened have consumed their
                // first sealed block. A connector with no sink yet is opened by whatever drives it
                // later, and must still start its chain at block zero.
                data.set_video_keys(video_keys, stream_opened)?;
                // The silence watchdog cannot live on this thread: this is the thread it exists
                // to notice has stopped running.
                data.start_cp_watchdog(drm_dev);

                // One line naming what setup found on every physical socket, including the ones
                // this dock does not drive as distinct streams. Which socket a monitor is in is
                // otherwise invisible from dmesg, and it decides whether a dark output is a sink
                // problem at all: a connector vino never drives cannot light whatever is plugged
                // into it. `cap` is the socket's DISPLAY-CAP push, `edid` its raw EDID; the pair
                // distinguishes an empty socket from one whose sink cannot be read.
                for connector in 0..usize::from(profile.topology.connectors) {
                    vino_dev_debug!(
                        cdev,
                        "socket {} -- cap:{} edid:{} deferred:{} driven:{}\n",
                        connector + 1,
                        if connectors_present[connector] {
                            "yes"
                        } else {
                            "no "
                        },
                        if edid_connectors[connector].is_some() {
                            "yes"
                        } else {
                            "no "
                        },
                        if discovery_deferred[connector] {
                            "yes"
                        } else {
                            "no "
                        },
                        if data.runtime_connector(connector) {
                            "yes"
                        } else {
                            "no "
                        },
                    );
                }

                // Cache complete per-connector discovery results before emitting the single initial
                // hotplug event. A timed-out connector remains absent and the keepalive's existing
                // bounded re-engagement path retries it without discarding the live session.
                for (connector, slot) in edid_connectors
                    .into_iter()
                    .enumerate()
                    .take(usize::from(profile.topology.connectors))
                {
                    if discovery_deferred[connector] {
                        continue;
                    }
                    let have_edid = slot.is_some();
                    if let Some(blob) = slot {
                        let n = blob.len();
                        data.set_edid(connector, blob);
                        vino_dev_debug!(
                            cdev,
                            "cached socket {socket} EDID ({n} bytes)\n",
                            socket = connector + 1
                        );
                    }
                    // A recovered EDID is the presence signal on both platforms. Publishing a
                    // connector without one puts a fallback mode into an empty socket and makes
                    // the dock lay out buffers for an output that does not exist.
                    if have_edid {
                        data.set_connected(connector);
                        dev_info!(
                            cdev,
                            "socket {socket} monitor connected\n",
                            socket = connector + 1
                        );
                    }
                }

                // Navarro normally receives each EDID on the fetch drain, exactly as DLM does, but
                // after a dock re-enumeration a response can arrive seconds late. Publishing that
                // partial topology lets userspace mode-set one connector while its sibling is still
                // arriving, which resets this dock, so retry the deferred connectors before the
                // single initial hotplug. They are interleaved: a connector that never answers must
                // not hold up one that would. A normal setup sends no additional control messages.
                if profile.protocol.per_connector_onehot {
                    /// How long the deferred connectors are retried before the topology is
                    /// published.
                    const INITIAL_RECOVERY_MS: i64 = 6000;
                    /// Extra time granted after a connector answers, for a sibling close behind it.
                    const SIBLING_GRACE_MS: i64 = 1500;

                    let mut pending: [bool; VinoDriver::CP_SETUP_CONNECTORS] =
                        core::array::from_fn(|connector| {
                            connector < usize::from(profile.topology.connectors)
                                && discovery_deferred[connector]
                                && data.runtime_connector(connector)
                                && !data.connector_present(connector)
                        });
                    // One probe answers "is this socket empty?"; a re-engage is seven messages
                    // carrying ~575 ms of mandated delay. A probe that cannot answer is not
                    // evidence of absence, so only a definite negative stands a connector down.
                    for connector in 0..VinoDriver::CP_SETUP_CONNECTORS {
                        if pending[connector]
                            && data.probe_connector_present(dev, connector as u8) == Some(false)
                        {
                            pending[connector] = false;
                        }
                    }

                    let started = Instant::<Monotonic>::now();
                    let mut give_up = started + Delta::from_millis(INITIAL_RECOVERY_MS);
                    let expired = |give_up: Instant<Monotonic>| {
                        (Instant::<Monotonic>::now() - give_up).as_millis() >= 0
                    };
                    let mut pass = 0u32;
                    while pending.iter().any(|p| *p)
                        && !data.is_shutting_down()
                        && !expired(give_up)
                    {
                        pass += 1;
                        for connector in 0..VinoDriver::CP_SETUP_CONNECTORS {
                            // Tested per connector, not per pass: a re-engage the dock ignores
                            // costs seconds, so a pass across four of them would run well past the
                            // window before anything looked at it.
                            if !pending[connector] || expired(give_up) {
                                continue;
                            }
                            // Nothing to recover where the dock reports no presence: the connector
                            // is offered and driven without an EDID, and re-engaging asserts the
                            // closed bracket, which resets a sink that is already lit.
                            if !data.reports_presence() {
                                pending[connector] = false;
                                continue;
                            }
                            if let Ok(true) = data.reengage_connector(dev, connector as u8) {
                                data.set_connected(connector);
                                pending[connector] = false;
                                vino_dev_debug!(
                                    cdev,
                                    "socket {socket} monitor connected during initial \
                                     recovery (pass {pass})\n",
                                    socket = connector + 1
                                );
                                let grace = Instant::<Monotonic>::now()
                                    + Delta::from_millis(SIBLING_GRACE_MS);
                                if (grace - give_up).as_millis() > 0 {
                                    give_up = grace;
                                }
                            }
                        }
                        fsleep(Delta::from_millis(250));
                    }
                    let waited = (Instant::<Monotonic>::now() - started).as_millis();
                    for connector in 0..VinoDriver::CP_SETUP_CONNECTORS {
                        if pending[connector] {
                            dev_warn!(
                                cdev,
                                "socket {socket} never answered its EDID fetch \
                                 ({pass} passes over {waited} ms); publishing without it\n",
                                socket = connector + 1
                            );
                        }
                    }
                }
                Ok(())
            })();

            drop(link);
            match result {
                Ok(()) => {
                    established = true;
                    break;
                }
                Err(e) if attempt < SESSION_ATTEMPTS => {
                    let backoff = 250i64 << (attempt - 1).min(5);
                    dev_warn!(
                        cdev,
                        "control-session attempt {attempt}/{SESSION_ATTEMPTS} failed \
                         ({e:?}); retrying in {backoff} ms\n"
                    );
                    fsleep(Delta::from_millis(backoff));
                }
                Err(e) => dev_err!(
                    cdev,
                    "control session failed after {SESSION_ATTEMPTS} attempts ({e:?})\n"
                ),
            }
        }
        if !established {
            return;
        }
        let Ok(link) = UsbLink::open(&data.io, data.endpoints) else {
            return;
        };
        let dev = &link;
        {
            let drm_dev: &drm_sink::VinoDrmDevice = ddev;
            // Ridge needs a bounded training interval before userspace can submit a mode set.
            // Navarro's working transcript has already performed its fixed status sequence in
            // `send_cp_setup`; another 1.3 seconds inserted ~84 messages before its first clear.
            if data.cp_engaged() && !profile.protocol.per_connector_onehot {
                let data: &drm_sink::VinoDrmData = drm_dev;
                let start = Instant::<Monotonic>::now();
                let window = Delta::from_millis(1300);
                let mut polls = 0u32;
                while Instant::<Monotonic>::now() - start < window && !data.is_shutting_down() {
                    let _ = data.send_cp(dev, 0x14, 0, |ctr| cp::device_query_req(ctr, 0x000c));
                    polls += 1;
                    fsleep(Delta::from_millis(15));
                }
                vino_dev_debug!(cdev, "link ready after {polls} status polls\n");
            }
            // Whether userspace has been given a connector to drive. The hold below keeps the
            // control link to itself until the mode set that answers this topology arrives, so it
            // is only meaningful once there is one to answer. Arming it over an empty topology
            // silences the link, and the downstream recovery below with it, for as long as the
            // escape allows -- which is exactly the period a monitor still waking up needs to be
            // asked for its EDID again.
            let mut topology_published =
                (0..data.connector_count()).any(|connector| data.connector_present(connector));
            if data.dock_wide_modeset() && topology_published {
                data.hold_cp_for_initial_modeset();
            }
            // This is the first point common to every generation at which KMS may touch the dock:
            // encrypted setup and initial discovery are complete, Ella/Ridge have finished their
            // pre-mode-set readiness interval, and Navarro's setup-to-first-mode-set hold is armed.
            // Publish before hotplug so any atomic state userspace produces from that event sees
            // it.
            data.publish_kms_activation_ready(drm_dev);
            drm_dev.hotplug_event();
            vino_dev_debug!(cdev, "encrypted control session ready\n");

            // The dock requires a continuous control dialogue for the lifetime of the session.
            let data: &drm_sink::VinoDrmData = drm_dev;
            vino_dev_debug!(cdev, "starting control keepalive\n");
            let mut sent = 0u32;
            // Heartbeats have an independent fixed cadence alongside the status queries.
            const HEARTBEAT_PERIOD: Delta = Delta::from_secs(3);
            let mut next_heartbeat = Instant::<Monotonic>::now() + HEARTBEAT_PERIOD;
            // Probe downstream presence slowly and debounce transitions.
            // How often status is queried is the dock's business, not this loop's: where video
            // shares this endpoint each query is bytes queued against a frame and a reply the dock
            // has to produce mid-scanout. See `DockProfile::status_period_ms`.
            let status_period = Delta::from_millis(data.status_period_ms());
            let mut next_status = Instant::<Monotonic>::now();
            const PRESENCE_PERIOD: Delta = Delta::from_millis(1000);
            let mut next_presence = Instant::<Monotonic>::now() + PRESENCE_PERIOD;
            let mut connector_known = [false; VinoDriver::CP_SETUP_CONNECTORS];
            // The presence probe's last verdict per connector, or `None` until it has answered
            // once. Distinguishes "no monitor here" from "not asked yet", which the blind
            // re-engage retry below needs and `connector_known` cannot express.
            let mut connector_probed: [Option<bool>; VinoDriver::CP_SETUP_CONNECTORS] =
                [None; VinoDriver::CP_SETUP_CONNECTORS];
            // Whether this connector has ever had a monitor in this session. Standing the EDID
            // recovery down means never asking that socket again, so it is only ever right for a
            // sink that was there and went away. Applied to a socket that has not answered yet it
            // is a guess about hardware the dock has not finished looking at, and a monitor still
            // waking up loses its whole session to it.
            let mut connector_ever_known = [false; VinoDriver::CP_SETUP_CONNECTORS];
            // Blind sink re-engagements left for a socket that has never had a monitor; see the
            // negative-probe branch below. Bounded because an engage is seven paced messages and
            // an empty socket must not pay for them for the life of the session. Ten attempts
            // at the four-second retry cadence is forty seconds of trying, which is what a D6000
            // needs: fewer recovers its sink only sometimes.
            const BLIND_ENGAGE_ATTEMPTS: u8 = 10;
            let mut blind_engage_left = [BLIND_ENGAGE_ATTEMPTS; VinoDriver::CP_SETUP_CONNECTORS];
            let mut connector_debounce = [0u8; VinoDriver::CP_SETUP_CONNECTORS];
            // Floor on the gap between presence probes. A downstream event brings the probe
            // forward; without a floor it would run once per loop iteration for as long as the
            // dock keeps talking.
            const PRESENCE_MIN_GAP: Delta = Delta::from_millis(50);
            /// How long a connector must read absent before its monitor is called removed.
            ///
            /// A removal has to be debounced in TIME, not in probes: every `id=0x44` reply sets the
            /// downstream-event flag, and a presence probe's own reply is an `id=0x44`, so the
            /// watcher kept pulling itself forward to `PRESENCE_MIN_GAP` and "two consecutive
            /// contrary reads" fired 132 ms after the first negative.
            ///
            /// Measured on a lit, idle DL-7400: the absent runs are 0.11 s to 2.29 s, twenty-nine
            /// of them over three minutes, reaching 2.46 s around a mode change.
            ///
            /// The debounce is only half of it. Those blips are the dock really dropping the sink,
            /// and letting the connector disappear is what repairs them: the compositor re-enables
            /// the output and the resulting mode set relights the panel. Debouncing alone leaves
            /// the connector dark for good, so this works only together with
            /// `repair_flapped_connector`.
            const PRESENCE_REMOVE_MS: i64 = 5000;
            let mut connector_absent_since: [Option<Instant<Monotonic>>;
                VinoDriver::CP_SETUP_CONNECTORS] = [None; VinoDriver::CP_SETUP_CONNECTORS];
            // Whether a connector's current run of negative probes has lasted long enough to be
            // acted on, starting the run if this is its first answer.
            //
            // Both the removal path and the EDID-recovery stand-down need this and for the same
            // reason, so they share one notion of it.
            let sustained_absent = |run: &mut Option<Instant<Monotonic>>| -> bool {
                let since = *run.get_or_insert_with(Instant::<Monotonic>::now);
                (Instant::<Monotonic>::now() - since).as_millis() >= PRESENCE_REMOVE_MS
            };
            // A recovered sink need not emit a uniquely identifiable event, so a connector whose
            // discovery was deferred is retried at a bounded cadence until the probe answers.
            const REENGAGE_RETRY: Delta = Delta::from_millis(4000);
            let mut next_reengage = [Instant::<Monotonic>::now(); VinoDriver::CP_SETUP_CONNECTORS];
            let mut flap = [FlapTracker::new(); VinoDriver::CP_SETUP_CONNECTORS];
            /// Settling period after re-engagement during which a negative probe is ignored.
            const PRESENCE_GRACE: Delta = Delta::from_millis(10_000);
            let mut presence_grace = [Instant::<Monotonic>::now(); VinoDriver::CP_SETUP_CONNECTORS];
            /// Quiet window a runtime arrival waits out before userspace is told.
            ///
            /// A mode set is dock-wide, so two connectors announced separately make the compositor
            /// reconfigure the dock twice and it re-enumerates. Each arrival restarts the window
            /// and one event covers the burst. A removal is announced immediately.
            const HOTPLUG_COALESCE: Delta = Delta::from_millis(1500);
            let mut hotplug_due: Option<Instant<Monotonic>> = None;
            // When the current run of silent probes started; only read while `connector_silent >
            // 0`.
            for h in 0..data.connector_count() {
                if !data.runtime_connector(h) {
                    continue;
                }
                connector_known[h] = data.connector_present(h);
                connector_ever_known[h] = connector_known[h];
            }
            // A normal hotplug commit claims this hold almost immediately. Keep a bounded escape
            // for a userspace session which elects not to light either connector at all.
            //
            // Timed, not counted: an iteration of the hold is a push drain of up to eight
            // one-millisecond reads, so counting iterations as milliseconds overstates the escape
            // by three to nine times and leaves the link silent for a good fraction of a minute.
            const INITIAL_MODESET_QUIET: Delta = Delta::from_millis(5000);
            let mut initial_quiet_until: Option<Instant<Monotonic>> = None;
            // The cold activation owns EP02 for several seconds. Deadlines which expire while it
            // owns the link must be re-based when it releases it; otherwise the first post-close
            // loop sends an overdue heartbeat and presence probes ahead of the status dialogue.
            // DLM instead continues with status counters 184, 185, ... immediately after its
            // closing markers.
            let mut timeline_was_exclusive = false;
            while !data.is_shutting_down() {
                // The dock stopped answering and the session was abandoned. Take the outputs down
                // rather than poll a link that cannot carry anything: userspace can move its
                // windows off a connector that has disappeared, but not off one that is merely
                // frozen. Recovery is a replug, which rebinds and starts a fresh session.
                if !data.cp_link_alive() {
                    data.drop_connectors_with_session(drm_dev);
                    break;
                }
                if data.initial_modeset_quiet() {
                    // Quiet means no unsolicited EP02 writes; DLM still has its one EP84 reader
                    // continuously posted and reaped. Keep draining pushes while userspace is
                    // preparing the first mode set so that transaction does not begin behind a
                    // multi-second status backlog.
                    data.drain_cp_pushes(dev, 8);
                    let deadline = *initial_quiet_until
                        .get_or_insert_with(|| Instant::<Monotonic>::now() + INITIAL_MODESET_QUIET);
                    if (Instant::<Monotonic>::now() - deadline).as_millis() >= 0 {
                        initial_quiet_until = None;
                        data.release_initial_modeset_quiet();
                        vino_dev_debug!(
                            cdev,
                            "no initial mode set after {} ms; releasing control keepalive\n",
                            INITIAL_MODESET_QUIET.as_millis()
                        );
                    } else {
                        fsleep(Delta::from_millis(1));
                        continue;
                    }
                }
                // Mode-set markers and video activation form one exclusive transaction.
                if data.cp_timeline_exclusive() {
                    timeline_was_exclusive = true;
                    // The KMS worker owns EP02, but it releases `cp_link` between scheduled
                    // writes. Reap asynchronous EP84 traffic in those gaps just as DLM's reader
                    // thread does; request replies remain protected because `send_cp_reply`
                    // holds the mutex until it sees the matching counter.
                    data.drain_cp_pushes(dev, 8);
                    fsleep(Delta::from_millis(1));
                    continue;
                }
                if timeline_was_exclusive {
                    let resumed = Instant::<Monotonic>::now();
                    next_heartbeat = resumed + HEARTBEAT_PERIOD;
                    next_presence = resumed + PRESENCE_PERIOD;
                    timeline_was_exclusive = false;
                }
                if (Instant::<Monotonic>::now() - next_status).as_millis() >= 0 {
                    if data
                        .send_cp(dev, 0x14, 0, |ctr| cp::device_query_req(ctr, 0x000c))
                        .is_ok()
                    {
                        sent += 1;
                    }
                    next_status = Instant::<Monotonic>::now() + status_period;
                }
                // Compare through the signed `Delta` returned by subtracting
                // two instants.
                let now = Instant::<Monotonic>::now();
                if (now - next_heartbeat).as_millis() >= 0 {
                    let _ = data.send_cp(dev, 0x16, 0, cp::heartbeat);
                    // Advance from the previous deadline so a slow send does not cause drift.
                    next_heartbeat = next_heartbeat + HEARTBEAT_PERIOD;
                    if (now - next_heartbeat).as_millis() > 0 {
                        next_heartbeat = now + HEARTBEAT_PERIOD; // fell far behind; resynchronise
                    }
                }
                // Consume asynchronous pushes instead of leaving them for the next paired read.
                const MAX_UNPAIRED_DRAIN: usize = 4;
                data.drain_cp_pushes(dev, MAX_UNPAIRED_DRAIN);
                // Recover a connector whose setup-time discovery was deferred or timed out. This is
                // a recovery, not a poll: once the presence probe has answered for a connector that
                // answer is authoritative and this stands down, or an empty socket costs seven
                // unanswered CP messages every `REENGAGE_RETRY` for the life of the session.
                {
                    let now_r = Instant::<Monotonic>::now();
                    for h in 0..data.connector_count() {
                        let socket = h + 1;
                        if !data.runtime_connector(h) {
                            continue;
                        }
                        if connector_probed[h] == Some(false) {
                            continue;
                        }
                        if connector_known[h] || (now_r - next_reengage[h]).as_millis() < 0 {
                            continue;
                        }
                        // Where the dock says nothing about what is plugged in, this recovery has
                        // no signal to act on and its cost is visible: `reengage_connector` asserts
                        // the closed bracket first, so re-running it every `REENGAGE_RETRY` resets
                        // a sink that is already lit and driven, and the panel flashes.
                        if !data.reports_presence() {
                            continue;
                        }
                        // A blanked connector's sink is idle because vino asked for it. Re-engaging
                        // it here would also clear `self_blanked`, since `reengage_connector` does
                        // so on entry, and the connector would then be torn down mid-blank.
                        if data.is_self_blanked(h) {
                            continue;
                        }
                        next_reengage[h] = Instant::<Monotonic>::now() + REENGAGE_RETRY;
                        // Same trade as the initial recovery: one cheap probe instead of seven
                        // paced messages. It also keeps an empty socket's retry from interleaving
                        // ~575 ms of engage traffic into a mode-set transaction on another
                        // connector, which is measurable as delayed activation, not merely as
                        // noise.
                        if data.probe_connector_present(dev, h as u8) == Some(false) {
                            // Do not stand down on the first negative. A recovered EDID is this
                            // dock's presence signal; the probe is a weaker one that reports a lit
                            // sink absent for up to 2.5 s at a time. Latching here costs a monitor
                            // slow to answer at bring-up its whole session: it is never asked for
                            // an EDID again, and only re-enumerating the dock brings it back.
                            //
                            // So hold a negative to the same evidence a removal needs, and only
                            // for a socket that has had a monitor in it. A socket that has never
                            // answered goes on being probed: the re-engage is skipped either way
                            // while the answer is negative, so that costs one probe message per
                            // `REENGAGE_RETRY` and buys the case this whole path exists for -- a
                            // panel that is still coming out of standby when the dock is first
                            // asked about it.
                            if connector_ever_known[h]
                                && sustained_absent(&mut connector_absent_since[h])
                            {
                                connector_probed[h] = Some(false);
                            }
                            // A socket that has never had a monitor is where a negative answer is
                            // worth least. This dock reports a connector absent precisely while its
                            // EDID handler is not engaged for that connector, and engaging it is
                            // what the call below does -- so waiting for a positive first is
                            // waiting for the thing the re-engage produces. Spend a bounded number
                            // of blind attempts there, and only while nothing on this dock is lit,
                            // so a dock that is already driving a panel never has engage traffic
                            // interleaved into its mode sets.
                            let nothing_lit = !connector_known.iter().any(|&k| k);
                            // Where one EDID handler serves every connector, engaging it for this
                            // one takes it away from the connector that has it, and the fetch that
                            // follows returns that connector's monitor -- which is then published
                            // here as this socket's, so a single monitor appears to move between
                            // sockets and each move tears its connector down. A negative answer is
                            // the whole answer on such a dock: the engage the discovery path
                            // already ran is what makes it truthful.
                            if data.shared_edid_handler() {
                                continue;
                            }
                            if connector_ever_known[h] || !nothing_lit || blind_engage_left[h] == 0
                            {
                                continue;
                            }
                            blind_engage_left[h] -= 1;
                        }
                        connector_absent_since[h] = None;
                        vino_dev_debug!(
                            cdev,
                            "socket {socket} absent -- retrying the sink re-engage\n"
                        );
                        // A valid EDID proves presence even while the generic status reply still
                        // reflects an unengaged EDID handler.
                        match data.reengage_connector(dev, h as u8) {
                            Ok(true) => {
                                data.set_connected(h);
                                connector_known[h] = true;
                                connector_ever_known[h] = true;
                                connector_debounce[h] = 0;
                                presence_grace[h] = Instant::<Monotonic>::now() + PRESENCE_GRACE;
                                vino_dev_debug!(
                                    cdev,
                                    "socket {socket} monitor connected after sink re-engagement\n"
                                );
                                hotplug_due = Some(Instant::<Monotonic>::now() + HOTPLUG_COALESCE);
                            }
                            Ok(false) => {}
                            Err(e) => {
                                vino_dev_debug!(
                                    cdev,
                                    "socket {socket} sink re-engagement failed ({e:?})\n"
                                )
                            }
                        }
                        next_presence = Instant::<Monotonic>::now();
                    }
                }
                // A re-engage asked for through debugfs. It is the recovery for a connector the dock
                // has stopped reporting, so it does not wait for the presence watcher's evidence.
                let requested = data.take_reengage_requests();
                for h in 0..data.connector_count() {
                    if requested & (1u32 << h) == 0 {
                        continue;
                    }
                    let socket = h + 1;
                    dev_info!(cdev, "socket {socket} sink re-engage requested\n");
                    match data.reengage_connector(dev, h as u8) {
                        Ok(true) => {
                            data.set_connected(h);
                            connector_known[h] = true;
                            connector_ever_known[h] = true;
                            connector_debounce[h] = 0;
                            connector_absent_since[h] = None;
                            flap[h] = FlapTracker::new();
                            presence_grace[h] = Instant::<Monotonic>::now() + PRESENCE_GRACE;
                            hotplug_due = Some(Instant::<Monotonic>::now() + HOTPLUG_COALESCE);
                            dev_info!(cdev, "socket {socket} monitor connected after re-engage\n");
                        }
                        Ok(false) => {
                            dev_info!(cdev, "socket {socket} re-engage found no monitor\n")
                        }
                        Err(e) => {
                            dev_info!(cdev, "socket {socket} re-engage failed ({e:?})\n")
                        }
                    }
                    next_presence = Instant::<Monotonic>::now() + PRESENCE_PERIOD;
                }
                // A topology push brings presence probing forward.  Do not also cancel the
                // absent-connector re-engage backoff here: Navarro emits an `id=0x44` reply for
                // every ordinary presence probe, and `drain_cp_pushes` deliberately reports that as
                // a downstream event.  Resetting `next_reengage` on each such reply turned two
                // empty sockets into a continuous engage/EDID loop instead of the documented
                // four-second retry cadence.  The probe below observes an actual arrival and then
                // re-engages that specific connector immediately.
                if data.take_downstream_event() {
                    // Bring the probe forward, but never below `PRESENCE_MIN_GAP`.
                    let soonest = Instant::<Monotonic>::now() + PRESENCE_MIN_GAP;
                    if (next_presence - soonest).as_millis() > 0 {
                        next_presence = soonest;
                    }
                }
                let now_p = Instant::<Monotonic>::now();
                if (now_p - next_presence).as_millis() >= 0 {
                    next_presence = now_p + PRESENCE_PERIOD;
                    for h in 0..data.connector_count() {
                        let socket = h + 1;
                        if !data.runtime_connector(h) {
                            continue;
                        }
                        // A missing reply carries no status bit, so it is not evidence that this
                        // monitor disappeared; wait for a decodable negative instead of tearing
                        // down a live connector.
                        let Some(present) = data.probe_connector_present(dev, h as u8) else {
                            continue;
                        };
                        // Nothing this probe says about a connector vino blanked is news, in either
                        // direction: the absence is vino's own doing, and this dock also flaps a
                        // blanked sink back to *present*, which would re-engage it and clear
                        // `self_blanked` -- leaving the next sustained negative free to tear the
                        // connector down mid-blank. The flag is cleared by the wake, in
                        // `atomic_enable`.
                        if data.is_self_blanked(h) {
                            connector_debounce[h] = 0;
                            connector_absent_since[h] = None;
                            continue;
                        }
                        // The probe has spoken for this connector, so the blind re-engage retry
                        // above stands down for it -- but only a *positive* answer is authoritative
                        // straight away. A negative one has to outlast `PRESENCE_REMOVE_MS`, and
                        // has to be about a socket that has had a monitor in it, for the same
                        // reasons it does above.
                        if present {
                            connector_probed[h] = Some(true);
                            // The absent run is cleared below, not here: the "flap healed on its
                            // own" line reads it with `take()` and would never fire again.
                        } else if connector_ever_known[h]
                            && sustained_absent(&mut connector_absent_since[h])
                        {
                            connector_probed[h] = Some(false);
                        }
                        if present == connector_known[h] {
                            connector_debounce[h] = 0;
                            // The sink came back before the removal deadline, so the connector was
                            // never dropped and nothing downstream will re-drive this connector.
                            // The dock has forgotten it, so vino has to put it back itself. Do not
                            // re-drive the connector here. Most of these blips heal on their own --
                            // the dock brings the sink back within a second or two -- and a repair
                            // costs a full dock-wide re-activation, four seconds of cold
                            // choreography for both panels. Firing one per flap puts the dock into
                            // a permanent re-activation loop, one every five to fifteen seconds,
                            // and neither panel stays lit. Absorbing the blip is the whole point; a
                            // drop that does not heal still falls through to the timed removal
                            // below.
                            if present && connector_absent_since[h].take().is_some() {
                                let now = Instant::<Monotonic>::now();
                                if flap[h].healed(now) {
                                    // Take the connector away so the compositor puts it back: the
                                    // mode set that answers is what re-drives the sink, and it is
                                    // the same repair a sustained absence gets below.
                                    connector_known[h] = false;
                                    connector_debounce[h] = 0;
                                    next_reengage[h] = now + REENGAGE_RETRY;
                                    data.set_disconnected(h);
                                    dev_info!(
                                        cdev,
                                        "socket {socket} sink will not settle; dropping the connector so it is re-driven\n"
                                    );
                                    hotplug_due = None;
                                    drm_dev.hotplug_event();
                                    next_presence = Instant::<Monotonic>::now() + PRESENCE_PERIOD;
                                    continue;
                                }
                                vino_dev_debug!(
                                    cdev,
                                    "socket {socket} sink flap healed on its own\n"
                                );
                            }
                            continue;
                        }
                        // Inside the settling window after a recovery, a negative answer is not
                        // evidence -- see `PRESENCE_GRACE`.
                        if !present
                            && (Instant::<Monotonic>::now() - presence_grace[h]).as_millis() < 0
                        {
                            connector_debounce[h] = 0;
                            connector_absent_since[h] = None;
                            continue;
                        }
                        if present {
                            // Two consecutive contrary reads before announcing an arrival.
                            connector_absent_since[h] = None;
                            connector_debounce[h] = connector_debounce[h].saturating_add(1);
                            if connector_debounce[h] < 2 {
                                continue;
                            }
                        } else {
                            // A removal must be sustained: the dock reports a lit sink absent for
                            // seconds at a time. Counting probes instead of time does not work --
                            // every `id=0x44` reply sets the downstream-event flag, and a probe's
                            // own reply is one, so the watcher pulls itself forward and "two
                            // contrary reads" fires 132 ms after the first negative.
                            if !sustained_absent(&mut connector_absent_since[h]) {
                                continue;
                            }
                            connector_absent_since[h] = None;
                        }
                        connector_debounce[h] = 0;
                        if present {
                            // An attempt that came back without an EDID has already answered, and
                            // this path never read the deadline it set: the attempt clears the
                            // debounce, two more probes rebuild it, and a socket the dock calls
                            // present with nothing plugged into it re-engages every two seconds
                            // for the life of the session. Seven paced control messages, on a dock
                            // whose vendor sends one status query in the same interval and shares
                            // the endpoint with its pixels.
                            if (Instant::<Monotonic>::now() - next_reengage[h]).as_millis() < 0 {
                                continue;
                            }
                            // Re-engage the downstream sink before accepting another mode set.
                            match data.reengage_connector(dev, h as u8) {
                                Ok(true) => {}
                                Ok(false) => {
                                    next_reengage[h] = Instant::<Monotonic>::now() + REENGAGE_RETRY;
                                    continue;
                                }
                                Err(e) => {
                                    vino_dev_debug!(
                                        cdev,
                                        "socket {socket} sink re-engagement failed ({e:?})\n"
                                    );
                                    next_reengage[h] = Instant::<Monotonic>::now() + REENGAGE_RETRY;
                                    continue;
                                }
                            }
                            data.set_connected(h);
                            connector_known[h] = true;
                            connector_ever_known[h] = true;
                            flap[h] = FlapTracker::new();
                            next_reengage[h] = Instant::<Monotonic>::now() + REENGAGE_RETRY;
                            presence_grace[h] = Instant::<Monotonic>::now() + PRESENCE_GRACE;
                            dev_info!(cdev, "socket {socket} monitor connected\n");
                            // Same downstream readiness wait as a fresh bring-up before notifying
                            // userspace, so KWin's mode-set lands on a settled downstream link.
                            let rs = Instant::<Monotonic>::now();
                            while (Instant::<Monotonic>::now() - rs).as_millis() < 1300
                                && !data.is_shutting_down()
                            {
                                let _ = data
                                    .send_cp(dev, 0x14, 0, |ctr| cp::device_query_req(ctr, 0x000c));
                                fsleep(Delta::from_millis(15));
                            }
                            hotplug_due = Some(Instant::<Monotonic>::now() + HOTPLUG_COALESCE);
                        } else {
                            connector_known[h] = false;
                            next_reengage[h] = Instant::<Monotonic>::now() + REENGAGE_RETRY;
                            data.set_disconnected(h);
                            dev_info!(cdev, "socket {socket} monitor disconnected\n");
                            // This event also covers any arrival still waiting out its window.
                            hotplug_due = None;
                            drm_dev.hotplug_event();
                        }
                        // Re-baseline the heartbeat/presence deadlines skipped during the wait.
                        next_presence = Instant::<Monotonic>::now() + PRESENCE_PERIOD;
                    }
                }
                // Announce a settled burst of arrivals as one topology change.
                if let Some(due) = hotplug_due {
                    if (Instant::<Monotonic>::now() - due).as_millis() >= 0 {
                        hotplug_due = None;
                        // A monitor whose sink was not ready at bring-up is published here
                        // instead, and the mode set answering it is still this session's first.
                        // It needs the same quiet link a bring-up gives its own: the activation
                        // is dock-wide, and the re-engage retries aimed at the sockets that are
                        // genuinely empty are ~575 ms of paced traffic each, landing in the
                        // middle of it otherwise.
                        if data.dock_wide_modeset() && !topology_published {
                            initial_quiet_until = None;
                            data.hold_cp_for_initial_modeset();
                        }
                        topology_published = true;
                        drm_dev.hotplug_event();
                    }
                }
                // A dock that tears the link down over a silent video endpoint needs feeding even
                // when the compositor has nothing to redraw.
                data.send_video_keepalive(dev);
                // A dock whose video shares this endpoint has its scanout workers stood down for
                // the duration of every control message, and a worker that bails does not re-arm
                // itself. Wake them here, where a device handle is in hand, so a connector with
                // nothing else to trigger it still resumes.
                if data.video_on_ctrl_pipe() {
                    data.enqueue_scanout_all(drm_dev);
                }
                fsleep(Delta::from_millis(13));
            }
            vino_dev_debug!(cdev, "CP keepalive finished ({sent} polls)\n");
        }
    }
}

/// What hardcore_benz decided the attached hardware is.
pub struct Dock {
    pub profile: &'static DockProfile,
    pub endpoints: Endpoints,
    pub connectors: u8,
    /// The identity descriptor, when the dock answered it (`RidgeDoc 3.x.y` ...).
    pub identity: Option<String>,
}

/// Identify the dock on `io` the way upstream's probe does: by the family named in its identity
/// descriptor, falling back to the product-ID quirk table only when that cannot be read.
pub fn identify(io: &Arc<usb::IoWindow>) -> Result<Dock> {
    let identity = io.enter().and_then(|link| firmware::read_identity(&link)).ok();
    let family = identity.as_ref().and_then(firmware::Identity::family);
    let profile = match family {
        Some(family) => profile::for_family(family).ok_or(ENODEV)?,
        None => {
            let pid = io.interface().summary().product_id;
            let p = profile::for_product(pid).ok_or(ENODEV)?;
            pr_warn!("hardcore_benz: identity descriptor unreadable; using the quirk entry for {pid:04x}\n");
            p
        }
    };
    let (endpoints, connectors) = Endpoints::resolve(&io.altsetting()?, profile)?;
    Ok(Dock {
        profile,
        endpoints,
        connectors,
        identity: identity.map(|i| alloc_fmt(format_args!("{i}"))),
    })
}

fn alloc_fmt(args: core::fmt::Arguments<'_>) -> String {
    std::fmt::format(args)
}

/// Make the device state for `dock` and publish its profile, as upstream's probe does before it
/// queues the bring-up.
pub fn new_device(io: Arc<usb::IoWindow>, dock: &Dock) -> drm_sink::VinoDrmData {
    let profile = dock.profile;
    let d = drm_sink::VinoDrmData::new(
        io,
        dock.endpoints,
        profile.capabilities.hdr_capable,
        profile.capabilities.hw_cursor,
        dock.connectors,
    );
    d.set_codec_geometry(
        profile.protocol.strip_blocks_x,
        profile.protocol.interlaced_bands,
        profile.protocol.band_parity_bit,
        profile.protocol.connector_selector_shift,
        profile.protocol.stream_id_mask,
        profile.protocol.dock_buffers,
        profile.protocol.code_tables,
        profile.protocol.steady_record_sub_bit,
    );
    d.set_frame_delivery(profile.protocol.frame_delivery);
    d.set_probe_bracket(profile.protocol.probe_bracket);
    d.set_stream_pacing(profile.protocol.stream_pacing);
    d.set_mode_limits(
        profile.capabilities.pixel_budget,
        profile.capabilities.max_refresh_hz,
        profile.capabilities.max_connector_clock_khz,
    );
    d.set_mode_behaviour(profile);
    d.set_video_on_ctrl_pipe(profile.topology.video_on_ctrl_pipe);
    d.set_frame_period_ms(profile.protocol.frame_period_ms);
    d.set_carrier_frames(profile.protocol.carrier_frames);
    d.set_status_period_ms(profile.protocol.status_period_ms);
    d.set_arm_burst(profile.protocol.arm_burst);
    d.set_allocation(&profile.protocol.allocation);
    d.set_reports_presence(profile.protocol.reports_presence);
    d.set_shared_edid_handler(profile.quirks.shared_edid_handler);
    d.set_split_full_packet_frame(profile.quirks.split_full_packet_frame);
    d.set_video_stream_desc(
        profile.protocol.layout_word,
        profile.protocol.stream_marker_kind,
        profile.protocol.code_tables,
    );
    d.set_sink_down_state(profile.protocol.sink_down_state);
    d.set_post_mode_sink_states(profile.protocol.post_mode_sink_states);
    d.set_pre_mode_sink_state(profile.protocol.pre_mode_sink_state);
    d
}
