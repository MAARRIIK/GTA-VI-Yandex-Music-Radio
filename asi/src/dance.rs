//! In-car dancing on our station. The game decides per ped how hard to dance (image+0x17758b0 -> -1 none, 0, 1, 2)
//! from the radio stream that ped hears (image+0x1775ab0 = station for the ped's 25 m query (0x5103010), then its
//! current stream (0x5103000)). Our station has no stream (silence.rs), so the answer was "none". The dance code reads:
//! - 0x8dc300: playback time (vtable +0x88, seconds) > 0, a metadata object at +0x2f0 with +0x18 bit 0 ("danceable"),
//!   and no type-6 section at that time;
//! - 0x4aefe0: beat-grid count +0xcc != 0, tempo +0x360 (f32 BPM, <= 220), beat offset +0x364, beats per bar +0x36c;
//! - 0x1775b50: state +0x54 == 5 (playing), sections +0xac (count) / +0xb0 (12-byte {start ms, end ms, type}):
//!   type 3 -> level 2, type 2 -> level 1, else 0.
//! Ten of the thirteen call sites of 0x1775ab0 (see SITES) go through stream_for(): when the ped's station is our clone and the radio is on, it answers a fake stream that
//! carries exactly those fields (every hooked caller reads only these). The other three keep getting no stream.
//! Two dance gates skip 0x1775ab0 and call 0x5103000 on the station themselves (DIRECT): the precondition 0xfbb810
//! that both dance conditions run first (0xfbbb52; then beat-grid count + BPM 30..220, station +0x380, track-ID marker
//! +0xbc/+0xc0 at the playback time, count 0 = id 1) and the dance-blocked reason 0x8dc170 (0x8dc1dd; reads +0xdc = 0
//! = no song text). Those go through station_stream() with the same rule.
//! No dancing to silence: the fake is only handed out while Spotify says it is playing (MUSIC, set by link.rs).
//! Tempo: 120 BPM until beat.rs has the song's own tempo; then each hand-out writes that BPM (+0x360) and the beat
//! offset (+0x364) for the fake's clock (QPC seconds since install, the clock beat.rs stamps beats with).
//! The fake lives in its own page with machine-code vtable stubs (no pointer into this DLL), so a stale reference after
//! unload stays harmless; the call sites are restored on unload.
use crate::game::*;
use crate::{hook, log};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub(crate) const FN_STREAM_FOR: usize = 0x1775ab0;
const FN_STATION_FOR: usize = 0x5103010;
pub(crate) const FN_STATION_STREAM: usize = 0x5103000;
// the dance loop, the level function and the anim picker, plus the conditions that decide whether a ped starts dancing
// ("danceable music?" 0x20c4d0c and 0x4331a6b, type-4 check 0x20c4bdc) and the beat-info readers (0x245db60,
// 0x433081e, 0x4342ebf, 0x43e2d25). Left out: 0xfbb7cc and 0x430cde7 (type-5 checks; no stream and a stream without
// type-5 sections take the same path) and 0x43317c4 (song-ID change tracking).
pub(crate) const SITES: [usize; 10] = [0x1775609, 0x1775912, 0x4330683, 0x20c4bdc, 0x20c4d0c, 0x245db60, 0x433081e, 0x4331a6b, 0x4342ebf, 0x43e2d25];
// `call 0x5103000` (station -> current stream) inside the dance precondition 0xfbb810 and the reason function 0x8dc170
pub(crate) const DIRECT: [usize; 2] = [0xfbbb52, 0x8dc1dd];
const NSITES: usize = SITES.len() + DIRECT.len();
pub const BPM: f32 = 120.0;
// page layout
const O_META: usize = 0x380; const O_SECTIONS: usize = 0x3a0; const O_BEATS: usize = 0x3c0; const O_TIME: usize = 0x3e0;
const O_VTABLE: usize = 0x400; const NVT: usize = 64; const O_RET0: usize = 0x600; const O_TIMEFN: usize = 0x610;
const O_THUNK: usize = 0x620; const O_THUNK2: usize = 0x640;

