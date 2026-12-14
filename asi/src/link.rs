//! Step 5: the Yandex Music link in-process (replaces tools/radio_link.py). One thread of ours polls every 0.5 s:
//! - the game: our station is current (radio object +0xF60 == clone) and the radio is on (+0x1000); after that, for as
//!   long as the game goes on playing it (the car left running, a cutscene; see OWN_AT_MS); and with
//!   `world_radios = true` in yandex_radio.toml (off by default: it is the player's own Yandex Music), whenever the game is
//!   running wave players of our station at all (a radio in the world tuned to it; see game_plays_us);
//! - Yandex Music desktop through the Windows media session API (GlobalSystemMediaTransportControls, the same API
//!   tools/spotify_ctl.py uses; no Yandex Music keys): plays while our station is on, pauses when the player leaves it
//!   (only if it was playing for us), and puts each new title/artists into the wheel's song text (songs::set_song);
//!   its play state also gates the in-car dancing (dance::MUSIC);
//! - item 3 (inject.rs): while our station plays and the wave player hook is in, Yandex Music's own output is lowered to
//!   -80 dB and its captured audio goes through the game. Leaving the station, Yandex Music keeps playing (lowered) for
//!   GRACE, so a short gap (the game briefly not playing it, scrolling away and back on the wheel) is bridged and
//!   coming back is instant; then it is paused and its volume put back. The game state is checked every 50 ms.
//! - Yandex Music already playing on the PC when the game world loads: paused once (`pause_on_start`, the default), so it
//!   only plays through the station. With `pause_on_start = false` in vi_radio.toml it is left alone, and a Yandex Music
//!   that was playing before the station took it is handed back playing (after HANDBACK_GRACE) when the player leaves.
//! Unload: tools/inject.py calls vi_link_stop first, which waits until the thread has fully exited; DLL code must not
//! be running on any thread when FreeLibrary unmaps it.
use crate::game::*;
use crate::{log, songs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

static STOP: AtomicBool = AtomicBool::new(false);
/// After the player leaves our station Yandex Music plays on (lowered, inaudible) this long before it is paused. Short: the
/// song moves on unheard meanwhile (30 s skipped half a minute of a song each time the wheel passed the station).
const GRACE: Duration = Duration::from_secs(5);
/// Same, for a Yandex Music handed back playing (pause_on_start = false): shorter, or leaving the car would be GRACE of silence.
const HANDBACK_GRACE: Duration = Duration::from_secs(2);
/// pause_on_start: only a Yandex Music seen playing this soon after the link starts (the world just loaded) is paused.
const START_CHECK: Duration = Duration::from_secs(15);
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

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
    if !crate::beat::stop() { return 1; }
    STOP.store(true, Ordering::SeqCst);
    // the link thread stops pad + files again on its way out (it may have started them); one that timed out there is
    // handed back and still runs: then no unload. Checked after the link thread is gone, here and on a retry
    let children = || if crate::pad::stop() && crate::files::stop() { 0 } else { 1 };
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
    last_stats: Instant,
    left_at: Option<Instant>, // the player left our station while Yandex Music played for it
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
    pause_on_start: bool,           // vi_radio.toml, default true
    start_check: Option<Instant>,   // pause_on_start: the one look at Yandex Music at game start is still due (until then)
    was_playing: bool,              // Yandex Music was already playing when our station took it
    loud: crate::loud::Loud,        // local files at the loudness of streamed songs
    art: crate::art::Art,           // the album cover as the wheel icon (vi_radio.toml album_art, default off)
}

