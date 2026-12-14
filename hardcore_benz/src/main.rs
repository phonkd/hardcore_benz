// SPDX-License-Identifier: GPL-2.0

//! hardcore_benz: a userspace video driver for USB docks, built on Vino's protocol code.
//!
//! It claims the dock's display function over usbfs, runs Vino's session bring-up and keepalive
//! on one thread, Vino's command, watchdog and per-connector scanout workers on others, and offers
//! each downstream monitor to the compositor as an evdi output.

mod drmmode;
mod evdi;
mod head;

use kernel::usb::IoWindow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vino::drm_sink::{self, VinoDrmData};

const USAGE: &str = "usage: hardcore_benz [--debug] [--probe]

  --probe   bring the control session up, print what the dock reports, exit
  --debug   verbose protocol and scanout diagnostics";

fn monitor_name(edid: &[u8]) -> String {
    if edid.len() < 128 {
        return "?".into();
    }
    let m = u16::from_be_bytes([edid[8], edid[9]]);
    let maker: String = [(m >> 10) & 31, (m >> 5) & 31, m & 31]
        .iter()
        .map(|&c| (b'A' - 1 + c as u8) as char)
        .collect();
    let name = (0..4)
        .map(|i| &edid[54 + 18 * i..72 + 18 * i])
        .find(|d| d[0] == 0 && d[1] == 0 && d[3] == 0xfc)
        .map(|d| String::from_utf8_lossy(&d[5..18]).trim_end().to_string())
        .unwrap_or_default();
    format!("{maker} {name}")
}

fn spawn_workers(data: &Arc<VinoDrmData>) -> Vec<std::thread::JoinHandle<()>> {
    let mut threads = Vec::new();
    let d = data.clone();
    threads.push(
        std::thread::Builder::new()
            .name("hb-kms".into())
            .spawn(move || d.cmd_work.serve(|| drm_sink::run_cmd_work(&d)))
            .expect("thread"),
    );
    let d = data.clone();
    threads.push(
        std::thread::Builder::new()
            .name("hb-watchdog".into())
            .spawn(move || d.cp_watchdog.serve(|| drm_sink::run_cp_watchdog(&d)))
            .expect("thread"),
    );
    for c in 0..drm_sink::MAX_CONNECTORS {
        let d = data.clone();
        threads.push(
            std::thread::Builder::new()
                .name(format!("hb-scanout{c}"))
                .spawn(move || d.scanout_work[c].serve(|| drm_sink::run_scanout_worker(&d, c)))
                .expect("thread"),
        );
    }
    threads
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut debug = false;
    let mut probe = false;
    for a in &args {
        match a.as_str() {
            "--debug" | "-d" => debug = true,
            "--probe" => probe = true,
            _ => {
                eprintln!("{USAGE}");
                std::process::exit(2);
            }
        }
    }
    if debug {
        vino::module_parameters::debug.set(1);
        kernel::print::LEVEL.store(7, Ordering::Relaxed);
    }

    let io = match IoWindow::open(vino::VID_DISPLAYLINK, None, 0) {
        Ok(io) => io,
        Err(e) => {
            kernel::pr_err!(
                "hardcore_benz: cannot claim the dock's display function ({e:?}); is another driver holding it, \
                 and may this user open the dock?\n"
            );
            std::process::exit(1);
        }
    };
    let summary = io.interface().summary().clone();
    kernel::pr_info!(
        "hardcore_benz: {:04x}:{:04x} {} at {} ({})\n",
        summary.vendor_id,
        summary.product_id,
        summary.product.as_deref().unwrap_or("?"),
        summary.port_path,
        summary.speed
    );
    let dock = match vino::bringup::identify(&io) {
        Ok(d) => d,
        Err(e) => {
            kernel::pr_err!("hardcore_benz: not a dock family this driver drives ({e:?})\n");
            std::process::exit(1);
        }
    };
    kernel::pr_info!(
        "hardcore_benz: {} -- {}, {} connector(s)\n",
        dock.identity.as_deref().unwrap_or("no identity descriptor"),
        dock.profile.name,
        dock.connectors
    );

    let data = Arc::new(vino::bringup::new_device(io.clone(), &dock));
    let workers = spawn_workers(&data);
    let profile = dock.profile;

    let d = data.clone();
    let session = std::thread::Builder::new()
        .name("hb-session".into())
        .spawn(move || vino::bringup::run_session(&d, profile))
        .expect("thread");

    let stop = Arc::new(AtomicBool::new(false));
    for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(sig, stop.clone()).expect("signal handler");
    }

    let mut heads = Vec::new();
    if probe {
        let started = Instant::now();
        while !data.kms_activation_ready() && !stop.load(Ordering::Acquire) {
            if started.elapsed() > Duration::from_secs(40) || session.is_finished() {
                kernel::pr_err!("hardcore_benz: control session did not come up\n");
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if std::env::var_os("HB_SCAN").is_some() {
            data.debug_scan_sockets();
        }
        for c in 0..data.connector_count() {
            match data.edid(c) {
                Some(e) => println!("socket {}: {} ({} byte EDID)", c + 1, monitor_name(&e), e.len()),
                None => println!("socket {}: no monitor", c + 1),
            }
        }
    } else {
        for c in 0..data.connector_count() {
            let Some(h) = head::Head::open(data.clone(), c as u8, &summary.port_path) else {
                continue;
            };
            let stop = stop.clone();
            heads.push(
                std::thread::Builder::new()
                    .name(format!("hb-evdi{c}"))
                    .spawn(move || h.run(stop))
                    .expect("thread"),
            );
        }
        while !stop.load(Ordering::Acquire) && !session.is_finished() {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    kernel::pr_info!("hardcore_benz: shutting down\n");
    stop.store(true, Ordering::Release);
    for h in heads {
        let _ = h.join();
    }
    // Leave the panels dark rather than frozen on the last frame, as upstream's quiesce does.
    data.park_sinks();
    data.begin_shutdown();
    let _ = session.join();
    data.shutdown();
    io.close();
    drop(workers);
}
