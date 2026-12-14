//! All the artists of the song Spotify is playing, from Spotify's accessibility tree (UI Automation). The media
//! session (link.rs) only has the first artist. In UIA, Spotify's now-playing bar is a link named after the title
//! whose value is .../album/<id>, then one link per artist whose value is .../artist/<id>
//! ("Lil Krazy" -> "Yeat", "Lyfestyle Corporation"). Matched on the URLs, not on labels: works in any UI language, and
//! an artist with a comma in the name ("Tyler, The Creator") stays one artist. Read on the link thread (MTA) when the
//! song changes. The first query switches Chromium's accessibility on in Spotify (a little CPU there, none in the game).
use crate::log;
use std::time::{Duration, Instant};
use windows::core::{Interface, BSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::*;

/// UIA calls into a busy or hung Spotify give up after this (the defaults are 2 s / 20 s).
const TIMEOUT_MS: u32 = 1500;

struct Uia {
    uia: IUIAutomation,
    links: IUIAutomationCondition,   // ControlType == Hyperlink
    cache: IUIAutomationCacheRequest, // Name + Value, fetched with the search
}

pub struct Artists {
    uia: Option<Uia>,
    init_failed: Option<Instant>,
    bar: Option<IUIAutomationElement>, // the title link's parent last time (Spotify keeps it across songs)
    last_full: Option<Instant>,
    last_local: Option<Instant>,
    last: Option<(String, String, String)>, // the song read last: title, album (media session's), title link's value
    vol: Option<IUIAutomationElement>,       // Spotify's volume slider (volume()), kept while it answers
    last_vol_search: Option<Instant>,
}

struct Link {
    name: String,
    value: String,
}

impl Artists {
    pub const fn new() -> Self {
        Self { uia: None, init_failed: None, bar: None, last_full: None, last_local: None, last: None, vol: None, last_vol_search: None }
    }

    /// UI Automation is up (tried again a minute after a failure).
    fn ready(&mut self) -> bool {
        if self.uia.is_some() { return true; }
        if self.init_failed.map(|t| t.elapsed() < Duration::from_secs(60)).unwrap_or(false) { return false; }
        match unsafe { init() } {
            Ok(u) => { self.uia = Some(u); true }
            Err(e) => { log(&format!("artists: UI Automation unavailable: {e}")); self.init_failed = Some(Instant::now()); false }
        }
    }

    /// Spotify's page can be read (false after UI Automation failed to start, until it starts).
    pub fn available(&self) -> bool { self.uia.is_some() || self.init_failed.is_none() }

    /// The song's artists, if Spotify shows `title` with `first` (the media session's artist) among its artists.
    /// `album` (the media session's) tells this song from the one read before it when both have the same title.
    pub fn read(&mut self, title: &str, first: &str, album: &str) -> Option<Vec<String>> {
        if !self.ready() { return None; }
        let stale = stale_link(&self.last, title, album).map(str::to_string);
        let u = self.uia.as_ref()?;
        let mut bar_gone = false;
        let mut found: Option<(Vec<String>, String)> = None; // the artists and the title link's value
        if let Some(bar) = &self.bar {
            match unsafe { bar.FindAllBuildCache(TreeScope_Children, &u.links, &u.cache) } {
                Ok(arr) => {
                    let links = collect(&arr);
                    found = find(&links, title, first, stale.as_deref()).map(|(i, a)| (a, links[i].value.clone()));
                }
                Err(_) => bar_gone = true, // Spotify rebuilt its page
            }
        }
        if bar_gone { self.bar = None; }
        if found.is_none() {
            // a full search costs ~140 ms: at most once a second (usually the bar only lags the media session a moment;
            // Chromium throttles Spotify's page while the game has the focus)
            if self.last_full.map(|t| t.elapsed() < Duration::from_secs(1)).unwrap_or(false) { return None; }
            self.last_full = Some(Instant::now());
            for hwnd in spotify_windows() {
                let Ok(root) = (unsafe { u.uia.ElementFromHandle(HWND(hwnd as _)) }) else { continue };
                let Ok(arr) = (unsafe { root.FindAllBuildCache(TreeScope_Descendants, &u.links, &u.cache) }) else { continue };
                let links = collect(&arr);
                if let Some((i, a)) = find(&links, title, first, stale.as_deref()) {
                    self.bar = unsafe {
                        u.uia.RawViewWalker().and_then(|w| arr.GetElement(i as i32).and_then(|e| w.GetParentElement(&e)))
                    }.ok();
                    found = Some((a, links[i].value.clone()));
                    break;
                }
            }
        }
        let (artists, link) = found?;
        self.last = Some((title.trim().to_string(), album.trim().to_string(), link));
        Some(artists)
    }

    /// Spotify plays a local file: its now-playing bar shows the title and artists as text, not links (a local file
    /// has no album or artist page; seen 2026-12-10). True when a text named `title` sits in a group that has the
    /// title in its name ("Now playing: <title> by <artists>"; the words around it follow the UI language) and holds
    /// no links. None: not seen (yet), or asked less than a second ago (a search costs ~140 ms).
    pub fn local_bar(&mut self, title: &str) -> Option<bool> {
        if title.trim().is_empty() || !self.ready() { return None; }
        if self.last_local.map(|t| t.elapsed() < Duration::from_secs(1)).unwrap_or(false) { return None; }
        self.last_local = Some(Instant::now());
        let u = self.uia.as_ref()?;
        unsafe {
            let named = u.uia.CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(BSTR::from(title))).ok()?;
            let text = u.uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_TextControlTypeId.0)).ok()?;
            let cond = u.uia.CreateAndCondition(&named, &text).ok()?;
            let walker = u.uia.RawViewWalker().ok()?;
            for hwnd in spotify_windows() {
                let Ok(root) = u.uia.ElementFromHandle(HWND(hwnd as _)) else { continue };
                let Ok(arr) = root.FindAll(TreeScope_Descendants, &cond) else { continue };
                for i in 0..arr.Length().unwrap_or(0) {
                    let Ok(e) = arr.GetElement(i) else { continue };
                    let Ok(group) = walker.GetParentElement(&e) else { continue };
                    if group.CurrentControlType().ok() != Some(UIA_GroupControlTypeId) { continue; }
                    let name = group.CurrentName().map(|b| b.to_string()).unwrap_or_default();
                    if !name.contains(title.trim()) { continue; }
                    if group.FindAll(TreeScope_Descendants, &u.links).and_then(|a| a.Length()).map(|n| n == 0).unwrap_or(false) {
                        return Some(true);
                    }
                }
            }
        }
        None
    }
}

