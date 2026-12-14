//! Issue #11: on some PCs Spotify reaches the game quiet (-25 to -29 LUFS where this PC gets -14), and one reporter's
//! log showed it about 30 dB down even before the radio had touched Spotify's volume. This module only logs what could
//! explain that and changes nothing. Each time inject.rs lowers Spotify or puts it back: every Spotify audio session,
//! read back (its device with the device's mix format and spatial sound, the session's volume, mute and per-channel
//! volumes), Windows' call ducking setting, Spotify's audio settings (once per run) and Spotify's own volume slider
//! (from its accessibility tree, read only; also logged when it moves while our station plays). beat.rs logs the
//! capture's level either side of each change.
use crate::log;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, STGM_READ};

/// Spotify's slider while our station plays: looked at this often, logged when it moves. One call into Spotify on the
/// link thread, like artists.rs's (each up to its 1.5 s timeout if Spotify hangs), so not often.
const SLIDER_EVERY: Duration = Duration::from_secs(15);
/// PKEY_Device_FriendlyName ("Speakers (Realtek(R) Audio)").
const PKEY_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY { fmtid: windows::core::GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0), pid: 14 };

pub struct Diag {
    slider: Option<f64>,          // the slider value logged last
    last_slider: Option<Instant>,
    prefs_logged: bool,
}

impl Diag {
    pub const fn new() -> Self { Self { slider: None, last_slider: None, prefs_logged: false } }

    /// After every link tick, so after inject.rs's volume step (link thread, COM up).
    pub fn tick(&mut self, artists: &mut crate::artists::Artists) {
        if let Some(lowered) = crate::inject::take_volume_event() {
            log(if lowered { "diag: Spotify lowered; its audio sessions now:" } else { "diag: Spotify's volume put back; its audio sessions now:" });
            for l in unsafe { sessions() } { log(&format!("diag:   {l}")); }
            log(&format!("diag: Windows' call ducking: {}", ducking()));
            if !self.prefs_logged {
                self.prefs_logged = true;
                log(&format!("diag: Spotify's audio settings: {}", audio_prefs()));
            }
            self.read_slider(artists, true);
        } else if crate::inject::feeding() && self.last_slider.map(|t| t.elapsed() >= SLIDER_EVERY).unwrap_or(true) {
            self.read_slider(artists, false);
        }
    }

    /// `always`: log it even if it has not moved (and say so when it can't be read).
    fn read_slider(&mut self, artists: &mut crate::artists::Artists, always: bool) {
        self.last_slider = Some(Instant::now());
        match artists.volume() {
            Some(v) => {
                let moved = self.slider.map(|s| (s - v).abs() > 0.005).unwrap_or(true);
                if always || moved {
                    let was = match self.slider { Some(s) if moved => format!(" (was {:.0}%)", s * 100.0), _ => String::new() };
                    log(&format!("diag: Spotify's own volume slider: {:.0}%{was}", v * 100.0));
                    self.slider = Some(v);
                }
            }
            None if always => log("diag: Spotify's own volume slider: not found (its window closed, or its page not ready)"),
            None => {}
        }
    }
}

fn state_name(s: AudioSessionState) -> &'static str {
    match s {
        x if x == AudioSessionStateActive => "active",
        x if x == AudioSessionStateInactive => "inactive",
        x if x == AudioSessionStateExpired => "expired",
        _ => "?",
    }
}

