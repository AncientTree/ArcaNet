extern crate gpui_kit as gpui;

use std::{ops::Range, rc::Rc};

use gpui_kit::TaskExt as _;
use gpui_kit::component::{
    ActiveTheme as _, StyledExt as _, VirtualListScrollHandle,
    h_flex,
    input::{Input, InputState},
    scroll::{ScrollableElement, ScrollbarAxis},
    v_flex, v_virtual_list,
};
use gpui_kit::*;

const ROW_SIZE: Size<Pixels> = size(px(900.), px(30.));
const ROW_COUNT: usize = 10_000;

struct SpikeView {
    input_state: Entity<InputState>,
    items: Rc<Vec<Size<Pixels>>>,
    scroll_handle: VirtualListScrollHandle,
    visible_range: Range<usize>,
}

impl SpikeView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input_state = cx.new(|cx| {
            InputState::new(window, cx).placeholder("输入中文 / English / العربية")
        });
        let item_sizes = Rc::new(vec![ROW_SIZE; ROW_COUNT]);
        Self {
            input_state,
            items: item_sizes,
            scroll_handle: VirtualListScrollHandle::new(),
            visible_range: 0..0,
        }
    }
}

impl Render for SpikeView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let row_count = ROW_COUNT;
        let scroll_handle = self.scroll_handle.clone();
        h_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                v_flex()
                    .w(px(260.))
                    .h_full()
                    .p_4()
                    .gap_3()
                    .bg(cx.theme().secondary)
                    .border_r_1()
                    .border_color(cx.theme().border)
                    .child(div().text_lg().font_semibold().child("ArcaNet"))
                    .child(div().text_sm().child("中文测试 — مرحبا بالعالم"))
                    .child(Input::new(&self.input_state))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "虚拟表格：{} 行，当前可见 {:?}",
                                row_count,
                                self.visible_range.start..self.visible_range.end
                            )),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .p_4()
                    .gap_2()
                    .child(div().text_xl().font_semibold().child("Library (spike)"))
                    .child(
                        div()
                            .id("library-list")
                            .relative()
                            .flex_1()
                            .min_h_64()
                            .child(
                                v_virtual_list(
                                    cx.entity(),
                                    "library-rows",
                                    self.items.clone(),
                                    move |view, visible_range, _, _cx| {
                                        view.visible_range = visible_range.clone();
                                        visible_range
                                            .map(|ix| {
                                                h_flex()
                                                    .w_full()
                                                    .h(px(30.))
                                                    .px_2()
                                                    .gap_3()
                                                    .items_center()
                                                    .border_b_1()
                                                    .child(format!("book-{:05}", ix))
                                                    .child(format!("测试书名 {}", ix))
                                                    .child(format!("作者 {}", ix % 37))
                                            })
                                            .collect()
                                    },
                                )
                                .track_scroll(&scroll_handle)
                                .size_full(),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .size_full()
                                    .scrollbar(&scroll_handle, ScrollbarAxis::Vertical),
                            ),
                    ),
            )
    }
}

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            let window_options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(None, size(px(1100.), px(700.)), cx)),
                ..Default::default()
            };
            gpui_kit::open_window(window_options, cx, |window, cx| {
                cx.new(|cx| SpikeView::new(window, cx))
            })
            .detach_and_log_err(cx);
        });
}
