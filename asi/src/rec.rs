//! Measurement recorder (2026-12-10, matching our station's loudness to the game's own stations). After
//! vi_record(seconds), every audio tick's output block of the station the player's car radio is tuned to is written to
//! out/rec_<unix time>.bin exactly as the game's mixer receives it: for our station the Spotify audio inject.rs puts
//! in, for a real station its decoded song. tools/gain_probe records the game's own output at the same time and
//! tools/gain_fit.py lines the two up: the gain between them per song, and each song's loudness as decoded.
//!
//! File: "VIRF" u32, version u32 (1), QPC frequency u64. Then one record per block: "VIRB" u32, mixer tick u32,
//! QPC u64 (when the block was made), wave player u64 (a new one = a new song), sound id u16, channels u16 (the wave
//! player's own count), frames u32 (256), then min(channels, 2) x 256 f32, one channel after the other.
//!
//! The audio threads put blocks into a fixed ring (seqlock per slot, no lock, no allocation); the link thread writes
//! them out every 50 ms (rec::drain). Nothing happens on the audio threads unless a recording runs.
use crate::game::*;
use crate::inject::{AUDIO_TICK, FRAMES, G_AUDIO, G_OUT, OUT_BUFS, ST_SOUND_ID, WP_CHANNELS, WP_SLOTS, WP_SOUND_ID};
use crate::log;
use std::cell::UnsafeCell;
use std::io::Write;
use std::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

const RN: usize = 2048; // ring slots, ~11 s of blocks at 187.5 per second
const MAXCH: usize = 2;

struct Slot {
    seq: AtomicU64,                            // 0 = being written, i + 1 = holds block i
    hdr: UnsafeCell<[u64; 3]>,                 // qpc, wave player, tick | sid << 32 | channels << 48
    data: UnsafeCell<[f32; MAXCH * FRAMES]>,
}
struct Ring([Slot; RN]);
unsafe impl Sync for Ring {}
static RING: Ring = Ring([const { Slot { seq: AtomicU64::new(0), hdr: UnsafeCell::new([0; 3]), data: UnsafeCell::new([0.0; MAXCH * FRAMES]) } }; RN]);

static ON: AtomicBool = AtomicBool::new(false);     // the audio threads record
static SID: AtomicU32 = AtomicU32::new(0x10000);    // sound id to record (0x10000 = none)
static WI: AtomicU64 = AtomicU64::new(0);           // blocks claimed by the audio threads
static REQ: AtomicU64 = AtomicU64::new(0);          // vi_record: seconds asked for (u64::MAX = stop), taken by drain

struct Out {
    file: std::io::BufWriter<std::fs::File>,
    path: std::path::PathBuf,
    until: std::time::Instant,
    ri: u64,
    blocks: u64,
    drops: u64,
    songs: Vec<(u64, u32)>, // (wave player, sound id) in the order heard
}
static OUT: Mutex<Option<Out>> = Mutex::new(None);

#[inline] unsafe fn r16(a: usize) -> u16 { core::ptr::read_unaligned(a as *const u16) }

fn qpc() -> u64 {
    let mut t = 0i64;
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut t); }
    t as u64
}

/// Audio thread, after the wave player made its block (and inject.rs replaced it, for our station).
#[inline]
pub unsafe fn on_block(image: usize, wp: usize) {
    if !ON.load(Ordering::Relaxed) { return; }
    let sid = r16(wp + WP_SOUND_ID) as u32;
    if sid != SID.load(Ordering::Relaxed) { return; }
    let g = rq(image + G_OUT); if g == 0 { return; }
    let ob = rq(g + OUT_BUFS); if ob == 0 { return; }
    let a = rq(image + G_AUDIO);
    let tick = if a != 0 { rd(a + AUDIO_TICK) } else { 0 };
    let chs = r16(wp + WP_CHANNELS) as usize;
    let i = WI.fetch_add(1, Ordering::AcqRel);
    let s = &RING.0[(i % RN as u64) as usize];
    s.seq.store(0, Ordering::Relaxed);
    fence(Ordering::Release);
    *s.hdr.get() = [qpc(), wp as u64, tick as u64 | (sid as u64) << 32 | (chs.min(0xffff) as u64) << 48];
    let d = &mut *s.data.get();
    for c in 0..chs.min(MAXCH) {
        let slot = r16(wp + WP_SLOTS + 2 * c);
        let dst = &mut d[c * FRAMES..(c + 1) * FRAMES];
        if slot == 0xffff { dst.fill(0.0); } else {
            core::ptr::copy_nonoverlapping((ob + slot as usize * 0x400) as *const f32, dst.as_mut_ptr(), FRAMES);
        }
    }
    s.seq.store(i + 1, Ordering::Release);
}

/// Start (seconds > 0) or stop (0) a recording. Called through tools/inject.py call vi_record <hex seconds>.
#[no_mangle]
pub unsafe extern "system" fn vi_record(p: *const u64) -> u32 {
    let secs = if p.is_null() { 0 } else { core::ptr::read_unaligned(p) };
    REQ.store(if secs == 0 { u64::MAX } else { secs.min(3600) }, Ordering::SeqCst);
    0
}

