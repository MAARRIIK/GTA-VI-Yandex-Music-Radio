//! Local files as loud as streamed songs. Spotify plays streamed songs at -14 LUFS (loudness normalization, "Normal",
//! its default) but plays local files as they are: modern masters run 5-8 dB louder, and so did they in the game.
//!
//! A local file is turned down to the target, never up (inject.rs build() ramps the gain, RAMP_DB_PER_S), by its
//! loudness (ITU-R BS.1770-4 integrated loudness: K-weighting, 400 ms blocks every 100 ms, gated at -70 LUFS and
//! -10 LU). That is measured from the file itself before it plays (files.rs: Spotify's index of its local files, decoded
//! on a background thread), kept per song in vi_radio_loudness.txt next to the DLL. A song that has no file measurement
//! (its file can't be read, or it is still being measured) is measured while it plays, from the capture: the gain starts
//! at what the local files measured so far need (their median) and follows the measurement; kept too (as "live"), so
//! the next time it starts at its own. Streamed songs are measured too, for the log, and never changed.
//!
//! Which songs are local files is link.rs's call (Spotify's media session and its now-playing bar). Settings
//! (vi_radio.toml): `normalize_local_files = false` leaves them alone; `local_files_lufs` is the target (-14; Spotify's
//! "Loud" is -11, "Quiet" -19). With Spotify's own normalization off (audio.normalize_v2=false in its prefs) nothing is
//! normalized, so local files are left alone too.
use crate::log;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, TryLockError};

const HOP: usize = 4800;              // 100 ms at 48 kHz: a new 400 ms block every hop
const GATE: f64 = -70.0;              // absolute gate (LUFS); the histogram starts there
const BINS: usize = 800;              // block loudness in 0.1 LU bins, -70 .. +10 LUFS
const EARLY_S: f64 = 5.0;             // a first play measured less than this only goes down from its start gain
const KEEP_S: f64 = 30.0;             // a local file measured at least this long is kept
const LOG_S: f64 = 20.0;              // songs measured at least this long are logged
const MAX_CUT: f64 = -24.0;           // dB
const KEEP_MAX: usize = 50_000;
/// How fast our audio's gain follows target_db() (inject.rs).
pub const RAMP_DB_PER_S: f32 = 8.0;

/// The gain (dB, f32 bits) our audio is ramped to: 0 = as captured, below 0 = a local file turned down.
static TARGET_DB: AtomicU32 = AtomicU32::new(0);

pub fn target_db() -> f32 { f32::from_bits(TARGET_DB.load(Ordering::Relaxed)) }

// ---- the meter ----

#[derive(Clone, Copy)]
struct Biquad { b: [f64; 3], a: [f64; 2], z: [f64; 2] }

impl Biquad {
    const fn new(b: [f64; 3], a: [f64; 2]) -> Self { Self { b, a, z: [0.0; 2] } }
    #[inline]
    fn run(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[0] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}

// BS.1770-4 K-weighting at 48 kHz: the high shelf (stage 1) and the RLB high-pass (stage 2)
const SHELF: Biquad = Biquad::new([1.53512485958697, -2.69169618940638, 1.19839281085285], [-1.69065929318241, 0.73248077421585]);
const RLB: Biquad = Biquad::new([1.0, -2.0, 1.0], [-1.99004745483398, 0.99007225036621]);

/// BS.1770-4 K-weighting at any rate (the analog prototypes, as libebur128 derives them; at 48 kHz = SHELF, RLB).
fn k_weighting(rate: f64) -> (Biquad, Biquad) {
    use std::f64::consts::PI;
    let (f0, g, q) = (1681.974450955533, 3.999843853973347, 0.7071752369554196);
    let k = (PI * f0 / rate).tan();
    let vh = 10f64.powf(g / 20.0);
    let vb = vh.powf(0.4996667741545416);
    let a0 = 1.0 + k / q + k * k;
    let shelf = Biquad::new([(vh + vb * k / q + k * k) / a0, 2.0 * (k * k - vh) / a0, (vh - vb * k / q + k * k) / a0],
                            [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0]);
    let (f0, q) = (38.13547087602444, 0.5003270373238773);
    let k = (PI * f0 / rate).tan();
    let a0 = 1.0 + k / q + k * k;
    let rlb = Biquad::new([1.0, -2.0, 1.0], [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0]);
    (shelf, rlb)
}

pub(crate) struct Meter {
    k: [[Biquad; 2]; 2], // per channel: shelf, high-pass
    hop: usize,          // frames in 100 ms
    acc: f64,            // weighted squares of this hop, both channels
    n: usize,            // frames in this hop
    hops: [f64; 4],      // the last four hops: one block
    nh: u64,             // hops done
    hist: [u32; BINS],   // blocks above the absolute gate, by loudness
    blocks: u32,
}

impl Meter {
    const fn new() -> Self {
        Self { k: [[SHELF, RLB], [SHELF, RLB]], hop: HOP, acc: 0.0, n: 0, hops: [0.0; 4], nh: 0, hist: [0; BINS], blocks: 0 }
    }