static PAGE: AtomicUsize = AtomicUsize::new(0);
/// Spotify is playing (link.rs keeps it current; true until the link has seen Spotify once, so a DLL without the link
/// still dances)
pub static MUSIC: AtomicBool = AtomicBool::new(true);
static NO_MUSIC: AtomicUsize = AtomicUsize::new(0); // fakes withheld because Spotify was not playing (vi_dance_stats)
static INSTALLED: AtomicUsize = AtomicUsize::new(0); // bitmask of patched sites
pub fn enabled() -> bool { INSTALLED.load(Ordering::Relaxed) != 0 }
static FIRST: AtomicBool = AtomicBool::new(false);
// diagnostics (vi_dance_stats): calls per site, and while our station is current: what the ped's station lookup gave
static CALLS: AtomicUsize = AtomicUsize::new(0);
static OURS_CUR_CALLS: AtomicUsize = AtomicUsize::new(0);
static OURS_CUR_ST0: AtomicUsize = AtomicUsize::new(0);
static OURS_CUR_STCLONE: AtomicUsize = AtomicUsize::new(0);
static OURS_CUR_OTHER: AtomicUsize = AtomicUsize::new(0);
static LAST_OTHER: AtomicUsize = AtomicUsize::new(0);
static FAKES: AtomicUsize = AtomicUsize::new(0);
// per call site: all calls / calls while our station is current / fakes handed out
static SITE_ALL: [AtomicUsize; NSITES] = [const { AtomicUsize::new(0) }; NSITES];
static SITE_OURS: [AtomicUsize; NSITES] = [const { AtomicUsize::new(0) }; NSITES];
static SITE_FAKE: [AtomicUsize; NSITES] = [const { AtomicUsize::new(0) }; NSITES];
static T0S: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0); // install time, QPC seconds (f64 bits)

unsafe fn w32(a: usize, v: u32) { std::ptr::write_unaligned(a as *mut u32, v) }
unsafe fn w64(a: usize, v: u64) { std::ptr::write_unaligned(a as *mut u64, v) }

/// Replacement for `call 0x1775ab0` at the three dance sites: the same two calls, plus the fake for our station.
unsafe extern "system" fn stream_for(global: usize, query: usize, ret: usize) -> usize {
    let image = crate::image_base();
    let si = SITES.iter().position(|&a| image + a + 5 == ret).unwrap_or(9);
    SITE_ALL[si].fetch_add(1, Ordering::Relaxed);
    let station_for: unsafe extern "system" fn(usize, usize) -> usize = std::mem::transmute(image + FN_STATION_FOR);
    let st = station_for(global, query);
    CALLS.fetch_add(1, Ordering::Relaxed);
    let clone = crate::setup::CLONE.load(Ordering::Relaxed);
    let r0 = radio_object(image);
    if r0 != 0 && clone != 0 && current_station(r0) == clone {
        OURS_CUR_CALLS.fetch_add(1, Ordering::Relaxed);
        SITE_OURS[si].fetch_add(1, Ordering::Relaxed);
        if st == 0 { OURS_CUR_ST0.fetch_add(1, Ordering::Relaxed); }
        else if st == clone { OURS_CUR_STCLONE.fetch_add(1, Ordering::Relaxed); }
        else { OURS_CUR_OTHER.fetch_add(1, Ordering::Relaxed); LAST_OTHER.store(st, Ordering::Relaxed); }
    }
    if st == 0 { return 0; }
    let station_stream: unsafe extern "system" fn(usize) -> usize = std::mem::transmute(image + FN_STATION_STREAM);
    fake_or(st, station_stream(st), si)
}

/// Replacement for `call 0x5103000` at the DIRECT sites (rcx = station, rdx = return address from the thunk).
unsafe extern "system" fn station_stream(st: usize, ret: usize) -> usize {
    let image = crate::image_base();
    let si = SITES.len() + DIRECT.iter().position(|&a| image + a + 5 == ret).unwrap_or(0);
    SITE_ALL[si].fetch_add(1, Ordering::Relaxed);
    let clone = crate::setup::CLONE.load(Ordering::Relaxed);
    let r0 = radio_object(image);
    if r0 != 0 && clone != 0 && current_station(r0) == clone { SITE_OURS[si].fetch_add(1, Ordering::Relaxed); }
    let orig: unsafe extern "system" fn(usize) -> usize = std::mem::transmute(image + FN_STATION_STREAM);
    fake_or(st, orig(st), si)
}

