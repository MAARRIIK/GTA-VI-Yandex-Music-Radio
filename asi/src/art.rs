//! The song's album cover as the wheel icon (`album_art = true` in vi_radio.toml; off by default). The media session
//! gives Yandex Music's cover as a thumbnail stream; it is decoded, cropped to the middle square, scaled to 256x256 RGBA and
//! handed to icon.rs, which shows it in place of the Yandex Music icon. A song with no cover shows the Yandex Music icon.
//!
//! Yandex Music can update the thumbnail a moment after the title, so each song's cover is read at once and then several
//! times in its first seconds (FETCH_AT). A read only decodes when the thumbnail's bytes differ from the last decoded
//! (a few ms otherwise); a read that gives the cover already shown changes nothing.
use crate::log;
use std::time::{Duration, Instant};
use windows::Graphics::Imaging::{
    BitmapAlphaMode, BitmapBounds, BitmapDecoder, BitmapInterpolationMode, BitmapPixelFormat, BitmapTransform,
    ColorManagementMode, ExifOrientationMode,
};
use windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties as Props;
use windows::Storage::Streams::{DataReader, DataWriter, InMemoryRandomAccessStream, IRandomAccessStream};
use windows_core::Interface;

/// When a song's cover is read, after the song is seen. The last read decides "no cover".
const FETCH_AT: [Duration; 9] = [Duration::ZERO, Duration::from_millis(400), Duration::from_millis(800),
    Duration::from_millis(1200), Duration::from_millis(1600), Duration::from_millis(2000), Duration::from_millis(3000),
    Duration::from_millis(4500), Duration::from_secs(6)];
/// Thumbnails bigger than this are not decoded (Yandex Music's are about 300x300 JPEGs, tens of KB).
const MAX_STREAM: u64 = 16 << 20;
const MAX_SIDE: u32 = 8192;
const SIDE: u32 = crate::icon::W as u32;

pub struct Art {
    on: bool,
    key: String,
    started: Option<Instant>,
    next: usize,           // the next FETCH_AT entry for this song
    last_err: String,
    decoded: Option<(u64, u64)>, // the last decoded thumbnail: hash of its bytes, hash of its pixels
}

impl Art {
    pub fn new(on: bool) -> Self {
        if on { log("art: album_art = true: the wheel icon shows the song's album cover"); }
        Art { on, key: String::new(), started: None, next: 0, last_err: String::new(), decoded: None }
    }

    /// A read is due now (the link loop wakes up for it). Only in the song's read window: a tick that never gets to
    /// tick() (Yandex Music closed) does not keep the loop awake after it.
    pub fn due(&self) -> bool {
        self.on && self.started.is_some_and(|s| self.next < FETCH_AT.len() && s.elapsed() >= FETCH_AT[self.next]
            && s.elapsed() < FETCH_AT[FETCH_AT.len() - 1] + Duration::from_secs(1))
    }

    /// Each link tick with the song's media properties (`key`: loud::key of the song).
    pub fn tick(&mut self, props: &Props, key: &str) {
        if !self.on { return; }
        if key != self.key {
            self.key = key.to_string();
            self.started = Some(Instant::now());
            self.next = 0;
        }
        let Some(start) = self.started else { return };
        if self.next >= FETCH_AT.len() || start.elapsed() < FETCH_AT[self.next] { return; }
        // skip reads that are already late (a stalled tick): one read now stands for them
        while self.next + 1 < FETCH_AT.len() && start.elapsed() >= FETCH_AT[self.next + 1] { self.next += 1; }
        let last = self.next + 1 == FETCH_AT.len();
        self.next += 1;
        // compared with what the wheel shows or is about to (icon.rs): a cover it could not make is asked for again
        let none = |last: bool| if last && crate::icon::art_target().is_some() { crate::icon::show_art(None); };
        let r = thumbnail(props).and_then(|t| match t {
            None => Ok(None),
            Some((raw, stream)) => {
                // the same bytes as the last decode, and that cover on the wheel: nothing to do
                if self.decoded.is_some_and(|(r, p)| r == raw && crate::icon::art_target() == Some(p)) { return Ok(Some(None)); }
                Ok(decode(&stream, true)?.map(|px| Some((raw, px))))
            }
        });
        match r {
            Ok(Some(Some((raw, px)))) => {
                let h = hash(&px);
                self.decoded = Some((raw, h));
                if crate::icon::art_target() != Some(h) { crate::icon::show_art(Some((h, px))); }
            }
            Ok(Some(None)) => {}
            Ok(None) => none(last),
            Err(e) => {
                let s = format!("{e}");
                if s != self.last_err { log(&format!("art: cover not read: {s}")); self.last_err = s; }
                none(last);
            }
        }
    }
}

