//! 单张二维码同时上传的上限（工单 #89 ①）。
//!
//! 在双端架构里的位置：采集端（外网 VM）。带照片的提交最多占四分之三的并发名额（#65），但原来没管「都被同一张码占着」：
//! 拿着一张码慢慢传几十份，别的设备就都交不上了。这里给每张码单独数，超过上限的当场回「忙」，不影响别的码。
//! 计数只在内存里、只在上传开始和结束时各碰一下，不写库、不排队。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

/// 每张码正在上传的份数。没有在传的码不留条目，占的内存不会越攒越多。
#[derive(Default)]
pub struct UploadShare {
    active: Mutex<HashMap<String, usize>>,
}

/// 占着的一个位置：请求做完、超时或手机断开时随它一起放掉。
pub struct Seat {
    share: Arc<UploadShare>,
    token: String,
}

impl UploadShare {
    fn active(&self) -> MutexGuard<'_, HashMap<String, usize>> {
        self.active.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 占一个位置；这张码已经有 `max` 份在传时返回 None。
    pub fn enter(self: &Arc<Self>, token: &str, max: usize) -> Option<Seat> {
        let mut active = self.active();
        let count = active.entry(token.to_string()).or_insert(0);
        if *count >= max.max(1) {
            return None;
        }
        *count += 1;
        Some(Seat { share: self.clone(), token: token.to_string() })
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut active = self.share.active();
        if let Some(count) = active.get_mut(&self.token) {
            *count -= 1;
            if *count == 0 {
                active.remove(&self.token);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 每张码各数各的_放掉就能再占_不留空条目() {
        let share = Arc::new(UploadShare::default());
        let seats: Vec<Seat> = (0..2).filter_map(|_| share.enter("甲", 2)).collect();
        assert_eq!(seats.len(), 2);
        assert!(share.enter("甲", 2).is_none(), "满了");
        let other = share.enter("乙", 2);
        assert!(other.is_some(), "别的码不受影响");
        drop(seats);
        assert!(share.enter("甲", 2).is_some());
        drop(other);
        assert!(share.active().is_empty());
    }
}
