//! Research: hardware read/write watchpoints (DR0..DR3) on every game thread, logging the faulting RIP and the image
//! return addresses on the stack. No page protection changes (larp pages the title's memory itself), no game memory
//! writes. Exports: vi_watch_set(*u64 = address; up to 4 calls) and vi_watch_clear.
use crate::{log, probe::readable};
use std::sync::atomic::{AtomicUsize, AtomicU32, Ordering};
use windows_sys::Win32::Foundation::{CloseHandle, EXCEPTION_SINGLE_STEP};
use windows_sys::Win32::System::Diagnostics::Debug::{AddVectoredExceptionHandler, RemoveVectoredExceptionHandler, GetThreadContext, SetThreadContext, CONTEXT, EXCEPTION_POINTERS};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32};
use windows_sys::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId, OpenThread, ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_SET_CONTEXT, THREAD_SUSPEND_RESUME};

const CONTEXT_DEBUG_REGISTERS: u32 = 0x10010;
static ADDRS: [AtomicUsize; 4] = [AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0)];
static HITS: AtomicU32 = AtomicU32::new(0);
static HANDLER: AtomicUsize = AtomicUsize::new(0);
// one entry per distinct (watch slot, rip): logged with its stack the first time, counted after that
const NREAD: usize = 128;
static KEYS: [AtomicUsize; NREAD] = [const { AtomicUsize::new(0) }; NREAD];
static COUNTS: [AtomicU32; NREAD] = [const { AtomicU32::new(0) }; NREAD];

unsafe extern "system" fn handler(ep: *mut EXCEPTION_POINTERS) -> i32 {
    let rec = &*(*ep).ExceptionRecord; let ctx = &mut *(*ep).ContextRecord;
    if rec.ExceptionCode != EXCEPTION_SINGLE_STEP || ctx.Dr6 & 0xf == 0 { return 0; /* EXCEPTION_CONTINUE_SEARCH */ }
    let which = (ctx.Dr6 & 0xf).trailing_zeros();
    ctx.Dr6 = 0;
    let n = HITS.fetch_add(1, Ordering::Relaxed);
    let key = (ctx.Rip as usize & 0x0fff_ffff_ffff_ffff) | ((which as usize) << 60);
    let mut first = false;
    for i in 0..NREAD {
        let k = KEYS[i].load(Ordering::Relaxed);
        if k == key { COUNTS[i].fetch_add(1, Ordering::Relaxed); break; }
        if k == 0 {
            match KEYS[i].compare_exchange(0, key, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => { COUNTS[i].fetch_add(1, Ordering::Relaxed); first = true; break; }
                Err(w) if w == key => { COUNTS[i].fetch_add(1, Ordering::Relaxed); break; }
                Err(_) => continue,
            }
        }
    }
    if first {
        let image = crate::image_base();
        let mut s = format!("watch{which} hit #{n} tid {} rip {} rsp {:#x} rax {:#x} rcx {:#x} rdx {:#x} r8 {:#x} r9 {:#x} rsi {:#x} rdi {:#x}; stack:",
            GetCurrentThreadId(), ann(image, ctx.Rip as usize), ctx.Rsp, ctx.Rax, ctx.Rcx, ctx.Rdx, ctx.R8, ctx.R9, ctx.Rsi, ctx.Rdi);
        let sp = ctx.Rsp as usize;
        let mut found = 0;
        for i in 0..0x100 { let a = sp + 8 * i; if !readable(a, 8) { break; }
            let v = core::ptr::read_unaligned(a as *const usize);
            if v >= image + 0x1000 && v < image + 0x6000000 { s.push_str(&format!(" [+{:#x}]{}", 8 * i, ann(image, v))); found += 1; if found >= 12 { break; } } }
        log(&s);
    }
    -1 // EXCEPTION_CONTINUE_EXECUTION
}
fn ann(image: usize, v: usize) -> String { if v >= image && v < image + 0x10000000 { format!("image+{:#x}", v - image) } else { format!("{v:#x}") } }

