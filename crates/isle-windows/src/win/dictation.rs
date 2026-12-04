// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! Dictation on Windows (crate::dictation): a thread reads the keys as they are now (no hook), the microphone is
//! read with WASAPI while the key is held, and Parakeet (sherpa-onnx, on the processor) turns it into words, which
//! are pasted (the clipboard put back after) or typed where the cursor is. The model is downloaded the first time,
//! loaded as the microphone opens and let go after `IDLE` unused. The island shows it as an alert: listening with the
//! microphone's level, then the words typed. Everything that waits runs off the island's thread; the window hears by
//! `MESSAGE`.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use super::App;
use super::alert::{Alert, Lead};
use super::osd::{Trail, WAVE_BARS};
use crate::dictation::{allowed, clean, has_windows_key, hold_keys, toggle_keys};
use crate::layout::State;

/// What its threads send the island's window: what to show changed (wparam 0), or the microphone's level (1).
pub const MESSAGE: u32 = WM_APP + 61;
/// Its alert's key.
const KEY: &str = "dictation";
/// How often the keys are read.
const TICK: Duration = Duration::from_millis(15);
/// Shorter than this is a tap, not dictation.
const MIN_SECONDS: f32 = 0.3;
/// How long the island says the words were typed, or what went wrong.
const DONE_MS: u32 = 1100;
const ERROR_MS: u32 = 2600;
/// Some apps (browsers, Electron) read the clipboard late: what was on it goes back only after this.
const RESTORE_AFTER: Duration = Duration::from_secs(1);
/// The microphone's rate, as the model takes it.
const RATE: u32 = 16_000;
/// How long the model stays loaded after it was last used: about a second to load (while the user still speaks)
/// and a few hundred MB to keep.
const IDLE: Duration = Duration::from_secs(180);

/// The model's folder as its archive unpacks, the archive, its SHA-256 and size (sherpa-onnx's asr-models release).
const MODEL: &str = "sherpa-onnx-nemo-parakeet_tdt_transducer_110m-en-36000-int8";
const MODEL_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/\
                         sherpa-onnx-nemo-parakeet_tdt_transducer_110m-en-36000-int8.tar.bz2";
const MODEL_SHA: &str = "f628312e9fdf8686374cb01a69425c41732529d540860311f16f37cbc32cfe9b";
const MODEL_SIZE: u64 = 108_035_095;
const NEEDED: [&str; 4] = [
    "encoder.int8.onnx",
    "decoder.int8.onnx",
    "joiner.int8.onnx",
    "tokens.txt",
];
/// Two threads: as fast as four for a sentence, and lighter (LocalFlow's measure).
const THREADS: i32 = 2;

/// What Settings say.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Config {
    pub on: bool,
    pub key: String,
    pub hands_free: bool,
    /// "paste" or "type".
    pub insert: String,
    pub fillers: bool,
}

/// What the island shows of dictation.
#[derive(Debug, Clone, PartialEq, Default)]
enum Show {
    #[default]
    Nothing,
    Listening {
        hands_free: bool,
    },
    Typing,
    Typed(usize),
    Getting(u32),
    Error(&'static str),
}

/// Dictation as the island has it: its settings, what it shows, the microphone's level.
#[derive(Default)]
pub struct Dictation {
    config: Arc<Mutex<Config>>,
    shown: Arc<Mutex<Show>>,
    level: Arc<AtomicU32>,
    started: bool,
    /// What the island showed last, the voice's wave then, and when the wave last moved on.
    drawn: Option<Show>,
    wave: [f64; WAVE_BARS],
    waved: Option<Instant>,
}

/// The wave moves on a bar this often; between, its newest bar takes the loudest moment.
const WAVE_STEP: Duration = Duration::from_millis(70);

/// The microphone's level (its RMS times four, 0 to 1) as a bar's height: a quiet voice still moves it.
fn bar(level: f64) -> f64 {
    (level * 8.0).sqrt().clamp(0.0, 1.0)
}

impl Dictation {
    /// Takes Settings' dictation, its threads started the first time it is on.
    fn set(&mut self, config: Config, hwnd: HWND) {
        let on = config.on;
        if let Ok(mut now) = self.config.lock() {
            *now = config;
        }
        if on && !self.started {
            self.started = true;
            let (config, shown, level) =
                (self.config.clone(), self.shown.clone(), self.level.clone());
            let hwnd = hwnd.0 as isize;
            let _ = std::thread::Builder::new()
                .name("isle-dictation".into())
                .spawn(move || run(&config, &Tell { shown, level, hwnd }));
        }
    }
}

/// How the threads tell the island.
#[derive(Clone)]
struct Tell {
    shown: Arc<Mutex<Show>>,
    level: Arc<AtomicU32>,
    hwnd: isize,
}

impl Tell {
    fn show(&self, show: Show) {
        if let Ok(mut shown) = self.shown.lock() {
            *shown = show;
        }
        self.post(0);
    }

