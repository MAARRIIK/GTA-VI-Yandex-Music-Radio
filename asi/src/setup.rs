//! Step 2: the v1 recipe in-process. Clone an idle wheel station (VCRR by default) into our own page as the "Yandex Music"
//! station, patch the wheel's UI entry (name donor row -> our hash, VCRR's icon) and rename it through the text system.
//! What the clone's music streams do is silence.rs's and inject.rs's business.
use crate::game::*;
use crate::log;
use std::sync::atomic::{AtomicUsize, Ordering};
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Memory::{VirtualAlloc, VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, MEM_PRIVATE, MEM_RESERVE,
    PAGE_GUARD, PAGE_NOACCESS, PAGE_READWRITE};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

pub const RC_HASH: u32 = 0xF60CF1EA;   // joaat("vip_radio_custom")
pub const TEMPLATE: u32 = 0xa7e557a1;  // VCRR
pub const NAME_DONOR: u32 = 0xFD094486; // UI table row we repurpose (off-wheel station here)
pub const VAULT_KEY: u32 = 0x6c6e7c4a;  // text key of "The Vault" (station off the wheel here): its string pointer becomes ours
pub const ST_SIZE: usize = 0x670; pub const AS_OFF: usize = 0x700; pub const AS_MAX: usize = 0x400; pub const ST_SLOT: usize = 0x61c;
pub const O_TAB: usize = 0x8; pub const O_TAB_CNT: usize = 0x10;
pub const NAME_MAX: usize = 0x100; pub const NAME_OFF: usize = 0xe00; // label buffer inside the clone page (radio_link.py writes it too)

pub const KNOWN_ENTRY: usize = 0x1a404dc7f0; // key table entry seen on every launch so far; verified before use
pub static CLONE: AtomicUsize = AtomicUsize::new(0);
pub static TEXT_OBJ: AtomicUsize = AtomicUsize::new(0);
static TEXT_PTR_OLD: AtomicUsize = AtomicUsize::new(0);

#[inline] unsafe fn wq(a: usize, v: usize) { core::ptr::write_unaligned(a as *mut usize, v) }
#[inline] unsafe fn wd(a: usize, v: u32) { core::ptr::write_unaligned(a as *mut u32, v) }

fn find_in_list(r: usize, hash: u32) -> Option<(usize, usize)> {
    let n = station_count(r) as usize;
    (0..n).map(|i| (i, station_at(r, i))).find(|&(_, s)| s != 0 && station_hash(s) == hash)
}

// ---- read-only readiness checks (loaded by larp at process start from Larp\mods\: wait until these hold) ----

/// The station list is filled and holds our clone, or the template in the layout add_station expects.
pub unsafe fn template_ready(r: usize) -> bool {
    let count = station_count(r) as usize; let wheel = wheel_count(r) as usize;
    if !(100..255).contains(&count) || !(20..=24).contains(&wheel) { return false; }
    if find_in_list(r, RC_HASH).is_some() { return true; }
    match find_in_list(r, TEMPLATE) {
        Some((_, tpl)) => rq(tpl) == tpl && rq(tpl + 0x18) == tpl + 0x20 && rq(tpl + 0x190) == tpl + 0x198
            && rq(tpl + 0x268) == tpl + 0x270 && rq(tpl + ST_ASSET) != 0,
        None => false,
    }
}

/// The wheel's UI table is there with the row patch_ui repurposes (or already ours).
pub unsafe fn ui_ready(r: usize) -> bool {
    let tab = rq(r + O_TAB); let n = (rd(r + O_TAB_CNT) & 0xffff) as usize;
    tab != 0 && (0..n).any(|i| { let h = rd(tab + i * 0x18); h == RC_HASH || h == NAME_DONOR })
}

/// The Vault's text entry is at the known address (no scan).
pub unsafe fn text_known() -> bool { text_at_known(VAULT_KEY).is_some() }

