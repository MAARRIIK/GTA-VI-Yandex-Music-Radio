//! Item 3: Yandex Music through the game's own audio (car speakers, distance, ducking, the game's radio volume).
//!
//! The PS5 VI-Patch method (ref/VI-Patch/src/radioinject/ri.c), found again on the Xbox build (2026-12-09):
//! - the wave player's GenerateFrame is slot 0 of its vtable (image+0x65f4e20 -> image+0x34eb0). Each mixer tick it
//!   decodes 256 frames per channel into the mixer's channel buffers: `[[image+0xa923120] + 0x28] + slot * 0x400`
//!   (256 f32), slots = u16 at wave player +0x08 (count u16 at +0x78, 0xffff = unused). It returns 0 when it produced
//!   nothing (early exits at 0x351bc).
//! - wave player +0x34 (u16) = the sound id of the station it plays for (station +0x8; our clone has its own, 0x23 on
//!   2026-12-09: no other station shares it).
//! - mixer tick: u32 at `[image+0xa924088] + 0x1548` (187.5/s = 48000 / 256).
//! Our hook runs the game's GenerateFrame, and for wave players of our station overwrites what it wrote with 256 frames
//! of Yandex Music from a ring (filled by the capture thread, beat.rs). All wave players of the station in one tick get the
//! same block (built once per tick), except the outgoing one while the carrier's next song starts (MUTE_WP), which gets
//! silence. With nothing queued they get silence, never the carrier's song. Each wave player's
//! copy is raised by its song's headroom (+0xec, see WP_HEADROOM), which the game takes off again later.
//!
//! The carrier: our station needs a real music stream for the game to run wave players for it, so the music guard
//! (silence.rs) lets the clone's stream creates through while the hook is in (it plays a song we overwrite).
//!
//! Yandex Music's own output: muting it or setting its volume to 0 in the Windows mixer also silences the process-loopback
//! capture (the tap is after the per-app volume; measured 2026-12-09, tools/mute_probe). At 0.0001 (-80 dB) the capture
//! still carries the full signal in float (x 10000 gives the original level, no zeros), so while our station plays we
//! set Yandex Music's session volume to V_LOW and capture x 1/V_LOW. The original volume is saved to a file next to the DLL
//! until restored, so a crash leaves it to the next start to put back.
use crate::game::*;
use crate::log;
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows_sys::Win32::System::Memory::{VirtualProtect, PAGE_READWRITE};

pub const VT_WAVE_PLAYER: usize = 0x65f4e20;
pub const FN_GENERATE: usize = 0x34eb0;
pub const G_OUT: usize = 0xa923120;      // [g] + 0x28 = mixer channel buffers
pub const G_AUDIO: usize = 0xa924088;    // [g] + 0x1548 = mixer tick
pub(crate) const OUT_BUFS: usize = 0x28;
pub(crate) const AUDIO_TICK: usize = 0x1548;
pub(crate) const WP_SLOTS: usize = 0x08;
pub(crate) const WP_SOUND_ID: usize = 0x34;
pub(crate) const WP_CHANNELS: usize = 0x78;
pub(crate) const ST_SOUND_ID: usize = 0x08;
const AS_EFFECT: usize = 0x2c;           // station asset: stereo submix effect, 0xffffffff = none (139 of 141 stations)
pub(crate) const FRAMES: usize = 256;
/// Wave player +0xec (f32): the wave's headroom in dB, from its AWC channel header (s16 in 1/100 dB). The game plays a
/// wave at -headroom, after the wave player (measured 2026-12-10: radio songs reach the speakers at -8.22 dB - headroom
/// at 1 kHz, 9 identified songs within +-0.1 dB; the wave player's own output is the file's decode at 0.0 dB). Its music
/// is mastered so that file loudness - headroom = -14 LUFS (median of 1052 songs, 637 within +-0.25 dB). Our audio
/// inherits the carrier song's headroom, so each block we write is raised by it: Yandex Music, normalized to -14 LUFS, then
/// plays as loud as the game's own songs, whatever song carries it.
pub(crate) const WP_HEADROOM: usize = 0xec;
const HEADROOM_MAX: f32 = 24.0;          // dB; anything else read there = not a headroom, leave the block as it is

const SR: f64 = 48000.0;
const NFR: usize = 1 << 16;              // ring frames (1.37 s), stereo f32
const PREROLL: u32 = 2880;               // start (again) once 60 ms are queued
const HIGH: u32 = 14400;                 // more than 300 ms queued: drop back to PREROLL (only after a stall)
pub const V_LOW: f32 = 0.0001;           // Yandex Music's session volume while it plays through the game (-80 dB)
const HOLD: Duration = Duration::from_millis(700); // after lowering a playing Yandex Music: Windows ramps it, don't feed meanwhile
const HOLD_PAUSED: Duration = Duration::from_millis(150); // lowered while paused: nothing to ramp
const PEAK_MAX: f32 = 2.0;               // a compensated packet louder than this = the volume is not where we think
const OUT_LATENCY: f64 = 0.03;           // the game's mix -> speakers (guess), for the dance clock

/// The hook is in (vtable slot points at us).
static INSTALLED: AtomicBool = AtomicBool::new(false);
static IMAGE: AtomicUsize = AtomicUsize::new(0);
static SLOT: AtomicUsize = AtomicUsize::new(0);
/// Our station (the clone); its wave players get our audio (0 = none). Its sound id (+0x8) is read live: the game
/// gives the station one the first time it plays (0xffff until then, the value unused wave players carry too, so a
/// copy taken at start-up matched thousands of other wave players and never ours; 2026-12-10).
static CLONE: AtomicUsize = AtomicUsize::new(0);
/// The capture thread writes into the ring (our station is on, Yandex Music is lowered).
static FEED: AtomicBool = AtomicBool::new(false);
/// Capture gain: 1/V_LOW while Yandex Music is lowered, else 1 (f32 bits). beat.rs multiplies every sample by it.
static COMP: AtomicU32 = AtomicU32::new(0x3f80_0000);
/// No feeding before this QPC time (f64 bits): the volume ramp after lowering.
static HOLD_UNTIL: AtomicU64 = AtomicU64::new(0);
/// Output gain (f32 bits), vi_inject_gain.
static GAIN: AtomicU32 = AtomicU32::new(0x3f80_0000);
/// A local file's loudness gain as applied now (dB, f32 bits), ramping to loud::target_db().
static NORM_DB: AtomicU32 = AtomicU32::new(0);
static STATION_LEVEL: AtomicU32 = AtomicU32::new(100);
static MIXED_LEVEL: AtomicU32 = AtomicU32::new(1.0_f32.to_bits());
/// Headroom of the carrier song last written over (f32 bits, NaN = none yet), for the log.
static CARRIER_DB: AtomicU32 = AtomicU32::new(0x7fc0_0000);
static INFLIGHT: AtomicU32 = AtomicU32::new(0);
/// Issue #11's diagnostics (diag.rs): 1 = Yandex Music was just lowered, 2 = its volume was just put back. Link thread only.
static VOL_EVENT: AtomicU8 = AtomicU8::new(0);
/// +1 at each of those changes, for beat.rs's level either side of it (a re-lowering keeps the same capture gain).
static VOL_GEN: AtomicU32 = AtomicU32::new(0);

