//! Gives the files to Windows as a drive, through WinFsp. The names and layouts are those of its
//! winfsp.h and fsctl.h.

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::{Arc, OnceLock, PoisonError};

use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::UI::WindowsAndMessaging::CharUpperBuffW;

use crate::vfs::{self, Code, Handle, Happened, Info, Notice, Vfs};
use crate::win;

const BUFFER_OVERFLOW: Code = Code(0x8000_0005_u32 as i32);
const NAME_INVALID: Code = Code(0xC000_0033_u32 as i32);
const BUFFER_TOO_SMALL: Code = Code(0xC000_0023_u32 as i32);
const INTERNAL_ERROR: Code = Code(0xC000_00E5_u32 as i32);
const FOLDER: u32 = 0x10;
/// A shortcut to a folder is a symbolic link, so that programs delete it and not what is in it.
const LINK: u32 = 0x400;
const LINK_TAG: u32 = 0xA000_000C;
/// A normal file that the search indexer leaves alone, as it would download everything.
const FILE: u32 = 0x20 | 0x2000;
const MAKE_FOLDER: u32 = 1;
const WRITE_OR_APPEND: u32 = 2 | 4;
const CLEANUP_DELETE: u32 = 1;
/// The most bytes in one go, as the kernel keeps them in memory that is scarce.
const NOTICES: usize = 8192;
/// Each may wait for Google, and the others go on meanwhile.
const THREADS: u32 = 16;

#[repr(C)]
struct VolumeParams {
    version: u16,
    sector_size: u16,
    sectors_per_unit: u16,
    max_name: u16,
    created: u64,
    serial: u32,
    transact_timeout: u32,
    irp_timeout: u32,
    irp_capacity: u32,
    info_timeout: u32,
    flags: u32,
    prefix: [u16; 192],
    system_name: [u16; 16],
    more_flags: u32,
    timeouts: [u32; 5],
    control_code: u32,
    reserved: u32,
    reserved64: [u64; 2],
}