/// The station's real stream `s`, or the fake when `st` is our clone, it has no stream and the radio is on.
unsafe fn fake_or(st: usize, s: usize, si: usize) -> usize {
    let image = crate::image_base();
    let page = PAGE.load(Ordering::Relaxed);
    // our station always gets the fake: since item 3 it has a real carrier stream (inject.rs), whose song's beat grid
    // is not what the player hears
    if page == 0 || st == 0 || st != crate::setup::CLONE.load(Ordering::Relaxed) { return s; }
    let r = radio_object(image);
    if r == 0 || !radio_on(r) { return 0; }
    if !MUSIC.load(Ordering::Relaxed) { NO_MUSIC.fetch_add(1, Ordering::Relaxed); return 0; }
    // playback clock for the fake: seconds since install on the QPC clock (+1 so it is never 0), wrapped at one hour
    let base = f64::from_bits(T0S.load(Ordering::Relaxed));
    let since = crate::beat::now_s() - base;
    let t = since % 3600.0 + 1.0;
    std::ptr::write_unaligned((page + O_TIME) as *mut f64, t);
    // the Spotify song's tempo and a beat on the same clock (beat.rs); the beat offset is where a beat falls on that
    // clock, within one beat (a real stream: 88.17 BPM, offset 0.484 s)
    if let Some((bpm, at)) = crate::beat::current() {
        let bpm = bpm.clamp(30.0, 220.0);
        let per = 60.0 / bpm as f64;
        // through the game (item 3) the player hears it later than it was captured: the ring + the game's output
        let at = at + crate::inject::delay_s();
        let tb = at - base - 3600.0 * (since / 3600.0).floor() + 1.0;
        std::ptr::write_unaligned((page + 0x360) as *mut f32, bpm);
        std::ptr::write_unaligned((page + 0x364) as *mut f32, tb.rem_euclid(per) as f32);
    }
    FAKES.fetch_add(1, Ordering::Relaxed);
    SITE_FAKE[si].fetch_add(1, Ordering::Relaxed);
    if !FIRST.swap(true, Ordering::Relaxed) { log(&format!("dance: fake stream handed out for our station (first time, t {t:.1} s)")); }
    page
}

#[no_mangle]
pub unsafe extern "system" fn vi_dance_stats(_: *const u64) -> u32 {
    let c = |a: &AtomicUsize| a.load(Ordering::Relaxed);
    log(&format!("dance stats: calls {}, while ours current: {} (station 0: {}, our clone: {}, other: {} last {:#x}), fakes {}",
        c(&CALLS), c(&OURS_CUR_CALLS), c(&OURS_CUR_ST0), c(&OURS_CUR_STCLONE), c(&OURS_CUR_OTHER), c(&LAST_OTHER), c(&FAKES)));
    log(&format!("  withheld (Spotify not playing): {}, music now {}", c(&NO_MUSIC), MUSIC.load(Ordering::Relaxed)));
    for (i, a) in SITES.iter().chain(DIRECT.iter()).enumerate() {
        log(&format!("  site image+{a:#x}: all {} ours {} fake {}", c(&SITE_ALL[i]), c(&SITE_OURS[i]), c(&SITE_FAKE[i])));
    }
    for a in SITE_ALL.iter().chain(SITE_OURS.iter()).chain(SITE_FAKE.iter()) { a.store(0, Ordering::Relaxed); }
    for a in [&CALLS, &OURS_CUR_CALLS, &OURS_CUR_ST0, &OURS_CUR_STCLONE, &OURS_CUR_OTHER, &FAKES, &NO_MUSIC] { a.store(0, Ordering::Relaxed); }
    0
}