    /// For audio at `rate` Hz (a file's own rate).
    pub(crate) fn for_rate(rate: u32) -> Self {
        let (shelf, rlb) = k_weighting(rate as f64);
        Self { k: [[shelf, rlb], [shelf, rlb]], hop: ((rate as usize + 5) / 10).max(1), ..Self::new() }
    }

    /// Interleaved stereo, each sample times `gain`.
    pub(crate) fn push(&mut self, d: &[f32], gain: f32) {
        for fr in d.chunks_exact(2) {
            let [[sl, hl], [sr, hr]] = &mut self.k;
            let l = hl.run(sl.run((fr[0] * gain) as f64));
            let r = hr.run(sr.run((fr[1] * gain) as f64));
            self.acc += l * l + r * r;
            self.n += 1;
            if self.n == self.hop { self.hop(); }
        }
    }

    fn hop(&mut self) {
        self.hops[(self.nh % 4) as usize] = self.acc;
        self.nh += 1;
        self.acc = 0.0;
        self.n = 0;
        // silence: the filters' state decays toward denormals (slow arithmetic, a limit cycle could keep it there); a
        // state this small is inaudible and unmeasurable, so it is set to zero
        for f in self.k.iter_mut().flatten() {
            if f.z[0].abs() < 1e-30 && f.z[1].abs() < 1e-30 { f.z = [0.0; 2]; }
        }
        if self.nh < 4 { return; }
        let z = self.hops.iter().sum::<f64>() / (4 * self.hop) as f64; // sum over the channels of their mean squares
        if !(z > 0.0) { return; }
        let lk = -0.691 + 10.0 * z.log10();
        if lk <= GATE { return; }
        self.hist[(((lk - GATE) * 10.0) as usize).min(BINS - 1)] += 1;
        self.blocks += 1;
    }

    /// Gated integrated loudness (LUFS) of what was measured, and the seconds of it above the absolute gate.
    pub(crate) fn integrated(&self) -> Option<(f64, f64)> {
        if self.blocks == 0 { return None; }
        let lk = |i: usize| GATE + (i as f64 + 0.5) / 10.0;
        let energy = |i: usize| 10f64.powf((lk(i) + 0.691) / 10.0);
        let mean = |above: f64| {
            let (mut s, mut n) = (0.0, 0u64);
            for (i, &c) in self.hist.iter().enumerate() {
                if c > 0 && lk(i) > above { s += c as f64 * energy(i); n += c as u64; }
            }
            if n == 0 { None } else { Some(-0.691 + 10.0 * (s / n as f64).log10()) }
        };
        let relative = mean(GATE)? - 10.0;
        Some((mean(relative)?, self.blocks as f64 * 0.1))
    }
}

// ---- shared with the capture thread ----

struct State {
    meter: Meter,
    local: Option<bool>, // the song measured is a local file (None: not known yet)
    start_db: f32,       // a local file's gain before its measurement says otherwise
    kept: bool,          // start_db is this song's own kept measurement
    on: bool,
    target: f64,         // LUFS
}

static STATE: Mutex<State> =
    Mutex::new(State { meter: Meter::new(), local: None, start_db: 0.0, kept: false, on: false, target: -14.0 });

fn state() -> MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|p| p.into_inner()) }

/// Capture thread (inject.rs push): one packet of what our station plays, interleaved stereo, times `gain`.
pub fn measure(d: Option<&[f32]>, frames: usize, gain: f32) {
    let mut st = match STATE.try_lock() {
        Ok(g) => g,
        Err(TryLockError::Poisoned(p)) => p.into_inner(),
        Err(TryLockError::WouldBlock) => return, // the link thread has it for a moment: skip this packet
    };
    let before = st.meter.nh;
    if let Some(d) = d {
        st.meter.push(d, gain);
    } else {
        static SILENCE: [f32; HOP * 2] = [0.0; HOP * 2];
        let mut left = frames;
        while left > 0 {
            let n = left.min(HOP);
            st.meter.push(&SILENCE[..n * 2], 1.0);
            left -= n;
        }
    }
    if st.meter.nh != before && st.local == Some(true) && !st.kept { retarget(&st); }
}