#[repr(C)]
struct VolumeInfo {
    total: u64,
    free: u64,
    label_length: u16,
    label: [u16; 32],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FileInfo {
    attributes: u32,
    reparse_tag: u32,
    allocated: u64,
    size: u64,
    created: u64,
    accessed: u64,
    modified: u64,
    changed: u64,
    number: u64,
    links: u32,
    ea_size: u32,
}

#[repr(C)]
struct DirInfo {
    size: u16,
    info: FileInfo,
    next: [u64; 3],
    name: [u16; 256],
}

const DIR_INFO_HEAD: usize = 104;
const _: () = assert!(size_of::<VolumeParams>() == 504);
const _: () = assert!(size_of::<VolumeInfo>() == 88);
const _: () = assert!(size_of::<FileInfo>() == 72);
const _: () = assert!(std::mem::offset_of!(DirInfo, name) == DIR_INFO_HEAD);

/// The beginning of WinFsp's own structure, up to what is ours in it.
#[repr(C)]
struct FileSystem {
    version: u16,
    context: *mut c_void,
}

type Fs = *mut FileSystem;
type Wide = *const u16;
type Out<T> = *mut T;
type Unused = Option<unsafe extern "system" fn()>;

#[repr(C)]
struct IoStatus {
    status: i32,
    information: usize,
}

#[repr(C)]
struct Interface {
    get_volume_info: unsafe extern "system" fn(Fs, Out<VolumeInfo>) -> i32,
    set_volume_label: Unused,
    get_security_by_name:
        unsafe extern "system" fn(Fs, Wide, Out<u32>, *mut c_void, Out<usize>) -> i32,
    create: unsafe extern "system" fn(
        Fs,
        Wide,
        u32,
        u32,
        u32,
        *mut c_void,
        u64,
        Out<*mut Handle>,
        Out<FileInfo>,
    ) -> i32,
    open: unsafe extern "system" fn(Fs, Wide, u32, u32, Out<*mut Handle>, Out<FileInfo>) -> i32,
    overwrite:
        unsafe extern "system" fn(Fs, *mut Handle, u32, u8, u64, Out<FileInfo>) -> i32,
    cleanup: unsafe extern "system" fn(Fs, *mut Handle, Wide, u32),
    close: unsafe extern "system" fn(Fs, *mut Handle),
    read: unsafe extern "system" fn(Fs, *mut Handle, *mut u8, u64, u32, Out<u32>) -> i32,
    write: unsafe extern "system" fn(
        Fs,
        *mut Handle,
        *const u8,
        u64,
        u32,
        u8,
        u8,
        Out<u32>,
        Out<FileInfo>,
    ) -> i32,
    flush: unsafe extern "system" fn(Fs, *mut Handle, Out<FileInfo>) -> i32,
    get_file_info: unsafe extern "system" fn(Fs, *mut Handle, Out<FileInfo>) -> i32,
    set_basic_info:
        unsafe extern "system" fn(Fs, *mut Handle, u32, u64, u64, u64, u64, Out<FileInfo>) -> i32,
    set_file_size: unsafe extern "system" fn(Fs, *mut Handle, u64, u8, Out<FileInfo>) -> i32,
    can_delete: unsafe extern "system" fn(Fs, *mut Handle, Wide) -> i32,
    rename: unsafe extern "system" fn(Fs, *mut Handle, Wide, Wide, u8) -> i32,
    get_security: unsafe extern "system" fn(Fs, *mut Handle, *mut c_void, Out<usize>) -> i32,
    set_security: unsafe extern "system" fn(Fs, *mut Handle, u32, *mut c_void) -> i32,
    read_directory:
        unsafe extern "system" fn(Fs, *mut Handle, Wide, Wide, *mut u8, u32, Out<u32>) -> i32,
    resolve_reparse_points: unsafe extern "system" fn(
        Fs,
        Wide,
        u32,
        u8,
        Out<IoStatus>,
        *mut c_void,
        Out<usize>,
    ) -> i32,
    get_reparse_point:
        unsafe extern "system" fn(Fs, *mut Handle, Wide, *mut c_void, Out<usize>) -> i32,
    others: [Unused; 43],
}

const _: () = assert!(size_of::<Interface>() == 64 * size_of::<usize>());

struct Api {
    create: unsafe extern "system" fn(Wide, *const VolumeParams, *const Interface, Out<Fs>) -> i32,
    delete: unsafe extern "system" fn(Fs),
    set_mount_point: unsafe extern "system" fn(Fs, Wide) -> i32,
    start: unsafe extern "system" fn(Fs, u32) -> i32,
    stop: unsafe extern "system" fn(Fs),
    add_dir_info: unsafe extern "system" fn(*const DirInfo, *mut u8, u32, Out<u32>) -> u8,
    notify: unsafe extern "system" fn(Fs, *const c_void, usize) -> i32,
}

fn library() -> Option<PathBuf> {
    let programs = std::env::var_os("ProgramFiles(x86)")?;
    let path = PathBuf::from(programs).join(r"WinFsp\bin\winfsp-x64.dll");
    path.is_file().then_some(path)
}

pub fn installed() -> bool {
    library().is_some()
}

/// WinFsp's functions, which stay loaded.
#[allow(clippy::missing_transmute_annotations, reason = "the fields of `Api` have the types")]
fn api() -> Option<&'static Api> {
    static API: OnceLock<Api> = OnceLock::new();
    if let Some(api) = API.get() {
        return Some(api);
    }
    let path = win::wide(&library()?.to_string_lossy());
    let api = unsafe {
        let library = LoadLibraryW(path.as_ptr());
        if library.is_null() {
            return None;
        }
        // Each is the function of that name in winfsp.h, with the types declared above.
        macro_rules! function {
            ($name:literal) => {
                std::mem::transmute(GetProcAddress(library, concat!($name, "\0").as_ptr())?)
            };
        }
        Api {
            create: function!("FspFileSystemCreate"),
            delete: function!("FspFileSystemDelete"),
            set_mount_point: function!("FspFileSystemSetMountPoint"),
            start: function!("FspFileSystemStartDispatcher"),
            stop: function!("FspFileSystemStopDispatcher"),
            add_dir_info: function!("FspFileSystemAddDirInfo"),
            notify: function!("FspFileSystemNotify"),
        }
    };
    Some(API.get_or_init(|| api))
}

struct Context {
    vfs: Arc<Vfs>,
    /// The same for every file.
    security: Vec<u8>,
}

/// A drive letter that shows the files. It goes when this is dropped.
pub struct Mount {
    api: &'static Api,
    fs: Fs,
    context: *mut Context,
}

// WinFsp's functions may be called from any thread.
unsafe impl Send for Mount {}

