#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#![recursion_limit = "512"]

extern crate gpui_kit as gpui;

mod app;
mod autostart;
mod daemon;
mod dialogs;
mod ledger_view;
mod library;
mod memory;
mod pages;
mod platform_window;
mod single_instance;
mod tray;
mod ui;

use crate::daemon::{
    cleanup_resources, load_desktop_config, open_main_window, process_events, request_quit,
    start_headless_node, start_memory_sampler, start_tray_status_poller, update_tray, AppEvent,
    Shared,
};
use gpui_kit::*;
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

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