/// Apply the current ADDRS to every thread of the process but ours. Returns the thread count touched.
unsafe fn apply() -> u32 {
    let me = GetCurrentThreadId(); let pid = GetCurrentProcessId(); let mut n = 0;
    let mut ctx: Box<CONTEXT> = Box::new(std::mem::zeroed()); // allocated before any SuspendThread
    let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
    let mut te: THREADENTRY32 = std::mem::zeroed(); te.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
    if Thread32First(snap, &mut te) != 0 {
        loop {
            if te.th32OwnerProcessID == pid && te.th32ThreadID != me {
                let h = OpenThread(THREAD_GET_CONTEXT | THREAD_SET_CONTEXT | THREAD_SUSPEND_RESUME, 0, te.th32ThreadID);
                if !h.is_null() {
                    if SuspendThread(h) != u32::MAX {
                        *ctx = std::mem::zeroed(); ctx.ContextFlags = CONTEXT_DEBUG_REGISTERS;
                        if GetThreadContext(h, &mut *ctx) != 0 {
                            let mut dr7: u64 = 0;
                            for (i, a) in ADDRS.iter().enumerate() { let a = a.load(Ordering::Relaxed) as u64;
                                match i { 0 => ctx.Dr0 = a, 1 => ctx.Dr1 = a, 2 => ctx.Dr2 = a, _ => ctx.Dr3 = a }
                                if a != 0 { dr7 |= 1 << (2 * i); dr7 |= 0b1011 << (16 + 4 * i); } } // RW=11 (read/write), LEN=10 (8 bytes)
                            ctx.Dr6 = 0; ctx.Dr7 = dr7;
                            if SetThreadContext(h, &*ctx) != 0 { n += 1; }
                        }
                        ResumeThread(h);
                    }
                    CloseHandle(h);
                }
            }
            if Thread32Next(snap, &mut te) == 0 { break; }
        }
    }
    CloseHandle(snap); n
}

#[no_mangle]
pub unsafe extern "system" fn vi_watch_set(arg: *const u64) -> u32 {
    let a = *arg as usize;
    if HANDLER.load(Ordering::SeqCst) == 0 { let h = AddVectoredExceptionHandler(1, Some(handler)); HANDLER.store(h as usize, Ordering::SeqCst); }
    let slot = match ADDRS.iter().position(|x| x.load(Ordering::Relaxed) == 0) { Some(s) => s, None => { log("watch: all 4 slots used"); return 1; } };
    if slot == 0 { for i in 0..NREAD { KEYS[i].store(0, Ordering::SeqCst); COUNTS[i].store(0, Ordering::SeqCst); } }
    ADDRS[slot].store(a & !7, Ordering::SeqCst); HITS.store(0, Ordering::SeqCst);
    let n = apply(); log(&format!("watch{slot} set on {:#x} (8 bytes, r/w) in {n} threads", a & !7)); 0
}
#[no_mangle]
pub unsafe extern "system" fn vi_watch_clear(_: *const u64) -> u32 {
    if ADDRS.iter().all(|a| a.load(Ordering::SeqCst) == 0) && HANDLER.load(Ordering::SeqCst) == 0 { return 0; }
    vi_watch_dump(std::ptr::null());
    for a in &ADDRS { a.store(0, Ordering::SeqCst); }
    let n = apply();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let h = HANDLER.swap(0, Ordering::SeqCst);
    if h != 0 { RemoveVectoredExceptionHandler(h as *const core::ffi::c_void); }
    log(&format!("watch cleared in {n} threads ({} hits total), handler removed", HITS.load(Ordering::Relaxed))); 0
}
/// Log every distinct reader seen so far with its hit count.
#[no_mangle]
pub unsafe extern "system" fn vi_watch_dump(_: *const u64) -> u32 {
    let image = crate::image_base();
    let mut v: Vec<(u32, usize)> = (0..NREAD).filter_map(|i| { let k = KEYS[i].load(Ordering::Relaxed); if k == 0 { None } else { Some((COUNTS[i].load(Ordering::Relaxed), k)) } }).collect();
    v.sort_by(|a, b| b.0.cmp(&a.0));
    log(&format!("watch dump: {} readers, {} hits", v.len(), HITS.load(Ordering::Relaxed)));
    for (c, k) in v { log(&format!("  watch{} {} x{c}", k >> 60, ann(image, k & 0x0fff_ffff_ffff_ffff))); }
    0
}
/// The text-system addresses step 2 found, for tools/inject.py: our name's key record and its text object.
#[no_mangle]
pub unsafe extern "system" fn vi_text_addrs(_: *const u64) -> u32 {
    log(&format!("text addrs: key entry {:#x}, text object {:#x}", crate::setup::KNOWN_ENTRY, crate::setup::TEXT_OBJ.load(Ordering::Relaxed))); 0
}
