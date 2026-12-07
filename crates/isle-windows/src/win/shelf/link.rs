// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 the K-Isle authors

//! The paired phone on the island (the link itself is win/link): pairing by the Phone tab's code, what the phone
//! sends (files onto the Shelf, links to open, text copied), the laptop's copies sent to it, files sent by Explorer's
//! Send to, and the phone among the Devices page's devices with its battery.

use std::path::{Path, PathBuf};

use isle_core::shelf::ShelfItem;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, w};

use super::{ALERT_MS, Ask, MESSAGE, os};
use crate::devices::{Device, Event as DeviceEvent, LOW_BATTERY, device_told};
use crate::link::{Message, Paired, base64url, from_base64url, is_link, pairing_fragment};
use crate::shelf::{file_name, uri_from_path};
use crate::win::App;
use crate::win::alert::{Alert, Lead};
use crate::win::island::now_ms;
use crate::win::link::{Event, Link, Out, Phone, crypto};
use crate::win::pages::{Action, Kind};

/// The wParam of the shelf's MESSAGE the link sends.
pub const LINK: usize = 8;
/// The Devices page's id for the phone.
const DEVICE_ID: &str = "k-isle-phone";
/// Away this long, the phone coming back is told (a hotspot's short drops are not).
const BACK_AFTER_MS: u64 = 2 * 60 * 1000;
/// A copy longer than this stays on the laptop.
const MAX_CLIP: usize = 64 * 1024;

/// The paired phone, as the island knows it.
pub struct PhoneLink {
    path: PathBuf,
    incoming: PathBuf,
    link: Option<Link>,
    paired: Option<Paired>,
    secret: Option<[u8; 32]>,
    /// The secret on the Phone tab's code while it shows.
    pairing: Option<[u8; 32]>,
    /// Its name while connected, and its battery once it says.
    pub connected: Option<String>,
    pub battery: Option<(u8, bool)>,
    /// When it last went, and the lowest level already warned of (reset by charging).
    gone_at: Option<u64>,
    warned: Option<u8>,
    /// The text last put on the clipboard from the phone: not sent back.
    from_phone: Option<String>,
    /// The laptop's last copy sent: not sent twice.
    sent_clip: Option<String>,
}

impl PhoneLink {
    /// The paired phone kept in `dir` (beside Settings); its files come into `incoming`.
    pub fn new(dir: &Path, incoming: PathBuf) -> Self {
        let path = dir.join("phone.json");
        let paired: Option<Paired> = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let secret = paired.as_ref().and_then(|paired| {
            let sealed = from_base64url(&paired.secret)?;
            crypto::unprotect(&sealed)?.try_into().ok()
        });
        Self {
            path,
            incoming,
            link: None,
            paired: paired.filter(|_| secret.is_some()),
            secret,
            pairing: None,
            connected: None,
            battery: None,
            gone_at: None,
            warned: None,
            from_phone: None,
            sent_clip: None,
        }
    }

    pub fn paired_name(&self) -> Option<&str> {
        self.paired.as_ref().map(|paired| paired.name.as_str())
    }

    /// The phone's name while it is connected.
    pub fn connected_name(&self) -> Option<&str> {
        self.connected.as_deref()
    }

    fn phone(&self) -> Option<Phone> {
        let paired = self.paired.as_ref()?;
        Some(Phone {
            id: paired.id.clone(),
            secret: self.secret?,
            address: paired
                .address
                .as_deref()
                .and_then(|address| address.parse().ok()),
        })
    }

    /// Tells the link what it is to look for, starting it if it is the first time.
    fn want(&mut self, hwnd: HWND) {
        let phone = self.phone();
        if self.link.is_none() {
            if phone.is_none() && self.pairing.is_none() {
                return;
            }
            self.link = Some(Link::start(hwnd, MESSAGE, LINK, self.incoming.clone()));
        }
        if let Some(link) = &self.link {
            link.ask(Out::Want(phone, self.pairing));
        }
    }