/// The session's thumbnail: a hash of its bytes and the stream (None: the song has no cover).
fn thumbnail(props: &Props) -> windows::core::Result<Option<(u64, IRandomAccessStream)>> {
    let Ok(thumb) = props.Thumbnail() else { return Ok(None) }; // no thumbnail: the call fails or gives null
    let stream = thumb.OpenReadAsync()?.join()?;
    let size = stream.Size()?;
    if size == 0 { return Ok(None); }
    if size > MAX_STREAM { return Err(windows::core::Error::new(windows::core::HRESULT(0x8007000Eu32 as i32), "thumbnail too big")); }
    let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
    let n = reader.LoadAsync(size as u32)?.join()?;
    let mut bytes = vec![0u8; n as usize];
    reader.ReadBytes(&mut bytes)?;
    let _ = reader.DetachStream(); // the reader must not close the stream when it goes
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in &bytes { h = (h ^ b as u64).wrapping_mul(0x100000001b3); }
    Ok(Some((h, stream.cast()?)))
}

/// Decode the built-in station PNG on the calling thread, preserving its transparency.
/// The startup thread does not otherwise use COM; balance our initialization after all WinRT objects drop.
pub(crate) fn decode_icon(bytes: &[u8]) -> windows::core::Result<Option<Vec<u8>>> {
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if initialized == windows::Win32::Foundation::RPC_E_CHANGED_MODE {
        // A development caller may already be STA. Keep its apartment and decode on a fresh MTA worker instead.
        let failed = |message: String| windows::core::Error::new(windows::core::HRESULT(0x80004005u32 as i32), message);
        return std::thread::scope(|scope| {
            let worker = std::thread::Builder::new().name("icon decode".to_string())
                .spawn_scoped(scope, || decode_icon(bytes)).map_err(|e| failed(format!("icon worker: {e}")))?;
            worker.join().map_err(|_| failed("icon worker panicked".to_string()))?
        });
    }
    initialized.ok()?;
    struct Apartment;
    impl Drop for Apartment { fn drop(&mut self) { unsafe { CoUninitialize(); } } }
    let _apartment = Apartment;
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(bytes)?;
    writer.StoreAsync()?.join()?;
    writer.DetachStream()?;
    decode(&stream.cast()?, false)
}

/// A picture as 256x256 RGBA8, row-major (None: no usable picture).
fn decode(stream: &IRandomAccessStream, opaque: bool) -> windows::core::Result<Option<Vec<u8>>> {
    stream.Seek(0)?;
    let dec = BitmapDecoder::CreateAsync(stream)?.join()?;
    let (w, h) = (dec.PixelWidth()?, dec.PixelHeight()?);
    // a strip (wider than 4:1) is no cover; its scaled size would also be huge
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE || w.max(h) > 4 * w.min(h) { return Ok(None); }
    let (sw, sh, x, y) = crop(w, h);
    let t = BitmapTransform::new()?;
    t.SetScaledWidth(sw)?;
    t.SetScaledHeight(sh)?;
    t.SetInterpolationMode(BitmapInterpolationMode::Fant)?;
    t.SetBounds(BitmapBounds { X: x, Y: y, Width: SIDE, Height: SIDE })?;
    let data = dec.GetPixelDataTransformedAsync(BitmapPixelFormat::Rgba8, BitmapAlphaMode::Straight, &t,
                                                ExifOrientationMode::IgnoreExifOrientation, ColorManagementMode::DoNotColorManage)?
        .join()?.DetachPixelData()?;
    if data.len() != crate::icon::PIXELS { return Ok(None); }
    let mut px = data.to_vec();
    if opaque { for a in px.iter_mut().skip(3).step_by(4) { *a = 255; } } // album covers stay opaque
    Ok(Some(px))
}

