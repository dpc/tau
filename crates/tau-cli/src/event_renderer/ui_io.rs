//! Status bar presentation of UI↔harness socket throughput.

/// The status bar and diagnostic logger share the medium traffic threshold.
pub(crate) const UI_IO_MEDIUM_BYTES_PER_SEC: u64 = 10 * 1024;
const UI_IO_HIGH_BYTES_PER_SEC: u64 = 100 * 1024;

/// Rolling UI↔harness socket throughput maxima for one terminal UI.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct UiIoStats {
    /// Maximum bytes per second sent from this UI to the harness.
    pub(crate) uplink_max_bytes_per_sec: u64,
    /// Maximum bytes per second received by this UI from the harness.
    pub(crate) downlink_max_bytes_per_sec: u64,
}

/// Color the status chip by the busier direction.
pub(super) fn ui_io_status_style(stats: UiIoStats) -> &'static str {
    use tau_themes::names;

    let max_bytes_per_sec = stats
        .uplink_max_bytes_per_sec
        .max(stats.downlink_max_bytes_per_sec);
    if max_bytes_per_sec < UI_IO_MEDIUM_BYTES_PER_SEC {
        names::STATUS_UI_IO_LOW
    } else if max_bytes_per_sec < UI_IO_HIGH_BYTES_PER_SEC {
        names::STATUS_UI_IO_MEDIUM
    } else {
        names::STATUS_UI_IO_HIGH
    }
}

/// Format one rate with compact binary unit suffixes.
pub(super) fn format_ui_io_rate(bytes_per_sec: u64) -> String {
    if bytes_per_sec == 0 {
        return "0".to_owned();
    }
    if bytes_per_sec < 1024 {
        return format!("{bytes_per_sec}B");
    }
    if bytes_per_sec < 1024 * 1024 {
        return format_ui_io_scaled_rate(bytes_per_sec, 1024, "K");
    }
    format_ui_io_scaled_rate(bytes_per_sec, 1024 * 1024, "M")
}

fn format_ui_io_scaled_rate(bytes_per_sec: u64, divisor: u64, suffix: &str) -> String {
    let whole = bytes_per_sec / divisor;
    let tenth = bytes_per_sec % divisor * 10 / divisor;
    if whole < 10 && tenth != 0 {
        format!("{whole}.{tenth}{suffix}")
    } else {
        format!("{whole}{suffix}")
    }
}