    fn level(&self, level: f32) {
        self.level.store(level.to_bits(), Ordering::Relaxed);
        self.post(1);
    }

    fn post(&self, kind: usize) {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.hwnd as *mut _)),
                MESSAGE,
                WPARAM(kind),
                LPARAM(0),
            );
        }
    }
}

/// A recording for the worker, and how it is to be typed.
struct Job {
    audio: Vec<f32>,
    config: Config,
}

/// Reads the keys for good, dictating as Settings say.
/// The speech model, one for dictation and the assistant both.
static SPEECH: std::sync::LazyLock<Arc<Speech>> = std::sync::LazyLock::new(Arc::default);

/// Whether the speech model is on this computer.
pub(super) fn speech_ready() -> bool {
    model_dir().is_some()
}

/// Starts loading the speech model (the assistant began listening).
pub(super) fn warm_speech() {
    if speech_ready() {
        SPEECH.warm();
    }
}

/// The words in `audio` (16 kHz mono, 16-bit), for the assistant.
pub(super) fn transcribe(audio: &[i16]) -> Result<String, String> {
    let engine = SPEECH
        .engine()
        .ok_or_else(|| "The speech model would not load".to_owned())?;
    let audio: Vec<f32> = audio.iter().map(|&s| f32::from(s) / 32768.0).collect();
    Ok(engine.transcribe(&audio))
}

/// Downloads the speech model (the assistant's Set up), telling how far it is.
pub(super) fn fetch_model(progress: &dyn Fn(u32)) -> bool {
    fetch(progress)
}

