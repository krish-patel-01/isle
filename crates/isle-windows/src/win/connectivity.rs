// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! The network dropping (`alert-network`): isled's network watch (crates/isle-daemon/src/system/network.rs) and
//! alerts.js's `system`, which tells only of losing the connection ("Offline"), connecting being expected.
//!
//! Windows says when the network changes (NetworkInformation's NetworkStatusChanged); a thread of its own waits for
//! that, lets the changes settle as isled does, and reads whether Windows has a connection (to the internet or the
//! local network, as NetworkManager's "site"). Sleep drops the connection until the computer is awake again: as
//! isled does, the first reading after sleeping or waking is never told.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::channel;
use std::time::Duration;

use windows::Networking::Connectivity::{
    NetworkConnectivityLevel, NetworkInformation, NetworkStatusChangedEventHandler,
};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::System::Power::{
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, PowerRegisterSuspendResumeNotification,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime;
use windows::Win32::UI::WindowsAndMessaging::{
    DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
    PostMessageW, WM_APP,
};

use super::App;
use super::alert::{Alert, Lead};
use super::osd::Trail;
use crate::osd::STATUS_MS;

/// What the watcher sends the island's window when the network dropped.
pub const MESSAGE: u32 = WM_APP + 37;
/// Changes come several at a time; one look once they have stopped this long (SETTLE in isled's system watch).
const SETTLE: Duration = Duration::from_millis(800);
/// Asleep longer than this between two looks (the time Windows counts with and without sleep drifting apart):
/// it slept.
const SLEPT_MS: u64 = 2000;

/// Sleeps and wakes counted, from Windows' power notification.
static SLEEPS: AtomicU32 = AtomicU32::new(0);

pub struct Service {
    window: usize,
    /// What changed since the last look: lost, or back (on this network, by its name).
    change: std::sync::Arc<Mutex<Option<Change>>>,
    started: bool,
}

impl Service {
    pub fn start(hwnd: HWND) -> Self {
        Self {
            window: hwnd.0 as usize,
            change: Default::default(),
            started: false,
        }
    }

    /// Starts listening to the network, once.
    pub fn watch(&mut self) {
        if std::mem::replace(&mut self.started, true) {
            return;
        }
        let (window, change) = (self.window, self.change.clone());
        let _ = std::thread::Builder::new()
            .name("isle-network".into())
            .stack_size(256 * 1024)
            .spawn(move || run(window, &change));
    }

    /// What changed since the last look.
    fn take(&self) -> Option<Change> {
        self.change.lock().ok()?.take()
    }
}

/// The network lost, or back on the network named.
#[derive(Debug, Clone, PartialEq)]
enum Change {
    Offline,
    Online(String),
}

fn run(window: usize, change: &Mutex<Option<Change>>) {
    unsafe {
        if RoInitialize(RO_INIT_MULTITHREADED).is_err() {
            return;
        }
    }
    let (changed, changes) = channel();
    let handler = NetworkStatusChangedEventHandler::new(move |_| {
        let _ = changed.send(());
        Ok(())
    });
    if NetworkInformation::NetworkStatusChanged(&handler).is_err() {
        return;
    }
    count_sleeps();
    let mut before = Some(connected());
    let mut sleeps = (SLEEPS.load(Ordering::Relaxed), asleep_ms());
    while changes.recv().is_ok() {
        while changes.recv_timeout(SETTLE).is_ok() {}
        let now = connected();
        let after = (SLEEPS.load(Ordering::Relaxed), asleep_ms());
        if after.0 != sleeps.0 || after.1.saturating_sub(sleeps.1) > SLEPT_MS {
            before = None;
        }
        sleeps = after;
        let told = if crate::osd::went_offline(before, now) {
            Some(Change::Offline)
        } else if crate::osd::came_back(before, now) {
            Some(Change::Online(network_name()))
        } else {
            None
        };
        if let Some(told) = told {
            if let Ok(mut change) = change.lock() {
                *change = Some(told);
            }
            unsafe {
                let _ = PostMessageW(Some(HWND(window as *mut _)), MESSAGE, WPARAM(0), LPARAM(0));
            }
        }
        before = Some(now);
    }
}

/// The name of the network Windows is on (a Wi-Fi network's own), or none.
fn network_name() -> String {
    NetworkInformation::GetInternetConnectionProfile()
        .and_then(|profile| profile.ProfileName())
        .map(|name| name.to_string())
        .unwrap_or_default()
}

/// Whether Windows has a connection: to the internet, or at least the local network.
fn connected() -> bool {
    NetworkInformation::GetInternetConnectionProfile()
        .and_then(|profile| profile.GetNetworkConnectivityLevel())
        .is_ok_and(|level| level != NetworkConnectivityLevel::None)
}

/// How long the computer has slept since it started, in ms: the time counted with sleep less the time without.
fn asleep_ms() -> u64 {
    let mut awake = 0u64;
    unsafe {
        let _ = QueryUnbiasedInterruptTime(&mut awake);
        GetTickCount64().saturating_sub(awake / 10_000)
    }
}

/// Counts each sleep and wake in SLEEPS, from Windows' power notification (no window needed).
fn count_sleeps() {
    unsafe extern "system" fn told(
        _: *const core::ffi::c_void,
        kind: u32,
        _: *const core::ffi::c_void,
    ) -> u32 {
        if [PBT_APMSUSPEND, PBT_APMRESUMESUSPEND, PBT_APMRESUMEAUTOMATIC].contains(&kind) {
            SLEEPS.fetch_add(1, Ordering::Relaxed);
        }
        0
    }
    // Windows keeps the parameters for as long as Isle runs.
    let parameters = Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
        Callback: Some(told),
        Context: std::ptr::null_mut(),
    }));
    let mut registration = std::ptr::null_mut();
    unsafe {
        let _ = PowerRegisterSuspendResumeNotification(
            DEVICE_NOTIFY_CALLBACK,
            HANDLE((parameters as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS).cast()),
            &mut registration,
        );
    }
}

impl App {
    /// The network dropped: "Offline", as GNOME says it, unless its alert is off or a focus session holds alerts
    /// back (GNOME's Do Not Disturb in `_postSystemAlert`).
    pub(super) fn online_message(&mut self) {
        let Some(change) = self.online.take() else {
            return;
        };
        if !self.settings.alert_network || self.quiet() {
            return;
        }
        if let Change::Online(name) = change {
            // Back (our build's "Online"), on the network named.
            self.post(Alert {
                key: "network",
                lead: Lead::Icon("isle-wifi-symbolic"),
                title: "Online".to_owned(),
                subtitle: if name.is_empty() {
                    "The network connection is back".to_owned()
                } else {
                    format!("Connected to {name}")
                },
                tone: Some(crate::look::GREEN),
                millis: STATUS_MS,
                ..Default::default()
            });
            return;
        }
        self.post(Alert {
            key: "network",
            // GNOME's `network-wireless-offline` icon, in Isle's own style (OWN_ICONS in widgets.js).
            lead: Lead::Icon("isle-wifi-off-symbolic"),
            title: "Offline".to_owned(),
            subtitle: "The network connection was lost".to_owned(),
            tone: Some(crate::look::RED),
            action: None,
            millis: STATUS_MS,
            page: None,
            trail: Trail::None,
            ..Default::default()
        });
    }
}
