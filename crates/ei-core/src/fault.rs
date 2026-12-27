//! 后台任务出错时分清两类原因（工单 #64，梳理清单第 5 条）：
//!   - **环境故障**：磁盘满、目录没权限、共享盘掉线、库连不上……东西本身没坏，环境好了再做一遍就成。这类错误不占任务的重试次数，
//!     一直隔一会儿重试，环境恢复后自己接着跑，不用人去队列页一条条点「重试」；
//!   - **数据问题**：包内容坏了、照片不见了、约束冲突……再试多少遍都一样。照旧退避重试到上限后转人工。
//!
//! 判法：看错误链里的 `std::io::Error` 带不带操作系统错误码、是哪个码；本机库（SQLite）看结果码。
//! 主系统 PostgreSQL 的连接类错误由 ei-main 自己补判（本 crate 不依赖 postgres）。

use crate::panic_text;

/// 环境故障后隔多久再试（秒）：任务条数多时靠「每轮只碰一条就停」限速（见 `task_queue::process_available`），不靠拉长间隔。
pub const ENVIRONMENT_RETRY_SECONDS: i64 = 60;

/// 不算环境故障的操作系统错误码：文件不存在（2）、参数不对（22）、路径里有一段不是目录（20）、是目录（21）、文件名太长（36）——
/// 都是这条任务自己的问题，等多久都不会好。
const DATA_OS_ERRORS: [i32; 5] = [2, 20, 21, 22, 36];

/// 单个 io 错误是不是环境故障。没有系统错误码的（程序自己造的，如「内容不对」「提前读完」）按数据问题算，超时例外。
pub fn io_is_environment(error: &std::io::Error) -> bool {
    match error.raw_os_error() {
        Some(code) => !DATA_OS_ERRORS.contains(&code),
        None => matches!(error.kind(), std::io::ErrorKind::TimedOut),
    }
}

/// 本机库错误是不是环境故障：库忙、锁冲突、磁盘满、读写盘出错、打不开、只读。
fn sqlite_is_environment(error: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode as Code;
    matches!(
        error,
        rusqlite::Error::SqliteFailure(failure, _)
            if matches!(
                failure.code,
                Code::DatabaseBusy | Code::DatabaseLocked | Code::DiskFull | Code::SystemIoFailure | Code::CannotOpen | Code::ReadOnly | Code::PermissionDenied
            )
    )
}

/// 错误链里有没有环境故障。
pub fn is_environment(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(io_is_environment)
            || cause.downcast_ref::<rusqlite::Error>().is_some_and(sqlite_is_environment)
    })
}

/// 跑一段处理，程序崩溃（panic）时当成普通失败返回，不让整条后台线程跟着没了（工单 #64，梳理清单第 6 条）。
/// `what` 是给人看的动作名。崩溃按数据问题算：同一份数据多半每次都崩，到重试上限后转人工，不会反复拖垮后台。
pub fn guard<T>(what: &str, work: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    // AssertUnwindSafe：崩溃后调用方只把这条任务记成失败；没提交的库事务随展开回滚，不会用到半成品状态
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
        Ok(result) => result,
        Err(payload) => Err(anyhow::anyhow!("{what}时程序崩溃：{}", panic_text(&*payload))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn 环境故障与数据问题分得开() {
        for code in [28, 13, 5, 30, 24] {
            let error = anyhow::Error::from(std::io::Error::from_raw_os_error(code)).context("写发件箱");
            assert!(is_environment(&error), "系统错误码 {code} 是环境故障");
        }
        let missing = std::fs::read(std::env::temp_dir().join("点检-没有这个文件")).context("暂存照片不见了").unwrap_err();
        assert!(!is_environment(&missing), "文件不存在是这条任务自己的问题");
        // 错误码表只按 Linux 定（正式环境只有 Linux）：上级目录也不存在时 Linux 给 2，Windows 给 3、不在表里，只在 Linux 上断言（#69）
        #[cfg(unix)]
        assert!(!is_environment(&std::fs::read("/没有/这个/文件").context("暂存照片不见了").unwrap_err()));
        assert!(!is_environment(&anyhow::anyhow!("包体 SHA-256 校验和不符")));
        assert!(!is_environment(&anyhow::Error::from(std::io::Error::other("图片解不开"))));
    }

    #[test]
    fn 程序崩溃变成普通失败() {
        let error = guard("处理任务", || -> anyhow::Result<()> { panic!("下标越界") }).unwrap_err();
        assert_eq!(error.to_string(), "处理任务时程序崩溃：下标越界");
        assert!(!is_environment(&error));
        assert_eq!(guard("处理任务", || Ok(3)).unwrap(), 3);
    }
}