fn run(config: &Mutex<Config>, tell: &Tell) {
    let speech = SPEECH.clone();
    let (jobs, inbox) = channel::<Job>();
    {
        let (tell, speech) = (tell.clone(), speech.clone());
        let _ = std::thread::Builder::new()
            .name("isle-dictation-words".into())
            .spawn(move || work(&tell, &speech, &inbox));
    }
    let mut state = Keys::default();
    let mut level_tick = 0u32;
    loop {
        std::thread::sleep(TICK);
        let settings = config.lock().map(|c| c.clone()).unwrap_or_default();
        if !settings.on {
            if state.mic.is_some() {
                state.cancel(tell);
            }
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        state.tick(tell, &speech, &settings, &jobs);
        // The level about 15 times a second.
        level_tick += 1;
        if let Some(mic) = state.mic.as_ref()
            && level_tick.is_multiple_of(4)
        {
            tell.level(mic.level());
        }
    }
}

#[derive(Default)]
struct Keys {
    mic: Option<Mic>,
    hands_free: bool,
    hold_was_down: bool,
    toggle_was_down: bool,
}

impl Keys {
    fn tick(&mut self, tell: &Tell, speech: &Arc<Speech>, config: &Config, jobs: &Sender<Job>) {
        let hold = hold_keys(&config.key);
        let toggle = toggle_keys(&config.key);
        let allowed = allowed(&[&hold, &toggle]);
        let hold_down = keys::combo_down(&hold);
        let toggle_down = config.hands_free && keys::combo_down(&toggle);

        if toggle_down && !self.toggle_was_down {
            if self.hands_free {
                self.hands_free = false;
                self.stop(tell, config, jobs);
            } else {
                self.hands_free = true;
                // The hold keys are part of the toggle: already listening, most likely.
                if self.mic.is_none() {
                    self.start(tell, speech);
                }
                if self.mic.is_some() {
                    tell.show(Show::Listening { hands_free: true });
                } else {
                    self.hands_free = false;
                }
            }
        }
        self.toggle_was_down = toggle_down;

        if !self.hands_free {
            if hold_down && self.mic.is_none() {
                // Only a clean press: not while typing a shortcut.
                if !self.hold_was_down && !keys::other_down(&allowed) {
                    self.start(tell, speech);
                    // Held with the Windows key: let go, it would open Start.
                    if self.mic.is_some() && has_windows_key(&hold) {
                        insert::keep_start_closed();
                    }
                }
            } else if hold_down && self.mic.is_some() && keys::other_down(&allowed) {
                // Ctrl + Windows + D: a shortcut, not dictation.
                self.cancel(tell);
            } else if !hold_down && self.mic.is_some() {
                self.stop(tell, config, jobs);
            }
        }
        self.hold_was_down = hold_down;
    }

    fn start(&mut self, tell: &Tell, speech: &Arc<Speech>) {
        if !speech.ready() {
            // The first time: the model comes now, said on the island as it does.
            speech.get(tell);
            return;
        }
        match Mic::start() {
            Some(mic) => {
                self.mic = Some(mic);
                // Loaded while the user speaks.
                speech.warm();
                tell.show(Show::Listening { hands_free: false });
            }
            None => tell.show(Show::Error("The microphone would not open")),
        }
    }

    fn stop(&mut self, tell: &Tell, config: &Config, jobs: &Sender<Job>) {
        let Some(mic) = self.mic.take() else { return };
        let audio = mic.stop();
        if (audio.len() as f32) / (RATE as f32) < MIN_SECONDS {
            tell.show(Show::Nothing);
            return;
        }
        tell.show(Show::Typing);
        let _ = jobs.send(Job {
            audio,
            config: config.clone(),
        });
    }

    fn cancel(&mut self, tell: &Tell) {
        if let Some(mic) = self.mic.take() {
            drop(mic.stop());
        }
        self.hands_free = false;
        tell.show(Show::Nothing);
    }
}

/// Transcribes, cleans up and types each recording, off the keys' thread.
fn work(tell: &Tell, speech: &Arc<Speech>, inbox: &Receiver<Job>) {
    while let Ok(Job { audio, config }) = inbox.recv() {
        let raw = match speech.engine() {
            Some(engine) => engine.transcribe(&audio),
            None => {
                tell.show(Show::Error("The speech model would not load"));
                continue;
            }
        };
        let text = clean(&raw, config.fillers);
        if text.is_empty() {
            tell.show(Show::Error("No speech heard"));
            continue;
        }
        let owner = HWND(tell.hwnd as *mut _);
        let typed = if config.insert == "type" {
            insert::type_text(&text)
        } else {
            insert::paste(owner, &text)
        };
        tell.show(if typed {
            Show::Typed(text.split_whitespace().count())
        } else {
            Show::Error("Couldn\u{2019}t type into that app")
        });
    }
}

/// The model, loaded only while it is used, and fetched the first time.
#[derive(Default)]
struct Speech {
    engine: Mutex<Option<Arc<Engine>>>,
    used: Mutex<Option<Instant>>,
    getting: AtomicBool,
}

/// Where Isle keeps the model, or would.
fn own_dir() -> PathBuf {
    super::paths::local().join("models").join(MODEL)
}

fn complete(dir: &Path) -> bool {
    NEEDED.iter().all(|file| dir.join(file).is_file())
}

/// The model's folder, Isle's own or LocalFlow's.
fn model_dir() -> Option<PathBuf> {
    let localflow = std::env::var_os("LOCALAPPDATA").map(|dir| {
        PathBuf::from(dir)
            .join("LocalFlow")
            .join("models")
            .join(MODEL)
    });
    std::iter::once(own_dir())
        .chain(localflow)
        .find(|dir| complete(dir))
}

impl Speech {
    fn ready(&self) -> bool {
        model_dir().is_some()
    }

    /// Downloads and unpacks the model in the background (once at a time), telling the island how far it is.
    fn get(self: &Arc<Self>, tell: &Tell) {
        if self.getting.swap(true, Ordering::Relaxed) {
            return;
        }
        let (speech, tell) = (self.clone(), tell.clone());
        let _ = std::thread::Builder::new()
            .name("isle-dictation-model".into())
            .spawn(move || {
                tell.show(Show::Getting(0));
                let fetched = fetch(&|percent| tell.show(Show::Getting(percent)));
                tell.show(if fetched {
                    Show::Error("Dictation is ready: hold the key and speak")
                } else {
                    Show::Error("The speech model could not be downloaded")
                });
                speech.getting.store(false, Ordering::Relaxed);
            });
    }

    /// Starts loading the model (the microphone just opened), so it is there by the time the speaking ends.
    fn warm(self: &Arc<Self>) {
        if self.engine.lock().is_ok_and(|e| e.is_some()) {
            return;
        }
        let speech = self.clone();
        let _ = std::thread::Builder::new()
            .name("isle-dictation-load".into())
            .spawn(move || {
                let _ = speech.engine();
            });
    }

    /// The engine, loading it if it is not loaded (about a second).
    fn engine(self: &Arc<Self>) -> Option<Arc<Engine>> {
        if let Ok(mut used) = self.used.lock() {
            *used = Some(Instant::now());
        }
        let mut engine = self.engine.lock().ok()?;
        if let Some(engine) = engine.as_ref() {
            return Some(engine.clone());
        }
        let loaded = Arc::new(Engine::load(&model_dir()?)?);
        *engine = Some(loaded.clone());
        drop(engine);
        self.unload_when_idle();
        Some(loaded)
    }

    /// Lets the model go once it has not been used for `IDLE` (a transcription still running keeps its own hold).
    fn unload_when_idle(self: &Arc<Self>) {
        let speech = Arc::downgrade(self);
        let _ = std::thread::Builder::new()
            .name("isle-dictation-idle".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(15));
                    let Some(speech) = speech.upgrade() else {
                        return;
                    };
                    let idle = || {
                        speech
                            .used
                            .lock()
                            .map(|u| u.is_none_or(|at| at.elapsed() >= IDLE))
                            .unwrap_or(false)
                    };
                    if !idle() {
                        continue;
                    }
                    let Ok(mut engine) = speech.engine.lock() else {
                        return;
                    };
                    // Used again between the two looks: kept.
                    if !idle() {
                        continue;
                    }
                    *engine = None;
                    return;
                }
            });
    }
}