/// Interleaved stereo f32 bits. Relaxed atomics (plain moves on x86): if the capture ever laps a stalled reader,
/// that block is torn audio, never a data race.
static RING: [AtomicU32; NFR * 2] = [const { AtomicU32::new(0) }; NFR * 2];
static W: AtomicU32 = AtomicU32::new(0);     // frames written (capture thread)
static R: AtomicU32 = AtomicU32::new(0);     // frames played (mixer)
static PRIMED: AtomicBool = AtomicBool::new(false);
static QUEUED: AtomicU32 = AtomicU32::new(0); // frames queued at the last block
static QAVG: AtomicU32 = AtomicU32::new(0);   // its average (f32 bits; ~1 s), for the dance delay

struct Blocks(UnsafeCell<[[f32; FRAMES * 3]; 2]>); // per tick parity: L, R, mono
unsafe impl Sync for Blocks {}
static BLK: Blocks = Blocks(UnsafeCell::new([[0.0; FRAMES * 3]; 2]));
static SILENT: [f32; FRAMES * 3] = [0.0; FRAMES * 3];
static CLOCK: AtomicU32 = AtomicU32::new(u32::MAX); // tick being built / built
static READY: AtomicU32 = AtomicU32::new(u32::MAX); // tick whose block is complete

pub static HITS: AtomicU64 = AtomicU64::new(0);
pub static BLOCKS: AtomicU64 = AtomicU64::new(0);
pub static UNDERRUNS: AtomicU64 = AtomicU64::new(0);
pub static SKIPS: AtomicU64 = AtomicU64::new(0);
pub static SPINS_LOST: AtomicU64 = AtomicU64::new(0);
pub static GATED: AtomicU64 = AtomicU64::new(0);

/// Diagnostics for "louder for half a second, mid-song" (2026-12-12): more than one wave player of our station in one
/// mixer tick. Each gets the same block, so the copies add up (in step: +6 dB for two at one level); vi_radio.log had
/// 0.05-0.43 s of such ticks every minute or two. Logged per episode (a run of such ticks, see take_overlap): its length,
/// the players' song headroom (different = the carrier's song changing, the same = another radio of the station) and
/// the game's own peak in each before our block went in. Counted per tick by the tick's builder (close_tick).
/// The cause (VODKA session 2026-12-13, 10 of 11 episodes, the user heard one as it was logged): the carrier's next song
/// starts 0.09-0.18 s before the last one stops, and both got our audio. Since then the outgoing one gets silence (MUTE).
pub static OVERLAP_TICKS: AtomicU64 = AtomicU64::new(0);
/// The outgoing wave player of a carrier song change: it gets silence instead of our block until it stops. Set by the
/// tick's builder (close_tick) from the tick before: exactly two wave players of ours with different songs (headroom),
/// one of them the one that played alone before. Two of the same song (another radio of the station) both keep ours.
static MUTE_WP: AtomicUsize = AtomicUsize::new(0);
/// The wave player of the last tick that had exactly one of ours (0 after a tick with none of ours in between).
static SOLO_WP: AtomicUsize = AtomicUsize::new(0);
/// Blocks of silence given to an outgoing wave player (MUTE_WP), for the stats line.
pub static MUTED: AtomicU64 = AtomicU64::new(0);
static TICK_N: AtomicU32 = AtomicU32::new(0);   // our wave players in the tick being counted
static TICK_AT: AtomicU32 = AtomicU32::new(0);  // that tick
static TICK_WP: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2]; // its first two: wave player,
static TICK_H: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];      // headroom (f32 bits),
static TICK_PK: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];     // the game's own peak (f32 bits)
struct Episode { len: u32, max_n: u32, muted: u32, wp: [usize; 2], h: [u32; 2], pk: [f32; 2] }
struct EpCell(UnsafeCell<Episode>); // the builders' only (one per tick, ordered by CLOCK)
unsafe impl Sync for EpCell {}
static EPISODE: EpCell = EpCell(UnsafeCell::new(Episode { len: 0, max_n: 0, muted: 0, wp: [0; 2], h: [0; 2], pk: [0.0; 2] }));
static EP_LOCK: AtomicBool = AtomicBool::new(false); // close_tick: EPISODE and TICK_AT/TICK_N's reset
/// Ticks seen out of order: a builder that found EP_LOCK taken, or a wave player registering after a newer tick's builder
/// closed its tick (including a tick change during registration). Not expected: if it isn't 0, the counts can be off.
pub static OUT_OF_ORDER: AtomicU64 = AtomicU64::new(0);
/// The last finished episode, for the link thread: a seqlock (DONE_SEQ odd while finish() writes, +2 per episode).
static DONE_SEQ: AtomicU32 = AtomicU32::new(0);
static DONE_LEN: AtomicU32 = AtomicU32::new(0);
static DONE_N: AtomicU32 = AtomicU32::new(0);
static DONE_H: AtomicU64 = AtomicU64::new(0);   // h0 << 32 | h1
static DONE_PK: AtomicU64 = AtomicU64::new(0);  // pk0 << 32 | pk1
static DONE_HOW: AtomicU32 = AtomicU32::new(0); // after it: 0 none of ours, 1/2 the first/second played on, 3 another, 4 the same twice
static DONE_MUTED: AtomicU32 = AtomicU32::new(0); // its ticks with the outgoing one silenced (MUTE_WP)
static TAKEN: AtomicU32 = AtomicU32::new(0);    // link thread: the last DONE_SEQ logged

#[inline] fn f(bits: &AtomicU32) -> f32 { f32::from_bits(bits.load(Ordering::Relaxed)) }

