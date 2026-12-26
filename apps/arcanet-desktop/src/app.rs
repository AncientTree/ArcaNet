//! Core `DesktopApp` state, navigation shell, status polling, and daemon task dispatch.

use crate::daemon::{
    api_connect_addr, http_call, kill_managed_child, redact_text, spawn_node_process, strip_ansi,
    DaemonView, PeerView, ProgressView, Shared,
};
use crate::ledger_view::{peer_id_display_parts, DownloadQuoteView, LedgerView};
use crate::library::{
    compute_dashboard, filter_books, load_books_cached, BookRow, DashboardStats,
};
use crate::platform_window;
use crate::ui::{
    apply_app_theme, format_gib, format_progress_line, format_size, ghost_button, hex_color,
    task_result_tag, theme_mode_for, truncate_display,
};
use arcanet_config::{Config, NodeMode};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{InputEvent, InputState},
    scroll::ScrollableElement,
    v_flex, ActiveTheme as _, Icon, Sizable as _, StyledExt as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    process::Child,
    rc::Rc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Page {
    Dashboard,
    Library,
    Download,
    Upload,
    Network,
    Ledger,
    Settings,
    Diagnostics,
}

impl Page {
    const ALL: [Page; 8] = [
        Page::Dashboard,
        Page::Library,
        Page::Download,
        Page::Upload,
        Page::Network,
        Page::Ledger,
        Page::Settings,
        Page::Diagnostics,
    ];

    fn title(self) -> &'static str {
        match self {
            Page::Dashboard => "Dashboard",
            Page::Library => "本地书目",
            Page::Download => "获取 / 下载",
            Page::Upload => "上传 / 分享",
            Page::Network => "网络维护",
            Page::Ledger => "Arca Credit",
            Page::Settings => "设置",
            Page::Diagnostics => "诊断 / 日志",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Page::Dashboard => IconName::LayoutDashboard,
            Page::Library => IconName::BookOpen,
            Page::Download => IconName::Download,
            Page::Upload => IconName::Upload,
            Page::Network => IconName::ArrowLeftRight,
            Page::Ledger => IconName::Coins,
            Page::Settings => IconName::Settings,
            Page::Diagnostics => IconName::Terminal,
        }
    }
}

#[derive(Clone)]
pub(crate) struct UploadFileEntry {
    pub(crate) path: String,
    pub(crate) input: Entity<InputState>,
}

pub(crate) struct DesktopApp {
    pub(crate) config: Config,
    pub(crate) config_path: PathBuf,
    pub(crate) page: Page,
    // Library
    pub(crate) input_state: Entity<InputState>,
    pub(crate) all_books: Rc<Vec<BookRow>>,
    pub(crate) rows: Rc<Vec<BookRow>>,
    pub(crate) library_page: usize,
    // Download / upload forms
    pub(crate) download_alias: Entity<InputState>,
    pub(crate) download_output: Entity<InputState>,
    pub(crate) upload_files: Vec<UploadFileEntry>,
    pub(crate) import_pack: Entity<InputState>,
    pub(crate) import_metadata: Entity<InputState>,
    // Ledger transfer form
    pub(crate) ledger_to: Entity<InputState>,
    pub(crate) ledger_amount: Entity<InputState>,
    // Settings form
    pub(crate) cfg_data_dir: Entity<InputState>,
    pub(crate) cfg_quota_gb: Entity<InputState>,
    pub(crate) cfg_mode: NodeMode,
    pub(crate) cfg_port: Entity<InputState>,
    pub(crate) cfg_public_ip: Entity<InputState>,
    pub(crate) bootstrap_tags: Vec<String>,
    pub(crate) bootstrap_draft: Entity<InputState>,
    pub(crate) bootstrap_error: Option<String>,
    pub(crate) target_tags: Vec<String>,
    pub(crate) target_draft: Entity<InputState>,
    pub(crate) target_error: Option<String>,
    pub(crate) cfg_volunteer_name: Entity<InputState>,
    pub(crate) cfg_language: String,
    pub(crate) cfg_log_level: String,
    pub(crate) cfg_theme: String,
    pub(crate) cfg_auto_start: Rc<Cell<bool>>,
    pub(crate) cfg_close_to_tray: Rc<Cell<bool>>,
    pub(crate) cfg_max_file_size_enabled: Rc<Cell<bool>>,
    pub(crate) cfg_max_file_size_mb: Entity<InputState>,
    pub(crate) consent: Rc<Cell<bool>>,
    pub(crate) shared: Shared,
    // Runtime state
    pub(crate) dashboard: DashboardStats,
    pub(crate) ledger: LedgerView,
    pub(crate) download_quote: DownloadQuoteView,
    pub(crate) daemon: DaemonView,
    pub(crate) api_addr: String,
    pub(crate) node_child: Rc<RefCell<Option<Child>>>,
    pub(crate) node_owned: Rc<Cell<bool>>,
    pub(crate) node_starting: Rc<Cell<bool>>,
    pub(crate) refreshing: bool,
    pub(crate) books_loading: bool,
    pub(crate) books_reload_pending: bool,
    pub(crate) last_result_seen: Option<String>,
    pub(crate) last_result_seen_seq: u64,
    pub(crate) last_progress_log_key: Option<(String, usize)>,
    pub(crate) busy: bool,
    pub(crate) task_label: String,
    pub(crate) log: String,
    pub(crate) log_drawer_open: bool,
    pub(crate) language_dropdown_open: bool,
    pub(crate) copied_md5: Option<(String, Instant)>,
    pub(crate) _subscriptions: Vec<Subscription>,
}