/// Downloads the archive beside where it goes (checked against its SHA-256), then unpacks it with Windows' tar.
fn fetch(progress: &dyn Fn(u32)) -> bool {
    let Some(models) = own_dir().parent().map(Path::to_path_buf) else {
        return false;
    };
    if std::fs::create_dir_all(&models).is_err() {
        return false;
    }
    let archive = models.join(format!("{MODEL}.tar.bz2"));
    if !super::listen::download(MODEL_URL, &archive, MODEL_SHA, MODEL_SIZE, progress) {
        return false;
    }
    let tar = std::env::var_os("SystemRoot")
        .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
        .join(r"System32\tar.exe");
    // No console window flashing up (CREATE_NO_WINDOW).
    let unpacked = std::process::Command::new(tar)
        .arg("-xjf")
        .arg(&archive)
        .arg("-C")
        .arg(&models)
        .creation_flags(0x0800_0000)
        .status()
        .is_ok_and(|status| status.success());
    let _ = std::fs::remove_file(&archive);
    // The archive also has test recordings, not needed.
    let _ = std::fs::remove_dir_all(own_dir().join("test_wavs"));
    unpacked && complete(&own_dir())
}

/// The model, ready to transcribe.
struct Engine {
    recognizer: sherpa_onnx::OfflineRecognizer,
}

impl Engine {
    fn load(dir: &Path) -> Option<Self> {
        use sherpa_onnx::{
            OfflineModelConfig, OfflineRecognizer, OfflineRecognizerConfig,
            OfflineTransducerModelConfig,
        };
        let file = |name: &str| Some(dir.join(name).to_string_lossy().into_owned());
        let config = OfflineRecognizerConfig {
            model_config: OfflineModelConfig {
                transducer: OfflineTransducerModelConfig {
                    encoder: file("encoder.int8.onnx"),
                    decoder: file("decoder.int8.onnx"),
                    joiner: file("joiner.int8.onnx"),
                },
                tokens: file("tokens.txt"),
                num_threads: THREADS,
                provider: Some("cpu".into()),
                model_type: Some("nemo_transducer".into()),
                ..Default::default()
            },
            decoding_method: Some("greedy_search".into()),
            ..Default::default()
        };
        Some(Self {
            recognizer: OfflineRecognizer::create(&config)?,
        })
    }