/// The tick's builder, before its block: count the tick before (TICK_*) into the episode, and finish the episode when
/// that tick had one wave player of ours or less, or nothing of ours ran since. EP_LOCK: a builder still in here when
/// the next tick's starts (not expected: the mixer finishes a tick first) makes that one skip, its count goes on.
unsafe fn close_tick(tick: u32) {
    if EP_LOCK.swap(true, Ordering::Acquire) { OUT_OF_ORDER.fetch_add(1, Ordering::Relaxed); return; }
    close_locked(tick);
    EP_LOCK.store(false, Ordering::Release);
}
unsafe fn close_locked(tick: u32) {
    let at = TICK_AT.swap(tick, Ordering::Relaxed);
    let n = TICK_N.swap(0, Ordering::Relaxed);
    let gap = tick.wrapping_sub(at) > 1;
    let ep = &mut *EPISODE.0.get();
    let wp = [TICK_WP[0].load(Ordering::Relaxed), TICK_WP[1].load(Ordering::Relaxed)];
    let h = [TICK_H[0].load(Ordering::Relaxed), TICK_H[1].load(Ordering::Relaxed)];
    // the closed tick's outgoing wave player, if any; then the one for this tick (from the closed tick: it is the one
    // just before this one unless nothing of ours ran in between)
    let was = MUTE_WP.load(Ordering::Relaxed);
    MUTE_WP.store(outgoing(n, wp, h, SOLO_WP.load(Ordering::Relaxed), gap), Ordering::Relaxed);
    if gap { SOLO_WP.store(0, Ordering::Relaxed); } else if n == 1 { SOLO_WP.store(wp[0], Ordering::Relaxed); }
    if n >= 2 {
        OVERLAP_TICKS.fetch_add(1, Ordering::Relaxed);
        let pk = [f(&TICK_PK[0]), f(&TICK_PK[1])];
        if ep.len == 0 {
            *ep = Episode { len: 0, max_n: n, muted: 0, wp, h, pk };
        } else {
            ep.max_n = ep.max_n.max(n);
            for i in 0..2 { for j in 0..2 { if wp[i] == ep.wp[j] { ep.pk[j] = ep.pk[j].max(pk[i]); } } }
        }
        if was != 0 && (wp[0] == was || wp[1] == was) { ep.muted += 1; }
        ep.len += 1;
        if gap { finish(ep, 0); }
    } else if ep.len > 0 {
        // the tick after the episode (what came later, a gap, does not change who played on in it)
        let how = if n == 0 { 0 } else if wp[0] == ep.wp[0] { 1 } else if wp[0] == ep.wp[1] { 2 } else { 3 };
        finish(ep, how);
    }
}
/// Publish the episode: DONE_SEQ is odd while the fields are being written (a seqlock; take_overlap reads again).
fn finish(ep: &mut Episode, how: u32) {
    DONE_SEQ.fetch_add(1, Ordering::Relaxed);
    std::sync::atomic::fence(Ordering::Release);
    DONE_LEN.store(ep.len, Ordering::Relaxed);
    DONE_N.store(ep.max_n, Ordering::Relaxed);
    DONE_H.store((ep.h[0] as u64) << 32 | ep.h[1] as u64, Ordering::Relaxed);
    DONE_PK.store((ep.pk[0].to_bits() as u64) << 32 | ep.pk[1].to_bits() as u64, Ordering::Relaxed);
    DONE_HOW.store(if ep.wp[0] == ep.wp[1] { 4 } else { how }, Ordering::Relaxed);
    DONE_MUTED.store(ep.muted, Ordering::Relaxed);
    DONE_SEQ.fetch_add(1, Ordering::Release);
    ep.len = 0;
}

/// The wave player that gets silence in the next tick, from the tick before it (`gap`: nothing of ours ran in between):
/// with exactly two of ours (`wp`, their headroom `hb` as f32 bits), of different songs, the one that had been playing
/// alone (`solo`) is the carrier's outgoing song. Anything else (the same song twice = another radio of the station, a
/// headroom that is not one, more than two, or neither of them the one from before) keeps our audio in all of them.
fn outgoing(n: u32, wp: [usize; 2], hb: [u32; 2], solo: usize, gap: bool) -> usize {
    let real = |b: u32| { let h = f32::from_bits(b); h.is_finite() && h.abs() <= HEADROOM_MAX };
    if gap || n != 2 || solo == 0 || wp[0] == wp[1] || hb[0] == hb[1] || !real(hb[0]) || !real(hb[1]) { return 0; }
    if wp[0] == solo { wp[0] } else if wp[1] == solo { wp[1] } else { 0 }
}

/// Link thread: the overlap episode finished since the last call, as a log line.
pub fn take_overlap() -> Option<String> {
    let last = TAKEN.load(Ordering::Relaxed);
    let (mut seq, mut len, mut n, mut h, mut pk, mut how, mut muted) = (0, 0, 0, 0, 0, 0, 0);
    let mut read = false;
    for _ in 0..100 {
        seq = DONE_SEQ.load(Ordering::Acquire);
        if seq == last { return None; }
        if seq & 1 != 0 { std::hint::spin_loop(); continue; }
        len = DONE_LEN.load(Ordering::Relaxed);
        n = DONE_N.load(Ordering::Relaxed);
        h = DONE_H.load(Ordering::Relaxed);
        pk = DONE_PK.load(Ordering::Relaxed);
        how = DONE_HOW.load(Ordering::Relaxed);
        muted = DONE_MUTED.load(Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Acquire);
        if DONE_SEQ.load(Ordering::Relaxed) == seq { read = true; break; }
    }
    if !read { return None; } // being written all along: the next call
    TAKEN.store(seq, Ordering::Relaxed);
    let db = |b: u64| f32::from_bits(b as u32);
    let (h0, h1, p0, p1) = (db(h >> 32), db(h), db(pk >> 32), db(pk));
    let what = if h0.to_bits() == h1.to_bits() { "the same song" } else { "different songs" };
    let after = match how {
        1 => "the first played on", 2 => "the second played on", 3 => "another one played on",
        4 => "one wave player twice in a tick", _ => "none of ours after it",
    };
    let more = (seq.wrapping_sub(last) / 2).saturating_sub(1); // two steps per episode
    Some(format!("{n} wave players of the station for {len} ticks ({:.2} s): {what}, headroom {h0:+.2} / {h1:+.2} dB, the game's own peak {p0:.3} / {p1:.3}; {after}{}{}",
        len as f64 * FRAMES as f64 / SR,
        if muted > 0 { format!("; the outgoing one got silence in {muted} of them") } else { String::new() },
        if more > 0 { format!(" ({more} more not shown)") } else { String::new() }))
}

pub fn installed() -> bool { INSTALLED.load(Ordering::SeqCst) }
pub fn feeding() -> bool { FEED.load(Ordering::Relaxed) }
/// Yandex Music was just lowered (Some(true)) or put back (Some(false)) since the last call; for diag.rs.
pub fn take_volume_event() -> Option<bool> {
    match VOL_EVENT.swap(0, Ordering::Relaxed) { 1 => Some(true), 2 => Some(false), _ => None }
}
/// Counts Yandex Music's volume changes (lowered, put back); for beat.rs.
pub fn volume_gen() -> u32 { VOL_GEN.load(Ordering::Relaxed) }

/// Multiply captured samples by this (1/V_LOW while Yandex Music is lowered).
pub fn capture_gain() -> f32 { f(&COMP) }

/// Our station's sound id as the game has it now (0xffff = none yet; 0x10000 = hook not in).
pub fn sound_id() -> u32 {
    let clone = CLONE.load(Ordering::Relaxed);
    if clone == 0 { 0x10000 } else { unsafe { core::ptr::read_unaligned((clone + ST_SOUND_ID) as *const u16) as u32 } }
}

/// Headroom (dB) of the carrier song our audio last went out on; NaN before the first block.
pub fn carrier_db() -> f32 { f(&CARRIER_DB) }

