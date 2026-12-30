//! Everything that asks Windows something: drives, free space, the user's
//! language, rights, and handing a path to Explorer.

use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::Command;

use burrow_tree::exact_path;

use windows_sys::Win32::Globalization::GetUserDefaultLocaleName;
use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetVolumeInformationW};

/// One drive letter, as the drive picker shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Drive {
    pub letter: char,
    pub label: String,
    pub filesystem: String,
    pub total: u64,
    pub free: u64,
}

impl Drive {
    pub fn is_ntfs(&self) -> bool {
        self.filesystem.eq_ignore_ascii_case("NTFS")
    }

    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.free)
    }
}

fn wide(text: &str) -> Vec<u16> {
    std::ffi::OsStr::new(text)
        .encode_wide()
        .chain(Some(0))
        .collect()
}

/// Every mounted drive letter with a filesystem.
pub fn drives() -> Vec<Drive> {
    ('A'..='Z').filter_map(drive).collect()
}

pub fn drive(letter: char) -> Option<Drive> {
    let root = format!("{letter}:\\");
    if !std::path::Path::new(&root).exists() {
        return None;
    }
    let root_w = wide(&root);

    let mut label = [0u16; 261];
    let mut fs = [0u16; 261];
    let ok = unsafe {
        GetVolumeInformationW(
            root_w.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    };
    if ok == 0 {
        return None;
    }
    let (total, free) = space(letter).unwrap_or((0, 0));
    Some(Drive {
        letter,
        label: from_wide(&label),
        filesystem: from_wide(&fs),
        total,
        free,
    })
}

/// `(total, free)` bytes of a volume.
pub fn space(letter: char) -> Option<(u64, u64)> {
    let root = wide(&format!("{letter}:\\"));
    let (mut available, mut total, mut free) = (0u64, 0u64, 0u64);
    let ok = unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut available, &mut total, &mut free) };
    (ok != 0).then_some((total, free))
}

fn from_wide(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// The drive Windows is installed on — the one that is usually full.
pub fn system_drive() -> char {
    std::env::var("SystemDrive")
        .ok()
        .and_then(|s| s.chars().next())
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or('C')
}

/// The signed-in person's profile folder name, e.g. `pc` for `C:\Users\pc`.
///
/// Taken from `USERPROFILE`, which an elevated copy of Burrow still gets
/// from the person who started it. Without it, the name is left empty — and
/// an empty name matches no profile, so nothing in any profile can be
/// removed. Failing closed is the point.
pub fn profile_name() -> String {
    std::env::var("USERPROFILE")
        .ok()
        .and_then(|p| {
            std::path::Path::new(&p)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_default()
}

/// The user's locale as a BCP-47 tag, e.g. `tr-TR`.
pub fn user_locale() -> Option<String> {
    let mut buffer = [0u16; 85];
    let len = unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), buffer.len() as i32) };
    (len > 0).then(|| from_wide(&buffer))
}

/// Whether this process can read a raw volume — asked directly, by trying.
pub fn is_elevated() -> bool {
    for drive in drives().iter().filter(|d| d.is_ntfs()) {
        match ferret_core::Volume::open(drive.letter) {
            Ok(_) => return true,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => return false,
            Err(_) => continue,
        }
    }
    false
}

/// A program of Windows' own, by its full path inside the Windows folder.
///
/// Never by bare name: that is looked for beside `burrow.exe` first, and in
/// a Downloads folder anything may be lying there under the name of
/// `explorer.exe` — to be run with the administrator rights Burrow has. The
/// folder is asked of Windows and not of the environment, which whoever
/// starts Burrow can set.
fn windows_program(relative: &str) -> Result<PathBuf, String> {
    use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;

    let mut buffer = [0u16; 261];
    let len = unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
    if len == 0 || len as usize >= buffer.len() {
        return Err("open_failed:no Windows folder".into());
    }
    Ok(PathBuf::from(from_wide(&buffer)).join(relative))
}

/// Relaunch with administrator rights. The caller then exits.
pub fn restart_elevated() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("restart_failed:{e}"))?;
    // Single quotes are PowerShell's literal string; an apostrophe in the path
    // must be doubled.
    let quoted = exe.display().to_string().replace('\'', "''");
    Command::new(windows_program(
        r"System32\WindowsPowerShell\v1.0\powershell.exe",
    )?)
    .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command"])
    .arg(format!("Start-Process -FilePath '{quoted}' -Verb RunAs"))
    .spawn()
    .map(|_| ())
    .map_err(|e| format!("restart_failed:{e}"))
}

