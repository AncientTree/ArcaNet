#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#![recursion_limit = "512"]

extern crate gpui_kit as gpui;

mod autostart;
mod memory;
mod platform_window;
mod single_instance;
mod tray;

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
    time::{Duration, Instant},
};

use arcanet_config::{Config, NodeMode};
use arcanet_core::{BookMetadata, ManifestEnvelope};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    scroll::ScrollableElement,
    switch::Switch,
    v_flex, ActiveTheme as _, Icon, Sizable as _, StyledExt as _, Theme, ThemeMode, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

const ROW_HEIGHT: Pixels = px(32.);
const LIBRARY_PAGE_SIZE: usize = 25;

fn hex_color(value: u32) -> Hsla {
    rgb(value).into()
}

fn progress_bar(current: usize, total: usize, width: usize) -> String {
    let width = width.max(1);
    let ratio = if total == 0 {
        0.0
    } else {
        (current.min(total) as f64 / total as f64).clamp(0.0, 1.0)
    };
    let filled = (ratio * width as f64).round() as usize;
    format!(
        "[{}{}]",
        "█".repeat(filled.min(width)),
        "░".repeat(width.saturating_sub(filled))
    )
}

fn progress_phase_label(phase: &str) -> &'static str {
    match phase {
        "scan" => "扫描文件",
        "md5" => "准备 MD5",
        "metadata" => "加载元数据",
        "import" => "导入",
        "done" => "完成",
        _ => "处理中",
    }
}

fn format_progress_line(progress: &ProgressView) -> String {
    let pct = if progress.total == 0 {
        0.0
    } else {
        progress.current.min(progress.total) as f64 * 100.0 / progress.total as f64
    };
    format!(
        "{} {} {}/{} ({pct:.1}%)",
        progress_phase_label(&progress.phase),
        progress_bar(progress.current, progress.total, 10),
        progress.current,
        progress.total
    )
}

fn truncate_display(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn task_result_tag(result: &str) -> &'static str {
    if result.starts_with("任务失败")
        || result.starts_with("上传失败")
        || result.starts_with("本地导入失败")
    {
        return "[失败]";
    }
    if (result.starts_with("导入完成")
        || result.starts_with("上传完成")
        || result.starts_with("本地导入完成"))
        && result.ends_with("失败 0")
    {
        return "[成功]";
    }
    if result.starts_with("上传成功") || result.starts_with("本地导入成功") || result == "任务完成"
    {
        return "[成功]";
    }
    if result.starts_with("导入完成")
        || result.starts_with("上传完成")
        || result.starts_with("本地导入完成")
    {
        return "[完成]";
    }
    "[结果]"
}

fn apply_app_theme(mode: ThemeMode, window: Option<&mut Window>, cx: &mut Context<DesktopApp>) {
    Theme::change(mode, window, cx);
    if mode.is_dark() {
        Theme::update(cx, |theme| {
            theme.colors.background = hex_color(0x181818);
            theme.colors.secondary = hex_color(0x202023);
            theme.colors.border = hex_color(0x323238);
            theme.colors.input = hex_color(0x45454f);
            theme.colors.ring = hex_color(0x007acc);
            theme.colors.primary = hex_color(0x007acc);
            theme.colors.primary_hover = hex_color(0x118ad8);
            theme.colors.primary_active = hex_color(0x0062a3);
            theme.colors.primary_foreground = hex_color(0xffffff);
            theme.colors.button = hex_color(0x313138);
            theme.colors.button_hover = hex_color(0x3d3d46);
            theme.colors.button_active = hex_color(0x45454f);
            theme.colors.button_foreground = hex_color(0xe5e5e5);
            theme.colors.button_primary = hex_color(0x007acc);
            theme.colors.button_primary_hover = hex_color(0x118ad8);
            theme.colors.button_primary_active = hex_color(0x0062a3);
            theme.colors.button_primary_foreground = hex_color(0xffffff);
            theme.colors.button_secondary = hex_color(0x313138);
            theme.colors.button_secondary_hover = hex_color(0x3d3d46);
            theme.colors.button_secondary_active = hex_color(0x45454f);
            theme.colors.button_secondary_foreground = hex_color(0xe5e5e5);
            theme.colors.secondary_foreground = hex_color(0xd4d4d8);
            theme.colors.secondary_hover = hex_color(0x2a2a31);
            theme.colors.secondary_active = hex_color(0x313138);
            theme.colors.foreground = hex_color(0xe5e5e5);
            theme.colors.muted_foreground = hex_color(0xa1a1aa);
            theme.colors.muted = hex_color(0x2a2a31);
            theme.colors.link = hex_color(0x3794ff);
            theme.colors.success = hex_color(0x4ec9b0);
            theme.colors.danger = hex_color(0xf44747);
            theme.colors.accent = hex_color(0x2a2a31);
            theme.colors.accent_foreground = hex_color(0xffffff);
            theme.colors.list_hover = hex_color(0x2a2a31);
            theme.colors.sidebar = hex_color(0x181818);
            theme.colors.sidebar_border = hex_color(0x323238);
            theme.colors.status_bar = hex_color(0x202023);
            theme.colors.status_bar_border = hex_color(0x323238);
            theme.colors.selection = hex_color(0x264f78);
        });
    } else {
        Theme::update(cx, |theme| {
            theme.colors.background = hex_color(0xf3f4f6);
            theme.colors.secondary = hex_color(0xffffff);
            theme.colors.border = hex_color(0xd4d4d8);
            theme.colors.input = hex_color(0xbdbdc7);
            theme.colors.ring = hex_color(0x0066b8);
            theme.colors.primary = hex_color(0x0066b8);
            theme.colors.primary_hover = hex_color(0x118ad8);
            theme.colors.primary_active = hex_color(0x005a9e);
            theme.colors.primary_foreground = hex_color(0xffffff);
            theme.colors.button = hex_color(0xf4f4f5);
            theme.colors.button_hover = hex_color(0xe4e4e7);
            theme.colors.button_active = hex_color(0xd4d4d8);
            theme.colors.button_foreground = hex_color(0x18181b);
            theme.colors.button_primary = hex_color(0x0066b8);
            theme.colors.button_primary_hover = hex_color(0x118ad8);
            theme.colors.button_primary_active = hex_color(0x005a9e);
            theme.colors.button_primary_foreground = hex_color(0xffffff);
            theme.colors.button_secondary = hex_color(0xf4f4f5);
            theme.colors.button_secondary_hover = hex_color(0xe4e4e7);
            theme.colors.button_secondary_active = hex_color(0xd4d4d8);
            theme.colors.button_secondary_foreground = hex_color(0x18181b);
            theme.colors.secondary_foreground = hex_color(0x374151);
            theme.colors.secondary_hover = hex_color(0xe5e7eb);
            theme.colors.secondary_active = hex_color(0xd4d4d8);
            theme.colors.foreground = hex_color(0x18181b);
            theme.colors.muted_foreground = hex_color(0x4b5563);
            theme.colors.muted = hex_color(0xe5e7eb);
            theme.colors.link = hex_color(0x0066b8);
            theme.colors.success = hex_color(0x0f766e);
            theme.colors.danger = hex_color(0xdc2626);
            theme.colors.accent = hex_color(0xe0effc);
            theme.colors.accent_foreground = hex_color(0x005a9e);
            theme.colors.list_hover = hex_color(0xe5e7eb);
            theme.colors.sidebar = hex_color(0xeceef1);
            theme.colors.sidebar_border = hex_color(0xd4d4d8);
            theme.colors.status_bar = hex_color(0xe5e7eb);
            theme.colors.status_bar_border = hex_color(0xcbd5e1);
            theme.colors.popover = hex_color(0xffffff);
            theme.colors.selection = hex_color(0xcfe4f8);
        });
    }
}

fn styled_input(state: &Entity<InputState>, theme: &Theme) -> Input {
    let input = Input::new(state);
    if theme.is_dark() {
        input.bg(hex_color(0x2b2b30))
    } else {
        input.bg(hex_color(0xffffff))
    }
}

fn secondary_button(
    theme: &Theme,
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let label: SharedString = label.into();
    let (bg, hover, border, fg) = if theme.is_dark() {
        (
            hex_color(0x313138),
            hex_color(0x3d3d46),
            hex_color(0x4f4f5c),
            hex_color(0xe5e5e5),
        )
    } else {
        (
            hex_color(0xf4f4f5),
            hex_color(0xe4e4e7),
            hex_color(0xc4c4cc),
            hex_color(0x18181b),
        )
    };
    div()
        .id(id)
        .h(px(30.))
        .px(px(12.))
        .rounded(theme.radius)
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_xs()
        .line_height(relative(1.0))
        .text_color(fg)
        .flex()
        .items_center()
        .justify_center()
        .child(div().line_height(relative(1.0)).pb(px(1.)).child(label))
        .when(disabled, |el| el.opacity(0.5))
        .when(!disabled, |el| {
            el.cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_click(on_click)
        })
        .into_any_element()
}

fn primary_button(
    theme: &Theme,
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let label: SharedString = label.into();
    let (bg, hover, fg) = if theme.is_dark() {
        (
            hex_color(0x007acc),
            hex_color(0x118ad8),
            hex_color(0xffffff),
        )
    } else {
        (
            hex_color(0x0066b8),
            hex_color(0x005a9e),
            hex_color(0xffffff),
        )
    };
    div()
        .id(id)
        .h(px(32.))
        .px(px(16.))
        .rounded(theme.radius)
        .bg(bg)
        .text_sm()
        .font_semibold()
        .line_height(relative(1.0))
        .text_color(fg)
        .flex()
        .items_center()
        .justify_center()
        .child(div().line_height(relative(1.0)).pb(px(1.)).child(label))
        .when(disabled, |el| el.opacity(0.5))
        .when(!disabled, |el| {
            el.cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_click(on_click)
        })
        .into_any_element()
}

fn ghost_button(
    theme: &Theme,
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let label: SharedString = label.into();
    let (fg, hover) = if theme.is_dark() {
        (hex_color(0xa1a1aa), hex_color(0x2a2a31))
    } else {
        (hex_color(0x4b5563), hex_color(0xe5e7eb))
    };
    div()
        .id(id)
        .h(px(30.))
        .px(px(10.))
        .rounded(theme.radius)
        .text_xs()
        .line_height(relative(1.0))
        .text_color(fg)
        .flex()
        .items_center()
        .justify_center()
        .child(div().line_height(relative(1.0)).pb(px(1.)).child(label))
        .when(disabled, |el| el.opacity(0.5))
        .when(!disabled, |el| {
            el.cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_click(on_click)
        })
        .into_any_element()
}

#[derive(Clone)]
struct BookRow {
    original_filename: String,
    title: String,
    author: String,
    format: String,
    size: u64,
    md5: String,
    duxiu_ssid: String,
    book_id: String,
}

fn basename_of_path(path: &str) -> Option<String> {
    let name = path.rsplit(['/', '\\']).next()?.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

const KNOWN_FORMAT_EXTS: &[&str] = &[
    "pdf", "epub", "txt", "djvu", "mobi", "azw3", "azw", "zip", "rar", "7z", "cbz", "cbr", "cfb",
    "doc", "docx", "rtf", "html", "htm", "xml", "jpg", "jpeg", "png", "gif", "bin",
];

fn plausible_format_ext(ext: &str) -> Option<String> {
    let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    if !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(ext)
    } else {
        None
    }
}

fn infer_book_format(metadata: &BookMetadata) -> String {
    if let Some(format) = &metadata.format {
        if let Some(ext) = plausible_format_ext(format) {
            if ext != "bin" {
                return ext.to_ascii_uppercase();
            }
        }
    }
    if let Some(original) = &metadata.original_filename {
        if let Some(ext) = Path::new(original)
            .extension()
            .and_then(|e| e.to_str())
            .and_then(plausible_format_ext)
        {
            if ext != "bin" {
                return ext.to_ascii_uppercase();
            }
        }
    }
    for source in &metadata.sources {
        if let Some(filepath) = &source.filepath {
            if let Some(ext) = Path::new(filepath)
                .extension()
                .and_then(|e| e.to_str())
                .and_then(plausible_format_ext)
            {
                if ext != "bin" {
                    return ext.to_ascii_uppercase();
                }
            }
        }
    }
    if let Some(ext) = Path::new(metadata.title.trim())
        .extension()
        .and_then(|e| e.to_str())
        .and_then(plausible_format_ext)
    {
        if KNOWN_FORMAT_EXTS.contains(&ext.as_str()) && ext != "bin" {
            return ext.to_ascii_uppercase();
        }
    }
    "未知".to_string()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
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

fn theme_mode_for(value: &str) -> ThemeMode {
    match value.trim().to_ascii_lowercase().as_str() {
        "light" => ThemeMode::Light,
        _ => ThemeMode::Dark,
    }
}

fn load_config() -> (Config, PathBuf) {
    Config::load(None)
        .unwrap_or_else(|_| (Config::default(), arcanet_config::default_config_path()))
}

/// Load the desktop config. For `--minimized` launches (including login
/// autostart) or when the CWD is the Windows system directory, a relative data
/// directory is resolved against the executable directory so it can never land
/// in System32. A normal manual launch keeps the historical CWD-relative rule.
fn load_desktop_config(minimized: bool) -> (Config, PathBuf) {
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

fn filter_books(all: &[BookRow], query: &str) -> Vec<BookRow> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return all.to_vec();
    }
    all.iter()
        .filter(|row| {
            row.original_filename.to_lowercase().contains(&q)
                || row.title.to_lowercase().contains(&q)
                || row.author.to_lowercase().contains(&q)
                || row.md5.to_lowercase().contains(&q)
                || row.duxiu_ssid.to_lowercase().contains(&q)
                || row.book_id.to_lowercase().contains(&q)
        })
        .cloned()
        .collect()
}

fn load_books(config: &Config) -> Vec<BookRow> {
    let dir = config.manifest_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for entry in rd.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Ok(env) = ManifestEnvelope::from_json(&text) {
            let format = infer_book_format(&env.metadata);
            let original_filename = env
                .metadata
                .original_filename
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    env.metadata
                        .sources
                        .iter()
                        .find_map(|s| s.filepath.as_deref().and_then(basename_of_path))
                })
                .unwrap_or_else(|| {
                    if env.metadata.title.trim().is_empty() {
                        format!(
                            "{}.{}",
                            &env.core.book_id[..env.core.book_id.len().min(12)],
                            format.to_lowercase()
                        )
                    } else {
                        env.metadata.title.trim().to_string()
                    }
                });
            rows.push(BookRow {
                original_filename,
                title: env.metadata.title,
                author: env.metadata.author,
                format,
                size: env.core.original_size,
                md5: env.metadata.md5.unwrap_or_default(),
                duxiu_ssid: env.metadata.duxiu_ssid.unwrap_or_default(),
                book_id: env.core.book_id,
            });
        }
    }
    rows.sort_by(|a, b| {
        a.original_filename
            .to_lowercase()
            .cmp(&b.original_filename.to_lowercase())
            .then_with(|| a.book_id.cmp(&b.book_id))
    });
    rows
}

const BOOKS_CACHE_FILE: &str = ".desktop_books_cache.json";

fn books_cache_path(config: &Config) -> PathBuf {
    config.identity.data_dir.join(BOOKS_CACHE_FILE)
}

