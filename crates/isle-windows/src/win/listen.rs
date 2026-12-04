// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! Speaking to the assistant (isled's `record`, controller.js's `_onVoiceKey` and `_listen`): the shortcut opens
//! it listening, the face and the mic too; the microphone is read with WASAPI, 16 kHz mono, until isle-core's
//! endpointer hears the request end (or the face is pressed again); then Parakeet, the speech model dictation
//! uses (win/dictation.rs), turns it into words in Isle itself, which are asked as a typed request is. Set up
//! downloads that model, checked against its published SHA-256.
//! Everything that waits runs off the island's thread; the window hears by `MESSAGE`.

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use isle_core::voice::{CHUNK_MS, Endpointer, Verdict, meter, rms};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eCapture, eConsole,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, PostMessageW, SetTimer, WM_APP};

use super::App;
use crate::layout::State;
use crate::report::OnPanic;
use crate::voice::{self, Phase, Report};

/// What its threads send the island's window: a level (wparam 0), or how listening went (wparam 1).
pub const MESSAGE: u32 = WM_APP + 21;
/// How high the endpointer's floors are, as a share of isle-core's: a laptop's microphone with no gain applied
/// hears speech at 0.005 to 0.01 RMS, under the usual floors.
const QUIET_MIC: f32 = 0.35;

/// Its timers: "Getting ready…" if not recording yet, listening again after a question back.
pub const TIMERS: [usize; 2] = [44, 45];
const WAIT_TIMER: usize = 44;
const AGAIN_TIMER: usize = 45;
/// The shortcut's id with Windows.
pub const HOTKEY: usize = 0x1515;
/// The microphone's rate, as Whisper takes it.
const RATE: u32 = 16_000;
/// A microphone that sends nothing (asleep, its Bluetooth switching profiles) would listen for ever (NO_AUDIO_TIMEOUT).
const NO_AUDIO_MS: u128 = 4000;
/// How listening went.
#[derive(Debug, Clone, PartialEq, Default)]
enum Heard {
    #[default]
    Waiting,
    Recording,
    Transcribing,
    Text(String),
    Nothing,
    Muted,
    NoMic,
    Failed(String),
    /// Set up: downloading (how much, 0..100), done, or not.
    Downloading(u32),
    SetUp,
    NotSetUp(String),
}

#[derive(Default)]
struct Shared {
    level: f64,
    heard: Heard,
}

pub struct Listener {
    shared: Arc<Mutex<Shared>>,
    finish: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    /// Listening now (the thread recording or transcribing).
    pub busy: bool,
    /// Times in a row it listened again by itself.
    auto: u32,
    registered: bool,
    /// Set up is downloading.
    setting_up: Arc<AtomicBool>,
}

impl Listener {
    pub fn new() -> Self {
        Self {
            shared: Arc::default(),
            finish: Arc::default(),
            cancel: Arc::default(),
            busy: false,
            auto: 0,
            registered: false,
            setting_up: Arc::default(),
        }
    }
}

fn post(hwnd: isize, kind: usize) {
    unsafe {
        let _ = PostMessageW(Some(HWND(hwnd as *mut _)), MESSAGE, WPARAM(kind), LPARAM(0));
    }
}

/// What recording ended with.
enum Recorded {
    Audio(Vec<i16>),
    Nothing,
    Muted,
    NoMic,
    Cancelled,
}

/// Levels below this are digital silence (a stream starting), not the room (isled's SILENT_RMS).
const SILENT_RMS: f32 = 1e-4;

