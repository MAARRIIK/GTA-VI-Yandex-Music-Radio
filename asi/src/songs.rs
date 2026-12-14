//! Step 4: song title and artist on the radio wheel for our station.
//!
//! The wheel's script asks two natives for the playing song's text keys. Their helpers (title image+0x4c0bbd0, artist
//! image+0x4c0bd00, both `(16-byte entity handle*) -> u32 key`) resolve the entity's station, its current track and the
//! track's text ID, and return joaat("<id>s") / joaat("<id>a"), or 0 with no track. Our station has no track, so they
//! return 0 for it. Two detours:
//! - the helpers: when the player's car radio is tuned to our clone (emitter+0x1c0, as the helpers read it), answer
//!   our own keys, whatever the game's answer (item 3 gives the clone a carrier song with a name of its own);
//! - the text lookup (image+0x37580d0 `(ctx, key, flag, out) -> text object`): for our keys, our text objects
//!   {vtable of a real text object, char* to our buffer}; `out` (a text-block reference) is left as it is.
//! The wheel fetches a song's text only when the key changes (a fixed key showed the first song forever, 2026-12-08),
//! so each song gets its own key: base + (generation % 64). tools/radio_link.py bumps the u32 generation at data+0x40
//! after writing new text; the lookup accepts all 64 keys of each range (old keys the UI still holds resolve too).
//! Every detour is a plain `jmp` into a Rust function (no stub frames), and the original runs through a trampoline of
//! its own displaced prologue, so stack walks and exceptions see only real frames. Another mod may hook the text lookup
//! first (VISE's core does, issues #8/#10): ours then goes in front of its hook (hook::detour). If a hook cannot go in
//! at all, the station still plays (lib.rs starts the link anyway), only without the song's name.
use crate::game::*;
use crate::{hook, log};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;
use windows_sys::Win32::System::Memory::{VirtualAlloc, MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE};

pub const FN_TITLE_KEY: usize = 0x4c0bbd0;
pub const FN_ARTIST_KEY: usize = 0x4c0bd00;
pub const FN_TEXT_RESOLVE: usize = 0x37580d0;
pub(crate) const PRO_KEY: [u8; 5] = [0x56, 0x48, 0x83, 0xec, 0x50];             // push rsi; sub rsp, 0x50
pub(crate) const PRO_RESOLVE: [u8; 6] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55];   // push r15; push r14; push r13
pub const BUF_MAX: usize = 0x200;
const GEN_OFF: usize = 0x40;     // u32 song generation in the data page, bumped by radio_link
const NKEYS: u32 = 64;

pub fn joaat(s: &str) -> u32 {
    let mut h: u32 = 0;
    for c in s.bytes() { h = h.wrapping_add(c.to_ascii_lowercase() as u32); h = h.wrapping_add(h << 10); h ^= h >> 6; }
    h = h.wrapping_add(h << 3); h ^= h >> 11; h.wrapping_add(h << 15)
}

static TITLE_KEY: AtomicUsize = AtomicUsize::new(0);
static ARTIST_KEY: AtomicUsize = AtomicUsize::new(0);
static TITLE_OBJ: AtomicUsize = AtomicUsize::new(0);
static ARTIST_OBJ: AtomicUsize = AtomicUsize::new(0);
pub static TITLE_BUF: AtomicUsize = AtomicUsize::new(0);
pub static ARTIST_BUF: AtomicUsize = AtomicUsize::new(0);
static ORIG_TITLE: AtomicUsize = AtomicUsize::new(0);
static ORIG_ARTIST: AtomicUsize = AtomicUsize::new(0);
static ORIG_RESOLVE: AtomicUsize = AtomicUsize::new(0);
static PATCHES: Mutex<Vec<(usize, Vec<u8>, Vec<u8>)>> = Mutex::new(Vec::new());
static GEN: AtomicUsize = AtomicUsize::new(0);

unsafe fn gen() -> u32 { let g = GEN.load(Ordering::Relaxed); if g == 0 { 0 } else { std::ptr::read_volatile(g as *const u32) % NKEYS } }

/// Wheel queries answered with our keys while the emitter was tuned to our station but not yet "playing" (state != 2,
/// a retune): before 2026-12-10 those frames showed the carrier song's own name. Logged by link.rs.
pub static EARLY: AtomicU32 = AtomicU32::new(0);
pub static EARLY_STATE: AtomicU32 = AtomicU32::new(0);

/// Our station is the one the player's car radio is tuned to (driver or passenger), playing or not. The helpers read
/// the station the same way (emitter+0x1c0, no state check: 0x4c0bc3a), so this agrees with them on every frame.
/// player_station() also wants state 2, which a retune leaves for a frame or two: then the carrier's name got through.
unsafe fn ours_tuned() -> bool {
    let image = crate::image_base(); if image == 0 { return false; }
    let r = radio_object(image); if r == 0 { return false; }
    let clone = crate::setup::CLONE.load(Ordering::Relaxed);
    if clone == 0 { return false; }
    let em = player_emitter(image, r);
    if em == 0 { return current_station(r) == clone; }
    let ours = rq(em + EM_STATION) == clone;
    if ours {
        let s = rd(em + EM_STATE);
        if s != 2 { EARLY.fetch_add(1, Ordering::Relaxed); EARLY_STATE.store(s, Ordering::Relaxed); }
    }
    ours
}

