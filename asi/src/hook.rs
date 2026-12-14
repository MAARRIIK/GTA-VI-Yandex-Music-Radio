//! Code patching helpers: a trampoline page within +-2 GB of the game image (rel32 reach) and a guarded 5-byte call
//! rewrite with the original bytes verified first.
use windows_sys::Win32::System::Memory::{VirtualAlloc, VirtualProtect, VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, MEM_FREE,
    MEM_RESERVE, PAGE_EXECUTE_READWRITE};
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// One RWX page allocated in the first free region after the image (same trick as tools/silence.py).
pub fn near_page(image: usize) -> Option<usize> {
    unsafe {
        let mut a = image;
        let mut mbi: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
        while a < image + 0x7000_0000 {
            if VirtualQuery(a as *const _, &mut mbi, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) == 0 { return None; }
            let b = mbi.BaseAddress as usize;
            if mbi.State == MEM_FREE && mbi.RegionSize >= 0x20000 {
                let want = (b + 0xffff) & !0xffff;
                let p = VirtualAlloc(want as *const _, 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
                if !p.is_null() { return Some(p as usize); }
            }
            a = b + mbi.RegionSize;
        }
        None
    }
}

pub fn rel32_call(site: usize, target: usize) -> [u8; 5] {
    let rel = (target as i64 - (site as i64 + 5)) as i32;
    let mut b = [0xe8u8; 5]; b[1..].copy_from_slice(&rel.to_le_bytes()); b
}

/// Replace 5 bytes at `site` if they equal `expect`. Returns Ok(()) or Err(current bytes).
pub fn patch5(site: usize, expect: [u8; 5], new: [u8; 5]) -> Result<(), [u8; 5]> {
    unsafe {
        let cur = *(site as *const [u8; 5]);
        if cur == new { return Ok(()); }
        if cur != expect { return Err(cur); }
        let mut old = 0u32;
        if VirtualProtect(site as *const _, 5, PAGE_EXECUTE_READWRITE, &mut old) == 0 { return Err(cur); }
        std::ptr::copy_nonoverlapping(new.as_ptr(), site as *mut u8, 5);
        let mut tmp = 0u32;
        VirtualProtect(site as *const _, 5, old, &mut tmp);
        FlushInstructionCache(GetCurrentProcess(), site as *const _, 5);
        Ok(())
    }
}

/// Replace `new.len()` bytes at `site` if they equal `expect` (same length). Ok(()) or Err(current bytes).
/// Bytes that fit in one aligned 8-byte word (function entries are 16-aligned) go in with one compare-exchange: the
/// write is never torn, and bytes next to it that change meanwhile (another mod's jump target) are kept. A thread
/// already part-way through the replaced instructions is not covered; patching a running function always had that risk.
pub fn patch_n(site: usize, expect: &[u8], new: &[u8]) -> Result<(), Vec<u8>> {
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
    unsafe {
        let n = new.len();
        let cur = std::slice::from_raw_parts(site as *const u8, n).to_vec();
        if cur == new { return Ok(()); }
        if cur != expect { return Err(cur); }
        let mut old = 0u32;
        if VirtualProtect(site as *const _, n, PAGE_EXECUTE_READWRITE, &mut old) == 0 { return Err(cur); }
        let (word, at) = (site & !7, site & 7);
        let mut res = Ok(());
        if n > 0 && at + n <= 8 {
            let w = &*(word as *const AtomicU64);
            let mut was = w.load(SeqCst);
            loop {
                let mut b = was.to_le_bytes();
                if &b[at..at + n] != expect { res = Err(b[at..at + n].to_vec()); break; } // changed meanwhile
                b[at..at + n].copy_from_slice(new);
                match w.compare_exchange(was, u64::from_le_bytes(b), SeqCst, SeqCst) { Ok(_) => break, Err(now) => was = now }
            }
        } else {
            std::ptr::copy_nonoverlapping(new.as_ptr(), site as *mut u8, n);
        }
        let mut tmp = 0u32;
        VirtualProtect(site as *const _, n, old, &mut tmp);
        FlushInstructionCache(GetCurrentProcess(), site as *const _, n);
        res
    }
}

/// `jmp rel32` + nops to `len` bytes.
pub fn jmp_rel32(site: usize, target: usize, len: usize) -> Vec<u8> {
    let rel = (target as i64 - (site as i64 + 5)) as i32;
    let mut b = vec![0xe9u8]; b.extend_from_slice(&rel.to_le_bytes()); while b.len() < len { b.push(0x90); } b
}

/// A jump at a function entry, as hook libraries write them.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    /// `jmp rel32`
    Rel,
    /// `jmp [rip+disp32]`, reading its target from this slot (disp 0: the 8 bytes right after the instruction)
    Slot(usize),
    /// `mov rax/r11, imm64; jmp rax/r11`, this many bytes (position-independent)
    Reg(usize),
}

