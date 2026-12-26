//! Diagnostics and logs page.

use crate::app::DesktopApp;
use crate::daemon::{http_call, redact_path};
use crate::ui::{ghost_button, secondary_button};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, StyledExt as _};
use gpui_kit::*;

impl DesktopApp {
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

    pub(crate) fn render_diagnostics(&mut self, cx: &mut Context<Self>) -> AnyElement {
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
}