/// Extra delay of what the player hears vs the capture clock while our audio goes through the game (s).
pub fn delay_s() -> f64 {
    if !FEED.load(Ordering::Relaxed) || !PRIMED.load(Ordering::Relaxed) { return 0.0; }
    f(&QAVG) as f64 / SR + OUT_LATENCY
}

fn station_level_path() -> std::path::PathBuf {
    crate::our_dir().join("yandex_radio_level.txt")
}

pub fn load_station_level() {
    let level = std::fs::read_to_string(station_level_path())
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .filter(|&level| level <= 100)
        .unwrap_or(100);
    STATION_LEVEL.store(level, Ordering::Relaxed);
}

pub fn station_level() -> u32 {
    STATION_LEVEL.load(Ordering::Relaxed)
}

pub fn adjust_station_level(step: i32) -> bool {
    let current = station_level();
    let level = (current as i32 + step).clamp(0, 100) as u32;
    if current == level { return false; }
    STATION_LEVEL.store(level, Ordering::Relaxed);
    log(&format!("inject: Yandex Music station volume {level}%"));
    let path = station_level_path();
    let temp = path.with_extension("tmp");
    if let Err(e) = std::fs::write(&temp, format!("{level}\n")).and_then(|_| std::fs::rename(&temp, &path)) {
        log(&format!("inject: could not save station volume: {e}"));
    }
    true
}

/// Capture thread: one packet, interleaved stereo f32 as captured (None = silent packet of `frames`).
pub fn push(data: Option<&[f32]>, frames: usize, now: f64) {
    if !FEED.load(Ordering::Relaxed) || frames == 0 { return; }
    if now < f64::from_bits(HOLD_UNTIL.load(Ordering::Relaxed)) { return; }
    let comp = f(&COMP);
    if let Some(d) = data {
        let peak = d.iter().fold(0f32, |m, x| m.max(x.abs())) * comp;
        if peak > PEAK_MAX {
            // the volume is ramping (or someone raised Yandex Music): this would be painfully loud; hold a bit
            GATED.fetch_add(1, Ordering::Relaxed);
            HOLD_UNTIL.store((now + 0.3).to_bits(), Ordering::Relaxed);
            return;
        }
    }
    crate::loud::measure(data, frames, comp);
    let mut w = W.load(Ordering::Relaxed);
    for i in 0..frames {
        let at = (w as usize & (NFR - 1)) * 2;
        let (l, r) = match data { Some(d) => (d[2 * i] * comp, d[2 * i + 1] * comp), None => (0.0, 0.0) };
        RING[at].store(l.to_bits(), Ordering::Relaxed);
        RING[at + 1].store(r.to_bits(), Ordering::Relaxed);
        w = w.wrapping_add(1);
    }
    W.store(w, Ordering::Release);
}

/// Build the 256-frame block for one tick from the ring (or silence).
unsafe fn build(blk: &mut [f32; FRAMES * 3]) {
    let w = W.load(Ordering::Acquire);
    let mut r = R.load(Ordering::Relaxed);
    let mut avail = w.wrapping_sub(r);
    let mut ok = false;
    if !FEED.load(Ordering::Relaxed) || avail > NFR as u32 {
        r = w; PRIMED.store(false, Ordering::Relaxed);
    } else {
        if avail > HIGH { r = w.wrapping_sub(PREROLL); avail = PREROLL; SKIPS.fetch_add(1, Ordering::Relaxed); }
        if !PRIMED.load(Ordering::Relaxed) && avail >= PREROLL { PRIMED.store(true, Ordering::Relaxed); }
        if PRIMED.load(Ordering::Relaxed) {
            if avail >= FRAMES as u32 { ok = true; } else { PRIMED.store(false, Ordering::Relaxed); UNDERRUNS.fetch_add(1, Ordering::Relaxed); }
        }
    }
    let want = crate::loud::target_db();
    let level = STATION_LEVEL.load(Ordering::Relaxed) as f32 / 100.0;
    if ok {
        // a local file's loudness gain (loud.rs): ramped, across the block sample by sample
        let cur = f(&NORM_DB);
        let step = crate::loud::RAMP_DB_PER_S * FRAMES as f32 / SR as f32;
        let next = if want > cur { (cur + step).min(want) } else { (cur - step).max(want) };
        NORM_DB.store(next.to_bits(), Ordering::Relaxed);
        let g = f(&GAIN);
        let g0 = g * 10f32.powf(cur / 20.0) * f(&MIXED_LEVEL);
        let dg = (g * 10f32.powf(next / 20.0) * level - g0) / FRAMES as f32;
        for k in 0..FRAMES {
            let gk = g0 + dg * k as f32;
            let at = ((r as usize + k) & (NFR - 1)) * 2;
            let (l, rr) = (f32::from_bits(RING[at].load(Ordering::Relaxed)) * gk, f32::from_bits(RING[at + 1].load(Ordering::Relaxed)) * gk);
            blk[k] = l; blk[FRAMES + k] = rr; blk[2 * FRAMES + k] = (l + rr) * 0.5;
        }
        r = r.wrapping_add(FRAMES as u32);
        BLOCKS.fetch_add(1, Ordering::Relaxed);
    } else {
        blk.fill(0.0);
        NORM_DB.store(want.to_bits(), Ordering::Relaxed); // nothing playing: no ramp to hear
    }
    MIXED_LEVEL.store(level.to_bits(), Ordering::Relaxed);
    R.store(r, Ordering::Relaxed);
    let q = w.wrapping_sub(r).min(NFR as u32);
    QUEUED.store(q, Ordering::Relaxed);
    let a = f(&QAVG);
    QAVG.store((a + (q as f32 - a) * 0.005).to_bits(), Ordering::Relaxed);
}