/// Where the jump at `at` goes, and its kind. None: no such jump. Not `jmp rel8`: that is a hot patch, whose hook goes
/// on 2 bytes into the function, into the bytes our 5-byte jump would take.
unsafe fn jump_at(at: usize) -> Option<(usize, Kind)> {
    if !crate::probe::readable(at, 14) { return None; }
    let b = std::slice::from_raw_parts(at as *const u8, 14);
    let i32_at = |i: usize| i32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as isize;
    let u64_at = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap()) as usize;
    match b {
        [0xe9, ..] => Some((at.wrapping_add(5).wrapping_add_signed(i32_at(1)), Kind::Rel)),
        [0xff, 0x25, ..] => {
            let slot = at.wrapping_add(6).wrapping_add_signed(i32_at(2));
            if !crate::probe::readable(slot, 8) { return None; }
            Some((std::ptr::read_unaligned(slot as *const usize), Kind::Slot(slot)))
        }
        [0x48, 0xb8, _, _, _, _, _, _, _, _, 0xff, 0xe0, ..] => Some((u64_at(2), Kind::Reg(12))),
        [0x49, 0xbb, _, _, _, _, _, _, _, _, 0x41, 0xff, 0xe3, ..] => Some((u64_at(2), Kind::Reg(13))),
        _ => None,
    }
}

/// The loaded module a code address is in, as "name+0xoffset"; None if it is in none (a hook's code page, or freed).
pub fn owner(addr: usize) -> Option<String> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleExW,
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT};
    unsafe {
        let mut m = std::ptr::null_mut();
        if GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                              addr as *const u16, &mut m) == 0 || m.is_null() { return None; }
        let mut buf = [0u16; 512];
        let n = GetModuleFileNameW(m, buf.as_mut_ptr(), buf.len() as u32) as usize;
        let path = String::from_utf16_lossy(&buf[..n]);
        let name = path.rsplit(['\\', '/']).next().filter(|s| !s.is_empty()).unwrap_or("?").to_string();
        Some(format!("{name}+{:#x}", addr - m as usize))
    }
}

/// Committed, executable memory at `a`.
unsafe fn executable(a: usize) -> bool {
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE, PAGE_EXECUTE_READ, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD};
    let mut m: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
    a > 0x10000 && VirtualQuery(a as *const _, &mut m, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) != 0
        && m.State == MEM_COMMIT && (m.Protect & PAGE_GUARD) == 0
        && (m.Protect & (PAGE_EXECUTE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY)) != 0
}

/// Another mod's detour at `site` (a jump where the function's prologue should be): (where the site jumps to now, the
/// jump's kind, where it ends up, for the log). Followed through up to 4 jumps outside any module (hook libraries put a
/// relay page between). The end must be executable and not `hook_fn` (ours already there).
unsafe fn foreign_hook(site: usize, hook_fn: usize) -> Result<(usize, Kind, String), String> {
    let (first, kind) = jump_at(site).ok_or("no jump there")?;
    let mut end = first;
    for _ in 0..4 {
        if owner(end).is_some() { break; }
        match jump_at(end) { Some((next, _)) => end = next, None => break }
    }
    if end == hook_fn { return Err("it is our own hook".into()); }
    if !executable(first) || !executable(end) { return Err(format!("the jump leads to {end:#x}, which is not code")); }
    Ok((first, kind, owner(end).unwrap_or_else(|| format!("a code page of its own at {end:#x}"))))
}

