//! Readable-memory checks and hex dumps into vi_radio.log (icon.rs uses them); with the `dev` feature also research
//! exports, called from tools/inject.py `call`: read-only dumps. Nothing here writes game
//! memory; the only game code it runs is the asset-registry lookup (image+0x4f66960: u64 key -> slot address or 0).
use crate::game::*;
use crate::log;
use std::fmt::Write as _;
use windows_sys::Win32::System::Memory::{VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_GUARD, PAGE_NOACCESS};

pub const FN_LOOKUP: usize = 0x4f66960;

pub unsafe fn readable(a: usize, n: usize) -> bool {
    let mut m: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
    a > 0x10000 && VirtualQuery(a as *const _, &mut m, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) != 0 && m.State == MEM_COMMIT
        && (m.Protect & (PAGE_NOACCESS | PAGE_GUARD)) == 0 && (m.BaseAddress as usize + m.RegionSize) >= a + n
}
fn ann(image: usize, v: usize) -> String {
    if v >= image && v < image + 0x10000000 { format!("image+{:#x}", v - image) } else { format!("{v:#x}") }
}
pub unsafe fn dump(image: usize, a: usize, n: usize, tag: &str) {
    if !readable(a, n) { log(&format!("{tag}: {a:#x} not readable")); return; }
    log(&format!("{tag}: {a:#x} ({n:#x} bytes)"));
    for off in (0..n).step_by(0x10) {
        let mut s = String::new();
        let _ = write!(s, "  {:#x}:", a + off);
        for k in 0..16 { let _ = write!(s, " {:02x}", rb(a + off + k)); }
        let _ = write!(s, "   {} {}", ann(image, rq(a + off)), ann(image, rq(a + off + 8)));
        log(&s);
    }
}

/// arg -> u64 key. Looks the key up, dumps the slot, the object it holds, and every heap pointer inside that object
/// one level deep.
#[cfg(feature = "dev")]
#[no_mangle]
pub unsafe extern "system" fn vi_probe_key(arg: *const u64) -> u32 {
    if !crate::build_ok() || arg.is_null() { return 1; }
    let key = *arg;
    let image = match crate::find_image() { Some((b, _)) => b, None => return 1 };
    let lookup: unsafe extern "system" fn(u64) -> usize = std::mem::transmute(image + FN_LOOKUP);
    let slot = lookup(key);
    log(&format!("probe key {key:#x}: lookup -> slot {slot:#x}"));
    if slot == 0 { return 2; }
    dump(image, slot & !0xf, 0x40, "slot area");
    let obj = rq(slot);
    log(&format!("slot value {}", ann(image, obj)));
    if !readable(obj, 0x100) { return 3; }
    dump(image, obj, 0x100, "object");
    for off in (0..0x100).step_by(8) {
        let v = rq(obj + off);
        if v > 0x10000 && v < 0x7fff_0000_0000 && !(v >= image && v < image + 0x10000000) && readable(v, 0x40) {
            dump(image, v, 0x40, &format!("  obj+{off:#x} ->"));
        }
    }
    0
}

#[cfg(feature = "dev")] pub const FN_REQUEST: usize = 0x31fa70;   // (u64 key, u32* handle) -> bool; handle addref'd (the icon ref object's slot 4 does this)
#[cfg(feature = "dev")] pub const FN_RELEASE: usize = 0x4e3af50;  // (u32* handle): release + reset to 0x80000000
#[cfg(feature = "dev")] pub const G_T1: usize = 0x98cc2c8;        // handle table 1: 16-byte records, index = handle & 0x1fffffff (1-based)
#[cfg(feature = "dev")] pub const G_T2: usize = 0x98cc2d8;        // table 2: 48-byte records

/// arg -> u64 key. Requests the asset handle for the key the way the wheel's icon reference does, dumps the handle
/// tables' records for it and whatever they point to, then releases the handle again.
#[cfg(feature = "dev")]
#[no_mangle]
pub unsafe extern "system" fn vi_probe_handle(arg: *const u64) -> u32 {
    if !crate::build_ok() || arg.is_null() { return 1; }
    let key = *arg;
    let image = match crate::find_image() { Some((b, _)) => b, None => return 1 };
    let request: unsafe extern "system" fn(u64, *mut u32) -> u8 = std::mem::transmute(image + FN_REQUEST);
    let release: unsafe extern "system" fn(*mut u32) = std::mem::transmute(image + FN_RELEASE);
    let mut h: u32 = 0x8000_0000;
    let ok = request(key, &mut h);
    log(&format!("probe handle for key {key:#x}: ok {ok} handle {h:#x}"));
    if ok == 0 { return 2; }
    let idx = (h & 0x1fff_ffff) as usize;
    let t1 = rq(image + G_T1); let t2 = rq(image + G_T2);
    log(&format!("T1 {t1:#x} T2 {t2:#x} idx {idx:#x}"));
    if t1 != 0 { dump(image, t1 + 16 * idx - 0x20, 0x40, "T1 record area (record = base+16*idx-16)"); }
    if t2 != 0 {
        let rec = t2 + 48 * idx - 0x30;
        dump(image, rec, 0x60, "T2 record area (record ~ base+48*idx-48)");
        for off in (0..0x60).step_by(8) {
            let v = rq(rec + off);
            if v > 0x10000 && v < 0x7fff_0000_0000 && !(v >= image && v < image + 0x10000000) && readable(v, 0x80) {
                dump(image, v, 0x80, &format!("  rec+{off:#x} ->"));
            }
        }
    }
    release(&mut h);
    log(&format!("released; handle now {h:#x}"));
    0
}
