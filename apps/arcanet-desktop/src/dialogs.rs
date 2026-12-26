//! Native file and folder picker dialogs across Windows, macOS, and Linux.

use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};

/// Run a Win32 common dialog on a dedicated STA thread.
///
/// The GPUI event handler runs on the main UI thread; opening a native modal
/// dialog there enters a nested message loop and re-enters GPUI's window
/// procedure, which can crash the app. A dedicated thread with its own COM STA
/// and message loop keeps the dialog isolated from GPUI.
#[cfg(windows)]
fn run_dialog_on_sta_thread<T, F>(f: F) -> T
where
    T: Default + Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    std::thread::spawn(move || {
        use windows_sys::Win32::System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
        };
        let hr = unsafe {
            CoInitializeEx(
                std::ptr::null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        let result = f();
        if hr >= 0 {
            unsafe { CoUninitialize() };
        }
        result
    })
    .join()
    .unwrap_or_default()
}

#[cfg(windows)]
pub(crate) fn pick_folder_dialog() -> Option<PathBuf> {
    run_dialog_on_sta_thread(show_folder_dialog)
}

#[cfg(windows)]
fn show_folder_dialog() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{
        SHBrowseForFolderW, SHGetPathFromIDListW, BIF_EDITBOX, BIF_NEWDIALOGSTYLE,
        BIF_RETURNONLYFSDIRS, BROWSEINFOW,
    };

    let title: Vec<u16> = "选择 ArcaNet 数据存放位置"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let browse = BROWSEINFOW {
        hwndOwner: std::ptr::null_mut(),
        pidlRoot: std::ptr::null_mut(),
        pszDisplayName: std::ptr::null_mut(),
        lpszTitle: title.as_ptr(),
        ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE | BIF_EDITBOX,
        lpfn: None,
        lParam: 0,
        iImage: 0,
    };
    let pidl = unsafe { SHBrowseForFolderW(&browse) };
    if pidl.is_null() {
        return None;
    }
    let mut buffer = [0u16; 260];
    let ok = unsafe { SHGetPathFromIDListW(pidl, buffer.as_mut_ptr()) };
    unsafe { CoTaskMemFree(pidl as *const _) };
    if ok == 0 {
        return None;
    }
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(PathBuf::from(OsString::from_wide(&buffer[..len])))
}

#[cfg(target_os = "macos")]
pub(crate) fn pick_folder_dialog() -> Option<PathBuf> {
    // `osascript` ships with macOS; `choose folder` is a native Standard Additions
    // dialog. Cancel makes osascript exit non-zero, which maps to None.
    let script = r#"POSIX path of (choose folder with prompt "选择 ArcaNet 数据存放位置")"#;
    let output = Command::new("/usr/bin/osascript")
        .args(["-e", script])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let path = raw.trim().trim_end_matches('/');
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

#[cfg(all(not(windows), not(target_os = "macos")))]
pub(crate) fn pick_folder_dialog() -> Option<PathBuf> {
    None
}

#[cfg(windows)]
pub(crate) fn pick_files_dialog() -> Vec<PathBuf> {
    run_dialog_on_sta_thread(show_files_dialog)
}

#[cfg(windows)]
fn show_files_dialog() -> Vec<PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY,
        OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    let title: Vec<u16> = "选择要上传的文件（可多选）"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut buffer = vec![0u16; 32 * 1024];
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: std::ptr::null_mut(),
        lpstrFile: buffer.as_mut_ptr(),
        nMaxFile: buffer.len() as u32,
        lpstrTitle: title.as_ptr(),
        Flags: OFN_EXPLORER
            | OFN_FILEMUSTEXIST
            | OFN_HIDEREADONLY
            | OFN_PATHMUSTEXIST
            | OFN_ALLOWMULTISELECT,
        ..Default::default()
    };
    let ok = unsafe { GetOpenFileNameW(&mut dialog) };
    if ok == 0 {
        return Vec::new();
    }
    let mut parts: Vec<String> = Vec::new();
    let mut start = 0usize;
    for (i, &c) in buffer.iter().enumerate() {
        if c == 0 {
            if i > start {
                parts.push(String::from_utf16_lossy(&buffer[start..i]));
            }
            if i + 1 >= buffer.len() || buffer[i + 1] == 0 {
                break;
            }
            start = i + 1;
        }
    }
    if parts.is_empty() {
        Vec::new()
    } else if parts.len() == 1 {
        vec![PathBuf::from(parts.remove(0))]
    } else {
        let dir = PathBuf::from(parts.remove(0));
        parts.into_iter().map(|name| dir.join(name)).collect()
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn pick_files_dialog() -> Vec<PathBuf> {
    let script = r#"set theFiles to choose file with prompt "选择要上传的文件（可多选）" with multiple selections allowed
set out to ""
repeat with f in theFiles
set out to out & POSIX path of f & linefeed
end repeat
return out"#;
    let Ok(output) = Command::new("/usr/bin/osascript")
        .args(["-e", script])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .collect()
}

#[cfg(all(not(windows), not(target_os = "macos")))]
pub(crate) fn pick_files_dialog() -> Vec<PathBuf> {
    Vec::new()
}
