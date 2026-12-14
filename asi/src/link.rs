//! Control Yandex Music through its Windows media session while the game's radio
//! plays our station and gameplay is active, including an audible car the player
//! just left. Once the game's receiver goes quiet, the link pauses the player
//! and restores desktop volume.
use crate::game::*;
use crate::pad::Action;
use crate::{log, songs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows_future::IAsyncOperation;
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

static STOP: AtomicBool = AtomicBool::new(false);
/// pause_on_start: only a Yandex Music seen playing this soon after the link starts (the world just loaded) is paused.
const START_CHECK: Duration = Duration::from_secs(15);
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

pub fn wake() {
    if let Ok(thread) = THREAD.lock() {
        if let Some(thread) = thread.as_ref() { thread.thread().unpark(); }
    }
}

pub fn start() {
    let mut t = match THREAD.lock() { Ok(t) => t, Err(_) => return };
    if t.is_some() { return; }
    STOP.store(false, Ordering::SeqCst);
    match std::thread::Builder::new().name("vi_radio link".into()).spawn(run) {
        Ok(h) => { *t = Some(h); log("link: thread started"); }
        Err(e) => log(&format!("link: thread spawn failed: {e}")),
    }
}

/// Stop the DLL's threads before an unload: the start-up thread (it may still be waiting for the game, see
/// lib.rs wait_ready), the beat thread (beat.rs) and the link thread; waits up to 10 s / 5 s. 0 = both gone, 1 = something still runs (do not
/// unload then).
#[no_mangle]
pub unsafe extern "system" fn vi_link_stop(_: *const u64) -> u32 {
    crate::QUIT.store(true, Ordering::SeqCst);
    let t0 = Instant::now();
    while crate::RUNNING.load(Ordering::SeqCst) {
        if t0.elapsed() > Duration::from_secs(10) { log("link: start-up thread did not stop within 10 s"); return 1; }
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(100)); // its last instructions after clearing RUNNING
    if !crate::files::stop() { return 1; }
    if !crate::pad::stop() { return 1; }
    STOP.store(true, Ordering::SeqCst);
    // the link thread stops pad + files again on its way out (it may have started them); one that timed out there is
    // handed back and still runs: then no unload. Checked after the link thread is gone, here and on a retry
    let children = || if crate::beat::stop() && crate::pad::stop() && crate::files::stop() { 0 } else { 1 };
    let h = match THREAD.lock() { Ok(mut t) => t.take(), Err(_) => return 1 };
    let Some(h) = h else { return children() };
    use std::os::windows::io::AsRawHandle;
    if WaitForSingleObject(h.as_raw_handle() as _, 5000) != WAIT_OBJECT_0 {
        log("link: thread did not stop within 5 s");
        if let Ok(mut t) = THREAD.lock() { *t = Some(h); }
        return 1;
    }
    let _ = h.join();
    log("link: thread stopped");
    children()
}

/// DllMain detach: by now the thread must be gone (inject.py unload calls vi_link_stop first).
pub fn on_detach() {
    STOP.store(true, Ordering::SeqCst);
    if let Ok(t) = THREAD.try_lock() {
        if t.is_some() { log("link: WARNING: unloading while the link thread runs (vi_link_stop was not called)"); }
    }
}

fn status_name(s: Status) -> &'static str {
    match s.0 { 0 => "closed", 1 => "opened", 2 => "changing", 3 => "stopped", 4 => "playing", 5 => "paused", _ => "?" }
}