unsafe fn replace(wp: usize) {
    let clone = CLONE.load(Ordering::Relaxed);
    if clone == 0 { return; }
    let target = core::ptr::read_unaligned((clone + ST_SOUND_ID) as *const u16);
    if target == 0xffff || core::ptr::read_unaligned((wp + WP_SOUND_ID) as *const u16) != target { return; }
    let image = IMAGE.load(Ordering::Relaxed);
    let g = rq(image + G_OUT); if g == 0 { return; }
    let ob = rq(g + OUT_BUFS); if ob == 0 { return; }
    let a = rq(image + G_AUDIO); if a == 0 { return; }
    let tick = rd(a + AUDIO_TICK);
    HITS.fetch_add(1, Ordering::Relaxed);
    let cell = BLK.0.get();
    let par = (tick & 1) as usize;
    let old = CLOCK.load(Ordering::Acquire);
    let mut lost = false;
    if old != tick && CLOCK.compare_exchange(old, tick, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
        close_tick(tick);
        build(&mut (*cell)[par]);
        READY.store(tick, Ordering::Release);
    } else {
        // another wave player of the station builds this tick's block: wait for it (microseconds); if that takes too
        // long this wave player gets silence (the shared block is the builder's: never written here)
        let mut n = 0;
        while READY.load(Ordering::Acquire) != tick {
            n += 1;
            if n > 20000 { SPINS_LOST.fetch_add(1, Ordering::Relaxed); lost = true; break; }
            std::hint::spin_loop();
        }
    }
    // the carrier's outgoing song (MUTE_WP, set by this tick's builder before READY): silence, so our audio is not
    // heard twice while the next song starts
    let muted = !lost && wp == MUTE_WP.load(Ordering::Relaxed);
    if muted { MUTED.fetch_add(1, Ordering::Relaxed); }
    let blk: &[f32; FRAMES * 3] = if lost || muted { &SILENT } else { &(*cell)[par] };
    // the game will play this wave player at -headroom: raise our block by it (per wave player: two of the station's
    // can overlap at a song change, each with its own song's headroom)
    let h = core::ptr::read_unaligned((wp + WP_HEADROOM) as *const f32);
    let hg = if h.is_finite() && h.abs() <= HEADROOM_MAX {
        if !muted { CARRIER_DB.store(h.to_bits(), Ordering::Relaxed); }
        10f32.powf(h / 20.0)
    } else { 1.0 };
    let ch = (core::ptr::read_unaligned((wp + WP_CHANNELS) as *const u16) as usize).min(8);
    // diagnostics (OVERLAP_TICKS): this wave player in this tick, and the game's own peak in its first channel
    let mut pk = 0f32;
    if cfg!(feature = "dev") {
        if let Some(slot) = (0..ch).map(|i| core::ptr::read_unaligned((wp + WP_SLOTS + 2 * i) as *const u16)).find(|&s| s != 0xffff) {
            let src = (ob + slot as usize * 0x400) as *const f32;
            for k in 0..FRAMES { pk = pk.max((*src.add(k)).abs()); }
        }
    }
    // not a wave player that gave up waiting (lost): its builder may not have closed the tick before yet; nor one whose
    // tick a newer tick's builder already closed (counted, see OUT_OF_ORDER)
    let late = !lost && TICK_AT.load(Ordering::Relaxed) != tick;
    if late { OUT_OF_ORDER.fetch_add(1, Ordering::Relaxed); }
    let i = if lost || late { usize::MAX } else { TICK_N.fetch_add(1, Ordering::Relaxed) as usize };
    if i < 2 {
        TICK_WP[i].store(wp, Ordering::Relaxed);
        TICK_H[i].store(h.to_bits(), Ordering::Relaxed);
        TICK_PK[i].store(pk.to_bits(), Ordering::Relaxed);
    }
    // A newer builder can close the tick between the check above and these stores. We cannot retract the
    // registration after its reset, but must flag the session even when the builders never held EP_LOCK together.
    // CLOCK also catches an older builder resuming close_tick after a newer builder already finished it.
    if !lost && !late && (TICK_AT.load(Ordering::Relaxed) != tick || CLOCK.load(Ordering::Relaxed) != tick) {
        OUT_OF_ORDER.fetch_add(1, Ordering::Relaxed);
    }
    for i in 0..ch {
        let slot = core::ptr::read_unaligned((wp + WP_SLOTS + 2 * i) as *const u16);
        if slot == 0xffff { continue; }
        let src = if ch == 1 { &blk[2 * FRAMES..3 * FRAMES] } else { &blk[(i & 1) * FRAMES..(i & 1) * FRAMES + FRAMES] };
        let dst = (ob + slot as usize * 0x400) as *mut f32;
        for (k, v) in src.iter().enumerate() { *dst.add(k) = v * hg; }
    }
}

/// Slot 0 of the wave player vtable. rax of the game's function is passed through as it is.
unsafe extern "system" fn generate_hook(wp: usize) -> usize {
    INFLIGHT.fetch_add(1, Ordering::SeqCst);
    let orig: unsafe extern "system" fn(usize) -> usize = std::mem::transmute(IMAGE.load(Ordering::Relaxed) + FN_GENERATE);
    let r = orig(wp);
    if r & 0xff != 0 {
        replace(wp);
        #[cfg(feature = "dev")] crate::rec::on_block(IMAGE.load(Ordering::Relaxed), wp);
    }
    INFLIGHT.fetch_sub(1, Ordering::SeqCst);
    r
}

unsafe fn write_slot(slot: usize, v: usize) -> bool {
    let mut old = 0u32;
    if VirtualProtect(slot as *const _, 8, PAGE_READWRITE, &mut old) == 0 { return false; }
    core::ptr::write_volatile(slot as *mut usize, v);
    let mut tmp = 0u32;
    VirtualProtect(slot as *const _, 8, old, &mut tmp);
    true
}

pub unsafe fn install(image: usize, clone: usize) -> Result<(), String> {
    if INSTALLED.load(Ordering::SeqCst) { return Ok(()); }
    if clone == 0 { return Err("no clone".into()); }
    let slot = image + VT_WAVE_PLAYER;
    let cur = rq(slot);
    if cur != image + FN_GENERATE {
        return Err(format!("wave player vtable slot 0 reads image+{:#x} (want image+{FN_GENERATE:#x}): other game build or another hook; not installed",
            cur.wrapping_sub(image)));
    }
    let sid = rd(clone + ST_SOUND_ID) & 0xffff;
    // the clone's asset must name no submix effect (VI-Patch: the known effect plays the left channel on both sides);
    // setup.rs zeroes the asset's +0x18..+0x40, and 0 is not "none"
    let asset = rq(clone + ST_ASSET);
    if asset != 0 && rd(asset + AS_EFFECT) != 0xffff_ffff {
        log(&format!("inject: clone asset effect {:#x} -> none", rd(asset + AS_EFFECT)));
        core::ptr::write_unaligned((asset + AS_EFFECT) as *mut u32, 0xffff_ffff);
    }
    IMAGE.store(image, Ordering::SeqCst);
    SLOT.store(slot, Ordering::SeqCst);
    CLONE.store(clone, Ordering::SeqCst);
    if !write_slot(slot, generate_hook as *const () as usize) { return Err("VirtualProtect on the vtable failed".into()); }
    INSTALLED.store(true, Ordering::SeqCst);
    // the carrier: let our station's music stream be created (we overwrite everything it plays)
    crate::silence::set_pass(true);
    let when = if sid == 0xffff { " (none yet: the game gives one when the station first plays)" } else { "" };
    log(&format!("inject: wave player hook in (vtable image+{VT_WAVE_PLAYER:#x}), station sound id {sid:#x}{when}, guard passes the clone's streams"));
    Ok(())
}

