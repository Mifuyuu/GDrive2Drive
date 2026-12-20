//! The few Windows calls the app needs: Credential Manager, the Run key, drive letters, hashes.

use std::ffi::c_void;
use std::fs::File;
use std::io::{Error, Result};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, PoisonError};

use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NOT_FOUND, FILETIME, LocalFree, SYSTEMTIME,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::Credentials::*;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_HASH_HANDLE, BCRYPT_MD5_ALG_HANDLE, BCRYPT_SHA256_ALG_HANDLE,
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash,
    BCryptGenRandom, BCryptHash, BCryptHashData,
};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetLogicalDrives};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemTimeAsFileTime};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToFileTime};
use windows_sys::Win32::UI::{Shell, WindowsAndMessaging};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

pub fn wide(s: &str) -> Vec<u16> {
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
    hex(&bytes)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The SHA-256 of `data`, which is under 4 GB.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hash = [0u8; 32];
    let status = unsafe {
        let (input, length) = (data.as_ptr(), data.len() as u32);
        BCryptHash(BCRYPT_SHA256_ALG_HANDLE, null(), 0, input, length, hash.as_mut_ptr(), 32)
    };
    assert_eq!(status, 0, "the system hash function failed");
    hash
}

/// An MD5 taken piece by piece: what Google gives to check a file by.
pub struct Md5(BCRYPT_HASH_HANDLE);

impl Md5 {
    pub fn new() -> Md5 {
        let mut hash = null_mut();
        let status = unsafe {
            BCryptCreateHash(BCRYPT_MD5_ALG_HANDLE, &mut hash, null_mut(), 0, null(), 0, 0)
        };
        assert_eq!(status, 0, "the system hash function failed");
        Md5(hash)
    }

    /// `data` is under 4 GB.
    pub fn add(&mut self, data: &[u8]) {
        let status = unsafe { BCryptHashData(self.0, data.as_ptr(), data.len() as u32, 0) };
        assert_eq!(status, 0, "the system hash function failed");
    }

    pub fn finish(self) -> String {
        let mut hash = [0u8; 16];
        let status = unsafe { BCryptFinishHash(self.0, hash.as_mut_ptr(), 16, 0) };
        assert_eq!(status, 0, "the system hash function failed");
        hex(&hash)
    }
}

impl Drop for Md5 {
    fn drop(&mut self) {
        unsafe { BCryptDestroyHash(self.0) };
    }
}

/// Windows loses a change to one entry when another is changed at the same time.
static SECRETS: Mutex<()> = Mutex::new(());

pub fn read_secret(target: &str) -> Result<Option<String>> {
    let _turn = SECRETS.lock().unwrap_or_else(PoisonError::into_inner);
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
    let _turn = SECRETS.lock().unwrap_or_else(PoisonError::into_inner);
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
    let _turn = SECRETS.lock().unwrap_or_else(PoisonError::into_inner);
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
/// Opens a folder, or a page in the browser.
pub fn open(target: &str) {
    let (verb, target) = (wide("open"), wide(target));
    unsafe {
        let (none, shown) = (std::ptr::null(), WindowsAndMessaging::SW_SHOWNORMAL);
        let owner = std::ptr::null_mut();
        Shell::ShellExecuteW(owner, verb.as_ptr(), target.as_ptr(), none, none, shown);
    }
}

pub fn drive_exists(letter: char) -> bool {
    let bit = letter as u32 - 'A' as u32;
    let drives = unsafe { GetLogicalDrives() };
    drives & (1 << bit) != 0
}

/// The time now as Windows keeps it for files: UTC, in steps of 100 ns since 1601.
pub fn now() -> u64 {
    let mut time: FILETIME = unsafe { std::mem::zeroed() };
    unsafe { GetSystemTimeAsFileTime(&mut time) };
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

/// Lets the parts of a file that were never written take no space on the disk.
pub fn make_sparse(file: &File) -> Result<()> {
    let mut returned = 0;
    let done = unsafe {
        let (handle, code) = (file.as_raw_handle(), FSCTL_SET_SPARSE);
        DeviceIoControl(handle, code, null(), 0, null_mut(), 0, &mut returned, null_mut())
    };
    if done == 0 { Err(Error::last_os_error()) } else { Ok(()) }
}

/// The space left for this user on the disk of `folder`.
pub fn disk_free(folder: &Path) -> Result<u64> {
    let folder = wide(&folder.to_string_lossy());
    let mut free = 0;
    let done = unsafe { GetDiskFreeSpaceExW(folder.as_ptr(), &mut free, null_mut(), null_mut()) };
    if done == 0 { Err(Error::last_os_error()) } else { Ok(free) }
}

/// A security descriptor, in one block, that gives a file to the user, the system and the
/// administrators.
pub fn own_security() -> Result<Vec<u8>> {
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(Error::last_os_error());
        }
        let token = OwnedHandle::from_raw_handle(token);
        // Room for the structure and the longest SID, aligned for the pointer in it.
        let mut user = [0u64; 32];
        let (out, mut size) = (user.as_mut_ptr() as *mut c_void, size_of_val(&user) as u32);
        if GetTokenInformation(token.as_raw_handle(), TokenUser, out, size, &mut size) == 0 {
            return Err(Error::last_os_error());
        }
        let mut sid = null_mut();
        if ConvertSidToStringSidW((*(out as *const TOKEN_USER)).User.Sid, &mut sid) == 0 {
            return Err(Error::last_os_error());
        }
        let length = (0..).take_while(|i| *sid.add(*i) != 0).count();
        let user = String::from_utf16_lossy(std::slice::from_raw_parts(sid, length));
        LocalFree(sid as *mut c_void);
        let rules = format!("O:{user}G:{user}D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{user})");
        let (mut descriptor, mut size) = (null_mut(), 0);
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide(&rules).as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            &mut size,
        ) == 0
        {
            return Err(Error::last_os_error());
        }
        let bytes = std::slice::from_raw_parts(descriptor as *const u8, size as usize).to_vec();
        LocalFree(descriptor);
        Ok(bytes)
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
    fn hashes_are_right() {
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(hex(&sha256(b"abc")), abc);
        let mut md5 = Md5::new();
        md5.add(b"a");
        md5.add(b"bc");
        assert_eq!(md5.finish(), "900150983cd24fb0d6963f7d28e17f72");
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
