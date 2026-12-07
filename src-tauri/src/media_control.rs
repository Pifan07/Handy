//! Pauses media playback (e.g. a YouTube video) while recording and resumes
//! it afterwards. Based on the approach in cjpais/Handy#1028; Windows and
//! Linux have a backend, other platforms do nothing.

use crate::managers::audio::AudioRecordingManager;
use crate::settings::get_settings;
use log::{debug, info, warn};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Manager};

/// How long to wait for the OS media service. It can stop answering (seen with
/// Windows' media session manager after long uptimes); waiting forever would
/// leave a stuck thread behind on every recording.
const BACKEND_TIMEOUT: Duration = Duration::from_secs(2);

/// A media session Handy paused: its source app id plus the current title, so
/// that another tab of the same browser that the user paused is not resumed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PausedSession {
    pub source_app_id: String,
    pub title: String,
}

trait MediaControlBackend: Send + Sync {
    fn pause_all(&self) -> Result<Vec<PausedSession>, String>;
    fn resume(&self, sessions: &[PausedSession]) -> Result<(), String>;
}

#[derive(Default)]
struct SessionState {
    generation: u64,
    pause_in_flight: bool,
    paused: Vec<PausedSession>,
    /// Set when the recording ended while a pause was still in flight, so the
    /// pause thread resumes whatever it paused once its result arrives.
    resume_when_pause_lands: bool,
}

pub struct MediaControlManager {
    state: Mutex<SessionState>,
    backend: Arc<dyn MediaControlBackend>,
    /// True while a backend call is running, including one that timed out and
    /// still hangs, so a wedged media service costs at most one thread.
    backend_busy: Arc<AtomicBool>,
    timeout: Duration,
}

impl MediaControlManager {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(SessionState::default()),
            backend: Arc::new(PlatformBackend),
            backend_busy: Arc::new(AtomicBool::new(false)),
            timeout: BACKEND_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_backend(backend: Arc<dyn MediaControlBackend>, timeout: Duration) -> Self {
        Self {
            state: Mutex::new(SessionState::default()),
            backend,
            backend_busy: Arc::new(AtomicBool::new(false)),
            timeout,
        }
    }

    /// Runs a backend call on its own thread and waits at most `timeout`.
    /// If the call answers only after we gave up, `abandoned` gets its result,
    /// e.g. to resume media that a late pause did stop after all.
    fn run_backend<T, Op, Abandoned>(&self, op: Op, abandoned: Abandoned) -> Result<T, String>
    where
        T: Send + 'static,
        Op: FnOnce(&dyn MediaControlBackend) -> Result<T, String> + Send + 'static,
        Abandoned: FnOnce(&dyn MediaControlBackend, T) + Send + 'static,
    {
        if self.backend_busy.swap(true, Ordering::AcqRel) {
            return Err("the media service has not answered an earlier request yet".into());
        }

        let backend = Arc::clone(&self.backend);
        let busy = Arc::clone(&self.backend_busy);
        let (tx, rx) = mpsc::channel();
        // The sender sits behind a lock so that a result arriving right as we
        // give up is either received below or handed to `abandoned`, never lost.
        let slot = Arc::new(Mutex::new(Some(tx)));
        let thread_slot = Arc::clone(&slot);
        std::thread::spawn(move || {
            let result = op(backend.as_ref());
            // Free the backend before handing the result over, so the caller
            // can make its next call (e.g. resume a stale pause) right away.
            busy.store(false, Ordering::Release);
            let late = {
                let guard = thread_slot.lock().unwrap();
                match guard.as_ref() {
                    Some(tx) => {
                        let _ = tx.send(result);
                        None
                    }
                    None => Some(result),
                }
            };
            if let Some(Ok(value)) = late {
                abandoned(backend.as_ref(), value);
            }
        });

        match rx.recv_timeout(self.timeout) {
            Ok(result) => result,
            Err(_) => {
                slot.lock().unwrap().take();
                if let Ok(result) = rx.try_recv() {
                    return result;
                }
                Err(format!(
                    "the media service did not answer within {} ms",
                    self.timeout.as_millis()
                ))
            }
        }
    }

