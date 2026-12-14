//! Local files measured before they play (loud.rs). Spotify keeps an index of the local files it shows:
//! local-files.bnk in its per-account folder, next to its prefs. Per file it holds the title, artist and album Spotify
//! shows (what the media session reports, so the same song key) and the file's path. A thread of ours, at background
//! priority, reads it, decodes each file not measured yet with Windows' own decoders (Media Foundation: mp3, AAC/m4a,
//! FLAC, WAV) and measures it at its own rate (a mono file as both channels, as Spotify plays it). A song that starts
//! before its file is measured is measured next. A file it can't read is left to the measurement while it plays.
//!
//! The index (seen 2026-12-10): "SPCO", "LocalFilesStorage", then per file `09 <len> title`, `09 <len> artist`,
//! `09 <len> album` (UTF-8, LEB128 lengths), a field starting with 0x10, a few numbers, `2c 01 <len> path`, the file's
//! size and time. Read by pattern rather than position: each path, and the three strings ending at a 0x10 just before
//! it; a record that doesn't fit is skipped (that song is measured while it plays).
use crate::log;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::HSTRING;
use windows::Win32::Media::MediaFoundation::*;

/// The scan waits this long after the link starts (the world just loaded), unless a song asks for its file first.
const START_AFTER: Duration = Duration::from_secs(10);
/// A song missing from the index (a file added since): the index is read again, at most this often.
const REREAD_EVERY: Duration = Duration::from_secs(10);
const INDEX_MAX: u64 = 64 << 20;
/// A song still not in the index after this many reads is left to the measurement while it plays.
const MISSING_TRIES: u32 = 3;

static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
/// Songs playing now that have no file measurement yet (link thread -> scan).
static WANT: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Measured: key, LUFS, seconds (scan -> link thread, loud.rs file_measured).
static DONE: Mutex<Vec<(String, f64, f64)>> = Mutex::new(Vec::new());