impl Mount {
    pub fn new(vfs: Arc<Vfs>, letter: char) -> Result<Mount, String> {
        let api = api().ok_or("WinFsp cannot be loaded. Install it again.")?;
        let security = win::own_security().map_err(|e| e.to_string())?;
        let mut system_name = [0; 16];
        for (to, from) in system_name.iter_mut().zip("GDrive2Drive".encode_utf16()) {
            *to = from;
        }
        let params = VolumeParams {
            version: size_of::<VolumeParams>() as u16,
            sector_size: 512,
            sectors_per_unit: 8,
            max_name: 255,
            created: win::now(),
            serial: win::now() as u32,
            transact_timeout: 0,
            // The longest there is: changing a large file waits until all of it is here.
            irp_timeout: 600_000,
            irp_capacity: 0,
            info_timeout: 1000,
            // Keeps the case of names, any character in them, has links, writes mapped memory when
            // a file is closed, and a context for each handle.
            flags: 1 << 1 | 1 << 2 | 1 << 4 | 1 << 14 | 1 << 16,
            prefix: [0; 192],
            system_name,
            more_flags: 0,
            timeouts: [0; 5],
            control_code: 0,
            reserved: 0,
            reserved64: [0; 2],
        };
        let context = Box::into_raw(Box::new(Context { vfs, security }));
        let mut fs = null_mut();
        let device = win::wide("WinFsp.Disk");
        let status = unsafe { (api.create)(device.as_ptr(), &params, &INTERFACE, &mut fs) };
        if status < 0 {
            drop(unsafe { Box::from_raw(context) });
            return Err(format!("WinFsp does not start (0x{status:08X})."));
        }
        unsafe { (*fs).context = context as *mut c_void };
        let mount = Mount { api, fs, context };
        let point = win::wide(&format!("{letter}:"));
        let status = unsafe { (api.set_mount_point)(fs, point.as_ptr()) };
        if status < 0 {
            return Err(format!("Drive {letter}: cannot be made (0x{status:08X})."));
        }
        let status = unsafe { (api.start)(fs, THREADS) };
        if status < 0 {
            return Err(format!("Drive {letter}: does not start (0x{status:08X})."));
        }
        // It is there until the mount is dropped, which takes the watcher away first.
        let fs = mount.fs as usize;
        mount.vfs().set_watcher(Some(Box::new(move |notices| {
            for batch in batches(notices) {
                // Without NotifyBegin: a rename meanwhile could block both for good in older versions.
                // If it fails, windows show the change only after F5.
                unsafe { (api.notify)(fs as Fs, batch.as_ptr() as *const c_void, batch.len() * 8) };
            }
        })));
        Ok(mount)
    }

    pub fn vfs(&self) -> &Arc<Vfs> {
        unsafe { &(*self.context).vfs }
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        // First, as what waits for the network would hold up the rest.
        self.vfs().stop();
        self.vfs().set_watcher(None);
        unsafe {
            (self.api.stop)(self.fs);
            (self.api.delete)(self.fs);
        }
        let context = unsafe { Box::from_raw(self.context) };
        context.vfs.join();
    }
}

/// What changed, as a row of FSP_FSCTL_NOTIFY_INFO, each on a multiple of 8 bytes.
fn batches(notices: &[Notice]) -> Vec<Vec<u64>> {
    let mut batches: Vec<Vec<u64>> = Vec::new();
    for notice in notices {
        let mut name: Vec<u16> = notice.path.encode_utf16().collect();
        // WinFsp knows files by their names in upper case.
        unsafe { CharUpperBuffW(name.as_mut_ptr(), name.len() as u32) };
        let size = 12 + name.len() * 2;
        if size > NOTICES {
            continue;
        }
        let (filter, action): (u32, u32) = match (notice.happened, notice.folder) {
            // The name of a file or of a folder; or the attributes, size and time.
            (Happened::Added, folder) => (1 + u32::from(folder), 1),
            (Happened::Removed, folder) => (1 + u32::from(folder), 2),
            (Happened::Modified, _) => (4 | 8 | 16, 3),
        };
        let mut bytes = (size as u16).to_le_bytes().to_vec();
        bytes.extend([0, 0]);
        bytes.extend(filter.to_le_bytes());
        bytes.extend(action.to_le_bytes());
        bytes.extend(name.iter().flat_map(|unit| unit.to_le_bytes()));
        bytes.resize(size.next_multiple_of(8), 0);
        let words = bytes.chunks(8).map(|word| {
            word.iter().rev().fold(0, |sum, byte| sum << 8 | u64::from(*byte))
        });
        if batches.last().is_none_or(|last| last.len() * 8 + bytes.len() > NOTICES) {
            batches.push(Vec::new());
        }
        batches.last_mut().into_iter().for_each(|last| last.extend(words.clone()));
    }
    batches
}

