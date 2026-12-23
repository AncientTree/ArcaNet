//! Fixed-point ARC units and formatting.

/// 1 ARC = 100,000,000 units (8 decimal places).
pub const UNITS_PER_ARC: u64 = 100_000_000;

/// 1000 MB as defined by the phase-0 economics (decimal 1000 MB).
pub const BYTES_PER_1000_MB: u64 = 1_000_000_000;

pub fn percent_u64(amount: u64, percent: u64) -> u64 {
    ((amount as u128 * percent as u128) / 100) as u64
}

pub fn format_arc(units: u64) -> String {
    let whole = units / UNITS_PER_ARC;
    let frac = units % UNITS_PER_ARC;
    if frac == 0 {
        return format!("{whole} ARC");
    }
    let mut frac_text = format!("{frac:08}");
    while frac_text.ends_with('0') {
        frac_text.pop();
    }
    format!("{whole}.{frac_text} ARC")
}