/// DLL detach: guard blocks again, vtable slot back, wait for calls still in our code.
pub unsafe fn teardown() {
    if !INSTALLED.swap(false, Ordering::SeqCst) { return; }
    FEED.store(false, Ordering::SeqCst);
    crate::silence::set_pass(false);
    let image = IMAGE.load(Ordering::SeqCst);
    write_slot(SLOT.load(Ordering::SeqCst), image + FN_GENERATE);
    CLONE.store(0, Ordering::SeqCst);
    let t0 = Instant::now();
    while INFLIGHT.load(Ordering::SeqCst) != 0 && t0.elapsed() < Duration::from_millis(500) { std::thread::sleep(Duration::from_millis(1)); }
    std::thread::sleep(Duration::from_millis(20)); // a call that read the slot just before the write
    log(&format!("inject: hook removed (station hits {}, blocks {}, underruns {}, skips {})",
        HITS.load(Ordering::Relaxed), BLOCKS.load(Ordering::Relaxed), UNDERRUNS.load(Ordering::Relaxed), SKIPS.load(Ordering::Relaxed)));
}

/// inject.py call vi_inject_gain <hex>: output gain in 1/1000 (0x3e8 = 1.0).
#[no_mangle]
pub unsafe extern "system" fn vi_inject_gain(p: *const u64) -> u32 {
    if p.is_null() { return 1; }
    let g = (*p as f32 / 1000.0).clamp(0.0, 8.0);
    GAIN.store(g.to_bits(), Ordering::SeqCst);
    log(&format!("inject: gain {g:.3}"));
    0
}

pub fn stats() -> String {
    format!("station hits {} blocks {} underruns {} skips {} lost {} gated {} queued {:.0} ms local-file gain {:+.1} dB overlap {} ticks ({} out of order) muted {}",
        HITS.load(Ordering::Relaxed), BLOCKS.load(Ordering::Relaxed), UNDERRUNS.load(Ordering::Relaxed),
        SKIPS.load(Ordering::Relaxed), SPINS_LOST.load(Ordering::Relaxed), GATED.load(Ordering::Relaxed),
        QUEUED.load(Ordering::Relaxed) as f64 * 1000.0 / SR, f(&NORM_DB), OVERLAP_TICKS.load(Ordering::Relaxed),
        OUT_OF_ORDER.load(Ordering::Relaxed), MUTED.load(Ordering::Relaxed))
}

// ---- Yandex Music's own output (runs on the link thread; COM initialized there) ----

fn vol_file() -> std::path::PathBuf { crate::our_dir().join("yandex_radio_volume.txt") }

pub(crate) fn spotify_pids() -> Vec<u32> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap as isize == -1 { return out; }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut e) != 0;
        while ok {
            let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            if crate::player::is_executable(&e.szExeFile[..n]) { out.push(e.th32ProcessID); }
            ok = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    out
}

/// Every audio session of a Yandex Music process on every active output device.
unsafe fn spotify_sessions() -> Vec<ISimpleAudioVolume> {
    let pids = spotify_pids();
    let mut out = Vec::new();
    if pids.is_empty() { return out; }
    let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return out };
    let Ok(col) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return out };
    for i in 0..col.GetCount().unwrap_or(0) {
        let Ok(dev) = col.Item(i) else { continue };
        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
        let Ok(se) = mgr.GetSessionEnumerator() else { continue };
        for j in 0..se.GetCount().unwrap_or(0) {
            let Ok(c) = se.GetSession(j) else { continue };
            let Ok(c2) = c.cast::<IAudioSessionControl2>() else { continue };
            if !pids.contains(&c2.GetProcessId().unwrap_or(0)) { continue; }
            if let Ok(v) = c.cast::<ISimpleAudioVolume>() { out.push(v); }
        }
    }
    out
}

/// Yandex Music's volume while it plays through the game. Owned by the link thread.
pub struct PlayerVolume {
    /// the volume (and Yandex Music's own mute) to put back, saved when we first lowered it; None = we have not lowered it
    saved: Option<(f32, bool)>,
    restore_due: Option<Instant>,
    last_check: Option<Instant>,
}

impl PlayerVolume {
    /// Start of the link thread: a volume left low by a crash is put back.
    pub fn new() -> Self {
        let mut s = PlayerVolume { saved: None, restore_due: None, last_check: None };
        let lock = FileLock::take();
        // no lock: an older guard is restoring right now; the file stays its job
        if let (Some(_), Ok(t)) = (&lock, std::fs::read_to_string(vol_file())) {
            let (v, m) = parse_saved(&t);
            s.saved = Some((v, m));
            log(&format!("inject: Yandex Music volume was left lowered (crash?); putting back {v:.2}"));
            // take the file over: an older guard still waiting for Yandex Music then leaves it alone. Our guard first, so
            // a crash in between still has one (the old guard until the write, ours after it)
            spawn_guard();
            let _ = std::fs::write(vol_file(), saved_line(v, m));
        }
        drop(lock);
        if s.saved.is_some() { s.restore_now(); }
        s
    }

    /// Lower desktop output only while our station has an active capture stream.
    /// `playing` is the last player status and determines the volume ramp.
    pub fn tick(&mut self, on: bool, playing: bool) {
        if on {
            self.restore_due = None;
            // (re)lower every 2 s at most: Yandex Music makes its session when it starts playing, and a user may raise it
            if self.last_check.map(|t| t.elapsed() < Duration::from_secs(2)).unwrap_or(false) && FEED.load(Ordering::Relaxed) { return; }
            self.last_check = Some(Instant::now());
            unsafe { self.lower(playing); }
        } else {
            if FEED.swap(false, Ordering::SeqCst) { log("inject: feeding off"); }
            if self.saved.is_some() {
                // after the link paused Yandex Music, so its full-volume tail is not heard
                let due = *self.restore_due.get_or_insert_with(|| Instant::now() + Duration::from_millis(600));
                if Instant::now() >= due { self.restore_now(); }
            }
        }
    }

    unsafe fn lower(&mut self, playing: bool) {
        let sess = spotify_sessions();
        if sess.is_empty() { return; }
        let mut changed = false;
        for v in &sess {
            let Ok(cur) = v.GetMasterVolume() else { continue };
            // muted (in the volume mixer) silences the capture too: unmute while we play, mute again after
            let Ok(muted) = v.GetMute().map(|b| b.as_bool()) else { continue };
            if cur > V_LOW * 1.5 || muted {
                if self.saved.is_none() {
                    // never lower without the recovery file: no lock now, try again at the next tick
                    let Some(_lock) = FileLock::take() else { return };
                    let keep = cur;
                    // no file = nothing could put the volume back after the game exits: then do not lower at all
                    if let Err(e) = std::fs::write(vol_file(), saved_line(keep, muted)) {
                        if !WRITE_WARNED.swap(true, Ordering::Relaxed) { log(&format!("inject: cannot write the volume file ({e}); Yandex Music is not lowered")); }
                        return;
                    }
                    self.saved = Some((keep, muted));
                    spawn_guard();
                }
            }
            if cur > V_LOW * 1.5 || muted {
                if v.SetMasterVolume(V_LOW, std::ptr::null()).is_err() { continue; }
                changed = true;
            }
            if muted && v.SetMute(false, std::ptr::null()).is_ok() { changed = true; }
        }
        if changed {
            let hold = if playing { HOLD } else { HOLD_PAUSED };
            HOLD_UNTIL.store((crate::beat::now_s() + hold.as_secs_f64()).to_bits(), Ordering::SeqCst);
            log(&format!("inject: Yandex Music lowered to {V_LOW} (was {:.2}); its audio goes through the game", self.saved.map_or(1.0, |s| s.0)));
            VOL_EVENT.store(1, Ordering::Relaxed);
            VOL_GEN.fetch_add(1, Ordering::Relaxed);
        }
        COMP.store((1.0 / V_LOW).to_bits(), Ordering::SeqCst);
        if !FEED.swap(true, Ordering::SeqCst) { log("inject: feeding on"); }
    }