/// `orig` for a chained detour: code that does what the site's jump did. A `jmp rel32` goes straight to its target
/// (no stub); a pointer jump reads its slot on every call, as the site's jump would (the other mod may retarget or
/// disable its hook through it); a register jump is copied (it is position-independent). Empty: no stub.
fn orig_stub(site: usize, stub: usize, kind: Kind) -> Vec<u8> {
    match kind {
        Kind::Rel => vec![],
        Kind::Slot(slot) => {
            let rel = slot as i64 - (stub as i64 + 6);
            if let Ok(rel) = i32::try_from(rel) {
                let mut c = vec![0xff, 0x25]; c.extend_from_slice(&rel.to_le_bytes()); c // jmp [rip+rel] (the same slot)
            } else {
                let mut c = vec![0x48, 0xb8]; c.extend_from_slice(&(slot as u64).to_le_bytes()); // mov rax, slot
                c.extend_from_slice(&[0xff, 0x20]); c                                              // jmp [rax]
            }
        }
        Kind::Reg(len) => unsafe { std::slice::from_raw_parts(site as *const u8, len).to_vec() },
    }
}

/// Detour `site` (whose first `prologue.len()` bytes are whole, position-independent instructions) into `hook_fn`,
/// using code space at `*at` on a page within rel32 reach: writes a trampoline (displaced prologue + jmp back, returned)
/// and an entry thunk (`mov r8, [rsp]` when `pass_ret`, so the hook sees its caller's return address as a 3rd argument;
/// then `mov rax, hook_fn; jmp rax`), and patches the site with a jmp to the thunk. No stack frame of ours is ever
/// live while game code runs, so stack walks and exceptions see only real frames. Records the patch in `patches`:
/// (site, bytes to put back, the function's own bytes there).
/// Another mod's detour already at the site (VISE's core and others hook the text lookup, issues #8/#10): ours goes in
/// front of it. Only its first 5 bytes are replaced (its jump back may land right after them), and `orig` does what its
/// jump did (orig_stub), so a call through `orig` runs its hook as if the game had called the function. Returns `orig`.
pub unsafe fn detour(at: &mut usize, site: usize, prologue: &[u8], hook_fn: usize, pass_ret: bool,
                     orig: &std::sync::atomic::AtomicUsize,
                     patches: &std::sync::Mutex<Vec<(usize, Vec<u8>, Vec<u8>)>>) -> Result<usize, String> {
    let cur = std::slice::from_raw_parts(site as *const u8, prologue.len()).to_vec();
    let chain = if cur == prologue { None } else {
        match foreign_hook(site, hook_fn) {
            Ok(x) => Some(x),
            Err(why) => return Err(format!("site {site:#x} has unexpected bytes {cur:02x?} ({why})")),
        }
    };
    let tramp = *at;
    let c = match chain {
        Some((_, kind, _)) => orig_stub(site, tramp, kind),
        None => {
            let mut c = prologue.to_vec();
            c.extend_from_slice(&[0xff, 0x25, 0, 0, 0, 0]); c.extend_from_slice(&((site + prologue.len()) as u64).to_le_bytes());
            c
        }
    };
    std::ptr::copy_nonoverlapping(c.as_ptr(), tramp as *mut u8, c.len());
    let thunk = tramp + ((c.len() + 15) & !15);
    let mut t: Vec<u8> = vec![];
    if pass_ret { t.extend_from_slice(&[0x4c, 0x8b, 0x04, 0x24]); } // mov r8, [rsp]
    t.extend_from_slice(&[0x48, 0xb8]); t.extend_from_slice(&(hook_fn as u64).to_le_bytes()); t.extend_from_slice(&[0xff, 0xe0]);
    std::ptr::copy_nonoverlapping(t.as_ptr(), thunk as *mut u8, t.len());
    *at = thunk + ((t.len() + 15) & !15);
    // the hook calls the original through `orig`: it must be set before the jump goes in (a game thread can enter the
    // hook the moment the prologue is patched)
    let to = match chain { Some((first, Kind::Rel, _)) => first, _ => tramp };
    orig.store(to, std::sync::atomic::Ordering::SeqCst);
    let n = if chain.is_some() { 5 } else { prologue.len() };
    patch_n(site, &cur[..n], &jmp_rel32(site, thunk, n))
        .map_err(|now| format!("site {site:#x} has unexpected bytes {now:02x?}"))?;
    patches.lock().unwrap().push((site, cur[..n].to_vec(), prologue[..n].to_vec()));
    if let Some((_, _, who)) = chain {
        crate::log(&format!("hook: {} was already hooked by another mod (it jumps to {who}); ours goes in front of it",
                            owner(site).unwrap_or_else(|| format!("{site:#x}"))));
    }
    Ok(to)
}

