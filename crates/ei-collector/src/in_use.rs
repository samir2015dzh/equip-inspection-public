//! 采集端库「正在用」的标记（工单 #87 ⑩）：网页与后台进程跑着的时候各持一把共享文件锁，手工恢复要拿到独占锁才动手。
//!
//! 在双端架构里的位置：只在采集端机器本机起作用。
//!
//! 为什么要有：恢复会把 `collector.db` 换成备份里的那份。服务还在跑时换，跑着的进程手里仍是旧文件，之后收下的点检记录写进已经被挪走的旧库，
//! 操作者看到「已收到」、记录却再也摆渡不出去。原来只在说明里写「先停服务」，漏了一步就是丢数据。
//!
//! 为什么用文件锁、不看进程号或端口：锁由操作系统管，进程退出（崩溃、被杀、断电重启）自动放开，不会留下过期标记挡住恢复；
//! 容器与直装两种部署都一样。锁只在进程起停和恢复时碰一下，收点检的路径上没有它，不影响并发。

use anyhow::{Context, bail};
use std::fs::{File, TryLockError};
use std::path::Path;

/// 锁文件名（采集端数据目录下）；内容为空，只用来上锁，可随时删（下次启动重建）。
const LOCK_FILE: &str = "collector.in-use";

/// 持有期间锁一直在，丢弃（或进程退出）就放开。
#[derive(Debug)]
pub struct InUse(#[allow(dead_code)] Option<File>);

fn open(data_dir: &Path) -> anyhow::Result<File> {
    std::fs::create_dir_all(data_dir)?;
    let path = data_dir.join(LOCK_FILE);
    // 已有就只读打开：恢复命令常由 root 手工跑，锁文件归了 root，服务账号也要能拿来上锁
    File::open(&path)
        .or_else(|_| File::options().create(true).truncate(false).read(true).write(true).open(&path))
        .with_context(|| format!("打开 {}", path.display()))
}

/// 文件系统不支持加锁时（个别网络盘）：不因此起不来、恢复不了，提示一声，回到靠人先停服务。
fn unsupported(error: std::io::Error) -> InUse {
    tracing::warn!("[采集端] 数据目录所在的盘加不了文件锁（{error}），恢复采集端库之前请务必自己确认服务已停");
    InUse(None)
}

/// 网页、后台进程启动时调用：标明「正在用」。正有恢复在做时返回错误（等恢复做完再启动）。网页与后台可以同时各持一把。
pub fn hold(data_dir: &Path) -> anyhow::Result<InUse> {
    let file = open(data_dir)?;
    match file.try_lock_shared() {
        Ok(()) => Ok(InUse(Some(file))),
        Err(TryLockError::WouldBlock) => bail!("采集端库正在恢复，请等恢复做完再启动"),
        Err(TryLockError::Error(error)) => Ok(unsupported(error)),
    }
}

/// 恢复前调用：没有任何进程在用才拿得到，拿到后恢复期间服务也起不来。
pub fn claim_for_restore(data_dir: &Path) -> anyhow::Result<InUse> {
    let file = open(data_dir)?;
    match file.try_lock() {
        Ok(()) => Ok(InUse(Some(file))),
        Err(TryLockError::WouldBlock) => bail!(
            "采集端还在运行，没有恢复，库没有动。请先停掉采集端网页和后台两个服务再执行（直装：systemctl stop equip-collector-web equip-collector-worker；容器：docker compose stop collector collector-worker）"
        ),
        Err(TryLockError::Error(error)) => Ok(unsupported(error)),
    }
}
