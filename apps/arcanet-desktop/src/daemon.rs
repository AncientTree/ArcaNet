//! Managed `arcanet-node` lifecycle, HTTP API calls, shared app state, tray, and sanitization helpers.

use crate::app::DesktopApp;
use crate::{memory, platform_window, single_instance, tray};
use arcanet_config::Config;
use gpui_kit::component::input::InputState;
use gpui_kit::*;
use std::{
    cell::{Cell, RefCell},
    io::{Read, Write},
    net::TcpStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    rc::Rc,
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

pub(crate) fn load_config() -> (Config, PathBuf) {
    Config::load(None)
        .unwrap_or_else(|_| (Config::default(), arcanet_config::default_config_path()))
}

/// Load the desktop config. For `--minimized` launches (including login
/// autostart) or when the CWD is the Windows system directory, a relative data
/// directory is resolved against the executable directory so it can never land
/// in System32. A normal manual launch keeps the historical CWD-relative rule.
pub(crate) fn load_desktop_config(minimized: bool) -> (Config, PathBuf) {
    let (mut config, path) = load_config();
    let cwd_is_system_dir = std::env::current_dir()
        .map(|dir| {
            let normalized = dir
                .to_string_lossy()
                .replace('/', "\\")
                .to_ascii_lowercase();
            cfg!(windows)
                && (normalized.contains("\\windows\\system32") || normalized.ends_with("\\windows"))
        })
        .unwrap_or(true);
    if config.identity.data_dir.is_relative() && (minimized || cwd_is_system_dir) {
        let base = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .filter(|dir| !dir.as_os_str().is_empty())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        config.identity.data_dir = base.join(&config.identity.data_dir);
    }
    if let Err(e) = config.ensure_ledger_section(&path) {
        eprintln!("初始化 [ledger] 配置失败（已忽略，不影响原有功能）: {e}");
    }
    (config, path)
}

pub(crate) fn node_binary() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("ARCANET_NODE_BIN") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
    }
    let name = if cfg!(windows) {
        "arcanet-node.exe"
    } else {
        "arcanet-node"
    };
    let exe = std::env::current_exe().map_err(|e| format!("无法定位桌面程序路径: {e}"))?;
    let sibling = exe
        .parent()
        .map(|dir| dir.join(name))
        .unwrap_or_else(|| PathBuf::from(name));
    if sibling.is_file() {
        return Ok(sibling);
    }
    Err(format!(
        "找不到 arcanet-node 可执行文件（期望位于 {}）。请将它与桌面程序放在同一目录，或设置环境变量 ARCANET_NODE_BIN。",
        sibling.display()
    ))
}

pub(crate) fn api_connect_addr(bind: &str) -> String {
    match bind.rsplit_once(':') {
        Some((_, port)) if !port.is_empty() => format!("127.0.0.1:{port}"),
        _ => bind.to_string(),
    }
}

/// Minimal HTTP/1.1 client for the loopback daemon API.
pub(crate) fn http_call(addr: &str, method: &str, path: &str, body: Option<&str>) -> Result<String, String> {
    let mut stream = TcpStream::connect(addr).map_err(|e| format!("连接 {addr} 失败: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let payload = body.unwrap_or("");
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
        payload.len()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("发送请求失败: {e}"))?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|e| format!("读取响应失败: {e}"))?;
    let text = String::from_utf8_lossy(&response);
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        return Err("HTTP 响应格式异常".into());
    };
    let status_line = head.lines().next().unwrap_or("");
    let ok = status_line
        .split_whitespace()
        .nth(1)
        .map(|code| code.starts_with('2'))
        .unwrap_or(false);
    if ok {
        Ok(body.to_string())
    } else {
        Err(format!("HTTP {status_line}: {body}"))
    }
}