impl Artists {
    /// Spotify's own volume slider (0..1), for issue #11's diagnostics (diag.rs); read only, never moved. In UIA it is
    /// the slider whose range is 0..1 (the song position's range is the song's length in ms, the sidebar's in pixels),
    /// so any UI language works. None: not found (Spotify's window closed, or its page not built), or searched for less
    /// than 30 s ago (a search walks the whole page, on the link thread).
    pub fn volume(&mut self) -> Option<f64> {
        if !self.ready() { return None; }
        let u = self.uia.as_ref()?;
        if let Some(e) = &self.vol {
            if let Some(v) = unsafe { e.GetCurrentPropertyValue(UIA_RangeValueValuePropertyId) }.ok().and_then(|v| f64::try_from(&v).ok()) {
                if v.is_finite() { return Some(v); }
            }
            self.vol = None; // Spotify rebuilt its page
        }
        if self.last_vol_search.map(|t| t.elapsed() < Duration::from_secs(30)).unwrap_or(false) { return None; }
        self.last_vol_search = Some(Instant::now());
        unsafe {
            let sliders = u.uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_SliderControlTypeId.0)).ok()?;
            let cache = u.uia.CreateCacheRequest().ok()?;
            for id in [UIA_RangeValueMinimumPropertyId, UIA_RangeValueMaximumPropertyId, UIA_RangeValueValuePropertyId] { cache.AddProperty(id).ok()?; }
            let num = |e: &IUIAutomationElement, id| e.GetCachedPropertyValue(id).ok().and_then(|v| f64::try_from(&v).ok());
            for hwnd in spotify_windows() {
                let Ok(root) = u.uia.ElementFromHandle(HWND(hwnd as _)) else { continue };
                let Ok(arr) = root.FindAllBuildCache(TreeScope_Descendants, &sliders, &cache) else { continue };
                for i in 0..arr.Length().unwrap_or(0) {
                    let Ok(e) = arr.GetElement(i) else { continue };
                    let (Some(lo), Some(hi), Some(v)) = (num(&e, UIA_RangeValueMinimumPropertyId), num(&e, UIA_RangeValueMaximumPropertyId),
                                                         num(&e, UIA_RangeValueValuePropertyId)) else { continue };
                    if lo == 0.0 && hi == 1.0 && v.is_finite() {
                        self.vol = Some(e);
                        return Some(v);
                    }
                }
            }
        }
        None
    }
}