struct Link {
    vol: crate::inject::PlayerVolume,
    car: CarRadio,
    last_stats: Instant,
    last_want: bool,
    last_playing: bool,
    mgr: Option<Manager>,
    next_mgr_try: Instant,
    ours_playing: bool,      // Yandex Music was playing for our station (only then do we pause it when the player leaves)
    last_state: String,
    last_song: (String, String),
    last_err: String,
    last_early: u32,
    last_carrier: u32,
    last_sid: u32,
    pause_on_start: bool,           // yandex_radio.toml, default true
    start_check: Option<Instant>,   // pause_on_start: the one look at Yandex Music at game start is still due (until then)
    loud: crate::loud::Loud,        // local files at the loudness of streamed songs
    art: crate::art::Art,           // the album cover as the wheel icon (yandex_radio.toml album_art, default off)
    pending_skips: Vec<(Instant, &'static str, IAsyncOperation<bool>)>,
}

fn run() {
    // Core Audio (inject.rs, Yandex Music's session volume) needs COM on this thread; WinRT works in the same MTA
    unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
    let toml = std::fs::read_to_string(crate::our_dir().join("yandex_radio.toml")).unwrap_or_default();
    crate::inject::load_station_level();
    let loud = crate::loud::Loud::new(false, -14.0);
    let mut l = Link { vol: crate::inject::PlayerVolume::new(), car: CarRadio::default(),
                       last_stats: Instant::now(), last_want: false,
                       last_playing: false, mgr: None, next_mgr_try: Instant::now(), ours_playing: false, last_state: String::new(),
                       last_song: (String::new(), String::new()), last_err: String::new(),
                       last_early: 0,
                       last_carrier: f32::NAN.to_bits(), last_sid: 0x10000, pause_on_start: true, start_check: None,
                       loud,
                       art: crate::art::Art::new(toml_bool(&toml, "album_art").unwrap_or(false)),
                       pending_skips: Vec::new() };
    if l.loud.is_on() { crate::files::start(l.loud.file_keys()); } // local files measured before they play
    l.pause_on_start = toml_bool(&toml, "pause_on_start").unwrap_or(true);
    if l.pause_on_start { l.start_check = Some(Instant::now() + START_CHECK); } else { log("link: pause_on_start = false: Yandex Music playing outside the game is left alone"); }
    crate::pad::start(
        toml_bool(&toml, "controller_skip").unwrap_or(true),
        toml_bool(&toml, "keyboard_skip").unwrap_or(true),
        toml_bool(&toml, "keyboard_volume").unwrap_or(true),
    );
    l.refresh_wheel();
    while !STOP.load(Ordering::SeqCst) {
        if let Err(e) = l.tick() {
            let s = format!("{e}");
            if s != l.last_err { log(&format!("link: media session error: {s}")); l.last_err = s; }
            l.mgr = None; // ask for the manager again
        }
        // Check for a station or pause change between slower media-session polls.
        for _ in 0..5 {
            if STOP.load(Ordering::SeqCst) { break; }
            std::thread::park_timeout(Duration::from_millis(50));
            #[cfg(feature = "dev")] crate::rec::drain();
            if l.radio_state().0 != l.last_want || l.art.due() || crate::pad::pending() || !l.pending_skips.is_empty() { break; }
        }
    }
    crate::beat::set_requested(false);
    // Pause the station before restoring the desktop volume on unload.
    if l.ours_playing {
        if let Err(e) = l.pause_player() { log(&format!("link: pause on exit failed: {e}")); }
    }
    #[cfg(feature = "dev")] crate::rec::shutdown();
    // vi_link_stop stopped these before this thread, but this thread may have started them after that (its own
    // start-up above, still running when the unload came); vi_link_stop waits for this thread, so for them too
    crate::pad::stop();
    crate::files::stop();
    l.loud.file_measured(crate::files::take_done()); // the scan stopped before this thread (vi_link_stop)
    l.loud.finish();
    l.mgr = None;
    l.vol.shutdown();
    drop(l);
    unsafe { windows::Win32::System::Com::CoUninitialize(); }
}

fn station_wants_audio(clone: usize, current: usize, on: bool, paused: bool) -> bool {
    clone != 0 && current == clone && on && !paused
}

#[derive(Default)]
struct RadioSample {
    selected: bool,
    other: bool,
    on: bool,
    paused: bool,
    in_car: bool,
}

const AUDIBLE_GAP: Duration = Duration::from_millis(600);
const CAR_MEMORY: Duration = Duration::from_secs(5);

/// After leaving a car, the driver's radio fields no longer describe its
/// receiver. Follow the station's mixer callbacks, but only after the player
/// actually listened to it in a vehicle.
#[derive(Default)]
struct CarRadio {
    radio_object: usize,
    last_audio: Option<Instant>,
    last_hits: u64,
    was_in_car: bool,
    last_world_audio: Option<Instant>,
    world_playing: bool,
}

impl CarRadio {
    fn wants_audio(&mut self, radio: RadioSample, hits: u64, now: Instant) -> bool {
        let fresh_audio = hits != self.last_hits;
        self.last_hits = hits;
        let car_wants_audio = self.car_wants_audio(&radio, fresh_audio, now);
        if car_wants_audio || radio.in_car || radio.paused || radio.other {
            self.last_world_audio = None;
            self.world_playing = false;
            return car_wants_audio;
        }

        // Headphones and standalone radios can play the station without updating
        // the vehicle radio fields. Require successive mixer activity so the
        // last block from a receiver that just switched off doesn't start capture.
        let recently_playing = self.last_world_audio.is_some_and(|at| now.duration_since(at) < AUDIBLE_GAP);
        self.world_playing = recently_playing && (self.world_playing || fresh_audio);
        if fresh_audio { self.last_world_audio = Some(now); }
        self.world_playing
    }

