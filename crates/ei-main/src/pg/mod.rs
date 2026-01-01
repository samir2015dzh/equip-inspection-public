//! 主系统 PostgreSQL 地基（工单 #41）：连接池、表结构迁移、写事务唯一入口、设备锁、账号授权。
//!
//! 在双端架构里的位置：主系统（内网）由 SQLite 迁到 PostgreSQL（2026-12-13 项目方定版），采集端仍用 SQLite。
//! 迁移期间（集成分支 pg-migration）业务模块逐个由 #42（后台侧）、#43（网页、只读 API、命令行侧）改到这里的入口上；
//! 本模块只提供底座，不改任何业务路径。
//!
//! 写操作规矩（需求文档 RESEARCH-2026-12-13-write-lock-audit.md 第四节，迁移各单的共同验收）在这里落成代码：
//!   - 规矩一：所有写事务只走 [`write_tx`]，遇死锁（40P01）、序列化失败（40001）、等锁超时（55P03）有限重试；
//!   - 规矩二：单次写事务超过 200 ms 记慢事务（日志 + 计数）；事务体可能被重跑，文件读写、发通知等副作用放事务外；
//!   - 规矩三、五：写某台设备的点检账或事件链，先在事务开头用 [`lock_devices`] 按设备号升序锁设备行；
//!   - 规矩四：状态变化用条件更新（[`update_one`]），领任务用 `FOR UPDATE SKIP LOCKED`；
//!   - 规矩七：连接级 `lock_timeout`、`idle_in_transaction_session_timeout`、网页 `statement_timeout` 在连接池里统一设。
//!
//! 调用约定：`postgres` 同步驱动每个连接自带一个小运行时，**不能在 tokio 异步线程上直接调用**；
//! 网页处理照旧放 `spawn_blocking`，后台线程本来就是同步的。

pub mod cli;
pub mod grants;
pub mod health;
pub mod locks;
pub mod migrate;
pub mod testing;
pub mod tx;

#[cfg(test)]
mod health_tests;
#[cfg(test)]
mod tests;

/// 测试用：把 SQLite 库里的行原样抄进 PostgreSQL（#42 拿 SQLite 版当标尺对拍 PostgreSQL 版）。
#[cfg(test)]
pub(crate) mod sqlite_copy;

pub use locks::{lock_device, lock_devices};
pub use migrate::{PgMigration, main_migrations, migrate, verify_schema};
pub use tx::{TxStats, longest_tx, notable_tx, reset_notable_tx, retryable_state, take_slowest_on_this_thread, tx_stats, update_one, write_tx, write_tx_counted};

use anyhow::Context;
use postgres::NoTls;
use r2d2_postgres::PostgresConnectionManager;
use std::time::Duration;

/// 连接池。
pub type Pool = r2d2::Pool<PostgresConnectionManager<NoTls>>;
/// 从池里取出的连接（用完自动归还）。
pub type PooledClient = r2d2::PooledConnection<PostgresConnectionManager<NoTls>>;

/// 一类连接的会话设置（规矩七）。具体值都可配，默认值见 [`PgConfig::from_env`]。
#[derive(Debug, Clone)]
pub struct SessionSettings {
    /// 连接名（`pg_stat_activity.application_name`），巡检时分得清是网页还是后台
    pub application_name: String,
    /// 等锁上限：超时报 55P03，写事务入口按可重试处理
    pub lock_timeout: Duration,
    /// 事务开着却闲着的上限：防止忘提交的连接把锁一直攥着
    pub idle_in_transaction: Duration,
    /// 单条语句上限（网页设，后台不设：后台批量按小批走、本来就短）
    pub statement_timeout: Option<Duration>,
}

/// 按会话设置给连接参数加启动选项（建连时一次设好，池里每个连接都一样）。
pub fn apply_session(config: &mut postgres::Config, settings: &SessionSettings) {
    let mut options = format!(
        "-c lock_timeout={} -c idle_in_transaction_session_timeout={}",
        settings.lock_timeout.as_millis(),
        settings.idle_in_transaction.as_millis()
    );
    if let Some(statement) = settings.statement_timeout {
        options.push_str(&format!(" -c statement_timeout={}", statement.as_millis()));
    }
    config.options(&options);
    config.application_name(&settings.application_name);
}

/// 建一个连接池。建好立刻取一条连接验证能连上，连不上启动即报错。
pub fn build_pool(base: &postgres::Config, settings: &SessionSettings, max_size: u32) -> anyhow::Result<Pool> {
    let mut config = base.clone();
    apply_session(&mut config, settings);
    let manager = PostgresConnectionManager::new(config, NoTls);
    r2d2::Pool::builder()
        .max_size(max_size)
        // 空闲只留 2 条（#46 连接数基线）：r2d2 默认 min_idle 等于上限，每个进程一启动就把池开满，
        // 几个进程加起来就顶到 max_connections；用到才开、闲 10 分钟回收
        .min_idle(Some(max_size.min(POOL_MIN_IDLE)))
        .connection_timeout(Duration::from_secs(10))
        .build(manager)
        .with_context(|| format!("建 PostgreSQL 连接池（{}）", settings.application_name))
}

/// 池里常备的空闲连接数上限（#46 连接数基线，见 deploy/postgres/conf/equip.conf 的连接预算）。
pub const POOL_MIN_IDLE: u32 = 2;