    fn save(&self) {
        match &self.paired {
            Some(paired) => {
                if let Ok(bytes) = serde_json::to_vec_pretty(paired) {
                    let _ = std::fs::write(&self.path, bytes);
                }
            }
            None => {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    fn send(&self, message: Message) -> bool {
        match (&self.link, &self.connected) {
            (Some(link), Some(_)) => {
                link.ask(Out::Send(message));
                true
            }
            _ => false,
        }
    }

    /// As the Devices page shows it.
    pub fn device(&self) -> Option<Device> {
        let name = self.connected.clone()?;
        Some(Device {
            id: DEVICE_ID.into(),
            name,
            icon: "isle-smartphone-symbolic",
            battery: self.battery.map(|(level, _)| level),
        })
    }
}

impl App {
    /// The paired phone as the Devices page shows it, while it is connected.
    pub(in crate::win) fn shelf_phone_device(&self) -> Option<Device> {
        self.shelf.link.device()
    }

    /// Isle started: a paired phone is looked for.
    pub(in crate::win) fn link_start(&mut self) {
        let hwnd = self.island.hwnd;
        self.shelf.link.want(hwnd);
        self.link_settings();
    }

    /// Settings' Pair: the island opens on the Phone tab, its code showing.
    pub(in crate::win) fn link_pair(&mut self) {
        self.open_on(Kind::Shelf);
        self.phone_start();
    }

    /// Settings shows the phone as it is now.
    fn link_settings(&mut self) {
        let link = &self.shelf.link;
        let shown = link
            .paired_name()
            .map(|name| (name.to_owned(), link.connected.is_some()));
        if shown != self.settings.phone {
            self.settings.phone = shown;
            self.draw_settings();
        }
    }

    /// The Phone tab's code begins to show: what it carries for the app to pair by (appended to its address).
    pub(super) fn link_pairing_begins(&mut self) -> String {
        let secret = crate::share::session::random::<32>();
        self.shelf.link.pairing = Some(secret);
        let hwnd = self.island.hwnd;
        self.shelf.link.want(hwnd);
        pairing_fragment(&secret)
    }

    /// The code is gone: no phone pairs by it.
    pub(super) fn link_pairing_ends(&mut self) {
        if self.shelf.link.pairing.take().is_some() {
            let hwnd = self.island.hwnd;
            self.shelf.link.want(hwnd);
        }
    }

    /// Settings' Unpair: the phone is forgotten (and told, if it is here).
    pub(in crate::win) fn link_unpair(&mut self) {
        let Some(paired) = self.shelf.link.paired.take() else {
            return;
        };
        self.shelf.link.secret = None;
        self.shelf.link.save();
        let hwnd = self.island.hwnd;
        self.shelf.link.want(hwnd);
        self.link_gone();
        self.shelf_tell(Alert {
            key: "link",
            lead: Lead::Icon("isle-smartphone-symbolic"),
            title: paired.name,
            subtitle: "Unpaired".into(),
            millis: ALERT_MS,
            trail: crate::win::osd::Trail::None,
            ..Default::default()
        });
    }

    /// Text copied on the laptop: on to the phone (Settings' "Send copies to the phone").
    pub(super) fn link_clip(&mut self, text: &str) {
        let link = &mut self.shelf.link;
        if !self.settings.phone_clipboard
            || link.connected.is_none()
            || text.trim().is_empty()
            || text.len() > MAX_CLIP
            || link.from_phone.as_deref() == Some(text)
            || link.sent_clip.as_deref() == Some(text)
        {
            return;
        }
        if link.send(Message::Clip {
            text: text.to_owned(),
        }) {
            link.sent_clip = Some(text.to_owned());
        }
    }

    /// Whether the clipboard is to be read for the phone.
    pub(super) fn link_wants_clips(&self) -> bool {
        self.settings.phone_clipboard && self.shelf.link.connected.is_some()
    }

    /// The clipboard listened to while its history or the phone wants it.
    pub(super) fn link_listen(&mut self) {
        let on = self.clips_on() || self.link_wants_clips();
        self.shelf.history.listen(self.island.hwnd, on);
    }

    /// Explorer's Send to → the phone: each file sent.
    pub(in crate::win) fn link_send_files(&mut self, paths: Vec<PathBuf>) {
        let files: Vec<PathBuf> = paths.into_iter().filter(|path| path.is_file()).collect();
        if files.is_empty() {
            return;
        }
        let name = self.shelf.link.connected.clone();
        let Some(name) = name else {
            let title = match self.shelf.link.paired_name() {
                Some(phone) => format!("{phone} isn\u{2019}t in reach"),
                None => "No phone paired".into(),
            };
            self.shelf_tell(Alert {
                key: "link",
                lead: Lead::Icon("isle-warning-symbolic"),
                title,
                subtitle: "Nothing was sent".into(),
                tone: Some(crate::look::RED),
                millis: ALERT_MS,
                trail: crate::win::osd::Trail::None,
                ..Default::default()
            });
            return;
        };
        let count = files.len();
        if let Some(link) = &self.shelf.link.link {
            for file in files {
                link.ask(Out::File(file));
            }
        }
        self.shelf_tell(Alert {
            key: "link-sending",
            motion: Some(crate::motion::IconMotion::Bounce),
            lead: Lead::Icon("isle-send-symbolic"),
            title: format!("Sending to {name}"),
            subtitle: if count == 1 {
                "1 file".into()
            } else {
                format!("{count} files")
            },
            millis: ALERT_MS,
            trail: crate::win::osd::Trail::None,
            ..Default::default()
        });
    }

    /// An alert's Open: the link in the browser.
    pub(super) fn link_open(&mut self, url: &str) {
        if is_link(url) {
            unsafe {
                let _ = ShellExecuteW(
                    None,
                    w!("open"),
                    &HSTRING::from(url.trim()),
                    None,
                    None,
                    SW_SHOWNORMAL,
                );
            }
        }
        if self.island.state == crate::layout::State::Alert {
            self.alert_done();
        }
    }

    /// The phone left: off the Devices page.
    fn link_gone(&mut self) {
        let link = &mut self.shelf.link;
        if link.connected.take().is_some() {
            link.gone_at = Some(now_ms() as u64);
        }
        link.battery = None;
        self.link_listen();
        self.devices_show();
        self.link_settings();
    }

    /// The link said something.
    pub(super) fn link_message(&mut self) {
        let events = match &self.shelf.link.link {
            Some(link) => link.take(),
            None => return,
        };
        for event in events {
            self.link_event(event);
        }
    }

    fn link_event(&mut self, event: Event) {
        match event {
            Event::Paired {
                id,
                secret,
                name,
                address,
            } => {
                let sealed = crypto::protect(&secret).map(|sealed| base64url(&sealed));
                let Some(sealed) = sealed else {
                    return;
                };
                self.shelf.link.paired = Some(Paired {
                    id,
                    name: name.clone(),
                    secret: sealed,
                    address: Some(address.to_string()),
                    added_ms: now_ms() as u64,
                });
                self.shelf.link.secret = Some(secret);
                self.shelf.link.pairing = None;
                self.shelf.link.save();
                self.shelf.link.gone_at = None;
                self.link_settings();
                // The code paired it: sharing stops, unless a browser is using it.
                self.phone_paired();
                self.shelf_tell(Alert {
                    key: "link",
                    motion: Some(crate::motion::IconMotion::Bounce),
                    lead: Lead::Icon("isle-smartphone-symbolic"),
                    title: format!("Paired with {name}"),
                    subtitle: "Files, links and copies now go between them".into(),
                    tone: Some(crate::look::GREEN),
                    millis: ALERT_MS + 1000,
                    trail: crate::win::osd::Trail::None,
                    ..Default::default()
                });
            }
            Event::Connected { name, address } => {
                let back = self
                    .shelf
                    .link
                    .gone_at
                    .is_some_and(|at| now_ms() as u64 - at > BACK_AFTER_MS);
                let link = &mut self.shelf.link;
                link.connected = Some(name.clone());
                link.sent_clip = None;
                if let Some(paired) = link.paired.as_mut() {
                    let address = address.to_string();
                    let changed =
                        paired.address.as_deref() != Some(&address) || paired.name != name;
                    paired.address = Some(address);
                    paired.name = name;
                    if changed {
                        link.save();
                    }
                }
                self.link_listen();
                self.devices_show();
                self.link_settings();
                if back && let Some(device) = self.shelf.link.device() {
                    self.post(crate::win::devices::alert(device_told(
                        &DeviceEvent::Connected(device),
                    )));
                }
            }
            Event::Disconnected => self.link_gone(),
            Event::Said(message) => self.link_said(message),
            Event::Received { path, name } => self.link_received(&path, &name),
            Event::Sent { name } => {
                let phone = self
                    .shelf
                    .link
                    .connected
                    .clone()
                    .unwrap_or_else(|| "the phone".into());
                self.shelf_tell(Alert {
                    key: "link-sending",
                    lead: Lead::Icon("isle-check-symbolic"),
                    title: format!("Sent to {phone}"),
                    subtitle: name,
                    tone: Some(crate::look::GREEN),
                    millis: ALERT_MS,
                    trail: crate::win::osd::Trail::None,
                    ..Default::default()
                });
            }
            Event::Failed { name } => {
                self.shelf_tell(Alert {
                    key: "link-failed",
                    lead: Lead::Icon("isle-warning-symbolic"),
                    title: format!("Couldn\u{2019}t move {name}"),
                    subtitle: "The phone and the laptop lost each other, or there was no room"
                        .into(),
                    title_lines: 2,
                    tone: Some(crate::look::RED),
                    millis: ALERT_MS,
                    trail: crate::win::osd::Trail::None,
                    ..Default::default()
                });
            }
        }
    }

    fn link_said(&mut self, message: Message) {
        let phone = self
            .shelf
            .link
            .connected
            .clone()
            .unwrap_or_else(|| "your phone".into());
        match message {
            Message::Battery { level, charging } => {
                let level = level.min(100);
                let link = &mut self.shelf.link;
                link.battery = Some((level, charging));
                if charging {
                    link.warned = None;
                }
                let low = [5u8, 10, LOW_BATTERY]
                    .into_iter()
                    .find(|low| level <= *low)
                    .filter(|low| !charging && link.warned.is_none_or(|warned| *low < warned));
                if let Some(low) = low {
                    link.warned = Some(low);
                }
                self.devices_show();
                if low.is_some()
                    && self.settings.alert_bluetooth_battery
                    && let Some(device) = self.shelf.link.device()
                {
                    self.post(crate::win::devices::alert(device_told(&DeviceEvent::Low(
                        device,
                    ))));
                }
            }
            Message::Clip { text } | Message::Text { text } => {
                let own = super::clipboard::put_text(self.island.hwnd, &text);
                if own.is_some() {
                    self.shelf.set_own(own);
                    self.shelf.link.from_phone = Some(text.clone());
                }
                let shown: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
                let shown: String = shown.chars().take(80).collect();
                self.shelf_tell(Alert {
                    key: "link-copied",
                    motion: Some(crate::motion::IconMotion::Bounce),
                    lead: Lead::Icon("isle-smartphone-symbolic"),
                    title: if own.is_some() {
                        format!("Copied from {phone}")
                    } else {
                        format!("Couldn\u{2019}t copy from {phone}")
                    },
                    subtitle: shown,
                    tone: own.is_some().then_some(crate::look::GREEN),
                    millis: ALERT_MS,
                    trail: crate::win::osd::Trail::None,
                    ..Default::default()
                });
            }
            Message::Link { url } => {
                let host = url
                    .split("://")
                    .nth(1)
                    .and_then(|rest| rest.split(['/', '?', '#']).next())
                    .unwrap_or(&url)
                    .trim_start_matches("www.")
                    .to_owned();
                self.post(Alert {
                    key: "link-open",
                    motion: Some(crate::motion::IconMotion::Bounce),
                    lead: Lead::Icon("isle-link"),
                    title: format!("Link from {phone}"),
                    subtitle: host,
                    tone: None,
                    action: Some(("Open", Action::Shelf(Ask::OpenLink(url)))),
                    millis: 12_000,
                    trail: crate::win::osd::Trail::None,
                    ..Default::default()
                });
            }
            Message::Unpair => {
                if let Some(paired) = self.shelf.link.paired.take() {
                    self.shelf.link.secret = None;
                    self.shelf.link.save();
                    let hwnd = self.island.hwnd;
                    self.shelf.link.want(hwnd);
                    self.link_gone();
                    self.shelf_tell(Alert {
                        key: "link",
                        lead: Lead::Icon("isle-smartphone-symbolic"),
                        title: paired.name,
                        subtitle: "Unpaired on the phone".into(),
                        millis: ALERT_MS,
                        trail: crate::win::osd::Trail::None,
                        ..Default::default()
                    });
                }
            }
            _ => {}
        }
    }

    /// A file came from the phone: onto the Shelf, or into Downloads should the Shelf be full or hidden.
    fn link_received(&mut self, path: &Path, name: &str) {
        let phone = self
            .shelf
            .link
            .connected
            .clone()
            .unwrap_or_else(|| "your phone".into());
        let text = path.to_string_lossy().into_owned();
        let shelved = self.island.shelf.shown
            && self.shelf.shelf.add(ShelfItem {
                uri: uri_from_path(&text),
                name: file_name(&text).to_owned(),
                added_at_ms: now_ms(),
            });
        if shelved {
            super::phone::mark_from_elsewhere(path);
            self.shelf.save();
            self.shelf_sync();
            self.island.shelf.show_tab(super::Tab::Files);
            self.shelf_tell(Alert {
                key: "link-received",
                motion: Some(crate::motion::IconMotion::Bounce),
                lead: Lead::Icon("isle-smartphone-symbolic"),
                title: name.to_owned(),
                subtitle: format!("From {phone} \u{b7} on the Shelf"),
                tone: Some(crate::look::GREEN),
                millis: ALERT_MS,
                page: Some(Kind::Shelf),
                trail: crate::win::osd::Trail::None,
                ..Default::default()
            });
            return;
        }
        let saved = os::downloads()
            .and_then(|downloads| crate::share::files::publish(path, &downloads, name).ok());
        match saved {
            Some(saved) => {
                super::phone::mark_from_elsewhere(&saved);
                self.shelf_tell(Alert {
                    key: "link-received",
                    motion: Some(crate::motion::IconMotion::Bounce),
                    lead: Lead::Icon("isle-smartphone-symbolic"),
                    title: name.to_owned(),
                    subtitle: format!("From {phone} \u{b7} in Downloads"),
                    tone: Some(crate::look::GREEN),
                    action: Some((
                        "Show",
                        Action::Shelf(Ask::Show(saved.to_string_lossy().into_owned())),
                    )),
                    millis: ALERT_MS,
                    trail: crate::win::osd::Trail::None,
                    ..Default::default()
                });
            }
            None => {
                let _ = std::fs::remove_file(path);
                self.shelf_tell(Alert {
                    key: "link-failed",
                    lead: Lead::Icon("isle-warning-symbolic"),
                    title: format!("Couldn\u{2019}t keep {name}"),
                    subtitle: "Downloads couldn\u{2019}t take it".into(),
                    tone: Some(crate::look::RED),
                    millis: ALERT_MS,
                    trail: crate::win::osd::Trail::None,
                    ..Default::default()
                });
            }
        }
    }
}