fn retarget(st: &State) {
    let db = match st.local {
        None => return, // keep the gain until the song's kind is known (within a second or so)
        Some(false) => 0.0,
        Some(true) if !st.on => 0.0,
        Some(true) if st.kept => st.start_db as f64,
        Some(true) => match st.meter.integrated() {
            None => st.start_db as f64,
            Some((lufs, secs)) => {
                let m = (st.target - lufs).min(0.0);
                if secs < EARLY_S { m.min(st.start_db as f64) } else { m }
            }
        },
    };
    TARGET_DB.store((db.clamp(MAX_CUT, 0.0) as f32).to_bits(), Ordering::Relaxed);
}

// ---- the link thread's side ----

/// A song's key for the kept measurements: title, artist and album as the media session has them.
pub fn key(title: &str, artist: &str, album: &str) -> String {
    let clean = |s: &str| s.replace(['\t', '\r', '\n'], " ");
    format!("{}\t{}\t{}", clean(title), clean(artist), clean(album))
}

/// A local file's kept loudness: from its file (files.rs, the whole song) or measured while it played.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Kept { lufs: f64, secs: f64, file: bool }

pub struct Loud {
    kept: HashMap<String, Kept>,
    path: PathBuf,
    on: bool,
    target: f64,
    cur: String,
    title: String,
    known: Option<bool>,
}

impl Loud {
    /// `on`: normalize_local_files; `target`: local_files_lufs.
    pub fn new(on: bool, target: f64) -> Self {
        let path = crate::our_dir().join("vi_radio_loudness.txt");
        let kept = std::fs::read_to_string(&path).map(|t| parse(&t)).unwrap_or_default();
        let mut on = on;
        if !on {
            log("loud: normalize_local_files = false: local files play as Spotify gives them");
        } else {
            let prefs = spotify_prefs().unwrap_or_default();
            if prefs.lines().any(|l| l.trim() == "audio.normalize_v2=false") {
                on = false;
                log("loud: Spotify's loudness normalization is off: local files are left as they are too");
            } else {
                let level = prefs.lines().find_map(|l| l.trim().strip_prefix("audio.loudness.environment=")).unwrap_or("not set");
                log(&format!("loud: local files go to {target:.1} LUFS ({} measured before, {} from their files; Spotify's \
                    volume level setting: {level})", kept.len(), kept.values().filter(|k| k.file).count()));
            }
        }
        { let mut st = state(); st.on = on; st.target = target; }
        Self { kept, path, on, target, cur: String::new(), title: String::new(), known: None }
    }

    /// Every link tick with a song: its key, its title (for the log), and whether it is a local file (None: not known
    /// yet). A new key ends the last song's measurement (logged, kept if it is a local file) and starts one.
    pub fn tick(&mut self, key: &str, title: &str, local: Option<bool>) {
        if key != self.cur {
            self.finish();
            self.cur = key.to_string();
            self.title = title.to_string();
            self.known = None;
        }
        if local.is_none() || local == self.known { return; }
        self.known = local;
        let (start, kept) = if local == Some(true) { self.start_for(key) } else { (0.0, None) };
        {
            let mut st = state();
            st.local = local;
            st.start_db = start as f32;
            st.kept = kept.is_some();
            retarget(&st);
        }
        if local == Some(true) {
            log(&match (self.on, kept) {
                (false, _) => format!("loud: {title}: a local file (left as it is)"),
                (true, Some(k)) => format!("loud: {title}: a local file, {:.1} LUFS ({}): {start:+.1} dB", k.lufs,
                    if k.file { "measured from its file" } else { "measured when it last played" }),
                (true, None) => format!("loud: {title}: a local file, not measured yet: starts at {start:+.1} dB, then follows its measurement"),
            });
        }
    }

