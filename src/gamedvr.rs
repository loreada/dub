//! Game DVR settings - the registry surface the Game Bar settings widget reads/writes.
//! These are the same keys Win+G toggles (background recording, clip buffer, bitrate...).
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_INVALID_DATATYPE, ERROR_MORE_DATA, WIN32_ERROR,
};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD, REG_QWORD, REG_VALUE_TYPE, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
    RegSetValueExW, RRF_RT_ANY, RRF_RT_REG_SZ,
};
use windows::core::{PCWSTR, PWSTR};

const GAME_DVR: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\GameDVR";
// GameDVR_Enabled lives directly under GameConfigStore, not under a further GameDVR key.
const GAME_CONFIG: &str = "System\\GameConfigStore";

/// Known DWORD values, in display order.
const GAME_DVR_KEYS: &[(&str, &str)] = &[
    ("AppCaptureEnabled", "Game DVR / background recording master (this key)"),
    ("AudioCaptureEnabled", "Capture game audio"),
    ("MicrophoneCaptureEnabled", "Capture microphone"),
    ("HistoricalCaptureEnabled", "Rolling clip buffer (Win+Alt+G)"),
    ("HistoricalBufferLength", "Clip buffer length, seconds"),
    ("CursorCaptureEnabled", "Capture the mouse cursor"),
    ("CustomVideoEncodingBitrate", "Custom video bitrate (bps, 0 = auto)"),
    ("CustomVideoEncodingWidth", "Custom capture width (0 = native)"),
    ("CustomVideoEncodingHeight", "Custom capture height (0 = native)"),
    ("VideoEncodingBitrateMode", "Bitrate mode (0 = display, 1 = custom)"),
    ("AudioEncodingBitrate", "Audio bitrate (bps)"),
    ("SystemAudioGain", "System audio gain (dB x100)"),
];

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn win32_err(err: windows::Win32::Foundation::WIN32_ERROR) -> windows::core::Error {
    // The registry calls hand back their own WIN32_ERROR; use it instead of GetLastError.
    windows::core::Error::from_hresult(windows::core::HRESULT::from_win32(err.0))
}

/// Read a value that is a DWORD or a QWORD, returning the number and its registry type. A missing
/// value is `ERROR_FILE_NOT_FOUND`; any other failure comes back as its own error, so a caller can
/// tell "not there" from "broken".
fn read_value(subkey: &str, name: &str) -> Result<(u64, REG_VALUE_TYPE), WIN32_ERROR> {
    let sub = wide(subkey);
    let val = wide(name);
    let mut data = [0u8; 8];
    let mut size = 8u32;
    let mut vtype = REG_VALUE_TYPE(0);
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            PCWSTR(val.as_ptr()),
            RRF_RT_ANY,
            Some(&mut vtype as *mut REG_VALUE_TYPE),
            Some(&mut data as *mut u8 as *mut core::ffi::c_void),
            Some(&mut size),
        )
    };
    if err.0 != 0 {
        // A DWORD or a QWORD always fits in the 8-byte buffer, so a longer value is never one of
        // them; report it as the wrong datatype rather than "more data is available".
        if err.0 == ERROR_MORE_DATA.0 {
            return Err(ERROR_INVALID_DATATYPE);
        }
        return Err(err);
    }
    let v = match vtype.0 {
        4 => u64::from(u32::from_le_bytes(data[..4].try_into().unwrap())),
        11 => u64::from_le_bytes(data),
        _ => return Err(ERROR_INVALID_DATATYPE),
    };
    Ok((v, vtype))
}

