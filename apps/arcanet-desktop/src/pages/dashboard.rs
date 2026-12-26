//! Dashboard page rendering.

use crate::app::{DesktopApp, Page};
use crate::daemon::{bootstrap_host, redact_path, PeerView};
use crate::ledger_view::peer_id_badge;
use crate::ui::{format_size, ghost_button, primary_button, secondary_button};
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    h_flex, v_flex, ActiveTheme as _, Sizable as _, StyledExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

impl DesktopApp {
    pub(crate) fn render_dashboard(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let card_bg = cx.theme().secondary;
        let radius = cx.theme().radius_lg;
        let stats = self.dashboard.clone();
        let daemon = self.daemon.clone();
        let node_owned = self.node_owned.get();
        let node_starting = self.node_starting.get();
        let refreshing = self.refreshing;
        let mode = self.config.network.mode.to_string();
        let port = self.config.network.port;
        let data_dir = redact_path(&self.config.identity.data_dir);
        let peer_id = if daemon.peer_id.is_empty() {
            stats.peer_id.clone().unwrap_or_default()
        } else {
            daemon.peer_id.clone()
        };
        let quota_pct = if stats.quota_bytes > 0 {
            stats.vault_bytes as f64 * 100.0 / stats.quota_bytes as f64
        } else {
            0.0
        };
        let with_title = stats.books.saturating_sub(stats.missing_titles);
        let card = move |title: &'static str, value: String, sub: String| -> AnyElement {
            v_flex()
                .flex_1()
                .min_w_0()
                .p_3()
                .gap_1()
                .rounded(radius)
                .border_1()
                .border_color(border)
                .bg(card_bg)
                .child(div().text_sm().text_color(muted).child(title))
                .child(div().text_xl().font_semibold().child(value))
                .child(div().text_xs().text_color(muted).child(sub))
                .into_any_element()
        };