/// A file's current sizes and modification time, read through the normal
/// filesystem — which, unlike the raw volume, sees what was written a moment
/// ago. `None` when the file is already gone again, which is common: the
/// journal reports work that finished before anyone looked.
pub fn stat(path: &str) -> Option<ferret_core::FileStat> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, FileStandardInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_STANDARD_INFO,
    };

    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(exact_path(path))
        .ok()?;
    let handle = file.as_raw_handle() as _;

    let mut standard: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
    let mut basic: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileStandardInfo,
            &mut standard as *mut _ as *mut _,
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        ) != 0
            && GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                &mut basic as *mut _ as *mut _,
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            ) != 0
    };
    ok.then(|| ferret_core::FileStat {
        size: standard.EndOfFile.max(0) as u64,
        allocated: standard.AllocationSize.max(0) as u64,
        modified: basic.LastWriteTime.max(0) as u64,
    })
}

/// Whether something is at `path`, by that exact name. Only a plain "not
/// there" counts as gone; a file that may not be looked at still exists.
pub fn exists(path: &str) -> bool {
    match std::fs::symlink_metadata(exact_path(path)) {
        Ok(_) => true,
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
    }
}

/// When the file came to be where it is. A copy keeps the original's
/// modification time, so this is what gives a fresh one away.
pub fn created(path: &str) -> Option<std::time::SystemTime> {
    std::fs::symlink_metadata(exact_path(path))
        .ok()?
        .created()
        .ok()
}

/// Whether the shell, handed this path, would act on this very file.
///
/// The recycle bin is only reachable through calls that tidy a path before
/// using it: a dot or space ending a name is dropped, `NUL` is a device,
/// `*` is every file. NTFS allows names like that, and for `notes.` the
/// file that would be removed is its neighbour `notes`.
pub fn names_itself(path: &str) -> bool {
    !path.contains(['*', '?', '/', '\0'])
        && !path.split('\\').any(|part| part.ends_with(['.', ' ']))
        && std::path::absolute(path).is_ok_and(|p| p.as_os_str() == path)
}

/// Whether another program holds the file so that it cannot be moved. Asked
/// by opening it the way a move would; nothing is changed.
fn held(path: &std::path::Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    std::fs::OpenOptions::new()
        .access_mode(DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .is_err_and(|err| err.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32))
}

/// Like [`held`], for anything inside a folder as well. Links are not
/// followed.
fn held_inside(path: PathBuf) -> bool {
    let mut stack = vec![path];
    while let Some(path) = stack.pop() {
        if held(&path) {
            return true;
        }
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            if let Ok(entries) = std::fs::read_dir(&path) {
                stack.extend(entries.flatten().map(|e| e.path()));
            }
        }
    }
    false
}

/// What sending files to the recycle bin achieved.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Recycled {
    pub requested: usize,
    /// Paths that no longer exist afterwards.
    pub gone: usize,
    /// The person cancelled a prompt Windows showed.
    pub aborted: bool,
}

/// Move paths to the recycle bin. Never deletes permanently on its own.
///
/// `FOF_ALLOWUNDO` is what makes this the recycle bin rather than a delete.
/// `FOF_NOCONFIRMATION` skips the "are you sure" the window already asked,
/// but `FOF_WANTNUKEWARNING` takes one case back from it: a file too large
/// for the recycle bin would otherwise be destroyed silently — with this
/// flag, Windows asks first.
///
/// Files in use are left where they are, and so is anything Windows would
/// take for another file ([`names_itself`]); the count of what actually went
/// is measured afterwards rather than trusted from the call.
pub fn recycle(paths: &[String]) -> Recycled {
    let mut result = Recycled {
        requested: paths.len(),
        ..Recycled::default()
    };
    // In chunks, so the double-null list stays a sensible size.
    for chunk in paths.chunks(500) {
        let mut left: Vec<&str> = chunk
            .iter()
            .map(String::as_str)
            // The shell would wait a second for each file in use, only to
            // give up on it: a temp folder full of them takes minutes.
            .filter(|p| names_itself(p) && exists(p) && !held(&exact_path(p)))
            .collect();
        let mut looked_inside = false;
        // Windows stops at the first file it cannot move and leaves the
        // rest of the list untouched. So go on without that one: the first
        // still there, given a call of its own in case it was not to blame.
        while !left.is_empty() {
            if recycle_once(&left) {
                result.aborted = true;
                break;
            }
            let tried = left.len();
            left.retain(|p| exists(p));
            if !looked_inside {
                looked_inside = true;
                left.retain(|p| !held_inside(exact_path(p)));
            }
            if left.is_empty() {
                break;
            }
            let first = left.remove(0);
            if tried > 1 && recycle_once(&[first]) {
                result.aborted = true;
                break;
            }
        }
    }
    result.gone = paths.iter().filter(|p| !exists(p)).count();
    result
}

/// One call to the shell. Returns whether the person cancelled it.
fn recycle_once(paths: &[&str]) -> bool {
    use windows_sys::Win32::UI::Shell::{
        SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
        FOF_WANTNUKEWARNING, FO_DELETE, SHFILEOPSTRUCTW,
    };

    // A list of null-terminated paths, ended by an extra null.
    let mut list: Vec<u16> = Vec::new();
    for path in paths {
        list.extend(std::ffi::OsStr::new(path).encode_wide());
        list.push(0);
    }
    list.push(0);

    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.wFunc = FO_DELETE;
    op.pFrom = list.as_ptr();
    op.fFlags =
        (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING | FOF_SILENT | FOF_NOERRORUI)
            as u16;
    unsafe { SHFileOperationW(&mut op) };
    op.fAnyOperationsAborted != 0
}