fn stop(o: Out, why: &str) {
    ON.store(false, Ordering::SeqCst);
    SID.store(0x10000, Ordering::SeqCst);
    let Out { mut file, path, blocks, drops, songs, .. } = o;
    let _ = file.flush();
    let list: Vec<String> = songs.iter().map(|(wp, sid)| format!("{sid:#x}/{wp:#x}")).collect();
    log(&format!("rec: stopped ({why}): {blocks} blocks ({:.1} s), {drops} dropped, {} -> {}; songs (sound id/wave player): {}",
        blocks as f64 * FRAMES as f64 / 48000.0, path.display(), file_len(&path), list.join(" ")));
}

fn file_len(p: &std::path::Path) -> String {
    std::fs::metadata(p).map(|m| format!("{:.1} MB", m.len() as f64 / 1e6)).unwrap_or_default()
}

/// Link thread, every 50 ms: start / stop on request, follow the station the player is tuned to, write blocks out.
pub fn drain() {
    let Ok(mut g) = OUT.lock() else { return };
    let req = REQ.swap(0, Ordering::SeqCst);
    if req == u64::MAX {
        if let Some(o) = g.take() { stop(o, "asked"); }
    } else if req > 0 {
        if let Some(o) = g.take() { stop(o, "restarted"); }
        let path = crate::our_dir().join(format!("rec_{}.bin", std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)));
        match std::fs::File::create(&path) {
            Ok(f) => {
                let mut file = std::io::BufWriter::with_capacity(1 << 20, f);
                let mut freq = 0i64;
                unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut freq); }
                let _ = file.write_all(b"VIRF").and_then(|_| file.write_all(&1u32.to_le_bytes())).and_then(|_| file.write_all(&(freq as u64).to_le_bytes()));
                log(&format!("rec: recording {req} s -> {}", path.display()));
                *g = Some(Out { file, path, until: std::time::Instant::now() + std::time::Duration::from_secs(req), ri: WI.load(Ordering::SeqCst),
                                blocks: 0, drops: 0, songs: Vec::new() });
                ON.store(true, Ordering::SeqCst);
            }
            Err(e) => log(&format!("rec: cannot create {}: {e}", path.display())),
        }
    }
    let Some(o) = g.as_mut() else { return };
    // the station the player's car radio is tuned to (as songs.rs and the wheel see it)
    let image = crate::image_base();
    let r = if image != 0 { radio_object(image) } else { 0 };
    let st = if r != 0 { unsafe { player_tuned(image, r) } } else { 0 };
    SID.store(if st != 0 { (unsafe { rd(st + ST_SOUND_ID) }) & 0xffff } else { 0x10000 }, Ordering::Relaxed);
    let mut buf: Vec<u8> = Vec::with_capacity(64 * (32 + MAXCH * FRAMES * 4));
    loop {
        let w = WI.load(Ordering::Acquire);
        if o.ri >= w { break; }
        if w - o.ri > RN as u64 { let skip = w - o.ri - RN as u64 / 2; o.drops += skip; o.ri += skip; continue; }
        let s = &RING.0[(o.ri % RN as u64) as usize];
        if s.seq.load(Ordering::Acquire) != o.ri + 1 { break; } // still being written: next time
        let hdr = unsafe { *s.hdr.get() };
        let data = unsafe { *s.data.get() };
        fence(Ordering::Acquire);
        if s.seq.load(Ordering::Relaxed) != o.ri + 1 { o.drops += 1; o.ri += 1; continue; } // overwritten while copying
        o.ri += 1;
        let (tick, sid, chs) = (hdr[2] as u32, (hdr[2] >> 32) as u16, (hdr[2] >> 48) as u16);
        let n = (chs as usize).min(MAXCH);
        buf.extend_from_slice(b"VIRB");
        buf.extend_from_slice(&tick.to_le_bytes());
        buf.extend_from_slice(&hdr[0].to_le_bytes());
        buf.extend_from_slice(&hdr[1].to_le_bytes());
        buf.extend_from_slice(&sid.to_le_bytes());
        buf.extend_from_slice(&chs.to_le_bytes());
        buf.extend_from_slice(&(FRAMES as u32).to_le_bytes());
        for v in &data[..n * FRAMES] { buf.extend_from_slice(&v.to_le_bytes()); }
        o.blocks += 1;
        if o.songs.last() != Some(&(hdr[1], sid as u32)) && !o.songs.contains(&(hdr[1], sid as u32)) { o.songs.push((hdr[1], sid as u32)); }
    }
    if !buf.is_empty() { let _ = o.file.write_all(&buf); }
    if std::time::Instant::now() >= o.until {
        if let Some(o) = g.take() { stop(o, "time up"); }
    }
}

/// vi_link_stop / unload: close the file.
pub fn shutdown() {
    REQ.store(u64::MAX, Ordering::SeqCst);
    drain();
}