    pub fn finish(&mut self) {
        let (res, local) = {
            let mut st = state();
            let r = st.meter.integrated();
            let local = st.local == Some(true);
            st.meter = Meter::new();
            st.local = None; // the gain stays where it is until the next song's kind is known
            st.kept = false;
            (r, local)
        };
        let Some((lufs, secs)) = res else { return };
        if secs >= LOG_S {
            log(&format!("loud: {}: {lufs:.1} LUFS over {secs:.0} s ({})", self.title, if local { "local file" } else { "streamed" }));
        }
        // a file measurement (the whole song) is never replaced by one made while it played
        let better = self.kept.get(&self.cur).map_or(self.kept.len() < KEEP_MAX, |k| !k.file && secs >= k.secs);
        if local && secs >= KEEP_S && better {
            self.kept.insert(self.cur.clone(), Kept { lufs, secs, file: false });
            self.save();
        }
    }

    fn save(&self) {
        if let Err(e) = save(&self.path, &self.kept) { log(&format!("loud: cannot save {}: {e}", self.path.display())); }
    }

    /// Local files are normalized (normalize_local_files, and Spotify's own normalization on).
    pub fn is_on(&self) -> bool { self.on }

    /// The songs measured from their files (files.rs skips them).
    pub fn file_keys(&self) -> std::collections::HashSet<String> {
        self.kept.iter().filter(|(_, k)| k.file).map(|(key, _)| key.clone()).collect()
    }

    /// A file measurement is the song's own from its first second.
    pub fn has_file(&self, key: &str) -> bool { self.kept.get(key).map_or(false, |k| k.file) }

    /// Files measured by files.rs (link thread): kept, saved once; the song playing, if it is one, takes its gain now.
    pub fn file_measured(&mut self, done: Vec<(String, f64, f64)>) {
        if done.is_empty() { return; }
        for (key, lufs, secs) in done {
            if self.kept.len() >= KEEP_MAX && !self.kept.contains_key(&key) { continue; }
            self.kept.insert(key.clone(), Kept { lufs, secs, file: true });
            if key == self.cur && self.known == Some(true) {
                let gain = (self.target - lufs).clamp(MAX_CUT, 0.0);
                { let mut st = state(); st.start_db = gain as f32; st.kept = true; retarget(&st); }
                if self.on { log(&format!("loud: {}: measured from its file: {lufs:.1} LUFS: {gain:+.1} dB", self.title)); }
            }
        }
        self.save();
    }

    /// A local file's gain before it is measured: its kept measurement's, or else what the median of the others needs.
    fn start_for(&self, key: &str) -> (f64, Option<Kept>) {
        if let Some(&k) = self.kept.get(key) { return ((self.target - k.lufs).clamp(MAX_CUT, 0.0), Some(k)); }
        (median(self.kept.values().map(|v| v.lufs)).map_or(0.0, |m| (self.target - m).clamp(MAX_CUT, 0.0)), None)
    }
}

fn median(v: impl Iterator<Item = f64>) -> Option<f64> {
    let mut v: Vec<f64> = v.collect();
    if v.is_empty() { return None; }
    v.sort_by(|a, b| a.total_cmp(b));
    Some(v[v.len() / 2])
}

/// vi_radio_loudness.txt: "LUFS<tab>seconds<tab>file|live<tab>title<tab>artist<tab>album" per line; '#' lines and bad
/// lines skipped.
fn parse(t: &str) -> HashMap<String, Kept> {
    let mut m = HashMap::new();
    for line in t.lines() {
        let mut it = line.splitn(4, '\t');
        let (Some(l), Some(s), Some(src), Some(k)) = (it.next(), it.next(), it.next(), it.next()) else { continue };
        let (Ok(lufs), Ok(secs)) = (l.parse::<f64>(), s.parse::<f64>()) else { continue };
        let file = match src { "file" => true, "live" => false, _ => continue };
        let better = m.get(k).map_or(m.len() < KEEP_MAX, |old: &Kept| file || (!old.file && secs >= old.secs));
        if (GATE..=10.0).contains(&lufs) && secs.is_finite() && secs > 0.0 && !k.is_empty() && better {
            m.insert(k.to_string(), Kept { lufs, secs, file });
        }
    }
    m
}

fn render(m: &HashMap<String, Kept>) -> String {
    let mut v: Vec<_> = m.iter().collect();
    v.sort_by(|a, b| a.0.cmp(b.0));
    let mut out = String::from("# vi_radio: loudness of Spotify local files (LUFS, seconds measured, measured from the file \
                                or while it played, title, artist, album). Delete a line (or the file) to measure again.\n");
    for (k, e) in v {
        out.push_str(&format!("{:.2}\t{:.1}\t{}\t{k}\n", e.lufs, e.secs, if e.file { "file" } else { "live" }));
    }
    out
}