/// Open the recycle bin in Explorer, so the person can empty it themselves.
pub fn open_recycle_bin() -> Result<(), String> {
    open("shell:RecycleBinFolder")
}

/// Windows' own Disk Cleanup, which is what removes `Windows.old` properly.
pub fn open_disk_cleanup() -> Result<(), String> {
    Command::new(windows_program(r"System32\cleanmgr.exe")?)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("open_failed:{e}"))
}

/// Unix seconds as `YYYY-MM-DD HH:MM` in the computer's own time zone.
pub fn local_time(unix: u64) -> String {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::Storage::FileSystem::FileTimeToLocalFileTime;

    let ticks = (unix + 11_644_473_600) * 10_000_000;
    let utc = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut local = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let ok = unsafe { FileTimeToLocalFileTime(&utc, &mut local) } != 0;
    let ticks = if ok {
        ((local.dwHighDateTime as u64) << 32) | local.dwLowDateTime as u64
    } else {
        ticks
    };
    let seconds = (ticks / 10_000_000).saturating_sub(11_644_473_600);
    let minutes = (seconds % 86_400) / 60;
    format!(
        "{} {:02}:{:02}",
        crate::format::date(ticks),
        minutes / 60,
        minutes % 60
    )
}

/// Open a file or folder with its default handler.
pub fn open(path: &str) -> Result<(), String> {
    Command::new(windows_program("explorer.exe")?)
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("open_failed:{e}"))
}

/// Open the containing folder with the item selected.
pub fn reveal(path: &str) -> Result<(), String> {
    Command::new(windows_program("explorer.exe")?)
        .arg(format!("/select,{path}"))
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("open_failed:{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of its own under the temp folder, removed afterwards.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir =
                std::env::temp_dir().join(format!("burrow-test-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            // The temp folder may be spelled the short way (RUNNER~1).
            Scratch(dir)
        }

        fn file(&self, name: &str) -> String {
            let path = format!("{}\\{name}", self.0.display());
            std::fs::write(exact_path(&path), b"burrow test").unwrap();
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(exact_path(&self.0.to_string_lossy()));
        }
    }

    #[test]
    fn names_windows_would_change_are_recognised() {
        for good in [r"C:\a\notes.txt", r"C:\a b\.git", r"C:\a\..b", r"C:\ş\ğ"] {
            assert!(names_itself(good), "{good}");
        }
        for bad in [
            r"C:\a\notes.",
            r"C:\a\notes ",
            r"C:\a.\notes",
            r"C:\a\..\b",
            r"C:\a\*",
            "C:/a/b",
            "NUL",
            r"a\b",
        ] {
            assert!(!names_itself(bad), "{bad}");
        }
    }

    #[test]
    fn a_name_ending_in_a_dot_does_not_cost_its_neighbour() {
        let dir = Scratch::new("dot");
        let (plain, dotted) = (dir.file("notes"), dir.file("notes."));
        let result = recycle(std::slice::from_ref(&dotted));
        assert_eq!((result.requested, result.gone), (1, 0));
        assert!(exists(&plain) && exists(&dotted));
    }

    #[test]
    fn a_file_in_use_does_not_hold_back_the_others() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = Scratch::new("locked");
        let paths: Vec<String> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|n| dir.file(n))
            .collect();
        let hold = |path: &String| {
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(path)
                .unwrap()
        };
        let locks = [hold(&paths[1]), hold(&paths[3])];
        let result = recycle(&paths);
        let left: Vec<bool> = paths.iter().map(|p| exists(p)).collect();
        drop(locks);
        assert_eq!(left, [false, true, false, true, false]);
        assert_eq!((result.requested, result.gone), (5, 3));
    }

    #[test]
    fn a_folder_with_a_file_in_use_does_not_either() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = Scratch::new("inside");
        let (before, after) = (dir.file("a"), dir.file("z"));
        let folder = format!("{}\\folder", dir.0.display());
        std::fs::create_dir(&folder).unwrap();
        let inner = dir.file("folder\\inner");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&inner)
            .unwrap();
        let result = recycle(&[before.clone(), folder, after.clone()]);
        let left = [&before, &inner, &after].map(|p| exists(p));
        drop(lock);
        assert_eq!(left, [false, true, false]);
        assert_eq!(result.gone, 2);
    }

    #[test]
    fn windows_programs_are_named_in_full() {
        for name in [
            "explorer.exe",
            r"System32\cleanmgr.exe",
            r"System32\WindowsPowerShell\v1.0\powershell.exe",
        ] {
            let path = windows_program(name).unwrap();
            assert!(path.is_absolute() && path.ends_with(name), "{path:?}");
        }
        assert!(windows_program("explorer.exe").unwrap().exists());
    }
}