static INTERFACE: Interface = Interface {
    get_volume_info,
    set_volume_label: None,
    get_security_by_name,
    create,
    open,
    overwrite,
    cleanup,
    close,
    read,
    write,
    flush,
    get_file_info,
    set_basic_info,
    set_file_size,
    can_delete,
    rename,
    get_security,
    set_security,
    read_directory,
    resolve_reparse_points,
    get_reparse_point,
    others: [None; 43],
};

/// Runs a request. A panic must not go on into WinFsp.
fn answer(run: impl FnOnce() -> Result<(), Code>) -> i32 {
    match catch_unwind(AssertUnwindSafe(run)) {
        Ok(Ok(())) => 0,
        Ok(Err(code)) => code.0,
        Err(_) => INTERNAL_ERROR.0,
    }
}

// What WinFsp gives to the functions below is valid until they return, and a handle until it is
// closed.

unsafe fn context<'a>(fs: Fs) -> &'a Context {
    unsafe { &*((*fs).context as *const Context) }
}

unsafe fn vfs<'a>(fs: Fs) -> &'a Vfs {
    unsafe { &context(fs).vfs }
}

unsafe fn text(wide: Wide) -> Result<String, Code> {
    let units = unsafe {
        let length = (0..).take_while(|i| *wide.add(*i) != 0).count();
        std::slice::from_raw_parts(wide, length)
    };
    String::from_utf16(units).map_err(|_| NAME_INVALID)
}

fn file_info(info: Info) -> FileInfo {
    FileInfo {
        attributes: if info.folder { FOLDER } else { FILE } | if info.link { LINK } else { 0 },
        reparse_tag: if info.link { LINK_TAG } else { 0 },
        allocated: info.size.div_ceil(4096) * 4096,
        size: info.size,
        created: info.created,
        accessed: info.modified,
        modified: info.modified,
        changed: info.modified,
        number: info.number,
        links: 0,
        ea_size: 0,
    }
}

unsafe fn tell(fs: Fs, handle: *mut Handle, out: Out<FileInfo>) -> Result<(), Code> {
    unsafe { *out = file_info(vfs(fs).handle_info(&*handle)?) };
    Ok(())
}

unsafe extern "system" fn get_volume_info(fs: Fs, out: Out<VolumeInfo>) -> i32 {
    answer(|| unsafe {
        let ((total, free), mut label) = (vfs(fs).volume(), [0; 32]);
        let name = "Google Drive";
        for (to, from) in label.iter_mut().zip(name.encode_utf16()) {
            *to = from;
        }
        *out = VolumeInfo { total, free, label_length: name.len() as u16 * 2, label };
        Ok(())
    })
}

unsafe fn give_security(fs: Fs, out: *mut c_void, size: Out<usize>) -> Result<(), Code> {
    unsafe {
        if size.is_null() {
            return Ok(());
        }
        let security = &context(fs).security;
        let room = std::mem::replace(&mut *size, security.len());
        if room < security.len() {
            return Err(BUFFER_OVERFLOW);
        }
        if !out.is_null() {
            std::ptr::copy_nonoverlapping(security.as_ptr(), out as *mut u8, security.len());
        }
    }
    Ok(())
}

unsafe extern "system" fn get_security_by_name(
    fs: Fs,
    name: Wide,
    attributes: Out<u32>,
    security: *mut c_void,
    size: Out<usize>,
) -> i32 {
    answer(|| unsafe {
        let (vfs, path) = (vfs(fs), text(name)?);
        if vfs.followed(&path, false).is_some() {
            return Err(vfs::REPARSE);
        }
        let info = vfs.info(vfs.resolve(&path)?)?;
        if !attributes.is_null() {
            *attributes = file_info(info).attributes;
        }
        give_security(fs, security, size)
    })
}

unsafe extern "system" fn create(
    fs: Fs,
    name: Wide,
    options: u32,
    _access: u32,
    _attributes: u32,
    _security: *mut c_void,
    _allocation: u64,
    handle: Out<*mut Handle>,
    info: Out<FileInfo>,
) -> i32 {
    answer(|| unsafe {
        let made = vfs(fs).create(&text(name)?, options & MAKE_FOLDER != 0)?;
        *info = file_info(vfs(fs).handle_info(&made)?);
        *handle = Box::into_raw(Box::new(made));
        Ok(())
    })
}