unsafe fn init() -> windows::core::Result<Uia> {
    let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
    if let Ok(u2) = uia.cast::<IUIAutomation2>() {
        let _ = u2.SetConnectionTimeout(TIMEOUT_MS);
        let _ = u2.SetTransactionTimeout(TIMEOUT_MS);
    }
    let links = uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_HyperlinkControlTypeId.0))?;
    let cache = uia.CreateCacheRequest()?;
    cache.AddProperty(UIA_NamePropertyId)?;
    cache.AddProperty(UIA_ValueValuePropertyId)?;
    Ok(Uia { uia, links, cache })
}

fn collect(arr: &IUIAutomationElementArray) -> Vec<Link> {
    let n = unsafe { arr.Length() }.unwrap_or(0).max(0);
    (0..n).map(|i| {
        let e = unsafe { arr.GetElement(i) }.ok();
        let name = e.as_ref().and_then(|e| unsafe { e.CachedName() }.ok()).map(|b| b.to_string()).unwrap_or_default();
        let value = e.as_ref()
            .and_then(|e| unsafe { e.GetCachedPropertyValue(UIA_ValueValuePropertyId) }.ok())
            .and_then(|v| BSTR::try_from(&v).ok())
            .map(|b| b.to_string())
            .unwrap_or_default();
        Link { name, value }
    }).collect()
}

/// In document order: a title link (.../album/ or .../track/) named `title`, directly followed by artist links.
/// Returns the title link's index and the artist names. The run ends at the first artist page already in it: with
/// Spotify's Now Playing view open, the bar's artists are directly followed by that view's cards for the song's artists
/// ("rexv2" -> "slayr" -> "rexv2 Verified account", same .../artist/<id>; seen 2026-12-12). The media session's
/// artist (`first`) need not be the first one: for a song by "¥$, Kanye West, Ty Dolla $ign" it said "¥$" once
/// and "Kanye West" when the song came round again (2026-12-12). The first run in page order wins: Spotify's
/// now-playing bar comes before playlist rows. A title link whose value is `stale` (stale_link) does not count.
fn find(links: &[Link], title: &str, first: &str, stale: Option<&str>) -> Option<(usize, Vec<String>)> {
    let title = title.trim();
    let first = first.trim();
    for (i, l) in links.iter().enumerate() {
        if !(l.value.contains("/album/") || l.value.contains("/track/")) || l.name.trim() != title { continue; }
        if stale == Some(l.value.as_str()) { continue; }
        let mut seen: Vec<&str> = Vec::new();
        let artists: Vec<String> = links[i + 1..].iter()
            .take_while(|a| {
                let fresh = artist_page(&a.value) && !seen.contains(&a.value.as_str());
                if fresh { seen.push(a.value.as_str()); }
                fresh
            })
            .map(|a| a.name.trim().to_string())
            .filter(|a| !a.is_empty())
            .collect();
        let Some(a0) = artists.first() else { continue };
        if first.is_empty() || artists.iter().any(|a| a == first) || first.starts_with(a0.as_str()) { return Some((i, artists)); }
    }
    None
}

/// An artist's own page (.../artist/<id>), not a page under it: the Now Playing view's "See discography" is a link
/// too (issue #11, v0.3.1 showed it as an artist).
fn artist_page(value: &str) -> bool {
    value.split_once("/artist/").map(|(_, id)| !id.is_empty() && !id.split(['?', '#']).next().unwrap_or("").contains('/'))
        .unwrap_or(false)
}

