extern crate gpui_kit as gpui;

use gpui_kit::TaskExt as _;
use gpui_kit::{
    AppContext as _, Context, IntoElement, ParentElement as _, Render, Styled as _, Window,
    WindowOptions, div,
};

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| cx.new(|_| SpikeView))
                .detach_and_log_err(cx);
        });
}

struct SpikeView;

impl Render for SpikeView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .child("ArcaNet GPUI Kit spike — 中文测试 — مرحبا بالعالم")
    }
}