fn read_books_cache(path: &Path, manifest_dir: &Path) -> Option<Vec<BookRow>> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let cached_dir = value.get("manifest_dir")?.as_str()?;
    if cached_dir != manifest_dir.to_string_lossy() {
        return None;
    }
    let items = value.get("rows")?.as_array()?;
    let mut rows = Vec::with_capacity(items.len());
    for item in items {
        let get = |key: &str| -> Option<String> {
            item.get(key)
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        rows.push(BookRow {
            original_filename: get("original_filename")?,
            title: get("title")?,
            author: get("author")?,
            format: get("format")?,
            size: item.get("size")?.as_u64()?,
            md5: get("md5")?,
            duxiu_ssid: get("duxiu_ssid")?,
            book_id: get("book_id")?,
        });
    }
    Some(rows)
}

fn write_books_cache(path: &Path, manifest_dir: &Path, rows: &[BookRow]) {
    let items: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            serde_json::json!({
                "original_filename": row.original_filename,
                "title": row.title,
                "author": row.author,
                "format": row.format,
                "size": row.size,
                "md5": row.md5,
                "duxiu_ssid": row.duxiu_ssid,
                "book_id": row.book_id,
            })
        })
        .collect();
    let payload = serde_json::json!({
        "manifest_dir": manifest_dir.to_string_lossy(),
        "rows": items,
    });
    let Ok(text) = serde_json::to_string(&payload) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::rename(&tmp, path);
    }
}

fn load_books_cached(config: &Config) -> Vec<BookRow> {
    let manifest_dir = config.manifest_dir();
    let cache_path = books_cache_path(config);
    let manifest_mtime = std::fs::metadata(&manifest_dir)
        .and_then(|meta| meta.modified())
        .ok();
    let cache_mtime = std::fs::metadata(&cache_path)
        .and_then(|meta| meta.modified())
        .ok();
    if let (Some(manifest_mtime), Some(cache_mtime)) = (manifest_mtime, cache_mtime) {
        if cache_mtime >= manifest_mtime {
            if let Some(rows) = read_books_cache(&cache_path, &manifest_dir) {
                return rows;
            }
        }
    }
    let rows = load_books(config);
    if manifest_dir.is_dir() {
        write_books_cache(&cache_path, &manifest_dir, &rows);
    }
    rows
}

fn format_size(bytes: u64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / (1 << 20) as f64)
    } else if bytes >= 1 << 10 {
        format!("{:.1} KB", bytes as f64 / (1 << 10) as f64)
    } else {
        format!("{bytes} B")
    }
}

fn format_gib(bytes: u64) -> String {
    let gib = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    if (gib - gib.round()).abs() < 0.001 {
        format!("{gib:.0}")
    } else {
        format!("{gib:.2}")
    }
}

