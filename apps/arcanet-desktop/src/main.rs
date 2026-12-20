extern crate gpui_kit as gpui;

use std::{ops::Range, path::PathBuf, rc::Rc};

use arcanet_config::Config;
use arcanet_core::ManifestEnvelope;
use gpui_kit::component::{
    h_flex,
    input::{Input, InputEvent, InputState},
    scroll::{ScrollableElement, ScrollbarAxis},
    v_flex, v_virtual_list, ActiveTheme as _, StyledExt as _, VirtualListScrollHandle,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::TaskExt as _;
use gpui_kit::*;

const ROW_HEIGHT: Pixels = px(32.);

#[derive(Clone)]
struct BookRow {
    title: String,
    author: String,
    size: u64,
    md5: String,
    duxiu_ssid: String,
    book_id: String,
}

fn load_config() -> (Config, PathBuf) {
    Config::load(None)
        .unwrap_or_else(|_| (Config::default(), arcanet_config::default_config_path()))
}

fn filter_books(all: &[BookRow], query: &str) -> Vec<BookRow> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return all.to_vec();
    }
    all.iter()
        .filter(|row| {
            row.title.to_lowercase().contains(&q)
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
            rows.push(BookRow {
                title: env.metadata.title,
                author: env.metadata.author,
                size: env.core.original_size,
                md5: env.metadata.md5.unwrap_or_default(),
                duxiu_ssid: env.metadata.duxiu_ssid.unwrap_or_default(),
                book_id: env.core.book_id,
            });
        }
    }
    rows.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.book_id.cmp(&b.book_id))
    });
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

struct DesktopApp {
    config: Config,
    config_path: PathBuf,
    input_state: Entity<InputState>,
    rows: Rc<Vec<BookRow>>,
    item_sizes: Rc<Vec<Size<Pixels>>>,
    scroll_handle: VirtualListScrollHandle,
    visible_range: Range<usize>,
    _subscriptions: Vec<Subscription>,
}

impl DesktopApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (config, config_path) = load_config();
        let all_books = Rc::new(load_books(&config));
        let rows = Rc::new(filter_books(&all_books, ""));
        let item_sizes = Rc::new(vec![size(px(1000.), ROW_HEIGHT); rows.len()]);
        let input_state = cx.new(|cx| {
            InputState::new(window, cx).placeholder("搜索书名 / 作者 / md5 / duxiu / book_id")
        });
        let subscriptions = vec![cx.subscribe_in(&input_state, window, {
            let input_state = input_state.clone();
            let all_books = all_books.clone();
            move |this: &mut Self, _, ev: &InputEvent, _window, cx| {
                if matches!(ev, InputEvent::Change) {
                    let query = input_state.read(cx).value();
                    this.rows = Rc::new(filter_books(&all_books, query.as_str()));
                    this.item_sizes = Rc::new(vec![size(px(1000.), ROW_HEIGHT); this.rows.len()]);
                    this.visible_range = 0..0;
                    this.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
                    cx.notify();
                }
            }
        })];
        Self {
            config,
            config_path,
            input_state,
            rows,
            item_sizes,
            scroll_handle: VirtualListScrollHandle::new(),
            visible_range: 0..0,
            _subscriptions: subscriptions,
        }
    }
}

impl Render for DesktopApp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let row_count = self.rows.len();
        let scroll_handle = self.scroll_handle.clone();
        let config_path = self.config_path.display().to_string();
        let data_dir = self.config.identity.data_dir.display().to_string();
        let muted_color = cx.theme().muted_foreground;
        let border_color = cx.theme().border;
        h_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                v_flex()
                    .w(px(280.))
                    .h_full()
                    .p_4()
                    .gap_3()
                    .bg(cx.theme().secondary)
                    .border_r_1()
                    .border_color(border_color)
                    .child(div().text_lg().font_semibold().child("ArcaNet"))
                    .child(div().text_sm().child("中文 · English · مرحبا بالعالم"))
                    .child(Input::new(&self.input_state))
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted_color)
                            .child(format!("本地书目：{row_count} 本")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted_color)
                            .child(format!("数据目录：{data_dir}")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted_color)
                            .child(format!("配置：{config_path}")),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .p_4()
                    .gap_2()
                    .child(
                        div()
                            .text_xl()
                            .font_semibold()
                            .child(format!("Library ({row_count})")),
                    )
                    .child(
                        div()
                            .id("library-view")
                            .relative()
                            .flex_1()
                            .min_h_64()
                            .when(row_count == 0, |el| {
                                el.child(
                                    div().text_sm().text_color(muted_color).child(
                                        "还没有本地书目。使用 CLI 导入或下载后会出现在这里。",
                                    ),
                                )
                            })
                            .when(row_count > 0, |el| {
                                el.child(
                                    v_virtual_list(
                                        cx.entity(),
                                        "library-rows",
                                        self.item_sizes.clone(),
                                        move |view, visible_range, _, _cx| {
                                            view.visible_range = visible_range.clone();
                                            visible_range
                                                .filter_map(|ix| {
                                                    let row = view.rows.get(ix)?.clone();
                                                    Some(
                                                        h_flex()
                                                            .w_full()
                                                            .h(ROW_HEIGHT)
                                                            .px_2()
                                                            .gap_4()
                                                            .items_center()
                                                            .border_b_1()
                                                            .border_color(border_color)
                                                            .child(
                                                                div()
                                                                    .w(px(340.))
                                                                    .overflow_hidden()
                                                                    .text_sm()
                                                                    .child(row.title),
                                                            )
                                                            .child(
                                                                div()
                                                                    .w(px(180.))
                                                                    .overflow_hidden()
                                                                    .text_sm()
                                                                    .child(row.author),
                                                            )
                                                            .child(
                                                                div()
                                                                    .w(px(90.))
                                                                    .text_sm()
                                                                    .child(format_size(row.size)),
                                                            )
                                                            .child(
                                                                div()
                                                                    .flex_1()
                                                                    .text_xs()
                                                                    .text_color(muted_color)
                                                                    .child(row.md5),
                                                            ),
                                                    )
                                                })
                                                .collect()
                                        },
                                    )
                                    .track_scroll(&scroll_handle)
                                    .size_full(),
                                )
                            })
                            .scrollbar(&scroll_handle, ScrollbarAxis::Vertical),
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
                window_bounds: Some(WindowBounds::centered(None, size(px(1280.), px(800.)), cx)),
                ..Default::default()
            };
            gpui_kit::open_window(window_options, cx, |window, cx| {
                cx.new(|cx| DesktopApp::new(window, cx))
            })
            .detach_and_log_err(cx);
        });
}