    fn restore_now(&mut self) {
        FEED.store(false, Ordering::SeqCst);
        COMP.store(1f32.to_bits(), Ordering::SeqCst);
        let (v, muted) = self.saved.unwrap_or((1.0, false));
        let sess = unsafe { spotify_sessions() };
        let lock = FileLock::take();
        // Yandex Music closed (or no session yet): Windows keeps the low volume for it. Or a call failed, or no lock. Either
        // way: keep the file and try again in 5 s
        if lock.is_none() || sess.is_empty() || !unsafe { put_back(&sess, v, muted) } {
            self.restore_due = Some(Instant::now() + Duration::from_secs(5));
            return;
        }
        self.saved = None;
        let _ = std::fs::remove_file(vol_file());
        drop(lock);
        self.restore_due = None;
        log(&format!("inject: Yandex Music volume back to {v:.2}{} ({} sessions)", if muted { ", muted" } else { "" }, sess.len()));
        VOL_EVENT.store(2, Ordering::Relaxed);
        VOL_GEN.fetch_add(1, Ordering::Relaxed);
    }

    /// Link thread exit (unload): put the volume back now.
    pub fn shutdown(&mut self) {
        FEED.store(false, Ordering::SeqCst);
        if self.saved.is_some() { self.restore_now(); }
    }
}

impl Drop for PlayerVolume {
    /// A panic in the link thread (lib.rs log_panics) unwinds past link.rs's shutdown(): put the volume back here, or
    /// Yandex Music stays at -80 dB until the game exits and the exit guard does it. COM is still up on the thread then.
    /// A failed put-back (Yandex Music between sessions, an audio device change, the file lock busy) is normally tried
    /// again by the next link tick; none comes now, so it is tried here a few more times first.
    fn drop(&mut self) {
        if !std::thread::panicking() { return; }
        self.shutdown();
        for _ in 0..4 {
            if self.saved.is_none() { return; }
            std::thread::sleep(Duration::from_secs(1));
            self.restore_now();
        }
        if self.saved.is_some() { log("inject: Yandex Music volume not put back; the exit guard does it when the game exits"); }
    }
}

/// A named mutex shared by the game and every guard, held around each read, write and delete of the volume file
/// (and a guard's restore), so no one sees a half-written file or restores between another's check and write.
/// None after 3 s or on an error: the caller skips the file step and tries again later (a timeout is no ownership).
struct FileLock(windows_sys::Win32::Foundation::HANDLE);
impl FileLock {
    fn take() -> Option<FileLock> {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
        let name: Vec<u16> = "Local\\yandex_radio_volume_file".encode_utf16().chain(Some(0)).collect();
        unsafe {
            let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if h.is_null() { return None; }
            match WaitForSingleObject(h, 3000) {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Some(FileLock(h)),
                _ => { CloseHandle(h); None }
            }
        }
    }
}
impl Drop for FileLock {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::System::Threading::ReleaseMutex(self.0); windows_sys::Win32::Foundation::CloseHandle(self.0); }
    }
}

/// The volume file: "<volume>[ muted] pid=<game pid>" ("muted": Yandex Music was muted in the volume mixer before we
/// unmuted it; pid: the game that owns the file, so the guard of an older game leaves a newer game's file alone).
/// Files without a pid (older builds) are read too.
fn saved_line(v: f32, muted: bool) -> String {
    format!("{v}{} pid={}", if muted { " muted" } else { "" }, std::process::id())
}
fn saved_owner(t: &str) -> Option<u32> {
    t.split_whitespace().find_map(|x| x.strip_prefix("pid=")).and_then(|x| x.parse().ok())
}
fn parse_saved(t: &str) -> (f32, bool) {
    let mut it = t.split_whitespace();
    let v = it.next().and_then(|x| x.parse::<f32>().ok()).filter(|v| *v >= 0.0 && *v <= 1.0).unwrap_or(1.0);
    (v, it.next() == Some("muted"))
}

#[cfg(test)]
mod tests {
    use super::{parse_saved, saved_owner};

    #[test]
    fn overlap_episodes_are_logged() {
        use super::*;
        let reg = |wp: usize, h: f32, pk: f32| {
            let i = TICK_N.fetch_add(1, Ordering::Relaxed) as usize;
            if i < 2 { TICK_WP[i].store(wp, Ordering::Relaxed); TICK_H[i].store(h.to_bits(), Ordering::Relaxed); TICK_PK[i].store(pk.to_bits(), Ordering::Relaxed); }
        };
        unsafe {
            close_tick(100); reg(1, 2.67, 0.5);                    // one wave player
            close_tick(101); reg(1, 2.67, 0.01); reg(2, 2.16, 0.6); // the carrier's next song starts
            close_tick(102); reg(1, 2.67, 0.0); reg(2, 2.16, 0.7);
            close_tick(103); reg(2, 2.16, 0.7);                    // the new song alone
            close_tick(104); reg(2, 2.16, 0.7);
            let s = take_overlap().unwrap();
            assert!(s.starts_with("2 wave players of the station for 2 ticks (0.01 s): different songs, headroom +2.67 / +2.16 dB, the game's own peak 0.010 / 0.700; the second played on"), "{s}");
            // the outgoing song (1) got silence from the episode's second tick on (the first is only known after it)
            assert!(s.ends_with("; the outgoing one got silence in 1 of them"), "{s}");
            assert_eq!(MUTE_WP.load(Ordering::Relaxed), 0, "the new song alone: nobody silenced");
            assert_eq!(SOLO_WP.load(Ordering::Relaxed), 2);
            assert!(take_overlap().is_none());
            // the same song twice (another radio), then nothing of ours for a while
            close_tick(105); reg(2, 2.16, 0.7); reg(3, 2.16, 0.2);
            close_tick(106);
            close_tick(300);
            let s = take_overlap().unwrap();
            assert!(s.contains("for 1 ticks") && s.contains("the same song") && s.ends_with("none of ours after it"), "{s}");
            assert_eq!(SOLO_WP.load(Ordering::Relaxed), 0, "nothing of ours in between: no wave player from before");
            // the new song alone for one tick, then nothing of ours for a while: it still played on
            close_tick(400); reg(4, 1.0, 0.1); reg(5, -1.0, 0.3);
            close_tick(401); reg(5, -1.0, 0.3);
            close_tick(600);
            let s = take_overlap().unwrap();
            assert!(s.ends_with("the second played on"), "{s}");
            assert!(take_overlap().is_none());
        }
    }

