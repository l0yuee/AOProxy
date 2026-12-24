//! 流量、时长与时刻的显示格式，日志与界面共用。

pub fn format_bytes(n: u64) -> String {
    const KB: f64 = 1024.0;
    let n = n as f64;
    if n < KB {
        format!("{n}B")
    } else if n < KB * KB {
        format!("{:.1}KB", n / KB)
    } else if n < KB * KB * KB {
        format!("{:.1}MB", n / KB / KB)
    } else {
        format!("{:.2}GB", n / KB / KB / KB)
    }
}

pub fn format_duration(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    match secs {
        0 => format!("{}ms", d.as_millis()),
        1..60 => format!("{:.1}s", d.as_secs_f64()),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs / 60 % 60),
    }
}

/// 此刻的本地时间，`HH:MM:SS`。取不到本地时区时用 UTC。
pub(crate) fn clock_now() -> String {
    let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    format!("{:02}:{:02}:{:02}", now.hour(), now.minute(), now.second())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_helpers() {
        assert_eq!(format_bytes(512), "512B");
        assert_eq!(format_bytes(2048), "2.0KB");
        assert_eq!(format_duration(std::time::Duration::from_millis(250)), "250ms");
        assert_eq!(format_duration(std::time::Duration::from_millis(1500)), "1.5s");
    }

    // ── format_bytes 边界值 ──────────────────────────────────

    #[test]
    fn format_bytes_zero() {
        assert_eq!(format_bytes(0), "0B");
    }

    #[test]
    fn format_bytes_just_below_kb() {
        assert_eq!(format_bytes(1023), "1023B");
    }

    #[test]
    fn format_bytes_exactly_1kb() {
        // 1024 正好跨越阈值，进入 KB 段
        assert_eq!(format_bytes(1024), "1.0KB");
    }

    #[test]
    fn format_bytes_just_below_mb() {
        // 1 MB - 1 byte 仍显示 KB
        let just_under = 1024 * 1024 - 1;
        assert!(format_bytes(just_under).ends_with("KB"),
            "expected KB suffix, got {}", format_bytes(just_under));
    }

    #[test]
    fn format_bytes_exactly_1mb() {
        assert_eq!(format_bytes(1024 * 1024), "1.0MB");
    }

    #[test]
    fn format_bytes_gigabytes() {
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024 / 2), "1.50GB");
    }

    #[test]
    fn format_bytes_large_value() {
        // 10.5 MB
        assert_eq!(format_bytes(10 * 1024 * 1024 + 512 * 1024), "10.5MB");
    }

    // ── format_duration 边界值 ───────────────────────────────

    #[test]
    fn format_duration_zero() {
        assert_eq!(format_duration(std::time::Duration::from_millis(0)), "0ms");
    }

    #[test]
    fn format_duration_just_below_1s() {
        assert_eq!(format_duration(std::time::Duration::from_millis(999)), "999ms");
    }

    #[test]
    fn format_duration_exactly_1s() {
        assert_eq!(format_duration(std::time::Duration::from_millis(1000)), "1.0s");
    }

    #[test]
    fn format_duration_large() {
        assert_eq!(format_duration(std::time::Duration::from_millis(12500)), "12.5s");
        assert_eq!(format_duration(std::time::Duration::from_millis(59_999)), "60.0s");
        assert_eq!(format_duration(std::time::Duration::from_secs(61)), "1m01s");
        assert_eq!(format_duration(std::time::Duration::from_secs(7265)), "2h01m");
    }
}
