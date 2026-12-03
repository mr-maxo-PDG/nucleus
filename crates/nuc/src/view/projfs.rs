//! Windows Projected File System. ProjectedFSLib.dll is loaded at run time, so `nuc`
//! starts and API mode works on machines without the optional feature.

use super::backend::{Allow, Backend, DiskState, OnDiskEntry, Outcome, Projection, Provider, Touch};
use super::move_new;
use super::index::{FileInfo, Index, Node, MARKER_DIR};
use crate::failpoint;
use anyhow::{anyhow, bail, Context, Result};
use nucleus_server::store::sha256_hex;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use windows_sys::core::{GUID, HRESULT, PCWSTR};
use windows_sys::Win32::Storage::ProjectedFileSystem::*;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

pub const ENABLE: &str = "ProjFS is not enabled. In an admin PowerShell: Enable-WindowsOptionalFeature -Online -FeatureName Client-ProjFS -NoRestart";

const S_OK: HRESULT = 0;
const E_FAIL: HRESULT = 0x80004005_u32 as i32;
const E_INVALIDARG: HRESULT = 0x80070057_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007000E_u32 as i32;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PATH_NOT_FOUND: u32 = 3;
const ERROR_NO_MORE_FILES: u32 = 18;
const ERROR_DIR_NOT_EMPTY: u32 = 145;
/// What a lookup of `a` answers when `a` is a file.
const ERROR_REQUEST_ABORTED: u32 = 1235;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_FILE_SYSTEM_VIRTUALIZATION_INVALID_OPERATION: u32 = 385;
/// A multiple of every write alignment ProjFS reports (sector sizes up to 4 KiB).
const CHUNK: usize = 1 << 20;
const PROVIDER_ID: &[u8] = b"nucleus-nuc";

const fn from_win32(code: u32) -> HRESULT {
    (0x8007_0000 | code) as i32
}

type StartVirtualizing = unsafe extern "system" fn(
    PCWSTR,
    *const PRJ_CALLBACKS,
    *const c_void,
    *const PRJ_STARTVIRTUALIZING_OPTIONS,
    *mut PRJ_NAMESPACE_VIRTUALIZATION_CONTEXT,
) -> HRESULT;
type StopVirtualizing = unsafe extern "system" fn(PRJ_NAMESPACE_VIRTUALIZATION_CONTEXT);
type WritePlaceholderInfo =
    unsafe extern "system" fn(PRJ_NAMESPACE_VIRTUALIZATION_CONTEXT, PCWSTR, *const PRJ_PLACEHOLDER_INFO, u32) -> HRESULT;
type WriteFileData =
    unsafe extern "system" fn(PRJ_NAMESPACE_VIRTUALIZATION_CONTEXT, *const GUID, *const c_void, u64, u32) -> HRESULT;
type AllocateAlignedBuffer = unsafe extern "system" fn(PRJ_NAMESPACE_VIRTUALIZATION_CONTEXT, usize) -> *mut c_void;
type FreeAlignedBuffer = unsafe extern "system" fn(*const c_void);
type FillDirEntryBuffer =
    unsafe extern "system" fn(PCWSTR, *const PRJ_FILE_BASIC_INFO, PRJ_DIR_ENTRY_BUFFER_HANDLE) -> HRESULT;
type FileNameCompare = unsafe extern "system" fn(PCWSTR, PCWSTR) -> i32;
type FileNameMatch = unsafe extern "system" fn(PCWSTR, PCWSTR) -> bool;
type MarkDirectoryAsPlaceholder =
    unsafe extern "system" fn(PCWSTR, PCWSTR, *const PRJ_PLACEHOLDER_VERSION_INFO, *const GUID) -> HRESULT;
type UpdateFileIfNeeded = unsafe extern "system" fn(
    PRJ_NAMESPACE_VIRTUALIZATION_CONTEXT,
    PCWSTR,
    *const PRJ_PLACEHOLDER_INFO,
    u32,
    PRJ_UPDATE_TYPES,
    *mut PRJ_UPDATE_FAILURE_CAUSES,
) -> HRESULT;
type DeleteFile = unsafe extern "system" fn(
    PRJ_NAMESPACE_VIRTUALIZATION_CONTEXT,
    PCWSTR,
    PRJ_UPDATE_TYPES,
    *mut PRJ_UPDATE_FAILURE_CAUSES,
) -> HRESULT;
type GetOnDiskFileState = unsafe extern "system" fn(PCWSTR, *mut PRJ_FILE_STATE) -> HRESULT;

struct Api {
    start: StartVirtualizing,
    stop: StopVirtualizing,
    write_placeholder_info: WritePlaceholderInfo,
    write_file_data: WriteFileData,
    allocate: AllocateAlignedBuffer,
    free: FreeAlignedBuffer,
    fill: FillDirEntryBuffer,
    compare: FileNameCompare,
    matches: FileNameMatch,
    mark: MarkDirectoryAsPlaceholder,
    update: UpdateFileIfNeeded,
    delete: DeleteFile,
    state: GetOnDiskFileState,
}

fn api() -> Result<&'static Api> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(|| unsafe { load() }).as_ref().map_err(|e| anyhow!("{e}"))
}

unsafe fn load() -> Result<Api, String> {
    let name = wide("ProjectedFSLib.dll");
    let module = LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
    if module.is_null() {
        return Err(ENABLE.to_string());
    }
    macro_rules! sym {
        ($name:literal) => {{
            let proc = GetProcAddress(module, concat!($name, "\0").as_ptr());
            match proc {
                Some(f) => std::mem::transmute::<unsafe extern "system" fn() -> isize, _>(f),
                None => return Err(format!("ProjectedFSLib.dll has no {}; {ENABLE}", $name)),
            }
        }};
    }
    Ok(Api {
        start: sym!("PrjStartVirtualizing"),
        stop: sym!("PrjStopVirtualizing"),
        write_placeholder_info: sym!("PrjWritePlaceholderInfo"),
        write_file_data: sym!("PrjWriteFileData"),
        allocate: sym!("PrjAllocateAlignedBuffer"),
        free: sym!("PrjFreeAlignedBuffer"),
        fill: sym!("PrjFillDirEntryBuffer"),
        compare: sym!("PrjFileNameCompare"),
        matches: sym!("PrjFileNameMatch"),
        mark: sym!("PrjMarkDirectoryAsPlaceholder"),
        update: sym!("PrjUpdateFileIfNeeded"),
        delete: sym!("PrjDeleteFile"),
        state: sym!("PrjGetOnDiskFileState"),
    })
}

pub fn available() -> Result<()> {
    api().map(|_| ())
}