    /// The words in `audio` (16 kHz mono).
    fn transcribe(&self, audio: &[f32]) -> String {
        if audio.is_empty() {
            return String::new();
        }
        let audio = louder(audio);
        let stream = self.recognizer.create_stream();
        stream.accept_waveform(RATE as i32, &audio);
        self.recognizer.decode(&stream);
        stream
            .get_result()
            .map(|result| result.text.trim().to_owned())
            .unwrap_or_default()
    }
}

/// A quiet recording brought up to speaking level (a quiet microphone, or one far away): its loudest sample to
/// LOUDEST, by at most MOST_GAIN, so a silent one stays silent.
fn louder(audio: &[f32]) -> Vec<f32> {
    const LOUDEST: f32 = 0.8;
    const MOST_GAIN: f32 = 100.0;
    let peak = audio.iter().fold(0f32, |m, s| m.max(s.abs()));
    let gain = if peak > 0.0 {
        (LOUDEST / peak).clamp(1.0, MOST_GAIN)
    } else {
        1.0
    };
    audio.iter().map(|s| (s * gain).clamp(-1.0, 1.0)).collect()
}

/// A recording in progress: Windows' default microphone, 16 kHz mono 32-bit float (Windows converting), on a thread.
struct Mic {
    stop: Arc<AtomicBool>,
    level: Arc<AtomicU32>,
    thread: Option<std::thread::JoinHandle<Vec<f32>>>,
}

impl Mic {
    /// Starts recording; none when the microphone would not open.
    fn start() -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let level = Arc::new(AtomicU32::new(0));
        let (ready, opened) = channel();
        let thread = {
            let (stop, level) = (stop.clone(), level.clone());
            std::thread::Builder::new()
                .name("isle-dictation-mic".into())
                .spawn(move || record(&stop, &level, &ready))
                .ok()?
        };
        if opened.recv().unwrap_or(false) {
            Some(Self {
                stop,
                level,
                thread: Some(thread),
            })
        } else {
            let _ = thread.join();
            None
        }
    }

    /// How loud it is now, 0 to 1 (the island's level).
    fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    /// Stops recording and gives back all that was heard.
    fn stop(mut self) -> Vec<f32> {
        self.stop.store(true, Ordering::Relaxed);
        self.thread
            .take()
            .and_then(|thread| thread.join().ok())
            .unwrap_or_default()
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn record(stop: &AtomicBool, level: &AtomicU32, ready: &Sender<bool>) -> Vec<f32> {
    use windows::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient,
        IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eCapture, eConsole,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    let mut heard = Vec::new();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let open = || -> Option<(IAudioClient, IAudioCaptureClient)> {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let device = devices.GetDefaultAudioEndpoint(eCapture, eConsole).ok()?;
            let client = device.Activate::<IAudioClient>(CLSCTX_ALL, None).ok()?;
            // 32-bit float (WAVE_FORMAT_IEEE_FLOAT), Windows converting from the microphone's own: some drivers
            // hand converted 16-bit PCM over as silence.
            let format = WAVEFORMATEX {
                wFormatTag: 3,
                nChannels: 1,
                nSamplesPerSec: RATE,
                nAvgBytesPerSec: RATE * 4,
                nBlockAlign: 4,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            let flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &format, None)
                .ok()?;
            let capture = client.GetService::<IAudioCaptureClient>().ok()?;
            client.Start().ok()?;
            Some((client, capture))
        };
        match open() {
            None => {
                let _ = ready.send(false);
            }
            Some((client, capture)) => {
                let _ = ready.send(true);
                let mut chunk: Vec<f32> = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(10));
                    chunk.clear();
                    while capture.GetNextPacketSize().unwrap_or(0) > 0 {
                        let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                        if capture
                            .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                            .is_err()
                        {
                            break;
                        }
                        if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                            chunk.extend(std::iter::repeat_n(0.0, frames as usize));
                        } else {
                            chunk.extend_from_slice(std::slice::from_raw_parts(
                                data as *const f32,
                                frames as usize,
                            ));
                        }
                        let _ = capture.ReleaseBuffer(frames);
                    }
                    if chunk.is_empty() {
                        continue;
                    }
                    let rms =
                        (chunk.iter().map(|s| s * s).sum::<f32>() / chunk.len() as f32).sqrt();
                    // Speech near the microphone is about 0.05 to 0.2: the island's bar full by 0.25.
                    level.store((rms * 4.0).min(1.0).to_bits(), Ordering::Relaxed);
                    heard.extend_from_slice(&chunk);
                }
                let _ = client.Stop();
            }
        }
        level.store(0, Ordering::Relaxed);
        CoUninitialize();
    }
    heard
}

