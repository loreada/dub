//! Audio: device enumeration, master volume, per-app session volume, peak meter.
//! This is the Core Audio side of Game Bar's audio settings.
use windows::Win32::Foundation::ERROR_NOT_FOUND;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eRender, eMultimedia, DEVICE_STATE_ACTIVE, IAudioSessionControl,
    IAudioSessionControl2, IAudioSessionEnumerator, IAudioSessionManager2, IMMDevice,
    IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator,
};
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::System::Com::{CLSCTX_ALL, STGM_READ, CoCreateInstance};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::core::Interface;
use crate::wasapi::pwstr_to_string;

fn enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    crate::record::com_init_mt();
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

/// Friendly name of a device via its property store.
unsafe fn friendly_name(device: &IMMDevice) -> String {
    unsafe {
        if let Ok(store) = device.OpenPropertyStore(STGM_READ) {
            if let Ok(pv) = store.GetValue(&PKEY_Device_FriendlyName) {
                if let Ok(s) = PropVariantToStringAlloc(&pv) {
                    return pwstr_to_string(s);
                }
            }
        }
        String::new()
    }
}

pub fn list_devices() -> windows::core::Result<()> {
    let en = enumerator()?;
    let collection = unsafe { en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }?;
    let count = unsafe { collection.GetCount() }?;
    println!("{:<4} {:<38} FRIENDLY NAME", "#", "DEVICE");
    for i in 0..count {
        let device: IMMDevice = unsafe { collection.Item(i)? };
        let id_str = unsafe { pwstr_to_string(device.GetId()?) };
        let name = crate::winlist::plain(&unsafe { friendly_name(&device) });
        println!("{:<4} {:<38} {}", i, truncate(&id_str, 38), name);
    }
    Ok(())
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        // Keep n-1 whole characters, then an ellipsis, so the result is n chars wide.
        // Counting chars (not bytes) keeps us on char boundaries for accents/emoji.
        let head: String = s.chars().take(n.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

/// The default render endpoint.
fn default_endpoint() -> windows::core::Result<IMMDevice> {
    let en = enumerator()?;
    unsafe { en.GetDefaultAudioEndpoint(eRender, eMultimedia) }
}

fn endpoint_volume(device: &IMMDevice) -> windows::core::Result<IAudioEndpointVolume> {
    unsafe { device.Activate(CLSCTX_ALL, None) }
}

pub fn set_volume(percent: f32) -> windows::core::Result<()> {
    let device = default_endpoint()?;
    let vol = endpoint_volume(&device)?;
    let scalar = (percent / 100.0).clamp(0.0, 1.0);
    unsafe { vol.SetMasterVolumeLevelScalar(scalar, std::ptr::null()) }?;
    println!("master volume -> {:.0}%", percent);
    Ok(())
}

pub fn set_mute(mute: bool) -> windows::core::Result<()> {
    let device = default_endpoint()?;
    let vol = endpoint_volume(&device)?;
    unsafe { vol.SetMute(mute, std::ptr::null()) }?;
    println!("master {}", if mute { "muted" } else { "unmuted" });
    Ok(())
}

/// Render a peak meter bar: `width` cells, the first `peak * width` filled with blocks,
/// the rest spaces. Kept separate so it can be unit-tested.
fn meter_bar(peak: f32, width: usize) -> String {
    let bars = (peak.clamp(0.0, 1.0) * width as f32) as usize;
    let mut s = String::with_capacity(width);
    for i in 0..width {
        s.push(if i < bars { '█' } else { ' ' });
    }
    s
}

pub fn meter() -> windows::core::Result<()> {
    let device = default_endpoint()?;
    let meter: IAudioMeterInformation = unsafe { device.Activate(CLSCTX_ALL, None) }?;
    println!("peak meter (Ctrl+C to stop):");
    loop {
        let peak = unsafe { meter.GetPeakValue()? };
        let bar = meter_bar(peak, 40);
        print!("\r  [{bar}]{:>4.0}%", peak * 100.0);
        std::io::Write::flush(&mut std::io::stdout()).ok();
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// The name to show for a session. Windows gives most programs no display name, so fall back to the
/// program's file name; the system session (pid 0) is "System sounds"; a process that cannot be
/// asked is "(unknown)".
fn choose_name(display: &str, pid: u32, process: Option<String>) -> String {
    if pid == 0 {
        "System sounds".to_string()
    } else if !display.is_empty() && !display.starts_with('@') {
        display.to_string()
    } else {
        process.unwrap_or_else(|| "(unknown)".to_string())
    }
}

/// The name of a session, choosing between its display name, its process's file name, "System
/// sounds" and "(unknown)" as `choose_name` decides.
fn session_name(sc: &IAudioSessionControl, pid: u32) -> String {
    let display = unsafe { sc.GetDisplayName() }
        .map(|s| unsafe { pwstr_to_string(s) })
        .unwrap_or_default();
    // Only ask the process when Windows gave no usable display name. A name starting with '@' is a
    // Windows resource string, not a real one.
    let process = if display.is_empty() || display.starts_with('@') {
        crate::winlist::process_file_name(pid)
    } else {
        None
    };
    crate::winlist::plain(&choose_name(&display, pid, process))
}

/// The process a session belongs to.
fn session_pid(sc: &IAudioSessionControl) -> windows::core::Result<u32> {
    unsafe { sc.cast::<IAudioSessionControl2>()?.GetProcessId() }
}

/// The sessions of one device, and their manager, which the caller keeps while it uses them.
fn device_sessions(device: &IMMDevice) -> windows::core::Result<(IAudioSessionManager2, IAudioSessionEnumerator)> {
    let mgr: IAudioSessionManager2 = unsafe { device.Activate(CLSCTX_ALL, None) }?;
    let sessions = unsafe { mgr.GetSessionEnumerator() }?;
    Ok((mgr, sessions))
}

/// Enumerate active audio sessions (per-app volume targets).
pub fn list_sessions() -> windows::core::Result<()> {
    let device = default_endpoint()?;
    let (_mgr, sessions) = device_sessions(&device)?;
    let count = unsafe { sessions.GetCount() }?;
    println!("{:<4} {:<8} {:<32} STATE", "#", "PID", "NAME");
    for i in 0..count {
        let sc = unsafe { sessions.GetSession(i) }?;
        let pid = session_pid(&sc)?;
        let name = session_name(&sc, pid);
        let state = unsafe { sc.GetState()? };
        let state_str = if state.0 == 1 { "active" } else { "inactive" };
        println!("{:<4} {:<8} {:<32} {}", i, pid, truncate(&name, 32), state_str);
    }
    Ok(())
}

/// Set volume for a specific app session (by index from `sessions`).
pub fn set_app_volume(index: i32, percent: f32) -> windows::core::Result<()> {
    let device = default_endpoint()?;
    let (_mgr, sessions) = device_sessions(&device)?;
    let count = unsafe { sessions.GetCount() }?;
    if index < 0 || index >= count {
        return Err(ERROR_NOT_FOUND.into());
    }
    let sc: IAudioSessionControl = unsafe { sessions.GetSession(index) }?;
    let sav: ISimpleAudioVolume = sc.cast()?;
    let scalar = (percent / 100.0).clamp(0.0, 1.0);
    unsafe { sav.SetMasterVolume(scalar, std::ptr::null()) }?;
    // A session whose process id cannot be read is not the system session; it is unknown.
    let name = session_pid(&sc).map_or_else(|_| "(unknown)".to_string(), |p| session_name(&sc, p));
    println!("app [{}] {} volume -> {:.0}%", index, name, percent);
    Ok(())
}

/// One row of the audio section: a program, its volume 0 to 100, whether it is muted,
/// and the process ids whose sessions it stands for. An empty `pids` is `All sound`,
/// the default device itself.
pub struct Row {
    pub name: String,
    pub volume: i32,
    pub muted: bool,
    pub pids: Vec<u32>,
}

/// One session as gathered from a device, before grouping. `state` is the
/// AudioSessionState: 0 inactive, 1 active, 2 expired.
struct Session {
    name: String,
    pid: u32,
    volume: i32,
    muted: bool,
    state: u32,
}

/// A scalar 0..1 as a whole percent, 0 to 100.
fn percent(scalar: f32) -> i32 {
    (scalar.clamp(0.0, 1.0) * 100.0).round() as i32
}

/// One session as the mixer needs it.
fn read_session(sc: &IAudioSessionControl, pid: u32) -> windows::core::Result<Session> {
    let name = session_name(sc, pid);
    let state = unsafe { sc.GetState()? }.0 as u32;
    // A session that has no simple volume of its own counts as full and not muted.
    let (volume, muted) = match sc.cast::<ISimpleAudioVolume>() {
        Ok(v) => (
            percent(unsafe { v.GetMasterVolume()? }),
            unsafe { v.GetMute()? }.as_bool(),
        ),
        Err(_) => (100, false),
    };
    Ok(Session {
        name,
        pid,
        volume,
        muted,
        state,
    })
}

/// Hands every session of every active render device to `f`, with its process id. A device or a
/// session that cannot be read is skipped on its own: a program that closes just then must not
/// take the others with it.
fn for_each_session(mut f: impl FnMut(&IAudioSessionControl, u32)) -> windows::core::Result<()> {
    let en = enumerator()?;
    let collection = unsafe { en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }?;
    for i in 0..unsafe { collection.GetCount() }? {
        let Ok(device) = (unsafe { collection.Item(i) }) else { continue };
        let Ok((_mgr, sessions)) = device_sessions(&device) else { continue };
        for j in 0..unsafe { sessions.GetCount() }.unwrap_or(0) {
            let Ok(sc) = (unsafe { sessions.GetSession(j) }) else { continue };
            // Skipped, not made System sounds, whose process id is 0.
            let Ok(pid) = session_pid(&sc) else { continue };
            f(&sc, pid);
        }
    }
    Ok(())
}

/// Fold sessions into rows without any Windows calls: sessions of the same name become
/// one row with all their pids (the first session gives the volume and the mute),
/// expired sessions are left out, programs come by name and `System sounds` is last.
fn group(sessions: Vec<Session>) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    for s in sessions {
        if s.state == 2 {
            continue;
        }
        match rows.iter_mut().find(|r| r.name == s.name) {
            Some(row) => {
                if !row.pids.contains(&s.pid) {
                    row.pids.push(s.pid);
                }
            }
            None => rows.push(Row {
                name: s.name,
                volume: s.volume,
                muted: s.muted,
                pids: vec![s.pid],
            }),
        }
    }
    rows.sort_by_key(|a| a.name.to_lowercase());
    // System sounds is not a program to sort among; it goes last whatever its name does.
    if let Some(i) = rows.iter().position(|r| r.name == "System sounds") {
        let sys = rows.remove(i);
        rows.push(sys);
    }
    rows
}

/// The rows of the audio section: `All sound` from the default device, then one row per
/// program, from the sessions of every active render device. A device that cannot be
/// opened is skipped.
pub fn mixer() -> windows::core::Result<Vec<Row>> {
    let device = default_endpoint()?;
    let vol = endpoint_volume(&device)?;
    let mut rows = vec![Row {
        name: "All sound".to_string(),
        volume: percent(unsafe { vol.GetMasterVolumeLevelScalar()? }),
        muted: unsafe { vol.GetMute()? }.as_bool(),
        pids: Vec::new(),
    }];

    let mut sessions = Vec::new();
    for_each_session(|sc, pid| {
        if let Ok(s) = read_session(sc, pid) {
            sessions.push(s);
        }
    })?;
    rows.extend(group(sessions));
    Ok(rows)
}

/// Set a row's volume and/or mute, each only when it is `Some`. `All sound` (empty
/// `pids`) is the default device's endpoint volume; every other row is its sessions,
/// found by process id on every active device - never by index, which shifts when a
/// program starts or ends.
pub fn set_row(row: &Row, volume: Option<i32>, muted: Option<bool>) -> windows::core::Result<()> {
    let scalar = volume.map(|v| (v.clamp(0, 100) as f32) / 100.0);
    if row.pids.is_empty() {
        let device = default_endpoint()?;
        let vol = endpoint_volume(&device)?;
        if let Some(s) = scalar {
            unsafe { vol.SetMasterVolumeLevelScalar(s, std::ptr::null()) }?;
        }
        if let Some(m) = muted {
            unsafe { vol.SetMute(m, std::ptr::null()) }?;
        }
        return Ok(());
    }
    for_each_session(|sc, pid| {
        if !row.pids.contains(&pid) {
            return;
        }
        let Ok(vol) = sc.cast::<ISimpleAudioVolume>() else { return };
        if let Some(s) = scalar {
            let _ = unsafe { vol.SetMasterVolume(s, std::ptr::null()) };
        }
        if let Some(m) = muted {
            let _ = unsafe { vol.SetMute(m, std::ptr::null()) };
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_counts_characters_not_bytes() {
        // "Pokémon" is 7 chars but 8 bytes; cutting at 5 lands mid-é if we count bytes.
        assert_eq!(truncate("Pokémon", 5), "Poké…");
        assert_eq!(truncate("Pokémon", 4), "Pok…");
        // An emoji is 4 bytes; cutting inside it must not panic either.
        assert_eq!(truncate("🎮play", 2), "🎮…");
        assert_eq!(truncate("hi", 10), "hi");
    }

    #[test]
    fn meter_bar_fills_proportionally() {
        assert_eq!(meter_bar(0.0, 4), "    ");
        assert_eq!(meter_bar(0.5, 4), "██  ");
        assert_eq!(meter_bar(1.0, 4), "████");
    }

    #[test]
    fn one_row_per_program() {
        let sessions = vec![
            // Two sessions of one name, as two devices or two instances give them.
            Session { name: "chrome.exe".into(), pid: 11, volume: 40, muted: false, state: 1 },
            Session { name: "chrome.exe".into(), pid: 22, volume: 80, muted: true, state: 1 },
            Session { name: "zed.exe".into(), pid: 33, volume: 60, muted: false, state: 1 },
            // Expired sessions are left out.
            Session { name: "old.exe".into(), pid: 44, volume: 50, muted: false, state: 2 },
            // System sounds goes last, whatever its name sorts as.
            Session { name: "System sounds".into(), pid: 0, volume: 90, muted: false, state: 1 },
        ];
        let rows = group(sessions);
        assert_eq!(rows.len(), 3);
        // The two chrome sessions are one row with both pids; the first gives volume and mute.
        assert_eq!(rows[0].name, "chrome.exe");
        assert_eq!(rows[0].pids, vec![11, 22]);
        assert_eq!(rows[0].volume, 40);
        assert!(!rows[0].muted);
        // Programs come by name, and the expired one is gone.
        assert_eq!(rows[1].name, "zed.exe");
        assert!(rows.iter().all(|r| r.name != "old.exe"));
        assert_eq!(rows[2].name, "System sounds");
    }

    #[test]
    fn the_session_name_choice() {
        // A real display name is used as it is.
        assert_eq!(choose_name("Steam", 1234, None), "Steam");
        // No display name: the program's file name.
        assert_eq!(choose_name("", 1234, Some("steam.exe".into())), "steam.exe");
        // A resource-string display name is not a real name, so the file name is used.
        assert_eq!(
            choose_name("@%SystemRoot%\\System32\\x.dll,-101", 1234, Some("steam.exe".into())),
            "steam.exe"
        );
        // Process id 0 is the system session.
        assert_eq!(choose_name("@%SystemRoot%\\x.dll,-101", 0, None), "System sounds");
        // A process that cannot be asked.
        assert_eq!(choose_name("", 1234, None), "(unknown)");
    }
}

#[cfg(test)]
mod smoke {
    use super::*;
    #[test]
    fn mixer_reads_the_real_devices() {
        let rows = mixer().expect("mixer");
        assert_eq!(rows[0].name, "All sound");
        assert!((0..=100).contains(&rows[0].volume));
        for r in &rows {
            println!("{:<30} {:>3}% {}", r.name, r.volume, if r.muted { "muted" } else { "" });
        }
    }
}