unsafe extern "system" fn open(
    fs: Fs,
    name: Wide,
    _options: u32,
    access: u32,
    handle: Out<*mut Handle>,
    info: Out<FileInfo>,
) -> i32 {
    answer(|| unsafe {
        let vfs = vfs(fs);
        let number = vfs.resolve(&text(name)?)?;
        let about = vfs.info(number)?;
        // For a folder the same bits mean adding to it.
        let opened = vfs.open(number, !about.folder && access & WRITE_OR_APPEND != 0)?;
        *info = file_info(about);
        *handle = Box::into_raw(Box::new(opened));
        Ok(())
    })
}

unsafe extern "system" fn overwrite(
    fs: Fs,
    handle: *mut Handle,
    _attributes: u32,
    _replace_attributes: u8,
    _allocation: u64,
    info: Out<FileInfo>,
) -> i32 {
    answer(|| unsafe {
        vfs(fs).overwrite(&*handle)?;
        tell(fs, handle, info)
    })
}

unsafe extern "system" fn cleanup(fs: Fs, handle: *mut Handle, _name: Wide, flags: u32) {
    answer(|| unsafe {
        if flags & CLEANUP_DELETE != 0 {
            vfs(fs).delete((*handle).number);
        }
        // The function below may be called much later, as Windows keeps files that were mapped.
        vfs(fs).close(&*handle);
        Ok(())
    });
}

unsafe extern "system" fn close(fs: Fs, handle: *mut Handle) {
    answer(|| unsafe {
        vfs(fs).close(&Box::from_raw(handle));
        Ok(())
    });
}

unsafe extern "system" fn read(
    fs: Fs,
    handle: *mut Handle,
    buffer: *mut u8,
    offset: u64,
    length: u32,
    done: Out<u32>,
) -> i32 {
    answer(|| unsafe {
        let buffer = std::slice::from_raw_parts_mut(buffer, length as usize);
        *done = vfs(fs).read(&*handle, offset, buffer)? as u32;
        Ok(())
    })
}

unsafe extern "system" fn write(
    fs: Fs,
    handle: *mut Handle,
    buffer: *const u8,
    offset: u64,
    length: u32,
    at_end: u8,
    inside: u8,
    done: Out<u32>,
    info: Out<FileInfo>,
) -> i32 {
    answer(|| unsafe {
        let bytes = std::slice::from_raw_parts(buffer, length as usize);
        let offset = (at_end == 0).then_some(offset);
        *done = vfs(fs).write(&*handle, offset, inside != 0, bytes)? as u32;
        tell(fs, handle, info)
    })
}

unsafe extern "system" fn flush(fs: Fs, handle: *mut Handle, info: Out<FileInfo>) -> i32 {
    answer(|| unsafe {
        // Without a handle it is for the whole drive, where closing a file has done it.
        if handle.is_null() {
            return Ok(());
        }
        vfs(fs).flush(&*handle)?;
        tell(fs, handle, info)
    })
}

unsafe extern "system" fn get_file_info(fs: Fs, handle: *mut Handle, info: Out<FileInfo>) -> i32 {
    answer(|| unsafe { tell(fs, handle, info) })
}

unsafe extern "system" fn set_basic_info(
    fs: Fs,
    handle: *mut Handle,
    _attributes: u32,
    _created: u64,
    _accessed: u64,
    modified: u64,
    _changed: u64,
    info: Out<FileInfo>,
) -> i32 {
    answer(|| unsafe {
        // Drive has no place for the others.
        if modified != 0 {
            vfs(fs).set_modified(&*handle, modified)?;
        }
        tell(fs, handle, info)
    })
}

unsafe extern "system" fn set_file_size(
    fs: Fs,
    handle: *mut Handle,
    size: u64,
    allocation: u8,
    info: Out<FileInfo>,
) -> i32 {
    answer(|| unsafe {
        // Less room than the content needs cuts it off; more is no change.
        if allocation == 0 || size < vfs(fs).handle_info(&*handle)?.size {
            vfs(fs).set_size(&*handle, size)?;
        }
        tell(fs, handle, info)
    })
}

unsafe extern "system" fn can_delete(fs: Fs, handle: *mut Handle, name: Wide) -> i32 {
    answer(|| unsafe {
        if vfs::is_target(&text(name)?) {
            return Err(vfs::ACCESS_DENIED);
        }
        vfs(fs).can_delete(&*handle)
    })
}