/// Whether `rel` under `root` is a folder the user made or changed. ProjFS projects nothing
/// into such a folder.
pub fn is_full(root: &Path, rel: &str) -> Result<bool> {
    Ok(matches!(locate(root, rel)?, Located::Found { state, dir: true } if state & PRJ_FILE_STATE_FULL != 0))
}

/// The on-disk state of `rel` under `root`, `None` if nothing is on disk there; a tombstone
/// reads as nothing.
pub fn on_disk(root: &Path, rel: &str) -> Result<Option<PRJ_FILE_STATE>> {
    Ok(match locate(root, rel)? {
        Located::Found { state, .. } => Some(state),
        Located::Missing | Located::UnderFile => None,
    })
}

enum Located {
    Found { state: PRJ_FILE_STATE, dir: bool },
    Missing,
    /// A folder above it is a file now.
    UnderFile,
}

/// Each folder is looked up before what is in it, since a lookup opens the folder and would
/// place a virtual one; PrjGetOnDiskFileState places a virtual path itself.
fn locate(root: &Path, rel: &str) -> Result<Located> {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    let names: Vec<&str> = rel.split('/').filter(|n| !n.is_empty()).collect();
    let mut at = root.to_path_buf();
    let mut dir = true;
    for (i, name) in names.iter().enumerate() {
        at.push(name);
        let Some(attributes) = find(&at, true)? else { return Ok(Located::Missing) };
        dir = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        if !dir && i + 1 < names.len() {
            return Ok(Located::UnderFile);
        }
    }
    let mut state: PRJ_FILE_STATE = 0;
    let hr = unsafe { (api()?.state)(wide_path(&at).as_ptr(), &mut state) };
    if hr == from_win32(ERROR_FILE_NOT_FOUND) || hr == from_win32(ERROR_PATH_NOT_FOUND) {
        return Ok(Located::Missing);
    }
    if hr < 0 {
        bail!("reading the state of {} failed: HRESULT {hr:#010x}", at.display());
    }
    Ok(Located::Found { state, dir })
}

/// The attributes of `path` if a lookup in its folder finds it: with `on_disk_only`, among
/// what is on disk, without asking the provider; otherwise as any listing shows it. Neither
/// places it.
fn find(path: &Path, on_disk_only: bool) -> Result<Option<u32>> {
    Ok(find_entry(path, on_disk_only)?.map(|(attributes, _)| attributes))
}

/// The name of `path`'s last part as the disk spells it, and whether it is a folder nuc can
/// look into (a link is not); `None` if it is not on disk. Asks no provider, so works in any folder.
pub fn spelled(path: &Path) -> Result<Option<(String, bool)>> {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    Ok(find_entry(path, true)?.map(|(attributes, name)| (name, attributes & FILE_ATTRIBUTE_DIRECTORY != 0)))
}

fn find_entry(path: &Path, on_disk_only: bool) -> Result<Option<(u32, String)>> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, WIN32_FIND_DATAW,
    };
    const FIND_FIRST_EX_ON_DISK_ENTRIES_ONLY: u32 = 4;
    let flags = if on_disk_only { FIND_FIRST_EX_ON_DISK_ENTRIES_ONLY } else { 0 };
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let found = unsafe {
        FindFirstFileExW(
            wide_path(path).as_ptr(),
            FindExInfoBasic,
            &mut data as *mut WIN32_FIND_DATAW as *mut c_void,
            FindExSearchNameMatch,
            std::ptr::null(),
            flags,
        )
    };
    if found == INVALID_HANDLE_VALUE {
        let e = std::io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(c)
                if c == ERROR_FILE_NOT_FOUND as i32
                    || c == ERROR_PATH_NOT_FOUND as i32
                    || c == ERROR_NO_MORE_FILES as i32 =>
            {
                Ok(None)
            }
            _ => Err(e).with_context(|| format!("looking up {}", path.display())),
        };
    }
    unsafe { FindClose(found) };
    let (attributes, name, link) = described(&data);
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    Ok(Some((if link { attributes & !FILE_ATTRIBUTE_DIRECTORY } else { attributes }, name)))
}

/// An entry's attributes, name and whether it is a link.
fn described(data: &windows_sys::Win32::Storage::FileSystem::WIN32_FIND_DATAW) -> (u32, String, bool) {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    // A link (junction or symlink: a name-surrogate tag) is no folder of the view: what it points
    // at is outside it, and looking through it would act there. ProjFS's tombstone tag is one too.
    const NAME_SURROGATE: u32 = 0x2000_0000;
    const PROJFS_TOMBSTONE: u32 = 0xA000_0022;
    let tag = data.dwReserved0;
    let link = data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 && tag & NAME_SURROGATE != 0 && tag != PROJFS_TOMBSTONE;
    let len = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
    (data.dwFileAttributes, String::from_utf16_lossy(&data.cFileName[..len]), link)
}

