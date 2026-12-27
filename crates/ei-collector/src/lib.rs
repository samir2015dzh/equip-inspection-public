//! 采集端（外网）：操作者扫码填点检表（#18 一期第 2 条全链路）。
//!
//! 在双端架构里的位置：
//!   【手机 ─扫码→ 采集端（本 crate）】─摆渡包→ 模拟摆渡 ─→ 主系统（内网，ei-main）
//! 操作者没有账号（业务规格 已定口径第 3 条），凭设备二维码里的随机令牌进入本机填表页，只能填、只能看这台设备
//! （「操作者入口单向」）。所有自动校验（指纹、EXIF 等）都在内网事后做，这里一律不拦截（第 2 条），
//! 只拦「表没填完整」一类输入错误，并且出错时原样保留已填内容、在本页当场提示（需求文档易用性常驻规则）。
//!
//! 进程划分（单二进制 equip-inspection 的两个角色）：
//!   - 网页服务（`serve`）：只做「收下 → 照片落盘 → 记录 + 登记打包任务（同一事务）」就回收据（#2 收妥口径）；
//!   - 后台进程（`run_worker`）：收配置包、按「打包」车道取任务切分封 batch 包、定时心跳（worker.rs）。
//!
//! 模块：store 本机库；form 表单与上传解析；web 页面与接口；worker 后台进程；pages 模板环境；
//! guard 防滥用分级滑块与留痕；ops 运维页、例行清理与本机库第 3 版迁移；backup 本机库备份与恢复（#58）；in_use 标明库正在用、挡住没停服务就恢复（#87）。
//! in_flight 在办提交登记（#79④：收妥时刻已定、还没入库的提交，心跳水位线不越过它）；pool 网页进程的库连接池；
//! ledger 外网随便就能触发的小账（打开与扫错码的计数、留痕、打开锚点）攒批写库。

pub mod backup;
pub mod form;
pub mod guard;
pub mod in_use;
pub mod in_flight;
pub mod ledger;
pub mod ops;
mod upload_share;
pub mod upload_timing;
pub mod pages;
pub mod pool;
mod schema;
pub mod self_check;
pub mod store;
pub mod web;
pub mod worker;

use anyhow::Context;
use ei_core::calendar::FactoryTime;
use std::path::PathBuf;
use std::sync::Arc;

pub use web::router;
pub use worker::run_worker;

/// 采集端配置（环境变量）。
#[derive(Debug, Clone)]
pub struct CollectorConfig {
    /// 数据目录（collector.db、照片暂存区）
    pub data_dir: PathBuf,
    /// 摆渡发件箱（外→内）
    pub ferry_outbox: PathBuf,
    /// 配置收件箱（内→外）
    pub config_inbox: PathBuf,
    /// 两端共享的摆渡口令
    pub passphrase: String,
    /// 网页监听地址
    pub bind: String,
}

impl CollectorConfig {
    /// 从环境变量读：COLLECTOR_DATA、FERRY_OUTBOX、CONFIG_INBOX、FERRY_PASSPHRASE（必填）、COLLECTOR_BIND。
    pub fn from_env() -> anyhow::Result<Self> {
        Ok(CollectorConfig {
            data_dir: ei_core::env_path("COLLECTOR_DATA", "./data/collector"),
            ferry_outbox: ei_core::env_path("FERRY_OUTBOX", "./bus/outbox"),
            config_inbox: ei_core::env_path("CONFIG_INBOX", "./bus/config-inbox"),
            passphrase: ei_core::ferry_package::passphrase_from_env()?,
            bind: std::env::var("COLLECTOR_BIND").ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| "0.0.0.0:5001".into()),
        })
    }

    /// 本机库路径。
    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join("collector.db")
    }

    /// 照片暂存区：收下的照片先 fsync 落在这里，封进摆渡包后删除。
    pub fn spool_dir(&self) -> PathBuf {
        self.data_dir.join("spool")
    }

    /// 在办提交登记目录（工单 #79④，见 in_flight.rs）：每笔在办提交一个空文件，文件名 = 登记时刻的微秒时间戳 + 随机后缀。
    pub fn in_flight_dir(&self) -> PathBuf {
        self.data_dir.join("in-flight")
    }

    /// 打开本机库连接（#26 问题①：synchronous=FULL，确保宿主机断电后已收妥记录与打包任务仍在库里）。
    /// #53：`secure_delete=ON`——删改掉的内容（如封包后抹掉的令牌明文）当场用 0 覆盖，不留在库文件空闲区里。
    pub fn connect(&self) -> anyhow::Result<rusqlite::Connection> {
        let connection = ei_core::db::open_durable(&self.database_path())?;
        connection.pragma_update(None, "secure_delete", "ON")?;
        Ok(connection)
    }

    /// 建库/升级到最新表结构（迁移清单见 [`store::MIGRATIONS`]）。
    pub fn initialize(&self) -> anyhow::Result<()> {
        backup::ensure_restore_finished(&self.data_dir)?;
        let mut connection = self.connect()?;
        ei_core::db::migrate(&mut connection, store::MIGRATIONS).context("采集端库迁移")?;
        Ok(())
    }
}

/// 时钟：网页逻辑取「此刻」的唯一入口（生产用服务器时间，测试注入固定时刻）。
pub type Clock = Arc<dyn Fn() -> FactoryTime + Send + Sync>;

/// 服务器时钟（业务规格 第 2 条第①层：服务器时间为权威）。
pub fn system_clock() -> Clock {
    Arc::new(ei_core::calendar::factory_now)
}

/// 起网页服务（阻塞到进程结束）。
pub async fn serve(config: CollectorConfig) -> anyhow::Result<()> {
    let _in_use = in_use::hold(&config.data_dir)?; // 进程活着就一直持有，恢复命令据此拒绝（#87 ⑩）
    config.initialize()?;
    let bind = config.bind.clone();
    let state = web::AppState::new(config, system_clock())?;
    let ledger = state.inner().ledger.clone();
    ledger.run_in_background();
    let listener = tokio::net::TcpListener::bind(&bind).await.with_context(|| format!("监听 {bind}"))?;
    tracing::info!("[采集端] 网页服务已启动：{bind}");
    // 带上 TCP 对端地址：防滥用按出口 IP 计数（#9 第 1 条，见 guard.rs）
    let serving = axum::serve(listener, router(state).into_make_service_with_connect_info::<std::net::SocketAddr>());
    tokio::select! {
        ended = serving => ended?,
        () = stop_requested() => tracing::info!("[采集端] 收到停止信号，写完攒着的计数就退出"),
    }
    ledger.flush()
}

/// 等停止信号（systemctl stop、docker stop 发 SIGTERM，终端里按 Ctrl+C）。
async fn stop_requested() {
    #[cfg(unix)]
    if let Ok(mut terminate) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}
