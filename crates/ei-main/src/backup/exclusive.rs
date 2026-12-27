//! 备份、校验、恢复同一时间只许一处在做：常驻备份进程与 `main backup` 命令行之间的互斥。
//!
//! 在双端架构里的位置：只在主系统机器本机起作用，锁文件在数据目录下。
//!
//! 为什么要有：两边同时动手会互相踩——同一份正在生成的备份点被对方当成「中断留下的半截」删掉；一边在恢复，另一边把写了一半的库备份下来；
//! 命令行恢复途中备份进程重启，把维护标记撤了，网页和后台就在没恢复完的数据上照常干活。
//!
//! 不挡谁：网页、导入、照片处理都不碰这把锁（网页只往备份操作库里登记请求）；备份进程每轮拿一下、做完就放，拿不到就让这一轮过去、下轮再看；
//! 看备份清单（`main backup list`）也不用拿。
//!
//! 为什么用文件锁：由操作系统管，进程退出（崩溃、被杀、断电重启）自动放开，不会留下过期标记（采集端 `in_use.rs` 同一做法）。

use anyhow::{Context, bail};
use std::fs::{File, TryLockError};
use std::path::Path;
use std::sync::Once;
use std::time::{Duration, Instant};

/// 锁文件名（主系统数据目录下）；内容为空，只用来上锁。
const LOCK_FILE: &str = "backup.lock";
/// 命令行最多等备份进程多久：平时每晚的增量备份几分钟就完，等得到；头一次备份大照片库可能要几小时，那就请人看过进度再来。
pub const COMMAND_WAIT: Duration = Duration::from_secs(600);
/// 等这么久还没拿到才提示「正在等」：备份进程每轮例行检查只占几毫秒，不必为它打一行字。
const QUIET_WAIT: Duration = Duration::from_secs(2);
/// 等的时候多久看一次。
const POLL: Duration = Duration::from_millis(200);

/// 持有期间别处不能备份、校验、恢复；丢弃（或进程退出）就放开。
#[derive(Debug)]
pub struct Exclusive(#[allow(dead_code)] Option<File>);

/// 试着拿：别处正在做就返回 None，不等。
pub fn try_take(data_dir: &Path) -> anyhow::Result<Option<Exclusive>> {
    std::fs::create_dir_all(data_dir)?;
    let path = data_dir.join(LOCK_FILE);
    // 已有就只读打开：恢复命令可能由 root 手工跑，锁文件归了 root，服务账号也要能拿来上锁
    let file = File::open(&path)
        .or_else(|_| File::options().create(true).truncate(false).read(true).write(true).open(&path))
        .with_context(|| format!("打开备份锁文件 {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Exclusive(Some(file)))),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => {
            // 个别网络盘加不了锁：不因此备份不了，提示一次，退回到靠人不要同时跑
            static WARNED: Once = Once::new();
            WARNED.call_once(|| tracing::warn!("[备份] 数据目录所在的盘加不了文件锁（{error}），请不要在备份进程干活时另外执行备份、恢复命令"));
            Ok(Some(Exclusive(None)))
        }
    }
}

/// 命令行用：别处正在做就等它做完，等过 `limit` 还没轮到就报错（什么都没动）。
pub fn take_or_wait(data_dir: &Path, limit: Duration) -> anyhow::Result<Exclusive> {
    let started = Instant::now();
    let mut told = false;
    loop {
        if let Some(taken) = try_take(data_dir)? {
            return Ok(taken);
        }
        if started.elapsed() >= limit {
            bail!(
                "备份进程（或另一条备份命令）正在备份、校验或恢复，等了 {} 分钟还没做完。这条命令没有执行，什么都没动；请到「备份与恢复」页看进度，做完再执行一次",
                limit.as_secs() / 60
            );
        }
        if !told && started.elapsed() >= QUIET_WAIT {
            println!("备份进程（或另一条备份命令）正在备份、校验或恢复，等它做完再开始，最多等 {} 分钟……", limit.as_secs() / 60);
            told = true;
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 同一时间只有一处_放开后轮到下一个() {
        let dir = tempfile::tempdir().unwrap();
        let first = try_take(dir.path()).unwrap().expect("没人占着");
        assert!(try_take(dir.path()).unwrap().is_none(), "占着时拿不到");
        let refused = take_or_wait(dir.path(), Duration::ZERO).unwrap_err().to_string();
        assert!(refused.contains("没有执行，什么都没动"), "{refused}");
        // 等着的那个在对方做完后接着做
        let data_dir = dir.path().to_path_buf();
        let waiting = std::thread::spawn(move || take_or_wait(&data_dir, Duration::from_secs(30)).is_ok());
        std::thread::sleep(Duration::from_millis(300));
        drop(first);
        assert!(waiting.join().unwrap());
    }
}