/// What is on disk in the folder `dir`, asking no provider: each entry's attributes, name and
/// whether it is a link. Nothing if the folder is not there.
fn list_on_disk(dir: &Path) -> std::io::Result<Vec<(u32, String, bool)>> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, WIN32_FIND_DATAW,
    };
    const FIND_FIRST_EX_LARGE_FETCH: u32 = 2;
    const FIND_FIRST_EX_ON_DISK_ENTRIES_ONLY: u32 = 4;
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let found = unsafe {
        FindFirstFileExW(
            wide_path(&dir.join("*")).as_ptr(),
            FindExInfoBasic,
            &mut data as *mut WIN32_FIND_DATAW as *mut c_void,
            FindExSearchNameMatch,
            std::ptr::null(),
            FIND_FIRST_EX_ON_DISK_ENTRIES_ONLY | FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    if found == INVALID_HANDLE_VALUE {
        let e = std::io::Error::last_os_error();
        let gone = [ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_NO_MORE_FILES].iter().any(|&c| e.raw_os_error() == Some(c as i32));
        return if gone { Ok(Vec::new()) } else { Err(e) };
    }
    let mut entries = Vec::new();
    loop {
        let entry = described(&data);
        if entry.1 != "." && entry.1 != ".." {
            entries.push(entry);
        }
        if unsafe { FindNextFileW(found, &mut data) } == 0 {
            break;
        }
    }
    let e = std::io::Error::last_os_error();
    unsafe { FindClose(found) };
    if e.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
        return Err(e);
    }
    Ok(entries)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// A relative tree path as ProjFS spells it.
fn wide_rel(path: &str) -> Vec<u16> {
    wide(&path.replace('/', "\\"))
}

unsafe fn read_wide(p: PCWSTR) -> Vec<u16> {
    if p.is_null() {
        return Vec::new();
    }
    let mut len = 0;
    while *p.add(len) != 0 {
        len += 1;
    }
    std::slice::from_raw_parts(p, len).to_vec()
}

unsafe fn rel_path(p: PCWSTR) -> String {
    String::from_utf16_lossy(&read_wide(p)).replace('\\', "/").trim_matches('/').to_string()
}

fn guid(bytes: [u8; 16]) -> GUID {
    GUID::from_u128(u128::from_be_bytes(bytes))
}

fn guid_key(g: &GUID) -> u128 {
    (u128::from(g.data1) << 96) | (u128::from(g.data2) << 80) | (u128::from(g.data3) << 64) | u128::from(u64::from_be_bytes(g.data4))
}

/// Unix milliseconds as a FILETIME-based LARGE_INTEGER: 100 ns ticks since 1601.
fn filetime(unix_ms: i64) -> i64 {
    (unix_ms + 11_644_473_600_000) * 10_000
}

fn basic_info(dir: bool, file: Option<&FileInfo>, dir_time_ms: i64) -> PRJ_FILE_BASIC_INFO {
    let t = filetime(file.map_or(dir_time_ms, |f| f.time_ms));
    PRJ_FILE_BASIC_INFO {
        IsDirectory: dir,
        FileSize: file.map_or(0, |f| f.size as i64),
        CreationTime: t,
        LastAccessTime: t,
        LastWriteTime: t,
        ChangeTime: t,
        FileAttributes: 0,
    }
}

fn placeholder_info(node_is_dir: bool, file: Option<&FileInfo>, dir_time_ms: i64) -> PRJ_PLACEHOLDER_INFO {
    let mut info = PRJ_PLACEHOLDER_INFO::default();
    info.FileBasicInfo = basic_info(node_is_dir, file, dir_time_ms);
    if let Some(file) = file {
        // GetFileData serves by this, so a placeholder written before a sync still hydrates its own bytes.
        info.VersionInfo.ContentID[..file.sha256.len()].copy_from_slice(file.sha256.as_bytes());
    }
    info.VersionInfo.ProviderID[..PROVIDER_ID.len()].copy_from_slice(PROVIDER_ID);
    info
}

fn content_id(info: &PRJ_PLACEHOLDER_VERSION_INFO) -> Option<String> {
    let sha = std::str::from_utf8(&info.ContentID[..64]).ok()?;
    sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')).then(|| sha.to_string())
}

/// If `full` holds the bytes `expect` names, calls `before`, then takes the file out of the
/// way: moves it to `stash`, or without one deletes it. The handle shares nothing, so no other
/// process can write between the hash and the change; PrjUpdateFileIfNeeded has no such check.
fn replace_if_holds(full: &Path, expect: &str, stash: Option<&Path>, before: impl FnOnce() -> Result<()>) -> Result<bool> {
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfoEx, SetFileInformationByHandle, DELETE, FILE_DISPOSITION_FLAG_DELETE,
        FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_INFO_EX, FILE_GENERIC_READ,
    };
    let mut file = std::fs::OpenOptions::new()
        .access_mode(FILE_GENERIC_READ | DELETE)
        .share_mode(0)
        .open(full)
        .with_context(|| format!("opening {} with no sharing", full.display()))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if sha256_hex(&bytes) != expect {
        return Ok(false);
    }
    before()?;
    if let Some(stash) = stash {
        rename_handle(&file, stash).with_context(|| format!("moving {} to {}", full.display(), stash.display()))?;
        return Ok(true);
    }
    let info = FILE_DISPOSITION_INFO_EX { Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE };
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            &info as *const FILE_DISPOSITION_INFO_EX as *const c_void,
            std::mem::size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if ok == 0 {
        bail!("deleting {} failed: {}", full.display(), std::io::Error::last_os_error());
    }
    Ok(true)
}

