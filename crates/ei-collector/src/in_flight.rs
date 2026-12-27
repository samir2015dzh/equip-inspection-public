//! 在办提交登记（工单 #79④）：收妥时刻已经取定、记录还没入库的提交，让后台的心跳看得见。
//!
//! 在双端架构里的位置：采集端内部，网页进程（收妥）与后台进程（心跳）之间的一个小约定，不出采集端、不进摆渡包。
//!
//! 为什么要它：心跳水位线的意思是「此前收妥的记录都已封包送出」（#8 第 4 条），没有积压时报「此刻」。
//! 收妥时刻在读完请求体时取定（#28⑦，业务规格 第 2 条①：服务器收到时间为权威），之后还要检查、写照片、等写锁才入库；
//! 这中间发出的心跳在库里看不到这条记录，水位线就会报到它的收妥时刻之后——主系统可能把这条记录当成
//! 「早于已确认水位线才送到」标红（#56），卡在迟交护栏截止前后时还可能短暂误判漏检。
//!
//! 为什么用文件，不用进程内登记、也不在库里记一行：
//!   - 网页与后台是两个进程（`collector serve` / `collector worker`，compose 里是两个容器），只共用数据目录，进程内登记后台看不到；
//!   - 库里登记要多一笔写事务：强持久口径下每笔都刷盘，还要多排一次写锁，交班高峰正是写锁最紧的时候；
//!   - 在办登记不需要持久——进程或主机挂了，没入库的提交本来就不算收妥——所以只在数据目录下建一个空文件：
//!     不刷盘、不碰库、不占写锁，每次提交多一次建文件、一次删文件。
//!
//! 规则（先后顺序是要点）：
//!   - 网页进程：先取一个时刻、按它建登记，再取收妥时刻（所以收妥时刻不早于登记上的时刻）；这次提交处理完
//!     （入库了，或者没收下）就删掉登记。
//!   - 后台心跳：先取「此刻」，再看登记，最后查库；水位线取「此刻、最早一笔在办登记的时刻、最早一条未封包记录的收妥时刻」里最早的。
//!   - 这样一条还没入库的记录，要么它的登记被心跳看见（水位线 ≤ 登记时刻 ≤ 收妥时刻），要么登记是在心跳看过之后才建的
//!     （收妥时刻晚于心跳的「此刻」），水位线都不会越过它；登记已经删掉的，记录已在库里，由查库那一步管。
//!   - 网页进程崩溃会留下没人删的登记：登记时刻早于此刻 [`STALE_AFTER_MINUTES`] 分钟以上的不再算在办，心跳顺手删掉，
//!     水位线最多被多拖住这么久（只会让主系统晚一点判漏检，不会判错）。
//!   - 登记建不出来（磁盘满、目录没权限）只记日志、照常收表：收妥不能因为这层保护失败而失败。

use crate::CollectorConfig;
use chrono::{Duration, TimeZone, Utc};
use ei_core::calendar::{FactoryTime, to_factory};
use rand::RngCore;
use std::path::PathBuf;

/// 登记时刻早于此刻多少分钟以上就不再算在办（网页进程崩溃留下的）。
/// 读完请求体到入库，正常是零点几秒，最慢也就是几次等写锁（每次上限 30 秒）加写照片；10 分钟远在这之上。
pub const STALE_AFTER_MINUTES: i64 = 10;

/// 一笔在办提交的登记。拿着它的这段时间心跳不会把水位线报到登记时刻之后；放下（离开作用域）即删除登记。
#[derive(Debug)]
pub struct InFlightReceipt {
    /// 登记文件；没建成时为空（只少了这层保护，提交照常处理）
    path: Option<PathBuf>,
}

impl InFlightReceipt {
    /// 登记一笔在办提交。`registered_at` 是调用方刚取的时刻；调用方要在登记建好**之后**再取收妥时刻。
    pub fn register(config: &CollectorConfig, registered_at: &FactoryTime) -> InFlightReceipt {
        let directory = config.in_flight_dir();
        let mut suffix = [0u8; 8];
        rand::thread_rng().fill_bytes(&mut suffix);
        let path = directory.join(format!("{}-{}", registered_at.timestamp_micros(), hex::encode(suffix)));
        let create = || std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map(|_| ());
        // 目录平时已经在；第一次用、或被人清掉时现建一次再试
        let created = create().or_else(|_| std::fs::create_dir_all(&directory).and_then(|()| create()));
        match created {
            Ok(()) => InFlightReceipt { path: Some(path) },
            Err(error) => {
                tracing::warn!("[采集端] 在办提交登记没建成（{}）：{error}；这次提交照常处理", path.display());
                InFlightReceipt { path: None }
            }
        }
    }
}