    #[test]
    fn only_the_carriers_outgoing_song_is_silenced() {
        use super::outgoing;
        let (a, b) = (2.67f32.to_bits(), 2.16f32.to_bits());
        assert_eq!(outgoing(2, [1, 2], [a, b], 1, false), 1, "the next song started: the one from before goes quiet");
        assert_eq!(outgoing(2, [2, 1], [b, a], 1, false), 1, "whatever order they ran in");
        assert_eq!(outgoing(2, [1, 2], [a, a], 1, false), 0, "the same song: another radio of the station keeps ours");
        assert_eq!(outgoing(2, [1, 2], [a, b], 3, false), 0, "neither was playing before (tuned in to two at once)");
        assert_eq!(outgoing(2, [1, 2], [a, b], 0, false), 0, "nothing known from before");
        assert_eq!(outgoing(2, [1, 2], [a, b], 1, true), 0, "nothing of ours in between: not the tick before");
        assert_eq!(outgoing(3, [1, 2], [a, b], 1, false), 0, "three of ours: keep all");
        assert_eq!(outgoing(1, [1, 0], [a, 0], 1, false), 0, "one alone");
        assert_eq!(outgoing(2, [1, 1], [a, b], 1, false), 0, "one wave player twice");
        assert_eq!(outgoing(2, [1, 2], [f32::NAN.to_bits(), b], 1, false), 0, "not a headroom");
        assert_eq!(outgoing(2, [1, 2], [a, 99f32.to_bits()], 1, false), 0, "not a headroom");
    }

    #[test]
    fn saved_volume_legacy_and_muted() {
        assert_eq!(parse_saved("0.42\r\n"), (0.42, false));
        assert_eq!(parse_saved("0.00016"), (0.00016, false));
        assert_eq!(parse_saved("0 muted"), (0.0, true));
        assert_eq!(parse_saved("0.0001 muted"), (0.0001, true));
        assert_eq!(parse_saved("0.42 muted"), (0.42, true));
        for invalid in ["NaN", "inf", "-0.1", "1.1", ""] {
            assert_eq!(parse_saved(invalid), (1.0, false));
        }
        assert_eq!(parse_saved("0.42 pid=1234"), (0.42, false));
        assert_eq!(parse_saved("0 muted pid=1234\r\n"), (0.0, true));
        assert_eq!(saved_owner("0 muted pid=1234\r\n"), Some(1234));
        assert_eq!(saved_owner("0.42 pid=77"), Some(77));
        assert_eq!(saved_owner("0.42 muted"), None);
        assert_eq!(saved_owner("0.42 pid=x"), None);
    }
}

/// Put Yandex Music's sessions back: volume `v` on those still at our low level, and the mute it had. False if a call
/// failed (then the caller keeps the volume file and tries again).
unsafe fn put_back(sess: &[ISimpleAudioVolume], v: f32, muted: bool) -> bool {
    let mut ok = true;
    for s in sess {
        if muted && s.SetMute(true, std::ptr::null()).is_err() { ok = false; continue; }
        match s.GetMasterVolume() {
            Ok(cur) => { if cur <= V_LOW * 1.5 && s.SetMasterVolume(v, std::ptr::null()).is_err() { ok = false; } }
            Err(_) => { ok = false; }
        }
    }
    ok
}

// ---- the exit guard: Yandex Music's volume back after the game exits ----
//
// A normal game exit ends our threads without running any of our code (ExitProcess), and Windows keeps the per-app
// volume, so Yandex Music would stay at -80 dB until the next game start. The first time we lower it we start
// `rundll32 <this dll>,vi_guard <game pid>`: it waits for the game process to end and, if the volume file is still
// there (we never put it back), restores it. One guard per game process (named mutex).

static WRITE_WARNED: AtomicBool = AtomicBool::new(false);
static GUARD_SPAWNED: AtomicBool = AtomicBool::new(false);

fn spawn_guard() {
    if GUARD_SPAWNED.swap(true, Ordering::SeqCst) { return; }
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let dll = crate::our_path();
    let rundll = std::path::PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())).join("System32").join("rundll32.exe");
    let args = format!("\"{}\",vi_guard {}", dll.display(), std::process::id());
    let spawn = |flags: u32| std::process::Command::new(&rundll).raw_arg(&args).creation_flags(flags)
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
    // out of the game's job object if it has one (a kill-on-close job would end the guard with the game)
    match spawn(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB).or_else(|_| spawn(CREATE_NO_WINDOW)) {
        Ok(c) => log(&format!("inject: exit guard started (pid {})", c.id())),
        Err(e) => { log(&format!("inject: exit guard could not start: {e}")); GUARD_SPAWNED.store(false, Ordering::SeqCst); }
    }
}

/// rundll32 entry (runs in the guard process, not in the game): wait for the game, then put Yandex Music's volume back.
#[no_mangle]
pub unsafe extern "system" fn vi_guard(_hwnd: usize, _hinst: usize, cmd: *const u8, _show: i32) {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_INVALID_PARAMETER};
    use windows_sys::Win32::System::Threading::{CreateMutexW, OpenProcess, WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE};
    if cmd.is_null() { return; }
    let line = std::ffi::CStr::from_ptr(cmd as *const std::ffi::c_char).to_string_lossy().into_owned();
    let Ok(pid) = line.trim().parse::<u32>() else { return };
    let name: Vec<u16> = format!("Local\\yandex_radio_guard_{pid}").encode_utf16().chain(Some(0)).collect();
    let m = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
    if m.is_null() || GetLastError() == ERROR_ALREADY_EXISTS { return; }
    let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
    if h.is_null() {
        // the game already ended before we got here (it crashed right after starting us): restore now
        if GetLastError() != ERROR_INVALID_PARAMETER { CloseHandle(m); return; }
    } else {
        WaitForSingleObject(h, INFINITE);
        CloseHandle(h);
    }
    let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    // Yandex Music may be closed right now: keep trying for a while (it gets its session back when it plays again)
    for _ in 0..2400 {
        let done = match FileLock::take() {
            None => false, // busy: try again after the sleep
            Some(_lock) => match std::fs::read_to_string(vol_file()) {
                Err(_) => true,
                // a newer game took the file over (it lowered Yandex Music itself, or adopted this one): its guard handles it
                Ok(t) if saved_owner(&t).is_some_and(|o| o != pid) => {
                    log(&format!("guard: game {pid} exited; the volume file belongs to another game now"));
                    true
                }
                Ok(t) => {
                    let (v, muted) = parse_saved(&t);
                    let sess = spotify_sessions();
                    let ok = !sess.is_empty() && put_back(&sess, v, muted);
                    if ok {
                        let _ = std::fs::remove_file(vol_file());
                        log(&format!("guard: game {pid} exited with Yandex Music lowered; volume back to {v:.2}"));
                    }
                    ok
                }
            }
        };
        if done { break; }
        std::thread::sleep(Duration::from_secs(3));
    }
    CloseHandle(m);
}
