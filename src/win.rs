//! The few Windows calls the app needs: Credential Manager, the Run key, drive letters, jobs.

use std::ffi::c_void;
use std::io::{Error, Result};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::Child;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NOT_FOUND, FILETIME, SYSTEMTIME,
};
use windows_sys::Win32::Security::Credentials::*;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};
use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToFileTime};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn win32(code: u32) -> Result<()> {
    if code == 0 { Ok(()) } else { Err(Error::from_raw_os_error(code as i32)) }
}

/// 256 random bits as hex.
pub fn random_hex() -> String {
    let mut bytes = [0u8; 32];
    let status = unsafe {
        BCryptGenRandom(null_mut(), bytes.as_mut_ptr(), 32, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
    };
    assert_eq!(status, 0, "the system random generator failed");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn read_secret(target: &str) -> Result<Option<String>> {
    let target = wide(target);
    let mut cred: *mut CREDENTIALW = null_mut();
    if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred) } == 0 {
        let error = Error::last_os_error();
        return match error.raw_os_error() {
            Some(code) if code as u32 == ERROR_NOT_FOUND => Ok(None),
            _ => Err(error),
        };
    }
    let secret = unsafe {
        let c = &*cred;
        let blob = if c.CredentialBlobSize == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize)
        };
        let text = String::from_utf8_lossy(blob).into_owned();
        CredFree(cred as *const c_void);
        text
    };
    Ok(Some(secret))
}

pub fn write_secret(target: &str, secret: &str) -> Result<()> {
    let mut target = wide(target);
    let mut blob = secret.as_bytes().to_vec();
    let mut cred: CREDENTIALW = unsafe { std::mem::zeroed() };
    cred.Type = CRED_TYPE_GENERIC;
    cred.TargetName = target.as_mut_ptr();
    cred.CredentialBlobSize = blob.len() as u32;
    cred.CredentialBlob = blob.as_mut_ptr();
    cred.Persist = CRED_PERSIST_LOCAL_MACHINE;
    if unsafe { CredWriteW(&cred, 0) } == 0 { Err(Error::last_os_error()) } else { Ok(()) }
}

pub fn delete_secret(target: &str) -> Result<()> {
    if unsafe { CredDeleteW(wide(target).as_ptr(), CRED_TYPE_GENERIC, 0) } != 0 {
        return Ok(());
    }
    let error = Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) { Ok(()) } else { Err(error) }
}

/// Whether the user's Run key starts `name` at login.
pub fn autostart(name: &str) -> bool {
    let (key, name) = (wide(RUN_KEY), wide(name));
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            null_mut(),
        ) == 0
    }
}

/// Runs `command` at login, or stops doing so with `None`.
pub fn set_autostart(name: &str, command: Option<&str>) -> Result<()> {
    let (key, name) = (wide(RUN_KEY), wide(name));
    let code = match command {
        Some(command) => {
            let value = wide(command);
            unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    name.as_ptr(),
                    REG_SZ,
                    value.as_ptr() as *const c_void,
                    (value.len() * 2) as u32,
                )
            }
        }
        None => match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) } {
            ERROR_FILE_NOT_FOUND => 0,
            code => code,
        },
    };
    win32(code)
}

/// Asks the drive table only, so a drive that hangs cannot block the caller.
pub fn drive_exists(letter: char) -> bool {
    let bit = letter as u32 - 'A' as u32;
    let drives = unsafe { GetLogicalDrives() };
    drives & (1 << bit) != 0
}

/// A job that kills its process when dropped, also when this process crashes.
pub struct Job(#[allow(dead_code)] OwnedHandle);

impl Job {
    pub fn holding(child: &Child) -> Result<Job> {
        unsafe {
            let handle = CreateJobObjectW(null(), null());
            if handle.is_null() {
                return Err(Error::last_os_error());
            }
            let job = Job(OwnedHandle::from_raw_handle(handle));
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                size_of_val(&info) as u32,
            ) == 0
                || AssignProcessToJobObject(handle, child.as_raw_handle()) == 0
            {
                return Err(Error::last_os_error());
            }
            Ok(job)
        }
    }
}

pub fn clock() -> String {
    let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut t) };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

/// The local date some days ago, as year-month-day, and its weekday counted from Sunday.
pub fn date(days_ago: u32) -> (String, u32) {
    const DAY: u64 = 24 * 60 * 60 * 10_000_000;
    let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut f: FILETIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut t) };
    unsafe { SystemTimeToFileTime(&t, &mut f) };
    let ticks = (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    let ticks = ticks - u64::from(days_ago) * DAY;
    f = FILETIME { dwHighDateTime: (ticks >> 32) as u32, dwLowDateTime: ticks as u32 };
    unsafe { FileTimeToSystemTime(&f, &mut t) };
    (format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay), t.wDayOfWeek.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_go_back_one_day_at_a_time() {
        assert_eq!(date(0).0, clock()[..10]);
        for ago in 0..800 {
            let ((later, weekday), (earlier, before)) = (date(ago), date(ago + 1));
            assert!(earlier < later && (before + 1) % 7 == weekday, "{earlier} {later}");
        }
    }

    #[test]
    fn secrets_and_autostart_round_trip() {
        let name = format!("GDrive2Drive-test-{}", std::process::id());
        assert_eq!(read_secret(&name).unwrap(), None);
        write_secret(&name, "s3cret").unwrap();
        assert_eq!(read_secret(&name).unwrap().as_deref(), Some("s3cret"));
        delete_secret(&name).unwrap();
        delete_secret(&name).unwrap();
        assert_eq!(read_secret(&name).unwrap(), None);

        set_autostart(&name, Some("\"C:\\no such.exe\" --background")).unwrap();
        assert!(autostart(&name));
        set_autostart(&name, None).unwrap();
        set_autostart(&name, None).unwrap();
        assert!(!autostart(&name));

        assert!(drive_exists('C'));
        assert_ne!(random_hex(), random_hex());
    }
}
