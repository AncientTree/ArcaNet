//! Single-instance lock and wake-up channel.
//!
//! The first instance owns a per-user OS lock (named mutex + named pipe on
//! Windows, a Unix domain socket elsewhere). Later launches send `show` to the
//! existing instance and exit without spawning another node.

use std::sync::mpsc::Sender;

use crate::AppEvent;

pub enum AcquireResult {
    Primary(InstanceGuard),
    AlreadyRunning,
}

/// Keeps the single-instance primitive alive for the lifetime of the process.
pub struct InstanceGuard {
    #[cfg(windows)]
    _mutex: windows_sys::Win32::Foundation::HANDLE,
    #[cfg(unix)]
    socket_path: std::path::PathBuf,
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self._mutex);
        }
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

fn instance_key() -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::env::var_os("USERNAME")
        .or_else(|| std::env::var_os("USER"))
        .hash(&mut hasher);
    arcanet_config::default_config_path().hash(&mut hasher);
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "user".into());
    let user: String = user
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("{user}-{:016x}", hasher.finish())
}

pub fn acquire(cmd_tx: Sender<AppEvent>) -> Result<AcquireResult, String> {
    #[cfg(windows)]
    {
        windows_impl::acquire(cmd_tx)
    }
    #[cfg(unix)]
    {
        unix_impl::acquire(cmd_tx)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = cmd_tx;
        Ok(AcquireResult::Primary(InstanceGuard {}))
    }
}

#[cfg(windows)]
mod windows_impl {
    use std::{sync::mpsc::Sender, time::Duration};

    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, GetLastError, SetLastError, ERROR_ALREADY_EXISTS, ERROR_PIPE_CONNECTED,
            GENERIC_WRITE, INVALID_HANDLE_VALUE,
        },
        Storage::FileSystem::{CreateFileW, ReadFile, WriteFile, OPEN_EXISTING},
        System::{
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
                PIPE_TYPE_BYTE, PIPE_WAIT,
            },
            Threading::CreateMutexW,
        },
        UI::WindowsAndMessaging::AllowSetForegroundWindow,
    };

    use super::{AcquireResult, AppEvent, InstanceGuard};

    const PIPE_ACCESS_INBOUND: u32 = 1;
    const ASFW_ANY: u32 = 0xFFFF_FFFF;

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn acquire(cmd_tx: Sender<AppEvent>) -> Result<AcquireResult, String> {
        let key = super::instance_key();
        let mutex_name = wide(&format!("Local\\ArcaNetDesktop-{key}"));
        let pipe_name = format!("\\\\.\\pipe\\arcanet-desktop-{key}");
        let pipe_wide = wide(&pipe_name);

        unsafe {
            SetLastError(0);
            let mutex = CreateMutexW(std::ptr::null(), 1, mutex_name.as_ptr());
            if mutex.is_null() {
                return Err("创建单实例 Mutex 失败".into());
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(mutex);
                if wake_existing(&pipe_wide) {
                    return Ok(AcquireResult::AlreadyRunning);
                }
                // Existing instance is starting up or blocked; wait briefly and retry.
                for _ in 0..20 {
                    std::thread::sleep(Duration::from_millis(100));
                    if wake_existing(&pipe_wide) {
                        return Ok(AcquireResult::AlreadyRunning);
                    }
                }
                return Ok(AcquireResult::AlreadyRunning);
            }

            // This process owns the mutex; start the pipe server on a helper thread.
            let guard = InstanceGuard { _mutex: mutex };
            std::thread::Builder::new()
                .name("arcanet-single-instance".into())
                .spawn(move || pipe_server(pipe_wide, cmd_tx))
                .map_err(|e| format!("启动单实例监听线程失败: {e}"))?;
            Ok(AcquireResult::Primary(guard))
        }
    }

    fn wake_existing(pipe_wide: &[u16]) -> bool {
        unsafe {
            let handle = CreateFileW(
                pipe_wide.as_ptr(),
                GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            );
            if handle == INVALID_HANDLE_VALUE || handle.is_null() {
                return false;
            }
            // The second process is in the foreground; allow the first one to
            // raise its window after it receives this command.
            AllowSetForegroundWindow(ASFW_ANY);
            let command = b"show\n";
            let mut written = 0u32;
            let ok = WriteFile(
                handle,
                command.as_ptr(),
                command.len() as u32,
                &mut written,
                std::ptr::null_mut(),
            );
            CloseHandle(handle);
            ok != 0
        }
    }

    fn pipe_server(pipe_wide: Vec<u16>, cmd_tx: Sender<AppEvent>) {
        let pipe = unsafe {
            CreateNamedPipeW(
                pipe_wide.as_ptr(),
                PIPE_ACCESS_INBOUND,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                0,
                256,
                0,
                std::ptr::null(),
            )
        };
        if pipe == INVALID_HANDLE_VALUE || pipe.is_null() {
            return;
        }
        loop {
            let connected = unsafe {
                let ok = ConnectNamedPipe(pipe, std::ptr::null_mut());
                ok != 0 || GetLastError() == ERROR_PIPE_CONNECTED
            };
            if connected {
                let mut buffer = [0u8; 64];
                let mut read = 0u32;
                unsafe {
                    let _ = ReadFile(
                        pipe,
                        buffer.as_mut_ptr(),
                        buffer.len() as u32,
                        &mut read,
                        std::ptr::null_mut(),
                    );
                }
                if read > 0 && cmd_tx.send(AppEvent::ShowWindow).is_err() {
                    break;
                }
                unsafe {
                    let _ = DisconnectNamedPipe(pipe);
                }
            } else {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        unsafe {
            CloseHandle(pipe);
        }
    }
}

#[cfg(unix)]
mod unix_impl {
    use std::{
        io::Write,
        os::unix::net::{UnixListener, UnixStream},
        sync::mpsc::Sender,
        time::Duration,
    };

    use super::{AcquireResult, AppEvent, InstanceGuard};

    fn socket_path() -> std::path::PathBuf {
        arcanet_config::default_config_path()
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("arcanet-desktop.sock")
    }

    fn send_show(path: &std::path::Path) -> bool {
        UnixStream::connect(path)
            .and_then(|mut stream| {
                stream.write_all(b"show\n")?;
                stream.flush()
            })
            .is_ok()
    }

    pub fn acquire(cmd_tx: Sender<AppEvent>) -> Result<AcquireResult, String> {
        let path = socket_path();
        if send_show(&path) {
            return Ok(AcquireResult::AlreadyRunning);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建单实例目录失败: {e}"))?;
        }
        let _ = std::fs::remove_file(&path);
        let listener = match UnixListener::bind(&path) {
            Ok(listener) => listener,
            Err(_) => {
                // Another process won the race; give it a moment to start listening.
                for _ in 0..20 {
                    if send_show(&path) {
                        return Ok(AcquireResult::AlreadyRunning);
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                return Err("无法建立单实例监听 socket".into());
            }
        };
        let guard = InstanceGuard { socket_path: path };
        std::thread::Builder::new()
            .name("arcanet-single-instance".into())
            .spawn(move || {
                for stream in listener.incoming().flatten() {
                    let mut buffer = [0u8; 64];
                    use std::io::Read;
                    let mut stream = stream;
                    if stream.read(&mut buffer).unwrap_or(0) > 0 {
                        if cmd_tx.send(AppEvent::ShowWindow).is_err() {
                            break;
                        }
                    }
                }
            })
            .map_err(|e| format!("启动单实例监听线程失败: {e}"))?;
        Ok(AcquireResult::Primary(guard))
    }
}