    /// Pauses everything that is playing, if enabled and still recording.
    pub fn pause_for_recording(&self, app: &AppHandle) {
        let enabled = get_settings(app).pause_while_recording;
        let recording_active = app
            .try_state::<Arc<AudioRecordingManager>>()
            .map(|rm| rm.is_recording())
            .unwrap_or(false);
        self.pause_inner(enabled, recording_active);
    }

    /// Resumes whatever Handy paused for the recording that just ended.
    pub fn resume_after_recording(&self) {
        self.resume_inner();
    }

    fn pause_inner(&self, enabled: bool, recording_active: bool) {
        if !enabled || !recording_active {
            return;
        }

        let generation = {
            let mut state = self.state.lock().unwrap();
            if state.pause_in_flight || !state.paused.is_empty() {
                return;
            }
            state.generation = state.generation.wrapping_add(1);
            state.pause_in_flight = true;
            state.resume_when_pause_lands = false;
            state.generation
        };

        // A pause that lands after the timeout was not recorded as paused, so
        // undo it right away instead of leaving the video stopped.
        let result = self.run_backend(
            |backend| backend.pause_all(),
            |backend, late: Vec<PausedSession>| {
                if !late.is_empty() {
                    warn!("Media pause answered after the timeout; resuming it again");
                    let _ = backend.resume(&late);
                }
            },
        );
        let mut state = self.state.lock().unwrap();

        if state.generation != generation {
            // The recording ended while we were pausing.
            let resume = state.resume_when_pause_lands;
            state.resume_when_pause_lands = false;
            drop(state);
            if let (true, Ok(sessions)) = (resume, result) {
                if !sessions.is_empty() {
                    if let Err(err) = self.resume_sessions(sessions) {
                        warn!("Failed to resume media after a stale pause: {err}");
                    }
                }
            }
            return;
        }

        state.pause_in_flight = false;
        match result {
            Ok(sessions) if sessions.is_empty() => debug!("No media playing to pause"),
            Ok(sessions) => {
                info!("Paused {} media session(s) for recording", sessions.len());
                state.paused = sessions;
            }
            Err(err) => warn!("Failed to pause media for recording: {err}"),
        }
    }

    fn resume_inner(&self) {
        let paused = {
            let mut state = self.state.lock().unwrap();
            state.generation = state.generation.wrapping_add(1);
            state.resume_when_pause_lands = state.pause_in_flight;
            state.pause_in_flight = false;
            std::mem::take(&mut state.paused)
        };

        if paused.is_empty() {
            return;
        }

        let count = paused.len();
        match self.resume_sessions(paused) {
            Ok(()) => info!("Resumed {count} media session(s) after recording"),
            Err(err) => warn!("Failed to resume media after recording: {err}"),
        }
    }

    fn resume_sessions(&self, sessions: Vec<PausedSession>) -> Result<(), String> {
        // A resume that lands late has already done its job; nothing to undo.
        self.run_backend(move |backend| backend.resume(&sessions), |_, ()| {})
    }
}

impl Default for MediaControlManager {
    fn default() -> Self {
        Self::new()
    }
}

struct PlatformBackend;

#[cfg(target_os = "windows")]
impl MediaControlBackend for PlatformBackend {
    fn pause_all(&self) -> Result<Vec<PausedSession>, String> {
        windows_backend::pause_all_playing()
    }

    fn resume(&self, sessions: &[PausedSession]) -> Result<(), String> {
        windows_backend::resume(sessions)
    }
}

#[cfg(target_os = "linux")]
impl MediaControlBackend for PlatformBackend {
    fn pause_all(&self) -> Result<Vec<PausedSession>, String> {
        linux_backend::pause_all_playing()
    }

