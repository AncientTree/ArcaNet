//! Local library page rendering.

use crate::app::DesktopApp;
use crate::ui::{format_size, secondary_button, styled_input, LIBRARY_PAGE_SIZE, ROW_HEIGHT};
use gpui_kit::component::{h_flex, scroll::ScrollableElement, v_flex, ActiveTheme as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::time::{Duration, Instant};

impl DesktopApp {
    pub(crate) fn render_library(&mut self, cx: &mut Context<Self>) -> AnyElement {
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
}