/// The programs Windows (its Game Bar) keeps as games on this PC, as full paths. Empty when the list
/// cannot be read.
pub fn known_games() -> Vec<String> {
    const LIST: &str = "System\\GameConfigStore\\Children";
    let mut games = Vec::new();
    let mut key = windows::Win32::System::Registry::HKEY(std::ptr::null_mut());
    let sub = wide(LIST);
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(sub.as_ptr()), None, KEY_READ, &mut key) }.0 != 0 {
        return games;
    }
    let value = wide("MatchedExeFullPath");
    for i in 0.. {
        let mut name = [0u16; 256];
        let mut len = name.len() as u32;
        let next = unsafe {
            RegEnumKeyExW(key, i, Some(PWSTR(name.as_mut_ptr())), &mut len, None, None, None, None)
        };
        if next.0 != 0 {
            break;
        }
        let mut path = [0u16; 1024];
        let mut size = std::mem::size_of_val(&path) as u32;
        // Most entries are not of a program on this PC and have no path.
        let read = unsafe {
            RegGetValueW(
                key,
                PCWSTR(name.as_ptr()),
                PCWSTR(value.as_ptr()),
                RRF_RT_REG_SZ,
                None,
                Some(path.as_mut_ptr() as *mut core::ffi::c_void),
                Some(&mut size),
            )
        };
        if read.0 == 0 {
            let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
            games.push(String::from_utf16_lossy(&path[..end]));
        }
    }
    let _ = unsafe { windows::Win32::System::Registry::RegCloseKey(key) };
    games
}

/// Write a value as the given registry type.
fn set_typed(
    subkey: &str,
    name: &str,
    bytes: &[u8],
    vtype: REG_VALUE_TYPE,
) -> windows::core::Result<()> {
    let sub = wide(subkey);
    let val = wide(name);
    let mut key = windows::Win32::System::Registry::HKEY(std::ptr::null_mut());
    let err = unsafe {
        RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(sub.as_ptr()), None, KEY_WRITE, &mut key)
    };
    if err.0 != 0 {
        return Err(win32_err(err));
    }
    let err = unsafe { RegSetValueExW(key, PCWSTR(val.as_ptr()), None, vtype, Some(bytes)) };
    let _ = unsafe { windows::Win32::System::Registry::RegCloseKey(key) };
    if err.0 == 0 {
        Ok(())
    } else {
        Err(win32_err(err))
    }
}

/// Dump every known Game DVR setting.
pub fn show() {
    println!("HKCU\\{} ", GAME_DVR);
    for (name, desc) in GAME_DVR_KEYS {
        print_value(GAME_DVR, name, desc);
    }
    println!("\nHKCU\\{} ", GAME_CONFIG);
    print_value(GAME_CONFIG, "GameDVR_Enabled", "Game DVR master toggle");
}

fn print_value(subkey: &str, name: &str, desc: &str) {
    match read_value(subkey, name) {
        Ok((v, _)) => println!("  {:<28} = {:<12} {}", name, v, desc),
        Err(e) if e.0 == ERROR_FILE_NOT_FOUND.0 => {
            println!("  {:<28} = (unset)   {}", name, desc)
        }
        Err(e) => println!("  {:<28} = error: {}", name, win32_err(e)),
    }
}

/// Read one setting from either key. `Ok(None)` means it is not set; any other failure is returned
/// as an error, so the caller never mistakes a broken read for an unset value.
pub fn get(name: &str) -> Result<Option<u64>, windows::core::Error> {
    for subkey in [GAME_DVR, GAME_CONFIG] {
        match read_value(subkey, name) {
            Ok((v, _)) => return Ok(Some(v)),
            Err(e) if e.0 == ERROR_FILE_NOT_FOUND.0 => continue,
            Err(e) => return Err(win32_err(e)),
        }
    }
    Ok(None)
}

/// Write a value, keeping the registry type it already has. A value that is not there yet is written
/// as a DWORD; a value that is neither a DWORD nor a QWORD is an error and nothing is written.
pub fn set(name: &str, value: u32) -> windows::core::Result<()> {
    // GameDVR_Enabled lives under GameConfigStore, everything else under GameDVR.
    let subkey = if name == "GameDVR_Enabled" { GAME_CONFIG } else { GAME_DVR };
    set_keep_type(subkey, name, value)
}