fn node_binary() -> Result<PathBuf, String> {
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

fn api_connect_addr(bind: &str) -> String {
    match bind.rsplit_once(':') {
        Some((_, port)) if !port.is_empty() => format!("127.0.0.1:{port}"),
        _ => bind.to_string(),
    }
}

/// Minimal HTTP/1.1 client for the loopback daemon API.
fn http_call(addr: &str, method: &str, path: &str, body: Option<&str>) -> Result<String, String> {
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

fn spawn_node_process(config_path: &Path, data_dir: &Path) -> Result<Child, String> {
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
struct PeerView {
    peer_id: String,
    is_relay: bool,
    rtt_ms: Option<u64>,
    via_relay: bool,
}

#[derive(Clone, Default)]
struct DaemonView {
    api_online: bool,
    running: bool,
    peer_id: String,
    connected_peers: Vec<PeerView>,
    online_peers: usize,
    online_relays: usize,
    current_task: Option<String>,
    last_result: Option<String>,
    task_progress: Option<ProgressView>,
}

#[derive(Clone, Default)]
struct ProgressView {
    phase: String,
    current: usize,
    total: usize,
    imported: usize,
    failed: usize,
    skipped_existing: usize,
    skipped_large: usize,
    skipped_quota: usize,
    current_file: Option<String>,
}

enum AppEvent {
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
struct Shared {
    config_path: PathBuf,
    config: Rc<RefCell<Config>>,
    api_addr: Rc<RefCell<String>>,
    node_child: Rc<RefCell<Option<Child>>>,
    node_owned: Rc<Cell<bool>>,
    node_starting: Rc<Cell<bool>>,
    node_pid: Arc<AtomicU32>,
    close_to_tray: Rc<Cell<bool>>,
    window_hidden: Rc<Cell<bool>>,
    quitting: Rc<Cell<bool>>,
    tray: Rc<RefCell<Option<tray::TrayHandle>>>,
    status: Arc<Mutex<tray::TrayStatus>>,
    memory: Rc<Cell<Option<memory::MemorySample>>>,
    window_handle: Rc<RefCell<Option<AnyWindowHandle>>>,
    window_opening: Rc<Cell<bool>>,
    view: Rc<RefCell<Option<Entity<DesktopApp>>>>,
    cmd_tx: mpsc::Sender<AppEvent>,
    _instance_guard: Rc<single_instance::InstanceGuard>,
}

impl Shared {
    fn new(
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

fn normalize_download_alias(input: &str) -> String {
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

fn split_tag_text(value: &str) -> Vec<String> {
    value
        .split(['\n', ',', ';'])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(String::from)
        .collect()
}

fn validate_bootstrap_tag(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    trimmed
        .parse::<multiaddr::Multiaddr>()
        .map(|_| trimmed.to_string())
        .map_err(|e| format!("无效中继地址 {trimmed:?}: {e}"))
}

fn validate_target_tag(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    trimmed
        .parse::<libp2p_identity::PeerId>()
        .map(|peer| peer.to_string())
        .map_err(|e| format!("无效 PeerId {trimmed:?}: {e}"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TagKind {
    Bootstrap,
    Target,
}

struct TagEditorData<'a> {
    title: &'static str,
    kind: TagKind,
    tags: &'a [String],
    draft: &'a Entity<InputState>,
    draft_text: &'a str,
    error: Option<&'a str>,
}

/// Hide the local account name from UI text and logs (e.g. C:\Users\Alice -> HOME).
fn redact_text(text: &str) -> String {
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

fn redact_path(path: &Path) -> String {
    redact_text(&path.display().to_string())
}

fn strip_ansi(text: &str) -> String {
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

fn read_peer_id(data_dir: &Path) -> Option<String> {
    let bytes = std::fs::read(data_dir.join("identity.key")).ok()?;
    let keypair = libp2p_identity::Keypair::from_protobuf_encoding(&bytes).ok()?;
    Some(libp2p_identity::PeerId::from(keypair.public()).to_string())
}

fn is_hex64(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Fast path: summarize `vault/.meta.json` without keeping the whole map in memory.
/// The vault metadata is maintained by the node on every chunk put/remove; when it
/// is unavailable we fall back to scanning the bucket directories.
fn scan_vault_meta(root: &Path) -> Option<(usize, u64)> {
    use std::io::{BufReader, Read};
    let meta_path = root.join(".meta.json");
    let file = std::fs::File::open(&meta_path).ok()?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    const NEEDLE: &[u8] = b"\"size\":";
    #[derive(Clone, Copy)]
    enum State {
        Search(usize),
        SkipWs,
        Digits(u64),
    }
    let mut state = State::Search(0);
    let mut count = 0usize;
    let mut bytes = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            state = match state {
                State::Search(matched) => {
                    if b == NEEDLE[matched] {
                        if matched + 1 == NEEDLE.len() {
                            State::SkipWs
                        } else {
                            State::Search(matched + 1)
                        }
                    } else if b == NEEDLE[0] {
                        State::Search(1)
                    } else {
                        State::Search(0)
                    }
                }
                State::SkipWs => {
                    if b.is_ascii_whitespace() {
                        State::SkipWs
                    } else if b.is_ascii_digit() {
                        State::Digits((b - b'0') as u64)
                    } else if b == NEEDLE[0] {
                        State::Search(1)
                    } else {
                        State::Search(0)
                    }
                }
                State::Digits(value) => {
                    if b.is_ascii_digit() {
                        State::Digits(
                            value
                                .saturating_mul(10)
                                .saturating_add((b - b'0') as u64),
                        )
                    } else {
                        count += 1;
                        bytes = bytes.saturating_add(value);
                        if b == NEEDLE[0] {
                            State::Search(1)
                        } else {
                            State::Search(0)
                        }
                    }
                }
            };
        }
    }
    if let State::Digits(value) = state {
        count += 1;
        bytes = bytes.saturating_add(value);
    }
    if count == 0 {
        None
    } else {
        Some((count, bytes))
    }
}

fn scan_vault_stats(root: &Path) -> Option<(usize, u64)> {
    let text = std::fs::read_to_string(root.join(".stats.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let count = value.get("chunk_count")?.as_u64()? as usize;
    let bytes = value.get("usage_bytes")?.as_u64()?;
    Some((count, bytes))
}

fn scan_vault(data_dir: &Path) -> (usize, u64) {
    let root = data_dir.join("vault");
    if let Some(stats) = scan_vault_stats(&root) {
        return stats;
    }
    if let Some(stats) = scan_vault_meta(&root) {
        return stats;
    }
    let Ok(buckets) = std::fs::read_dir(&root) else {
        return (0, 0);
    };
    let mut count = 0usize;
    let mut bytes = 0u64;
    for bucket in buckets.filter_map(|e| e.ok()) {
        let path = bucket.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = bucket.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.len() != 2 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&path) else {
            continue;
        };
        for file in files.filter_map(|e| e.ok()) {
            let path = file.path();
            let Some(name) = file.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if is_hex64(&name) && path.is_file() {
                if let Ok(meta) = path.metadata() {
                    count += 1;
                    bytes += meta.len();
                }
            }
        }
    }
    (count, bytes)
}

fn count_manifest_blobs(data_dir: &Path) -> usize {
    let root = data_dir.join("manifest_blobs");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return 0;
    };
    entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_str().map(is_hex64).unwrap_or(false))
        .count()
}

#[derive(Clone, Default)]
struct DashboardStats {
    books: usize,
    total_size: u64,
    missing_titles: usize,
    duxiu_count: usize,
    md5_count: usize,
    vault_chunks: usize,
    vault_bytes: u64,
    quota_bytes: u64,
    manifest_blobs: usize,
    peer_id: Option<String>,
}

fn compute_dashboard(config: &Config, books: &[BookRow]) -> DashboardStats {
    let (vault_chunks, vault_bytes) = scan_vault(&config.identity.data_dir);
    DashboardStats {
        books: books.len(),
        total_size: books.iter().map(|b| b.size).sum(),
        missing_titles: books
            .iter()
            .filter(|b| b.title.trim().is_empty() || b.title.starts_with("aacid__"))
            .count(),
        duxiu_count: books.iter().filter(|b| !b.duxiu_ssid.is_empty()).count(),
        md5_count: books.iter().filter(|b| !b.md5.is_empty()).count(),
        vault_chunks,
        vault_bytes,
        quota_bytes: config.network.quota_bytes,
        manifest_blobs: count_manifest_blobs(&config.identity.data_dir),
        peer_id: read_peer_id(&config.identity.data_dir),
    }
}

#[derive(Clone, Default)]
struct LedgerAccountView {
    registered: bool,
    is_relay: bool,
    balance_units: u64,
    online_minutes: u64,
    checkpoint_hash: String,
    faucet_claimed: bool,
}

#[derive(Clone, Default)]
struct LedgerCheckpointView {
    network_id: String,
    genesis_hash: String,
    seq: u64,
    hash: String,
    relay: String,
    signature_verified: bool,
}

#[derive(Clone, Default)]
struct LedgerHistoryEntryView {
    kind: String,
    delta_units: i64,
    balance_after_units: u64,
    detail: String,
    timestamp_unix: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum LedgerSubview {
    #[default]
    Overview,
    History,
}

#[derive(Clone, Default)]
struct LedgerView {
    loading: bool,
    loaded: bool,
    error: Option<String>,
    notice: Option<String>,
    account: Option<LedgerAccountView>,
    checkpoint: Option<LedgerCheckpointView>,
    history_loading: bool,
    history_loaded: bool,
    history_error: Option<String>,
    history_entries: Vec<LedgerHistoryEntryView>,
    subview: LedgerSubview,
    checkpoint_expanded: bool,
}

/// Format integer ledger units (1 ARC = 100,000,000 units) without floats.
fn format_arc_units(units: u64) -> String {
    const UNITS_PER_ARC: u64 = 100_000_000;
    let whole = units / UNITS_PER_ARC;
    let frac = units % UNITS_PER_ARC;
    if frac == 0 {
        return format!("{whole} ARC");
    }
    let mut digits = format!("{frac:08}");
    while digits.ends_with('0') {
        digits.pop();
    }
    format!("{whole}.{digits} ARC")
}

fn parse_arc_amount(input: &str) -> Result<u64, String> {
    const UNITS_PER_ARC: u64 = 100_000_000;
    let text = input.trim();
    if text.is_empty() {
        return Err("请输入转账金额".into());
    }
    let (whole, frac) = text.split_once('.').unwrap_or((text, ""));
    if (whole.is_empty() && frac.is_empty())
        || !whole.chars().all(|c| c.is_ascii_digit())
        || !frac.chars().all(|c| c.is_ascii_digit())
        || frac.len() > 8
    {
        return Err("金额格式无效（应为非负十进制数，最多 8 位小数）".into());
    }
    let whole_units: u64 = if whole.is_empty() {
        0
    } else {
        whole.parse::<u64>().map_err(|_| "金额过大".to_string())?
    };
    let mut frac_digits = frac.to_string();
    while frac_digits.len() < 8 {
        frac_digits.push('0');
    }
    let frac_units: u64 = frac_digits
        .parse::<u64>()
        .map_err(|_| "金额格式无效".to_string())?;
    whole_units
        .checked_mul(UNITS_PER_ARC)
        .and_then(|units| units.checked_add(frac_units))
        .ok_or_else(|| "金额过大".to_string())
}

fn format_signed_arc_units(delta: i64) -> String {
    if delta == 0 {
        return "0 ARC".to_string();
    }
    let abs = delta.unsigned_abs();
    if delta < 0 {
        format!("-{}", format_arc_units(abs))
    } else {
        format!("+{}", format_arc_units(abs))
    }
}

fn format_history_detail(detail: &serde_json::Value) -> String {
    let Some(map) = detail.as_object() else {
        return String::new();
    };
    map.iter()
        .map(|(key, value)| match value {
            serde_json::Value::String(text) => format!("{key}={text}"),
            other => format!("{key}={other}"),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn ledger_event_label(kind: &str) -> &str {
    match kind {
        "faucet" => "测试网初始发放",
        "online_lottery" => "在线奖励",
        "storage_reward" => "存储奖励",
        "transfer_in" => "转账转入",
        "transfer_out" => "转账转出",
        "download_escrow" => "下载托管冻结",
        "download_provider" => "下载分成（提供分片）",
        "download_random_peer" => "下载网络奖励（在线节点）",
        "download_random_relay" => "下载中继奖励",
        "download_refund" => "下载退款",
        "import_immediate" => "导入即时奖励",
        "import_unlock" => "导入解锁奖励",
        "import_vesting" => "导入分期奖励",
        other => other,
    }
}

/// Convert Unix seconds to UTC civil date/time parts (year, month, day, hour, minute, second).
fn unix_to_utc_parts(unix: u64) -> (u32, u32, u32, u32, u32, u32) {
    let unix = unix.min(i64::MAX as u64) as i64;
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400) as u32;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (mp + if mp < 10 { 3 } else { -9 }) as u32;
    if month <= 2 {
        year += 1;
    }
    (
        year as u32,
        month,
        day,
        secs / 3_600,
        (secs % 3_600) / 60,
        secs % 60,
    )
}

fn format_utc_timestamp(unix: u64) -> String {
    let (year, month, day, hour, minute, second) = unix_to_utc_parts(unix);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

#[cfg(windows)]
fn format_local_timestamp(unix: u64) -> String {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::Time::SystemTimeToTzSpecificLocalTime;
    let (year, month, day, hour, minute, second) = unix_to_utc_parts(unix);
    let utc = SYSTEMTIME {
        wYear: year as u16,
        wMonth: month as u16,
        wDayOfWeek: 0,
        wDay: day as u16,
        wHour: hour as u16,
        wMinute: minute as u16,
        wSecond: second as u16,
        wMilliseconds: 0,
    };
    let mut local = SYSTEMTIME::default();
    let ok = unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) };
    if ok != 0 {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond
        )
    } else {
        format_utc_timestamp(unix)
    }
}

#[cfg(unix)]
fn format_local_timestamp(unix: u64) -> String {
    let time = unix.min(i64::MAX as u64) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&time, &mut tm).is_null() };
    if ok {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    } else {
        format_utc_timestamp(unix)
    }
}

#[cfg(not(any(windows, unix)))]
fn format_local_timestamp(unix: u64) -> String {
    format_utc_timestamp(unix)
}

fn ledger_history_row(
    entry: &LedgerHistoryEntryView,
    muted: Hsla,
    success: Hsla,
    danger: Hsla,
) -> AnyElement {
    let amount_color = if entry.delta_units >= 0 {
        success
    } else {
        danger
    };
    let time_text = if entry.timestamp_unix > 0 {
        format_local_timestamp(entry.timestamp_unix)
    } else {
        String::new()
    };
    h_flex()
        .w_full()
        .flex_shrink_0()
        .gap_2()
        .items_start()
        .py(px(5.))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .text_xs()
                                .font_medium()
                                .child(ledger_event_label(&entry.kind).to_string()),
                        )
                        .when(!time_text.is_empty(), |el| {
                            el.child(div().text_xs().text_color(muted).child(time_text))
                        }),
                )
                .when(!entry.detail.is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .truncate()
                            .child(entry.detail.clone()),
                    )
                }),
        )
        .child(
            v_flex()
                .w(px(190.))
                .flex_shrink_0()
                .items_end()
                .child(
                    div()
                        .text_xs()
                        .text_color(amount_color)
                        .child(format_signed_arc_units(entry.delta_units)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(format!("余额 {}", format_arc_units(entry.balance_after_units))),
                ),
        )
        .into_any_element()
}

fn peer_id_display_parts(id: &str) -> (String, String) {
    if id.len() <= 16 {
        return (id.to_string(), String::new());
    }
    (format!("{}…", &id[..6]), id[id.len() - 8..].to_string())
}

fn peer_id_badge(id: &str, base: Hsla, highlight: Hsla) -> AnyElement {
    let (prefix, tail) = peer_id_display_parts(id);
    h_flex()
        .items_center()
        .gap_0()
        .text_xs()
        .text_color(base)
        .child(div().child(prefix))
        .child(div().text_color(highlight).font_semibold().child(tail))
        .into_any_element()
}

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
fn pick_folder_dialog() -> Option<PathBuf> {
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
fn pick_folder_dialog() -> Option<PathBuf> {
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
fn pick_folder_dialog() -> Option<PathBuf> {
    None
}

#[cfg(windows)]
fn pick_files_dialog() -> Vec<PathBuf> {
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
fn pick_files_dialog() -> Vec<PathBuf> {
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
fn pick_files_dialog() -> Vec<PathBuf> {
    Vec::new()
}

fn bootstrap_host(addr: &str) -> String {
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

#[derive(Clone)]
struct UploadFileEntry {
    path: String,
    input: Entity<InputState>,
}

struct DesktopApp {
    config: Config,
    config_path: PathBuf,
    page: Page,
    // Library
    input_state: Entity<InputState>,
    all_books: Rc<Vec<BookRow>>,
    rows: Rc<Vec<BookRow>>,
    library_page: usize,
    // Download / upload forms
    download_alias: Entity<InputState>,
    download_output: Entity<InputState>,
    upload_files: Vec<UploadFileEntry>,
    import_pack: Entity<InputState>,
    import_metadata: Entity<InputState>,
    // Ledger transfer form
    ledger_to: Entity<InputState>,
    ledger_amount: Entity<InputState>,
    // Settings form
    cfg_data_dir: Entity<InputState>,
    cfg_quota_gb: Entity<InputState>,
    cfg_mode: NodeMode,
    cfg_port: Entity<InputState>,
    cfg_public_ip: Entity<InputState>,
    bootstrap_tags: Vec<String>,
    bootstrap_draft: Entity<InputState>,
    bootstrap_error: Option<String>,
    target_tags: Vec<String>,
    target_draft: Entity<InputState>,
    target_error: Option<String>,
    cfg_volunteer_name: Entity<InputState>,
    cfg_language: String,
    cfg_log_level: String,
    cfg_theme: String,
    cfg_auto_start: Rc<Cell<bool>>,
    cfg_close_to_tray: Rc<Cell<bool>>,
    cfg_max_file_size_enabled: Rc<Cell<bool>>,
    cfg_max_file_size_mb: Entity<InputState>,
    consent: Rc<Cell<bool>>,
    shared: Shared,
    // Runtime state
    dashboard: DashboardStats,
    ledger: LedgerView,
    daemon: DaemonView,
    api_addr: String,
    node_child: Rc<RefCell<Option<Child>>>,
    node_owned: Rc<Cell<bool>>,
    node_starting: Rc<Cell<bool>>,
    refreshing: bool,
    books_loading: bool,
    books_reload_pending: bool,
    last_result_seen: Option<String>,
    last_result_seen_seq: u64,
    last_progress_log_key: Option<(String, usize)>,
    busy: bool,
    task_label: String,
    log: String,
    log_drawer_open: bool,
    language_dropdown_open: bool,
    copied_md5: Option<(String, Instant)>,
    _subscriptions: Vec<Subscription>,
}

fn kill_managed_child(slot: &Rc<RefCell<Option<Child>>>) -> bool {
    if let Ok(mut slot) = slot.try_borrow_mut() {
        if let Some(mut child) = slot.take() {
            let _ = child.kill();
            let _ = child.wait();
            return true;
        }
    }
    false
}

impl Drop for DesktopApp {
    fn drop(&mut self) {
        kill_managed_child(&self.node_child);
    }
}

impl DesktopApp {
    fn new(window: &mut Window, cx: &mut Context<Self>, shared: Shared) -> Self {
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

    fn append_log(&mut self, text: &str) {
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

    fn reload_books(&mut self, cx: &mut Context<Self>) {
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

    fn apply_daemon_status(&mut self, result: Result<String, String>, cx: &mut Context<Self>) {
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

    fn ensure_node_started(&mut self, cx: &mut Context<Self>) {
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

    fn stop_node(&mut self, cx: &mut Context<Self>) {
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

    fn refresh_node_now(&mut self, cx: &mut Context<Self>) {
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

    fn submit_api_task(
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

    fn start_download(&mut self, cx: &mut Context<Self>) {
        let raw = self.download_alias.read(cx).value().trim().to_string();
        if raw.is_empty() {
            self.append_log("请输入 32 位 MD5、md5:<32位hex> 或 manifest.json 路径。");
            cx.notify();
            return;
        }
        let alias = normalize_download_alias(&raw);
        let output = self.download_output.read(cx).value().trim().to_string();
        let output_path = if output.is_empty() {
            let dir = self.config.identity.data_dir.join("downloads");
            let _ = std::fs::create_dir_all(&dir);
            dir
        } else {
            PathBuf::from(output)
        };
        let body = serde_json::json!({
            "alias": alias,
            "output": output_path.display().to_string(),
        });
        self.submit_api_task("下载", "/api/v1/tasks/download", body, cx);
    }

    fn choose_upload_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = pick_files_dialog();
        if picked.is_empty() {
            return;
        }
        let mut added = 0usize;
        for path in picked {
            let text = path.display().to_string();
            if !text.is_empty() && !self.upload_files.iter().any(|e| e.path == text) {
                let input = cx.new(|cx| InputState::new(window, cx).default_value(text.clone()));
                self.upload_files
                    .push(UploadFileEntry { path: text, input });
                added += 1;
            }
        }
        self.append_log(&format!(
            "已选择 {} 个文件（当前待上传 {} 个）",
            added,
            self.upload_files.len()
        ));
        cx.notify();
    }

    fn remove_upload_file(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.upload_files.len() {
            self.upload_files.remove(index);
        }
        cx.notify();
    }

    fn start_upload(&mut self, local_only: bool, cx: &mut Context<Self>) {
        let mut files: Vec<String> = self
            .upload_files
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        if files.is_empty() {
            self.append_log("请先点击“选择文件…”添加要上传的文件（支持多选）。");
            cx.notify();
            return;
        }
        let max_mb = self.config.tasks.max_file_size_mb;
        if max_mb > 0 {
            let limit = max_mb.saturating_mul(1024 * 1024);
            let mut allowed = Vec::new();
            for path in files {
                let name = Path::new(&path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&path)
                    .to_string();
                match std::fs::metadata(&path) {
                    Ok(meta) if meta.len() <= limit => allowed.push(path),
                    Ok(meta) => self.append_log(&format!(
                        "[上传][失败] {name}：文件大小 {:.2} MB 超过单文件上限 {} MB",
                        meta.len() as f64 / (1024.0 * 1024.0),
                        max_mb
                    )),
                    Err(e) => {
                        self.append_log(&format!("[上传][失败] {name}：读取文件信息失败: {e}"))
                    }
                }
            }
            files = allowed;
            if files.is_empty() {
                self.append_log("没有符合体积上限的文件可上传。");
                cx.notify();
                return;
            }
        }
        let body = serde_json::json!({
            "files": files,
            "title": serde_json::Value::Null,
            "author": "",
            "local_only": local_only,
        });
        let label = if local_only { "本地导入" } else { "上传" };
        self.submit_api_task(label, "/api/v1/tasks/upload", body, cx);
    }

    fn start_import(&mut self, share: bool, cx: &mut Context<Self>) {
        let path = self.import_pack.read(cx).value().trim().to_string();
        if path.is_empty() {
            self.append_log("请先填写数据包目录或文件路径。");
            cx.notify();
            return;
        }
        let metadata_raw = self.import_metadata.read(cx).value().trim().to_string();
        let metadata: Vec<String> = metadata_raw
            .split([',', ';', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        let max_file_size = match self.config.tasks.max_file_size_mb {
            0 => u64::MAX,
            mb => mb.saturating_mul(1024 * 1024),
        };
        let body = serde_json::json!({
            "path": path,
            "metadata": metadata,
            "share": share,
            "max_file_size": max_file_size,
        });
        let label = if share {
            "导入并分发"
        } else {
            "导入到本地"
        };
        self.submit_api_task(label, "/api/v1/tasks/import", body, cx);
    }

    fn choose_import_pack(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(base) = pick_folder_dialog() else {
            return;
        };
        let path = base.display().to_string();
        let pack = self.import_pack.clone();
        pack.update(cx, |state, cx| state.set_value(path.clone(), window, cx));
        cx.notify();
    }

    fn choose_import_metadata(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = pick_files_dialog();
        if picked.is_empty() {
            return;
        }
        let paths = picked
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let metadata = self.import_metadata.clone();
        metadata.update(cx, |state, cx| state.set_value(paths, window, cx));
        cx.notify();
    }

    fn start_rebalance(&mut self, dry_run: bool, cx: &mut Context<Self>) {
        let label = if dry_run {
            "Rebalance 预览"
        } else {
            "Rebalance 执行"
        };
        self.submit_api_task(
            label,
            "/api/v1/tasks/rebalance",
            serde_json::json!({ "dry_run": dry_run }),
            cx,
        );
    }

    fn apply_ledger_results(
        &mut self,
        account: Result<String, String>,
        checkpoint: Result<String, String>,
    ) {
        self.ledger.loaded = true;
        let mut error = None;
        match account {
            Ok(body) => match serde_json::from_str::<serde_json::Value>(&body) {
                Ok(value) if value.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                    let faucet_claimed = value
                        .get("faucet_claimed")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    self.ledger.account = Some(LedgerAccountView {
                        registered: value
                            .get("registered")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        is_relay: value
                            .get("is_relay")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        balance_units: value
                            .get("balance_units")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                        online_minutes: value
                            .get("online_minutes")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                        checkpoint_hash: value
                            .get("checkpoint_hash")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        faucet_claimed,
                    });
                    if faucet_claimed {
                        self.mark_faucet_claimed();
                    }
                }
                Ok(value) => {
                    self.ledger.account = None;
                    error = Some(
                        value
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("账本账户查询失败")
                            .to_string(),
                    );
                }
                Err(e) => {
                    self.ledger.account = None;
                    error = Some(format!("解析账户响应失败: {e}"));
                }
            },
            Err(e) => {
                self.ledger.account = None;
                error = Some(e);
            }
        }
        match checkpoint {
            Ok(body) => match serde_json::from_str::<serde_json::Value>(&body) {
                Ok(value) if value.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                    self.ledger.checkpoint = Some(LedgerCheckpointView {
                        network_id: value
                            .get("network_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        genesis_hash: value
                            .get("genesis_hash")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        seq: value.get("seq").and_then(|v| v.as_u64()).unwrap_or(0),
                        hash: value
                            .get("hash")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        relay: value
                            .get("relay")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        signature_verified: value
                            .get("signature_verified")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                    });
                }
                Ok(value) if error.is_none() => {
                    self.ledger.checkpoint = None;
                    error = Some(
                        value
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("账本检查点查询失败")
                            .to_string(),
                    );
                }
                Ok(_) => {}
                Err(e) => {
                    if error.is_none() {
                        error = Some(format!("解析检查点响应失败: {e}"));
                    }
                }
            },
            Err(e) => {
                if error.is_none() {
                    error = Some(e);
                }
            }
        }
        self.ledger.error = error;
    }

    fn refresh_ledger(&mut self, cx: &mut Context<Self>) {
        if self.ledger.loading {
            return;
        }
        let addr = self.api_addr.clone();
        self.ledger.loading = true;
        self.ledger.error = None;
        cx.notify();
        let task = cx.background_spawn(async move {
            let account = http_call(&addr, "GET", "/api/v1/ledger/account", None);
            let checkpoint = http_call(&addr, "GET", "/api/v1/ledger/checkpoint", None);
            (account, checkpoint)
        });
        cx.spawn(async move |this, cx| {
            let (account, checkpoint) = task.await;
            let _ = this.update(cx, |app, cx| {
                app.ledger.loading = false;
                app.apply_ledger_results(account, checkpoint);
                cx.notify();
            });
        })
        .detach();
    }

    fn on_ledger_subview_select(
        &mut self,
        value: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if value.eq_ignore_ascii_case("history") {
            self.open_ledger_history(cx);
        } else {
            self.ledger.subview = LedgerSubview::Overview;
            cx.notify();
        }
    }

    fn open_ledger_history(&mut self, cx: &mut Context<Self>) {
        self.ledger.subview = LedgerSubview::History;
        if !self.ledger.history_loading {
            self.request_ledger_history(cx);
        } else {
            cx.notify();
        }
    }

    fn mark_faucet_claimed(&mut self) {
        if self.config.ledger.faucet_claimed {
            return;
        }
        let mut next = self.config.clone();
        next.ledger.faucet_claimed = true;
        if let Err(e) = next.save(&self.config_path) {
            self.append_log(&format!("[Ledger] 记录 Faucet 已领取状态到配置失败：{e}"));
        }
        self.config = next.clone();
        self.shared.config.replace(next);
    }

    fn request_ledger_faucet(&mut self, cx: &mut Context<Self>) {
        if self.ledger.loading {
            return;
        }
        let addr = self.api_addr.clone();
        self.ledger.loading = true;
        self.ledger.notice = None;
        self.ledger.error = None;
        cx.notify();
        let task = cx.background_spawn(async move {
            http_call(&addr, "POST", "/api/v1/ledger/faucet", Some("{}"))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |app, cx| {
                app.ledger.loading = false;
                let outcome = match result {
                    Ok(body) => match serde_json::from_str::<serde_json::Value>(&body) {
                        Ok(value) if value.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                            Ok(value
                                .get("message")
                                .and_then(|v| v.as_str())
                                .unwrap_or("Faucet 已领取")
                                .to_string())
                        }
                        Ok(value) => Err(value
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Faucet 失败")
                            .to_string()),
                        Err(e) => Err(format!("解析 Faucet 响应失败: {e}")),
                    },
                    Err(e) => Err(e),
                };
                match outcome {
                    Ok(message) => {
                        app.ledger.notice = Some(format!("测试网 Faucet 成功：{message}"));
                        app.append_log(&format!("[Ledger] Faucet 成功：{message}"));
                        app.mark_faucet_claimed();
                        app.refresh_ledger(cx);
                        app.request_ledger_history(cx);
                    }
                    Err(message) => {
                        app.ledger.error = Some(message.clone());
                        app.append_log(&format!("[Ledger] Faucet 失败：{message}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn request_ledger_history(&mut self, cx: &mut Context<Self>) {
        if self.ledger.history_loading {
            return;
        }
        let addr = self.api_addr.clone();
        self.ledger.history_loading = true;
        self.ledger.history_error = None;
        cx.notify();
        let task = cx.background_spawn(async move {
            http_call(&addr, "GET", "/api/v1/ledger/history?limit=200", None)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |app, cx| {
                app.ledger.history_loading = false;
                app.ledger.history_loaded = true;
                match result {
                    Ok(body) => match serde_json::from_str::<serde_json::Value>(&body) {
                        Ok(value) if value.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                            let entries = value
                                .get("entries")
                                .and_then(|v| v.as_array())
                                .map(|rows| {
                                    rows.iter()
                                        .map(|row| LedgerHistoryEntryView {
                                            kind: row
                                                .get("kind")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("unknown")
                                                .to_string(),
                                            delta_units: row
                                                .get("delta_units")
                                                .and_then(|v| v.as_i64())
                                                .unwrap_or(0),
                                            balance_after_units: row
                                                .get("balance_after_units")
                                                .and_then(|v| v.as_u64())
                                                .unwrap_or(0),
                                            detail: row
                                                .get("detail")
                                                .map(format_history_detail)
                                                .unwrap_or_default(),
                                            timestamp_unix: row
                                                .get("timestamp_unix")
                                                .and_then(|v| v.as_u64())
                                                .unwrap_or(0),
                                        })
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default();
                            let claimed_before = entries
                                .iter()
                                .any(|entry| entry.kind.as_str() == "faucet");
                            app.ledger.history_entries = entries;
                            app.ledger.history_error = None;
                            if claimed_before {
                                app.mark_faucet_claimed();
                            }
                        }
                        Ok(value) => {
                            app.ledger.history_entries.clear();
                            app.ledger.history_error = Some(
                                value
                                    .get("error")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("账本历史查询失败")
                                    .to_string(),
                            );
                        }
                        Err(e) => {
                            app.ledger.history_entries.clear();
                            app.ledger.history_error = Some(format!("解析历史响应失败: {e}"));
                        }
                    },
                    Err(e) => {
                        app.ledger.history_entries.clear();
                        app.ledger.history_error = Some(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn request_ledger_transfer(&mut self, cx: &mut Context<Self>) {
        if self.ledger.loading {
            return;
        }
        let to = self.ledger_to.read(cx).value().trim().to_string();
        let amount_text = self.ledger_amount.read(cx).value();
        if to.is_empty() {
            self.ledger.error = Some("请输入收款方 PeerId".into());
            cx.notify();
            return;
        }
        let amount_units = match parse_arc_amount(&amount_text) {
            Ok(units) if units > 0 => units,
            Ok(_) => {
                self.ledger.error = Some("转账金额必须大于 0".into());
                cx.notify();
                return;
            }
            Err(e) => {
                self.ledger.error = Some(e);
                cx.notify();
                return;
            }
        };
        let addr = self.api_addr.clone();
        self.ledger.loading = true;
        self.ledger.notice = None;
        self.ledger.error = None;
        cx.notify();
        let body = serde_json::json!({
            "to": to,
            "amount_units": amount_units,
        })
        .to_string();
        let task = cx.background_spawn(async move {
            http_call(&addr, "POST", "/api/v1/ledger/transfer", Some(&body))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |app, cx| {
                app.ledger.loading = false;
                let outcome = match result {
                    Ok(body) => match serde_json::from_str::<serde_json::Value>(&body) {
                        Ok(value) if value.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                            let net = value.get("net_units").and_then(|v| v.as_u64()).unwrap_or(0);
                            let tax = value
                                .get("tax_burned_units")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            Ok(format!(
                                "转账成功：到账 {}，销毁税 {}",
                                format_arc_units(net),
                                format_arc_units(tax)
                            ))
                        }
                        Ok(value) => Err(value
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("转账失败")
                            .to_string()),
                        Err(e) => Err(format!("解析转账响应失败: {e}")),
                    },
                    Err(e) => Err(e),
                };
                match outcome {
                    Ok(message) => {
                        app.ledger.notice = Some(message.clone());
                        app.append_log(&format!("[Ledger] {message}"));
                        app.refresh_ledger(cx);
                        app.request_ledger_history(cx);
                    }
                    Err(message) => {
                        app.ledger.error = Some(message.clone());
                        app.append_log(&format!("[Ledger] 转账失败：{message}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_diagnostics(&mut self, cx: &mut Context<Self>) {
        let addr = self.api_addr.clone();
        let task = cx
            .background_spawn(async move { http_call(&addr, "GET", "/api/v1/diagnostics", None) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |app, cx| {
                match result {
                    Ok(body) => app.append_log(&body),
                    Err(e) => app.append_log(&format!("[诊断] 失败: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn commit_tags(
        &mut self,
        kind: TagKind,
        validator: fn(&str) -> Result<String, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (draft, tags, error) = match kind {
            TagKind::Bootstrap => (
                self.bootstrap_draft.clone(),
                &mut self.bootstrap_tags,
                &mut self.bootstrap_error,
            ),
            TagKind::Target => (
                self.target_draft.clone(),
                &mut self.target_tags,
                &mut self.target_error,
            ),
        };
        let raw = draft.read(cx).value().trim().to_string();
        if raw.is_empty() {
            return;
        }
        let mut parsed = Vec::new();
        for part in split_tag_text(&raw) {
            match validator(&part) {
                Ok(tag) => {
                    if !tags.contains(&tag) && !parsed.contains(&tag) {
                        parsed.push(tag);
                    }
                }
                Err(e) => {
                    *error = Some(e);
                    cx.notify();
                    return;
                }
            }
        }
        tags.extend(parsed);
        *error = None;
        draft.update(cx, |state, cx| state.set_value("", window, cx));
        cx.notify();
    }

    fn commit_bootstrap_tags(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_tags(TagKind::Bootstrap, validate_bootstrap_tag, window, cx);
    }

    fn commit_target_tags(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_tags(TagKind::Target, validate_target_tag, window, cx);
    }

    fn remove_tag(&mut self, kind: TagKind, index: usize, cx: &mut Context<Self>) {
        match kind {
            TagKind::Bootstrap => {
                if index < self.bootstrap_tags.len() {
                    self.bootstrap_tags.remove(index);
                }
                self.bootstrap_error = None;
            }
            TagKind::Target => {
                if index < self.target_tags.len() {
                    self.target_tags.remove(index);
                }
                self.target_error = None;
            }
        }
        cx.notify();
    }

    fn clear_tags(&mut self, kind: TagKind, cx: &mut Context<Self>) {
        match kind {
            TagKind::Bootstrap => {
                self.bootstrap_tags.clear();
                self.bootstrap_error = None;
            }
            TagKind::Target => {
                self.target_tags.clear();
                self.target_error = None;
            }
        }
        cx.notify();
    }

    fn choose_data_dir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(base) = pick_folder_dialog() else {
            return;
        };
        let target = base.join("arcanet-data");
        match std::fs::create_dir_all(&target) {
            Ok(()) => {
                let path_text = target.display().to_string();
                let draft = self.cfg_data_dir.clone();
                draft.update(cx, |state, cx| {
                    state.set_value(path_text.clone(), window, cx)
                });
                self.append_log(&format!(
                    "数据目录已设置为：{}（已创建 arcanet-data 文件夹；保存配置并重启节点后生效）",
                    target.display()
                ));
                cx.notify();
            }
            Err(e) => {
                self.append_log(&format!("创建数据目录失败 {}: {e}", target.display()));
                cx.notify();
            }
        }
    }

    fn save_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let data_dir = self.cfg_data_dir.read(cx).value().trim().to_string();
        let quota_raw = self.cfg_quota_gb.read(cx).value().trim().to_string();
        let mode = self.cfg_mode;
        let port_raw = self.cfg_port.read(cx).value().trim().to_string();
        let public_ip = self.cfg_public_ip.read(cx).value().trim().to_string();
        let bootstraps = self.bootstrap_tags.clone();
        let upload_targets = self.target_tags.clone();
        let volunteer_name = self.cfg_volunteer_name.read(cx).value().trim().to_string();
        let language = self.cfg_language.clone();
        let log_level = self.cfg_log_level.clone();
        let theme_setting = self.cfg_theme.clone();
        let auto_start = self.cfg_auto_start.get();
        let close_to_tray = self.cfg_close_to_tray.get();
        let max_file_limit_enabled = self.cfg_max_file_size_enabled.get();
        let max_file_limit_raw = self
            .cfg_max_file_size_mb
            .read(cx)
            .value()
            .trim()
            .to_string();
        let max_file_size_mb = if max_file_limit_enabled {
            match max_file_limit_raw.parse::<u64>() {
                Ok(value) if value > 0 => value,
                _ => {
                    self.append_log(&format!(
                        "设置失败：单文件体积上限必须是正整数（MB），收到 {max_file_limit_raw:?}"
                    ));
                    cx.notify();
                    return;
                }
            }
        } else {
            0
        };

        let port: u16 = match port_raw.parse() {
            Ok(port) => port,
            Err(_) => {
                self.append_log(&format!("设置失败：端口无效 {port_raw:?}"));
                cx.notify();
                return;
            }
        };
        let quota_gb: f64 = match quota_raw.parse() {
            Ok(value) if value >= 1.0 => value,
            _ => {
                self.append_log(&format!(
                    "设置失败：存储配额必须是 ≥1 的数字（GiB），收到 {quota_raw:?}"
                ));
                cx.notify();
                return;
            }
        };
        let mut next = self.config.clone();
        let data_dir_path = PathBuf::from(data_dir);
        next.identity.data_dir = if data_dir_path.is_relative() {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf))
                .filter(|dir| !dir.as_os_str().is_empty())
                .map(|dir| dir.join(&data_dir_path))
                .unwrap_or(data_dir_path)
        } else {
            data_dir_path
        };
        next.network.quota_bytes = (quota_gb * 1024.0 * 1024.0 * 1024.0).round() as u64;
        next.network.mode = mode;
        next.network.port = port;
        next.network.public_ip = public_ip;
        next.network.bootstraps = bootstraps;
        next.tasks.upload_targets = upload_targets;
        next.tasks.max_file_size_mb = max_file_size_mb;
        next.volunteer.display_name = volunteer_name;
        next.volunteer.consent_attribution = self.consent.get();
        next.ui.language = language;
        next.ui.theme = theme_setting.clone();
        next.ui.close_to_tray = close_to_tray;
        next.system.auto_start = auto_start;
        next.log.level = log_level;
        let auto_start_changed = next.system.auto_start != self.config.system.auto_start;
        match next.save(&self.config_path) {
            Ok(()) => {
                let msg = format!(
                    "配置已保存：{}（修改数据目录/端口/引导地址后，请停止并重新启动节点生效）",
                    self.config_path.display()
                );
                let autostart_result = if auto_start || auto_start_changed {
                    autostart::sync(auto_start)
                } else {
                    Ok(())
                };
                let tray_available = self.shared.tray.borrow().is_some();
                self.config = next.clone();
                self.shared
                    .close_to_tray
                    .set(close_to_tray && tray_available);
                self.shared.config.replace(next);
                apply_app_theme(theme_mode_for(&theme_setting), Some(window), cx);
                self.reload_books(cx);
                self.log.clear();
                self.append_log(&msg);
                if close_to_tray && !tray_available {
                    self.append_log("警告：当前系统托盘不可用，关闭窗口不会隐藏到托盘");
                }
                if let Err(e) = autostart_result {
                    self.append_log(&e);
                }
            }
            Err(e) => {
                self.append_log(&format!("保存配置失败：{e}"));
            }
        }
        cx.notify();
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
            }
            cx.notify();
        }))
        .into_any_element()
    }

    fn render_dashboard(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let card_bg = cx.theme().secondary;
        let radius = cx.theme().radius_lg;
        let stats = self.dashboard.clone();
        let daemon = self.daemon.clone();
        let node_owned = self.node_owned.get();
        let node_starting = self.node_starting.get();
        let refreshing = self.refreshing;
        let mode = self.config.network.mode.to_string();
        let port = self.config.network.port;
        let data_dir = redact_path(&self.config.identity.data_dir);
        let peer_id = if daemon.peer_id.is_empty() {
            stats.peer_id.clone().unwrap_or_default()
        } else {
            daemon.peer_id.clone()
        };
        let quota_pct = if stats.quota_bytes > 0 {
            stats.vault_bytes as f64 * 100.0 / stats.quota_bytes as f64
        } else {
            0.0
        };
        let with_title = stats.books.saturating_sub(stats.missing_titles);
        let card = move |title: &'static str, value: String, sub: String| -> AnyElement {
            v_flex()
                .flex_1()
                .min_w_0()
                .p_3()
                .gap_1()
                .rounded(radius)
                .border_1()
                .border_color(border)
                .bg(card_bg)
                .child(div().text_sm().text_color(muted).child(title))
                .child(div().text_xl().font_semibold().child(value))
                .child(div().text_xs().text_color(muted).child(sub))
                .into_any_element()
        };

        let mut relay_rows: Vec<AnyElement> = Vec::new();
        let mut storage_summary: Option<AnyElement> = None;
        if !daemon.running {
            relay_rows.push(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(if node_starting {
                        "节点启动中…"
                    } else {
                        "节点未运行（点击右上角“启动节点”或先运行 arcanet-node run）"
                    })
                    .into_any_element(),
            );
            for addr in &self.config.network.bootstraps {
                relay_rows.push(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(format!("已配置 {}", bootstrap_host(addr)))
                        .into_any_element(),
                );
            }
        } else {
            if self.config.network.bootstraps.is_empty() {
                relay_rows.push(
                    div()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child("未配置引导节点（network.bootstraps），无法发现其他节点")
                        .into_any_element(),
                );
            }
            let mut listed_relays: Vec<String> = Vec::new();
            // Configured relay/bootstrap nodes first, in config order.
            for addr in &self.config.network.bootstraps {
                let pid = addr.rsplit("/p2p/").next().unwrap_or("").to_string();
                let host = bootstrap_host(addr);
                if let Some(peer) = daemon
                    .connected_peers
                    .iter()
                    .find(|p| p.is_relay && p.peer_id == pid)
                {
                    listed_relays.push(pid);
                    let rtt = peer
                        .rtt_ms
                        .map(|ms| format!(" · {ms} ms"))
                        .unwrap_or_default();
                    relay_rows.push(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().success)
                                    .child("● 在线"),
                            )
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_sm()
                                            .line_height(relative(1.0))
                                            .pb(px(1.))
                                            .child(format!("中继 {host} ·")),
                                    )
                                    .child(peer_id_badge(&peer.peer_id, muted, cx.theme().link))
                                    .when(!rtt.is_empty(), |el| {
                                        el.child(div().text_xs().text_color(muted).child(rtt))
                                    }),
                            )
                            .into_any_element(),
                    );
                } else {
                    relay_rows.push(
                        div()
                            .text_sm()
                            .text_color(cx.theme().danger)
                            .child(format!("○ 未连接 {host}"))
                            .into_any_element(),
                    );
                }
            }
            // Any connected relay not listed in bootstraps.
            for peer in daemon.connected_peers.iter().filter(|p| p.is_relay) {
                if listed_relays.contains(&peer.peer_id) {
                    continue;
                }
                let rtt = peer
                    .rtt_ms
                    .map(|ms| format!(" · {ms} ms"))
                    .unwrap_or_default();
                relay_rows.push(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().success)
                                .child("● 在线"),
                        )
                        .child(
                            h_flex()
                                .min_w_0()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .text_sm()
                                        .line_height(relative(1.0))
                                        .pb(px(1.))
                                        .child("中继 relay ·"),
                                )
                                .child(peer_id_badge(&peer.peer_id, muted, cx.theme().link))
                                .when(!rtt.is_empty(), |el| {
                                    el.child(div().text_xs().text_color(muted).child(rtt))
                                }),
                        )
                        .into_any_element(),
                );
            }
            // Ordinary peers sorted by RTT ascending.
            let mut peers: Vec<&PeerView> = daemon
                .connected_peers
                .iter()
                .filter(|p| !p.is_relay)
                .collect();
            peers.sort_by_key(|p| (p.rtt_ms.unwrap_or(u64::MAX), p.peer_id.clone()));
            for peer in peers {
                let rtt = peer
                    .rtt_ms
                    .map(|ms| format!(" · {ms} ms"))
                    .unwrap_or_default();
                relay_rows.push(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().success)
                                .child("● 在线"),
                        )
                        .child(
                            h_flex()
                                .min_w_0()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .text_sm()
                                        .line_height(relative(1.0))
                                        .pb(px(1.))
                                        .child("普通 peer"),
                                )
                                .child(peer_id_badge(&peer.peer_id, muted, cx.theme().link))
                                .when(!rtt.is_empty(), |el| {
                                    el.child(div().text_xs().text_color(muted).child(rtt))
                                })
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .line_height(relative(1.0))
                                        .text_color(if peer.via_relay {
                                            cx.theme().link
                                        } else {
                                            cx.theme().success
                                        })
                                        .child(if peer.via_relay {
                                            "[RELAY]"
                                        } else {
                                            "[DIRECT]"
                                        }),
                                ),
                        )
                        .into_any_element(),
                );
            }
            let storage_nodes = 1 + daemon.online_peers;
            storage_summary = Some(
                div()
                    .text_xs()
                    .text_color(if storage_nodes >= 4 {
                        cx.theme().success
                    } else {
                        muted
                    })
                    .child(format!(
                        "存储节点（含本机）：{storage_nodes} / 4；中继不存储书籍数据"
                    ))
                    .into_any_element(),
            );
        }
        let online_total = daemon.online_relays + daemon.online_peers;
        let node_summary = if daemon.running {
            format!(
                "在线 {online_total} 个（中继 {} · 普通 peer {}）",
                daemon.online_relays, daemon.online_peers
            )
        } else {
            format!("已配置 {} 个", self.config.network.bootstraps.len())
        };
        v_flex()
            .flex_1()
            .m_3()
            .p_4()
            .gap_3()
            .rounded(radius)
            .border_1()
            .border_color(border)
            .bg(cx.theme().secondary)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_xl().font_semibold().child("Dashboard"))
                    .child(secondary_button(
                        cx.theme(),
                        "dashboard-refresh",
                        if refreshing || node_starting {
                            "刷新中…"
                        } else if daemon.running {
                            "刷新状态"
                        } else {
                            "启动节点"
                        },
                        refreshing || node_starting,
                        cx.listener(|this, _, _, cx| this.refresh_node_now(cx)),
                    )),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_stretch()
                    .child(card(
                        "本地书目",
                        format!("{} 本", stats.books),
                        format!("原始总大小 {}", format_size(stats.total_size)),
                    ))
                    .child(card(
                        "Vault 存储",
                        format!("{} 分片", stats.vault_chunks),
                        format!(
                            "{} / {} ({:.1}%)",
                            format_size(stats.vault_bytes),
                            format_size(stats.quota_bytes),
                            quota_pct
                        ),
                    ))
                    .child(card(
                        "元数据完整度",
                        format!("{with_title} / {} 有书名", stats.books),
                        format!(
                            "读秀 SS {} · 有 MD5 {} · 缺书名 {}",
                            stats.duxiu_count, stats.md5_count, stats.missing_titles
                        ),
                    ))
                    .child(card(
                        "加密 Manifest",
                        format!("{} 个", stats.manifest_blobs),
                        "本地 manifest_blobs 缓存".to_string(),
                    )),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .p_3()
                            .gap_2()
                            .rounded(radius)
                            .border_1()
                            .border_color(border)
                            .bg(card_bg)
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(div().text_sm().text_color(muted).child("节点身份"))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(if daemon.running {
                                                cx.theme().success
                                            } else {
                                                cx.theme().danger
                                            })
                                            .child(if daemon.running {
                                                if node_owned {
                                                    "● 运行中（GUI 托管）"
                                                } else {
                                                    "● 运行中（附着 CLI 节点）"
                                                }
                                            } else if node_starting {
                                                "启动中…"
                                            } else {
                                                "○ 未运行"
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div().text_sm().child(format!("模式 {mode} · 端口 {port}")),
                                    )
                                    .child(if peer_id.is_empty() {
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child("PeerId 未生成（尚无 identity.key）")
                                            .into_any_element()
                                    } else {
                                        h_flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                div().text_xs().text_color(muted).child("PeerId"),
                                            )
                                            .child(peer_id_badge(&peer_id, muted, cx.theme().link))
                                            .into_any_element()
                                    }),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(ghost_button(
                                        cx.theme(),
                                        "copy-peer-id",
                                        "复制 PeerId",
                                        peer_id.is_empty(),
                                        cx.listener(|this, _, _, cx| {
                                            let id = if !this.daemon.peer_id.is_empty() {
                                                Some(this.daemon.peer_id.clone())
                                            } else {
                                                this.dashboard.peer_id.clone()
                                            };
                                            if let Some(id) = id {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    id.clone(),
                                                ));
                                                this.append_log(&format!("已复制 PeerId: {id}"));
                                                cx.notify();
                                            }
                                        }),
                                    ))
                                    .when(!daemon.running, |el| {
                                        el.child(primary_button(
                                            cx.theme(),
                                            "start-node",
                                            if node_starting {
                                                "启动中…"
                                            } else {
                                                "启动节点"
                                            },
                                            node_starting,
                                            cx.listener(|this, _, _, cx| {
                                                this.ensure_node_started(cx)
                                            }),
                                        ))
                                    })
                                    .when(daemon.running && node_owned, |el| {
                                        el.child(
                                            Button::new("stop-node")
                                                .label("停止节点")
                                                .small()
                                                .danger()
                                                .line_height(relative(1.0))
                                                .pb(px(1.))
                                                .on_click(
                                                    cx.listener(|this, _, _, cx| {
                                                        this.stop_node(cx)
                                                    }),
                                                ),
                                        )
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(format!("数据目录 {data_dir}")),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .p_3()
                            .gap_2()
                            .rounded(radius)
                            .border_1()
                            .border_color(border)
                            .bg(card_bg)
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(muted)
                                            .line_height(relative(1.0))
                                            .pb(px(1.))
                                            .child("引导 / 中继节点"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .line_height(relative(1.0))
                                            .child(node_summary),
                                    ),
                            )
                            .child(if relay_rows.is_empty() {
                                div()
                                    .text_sm()
                                    .text_color(muted)
                                    .child("暂无节点")
                                    .into_any_element()
                            } else {
                                v_flex()
                                    .id("dashboard-node-list")
                                    .w_full()
                                    .max_h(px(180.))
                                    .overflow_y_scroll()
                                    .gap(px(4.))
                                    .children(relay_rows)
                                    .into_any_element()
                            })
                            .when_some(storage_summary, |el, summary| el.child(summary)),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(secondary_button(
                        cx.theme(),
                        "dash-download",
                        "获取 / 下载",
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.page = Page::Download;
                            cx.notify();
                        }),
                    ))
                    .child(secondary_button(
                        cx.theme(),
                        "dash-upload",
                        "上传 / 分享",
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.page = Page::Upload;
                            cx.notify();
                        }),
                    ))
                    .child(secondary_button(
                        cx.theme(),
                        "dash-library",
                        "本地书目",
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.page = Page::Library;
                            cx.notify();
                        }),
                    ))
                    .child(secondary_button(
                        cx.theme(),
                        "dash-settings",
                        "设置",
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.page = Page::Settings;
                            cx.notify();
                        }),
                    ))
                    .child(secondary_button(
                        cx.theme(),
                        "dash-diagnostics",
                        "诊断",
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.page = Page::Diagnostics;
                            cx.notify();
                        }),
                    )),
            )
            .into_any_element()
    }

    fn render_library(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let row_count = self.rows.len();
        let total = self.all_books.len();
        let muted_color = cx.theme().muted_foreground;
        let border_color = cx.theme().border;
        let radius = cx.theme().radius_lg;
        let page_count = row_count.div_ceil(LIBRARY_PAGE_SIZE).max(1);
        if self.library_page >= page_count {
            self.library_page = page_count - 1;
        }
        let page = self.library_page;
        let page_start = page * LIBRARY_PAGE_SIZE;
        let page_end = (page_start + LIBRARY_PAGE_SIZE).min(row_count);
        let rows = self.rows.clone();
        let mut row_elements: Vec<AnyElement> = Vec::new();
        for (ix, row) in rows
            .iter()
            .enumerate()
            .skip(page_start)
            .take(LIBRARY_PAGE_SIZE)
        {
            let md5_to_copy = row.md5.clone();
            let copied = self.copied_md5.as_ref().is_some_and(|(md5, at)| {
                *md5 == row.md5 && at.elapsed() < Duration::from_millis(1200)
            });
            row_elements.push(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .h(ROW_HEIGHT)
                    .px_2()
                    .gap_3()
                    .items_center()
                    .border_b_1()
                    .border_color(border_color)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .truncate()
                            .text_sm()
                            .child(row.original_filename.clone()),
                    )
                    .child(
                        div()
                            .w(px(56.))
                            .flex_shrink_0()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .child(row.format.clone()),
                    )
                    .child(
                        div()
                            .w(px(76.))
                            .flex_shrink_0()
                            .text_sm()
                            .child(format_size(row.size)),
                    )
                    .child(
                        div()
                            .w(px(160.))
                            .flex_shrink_0()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(muted_color)
                            .child(row.title.clone()),
                    )
                    .child(
                        div()
                            .w(px(110.))
                            .flex_shrink_0()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(muted_color)
                            .child(row.author.clone()),
                    )
                    .child(
                        h_flex()
                            .w(px(240.))
                            .flex_shrink_0()
                            .min_w_0()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(muted_color)
                                    .child(row.md5.clone()),
                            )
                            .child(secondary_button(
                                cx.theme(),
                                ("copy-md5", ix),
                                if copied { "已复制" } else { "复制" },
                                false,
                                cx.listener(move |this, _, _, cx| {
                                    if md5_to_copy.is_empty() {
                                        this.append_log("该条目没有 MD5");
                                    } else {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            md5_to_copy.clone(),
                                        ));
                                        this.append_log(&format!("已复制 MD5: {}", md5_to_copy));
                                        this.copied_md5 =
                                            Some((md5_to_copy.clone(), Instant::now()));
                                        let target_md5 = md5_to_copy.clone();
                                        let task = cx.background_spawn(async move {
                                            std::thread::sleep(Duration::from_millis(1200));
                                            target_md5
                                        });
                                        cx.spawn(async move |this, cx| {
                                            let md5 = task.await;
                                            let _ = this.update(cx, |app, cx| {
                                                if app
                                                    .copied_md5
                                                    .as_ref()
                                                    .is_some_and(|(m, _)| *m == md5)
                                                {
                                                    app.copied_md5 = None;
                                                    cx.notify();
                                                }
                                            });
                                        })
                                        .detach();
                                    }
                                    cx.notify();
                                }),
                            )),
                    )
                    .into_any_element(),
            );
        }
        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .m_3()
            .p_4()
            .gap_2()
            .rounded(radius)
            .border_1()
            .border_color(border_color)
            .bg(cx.theme().secondary)
            .overflow_hidden()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_xl()
                            .font_semibold()
                            .child(format!("本地书目 ({row_count}/{total})")),
                    )
                    .child(
                        div()
                            .w(px(320.))
                            .min_w_0()
                            .child(styled_input(&self.input_state, cx.theme())),
                    )
                    .child(div().flex_1())
                    .child(secondary_button(
                        cx.theme(),
                        "refresh-library",
                        "刷新书目",
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.reload_books(cx);
                            this.append_log("正在后台刷新本地书目…");
                            cx.notify();
                        }),
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .px_2()
                    .gap_3()
                    .text_xs()
                    .text_color(muted_color)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .truncate()
                            .child("原始文件名"),
                    )
                    .child(div().w(px(56.)).flex_shrink_0().child("格式"))
                    .child(div().w(px(76.)).flex_shrink_0().child("大小"))
                    .child(div().w(px(160.)).flex_shrink_0().child("书名"))
                    .child(div().w(px(110.)).flex_shrink_0().child("作者"))
                    .child(div().w(px(240.)).flex_shrink_0().child("MD5")),
            )
            .child(
                div()
                    .id("library-view")
                    .relative()
                    .w_full()
                    .min_w_0()
                    .flex_1()
                    .min_h_64()
                    .overflow_hidden()
                    .when(row_count == 0, |el| {
                        el.child(div().text_sm().text_color(muted_color).child(
                            "还没有匹配的本地书目。可用“获取/下载”“上传/分享”或 CLI import 导入。",
                        ))
                    })
                    .when(row_count > 0, |el| {
                        el.child(
                            v_flex()
                                .id("library-list")
                                .w_full()
                                .min_w_0()
                                .size_full()
                                .min_h_0()
                                .overflow_y_scrollbar()
                                .children(row_elements),
                        )
                    }),
            )
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .items_center()
                    .justify_between()
                    .child(
                        div().text_xs().text_color(muted_color).child(format!(
                            "第 {} / {} 页 · 当前 {}-{} / 共 {} 本",
                            page + 1,
                            page_count,
                            if row_count == 0 { 0 } else { page_start + 1 },
                            page_end,
                            row_count
                        )),
                    )
                    .child({
                        let prev_page = page.saturating_sub(1);
                        let next_page = (page + 1).min(page_count - 1);
                        h_flex()
                            .gap_2()
                            .child(secondary_button(
                                cx.theme(),
                                "library-prev-page",
                                "上一页",
                                page == 0,
                                cx.listener(move |this, _, _, cx| {
                                    this.library_page = prev_page;
                                    cx.notify();
                                }),
                            ))
                            .child(secondary_button(
                                cx.theme(),
                                "library-next-page",
                                "下一页",
                                page + 1 >= page_count,
                                cx.listener(move |this, _, _, cx| {
                                    this.library_page = next_page;
                                    cx.notify();
                                }),
                            ))
                    }),
            )
            .into_any_element()
    }

    fn render_download(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let radius = cx.theme().radius_lg;
        let busy = self.busy;
        v_flex()
            .flex_1()
            .m_3()
            .p_4()
            .gap_3()
            .rounded(radius)
            .border_1()
            .border_color(border)
            .bg(cx.theme().secondary)
            .child(div().text_xl().font_semibold().child("获取 / 下载"))
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("输入外部检索工具（如 Swarmholler）给出的 32 位 MD5（可带 md5: 前缀）或本地 manifest.json 路径；文件需已在 ArcaNet 网络中发布且分片在线。"),
            )
            .child(div().text_sm().child("MD5 / Manifest 路径"))
            .child(styled_input(&self.download_alias, cx.theme()))
            .child(div().text_sm().child("输出路径（可选）"))
            .child(styled_input(&self.download_output, cx.theme()))
            .child(
                h_flex()
                    .gap_2()
                    .child(primary_button(
                        cx.theme(),
                        "do-download",
                        if busy { "执行中…" } else { "开始下载" },
                        busy,
                        cx.listener(|this, _, _, cx| this.start_download(cx)),
                    ))
                    .child(ghost_button(
                        cx.theme(),
                        "clear-download-log",
                        "清空日志",
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.log.clear();
                            cx.notify();
                        }),
                    )),
            )
            .into_any_element()
    }

    fn render_upload(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let radius = cx.theme().radius_lg;
        let busy = self.busy;
        let selected_files = self.upload_files.clone();
        let mut file_rows: Vec<AnyElement> = Vec::new();
        for (idx, entry) in selected_files.iter().enumerate() {
            let path_copy = entry.path.clone();
            file_rows.push(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded(radius)
                    .border_1()
                    .border_color(border)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(styled_input(&entry.input, cx.theme()).readonly(true)),
                    )
                    .child(ghost_button(
                        cx.theme(),
                        ("copy-upload-file", idx),
                        "复制路径",
                        false,
                        cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(path_copy.clone()));
                            this.append_log(&format!("已复制文件路径: {}", path_copy));
                            cx.notify();
                        }),
                    ))
                    .child(ghost_button(
                        cx.theme(),
                        ("remove-upload-file", idx),
                        "×",
                        busy,
                        cx.listener(move |this, _, _, cx| this.remove_upload_file(idx, cx)),
                    ))
                    .into_any_element(),
            );
        }
        let files_section: AnyElement = if selected_files.is_empty() {
            div()
                .text_sm()
                .text_color(muted)
                .child("尚未选择文件")
                .into_any_element()
        } else {
            v_flex()
                .w_full()
                .gap_1()
                .children(file_rows)
                .into_any_element()
        };
        v_flex()
            .id("upload-page")
            .flex_1()
            .min_h_0()
            .m_3()
            .p_4()
            .gap_3()
            .rounded(radius)
            .border_1()
            .border_color(border)
            .bg(cx.theme().secondary)
            .overflow_y_scrollbar()
            .child(div().text_xl().font_semibold().child("上传 / 分享"))
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("上传并分发会把每个文件按 Canonical 编码分片，分散到本机与已连接的存储节点（至少 4 个节点），并自动发布加密 Manifest；仅导入到本机则把全部分片与 Manifest 存入本机 Vault/书目，不需要其他节点在线。点击“选择文件…”可一次选择多个文件，任务会逐个处理；文件路径可选中复制，也可点击“复制路径”。"),
            )
            .child(div().text_sm().child("本地文件（可多选）"))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(secondary_button(
                        cx.theme(),
                        "pick-upload-files",
                        "选择文件…（可多选）",
                        busy,
                        cx.listener(|this, _, window, cx| {
                            this.choose_upload_files(window, cx)
                        }),
                    ))
                    .when(!selected_files.is_empty(), |el| {
                        el.child(
                            ghost_button(
                                cx.theme(),
                                "clear-upload-files",
                                "清空",
                                busy,
                                cx.listener(|this, _, _, cx| {
                                    this.upload_files.clear();
                                    cx.notify();
                                }),
                            )
                        )
                    }),
            )
            .child(files_section)
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("文件路径支持鼠标选中并复制（也可点“复制路径”）。"),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .child(secondary_button(
                        cx.theme(),
                        "do-import-files-local",
                        if busy {
                            "执行中…"
                        } else {
                            "仅导入到本机（不分发）"
                        },
                        busy,
                        cx.listener(|this, _, _, cx| this.start_upload(true, cx)),
                    ))
                    .child(secondary_button(
                        cx.theme(),
                        "do-upload",
                        if busy {
                            "执行中…"
                        } else {
                            "上传并分发（需 4 个存储节点）"
                        },
                        busy,
                        cx.listener(|this, _, _, cx| this.start_upload(false, cx)),
                    )),
            )
            .child(div().h(px(1.)).w_full().bg(cx.theme().border).my_2())
            .child(div().text_lg().font_semibold().child("导入外部归档数据包（AAC / ATor）"))
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("导入本地外部归档数据包到规范存储（Vault + 书目 manifest，按 book_id 去重）；可选 metadata 用于恢复标题/作者/duxiu_ssid。"),
            )
            .child(div().text_sm().child("数据包目录或文件"))
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(styled_input(&self.import_pack, cx.theme())),
                    )
                    .child(secondary_button(
                        cx.theme(),
                        "pick-import-pack",
                        "选择目录…",
                        busy,
                        cx.listener(|this, _, window, cx| {
                            this.choose_import_pack(window, cx)
                        }),
                    )),
            )
            .child(div().text_sm().child("Metadata 路径（可选，逗号分隔）"))
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(styled_input(&self.import_metadata, cx.theme())),
                    )
                    .child(secondary_button(
                        cx.theme(),
                        "pick-import-metadata",
                        "选择文件…（可多选）",
                        busy,
                        cx.listener(|this, _, window, cx| {
                            this.choose_import_metadata(window, cx)
                        }),
                    )),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .child(secondary_button(
                        cx.theme(),
                        "do-import-local",
                        if busy { "执行中…" } else { "仅导入到本地（不分发）" },
                        busy,
                        cx.listener(|this, _, _, cx| this.start_import(false, cx)),
                    ))
                    .child(secondary_button(
                        cx.theme(),
                        "do-import-share",
                        if busy { "执行中…" } else { "导入并分发到网络" },
                        busy,
                        cx.listener(|this, _, _, cx| this.start_import(true, cx)),
                    )),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("仅导入到本地不需要 4 个在线节点，单节点即可导入；运行中的 GUI 节点会把本地分片与加密 Manifest 公告给网络，并响应其他 peer 的下载请求。仅在本机保存并向网络提供分片，不做多节点分发；正式分享建议使用分发选项（需 4 个存储节点）。"),
            )
            .into_any_element()
    }

    fn render_network(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let radius = cx.theme().radius_lg;
        let busy = self.busy;
        let mode = self.config.network.mode.to_string();
        let port = self.config.network.port;
        let boot_count = self.config.network.bootstraps.len();
        let target_count = self.config.tasks.upload_targets.len();
        v_flex()
            .flex_1()
            .m_3()
            .p_4()
            .gap_3()
            .rounded(radius)
            .border_1()
            .border_color(border)
            .bg(cx.theme().secondary)
            .child(div().text_xl().font_semibold().child("网络维护"))
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(format!(
                        "当前配置：mode={mode} port={port} bootstraps={boot_count} upload_targets={target_count}"
                    )),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("Rebalance 会把本地已有分片按 4 节点分散放置，推送成功后才删除本地多余副本；执行前建议先预览。加密 Manifest 也会同步复制到其他节点。"),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(secondary_button(
                        cx.theme(),
                        "rebalance-dry",
                        "预览 Rebalance",
                        busy,
                        cx.listener(|this, _, _, cx| this.start_rebalance(true, cx)),
                    ))
                    .child(primary_button(
                        cx.theme(),
                        "rebalance-run",
                        if busy { "执行中…" } else { "执行 Rebalance" },
                        busy,
                        cx.listener(|this, _, _, cx| this.start_rebalance(false, cx)),
                    ))
                    .child(ghost_button(
                        cx.theme(),
                        "refresh-network-library",
                        "刷新书目",
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.reload_books(cx);
                            cx.notify();
                        }),
                    )),
            )
            .into_any_element()
    }

    fn settings_field<'a>(
        label: &'static str,
        input: &'a Entity<InputState>,
        is_dark: bool,
    ) -> impl IntoElement + 'a {
        let input = Input::new(input);
        let input = if is_dark {
            input.bg(hex_color(0x2b2b30))
        } else {
            input.bg(hex_color(0xffffff))
        };
        v_flex()
            .gap_1()
            .child(div().text_sm().child(label))
            .child(input)
    }

    fn render_tag_editor(&self, data: TagEditorData<'_>, cx: &mut Context<Self>) -> AnyElement {
        let TagEditorData {
            title,
            kind,
            tags,
            draft,
            draft_text,
            error,
        } = data;
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let border = theme.border;
        let is_dark = theme.is_dark();
        let (row_bg, row_border, list_bg) = if is_dark {
            (
                hex_color(0x26262c),
                hex_color(0x323238),
                hex_color(0x1c1c20),
            )
        } else {
            (
                hex_color(0xf8fafc),
                hex_color(0xd4d4d8),
                hex_color(0xffffff),
            )
        };
        let rows: Vec<AnyElement> = tags
            .iter()
            .enumerate()
            .map(|(index, tag)| {
                let copy_text = tag.clone();
                h_flex()
                    .w_full()
                    .h(px(32.))
                    .px(px(8.))
                    .gap(px(6.))
                    .items_center()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(row_border)
                    .bg(row_bg)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(theme.mono_font_family.clone())
                            .text_xs()
                            .line_height(relative(1.0))
                            .pb(px(1.))
                            .text_color(theme.foreground)
                            .child(tag.clone()),
                    )
                    .child(ghost_button(
                        &theme,
                        SharedString::from(format!("copy-tag-{}-{index}", kind as usize)),
                        "复制",
                        false,
                        cx.listener(move |_this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                        }),
                    ))
                    .child(ghost_button(
                        &theme,
                        SharedString::from(format!("remove-tag-{}-{index}", kind as usize)),
                        "×",
                        false,
                        cx.listener(move |this, _, _, cx| this.remove_tag(kind, index, cx)),
                    ))
                    .into_any_element()
            })
            .collect();
        let list = if rows.is_empty() {
            None
        } else {
            Some(
                v_flex()
                    .id(SharedString::from(format!("tag-list-{}", kind as usize)))
                    .w_full()
                    .max_h(px(156.))
                    .overflow_y_scroll()
                    .gap(px(4.))
                    .p(px(4.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(border)
                    .bg(list_bg)
                    .children(rows)
                    .into_any_element(),
            )
        };
        let add_disabled = draft_text.trim().is_empty();
        v_flex()
            .w_full()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .line_height(relative(1.0))
                            .child(format!("{title} ({})", tags.len())),
                    )
                    .when(!tags.is_empty(), |el| {
                        el.child(ghost_button(
                            &theme,
                            SharedString::from(format!("clear-tags-{}", kind as usize)),
                            "清空",
                            false,
                            cx.listener(move |this, _, _, cx| this.clear_tags(kind, cx)),
                        ))
                    }),
            )
            .when_some(list, |el, list| el.child(list))
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().min_w_0().child(styled_input(draft, &theme)))
                    .child(primary_button(
                        &theme,
                        SharedString::from(format!("add-tag-{}", kind as usize)),
                        "添加",
                        add_disabled,
                        cx.listener(move |this, _, window, cx| match kind {
                            TagKind::Bootstrap => this.commit_bootstrap_tags(window, cx),
                            TagKind::Target => this.commit_target_tags(window, cx),
                        }),
                    )),
            )
            .when(!draft_text.is_empty(), |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(format!("待添加：{draft_text}")),
                )
            })
            .when_some(error, |el, err| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(theme.danger)
                        .child(err.to_string()),
                )
            })
            .into_any_element()
    }

    fn segmented_control(
        &self,
        id_prefix: &'static str,
        options: &[(&'static str, &'static str)],
        selected: &str,
        on_select: fn(&mut Self, &str, &mut Window, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let (outer_bg, outer_border, selected_bg, selected_fg, unselected_fg, hover_bg) =
            if theme.is_dark() {
                (
                    hex_color(0x141416),
                    hex_color(0x3a3a42),
                    hex_color(0x007acc),
                    hex_color(0xffffff),
                    hex_color(0xa1a1aa),
                    hex_color(0x2a2a31),
                )
            } else {
                (
                    hex_color(0xe5e7eb),
                    hex_color(0xcbd5e1),
                    hex_color(0x0066b8),
                    hex_color(0xffffff),
                    hex_color(0x4b5563),
                    hex_color(0xf3f4f6),
                )
            };
        let mut items = Vec::new();
        for (idx, (value, label)) in options.iter().enumerate() {
            let value = *value;
            let is_selected = selected.eq_ignore_ascii_case(value);
            items.push(
                div()
                    .id(SharedString::from(format!("{id_prefix}-{idx}")))
                    .h(px(30.))
                    .px(px(12.))
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .line_height(relative(1.0))
                    .when(is_selected, |el| el.bg(selected_bg).text_color(selected_fg))
                    .when(!is_selected, |el| {
                        el.text_color(unselected_fg)
                            .hover(move |style| style.bg(hover_bg))
                    })
                    .cursor_pointer()
                    .on_click(
                        cx.listener(move |this, _, window, cx| on_select(this, value, window, cx)),
                    )
                    .child(div().line_height(relative(1.0)).pb(px(1.)).child(*label))
                    .into_any_element(),
            );
        }
        h_flex()
            .gap(px(2.))
            .p(px(3.))
            .rounded(px(6.))
            .bg(outer_bg)
            .border_1()
            .border_color(outer_border)
            .children(items)
            .into_any_element()
    }

    fn on_mode_select(&mut self, value: &str, _window: &mut Window, cx: &mut Context<Self>) {
        self.cfg_mode = if value.eq_ignore_ascii_case("relay") {
            NodeMode::Relay
        } else {
            NodeMode::Peer
        };
        cx.notify();
    }

    fn on_language_select(&mut self, value: &str, _window: &mut Window, cx: &mut Context<Self>) {
        self.cfg_language = if value.eq_ignore_ascii_case("en-US") {
            "en-US".to_string()
        } else {
            "zh-CN".to_string()
        };
        self.language_dropdown_open = false;
        cx.notify();
    }

    fn on_log_level_select(&mut self, value: &str, _window: &mut Window, cx: &mut Context<Self>) {
        self.cfg_log_level = value.to_ascii_lowercase();
        cx.notify();
    }

    fn on_theme_select(&mut self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.cfg_theme = if value.eq_ignore_ascii_case("light") {
            "light".to_string()
        } else {
            "dark".to_string()
        };
        apply_app_theme(theme_mode_for(&self.cfg_theme), Some(window), cx);
        cx.notify();
    }

    fn render_language_option(
        &self,
        value: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = self.cfg_language.eq_ignore_ascii_case(value);
        let theme = cx.theme().clone();
        let (fg, bg, hover) = if theme.is_dark() {
            (
                if selected {
                    hex_color(0xffffff)
                } else {
                    hex_color(0xe5e5e5)
                },
                if selected {
                    hex_color(0x094771)
                } else {
                    hex_color(0x202023)
                },
                hex_color(0x2a2a31),
            )
        } else {
            (
                if selected {
                    hex_color(0x005a9e)
                } else {
                    hex_color(0x18181b)
                },
                if selected {
                    hex_color(0xe0effc)
                } else {
                    hex_color(0xffffff)
                },
                hex_color(0xe5e7eb),
            )
        };
        div()
            .id(SharedString::from(format!("cfg-language-{value}")))
            .h(px(28.))
            .px(px(8.))
            .rounded(px(4.))
            .flex()
            .items_center()
            .text_sm()
            .line_height(relative(1.0))
            .text_color(fg)
            .when(selected, |el| el.bg(bg))
            .when(!selected, |el| el.hover(move |style| style.bg(hover)))
            .cursor_pointer()
            .on_click(
                cx.listener(move |this, _, window, cx| this.on_language_select(value, window, cx)),
            )
            .child(div().line_height(relative(1.0)).pb(px(1.)).child(label))
            .into_any_element()
    }

    fn render_ledger(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let radius = cx.theme().radius_lg;
        let success = cx.theme().success;
        let danger = cx.theme().danger;
        let link = cx.theme().link;
        let hover_bg = cx.theme().muted;
        let loading = self.ledger.loading;
        let loaded = self.ledger.loaded;
        let error = self.ledger.error.clone();
        let notice = self.ledger.notice.clone();
        let account = self.ledger.account.clone();
        let checkpoint = self.ledger.checkpoint.clone();
        let history_loading = self.ledger.history_loading;
        let history_loaded = self.ledger.history_loaded;
        let history_error = self.ledger.history_error.clone();
        let history_entries = self.ledger.history_entries.clone();
        let subview = self.ledger.subview;
        let checkpoint_expanded = self.ledger.checkpoint_expanded;
        let faucet_claimed = self.config.ledger.faucet_claimed
            || account.as_ref().is_some_and(|a| a.faucet_claimed);
        let show_faucet = !faucet_claimed;
        let can_faucet = account.as_ref().is_some_and(|a| a.registered) && !loading && !faucet_claimed;
        let has_account = account.is_some();
        let subview_group = self.segmented_control(
            "ledger-subview",
            &[("overview", "账户概览"), ("history", "变动历史")],
            match subview {
                LedgerSubview::Overview => "overview",
                LedgerSubview::History => "history",
            },
            Self::on_ledger_subview_select,
            cx,
        );
        let verify_card = {
            let mut card = v_flex()
                .w_full()
                .flex_shrink_0()
                .rounded(radius)
                .border_1()
                .border_color(border)
                .bg(cx.theme().background)
                .child(
                    h_flex()
                        .id("ledger-verify-toggle")
                        .w_full()
                        .px_3()
                        .py_2()
                        .items_center()
                        .justify_between()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.ledger.checkpoint_expanded = !this.ledger.checkpoint_expanded;
                            cx.notify();
                        }))
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(div().text_sm().font_semibold().child("账本校验详情"))
                                .child(div().text_xs().text_color(muted).child(if checkpoint_expanded {
                                    "点击收起"
                                } else {
                                    "点击展开"
                                })),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(if checkpoint_expanded { "▾" } else { "▸" }),
                        ),
                );
            if checkpoint_expanded {
                let mut details = v_flex().w_full().px_3().pb_3().gap_1();
                if let Some(account) = &account {
                    details = details.child(div().text_xs().text_color(muted).child(format!(
                        "账户检查点：{}",
                        truncate_display(&account.checkpoint_hash, 40)
                    )));
                }
                if let Some(checkpoint) = &checkpoint {
                    let signature_ok = checkpoint.signature_verified;
                    let signature_text = if signature_ok {
                        "检查点 Ed25519 签名有效"
                    } else if checkpoint.relay.is_empty() {
                        "检查点未签名"
                    } else {
                        "检查点签名校验失败"
                    };
                    details = details
                        .child(div().text_xs().text_color(muted).child(format!(
                            "网络：{} · 序号：{}",
                            checkpoint.network_id, checkpoint.seq
                        )))
                        .child(div().text_xs().text_color(muted).child(format!(
                            "Relay：{}",
                            truncate_display(&checkpoint.relay, 24)
                        )))
                        .child(div().text_xs().text_color(muted).child(format!(
                            "事件链哈希：{}",
                            truncate_display(&checkpoint.hash, 32)
                        )))
                        .child(div().text_xs().text_color(muted).child(format!(
                            "创世哈希：{}",
                            truncate_display(&checkpoint.genesis_hash, 32)
                        )))
                        .child(
                            div()
                                .text_xs()
                                .text_color(if signature_ok { success } else { danger })
                                .child(signature_text),
                        );
                } else {
                    details = details.child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("账本检查点尚未加载"),
                    );
                }
                details = details.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child("余额由 relay 账本记录；本机仅展示查询结果。"),
                );
                card = card.child(details);
            }
            card.into_any_element()
        };
        let recent_rows: Vec<AnyElement> = history_entries
            .iter()
            .rev()
            .take(5)
            .map(|entry| ledger_history_row(entry, muted, success, danger))
            .collect();
        let recent_card = {
            let mut card = v_flex()
                .w_full()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .p_3()
                .gap_2()
                .rounded(radius)
                .border_1()
                .border_color(border)
                .bg(cx.theme().background)
                .child(
                    h_flex()
                        .w_full()
                        .flex_shrink_0()
                        .items_center()
                        .justify_between()
                        .child(div().text_sm().font_semibold().child("最近变动"))
                        .child(
                            div()
                                .id("ledger-view-all")
                                .px(px(6.))
                                .py(px(3.))
                                .rounded(px(4.))
                                .text_xs()
                                .text_color(link)
                                .cursor_pointer()
                                .hover(move |style| style.bg(hover_bg))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_ledger_history(cx)
                                }))
                                .child(format!("查看全部 ({}) →", history_entries.len())),
                        ),
                );
            if let Some(err) = history_error.clone() {
                card = card.child(div().text_xs().text_color(danger).child(err));
            } else if history_loading && history_entries.is_empty() {
                card = card.child(div().text_xs().text_color(muted).child("正在加载账户变动历史…"));
            } else if !history_loaded {
                card = card
                    .child(div().text_xs().text_color(muted).child("点击“查看全部”加载账户变动历史"));
            } else if history_entries.is_empty() {
                card = card.child(div().text_xs().text_color(muted).child("暂无账户变动记录"));
            } else {
                card = card.child(v_flex().w_full().gap_0().children(recent_rows));
            }
            card
        };
        let subview_content: AnyElement = match subview {
            LedgerSubview::Overview => {
                let mut overview = v_flex().flex_1().min_h_0().w_full().gap_3();
                if let Some(account) = account {
                    overview = overview
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_3()
                                .items_stretch()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .p_3()
                                        .gap_1()
                                        .rounded(radius)
                                        .border_1()
                                        .border_color(border)
                                        .bg(cx.theme().background)
                                        .child(div().text_xs().text_color(muted).child("可用余额"))
                                        .child(
                                            div()
                                                .text_xl()
                                                .font_semibold()
                                                .child(format_arc_units(account.balance_units)),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(format!("{} units", account.balance_units)),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .p_3()
                                        .gap_1()
                                        .rounded(radius)
                                        .border_1()
                                        .border_color(border)
                                        .bg(cx.theme().background)
                                        .child(div().text_xs().text_color(muted).child("近 60 分钟在线"))
                                        .child(
                                            div()
                                                .text_xl()
                                                .font_semibold()
                                                .child(format!("{} / 60 分钟", account.online_minutes)),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child("存储奖励需 > 50 分钟"),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .p_3()
                                        .gap_1()
                                        .rounded(radius)
                                        .border_1()
                                        .border_color(border)
                                        .bg(cx.theme().background)
                                        .child(div().text_xs().text_color(muted).child("节点身份"))
                                        .child(div().text_xl().font_semibold().child(if account.is_relay {
                                            "Relay"
                                        } else {
                                            "Peer"
                                        }))
                                        .child(div().text_xs().text_color(muted).child(
                                            if account.registered {
                                                "账本账户已注册".to_string()
                                            } else {
                                                "尚未注册（连接 relay 后自动注册）".to_string()
                                            },
                                        )),
                                ),
                        )
                        .child(
                            v_flex()
                                .w_full()
                                .flex_shrink_0()
                                .p_3()
                                .gap_2()
                                .rounded(radius)
                                .border_1()
                                .border_color(border)
                                .bg(cx.theme().background)
                                .child(div().text_sm().font_semibold().child("转账 ARC"))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .child(styled_input(&self.ledger_to, cx.theme())),
                                        )
                                        .child(
                                            div()
                                                .w(px(190.))
                                                .child(styled_input(&self.ledger_amount, cx.theme())),
                                        )
                                        .child(secondary_button(
                                            cx.theme(),
                                            "ledger-transfer",
                                            if loading { "处理中…" } else { "转账" },
                                            loading,
                                            cx.listener(|this, _, _, cx| this.request_ledger_transfer(cx)),
                                        )),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted)
                                        .child("转账会按 relay 配置销毁一定比例税费；转账关系将用于需求解锁的关联账户判定。"),
                                ),
                        );
                } else if !loaded && loading {
                    overview = overview.child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child("正在查询 relay 账本…"),
                    );
                } else if !has_account {
                    overview = overview.child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child("尚未查询账本，点击右上角“刷新余额”。"),
                    );
                }
                overview
                    .child(verify_card)
                    .child(recent_card)
                    .into_any_element()
            }
            LedgerSubview::History => {
                let history_rows: Vec<AnyElement> = history_entries
                    .iter()
                    .rev()
                    .map(|entry| ledger_history_row(entry, muted, success, danger))
                    .collect();
                let list_body: AnyElement = if let Some(err) = history_error.clone() {
                    div()
                        .p_3()
                        .text_xs()
                        .text_color(danger)
                        .child(err)
                        .into_any_element()
                } else if history_loading && history_entries.is_empty() {
                    div()
                        .p_3()
                        .text_xs()
                        .text_color(muted)
                        .child("正在加载账户变动历史…")
                        .into_any_element()
                } else if history_entries.is_empty() {
                    div()
                        .p_3()
                        .text_xs()
                        .text_color(muted)
                        .child("暂无账户变动记录")
                        .into_any_element()
                } else {
                    v_flex()
                        .id("ledger-history-list")
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .overflow_y_scrollbar()
                        .pl(px(12.))
                        .pr(px(16.))
                        .py(px(4.))
                        .children(history_rows)
                        .into_any_element()
                };
                let list_card = v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .rounded(radius)
                    .border_1()
                    .border_color(border)
                    .bg(cx.theme().background)
                    .child(list_body);
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .gap_3()
                    .child(
                        h_flex()
                            .w_full()
                            .flex_shrink_0()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().text_lg().font_semibold().child("账户变动历史"))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(format!("共 {} 条记录", history_entries.len())),
                                    ),
                            )
                            .child(secondary_button(
                                cx.theme(),
                                "ledger-history-refresh",
                                if history_loading { "刷新中…" } else { "刷新" },
                                history_loading,
                                cx.listener(|this, _, _, cx| this.request_ledger_history(cx)),
                            )),
                    )
                    .child(list_card)
                    .into_any_element()
            }
        };
        let mut root = v_flex()
            .flex_1()
            .min_h_0()
            .m_3()
            .p_4()
            .gap_3()
            .rounded(radius)
            .border_1()
            .border_color(border)
            .bg(cx.theme().secondary)
            .overflow_hidden()
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .items_center()
                    .gap_3()
                    .child(
                        v_flex()
                            .min_w_0()
                            .gap_1()
                            .child(div().text_xl().font_semibold().child("Arca Credit (ARC)"))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child("测试网账本 · 1 ARC = 100,000,000 units"),
                            ),
                    )
                    .child(div().flex_1())
                    .child(subview_group)
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_shrink_0()
                            .child(secondary_button(
                                cx.theme(),
                                "ledger-refresh",
                                if loading { "查询中…" } else { "刷新余额" },
                                loading,
                                cx.listener(|this, _, _, cx| this.refresh_ledger(cx)),
                            ))
                            .when(show_faucet, |el| {
                                el.child(secondary_button(
                                    cx.theme(),
                                    "ledger-faucet",
                                    "领取测试 Faucet",
                                    !can_faucet,
                                    cx.listener(|this, _, _, cx| this.request_ledger_faucet(cx)),
                                ))
                            }),
                    ),
            );
        if let Some(notice) = notice {
            root = root.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .p_2()
                    .rounded(radius)
                    .bg(cx.theme().muted)
                    .text_sm()
                    .text_color(success)
                    .child(notice),
            );
        }
        if let Some(error) = error {
            root = root.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .p_2()
                    .rounded(radius)
                    .bg(cx.theme().muted)
                    .text_sm()
                    .text_color(danger)
                    .child(format!("账本错误：{error}")),
            );
        }
        root.child(subview_content).into_any_element()
    }

    fn render_settings(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let card_bg = cx.theme().secondary;
        let radius = cx.theme().radius_lg;
        let config_path = redact_path(&self.config_path);
        let consent_on = self.consent.get();
        let auto_start_on = self.cfg_auto_start.get();
        let close_to_tray_on = self.cfg_close_to_tray.get();
        let max_file_limit_on = self.cfg_max_file_size_enabled.get();
        let bootstrap_draft_text = self.bootstrap_draft.read(cx).value().trim().to_string();
        let target_draft_text = self.target_draft.read(cx).value().trim().to_string();
        let is_dark = cx.theme().is_dark();
        let bootstrap_editor = self.render_tag_editor(
            TagEditorData {
                title: "引导/中继地址",
                kind: TagKind::Bootstrap,
                tags: &self.bootstrap_tags,
                draft: &self.bootstrap_draft,
                draft_text: &bootstrap_draft_text,
                error: self.bootstrap_error.as_deref(),
            },
            cx,
        );
        let target_editor = self.render_tag_editor(
            TagEditorData {
                title: "上传目标",
                kind: TagKind::Target,
                tags: &self.target_tags,
                draft: &self.target_draft,
                draft_text: &target_draft_text,
                error: self.target_error.as_deref(),
            },
            cx,
        );
        let mode_options = [
            ("peer", "peer（普通节点）"),
            ("relay", "relay（中继/引导）"),
        ];
        let mode_current = match self.cfg_mode {
            NodeMode::Peer => "peer",
            NodeMode::Relay => "relay",
        };
        let mode_group = self.segmented_control(
            "cfg-mode",
            &mode_options,
            mode_current,
            Self::on_mode_select,
            cx,
        );
        let theme_options = [("dark", "深色"), ("light", "浅色")];
        let theme_current = if self.cfg_theme.eq_ignore_ascii_case("light") {
            "light"
        } else {
            "dark"
        };
        let theme_group = self.segmented_control(
            "cfg-theme",
            &theme_options,
            theme_current,
            Self::on_theme_select,
            cx,
        );
        let log_options = [
            ("trace", "trace"),
            ("debug", "debug"),
            ("info", "info"),
            ("warn", "warn"),
            ("error", "error"),
        ];
        let log_current = self.cfg_log_level.to_ascii_lowercase();
        let log_group = self.segmented_control(
            "cfg-log-level",
            &log_options,
            &log_current,
            Self::on_log_level_select,
            cx,
        );

        let theme_snapshot = cx.theme().clone();
        let lang_code = if self.cfg_language.eq_ignore_ascii_case("en-US") {
            "en-US"
        } else {
            "zh-CN"
        };
        let lang_label = if lang_code == "en-US" {
            "English (en-US)"
        } else {
            "简体中文 (zh-CN)"
        };
        let (lang_bg, lang_border, lang_menu_bg) = if theme_snapshot.is_dark() {
            (
                hex_color(0x2b2b30),
                hex_color(0x45454f),
                hex_color(0x202023),
            )
        } else {
            (
                hex_color(0xffffff),
                hex_color(0xbdbdc7),
                hex_color(0xffffff),
            )
        };
        let language_trigger = h_flex()
            .id("cfg-language-trigger")
            .w(px(280.))
            .h(px(32.))
            .px(px(10.))
            .items_center()
            .justify_between()
            .rounded(px(6.))
            .bg(lang_bg)
            .border_1()
            .border_color(lang_border)
            .text_sm()
            .text_color(theme_snapshot.foreground)
            .cursor_pointer()
            .on_click(cx.listener(|this, _, _, cx| {
                this.language_dropdown_open = !this.language_dropdown_open;
                cx.notify();
            }))
            .child(div().child(lang_label))
            .child(div().text_color(theme_snapshot.muted_foreground).child("▾"));
        let language_menu = if self.language_dropdown_open {
            Some(
                v_flex()
                    .w(px(280.))
                    .mt(px(4.))
                    .p(px(4.))
                    .gap(px(2.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(lang_border)
                    .bg(lang_menu_bg)
                    .child(self.render_language_option("zh-CN", "简体中文 (zh-CN)", cx))
                    .child(self.render_language_option("en-US", "English (en-US)", cx))
                    .into_any_element(),
            )
        } else {
            None
        };
        let language_control = v_flex()
            .gap(px(2.))
            .child(language_trigger)
            .when_some(language_menu, |el, menu| el.child(menu))
            .into_any_element();

        v_flex()
            .id("settings-page")
            .flex_1()
            .min_h_0()
            .m_3()
            .overflow_y_scrollbar()
            .p_4()
            .rounded(radius)
            .border_1()
            .border_color(border)
            .bg(card_bg)
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(760.))
                    .gap_3()
                    .child(div().text_xl().font_semibold().child("设置"))
                    .child(div().text_xs().text_color(muted).child(format!(
                        "与 CLI 共用配置文件：{config_path}（保存后立即生效于后续命令）"
                    )))
                    .child(
                        v_flex()
                            .w_full()
                            .p_4()
                            .gap_3()
                            .rounded(radius)
                            .border_1()
                            .border_color(border)
                            .bg(card_bg)
                            .child(div().text_lg().font_semibold().child("基础存储"))
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(div().text_sm().child("数据目录 identity.data_dir"))
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .child(styled_input(&self.cfg_data_dir, cx.theme())),
                                            )
                                            .child(secondary_button(
                                                cx.theme(),
                                                "pick-data-dir",
                                                "选择文件夹…",
                                                false,
                                                cx.listener(|this, _, window, cx| {
                                                    this.choose_data_dir(window, cx)
                                                }),
                                            )),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child("提示：该目录将来可能占用大量空间（取决于导入/下载/分享的数据量，配额可在下方调整）；点击“选择文件夹…”会在所选目录下新建 arcanet-data。"),
                                    ),
                            )
                            .child(Self::settings_field(
                                "存储配额 network.quota_bytes（GiB，至少 1；relay 不存书）",
                                &self.cfg_quota_gb,
                                is_dark,
                            )),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .p_4()
                            .gap_3()
                            .rounded(radius)
                            .border_1()
                            .border_color(border)
                            .bg(card_bg)
                            .child(div().text_lg().font_semibold().child("系统与托盘"))
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child({
                                        let auto_state = self.cfg_auto_start.clone();
                                        Switch::new("cfg-auto-start")
                                            .checked(auto_start_on)
                                            .label("开机自动启动")
                                            .on_change(move |checked, _window, cx| {
                                                auto_state.set(*checked);
                                                cx.refresh_windows();
                                            })
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child("开启后随系统启动并静默驻留托盘，不弹出主界面（保存配置后生效）"),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child({
                                        let tray_state = self.cfg_close_to_tray.clone();
                                        Switch::new("cfg-close-to-tray")
                                            .checked(close_to_tray_on)
                                            .label("关闭窗口时最小化到托盘")
                                            .on_change(move |checked, _window, cx| {
                                                tray_state.set(*checked);
                                                cx.refresh_windows();
                                            })
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child("开启后点击关闭按钮隐藏到托盘，托管的节点继续保持在线；保存配置后生效"),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .p_4()
                            .gap_3()
                            .rounded(radius)
                            .border_1()
                            .border_color(border)
                            .bg(card_bg)
                            .child(div().text_lg().font_semibold().child("任务限制"))
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child({
                                        let limit_state = self.cfg_max_file_size_enabled.clone();
                                        Switch::new("cfg-max-file-size-enabled")
                                            .checked(max_file_limit_on)
                                            .label("限制单文件体积")
                                            .on_change(move |checked, _window, cx| {
                                                limit_state.set(*checked);
                                                cx.refresh_windows();
                                            })
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child("默认关闭（不限制）；开启后导入的数据包或上传的单个图书文件超过该上限时会被跳过并记录失败（保存配置后生效）"),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(div().text_sm().child("单文件上限（MB）"))
                                    .child(
                                        styled_input(&self.cfg_max_file_size_mb, cx.theme())
                                            .disabled(!max_file_limit_on),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .p_4()
                            .gap_3()
                            .rounded(radius)
                            .border_1()
                            .border_color(border)
                            .bg(card_bg)
                            .child(div().text_lg().font_semibold().child("网络连接"))
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(div().text_sm().child("节点模式 network.mode"))
                                    .child(mode_group),
                            )
                            .child(Self::settings_field(
                                "监听端口 network.port",
                                &self.cfg_port,
                                is_dark,
                            ))
                            .child(Self::settings_field(
                                "公网 IP/域名 network.public_ip",
                                &self.cfg_public_ip,
                                is_dark,
                            ))
                            .child(bootstrap_editor)
                            .child(target_editor),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .p_4()
                            .gap_3()
                            .rounded(radius)
                            .border_1()
                            .border_color(border)
                            .bg(card_bg)
                            .child(div().text_lg().font_semibold().child("界面与署名"))
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(div().text_sm().child("界面语言 ui.language"))
                                    .child(language_control),
                            )
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(div().text_sm().child("界面主题 ui.theme"))
                                    .child(theme_group),
                            )
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(div().text_sm().child("日志级别 log.level"))
                                    .child(log_group),
                            )
                            .child(Self::settings_field(
                                "志愿者署名 volunteer.display_name",
                                &self.cfg_volunteer_name,
                                is_dark,
                            ))
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .gap_3()
                                    .child({
                                        let consent_state = self.consent.clone();
                                        Switch::new("volunteer-consent")
                                            .checked(consent_on)
                                            .label("同意在测试历史中署名（显示名 + PeerId）")
                                            .on_change(move |checked, _window, cx| {
                                                consent_state.set(*checked);
                                                cx.refresh_windows();
                                            })
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(if consent_on {
                                                cx.theme().success
                                            } else {
                                                muted
                                            })
                                            .child(if consent_on {
                                                "当前：已开启"
                                            } else {
                                                "当前：已关闭"
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        h_flex().w_full().justify_start().child(primary_button(
                            cx.theme(),
                            "save-settings",
                            "保存配置",
                            false,
                            cx.listener(|this, _, window, cx| this.save_settings(window, cx)),
                        )),
                    ),
            )
            .into_any_element()
    }

    fn render_diagnostics(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let radius = cx.theme().radius_lg;
        let busy = self.busy;
        let config_path = redact_path(&self.config_path);
        let data_dir = redact_path(&self.config.identity.data_dir);
        let manifest_dir = redact_path(&self.config.manifest_dir());
        let mode = self.config.network.mode.to_string();
        v_flex()
            .flex_1()
            .m_3()
            .p_4()
            .gap_2()
            .rounded(radius)
            .border_1()
            .border_color(border)
            .bg(cx.theme().secondary)
            .child(div().text_xl().font_semibold().child("诊断 / 日志"))
            .child(div().text_sm().child(format!("配置：{config_path}")))
            .child(div().text_sm().child(format!("数据目录：{data_dir}")))
            .child(
                div()
                    .text_sm()
                    .child(format!("Manifest 目录：{manifest_dir}")),
            )
            .child(div().text_sm().text_color(muted).child(format!(
                "模式：{mode}；本地书目：{} 本",
                self.all_books.len()
            )))
            .child(
                h_flex()
                    .gap_2()
                    .child(secondary_button(
                        cx.theme(),
                        "run-diagnostics",
                        if busy {
                            "执行中…"
                        } else {
                            "运行 diagnostics"
                        },
                        busy,
                        cx.listener(|this, _, _, cx| this.start_diagnostics(cx)),
                    ))
                    .child(ghost_button(
                        cx.theme(),
                        "clear-log",
                        "清空日志",
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.log.clear();
                            cx.notify();
                        }),
                    )),
            )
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
            .px_3()
            .gap_3()
            .items_center()
            .border_t_1()
            .border_color(status_border)
            .bg(status_bg)
            .text_xs()
            .line_height(relative(1.0))
            .child(div().text_color(dot_color).child("●"))
            .child(div().text_color(status_fg).child(status_text))
            .child(
                div()
                    .text_color(status_fg)
                    .child(format!("存储节点 {storage_nodes}/4")),
            )
            .child(div().text_color(status_fg).child(vault_text))
            .child(div().text_color(status_fg).child(peer_short))
            .child(div().flex_1())
            .child(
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

fn status_is_running(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value.pointer("/daemon/running").and_then(|v| v.as_bool()))
        .unwrap_or(false)
}

fn cleanup_resources(shared: &Shared) {
    shared.node_owned.set(false);
    shared.node_pid.store(0, Ordering::Relaxed);
    kill_managed_child(&shared.node_child);
    drop(shared.tray.borrow_mut().take());
}

fn request_quit(cx: &mut App, shared: &Shared) {
    if shared.quitting.replace(true) {
        return;
    }
    cleanup_resources(shared);
    cx.quit();
}

fn update_tray(shared: &Shared) {
    let status = shared
        .status
        .lock()
        .map(|status| status.clone())
        .unwrap_or_default();
    if let Some(tray) = shared.tray.borrow().as_ref() {
        tray.update(&status, shared.memory.get());
    }
}

fn start_headless_node(shared: &Shared) {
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

fn start_tray_status_poller(shared: Shared) {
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

fn start_memory_sampler(node_pid: Arc<AtomicU32>, tx: mpsc::Sender<AppEvent>) {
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

fn show_existing_window(cx: &mut App, shared: &Shared, handle: AnyWindowHandle) {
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

fn open_main_window(cx: &mut App, shared: &Shared) {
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

fn process_events(cx: &mut App, shared: &Shared, rx: &mpsc::Receiver<AppEvent>) {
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

fn main() {
    let minimized = std::env::args().any(|arg| arg == "--minimized");
    let (tx, rx) = mpsc::channel::<AppEvent>();
    let guard = match single_instance::acquire(tx.clone()) {
        Ok(single_instance::AcquireResult::Primary(guard)) => guard,
        Ok(single_instance::AcquireResult::AlreadyRunning) => return,
        Err(e) => {
            eprintln!("单实例检查失败，已退出以避免重复启动: {e}");
            return;
        }
    };
    let run_tx = tx.clone();
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.set_quit_mode(QuitMode::Explicit);
            let (config, config_path) = load_desktop_config(minimized);
            let shared = Shared::new(config, config_path, run_tx.clone(), guard);

            // Must be created on the GPUI main thread.
            let mut minimized_mode = minimized;
            match tray::build(run_tx.clone(), &tray::TrayStatus::default()) {
                Ok(handle) => *shared.tray.borrow_mut() = Some(handle),
                Err(e) => {
                    eprintln!("警告：{e}（将继续以无托盘模式运行）");
                    shared.close_to_tray.set(false);
                    minimized_mode = false;
                }
            }

            start_headless_node(&shared);
            start_tray_status_poller(shared.clone());
            start_memory_sampler(shared.node_pid.clone(), run_tx.clone());

            let closed_shared = shared.clone();
            cx.on_window_closed(move |cx, _window_id| {
                *closed_shared.window_handle.borrow_mut() = None;
                closed_shared.view.borrow_mut().take();
                closed_shared.window_opening.set(false);
                closed_shared.window_hidden.set(false);
                if cx.windows().is_empty() && !closed_shared.quitting.get() {
                    let shared = closed_shared.clone();
                    cx.defer(move |cx| request_quit(cx, &shared));
                }
            })
            .detach();

            let quit_shared = shared.clone();
            cx.on_app_quit(move |_| {
                let shared = quit_shared.clone();
                async move {
                    shared.quitting.set(true);
                    cleanup_resources(&shared);
                }
            })
            .detach();

            let loop_shared = shared.clone();
            cx.spawn(async move |cx| {
                let mut last_tray: Option<Instant> = None;
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(250))
                        .await;
                    cx.update(|cx| {
                        process_events(cx, &loop_shared, &rx);
                        let should_update_tray =
                            last_tray.is_none_or(|last| last.elapsed() >= Duration::from_secs(5));
                        if should_update_tray && !loop_shared.quitting.get() {
                            update_tray(&loop_shared);
                            last_tray = Some(Instant::now());
                        }
                    });
                    if loop_shared.quitting.get() {
                        break;
                    }
                }
            })
            .detach();

            if !minimized_mode {
                open_main_window(cx, &shared);
            }
        });
}