/// Clone the template into a fresh page and insert it at the end of the wheel. Returns the clone address.
pub unsafe fn add_station(r: usize) -> Result<usize, String> {
    if let Some((i, s)) = find_in_list(r, RC_HASH) { CLONE.store(s, Ordering::SeqCst); log(&format!("custom station already in the list at {i} ({s:#x})")); return Ok(s); }
    let (ti, tpl) = find_in_list(r, TEMPLATE).ok_or("template station (VCRR) not in the list")?;
    let ok = rq(tpl) == tpl && rq(tpl + 0x18) == tpl + 0x20 && rq(tpl + 0x190) == tpl + 0x198 && rq(tpl + 0x268) == tpl + 0x270;
    if !ok { return Err("template self pointers do not match the known layout".into()); }
    let count = station_count(r) as usize; let wheel = wheel_count(r) as usize;
    if !(100..255).contains(&count) || !(20..=24).contains(&wheel) { return Err(format!("unexpected count {count} / wheel {wheel}")); }
    let asset = rq(tpl + ST_ASSET);
    let page = VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as usize;
    if page == 0 { return Err("VirtualAlloc failed".into()); }
    let st = std::slice::from_raw_parts_mut(page as *mut u8, ST_SIZE);
    st.copy_from_slice(std::slice::from_raw_parts(tpl as *const u8, ST_SIZE));
    let a = std::slice::from_raw_parts_mut((page + AS_OFF) as *mut u8, AS_MAX);
    a.copy_from_slice(std::slice::from_raw_parts(asset as *const u8, AS_MAX));
    let mut alen = AS_MAX;
    for k in 12..AS_MAX - 5 { if a[k] == 0x10 && a[k + 2] == 0xa0 && a[k + 3] == 0xaa && a[k + 4] == 0xaa { alen = k; break; } }
    for x in &mut a[alen..] { *x = 0; }
    // self pointers, asset pointer
    for (off, d) in [(0usize, 0usize), (0x18, 0x20), (0x190, 0x198), (0x268, 0x270)] { wq(page + off, page + d); }
    wq(page + ST_ASSET, page + AS_OFF);
    // The clone inherits VCRR's audio id. Leave it unassigned so the game gives our station a distinct id when first
    // selected; otherwise inject.rs's sound-id match replaces VCRR's own wave players too.
    core::ptr::write_unaligned((page + crate::inject::ST_SOUND_ID) as *mut u16, u16::MAX);
    // add3 resets: empty stream list, PS5 T3 resets shifted -8 from +0x330, no physical slot
    wd(page + 0x14, 0); st[0x20..0x120].fill(0);
    wq(page + 0x330, 0xffffffff); wd(page + 0x338, 0); wq(page + 0x340, 0x7f); wq(page + 0x348, 0x7f);
    st[0x350..0x360].fill(0); st[0x368..0x3a0].fill(0); wq(page + 0x3a0, 0xbff0000000000000);
    st[0x3e7..0x60a].fill(0); wd(page + ST_SLOT, 0xffffffff);
    // asset: our hash, no tracks, no refs
    wd(page + AS_OFF + 8, RC_HASH);
    if alen > 0x48 { wd(page + AS_OFF + 0x3c, 0); a[0x40..alen].fill(0); }
    wd(page + AS_OFF + 0x38, 0); wd(page + AS_OFF + 0x14, 0xffffffff); a[0x18..0x40].fill(0);
    wd(page + AS_OFF + 0x2c, 0xffffffff); // no stereo submix effect (0 is not "none"; matters once the station plays, item 3)
    log(&format!("clone page {page:#x} from template wheel[{ti}] {tpl:#x} (asset {alen:#x} bytes)"));
    CLONE.store(page, Ordering::SeqCst);   // before the insert: the hook must already know it
    // list insert: list[count] = list[wheel]; count+1; list[wheel] = clone; wheel+1; changed
    let l = r + O_LIST;
    wq(l + 8 * count, rq(l + 8 * wheel)); wd(r + O_COUNT, (count + 1) as u32);
    wq(l + 8 * wheel, page); wd(r + O_WHEEL, (wheel + 1) as u32); wd(r + O_CHANGE, 1);
    log(&format!("custom station inserted at wheel slot {wheel}; count {count}->{}", count + 1));
    Ok(page)
}