pub(crate) fn spawn_node_process(config_path: &Path, data_dir: &Path) -> Result<Child, String> {
    let bin = node_binary()?;
    std::fs::create_dir_all(data_dir).map_err(|e| format!("创建数据目录失败: {e}"))?;
    let log_path = data_dir.join("node.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| format!("打开节点日志失败 {}: {e}", log_path.display()))?;
    let log_err = log
        .try_clone()
        .map_err(|e| format!("复制节点日志句柄失败: {e}"))?;
    let mut command = Command::new(&bin);
    command
        .arg("run")
        .arg("--config")
        .arg(config_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        .env("NO_COLOR", "1")
        .env("ARCANET_PARENT_PID", std::process::id().to_string());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .spawn()
        .map_err(|e| format!("启动常驻节点失败 {}: {e}", bin.display()))
}

#[derive(Clone, Default)]
pub(crate) struct PeerView {
    pub(crate) peer_id: String,
    pub(crate) is_relay: bool,
    pub(crate) rtt_ms: Option<u64>,
    pub(crate) via_relay: bool,
}

#[derive(Clone, Default)]
pub(crate) struct DaemonView {
    pub(crate) api_online: bool,
    pub(crate) running: bool,
    pub(crate) peer_id: String,
    pub(crate) connected_peers: Vec<PeerView>,
    pub(crate) online_peers: usize,
    pub(crate) online_relays: usize,
    pub(crate) current_task: Option<String>,
    pub(crate) last_result: Option<String>,
    pub(crate) task_progress: Option<ProgressView>,
}

#[derive(Clone, Default)]
pub(crate) struct ProgressView {
    pub(crate) phase: String,
    pub(crate) current: usize,
    pub(crate) total: usize,
    pub(crate) imported: usize,
    pub(crate) failed: usize,
    pub(crate) skipped_existing: usize,
    pub(crate) skipped_large: usize,
    pub(crate) skipped_quota: usize,
    pub(crate) current_file: Option<String>,
}

pub(crate) enum AppEvent {
    ShowWindow,
    Quit,
    Memory(memory::MemorySample),
    NodeStarted {
        owned: bool,
        child: Option<Child>,
        pid: u32,
        body: Option<String>,
        error: Option<String>,
    },
}

#[derive(Clone)]
pub(crate) struct Shared {
    pub(crate) config_path: PathBuf,
    pub(crate) config: Rc<RefCell<Config>>,
    pub(crate) api_addr: Rc<RefCell<String>>,
    pub(crate) node_child: Rc<RefCell<Option<Child>>>,
    pub(crate) node_owned: Rc<Cell<bool>>,
    pub(crate) node_starting: Rc<Cell<bool>>,
    pub(crate) node_pid: Arc<AtomicU32>,
    pub(crate) close_to_tray: Rc<Cell<bool>>,
    pub(crate) window_hidden: Rc<Cell<bool>>,
    pub(crate) quitting: Rc<Cell<bool>>,
    pub(crate) tray: Rc<RefCell<Option<tray::TrayHandle>>>,
    pub(crate) status: Arc<Mutex<tray::TrayStatus>>,
    pub(crate) memory: Rc<Cell<Option<memory::MemorySample>>>,
    pub(crate) window_handle: Rc<RefCell<Option<AnyWindowHandle>>>,
    pub(crate) window_opening: Rc<Cell<bool>>,
    pub(crate) view: Rc<RefCell<Option<Entity<DesktopApp>>>>,
    pub(crate) cmd_tx: mpsc::Sender<AppEvent>,
    pub(crate) _instance_guard: Rc<single_instance::InstanceGuard>,
}

impl Shared {
    pub(crate) fn new(
        config: Config,
        config_path: PathBuf,
        cmd_tx: mpsc::Sender<AppEvent>,
        instance_guard: single_instance::InstanceGuard,
    ) -> Self {
        let api_addr = api_connect_addr(&config.api.bind);
        let close_to_tray = config.ui.close_to_tray;
        Self {
            config_path,
            config: Rc::new(RefCell::new(config)),
            api_addr: Rc::new(RefCell::new(api_addr)),
            node_child: Rc::new(RefCell::new(None)),
            node_owned: Rc::new(Cell::new(false)),
            node_starting: Rc::new(Cell::new(false)),
            node_pid: Arc::new(AtomicU32::new(0)),
            close_to_tray: Rc::new(Cell::new(close_to_tray)),
            window_hidden: Rc::new(Cell::new(false)),
            quitting: Rc::new(Cell::new(false)),
            tray: Rc::new(RefCell::new(None)),
            status: Arc::new(Mutex::new(tray::TrayStatus::default())),
            memory: Rc::new(Cell::new(None)),
            window_handle: Rc::new(RefCell::new(None)),
            window_opening: Rc::new(Cell::new(false)),
            view: Rc::new(RefCell::new(None)),
            cmd_tx,
            _instance_guard: Rc::new(instance_guard),
        }
    }
}

pub(crate) fn normalize_download_alias(input: &str) -> String {
    let trimmed = input.trim();
    let hex = trimmed
        .strip_prefix("md5:")
        .or_else(|| trimmed.strip_prefix("MD5:"))
        .unwrap_or(trimmed);
    if hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("md5:{}", hex.to_ascii_lowercase())
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn split_tag_text(value: &str) -> Vec<String> {
    value
        .split(['\n', ',', ';'])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(String::from)
        .collect()
}

pub(crate) fn validate_bootstrap_tag(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    trimmed
        .parse::<multiaddr::Multiaddr>()
        .map(|_| trimmed.to_string())
        .map_err(|e| format!("无效中继地址 {trimmed:?}: {e}"))
}

pub(crate) fn validate_target_tag(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    trimmed
        .parse::<libp2p_identity::PeerId>()
        .map(|peer| peer.to_string())
        .map_err(|e| format!("无效 PeerId {trimmed:?}: {e}"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TagKind {
    Bootstrap,
    Target,
}

pub(crate) struct TagEditorData<'a> {
    pub(crate) title: &'static str,
    pub(crate) kind: TagKind,
    pub(crate) tags: &'a [String],
    pub(crate) draft: &'a Entity<InputState>,
    pub(crate) draft_text: &'a str,
    pub(crate) error: Option<&'a str>,
}

/// Hide the local account name from UI text and logs (e.g. C:\Users\Alice -> HOME).
pub(crate) fn redact_text(text: &str) -> String {
    let mut out = text.to_string();
    if let Some(home) = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .and_then(|v| v.into_string().ok())
        .filter(|v| !v.is_empty())
    {
        let normalized = home.replace('\\', "/");
        out = out.replace(&home, "HOME").replace(&normalized, "HOME");
    }
    if let Some(user) = std::env::var_os("USERNAME")
        .or_else(|| std::env::var_os("USER"))
        .and_then(|v| v.into_string().ok())
        .filter(|v| !v.is_empty())
    {
        out = out
            .replace(&format!("C:\\Users\\{user}"), "HOME")
            .replace(&format!("C:/Users/{user}"), "HOME");
    }
    out
}

pub(crate) fn redact_path(path: &Path) -> String {
    redact_text(&path.display().to_string())
}

pub(crate) fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if matches!(chars.peek(), Some('[')) {
                chars.next();
                while let Some(&next) = chars.peek() {
                    chars.next();
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

pub(crate) fn bootstrap_host(addr: &str) -> String {
    let parts: Vec<&str> = addr.split('/').collect();
    for i in 0..parts.len().saturating_sub(1) {
        if matches!(parts[i], "ip4" | "ip6" | "dns4" | "dns6" | "dns") {
            let port = parts
                .iter()
                .position(|p| *p == "udp" || *p == "tcp")
                .and_then(|idx| parts.get(idx + 1))
                .copied()
                .unwrap_or("");
            return if port.is_empty() {
                parts[i + 1].to_string()
            } else {
                format!("{}:{port}", parts[i + 1])
            };
        }
    }
    addr.to_string()
}

pub(crate) fn kill_managed_child(slot: &Rc<RefCell<Option<Child>>>) -> bool {
    if let Ok(mut slot) = slot.try_borrow_mut() {
        if let Some(mut child) = slot.take() {
            let _ = child.kill();
            let _ = child.wait();
            return true;
        }
    }
    false
}


pub(crate) fn status_is_running(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value.pointer("/daemon/running").and_then(|v| v.as_bool()))
        .unwrap_or(false)
}

pub(crate) fn cleanup_resources(shared: &Shared) {
    shared.node_owned.set(false);
    shared.node_pid.store(0, Ordering::Relaxed);
    kill_managed_child(&shared.node_child);
    drop(shared.tray.borrow_mut().take());
}

pub(crate) fn request_quit(cx: &mut App, shared: &Shared) {
    if shared.quitting.replace(true) {
        return;
    }
    cleanup_resources(shared);
    cx.quit();
}

pub(crate) fn update_tray(shared: &Shared) {
    let status = shared
        .status
        .lock()
        .map(|status| status.clone())
        .unwrap_or_default();
    if let Some(tray) = shared.tray.borrow().as_ref() {
        tray.update(&status, shared.memory.get());
    }
}

pub(crate) fn start_headless_node(shared: &Shared) {
    if shared.node_starting.get() || shared.node_owned.get() || shared.node_child.borrow().is_some()
    {
        return;
    }
    shared.node_starting.set(true);
    let config_path = shared.config_path.clone();
    let data_dir = shared.config.borrow().identity.data_dir.clone();
    let addr = shared.api_addr.borrow().clone();
    let tx = shared.cmd_tx.clone();
    std::thread::Builder::new()
        .name("arcanet-node-start".into())
        .spawn(move || {
            if let Ok(body) = http_call(&addr, "GET", "/api/v1/status", None) {
                if status_is_running(&body) {
                    let _ = tx.send(AppEvent::NodeStarted {
                        owned: false,
                        child: None,
                        pid: 0,
                        body: Some(body),
                        error: None,
                    });
                    return;
                }
            }
            let mut child = match spawn_node_process(&config_path, &data_dir) {
                Ok(child) => child,
                Err(error) => {
                    let _ = tx.send(AppEvent::NodeStarted {
                        owned: false,
                        child: None,
                        pid: 0,
                        body: None,
                        error: Some(error),
                    });
                    return;
                }
            };
            let pid = child.id();
            for _ in 0..30 {
                std::thread::sleep(Duration::from_millis(500));
                if let Ok(body) = http_call(&addr, "GET", "/api/v1/status", None) {
                    if status_is_running(&body) {
                        let _ = tx.send(AppEvent::NodeStarted {
                            owned: true,
                            child: Some(child),
                            pid,
                            body: Some(body),
                            error: None,
                        });
                        return;
                    }
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            let _ = tx.send(AppEvent::NodeStarted {
                owned: false,
                child: None,
                pid: 0,
                body: None,
                error: Some("等待常驻节点上线超时，请查看 data_dir/node.log".into()),
            });
        })
        .ok();
}

pub(crate) fn start_tray_status_poller(shared: Shared) {
    let addr = shared.api_addr.borrow().clone();
    let status_slot = shared.status.clone();
    std::thread::Builder::new()
        .name("arcanet-tray-status".into())
        .spawn(move || loop {
            let next = match http_call(&addr, "GET", "/api/v1/status", None) {
                Ok(body) => serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .map(|value| {
                        let daemon = value.get("daemon").cloned().unwrap_or_default();
                        let running = daemon
                            .get("running")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let online_peers = daemon
                            .get("online_peers")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as usize;
                        tray::TrayStatus {
                            online: running,
                            online_peers,
                        }
                    })
                    .unwrap_or_default(),
                Err(_) => tray::TrayStatus::default(),
            };
            if let Ok(mut guard) = status_slot.lock() {
                *guard = next;
            }
            std::thread::sleep(Duration::from_secs(3));
        })
        .ok();
}

pub(crate) fn start_memory_sampler(node_pid: Arc<AtomicU32>, tx: mpsc::Sender<AppEvent>) {
    std::thread::Builder::new()
        .name("arcanet-memory-sample".into())
        .spawn(move || loop {
            let sample = memory::sample_memory(node_pid.load(Ordering::Relaxed));
            if tx.send(AppEvent::Memory(sample)).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_secs(5));
        })
        .ok();
}

pub(crate) fn show_existing_window(cx: &mut App, shared: &Shared, handle: AnyWindowHandle) {
    let _ = handle.update(cx, |_root, window, cx| {
        platform_window::show_window(window, cx);
    });
    shared.window_hidden.set(false);
    if let Some(view) = shared.view.borrow().as_ref().cloned() {
        view.update(cx, |app, cx| {
            app.refreshing = false;
            app.refresh_node_now(cx);
            cx.notify();
        });
    }
    cx.refresh_windows();
}

pub(crate) fn open_main_window(cx: &mut App, shared: &Shared) {
    if let Some(handle) = *shared.window_handle.borrow() {
        show_existing_window(cx, shared, handle);
        return;
    }
    if shared.window_opening.replace(true) {
        return;
    }
    let window_options = WindowOptions {
        window_bounds: Some(WindowBounds::centered(None, size(px(1280.), px(800.)), cx)),
        ..Default::default()
    };
    let build_shared = shared.clone();
    let task = gpui_kit::open_window(window_options, cx, move |window, cx| {
        let view = cx.new(|cx| DesktopApp::new(window, cx, build_shared.clone()));
        *build_shared.view.borrow_mut() = Some(view.clone());
        *build_shared.window_handle.borrow_mut() = Some(window.window_handle());
        build_shared.window_hidden.set(false);
        view
    });
    let task_shared = shared.clone();
    cx.spawn(async move |cx| match task.await {
        Ok((handle, _view)) => {
            cx.update(|cx| {
                task_shared.window_opening.set(false);
                show_existing_window(cx, &task_shared, handle);
            });
        }
        Err(e) => {
            task_shared.window_opening.set(false);
            eprintln!("打开主窗口失败: {e}");
        }
    })
    .detach();
}

pub(crate) fn process_events(cx: &mut App, shared: &Shared, rx: &mpsc::Receiver<AppEvent>) {
    while let Ok(event) = rx.try_recv() {
        match event {
            AppEvent::ShowWindow => {
                if let Some(handle) = *shared.window_handle.borrow() {
                    show_existing_window(cx, shared, handle);
                } else {
                    open_main_window(cx, shared);
                }
            }
            AppEvent::Quit => request_quit(cx, shared),
            AppEvent::Memory(sample) => {
                shared.memory.set(Some(sample));
                update_tray(shared);
            }
            AppEvent::NodeStarted {
                owned,
                child,
                pid,
                body,
                error,
            } => {
                shared.node_starting.set(false);
                if let Some(error) = error {
                    eprintln!("常驻节点启动失败: {error}");
                    if let Some(view) = shared.view.borrow().as_ref().cloned() {
                        view.update(cx, |app, cx| {
                            app.append_log(&format!("节点启动失败: {error}"));
                            app.busy = false;
                            cx.notify();
                        });
                    }
                    continue;
                }
                shared.node_owned.set(owned);
                if owned {
                    if let Some(child) = child {
                        shared.node_pid.store(pid, Ordering::Relaxed);
                        *shared.node_child.borrow_mut() = Some(child);
                    }
                }
                if let Some(view) = shared.view.borrow().as_ref().cloned() {
                    view.update(cx, |app, cx| {
                        if owned {
                            app.append_log("常驻节点已启动（GUI 托管，同一 identity.key）");
                        } else {
                            app.append_log("已附着到正在运行的 CLI 节点（同一 identity.key）");
                        }
                        if let Some(body) = body {
                            app.apply_daemon_status(Ok(body), cx);
                        }
                        cx.notify();
                    });
                }
            }
        }
    }
}
