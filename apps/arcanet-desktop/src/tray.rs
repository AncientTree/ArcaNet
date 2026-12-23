//! System tray integration (created on the GPUI main thread).

use std::sync::{mpsc::Sender, Arc};

use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

use crate::{memory::MemorySample, AppEvent};

#[derive(Debug, Clone, Default)]
pub struct TrayStatus {
    pub online: bool,
    pub online_peers: usize,
}

pub struct TrayHandle {
    tray: TrayIcon,
    status_item: MenuItem,
    _open_item: MenuItem,
    _quit_item: MenuItem,
}

impl TrayHandle {
    pub fn update(&self, status: &TrayStatus, memory: Option<MemorySample>) {
        self.status_item
            .set_text(format_status_item(status, memory));
        let tooltip = truncate_tooltip(&format_tooltip(status, memory));
        let _ = self.tray.set_tooltip(Some(tooltip));
    }
}

pub fn build(cmd_tx: Sender<AppEvent>, status: &TrayStatus) -> Result<TrayHandle, String> {
    let status_item = MenuItem::with_id(
        "arcanet-status",
        format_status_item(status, None),
        false,
        None,
    );
    let open_item = MenuItem::with_id("arcanet-open", "打开 ArcaNet", true, None);
    let quit_item = MenuItem::with_id("arcanet-quit", "退出 ArcaNet", true, None);
    let separator = PredefinedMenuItem::separator();
    let menu = Menu::new();
    menu.append_items(&[&status_item, &open_item, &separator, &quit_item])
        .map_err(|e| format!("构建托盘菜单失败: {e}"))?;

    let open_id = open_item.id().clone();
    let quit_id = quit_item.id().clone();
    let menu_tx = cmd_tx.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        if event.id == open_id {
            let _ = menu_tx.send(AppEvent::ShowWindow);
        } else if event.id == quit_id {
            let _ = menu_tx.send(AppEvent::Quit);
        }
    })));

    let tray_tx = cmd_tx.clone();
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| match event {
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } => {
            let _ = tray_tx.send(AppEvent::ShowWindow);
        }
        TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } => {
            let _ = tray_tx.send(AppEvent::ShowWindow);
        }
        _ => {}
    }));

    let mut builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip(truncate_tooltip(&format_tooltip(status, None)))
        .with_menu_on_left_click(false)
        .with_menu_on_right_click(true);

    #[cfg(target_os = "macos")]
    {
        builder = builder.with_icon_templated(make_icon(32, true)?);
    }
    #[cfg(not(target_os = "macos"))]
    {
        builder = builder.with_icon(make_icon(32, false)?);
    }

    let tray = builder
        .build()
        .map_err(|e| format!("创建系统托盘失败: {e}"))?;
    Ok(TrayHandle {
        tray,
        status_item,
        _open_item: open_item,
        _quit_item: quit_item,
    })
}

pub fn format_status_item(status: &TrayStatus, memory: Option<MemorySample>) -> String {
    let state = if status.online {
        "● 节点在线"
    } else {
        "○ 节点离线"
    };
    if let Some(total) = total_bytes(memory) {
        format!("{state} · 内存 {}", crate::memory::format_mb(total))
    } else {
        state.to_string()
    }
}

pub fn format_tooltip(status: &TrayStatus, memory: Option<MemorySample>) -> String {
    let state = if status.online { "在线" } else { "离线" };
    let nodes = if status.online {
        (1 + status.online_peers).min(4)
    } else {
        0
    };
    let mut out = format!("ArcaNet（{state} · {nodes}/4 节点）");
    let memory_line = match memory {
        Some(sample) => match (sample.desktop_bytes, sample.node_bytes) {
            (Some(desktop), Some(node)) => format!(
                "内存占用：总计 {}（节点 {} / 界面 {}）",
                crate::memory::format_mb(desktop + node),
                crate::memory::format_mb(node),
                crate::memory::format_mb(desktop)
            ),
            (Some(desktop), None) => {
                format!(
                    "内存占用：界面 {}（外部节点未计入）",
                    crate::memory::format_mb(desktop)
                )
            }
            (None, Some(node)) => format!("内存占用：节点 {}", crate::memory::format_mb(node)),
            (None, None) => "内存占用：暂不可用".to_string(),
        },
        None => "内存占用：采样中…".to_string(),
    };
    out.push('\n');
    out.push_str(&memory_line);
    truncate_tooltip(&out)
}

fn total_bytes(memory: Option<MemorySample>) -> Option<u64> {
    let sample = memory?;
    match (sample.desktop_bytes, sample.node_bytes) {
        (Some(desktop), Some(node)) => Some(desktop + node),
        (Some(desktop), None) => Some(desktop),
        (None, Some(node)) => Some(node),
        (None, None) => None,
    }
}

/// Keep the Windows tray tooltip within the platform limit (128 characters).
pub fn truncate_tooltip(text: &str) -> String {
    if text.chars().count() <= 128 {
        return text.to_string();
    }
    let mut out: String = text.chars().take(125).collect();
    out.push_str("...");
    out
}

