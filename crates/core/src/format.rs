//! 流量与时长的显示格式，日志与界面共用。

pub fn format_bytes(n: u64) -> String {
    if n < 1024 {
        format!("{n}B")
    } else if n < 1024 * 1024 {
        format!("{:.1}KB", n as f64 / 1024.0)
    } else {
        format!("{:.1}MB", n as f64 / 1024.0 / 1024.0)
    }
}

pub fn format_duration(d: std::time::Duration) -> String {
    let ms = d.as_millis();
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", d.as_secs_f64())
    }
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
    }
}