/// One line per output device with a Spotify session (name, default roles, mix format, spatial sound, other apps
/// playing on it), then one per session (process, state, volume, mute, per-channel volumes).
unsafe fn sessions() -> Vec<String> {
    let mut out = Vec::new();
    let pids = crate::inject::spotify_pids();
    let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
        out.push("no device enumerator".into());
        return out;
    };
    let id_of = |d: &IMMDevice| d.GetId().ok().map(|p| {
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    });
    let default_id = |role| en.GetDefaultAudioEndpoint(eRender, role).ok().and_then(|d| id_of(&d));
    let (console, media, comms) = (default_id(eConsole), default_id(eMultimedia), default_id(eCommunications));
    let Ok(col) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
        out.push("no output devices".into());
        return out;
    };
    for i in 0..col.GetCount().unwrap_or(0) {
        let Ok(dev) = col.Item(i) else { continue };
        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
        let Ok(se) = mgr.GetSessionEnumerator() else { continue };
        let (mut ours, mut others) = (Vec::new(), 0);
        for j in 0..se.GetCount().unwrap_or(0) {
            let Ok(c) = se.GetSession(j) else { continue };
            let Ok(c2) = c.cast::<IAudioSessionControl2>() else { continue };
            let pid = c2.GetProcessId().unwrap_or(0);
            let state = c.GetState().unwrap_or(AudioSessionState(-1));
            if !pids.contains(&pid) {
                if state == AudioSessionStateActive { others += 1; }
                continue;
            }
            let vol = c.cast::<ISimpleAudioVolume>().ok();
            let master = vol.as_ref().and_then(|v| v.GetMasterVolume().ok()).map_or("?".into(), |v| format!("{v}"));
            let mute = vol.as_ref().and_then(|v| v.GetMute().ok()).map_or("?", |b| if b.as_bool() { "yes" } else { "no" });
            let ch = c.cast::<IChannelAudioVolume>().ok().map_or("?".into(), |cv| {
                (0..cv.GetChannelCount().unwrap_or(0).min(8))
                    .map(|k| cv.GetChannelVolume(k).map_or("?".into(), |x| format!("{x:.2}")))
                    .collect::<Vec<String>>().join(" ")
            });
            ours.push(format!("session of Spotify pid {pid}, {}: volume {master}, muted {mute}, channel volumes [{ch}]", state_name(state)));
        }
        if ours.is_empty() { continue; }
        let id = id_of(&dev);
        let mut roles = Vec::new();
        if id.is_some() && id == console { roles.push("default"); }
        if id.is_some() && id == media { roles.push("default for media"); }
        if id.is_some() && id == comms { roles.push("default for calls"); }
        let roles = if roles.is_empty() { String::new() } else { format!(" ({})", roles.join(", ")) };
        out.push(format!("device \"{}\"{roles}: {}, spatial sound: {}, {others} other app session(s) playing",
            friendly_name(&dev).unwrap_or_else(|| "?".into()), mix_format(&dev), spatial(&dev)));
        out.extend(ours.into_iter().map(|o| format!("  {o}")));
    }
    if out.is_empty() { out.push(format!("no Spotify session on any output device ({} Spotify processes)", pids.len())); }
    out
}

unsafe fn friendly_name(dev: &IMMDevice) -> Option<String> {
    let store = dev.OpenPropertyStore(STGM_READ).ok()?;
    let mut pv = store.GetValue(&PKEY_FRIENDLY_NAME).ok()?;
    let s = PropVariantToStringAlloc(&pv).ok().map(|p| {
        let t = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        t
    });
    let _ = PropVariantClear(&mut pv);
    s
}

/// The format Windows mixes the device's audio in ("48000 Hz 2 ch 32-bit float (mask 0x3)").
unsafe fn mix_format(dev: &IMMDevice) -> String {
    let Ok(client) = dev.Activate::<IAudioClient>(CLSCTX_ALL, None) else { return "mix format unknown".into() };
    let Ok(p) = client.GetMixFormat() else { return "mix format unknown".into() };
    if p.is_null() { return "mix format unknown".into(); }
    let f = std::ptr::read_unaligned(p); // packed structs: copied, never referenced
    let (tag, ch, sr, bits, cb) = (f.wFormatTag, f.nChannels, f.nSamplesPerSec, f.wBitsPerSample, f.cbSize);
    let mut kind = match tag { 1 => "PCM", 3 => "float", _ => "other" }.to_string();
    let mut mask = String::new();
    if tag == 0xfffe && cb >= 22 {
        let x = std::ptr::read_unaligned(p as *const WAVEFORMATEXTENSIBLE);
        let (m, sub) = (x.dwChannelMask, x.SubFormat);
        kind = match sub.data1 { 1 => "PCM", 3 => "float", _ => "other" }.to_string();
        mask = format!(" (mask 0x{m:x})");
    }
    CoTaskMemFree(Some(p as *const _));
    format!("{sr} Hz {ch} ch {bits}-bit {kind}{mask}")
}