/// The title link of the song read last, if it had this title but another album (a remix or another version played
/// next): Spotify's page still showing that one must not count for this song. The same song again (same title and
/// album, e.g. skipped back to) is not refused, nor is anything when either album is unknown (empty).
fn stale_link<'a>(last: &'a Option<(String, String, String)>, title: &str, album: &str) -> Option<&'a str> {
    let album = album.trim();
    last.as_ref().filter(|(t, a, _)| t == title.trim() && !a.is_empty() && !album.is_empty() && a != album)
        .map(|(_, _, link)| link.as_str())
}

/// Spotify's top-level, unowned windows with a title (the main one), visible ones first.
fn spotify_windows() -> Vec<isize> {
    use windows_sys::Win32::Foundation::{BOOL, HWND as RawHwnd, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    struct Found { pids: Vec<u32>, out: Vec<(bool, isize)> }
    unsafe extern "system" fn each(h: RawHwnd, lp: LPARAM) -> BOOL {
        let f = &mut *(lp as *mut Found);
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, &mut pid);
        if f.pids.contains(&pid) && GetWindow(h, GW_OWNER).is_null() && GetWindowTextLengthW(h) > 0 {
            f.out.push((IsWindowVisible(h) != 0, h as isize));
        }
        1
    }
    let mut f = Found { pids: crate::inject::spotify_pids(), out: Vec::new() };
    if f.pids.is_empty() { return Vec::new(); }
    unsafe { EnumWindows(Some(each), &mut f as *mut Found as LPARAM); }
    f.out.sort_by_key(|&(visible, _)| !visible);
    f.out.into_iter().map(|(_, h)| h).collect()
}