/// Undo detours recorded by `detour` (last first), then give in-flight calls time to leave our code. Where another
/// mod's hook was under ours and that mod has taken it out since (its function's own bytes are back), nothing is put
/// back: its jump would lead into code that may be gone.
pub unsafe fn undo_detours(patches: &std::sync::Mutex<Vec<(usize, Vec<u8>, Vec<u8>)>>) -> usize {
    let mut p = patches.lock().unwrap(); let mut n = 0;
    while let Some((site, back, clean)) = p.pop() {
        let cur = std::slice::from_raw_parts(site as *const u8, back.len()).to_vec();
        if cur == clean { n += 1; continue; }
        if patch_n(site, &cur, &back).is_ok() { n += 1; } else { crate::log(&format!("detour restore at {site:#x} FAILED")); }
    }
    drop(p);
    std::thread::sleep(std::time::Duration::from_millis(100));
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    type F = extern "system" fn(u32) -> u32;
    type Patches = Mutex<Vec<(usize, Vec<u8>, Vec<u8>)>>;
    const PRO: [u8; 6] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55]; // push r15; push r14; push r13 (the text lookup's)
    /// After PRO: pop r13; pop r14; pop r15; lea eax, [rcx+1000]; ret. The "game function" answers x + 1000.
    const BODY: [u8; 13] = [0x41, 0x5d, 0x41, 0x5e, 0x41, 0x5f, 0x8d, 0x81, 0xe8, 0x03, 0, 0, 0xc3];

    /// Another mod's hook that never calls the original: x + 1000 (or + 2000 after it retargets).
    extern "system" fn theirs(x: u32) -> u32 { x + 1000 }
    extern "system" fn theirs2(x: u32) -> u32 { x + 2000 }
    /// Another mod's hook that calls the original through its own trampoline, and adds 1.
    static ORIG2: AtomicUsize = AtomicUsize::new(0);
    extern "system" fn theirs_tramp(x: u32) -> u32 {
        let f: F = unsafe { std::mem::transmute(ORIG2.load(Ordering::SeqCst)) };
        f(x) + 1
    }
    /// Ours: 7 is our key (42); anything else goes on through `orig`.
    static ORIG: AtomicUsize = AtomicUsize::new(0);
    extern "system" fn ours(x: u32) -> u32 {
        if x == 7 { return 42; }
        let f: F = unsafe { std::mem::transmute(ORIG.load(Ordering::SeqCst)) };
        f(x)
    }

    fn page() -> usize {
        let p = unsafe { VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) } as usize;
        assert_ne!(p, 0);
        p
    }
    fn put(at: usize, b: &[u8]) { unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), at as *mut u8, b.len()) } }
    fn bytes(at: usize, n: usize) -> Vec<u8> { unsafe { std::slice::from_raw_parts(at as *const u8, n).to_vec() } }
    fn abs_jmp(to: usize) -> Vec<u8> { let mut v = vec![0xff, 0x25, 0, 0, 0, 0]; v.extend_from_slice(&(to as u64).to_le_bytes()); v }
    fn call(site: usize, x: u32) -> u32 { let f: F = unsafe { std::mem::transmute(site) }; f(x) }
    fn game_fn(at: usize) { put(at, &PRO); put(at + 6, &BODY); }
    fn addr(f: F) -> usize { f as *const () as usize }

    /// All cases in one test: they share ORIG / ORIG2 (one layer each at a time).
    #[test]
    fn detours_chain_onto_another_mods_hook() {
        unsafe {
            let p = page();
            let mut at = near_page(p).expect("near page");
            let mine: Patches = Mutex::new(Vec::new());
            let other: Patches = Mutex::new(Vec::new());
            let hook = addr(ours);

            // 1. the plain case: the function's own prologue
            let f1 = p + 0x40;
            game_fn(f1);
            assert_eq!(call(f1, 5), 1005);
            detour(&mut at, f1, &PRO, hook, false, &ORIG, &mine).expect("plain detour");
            assert_eq!((call(f1, 7), call(f1, 5)), (42, 1005));
            assert_eq!(undo_detours(&mine), 1);
            assert_eq!(bytes(f1, 6), PRO);
            assert_eq!((call(f1, 7), call(f1, 5)), (1007, 1005));

            // 2. another mod's 14-byte `jmp [rip+0]` straight into its hook (VISE's core at the text lookup); it
            //    retargets the hook later through the 8 bytes after the jump: we follow, as the game would have
            let f2 = p + 0x80;
            let theirs_bytes = abs_jmp(addr(theirs));
            put(f2, &theirs_bytes);
            detour(&mut at, f2, &PRO, hook, false, &ORIG, &mine).expect("chained detour");
            assert_eq!(*(f2 as *const u8), 0xe9);
            assert_eq!(bytes(f2 + 5, 9), &theirs_bytes[5..]); // only 5 bytes replaced
            assert_eq!((call(f2, 7), call(f2, 5)), (42, 1005));
            put(f2 + 6, &(addr(theirs2) as u64).to_le_bytes());
            assert_eq!((call(f2, 7), call(f2, 5)), (42, 2005));
            assert_eq!(undo_detours(&mine), 1);
            assert_eq!(bytes(f2, 6), &theirs_bytes[..6]);
            assert_eq!(call(f2, 7), 2007);

            // 3. `jmp rel32` to a relay page that jumps on (MinHook's way); that mod takes its hook out before we do
            let f3 = p + 0xc0;
            let relay = p + 0x200;
            put(relay, &abs_jmp(addr(theirs)));
            put(f3, &jmp_rel32(f3, relay, 6));
            let o = detour(&mut at, f3, &PRO, hook, false, &ORIG, &mine).expect("chained via a relay");
            assert_eq!(o, relay);
            assert_eq!((call(f3, 7), call(f3, 5)), (42, 1005));
            put(f3, &PRO);
            assert_eq!(undo_detours(&mine), 1);
            assert_eq!(bytes(f3, 6), PRO); // their jump is not put back

            // 4. `mov rax, imm64; jmp rax` at the site: copied into the stub
            let f4 = p + 0x240;
            let mut m = vec![0x48, 0xb8]; m.extend_from_slice(&(addr(theirs) as u64).to_le_bytes()); m.extend_from_slice(&[0xff, 0xe0]);
            put(f4, &m);
            let o = detour(&mut at, f4, &PRO, hook, false, &ORIG, &mine).expect("chained onto mov+jmp");
            assert_eq!(bytes(o, 12), m);
            assert_eq!((call(f4, 7), call(f4, 5)), (42, 1005));
            assert_eq!(undo_detours(&mine), 1);
            assert_eq!(bytes(f4, 12), m);

            // 5. layered on a real hook that calls the original through its trampoline (theirs first, then ours)
            let f5 = p + 0x280;
            game_fn(f5);
            detour(&mut at, f5, &PRO, addr(theirs_tramp), false, &ORIG2, &other).expect("their hook");
            assert_eq!(call(f5, 7), 1008);
            detour(&mut at, f5, &PRO, hook, false, &ORIG, &mine).expect("ours over theirs");
            assert_eq!((call(f5, 7), call(f5, 5)), (42, 1006));
            assert_eq!(undo_detours(&mine), 1);
            assert_eq!(call(f5, 7), 1008);
            assert_eq!(undo_detours(&other), 1);
            assert_eq!(bytes(f5, 6), PRO);
            assert_eq!(call(f5, 7), 1007);

            // 6. another mod hooking on top of ours (ours first), and taking its hook out first
            let f6 = p + 0x2c0;
            game_fn(f6);
            detour(&mut at, f6, &PRO, hook, false, &ORIG, &mine).expect("ours");
            detour(&mut at, f6, &PRO, addr(theirs_tramp), false, &ORIG2, &other).expect("theirs over ours");
            assert_eq!((call(f6, 7), call(f6, 5)), (43, 1006));
            assert_eq!(undo_detours(&other), 1);
            assert_eq!((call(f6, 7), call(f6, 5)), (42, 1005));
            assert_eq!(undo_detours(&mine), 1);
            assert_eq!(bytes(f6, 6), PRO);

            // 7. refused, site untouched: a jump to memory that is not code (directly or through a relay), to nowhere,
            //    to our own hook, and no jump at all
            let data = VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE,
                                    windows_sys::Win32::System::Memory::PAGE_READWRITE) as usize;
            let relay2 = p + 0x300;
            put(relay2, &abs_jmp(data));
            let cases = [abs_jmp(data), jmp_rel32(0, 0, 0) /* placeholder, set below */, abs_jmp(0x10), abs_jmp(hook),
                         vec![0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0xc3]];
            for (i, b) in cases.iter().enumerate() {
                let f = p + 0x340 + i * 0x20;
                let b = if i == 1 { jmp_rel32(f, relay2, 6) } else { b.clone() };
                put(f, &b);
                let e = detour(&mut at, f, &PRO, hook, false, &ORIG, &mine).expect_err("must be refused");
                assert!(e.contains("unexpected bytes"), "{e}");
                assert_eq!(bytes(f, b.len()), b);
            }
            assert!(mine.lock().unwrap().is_empty());
            assert!(other.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn jumps_are_read() {
        unsafe {
            let p = page();
            put(p, &[0xe9, 0x10, 0, 0, 0]); assert_eq!(jump_at(p), Some((p + 0x15, Kind::Rel)));
            put(p, &[0xeb, 0xfe, 0x90, 0x90, 0x90]); assert_eq!(jump_at(p), None);
            put(p, &abs_jmp(0x1234_5678_9abc)); assert_eq!(jump_at(p), Some((0x1234_5678_9abc, Kind::Slot(p + 6))));
            let mut m = vec![0x48, 0xb8]; m.extend_from_slice(&0x7ff1_2345_6789u64.to_le_bytes()); m.extend_from_slice(&[0xff, 0xe0]);
            put(p, &m); assert_eq!(jump_at(p), Some((0x7ff1_2345_6789, Kind::Reg(12))));
            put(p, &PRO); assert_eq!(jump_at(p), None);
            // a far slot: the stub reads it through rax
            assert_eq!(orig_stub(0, 0x7000_0000_0000, Kind::Slot(0x1000)), [0x48, 0xb8, 0, 0x10, 0, 0, 0, 0, 0, 0, 0xff, 0x20]);
            assert_eq!(orig_stub(0, 0x1000, Kind::Slot(0x1010)), [0xff, 0x25, 0x0a, 0, 0, 0]);
        }
    }
}
