//! Research: which script native produces the song text keys. Hook at the script VM's native call site
//! (image+0x3de7503: `lea rcx,[rsp+0xa8]; vzeroupper; call r15`, 14 bytes): every native call goes through `dispatch`,
//! which runs the native and remembers (fn, arg0, arg1, result) in a ring. When the text-exists native
//! (image+0x44bdc40) is called with key K, the ring entry whose result was K names the producer. Exports vi_natlog_on/off.
use crate::game::*;
use crate::{hook, log};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

pub const SITE: usize = 0x3de7503;
pub const NATIVE_TEXT_EXISTS: usize = 0x44bdc40;
const ORIG: [u8; 14] = [0x48, 0x8d, 0x8c, 0x24, 0xa8, 0x00, 0x00, 0x00, 0xc5, 0xf8, 0x77, 0x41, 0xff, 0xd7];
static HOOKED: AtomicUsize = AtomicUsize::new(0);
static REPORTED: Mutex<Vec<usize>> = Mutex::new(Vec::new());


#[inline] fn ok_ptr(p: usize) -> bool { p > 0x10000 && p < 0x7fff_ffff_0000 && p % 4 == 0 }
fn joaat(s: &[u8]) -> u32 {
    let mut h: u32 = 0;
    for &c in s { h = h.wrapping_add(c.to_ascii_lowercase() as u32); h = h.wrapping_add(h << 10); h ^= h >> 6; }
    h = h.wrapping_add(h << 3); h ^= h >> 11; h.wrapping_add(h << 15)
}
/// Whether `key` is joaat("<id>s") or joaat("<id>a") (the wheel's song title / artist label keys).
fn key_of_id(id: usize, key: u32) -> Option<char> {
    if id == 0 || id > 1_000_000 { return None; }
    let mut b = id.to_string().into_bytes(); b.push(b's');
    if joaat(&b) == key { return Some('s'); }
    *b.last_mut().unwrap() = b'a';
    if joaat(&b) == key { return Some('a'); }
    None
}

// Per-native memory: 8192 open-addressed slots {fn, last 4 return values, next index, last 4 output-arg values, next
// index}. Plus counters for a summary.
const SLOTS: usize = 8192;
static TABLE: [[AtomicUsize; 11]; SLOTS] = [const { [const { AtomicUsize::new(0) }; 11] }; SLOTS];
static CALLS: AtomicUsize = AtomicUsize::new(0);
static TEXT_CALLS: AtomicUsize = AtomicUsize::new(0);
static CHECKED: [AtomicUsize; 64] = [const { AtomicUsize::new(0) }; 64];
static CHECKED_N: AtomicUsize = AtomicUsize::new(0);
// Committed regions already verified with VirtualQuery: (base, end), 32 entries.
static REGIONS: [[AtomicUsize; 2]; 32] = [const { [const { AtomicUsize::new(0) }; 2] }; 32];
static REGIONS_N: AtomicUsize = AtomicUsize::new(0);

fn slot_of(f: usize) -> Option<&'static [AtomicUsize; 11]> {
    let mut i = (f >> 4).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 51; // 13 bits
    for _ in 0..32 {
        let e = &TABLE[i & (SLOTS - 1)];
        let cur = e[0].load(Ordering::Relaxed);
        if cur == f { return Some(e); }
        if cur == 0 && e[0].compare_exchange(0, f, Ordering::Relaxed, Ordering::Relaxed).is_ok() { return Some(e); }
        if e[0].load(Ordering::Relaxed) == f { return Some(e); }
        i += 1;
    }
    None
}

/// `a..a+4` readable: from the region cache, else one VirtualQuery whose region is then cached (read/write only).
unsafe fn safe_u32(a: usize) -> Option<u32> {
    for r in REGIONS.iter() {
        let (b, e) = (r[0].load(Ordering::Relaxed), r[1].load(Ordering::Relaxed));
        if b != 0 && a >= b && a + 4 <= e { return Some(rd(a)); }
    }
    use windows_sys::Win32::System::Memory::{VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_READWRITE};
    let mut m: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
    if VirtualQuery(a as *const _, &mut m, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) == 0 { return None; }
    if m.State != MEM_COMMIT || m.Protect != PAGE_READWRITE { return None; }
    let (b, e) = (m.BaseAddress as usize, m.BaseAddress as usize + m.RegionSize);
    if a + 4 > e { return None; }
    let n = REGIONS_N.fetch_add(1, Ordering::Relaxed);
    if n < 32 { REGIONS[n][0].store(b, Ordering::Relaxed); REGIONS[n][1].store(e, Ordering::Relaxed); }
    Some(rd(a))
}