fn make_icon(size: u32, template: bool) -> Result<Icon, String> {
    let rgba = raster_logo(size, template);
    Icon::from_rgba(rgba, size, size).map_err(|e| format!("生成托盘图标失败: {e}"))
}

/// Pure-Rust geometric tray icon: a rounded blue square with a white open book
/// (or a monochrome template glyph on macOS). No image decoding dependency.
fn raster_logo(size: u32, template: bool) -> Vec<u8> {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let samples = 4u32;
    let inv = 1.0 / size as f32;

    for y in 0..size {
        for x in 0..size {
            let mut coverage = 0u32;
            let mut glyph_coverage = 0u32;

            for sy in 0..samples {
                for sx in 0..samples {
                    let px = (x as f32 + (sx as f32 + 0.5) / samples as f32) * inv * 2.0 - 1.0;
                    let py = (y as f32 + (sy as f32 + 0.5) / samples as f32) * inv * 2.0 - 1.0;
                    if point_in_rounded_square(px, py, 0.94, 0.24) {
                        coverage += 1;
                    }
                    if point_in_book(px, py) {
                        glyph_coverage += 1;
                    }
                }
            }

            let total = (samples * samples) as f32;
            let bg_alpha = if template {
                0.0
            } else {
                coverage as f32 / total
            };
            let glyph_alpha = glyph_coverage as f32 / total;
            let idx = ((y * size + x) * 4) as usize;

            if template {
                let alpha = (glyph_alpha * 255.0).round() as u8;
                rgba[idx] = 0;
                rgba[idx + 1] = 0;
                rgba[idx + 2] = 0;
                rgba[idx + 3] = alpha;
            } else {
                // Composite the white glyph over the blue rounded square.
                let bg_a = bg_alpha;
                let fg_a = glyph_alpha.min(bg_a);
                if bg_a <= 0.0 {
                    continue;
                }
                let blue = [0x00u8, 0x66, 0xb8];
                let mix = (fg_a / bg_a).clamp(0.0, 1.0);
                rgba[idx] = (blue[0] as f32 * (1.0 - mix) + 255.0 * mix).round() as u8;
                rgba[idx + 1] = (blue[1] as f32 * (1.0 - mix) + 255.0 * mix).round() as u8;
                rgba[idx + 2] = (blue[2] as f32 * (1.0 - mix) + 255.0 * mix).round() as u8;
                rgba[idx + 3] = (bg_a * 255.0).round() as u8;
            }
        }
    }
    rgba
}

fn point_in_rounded_square(px: f32, py: f32, half: f32, radius: f32) -> bool {
    let ax = px.abs();
    let ay = py.abs();
    if ax > half || ay > half {
        return false;
    }
    let dx = (ax - (half - radius)).max(0.0);
    let dy = (ay - (half - radius)).max(0.0);
    dx * dx + dy * dy <= radius * radius
}

fn point_in_book(px: f32, py: f32) -> bool {
    let left = [(-0.62, -0.26), (-0.05, -0.16), (-0.05, 0.34), (-0.62, 0.24)];
    let right = [(0.05, -0.16), (0.62, -0.26), (0.62, 0.24), (0.05, 0.34)];
    point_in_convex_polygon(px, py, &left) || point_in_convex_polygon(px, py, &right)
}

fn point_in_convex_polygon(px: f32, py: f32, pts: &[(f32, f32)]) -> bool {
    let mut sign = 0.0f32;
    for i in 0..pts.len() {
        let (x1, y1) = pts[i];
        let (x2, y2) = pts[(i + 1) % pts.len()];
        let cross = (x2 - x1) * (py - y1) - (y2 - y1) * (px - x1);
        if cross.abs() < f32::EPSILON {
            continue;
        }
        if sign == 0.0 {
            sign = cross;
        } else if cross.signum() != sign.signum() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tooltip_is_within_windows_limit_and_contains_memory() {
        let status = TrayStatus {
            online: true,
            online_peers: 2,
        };
        let sample = MemorySample {
            desktop_bytes: Some(24 * 1024 * 1024),
            node_bytes: Some(14 * 1024 * 1024),
        };
        let tooltip = format_tooltip(&status, Some(sample));
        assert!(tooltip.chars().count() <= 128);
        assert!(tooltip.contains("在线 · 3/4 节点"));
        assert!(tooltip.contains("总计 38.0 MB"));
        assert!(tooltip.contains("节点 14.0 MB"));
        assert!(tooltip.contains("界面 24.0 MB"));

        let long = "很长的提示".repeat(60);
        assert!(truncate_tooltip(&long).chars().count() <= 128);
    }

    #[test]
    fn raster_icon_has_visible_pixels() {
        let rgba = raster_logo(32, false);
        assert_eq!(rgba.len(), 32 * 32 * 4);
        assert!(rgba.as_chunks::<4>().0.iter().any(|px| px[3] > 200));
        let template = raster_logo(32, true);
        assert!(template.as_chunks::<4>().0.iter().any(|px| px[3] > 200));
    }
}