    fn car_wants_audio(&mut self, radio: &RadioSample, fresh_audio: bool, now: Instant) -> bool {
        if radio.paused {
            // While the game is frozen the audio callbacks go quiet. Preserve the
            // car association so it can resume as soon as the mixer wakes up.
            if self.last_audio.is_some() { self.last_audio = Some(now); }
            return false;
        }

        let just_left = self.was_in_car && !radio.in_car;
        self.was_in_car = radio.in_car;
        if radio.selected {
            self.last_audio = radio.in_car.then_some(now);
            return true;
        }
        if radio.in_car {
            // Off and retune stop immediately inside the car. An emitter can
            // briefly have no station while stepping out; keep only the claim.
            if !radio.on || radio.other
                || self.last_audio.is_some_and(|at| now.duration_since(at) >= AUDIBLE_GAP)
            {
                self.last_audio = None;
            }
            return false;
        }
        if radio.other && !just_left {
            self.last_audio = None;
            return false;
        }
        let Some(last_audio) = self.last_audio else { return false; };
        if now.duration_since(last_audio) >= CAR_MEMORY {
            self.last_audio = None;
            return false;
        }
        if fresh_audio { self.last_audio = Some(now); }
        fresh_audio || now.duration_since(last_audio) < AUDIBLE_GAP
    }
}

impl Link {
    fn radio_state(&mut self) -> (bool, bool, bool) {
        let image = crate::image_base();
        let r = if image == 0 { 0 } else { radio_object(image) };
        if r != self.car.radio_object {
            self.car = CarRadio { radio_object: r, ..CarRadio::default() };
        }
        if r == 0 { return (false, false, false); }
        let paused = crate::game::paused(image);
        let on = radio_on(r);
        let current = if on && !paused { unsafe { player_station(image, r) } } else { 0 };
        let clone = crate::setup::CLONE.load(Ordering::Relaxed);
        let sample = RadioSample {
            selected: station_wants_audio(clone, current, on, paused),
            other: on && current != 0 && current != clone,
            on,
            paused,
            in_car: in_vehicle(r),
        };
        let hits = crate::inject::HITS.load(Ordering::Relaxed);
        let want = self.car.wants_audio(sample, hits, Instant::now());
        (want, on, paused)
    }

    /// Publish metadata before artwork or accessibility lookups can stall this tick; enrich artists later.
    fn publish_song(&mut self, title: &str, artist: &str) {
        let song = (title.to_owned(), artist.to_owned());
        if song != self.last_song {
            log(&format!("link: song text -> {} / {}", song.0, song.1));
            self.last_song = song;
            self.refresh_wheel();
        }
    }

    fn refresh_wheel(&self) {
        let (title, artist) = &self.last_song;
        let track = if artist.is_empty() { title.clone() } else { format!("{title} — {artist}") };
        let volume = format!("{}%  ·  Ctrl+↓ тише  ·  Ctrl+↑ громче", crate::inject::station_level());
        unsafe { songs::set_song(&track, &volume); }
    }

    fn pause_player(&mut self) -> windows::core::Result<()> {
        let mgr = match self.mgr.take() { Some(m) => m, None => Manager::RequestAsync()?.join()? };
        let sessions = mgr.GetSessions()?;
        for i in 0..sessions.Size()? {
            let s = sessions.GetAt(i)?;
            if crate::player::is_session(&s) {
                s.TryPauseAsync()?.join()?;
                self.ours_playing = false;
                log("link: Yandex Music paused (unload)");
                break;
            }
        }
        Ok(())
    }

    fn state(&mut self, s: String) {
        if s != self.last_state { log(&format!("link: {s}")); self.last_state = s; }
    }