/// UI table row: NAME_DONOR's row -> our hash, text key VAULT_KEY, icon = the template's. Idempotent.
pub unsafe fn patch_ui(r: usize) -> Result<(), String> {
    let tab = rq(r + O_TAB); let n = (rd(r + O_TAB_CNT) & 0xffff) as usize;
    let mut ours = None; let mut icon = 0usize;
    for i in 0..n {
        let e = tab + i * 0x18; let h = rd(e);
        if h == TEMPLATE { icon = rq(e + 8); }
        if h == RC_HASH || h == NAME_DONOR { ours = Some(e); }
    }
    let e = ours.ok_or("neither our row nor the donor row in the UI table")?;
    wd(e, RC_HASH); wd(e + 4, VAULT_KEY); if icon != 0 { wq(e + 8, icon); }
    wd(r + O_CHANGE, 0x00010001);
    log(&format!("UI row {:#x}: hash {RC_HASH:#x}, key {VAULT_KEY:#x}, icon {icon:#x}", e));
    Ok(())
}

/// Find the text key table entry {u32 key, u32 0, u64 obj} for VAULT_KEY whose obj -> {vtable, char* "The Vault"}.
unsafe fn find_text_obj(key: u32) -> Option<usize> {
    if let Some(obj) = text_at_known(key) { log("text object found at the known address"); return Some(obj); }
    log("text object: known address did not match, scanning");
    find_text_scan(key)
}

/// The key-table entry at KNOWN_ENTRY (seen there on every launch so far), if it is `key`'s and its object holds The
/// Vault's (or our) text.
unsafe fn text_at_known(key: u32) -> Option<usize> {
    let e = copy::<16>(KNOWN_ENTRY)?;
    if u32::from_le_bytes(e[0..4].try_into().ok()?) != key || u32::from_le_bytes(e[4..8].try_into().ok()?) != 0 { return None; }
    let obj = usize::from_le_bytes(e[8..16].try_into().ok()?);
    vault_text_obj(obj)
}

/// `N` bytes at `a` in this process, copied with ReadProcessMemory: None (not a fault inside the game) when that
/// memory is not there or was freed meanwhile. This runs while the game is still loading and freeing memory: a
/// VirtualQuery check followed by a plain read could still fault in between.
unsafe fn copy<const N: usize>(a: usize) -> Option<[u8; N]> {
    let mut out = [0u8; N];
    let mut got = 0usize;
    let ok = ReadProcessMemory(GetCurrentProcess(), a as *const _, out.as_mut_ptr() as *mut _, N, &mut got);
    (ok != 0 && got == N).then_some(out)
}

/// `obj` if it is a text object {vtable, char*} whose string is The Vault's (or, renamed already, ours).
unsafe fn vault_text_obj(obj: usize) -> Option<usize> {
    if obj <= 0x10000 { return None; }
    let sp = usize::from_le_bytes(copy::<8>(obj + 8)?);
    if sp <= 0x10000 { return None; }
    let s = copy::<10>(sp)?;
    (s == *b"The Vault\0" || s.starts_with(b"Yandex")).then_some(obj)
}

/// The Vault's text entry is somewhere in memory (a scan: see find_text_scan). For hosts that do not keep it at
/// KNOWN_ENTRY (vodka): lib.rs wait_ready asks this, a few seconds apart, instead of waiting for the address.
pub unsafe fn text_scan_finds() -> bool { find_text_scan(VAULT_KEY).is_some() }

