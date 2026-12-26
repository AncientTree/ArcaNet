//! Arca Credit (ARC) view models, formatting, timestamp helpers, and history rows.

use gpui_kit::component::{h_flex, v_flex, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

#[derive(Clone, Default)]
pub(crate) struct LedgerAccountView {
    pub(crate) registered: bool,
    pub(crate) is_relay: bool,
    pub(crate) balance_units: u64,
    pub(crate) online_minutes: u64,
    pub(crate) checkpoint_hash: String,
    pub(crate) faucet_claimed: bool,
}

#[derive(Clone, Default)]
pub(crate) struct LedgerCheckpointView {
    pub(crate) network_id: String,
    pub(crate) genesis_hash: String,
    pub(crate) seq: u64,
    pub(crate) hash: String,
    pub(crate) relay: String,
    pub(crate) signature_verified: bool,
}

#[derive(Clone, Default)]
pub(crate) struct LedgerHistoryEntryView {
    pub(crate) kind: String,
    pub(crate) delta_units: i64,
    pub(crate) balance_after_units: u64,
    pub(crate) detail: String,
    pub(crate) timestamp_unix: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum LedgerSubview {
    #[default]
    Overview,
    History,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum LedgerHistoryFilter {
    #[default]
    All,
    Online,
    Storage,
    Download,
    Import,
    Transfer,
}

impl LedgerHistoryFilter {
    pub(crate) fn from_key(key: &str) -> Self {
        match key {
            "online" => Self::Online,
            "storage" => Self::Storage,
            "download" => Self::Download,
            "import" => Self::Import,
            "transfer" => Self::Transfer,
            _ => Self::All,
        }
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Online => "online",
            Self::Storage => "storage",
            Self::Download => "download",
            Self::Import => "import",
            Self::Transfer => "transfer",
        }
    }

    pub(crate) fn matches(self, kind: &str) -> bool {
        match self {
            Self::All => true,
            Self::Online => kind == "online_lottery" || kind == "online_reward" || kind == "faucet",
            Self::Storage => kind == "storage_reward",
            Self::Download => kind.starts_with("download_"),
            Self::Import => kind.starts_with("import_"),
            Self::Transfer => kind.starts_with("transfer_"),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct ImportBatchView {
    pub(crate) batch_id: String,
    pub(crate) book_count: u64,
    pub(crate) catalog_track: bool,
    pub(crate) paid_units: u64,
    pub(crate) remaining_units: u64,
    pub(crate) burned_units: u64,
    pub(crate) periods_paid: u32,
    pub(crate) completed: bool,
    pub(crate) audit_state: String,
}

#[derive(Clone, Default)]
pub(crate) struct LedgerDetailsView {
    pub(crate) download_price_units: u64,
    pub(crate) storage_weight_bytes: u64,
    pub(crate) storage_chunk_count: usize,
    pub(crate) storage_valid_until_hour: Option<u64>,
    pub(crate) current_hour: u64,
    pub(crate) active_vesting_batches: usize,
    pub(crate) vesting_remaining_units: u64,
    pub(crate) vesting_paid_units: u64,
    pub(crate) import_batches: Vec<ImportBatchView>,
    pub(crate) pending_demand_books: usize,
}

#[derive(Clone, Default)]
pub(crate) struct DownloadQuoteView {
    pub(crate) loading: bool,
    pub(crate) loaded: bool,
    pub(crate) enabled: bool,
    pub(crate) registered: bool,
    pub(crate) balance_units: u64,
    pub(crate) price_units: u64,
    pub(crate) affordable: bool,
    pub(crate) error: Option<String>,
}

#[derive(Clone, Default)]
pub(crate) struct LedgerView {
    pub(crate) loading: bool,
    pub(crate) loaded: bool,
    pub(crate) error: Option<String>,
    pub(crate) notice: Option<String>,
    pub(crate) account: Option<LedgerAccountView>,
    pub(crate) checkpoint: Option<LedgerCheckpointView>,
    pub(crate) details: Option<LedgerDetailsView>,
    pub(crate) history_loading: bool,
    pub(crate) history_loaded: bool,
    pub(crate) history_error: Option<String>,
    pub(crate) history_entries: Vec<LedgerHistoryEntryView>,
    pub(crate) history_filter: LedgerHistoryFilter,
    pub(crate) subview: LedgerSubview,
    pub(crate) checkpoint_expanded: bool,
}

/// Format integer ledger units (1 ARC = 100,000,000 units) without floats.
pub(crate) fn format_arc_units(units: u64) -> String {
    const UNITS_PER_ARC: u64 = 100_000_000;
    let whole = units / UNITS_PER_ARC;
    let frac = units % UNITS_PER_ARC;
    if frac == 0 {
        return format!("{whole} ARC");
    }
    let mut digits = format!("{frac:08}");
    while digits.ends_with('0') {
        digits.pop();
    }
    format!("{whole}.{digits} ARC")
}

pub(crate) fn parse_arc_amount(input: &str) -> Result<u64, String> {
    const UNITS_PER_ARC: u64 = 100_000_000;
    let text = input.trim();
    if text.is_empty() {
        return Err("请输入转账金额".into());
    }
    let (whole, frac) = text.split_once('.').unwrap_or((text, ""));
    if (whole.is_empty() && frac.is_empty())
        || !whole.chars().all(|c| c.is_ascii_digit())
        || !frac.chars().all(|c| c.is_ascii_digit())
        || frac.len() > 8
    {
        return Err("金额格式无效（应为非负十进制数，最多 8 位小数）".into());
    }
    let whole_units: u64 = if whole.is_empty() {
        0
    } else {
        whole.parse::<u64>().map_err(|_| "金额过大".to_string())?
    };
    let mut frac_digits = frac.to_string();
    while frac_digits.len() < 8 {
        frac_digits.push('0');
    }
    let frac_units: u64 = frac_digits
        .parse::<u64>()
        .map_err(|_| "金额格式无效".to_string())?;
    whole_units
        .checked_mul(UNITS_PER_ARC)
        .and_then(|units| units.checked_add(frac_units))
        .ok_or_else(|| "金额过大".to_string())
}

pub(crate) fn format_signed_arc_units(delta: i64) -> String {
    if delta == 0 {
        return "0 ARC".to_string();
    }
    let abs = delta.unsigned_abs();
    if delta < 0 {
        format!("-{}", format_arc_units(abs))
    } else {
        format!("+{}", format_arc_units(abs))
    }
}

pub(crate) fn format_history_detail(detail: &serde_json::Value) -> String {
    let Some(map) = detail.as_object() else {
        return String::new();
    };
    map.iter()
        .map(|(key, value)| match value {
            serde_json::Value::String(text) => format!("{key}={text}"),
            other => format!("{key}={other}"),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn ledger_event_label(kind: &str) -> &str {
    match kind {
        "faucet" => "测试网初始发放",
        "online_lottery" => "在线奖励",
        "storage_reward" => "存储奖励",
        "transfer_in" => "转账转入",
        "transfer_out" => "转账转出",
        "download_escrow" => "下载托管冻结",
        "download_provider" => "下载分成（提供分片）",
        "download_random_peer" => "下载网络奖励（在线节点）",
        "download_random_relay" => "下载中继奖励",
        "download_refund" => "下载退款",
        "import_immediate" => "导入即时奖励",
        "import_unlock" => "导入解锁奖励",
        "import_vesting" => "导入分期奖励",
        other => other,
    }
}

/// Convert Unix seconds to UTC civil date/time parts (year, month, day, hour, minute, second).
pub(crate) fn unix_to_utc_parts(unix: u64) -> (u32, u32, u32, u32, u32, u32) {
    let unix = unix.min(i64::MAX as u64) as i64;
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400) as u32;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (mp + if mp < 10 { 3 } else { -9 }) as u32;
    if month <= 2 {
        year += 1;
    }
    (
        year as u32,
        month,
        day,
        secs / 3_600,
        (secs % 3_600) / 60,
        secs % 60,
    )
}

pub(crate) fn format_utc_timestamp(unix: u64) -> String {
    let (year, month, day, hour, minute, second) = unix_to_utc_parts(unix);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

#[cfg(windows)]
pub(crate) fn format_local_timestamp(unix: u64) -> String {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::Time::SystemTimeToTzSpecificLocalTime;
    let (year, month, day, hour, minute, second) = unix_to_utc_parts(unix);
    let utc = SYSTEMTIME {
        wYear: year as u16,
        wMonth: month as u16,
        wDayOfWeek: 0,
        wDay: day as u16,
        wHour: hour as u16,
        wMinute: minute as u16,
        wSecond: second as u16,
        wMilliseconds: 0,
    };
    let mut local = SYSTEMTIME::default();
    let ok = unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) };
    if ok != 0 {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond
        )
    } else {
        format_utc_timestamp(unix)
    }
}

#[cfg(unix)]
pub(crate) fn format_local_timestamp(unix: u64) -> String {
    let time = unix.min(i64::MAX as u64) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&time, &mut tm).is_null() };
    if ok {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    } else {
        format_utc_timestamp(unix)
    }
}

#[cfg(not(any(windows, unix)))]
pub(crate) fn format_local_timestamp(unix: u64) -> String {
    format_utc_timestamp(unix)
}

pub(crate) fn ledger_history_row(
    entry: &LedgerHistoryEntryView,
    muted: Hsla,
    success: Hsla,
    danger: Hsla,
) -> AnyElement {
    let amount_color = if entry.delta_units >= 0 {
        success
    } else {
        danger
    };
    let time_text = if entry.timestamp_unix > 0 {
        format_local_timestamp(entry.timestamp_unix)
    } else {
        String::new()
    };
    h_flex()
        .w_full()
        .flex_shrink_0()
        .gap_2()
        .items_start()
        .py(px(5.))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .text_xs()
                                .font_medium()
                                .child(ledger_event_label(&entry.kind).to_string()),
                        )
                        .when(!time_text.is_empty(), |el| {
                            el.child(div().text_xs().text_color(muted).child(time_text))
                        }),
                )
                .when(!entry.detail.is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .truncate()
                            .child(entry.detail.clone()),
                    )
                }),
        )
        .child(
            v_flex()
                .w(px(190.))
                .flex_shrink_0()
                .items_end()
                .child(
                    div()
                        .text_xs()
                        .text_color(amount_color)
                        .child(format_signed_arc_units(entry.delta_units)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(format!("余额 {}", format_arc_units(entry.balance_after_units))),
                ),
        )
        .into_any_element()
}