impl Drop for InFlightReceipt {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            // 已被心跳当过期登记删掉的不算错
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 最早一笔在办提交的登记时刻；没有在办的为 None。`now` 是心跳刚取的「此刻」（要在调用本函数之前取）。
/// 过期的登记（见 [`STALE_AFTER_MINUTES`]）不算，顺手删掉；文件名认不出的不管。目录读不了按没有在办处理。
pub fn earliest(config: &CollectorConfig, now: &FactoryTime) -> Option<FactoryTime> {
    let stale_before = *now - Duration::minutes(STALE_AFTER_MINUTES);
    let entries = std::fs::read_dir(config.in_flight_dir()).ok()?;
    let mut earliest: Option<FactoryTime> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(registered_at) = name.to_str().and_then(registered_time) else { continue };
        if registered_at < stale_before {
            let _ = std::fs::remove_file(entry.path());
            continue;
        }
        if earliest.is_none_or(|kept| registered_at < kept) {
            earliest = Some(registered_at);
        }
    }
    earliest
}

/// 从登记文件名（微秒时间戳-随机后缀）取登记时刻。
fn registered_time(file_name: &str) -> Option<FactoryTime> {
    let (micros, _suffix) = file_name.split_once('-')?;
    Utc.timestamp_micros(micros.parse().ok()?).single().map(|moment| to_factory(&moment))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ei_core::calendar::factory_now;

    fn config(dir: &tempfile::TempDir) -> CollectorConfig {
        CollectorConfig {
            data_dir: dir.path().join("data"),
            ferry_outbox: dir.path().join("outbox"),
            config_inbox: dir.path().join("config-inbox"),
            passphrase: "test-pass".into(),
            bind: "127.0.0.1:0".into(),
        }
    }

    #[test]
    fn t79_4_在办登记_拿着看得见_放下就没有_取最早的一笔() {
        let dir = tempfile::tempdir().expect("临时目录");
        let config = config(&dir);
        let now = factory_now();
        assert_eq!(earliest(&config, &now), None, "目录还没有时按没有在办");
        let later = InFlightReceipt::register(&config, &(now - Duration::seconds(1)));
        let earlier = InFlightReceipt::register(&config, &(now - Duration::seconds(3)));
        // 时刻按微秒记，取回来与登记时一致
        let three_seconds_ago = to_factory(&Utc.timestamp_micros((now - Duration::seconds(3)).timestamp_micros()).single().expect("时刻"));
        assert_eq!(earliest(&config, &now), Some(three_seconds_ago));
        drop(earlier);
        assert_eq!(earliest(&config, &now).map(|t| (now - t).num_seconds()), Some(1), "放下一笔，剩下的那笔成了最早");
        drop(later);
        assert_eq!(earliest(&config, &now), None);
        assert_eq!(std::fs::read_dir(config.in_flight_dir()).expect("目录").count(), 0, "登记文件都删干净了");
    }

    #[test]
    fn t79_4_在办登记_崩溃留下的过期登记不算并清掉_认不出的文件不管() {
        let dir = tempfile::tempdir().expect("临时目录");
        let config = config(&dir);
        let now = factory_now();
        // 网页进程崩溃：登记没人删（这里用 forget 模拟），过了期限就不再拖住水位线
        std::mem::forget(InFlightReceipt::register(&config, &(now - Duration::minutes(STALE_AFTER_MINUTES + 1))));
        let fresh = InFlightReceipt::register(&config, &(now - Duration::minutes(STALE_AFTER_MINUTES - 1)));
        std::fs::write(config.in_flight_dir().join("不是登记文件"), b"").expect("写文件");
        assert_eq!(earliest(&config, &now).map(|t| (now - t).num_minutes()), Some(STALE_AFTER_MINUTES - 1), "期限内的照算，过期的不算");
        let left: Vec<String> = std::fs::read_dir(config.in_flight_dir()).expect("目录").flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left.len(), 2, "过期登记已删，只剩期限内的一笔和认不出的文件：{left:?}");
        drop(fresh);
        assert_eq!(earliest(&config, &now), None);
    }
}