/// Reading the keyboard's state as it is now, for any app in front.
mod keys {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

    /// Real keyboard keys only (no mouse buttons, no reserved or IME codes).
    const SCAN: [std::ops::Range<u16>; 4] = [0x08..0x5E, 0x60..0x88, 0xA0..0xA6, 0xBA..0xE3];

    pub fn down(vk: u16) -> bool {
        (unsafe { GetAsyncKeyState(i32::from(vk)) } as u16 & 0x8000) != 0
    }

    pub fn combo_down(groups: &[Vec<u16>]) -> bool {
        groups.iter().all(|group| group.iter().any(|&vk| down(vk)))
    }

    /// Whether a key outside the hotkey is held (a shortcut being typed).
    pub fn other_down(allowed: &[u16]) -> bool {
        SCAN.iter()
            .cloned()
            .flatten()
            .any(|vk| !allowed.contains(&vk) && down(vk))
    }
}

/// Putting the words where the cursor is.
mod insert {
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
        GetClipboardSequenceNumber, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
        KEYEVENTF_UNICODE, SendInput, VIRTUAL_KEY,
    };
    use windows::core::w;

    /// Ctrl, Shift, Alt (generic and each side) and both Windows keys.
    const MODIFIERS: [u16; 11] = [
        0x10, 0x11, 0x12, 0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C,
    ];
    /// Clipboard formats held by a GDI handle, not memory: Windows makes them again from the rest.
    const NOT_MEMORY: [u32; 8] = [2, 3, 9, 14, 0x80, 0x82, 0x83, 0x8E];
    /// Unicode text.
    const CF_UNICODETEXT: u32 = 13;

    fn key(vk: u16, scan: u16, up: bool) -> INPUT {
        let mut flags = if up {
            KEYEVENTF_KEYUP
        } else {
            KEYBD_EVENT_FLAGS(0)
        };
        if vk == 0 {
            flags |= KEYEVENTF_UNICODE;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: scan,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        }
    }

    /// Presses the keys; false when Windows blocked some (an app run as administrator).
    fn send(inputs: &[INPUT]) -> bool {
        if inputs.is_empty() {
            return true;
        }
        let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
        sent as usize == inputs.len()
    }

    /// Presses and lets go a key no app uses, so the Windows key held now does not open Start when it is let go
    /// (Windows opens Start for the Windows key pressed and let go with nothing between).
    pub fn keep_start_closed() {
        send(&[key(0xE8, 0, false), key(0xE8, 0, true)]);
    }

    /// Waits for the modifiers to be let go (Ctrl+V must not be Ctrl+Win+V); still held after two seconds (a stuck
    /// key), they are let go for the app.
    fn wait_for_modifiers() {
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end {
            if !MODIFIERS.iter().any(|&vk| super::keys::down(vk)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let up: Vec<INPUT> = MODIFIERS
            .iter()
            .filter(|&&vk| super::keys::down(vk))
            .map(|&vk| key(vk, 0, true))
            .collect();
        send(&up);
    }

    /// The clipboard, open for `owner` while this lives; another program may hold it a moment.
    struct Open;

    impl Open {
        fn clipboard(owner: HWND) -> Option<Self> {
            for _ in 0..20 {
                if unsafe { OpenClipboard(Some(owner)) }.is_ok() {
                    return Some(Self);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            None
        }
    }

    impl Drop for Open {
        fn drop(&mut self) {
            let _ = unsafe { CloseClipboard() };
        }
    }

    /// Everything on the clipboard held in memory, format by format, to be put back.
    fn snapshot(owner: HWND) -> Vec<(u32, Vec<u8>)> {
        let Some(_open) = Open::clipboard(owner) else {
            return Vec::new();
        };
        let mut formats = Vec::new();
        let mut format = 0;
        loop {
            format = unsafe { EnumClipboardFormats(format) };
            if format == 0 {
                break;
            }
            if NOT_MEMORY.contains(&format) {
                continue;
            }
            let Ok(handle) = (unsafe { GetClipboardData(format) }) else {
                continue;
            };
            let memory = HGLOBAL(handle.0);
            unsafe {
                let size = GlobalSize(memory);
                let at = GlobalLock(memory);
                if at.is_null() || size == 0 {
                    continue;
                }
                let bytes = std::slice::from_raw_parts(at.cast::<u8>(), size).to_vec();
                let _ = GlobalUnlock(memory);
                formats.push((format, bytes));
            }
        }
        formats
    }

    /// Puts `formats` on the clipboard as `owner`; the clipboard's number after.
    fn put(owner: HWND, formats: &[(u32, Vec<u8>)]) -> Option<u32> {
        let open = Open::clipboard(owner)?;
        unsafe {
            EmptyClipboard().ok()?;
            for (format, bytes) in formats {
                let Ok(memory) = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1)) else {
                    continue;
                };
                let at = GlobalLock(memory);
                if at.is_null() {
                    let _ = GlobalFree(Some(memory));
                    continue;
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), at.cast::<u8>(), bytes.len());
                let _ = GlobalUnlock(memory);
                if SetClipboardData(*format, Some(HANDLE(memory.0))).is_err() {
                    let _ = GlobalFree(Some(memory));
                }
            }
        }
        drop(open);
        Some(unsafe { GetClipboardSequenceNumber() })
    }

    /// `text` on the clipboard, kept out of Windows' clipboard history and Isle's own.
    fn put_words(owner: HWND, text: &str) -> Option<u32> {
        let words: Vec<u8> = text
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        let (history, monitors) = unsafe {
            (
                RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory")),
                RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing")),
            )
        };
        put(
            owner,
            &[
                (CF_UNICODETEXT, words),
                (history, 0u32.to_le_bytes().to_vec()),
                (monitors, vec![0]),
            ],
        )
    }

    /// Pastes `text` with the clipboard and Ctrl+V, then puts back what was on it, unless something newer is.
    pub fn paste(owner: HWND, text: &str) -> bool {
        let before = snapshot(owner);
        wait_for_modifiers();
        let Some(ours) = put_words(owner, text) else {
            return false;
        };
        std::thread::sleep(Duration::from_millis(50));
        const VK_CONTROL: u16 = 0x11;
        const VK_V: u16 = 0x56;
        let pressed = send(&[
            key(VK_CONTROL, 0, false),
            key(VK_V, 0, false),
            key(VK_V, 0, true),
            key(VK_CONTROL, 0, true),
        ]);
        let owner = owner.0 as isize;
        std::thread::spawn(move || {
            std::thread::sleep(super::RESTORE_AFTER);
            // Copied again since: that stays.
            if unsafe { GetClipboardSequenceNumber() } != ours || before.is_empty() {
                return;
            }
            put(HWND(owner as *mut _), &before);
        });
        pressed
    }

    /// Types `text` a character at a time, never touching the clipboard.
    pub fn type_text(text: &str) -> bool {
        wait_for_modifiers();
        const VK_RETURN: u16 = 0x0D;
        for ch in text.chars() {
            let keys: Vec<INPUT> = if ch == '\n' {
                vec![key(VK_RETURN, 0, false), key(VK_RETURN, 0, true)]
            } else {
                let mut units = [0u16; 2];
                ch.encode_utf16(&mut units)
                    .iter()
                    .flat_map(|&unit| [key(0, unit, false), key(0, unit, true)])
                    .collect()
            };
            if !send(&keys) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        true
    }
}

impl App {
    /// Settings' dictation for its threads (they start the first time it is on).
    pub(super) fn dictation_settings(&mut self) {
        let config = Config {
            on: self.settings.dictation,
            key: self.settings.dictation_key.clone(),
            hands_free: self.settings.dictation_hands_free,
            insert: self.settings.dictation_insert.clone(),
            fillers: self.settings.dictation_fillers,
        };
        let hwnd = self.island.hwnd;
        self.dictation.set(config, hwnd);
    }

    /// What dictation's threads said: the island shows it as an alert, or puts it away.
    pub(super) fn dictation_message(&mut self, wparam: WPARAM) {
        let shown = self
            .dictation
            .shown
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        let level = f64::from(f32::from_bits(self.dictation.level.load(Ordering::Relaxed)));
        // A level for something else than listening: nothing to move.
        if wparam.0 == 1 && !matches!(shown, Show::Listening { .. }) {
            return;
        }
        let fresh = self.dictation.drawn.as_ref() != Some(&shown);
        let now = Instant::now();
        let wave = &mut self.dictation.wave;
        if fresh {
            *wave = [0.0; WAVE_BARS];
            self.dictation.waved = Some(now);
        }
        if self
            .dictation
            .waved
            .is_none_or(|at| now.duration_since(at) >= WAVE_STEP)
        {
            wave.rotate_left(1);
            wave[WAVE_BARS - 1] = bar(level);
            self.dictation.waved = Some(now);
        } else {
            wave[WAVE_BARS - 1] = wave[WAVE_BARS - 1].max(bar(level));
        }
        let wave = *wave;
        self.dictation.drawn = Some(shown.clone());
        let (title, subtitle, trail, millis, icon) = match shown {
            Show::Nothing => {
                if self.island.alerts.remove(KEY, "") && self.island.state == State::Alert {
                    self.island.alerts.shown = None;
                    self.alert_done();
                }
                return;
            }
            Show::Listening { hands_free } => (
                if hands_free {
                    "Listening, hands-free"
                } else {
                    "Listening\u{2026}"
                }
                .to_owned(),
                if hands_free {
                    "Press the key with Space again to type"
                } else {
                    "Let go to type"
                }
                .to_owned(),
                Trail::Wave(wave),
                10 * 60 * 1000,
                "isle-mic-symbolic",
            ),
            Show::Typing => (
                "Typing\u{2026}".to_owned(),
                String::new(),
                Trail::None,
                30 * 1000,
                "isle-text",
            ),
            Show::Typed(words) => (
                if words == 1 {
                    "Typed 1 word".to_owned()
                } else {
                    format!("Typed {words} words")
                },
                String::new(),
                Trail::None,
                DONE_MS,
                "isle-check-symbolic",
            ),
            Show::Getting(percent) => (
                "Getting dictation ready".to_owned(),
                format!("Downloading the speech model, {percent}%"),
                Trail::None,
                10 * 60 * 1000,
                "isle-mic-symbolic",
            ),
            Show::Error(said) => (
                said.to_owned(),
                String::new(),
                Trail::None,
                ERROR_MS,
                "isle-mic-symbolic",
            ),
        };
        self.post_now(Alert {
            key: KEY,
            motion: fresh.then_some(crate::motion::IconMotion::Rise),
            lead: Lead::Icon(icon),
            title,
            subtitle,
            tone: None,
            action: None,
            millis,
            page: None,
            trail,
            ..Default::default()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quiet_recording_is_brought_up_and_silence_left_alone() {
        let quiet = [0.02, -0.04, 0.01];
        let up = louder(&quiet);
        assert!((up[1] + 0.8).abs() < 1e-6);
        assert_eq!(louder(&[0.0; 4]), vec![0.0; 4]);
        // Already loud: as it was.
        assert_eq!(louder(&[0.9, -0.5]), vec![0.9, -0.5]);
    }

    /// Records two seconds from the default microphone and says what came: `cargo test -- --ignored mic_records`.
    #[test]
    #[ignore = "needs a microphone"]
    fn mic_records() {
        let mic = Mic::start().expect("the microphone opens");
        std::thread::sleep(Duration::from_secs(2));
        let heard = mic.stop();
        let peak = heard.iter().fold(0f32, |m, s| m.max(s.abs()));
        let zeros = heard.iter().filter(|s| **s == 0.0).count();
        println!("{} samples, peak {peak:.5}, zeros {zeros}", heard.len());
        assert!(heard.len() > RATE as usize, "two seconds of samples");
        assert!(peak > 0.0, "not all silence");
    }

    /// Transcribes a 16 kHz mono 16-bit WAV named by ISLE_DICTATION_WAV with the model installed.
    #[test]
    #[ignore = "needs the model and a recording"]
    fn transcribes_a_recording() {
        let path = std::env::var("ISLE_DICTATION_WAV").expect("ISLE_DICTATION_WAV");
        let bytes = std::fs::read(path).unwrap();
        let data = bytes.windows(4).position(|w| w == b"data").unwrap() + 8;
        let audio: Vec<f32> = bytes[data..]
            .chunks_exact(2)
            .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0 * 0.05)
            .collect();
        let dir = std::env::var("ISLE_DICTATION_MODEL").expect("ISLE_DICTATION_MODEL");
        let engine = Engine::load(Path::new(&dir)).expect("the model loads");
        let text = engine.transcribe(&audio);
        println!("heard: {text}");
        assert!(text.to_lowercase().contains("ship"), "{text}");
    }
}
