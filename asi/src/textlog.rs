//! Research (dev builds only): which text keys the game resolves, the text it gets back, and who asked. songs.rs's
//! detour on the text lookup (image+0x37580d0 `(ctx, key, flag, out) -> text object`) calls record() after the
//! original ran, so there is one hook on the function, not two. Each key is logged once (up to CAP keys), with its text
//! and the image frames on the stack (RtlCaptureStackBackTrace, which unwinds by the image's .pdata). Every 15 s a new
//! numbered period starts and every key is logged once again, so a key the game asked for long before (a place name
//! the map showed earlier) still shows up next to the moment it is asked for again. On the game's
//! thread record() never blocks and never faults: game memory is copied with ReadProcessMemory, and a line that
//! cannot be queued at once is dropped (counted). The radio's own start-up thread writes the queue to vi_radio.log
//! (drain(), from its loop in lib.rs), so no thread of ours outlives an unload.
//! On from the start in dev builds; exports vi_textlog_on / vi_textlog_off switch it.
use crate::log;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;
use windows_sys::Win32::System::Diagnostics::Debug::{ReadProcessMemory, RtlCaptureStackBackTrace};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

static ON: AtomicBool = AtomicBool::new(true);
const SLOTS: usize = 1 << 15;
const CAP: usize = 16384; // keys logged at most per period (the table stays at most half full)
const PERIOD_TICKS: usize = 150; // drain(false) runs 10 times a second: a new period every 15 s
static SEEN: [AtomicU32; SLOTS] = [const { AtomicU32::new(0) }; SLOTS];
static COUNT: AtomicUsize = AtomicUsize::new(0);
static DROPPED: AtomicUsize = AtomicUsize::new(0);
static QUEUE: Mutex<Vec<String>> = Mutex::new(Vec::new());
static ANNOUNCED: AtomicBool = AtomicBool::new(false);
static TICKS: AtomicUsize = AtomicUsize::new(0);
static PERIOD: AtomicUsize = AtomicUsize::new(1);
/// SizeOfImage of build 1.0.2.1 (larp-image-b99f876b74d4a77f.dll): frames inside it are the game's.
const IMAGE_SIZE: usize = 0xb06d000;

/// True the first time `key` comes by (lock-free open addressing; key 0 is never logged).
fn first_time(key: u32) -> bool {
    if key == 0 { return false; }
    let mut i = (key.wrapping_mul(0x9E37_79B1) >> 17) as usize;
    for _ in 0..64 {
        let s = &SEEN[i & (SLOTS - 1)];
        let cur = s.load(Ordering::Relaxed);
        if cur == key { return false; }
        if cur == 0 {
            match s.compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return true,
                Err(now) if now == key => return false,
                Err(_) => {}
            }
        }
        i += 1;
    }
    false
}

/// Up to `buf.len()` bytes at `a`, copied by the kernel (a bad address is an error, not a fault in the game's thread).
/// A copy that runs into an unreadable page is retried up to that page.
unsafe fn copy_in(a: usize, buf: &mut [u8]) -> usize {
    let mut got = 0usize;
    if ReadProcessMemory(GetCurrentProcess(), a as *const _, buf.as_mut_ptr() as *mut _, buf.len(), &mut got) != 0 { return buf.len(); }
    let to_page = (0x1000 - (a & 0xfff)).min(buf.len());
    if to_page < buf.len() && ReadProcessMemory(GetCurrentProcess(), a as *const _, buf.as_mut_ptr() as *mut _, to_page, &mut got) != 0 {
        return to_page;
    }
    0
}

/// The text of a text object {vtable, char*}: up to 120 bytes of UTF-8.
unsafe fn text_of(obj: usize) -> String {
    let mut o = [0u8; 16];
    if copy_in(obj, &mut o) < 16 { return "<no object>".into(); }
    let p = usize::from_le_bytes(o[8..16].try_into().unwrap_or([0; 8]));
    let mut b = [0u8; 120];
    let n = if p > 0x10000 { copy_in(p, &mut b) } else { 0 };
    let end = b[..n].iter().position(|&c| c == 0).unwrap_or(n);
    String::from_utf8_lossy(&b[..end]).chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// Called by songs.rs's text lookup detour with the key and what the original returned.
pub unsafe fn record(key: u32, result: usize) {
    if !ON.load(Ordering::Relaxed) || crate::QUIT.load(Ordering::Relaxed) || COUNT.load(Ordering::Relaxed) >= CAP || !first_time(key) { return; }
    // a place of the CAP, reserved exactly
    let mut n = COUNT.load(Ordering::Relaxed);
    loop {
        if n >= CAP { return; }
        match COUNT.compare_exchange_weak(n, n + 1, Ordering::Relaxed, Ordering::Relaxed) { Ok(_) => break, Err(now) => n = now }
    }
    // the image's base is an atomic (no lock on the game's thread); its size is build 1.0.2.1's
    let (image, size) = (crate::image_base(), IMAGE_SIZE);
    let mut frames = [std::ptr::null_mut::<core::ffi::c_void>(); 24];
    let got = (RtlCaptureStackBackTrace(0, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut()) as usize).min(frames.len());
    let mut chain = String::new();
    for &f in &frames[..got] {
        let f = f as usize;
        if f >= image && f < image + size { chain.push_str(&format!(" image+{:#x}", f - image)); }
    }
    let text = if result == 0 { "<none>".to_string() } else { text_of(result) };
    let line = format!("textlog #{}: key {key:#010x} \"{text}\" from{chain}", n + 1);
    // never wait for the queue on the game's thread: a few tries, else the line is dropped (and counted)
    for _ in 0..64 {
        if let Ok(mut q) = QUEUE.try_lock() { q.push(line); return; }
        std::hint::spin_loop();
    }
    DROPPED.fetch_add(1, Ordering::Relaxed);
}

/// Write the queued lines to the log. Called by the start-up thread's loop (lib.rs), 10 times a second (`wait` false:
/// a busy queue is left for the next call), and once more when that loop ends (`wait` true). A lookup already past
/// record()'s QUIT check may still queue a line after that; at an unload of a dev build it is lost.
pub fn drain(wait: bool) {
    if !ANNOUNCED.swap(true, Ordering::Relaxed) {
        log("textlog: on (each text key once, with its text and the image frames that asked)");
    }
    let got = if wait { QUEUE.lock().ok() } else { QUEUE.try_lock().ok() };
    let lines = match got { Some(mut q) => std::mem::take(&mut *q), None => Vec::new() };
    for l in &lines { log(l); }
    let d = DROPPED.swap(0, Ordering::Relaxed);
    if d > 0 { log(&format!("textlog: {d} lines dropped (the queue was busy)")); }
    // a new period: forget which keys were logged (a lookup racing this may log a key twice or miss it once)
    if !wait && TICKS.fetch_add(1, Ordering::Relaxed) % PERIOD_TICKS == PERIOD_TICKS - 1 {
        for k in SEEN.iter() { k.store(0, Ordering::Relaxed); }
        COUNT.store(0, Ordering::Relaxed);
        let p = PERIOD.fetch_add(1, Ordering::Relaxed) + 1;
        log(&format!("textlog: ---- period {p} (every key is logged once again) ----"));
    }
}

#[no_mangle]
pub unsafe extern "system" fn vi_textlog_on(_: *const u64) -> u32 { ON.store(true, Ordering::SeqCst); log("textlog: on"); 0 }
#[no_mangle]
pub unsafe extern "system" fn vi_textlog_off(_: *const u64) -> u32 { ON.store(false, Ordering::SeqCst); 0 }
