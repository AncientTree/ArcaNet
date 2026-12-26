//! Shared theme, progress formatting, and reusable GPUI Kit control helpers.

use crate::app::DesktopApp;
use crate::daemon::ProgressView;
use gpui_kit::component::{
    input::{Input, InputState},
    StyledExt as _, Theme, ThemeMode,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

pub(crate) const ROW_HEIGHT: Pixels = px(32.);
pub(crate) const LIBRARY_PAGE_SIZE: usize = 25;

pub(crate) fn hex_color(value: u32) -> Hsla {
    rgb(value).into()
}

pub(crate) fn progress_bar(current: usize, total: usize, width: usize) -> String {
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

pub(crate) fn progress_phase_label(phase: &str) -> &'static str {
    match phase {
        "scan" => "扫描文件",
        "md5" => "准备 MD5",
        "metadata" => "加载元数据",
        "import" => "导入",
        "done" => "完成",
        _ => "处理中",
    }
}

pub(crate) fn format_progress_line(progress: &ProgressView) -> String {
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

pub(crate) fn truncate_display(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub(crate) fn task_result_tag(result: &str) -> &'static str {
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

pub(crate) fn apply_app_theme(mode: ThemeMode, window: Option<&mut Window>, cx: &mut Context<DesktopApp>) {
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

pub(crate) fn styled_input(state: &Entity<InputState>, theme: &Theme) -> Input {
    let input = Input::new(state);
    if theme.is_dark() {
        input.bg(hex_color(0x2b2b30))
    } else {
        input.bg(hex_color(0xffffff))
    }
}

pub(crate) fn secondary_button(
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

pub(crate) fn primary_button(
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

pub(crate) fn ghost_button(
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

pub(crate) fn theme_mode_for(value: &str) -> ThemeMode {
    match value.trim().to_ascii_lowercase().as_str() {
        "light" => ThemeMode::Light,
        _ => ThemeMode::Dark,
    }
}

pub(crate) fn format_size(bytes: u64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / (1 << 20) as f64)
    } else if bytes >= 1 << 10 {
        format!("{:.1} KB", bytes as f64 / (1 << 10) as f64)
    } else {
        format!("{bytes} B")
    }
}

pub(crate) fn format_gib(bytes: u64) -> String {
    let gib = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    if (gib - gib.round()).abs() < 0.001 {
        format!("{gib:.0}")
    } else {
        format!("{gib:.2}")
    }
}