fn lock<T>(m: &'static Mutex<T>) -> MutexGuard<'static, T> { m.lock().unwrap_or_else(|p| p.into_inner()) }
fn quit() -> bool { crate::QUIT.load(Ordering::SeqCst) }

/// Link thread, once: scan the local files not in `known` (measured from their files before).
pub fn start(known: HashSet<String>) {
    let mut t = lock(&THREAD);
    if quit() || t.is_some() { return; }
    match std::thread::Builder::new().name("vi_radio files".into()).spawn(move || run(known)) {
        Ok(h) => *t = Some(h),
        Err(e) => log(&format!("files: thread spawn failed: {e}")),
    }
}

/// This song is playing and has no file measurement: measure its file next.
pub fn want(key: &str) {
    let mut w = lock(&WANT);
    if !w.iter().any(|k| k == key) { w.push(key.to_string()); }
}

/// Files measured since the last call.
pub fn take_done() -> Vec<(String, f64, f64)> { std::mem::take(&mut *lock(&DONE)) }

/// Unload (vi_link_stop, after QUIT is set): wait for the thread. False = still running (do not unload).
pub fn stop() -> bool {
    let Some(h) = lock(&THREAD).take() else { return true };
    let t0 = Instant::now();
    while !h.is_finished() {
        if t0.elapsed() > Duration::from_secs(10) {
            log("files: thread did not stop within 10 s");
            *lock(&THREAD) = Some(h);
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = h.join();
    true
}

// ---- Spotify's index ----

fn varint(b: &[u8], mut i: usize) -> Option<(usize, usize)> {
    let (mut v, mut s) = (0usize, 0u32);
    loop {
        let x = *b.get(i)?;
        i += 1;
        v |= ((x & 0x7f) as usize) << s;
        if x < 0x80 { return Some((v, i)); }
        s += 7;
        if s > 28 { return None; }
    }
}

/// `09 <len> <UTF-8>` at `i`: the string and the index after it.
fn string_at(b: &[u8], i: usize) -> Option<(&str, usize)> {
    if b.get(i) != Some(&0x09) { return None; }
    let (n, j) = varint(b, i + 1)?;
    if n > 4096 { return None; }
    Some((std::str::from_utf8(b.get(j..j + n)?).ok()?, j + n))
}

/// Title, artist and album starting at `s`, followed by 0x10: the strings and the 0x10's index.
fn record_at(b: &[u8], s: usize) -> Option<([&str; 3], usize)> {
    let (t, i) = string_at(b, s)?;
    let (a, i) = string_at(b, i)?;
    let (al, i) = string_at(b, i)?;
    (b.get(i) == Some(&0x10)).then_some(([t, a, al], i))
}

fn is_path(p: &str) -> bool {
    let c = p.as_bytes();
    (c.len() > 3 && c[0].is_ascii_alphabetic() && &c[1..3] == b":\\") || p.starts_with("\\\\")
}

/// The index's files: (song key, path). The first file of a key wins.
fn parse_index(b: &[u8]) -> Vec<(String, String)> {
    let (mut out, mut seen) = (Vec::new(), HashSet::new());
    let (mut i, mut prev) = (0usize, 0usize);
    while i + 3 < b.len() {
        if quit() { break; }
        if b[i] == 0x2c && b[i + 1] == 0x01 {
            if let Some((n, j)) = varint(b, i + 2) {
                if let Some(p) = b.get(j..j + n.min(4096)).filter(|_| n <= 4096).and_then(|p| std::str::from_utf8(p).ok()) {
                    if is_path(p) {
                        let mut best = None;
                        for s in prev.max(i.saturating_sub(4096))..i {
                            if let Some((r, end)) = record_at(b, s) {
                                if end <= i && i - end <= 64 { best = Some(r); }
                            }
                        }
                        if let Some([t, a, al]) = best {
                            let key = crate::loud::key(t, a, al);
                            if seen.insert(key.clone()) { out.push((key, p.to_string())); }
                        }
                        prev = j + n;
                        i = j + n;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    out
}

struct Index { files: HashMap<String, String>, order: Vec<String>, read_at: Instant }

impl Index {
    fn read() -> Index {
        let mut ix = Index { files: HashMap::new(), order: Vec::new(), read_at: Instant::now() };
        let Some(p) = crate::loud::spotify_user_dir().map(|d| d.join("local-files.bnk")) else { return ix };
        if p.metadata().map(|m| m.len() > INDEX_MAX).unwrap_or(true) { return ix; }
        let Ok(f) = std::fs::File::open(&p) else { return ix };
        let mut b = Vec::new();
        if f.take(INDEX_MAX + 1).read_to_end(&mut b).is_err() || b.len() as u64 > INDEX_MAX { return ix; }
        for (k, path) in parse_index(&b) { ix.order.push(k.clone()); ix.files.insert(k, path); }
        ix
    }
}

// ---- the scan ----

const STOPPED: &str = "stopped";

fn run(mut known: HashSet<String>) {
    // CPU and disk below the game's
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
        SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
    let t0 = Instant::now();
    while t0.elapsed() < START_AFTER && lock(&WANT).is_empty() {
        if quit() { return; }
        std::thread::sleep(Duration::from_millis(200));
    }
    unsafe {
        if let Err(e) = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED).ok() {
            log(&format!("files: COM unavailable: {e}"));
            return;
        }
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
            log(&format!("files: Media Foundation unavailable ({e}): local files are measured while they play"));
            windows::Win32::System::Com::CoUninitialize();
            return;
        }
    }
    scan(&mut known);
    unsafe {
        let _ = MFShutdown();
        windows::Win32::System::Com::CoUninitialize();
    }
}

fn scan(known: &mut HashSet<String>) {
    if quit() { return; }
    let mut ix = Index::read();
    let mut todo: VecDeque<String> = ix.order.iter().filter(|k| !known.contains(*k)).cloned().collect();
    log(&format!("files: Spotify's local file index: {} songs, {} to measure", ix.order.len(), todo.len()));
    let (mut failed, mut asked) = (HashSet::new(), HashSet::new());
    // requested songs not in the index: (index reads they were missing from, the last read counted)
    let (mut reads, mut missing) = (0u32, HashMap::<String, (u32, u32)>::new());
    let (mut ok, mut bad, mut since) = (0u32, 0u32, Instant::now());
    let mut summary_due = !todo.is_empty();
    while !quit() {
        let requests = std::mem::take(&mut *lock(&WANT)); // release the lock before any disk access
        for w in requests {
            if known.contains(&w) || failed.contains(&w) { continue; }
            if !ix.files.contains_key(&w) && ix.read_at.elapsed() >= REREAD_EVERY {
                ix = Index::read(); // a file added since
                reads += 1;
                for k in &ix.order { if !known.contains(k) && !failed.contains(k) && !todo.contains(k) { todo.push_back(k.clone()); } }
            }
            if ix.files.contains_key(&w) {
                todo.retain(|k| k != &w);
                todo.push_front(w.clone());
                asked.insert(w);
            } else {
                // each index read counts once for every song it lacks
                let m = missing.entry(w.clone()).or_insert((0, u32::MAX));
                if m.1 != reads { m.0 += 1; m.1 = reads; }
                if m.0 >= MISSING_TRIES { failed.insert(w); } // not in Spotify's index: measured while it plays
                else { want(&w); } // pending until the next permitted index read
            }
        }
        let Some(key) = todo.pop_front() else {
            if summary_due {
                summary_due = false;
                log(&format!("files: {ok} local files measured in {:.0} s{}", since.elapsed().as_secs_f64(),
                    if bad > 0 { format!(", {bad} could not be read (measured while they play instead)") } else { String::new() }));
            }
            std::thread::sleep(Duration::from_millis(250));
            continue;
        };
        if known.contains(&key) { continue; }
        let Some(path) = ix.files.get(&key).cloned() else { continue };
        if !summary_due { summary_due = true; since = Instant::now(); ok = 0; bad = 0; }
        let t = Instant::now();
        match unsafe { measure_file(&path) } {
            Ok((lufs, secs)) => {
                ok += 1;
                if asked.contains(&key) {
                    log(&format!("files: {} (playing now) measured from its file: {lufs:.1} LUFS ({} ms)",
                        key.split('\t').next().unwrap_or(""), t.elapsed().as_millis()));
                }
                known.insert(key.clone());
                lock(&DONE).push((key, lufs, secs));
            }
            Err(e) if e == STOPPED => break,
            Err(e) => {
                bad += 1;
                if bad <= 3 { log(&format!("files: cannot measure {path}: {e}")); }
                failed.insert(key);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Decodes the file to float PCM and measures it: integrated loudness (LUFS) and seconds above the gate.
unsafe fn measure_file(path: &str) -> Result<(f64, f64), String> {
    let e = |what: &'static str| move |x: windows::core::Error| format!("{what}: {x}");
    let audio = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
    let r = MFCreateSourceReaderFromURL(&HSTRING::from(path), None).map_err(e("open"))?;
    r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false).map_err(e("select"))?;
    r.SetStreamSelection(audio, true).map_err(e("select"))?;
    let want = MFCreateMediaType().map_err(e("type"))?;
    want.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(e("type"))?;
    want.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float).map_err(e("type"))?;
    r.SetCurrentMediaType(audio, None, &want).map_err(e("decoder"))?;
    let cur = r.GetCurrentMediaType(audio).map_err(e("type"))?;
    let rate = cur.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).map_err(e("rate"))?;
    let ch = cur.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).map_err(e("channels"))?;
    if !(8000..=384_000).contains(&rate) || !(1..=2).contains(&ch) { return Err(format!("{ch} channels at {rate} Hz")); }
    let mut m = crate::loud::Meter::for_rate(rate);
    let mut stereo: Vec<f32> = Vec::new();
    loop {
        if quit() { return Err(STOPPED.into()); }
        let (mut flags, mut sample) = (0u32, None::<IMFSample>);
        r.ReadSample(audio, 0, None, Some(&mut flags), None, Some(&mut sample)).map_err(e("decode"))?;
        let bad = MF_SOURCE_READERF_ERROR.0 as u32 | MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32;
        if flags & bad != 0 { return Err(format!("decode: flags {flags:#x}")); }
        if let Some(s) = sample {
            let buf = s.ConvertToContiguousBuffer().map_err(e("buffer"))?;
            let (mut p, mut len, mut max) = (std::ptr::null_mut::<u8>(), 0u32, 0u32);
            buf.Lock(&mut p, Some(&mut max), Some(&mut len)).map_err(e("buffer"))?;
            let result = (|| {
                if len > max || len as usize % (4 * ch as usize) != 0 ||
                    (len > 0 && (p.is_null() || p as usize % std::mem::align_of::<f32>() != 0)) {
                    return Err("invalid PCM buffer".to_string());
                }
                if len == 0 { return Ok(()); }
                let d = std::slice::from_raw_parts(p as *const f32, len as usize / 4);
                for d in d.chunks(8192) {
                    if quit() { return Err(STOPPED.into()); }
                    if d.iter().any(|x| !x.is_finite()) { return Err("non-finite PCM".to_string()); }
                    if ch == 2 { m.push(d, 1.0); } else {
                        stereo.clear();
                        stereo.extend(d.iter().flat_map(|&x| [x, x]));
                        m.push(&stereo, 1.0);
                    }
                }
                Ok(())
            })();
            let unlocked = buf.Unlock().map_err(e("unlock"));
            result?;
            unlocked?;
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 { break; }
    }
    m.integrated().ok_or_else(|| "no sound in it".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(out: &mut Vec<u8>, v: &str) {
        out.push(0x09);
        let mut n = v.len();
        loop { let x = (n & 0x7f) as u8; n >>= 7; if n == 0 { out.push(x); break; } out.push(x | 0x80); }
        out.extend_from_slice(v.as_bytes());
    }
    fn rec(out: &mut Vec<u8>, t: &str, a: &str, al: &str, path: &str) {
        s(out, t); s(out, a); s(out, al);
        out.extend_from_slice(&[0x10, 0x5d, 0xb0, 0x01, 0x00, 0x08, 0x00, 0x08, 0xea, 0x0f, 0x08, 0xae, 0xea, 0xfe, 0xd2, 0x06, 0x2c, 0x01]);
        out.push(path.len() as u8);
        out.extend_from_slice(path.as_bytes());
        out.extend_from_slice(&[0x08, 0x00, 0x08, 0x00, 0x08, 0xc9, 0x09, 0xfa, 0x02, 0x08, 0x01, 0x08, 0xb1, 0xd8, 0xd7, 0xd0, 0x06, 0x78, 0x78, 0x04]);
    }

    #[test]
    fn index() {
        // the layout seen in Spotify's local-files.bnk (2026-12-10), incl. a 0x09 inside a number and a long title
        let mut b = b"SPCO\x13\x00\x00\x00\x00\x11LocalFilesStorage<\x1c\x604\x94\x00".to_vec();
        rec(&mut b, "TRIP OUT (ft. Sheck Wes & Yeat)", "Sheck Wes, Yeat", "JACKBOYS 2 (DIGITAL DELUXE)", "D:\\Local Files\\a.mp3");
        let long = "x".repeat(200);
        rec(&mut b, &long, "2hollis", "", "D:\\Local Files\\2hollis\\b.mp3");
        rec(&mut b, "need that", "2hollis", "need that", "\\\\nas\\music\\c.flac");
        rec(&mut b, "dup", "A", "B", "D:\\one.mp3");
        rec(&mut b, "dup", "A", "B", "D:\\two.mp3");
        let got = parse_index(&b);
        assert_eq!(got, vec![
            (crate::loud::key("TRIP OUT (ft. Sheck Wes & Yeat)", "Sheck Wes, Yeat", "JACKBOYS 2 (DIGITAL DELUXE)"), "D:\\Local Files\\a.mp3".to_string()),
            (crate::loud::key(&long, "2hollis", ""), "D:\\Local Files\\2hollis\\b.mp3".to_string()),
            (crate::loud::key("need that", "2hollis", "need that"), "\\\\nas\\music\\c.flac".to_string()),
            (crate::loud::key("dup", "A", "B"), "D:\\one.mp3".to_string()),
        ]);
        // truncated or foreign data: nothing, no panic
        assert!(parse_index(&b[..40]).is_empty());
        assert!(parse_index(b"\x2c\x01\xff\xff\xff\xff\xff").is_empty());
        assert!(parse_index(&[]).is_empty());
    }
}

#[cfg(test)]
mod live {
    /// cargo test --lib files::live -- --ignored --nocapture (Spotify installed, with local files)
    #[test]
    #[ignore]
    fn measure_local_files() {
        let ix = super::Index::read();
        println!("{} songs in the index", ix.order.len());
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            super::MFStartup(super::MF_VERSION, super::MFSTARTUP_LITE).unwrap();
        }
        for k in ix.order.iter().take(5) {
            let t = std::time::Instant::now();
            let r = unsafe { super::measure_file(&ix.files[k]) };
            println!("{:?} in {} ms: {}", r, t.elapsed().as_millis(), k.replace('\t', " / "));
        }
    }
}
