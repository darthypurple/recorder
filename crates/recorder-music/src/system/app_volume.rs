//! Per-app volume on Windows. Media sessions (SMTC) have no volume control,
//! so this finds the player's audio sessions in the Windows volume mixer
//! (default output device) by process name and reads or sets their volume.

use windows::core::{Interface, PWSTR};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{
    eMultimedia, eRender, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator,
    ISimpleAudioVolume, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// "Spotify.exe" / "SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify" -> "spotify".
fn app_key(aumid: &str) -> String {
    let s = aumid.rsplit('!').next().unwrap_or(aumid).to_ascii_lowercase();
    s.strip_suffix(".exe").unwrap_or(&s).to_string()
}

/// Lower-case file stem of a process's executable, e.g. "spotify".
fn exe_stem(pid: u32) -> Option<String> {
    // SAFETY: plain Win32 calls; the handle is closed before returning and the
    // buffer outlives the call that fills it.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        ok.ok()?;
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let file = path.rsplit(['\\', '/']).next()?.to_ascii_lowercase();
        Some(file.strip_suffix(".exe").unwrap_or(&file).to_string())
    }
}

fn matches(key: &str, stem: &str) -> bool {
    stem == key || (stem.len() >= 4 && key.contains(stem))
}

/// Volume controls of every audio session that belongs to the player `aumid`.
fn sessions_for(aumid: &str) -> windows::core::Result<Vec<ISimpleAudioVolume>> {
    let key = app_key(aumid);
    // SAFETY: COM calls on this thread; COM is initialised (MTA) first, and an
    // "already initialised" result is harmless.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = devices.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
        let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
        let list = manager.GetSessionEnumerator()?;
        let mut out = Vec::new();
        for i in 0..list.GetCount()? {
            let Ok(ctl) = list.GetSession(i) else { continue };
            let Ok(ctl2) = ctl.cast::<IAudioSessionControl2>() else { continue };
            let Ok(pid) = ctl2.GetProcessId() else { continue };
            if pid == 0 {
                continue;
            }
            if exe_stem(pid).is_some_and(|s| matches(&key, &s)) {
                if let Ok(v) = ctl.cast::<ISimpleAudioVolume>() {
                    out.push(v);
                }
            }
        }
        Ok(out)
    }
}

/// The player's volume (0..=1), or None if it has no audio session.
pub fn get(aumid: &str) -> Option<f32> {
    let sessions = sessions_for(aumid).ok()?;
    sessions
        .iter()
        // SAFETY: valid COM interface from the enumerator above.
        .filter_map(|v| unsafe { v.GetMasterVolume() }.ok())
        .reduce(f32::max)
}

/// Sets the volume of all the player's audio sessions.
pub fn set(aumid: &str, volume: f32) -> anyhow::Result<()> {
    let sessions = sessions_for(aumid)?;
    if sessions.is_empty() {
        anyhow::bail!("no audio from {} to change the volume of", app_key(aumid));
    }
    for v in sessions {
        // SAFETY: valid COM interface; a null event context is allowed.
        unsafe { v.SetMasterVolume(volume.clamp(0.0, 1.0), std::ptr::null())? };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_players_to_processes() {
        assert_eq!(app_key("Spotify.exe"), "spotify");
        assert!(matches(&app_key("Spotify.exe"), "spotify"));
        assert!(matches(&app_key("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"), "spotify"));
        assert!(matches(&app_key("Chrome"), "chrome"));
        assert!(!matches(&app_key("Spotify.exe"), "chrome"));
    }
}