    fn tick(&mut self) -> windows::core::Result<()> {
        self.pending_skips.retain(|(sent, what, op)| {
            match op.Status() {
                Ok(status) if status.0 == 0 && sent.elapsed() < Duration::from_secs(2) => return true,
                Ok(status) if status.0 == 0 => {
                    log(&format!("link: {what}: no answer from Yandex Music within 2 s"));
                }
                Ok(_) => match op.GetResults() {
                    Ok(true) => log(&format!("link: {what} accepted after {} ms", sent.elapsed().as_millis())),
                    Ok(false) => log(&format!("link: {what}: Yandex Music refused")),
                    Err(e) => log(&format!("link: {what} failed: {e}")),
                },
                Err(e) => log(&format!("link: {what} failed: {e}")),
            }
            false
        });
        let (want, on, paused) = self.radio_state();
        let installed = crate::inject::installed();
        crate::beat::set_requested(want && installed);
        let mut skips = crate::pad::take();
        let mut volume_changed = false;
        skips.retain(|&(_, action)| {
            let step = match action {
                Action::VolumeUp => 5,
                Action::VolumeDown => -5,
                Action::Next | Action::Previous => return true,
            };
            if want { volume_changed |= crate::inject::adjust_station_level(step); }
            false
        });
        if volume_changed { self.refresh_wheel(); }
        self.last_want = want;
        if !want { crate::dance::MUSIC.store(false, Ordering::Relaxed); }
        // Keep desktop output audible until the capture stream is ready. Off always stops feeding.
        self.vol.tick(want && installed && crate::beat::available(), self.last_playing);
        self.loud.file_measured(crate::files::take_done()); // local files measured from their files (files.rs)
        let early = songs::EARLY.load(Ordering::Relaxed);
        if early != self.last_early {
            log(&format!("songs: {} retune frame(s) given our text (emitter state {}), {early} in all",
                early.wrapping_sub(self.last_early), songs::EARLY_STATE.load(Ordering::Relaxed)));
            self.last_early = early;
        }
        let sid = crate::inject::sound_id();
        if sid != self.last_sid {
            if sid <= 0xffff && self.last_sid <= 0xffff { log(&format!("inject: station sound id {:#x} -> {sid:#x}", self.last_sid)); }
            self.last_sid = sid;
        }
        let cdb = crate::inject::carrier_db();
        if crate::inject::feeding() && !cdb.is_nan() && cdb.to_bits() != self.last_carrier {
            self.last_carrier = cdb.to_bits();
            log(&format!("inject: carrier song headroom {cdb:+.2} dB, our audio raised by it"));
        }
        if let Some(s) = crate::inject::take_overlap() { log(&format!("inject: {s}")); }
        if crate::inject::feeding() && self.last_stats.elapsed() >= Duration::from_secs(30) {
            self.last_stats = Instant::now();
            log(&format!("inject: {}", crate::inject::stats()));
        }
        if !want && !self.ours_playing && self.start_check.is_none() {
            self.last_playing = false;
            self.state(format!("ours=false radio_on={on} game_paused={paused} (idle)"));
            return Ok(());
        }
        if self.mgr.is_none() {
            if Instant::now() < self.next_mgr_try { return Ok(()); }
            self.next_mgr_try = Instant::now() + Duration::from_secs(5);
            self.mgr = Some(Manager::RequestAsync()?.join()?);
        }
        let Some(mgr) = self.mgr.as_ref() else { return Ok(()) };
        let sessions = mgr.GetSessions()?;
        let mut player: Option<Session> = None;
        for i in 0..sessions.Size()? {
            let s = sessions.GetAt(i)?;
            if crate::player::is_session(&s) {
                player = Some(s); break;
            }
        }
        let Some(s) = player else {
            if !skips.is_empty() { log("pad: skip ignored (Yandex Music is not running)"); }
            self.start_check = None; // not running when the game started: nothing to pause
            crate::dance::MUSIC.store(false, Ordering::Relaxed);
            self.state(format!("ours={want} radio_on={on} yandex=not running"));
            return Ok(());
        };
        let status = s.GetPlaybackInfo()?.PlaybackStatus()?;
        let mut playing = status == Status::Playing;
        // game start (pause_on_start): Yandex Music playing on the PC is paused once. The first look at its play state
        // decides (before anything else here can fail); a failed or refused pause is tried again until the deadline.
        if let Some(until) = self.start_check {
            if !playing || want {
                self.start_check = None;
            } else if Instant::now() >= until {
                self.start_check = None;
                log("link: Yandex Music was playing when the game started and could not be paused");
            } else if s.TryPauseAsync()?.join()? {
                self.start_check = None;
                playing = false;
                log("link: Yandex Music was playing when the game started: paused (pause_on_start = false in yandex_radio.toml keeps it playing)");
            }
        }
        // controller skip (pad.rs): only while our station plays (Yandex Music playing for anything else is not ours to skip)
        self.last_playing = playing;
        let mut sent = false;
        for (at, k) in skips {
            let what = if k == Action::Next { "next song" } else { "previous song" };
            // checked right before each skip: the calls above (or an earlier skip) take time, the player can tune away
            if !crate::pad::fresh(at) { log(&format!("pad: {what} dropped (pressed too long ago)")); continue; }
            if !self.radio_state().0 { log("pad: skip ignored (the game is not playing the Yandex Music station)"); continue; }
            let issued = Instant::now();
            let op = if k == Action::Next { s.TrySkipNextAsync() } else { s.TrySkipPreviousAsync() };
            match op {
                Ok(op) => {
                    sent = true;
                    log(&format!("link: sent {what} {} ms after key press", issued.duration_since(at).as_millis()));
                    self.pending_skips.push((issued, what, op));
                }
                Err(e) => log(&format!("link: {what} failed: {e}")),
            }
        }
        // Check fresh playback state on the next tick after sending a skip.
        if sent { return Ok(()); }
        if want {
            self.ours_playing = playing || s.TryPlayAsync()?.join()?;
        } else if self.ours_playing && (!playing || s.TryPauseAsync()?.join()?) {
            self.ours_playing = false;
            playing = false;
        }
        self.last_playing = playing;
        crate::dance::MUSIC.store(want && playing, Ordering::Relaxed);
        if want {
            let props = s.TryGetMediaPropertiesAsync()?.join()?;
            let title = props.Title()?.to_string();
            let artist = props.Artist()?.to_string();
            let album = props.AlbumTitle().map(|s| s.to_string()).unwrap_or_default();
            if !title.is_empty() {
                let key = crate::loud::key(&title, &artist, &album);
                self.publish_song(&title, &artist);
                self.art.tick(&props, &key);
            }
        }
        self.state(format!("ours={want} radio_on={on} game_paused={paused} yandex={}", status_name(status)));
        Ok(())
    }
}

/// Immediately usable session metadata, with the full artist list substituted when it becomes available.
#[cfg(test)]
fn song_text(title: &str, artist: &str, all: Option<&[String]>) -> (String, String) {
    let (title, feats) = split_features(title);
    let mut artists = all.map(|a| a.to_vec()).unwrap_or_else(|| tag_artists(artist));
    add_features(&mut artists, feats, all.is_none());
    artists.retain(|a| !a.is_empty());
    (title, crate::artists::join(&artists))
}

// ---- featured artists out of the title (port of radio_link.py's FEAT_RE; byte-wise, never slices inside a char) ----

const BRACKET_WORDS: [&str; 6] = ["featuring", "feat.", "feat", "ft.", "ft", "with"];
const DASH_WORDS: [&str; 4] = ["feat.", "feat", "ft.", "ft"];
const PLAIN_WORDS: [&str; 2] = ["feat.", "ft."];

/// If `s` starts with one of `words` (ASCII, any case) followed by whitespace, the rest after that whitespace.
fn after_word<'a>(s: &'a str, words: &[&str]) -> Option<&'a str> {
    let b = s.as_bytes();
    for w in words {
        let n = w.len();
        if b.len() > n && b[..n].eq_ignore_ascii_case(w.as_bytes()) && b[n].is_ascii_whitespace() {
            return Some(s[n..].trim_start());
        }
    }
    None
}