fn set_keep_type(subkey: &str, name: &str, value: u32) -> windows::core::Result<()> {
    match read_value(subkey, name) {
        Ok((_, vtype)) => match vtype.0 {
            4 => set_typed(subkey, name, &value.to_le_bytes(), REG_DWORD),
            11 => set_typed(subkey, name, &(value as u64).to_le_bytes(), REG_QWORD),
            _ => Err(win32_err(ERROR_INVALID_DATATYPE)),
        },
        Err(e) if e.0 == ERROR_FILE_NOT_FOUND.0 => {
            set_typed(subkey, name, &value.to_le_bytes(), REG_DWORD)
        }
        Err(e) => Err(win32_err(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Registry::{
        RegCreateKeyExW, RegDeleteTreeW, KEY_ALL_ACCESS, REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    fn create_key(subkey: &str) {
        let sub = wide(subkey);
        let mut key = windows::Win32::System::Registry::HKEY(std::ptr::null_mut());
        let err = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(sub.as_ptr()),
                None,
                PCWSTR(std::ptr::null()),
                REG_OPTION_NON_VOLATILE,
                KEY_ALL_ACCESS,
                None,
                &mut key,
                None,
            )
        };
        assert_eq!(err.0, 0, "could not create HKCU\\{} (win32 err {})", subkey, err.0);
        let _ = unsafe { windows::Win32::System::Registry::RegCloseKey(key) };
    }

    fn remove_key(subkey: &str) {
        let sub = wide(subkey);
        let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(sub.as_ptr())) };
    }

    /// A test key that is removed when the test ends, even if the test panics partway.
    struct TestKey(&'static str);
    impl TestKey {
        fn new(subkey: &'static str) -> Self {
            create_key(subkey);
            TestKey(subkey)
        }
    }
    impl Drop for TestKey {
        fn drop(&mut self) {
            remove_key(self.0);
        }
    }

    /// A DWORD and a QWORD are both read back as their number, and a value that is not there comes
    /// back as ERROR_FILE_NOT_FOUND rather than being confused with some other failure.
    #[test]
    fn both_types_are_read_and_missing_is_not_found() {
        let key = "Software\\DubTest-read";
        let _guard = TestKey::new(key);
        // Clear the leftover key from the old nested layout.
        remove_key("Software\\DubTest");
        set_typed(key, "Dword", &7u32.to_le_bytes(), REG_DWORD).unwrap();
        set_typed(key, "Qword", &10000u64.to_le_bytes(), REG_QWORD).unwrap();

        let (v, t) = read_value(key, "Dword").unwrap();
        assert_eq!((v, t.0), (7u64, 4u32));
        let (v, t) = read_value(key, "Qword").unwrap();
        assert_eq!((v, t.0), (10000u64, 11u32));
        assert_eq!(read_value(key, "Absent").unwrap_err().0, ERROR_FILE_NOT_FOUND.0);
    }

    /// `set` keeps the type a value already has, writes a value that is not there yet as a DWORD, and
    /// refuses a value that is neither a DWORD nor a QWORD without touching it.
    #[test]
    fn set_keeps_the_existing_type() {
        let key = "Software\\DubTest-set";
        let _guard = TestKey::new(key);
        set_typed(key, "Dword", &1u32.to_le_bytes(), REG_DWORD).unwrap();
        set_typed(key, "Qword", &1u64.to_le_bytes(), REG_QWORD).unwrap();
        let s = wide("hello");
        let sbytes: &[u8] =
            unsafe { std::slice::from_raw_parts(s.as_ptr() as *const u8, s.len() * 2) };
        set_typed(key, "String", sbytes, REG_SZ).unwrap();

        // An existing DWORD stays a DWORD with the new number.
        set_keep_type(key, "Dword", 42).unwrap();
        let (v, t) = read_value(key, "Dword").unwrap();
        assert_eq!((v, t.0), (42u64, 4u32));
        // An existing QWORD stays a QWORD with the new number.
        set_keep_type(key, "Qword", 4_294_967_295).unwrap();
        let (v, t) = read_value(key, "Qword").unwrap();
        assert_eq!((v, t.0), (4_294_967_295u64, 11u32));
        // A value that is not there yet is written as a DWORD.
        set_keep_type(key, "New", 5).unwrap();
        let (v, t) = read_value(key, "New").unwrap();
        assert_eq!((v, t.0), (5u64, 4u32));
        // A value that is neither a DWORD nor a QWORD is an error and is left alone.
        assert!(set_keep_type(key, "String", 3).is_err());
        assert_eq!(read_value(key, "String").unwrap_err().0, ERROR_INVALID_DATATYPE.0);
    }
}