/// Renames the file `file` is open on to `to`, which must not exist; needs DELETE access.
fn rename_handle(file: &std::fs::File, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{FileRenameInfo, SetFileInformationByHandle, FILE_RENAME_INFO};
    let name: Vec<u16> = to.as_os_str().encode_wide().collect();
    let size = std::mem::size_of::<FILE_RENAME_INFO>() + name.len() * 2;
    let mut buf = vec![0u64; size.div_ceil(8)];
    let info = buf.as_mut_ptr() as *mut FILE_RENAME_INFO;
    let ok = unsafe {
        (*info).FileNameLength = (name.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(name.as_ptr(), std::ptr::addr_of_mut!((*info).FileName) as *mut u16, name.len());
        SetFileInformationByHandle(file.as_raw_handle(), FileRenameInfo, info as *const c_void, size as u32)
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Opens `path` for no access, which still reaches ProjFS; std's metadata would fall back to
/// a listing on some errors.
fn open_for_query(path: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let handle = unsafe {
        CreateFileW(
            wide_path(path).as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    unsafe { CloseHandle(handle) };
    Ok(())
}

/// A name in `dir` (made if missing) that nothing has, so a file stuck there is never reused.
fn fresh(dir: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir.join(crate::config::random_hex(16)?))
}

fn update_flags(allow: Allow) -> PRJ_UPDATE_TYPES {
    match allow {
        Allow::CleanOnly => PRJ_UPDATE_ALLOW_READ_ONLY,
        Allow::Tombstone => PRJ_UPDATE_ALLOW_TOMBSTONE | PRJ_UPDATE_ALLOW_READ_ONLY,
        Allow::Metadata => PRJ_UPDATE_ALLOW_DIRTY_METADATA | PRJ_UPDATE_ALLOW_READ_ONLY,
        Allow::Anything => {
            PRJ_UPDATE_ALLOW_DIRTY_METADATA | PRJ_UPDATE_ALLOW_DIRTY_DATA | PRJ_UPDATE_ALLOW_TOMBSTONE | PRJ_UPDATE_ALLOW_READ_ONLY
        }
    }
}

struct Entry {
    name: Vec<u16>,
    info: PRJ_FILE_BASIC_INFO,
}

struct Enumeration {
    entries: Vec<Entry>,
    next: usize,
    expression: Option<Vec<u16>>,
}

struct Instance {
    api: &'static Api,
    provider: Arc<dyn Provider>,
    enumerations: Mutex<HashMap<u128, Enumeration>>,
    callbacks: PRJ_CALLBACKS,
    notification_root: Vec<u16>,
    log: Option<crate::hydration::Log>,
}

/// The opener's image basename, as the kernel names it (an NT path, or nothing).
unsafe fn image_of(data: *const PRJ_CALLBACK_DATA) -> String {
    crate::hydration::basename(&String::from_utf16_lossy(&read_wide((*data).TriggeringProcessImageFileName))).to_string()
}

/// A panic must not unwind into ProjFS: that aborts the daemon and with it every view.
fn guarded(f: impl FnOnce() -> HRESULT) -> HRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(E_FAIL)
}

/// Opens this process is making only to ask whether ProjFS would project a path.
static PROBING: Mutex<Vec<Probe>> = Mutex::new(Vec::new());

struct Probe {
    id: u64,
    /// The view's virtualization context, as a number.
    view: usize,
    /// The path, folded.
    path: String,
    /// GetPlaceholderInfo was asked for it and refused.
    refused: bool,
}

/// Marks the probes of `path` in `view` refused; whether there were any.
fn refuse_probes(probing: &mut [Probe], view: usize, path: &str) -> bool {
    let key = super::index::fold(path);
    let mut probed = false;
    for probe in probing.iter_mut().filter(|p| p.view == view && p.path == key) {
        probe.refused = true;
        probed = true;
    }
    probed
}

unsafe fn instance<'a>(data: *const PRJ_CALLBACK_DATA) -> &'a Instance {
    &*((*data).InstanceContext as *const Instance)
}

unsafe extern "system" fn start_enumeration(data: *const PRJ_CALLBACK_DATA, id: *const GUID) -> HRESULT {
    guarded(|| unsafe { start_enumeration_inner(data, id) })
}

unsafe fn start_enumeration_inner(data: *const PRJ_CALLBACK_DATA, id: *const GUID) -> HRESULT {
    let inst = instance(data);
    let dir = rel_path((*data).FilePathName);
    let index = inst.provider.index();
    let index: &Index = &index;
    let mut entries: Vec<Entry> = index
        .children(&dir)
        .unwrap_or_default()
        .into_iter()
        .filter(|n| !inst.provider.hidden(&n.path))
        .map(|n: &Node| Entry {
            name: wide(&n.name),
            info: basic_info(n.file.is_none(), n.file.as_ref(), index.dir_time_ms),
        })
        .collect();
    let compare = inst.api.compare;
    entries.sort_by(|a, b| compare(a.name.as_ptr(), b.name.as_ptr()).cmp(&0));
    let mut enumerations = inst.enumerations.lock().unwrap_or_else(|e| e.into_inner());
    enumerations.insert(guid_key(&*id), Enumeration { entries, next: 0, expression: None });
    S_OK
}

unsafe extern "system" fn end_enumeration(data: *const PRJ_CALLBACK_DATA, id: *const GUID) -> HRESULT {
    guarded(|| unsafe { end_enumeration_inner(data, id) })
}

unsafe fn end_enumeration_inner(data: *const PRJ_CALLBACK_DATA, id: *const GUID) -> HRESULT {
    let inst = instance(data);
    inst.enumerations.lock().unwrap_or_else(|e| e.into_inner()).remove(&guid_key(&*id));
    S_OK
}

unsafe extern "system" fn get_enumeration(
    data: *const PRJ_CALLBACK_DATA,
    id: *const GUID,
    expression: PCWSTR,
    buffer: PRJ_DIR_ENTRY_BUFFER_HANDLE,
) -> HRESULT {
    guarded(|| unsafe { get_enumeration_inner(data, id, expression, buffer) })
}

unsafe fn get_enumeration_inner(
    data: *const PRJ_CALLBACK_DATA,
    id: *const GUID,
    expression: PCWSTR,
    buffer: PRJ_DIR_ENTRY_BUFFER_HANDLE,
) -> HRESULT {
    let inst = instance(data);
    let mut enumerations = inst.enumerations.lock().unwrap_or_else(|e| e.into_inner());
    let Some(e) = enumerations.get_mut(&guid_key(&*id)) else { return E_INVALIDARG };
    // The expression arrives on the first call of a scan and must be kept for the rest of it.
    if (*data).Flags & PRJ_CB_DATA_FLAG_ENUM_RESTART_SCAN != 0 || e.expression.is_none() {
        e.next = 0;
        let mut given = read_wide(expression);
        if given.is_empty() {
            given = "*".encode_utf16().collect();
        }
        given.push(0);
        e.expression = Some(given);
    }
    let pattern = e.expression.as_ref().map_or(std::ptr::null(), |p| p.as_ptr());
    let mut added = 0;
    while e.next < e.entries.len() {
        let entry = &e.entries[e.next];
        if !(inst.api.matches)(entry.name.as_ptr(), pattern) {
            e.next += 1;
            continue;
        }
        let hr = (inst.api.fill)(entry.name.as_ptr(), &entry.info, buffer);
        if hr == from_win32(ERROR_INSUFFICIENT_BUFFER) {
            return if added == 0 { hr } else { S_OK };
        }
        if hr < 0 {
            return hr;
        }
        added += 1;
        e.next += 1;
    }
    S_OK
}

unsafe extern "system" fn get_placeholder_info(data: *const PRJ_CALLBACK_DATA) -> HRESULT {
    guarded(|| unsafe { get_placeholder_info_inner(data) })
}

unsafe fn get_placeholder_info_inner(data: *const PRJ_CALLBACK_DATA) -> HRESULT {
    let inst = instance(data);
    let path = rel_path((*data).FilePathName);
    // Held until the placeholder is written, so a sync cannot swap the base in between and
    // then miss a placeholder that arrives afterwards carrying the old version.
    let guard = inst.provider.read_index();
    let index: &Index = &guard;
    let Some(node) = index.lookup(&path) else { return from_win32(ERROR_FILE_NOT_FOUND) };
    if node.path.is_empty() || inst.provider.hidden(&node.path) {
        return from_win32(ERROR_FILE_NOT_FOUND);
    }
    if (*data).TriggeringProcessId == std::process::id() {
        let view = (*data).NamespaceVirtualizationContext as usize;
        let mut probing = PROBING.lock().unwrap_or_else(|e| e.into_inner());
        if refuse_probes(&mut probing, view, &node.path) {
            // ProjFS hands the opener ERROR_INTERNAL_ERROR, not this code, hence the flag.
            return from_win32(ERROR_REQUEST_ABORTED);
        }
    }
    failpoint::hold_once("hold-once-before-found-deleted", &node.path);
    match inst.provider.found_deleted(index, &node.path) {
        Ok(true) => return from_win32(ERROR_FILE_NOT_FOUND),
        Ok(false) => {}
        Err(e) => {
            eprintln!("recording {} as deleted: {e:#}", node.path);
            return E_FAIL;
        }
    }
    if let Err(e) = inst.provider.placing(&node.path) {
        eprintln!("recording {}: {e:#}", node.path);
        return E_FAIL;
    }
    failpoint::exit("exit-after-placing", &node.path);
    let info = placeholder_info(node.file.is_none(), node.file.as_ref(), index.dir_time_ms);
    // The tree's spelling, not the caller's: the server forbids paths differing only by case.
    let name = wide_rel(&node.path);
    let hr = (inst.api.write_placeholder_info)(
        (*data).NamespaceVirtualizationContext,
        name.as_ptr(),
        &info,
        std::mem::size_of::<PRJ_PLACEHOLDER_INFO>() as u32,
    );
    if hr < 0 {
        // Left recorded, a path never on disk would read as deleted at the next start.
        inst.provider.unplacing(&node.path);
    } else {
        inst.provider.placed(&node.path);
        if let Some(log) = &inst.log {
            log.placeholder(&node.path, (*data).TriggeringProcessId, &image_of(data));
        }
    }
    hr
}

unsafe extern "system" fn get_file_data(data: *const PRJ_CALLBACK_DATA, offset: u64, length: u32) -> HRESULT {
    guarded(|| unsafe { get_file_data_inner(data, offset, length) })
}

unsafe fn get_file_data_inner(data: *const PRJ_CALLBACK_DATA, offset: u64, length: u32) -> HRESULT {
    let inst = instance(data);
    let version = (*data).VersionInfo;
    let Some(sha) = (!version.is_null()).then(|| content_id(&*version)).flatten() else { return E_INVALIDARG };
    let bytes = match inst.provider.content(&sha) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("serving {sha}: {e:#}");
            return E_FAIL;
        }
    };
    let (start, end) = (offset as usize, offset as usize + length as usize);
    if end > bytes.len() {
        return E_INVALIDARG;
    }
    let ctx = (*data).NamespaceVirtualizationContext;
    let mut at = start;
    while at < end {
        let n = CHUNK.min(end - at);
        let buf = (inst.api.allocate)(ctx, n);
        if buf.is_null() {
            return E_OUTOFMEMORY;
        }
        std::ptr::copy_nonoverlapping(bytes[at..].as_ptr(), buf as *mut u8, n);
        let hr = (inst.api.write_file_data)(ctx, &(*data).DataStreamId, buf, at as u64, n as u32);
        (inst.api.free)(buf);
        if hr < 0 {
            return hr;
        }
        at += n;
    }
    if let Some(log) = &inst.log {
        log.hydrate(&rel_path((*data).FilePathName), offset, length as u64, (*data).TriggeringProcessId, &image_of(data));
    }
    S_OK
}

unsafe extern "system" fn notification(
    data: *const PRJ_CALLBACK_DATA,
    is_dir: bool,
    kind: PRJ_NOTIFICATION,
    destination: PCWSTR,
    _params: *mut PRJ_NOTIFICATION_PARAMETERS,
) -> HRESULT {
    guarded(|| unsafe { notification_inner(data, is_dir, kind, destination, _params) })
}

/// Set by the tests, so a lost change can be traced in daemon.log.
fn log_notifications() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("NUC_LOG_NOTIFICATIONS").is_some())
}

