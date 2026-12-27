//! 网页进程的本机库连接池：连接用完放回来给下一个请求接着用，不再每个请求新开一两条。
//!
//! 在双端架构里的位置：只在采集端网页进程里用；后台进程的几个线程各自长期持一条连接，不经这里。
//!
//! 为什么要有：新开一条连接要打开文件、设 WAL 与强持久、读一遍表结构、把每条 SQL 重新编译；最后一条连接关闭时 SQLite 还会把
//! 预写日志整个并回主库。复用以后这些都省掉，编译好的 SQL 也随连接留着（各处用 `prepare_cached`）。
//!
//! 不排队：没有空闲连接就新开一条，同时在办的请求数已由 `IngressLimits::max_concurrent_requests` 管住；放回时空闲的够多了就直接关掉。
//! 换库作废：恢复备份要先停服务（in_use.rs），正常轮不到这里；万一库文件在服务跑着时被人换掉，取用时发现文件已不是当初那个，
//! 旧连接当场丢弃——否则收下的点检会写进已经被挪走的旧库。

use crate::CollectorConfig;
use rusqlite::Connection;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex};

/// 最多留几条空闲连接：读写都在内存与页缓存里，几条就够几十个并发轮着用；每条自带最多 2 MB 页缓存，不宜多留。
const MAX_IDLE: usize = 8;
/// 每条连接留多少条编译好的 SQL（填表与提交一趟用到二十来条，默认只留 16 条会来回挤）。
const CACHED_STATEMENTS: usize = 64;

/// 库文件的身份（设备号, 文件号）：同一路径换了文件就不一样。
type FileIdentity = Option<(u64, u64)>;

/// 连接池。
pub struct Pool {
    config: CollectorConfig,
    idle: Mutex<Vec<(FileIdentity, Connection)>>,
    /// 本进程里轮到谁写库，见 [`Pool::write_tx`]
    turn: Mutex<()>,
}

/// 借出来的连接；离开作用域自动放回。
pub struct Pooled {
    pool: Arc<Pool>,
    identity: FileIdentity,
    connection: Option<Connection>,
}

impl Pool {
    /// 建池（不开连接）。
    pub fn new(config: CollectorConfig) -> Pool {
        Pool { config, idle: Mutex::default(), turn: Mutex::default() }
    }

    /// 借一条连接。
    pub fn get(self: &Arc<Pool>) -> anyhow::Result<Pooled> {
        let identity = self.identity();
        let kept = {
            let mut idle = self.idle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            idle.retain(|(opened, _)| *opened == identity);
            idle.pop()
        };
        if let Some((identity, connection)) = kept {
            return Ok(Pooled { pool: self.clone(), identity, connection: Some(connection) });
        }
        let connection = self.config.connect()?;
        connection.set_prepared_statement_cache_capacity(CACHED_STATEMENTS);
        Ok(Pooled { pool: self.clone(), identity: self.identity(), connection: Some(connection) })
    }

    /// 短写事务（`BEGIN IMMEDIATE`）：同一进程里几笔同时要写时先在这里排队，前一笔一提交后一笔马上接上。
    /// 不排队直接去抢，SQLite 是隔 1–100 毫秒回来看一眼，锁早就放开了还在睡，交班高峰时最后几个人要多等上百毫秒到一秒。
    /// 排队与等锁（后台进程也会写）合起来最多等 `LOCK_WAIT`，与原来一样。
    pub fn write_tx<T, E: From<rusqlite::Error>>(&self, connection: &mut Connection, work: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, E>) -> Result<T, E> {
        let started = std::time::Instant::now();
        let _turn = self.turn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        connection.busy_timeout(ei_core::db::LOCK_WAIT.saturating_sub(started.elapsed()))?;
        let outcome = ei_core::db::write_tx(connection, work);
        connection.busy_timeout(ei_core::db::LOCK_WAIT)?;
        outcome
    }

    fn identity(&self) -> FileIdentity {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(self.config.database_path()).ok().map(|file| (file.dev(), file.ino()))
        }
        #[cfg(not(unix))]
        None
    }
}

impl Deref for Pooled {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.connection.as_ref().expect("只有放回时才取走")
    }
}

impl DerefMut for Pooled {
    fn deref_mut(&mut self) -> &mut Connection {
        self.connection.as_mut().expect("只有放回时才取走")
    }
}

impl Drop for Pooled {
    fn drop(&mut self) {
        // 事务中途崩溃的，事务对象离开作用域时已经回滚；万一还在事务里，这条连接不再留用
        let Some(connection) = self.connection.take().filter(|connection| connection.is_autocommit()) else { return };
        let mut idle = self.pool.idle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if idle.len() < MAX_IDLE {
            idle.push((self.identity, connection));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(dir: &tempfile::TempDir) -> Arc<Pool> {
        let config = CollectorConfig {
            data_dir: dir.path().join("data"),
            ferry_outbox: dir.path().join("outbox"),
            config_inbox: dir.path().join("config-inbox"),
            passphrase: "test-pass".into(),
            bind: "127.0.0.1:0".into(),
        };
        config.initialize().expect("建库");
        Arc::new(Pool::new(config))
    }

    fn idle(pool: &Pool) -> usize {
        pool.idle.lock().expect("锁").len()
    }

    #[test]
    fn 用完放回接着用_留得有上限_事务没了结的不留() {
        let dir = tempfile::tempdir().expect("临时目录");
        let pool = pool(&dir);
        let held: Vec<Pooled> = (0..MAX_IDLE + 3).map(|_| pool.get().expect("借")).collect();
        assert_eq!(idle(&pool), 0);
        drop(held);
        assert_eq!(idle(&pool), MAX_IDLE);
        let one = pool.get().expect("借");
        one.execute_batch("BEGIN IMMEDIATE").expect("开事务");
        drop(one);
        assert_eq!(idle(&pool), MAX_IDLE - 1);
        pool.get().expect("借").execute_batch("BEGIN IMMEDIATE; ROLLBACK").expect("写锁没被占着");
    }

    /// 工单 #58：库文件换了（恢复备份），旧连接不能再用——写进去的都落在已被挪走的旧库里。
    #[test]
    fn 库文件换了_旧连接作废() {
        let dir = tempfile::tempdir().expect("临时目录");
        let pool = pool(&dir);
        pool.get().expect("借").execute("INSERT INTO templates(id, name, version) VALUES (1, '旧库里的', 1)", []).expect("写");
        assert_eq!(idle(&pool), 1);
        let database = pool.config.database_path();
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::rename(database.with_file_name(format!("collector.db{suffix}")), dir.path().join(format!("old.db{suffix}")));
        }
        pool.config.initialize().expect("新库");
        let templates: i64 = pool.get().expect("借").query_row("SELECT COUNT(*) FROM templates", [], |row| row.get(0)).expect("查");
        assert_eq!(templates, 0, "读到的是新库");
    }
}