fn save(path: &Path, m: &HashMap<String, Kept>) -> std::io::Result<()> {
    let tmp = path.with_extension("txt.tmp");
    std::fs::write(&tmp, render(m))?;
    std::fs::rename(&tmp, path)
}

/// Spotify's settings (its newest per-user prefs file).
pub(crate) fn spotify_prefs() -> Option<String> { std::fs::read_to_string(spotify_user_dir()?.join("prefs")).ok() }

/// Spotify's folder for the account last used (the newest per-user prefs file; the desktop app's or the Microsoft
/// Store app's): its prefs and its local file index (files.rs).
pub(crate) fn spotify_user_dir() -> Option<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(a) = std::env::var("APPDATA") { roots.push(PathBuf::from(a).join("Spotify").join("Users")); }
    if let Ok(l) = std::env::var("LOCALAPPDATA") {
        for e in std::fs::read_dir(PathBuf::from(l).join("Packages")).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().starts_with("SpotifyAB.SpotifyMusic") {
                roots.push(e.path().join("LocalState").join("Spotify").join("Users"));
            }
        }
    }
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    for r in roots {
        for u in std::fs::read_dir(r).into_iter().flatten().flatten() {
            let Ok(t) = u.path().join("prefs").metadata().and_then(|m| m.modified()) else { continue };
            if newest.as_ref().map_or(true, |n| t > n.0) { newest = Some((t, u.path())); }
        }
    }
    Some(newest?.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(m: &mut Meter, amp: f32, secs: f64) {
        let n = (48000.0 * secs) as usize;
        let mut d = Vec::with_capacity(n * 2);
        for i in 0..n {
            let s = amp * (2.0 * std::f64::consts::PI * 997.0 * i as f64 / 48000.0).sin() as f32;
            d.push(s); d.push(s);
        }
        for c in d.chunks(960) { m.push(c, 1.0); }
    }

    #[test]
    fn meter_reads_bs1770() {
        // 997 Hz at 0 dBFS in one channel reads -3.01 LUFS (BS.1770); in both, at -20 dBFS: -20.0
        let mut m = Meter::new();
        sine(&mut m, 0.1, 10.0);
        let (l, s) = m.integrated().unwrap();
        assert!((l + 20.0).abs() < 0.1, "{l}");
        assert!((s - 9.7).abs() < 0.2, "{s}");
        // silence is gated out (absolute gate)
        sine(&mut m, 0.0, 10.0);
        assert!((m.integrated().unwrap().0 + 20.0).abs() < 0.1);
        assert!(m.k.iter().flatten().all(|f| f.z == [0.0; 2])); // decayed to zero, not left in denormals
        // 10 s at -40 next to 10 s at -20: below the relative gate (-33), gated out too
        let mut q = Meter::new();
        sine(&mut q, 0.1, 10.0);
        sine(&mut q, 0.01, 10.0);
        assert!((q.integrated().unwrap().0 + 20.0).abs() < 0.2, "{:?}", q.integrated());
        // but -26 is counted: the mean of the two
        let mut r = Meter::new();
        sine(&mut r, 0.1, 10.0);
        sine(&mut r, 0.05, 10.0);
        let want = -0.691 + 10.0 * ((10f64.powf((-20.0 + 0.691) / 10.0) + 10f64.powf((-26.02 + 0.691) / 10.0)) / 2.0).log10();
        assert!((r.integrated().unwrap().0 - want).abs() < 0.2, "{:?} vs {want}", r.integrated());
        assert_eq!(Meter::new().integrated(), None);
    }

    #[test]
    fn other_rates() {
        // the formulas give the spec's 48 kHz coefficients
        let (s, r) = k_weighting(48000.0);
        for (x, y) in s.b.iter().chain(&s.a).chain(&r.b).chain(&r.a).zip(SHELF.b.iter().chain(&SHELF.a).chain(&RLB.b).chain(&RLB.a)) {
            assert!((x - y).abs() < 1e-6, "{x} vs {y}");
        }
        // a 44.1 kHz file: -20 dBFS 997 Hz in both channels still reads -20.0
        let mut m = Meter::for_rate(44100);
        let d: Vec<f32> = (0..441000).flat_map(|i| {
            let s = 0.1 * (2.0 * std::f64::consts::PI * 997.0 * i as f64 / 44100.0).sin() as f32;
            [s, s]
        }).collect();
        m.push(&d, 1.0);
        let (l, s) = m.integrated().unwrap();
        assert!((l + 20.0).abs() < 0.1, "{l}");
        assert!((s - 9.7).abs() < 0.2, "{s}");
    }

    fn k(lufs: f64, secs: f64, file: bool) -> Kept { Kept { lufs, secs, file } }

    #[test]
    fn kept_file() {
        let mut m = HashMap::new();
        m.insert(key("TRIP OUT (ft. Sheck Wes & Yeat)", "Sheck Wes, Yeat", "JACKBOYS 2"), k(-7.25, 172.0, true));
        m.insert(key("Tab\there", "A", ""), k(-9.0, 40.0, false));
        m.insert(key("short", "A", ""), k(-9.0, 0.1, true));
        let back = parse(&render(&m));
        assert_eq!(back, m);
        assert!(parse("# comment\nnot\ta\tline\n-200\t5\tfile\tx\ty\tz\n-8\t-1\tlive\tx\ty\tz\n-8\t5\tother\tx\ty\tz\n").is_empty());
        assert_eq!(parse("-8\t10\tfile\tx\ty\tz\n-9\t40\tlive\tx\ty\tz\n").get("x\ty\tz"), Some(&k(-8.0, 10.0, true)));
    }

    #[test]
    fn file_beats_live() {
        let path = std::env::temp_dir().join(format!("vi_radio_loudness_test2_{}.txt", std::process::id()));
        let mut l = Loud { kept: HashMap::new(), path: path.clone(), on: true, target: -14.0, cur: "x".into(),
                           title: String::new(), known: None };
        l.file_measured(vec![("x".into(), -8.0, 180.0)]);
        assert!(l.has_file("x") && l.file_keys().contains("x"));
        assert_eq!(l.start_for("x"), (-6.0, Some(k(-8.0, 180.0, true))));
        assert_eq!(parse(&std::fs::read_to_string(&path).unwrap()).get("x"), Some(&k(-8.0, 180.0, true)));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn transitions_and_finish() {
        let path = std::env::temp_dir().join(format!("vi_radio_loudness_test_{}.txt", std::process::id()));
        let mut l = Loud { kept: HashMap::new(), path: path.clone(), on: true, target: -14.0, cur: String::new(),
                           title: String::new(), known: None };
        { let mut st = state(); st.on = true; st.target = -14.0; }
        l.tick("old", "old", Some(true));
        measure(None, 48000, 1.0);
        assert_eq!(state().meter.nh, 10); // silent capture packets still advance the filters and block clock
        {
            let mut st = state();
            sine(&mut st.meter, 0.4, 31.0);
            retarget(&st);
        }
        let old_gain = target_db();
        assert!(old_gain < -5.0);
        l.tick("new", "new", None);
        assert_eq!(target_db(), old_gain); // unknown kind keeps the gain but gets a fresh meter
        assert_eq!(state().meter.nh, 0);
        assert_eq!(state().local, None);
        assert!(parse(&std::fs::read_to_string(&path).unwrap()).contains_key("old"));
        l.tick("new", "new", Some(false));
        assert_eq!(target_db(), 0.0);
        l.tick("last", "last", Some(true));
        sine(&mut state().meter, 0.2, 31.0);
        l.finish(); // unload must save the current song, also replacing the existing file
        let saved = parse(&std::fs::read_to_string(&path).unwrap());
        assert!(saved.contains_key("old") && saved.contains_key("last"));
        std::fs::remove_file(path).unwrap();
        TARGET_DB.store(0, Ordering::Relaxed);
    }

    #[test]
    fn start_gain() {
        let mut l = Loud { kept: HashMap::new(), path: PathBuf::new(), on: true, target: -14.0, cur: String::new(),
                           title: String::new(), known: None };
        assert_eq!(l.start_for("x"), (0.0, None)); // nothing measured yet
        l.kept.insert("a".into(), k(-8.0, 100.0, false));
        l.kept.insert("b".into(), k(-6.0, 100.0, true));
        l.kept.insert("c".into(), k(-16.0, 100.0, true));
        assert_eq!(l.start_for("a"), (-6.0, Some(k(-8.0, 100.0, false))));
        assert_eq!(l.start_for("c"), (0.0, Some(k(-16.0, 100.0, true)))); // quieter than the target: never turned up
        assert_eq!(l.start_for("new"), (-6.0, None));     // the median (-8)
    }
}