impl Drop for DesktopApp {
    fn drop(&mut self) {
        kill_managed_child(&self.node_child);
    }
}

impl DesktopApp {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>, shared: Shared) -> Self {
        let (config, config_path) = {
            let config = shared.config.borrow().clone();
            (config, shared.config_path.clone())
        };
        apply_app_theme(theme_mode_for(&config.ui.theme), Some(window), cx);
        let all_books = Rc::new(Vec::new());
        let rows = Rc::new(Vec::new());
        let input_state = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("搜索文件名 / 书名 / 作者 / MD5 / duxiu / book_id")
        });
        let download_alias = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("32 位 MD5 / md5:<32位hex> 或 manifest.json 路径")
        });
        let download_output = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("输出文件路径（留空保存到 <data_dir>/downloads/）")
        });
        let import_pack = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("数据包目录或文件绝对路径（如 ATor/AAC upload_files 解包目录）")
        });
        let import_metadata = cx.new(|cx| {
            InputState::new(window, cx).placeholder(
                "可选：metadata 文件或目录，逗号分隔（upload_files/upload_records/duxiu_records）",
            )
        });
        let ledger_to =
            cx.new(|cx| InputState::new(window, cx).placeholder("收款方 PeerId（12D3KooW…）"));
        let ledger_amount =
            cx.new(|cx| InputState::new(window, cx).placeholder("金额（ARC，例如 0.5）"));

        let cfg_data_dir = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(config.identity.data_dir.display().to_string())
        });
        let cfg_quota_gb = cx.new(|cx| {
            InputState::new(window, cx).default_value(format_gib(config.network.quota_bytes))
        });
        let cfg_port =
            cx.new(|cx| InputState::new(window, cx).default_value(config.network.port.to_string()));
        let cfg_public_ip = cx
            .new(|cx| InputState::new(window, cx).default_value(config.network.public_ip.clone()));
        let bootstrap_draft = cx.new(|cx| {
            InputState::new(window, cx).placeholder("输入 Multiaddr，按 Enter 或点击下方“添加”录入")
        });
        let target_draft = cx.new(|cx| {
            InputState::new(window, cx).placeholder("输入 PeerId，按 Enter 或点击下方“添加”录入")
        });
        let cfg_volunteer_name = cx.new(|cx| {
            InputState::new(window, cx).default_value(config.volunteer.display_name.clone())
        });
        let initial_mode = config.network.mode;
        let initial_language = config.ui.language.clone();
        let initial_log_level = config.log.level.clone();
        let initial_theme = config.ui.theme.clone();
        let initial_max_file_size_mb = config.tasks.max_file_size_mb;
        let cfg_max_file_size_mb = cx.new(|cx| {
            InputState::new(window, cx).default_value(if initial_max_file_size_mb > 0 {
                initial_max_file_size_mb.to_string()
            } else {
                "1024".to_string()
            })
        });

        let mut subscriptions = vec![cx.subscribe_in(&input_state, window, {
            let input_state = input_state.clone();
            move |this: &mut Self, _, ev: &InputEvent, _window, cx| {
                if matches!(ev, InputEvent::Change) {
                    let query = input_state.read(cx).value();
                    this.rows = Rc::new(filter_books(this.all_books.as_slice(), query.as_str()));
                    this.library_page = 0;
                    cx.notify();
                }
            }
        })];
        subscriptions.push(cx.subscribe_in(&bootstrap_draft, window, {
            let draft = bootstrap_draft.clone();
            move |this: &mut Self, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } => this.commit_bootstrap_tags(window, cx),
                InputEvent::Change => {
                    let value = draft.read(cx).value();
                    if value.chars().any(|c| matches!(c, ',' | ';' | '\n')) {
                        this.commit_bootstrap_tags(window, cx);
                    } else {
                        this.bootstrap_error = None;
                        cx.notify();
                    }
                }
                _ => {}
            }
        }));
        subscriptions.push(cx.subscribe_in(&target_draft, window, {
            let draft = target_draft.clone();
            move |this: &mut Self, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } => this.commit_target_tags(window, cx),
                InputEvent::Change => {
                    let value = draft.read(cx).value();
                    if value.chars().any(|c| matches!(c, ',' | ';' | '\n')) {
                        this.commit_target_tags(window, cx);
                    } else {
                        this.target_error = None;
                        cx.notify();
                    }
                }
                _ => {}
            }
        }));

        let api_bind = config.api.bind.clone();
        let initial_bootstraps = config.network.bootstraps.clone();
        let initial_targets = config.tasks.upload_targets.clone();
        let initial_auto_start = config.system.auto_start;
        let initial_close_to_tray = config.ui.close_to_tray;
        let initial_status = shared
            .status
            .lock()
            .map(|status| status.clone())
            .unwrap_or_default();
        let initial_daemon = DaemonView {
            api_online: initial_status.online,
            running: initial_status.online,
            online_peers: initial_status.online_peers,
            ..Default::default()
        };
        let close_shared = shared.clone();
        window.on_window_should_close(cx, move |window, cx| {
            if close_shared.close_to_tray.get() {
                platform_window::hide_window(window, cx);
                close_shared.window_hidden.set(true);
                false
            } else {
                true
            }
        });
        let mut app = Self {
            consent: Rc::new(Cell::new(config.volunteer.consent_attribution)),
            config,
            config_path,
            page: Page::Dashboard,
            input_state,
            all_books,
            rows,
            library_page: 0,
            download_alias,
            download_output,
            upload_files: Vec::new(),
            import_pack,
            import_metadata,
            ledger_to,
            ledger_amount,
            cfg_data_dir,
            cfg_quota_gb,
            cfg_mode: initial_mode,
            cfg_port,
            cfg_public_ip,
            bootstrap_tags: initial_bootstraps,
            bootstrap_draft,
            bootstrap_error: None,
            target_tags: initial_targets,
            target_draft,
            target_error: None,
            cfg_volunteer_name,
            cfg_language: initial_language,
            cfg_log_level: initial_log_level,
            cfg_theme: initial_theme,
            cfg_auto_start: Rc::new(Cell::new(initial_auto_start)),
            cfg_close_to_tray: Rc::new(Cell::new(initial_close_to_tray)),
            cfg_max_file_size_enabled: Rc::new(Cell::new(initial_max_file_size_mb > 0)),
            cfg_max_file_size_mb,
            shared: shared.clone(),
            dashboard: DashboardStats::default(),
            ledger: LedgerView::default(),
            download_quote: DownloadQuoteView::default(),
            daemon: initial_daemon,
            api_addr: api_connect_addr(&api_bind),
            node_child: shared.node_child.clone(),
            node_owned: shared.node_owned.clone(),
            node_starting: shared.node_starting.clone(),
            refreshing: false,
            books_loading: false,
            books_reload_pending: false,
            last_result_seen: None,
            last_result_seen_seq: 0,
            last_progress_log_key: None,
            busy: false,
            task_label: String::new(),
            log: String::new(),
            log_drawer_open: false,
            language_dropdown_open: false,
            copied_md5: None,
            _subscriptions: subscriptions,
        };
        // macOS Cmd+Q quits via the app event loop, which may not drop the view;
        // stop the GUI-managed node explicitly on application quit.
        let quit_child = app.node_child.clone();
        app._subscriptions.push(cx.on_app_quit(move |_, _| {
            kill_managed_child(&quit_child);
            async {}
        }));
        app.ensure_node_started(cx);
        app.start_status_poll(cx);
        app.reload_books(cx);
        app
    }

    pub(crate) fn append_log(&mut self, text: &str) {
        let cleaned = strip_ansi(&redact_text(text));
        if !self.log.is_empty() {
            self.log.push('\n');
        }
        self.log.push_str(cleaned.trim_end());
        while self.log.len() > 12000 {
            let mut cut = self.log.len() - 12000;
            while cut < self.log.len() && !self.log.is_char_boundary(cut) {
                cut += 1;
            }
            self.log.drain(..cut);
        }
    }

    pub(crate) fn reload_books(&mut self, cx: &mut Context<Self>) {
        if self.books_loading {
            self.books_reload_pending = true;
            return;
        }
        self.books_loading = true;
        let config = self.config.clone();
        let task = cx.background_spawn(async move {
            let all_books = load_books_cached(&config);
            let dashboard = compute_dashboard(&config, &all_books);
            (all_books, dashboard)
        });
        cx.spawn(async move |this, cx| {
            let (all_books, dashboard) = task.await;
            let _ = this.update(cx, |app, cx| {
                app.books_loading = false;
                app.all_books = Rc::new(all_books);
                app.dashboard = dashboard;
                let query = app.input_state.read(cx).value();
                app.rows = Rc::new(filter_books(app.all_books.as_slice(), query.as_str()));
                if app.books_reload_pending {
                    app.books_reload_pending = false;
                    app.reload_books(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn apply_daemon_status(&mut self, result: Result<String, String>, cx: &mut Context<Self>) {
        let was_running_task = self.daemon.current_task.is_some();
        match result {
            Ok(body) => {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) else {
                    return;
                };
                let daemon = value.get("daemon").cloned().unwrap_or_default();
                let running = daemon
                    .get("running")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let last_result_seq = daemon
                    .get("last_result_seq")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                self.daemon.api_online = true;
                self.daemon.running = running;
                if !running {
                    self.daemon.task_progress = None;
                }
                if running {
                    if let Some(peer_id) = daemon.get("peer_id").and_then(|v| v.as_str()) {
                        self.daemon.peer_id = peer_id.to_string();
                    }
                    self.daemon.online_peers = daemon
                        .get("online_peers")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as usize;
                    self.daemon.online_relays = daemon
                        .get("online_relays")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as usize;
                    self.daemon.current_task = daemon
                        .get("current_task")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    self.daemon.last_result = daemon
                        .get("last_result")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    self.daemon.task_progress = daemon
                        .get("task_progress")
                        .and_then(|v| v.as_object())
                        .map(|p| ProgressView {
                            phase: p
                                .get("phase")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            current: p.get("current").and_then(|v| v.as_u64()).unwrap_or(0)
                                as usize,
                            total: p.get("total").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
                            imported: p.get("imported").and_then(|v| v.as_u64()).unwrap_or(0)
                                as usize,
                            failed: p.get("failed").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
                            skipped_existing: p
                                .get("skipped_existing")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0)
                                as usize,
                            skipped_large: p
                                .get("skipped_large")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0) as usize,
                            skipped_quota: p
                                .get("skipped_quota")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0) as usize,
                            current_file: p
                                .get("current_file")
                                .and_then(|v| v.as_str())
                                .map(String::from),
                        });
                    self.daemon.connected_peers = daemon
                        .get("connected_peers")
                        .and_then(|v| v.as_array())
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|item| {
                                    Some(PeerView {
                                        peer_id: item.get("peer_id")?.as_str()?.to_string(),
                                        is_relay: item
                                            .get("is_relay")
                                            .and_then(|v| v.as_bool())
                                            .unwrap_or(false),
                                        rtt_ms: item.get("rtt_ms").and_then(|v| v.as_u64()),
                                        via_relay: item
                                            .get("via_relay")
                                            .and_then(|v| v.as_bool())
                                            .unwrap_or(false),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                }
                if let Some(last) = self.daemon.last_result.clone() {
                    let task_finished = was_running_task && self.daemon.current_task.is_none();
                    let seq_changed = last_result_seq != self.last_result_seen_seq;
                    if seq_changed
                        || self.last_result_seen.as_deref() != Some(last.as_str())
                        || task_finished
                    {
                        self.last_result_seen = Some(last.clone());
                        self.last_result_seen_seq = last_result_seq;
                        let tag = task_result_tag(&last);
                        self.append_log(&format!("{tag} {last}"));
                        self.reload_books(cx);
                        if self.config.ledger.enabled {
                            if self.page == Page::Download {
                                self.refresh_download_quote(cx);
                            } else if self.page == Page::Ledger {
                                self.refresh_ledger(cx);
                            }
                        }
                    }
                }
                if let Some(progress) = self.daemon.task_progress.clone() {
                    let stride = if progress.total > 0 {
                        (progress.total / 10).clamp(1, 25)
                    } else {
                        1
                    };
                    let key = (progress.phase.clone(), progress.current / stride);
                    if self.last_progress_log_key.as_ref() != Some(&key) {
                        self.last_progress_log_key = Some(key);
                        let mut line = format!("[进度] {}", format_progress_line(&progress));
                        line.push_str(&format!(
                            "，成功 {}，失败 {}，已存在 {}，超大小 {}，配额不足 {}",
                            progress.imported,
                            progress.failed,
                            progress.skipped_existing,
                            progress.skipped_large,
                            progress.skipped_quota
                        ));
                        if let Some(file) = progress.current_file.as_deref() {
                            line.push_str(&format!("，当前：{}", truncate_display(file, 48)));
                        }
                        self.append_log(&line);
                    }
                } else {
                    self.last_progress_log_key = None;
                }
            }
            Err(_) => {
                self.daemon = DaemonView::default();
                self.last_progress_log_key = None;
            }
        }
        self.busy = self.daemon.current_task.is_some() || self.node_starting.get();
        self.task_label = self
            .daemon
            .current_task
            .as_deref()
            .map(redact_text)
            .unwrap_or_else(|| {
                if self.node_starting.get() {
                    "启动节点".into()
                } else {
                    String::new()
                }
            });
    }

    fn start_status_poll(&mut self, cx: &mut Context<Self>) {
        let addr = self.api_addr.clone();
        cx.spawn(async move |this, cx| loop {
            let hidden = this
                .update(cx, |app, _| app.shared.window_hidden.get())
                .unwrap_or(false);
            let interval = if hidden {
                Duration::from_secs(5)
            } else {
                Duration::from_secs(1)
            };
            cx.background_executor().timer(interval).await;
            let target = addr.clone();
            let result = cx
                .background_executor()
                .spawn(async move { http_call(&target, "GET", "/api/v1/status", None) })
                .await;
            let alive = this
                .update(cx, |app, cx| {
                    app.refreshing = false;
                    app.apply_daemon_status(result, cx);
                    if !app.shared.window_hidden.get() {
                        cx.notify();
                    }
                })
                .is_ok();
            if !alive {
                break;
            }
        })
        .detach();
    }

    pub(crate) fn ensure_node_started(&mut self, cx: &mut Context<Self>) {
        if self.node_starting.get() || self.daemon.running || self.node_child.borrow().is_some() {
            return;
        }
        self.node_starting.set(true);
        self.busy = true;
        cx.notify();
        let addr = self.api_addr.clone();
        let config_path = self.config_path.clone();
        let data_dir = self.config.identity.data_dir.clone();
        let task = cx.background_spawn(async move {
            if let Ok(body) = http_call(&addr, "GET", "/api/v1/status", None) {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) {
                    if value
                        .pointer("/daemon/running")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                    {
                        return Ok((false, None, body));
                    }
                }
            }
            let child = spawn_node_process(&config_path, &data_dir)?;
            for _ in 0..30 {
                std::thread::sleep(Duration::from_millis(500));
                if let Ok(body) = http_call(&addr, "GET", "/api/v1/status", None) {
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) {
                        if value
                            .pointer("/daemon/running")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                        {
                            return Ok((true, Some(child), body));
                        }
                    }
                }
            }
            Err("等待常驻节点上线超时，请查看 data_dir/node.log".to_string())
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |app, cx| {
                app.node_starting.set(false);
                match result {
                    Ok((owned, child, body)) => {
                        app.node_owned.set(owned);
                        if let Some(child) = child {
                            app.shared
                                .node_pid
                                .store(child.id(), std::sync::atomic::Ordering::Relaxed);
                            *app.node_child.borrow_mut() = Some(child);
                        }
                        if owned {
                            app.append_log("常驻节点已启动（GUI 托管，同一 identity.key）");
                        } else {
                            app.append_log("已附着到正在运行的 CLI 节点（同一 identity.key）");
                        }
                        app.apply_daemon_status(Ok(body), cx);
                    }
                    Err(e) => {
                        app.node_owned.set(false);
                        app.append_log(&format!("节点启动失败: {e}"));
                        app.busy = false;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn stop_node(&mut self, cx: &mut Context<Self>) {
        if !self.node_owned.get() {
            self.append_log("当前节点不是 GUI 启动的（CLI 节点），请在对应终端停止");
            cx.notify();
            return;
        }
        let stopped = kill_managed_child(&self.node_child);
        if stopped {
            self.append_log("常驻节点已停止");
        }
        self.node_owned.set(false);
        self.shared
            .node_pid
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.daemon.running = false;
        self.daemon.api_online = false;
        self.busy = false;
        cx.notify();
    }

    pub(crate) fn refresh_node_now(&mut self, cx: &mut Context<Self>) {
        self.reload_books(cx);
        if !self.daemon.running {
            self.ensure_node_started(cx);
            return;
        }
        self.refreshing = true;
        cx.notify();
        let addr = self.api_addr.clone();
        let task =
            cx.background_spawn(async move { http_call(&addr, "GET", "/api/v1/status", None) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |app, cx| {
                app.refreshing = false;
                app.apply_daemon_status(result, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn submit_api_task(
        &mut self,
        label: &str,
        path: &str,
        body: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        if !self.daemon.running {
            self.append_log(&format!("[{label}] 常驻节点未运行，请先启动节点"));
            cx.notify();
            return;
        }
        let addr = self.api_addr.clone();
        let path = path.to_string();
        let payload = body.to_string();
        let label = label.to_string();
        let task =
            cx.background_spawn(async move { http_call(&addr, "POST", &path, Some(&payload)) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |app, cx| {
                match result {
                    Ok(_) => app.append_log(&format!("[{label}] 任务已提交，等待节点执行")),
                    Err(e) => app.append_log(&format!("[{label}] 提交失败: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn nav_button(&self, page: Page, cx: &mut Context<Self>) -> AnyElement {
        let active = self.page == page;
        let theme = cx.theme();
        let (active_bg, active_fg, indicator, idle_fg, hover_bg) = if theme.is_dark() {
            (
                hex_color(0x094771),
                hex_color(0xffffff),
                hex_color(0x007acc),
                hex_color(0xa1a1aa),
                hex_color(0x2a2a31),
            )
        } else {
            (
                hex_color(0xe0effc),
                hex_color(0x005a9e),
                hex_color(0x0066b8),
                hex_color(0x4b5563),
                hex_color(0xe5e7eb),
            )
        };
        let fg = if active { active_fg } else { idle_fg };
        let base = div()
            .id(("nav", page as usize))
            .h(px(34.))
            .w_full()
            .px(px(10.))
            .rounded(px(6.))
            .flex()
            .items_center()
            .justify_start()
            .gap(px(8.))
            .text_color(fg)
            .child(
                div()
                    .w(px(3.))
                    .h(px(20.))
                    .rounded(px(2.))
                    .when(active, |el| el.bg(indicator)),
            )
            .child(
                div()
                    .w(px(20.))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(fg)
                    .child(Icon::new(page.icon()).small()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .line_height(relative(1.0))
                    .pb(px(1.))
                    .child(page.title()),
            );
        let base = if active {
            base.bg(active_bg).cursor_pointer()
        } else {
            base.cursor_pointer().hover(move |style| style.bg(hover_bg))
        };
        base.on_click(cx.listener(move |this, _, _, cx| {
            this.page = page;
            if page == Page::Ledger {
                this.refresh_ledger(cx);
                if !this.ledger.history_loaded && !this.ledger.history_loading {
                    this.request_ledger_history(cx);
                }
            } else if page == Page::Download && this.config.ledger.enabled {
                this.refresh_download_quote(cx);
            }
            cx.notify();
        }))
        .into_any_element()
    }

    fn render_log_drawer(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let link = cx.theme().link;
        let log_text = if self.log.trim().is_empty() {
            "任务输出会显示在这里。".to_string()
        } else {
            self.log.clone()
        };
        let log_color = if self.log.trim().is_empty() {
            muted
        } else {
            cx.theme().foreground
        };
        let progress_line = self.daemon.task_progress.as_ref().map(|progress| {
            let mut text = format!(
                "当前进度：{} · 成功 {} 失败 {} · 已存在 {} 超大小 {} 配额不足 {}",
                format_progress_line(progress),
                progress.imported,
                progress.failed,
                progress.skipped_existing,
                progress.skipped_large,
                progress.skipped_quota
            );
            if let Some(file) = progress.current_file.as_deref() {
                text.push_str(&format!(" · {}", truncate_display(file, 40)));
            }
            div()
                .w_full()
                .min_w_0()
                .truncate()
                .text_xs()
                .text_color(link)
                .child(text)
                .into_any_element()
        });
        v_flex()
            .h(px(150.))
            .w_full()
            .p_2()
            .gap_1()
            .border_t_1()
            .border_color(border)
            .bg(cx.theme().secondary)
            .child(div().text_xs().text_color(muted).child("运行日志"))
            .when_some(progress_line, |el, line| el.child(line))
            .child(
                div()
                    .id("task-log")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .text_xs()
                    .text_color(log_color)
                    .child(log_text),
            )
            .into_any_element()
    }

    fn render_status_bar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let is_dark = cx.theme().is_dark();
        let (status_bg, status_border, status_fg) = if is_dark {
            (
                hex_color(0x202023),
                hex_color(0x323238),
                hex_color(0xa1a1aa),
            )
        } else {
            (
                hex_color(0xe5e7eb),
                hex_color(0xcbd5e1),
                hex_color(0x374151),
            )
        };
        let success = cx.theme().success;
        let danger = cx.theme().danger;
        let link = cx.theme().link;
        let daemon = &self.daemon;
        let stats = &self.dashboard;
        let peer_id = if daemon.peer_id.is_empty() {
            stats.peer_id.clone().unwrap_or_default()
        } else {
            daemon.peer_id.clone()
        };
        let peer_short = if peer_id.is_empty() {
            "PeerId —".to_string()
        } else {
            let (prefix, tail) = peer_id_display_parts(&peer_id);
            format!("PeerId {prefix}{tail}")
        };
        let (dot_color, status_text) = if self.busy {
            let text = if let Some(progress) = &daemon.task_progress {
                format!(
                    "任务执行中：{} · 成功 {} 失败 {}",
                    format_progress_line(progress),
                    progress.imported,
                    progress.failed
                )
            } else {
                format!("任务执行中：{}", self.task_label)
            };
            (link, text)
        } else if daemon.running {
            (
                success,
                if self.node_owned.get() {
                    "节点运行中（GUI 托管）".to_string()
                } else {
                    "节点运行中（附着 CLI）".to_string()
                },
            )
        } else if self.node_starting.get() {
            (link, "节点启动中…".to_string())
        } else {
            (danger, "节点未运行".to_string())
        };
        let storage_nodes = 1 + daemon.online_peers;
        let vault_text = format!(
            "Vault {}/{}",
            format_size(stats.vault_bytes),
            format_size(stats.quota_bytes)
        );
        let log_label = if self.log_drawer_open {
            "日志 ▼"
        } else {
            "日志 ▲"
        };
        h_flex()
            .h(px(24.))
            .w_full()
            .overflow_hidden()
            .px_3()
            .gap_3()
            .items_center()
            .border_t_1()
            .border_color(status_border)
            .bg(status_bg)
            .text_xs()
            .line_height(relative(1.0))
            .child(div().flex_shrink_0().text_color(dot_color).child("●"))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(status_fg)
                    .child(status_text),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_color(status_fg)
                    .child(format!("存储节点 {storage_nodes}/4")),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_color(status_fg)
                    .child(vault_text),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_color(status_fg)
                    .child(peer_short),
            )
            .child(
                div().flex_shrink_0().child(
                    Button::new("toggle-log-drawer")
                        .label(log_label)
                        .xsmall()
                        .ghost()
                        .line_height(relative(1.0))
                        .pb(px(1.))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.log_drawer_open = !this.log_drawer_open;
                            cx.notify();
                        })),
                ),
            )
            .into_any_element()
    }
}

impl Render for DesktopApp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted_color = cx.theme().muted_foreground;
        let border_color = cx.theme().border;
        let book_count = self.all_books.len();
        let page = self.page;
        let nav_buttons: Vec<AnyElement> = Page::ALL
            .into_iter()
            .map(|p| self.nav_button(p, cx))
            .collect();
        let content = match page {
            Page::Dashboard => self.render_dashboard(cx),
            Page::Library => self.render_library(cx),
            Page::Download => self.render_download(cx),
            Page::Upload => self.render_upload(cx),
            Page::Network => self.render_network(cx),
            Page::Ledger => self.render_ledger(cx),
            Page::Settings => self.render_settings(cx),
            Page::Diagnostics => self.render_diagnostics(cx),
        };
        let log_drawer = if self.log_drawer_open {
            Some(self.render_log_drawer(cx))
        } else {
            None
        };
        let status_bar = self.render_status_bar(cx);

        h_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                v_flex()
                    .w(px(240.))
                    .h_full()
                    .p_3()
                    .gap_2()
                    .bg(if cx.theme().is_dark() {
                        hex_color(0x202023)
                    } else {
                        hex_color(0xeceef1)
                    })
                    .border_r_1()
                    .border_color(if cx.theme().is_dark() {
                        hex_color(0x323238)
                    } else {
                        hex_color(0xd4d4d8)
                    })
                    .child(div().text_lg().font_semibold().child("ArcaNet"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted_color)
                            .child(format!("本地书目：{book_count} 本")),
                    )
                    .child(div().h(px(6.)))
                    .children(nav_buttons)
                    .child(div().flex_1()),
            )
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .child(
                        h_flex()
                            .h(px(38.))
                            .w_full()
                            .px_3()
                            .items_center()
                            .justify_between()
                            .border_b_1()
                            .border_color(border_color)
                            .bg(cx.theme().secondary)
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(muted_color)
                                    .child(page.title()),
                            )
                            .child(
                                ghost_button(
                                    cx.theme(),
                                    "toolbar-about",
                                    "关于",
                                    false,
                                    cx.listener(|_this, _, window, cx| {
                                        let version = env!("CARGO_PKG_VERSION");
                                        window.open_alert_dialog(cx, move |alert, _, cx| {
                                            let muted = cx.theme().muted_foreground;
                                            let link = cx.theme().link;
                                            alert
                                                .title("关于 ArcaNet")
                                                .show_cancel(false)
                                                .description(
                                                    v_flex()
                                                        .gap_2()
                                                        .child(format!("版本：{version}"))
                                                        .child(
                                                            "ArcaNet 是一个基于 Rust 与 libp2p 的去中心化书籍存储与分发网络。",
                                                        )
                                                        .child(
                                                            div()
                                                                .text_color(link)
                                                                .child("开源地址：https://github.com/AncientTree/ArcaNet"),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(muted)
                                                                .child("MIT OR Apache-2.0"),
                                                        ),
                                                )
                                        });
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .items_stretch()
                            .child(content),
                    )
                    .when_some(log_drawer, |el, drawer| el.child(drawer))
                    .child(status_bar),
            )
    }
}