pub unsafe fn install(image: usize, clone: usize) -> Result<(), String> {
    if PAGE.load(Ordering::SeqCst) != 0 { return Ok(()); }
    let page = hook::near_page(image).ok_or("no free page near the image")?;
    T0S.store(crate::beat::now_s().to_bits(), Ordering::SeqCst);
    // the fake stream object at page+0
    w64(page, (page + O_VTABLE) as u64);
    w32(page + 0x54, 5);                                   // playing
    w64(page + 0x78, clone as u64);                        // owner station
    w32(page + 0xa8, 1); w32(page + 0xac, 1); w64(page + 0xb0, (page + O_SECTIONS) as u64);
    w64(page + 0xc0, (page + O_BEATS) as u64);             // track-ID markers: count +0xbc stays 0
    w32(page + 0xc8, 1); w32(page + 0xcc, 1); w64(page + 0xd0, (page + O_BEATS) as u64);
    w64(page + 0x2f0, (page + O_META) as u64);
    std::ptr::write_unaligned((page + 0x360) as *mut f32, BPM);
    std::ptr::write_unaligned((page + 0x364) as *mut f32, 0.0);
    w32(page + 0x36c, 4);                                  // beats per bar
    w32(page + O_META + 0x18, 0x0d);                       // flags as on a real track (bit 0 = may dance)
    w32(page + O_SECTIONS, 0); w32(page + O_SECTIONS + 4, 0x7fff_ffff); w32(page + O_SECTIONS + 8, 3); // one "dance" section
    w32(page + O_BEATS, 0); w32(page + O_BEATS + 4, 4);
    std::ptr::write_unaligned((page + O_TIME) as *mut f64, 1.0);
    // vtable stubs: xor eax,eax; ret  /  movsd xmm0,[rip+time]; ret
    std::ptr::copy_nonoverlapping([0x31u8, 0xc0, 0xc3].as_ptr(), (page + O_RET0) as *mut u8, 3);
    let disp = ((page + O_TIME) as i64 - (page + O_TIMEFN + 8) as i64) as i32;
    let mut tf = vec![0xf2u8, 0x0f, 0x10, 0x05]; tf.extend_from_slice(&disp.to_le_bytes()); tf.push(0xc3);
    std::ptr::copy_nonoverlapping(tf.as_ptr(), (page + O_TIMEFN) as *mut u8, tf.len());
    for i in 0..NVT { w64(page + O_VTABLE + 8 * i, (page + if i == 0x88 / 8 { O_TIMEFN } else { O_RET0 }) as u64); }
    // the call-site thunk into stream_for
    let mut th = vec![0x4cu8, 0x8b, 0x04, 0x24, 0x48, 0xb8];          // mov r8, [rsp]; mov rax, imm64
    th.extend_from_slice(&(stream_for as *const () as usize as u64).to_le_bytes()); th.extend_from_slice(&[0xff, 0xe0]); // jmp rax
    std::ptr::copy_nonoverlapping(th.as_ptr(), (page + O_THUNK) as *mut u8, th.len());
    // and into station_stream: mov rdx, [rsp]; mov rax, imm64; jmp rax
    let mut th = vec![0x48u8, 0x8b, 0x14, 0x24, 0x48, 0xb8];
    th.extend_from_slice(&(station_stream as *const () as usize as u64).to_le_bytes()); th.extend_from_slice(&[0xff, 0xe0]);
    std::ptr::copy_nonoverlapping(th.as_ptr(), (page + O_THUNK2) as *mut u8, th.len());
    windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache(
        windows_sys::Win32::System::Threading::GetCurrentProcess(), page as *const _, 0x1000);
    PAGE.store(page, Ordering::SeqCst);
    let orig = image + FN_STREAM_FOR;
    let mut n = 0;
    for (i, site) in SITES.iter().enumerate() {
        let s = image + site;
        match hook::patch5(s, hook::rel32_call(s, orig), hook::rel32_call(s, page + O_THUNK)) {
            Ok(()) => { INSTALLED.fetch_or(1 << i, Ordering::SeqCst); n += 1; }
            Err(cur) => log(&format!("dance: site image+{site:#x} has unexpected bytes {cur:02x?}, skipped")),
        }
    }
    let orig2 = image + FN_STATION_STREAM;
    for (j, site) in DIRECT.iter().enumerate() {
        let s = image + site;
        match hook::patch5(s, hook::rel32_call(s, orig2), hook::rel32_call(s, page + O_THUNK2)) {
            Ok(()) => { INSTALLED.fetch_or(1 << (SITES.len() + j), Ordering::SeqCst); n += 1; }
            Err(cur) => log(&format!("dance: direct site image+{site:#x} has unexpected bytes {cur:02x?}, skipped")),
        }
    }
    log(&format!("dance: fake stream at {page:#x} ({BPM} BPM), {n}/{NSITES} call sites hooked"));
    Ok(())
}

pub unsafe fn teardown(image: usize) {
    let mask = INSTALLED.swap(0, Ordering::SeqCst);
    let page = PAGE.load(Ordering::SeqCst);
    if mask == 0 || page == 0 { return; }
    let orig = image + FN_STREAM_FOR;
    for (i, site) in SITES.iter().enumerate() {
        if mask & (1 << i) == 0 { continue; }
        let s = image + site;
        if hook::patch5(s, hook::rel32_call(s, page + O_THUNK), hook::rel32_call(s, orig)).is_err() { log(&format!("dance: restore at image+{site:#x} FAILED")); }
    }
    let orig2 = image + FN_STATION_STREAM;
    for (j, site) in DIRECT.iter().enumerate() {
        if mask & (1 << (SITES.len() + j)) == 0 { continue; }
        let s = image + site;
        if hook::patch5(s, hook::rel32_call(s, page + O_THUNK2), hook::rel32_call(s, orig2)).is_err() { log(&format!("dance: restore at image+{site:#x} FAILED")); }
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    log("dance: call sites restored (fake stream page stays)");
}