unsafe fn notification_inner(
    data: *const PRJ_CALLBACK_DATA,
    is_dir: bool,
    kind: PRJ_NOTIFICATION,
    destination: PCWSTR,
    _params: *mut PRJ_NOTIFICATION_PARAMETERS,
) -> HRESULT {
    let inst = instance(data);
    let path = rel_path((*data).FilePathName);
    if log_notifications() {
        let to = if matches!(kind, PRJ_NOTIFICATION_FILE_RENAMED | PRJ_NOTIFICATION_HARDLINK_CREATED) {
            format!(" -> {}", rel_path(destination))
        } else {
            String::new()
        };
        eprintln!("{} notify {kind} {path}{to}", super::db::now_ms());
    }
    match kind {
        // Cutting a placeholder to nothing closes as unmodified, so its conversion is its only
        // report, and that comes before the cut: a status in that instant can read the old bytes.
        PRJ_NOTIFICATION_NEW_FILE_CREATED
        | PRJ_NOTIFICATION_FILE_OVERWRITTEN
        | PRJ_NOTIFICATION_FILE_HANDLE_CLOSED_FILE_MODIFIED
        | PRJ_NOTIFICATION_FILE_PRE_CONVERT_TO_FULL => {
            inst.provider.touched(Touch { path, dir: is_dir, moved: false, from: None, gone: false })
        }
        PRJ_NOTIFICATION_FILE_HANDLE_CLOSED_FILE_DELETED => {
            inst.provider.touched(Touch { path, dir: is_dir, moved: false, from: None, gone: true })
        }
        PRJ_NOTIFICATION_FILE_RENAMED | PRJ_NOTIFICATION_HARDLINK_CREATED => {
            // The destination first: it takes its source through the source's record, which the
            // source's own touch then clears. It can be a placeholder carrying the source's ContentID.
            let to = rel_path(destination);
            inst.provider.touched(Touch { path: to, dir: is_dir, moved: true, from: Some(path.clone()), gone: false });
            let gone = kind == PRJ_NOTIFICATION_FILE_RENAMED;
            inst.provider.touched(Touch { path, dir: is_dir, moved: false, from: None, gone });
        }
        _ => {}
    }
    S_OK
}

const NOTIFY: PRJ_NOTIFY_TYPES = PRJ_NOTIFY_NEW_FILE_CREATED
    | PRJ_NOTIFY_FILE_OVERWRITTEN
    | PRJ_NOTIFY_FILE_HANDLE_CLOSED_FILE_MODIFIED
    | PRJ_NOTIFY_FILE_HANDLE_CLOSED_FILE_DELETED
    | PRJ_NOTIFY_FILE_RENAMED
    | PRJ_NOTIFY_HARDLINK_CREATED
    | PRJ_NOTIFY_FILE_PRE_CONVERT_TO_FULL;

pub struct ProjFs;

impl Backend for ProjFs {
    fn check(&self) -> Result<()> {
        available()
    }

    fn prepare(&self, root: &Path, instance: [u8; 16]) -> Result<()> {
        let api = api()?;
        let id = guid(instance);
        let hr = unsafe { (api.mark)(wide_path(root).as_ptr(), std::ptr::null(), std::ptr::null(), &id) };
        if hr < 0 {
            bail!("marking {} as a view root failed: HRESULT {hr:#010x}", root.display());
        }
        Ok(())
    }

