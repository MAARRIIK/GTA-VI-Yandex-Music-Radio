use windows::Media::Control::GlobalSystemMediaTransportControlsSession as Session;

pub const STATION: &str = "Yandex Music";

pub fn is_executable(name: &[u16]) -> bool {
    let name = String::from_utf16_lossy(name).to_lowercase();
    matches!(name.as_str(), "яндекс музыка.exe" | "yandexmusic.exe" | "yandex music.exe")
}

fn is_app_id(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    id == "ru.yandex.desktop.music" || id == "a025c540.yandex.music_vfvw9svesycw6!app"
}

pub fn is_session(session: &Session) -> bool {
    session
        .SourceAppUserModelId()
        .is_ok_and(|id| is_app_id(&id.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires Yandex Music playing in the same Windows session"]
    fn desktop_session_exposes_media_commands() {
        use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager as Manager;

        let manager = Manager::RequestAsync().unwrap().join().unwrap();
        let sessions = manager.GetSessions().unwrap();
        let mut found = false;
        for index in 0..sessions.Size().unwrap() {
            let session = sessions.GetAt(index).unwrap();
            if !is_session(&session) {
                continue;
            }
            found = true;
            let controls = session.GetPlaybackInfo().unwrap().Controls().unwrap();
            let next = controls.IsNextEnabled().unwrap();
            let previous = controls.IsPreviousEnabled().unwrap();
            println!("Yandex media controls: next={next}, previous={previous}");
            assert!(next, "Yandex does not currently expose the next-track command");
        }
        assert!(found, "Play a song in Yandex Music before running this check");
    }

    #[test]
    fn finds_yandex_music_and_leaves_other_players_alone() {
        assert!(is_executable(&"Яндекс Музыка.exe".encode_utf16().collect::<Vec<_>>()));
        assert!(!is_executable(&"Yandex.exe".encode_utf16().collect::<Vec<_>>()));
        assert!(is_app_id("ru.yandex.desktop.music"));
        assert!(is_app_id("A025C540.Yandex.Music_vfvw9svesycw6!App"));
        assert!(!is_app_id("Spotify.exe"));
    }
}