unsafe fn on_text_exists(image: usize, k: u32, exists: usize) {
    // each distinct key once
    if CHECKED.iter().any(|c| c.load(Ordering::Relaxed) == k as usize + 1) { return; }
    let n = CHECKED_N.fetch_add(1, Ordering::Relaxed);
    CHECKED[n & 63].store(k as usize + 1, Ordering::Relaxed);
    let at = |x: usize| if x >= image && x < image + 0x10000000 { format!("image+{:#x}", x - image) } else { format!("{x:#x}") };
    for e in TABLE.iter() {
        let f = e[0].load(Ordering::Relaxed); if f == 0 { continue; }
        for j in [1usize, 2, 3, 4, 6, 7, 8, 9] {
            let v = e[j].load(Ordering::Relaxed);
            if v == 0 { continue; }
            let how = if v as u32 == k { Some("the key itself".to_string()) } else { key_of_id(v, k).map(|w| format!("joaat(\"{v}{w}\")")) };
            if let Some(how) = how {
                let mut rep = match REPORTED.try_lock() { Ok(r) => r, Err(_) => return };
                if rep.contains(&f) { continue; }
                rep.push(f); drop(rep);
                let kind = if j < 5 { "return value" } else { "output argument" };
                log(&format!("natlog: text_exists({k:#010x}) -> {exists}: key = {how}; {v:#x} is a recent {kind} of native {}", at(f)));
            }
        }
    }
}

unsafe extern "system" fn dispatch(ctx: usize, f: usize) {
    // ctx = the VM's native call info {args*, ret*, ...}; never read through a null or odd pointer
    let args = rq(ctx); let retp = rq(ctx + 8);
    let mut av = [0usize; 3];
    if ok_ptr(args) { for i in 0..3 { av[i] = rq(args + 8 * i); } }
    let native: unsafe extern "system" fn(usize) = std::mem::transmute(f);
    native(ctx);
    CALLS.fetch_add(1, Ordering::Relaxed);
    let r = if ok_ptr(retp) { rd(retp) as usize } else { 0 };
    let image = crate::image_base();
    if f == image + NATIVE_TEXT_EXISTS {
        TEXT_CALLS.fetch_add(1, Ordering::Relaxed);
        on_text_exists(image, av[0] as u32, r);
        return;
    }
    let e = match slot_of(f) { Some(e) => e, None => return };
    if r != 0 { let i = e[5].fetch_add(1, Ordering::Relaxed) % 4; e[1 + i].store(r, Ordering::Relaxed); }
    // output arguments: pointers into the script stack near the argument block
    for &v in &av {
        if ok_ptr(v) && v.abs_diff(args) < 0x40000 {
            if let Some(x) = safe_u32(v) { if x != 0 { let i = e[10].fetch_add(1, Ordering::Relaxed) % 4; e[6 + i].store(x as usize, Ordering::Relaxed); } }
        }
    }
}

#[no_mangle]
pub unsafe extern "system" fn vi_natlog_on(_: *const u64) -> u32 {
    let image = crate::image_base(); if image == 0 { return 1; }
    if HOOKED.load(Ordering::SeqCst) != 0 { return 0; }
    let site = image + SITE;
    let page = match hook::near_page(image) { Some(p) => p, None => return 2 };
    let mut c: Vec<u8> = vec![];
    c.extend_from_slice(&ORIG[..11]);                                   // lea rcx,[rsp+0xa8]; vzeroupper
    c.extend_from_slice(&[0x4c, 0x89, 0xfa]);                            // mov rdx, r15
    c.extend_from_slice(&[0x48, 0xb8]); c.extend_from_slice(&(dispatch as *const () as usize as u64).to_le_bytes());
    c.extend_from_slice(&[0xff, 0xd0]);                                  // call rax
    c.extend_from_slice(&[0xff, 0x25, 0x00, 0x00, 0x00, 0x00]); c.extend_from_slice(&((site + 14) as u64).to_le_bytes());
    std::ptr::copy_nonoverlapping(c.as_ptr(), page as *mut u8, c.len());
    match hook::patch_n(site, &ORIG, &hook::jmp_rel32(site, page, 14)) {
        Ok(()) => { HOOKED.store(site, Ordering::SeqCst); log(&format!("natlog: VM native-call hook at {site:#x} -> {page:#x} (auto-off in 90 s)"));
                    std::thread::spawn(|| { std::thread::sleep(std::time::Duration::from_secs(90)); vi_natlog_off(std::ptr::null()); }); 0 }
        Err(cur) => { log(&format!("natlog: unexpected bytes {cur:02x?}")); 3 }
    }
}
#[no_mangle]
pub unsafe extern "system" fn vi_natlog_off(_: *const u64) -> u32 {
    let site = HOOKED.swap(0, Ordering::SeqCst); if site == 0 { return 0; }
    let cur = std::slice::from_raw_parts(site as *const u8, 14).to_vec();
    match hook::patch_n(site, &cur, &ORIG) { Ok(()) => log("natlog: hook removed"), Err(c) => log(&format!("natlog: remove failed {c:02x?}")) }
    let natives = TABLE.iter().filter(|e| e[0].load(Ordering::Relaxed) != 0).count(); let regions = REGIONS_N.load(Ordering::Relaxed);
    let keys: Vec<String> = CHECKED.iter().map(|c| c.load(Ordering::Relaxed)).filter(|&v| v != 0).map(|v| format!("{:#010x}", v - 1)).collect();
    log(&format!("natlog summary: {} native calls, {} text_exists calls, {natives} natives seen, {regions} stack regions cached, keys checked: {}",
        CALLS.load(Ordering::Relaxed), TEXT_CALLS.load(Ordering::Relaxed), keys.join(" ")));
    std::thread::sleep(std::time::Duration::from_millis(50)); 0
}