    fn resume(&self, sessions: &[PausedSession]) -> Result<(), String> {
        linux_backend::resume(sessions)
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
impl MediaControlBackend for PlatformBackend {
    fn pause_all(&self) -> Result<Vec<PausedSession>, String> {
        Ok(Vec::new())
    }

    fn resume(&self, _sessions: &[PausedSession]) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(target_os = "windows")]
mod windows_backend {
    use super::PausedSession;
    use windows::core::HRESULT;
    use windows::Media::Control::{
        GlobalSystemMediaTransportControlsSession as Session,
        GlobalSystemMediaTransportControlsSessionManager as SessionManager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
    };
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

    struct WinRtGuard {
        uninitialize: bool,
    }

    impl WinRtGuard {
        fn initialize() -> Result<Self, String> {
            match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
                Ok(()) => Ok(Self { uninitialize: true }),
                Err(err) if err.code() == RPC_E_CHANGED_MODE => Ok(Self {
                    uninitialize: false,
                }),
                Err(err) => Err(format!("Failed to initialize WinRT: {err}")),
            }
        }
    }

    impl Drop for WinRtGuard {
        fn drop(&mut self) {
            if self.uninitialize {
                unsafe { RoUninitialize() };
            }
        }
    }

    pub fn pause_all_playing() -> Result<Vec<PausedSession>, String> {
        let _guard = WinRtGuard::initialize()?;
        let mut paused = Vec::new();

        for session in sessions()? {
            if status(&session) != Some(PlaybackStatus::Playing) {
                continue;
            }
            let pause_enabled = session
                .GetPlaybackInfo()
                .and_then(|info| info.Controls())
                .and_then(|controls| controls.IsPauseEnabled())
                .unwrap_or(false);
            if !pause_enabled {
                continue;
            }
            let Some(key) = key(&session) else {
                continue;
            };
            let did_pause = session
                .TryPauseAsync()
                .and_then(|op| op.get())
                .unwrap_or(false);
            if did_pause {
                paused.push(key);
            }
        }

        Ok(paused)
    }

    pub fn resume(paused: &[PausedSession]) -> Result<(), String> {
        let _guard = WinRtGuard::initialize()?;

        for session in sessions()? {
            // Only resume sessions that are still paused: one the user started
            // again in the meantime must not be touched.
            if status(&session) != Some(PlaybackStatus::Paused) {
                continue;
            }
            let Some(key) = key(&session) else {
                continue;
            };
            if !paused.contains(&key) {
                continue;
            }
            let _ = session.TryPlayAsync().and_then(|op| op.get());
        }

        Ok(())
    }

    fn sessions() -> Result<Vec<Session>, String> {
        let manager = SessionManager::RequestAsync()
            .and_then(|op| op.get())
            .map_err(|err| format!("Failed to get the Windows media session manager: {err}"))?;
        let list = match manager.GetSessions() {
            Ok(list) => list,
            Err(err) if session_missing(err.code()) => return Ok(Vec::new()),
            Err(err) => return Err(format!("Failed to list Windows media sessions: {err}")),
        };
        let count = list.Size().unwrap_or(0);
        Ok((0..count).filter_map(|i| list.GetAt(i).ok()).collect())
    }

    fn status(session: &Session) -> Option<PlaybackStatus> {
        session
            .GetPlaybackInfo()
            .and_then(|info| info.PlaybackStatus())
            .ok()
    }

    fn key(session: &Session) -> Option<PausedSession> {
        let source_app_id = session.SourceAppUserModelId().ok()?.to_string();
        let title = session
            .TryGetMediaPropertiesAsync()
            .and_then(|op| op.get())
            .and_then(|props| props.Title())
            .map(|title| title.to_string())
            .unwrap_or_default();
        Some(PausedSession {
            source_app_id,
            title,
        })
    }

    fn session_missing(code: HRESULT) -> bool {
        code == HRESULT(0x80070490u32 as i32) || code == HRESULT(0x80004005u32 as i32)
    }
}

/// Linux backend over MPRIS, the D-Bus interface browsers and media players
/// expose. Uses the `gdbus` CLI (part of GLib, present on GNOME, KDE, Mint,
/// etc.) like the mute code uses wpctl/pactl, so no D-Bus crate is needed.
#[cfg(target_os = "linux")]
mod linux_backend {
    use super::PausedSession;
    use std::process::Command;

    const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
    const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
    const PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";

