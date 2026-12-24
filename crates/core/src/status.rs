//! 运行期流量统计。
//!
//! 每条规则持有一个 [`Stats`] 实例；所有计数器均为原子类型，可无锁地从多个
//! tokio 任务并发更新。[`StatsSnapshot`] 是某时刻的只读快照，适合 GUI 渲染。

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use parking_lot::Mutex;

use crate::engine::counter::ByteCounters;

/// 单条规则的运行期统计计数器。
#[derive(Debug, Default)]
pub struct Stats {
    /// 当前活跃连接数；正常情况 ≥ 0，调试时可能短暂为负。
    active: AtomicI64,
    /// 自启动以来累计建立的连接总数。
    total: AtomicU64,
    /// 上下行字节数。各条连接的计数流直接写进来，长连接传输期间数字也在走。
    bytes: ByteCounters,
    /// 累计连接级错误次数。
    errors: AtomicU64,
    /// 认证失败次数（Basic / SOCKS5 用户名密码 / 路径令牌均计入）。
    auth_failures: AtomicU64,
    /// 最近一次转发失败。日志可能没开，界面仍要说得出「错误 3」是什么错。
    last_failure: Mutex<Option<Failure>>,
}

/// 一次转发失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// 发生的时刻，本地时间 `HH:MM:SS`。
    pub time: String,
    /// 面向用户的原因（按当时的界面语言）。
    pub reason: String,
}

/// [`Stats`] 的只读快照，可安全 `Clone` 与跨线程传递。
#[derive(Debug, Clone, Default)]
pub struct StatsSnapshot {
    pub active: i64,
    pub total: u64,
    pub bytes_up: u64,
    pub bytes_down: u64,
    pub errors: u64,
    pub auth_failures: u64,
    pub last_failure: Option<Failure>,
}

impl Stats {
    /// 构造全零统计器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 新连接建立时调用。
    pub fn conn_open(&self) {
        self.active.fetch_add(1, Ordering::Relaxed);
        self.total.fetch_add(1, Ordering::Relaxed);
    }

    /// 连接关闭时调用，每条连接恰好一次。
    pub fn conn_close(&self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
    }

    /// 流量计数器，交给入站连接的计数流。
    pub(crate) fn byte_counters(&self) -> ByteCounters {
        self.bytes.clone()
    }

    /// 记录一次连接级错误。
    pub fn error(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }

    /// 记录一次转发失败，连同原因。
    pub(crate) fn record_failure(&self, reason: String) {
        self.error();
        *self.last_failure.lock() = Some(Failure {
            time: crate::format::clock_now(),
            reason,
        });
    }

    /// 规则重新启动后，上一次运行的失败原因不再说明问题。
    pub(crate) fn clear_failure(&self) {
        *self.last_failure.lock() = None;
    }

    /// 记录一次认证失败。
    pub fn auth_fail(&self) {
        self.auth_failures.fetch_add(1, Ordering::Relaxed);
    }

    /// 取当前快照（全部字段使用 Relaxed 读，适合展示，不保证强一致性）。
    pub fn snapshot(&self) -> StatsSnapshot {
        let (bytes_up, bytes_down) = self.bytes.get();
        StatsSnapshot {
            active: self.active.load(Ordering::Relaxed),
            total: self.total.load(Ordering::Relaxed),
            bytes_up,
            bytes_down,
            errors: self.errors.load(Ordering::Relaxed),
            auth_failures: self.auth_failures.load(Ordering::Relaxed),
            last_failure: self.last_failure.lock().clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_stats_all_zero() {
        let s = Stats::new();
        let snap = s.snapshot();
        assert_eq!(snap.active, 0);
        assert_eq!(snap.total, 0);
        assert_eq!(snap.bytes_up, 0);
        assert_eq!(snap.bytes_down, 0);
        assert_eq!(snap.errors, 0);
        assert_eq!(snap.auth_failures, 0);
    }

    #[test]
    fn conn_open_increments_active_and_total() {
        let s = Stats::new();
        s.conn_open();
        let snap = s.snapshot();
        assert_eq!(snap.active, 1);
        assert_eq!(snap.total, 1);
        assert_eq!(snap.bytes_up, 0);
    }

    #[test]
    fn auth_fail_increments_counter() {
        let s = Stats::new();
        s.auth_fail();
        s.auth_fail();
        assert_eq!(s.snapshot().auth_failures, 2);
    }

    #[test]
    fn error_increments_counter() {
        let s = Stats::new();
        s.error();
        assert_eq!(s.snapshot().errors, 1);
    }

    #[test]
    fn multiple_conns_snapshot_consistent() {
        let s = Stats::new();
        s.conn_open();
        s.conn_open();
        s.conn_open();
        s.conn_close();
        let snap = s.snapshot();
        assert_eq!(snap.active, 2);
        assert_eq!(snap.total, 3);
    }
}