// Our keys whenever the player's radio is on our station: with item 3 the station has a carrier song of its own (its
// key is not 0), and that song's name must not show.
unsafe extern "system" fn title_key_hook(handle: usize) -> u32 {
    let f: unsafe extern "system" fn(usize) -> u32 = std::mem::transmute(ORIG_TITLE.load(Ordering::Relaxed));
    let k = f(handle);
    if ours_tuned() { (TITLE_KEY.load(Ordering::Relaxed) as u32).wrapping_add(gen()) } else { k }
}
unsafe extern "system" fn artist_key_hook(handle: usize) -> u32 {
    let f: unsafe extern "system" fn(usize) -> u32 = std::mem::transmute(ORIG_ARTIST.load(Ordering::Relaxed));
    let k = f(handle);
    if ours_tuned() { (ARTIST_KEY.load(Ordering::Relaxed) as u32).wrapping_add(gen()) } else { k }
}
unsafe extern "system" fn resolve_hook(ctx: usize, key: u32, flag: usize, out: usize) -> usize {
    if key.wrapping_sub(TITLE_KEY.load(Ordering::Relaxed) as u32) < NKEYS { return TITLE_OBJ.load(Ordering::Relaxed); }
    if key.wrapping_sub(ARTIST_KEY.load(Ordering::Relaxed) as u32) < NKEYS { return ARTIST_OBJ.load(Ordering::Relaxed); }
    let f: unsafe extern "system" fn(usize, u32, usize, usize) -> usize = std::mem::transmute(ORIG_RESOLVE.load(Ordering::Relaxed));
    let r = f(ctx, key, flag, out);
    #[cfg(feature = "dev")] crate::textlog::record(key, r); // research builds: which keys, which text, who asked
    r
}

/// Write `text` into a song buffer (UTF-8, cut to fit, NUL-terminated).
pub unsafe fn write_buf(buf: usize, text: &str) {
    if buf == 0 { return; }
    let mut n = text.len().min(BUF_MAX - 1);
    while !text.is_char_boundary(n) { n -= 1; }
    std::ptr::copy_nonoverlapping(text.as_ptr(), buf as *mut u8, n);
    std::ptr::write_bytes((buf + n) as *mut u8, 0, BUF_MAX - n);
}

/// New song: both texts, then a new generation (fresh keys, so the wheel re-reads them). Called by link.rs.
pub unsafe fn set_song(title: &str, artist: &str) {
    write_buf(TITLE_BUF.load(Ordering::SeqCst), title);
    write_buf(ARTIST_BUF.load(Ordering::SeqCst), artist);
    let g = GEN.load(Ordering::SeqCst);
    if g != 0 { std::ptr::write_volatile(g as *mut u32, std::ptr::read_volatile(g as *const u32).wrapping_add(1)); }
}

pub unsafe fn install(image: usize) -> Result<(usize, usize, usize), String> {
    if TITLE_BUF.load(Ordering::SeqCst) != 0 { return Ok((TITLE_BUF.load(Ordering::SeqCst), ARTIST_BUF.load(Ordering::SeqCst), GEN.load(Ordering::SeqCst))); }
    let model = crate::setup::TEXT_OBJ.load(Ordering::SeqCst);
    if model == 0 { return Err("no model text object (set_name has not run)".into()); }
    // data: two text objects {vtable, char*} (+0, +0x10), the song generation (+0x40, zeroed by VirtualAlloc), two buffers
    let data = VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as usize;
    if data == 0 { return Err("VirtualAlloc failed".into()); }
    let (tobj, aobj, tbuf, abuf) = (data, data + 0x10, data + 0x100, data + 0x100 + BUF_MAX);
    std::ptr::write_unaligned(tobj as *mut usize, rq(model)); std::ptr::write_unaligned((tobj + 8) as *mut usize, tbuf);
    std::ptr::write_unaligned(aobj as *mut usize, rq(model)); std::ptr::write_unaligned((aobj + 8) as *mut usize, abuf);
    write_buf(tbuf, crate::player::STATION); write_buf(abuf, "");
    TITLE_KEY.store(joaat("vi_radio_song_title") as usize, Ordering::SeqCst);
    ARTIST_KEY.store(joaat("vi_radio_song_artist") as usize, Ordering::SeqCst);
    TITLE_OBJ.store(tobj, Ordering::SeqCst); ARTIST_OBJ.store(aobj, Ordering::SeqCst); GEN.store(data + GEN_OFF, Ordering::SeqCst);
    // code: trampolines + thunks within rel32 reach of the image
    let page = hook::near_page(image).ok_or("no free page near the image")?;
    let mut at = page;
    // the text lookup first: our keys must resolve before the helpers can hand them out
    hook::detour(&mut at, image + FN_TEXT_RESOLVE, &PRO_RESOLVE, resolve_hook as *const () as usize, false, &ORIG_RESOLVE, &PATCHES)?;
    hook::detour(&mut at, image + FN_TITLE_KEY, &PRO_KEY, title_key_hook as *const () as usize, false, &ORIG_TITLE, &PATCHES)?;
    hook::detour(&mut at, image + FN_ARTIST_KEY, &PRO_KEY, artist_key_hook as *const () as usize, false, &ORIG_ARTIST, &PATCHES)?;
    // only now: a failed install must not count as done (the check at the top)
    TITLE_BUF.store(tbuf, Ordering::SeqCst); ARTIST_BUF.store(abuf, Ordering::SeqCst);
    log(&format!("songs: hooks in (title keys {:#010x}+0..{NKEYS}, artist keys {:#010x}+0..{NKEYS}); buffers title {tbuf:#x} artist {abuf:#x}, generation {:#x}",
        TITLE_KEY.load(Ordering::SeqCst), ARTIST_KEY.load(Ordering::SeqCst), data + GEN_OFF));
    Ok((tbuf, abuf, data + GEN_OFF))
}

/// Restore the patched prologues and give in-flight calls time to leave our code.
pub unsafe fn teardown() {
    let n = hook::undo_detours(&PATCHES);
    log(&format!("songs: {n} hooks removed"));
}