    pub fn pause_all_playing() -> Result<Vec<PausedSession>, String> {
        let mut paused = Vec::new();
        for name in players()? {
            if status(&name).as_deref() != Some("Playing") {
                continue;
            }
            let title = title(&name);
            if call(&name, &format!("{PLAYER_IFACE}.Pause"), &[]).is_some() {
                paused.push(PausedSession {
                    source_app_id: name,
                    title,
                });
            }
        }
        Ok(paused)
    }

    pub fn resume(paused: &[PausedSession]) -> Result<(), String> {
        for session in paused {
            let name = &session.source_app_id;
            // Leave the player alone if the user already started it again or
            // switched to something else in the meantime.
            if status(name).as_deref() != Some("Paused") || title(name) != session.title {
                continue;
            }
            let _ = call(name, &format!("{PLAYER_IFACE}.Play"), &[]);
        }
        Ok(())
    }

    fn players() -> Result<Vec<String>, String> {
        let output = gdbus(&[
            "--dest",
            "org.freedesktop.DBus",
            "--object-path",
            "/org/freedesktop/DBus",
            "--method",
            "org.freedesktop.DBus.ListNames",
        ])
        .ok_or_else(|| "Failed to list D-Bus names (is gdbus installed?)".to_string())?;
        Ok(quoted_strings(&output)
            .into_iter()
            .filter(|name| name.starts_with(MPRIS_PREFIX))
            .collect())
    }

    fn status(name: &str) -> Option<String> {
        let output = get_property(name, "PlaybackStatus")?;
        quoted_strings(&output).into_iter().next()
    }

    fn title(name: &str) -> String {
        get_property(name, "Metadata")
            .and_then(|output| metadata_title(&output))
            .unwrap_or_default()
    }

    fn get_property(name: &str, property: &str) -> Option<String> {
        call(
            name,
            "org.freedesktop.DBus.Properties.Get",
            &[PLAYER_IFACE, property],
        )
    }

    fn call(name: &str, method: &str, args: &[&str]) -> Option<String> {
        let mut gdbus_args = vec![
            "--dest",
            name,
            "--object-path",
            MPRIS_PATH,
            "--method",
            method,
        ];
        gdbus_args.extend_from_slice(args);
        gdbus(&gdbus_args)
    }

    fn gdbus(args: &[&str]) -> Option<String> {
        let output = Command::new("gdbus")
            .args(["call", "--session", "--timeout", "2"])
            .args(args)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Returns every quoted string in gdbus' GVariant text output. Strings are
    /// printed in single quotes, or double quotes if they contain one.
    fn quoted_strings(text: &str) -> Vec<String> {
        let mut strings = Vec::new();
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            if c != '\'' && c != '"' {
                continue;
            }
            let mut value = String::new();
            while let Some(next) = chars.next() {
                match next {
                    '\\' => {
                        if let Some(escaped) = chars.next() {
                            value.push(escaped);
                        }
                    }
                    q if q == c => break,
                    other => value.push(other),
                }
            }
            strings.push(value);
        }
        strings
    }