    fn start(&self, root: &Path, _instance: [u8; 16], provider: Arc<dyn Provider>) -> Result<Box<dyn Projection>> {
        let api = api()?;
        let mut inst = Box::new(Instance {
            api,
            provider,
            enumerations: Mutex::new(HashMap::new()),
            callbacks: PRJ_CALLBACKS {
                StartDirectoryEnumerationCallback: Some(start_enumeration),
                EndDirectoryEnumerationCallback: Some(end_enumeration),
                GetDirectoryEnumerationCallback: Some(get_enumeration),
                GetPlaceholderInfoCallback: Some(get_placeholder_info),
                GetFileDataCallback: Some(get_file_data),
                QueryFileNameCallback: None,
                NotificationCallback: Some(notification),
                CancelCommandCallback: None,
            },
            notification_root: vec![0],
            log: crate::hydration::Log::start(root),
        });
        let mut mapping =
            PRJ_NOTIFICATION_MAPPING { NotificationBitMask: NOTIFY, NotificationRoot: inst.notification_root.as_ptr() };
        let options = PRJ_STARTVIRTUALIZING_OPTIONS {
            Flags: PRJ_FLAG_NONE,
            PoolThreadCount: 0,
            ConcurrentThreadCount: 0,
            NotificationMappings: &mut mapping,
            NotificationMappingsCount: 1,
        };
        let mut ctx: PRJ_NAMESPACE_VIRTUALIZATION_CONTEXT = std::ptr::null_mut();
        let callbacks: *const PRJ_CALLBACKS = &inst.callbacks;
        let inst_ptr: *mut Instance = &mut *inst;
        let hr = unsafe { (api.start)(wide_path(root).as_ptr(), callbacks, inst_ptr as *const c_void, &options, &mut ctx) };
        if hr < 0 {
            bail!("starting the view at {} failed: HRESULT {hr:#010x}", root.display());
        }
        Ok(Box::new(Running { api, ctx, root: root.to_path_buf(), inst: Mutex::new(Some(inst)) }))
    }
}

struct Running {
    api: &'static Api,
    ctx: PRJ_NAMESPACE_VIRTUALIZATION_CONTEXT,
    root: PathBuf,
    inst: Mutex<Option<Box<Instance>>>,
}

// The context is an opaque handle ProjFS allows from any thread; Instance is only shared read-only.
unsafe impl Send for Running {}
unsafe impl Sync for Running {}

impl Running {
    fn provider(&self) -> Result<Arc<dyn Provider>> {
        let inst = self.inst.lock().unwrap_or_else(|e| e.into_inner());
        Ok(inst.as_ref().ok_or_else(|| anyhow!("the projection has stopped"))?.provider.clone())
    }

    /// Whether a folder above `path` was deleted: the topmost of them not on disk reads as a
    /// tombstone.
    fn in_deleted_folder(&self, path: &str) -> Result<bool> {
        let mut missing = None;
        let mut at = path;
        while let Some((parent, _)) = at.rsplit_once('/') {
            if on_disk(&self.root, parent)?.is_some() {
                break;
            }
            missing = Some(parent);
            at = parent;
        }
        match missing {
            Some(top) => Ok(self.state(top)? == DiskState::Tombstone),
            None => Ok(false),
        }
    }

    fn in_full_folder(&self, path: &str) -> Result<bool> {
        let Some((parent, _)) = path.rsplit_once('/') else { return Ok(false) };
        is_full(&self.root, parent)
    }

    /// Whether a file has taken the place of a folder above `path`.
    fn under_file(&self, path: &str) -> Result<bool> {
        let Some((parent, _)) = path.rsplit_once('/') else { return Ok(false) };
        Ok(matches!(locate(&self.root, parent)?, Located::UnderFile | Located::Found { dir: false, .. }))
    }

    /// Writes `file` whole, with its time, under a fresh name in the marker folder.
    fn stage(&self, file: &FileInfo) -> Result<PathBuf> {
        let bytes = self.provider()?.content(&file.sha256)?;
        let tmp = fresh(&self.root.join(MARKER_DIR).join(super::TMP_DIR))?;
        std::fs::write(&tmp, &bytes).with_context(|| format!("writing {}", tmp.display()))?;
        let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_millis(file.time_ms.max(0) as u64);
        std::fs::File::options().write(true).open(&tmp)?.set_modified(mtime)?;
        Ok(tmp)
    }

    fn stash_path(&self) -> Result<PathBuf> {
        fresh(&self.root.join(MARKER_DIR).join(super::STASH_DIR))
    }

    /// Moves `tmp` to the empty `full`, whose old file is at `stash`, finishing the change to `path`.
    fn swap_in(&self, provider: &dyn Provider, path: &str, full: &Path, tmp: &Path, stash: &Path) -> Result<Outcome> {
        let moved = move_new(tmp, full);
        if moved.is_err() {
            let _ = std::fs::remove_file(tmp);
        }
        match moved {
            Ok(()) => {
                let _ = std::fs::remove_file(stash);
                provider.changed(path);
                Ok(Outcome::Done)
            }
            // Made by someone else in the moment the path was empty: left to them. The pending
            // record turns it into a conflict.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let _ = std::fs::remove_file(stash);
                Ok(Outcome::Refused)
            }
            Err(e) => Err(e).with_context(|| format!("moving the new {path} into place")),
        }
    }

    fn refused_or(hr: HRESULT, cause: PRJ_UPDATE_FAILURE_CAUSES, what: &str) -> Result<Outcome> {
        if hr == from_win32(ERROR_FILE_SYSTEM_VIRTUALIZATION_INVALID_OPERATION) || (hr < 0 && cause != PRJ_UPDATE_FAILURE_CAUSE_NONE) {
            return Ok(Outcome::Refused);
        }
        if hr < 0 {
            bail!("{what} failed: HRESULT {hr:#010x}");
        }
        Ok(Outcome::Done)
    }
}

impl Projection for Running {
    fn serves_unplaced(&self) -> bool {
        true
    }

    fn hydration(&self) -> Option<crate::hydration::Live> {
        let inst = self.inst.lock().unwrap_or_else(|e| e.into_inner());
        inst.as_ref()?.log.as_ref().map(|log| log.live())
    }

