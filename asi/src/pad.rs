//! Controller skip: hold d-pad left (the radio wheel) and press B for Yandex Music's next song, X to go back (Circle and
//! Square on a DualSense). Read straight from the controller, only while the game window is in front: through XInput
//! (as larp reads it), or, for a DualSense, which is not an XInput device and which vodka reads over HID, from its HID
//! reports (hidpad.rs). link.rs acts on a press only while the game plays our station. `controller_skip = false` in
//! vi_radio.toml turns it off. The game sees the buttons too (with the wheel open X and B do nothing there).

use crate::log;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_LEFT, VK_RIGHT};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Threading::WaitForSingleObject;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

// XINPUT_GAMEPAD wButtons (hidpad.rs reports a DualSense in the same layout)
pub(crate) const DPAD_LEFT: u16 = 0x0004;
pub(crate) const B: u16 = 0x2000;
pub(crate) const X: u16 = 0x4000;
/// A press waits this long for link.rs (a busy tick can take a moment); older ones are dropped, never acted on late.
const FRESH: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(10);
/// An empty controller slot is slow to ask (XInput); empty ones are looked at this often.
const SCAN: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Skip { Next, Previous }

static STOP: AtomicBool = AtomicBool::new(false);
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
static PRESSES: Mutex<Vec<(Instant, Skip)>> = Mutex::new(Vec::new());

/// XINPUT_STATE
#[repr(C)]
#[derive(Default)]
struct State { packet: u32, buttons: u16, lt: u8, rt: u8, lx: i16, ly: i16, rx: i16, ry: i16 }
type GetState = unsafe extern "system" fn(u32, *mut State) -> u32;

fn presses() -> std::sync::MutexGuard<'static, Vec<(Instant, Skip)>> { PRESSES.lock().unwrap_or_else(|p| p.into_inner()) }

/// The presses waiting for link.rs, oldest first, with when each was made; each is handed out once.
pub fn take() -> Vec<(Instant, Skip)> {
    presses().drain(..).filter(|(t, _)| fresh(*t)).collect()
}

/// A press made at `t` may still be acted on (link.rs checks again right before it skips).
pub fn fresh(t: Instant) -> bool { t.elapsed() < FRESH }

/// A press is waiting (link.rs then ticks at once).
pub fn pending() -> bool { presses().iter().any(|(t, _)| fresh(*t)) }

pub fn start(controller: bool, keyboard: bool) {
    if !controller && !keyboard { return; }
    let mut t = match THREAD.lock() { Ok(t) => t, Err(_) => return };
    // an unload has begun (vi_link_stop): nothing new starts (checked under the lock stop() takes)
    if t.is_some() || crate::QUIT.load(Ordering::SeqCst) { return; }
    STOP.store(false, Ordering::SeqCst);
    match std::thread::Builder::new().name("vi_radio pad".into()).spawn(move || run(controller, keyboard)) {
        Ok(h) => { *t = Some(h); }
        Err(e) => log(&format!("pad: thread spawn failed: {e}")),
    }
}

/// Stop the thread and wait for it (up to 5 s). true = gone.
pub fn stop() -> bool {
    STOP.store(true, Ordering::SeqCst);
    let h = match THREAD.lock() { Ok(mut t) => t.take(), Err(_) => return false };
    let Some(h) = h else { return true };
    use std::os::windows::io::AsRawHandle;
    if unsafe { WaitForSingleObject(h.as_raw_handle() as _, 5000) } != WAIT_OBJECT_0 {
        log("pad: thread did not stop within 5 s");
        if let Ok(mut t) = THREAD.lock() { *t = Some(h); }
        return false;
    }
    let _ = h.join();
    true
}

/// XInput, loaded here (no import of ours, so no load failure where it is missing); run() frees it when it ends.
fn xinput() -> Option<(HMODULE, GetState)> {
    for name in ["xinput1_4.dll", "xinput9_1_0.dll"] {
        let w: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        unsafe {
            let m = LoadLibraryW(w.as_ptr());
            if m.is_null() { continue; }
            if let Some(f) = GetProcAddress(m, b"XInputGetState\0".as_ptr()) {
                return Some((m, std::mem::transmute::<unsafe extern "system" fn() -> isize, GetState>(f)));
            }
            FreeLibrary(m);
        }
    }
    None
}

/// The foreground window belongs to this process (the game), so a press meant for another window is not taken.
fn game_in_front() -> bool {
    unsafe {
        let w = GetForegroundWindow();
        if w.is_null() { return false; }
        let mut pid = 0u32;
        GetWindowThreadProcessId(w, &mut pid);
        pid == std::process::id()
    }
}

/// The skips a controller's new reading asks for: X / B pressed since the last one (`last`), with d-pad left held.
fn skips(last: u16, now: u16) -> impl Iterator<Item = Skip> {
    let down = now & !last;
    let held = now & DPAD_LEFT != 0;
    [(B, Skip::Next), (X, Skip::Previous)].into_iter().filter(move |&(bit, _)| held && down & bit != 0).map(|(_, s)| s)
}