/// 主系统的 PostgreSQL 配置（环境变量）。
#[derive(Debug, Clone)]
pub struct PgConfig {
    /// 应用账号连接（只读写数据，不能改表结构、不能改删留痕表）：MAIN_PG_URL（必填）
    pub app: postgres::Config,
    /// 迁移账号连接（建表、授权）：MAIN_PG_MIGRATE_URL。设了就在启动时执行迁移与授权；
    /// 不设则只核对库已迁移到最新（正式环境建议由运维单独跑迁移命令，应用进程不持有建表账号）
    pub migrator: Option<postgres::Config>,
    /// 授权给哪个应用账号：MAIN_PG_APP_ROLE，默认取 MAIN_PG_URL 里的用户名
    pub app_role: String,
    /// 网页连接池上限：MAIN_PG_WEB_POOL，默认 16
    pub web_pool_size: u32,
    /// 后台连接池上限：MAIN_PG_BACKGROUND_POOL，默认 10（后台进程：导入 2 + 照片 2 + 报表 1 + 定时、续租与报到 5 = 10，见 worker::pg）
    pub background_pool_size: u32,
    /// 网页连接会话设置：等锁 MAIN_PG_WEB_LOCK_TIMEOUT_MS（默认 5000）、语句 MAIN_PG_WEB_STATEMENT_TIMEOUT_MS（默认 30000）
    pub web: SessionSettings,
    /// 后台连接会话设置：等锁 MAIN_PG_BACKGROUND_LOCK_TIMEOUT_MS（默认 30000）
    pub background: SessionSettings,
}

fn env_millis(name: &str, default: u64) -> anyhow::Result<Duration> {
    match std::env::var(name) {
        Ok(text) if !text.trim().is_empty() => {
            Ok(Duration::from_millis(text.trim().parse().with_context(|| format!("环境变量 {name} 应为毫秒数"))?))
        }
        _ => Ok(Duration::from_millis(default)),
    }
}

fn env_u32(name: &str, default: u32) -> anyhow::Result<u32> {
    match std::env::var(name) {
        Ok(text) if !text.trim().is_empty() => text.trim().parse().with_context(|| format!("环境变量 {name} 应为正整数")),
        _ => Ok(default),
    }
}

impl PgConfig {
    /// 从环境变量读取。
    pub fn from_env() -> anyhow::Result<Self> {
        let url = std::env::var("MAIN_PG_URL").unwrap_or_default();
        anyhow::ensure!(!url.trim().is_empty(), "未设置环境变量 MAIN_PG_URL（主系统应用账号的 PostgreSQL 连接串）");
        let app: postgres::Config = url.parse().context("MAIN_PG_URL 不是有效的 PostgreSQL 连接串")?;
        let migrator = match std::env::var("MAIN_PG_MIGRATE_URL") {
            Ok(text) if !text.trim().is_empty() => Some(text.parse().context("MAIN_PG_MIGRATE_URL 不是有效的 PostgreSQL 连接串")?),
            _ => None,
        };
        let app_role = match std::env::var("MAIN_PG_APP_ROLE") {
            Ok(role) if !role.trim().is_empty() => role.trim().to_string(),
            _ => app.get_user().context("MAIN_PG_URL 里没有用户名，请另设 MAIN_PG_APP_ROLE")?.to_string(),
        };
        let idle = env_millis("MAIN_PG_IDLE_IN_TX_MS", 60_000)?;
        Ok(PgConfig {
            app,
            migrator,
            app_role,
            web_pool_size: env_u32("MAIN_PG_WEB_POOL", 16)?,
            background_pool_size: env_u32("MAIN_PG_BACKGROUND_POOL", 10)?,
            web: SessionSettings {
                application_name: "equip-main-web".into(),
                lock_timeout: env_millis("MAIN_PG_WEB_LOCK_TIMEOUT_MS", 5_000)?,
                idle_in_transaction: idle,
                statement_timeout: Some(env_millis("MAIN_PG_WEB_STATEMENT_TIMEOUT_MS", 30_000)?),
            },
            background: SessionSettings {
                application_name: "equip-main-background".into(),
                lock_timeout: env_millis("MAIN_PG_BACKGROUND_LOCK_TIMEOUT_MS", 30_000)?,
                idle_in_transaction: idle,
                statement_timeout: None,
            },
        })
    }
}

/// 主系统的数据库句柄：网页与后台各一个连接池（互不抢连接，后台批量跑满时网页照样取得到）。
#[derive(Clone)]
pub struct Db {
    web: Pool,
    background: Pool,
}

impl Db {
    /// 连库：设了迁移账号就先迁移并授权，再建两个池，最后用应用账号核对表结构已是最新且校验和一致。
    pub fn connect(config: &PgConfig) -> anyhow::Result<Db> {
        if let Some(migrator) = &config.migrator {
            let mut client = migrator.connect(NoTls).context("用迁移账号连 PostgreSQL")?;
            migrate(&mut client, &main_migrations())?;
            grants::grant_app(&mut client, &config.app_role)?;
        }
        let web = build_pool(&config.app, &config.web, config.web_pool_size)?;
        let background = build_pool(&config.app, &config.background, config.background_pool_size)?;
        let mut client = web.get().context("从网页连接池取连接")?;
        verify_schema(&mut client, &main_migrations())?;
        migrate::check_no_unfinished_move(&mut *client)?;
        drop(client);
        Ok(Db { web, background })
    }

    /// 网页请求用的连接（等锁 5 秒、语句 30 秒上限）。
    pub fn web(&self) -> anyhow::Result<PooledClient> {
        self.web.get().context("从网页连接池取连接")
    }

    /// 后台任务、定时、命令行用的连接（等锁 30 秒）。
    pub fn background(&self) -> anyhow::Result<PooledClient> {
        self.background.get().context("从后台连接池取连接")
    }

    /// 直接用已建好的池组装（测试与特殊入口用）。
    pub fn from_pools(web: Pool, background: Pool) -> Db {
        Db { web, background }
    }
}