/// Every private region, for the entry {key, 0, obj} whose obj holds The Vault's (or our) text. The regions are copied
/// out in chunks with ReadProcessMemory, which fails on memory the game frees while we read (this runs while the game
/// is still loading) instead of faulting inside the game process.
unsafe fn find_text_scan(key: u32) -> Option<usize> {
    const CHUNK: usize = 1 << 20;
    let proc = GetCurrentProcess();
    let mut buf = vec![0u8; CHUNK + 16];
    let mut a = 0usize; let mut mbi: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
    while a < 0x7fff_ffff_0000 {
        if VirtualQuery(a as *const _, &mut mbi, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) == 0 { break; }
        let base = mbi.BaseAddress as usize; let size = mbi.RegionSize;
        if mbi.State == MEM_COMMIT && mbi.Type == MEM_PRIVATE && (mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD)) == 0 && size <= (512 << 20) {
            let mut off = 0usize;
            while off < size {
                // 16 bytes more than the step, so an entry across a chunk edge is whole in one of them
                let want = (size - off).min(CHUNK + 16);
                let mut got = 0usize;
                ReadProcessMemory(proc, (base + off) as *const _, buf.as_mut_ptr() as *mut _, want, &mut got); // partial copies count
                let mut i = 0usize;
                while i + 16 <= got {
                    let p = buf.as_ptr().add(i);
                    if core::ptr::read_unaligned(p as *const u32) == key && core::ptr::read_unaligned(p.add(4) as *const u32) == 0 {
                        let obj = core::ptr::read_unaligned(p.add(8) as *const usize);
                        if let Some(obj) = vault_text_obj(obj) { return Some(obj); }
                    }
                    i += 8; // entries are 8-aligned
                }
                off += CHUNK;
            }
        }
        a = base + size;
    }
    None
}

/// Point The Vault's text object at the clone page's label buffer holding `text`.
pub unsafe fn set_name(text: &str) -> Result<usize, String> {
    let clone = CLONE.load(Ordering::SeqCst);
    if clone == 0 { return Err("no clone".into()); }
    let obj = find_text_obj(VAULT_KEY).ok_or("text object for The Vault not found")?;
    let buf = clone + NAME_OFF;
    write_name(buf, text);
    let old = rq(obj + 8);
    if old != buf { TEXT_PTR_OLD.store(old, Ordering::SeqCst); }
    TEXT_OBJ.store(obj, Ordering::SeqCst);
    wq(obj + 8, buf);
    log(&format!("text obj {obj:#x} string pointer {old:#x} -> clone label buffer {buf:#x} (\"{text}\")"));
    Ok(buf)
}
pub unsafe fn write_name(buf: usize, text: &str) {
    let b = text.as_bytes(); let n = b.len().min(NAME_MAX - 1);
    std::ptr::copy_nonoverlapping(b.as_ptr(), buf as *mut u8, n); std::ptr::write_bytes((buf + n) as *mut u8, 0, NAME_MAX - n);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// find_text_scan (chunked ReadProcessMemory copies) sees an entry that crosses a chunk edge and one at the start of a
    /// later chunk, and finds nothing for a key that is not there.
    #[test]
    fn text_scan_finds_entries_around_chunk_edges() {
        unsafe {
            let size = 4usize << 20;
            let region = VirtualAlloc(std::ptr::null(), size, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as usize;
            assert_ne!(region, 0);
            // a text object {vtable, char*} and its string, as set_name leaves them
            let (obj, text) = (region + 0x2000, region + 0x3000);
            std::ptr::copy_nonoverlapping(b"Yandex\0".as_ptr(), text as *mut u8, 7);
            wq(obj, 0x1234_5678); wq(obj + 8, text);
            // entries {key, 0, obj}: the first spans the 1 MiB edge (last 8 bytes of chunk 0 and first 8 of chunk 1)
            let entry_a = region + (1 << 20) - 8;
            wd(entry_a, 0x00a1_b2c3); wd(entry_a + 4, 0); wq(entry_a + 8, obj);
            let entry_b = region + (2 << 20);
            wd(entry_b, 0x00d4_e5f6); wd(entry_b + 4, 0); wq(entry_b + 8, obj);
            assert_eq!(find_text_scan(0x00a1_b2c3), Some(obj));
            assert_eq!(find_text_scan(0x00d4_e5f6), Some(obj));
            assert_eq!(find_text_scan(0x00ee_ee01), None);
            windows_sys::Win32::System::Memory::VirtualFree(region as *mut _, 0, windows_sys::Win32::System::Memory::MEM_RELEASE);
        }
    }
}