fn is_word_char(c: Option<char>) -> bool { c.map(|c| c.is_alphanumeric() || c == '_').unwrap_or(false) }

/// "A, B & C and D" -> [A, B, C, D] (split on ',' '&' and the word "and", like re.split(r"\s*(?:,|&|\band\b)\s*")).
pub fn split_artists(who: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in who.split([',', '&']) {
        let mut start = 0;
        for (i, _) in part.match_indices("and") {
            if i < start { continue; }
            if !is_word_char(part[..i].chars().next_back()) && !is_word_char(part[i + 3..].chars().next()) {
                out.push(part[start..i].trim().to_string()); start = i + 3;
            }
        }
        out.push(part[start..].trim().to_string());
    }
    out.retain(|a| !a.is_empty());
    out
}

/// The media session's one artist string (a local file's tag) as names, so the wheel joins them like Yandex Music's list:
/// "Yeat, Lil Uzi Vert" -> [Yeat, Lil Uzi Vert] ("Yeat & Lil Uzi Vert"), "A; B; C" -> "A, B & C". Left whole: a string
/// that already has "&" or the word "and" (already joined, or a name like "Earth, Wind & Fire"); a part starting with
/// "The " stays with the one before (Tyler, The Creator).
#[cfg(test)]
fn tag_artists(tag: &str) -> Vec<String> {
    let lower = tag.to_ascii_lowercase();
    if tag.contains('&') || split_artists(&lower.replace([',', ';'], " ")).len() > 1 { return vec![tag.to_string()]; }
    let mut out: Vec<String> = Vec::new();
    for part in tag.split([',', ';']).map(str::trim).filter(|p| !p.is_empty()) {
        match out.last_mut() {
            Some(last) if part.get(..4).is_some_and(|w| w.eq_ignore_ascii_case("the ")) => { last.push_str(", "); last.push_str(part); }
            _ => out.push(part.to_string()),
        }
    }
    if out.is_empty() { vec![tag.to_string()] } else { out }
}