/// Scale (w, h) so the short side is SIDE, and the middle SIDE x SIDE square of that: (scaled w, scaled h, x, y).
fn crop(w: u32, h: u32) -> (u32, u32, u32, u32) {
    let short = w.min(h) as u64;
    let sw = ((w as u64 * SIDE as u64 + short / 2) / short).max(SIDE as u64) as u32;
    let sh = ((h as u64 * SIDE as u64 + short / 2) / short).max(SIDE as u64) as u32;
    (sw, sh, (sw - SIDE) / 2, (sh - SIDE) / 2)
}

fn hash(px: &[u8]) -> u64 {
    // FNV-1a over every 4th pixel: enough to tell covers apart
    let mut h: u64 = 0xcbf29ce484222325;
    for c in px.chunks_exact(16) { for &b in &c[..3] { h = (h ^ b as u64).wrapping_mul(0x100000001b3); } }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_icon_from_sta() {
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap(); }
        struct Apartment;
        impl Drop for Apartment { fn drop(&mut self) { unsafe { CoUninitialize(); } } }
        let _apartment = Apartment;
        let pixels = decode_icon(include_bytes!("../../assets/icon.png")).unwrap().unwrap();
        assert_eq!(pixels.len(), crate::icon::PIXELS);
        // The helper must leave the caller's STA initialized, without changing its apartment.
        assert_eq!(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }, windows::core::HRESULT(1));
        unsafe { CoUninitialize(); }
    }

    #[test]
    fn crops_to_the_middle_square() {
        assert_eq!(crop(300, 300), (256, 256, 0, 0));
        assert_eq!(crop(640, 640), (256, 256, 0, 0));
        assert_eq!(crop(600, 300), (512, 256, 128, 0));
        assert_eq!(crop(300, 400), (256, 341, 0, 42));
        assert_eq!(crop(1, 1), (256, 256, 0, 0));
        assert_eq!(crop(8192, 2048), (1024, 256, 384, 0));
    }

    #[test]
    fn hash_tells_covers_apart() {
        let a = vec![0u8; crate::icon::PIXELS];
        let mut b = a.clone(); b[0] = 1;
        assert_ne!(hash(&a), hash(&b));
        assert_eq!(hash(&a), hash(&a.clone()));
    }
}

/// Live check (not in the game): VI_ART_OUT=<file> cargo test --lib art::live -- --ignored --nocapture
/// writes the current Yandex Music song's cover as 256x256 RGBA.
#[cfg(test)]
mod live {
    #[test]
    #[ignore]
    fn current_cover() {
        use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager as Manager;
        let mgr = Manager::RequestAsync().unwrap().join().unwrap();
        let sessions = mgr.GetSessions().unwrap();
        for i in 0..sessions.Size().unwrap() {
            let s = sessions.GetAt(i).unwrap();
            if !crate::player::is_session(&s) { continue; }
            let p = s.TryGetMediaPropertiesAsync().unwrap().join().unwrap();
            let t0 = std::time::Instant::now();
            let (raw, stream) = super::thumbnail(&p).unwrap().expect("a thumbnail");
            let t1 = t0.elapsed();
            let px = super::decode(&stream, true).unwrap();
            println!("{} / {}: bytes hash {raw:#x} read in {t1:?}; {:?} decoded in {:?}", p.Title().unwrap(), p.Artist().unwrap(),
                     px.as_ref().map(|v| v.len()), t0.elapsed() - t1);
            let (raw2, _) = super::thumbnail(&p).unwrap().unwrap();
            assert_eq!(raw, raw2, "the same thumbnail reads the same");
            if let (Some(px), Ok(out)) = (px, std::env::var("VI_ART_OUT")) { std::fs::write(out, px).unwrap(); }
            return;
        }
        println!("Yandex Music not running");
    }
}