unsafe extern "system" fn rename(
    fs: Fs,
    handle: *mut Handle,
    name: Wide,
    new: Wide,
    replace: u8,
) -> i32 {
    answer(|| unsafe {
        if vfs::is_target(&text(name)?) {
            return Err(vfs::ACCESS_DENIED);
        }
        vfs(fs).rename(&*handle, &text(new)?, replace != 0)
    })
}

/// Leads a program that opens a shortcut on to its folder.
unsafe extern "system" fn resolve_reparse_points(
    fs: Fs,
    name: Wide,
    _index: u32,
    last: u8,
    status: Out<IoStatus>,
    buffer: *mut c_void,
    size: Out<usize>,
) -> i32 {
    answer(|| unsafe {
        let path = vfs(fs).followed(&text(name)?, last != 0).ok_or(vfs::NOT_A_LINK)?;
        give_link(&path, buffer, size)?;
        *status = IoStatus { status: vfs::REPARSE.0, information: LINK_TAG as usize };
        Err(vfs::REPARSE)
    })
}

/// What a link says, as REPARSE_DATA_BUFFER has it.
unsafe extern "system" fn get_reparse_point(
    fs: Fs,
    handle: *mut Handle,
    _name: Wide,
    buffer: *mut c_void,
    size: Out<usize>,
) -> i32 {
    answer(|| unsafe { give_link(&vfs(fs).target((*handle).number)?, buffer, size) })
}

/// A symbolic link as REPARSE_DATA_BUFFER has it.
unsafe fn give_link(path: &str, out: *mut c_void, size: Out<usize>) -> Result<(), Code> {
    let path: Vec<u16> = path.encode_utf16().collect();
    let length = path.len() as u16 * 2;
    let mut data = vec![LINK_TAG as u16, (LINK_TAG >> 16) as u16];
    // The path is there once, for use and to show. It counts from the root of the drive.
    data.extend([12 + length, 0, 0, length, 0, length, 1, 0]);
    data.extend(path);
    let needed = size_of_val(&data[..]);
    unsafe {
        if std::mem::replace(&mut *size, needed) < needed {
            return Err(BUFFER_TOO_SMALL);
        }
        std::ptr::copy_nonoverlapping(data.as_ptr() as *const u8, out as *mut u8, needed);
    }
    Ok(())
}

unsafe extern "system" fn get_security(
    fs: Fs,
    _handle: *mut Handle,
    security: *mut c_void,
    size: Out<usize>,
) -> i32 {
    answer(|| unsafe { give_security(fs, security, size) })
}

/// Who may do what is Google's matter; programs that set it are not to fail.
unsafe extern "system" fn set_security(
    _fs: Fs,
    _handle: *mut Handle,
    _what: u32,
    _security: *mut c_void,
) -> i32 {
    0
}

unsafe extern "system" fn read_directory(
    fs: Fs,
    handle: *mut Handle,
    _pattern: Wide,
    marker: Wide,
    buffer: *mut u8,
    length: u32,
    done: Out<u32>,
) -> i32 {
    answer(|| unsafe {
        let (vfs, handle) = (vfs(fs), &*handle);
        let mut list = handle.list.lock().unwrap_or_else(PoisonError::into_inner);
        if marker.is_null() {
            let mut new = Vec::new();
            if handle.number != vfs.resolve("\\")? {
                let this = vfs.info(handle.number)?;
                new.extend([(".".to_string(), this), ("..".to_string(), this)]);
            }
            new.extend(vfs.list(handle.number)?);
            *list = new;
        }
        // It goes on after the last name that had room.
        let from = if marker.is_null() {
            0
        } else {
            let marker = text(marker)?;
            list.iter().position(|(name, _)| *name == marker).map_or(list.len(), |at| at + 1)
        };
        let add = api().ok_or(vfs::IO_ERROR)?.add_dir_info;
        let mut item = DirInfo {
            size: 0,
            info: file_info(vfs.info(handle.number)?),
            next: [0; 3],
            name: [0; 256],
        };
        for (name, info) in &list[from..] {
            let mut length_of_name = 0;
            for (to, from) in item.name.iter_mut().zip(name.encode_utf16()) {
                *to = from;
                length_of_name += 1;
            }
            item.size = (DIR_INFO_HEAD + length_of_name * 2) as u16;
            item.info = file_info(*info);
            if add(&item, buffer, length, done) == 0 {
                return Ok(());
            }
        }
        add(null(), buffer, length, done);
        Ok(())
    })
}

#[cfg(test)]
mod tests;