/// "A", "A & B", "A, B & C".
pub fn join(artists: &[String]) -> String {
    match artists {
        [] => String::new(),
        [a] => a.clone(),
        [rest @ .., last] => format!("{} & {last}", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn l(name: &str, value: &str) -> Link { Link { name: name.into(), value: value.into() } }
    const AL: &str = "https://xpui.app.spotify.com/album/2AyMtdDF0mmc6bI4ljSIaN";
    const AR: &str = "https://xpui.app.spotify.com/artist/3qiHUAX7zY4Qnjx8TNUzVx";
    const AR_B: &str = "https://xpui.app.spotify.com/artist/5D7sVyquT4yqbTzBxSy3hd"; // a second artist: its own page

    #[test]
    fn bar() {
        let links = [l("Home", "https://xpui.app.spotify.com/"), l("Lil Krazy", AL), l("Yeat", AR), l("Lyfestyle Corporation", AR_B),
                     l("Other", AL)];
        assert_eq!(find(&links, "Lil Krazy", "Yeat", None), Some((1, vec!["Yeat".to_string(), "Lyfestyle Corporation".to_string()])));
        assert_eq!(find(&links, "Lil Krazy", "", None), Some((1, vec!["Yeat".to_string(), "Lyfestyle Corporation".to_string()])));
        assert_eq!(find(&links, "Lil Krazy", "Someone Else", None), None);
        assert_eq!(find(&links, "Other", "Yeat", None), None); // no artist links after it
    }

    #[test]
    fn now_playing_view_card_is_not_an_artist() {
        const AR2: &str = "https://xpui.app.spotify.com/artist/0SL3lfuoGLMnvdtfbVRkRS";
        let links = [l("Now playing: bowling by rexv2, slayr", AL), l("bowling", AL), l("rexv2", AR), l("slayr", AR2),
                     l("rexv2 Verified account", AR), l("Dec 13 Mesa", "https://xpui.app.spotify.com/concert/x")];
        assert_eq!(find(&links, "bowling", "rexv2", None), Some((1, vec!["rexv2".to_string(), "slayr".to_string()])));
    }

    #[test]
    fn media_session_artist_not_first() {
        const AR2: &str = "https://xpui.app.spotify.com/artist/5K4W6rqBFWDnAN6FQUkS6x";
        const AR3: &str = "https://xpui.app.spotify.com/artist/7c0XG5cIJTrrAgEC3ULPiq";
        let links = [l("FUK SUMN", AL), l("¥$", AR), l("Kanye West", AR2), l("Ty Dolla $ign", AR3), l("Kanye West", AR2)];
        let all = Some((0, vec!["¥$".to_string(), "Kanye West".to_string(), "Ty Dolla $ign".to_string()]));
        assert_eq!(find(&links, "FUK SUMN", "Kanye West", None), all);
        assert_eq!(find(&links, "FUK SUMN", "¥$", None), all);
        assert_eq!(find(&links, "FUK SUMN", "Kanye", None), None); // a whole name, not a part of one
    }

    #[test]
    fn stale_link_refused() {
        let links = [l("Song", AL), l("A", AR)];
        assert_eq!(find(&links, "Song", "A", Some(AL)), None);
        assert_eq!(find(&links, "Song", "A", Some("https://xpui.app.spotify.com/album/other")), Some((0, vec!["A".to_string()])));
        let last = Some(("Song".to_string(), "Album 1".to_string(), AL.to_string()));
        assert_eq!(stale_link(&last, "Song", "Album 2"), Some(AL)); // same title, other album: the page may lag
        assert_eq!(stale_link(&last, " Song ", "Album 1"), None);     // the same song again (skipped back to)
        assert_eq!(stale_link(&last, "Other", "Album 2"), None);
        assert_eq!(stale_link(&None, "Song", "Album 2"), None);
        assert_eq!(stale_link(&last, "Song", ""), None); // album unknown: never refused
        let no_album = Some(("Song".to_string(), String::new(), AL.to_string()));
        assert_eq!(stale_link(&no_album, "Song", "Album 2"), None);
    }

    #[test]
    fn album_page_repeats_and_discography() {
        // issue #11 (v0.3.1): "Carpenter Brut, Carpenter Brut, ... & See discography"
        let disco = format!("{AR}/discography/all");
        let mut links = vec![l("She Rules the Ruins", AL)];
        for _ in 0..12 { links.push(l("Carpenter Brut", AR)); }
        links.push(l("See discography", &disco));
        assert_eq!(find(&links, "She Rules the Ruins", "Carpenter Brut", None), Some((0, vec!["Carpenter Brut".to_string()])));
        // "See discography" right after the only artist
        let links = [l("Song", AL), l("Carpenter Brut", AR), l("See discography", &disco)];
        assert_eq!(find(&links, "Song", "Carpenter Brut", None), Some((0, vec!["Carpenter Brut".to_string()])));
        assert!(artist_page(AR) && artist_page(&format!("{AR}?si=x")) && !artist_page(&disco) && !artist_page("https://x/artist/"));
    }

    #[test]
    fn same_title_other_song_first() {
        let links = [l("Song", AL), l("Nobody", AR), l("Song", AL), l("Yeat", AR)];
        assert_eq!(find(&links, "Song", "Yeat", None), Some((2, vec!["Yeat".to_string()])));
    }

    #[test]
    fn joins() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(join(&v(&[])), "");
        assert_eq!(join(&v(&["A"])), "A");
        assert_eq!(join(&v(&["A", "B"])), "A & B");
        assert_eq!(join(&v(&["A", "B", "C"])), "A, B & C");
    }
}

#[cfg(test)]
mod live {
    /// cargo test --lib artists::live -- --ignored --nocapture (Spotify running)
    #[test]
    #[ignore]
    fn spotify_now() {
        use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager as Manager;
        unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
        let mgr = Manager::RequestAsync().unwrap().join().unwrap();
        let ss = mgr.GetSessions().unwrap();
        let s = (0..ss.Size().unwrap()).map(|i| ss.GetAt(i).unwrap())
            .find(|s| s.SourceAppUserModelId().unwrap().to_string().to_lowercase().contains("spotify")).expect("no Spotify session");
        let p = s.TryGetMediaPropertiesAsync().unwrap().join().unwrap();
        let (t, a) = (p.Title().unwrap().to_string(), p.Artist().unwrap().to_string());
        println!("smtc: {t} / {a} (track number {})", p.TrackNumber().unwrap());
        let mut x = super::Artists::new();
        let t0 = std::time::Instant::now();
        println!("local_bar: {:?} in {} ms", x.local_bar(&t), t0.elapsed().as_millis());
        for n in 0..3 {
            let t0 = std::time::Instant::now();
            let r = x.read(&t, &a, &p.AlbumTitle().unwrap().to_string());
            println!("read {n}: {:?} in {} ms (bar cached: {})", r, t0.elapsed().as_millis(), x.bar.is_some());
        }
    }
}