/// What the device's spatial audio interface reports (Windows Sonic, Dolby Atmos, DTS: Settings > Sound > device >
/// Spatial sound).
unsafe fn spatial(dev: &IMMDevice) -> String {
    match dev.Activate::<ISpatialAudioClient>(CLSCTX_ALL, None) {
        Err(e) => format!("unavailable (0x{:08x})", e.code().0),
        Ok(s) => {
            let dynamic = s.GetMaxDynamicObjectCount().map_or("?".into(), |n| n.to_string());
            let mask = s.GetNativeStaticObjectTypeMask().map_or("?".into(), |m| format!("0x{:x}", m.0));
            format!("{dynamic} dynamic objects, static mask {mask}")
        }
    }
}

/// What Windows does to other sounds during a call (Sound > More sound settings > Communications).
fn ducking() -> &'static str {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let w = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (key, name) = (w("Software\\Microsoft\\Multimedia\\Audio"), w("UserDuckingPreference"));
    let (mut v, mut n) = (0u32, 4u32);
    let rc = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(),
                     &mut v as *mut u32 as *mut _, &mut n)
    };
    match (rc, v) {
        (0, 0) => "mutes all other sounds",
        (0, 1) => "lowers other sounds by 80%",
        (0, 2) => "lowers other sounds by 50%",
        (0, 3) => "does nothing",
        (0, _) => "unknown setting",
        (2, _) => "lowers other sounds by 80% (not set: Windows' default)", // ERROR_FILE_NOT_FOUND
        _ => "unknown (the setting could not be read)",
    }
}

/// Spotify's audio.* settings (normalization, volume level, equalizer, output device...), except its one-time
/// migration flags and streaming quality. Only settings changed from Spotify's defaults are in its prefs file.
fn audio_prefs() -> String {
    let Some(t) = crate::loud::spotify_prefs() else { return "prefs file not found".into() };
    let lines: Vec<String> = t.lines().filter_map(pref_line).collect();
    if lines.is_empty() { "all at Spotify's defaults".into() } else { lines.join(" | ") }
}

/// One prefs line for the log, or None. The output device setting is cut to its name and exclusive mode (it also
/// holds the device's id).
fn pref_line(l: &str) -> Option<String> {
    let l = l.trim();
    if !l.starts_with("audio.") || l.contains("_migrated") || l.contains("bitrate") { return None; }
    if let Some(v) = l.strip_prefix("audio.device_selected=") {
        let field = |k: &str| v.split_once(&format!("\\\"{k}\\\":")).map(|(_, r)| {
            let r = r.trim_start_matches("\\\"");
            r[..r.find(['\\', ',', '}']).unwrap_or(r.len())].chars().take(60).collect::<String>()
        });
        return Some(format!("audio.device_selected: \"{}\" (exclusive: {})", field("desc").unwrap_or_default(), field("excl").unwrap_or_else(|| "?".into())));
    }
    Some(l.chars().take(160).collect())
}

#[cfg(test)]
mod tests {
    #[test]
    fn prefs_lines() {
        use super::pref_line as p;
        assert_eq!(p("audio.normalize_v2=false").as_deref(), Some("audio.normalize_v2=false"));
        assert_eq!(p("audio.loudness.environment=2").as_deref(), Some("audio.loudness.environment=2"));
        assert_eq!(p("audio.gapless_migrated_to_ps=true"), None);
        assert_eq!(p("audio.play_bitrate_enumeration=4"), None);
        assert_eq!(p("ui.zoom_level=0"), None);
        let dev = r#"audio.device_selected="{\"desc\":\"Speakers\",\"excl\":false,\"id\":\"{0.0.0.00000000}.{1683}\",\"iface\":\"Focusrite USB Audio\"}""#;
        assert_eq!(p(dev).as_deref(), Some(r#"audio.device_selected: "Speakers" (exclusive: false)"#));
    }

    /// cargo test --lib diag::tests::live -- --ignored --nocapture (Spotify running): what a lowering would log.
    #[test]
    #[ignore]
    fn live() {
        unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
        for l in unsafe { super::sessions() } { println!("{l}"); }
        println!("ducking: {}", super::ducking());
        println!("prefs: {}", super::audio_prefs());
        println!("slider: {:?}", crate::artists::Artists::new().volume());
    }
}
