//! Settings page actions, tag editors, and rendering.

use crate::app::DesktopApp;
use crate::autostart;
use crate::daemon::{
    redact_path, split_tag_text, validate_bootstrap_tag, validate_target_tag, TagEditorData,
    TagKind,
};
use crate::dialogs::pick_folder_dialog;
use crate::ui::{
    apply_app_theme, ghost_button, hex_color, primary_button, secondary_button, styled_input,
    theme_mode_for,
};
use arcanet_config::NodeMode;
use gpui_kit::component::{
    h_flex,
    input::{Input, InputState},
    scroll::ScrollableElement,
    switch::Switch,
    v_flex, ActiveTheme as _, StyledExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::path::{Path, PathBuf};

impl DesktopApp {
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

    pub(crate) fn commit_bootstrap_tags(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_tags(TagKind::Bootstrap, validate_bootstrap_tag, window, cx);
    }

    pub(crate) fn commit_target_tags(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    pub(crate) fn segmented_control(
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

    pub(crate) fn render_settings(&mut self, cx: &mut Context<Self>) -> AnyElement {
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
}