    fn state(&self, path: &str) -> Result<DiskState> {
        let full_path = self.root.join(path.replace('/', "\\"));
        // Nothing is on disk under a folder not on disk (projected, or deleted with its files),
        // so all of it reads as virtual. Asked first: looking inside it would place it.
        if let Some((parent, _)) = path.rsplit_once('/') {
            match locate(&self.root, parent)? {
                Located::Missing => return Ok(DiskState::Virtual),
                // A folder replaced by a file: what was in it is gone.
                Located::UnderFile | Located::Found { dir: false, .. } => return Ok(DiskState::Tombstone),
                Located::Found { dir: true, .. } => {}
            }
        }
        let mut state: PRJ_FILE_STATE = 0;
        let hr = if find(&full_path, true)?.is_some() {
            unsafe { (self.api.state)(wide_path(&full_path).as_ptr(), &mut state) }
        } else {
            from_win32(ERROR_FILE_NOT_FOUND)
        };
        if hr == from_win32(ERROR_FILE_NOT_FOUND) || hr == from_win32(ERROR_PATH_NOT_FOUND) {
            // A listing shows the provider's entry through a tombstone; only an open tells them
            // apart. GetPlaceholderInfo refuses this one rather than place the path, and a
            // tombstone, or a path the projection lacks, fails it with FILE_NOT_FOUND.
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let probe = Probe { id, view: self.ctx as usize, path: super::index::fold(path), refused: false };
            PROBING.lock().unwrap_or_else(|e| e.into_inner()).push(probe);
            let view_name = self.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            failpoint::hold("hold-probe", &format!("{view_name}:{path}"));
            let opened = open_for_query(&full_path);
            let mut probing = PROBING.lock().unwrap_or_else(|e| e.into_inner());
            let refused = match probing.iter().position(|p| p.id == id) {
                Some(i) => probing.swap_remove(i).refused,
                None => false,
            };
            drop(probing);
            return match opened {
                Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => Ok(DiskState::Tombstone),
                Err(_) if refused => Ok(DiskState::Virtual),
                Err(e) if e.raw_os_error() == Some(ERROR_PATH_NOT_FOUND as i32) => Ok(DiskState::Virtual),
                Err(e) => Err(e).with_context(|| format!("probing {path}")),
                Ok(()) => bail!("{path} appeared on disk while its state was read"),
            };
        }
        if hr < 0 {
            bail!("reading the state of {path} failed: HRESULT {hr:#010x}");
        }
        Ok(if state & PRJ_FILE_STATE_TOMBSTONE != 0 {
            DiskState::Tombstone
        } else if state & (PRJ_FILE_STATE_FULL | PRJ_FILE_STATE_DIRTY_PLACEHOLDER) != 0 {
            DiskState::Changed
        } else if state & (PRJ_FILE_STATE_PLACEHOLDER | PRJ_FILE_STATE_HYDRATED_PLACEHOLDER) != 0 {
            DiskState::Clean
        } else {
            DiskState::Changed
        })
    }