        let mut relay_rows: Vec<AnyElement> = Vec::new();
        let mut storage_summary: Option<AnyElement> = None;
        if !daemon.running {
            relay_rows.push(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(if node_starting {
                        "节点启动中…"
                    } else {
                        "节点未运行（点击右上角“启动节点”或先运行 arcanet-node run）"
                    })
                    .into_any_element(),
            );
            for addr in &self.config.network.bootstraps {
                relay_rows.push(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(format!("已配置 {}", bootstrap_host(addr)))
                        .into_any_element(),
                );
            }
        } else {
            if self.config.network.bootstraps.is_empty() {
                relay_rows.push(
                    div()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child("未配置引导节点（network.bootstraps），无法发现其他节点")
                        .into_any_element(),
                );
            }
            let mut listed_relays: Vec<String> = Vec::new();
            // Configured relay/bootstrap nodes first, in config order.
            for addr in &self.config.network.bootstraps {
                let pid = addr.rsplit("/p2p/").next().unwrap_or("").to_string();
                let host = bootstrap_host(addr);
                if let Some(peer) = daemon
                    .connected_peers
                    .iter()
                    .find(|p| p.is_relay && p.peer_id == pid)
                {
                    listed_relays.push(pid);
                    let rtt = peer
                        .rtt_ms
                        .map(|ms| format!(" · {ms} ms"))
                        .unwrap_or_default();
                    relay_rows.push(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().success)
                                    .child("● 在线"),
                            )
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_sm()
                                            .line_height(relative(1.0))
                                            .pb(px(1.))
                                            .child(format!("中继 {host} ·")),
                                    )
                                    .child(peer_id_badge(&peer.peer_id, muted, cx.theme().link))
                                    .when(!rtt.is_empty(), |el| {
                                        el.child(div().text_xs().text_color(muted).child(rtt))
                                    }),
                            )
                            .into_any_element(),
                    );
                } else {
                    relay_rows.push(
                        div()
                            .text_sm()
                            .text_color(cx.theme().danger)
                            .child(format!("○ 未连接 {host}"))
                            .into_any_element(),
                    );
                }
            }
            // Any connected relay not listed in bootstraps.
            for peer in daemon.connected_peers.iter().filter(|p| p.is_relay) {
                if listed_relays.contains(&peer.peer_id) {
                    continue;
                }
                let rtt = peer
                    .rtt_ms
                    .map(|ms| format!(" · {ms} ms"))
                    .unwrap_or_default();
                relay_rows.push(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().success)
                                .child("● 在线"),
                        )
                        .child(
                            h_flex()
                                .min_w_0()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .text_sm()
                                        .line_height(relative(1.0))
                                        .pb(px(1.))
                                        .child("中继 relay ·"),
                                )
                                .child(peer_id_badge(&peer.peer_id, muted, cx.theme().link))
                                .when(!rtt.is_empty(), |el| {
                                    el.child(div().text_xs().text_color(muted).child(rtt))
                                }),
                        )
                        .into_any_element(),
                );
            }
            // Ordinary peers sorted by RTT ascending.
            let mut peers: Vec<&PeerView> = daemon
                .connected_peers
                .iter()
                .filter(|p| !p.is_relay)
                .collect();
            peers.sort_by_key(|p| (p.rtt_ms.unwrap_or(u64::MAX), p.peer_id.clone()));
            for peer in peers {
                let rtt = peer
                    .rtt_ms
                    .map(|ms| format!(" · {ms} ms"))
                    .unwrap_or_default();
                relay_rows.push(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().success)
                                .child("● 在线"),
                        )
                        .child(
                            h_flex()
                                .min_w_0()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .text_sm()
                                        .line_height(relative(1.0))
                                        .pb(px(1.))
                                        .child("普通 peer"),
                                )
                                .child(peer_id_badge(&peer.peer_id, muted, cx.theme().link))
                                .when(!rtt.is_empty(), |el| {
                                    el.child(div().text_xs().text_color(muted).child(rtt))
                                })
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .line_height(relative(1.0))
                                        .text_color(if peer.via_relay {
                                            cx.theme().link
                                        } else {
                                            cx.theme().success
                                        })
                                        .child(if peer.via_relay {
                                            "[RELAY]"
                                        } else {
                                            "[DIRECT]"
                                        }),
                                ),
                        )
                        .into_any_element(),
                );
            }
            let storage_nodes = 1 + daemon.online_peers;
            storage_summary = Some(
                div()
                    .text_xs()
                    .text_color(if storage_nodes >= 4 {
                        cx.theme().success
                    } else {
                        muted
                    })
                    .child(format!(
                        "存储节点（含本机）：{storage_nodes} / 4；中继不存储书籍数据"
                    ))
                    .into_any_element(),
            );
        }
        let online_total = daemon.online_relays + daemon.online_peers;
        let node_summary = if daemon.running {
            format!(
                "在线 {online_total} 个（中继 {} · 普通 peer {}）",
                daemon.online_relays, daemon.online_peers
            )
        } else {
            format!("已配置 {} 个", self.config.network.bootstraps.len())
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
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_xl().font_semibold().child("Dashboard"))
                    .child(secondary_button(
                        cx.theme(),
                        "dashboard-refresh",
                        if refreshing || node_starting {
                            "刷新中…"
                        } else if daemon.running {
                            "刷新状态"
                        } else {
                            "启动节点"
                        },
                        refreshing || node_starting,
                        cx.listener(|this, _, _, cx| this.refresh_node_now(cx)),
                    )),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_stretch()
                    .child(card(
                        "本地书目",
                        format!("{} 本", stats.books),
                        format!("原始总大小 {}", format_size(stats.total_size)),
                    ))
                    .child(card(
                        "Vault 存储",
                        format!("{} 分片", stats.vault_chunks),
                        format!(
                            "{} / {} ({:.1}%)",
                            format_size(stats.vault_bytes),
                            format_size(stats.quota_bytes),
                            quota_pct
                        ),
                    ))
                    .child(card(
                        "元数据完整度",
                        format!("{with_title} / {} 有书名", stats.books),
                        format!(
                            "读秀 SS {} · 有 MD5 {} · 缺书名 {}",
                            stats.duxiu_count, stats.md5_count, stats.missing_titles
                        ),
                    ))
                    .child(card(
                        "加密 Manifest",
                        format!("{} 个", stats.manifest_blobs),
                        "本地 manifest_blobs 缓存".to_string(),
                    )),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .p_3()
                            .gap_2()
                            .rounded(radius)
                            .border_1()
                            .border_color(border)
                            .bg(card_bg)
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(div().text_sm().text_color(muted).child("节点身份"))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(if daemon.running {
                                                cx.theme().success
                                            } else {
                                                cx.theme().danger
                                            })
                                            .child(if daemon.running {
                                                if node_owned {
                                                    "● 运行中（GUI 托管）"
                                                } else {
                                                    "● 运行中（附着 CLI 节点）"
                                                }
                                            } else if node_starting {
                                                "启动中…"
                                            } else {
                                                "○ 未运行"
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div().text_sm().child(format!("模式 {mode} · 端口 {port}")),
                                    )
                                    .child(if peer_id.is_empty() {
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child("PeerId 未生成（尚无 identity.key）")
                                            .into_any_element()
                                    } else {
                                        h_flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                div().text_xs().text_color(muted).child("PeerId"),
                                            )
                                            .child(peer_id_badge(&peer_id, muted, cx.theme().link))
                                            .into_any_element()
                                    }),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(ghost_button(
                                        cx.theme(),
                                        "copy-peer-id",
                                        "复制 PeerId",
                                        peer_id.is_empty(),
                                        cx.listener(|this, _, _, cx| {
                                            let id = if !this.daemon.peer_id.is_empty() {
                                                Some(this.daemon.peer_id.clone())
                                            } else {
                                                this.dashboard.peer_id.clone()
                                            };
                                            if let Some(id) = id {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    id.clone(),
                                                ));
                                                this.append_log(&format!("已复制 PeerId: {id}"));
                                                cx.notify();
                                            }
                                        }),
                                    ))
                                    .when(!daemon.running, |el| {
                                        el.child(primary_button(
                                            cx.theme(),
                                            "start-node",
                                            if node_starting {
                                                "启动中…"
                                            } else {
                                                "启动节点"
                                            },
                                            node_starting,
                                            cx.listener(|this, _, _, cx| {
                                                this.ensure_node_started(cx)
                                            }),
                                        ))
                                    })
                                    .when(daemon.running && node_owned, |el| {
                                        el.child(
                                            Button::new("stop-node")
                                                .label("停止节点")
                                                .small()
                                                .danger()
                                                .line_height(relative(1.0))
                                                .pb(px(1.))
                                                .on_click(
                                                    cx.listener(|this, _, _, cx| {
                                                        this.stop_node(cx)
                                                    }),
                                                ),
                                        )
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(format!("数据目录 {data_dir}")),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .p_3()
                            .gap_2()
                            .rounded(radius)
                            .border_1()
                            .border_color(border)
                            .bg(card_bg)
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(muted)
                                            .line_height(relative(1.0))
                                            .pb(px(1.))
                                            .child("引导 / 中继节点"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .line_height(relative(1.0))
                                            .child(node_summary),
                                    ),
                            )
                            .child(if relay_rows.is_empty() {
                                div()
                                    .text_sm()
                                    .text_color(muted)
                                    .child("暂无节点")
                                    .into_any_element()
                            } else {
                                v_flex()
                                    .id("dashboard-node-list")
                                    .w_full()
                                    .max_h(px(180.))
                                    .overflow_y_scroll()
                                    .gap(px(4.))
                                    .children(relay_rows)
                                    .into_any_element()
                            })
                            .when_some(storage_summary, |el, summary| el.child(summary)),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(secondary_button(
                        cx.theme(),
                        "dash-download",
                        "获取 / 下载",
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.page = Page::Download;
                            cx.notify();
                        }),
                    ))
                    .child(secondary_button(
                        cx.theme(),
                        "dash-upload",
                        "上传 / 分享",
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.page = Page::Upload;
                            cx.notify();
                        }),
                    ))
                    .child(secondary_button(
                        cx.theme(),
                        "dash-library",
                        "本地书目",
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.page = Page::Library;
                            cx.notify();
                        }),
                    ))
                    .child(secondary_button(
                        cx.theme(),
                        "dash-settings",
                        "设置",
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.page = Page::Settings;
                            cx.notify();
                        }),
                    ))
                    .child(secondary_button(
                        cx.theme(),
                        "dash-diagnostics",
                        "诊断",
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.page = Page::Diagnostics;
                            cx.notify();
                        }),
                    )),
            )
            .into_any_element()
    }
}