pub(crate) fn peer_id_display_parts(id: &str) -> (String, String) {
    if id.len() <= 16 {
        return (id.to_string(), String::new());
    }
    (format!("{}…", &id[..6]), id[id.len() - 8..].to_string())
}

pub(crate) fn peer_id_badge(id: &str, base: Hsla, highlight: Hsla) -> AnyElement {
    let (prefix, tail) = peer_id_display_parts(id);
    h_flex()
        .items_center()
        .gap_0()
        .text_xs()
        .text_color(base)
        .child(div().child(prefix))
        .child(div().text_color(highlight).font_semibold().child(tail))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::LedgerHistoryFilter;

    #[test]
    fn history_filter_matches_online_lottery_and_all_categories() {
        assert!(LedgerHistoryFilter::Online.matches("online_lottery"));
        assert!(LedgerHistoryFilter::Online.matches("faucet"));
        assert!(!LedgerHistoryFilter::Online.matches("storage_reward"));

        assert!(LedgerHistoryFilter::Storage.matches("storage_reward"));
        assert!(LedgerHistoryFilter::Download.matches("download_escrow"));
        assert!(LedgerHistoryFilter::Import.matches("import_immediate"));
        assert!(LedgerHistoryFilter::Import.matches("import_unlock"));
        assert!(LedgerHistoryFilter::Transfer.matches("transfer_in"));
    }
}