fn run() {
    // Core Audio (inject.rs, Yandex Music's session volume) needs COM on this thread; WinRT works in the same MTA
    unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
    let toml = std::fs::read_to_string(crate::our_dir().join("vi_radio.toml")).unwrap_or_default();
    let loud = crate::loud::Loud::new(false, -14.0);
    let mut l = Link { vol: crate::inject::PlayerVolume::new(), last_stats: Instant::now(), left_at: None, last_want: false,
                       last_playing: false, mgr: None, next_mgr_try: Instant::now(), ours_playing: false, last_state: String::new(),
                       last_song: (String::new(), String::new()), last_err: String::new(),
                       last_early: 0,
                       last_carrier: f32::NAN.to_bits(), last_sid: 0x10000, pause_on_start: true, start_check: None,
                       was_playing: false, loud,
                       art: crate::art::Art::new(toml_bool(&toml, "album_art").unwrap_or(false)) };
    if l.loud.is_on() { crate::files::start(l.loud.file_keys()); } // local files measured before they play
    l.pause_on_start = toml_bool(&toml, "pause_on_start").unwrap_or(true);
    if l.pause_on_start { l.start_check = Some(Instant::now() + START_CHECK); } else { log("link: pause_on_start = false: Yandex Music playing outside the game is left alone"); }
    crate::pad::start(
        toml_bool(&toml, "controller_skip").unwrap_or(true),
        toml_bool(&toml, "keyboard_skip").unwrap_or(true),
    );
    let world = toml_bool(&toml, "world_radios").unwrap_or(false);
    WORLD_RADIOS.store(world, Ordering::Relaxed);
    log(if world { "link: world_radios = true: radios in the world tuned to the station play Yandex Music too" }
        else { "link: only the player's own radio plays Yandex Music, also while the game goes on playing it after they get out (world_radios = true adds radios in the world)" });
    while !STOP.load(Ordering::SeqCst) {
        if let Err(e) = l.tick() {
            let s = format!("{e}");
            if s != l.last_err { log(&format!("link: media session error: {s}")); l.last_err = s; }
            l.mgr = None; // ask for the manager again
        }
        // issue #11's diagnostics: after the tick, so a slow look into Yandex Music never holds up its controls
        // next full tick in 0.25 s (a new song is seen within that), or at once when the player tunes to / away from our
        // station, when a new song's artists are due to be asked for again, or when its cover is due to be read
        for _ in 0..5 {
            if STOP.load(Ordering::SeqCst) { break; }
            std::thread::sleep(Duration::from_millis(50));
            #[cfg(feature = "dev")] crate::rec::drain();
            if want_now() != l.last_want || l.art.due() || crate::pad::pending() { break; }
        }
    }
    // unload: Yandex Music playing for us (lowered) would come back at full volume; pause it first (not one to hand back)
    if l.ours_playing && crate::inject::installed() && !(l.was_playing && !l.pause_on_start) {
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

/// The game ran wave players of our station this long ago at most: some receiver is playing it.
const GAME_PLAYS_WINDOW_MS: u64 = 600;
static HITS_SEEN: AtomicU64 = AtomicU64::new(0);
static HITS_AT_MS: AtomicU64 = AtomicU64::new(0); // 0 = never
static GAME_PLAYS: AtomicBool = AtomicBool::new(false);
/// vi_radio.toml `world_radios` (default false): the game playing our station anywhere counts too, not only the
/// player's own radio. Off, a radio elsewhere (a shop, another car) plays silence: Yandex Music does not run on unheard for
/// it (a mission's 21 s of such plays, each 38 s or more after the player's car had stopped playing the station, moved a
/// song on by 36 s, 2026-12-12).
static WORLD_RADIOS: AtomicBool = AtomicBool::new(false);
/// uptime_ms when the game's playing of our station last counted as the player's own radio (0 = never): set while the
/// player's radio plays it, then kept up for as long as the game goes on playing it with no break over OWN_GAP_MS (the
/// car the player got out of, still running; a cutscene). Out of the car the radio flag is 0 and, in the first tick, the
/// station is no longer current while the flag is still 1 (log 95789, 96544, 96963), so the player's radio alone can't
/// tell. Once the game has stopped for longer, a radio it plays later is not the player's. Written by tick() only.
static OWN_AT_MS: AtomicU64 = AtomicU64::new(0);
/// The longest break in the game's playing that still continues the player's own radio: GRACE (past it, Yandex Music has
/// been paused anyway).
const OWN_GAP_MS: u64 = GRACE.as_millis() as u64;

/// uptime_ms of the last tick(): the time since then was not looked at.
static TICK_AT_MS: AtomicU64 = AtomicU64::new(0);

/// The own-radio time (OWN_AT_MS) after this check: now while the player's radio plays our station, or while the game
/// plays it and the own radio has not run out. Not while the player's radio is on another station (`other`): the wheel
/// passing ours plays it too, and must not keep the own radio going; a moment of it (a car exit's first tick) can't end
/// it either, only OWN_GAP_MS of it. Pure: tick() stores it, want_now() only uses it.
fn own_credit(by_radio: bool, other: bool, plays: bool, at_ms: u64, prev_ms: u64, now_ms: u64) -> u64 {
    if by_radio || (plays && !other && own_alive(at_ms, prev_ms, now_ms)) { now_ms } else { at_ms }
}
/// Within OWN_GAP_MS, or kept up at the last tick (prev_ms): a tick held up by Yandex Music (its accessibility tree, the
/// media session) is no break in the game's playing.
fn own_alive(at_ms: u64, prev_ms: u64, now_ms: u64) -> bool {
    at_ms != 0 && (at_ms == prev_ms || now_ms.saturating_sub(at_ms) <= OWN_GAP_MS)
}
/// The game playing our station counts: it is the player's own radio, or world_radios lets any radio count.
fn game_counts(plays: bool, own: bool, world: bool) -> bool { plays && (own || world) }

fn uptime_ms() -> u64 {
    static T0: OnceLock<Instant> = OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// The game is running wave players of our station (inject.rs counts one hit for each, every mixer tick), so some
/// receiver is playing it: the player's car radio, the headphones or a world radio, wherever the player is. The game
/// creates the station's streams only for a receiver that is tuned to it, powered and within hearing, and the count
/// stood still while nothing played it (vi_radio.log of a session that tuned away: the same hits 45 s apart). The
/// radio object's current station (+0xF60) is only the player's own radio: a world radio never sets it. Called from the
/// link thread only.
fn game_plays_us() -> bool {
    let hits = crate::inject::HITS.load(Ordering::Relaxed);
    let now = uptime_ms();
    if HITS_SEEN.swap(hits, Ordering::Relaxed) != hits { HITS_AT_MS.store(now, Ordering::Relaxed); }
    let at = HITS_AT_MS.load(Ordering::Relaxed);
    let plays = at != 0 && now - at < GAME_PLAYS_WINDOW_MS;
    if GAME_PLAYS.swap(plays, Ordering::Relaxed) != plays {
        log(&format!("link: the game {} our station (wave player hits {hits})", if plays { "plays" } else { "stopped playing" }));
    }
    plays
}

/// Our station plays for the player (driver or passenger, or on the headphones) with the radio on, the game goes on
/// playing it after that (OWN_AT_MS), or (world_radios) the game plays it at any receiver. Same answer as tick() gives;
/// reads only (and the game's own vehicle -> emitter lookup, see game::player_station).
fn want_now() -> bool {
    let image = crate::image_base();
    if image == 0 { return false; }
    let r = radio_object(image);
    let clone = crate::setup::CLONE.load(Ordering::Relaxed);
    if r == 0 || clone == 0 { return false; }
    let plays = game_plays_us(); // always evaluated: it follows the hit count
    let (cur, on) = (unsafe { player_station(image, r) }, radio_on(r));
    let by_radio = on && cur == clone;
    let other = on && cur != 0 && cur != clone;
    let (now, prev) = (uptime_ms(), TICK_AT_MS.load(Ordering::Relaxed));
    let own = own_alive(own_credit(by_radio, other, plays, OWN_AT_MS.load(Ordering::Relaxed), prev, now), prev, now);
    by_radio || game_counts(plays, own, WORLD_RADIOS.load(Ordering::Relaxed))
}

impl Link {
    /// Publish metadata before artwork or accessibility lookups can stall this tick; enrich artists later.
    fn publish_song(&mut self, title: &str, artist: &str) {
        let song = (title.to_owned(), artist.to_owned());
        if song != self.last_song {
            unsafe { songs::set_song(&song.0, &song.1); }
            log(&format!("link: song text -> {} / {}", song.0, song.1));
            self.last_song = song;
        }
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
        let image = crate::image_base();
        let r = if image != 0 { radio_object(image) } else { 0 };
        let clone = crate::setup::CLONE.load(Ordering::Relaxed);
        // the player's car radio, driver or passenger (current_station alone is 0 for a passenger)
        let (cur, on) = if r != 0 { (unsafe { player_station(image, r) }, radio_on(r)) } else { (0, false) };
        let by_radio = clone != 0 && cur == clone && on;
        let plays = clone != 0 && game_plays_us(); // game_plays_us always runs once set up: it follows the hit count
        let other = on && cur != 0 && cur != clone; // the player's radio on another station
        let (now, prev) = (uptime_ms(), TICK_AT_MS.load(Ordering::Relaxed));
        let own_at = own_credit(by_radio, other, plays, OWN_AT_MS.load(Ordering::Relaxed), prev, now);
        OWN_AT_MS.store(own_at, Ordering::Relaxed);
        TICK_AT_MS.store(now, Ordering::Relaxed);
        let own = plays && own_alive(own_at, prev, now);
        let by_game = game_counts(plays, own, WORLD_RADIOS.load(Ordering::Relaxed));
        let want = by_radio || by_game;
        let skips = crate::pad::take(); // controller presses (pad.rs): acted on below, or dropped
        // Lower Yandex Music only while a started capture can feed the game; errors/restarters restore desktop output.
        let inj = crate::inject::installed() && crate::beat::available();
        if want { self.left_at = None; } else if self.ours_playing && self.left_at.is_none() { self.left_at = Some(Instant::now()); }
        // just left our station: Yandex Music plays on, lowered (only through the game; without the hook it would be heard)
        let grace_len = if self.was_playing && !self.pause_on_start { HANDBACK_GRACE } else { GRACE };
        let grace = inj && !want && self.ours_playing && self.left_at.map(|t| t.elapsed() < grace_len).unwrap_or(false);
        self.last_want = want;
        // item 3: Yandex Music through the game while our station plays (lowers / restores Yandex Music's own output)
        self.vol.tick(want && inj, grace, self.last_playing);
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
                log("link: Yandex Music was playing when the game started: paused (pause_on_start = false in vi_radio.toml keeps it playing)");
            }
        }
        // controller skip (pad.rs): only while our station plays (Yandex Music playing for anything else is not ours to skip)
        let mut sent = false;
        for (at, k) in skips {
            let what = if k == crate::pad::Skip::Next { "next song" } else { "previous song" };
            // checked right before each skip: the calls above (or an earlier skip) take time, the player can tune away
            if !crate::pad::fresh(at) { log(&format!("pad: {what} dropped (pressed too long ago)")); continue; }
            if !want_now() { log("pad: skip ignored (the game is not playing the Yandex Music station)"); continue; }
            sent = true;
            let op = match k {
                crate::pad::Skip::Next => s.TrySkipNextAsync(),
                crate::pad::Skip::Previous => s.TrySkipPreviousAsync(),
            };
            // waited for 1 s at most (a Yandex Music that never answers must not hold up the volume, the station or an
            // unload); its errors stay here (the rest of the tick goes on)
            let res = op.and_then(|op| {
                let t0 = Instant::now();
                while op.Status()?.0 == 0 /* Started */ {
                    if t0.elapsed() > Duration::from_secs(1) { return Ok(None); }
                    std::thread::sleep(Duration::from_millis(20));
                }
                op.GetResults().map(Some)
            });
            match res {
                Ok(Some(true)) => log(&format!("link: {what}")),
                Ok(Some(false)) => log(&format!("link: {what}: Yandex Music refused")),
                Ok(None) => log(&format!("link: {what}: no answer from Yandex Music within 1 s")),
                Err(e) => log(&format!("link: {what} failed: {e}")),
            }
        }
        // a skip waited: `want` and `playing` above may be stale now (the player tuned away meanwhile); the rest is
        // decided by the next tick from fresh reads
        if sent { return Ok(()); }
        let props = s.TryGetMediaPropertiesAsync()?.join()?;
        let title = props.Title()?.to_string();
        let artist = props.Artist()?.to_string();
        let album = props.AlbumTitle().map(|s| s.to_string()).unwrap_or_default();
        self.last_playing = playing;
        crate::dance::MUSIC.store(playing, Ordering::Relaxed); // Lucia and Jason only dance while there is music
        // the station takes Yandex Music: was it already playing? (pause_on_start = false hands it back so)
        if want && !self.ours_playing { self.was_playing = playing; }
        if want && playing { self.ours_playing = true; }
        if want && !playing {
            s.TryPlayAsync()?.join()?; self.ours_playing = true;
        } else if !want && playing && self.ours_playing && !grace {
            if self.was_playing && !self.pause_on_start {
                self.ours_playing = false; // keeps playing; its volume comes back (PlayerVolume, 600 ms)
                log("link: Yandex Music handed back playing (it was playing before the station took it)");
            } else {
                s.TryPauseAsync()?.join()?; self.ours_playing = false;
            }
        } else if !want && !playing && self.ours_playing && !grace {
            self.ours_playing = false; // paused by the player after leaving: no longer ours (a later tune-in asks again)
        }
        if !title.is_empty() {
            let key = crate::loud::key(&title, &artist, &album);
            self.art.tick(&props, &key);
            self.publish_song(&title, &artist);
        }
        let via = if by_radio || !by_game { "" } else if own { " via=own" } else { " via=world" };
        self.state(format!("ours={want} radio_on={on}{via}{} yandex={} {title}",
            if grace { " (grace)" } else { "" }, status_name(status)));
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

/// `key = true` / `key = false` (any spacing and case, `#` comments) in vi_radio.toml; None = not set.
fn toml_bool(toml: &str, key: &str) -> Option<bool> {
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
    // one tick: (ms, player's radio on our station, on another station, game plays it) -> Yandex Music wanted (world_radios
    // off), as tick() does it: the credit stored and the tick time kept
    struct Ticks { at: u64, prev: u64 }
    impl Ticks {
        fn step(&mut self, ms: u64, by_radio: bool, other: bool, plays: bool) -> bool {
            self.at = own_credit(by_radio, other, plays, self.at, self.prev, ms);
            let own = own_alive(self.at, self.prev, ms);
            self.prev = ms;
            by_radio || game_counts(plays, own, false)
        }
    }
    #[test]
    fn own_radio_plays_until_the_game_stops_it() {
        let mut t = Ticks { at: 0, prev: 0 };
        assert!(!t.step(1_000, false, false, true)); // never on our station: a shop, another car
        assert!(t.step(10_000, true, false, true)); // in the car on our station
        // out of the car: radio flag still 1 but another station current (log 95789), then 0; the car plays on
        assert!(t.step(10_250, false, true, true));
        for ms in (10_500..=70_000).step_by(250) { assert!(t.step(ms, false, false, true)); } // last play seen at 70_000
        assert!(!t.step(70_250, false, false, false)); // the game stops it: Yandex Music only in GRACE
        assert!(t.step(70_000 + OWN_GAP_MS, false, false, true)); // plays again within GRACE: still the same radio
        assert!(!t.step(80_000, false, false, false));
        // the game plays it again 38 s later (a mission, log 96157): not the player's radio
        assert!(!t.step(118_000, false, false, true));
        assert!(!t.step(118_250, false, false, true)); // and plays going on don't make it one
        assert!(t.step(120_000, true, false, true)); // tuned to it again
        assert!(!t.step(120_250, false, false, false));
        assert!(!t.step(120_000 + OWN_GAP_MS + 1, false, false, true)); // just over the gap: not continued
    }
    #[test]
    fn wheel_passing_ours_does_not_keep_it() {
        let mut t = Ticks { at: 0, prev: 0 };
        assert!(t.step(1_000, true, false, true)); // on our station
        // tuned to another station; the wheel passes ours, the game keeps playing it: at most OWN_GAP_MS more
        for ms in (1_250..=1_000 + OWN_GAP_MS).step_by(250) { assert!(t.step(ms, false, true, true)); }
        assert!(!t.step(1_000 + OWN_GAP_MS + 250, false, true, true));
        assert!(!t.step(1_000 + OWN_GAP_MS + 500, false, false, true)); // and it is gone for good
        // never on ours, on another station: the wheel passing ours (log 78596) plays nothing
        let mut t = Ticks { at: 0, prev: 0 };
        assert!(!t.step(1_000, false, true, true));
    }
    #[test]
    fn a_held_up_tick_is_no_break() {
        let mut t = Ticks { at: 0, prev: 0 };
        assert!(t.step(1_000, true, false, true));
        assert!(t.step(1_250, false, false, true)); // out of the car, the car plays on
        assert!(t.step(9_250, false, false, true)); // the next tick 8 s later (Yandex Music held it up): still playing
        assert!(t.step(9_500, false, false, true));
        // but time looked at counts: played at 9_500, stopped, nothing for over GRACE, plays again: not continued
        assert!(!t.step(9_750, false, false, false));
        for ms in (10_000..=9_500 + OWN_GAP_MS).step_by(250) { assert!(!t.step(ms, false, false, false)); }
        assert!(!t.step(9_500 + OWN_GAP_MS + 250, false, false, true));
    }
    #[test]
    fn world_radios_count_any_play() {
        assert!(game_counts(true, false, true));
        assert!(!game_counts(false, true, true)); // nothing playing: nothing to count
        assert!(game_counts(true, true, false));
        assert!(!game_counts(true, false, false));
        assert!(!own_alive(0, 0, 1)); // never set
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