    fn update(&self, path: &str, file: &FileInfo, allow: Allow) -> Result<Outcome> {
        if self.under_file(path)? {
            return Ok(Outcome::Refused);
        }
        if let (Allow::Tombstone, Some((parent, _))) = (allow, path.rsplit_once('/')) {
            let dir = self.root.join(parent.replace('/', "\\"));
            // Under a deleted folder: a new folder of the user's holds the file, and nothing is
            // projected into it, so what was deleted with the old one stays deleted.
            if self.in_deleted_folder(path)? {
                std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
            }
        }
        if self.in_full_folder(path)? {
            // Nothing is projected into a folder the user made: only an empty path can be filled,
            // and only whole, so a failed fetch or a kill cannot leave a file that reads as an edit.
            let full = self.root.join(path.replace('/', "\\"));
            let tmp = self.stage(file)?;
            let moved = move_new(&tmp, &full);
            if moved.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            return match moved {
                Ok(()) => Ok(Outcome::Done),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Outcome::Refused),
                Err(e) => Err(e).with_context(|| format!("creating {}", full.display())),
            };
        }
        let info = placeholder_info(false, Some(file), 0);
        let name = wide_rel(path);
        let mut cause: PRJ_UPDATE_FAILURE_CAUSES = PRJ_UPDATE_FAILURE_CAUSE_NONE;
        let hr = unsafe {
            (self.api.update)(
                self.ctx,
                name.as_ptr(),
                &info,
                std::mem::size_of::<PRJ_PLACEHOLDER_INFO>() as u32,
                update_flags(allow),
                &mut cause,
            )
        };
        Self::refused_or(hr, cause, &format!("updating {path}"))
    }

    fn is_dir(&self, path: &str) -> bool {
        matches!(locate(&self.root, path), Ok(Located::Found { dir: true, .. }))
    }

    fn made_here(&self, path: &str) -> bool {
        is_full(&self.root, path).unwrap_or(false)
    }

    fn reset(&self, path: &str) -> Result<Outcome> {
        // Nothing is projected into a folder the user made: a path emptied there stays empty.
        if self.in_full_folder(path)? || self.in_deleted_folder(path)? || self.under_file(path)? {
            return Ok(Outcome::Refused);
        }
        let dir = match locate(&self.root, path)? {
            Located::Found { state, dir } if state & (PRJ_FILE_STATE_FULL | PRJ_FILE_STATE_TOMBSTONE) == 0 => dir,
            _ => return Ok(Outcome::Refused),
        };
        if !dir {
            // Refused by ProjFS once a write has made it full: no read, so no hydration.
            return self.delete(path, Allow::Metadata);
        }
        let dir_time_ms = self.provider()?.index().dir_time_ms;
        // An update carrying the version a folder already has does nothing, so each carries a new
        // one. ProjFS remakes only a folder with nothing of it on disk.
        let mut info = placeholder_info(true, None, dir_time_ms);
        info.VersionInfo.ContentID[..16].copy_from_slice(crate::config::random_hex(8)?.as_bytes());
        let name = wide_rel(path);
        let mut cause: PRJ_UPDATE_FAILURE_CAUSES = PRJ_UPDATE_FAILURE_CAUSE_NONE;
        let hr = unsafe {
            (self.api.update)(
                self.ctx,
                name.as_ptr(),
                &info,
                std::mem::size_of::<PRJ_PLACEHOLDER_INFO>() as u32,
                update_flags(Allow::Metadata),
                &mut cause,
            )
        };
        if hr == from_win32(ERROR_DIR_NOT_EMPTY) {
            return Ok(Outcome::Refused);
        }
        Self::refused_or(hr, cause, &format!("resetting {path}"))
    }

    fn on_disk_entries(&self, into: &dyn Fn(&str) -> bool) -> (Vec<OnDiskEntry>, Vec<(String, String)>) {
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
        let (mut files, mut unlisted) = (Vec::new(), Vec::new());
        let mut dirs = vec![String::new()];
        while let Some(dir) = dirs.pop() {
            let listed = match list_on_disk(&self.root.join(dir.replace('/', "\\"))) {
                Ok(listed) => listed,
                Err(e) => {
                    unlisted.push((dir, format!("listing it: {e}")));
                    continue;
                }
            };
            for (attributes, name, link) in listed {
                let path = if dir.is_empty() { name } else { format!("{dir}/{name}") };
                // What a link points at is outside the view; the scan reports the link itself.
                if link {
                    continue;
                }
                let is_dir = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
                if is_dir && !into(&path) {
                    continue;
                }
                // Listed as on disk, so reading its state places nothing.
                let mut state: PRJ_FILE_STATE = 0;
                let full_path = self.root.join(path.replace('/', "\\"));
                let hr = unsafe { (self.api.state)(wide_path(&full_path).as_ptr(), &mut state) };
                let gone = hr == from_win32(ERROR_FILE_NOT_FOUND) || hr == from_win32(ERROR_PATH_NOT_FOUND);
                if gone || state & PRJ_FILE_STATE_TOMBSTONE != 0 {
                    continue;
                }
                if hr < 0 {
                    unlisted.push((path, format!("reading its state failed: HRESULT {hr:#010x}")));
                    continue;
                }
                let dirty = state & PRJ_FILE_STATE_FULL == 0 && state & PRJ_FILE_STATE_DIRTY_PLACEHOLDER != 0;
                files.push(OnDiskEntry { path: path.clone(), dir: is_dir, dirty });
                if is_dir {
                    dirs.push(path);
                }
            }
        }
        (files, unlisted)
    }

    fn dirty(&self, path: &str) -> Result<bool> {
        let state = on_disk(&self.root, path)?.unwrap_or(0);
        Ok(state & PRJ_FILE_STATE_DIRTY_PLACEHOLDER != 0 && state & PRJ_FILE_STATE_FULL == 0)
    }

    fn delete(&self, path: &str, allow: Allow) -> Result<Outcome> {
        let provider = self.provider()?;
        // Forgotten first: once deleted, an open places it again and must find it unrecorded.
        let forgotten = provider.unplacing(path);
        let name = wide_rel(path);
        let mut cause: PRJ_UPDATE_FAILURE_CAUSES = PRJ_UPDATE_FAILURE_CAUSE_NONE;
        let hr = unsafe { (self.api.delete)(self.ctx, name.as_ptr(), update_flags(allow), &mut cause) };
        if [ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND].into_iter().any(|c| hr == from_win32(c)) {
            return Ok(Outcome::Done);
        }
        let outcome = Self::refused_or(hr, cause, &format!("deleting {path}"));
        if !matches!(outcome, Ok(Outcome::Done)) {
            // Still on disk, as they were.
            for p in &forgotten {
                if provider.placing(p).is_ok() {
                    provider.placed(p);
                }
            }
        }
        outcome
    }

    fn write_if(&self, path: &str, expect: &str, bytes: &[u8]) -> Result<Outcome> {
        let provider = self.provider()?;
        let full = self.root.join(path.replace('/', "\\"));
        // A new file takes the old one's place: written through, the bytes would also reach any
        // hardlink to it, outside the view.
        let tmp = fresh(&self.root.join(MARKER_DIR).join(super::TMP_DIR))?;
        std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
        let stash = self.stash_path()?;
        let record = || {
            provider.changing(path, Some(expect), Some(&sha256_hex(bytes)))?;
            provider.stashing(path, &stash.to_string_lossy())
        };
        let took = replace_if_holds(&full, expect, Some(&stash), record);
        if !matches!(took, Ok(true)) {
            let _ = std::fs::remove_file(&tmp);
            return took.map(|_| Outcome::Refused);
        }
        failpoint::exit("exit-after-handle-delete", path);
        self.swap_in(provider.as_ref(), path, &full, &tmp, &stash)
    }

    fn replace_if(&self, path: &str, expect: Option<&str>, file: Option<&FileInfo>) -> Result<Outcome> {
        // ProjFS projects nothing into a folder the user made, or one made over a deleted folder's
        // tombstone, so a file there must be written out rather than left to the provider.
        let parent_gone = self.in_deleted_folder(path)?;
        let in_full = self.in_full_folder(path)?;
        match (self.state(path)?, expect) {
            (DiskState::Virtual | DiskState::Tombstone, None) if file.is_some() && (in_full || parent_gone) => {
                return self.update(path, file.unwrap(), Allow::Tombstone);
            }
            (DiskState::Virtual, None) => return Ok(Outcome::Done),
            (DiskState::Virtual | DiskState::Tombstone, Some(_)) | (DiskState::Clean | DiskState::Changed, None) => {
                return Ok(Outcome::Refused)
            }
            // Clearing a tombstone there would bring nothing back: ProjFS finds nothing to delete.
            (DiskState::Tombstone, None) if file.is_some() && self.under_file(path)? => return Ok(Outcome::Refused),
            (DiskState::Tombstone, None) => {}
            (DiskState::Clean | DiskState::Changed, Some(expect)) => {
                let provider = self.provider()?;
                let full = self.root.join(path.replace('/', "\\"));
                // Into a folder the user made, the new file is written whole beside it and swapped in.
                let staged = match file {
                    Some(file) if in_full => Some((self.stage(file)?, self.stash_path()?)),
                    _ => None,
                };
                // Each step from here can be split by a kill: the record lets the next start finish
                // it, or report what it finds instead of taking a half-done change for the user's.
                let record = || {
                    provider.changing(path, Some(expect), file.map(|f| f.sha256.as_str()))?;
                    if let Some((_, stash)) = &staged {
                        provider.stashing(path, &stash.to_string_lossy())?;
                    }
                    failpoint::fail_once("fail-after-pending", path)
                };
                let took = replace_if_holds(&full, expect, staged.as_ref().map(|(_, stash)| stash.as_path()), record);
                if !matches!(took, Ok(true)) {
                    if let Some((tmp, _)) = &staged {
                        let _ = std::fs::remove_file(tmp);
                    }
                    return took.map(|_| Outcome::Refused);
                }
                if staged.is_none() {
                    provider.owns_tombstone(path)?;
                }
                failpoint::exit("exit-after-handle-delete", path);
                if let Some((tmp, stash)) = staged {
                    return self.swap_in(provider.as_ref(), path, &full, &tmp, &stash);
                }
                // Without the tombstone the path reads from the provider, whose index is already `file`'s.
                return match self.delete(path, Allow::Tombstone)? {
                    Outcome::Done => {
                        provider.changed(path);
                        Ok(Outcome::Done)
                    }
                    Outcome::Refused => bail!("{path} was removed but its tombstone could not be cleared"),
                };
            }
        }
        match self.delete(path, Allow::Tombstone)? {
            Outcome::Done => Ok(Outcome::Done),
            Outcome::Refused => bail!("{path} was removed but its tombstone could not be cleared"),
        }
    }

    fn stop(&self) {
        let mut inst = self.inst.lock().unwrap_or_else(|e| e.into_inner());
        if inst.is_some() {
            // Returns once in-flight callbacks finish, so the instance can be freed after it.
            unsafe { (self.api.stop)(self.ctx) };
            inst.take();
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two views on one daemon project the same relative paths; one's open must not be taken
    /// for the other's probe.
    #[test]
    fn a_probe_is_refused_only_in_its_own_view() {
        let probe = |id, view| Probe { id, view, path: super::super::index::fold("dir/a.txt"), refused: false };
        let mut probing = vec![probe(0, 1), probe(1, 2)];
        assert!(refuse_probes(&mut probing, 2, "Dir/A.txt"));
        assert_eq!(probing.iter().map(|p| p.refused).collect::<Vec<_>>(), [false, true]);
        assert!(!refuse_probes(&mut probing, 3, "dir/a.txt"));
    }
}
