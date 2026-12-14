//! Step 3: a custom wheel icon. The wheel resolves a row's 64-bit icon key through the asset registry to a texture
//! slot index (`g_tex_mip_slots`, 16-byte entries {texture, refs, flags}) and draws that texture's view (+0x28).
//! The open wheel can retain that texture/view, so they stay stable; covers change the view's descriptor pointer
//! (+0x18), never the descriptor records or resources a submitted draw might still use.
//! We create our own texture with the title's creation thunk (larp's `tex_create_thunk(owner, desc, 1, 2, placement,
//! bind, 0, clear, 0, 0)`), placed over a buffer of ours holding 256x256 RGBA8 pixels in row-major layout (bind bit 5
//! -> D3D layout word 1 = linear, which larp uploads without detiling), then swap The Vault's slot (an off-wheel
//! station's icon) to it and give our row The Vault's icon key. Function addresses are larp's table for this build.
use crate::game::*;
use crate::{log, probe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Memory::{VirtualAlloc, MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE};

pub const FN_TLS_INIT: usize = 0x55db994;   // sub_1455DB994(): the calling thread's static TLS block
pub const G_TLS_INDEX: usize = 0x6e08b2c;   // u32: the title's static TLS slot
pub const FN_D3D_DESC: usize = 0xc4b010;    // tex_desc_to_d3d_desc_thunk(out[64], desc, bind, 1): writes 64 bytes, see SPARE
pub const FN_CREATE: usize = 0x5204e60;     // tex_create_thunk(owner, desc, cpu, mapping, placement, bind, gpu, clear, packed, existing) -> texture
pub const G_SLOTS: usize = 0x9c3e108;       // g_tex_mip_slots: pointer to the 16-byte slots
pub const VAULT_ICON_KEY: u64 = 0x718dc4e912037335;
pub const W: usize = 256; pub const H: usize = 256; pub const PIXELS: usize = W * H * 4;

/// Desired content: the base Yandex Music texture or a cover. The slot itself always holds ICON_TEX.
pub static TEX: AtomicUsize = AtomicUsize::new(0);
pub static ICON_TEX: AtomicUsize = AtomicUsize::new(0);
// Original descriptor record of the stable view, restored when a song has no artwork.
static ICON_RECORD: AtomicUsize = AtomicUsize::new(0);
// The descriptor record keep() last left in the stable view (steer_view); 0 = the view is not written to again.
static VIEW_RECORD: AtomicUsize = AtomicUsize::new(0);
// Keep the base pixels alive, but create their texture only once the wheel's donor slot is loaded.
static ICON_BUF: AtomicUsize = AtomicUsize::new(0);
pub static SLOT_ENTRY: AtomicUsize = AtomicUsize::new(0);
pub static OLD_TEX: AtomicUsize = AtomicUsize::new(0);
pub static OLD_ROW_ICON: AtomicUsize = AtomicUsize::new(0);
/// Every texture we made since the game last let go of the slot: never taken for the game's own when keep() swaps
/// (OLD_TEX).
static OURS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// Covers (art.rs): each its own pixel buffer and texture, kept for when the cover comes back (the next song of the
/// album). larp reads a texture's pixels when a view is made over them, at the next frame's submission at the latest;
/// once MAX_COVERS are kept, the one shown longest ago gets the new cover's pixels and a new texture over them (its
/// pixels were read MAX_COVERS covers ago, a minute or more). The buffer written is never the one on the wheel.
struct Cover { hash: u64, buf: usize, tex: usize, used: u64 }
struct Art {
    want: Option<Option<(u64, Vec<u8>)>>, // asked for, not shown yet: Some(None) = the Yandex Music icon
    shown: Option<u64>,                    // the cover on the wheel (None: the Yandex Music icon)
    covers: Vec<Cover>,
    uses: u64,
    at: Option<Instant>,
}
static ART: Mutex<Art> = Mutex::new(Art { want: None, shown: None, covers: Vec::new(), uses: 0, at: None });
const MAX_COVERS: usize = 32; // 8 MB of pixels
/// Covers go up at most this often.
const ART_EVERY: Duration = Duration::from_millis(250);

#[inline] unsafe fn wq(a: usize, v: usize) { core::ptr::write_unaligned(a as *mut usize, v) }

/// Read-only readiness check (start-up from Larp\mods\): the texture slot table exists.
pub unsafe fn ready(image: usize) -> bool { rq(image + G_SLOTS) != 0 }

/// larp's `tls_ready`: the title's TLS block for this thread, made if its byte +8 is still 0.
unsafe fn tls_ready(image: usize) {
    // once per thread: the check below does not always see the block init made, and init must not run on every keep()
    thread_local! { static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
    if DONE.with(|d| d.replace(true)) { return; }
    let array: usize;
    std::arch::asm!("mov {}, gs:[0x58]", out(reg) array, options(nostack, readonly, preserves_flags));
    let block = rq(array + 8 * rd(image + G_TLS_INDEX) as usize);
    if block == 0 || rb(block + 8) == 0 {
        let init: unsafe extern "system" fn() -> usize = std::mem::transmute(image + FN_TLS_INIT);
        let b = init(); log(&format!("icon: tls_init -> {b:#x} (block was {block:#x})"));
    }
}

unsafe fn our_row(r: usize) -> Option<usize> {
    let tab = rq(r + crate::setup::O_TAB); let n = (rd(r + crate::setup::O_TAB_CNT) & 0xffff) as usize;
    (0..n).map(|i| tab + i * 0x18).find(|&e| rd(e) == crate::setup::RC_HASH)
}

/// Slot index for an icon key: the registry's packed value, high 16 bits.
unsafe fn slot_index(image: usize, key: u64) -> Option<usize> {
    let lookup: unsafe extern "system" fn(u64) -> usize = std::mem::transmute(image + probe::FN_LOOKUP);
    let slot = lookup(key); if slot == 0 { return None; }
    let v = rq(slot); Some(v >> 48)
}

/// The Vault icon's slot entry, once the game has given that icon a slot holding a texture. The game streams the icon
/// in when a wheel row with its key is first shown (our row, after install): until then the key's slot index is 0.
unsafe fn vault_entry(image: usize) -> Option<usize> {
    let idx = slot_index(image, VAULT_ICON_KEY)?;
    let slots = rq(image + G_SLOTS);
    if idx == 0 || slots == 0 { return None; }
    let e = slots + 16 * idx;
    if rq(e) == 0 { None } else { Some(e) }
}

/// rage_tex_desc: The Vault icon's class description with the format changed to R8G8B8A8_UNORM (0x1c) and the swizzle
/// byte (+8) zeroed: tex_desc_to_d3d_desc then writes layout word 0x100 (swizzle 0), larp's linear layout (rows aligned
/// to 256 bytes: our 1024-byte rows as they are). A nonzero swizzle gives 0x100|swizzle, tiled.
const DESC: [u8; 16] = [0x00, 0x01, 0x00, 0x01, 0x01, 0x00, 0x01, 0x1c, 0x00, 0x00, 0x01, 0x00, 0x40, 0x00, 0x00, 0x00];
const BIND: u64 = 8; // shader resource, as the mip sites pass it

/// Every buffer handed to title code is this big and zeroed past what it is known to use, so a title function that
/// reads or writes further than that stays inside it. tex_desc_to_d3d_desc writes 64 bytes (its last store is a zero
/// qword at +0x38), not the 56 this DLL gave it up to v0.3.0: the 8 bytes past the end zeroed whatever the compiler
/// put next on the stack. The rustc 1.93 builds put nothing that mattered there; the rustc 1.100 release build put our
/// wheel row there, and read address 0x8 a few lines later (the v0.3.0 crash as the game world loads, issue #1).
const SPARE: usize = 256;

/// The title wrote into the spare part of a buffer (past `used` bytes, all zeros before): logged once per call site.
fn spare_used(what: &str, buf: &[u8], used: usize) {
    if let Some(i) = buf[used..].iter().position(|&b| b != 0) {
        log(&format!("icon: {what} has bytes written past its first {used} (at +{:#x}); kept inside the spare room", used + i));
    }
}

/// A texture of ours over `buf` (PIXELS bytes, filled before: the view's creation is when larp reads them). 0 = failed.
unsafe fn create_over(image: usize, buf: usize) -> usize {
    let mut desc = [0u8; SPARE];
    desc[..DESC.len()].copy_from_slice(&DESC);
    let mut placement = [0u8; SPARE];
    placement[0x10..0x18].copy_from_slice(&(buf as u64).to_le_bytes());
    placement[0x18..0x20].copy_from_slice(&(PIXELS as u64).to_le_bytes());
    let mut clear = [0u8; SPARE];
    let create: unsafe extern "system" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64 = std::mem::transmute(image + FN_CREATE);
    let t = create(VAULT_ICON_KEY, desc.as_mut_ptr() as u64, 1, 2, placement.as_mut_ptr() as u64, BIND, 0,
                   clear.as_mut_ptr() as u64, 0, 0) as usize;
    // once: what the title does with them is the same for every texture
    static CHECKED: std::sync::Once = std::sync::Once::new();
    CHECKED.call_once(|| { spare_used("desc", &desc, DESC.len()); spare_used("placement", &placement, 48); spare_used("clear", &clear, 16); });
    if t != 0 { if let Ok(mut o) = OURS.lock() { o.push(t); } }
    t
}

fn ours(t: usize) -> bool { OURS.lock().map(|o| o.contains(&t)).unwrap_or(false) }

/// The game's draw path (image+0x3a0c3) reads texture+0x28 -> view+0x18 -> descriptor record.
unsafe fn view_record(texture: usize) -> usize {
    if texture == 0 { return 0; }
    let view = rq(texture + 0x28);
    if view == 0 { 0 } else { rq(view + 0x18) }
}

/// One aligned pointer swap. Cached texture/view pointers remain valid; old descriptor records stay untouched.
unsafe fn retarget_view(view: usize, record: usize) -> bool {
    if view == 0 || record == 0 || rq(view + 0x18) == record { return false; }
    wq(view + 0x18, record);
    true
}

/// retarget_view only while the view still holds what keep() left there (`left`; 0 = stopped). Nothing else changes
/// that pointer while the texture lives: in the save-load crash logs it changed only in the tick the game released
/// The Vault's slot. Anything else there, the game is taking the texture down: the view is not written again. Returns
/// what keep() leaves there now (0: stopped).
unsafe fn steer_view(view: usize, left: usize, record: usize) -> usize {
    if left == 0 || view == 0 || rq(view + 0x18) != left { return 0; }
    if retarget_view(view, record) { record } else { left }
}

/// art.rs: show this cover (`hash` of its pixels; 256x256 RGBA8, PIXELS bytes) on the wheel, or the Yandex Music icon again
/// (None). keep() does it.
pub fn show_art(cover: Option<(u64, Vec<u8>)>) {
    if cover.as_ref().is_some_and(|(_, p)| p.len() != PIXELS) { return; }
    if let Ok(mut a) = ART.lock() { a.want = Some(cover); }
}

/// What the wheel shows or is about to: the hash of a cover, or None for the Yandex Music icon. A cover that could not be
/// made is not shown, so art.rs asks for it again at its next read.
pub fn art_target() -> Option<u64> {
    let Ok(a) = ART.lock() else { return None };
    match &a.want { Some(w) => w.as_ref().map(|(h, _)| *h), None => a.shown }
}

/// The cover art.rs asked for, made into a texture keep() then puts in the slot (on keep()'s thread, as the install).
unsafe fn art(image: usize) {
    let icon = ICON_TEX.load(Ordering::SeqCst); if icon == 0 { return; }
    let Ok(mut a) = ART.lock() else { return };
    if a.at.is_some_and(|t| t.elapsed() < ART_EVERY) { return; }
    let Some(want) = a.want.take() else { return };
    a.at = Some(Instant::now());
    let Some((hash, px)) = want else {
        a.shown = None;
        if TEX.swap(icon, Ordering::SeqCst) != icon { log("icon: no cover: the Yandex Music icon again"); }
        return;
    };
    a.uses += 1;
    let now = a.uses;
    // a cover kept from before: its texture as it is
    if let Some(c) = a.covers.iter_mut().find(|c| c.tex != 0 && c.hash == hash) {
        c.used = now;
        let t = c.tex;
        a.shown = Some(hash);
        TEX.store(t, Ordering::SeqCst);
        log(&format!("icon: cover -> texture {t:#x} (kept)"));
        return;
    }
    let shown = TEX.load(Ordering::SeqCst);
    // a buffer without a texture first (a failed creation, or forget_textures)
    let slot = if let Some(i) = a.covers.iter().position(|c| c.tex == 0) {
        i
    } else if a.covers.len() < MAX_COVERS {
        let buf = VirtualAlloc(std::ptr::null(), 0x40000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as usize;
        if buf == 0 { log("icon: no memory for a cover"); return; }
        a.covers.push(Cover { hash: 0, buf, tex: 0, used: 0 });
        a.covers.len() - 1
    } else {
        // the one shown longest ago, never the one on the wheel
        match a.covers.iter().enumerate().filter(|(_, c)| c.tex != shown).min_by_key(|(_, c)| c.used) {
            Some((i, _)) => i,
            None => return,
        }
    };
    let c = &mut a.covers[slot];
    // the slot's old cover goes (a failed creation below leaves the slot empty, never with pixels it does not show)
    c.hash = 0; c.tex = 0;
    std::ptr::copy_nonoverlapping(px.as_ptr(), c.buf as *mut u8, PIXELS);
    let t = create_over(image, c.buf);
    if t == 0 || view_record(t) == 0 { log("icon: cover texture/view not ready; not cached, the wheel keeps what it shows"); return; }
    *c = Cover { hash, buf: c.buf, tex: t, used: now };
    a.shown = Some(hash);
    TEX.store(t, Ordering::SeqCst);
    log(&format!("icon: cover -> texture {t:#x} (buffer {slot})"));
}

/// The game let go of the texture we put in The Vault's slot: it released the slot (loading a save from the pause
/// menu does), gave the icon another slot, or put a texture of its own back. The slot's texture was ours, and it may
/// be freed by now, with the view we point at covers. In the logs of the save-load crash that view changed under us as
/// the slot was released, and the game went down a second or two after the old texture went into the new slot. So
/// nothing made before is used again: our textures are forgotten (their pixel buffers are ours and stay, for the next
/// ones), the cover on the wheel is asked for again from its buffer, and keep() makes a new texture once the icon is
/// loaded again. Textures the game did not free stay made and unused (a few, each over a buffer of ours).
unsafe fn forget_textures() {
    SLOT_ENTRY.store(0, Ordering::SeqCst);
    ICON_TEX.store(0, Ordering::SeqCst);
    TEX.store(0, Ordering::SeqCst);
    ICON_RECORD.store(0, Ordering::SeqCst);
    VIEW_RECORD.store(0, Ordering::SeqCst);
    // the game may hand those addresses out again, to textures of its own
    if let Ok(mut o) = OURS.lock() { o.clear(); }
    let Ok(mut a) = ART.lock() else { return };
    // art.rs reads a song's cover only in its first seconds: the one on the wheel goes up again over the new texture
    if a.want.is_none() {
        let mut again = None;
        if let Some(c) = a.covers.iter().find(|c| c.tex != 0 && Some(c.hash) == a.shown) {
            let mut px = vec![0u8; PIXELS];
            std::ptr::copy_nonoverlapping(c.buf as *const u8, px.as_mut_ptr(), PIXELS);
            again = Some((c.hash, px));
        }
        if again.is_some() { a.want = Some(again); }
    }
    a.shown = None;
    for c in a.covers.iter_mut() { c.hash = 0; c.tex = 0; }
}

/// How the game let go of our texture, if it did: `published` is the slot entry keep() put `icon` in (0: none yet),
/// `entry` The Vault's slot entry now and the texture in it.
fn let_go(published: usize, entry: Option<(usize, usize)>, icon: usize) -> Option<String> {
    if published == 0 { return None; }
    match entry {
        None => Some("The Vault's slot was released".to_string()),
        Some((ne, _)) if ne != published => Some(format!("The Vault's icon moved to slot entry {ne:#x}")),
        Some((ne, cur)) if cur != icon => Some(format!("the game put texture {cur:#x} in slot entry {ne:#x}")),
        Some(_) => None,
    }
}

/// Keep our texture in The Vault's slot (lib.rs calls this a few times a second): swap it in once the game has
/// streamed the icon in; once the game lets go of it (forget_textures), a new one when the icon is loaded again.
pub unsafe fn keep(image: usize) {
    if ICON_BUF.load(Ordering::SeqCst) == 0 { return; }
    tls_ready(image);
    // checked before anything goes through our texture, which may be freed once the game has let go of it
    let entry = vault_entry(image).map(|ne| (ne, rq(ne)));
    let e = SLOT_ENTRY.load(Ordering::SeqCst);
    if let Some(why) = let_go(e, entry, ICON_TEX.load(Ordering::SeqCst)) {
        forget_textures();
        log(&format!("icon: {why}; a new texture goes in once the icon is loaded again"));
        return;
    }
    let Some((ne, cur)) = entry else { return };
    if ICON_TEX.load(Ordering::SeqCst) == 0 {
        // A non-null texture from startup need not be usable when the wheel starts streaming. Create it at the
        // same point we can actually publish it, after the game's original slot has finished loading.
        let buf = ICON_BUF.load(Ordering::SeqCst);
        let t = create_over(image, buf);
        if t == 0 { log("icon: texture creation failed after the wheel loaded; disabling icon"); ICON_BUF.store(0, Ordering::SeqCst); return; }
        let record = view_record(t);
        if record == 0 { log("icon: base texture view not ready; disabling icon"); ICON_BUF.store(0, Ordering::SeqCst); return; }
        ICON_RECORD.store(record, Ordering::SeqCst);
        VIEW_RECORD.store(record, Ordering::SeqCst);
        ICON_TEX.store(t, Ordering::SeqCst);
        TEX.store(t, Ordering::SeqCst);
        // Publish the base by itself first. A cover already queued during startup must not be created and cached
        // in the same tick as the initial texture/slot setup (the first cover could otherwise stay blank forever).
        if let Ok(mut a) = ART.lock() { a.at = Some(Instant::now()); }
        log(&format!("icon: wheel loaded; texture {t:#x} created over pixels {buf:#x}"));
        // the first texture only: one made after a world reload is laid out the same
        static DUMPED: std::sync::Once = std::sync::Once::new();
        DUMPED.call_once(|| probe::dump(image, t, 0x70, "icon: texture"));
    }
    art(image);
    let content = TEX.load(Ordering::SeqCst);
    let t = ICON_TEX.load(Ordering::SeqCst); // stable texture, including while the menu remains open
    let record = if content == t { ICON_RECORD.load(Ordering::SeqCst) } else { view_record(content) };
    let left = VIEW_RECORD.load(Ordering::SeqCst);
    if left != 0 {
        let now = steer_view(rq(t + 0x28), left, record);
        VIEW_RECORD.store(now, Ordering::SeqCst);
        if now == 0 { log("icon: our texture's view changed under us; not writing to it again"); }
        else if now != left { log(&format!("icon: live view -> descriptor {record:#x} (content {content:#x})")); }
    }
    if e == 0 {
        // the game's own texture (vi_icon_remove puts it back); not one of ours
        if !ours(cur) { OLD_TEX.store(cur, Ordering::SeqCst); }
        SLOT_ENTRY.store(ne, Ordering::SeqCst);
        wq(ne, t);
        log(&format!("icon: slot entry {ne:#x}: texture {cur:#x} -> ours {t:#x}"));
    }
}

/// A valid legacy/custom RGBA file wins; missing or broken overrides use the embedded PNG.
fn load_pixels(path: &std::path::Path) -> Result<Vec<u8>, String> {
    match std::fs::read(path) {
        Ok(data) if data.len() == PIXELS => return Ok(data),
        Ok(data) => log(&format!("icon: {} has {} bytes, want {PIXELS}; using built-in icon", path.display(), data.len())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
        Err(e) => log(&format!("icon: {}: {e}; using built-in icon", path.display())),
    }
    crate::art::decode_icon(include_bytes!("../../assets/icon.png"))
        .map_err(|e| format!("built-in icon: {e}"))?
        .ok_or_else(|| "built-in icon: no usable picture".to_string())
}

/// Prepare the pixels and point our row at The Vault's icon key; keep() creates the texture once its slot is loaded.
#[no_mangle]
pub unsafe extern "system" fn vi_icon_install(_: *const u64) -> u32 {
    if !crate::build_ok() { return 1; }
    let image = match crate::find_image() { Some((b, _)) => b, None => return 1 };
    let r = radio_object(image); if r == 0 { return 2; }
    if ICON_BUF.load(Ordering::SeqCst) != 0 { log("icon: already installed or waiting for the wheel"); return 0; }
    let path = crate::our_dir().join("icon_rgba.bin");
    let data = match load_pixels(&path) { Ok(data) => data, Err(e) => { log(&format!("icon: {e}")); return 3; } };
    use sha2::{Digest, Sha256};
    log(&format!("icon: {} pixels SHA-256 {:x}", if path.is_file() { "override/fallback" } else { "built-in" }, Sha256::digest(&data)));
    // the title's thread-local block, as larp makes it before calling title code from its own threads
    tls_ready(image);
    // our row must exist before anything is made, so a failed try leaves nothing behind (lib.rs retries 8)
    let row = match our_row(r) { Some(x) => x, None => { log("icon: our UI row not found"); return 8; } };
    let buf = VirtualAlloc(std::ptr::null(), 0x40000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as usize;
    if buf == 0 { return 4; }
    std::ptr::copy_nonoverlapping(data.as_ptr(), buf as *mut u8, PIXELS);
    // the D3D description the title derives: word 11 is the layout; 0x100 = swizzle 0 = larp's linear rows
    let mut d3d = [0u32; SPARE / 4]; // the title writes 64 bytes (16 words); see SPARE
    let mut desc = [0u8; SPARE];
    desc[..DESC.len()].copy_from_slice(&DESC);
    let to_d3d: unsafe extern "system" fn(u64, u64, u64, u64) -> u64 = std::mem::transmute(image + FN_D3D_DESC);
    to_d3d(d3d.as_mut_ptr() as u64, desc.as_mut_ptr() as u64, BIND, 1);
    log(&format!("icon: d3d desc {:x?}", &d3d[..16]));
    if let Some(i) = d3d[16..].iter().position(|&w| w != 0) {
        log(&format!("icon: d3d desc has words written past its first 16 (word {}); kept inside the spare room", 16 + i));
    }
    spare_used("desc (d3d)", &desc, DESC.len());
    if d3d[11] != 0x100 { log("icon: layout word is not 0x100 (linear); not creating"); return 9; }
    ICON_BUF.store(buf, Ordering::SeqCst);
    // our wheel row: The Vault's icon key (showing the row is what makes the game stream that icon in)
    if rq(row + 8) != VAULT_ICON_KEY as usize { OLD_ROW_ICON.store(rq(row + 8), Ordering::SeqCst); }
    wq(row + 8, VAULT_ICON_KEY as usize); set_changed(r);
    log(&format!("icon: row {row:#x} icon key -> {VAULT_ICON_KEY:#x}"));
    // the slot: now if The Vault's icon is already loaded (a reload mid-game), else as soon as it is
    keep(image);
    if SLOT_ENTRY.load(Ordering::SeqCst) == 0 { log("icon: The Vault's icon not loaded yet; creating and swapping in ours once the wheel shows it"); }
    0
}

/// Undo the swap (the texture itself stays; nothing frees it).
#[no_mangle]
pub unsafe extern "system" fn vi_icon_remove(_: *const u64) -> u32 {
    // never installed (icon decoding failed, or start-up stopped early, e.g. on another game build): touch nothing
    if TEX.load(Ordering::SeqCst) == 0 && SLOT_ENTRY.load(Ordering::SeqCst) == 0 && OLD_ROW_ICON.load(Ordering::SeqCst) == 0 { return 0; }
    let image = match crate::find_image() { Some((b, _)) => b, None => return 1 };
    let r = radio_object(image); if r == 0 { return 2; }
    let display = ICON_TEX.load(Ordering::SeqCst);
    if display != 0 { steer_view(rq(display + 0x28), VIEW_RECORD.load(Ordering::SeqCst), ICON_RECORD.load(Ordering::SeqCst)); }
    let e = SLOT_ENTRY.swap(0, Ordering::SeqCst);
    if e != 0 { wq(e, OLD_TEX.load(Ordering::SeqCst)); }
    if let Some(row) = our_row(r) { let old = OLD_ROW_ICON.load(Ordering::SeqCst); if old != 0 { wq(row + 8, old); set_changed(r); } }
    log("icon: removed (slot + row restored)");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_the_game_let_go_of_is_noticed() {
        let (entry, ours, theirs) = (0x10, 0x50, 0x99);
        assert_eq!(let_go(0, None, 0), None, "nothing published yet");
        assert_eq!(let_go(0, Some((entry, theirs)), ours), None, "the first swap is still to come");
        assert_eq!(let_go(entry, Some((entry, ours)), ours), None, "ours is in place");
        assert!(let_go(entry, None, ours).unwrap().contains("released"));
        assert!(let_go(entry, Some((0x20, ours)), ours).unwrap().contains("moved"));
        assert!(let_go(entry, Some((entry, theirs)), ours).unwrap().contains("put texture 0x99"));
    }

    #[test]
    fn a_view_changed_under_us_is_not_written_again() {
        let (ours, cover, theirs) = (0x111usize, 0x222usize, 0x333usize);
        let mut view = [0usize, 0, 0, ours];
        let v = view.as_mut_ptr() as usize;
        unsafe {
            assert_eq!(steer_view(v, ours, cover), cover, "what we left there: the cover goes up");
            assert_eq!(view[3], cover);
            assert_eq!(steer_view(v, cover, cover), cover, "nothing to change");
            assert_eq!(steer_view(v, cover, 0), cover, "no record: unchanged");
            view[3] = theirs;
            assert_eq!(steer_view(v, cover, ours), 0, "changed under us: stop");
            assert_eq!(view[3], theirs, "and leave it as it is");
            assert_eq!(steer_view(v, 0, ours), 0, "stopped stays stopped");
            assert_eq!(view[3], theirs);
            assert_eq!(steer_view(0, ours, cover), 0, "no view");
        }
    }

    #[test]
    fn forgetting_drops_every_texture_and_shows_the_cover_again() {
        let shown: Vec<u8> = (0..PIXELS).map(|i| i as u8).collect();
        let older = vec![7u8; PIXELS];
        ICON_TEX.store(0x50, Ordering::SeqCst);
        TEX.store(0x60, Ordering::SeqCst);
        ICON_RECORD.store(0x70, Ordering::SeqCst);
        VIEW_RECORD.store(0x90, Ordering::SeqCst);
        SLOT_ENTRY.store(0x10, Ordering::SeqCst);
        OURS.lock().unwrap().extend([0x50, 0x60, 0x80]);
        {
            let mut a = ART.lock().unwrap();
            a.want = None;
            a.shown = Some(2);
            a.covers = vec![Cover { hash: 1, buf: older.as_ptr() as usize, tex: 0x80, used: 1 },
                            Cover { hash: 2, buf: shown.as_ptr() as usize, tex: 0x60, used: 2 }];
        }
        unsafe { forget_textures(); }
        assert_eq!([&ICON_TEX, &TEX, &ICON_RECORD, &VIEW_RECORD, &SLOT_ENTRY].map(|s| s.load(Ordering::SeqCst)), [0; 5]);
        assert!(!ours(0x50) && !ours(0x60) && !ours(0x80), "the game may reuse those addresses");
        let mut a = ART.lock().unwrap();
        assert_eq!(a.shown, None);
        assert!(a.covers.iter().all(|c| c.tex == 0 && c.hash == 0), "no cover texture is used again");
        assert_eq!(a.covers.len(), 2, "their buffers stay for the next covers");
        assert!(a.want == Some(Some((2, shown.clone()))), "the cover on the wheel goes up again");
        // as a fresh DLL has them (the buffers above are this test's)
        a.want = None;
        a.covers.clear();
    }

    #[test]
    fn cached_view_changes_content_without_replacing_its_identity() {
        // A draw already submitted with the old descriptor must still have its old content.
        let old_record = [11usize; 4];
        let new_record = [22usize; 4];
        let old = old_record.as_ptr() as usize;
        let new = new_record.as_ptr() as usize;
        let mut view = [0usize, 123, 456, old];
        let cached_view = view.as_mut_ptr() as usize;
        let queued_draw_record = view[3];
        unsafe {
            assert!(retarget_view(cached_view, new));
            assert_eq!(view, [0, 123, 456, new]);
            assert_eq!(*(queued_draw_record as *const usize), 11);
            assert_eq!(*(view[3] as *const usize), 22);
            assert!(!retarget_view(cached_view, new));
            assert!(!retarget_view(cached_view, 0));
            assert!(retarget_view(cached_view, old)); // no cover -> original Yandex Music descriptor
            assert_eq!(view[3], old);
        }
        assert_eq!(old_record, [11; 4]);
        assert_eq!(new_record, [22; 4]);
    }

    #[test]
    fn embedded_icon_and_optional_overrides() {
        let dir = std::env::temp_dir().join(format!("vi-radio-icon-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir(&dir).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
        let _cleanup = Cleanup(dir.clone());
        let path = dir.join("icon_rgba.bin");
        let built_in = load_pixels(&path).expect("missing override uses embedded PNG on a fresh thread");
        assert_eq!(built_in.len(), PIXELS);
        // SHA-256 of the custom station icon's decoded RGBA pixels.
        use sha2::{Digest, Sha256};
        assert_eq!(format!("{:x}", Sha256::digest(&built_in)),
            "9cfb6b4884a9d1901fed0b7702d421256c1245a87812bc979a6fd942cfe32029",
            "embedded decoder must preserve the station icon byte for byte");
        assert!(built_in.iter().skip(3).step_by(4).any(|&a| a < 255), "icon transparency is preserved");
        let custom = vec![37; PIXELS];
        std::fs::write(&path, &custom).unwrap();
        assert_eq!(load_pixels(&path).unwrap(), custom, "valid custom icon wins unchanged");
        std::fs::write(&path, [1, 2, 3]).unwrap();
        assert_eq!(load_pixels(&path).unwrap(), built_in, "invalid size falls back");
        assert_eq!(load_pixels(&dir).unwrap(), built_in, "unreadable override falls back");
    }
}
