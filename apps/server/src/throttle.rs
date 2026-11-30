//! 登录失败退避：按「用户名 + 客户端 IP」计数，连续失败达阈值后锁定一段时间，
//! 锁定时长随失败次数指数翻倍并封顶；窗口过后自动恢复，成功登录清零。
//!
//! 状态只在进程内存（与服务端无数据库、单进程 + 数据目录的形态一致）：重启后计数与锁定全部清空，
//! 不持久化、不跨实例共享。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};

use crate::state::lock_recover;

/// 连续失败达到该次数后进入锁定。
const MAX_FAILURES: u32 = 5;
/// 首次锁定时长（秒）；之后每次再失败翻倍。
const BASE_BACKOFF_SECS: i64 = 30;
/// 锁定时长上限（秒）。
const MAX_BACKOFF_SECS: i64 = 300;
/// 表内条目上限：超出时先摘除已解锁条目，防长期运行无界增长。
const MAX_ENTRIES: usize = 1024;

// 测试用覆盖：进程内全局，0 = 走默认值。集成测试经 `set_backoff_override` 调小以低成本验证退避与恢复。
static THRESHOLD_OVERRIDE: AtomicU32 = AtomicU32::new(0);
static BASE_OVERRIDE: AtomicI64 = AtomicI64::new(0);

/// 测试用：临时覆盖失败阈值与首次锁定时长（传 None 恢复默认）。
pub fn set_backoff_override(threshold: Option<u32>, base_secs: Option<i64>) {
    THRESHOLD_OVERRIDE.store(threshold.unwrap_or(0), Ordering::SeqCst);
    BASE_OVERRIDE.store(base_secs.unwrap_or(0), Ordering::SeqCst);
}

fn threshold() -> u32 {
    let v = THRESHOLD_OVERRIDE.load(Ordering::SeqCst);
    if v == 0 { MAX_FAILURES } else { v }
}

fn base_backoff_secs() -> i64 {
    let v = BASE_OVERRIDE.load(Ordering::SeqCst);
    if v == 0 { BASE_BACKOFF_SECS } else { v }
}

#[derive(Default)]
struct Entry {
    failures: u32,
    /// 已进入锁定的次数：决定本次锁定时长在指数曲线上的档位。
    level: u32,
    locked_until: i64,
}

/// 登录退避表（进程内，随 `ServerState` 克隆句柄共享）。
#[derive(Default, Clone)]
pub(crate) struct LoginThrottle {
    map: Arc<Mutex<HashMap<String, Entry>>>,
}

impl LoginThrottle {
    pub(crate) fn new() -> Self {
        Self { map: Arc::new(Mutex::new(HashMap::new())) }
    }

    /// 退避键 = 用户名 + 客户端 IP（不含端口：同一客户端的临时端口各不相同，按 IP 聚合）。
    pub(crate) fn key(username: &str, remote: SocketAddr) -> String {
        format!("{}|{username}", remote.ip())
    }

    /// 当前仍在锁定中时返回剩余秒数（至少 1）；已过窗口或未锁定返回 None。
    pub(crate) fn retry_after(&self, key: &str, now: i64) -> Option<i64> {
        let map = lock_recover(&self.map);
        let entry = map.get(key)?;
        if entry.locked_until > now {
            Some((entry.locked_until - now).max(1))
        } else {
            None
        }
    }

    /// 记一次失败；返回当前剩余锁定秒数（未锁定为 0）。窗口已过的旧条目先复位再计数。
    pub(crate) fn record_failure(&self, key: String, now: i64) -> i64 {
        let mut map = lock_recover(&self.map);
        let entry = map.entry(key).or_default();
        if entry.locked_until > 0 && now >= entry.locked_until {
            // 窗口已过：失败计数复位可再试一轮；档位保留，重复冒犯按更高一档起退避，成功登录才清零
            entry.failures = 0;
            entry.locked_until = 0;
        }
        entry.failures += 1;
        if entry.failures < threshold() {
            return 0;
        }
        entry.level += 1;
        let shift = entry.level.saturating_sub(1).min(20);
        let wait = (base_backoff_secs() << shift).min(MAX_BACKOFF_SECS);
        entry.locked_until = now + wait;
        self.prune(&mut map, now);
        wait
    }

    /// 成功登录：清除该键的失败计数与锁定。
    pub(crate) fn record_success(&self, key: &str) {
        lock_recover(&self.map).remove(key);
    }

    /// 表满时摘除已解锁条目；仍超限则清空全部未锁定条目。
    fn prune(&self, map: &mut HashMap<String, Entry>, now: i64) {
        if map.len() <= MAX_ENTRIES {
            return;
        }
        map.retain(|_, e| e.locked_until > now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs() -> i64 { 1_700_000_000 }

    #[test]
    fn locks_after_threshold_and_recovers_after_window() {
        let t = LoginThrottle::new();
        let key = "127.0.0.1|alice".to_string();
        for i in 1..=MAX_FAILURES {
            let wait = t.record_failure(key.clone(), secs());
            if i < MAX_FAILURES {
                assert_eq!(wait, 0, "第 {i} 次失败尚未锁定");
            } else {
                assert_eq!(wait, BASE_BACKOFF_SECS, "达阈值即按首档时长锁定");
            }
        }
        assert_eq!(t.retry_after(&key, secs()), Some(BASE_BACKOFF_SECS));
        // 窗口过后：计数复位可再试一轮，档位保留；再失败先回到未锁定口径
        let later = secs() + BASE_BACKOFF_SECS + 1;
        assert_eq!(t.retry_after(&key, later), None);
        let wait = t.record_failure(key.clone(), later);
        assert_eq!(wait, 0, "窗口过后先复位为未锁定");
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let t = LoginThrottle::new();
        let key = "127.0.0.1|bob".to_string();
        let mut now = secs();
        let mut waits = Vec::new();
        for _ in 0..6 {
            for _ in 0..MAX_FAILURES {
                t.record_failure(key.clone(), now);
            }
            waits.push(t.retry_after(&key, now).unwrap());
            now += MAX_BACKOFF_SECS + 1;
        }
        assert_eq!(waits, vec![30, 60, 120, 240, 300, 300], "翻倍后封顶");
    }

    #[test]
    fn success_clears_counter() {
        let t = LoginThrottle::new();
        let key = "127.0.0.1|carol".to_string();
        for _ in 0..(MAX_FAILURES - 1) {
            t.record_failure(key.clone(), secs());
        }
        t.record_success(&key);
        // 清零后再失败，未达阈值不锁定
        for _ in 0..(MAX_FAILURES - 1) {
            assert_eq!(t.record_failure(key.clone(), secs()), 0);
        }
    }

    #[test]
    fn keys_are_isolated_per_ip_and_username() {
        let t = LoginThrottle::new();
        for _ in 0..MAX_FAILURES {
            t.record_failure("127.0.0.1|alice".to_string(), secs());
        }
        assert!(t.retry_after("127.0.0.1|alice", secs()).is_some());
        assert!(t.retry_after("127.0.0.1|bob", secs()).is_none());
        assert!(t.retry_after("10.0.0.1|alice", secs()).is_none());
    }
}
