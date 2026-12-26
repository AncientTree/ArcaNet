//! Arca Credit (ARC) testnet ledger page actions and rendering.

use crate::app::DesktopApp;
use crate::daemon::http_call;
use crate::ledger_view::{
    format_arc_units, format_history_detail, ledger_history_row, parse_arc_amount,
    ImportBatchView, LedgerAccountView, LedgerCheckpointView, LedgerDetailsView,
    LedgerHistoryEntryView, LedgerHistoryFilter, LedgerSubview,
};
use crate::ui::{format_size, secondary_button, styled_input, truncate_display};
use gpui_kit::component::{h_flex, scroll::ScrollableElement, v_flex, ActiveTheme as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

impl DesktopApp {
    fn apply_ledger_results(
        &mut self,
        account: Result<String, String>,
        checkpoint: Result<String, String>,
        details: Result<String, String>,
    ) {
        self.ledger.loaded = true;
        let mut error = None;
        match account {
            Ok(body) => match serde_json::from_str::<serde_json::Value>(&body) {
                Ok(value) if value.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                    let faucet_claimed = value
                        .get("faucet_claimed")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    self.ledger.account = Some(LedgerAccountView {
                        registered: value
                            .get("registered")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        is_relay: value
                            .get("is_relay")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        balance_units: value
                            .get("balance_units")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                        online_minutes: value
                            .get("online_minutes")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                        checkpoint_hash: value
                            .get("checkpoint_hash")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        faucet_claimed,
                    });
                    if faucet_claimed {
                        self.mark_faucet_claimed();
                    }
                }
                Ok(value) => {
                    self.ledger.account = None;
                    error = Some(
                        value
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("账本账户查询失败")
                            .to_string(),
                    );
                }
                Err(e) => {
                    self.ledger.account = None;
                    error = Some(format!("解析账户响应失败: {e}"));
                }
            },
            Err(e) => {
                self.ledger.account = None;
                error = Some(e);
            }
        }
        match checkpoint {
            Ok(body) => match serde_json::from_str::<serde_json::Value>(&body) {
                Ok(value) if value.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                    self.ledger.checkpoint = Some(LedgerCheckpointView {
                        network_id: value
                            .get("network_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        genesis_hash: value
                            .get("genesis_hash")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        seq: value.get("seq").and_then(|v| v.as_u64()).unwrap_or(0),
                        hash: value
                            .get("hash")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        relay: value
                            .get("relay")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        signature_verified: value
                            .get("signature_verified")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                    });
                }
                Ok(value) if error.is_none() => {
                    self.ledger.checkpoint = None;
                    error = Some(
                        value
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("账本检查点查询失败")
                            .to_string(),
                    );
                }
                Ok(_) => {}
                Err(e) => {
                    if error.is_none() {
                        error = Some(format!("解析检查点响应失败: {e}"));
                    }
                }
            },
            Err(e) => {
                if error.is_none() {
                    error = Some(e);
                }
            }
        }
        self.ledger.error = error;
        self.ledger.details = details
            .ok()
            .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
            .filter(|value| value.get("ok").and_then(|v| v.as_bool()) == Some(true))
            .map(|value| {
                let import_batches = value
                    .get("import_batches")
                    .and_then(|v| v.as_array())
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| ImportBatchView {
                                batch_id: item
                                    .get("batch_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                                book_count: item
                                    .get("book_count")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0),
                                catalog_track: item
                                    .get("catalog_track")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false),
                                paid_units: item
                                    .get("paid_units")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0),
                                remaining_units: item
                                    .get("remaining_units")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0),
                                burned_units: item
                                    .get("burned_units")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0),
                                periods_paid: item
                                    .get("periods_paid")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0) as u32,
                                completed: item
                                    .get("completed")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false),
                                audit_state: item
                                    .get("audit_state")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                LedgerDetailsView {
                    download_price_units: value
                        .get("download_price_units")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0),
                    storage_weight_bytes: value
                        .get("storage_weight_bytes")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0),
                    storage_chunk_count: value
                        .get("storage_chunk_count")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as usize,
                    storage_valid_until_hour: value
                        .get("storage_valid_until_hour")
                        .and_then(|v| v.as_u64()),
                    current_hour: value
                        .get("current_hour")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0),
                    active_vesting_batches: value
                        .get("active_vesting_batches")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as usize,
                    vesting_remaining_units: value
                        .get("vesting_remaining_units")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0),
                    vesting_paid_units: value
                        .get("vesting_paid_units")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0),
                    import_batches,
                    pending_demand_books: value
                        .get("pending_demand_books")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as usize,
                }
            });
    }

    pub(crate) fn refresh_ledger(&mut self, cx: &mut Context<Self>) {
        if self.ledger.loading {
            return;
        }
        let addr = self.api_addr.clone();
        self.ledger.loading = true;
        self.ledger.error = None;
        cx.notify();
        let task = cx.background_spawn(async move {
            let account = http_call(&addr, "GET", "/api/v1/ledger/account", None);
            let checkpoint = http_call(&addr, "GET", "/api/v1/ledger/checkpoint", None);
            let details = http_call(&addr, "GET", "/api/v1/ledger/details", None);
            (account, checkpoint, details)
        });
        cx.spawn(async move |this, cx| {
            let (account, checkpoint, details) = task.await;
            let _ = this.update(cx, |app, cx| {
                app.ledger.loading = false;
                app.apply_ledger_results(account, checkpoint, details);
                cx.notify();
            });
        })
        .detach();
    }

    fn on_history_filter_select(
        &mut self,
        value: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ledger.history_filter = LedgerHistoryFilter::from_key(value);
        cx.notify();
    }

    fn on_ledger_subview_select(
        &mut self,
        value: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if value.eq_ignore_ascii_case("history") {
            self.open_ledger_history(cx);
        } else {
            self.ledger.subview = LedgerSubview::Overview;
            cx.notify();
        }
    }

    fn open_ledger_history(&mut self, cx: &mut Context<Self>) {
        self.ledger.subview = LedgerSubview::History;
        if !self.ledger.history_loading {
            self.request_ledger_history(cx);
        } else {
            cx.notify();
        }
    }

    fn mark_faucet_claimed(&mut self) {
        if self.config.ledger.faucet_claimed {
            return;
        }
        let mut next = self.config.clone();
        next.ledger.faucet_claimed = true;
        if let Err(e) = next.save(&self.config_path) {
            self.append_log(&format!("[Ledger] 记录 Faucet 已领取状态到配置失败：{e}"));
        }
        self.config = next.clone();
        self.shared.config.replace(next);
    }

    fn request_ledger_faucet(&mut self, cx: &mut Context<Self>) {
        if self.ledger.loading {
            return;
        }
        let addr = self.api_addr.clone();
        self.ledger.loading = true;
        self.ledger.notice = None;
        self.ledger.error = None;
        cx.notify();
        let task = cx.background_spawn(async move {
            http_call(&addr, "POST", "/api/v1/ledger/faucet", Some("{}"))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |app, cx| {
                app.ledger.loading = false;
                let outcome = match result {
                    Ok(body) => match serde_json::from_str::<serde_json::Value>(&body) {
                        Ok(value) if value.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                            Ok(value
                                .get("message")
                                .and_then(|v| v.as_str())
                                .unwrap_or("Faucet 已领取")
                                .to_string())
                        }
                        Ok(value) => Err(value
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Faucet 失败")
                            .to_string()),
                        Err(e) => Err(format!("解析 Faucet 响应失败: {e}")),
                    },
                    Err(e) => Err(e),
                };
                match outcome {
                    Ok(message) => {
                        app.ledger.notice = Some(format!("测试网 Faucet 成功：{message}"));
                        app.append_log(&format!("[Ledger] Faucet 成功：{message}"));
                        app.mark_faucet_claimed();
                        app.refresh_ledger(cx);
                        app.request_ledger_history(cx);
                    }
                    Err(message) => {
                        app.ledger.error = Some(message.clone());
                        app.append_log(&format!("[Ledger] Faucet 失败：{message}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn request_ledger_history(&mut self, cx: &mut Context<Self>) {
        if self.ledger.history_loading {
            return;
        }
        let addr = self.api_addr.clone();
        self.ledger.history_loading = true;
        self.ledger.history_error = None;
        cx.notify();
        let task = cx.background_spawn(async move {
            http_call(&addr, "GET", "/api/v1/ledger/history?limit=200", None)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |app, cx| {
                app.ledger.history_loading = false;
                app.ledger.history_loaded = true;
                match result {
                    Ok(body) => match serde_json::from_str::<serde_json::Value>(&body) {
                        Ok(value) if value.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                            let entries = value
                                .get("entries")
                                .and_then(|v| v.as_array())
                                .map(|rows| {
                                    rows.iter()
                                        .map(|row| LedgerHistoryEntryView {
                                            kind: row
                                                .get("kind")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("unknown")
                                                .to_string(),
                                            delta_units: row
                                                .get("delta_units")
                                                .and_then(|v| v.as_i64())
                                                .unwrap_or(0),
                                            balance_after_units: row
                                                .get("balance_after_units")
                                                .and_then(|v| v.as_u64())
                                                .unwrap_or(0),
                                            detail: row
                                                .get("detail")
                                                .map(format_history_detail)
                                                .unwrap_or_default(),
                                            timestamp_unix: row
                                                .get("timestamp_unix")
                                                .and_then(|v| v.as_u64())
                                                .unwrap_or(0),
                                        })
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default();
                            let claimed_before = entries
                                .iter()
                                .any(|entry| entry.kind.as_str() == "faucet");
                            app.ledger.history_entries = entries;
                            app.ledger.history_error = None;
                            if claimed_before {
                                app.mark_faucet_claimed();
                            }
                        }
                        Ok(value) => {
                            app.ledger.history_entries.clear();
                            app.ledger.history_error = Some(
                                value
                                    .get("error")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("账本历史查询失败")
                                    .to_string(),
                            );
                        }
                        Err(e) => {
                            app.ledger.history_entries.clear();
                            app.ledger.history_error = Some(format!("解析历史响应失败: {e}"));
                        }
                    },
                    Err(e) => {
                        app.ledger.history_entries.clear();
                        app.ledger.history_error = Some(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn request_ledger_transfer(&mut self, cx: &mut Context<Self>) {
        if self.ledger.loading {
            return;
        }
        let to = self.ledger_to.read(cx).value().trim().to_string();
        let amount_text = self.ledger_amount.read(cx).value();
        if to.is_empty() {
            self.ledger.error = Some("请输入收款方 PeerId".into());
            cx.notify();
            return;
        }
        let amount_units = match parse_arc_amount(&amount_text) {
            Ok(units) if units > 0 => units,
            Ok(_) => {
                self.ledger.error = Some("转账金额必须大于 0".into());
                cx.notify();
                return;
            }
            Err(e) => {
                self.ledger.error = Some(e);
                cx.notify();
                return;
            }
        };
        let addr = self.api_addr.clone();
        self.ledger.loading = true;
        self.ledger.notice = None;
        self.ledger.error = None;
        cx.notify();
        let body = serde_json::json!({
            "to": to,
            "amount_units": amount_units,
        })
        .to_string();
        let task = cx.background_spawn(async move {
            http_call(&addr, "POST", "/api/v1/ledger/transfer", Some(&body))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |app, cx| {
                app.ledger.loading = false;
                let outcome = match result {
                    Ok(body) => match serde_json::from_str::<serde_json::Value>(&body) {
                        Ok(value) if value.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                            let net = value.get("net_units").and_then(|v| v.as_u64()).unwrap_or(0);
                            let tax = value
                                .get("tax_burned_units")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            Ok(format!(
                                "转账成功：到账 {}，销毁税 {}",
                                format_arc_units(net),
                                format_arc_units(tax)
                            ))
                        }
                        Ok(value) => Err(value
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("转账失败")
                            .to_string()),
                        Err(e) => Err(format!("解析转账响应失败: {e}")),
                    },
                    Err(e) => Err(e),
                };
                match outcome {
                    Ok(message) => {
                        app.ledger.notice = Some(message.clone());
                        app.append_log(&format!("[Ledger] {message}"));
                        app.refresh_ledger(cx);
                        app.request_ledger_history(cx);
                    }
                    Err(message) => {
                        app.ledger.error = Some(message.clone());
                        app.append_log(&format!("[Ledger] 转账失败：{message}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn render_ledger(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let radius = cx.theme().radius_lg;
        let success = cx.theme().success;
        let danger = cx.theme().danger;
        let link = cx.theme().link;
        let hover_bg = cx.theme().muted;
        let loading = self.ledger.loading;
        let loaded = self.ledger.loaded;
        let error = self.ledger.error.clone();
        let notice = self.ledger.notice.clone();
        let account = self.ledger.account.clone();
        let checkpoint = self.ledger.checkpoint.clone();
        let details = self.ledger.details.clone();
        let history_loading = self.ledger.history_loading;
        let history_loaded = self.ledger.history_loaded;
        let history_error = self.ledger.history_error.clone();
        let history_entries = self.ledger.history_entries.clone();
        let history_filter = self.ledger.history_filter;
        let subview = self.ledger.subview;
        let checkpoint_expanded = self.ledger.checkpoint_expanded;
        let faucet_claimed = self.config.ledger.faucet_claimed
            || account.as_ref().is_some_and(|a| a.faucet_claimed);
        let show_faucet = !faucet_claimed;
        let can_faucet = account.as_ref().is_some_and(|a| a.registered) && !loading && !faucet_claimed;
        let has_account = account.is_some();
        let subview_group = self.segmented_control(
            "ledger-subview",
            &[("overview", "账户概览"), ("history", "变动历史")],
            match subview {
                LedgerSubview::Overview => "overview",
                LedgerSubview::History => "history",
            },
            Self::on_ledger_subview_select,
            cx,
        );
        let verify_card = {
            let mut card = v_flex()
                .w_full()
                .flex_shrink_0()
                .rounded(radius)
                .border_1()
                .border_color(border)
                .bg(cx.theme().background)
                .child(
                    h_flex()
                        .id("ledger-verify-toggle")
                        .w_full()
                        .px_3()
                        .py_2()
                        .items_center()
                        .justify_between()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.ledger.checkpoint_expanded = !this.ledger.checkpoint_expanded;
                            cx.notify();
                        }))
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(div().text_sm().font_semibold().child("账本校验详情"))
                                .child(div().text_xs().text_color(muted).child(if checkpoint_expanded {
                                    "点击收起"
                                } else {
                                    "点击展开"
                                })),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(if checkpoint_expanded { "▾" } else { "▸" }),
                        ),
                );
            if checkpoint_expanded {
                let mut details = v_flex().w_full().px_3().pb_3().gap_1();
                if let Some(account) = &account {
                    details = details.child(div().text_xs().text_color(muted).child(format!(
                        "账户检查点：{}",
                        truncate_display(&account.checkpoint_hash, 40)
                    )));
                }
                if let Some(checkpoint) = &checkpoint {
                    let signature_ok = checkpoint.signature_verified;
                    let signature_text = if signature_ok {
                        "检查点 Ed25519 签名有效"
                    } else if checkpoint.relay.is_empty() {
                        "检查点未签名"
                    } else {
                        "检查点签名校验失败"
                    };
                    details = details
                        .child(div().text_xs().text_color(muted).child(format!(
                            "网络：{} · 序号：{}",
                            checkpoint.network_id, checkpoint.seq
                        )))
                        .child(div().text_xs().text_color(muted).child(format!(
                            "Relay：{}",
                            truncate_display(&checkpoint.relay, 24)
                        )))
                        .child(div().text_xs().text_color(muted).child(format!(
                            "事件链哈希：{}",
                            truncate_display(&checkpoint.hash, 32)
                        )))
                        .child(div().text_xs().text_color(muted).child(format!(
                            "创世哈希：{}",
                            truncate_display(&checkpoint.genesis_hash, 32)
                        )))
                        .child(
                            div()
                                .text_xs()
                                .text_color(if signature_ok { success } else { danger })
                                .child(signature_text),
                        );
                } else {
                    details = details.child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("账本检查点尚未加载"),
                    );
                }
                details = details.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child("余额由 relay 账本记录；本机仅展示查询结果。"),
                );
                card = card.child(details);
            }
            card.into_any_element()
        };
        let recent_rows: Vec<AnyElement> = history_entries
            .iter()
            .rev()
            .take(5)
            .map(|entry| ledger_history_row(entry, muted, success, danger))
            .collect();
        let recent_card = {
            let mut card = v_flex()
                .w_full()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .p_3()
                .gap_2()
                .rounded(radius)
                .border_1()
                .border_color(border)
                .bg(cx.theme().background)
                .child(
                    h_flex()
                        .w_full()
                        .flex_shrink_0()
                        .items_center()
                        .justify_between()
                        .child(div().text_sm().font_semibold().child("最近变动"))
                        .child(
                            div()
                                .id("ledger-view-all")
                                .px(px(6.))
                                .py(px(3.))
                                .rounded(px(4.))
                                .text_xs()
                                .text_color(link)
                                .cursor_pointer()
                                .hover(move |style| style.bg(hover_bg))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_ledger_history(cx)
                                }))
                                .child(format!("查看全部 ({}) →", history_entries.len())),
                        ),
                );
            if let Some(err) = history_error.clone() {
                card = card.child(div().text_xs().text_color(danger).child(err));
            } else if history_loading && history_entries.is_empty() {
                card = card.child(div().text_xs().text_color(muted).child("正在加载账户变动历史…"));
            } else if !history_loaded {
                card = card
                    .child(div().text_xs().text_color(muted).child("点击“查看全部”加载账户变动历史"));
            } else if history_entries.is_empty() {
                card = card.child(div().text_xs().text_color(muted).child("暂无账户变动记录"));
            } else {
                card = card.child(v_flex().w_full().gap_0().children(recent_rows));
            }
            card
        };
        let subview_content: AnyElement = match subview {
            LedgerSubview::Overview => {
                let mut overview = v_flex().flex_1().min_h_0().w_full().gap_3();
                if let Some(account) = account {
                    overview = overview
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_3()
                                .items_stretch()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .p_3()
                                        .gap_1()
                                        .rounded(radius)
                                        .border_1()
                                        .border_color(border)
                                        .bg(cx.theme().background)
                                        .child(div().text_xs().text_color(muted).child("可用余额"))
                                        .child(
                                            div()
                                                .text_xl()
                                                .font_semibold()
                                                .child(format_arc_units(account.balance_units)),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(format!("{} units", account.balance_units)),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .p_3()
                                        .gap_1()
                                        .rounded(radius)
                                        .border_1()
                                        .border_color(border)
                                        .bg(cx.theme().background)
                                        .child(div().text_xs().text_color(muted).child("近 60 分钟在线"))
                                        .child(
                                            div()
                                                .text_xl()
                                                .font_semibold()
                                                .child(format!("{} / 60 分钟", account.online_minutes)),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child("存储奖励需 > 50 分钟"),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .p_3()
                                        .gap_1()
                                        .rounded(radius)
                                        .border_1()
                                        .border_color(border)
                                        .bg(cx.theme().background)
                                        .child(div().text_xs().text_color(muted).child("节点身份"))
                                        .child(div().text_xl().font_semibold().child(if account.is_relay {
                                            "Relay"
                                        } else {
                                            "Peer"
                                        }))
                                        .child(div().text_xs().text_color(muted).child(
                                            if account.registered {
                                                "账本账户已注册".to_string()
                                            } else {
                                                "尚未注册（连接 relay 后自动注册）".to_string()
                                            },
                                        )),
                                ),
                        )
                        .child(
                            v_flex()
                                .w_full()
                                .flex_shrink_0()
                                .p_3()
                                .gap_2()
                                .rounded(radius)
                                .border_1()
                                .border_color(border)
                                .bg(cx.theme().background)
                                .child(div().text_sm().font_semibold().child("转账 ARC"))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .child(styled_input(&self.ledger_to, cx.theme())),
                                        )
                                        .child(
                                            div()
                                                .w(px(190.))
                                                .child(styled_input(&self.ledger_amount, cx.theme())),
                                        )
                                        .child(secondary_button(
                                            cx.theme(),
                                            "ledger-transfer",
                                            if loading { "处理中…" } else { "转账" },
                                            loading,
                                            cx.listener(|this, _, _, cx| this.request_ledger_transfer(cx)),
                                        )),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted)
                                        .child("转账会按 relay 配置销毁一定比例税费；转账关系将用于需求解锁的关联账户判定。"),
                                ),
                        );
                    if let Some(details) = details.clone() {
                        let challenge_text = match details.storage_valid_until_hour {
                            Some(valid_until) if valid_until > details.current_hour => {
                                format!("挑战有效（剩余约 {} 小时）", valid_until - details.current_hour)
                            }
                            Some(_) => "挑战已过期，节点将自动续期".to_string(),
                            None if details.storage_chunk_count > 0 => "等待首次存储挑战".to_string(),
                            None => "暂无已登记合法分片".to_string(),
                        };
                        let batch_preview = if details.import_batches.is_empty() {
                            "暂无导入锁仓批次".to_string()
                        } else {
                            let sample: Vec<String> = details
                                .import_batches
                                .iter()
                                .rev()
                                .take(2)
                                .map(|b| {
                                    let track = if b.catalog_track { "目录" } else { "需求解锁" };
                                    let status = if b.completed {
                                        "已完结".to_string()
                                    } else {
                                        format!("{}期/{}", b.periods_paid, b.audit_state)
                                    };
                                    let burned = if b.burned_units > 0 {
                                        format!("，销毁 {}", format_arc_units(b.burned_units))
                                    } else {
                                        String::new()
                                    };
                                    format!(
                                        "{}（{}，{} 本，{}，已发 {}，待解 {}{}）",
                                        truncate_display(&b.batch_id, 12),
                                        track,
                                        b.book_count,
                                        status,
                                        format_arc_units(b.paid_units),
                                        format_arc_units(b.remaining_units),
                                        burned
                                    )
                                })
                                .collect();
                            sample.join(" · ")
                        };
                        overview = overview.child(
                            v_flex()
                                .w_full()
                                .flex_shrink_0()
                                .p_3()
                                .gap_1()
                                .rounded(radius)
                                .border_1()
                                .border_color(border)
                                .bg(cx.theme().background)
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_semibold()
                                                .child("存储贡献与导入锁仓"),
                                        )
                                        .child(div().text_xs().text_color(muted).child(format!(
                                            "下载定价 {}",
                                            format_arc_units(details.download_price_units)
                                        ))),
                                )
                                .child(div().text_xs().text_color(muted).child(format!(
                                    "已验证存储：{} 个分片（{}） · {}",
                                    details.storage_chunk_count,
                                    format_size(details.storage_weight_bytes),
                                    challenge_text
                                )))
                                .child(div().text_xs().text_color(muted).child(format!(
                                    "导入解锁：进行中 {} 批（已发放 {}，待解锁 {}） · 待需求解锁非目录书籍 {} 本",
                                    details.active_vesting_batches,
                                    format_arc_units(details.vesting_paid_units),
                                    format_arc_units(details.vesting_remaining_units),
                                    details.pending_demand_books
                                )))
                                .child(div().text_xs().text_color(muted).child(batch_preview)),
                        );
                    }
                } else if !loaded && loading {
                    overview = overview.child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child("正在查询 relay 账本…"),
                    );
                } else if !has_account {
                    overview = overview.child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child("尚未查询账本，点击右上角“刷新余额”。"),
                    );
                }
                overview
                    .child(verify_card)
                    .child(recent_card)
                    .into_any_element()
            }
            LedgerSubview::History => {
                let filtered_entries: Vec<&LedgerHistoryEntryView> = history_entries
                    .iter()
                    .rev()
                    .filter(|entry| history_filter.matches(&entry.kind))
                    .collect();
                let filtered_count = filtered_entries.len();
                let history_rows: Vec<AnyElement> = filtered_entries
                    .into_iter()
                    .map(|entry| ledger_history_row(entry, muted, success, danger))
                    .collect();
                let filter_group = self.segmented_control(
                    "ledger-history-filter",
                    &[
                        ("all", "全部"),
                        ("online", "在线"),
                        ("storage", "存储"),
                        ("download", "下载"),
                        ("import", "导入"),
                        ("transfer", "转账"),
                    ],
                    history_filter.key(),
                    Self::on_history_filter_select,
                    cx,
                );
                let list_body: AnyElement = if let Some(err) = history_error.clone() {
                    div()
                        .p_3()
                        .text_xs()
                        .text_color(danger)
                        .child(err)
                        .into_any_element()
                } else if history_loading && history_entries.is_empty() {
                    div()
                        .p_3()
                        .text_xs()
                        .text_color(muted)
                        .child("正在加载账户变动历史…")
                        .into_any_element()
                } else if history_rows.is_empty() {
                    div()
                        .p_3()
                        .text_xs()
                        .text_color(muted)
                        .child(if history_entries.is_empty() {
                            "暂无账户变动记录"
                        } else {
                            "当前筛选分类下暂无记录"
                        })
                        .into_any_element()
                } else {
                    v_flex()
                        .id("ledger-history-list")
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .overflow_y_scrollbar()
                        .pl(px(12.))
                        .pr(px(16.))
                        .py(px(4.))
                        .children(history_rows)
                        .into_any_element()
                };
                let list_card = v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .rounded(radius)
                    .border_1()
                    .border_color(border)
                    .bg(cx.theme().background)
                    .child(list_body);
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .gap_3()
                    .child(
                        h_flex()
                            .w_full()
                            .flex_shrink_0()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().text_lg().font_semibold().child("账户变动历史"))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(format!(
                                                "显示 {} / 共 {} 条",
                                                filtered_count,
                                                history_entries.len()
                                            )),
                                    ),
                            )
                            .child(filter_group)
                            .child(secondary_button(
                                cx.theme(),
                                "ledger-history-refresh",
                                if history_loading { "刷新中…" } else { "刷新" },
                                history_loading,
                                cx.listener(|this, _, _, cx| this.request_ledger_history(cx)),
                            )),
                    )
                    .child(list_card)
                    .into_any_element()
            }
        };
        let mut root = v_flex()
            .flex_1()
            .min_h_0()
            .m_3()
            .p_4()
            .gap_3()
            .rounded(radius)
            .border_1()
            .border_color(border)
            .bg(cx.theme().secondary)
            .overflow_hidden()
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .items_center()
                    .gap_3()
                    .child(
                        v_flex()
                            .min_w_0()
                            .gap_1()
                            .child(div().text_xl().font_semibold().child("Arca Credit (ARC)"))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child("测试网账本 · 1 ARC = 100,000,000 units"),
                            ),
                    )
                    .child(div().flex_1())
                    .child(subview_group)
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_shrink_0()
                            .child(secondary_button(
                                cx.theme(),
                                "ledger-refresh",
                                if loading { "查询中…" } else { "刷新余额" },
                                loading,
                                cx.listener(|this, _, _, cx| this.refresh_ledger(cx)),
                            ))
                            .when(show_faucet, |el| {
                                el.child(secondary_button(
                                    cx.theme(),
                                    "ledger-faucet",
                                    "领取测试 Faucet",
                                    !can_faucet,
                                    cx.listener(|this, _, _, cx| this.request_ledger_faucet(cx)),
                                ))
                            }),
                    ),
            );
        if let Some(notice) = notice {
            root = root.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .p_2()
                    .rounded(radius)
                    .bg(cx.theme().muted)
                    .text_sm()
                    .text_color(success)
                    .child(notice),
            );
        }
        if let Some(error) = error {
            root = root.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .p_2()
                    .rounded(radius)
                    .bg(cx.theme().muted)
                    .text_sm()
                    .text_color(danger)
                    .child(format!("账本错误：{error}")),
            );
        }
        root.child(subview_content).into_any_element()
    }
}
