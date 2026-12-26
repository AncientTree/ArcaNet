//! Download, upload/share, pack import, and network rebalance pages.

use crate::app::{DesktopApp, Page, UploadFileEntry};
use crate::daemon::{http_call, normalize_download_alias};
use crate::dialogs::{pick_files_dialog, pick_folder_dialog};
use crate::ledger_view::format_arc_units;
use crate::ui::{ghost_button, primary_button, secondary_button, styled_input};
use gpui_kit::component::{
    h_flex,
    input::InputState,
    scroll::ScrollableElement,
    v_flex, ActiveTheme as _, StyledExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::path::{Path, PathBuf};

impl DesktopApp {
    pub(crate) fn refresh_download_quote(&mut self, cx: &mut Context<Self>) {
        if self.download_quote.loading {
            return;
        }
        let addr = self.api_addr.clone();
        self.download_quote.loading = true;
        self.download_quote.error = None;
        cx.notify();
        let task = cx
            .background_spawn(async move { http_call(&addr, "GET", "/api/v1/ledger/quote", None) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |app, cx| {
                app.download_quote.loading = false;
                app.download_quote.loaded = true;
                match result {
                    Ok(body) => match serde_json::from_str::<serde_json::Value>(&body) {
                        Ok(value) if value.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                            app.download_quote.enabled = value
                                .get("enabled")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            app.download_quote.registered = value
                                .get("registered")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            app.download_quote.balance_units = value
                                .get("balance_units")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            app.download_quote.price_units = value
                                .get("price_units")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            app.download_quote.affordable = value
                                .get("affordable")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            app.download_quote.error = None;
                        }
                        Ok(value) => {
                            app.download_quote.error = Some(
                                value
                                    .get("error")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("账本报价查询失败")
                                    .to_string(),
                            );
                        }
                        Err(e) => {
                            app.download_quote.error = Some(format!("解析报价响应失败: {e}"));
                        }
                    },
                    Err(e) => {
                        app.download_quote.error = Some(e);
                    }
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

    pub(crate) fn render_download(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let radius = cx.theme().radius_lg;
        let danger = cx.theme().danger;
        let success = cx.theme().success;
        let busy = self.busy;
        let quote_banner: Option<AnyElement> = if self.config.ledger.enabled {
            let quote = self.download_quote.clone();
            let (status_text, status_color, need_topup) = if quote.loading && !quote.loaded {
                ("正在查询测试网账本余额与下载定价…".to_string(), muted, false)
            } else if let Some(err) = quote.error.as_deref() {
                (format!("暂无法查询账本报价：{err}"), muted, false)
            } else if quote.loaded && quote.enabled {
                if !quote.registered {
                    (
                        format!(
                            "当前节点尚未在 relay 账本注册（下载需托管 {}，连接 relay 后自动注册）。",
                            format_arc_units(quote.price_units)
                        ),
                        danger,
                        true,
                    )
                } else if !quote.affordable {
                    (
                        format!(
                            "余额不足：本次远程下载需托管 {}，当前可用 {}（全本地分片命中不扣费）。",
                            format_arc_units(quote.price_units),
                            format_arc_units(quote.balance_units)
                        ),
                        danger,
                        true,
                    )
                } else {
                    (
                        format!(
                            "测试网托管已启用 · 下载定价 {} · 当前余额 {}（全本地分片命中不扣费）",
                            format_arc_units(quote.price_units),
                            format_arc_units(quote.balance_units)
                        ),
                        success,
                        false,
                    )
                }
            } else {
                ("测试网账本托管已启用 · 点击“刷新报价”查看余额与定价".to_string(), muted, false)
            };
            Some(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .p_2()
                    .rounded(radius)
                    .border_1()
                    .border_color(border)
                    .bg(cx.theme().background)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(status_color)
                            .child(status_text),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_shrink_0()
                            .when(need_topup, |el| {
                                el.child(ghost_button(
                                    cx.theme(),
                                    "download-go-ledger",
                                    "前往 Arca Credit",
                                    false,
                                    cx.listener(|this, _, _, cx| {
                                        this.page = Page::Ledger;
                                        this.refresh_ledger(cx);
                                        cx.notify();
                                    }),
                                ))
                            })
                            .child(ghost_button(
                                cx.theme(),
                                "download-refresh-quote",
                                if quote.loading { "查询中…" } else { "刷新报价" },
                                quote.loading,
                                cx.listener(|this, _, _, cx| this.refresh_download_quote(cx)),
                            )),
                    )
                    .into_any_element(),
            )
        } else {
            None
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
            .child(div().text_xl().font_semibold().child("获取 / 下载"))
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("输入外部检索工具（如 Swarmholler）给出的 32 位 MD5（可带 md5: 前缀）或本地 manifest.json 路径；文件需已在 ArcaNet 网络中发布且分片在线。"),
            )
            .when_some(quote_banner, |el, banner| el.child(banner))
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

    pub(crate) fn render_upload(&mut self, cx: &mut Context<Self>) -> AnyElement {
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

    pub(crate) fn render_network(&mut self, cx: &mut Context<Self>) -> AnyElement {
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
}