    fn metadata_title(metadata: &str) -> Option<String> {
        let strings = quoted_strings(metadata);
        let index = strings.iter().position(|s| s == "xesam:title")?;
        strings.get(index + 1).cloned()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parses_player_names() {
            let output = "(['org.freedesktop.DBus', ':1.42', 'org.mpris.MediaPlayer2.firefox.instance_1_23', 'org.mpris.MediaPlayer2.spotify'],)\n";
            let names: Vec<String> = quoted_strings(output)
                .into_iter()
                .filter(|n| n.starts_with(MPRIS_PREFIX))
                .collect();
            assert_eq!(
                names,
                vec![
                    "org.mpris.MediaPlayer2.firefox.instance_1_23",
                    "org.mpris.MediaPlayer2.spotify"
                ]
            );
        }

        #[test]
        fn parses_status_and_title() {
            assert_eq!(quoted_strings("(<'Playing'>,)\n"), vec!["Playing"]);
            let metadata = "(<{'mpris:trackid': <objectpath '/org/mpris/MediaPlayer2/firefox'>, 'xesam:title': <\"It's a video\">, 'xesam:artist': <['Someone']>}>,)\n";
            assert_eq!(metadata_title(metadata).as_deref(), Some("It's a video"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct TestBackend {
        pause_calls: AtomicUsize,
        resume_calls: AtomicUsize,
        pause_result: Vec<PausedSession>,
        pause_delay: Option<Duration>,
    }

    impl TestBackend {
        fn new(pause_result: Vec<PausedSession>, pause_delay: Option<Duration>) -> Arc<Self> {
            Arc::new(Self {
                pause_calls: AtomicUsize::new(0),
                resume_calls: AtomicUsize::new(0),
                pause_result,
                pause_delay,
            })
        }
    }

    impl MediaControlBackend for TestBackend {
        fn pause_all(&self) -> Result<Vec<PausedSession>, String> {
            self.pause_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(delay) = self.pause_delay {
                std::thread::sleep(delay);
            }
            Ok(self.pause_result.clone())
        }

        fn resume(&self, _sessions: &[PausedSession]) -> Result<(), String> {
            self.resume_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn video() -> Vec<PausedSession> {
        vec![PausedSession {
            source_app_id: "chrome".into(),
            title: "Video".into(),
        }]
    }

    #[test]
    fn disabled_or_not_recording_does_nothing() {
        let backend = TestBackend::new(video(), None);
        let manager = MediaControlManager::with_backend(backend.clone(), Duration::from_secs(2));
        manager.pause_inner(false, true);
        manager.pause_inner(true, false);
        assert_eq!(backend.pause_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn pauses_once_and_resumes_once() {
        let backend = TestBackend::new(video(), None);
        let manager = MediaControlManager::with_backend(backend.clone(), Duration::from_secs(2));
        manager.pause_inner(true, true);
        manager.pause_inner(true, true);
        manager.resume_inner();
        manager.resume_inner();
        assert_eq!(backend.pause_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.resume_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn nothing_paused_means_nothing_resumed() {
        let backend = TestBackend::new(Vec::new(), None);
        let manager = MediaControlManager::with_backend(backend.clone(), Duration::from_secs(2));
        manager.pause_inner(true, true);
        manager.resume_inner();
        assert_eq!(backend.resume_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn pause_that_lands_after_stop_is_resumed() {
        let backend = TestBackend::new(video(), Some(Duration::from_millis(100)));
        let manager = Arc::new(MediaControlManager::with_backend(
            backend.clone(),
            Duration::from_secs(2),
        ));
        let pausing = Arc::clone(&manager);
        let handle = std::thread::spawn(move || pausing.pause_inner(true, true));
        while backend.pause_calls.load(Ordering::SeqCst) == 0 {
            std::thread::yield_now();
        }
        manager.resume_inner();
        handle.join().unwrap();
        manager.resume_inner();
        assert_eq!(backend.resume_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn pause_that_times_out_is_undone_when_it_lands() {
        let backend = TestBackend::new(video(), Some(Duration::from_millis(300)));
        let manager =
            MediaControlManager::with_backend(backend.clone(), Duration::from_millis(50));
        manager.pause_inner(true, true);
        // Gave up waiting: nothing is recorded as paused, so stop resumes nothing.
        manager.resume_inner();
        assert_eq!(backend.resume_calls.load(Ordering::SeqCst), 0);
        // The late pause is undone by the backend thread itself.
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(backend.resume_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn hanging_backend_is_not_called_again_until_it_answers() {
        let backend = TestBackend::new(video(), Some(Duration::from_millis(500)));
        let manager =
            MediaControlManager::with_backend(backend.clone(), Duration::from_millis(50));
        manager.pause_inner(true, true);
        manager.resume_inner();
        manager.pause_inner(true, true);
        assert_eq!(backend.pause_calls.load(Ordering::SeqCst), 1);
        std::thread::sleep(Duration::from_millis(800));
        manager.resume_inner();
        manager.pause_inner(true, true);
        assert_eq!(backend.pause_calls.load(Ordering::SeqCst), 2);
    }
}