/// Records the default microphone until the request ends (isled's `record`), telling its level as it goes.
fn record(
    shared: &Arc<Mutex<Shared>>,
    finish: &AtomicBool,
    cancel: &AtomicBool,
    hwnd: isize,
) -> Recorded {
    unsafe {
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return Recorded::NoMic;
        };
        let Ok(device) = enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) else {
            return Recorded::NoMic;
        };
        // Muted in Windows: said so, as nothing would come.
        if let Ok(volume) = device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
            && volume.GetMute().is_ok_and(|m| m.as_bool())
        {
            return Recorded::Muted;
        }
        let Ok(client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
            return Recorded::NoMic;
        };
        // 16 kHz mono 16-bit, Windows converting whatever the microphone gives.
        let format = WAVEFORMATEX {
            wFormatTag: 1,
            nChannels: 1,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * 2,
            nBlockAlign: 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &format, None)
            .is_err()
        {
            return Recorded::NoMic;
        }
        let Ok(capture) = client.GetService::<IAudioCaptureClient>() else {
            return Recorded::NoMic;
        };
        if client.Start().is_err() {
            return Recorded::NoMic;
        }
        let chunk = (RATE * CHUNK_MS / 1000) as usize;
        // Windows hands the microphone over as it hears it, with no gain: a laptop's hears speech quietly.
        let mut endpointer = Endpointer::quiet_mic(QUIET_MIC);
        let mut audio: Vec<i16> = Vec::with_capacity(RATE as usize * 8);
        let mut pending: Vec<i16> = Vec::with_capacity(chunk * 2);
        let mut loudest = 0f32;
        // When a packet last came: a microphone that stops sending (unplugged, asleep, its Bluetooth switching
        // profiles) ends the listening as one that never sent, rather than listening for ever.
        let mut last_packet = std::time::Instant::now();
        let ended = loop {
            if cancel.load(Ordering::Relaxed) {
                break Recorded::Cancelled;
            }
            if finish.load(Ordering::Relaxed) {
                break if endpointer.heard_speech() {
                    Recorded::Audio(std::mem::take(&mut audio))
                } else {
                    Recorded::Nothing
                };
            }
            if last_packet.elapsed().as_millis() > NO_AUDIO_MS {
                // What was said before it stopped is kept; nothing said, there is no microphone to speak to.
                break if endpointer.heard_speech() {
                    Recorded::Audio(std::mem::take(&mut audio))
                } else {
                    Recorded::NoMic
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            loop {
                match capture.GetNextPacketSize() {
                    Ok(0) => break,
                    Ok(_) => last_packet = std::time::Instant::now(),
                    // The device went (AUDCLNT_E_DEVICE_INVALIDATED): as if it had stopped sending.
                    Err(_) => {
                        last_packet = std::time::Instant::now()
                            - std::time::Duration::from_millis(NO_AUDIO_MS as u64 + 1);
                        break;
                    }
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut buffer_flags = 0u32;
                if capture
                    .GetBuffer(&mut data, &mut frames, &mut buffer_flags, None, None)
                    .is_err()
                {
                    break;
                }
                let silent = buffer_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
                if silent || data.is_null() {
                    pending.extend(std::iter::repeat_n(0i16, frames as usize));
                } else {
                    pending.extend_from_slice(std::slice::from_raw_parts(
                        data as *const i16,
                        frames as usize,
                    ));
                }
                let _ = capture.ReleaseBuffer(frames);
            }
            let mut verdict = Verdict::Listening;
            while pending.len() >= chunk && verdict == Verdict::Listening {
                let piece: Vec<i16> = pending.drain(..chunk).collect();
                let level = rms(&piece);
                loudest = loudest.max(level);
                audio.extend_from_slice(&piece);
                if let Ok(mut shared) = shared.lock() {
                    shared.level = meter(level);
                    if shared.heard == Heard::Waiting {
                        shared.heard = Heard::Recording;
                    }
                }
                post(hwnd, 0);
                verdict = endpointer.push(level);
            }
            match verdict {
                Verdict::Listening => {}
                Verdict::Done => break Recorded::Audio(std::mem::take(&mut audio)),
                Verdict::NoSpeech if loudest < SILENT_RMS => break Recorded::Muted,
                Verdict::NoSpeech => break Recorded::Nothing,
            }
        };
        let _ = client.Stop();
        ended
    }
}

/// One listening, in its own thread: the speech model loading as the user speaks, the recording, then its words.
fn listen(
    shared: Arc<Mutex<Shared>>,
    finish: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    hwnd: isize,
) {
    let set = |heard: Heard| {
        if let Ok(mut shared) = shared.lock() {
            shared.heard = heard;
        }
        post(hwnd, 1);
    };
    super::dictation::warm_speech();
    let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let recorded = record(&shared, &finish, &cancel, hwnd);
    if initialized {
        unsafe { CoUninitialize() };
    }
    let audio = match recorded {
        Recorded::Audio(audio) => audio,
        Recorded::Nothing => return set(Heard::Nothing),
        Recorded::Muted => return set(Heard::Muted),
        Recorded::NoMic => return set(Heard::NoMic),
        Recorded::Cancelled => return,
    };
    set(Heard::Transcribing);
    let text = super::dictation::transcribe(&audio).map_err(Heard::Failed);
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    match text {
        Ok(text) if text.is_empty() => set(Heard::Nothing),
        Ok(text) => set(Heard::Text(text)),
        Err(heard) => set(heard),
    }
}

/// The most a file of unknown size (the voice detector's, under 1 MB) may be.
const UNSIZED_MAX: u64 = 16 * 1024 * 1024;

/// Downloads `url` to `path` in pieces (never the whole file in memory), checking its SHA-256 is `sha` and that it
/// is no bigger than its `size` (when known); tells its progress (0..100) as it goes. Nothing of it stays unless
/// it all came and checked: no half file, and none in Windows' web cache either (a model is hundreds of MB).
pub(super) fn download(
    url: &str,
    path: &PathBuf,
    sha: &str,
    size: u64,
    progress: &dyn Fn(u32),
) -> bool {
    use windows::Foundation::Uri;
    use windows::Security::Cryptography::Core::{HashAlgorithmNames, HashAlgorithmProvider};
    use windows::Security::Cryptography::CryptographicBuffer;
    use windows::Storage::Streams::{Buffer, DataReader, InputStreamOptions};
    use windows::Web::Http::Filters::{
        HttpBaseProtocolFilter, HttpCacheReadBehavior, HttpCacheWriteBehavior,
    };
    use windows::Web::Http::HttpClient;
    use windows::core::HSTRING;
    if !url.starts_with("https://") {
        return false;
    }
    let limit = if size > 0 { size } else { UNSIZED_MAX };
    let partial = path.with_extension("part");
    let run = || -> Option<bool> {
        let filter = HttpBaseProtocolFilter::new().ok()?;
        let cache = filter.CacheControl().ok()?;
        cache.SetReadBehavior(HttpCacheReadBehavior::NoCache).ok()?;
        cache
            .SetWriteBehavior(HttpCacheWriteBehavior::NoCache)
            .ok()?;
        let client = HttpClient::Create(&filter).ok()?;
        let stream = client
            .GetInputStreamAsync(&Uri::CreateUri(&HSTRING::from(url)).ok()?)
            .ok()?
            .join()
            .ok()?;
        let hash = HashAlgorithmProvider::OpenAlgorithm(&HashAlgorithmNames::Sha256().ok()?)
            .ok()?
            .CreateHash()
            .ok()?;
        let mut file = std::fs::File::create(&partial).ok()?;
        let mut done = 0u64;
        let mut told = 0;
        loop {
            let buffer = Buffer::Create(1 << 20).ok()?;
            let piece = stream
                .ReadAsync(&buffer, 1 << 20, InputStreamOptions::None)
                .ok()?
                .join()
                .ok()?;
            let length = piece.Length().ok()?;
            if length == 0 {
                break;
            }
            hash.Append(&piece).ok()?;
            let mut bytes = vec![0u8; length as usize];
            DataReader::FromBuffer(&piece)
                .ok()?
                .ReadBytes(&mut bytes)
                .ok()?;
            done += u64::from(length);
            if done > limit {
                return Some(false);
            }
            file.write_all(&bytes).ok()?;
            if let Some(percent) = (done * 100).checked_div(size) {
                let percent = percent.min(100) as u32;
                if percent != told {
                    told = percent;
                    progress(percent);
                }
            }
        }
        file.sync_all().ok()?;
        drop(file);
        let got = CryptographicBuffer::EncodeToHexString(&hash.GetValueAndReset().ok()?)
            .ok()?
            .to_string()
            .to_ascii_lowercase();
        if got != sha {
            return Some(false);
        }
        std::fs::rename(&partial, path).ok()?;
        Some(true)
    };
    let done = run() == Some(true);
    if !done {
        let _ = std::fs::remove_file(&partial);
    }
    done
}

impl App {
    /// The shortcut let go (Windows gives its keys to whoever has them next).
    pub(super) fn voice_shortcut_away(&mut self) {
        if self.listener.registered {
            unsafe {
                let _ = UnregisterHotKey(Some(self.island.hwnd), HOTKEY as i32);
            }
            self.listener.registered = false;
        }
    }

    /// The shortcut, registered with Windows as Settings has it (none while the assistant is off).
    pub(super) fn voice_shortcut(&mut self) {
        self.voice_shortcut_away();
        unsafe {
            if !self.assistant_usable() {
                return;
            }
            if let Some((modifiers, key)) = voice::shortcut(&self.settings.voice_shortcut) {
                // Taken by another app, it simply isn't there (the ✦ and the face still open it).
                self.listener.registered = RegisterHotKey(
                    Some(self.island.hwnd),
                    HOTKEY as i32,
                    HOT_KEY_MODIFIERS(modifiers) | MOD_NOREPEAT,
                    key,
                )
                .is_ok();
            }
        }
    }

    /// The shortcut, or the face: opens the assistant listening; while it listens it finishes; once answered it
    /// listens again (`_onVoiceKey`).
    pub(super) fn voice_key(&mut self) {
        if self.island.hidden || !self.assistant_usable() {
            return;
        }
        if self.island.state != State::Voice {
            if self.island.voice.phase().working() {
                self.assistant_open();
                return;
            }
            self.voice_open_listening();
            return;
        }
        if self.listener.busy && self.island.voice.phase() == Phase::Listening {
            self.listener.finish.store(true, Ordering::Relaxed);
        } else if !self.island.voice.phase().working() {
            self.listener.auto = 0;
            self.island.voice.follow_up = None;
            self.voice_listen();
        }
    }

    /// Opens the assistant listening, greeting the first time (`_openVoice` by the shortcut).
    fn voice_open_listening(&mut self) {
        self.listener.auto = 0;
        let voice = &mut self.island.voice;
        voice.restart();
        voice.follow_up = None;
        voice.close_chat();
        voice.greeting = Some(voice::GREETING.into());
        let history = self.assistant.chat.items.clone();
        self.island.voice.set_history(history);
        self.assistant_gather();
        self.island.alerts.clear();
        self.voice_listen();
        // Its keys Isle's while it is open, so Esc closes it (the field takes them for typing as it shows).
        if self.island.state == State::Voice {
            self.front();
        }
    }

    /// Listens for a request (the face, the mic in the field, the shortcut).
    pub(super) fn voice_listen(&mut self) {
        let failure = (!super::dictation::speech_ready()).then_some((
            voice::MODEL_MISSING.0,
            voice::MODEL_MISSING.1,
            true,
        ));
        self.voice_cancel();
        if let Some((error, hint, set_up)) = failure {
            self.voice_failed(error, hint, set_up);
            return;
        }
        self.listener.finish = Arc::default();
        self.listener.cancel = Arc::default();
        if let Ok(mut shared) = self.listener.shared.lock() {
            *shared = Shared::default();
        }
        let report = Report {
            phase: Phase::Listening,
            ..Report::default()
        };
        self.island.voice.focused = false;
        self.island.voice.mic_waiting = false;
        self.island.voice.set_report(report);
        if self.island.state != State::Voice {
            self.island.go(&self.graphics, State::Voice, &self.settings);
        } else {
            self.island.voice.changed();
            self.island.go(&self.graphics, State::Voice, &self.settings);
        }
        self.listener.busy = true;
        let (shared, finish, cancel) = (
            self.listener.shared.clone(),
            self.listener.finish.clone(),
            self.listener.cancel.clone(),
        );
        let hwnd = self.island.hwnd.0 as isize;
        let started = std::thread::Builder::new()
            .name("isle-listen".into())
            .spawn(move || listen(shared, finish, cancel, hwnd));
        if started.is_err() {
            self.listener.busy = false;
            self.voice_failed(voice::SPEECH_FAILED.0, voice::SPEECH_FAILED.1, true);
            return;
        }
        unsafe {
            SetTimer(Some(self.island.hwnd), WAIT_TIMER, voice::MIC_WAIT_MS, None);
        }
        self.follow_ticks();
    }

    /// Listening gives way (typing, the island closing).
    pub(super) fn voice_cancel(&mut self) {
        self.listener.cancel.store(true, Ordering::Relaxed);
        self.listener.busy = false;
        unsafe {
            let _ = KillTimer(Some(self.island.hwnd), WAIT_TIMER);
            let _ = KillTimer(Some(self.island.hwnd), AGAIN_TIMER);
        }
    }

    /// The assistant closed: listening stops (the speech model lets itself go once idle, win/dictation.rs).
    pub(super) fn voice_closed(&mut self) {
        self.voice_cancel();
    }

    fn voice_failed(&mut self, error: &str, hint: &str, set_up: bool) {
        let report = Report {
            phase: Phase::Error,
            error: error.into(),
            hint: hint.into(),
            set_up,
            heard_nothing: error == voice::NOTHING_HEARD.0,
            ..Report::default()
        };
        self.island.voice.focused = false;
        self.island.voice.mic_waiting = false;
        self.island.voice.set_report(report.clone());
        if self.island.state != State::Voice {
            self.island.voice.restart();
        }
        self.island.go(&self.graphics, State::Voice, &self.settings);
        self.assistant_closes_after(&report);
    }

    /// Its MESSAGE came: a level, or how listening (or setting up) went.
    pub(super) fn voice_message(&mut self, wparam: WPARAM) {
        let (level, heard) = match self.listener.shared.lock() {
            Ok(shared) => (shared.level, shared.heard.clone()),
            Err(_) => return,
        };
        if wparam.0 == 0 {
            self.island.voice.set_level(level);
            if self.island.voice.mic_waiting {
                self.island.voice.mic_waiting = false;
                self.island.voice.changed();
            }
            return;
        }
        match heard {
            Heard::Waiting | Heard::Recording => {}
            Heard::Transcribing => {
                self.listener.busy = false;
                if self.island.state == State::Voice && !self.island.voice.typing() {
                    self.island.voice.set_report(Report {
                        phase: Phase::Transcribing,
                        ..Report::default()
                    });
                    self.island.voice.changed();
                }
            }
            Heard::Text(text) => {
                self.listener.busy = false;
                self.island.voice.greeting = None;
                self.island.voice.follow_up = None;
                self.ask(text, true);
            }
            Heard::Nothing => {
                self.listener.busy = false;
                // Nothing said back to a follow-up: it just closes, no error.
                if self.island.voice.follow_up.is_some() {
                    self.assistant_close();
                } else {
                    let hint = self.island.voice.with_shortcut(voice::NOTHING_HEARD.1);
                    self.voice_failed(voice::NOTHING_HEARD.0, &hint, false);
                }
            }
            Heard::Muted => {
                self.listener.busy = false;
                let hint = self.island.voice.with_shortcut(voice::MUTED.1);
                self.voice_failed(voice::MUTED.0, &hint, false);
            }
            Heard::NoMic => {
                self.listener.busy = false;
                self.voice_failed(voice::NO_MIC.0, voice::NO_MIC.1, false);
            }
            Heard::Failed(_) => {
                self.listener.busy = false;
                self.voice_failed(voice::SPEECH_FAILED.0, voice::SPEECH_FAILED.1, true);
            }
            Heard::Downloading(percent) => {
                let hint = format!("Downloading the speech model \u{b7} {percent}%");
                self.voice_failed("Setting up voice\u{2026}", &hint, false);
            }
            Heard::SetUp => {
                let hint = self.island.voice.with_shortcut("Press Super+I and speak.");
                self.voice_failed("Voice is set up", &hint, false);
            }
            Heard::NotSetUp(hint) => {
                self.voice_failed(voice::NOT_SET_UP.0, &hint, true);
            }
        }
    }

    /// One of its TIMERS fired.
    pub(super) fn voice_timer(&mut self, id: usize) {
        unsafe {
            let _ = KillTimer(Some(self.island.hwnd), id);
        }
        match id {
            WAIT_TIMER => {
                // Listening shown a while without recording yet: what was said now would be lost.
                let recording = self
                    .listener
                    .shared
                    .lock()
                    .is_ok_and(|s| s.heard != Heard::Waiting);
                if self.listener.busy && !recording && self.island.voice.phase() == Phase::Listening
                {
                    self.island.voice.mic_waiting = true;
                    self.island.voice.changed();
                }
            }
            AGAIN_TIMER
                if self.island.state == State::Voice
                    && self.island.voice.phase() == Phase::Reply =>
            {
                self.voice_listen();
            }
            _ => {}
        }
    }

    /// An answer that asks something back: listened for without a key press, at most twice in a row.
    pub(super) fn voice_follow_up(&mut self, question: &str) -> bool {
        if self.listener.auto >= voice::MAX_AUTO_LISTENS || !super::dictation::speech_ready() {
            return false;
        }
        self.listener.auto += 1;
        self.island.voice.follow_up = Some(question.to_owned());
        unsafe {
            SetTimer(
                Some(self.island.hwnd),
                AGAIN_TIMER,
                voice::LISTEN_AGAIN_MS,
                None,
            );
        }
        true
    }

    /// Set up: the speech model (Parakeet, dictation's) downloaded, once, checked.
    pub(super) fn voice_set_up(&mut self) {
        let shared = self.listener.shared.clone();
        // Pressed again while it downloads: the one under way goes on (two would write the same file).
        let setting_up = self.listener.setting_up.clone();
        if setting_up.swap(true, Ordering::AcqRel) {
            return;
        }
        let hwnd = self.island.hwnd.0 as isize;
        let set = move |heard: Heard| {
            if let Ok(mut shared) = shared.lock() {
                shared.heard = heard;
            }
            post(hwnd, 1);
        };
        set(Heard::Downloading(0));
        let done = setting_up.clone();
        let started = std::thread::Builder::new()
            .name("isle-set-up".into())
            .spawn(move || {
                let _gone = OnPanic(|| done.store(false, Ordering::Release));
                let ok = super::dictation::speech_ready()
                    || super::dictation::fetch_model(&|percent| set(Heard::Downloading(percent)));
                done.store(false, Ordering::Release);
                set(if ok {
                    Heard::SetUp
                } else {
                    Heard::NotSetUp(
                        "It did not download; check the internet connection and press Set up again.".into(),
                    )
                });
            });
        if started.is_err() {
            setting_up.store(false, Ordering::Release);
        }
    }
}