/// Appends the featured artists not credited yet. `whole_tag`: `artists` is the media session's one artist string (a
/// local file, whose bar has no artist links, or a song whose bar was not read yet), which can hold several names
/// ("Sheck Wes, Yeat"): its names count as credited too. Yandex Music's artist list (not `whole_tag`) is not split: an
/// artist with a comma in the name stays one artist.
#[cfg(test)]
fn add_features(artists: &mut Vec<String>, feats: Vec<String>, whole_tag: bool) {
    let mut known = artists.clone();
    if whole_tag { for a in artists.iter() { known.extend(split_artists(a)); } }
    for f in feats {
        if !known.iter().any(|a| a.eq_ignore_ascii_case(&f)) { known.push(f.clone()); artists.push(f); }
    }
}

/// "vamp city (with OsamaSon)" -> ("vamp city", [OsamaSon]); "x (feat. A & B)" -> ("x", [A, B]);
/// "x - feat. A" and "x feat. A" -> ("x", [A]).
pub fn split_features(title: &str) -> (String, Vec<String>) {
    let mut t = title.to_string();
    let mut feats = Vec::new();
    // (feat. X) / [ft X] / (with X) anywhere
    let mut search = 0;
    while search < t.len() {
        let b = t.as_bytes();
        let Some(open) = b[search..].iter().position(|&c| c == b'(' || c == b'[').map(|p| p + search) else { break };
        let Some(close) = b[open + 1..].iter().position(|&c| c == b')' || c == b']').map(|p| p + open + 1) else { break };
        if let Some(rest) = after_word(t[open + 1..close].trim_start(), &BRACKET_WORDS) {
            if !rest.is_empty() {
                feats.extend(split_artists(rest));
                let mut start = open;
                while start > 0 && t.as_bytes()[start - 1].is_ascii_whitespace() { start -= 1; }
                t.replace_range(start..close + 1, "");
                search = start;
                continue;
            }
        }
        search = open + 1;
    }
    // trailing " - feat. X" / " feat. X" / " ft. X": at the start of each whitespace run, leftmost first
    let b = t.as_bytes().to_vec();
    for i in 0..b.len() {
        if !b[i].is_ascii_whitespace() || (i > 0 && b[i - 1].is_ascii_whitespace()) { continue; }
        let rest = t[i..].trim_start();
        let hit = rest.strip_prefix('-')
            .filter(|r| r.starts_with(|c: char| c.is_ascii_whitespace()))
            .and_then(|r| after_word(r.trim_start(), &DASH_WORDS))
            .or_else(|| after_word(rest, &PLAIN_WORDS));
        if let Some(who) = hit {
            if !who.is_empty() { feats.extend(split_artists(who)); t.truncate(i); break; }
        }
    }
    let t = t.trim().to_string();
    (if t.is_empty() { title.to_string() } else { t }, feats)
}

/// `key = true` / `key = false` (any spacing and case, `#` comments) in yandex_radio.toml; None = not set.
pub(crate) fn toml_bool(toml: &str, key: &str) -> Option<bool> {
    match toml_value(toml, key)?.as_str() { "true" => Some(true), "false" => Some(false), _ => None }
}