/// Queues the skips a new reading asks for (only while the game window is in front).
fn note(last: u16, now: u16, front: bool) {
    if !front { return; }
    let new: Vec<Skip> = skips(last, now).collect();
    if new.is_empty() { return; }
    let mut p = presses();
    p.retain(|(t, _)| t.elapsed() < FRESH); // none taken (the link thread gone): no pile-up
    p.extend(new.into_iter().map(|s| (Instant::now(), s)));
}

fn keyboard_state() -> u16 {
    let down = |key| unsafe { GetAsyncKeyState(i32::from(key)) < 0 };
    u16::from(down(VK_CONTROL)) * DPAD_LEFT
        | u16::from(down(VK_RIGHT)) * B
        | u16::from(down(VK_LEFT)) * X
}

fn run(controller: bool, keyboard: bool) {
    let xi = controller.then(xinput).flatten();
    match xi { Some(_) => log("pad: hold d-pad left (radio wheel) and press B = next song, X = previous"),
               None => log("pad: XInput not found (a DualSense is still read over HID)") }
    log("pad: a DualSense: hold d-pad left and press Circle = next song, Square = previous");
    let mut last = [0u16; 4];
    let mut connected = [false; 4];
    // a DualSense is not an XInput device and vodka reads it over HID (hidpad.rs); read here only while no XInput pad
    // is connected, or a pad seen both ways would skip twice for one press
    let mut hid: Option<crate::hidpad::Hid> = None;
    let mut hid_last: Option<u16> = None; // None: the first reading is the baseline
    let mut hid_err = String::new();
    let mut next_scan = Instant::now();
    let mut previous_keys = 0;
    if keyboard { log("pad: Ctrl+Right = next track, Ctrl+Left = previous track"); }
    while !STOP.load(Ordering::SeqCst) {
        let scan = Instant::now() >= next_scan;
        if scan { next_scan = Instant::now() + SCAN; }
        let front = game_in_front();
        if keyboard {
            let keys = keyboard_state();
            note(previous_keys, keys, front);
            previous_keys = keys;
        }
        if !controller {
            std::thread::sleep(POLL);
            continue;
        }
        if let Some((_, get)) = xi {
            for i in 0..4 {
                if !connected[i] && !scan { continue; }
                let mut s = State::default();
                let ok = unsafe { get(i as u32, &mut s) } == 0;
                let now = if ok { s.buttons } else { 0 };
                if ok != connected[i] {
                    log(&format!("pad: controller {} {}", i + 1, if ok { "connected" } else { "gone" }));
                    connected[i] = ok;
                    // the first reading is the baseline: buttons already down then (held through a reconnect, or at
                    // start) are not new presses
                    last[i] = now;
                    continue;
                }
                note(last[i], now, front);
                last[i] = now;
            }
        }
        if connected.iter().any(|&c| c) {
            if hid.take().is_some() { log("pad: an XInput controller is connected; the DualSense is no longer read over HID"); }
        } else {
            if hid.is_none() && scan {
                match crate::hidpad::Hid::open() {
                    Ok(Some(h)) => { hid = Some(h); hid_last = None; hid_err.clear(); }
                    Ok(None) => hid_err.clear(),
                    Err(e) => if e != hid_err { log(&format!("pad: DualSense found but not readable: {e}")); hid_err = e; },
                }
            }
            if let Some(h) = hid.as_mut() {
                match h.poll() {
                    Ok(Some(now)) => {
                        if let Some(prev) = hid_last { note(prev, now, front); }
                        hid_last = Some(now);
                    }
                    Ok(None) => {}
                    Err(()) => { log("pad: the DualSense is gone"); hid = None; }
                }
            }
        }
        std::thread::sleep(POLL);
    }
    drop(hid); // cancels its pending read and closes the device before the DLL can be unloaded
    if let Some((module, _)) = xi { unsafe { FreeLibrary(module); } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x_and_b_skip_only_with_dpad_left_held() {
        let v = |last, now| skips(last, now).collect::<Vec<_>>();
        assert_eq!(v(0, X), vec![]);                                   // X alone: the game's
        assert_eq!(v(DPAD_LEFT, DPAD_LEFT | X), vec![Skip::Previous]);
        assert_eq!(v(DPAD_LEFT, DPAD_LEFT | B), vec![Skip::Next]);
        assert_eq!(v(0, DPAD_LEFT | X), vec![Skip::Previous]);             // both in the same poll
        assert_eq!(v(DPAD_LEFT | X, DPAD_LEFT | X), vec![]);           // held: once, not every poll
        assert_eq!(v(X, DPAD_LEFT | X), vec![]);                       // X first, then the wheel: not a new press
        assert_eq!(v(DPAD_LEFT, DPAD_LEFT | X | B), vec![Skip::Next, Skip::Previous]);
    }
}