/// The value of `key = value` (comments and whitespace dropped, lowercase; the last line with the key wins).
fn toml_value(toml: &str, key: &str) -> Option<String> {
    toml.lines().rev().find_map(|l| {
        let l: String = l.split('#').next().unwrap_or("").chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_lowercase();
        l.strip_prefix(&format!("{}=", key.to_ascii_lowercase())).map(str::to_string)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn f(s: &str) -> (String, Vec<String>) { split_features(s) }
    fn v(a: &[&str]) -> Vec<String> { a.iter().map(|s| s.to_string()).collect() }
    #[test]
    fn title_is_available_before_artist_enrichment() {
        let initial = song_text("New song (feat. Guest)", "Lead", None);
        assert_eq!(initial, ("New song".into(), "Lead & Guest".into()));
        let full = v(&["Lead", "Producer", "Guest"]);
        let enriched = song_text("New song (feat. Guest)", "Lead", Some(&full));
        assert_eq!(enriched, ("New song".into(), "Lead, Producer & Guest".into()));
        assert_eq!(initial.0, enriched.0);
        assert_eq!(song_text("Next song", "Next artist", None), ("Next song".into(), "Next artist".into()));
    }

    #[test]
    fn settings() {
        assert_eq!(toml_bool("", "pause_on_start"), None);
        assert_eq!(toml_bool("pause_on_start = false\n", "pause_on_start"), Some(false));
        assert_eq!(toml_bool("# radio\n  Pause_On_Start=TRUE  # yes\nauto_update = false", "pause_on_start"), Some(true));
        assert_eq!(toml_bool("# pause_on_start = false", "pause_on_start"), None);
        assert_eq!(toml_bool("pause_on_start = maybe", "pause_on_start"), None);
        assert_eq!(toml_bool("pause_on_start_x = false", "pause_on_start"), None);
        assert_eq!(toml_bool("pause_on_start = true\npause_on_start = false", "pause_on_start"), Some(false));
    }
    #[test]
    fn features() {
        assert_eq!(f("vamp city (with OsamaSon)"), ("vamp city".into(), v(&["OsamaSon"])));
        assert_eq!(f("x (feat. A & B)"), ("x".into(), v(&["A", "B"])));
        assert_eq!(f("FRANCHISE (feat. Young Thug & M.I.A.)"), ("FRANCHISE".into(), v(&["Young Thug", "M.I.A."])));
        assert_eq!(f("Dum, Dumb, and Dumber (with Young Thug & Future)"), ("Dum, Dumb, and Dumber".into(), v(&["Young Thug", "Future"])));
        assert_eq!(f("Song [ft. X, Y and Z]"), ("Song".into(), v(&["X", "Y", "Z"])));
        assert_eq!(f("Song - feat. X"), ("Song".into(), v(&["X"])));
        assert_eq!(f("Song - Feat X & Y"), ("Song".into(), v(&["X", "Y"])));
        assert_eq!(f("Song feat. X and Y"), ("Song".into(), v(&["X", "Y"])));
        assert_eq!(f("Song feat X"), ("Song feat X".into(), v(&[])));          // plain form needs the dot
        assert_eq!(f("Notfeat. X"), ("Notfeat. X".into(), v(&[])));
        assert_eq!(f("(with)"), ("(with)".into(), v(&[])));
        assert_eq!(f("Señorita (feat. Ñandú)"), ("Señorita".into(), v(&["Ñandú"])));
        assert_eq!(f("日本語 (feat. 名前) リミックス"), ("日本語 リミックス".into(), v(&["名前"])));
        assert_eq!(f("(feat. X)"), ("(feat. X)".into(), v(&["X"])));
        assert_eq!(f("Brandy (You're a Fine Girl)"), ("Brandy (You're a Fine Girl)".into(), v(&[])));
        assert_eq!(f("A (feat. Sand Man & Andy)"), ("A".into(), v(&["Sand Man", "Andy"])));
        assert_eq!(f("Remix (with X) - feat. Y"), ("Remix".into(), v(&["X", "Y"])));
        assert_eq!(f("Weird ( unclosed feat. X"), ("Weird ( unclosed".into(), v(&["X"])));
    }
    #[test]
    fn capture_requires_an_active_selected_station_and_unpaused_game() {
        let our_station = 1;
        assert!(station_wants_audio(our_station, our_station, true, false));
        assert!(!station_wants_audio(our_station, 2, true, false));
        assert!(!station_wants_audio(our_station, 0, true, false));
        assert!(!station_wants_audio(our_station, our_station, false, false));
        assert!(!station_wants_audio(our_station, our_station, true, true));
        assert!(!station_wants_audio(0, 0, true, false));
        assert!(station_wants_audio(our_station, our_station, true, false));
    }

    #[test]
    fn a_car_left_playing_keeps_its_radio_until_the_mixer_goes_quiet() {
        let t = Instant::now();
        let mut car = CarRadio::default();
        let driver = || RadioSample { selected: true, on: true, in_car: true, ..RadioSample::default() };
        assert!(car.wants_audio(driver(), 1, t));
        // On exit the game's radio flag can change before its emitter goes away.
        assert!(car.wants_audio(RadioSample { on: true, other: true, ..RadioSample::default() },
            2, t + Duration::from_millis(100)));
        assert!(car.wants_audio(RadioSample::default(), 3, t + Duration::from_millis(400)));
        assert!(!car.wants_audio(RadioSample::default(), 3, t + Duration::from_millis(1200)));
        // It can be heard again while the old receiver is still known.
        assert!(car.wants_audio(RadioSample::default(), 4, t + Duration::from_secs(2)));
        // After the receiver has gone quiet for a while, new mixer hits have no ownership.
        assert!(!car.wants_audio(RadioSample::default(), 5, t + Duration::from_secs(8)));
        assert!(!car.wants_audio(RadioSample::default(), 6, t + Duration::from_secs(9)));
    }

    #[test]
    fn switching_or_turning_off_the_car_radio_forgets_the_receiver() {
        let t = Instant::now();
        let driver = || RadioSample { selected: true, on: true, in_car: true, ..RadioSample::default() };
        let mut car = CarRadio::default();
        assert!(car.wants_audio(driver(), 1, t));
        assert!(!car.wants_audio(RadioSample { other: true, on: true, in_car: true, ..RadioSample::default() },
            2, t + Duration::from_millis(50)));
        assert!(!car.wants_audio(RadioSample::default(), 3, t + Duration::from_millis(100)));
        assert!(car.wants_audio(driver(), 4, t + Duration::from_millis(150)));
        assert!(!car.wants_audio(RadioSample { in_car: true, ..RadioSample::default() },
            5, t + Duration::from_millis(200)));
        assert!(!car.wants_audio(RadioSample::default(), 6, t + Duration::from_millis(250)));
    }

    #[test]
    fn pausing_stops_capture_without_forgetting_the_audible_car() {
        let t = Instant::now();
        let mut car = CarRadio::default();
        assert!(car.wants_audio(RadioSample { selected: true, on: true, in_car: true, ..RadioSample::default() }, 1, t));
        assert!(car.wants_audio(RadioSample::default(), 2, t + Duration::from_millis(100)));
        let menu = || RadioSample { paused: true, ..RadioSample::default() };
        assert!(!car.wants_audio(menu(), 2, t + Duration::from_millis(200)));
        assert!(!car.wants_audio(menu(), 2, t + Duration::from_secs(12)));
        assert!(car.wants_audio(RadioSample::default(), 3, t + Duration::from_millis(12_100)));
    }

    #[test]
    fn a_receiver_on_foot_can_start_capture_without_a_previous_car() {
        let t = Instant::now();
        let mut radio = CarRadio::default();
        let on_foot = RadioSample::default;
        assert!(!radio.wants_audio(on_foot(), 1, t));
        assert!(radio.wants_audio(on_foot(), 2, t + Duration::from_millis(50)));
        assert!(radio.wants_audio(on_foot(), 2, t + Duration::from_millis(100)));
        assert!(!radio.wants_audio(on_foot(), 2, t + Duration::from_millis(650)));
        assert!(!radio.wants_audio(on_foot(), 3, t + Duration::from_millis(700)));
        assert!(radio.wants_audio(on_foot(), 4, t + Duration::from_millis(750)));
        assert!(!radio.wants_audio(RadioSample { paused: true, ..on_foot() }, 5, t + Duration::from_millis(800)));
        assert!(!radio.wants_audio(on_foot(), 5, t + Duration::from_millis(850)));
    }

    #[test]
    fn local_file_tags_joined_like_spotify() {
        let s = |artist: &str| song_text("Song", artist, None).1;
        assert_eq!(s("Yeat, Lil Uzi Vert"), "Yeat & Lil Uzi Vert");
        assert_eq!(s("A; B; C"), "A, B & C");
        assert_eq!(s(" A ,, B "), "A & B");
        assert_eq!(s("Yeat"), "Yeat");
        assert_eq!(s("Tyler, The Creator"), "Tyler, The Creator");
        assert_eq!(s("Tyler, The Creator, Kali Uchis"), "Tyler, The Creator & Kali Uchis");
        assert_eq!(s("Earth, Wind & Fire"), "Earth, Wind & Fire");
        assert_eq!(s("Peter, Paul and Mary"), "Peter, Paul and Mary");
        assert_eq!(s("Yeat, Andy"), "Yeat & Andy"); // "and" inside a word
        assert_eq!(s("Señor, Ñandú"), "Señor & Ñandú");
        // with a feature in the title: credited once (was "Sheck Wes, Yeat" + nothing; now joined)
        assert_eq!(song_text("Song (feat. Yeat)", "Sheck Wes, Yeat", None).1, "Sheck Wes & Yeat");
        assert_eq!(song_text("Song (feat. Future)", "Yeat, Lil Uzi Vert", None).1, "Yeat, Lil Uzi Vert & Future");
        // Yandex Music's own list is never split
        assert_eq!(song_text("Song", "x", Some(&v(&["Tyler, The Creator", "Yeat"]))).1, "Tyler, The Creator & Yeat");
    }
    #[test]
    fn credited_once() {
        let add = |a: &[&str], feats: &[&str], whole: bool| { let mut a = v(a); add_features(&mut a, v(feats), whole); a };
        // a local file: the media session's tag already names them (was "Sheck Wes, Yeat, Sheck Wes & Yeat")
        assert_eq!(add(&["Sheck Wes, Yeat"], &["Sheck Wes", "Yeat"], true), v(&["Sheck Wes, Yeat"]));
        assert_eq!(add(&["Sheck Wes & yeat"], &["Yeat", "Travis Scott"], true), v(&["Sheck Wes & yeat", "Travis Scott"]));
        // Yandex Music's list: whole names only, each feature once
        assert_eq!(add(&["Tyler, The Creator"], &["Tyler", "Kali Uchis", "Kali Uchis"], false), v(&["Tyler, The Creator", "Tyler", "Kali Uchis"]));
        assert_eq!(add(&["Yeat", "Lyfestyle Corporation"], &["yeat"], false), v(&["Yeat", "Lyfestyle Corporation"]));
    }
}
