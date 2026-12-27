//! 设备点检主系统（内网）—— 工单 #18 一期 Rust 重写；#19 二期补备份恢复、二维码令牌管理全套与标签打印、对外只读 API；
//! #20 三期补平台治理、模板导入核对、点检月汇总包、待办工作台、照片轮换、上传耗时。
//!
//! 在双端架构里的位置：
//!   【采集端（外网）】─摆渡包→ 模拟摆渡 ─→【主系统（内网，本 crate）】─配置包→ 模拟摆渡 ─→【采集端】
//! 主系统是数据的权威落点：摆渡包导入、判定引擎（按时/逾期/漏检/免检）、异常事件、照片事后校验、管理端页面。
//! 管理端前置 Authelia（只挡管理端，采集端不加）：认证归 Authelia，授权归本应用（identity）。
//!
//! 进程形态（单二进制多角色，见 ei-app）：网页进程 `serve`、后台进程 `run_worker_pg`（导入车道 + 照片车道 + 定时线程）、
//! 备份车道独立进程 `run_backup_worker_pg`（备份、校验、恢复与重放）、种子 `seed_cli`、身份映射命令行 `identity_cli`、备份命令行 `backup_cli`。
//! 主库是 PostgreSQL（各模块的 `pg` 子模块）；备份操作库 `backup_ops.db` 有意留在 SQLite（独立于主库，见 backup 模块说明）。
//!
//! 模块：schema 表结构 / store 连接与通用 / devices 设备档案 / templates_store 模板与版本 / device_import 名单两步预检 /
//! ferry_import 摆渡导入 / ferry_link 链路心跳 / events 异常事件 / ledger 判定引擎 / photos 照片 / config_publish 配置下发 /
//! reporting 矩阵与报表（页面与 API 同源）/ scope 事业部范围 / identity 身份映射 / worker 后台车道 / web 管理端页面 /
//! labels 二维码标签 PDF / backup 备份 / restore 恢复与重放 / api_tokens 与 api 对外只读 API / durable_fs 文件与目录落盘。

pub mod api;
pub mod audit_trail;
pub mod corrections;
pub mod flag_review;
pub mod exemption_batches;
pub mod template_drafts;
pub mod monthly_package;
pub mod workbench;
pub mod upload_metrics;
pub mod api_tokens;
pub mod backup;
pub mod collector_settings;
pub mod config_publish;
pub mod device_import;
pub mod device_profile;
pub mod devices;
pub mod durable_fs;
pub mod events;
pub mod ferry_import;
pub mod ferry_link;
pub mod ferry_pickup;
pub mod identity;
pub mod labels;
pub mod main_side;
pub mod maintenance_plans;
pub mod ledger;
pub mod photos;
pub mod photo_rotation;
pub mod pg;
pub mod pilot;
pub mod plate_waivers;
pub mod report_jobs;
pub mod reporting;
pub mod restore;
pub mod retention;
pub mod scope;
pub mod sheets;
pub mod store;
pub mod templates_store;
pub mod trial_purge;
pub mod watchdog;
pub mod web;
pub mod worker;

use std::path::{Path, PathBuf};

pub use web::{AppState, router};
/// 主系统进程的 PostgreSQL 版入口（工单 #43 接线切换）：命令行 `main worker` / `main backup-worker` 用这两个。
pub use main_side::run_backup_worker as run_backup_worker_pg;
pub use worker::pg::run_worker as run_worker_pg;

/// 主系统配置（环境变量）。
#[derive(Debug, Clone)]
pub struct MainConfig {
    /// 数据目录（照片、摆渡归档、汇总包、备份操作库）：MAIN_DATA，默认 ./data/main
    pub data_dir: PathBuf,
    /// 外→内摆渡收件箱：FERRY_INBOX，默认 ./bus/inbox
    pub ferry_inbox: PathBuf,
    /// 内→外配置发件箱：CONFIG_OUTBOX，默认 ./bus/config-outbox
    pub config_outbox: PathBuf,
    /// 两端共享的摆渡口令：FERRY_PASSPHRASE（必填）
    pub passphrase: String,
    /// 网页监听地址：MAIN_BIND，默认 127.0.0.1:5002（#31 安全默认：只听本机，容器内网按需显式设 0.0.0.0:5002 且不映射宿主机端口）
    pub bind: String,
    /// 网关共享口令：AUTH_GATEWAY_SECRET（必填）
    pub gateway_secret: String,
    /// 采集端对外地址（设备详情页给出填表链接用）：COLLECTOR_PUBLIC_URL
    pub collector_public_url: String,
    /// Authelia 门户的退出地址：AUTHELIA_LOGOUT_URL
    pub logout_url: String,
}

/// 主系统默认监听地址（#31 第 2 条：仅本机回环，防止绕过 Authelia 网关直连主系统）。
pub const DEFAULT_MAIN_BIND: &str = "127.0.0.1:5002";

impl MainConfig {
    /// 从环境变量读取配置。
    pub fn from_env() -> anyhow::Result<Self> {
        let gateway_secret = std::env::var("AUTH_GATEWAY_SECRET").unwrap_or_default();
        anyhow::ensure!(!gateway_secret.is_empty(), "未设置环境变量 AUTH_GATEWAY_SECRET（网关与主系统之间的共享口令）");
        Ok(MainConfig {
            data_dir: ei_core::env_path("MAIN_DATA", "./data/main"),
            ferry_inbox: ei_core::env_path("FERRY_INBOX", "./bus/inbox"),
            config_outbox: ei_core::env_path("CONFIG_OUTBOX", "./bus/config-outbox"),
            passphrase: ei_core::ferry_package::passphrase_from_env()?,
            bind: std::env::var("MAIN_BIND").ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| DEFAULT_MAIN_BIND.into()),
            gateway_secret,
            collector_public_url: std::env::var("COLLECTOR_PUBLIC_URL").unwrap_or_else(|_| "http://localhost:5001".into()),
            logout_url: std::env::var("AUTHELIA_LOGOUT_URL").unwrap_or_else(|_| "#".into()),
        })
    }
}

/// 启动网页进程（只做收妥/查看；重活在后台进程）。
pub async fn serve(config: MainConfig) -> anyhow::Result<()> {
    // 主系统业务库是 PostgreSQL（工单 #43）：网页进程只用应用账号连库、核对表结构已是最新，不建表（建表归 `main pg migrate`）。
    // 同步驱动建池、核对放到阻塞线程池（不在 tokio 异步线程上用同步连接）。
    let mut pg_config = pg::PgConfig::from_env()?;
    pg_config.migrator = None;
    let db = tokio::task::spawn_blocking(move || pg::Db::connect(&pg_config)).await??;
    let keep = db.clone();
    let listener = tokio::net::TcpListener::bind(&config.bind).await?;
    tracing::info!("主系统网页进程监听 {}", config.bind);
    // 带上连接来源地址：只读 API 的调用审计要记来源（#5 第 6 条）
    let served = axum::serve(listener, router(AppState::new(config).with_db(db)).into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
    // 连接池最后一份在阻塞线程里放掉（同步驱动的连接不在异步线程上关）
    let _ = tokio::task::spawn_blocking(move || drop(keep)).await;
    served?;
    Ok(())
}

/// 种子用的操作人。
const SEED_ACTOR: &str = "种子脚本";

/// 演示身份映射（对应 deploy/authelia 里的演示用户；newcomer 故意不建，用来验收「无映射只给无权限页」）。
const DEMO_IDENTITIES: &[(&str, &str, &str, &[&str])] = &[
    ("it_admin", "演示管理员（信息技术部）", identity::ROLE_ADMIN, &[]),
    ("dept_lead", "演示设备部门", identity::ROLE_DEPARTMENT, &[]),
    ("staff_multi", "演示设备员（兼管两个事业部）", identity::ROLE_DIVISION_STAFF, &["精密加工事业部", "重型装配事业部"]),
    ("staff_jj", "演示设备员（精密加工）", identity::ROLE_DIVISION_STAFF, &["精密加工事业部"]),
    ("staff_zp", "演示设备员（重型装配）", identity::ROLE_DIVISION_STAFF, &["重型装配事业部"]),
];

/// 种子（工单 #43）：导入样例模板与样例设备名单（按编号幂等）、可选演示映射、发一次配置包，可重复执行；
/// 模板与设备在一个写事务里（可整段重跑），配置包在提交后另发。
pub fn seed_pg(config: &MainConfig, client: &mut postgres::Client, sample_dir: &Path, demo_identities: bool) -> anyhow::Result<()> {
    let today = ei_core::calendar::factory_now().date_naive();
    let template_bytes = std::fs::read(sample_dir.join("样例点检表模板-数控机床.xlsx"))?;
    let device_bytes = std::fs::read(sample_dir.join("样例设备名单.xlsx"))?;
    let (name, items) = templates_store::parse_template(&template_bytes, "样例点检表模板").map_err(|e| anyhow::anyhow!(e.0))?;
    let rows = device_import::parse_rows(&device_bytes).map_err(|e| anyhow::anyhow!(e.0))?;
    pg::write_tx(client, "种子", |tx| {
        templates_store::pg::publish_version(tx, &name, items.clone(), SEED_ACTOR, "样例模板（种子）", true)?;
        for (line, code, parsed) in &rows {
            let sheet = parsed.clone().map_err(|e| anyhow::anyhow!("样例名单第 {line} 行（{code}）{e}"))?;
            if devices::pg::find_active_by_code(tx, &sheet.code)?.is_some() {
                continue; // 已有：种子不改已有档案（可重复执行）
            }
            let template_id = device_import::pg::find_template_id(tx, &sheet.template_name)?;
            devices::pg::create_device(
                tx,
                &devices::NewDevice {
                    code: sheet.code.clone(),
                    name: sheet.name.unwrap_or_default(),
                    division: sheet.division,
                    team: sheet.team.unwrap_or_default(),
                    category: sheet.category.unwrap_or_default(),
                    template_id,
                    shift_plan: sheet.shift_plan,
                    status: sheet.status,
                },
                SEED_ACTOR,
                today,
            )?;
        }
        if demo_identities {
            for (username, display, role, divisions) in DEMO_IDENTITIES {
                if identity::pg::find_mapping(tx, username)?.is_none() {
                    let divisions: Vec<String> = divisions.iter().map(|d| d.to_string()).collect();
                    identity::pg::save_mapping(tx, username, role, &divisions, true, display, "演示映射（种子）", SEED_ACTOR)?;
                }
            }
        }
        Ok(())
    })?;
    config_publish::pg::publish_if_changed(config, client, &ei_core::calendar::factory_now(), true)?;
    tracing::info!("种子完成（PostgreSQL）：样例模板、样例设备{}，已发配置包", if demo_identities { "、演示身份映射" } else { "" });
    Ok(())
}

/// 种子命令行（`main seed`，PostgreSQL 版）：用应用账号连库，核对表结构已是最新后跑 [`seed_pg`]。
pub fn seed_cli(config: &MainConfig, sample_dir: &Path, demo_identities: bool) -> anyhow::Result<()> {
    let mut client = cli_client("seed")?;
    seed_pg(config, &mut client, sample_dir, demo_identities)
}

/// 命令行用的一条应用账号连接（后台口径），连上先核对表结构已是最新（不建表）。
fn cli_client(purpose: &str) -> anyhow::Result<postgres::Client> {
    let mut client = main_side::connect_app(&pg::PgConfig::from_env()?, purpose)?;
    pg::migrate::verify_schema(&mut client, &pg::migrate::main_migrations())?;
    Ok(client)
}

/// 身份映射命令行（初次部署时给第一个管理员建映射，之后在页面上维护）：
/// `set <用户名> --role 管理员|设备部门|事业部设备员 [--division X ...] [--name 显示名]` / `list` / `disable <用户名>`。
pub fn identity_cli(args: &[String]) -> anyhow::Result<()> {
    let mut client = cli_client("identity")?;
    match args.first().map(String::as_str) {
        Some("list") => {
            for (account, active, ..) in identity::pg::list_mappings(&mut client)? {
                println!(
                    "{}\t{}\t{}\t{}",
                    account.username,
                    account.role,
                    account.divisions.join("、"),
                    if active { "启用" } else { "停用" }
                );
            }
            Ok(())
        }
        Some("disable") => {
            let username = args.get(1).ok_or_else(|| anyhow::anyhow!("用法：disable <用户名>"))?;
            pg::write_tx(&mut client, "停用身份映射", |tx| identity::pg::disable_mapping(tx, username, "命令行"))
        }
        Some("set") => {
            let username = args.get(1).ok_or_else(|| anyhow::anyhow!("用法：set <用户名> --role 角色 [--division 事业部 ...] [--name 显示名]"))?;
            let (mut role, mut name, mut divisions) = (String::new(), String::new(), Vec::new());
            let mut rest = args[2..].iter();
            while let Some(flag) = rest.next() {
                let value = rest.next().cloned().unwrap_or_default();
                match flag.as_str() {
                    "--role" => role = value,
                    "--division" => divisions.push(value),
                    "--name" => name = value,
                    other => anyhow::bail!("不认识的参数 {other}"),
                }
            }
            pg::write_tx(&mut client, "建立身份映射", |tx| identity::pg::save_mapping(tx, username, &role, &divisions, true, &name, "命令行建立", "命令行"))
        }
        _ => anyhow::bail!("用法：identity set|list|disable …"),
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_audit;
#[cfg(test)]
mod tests_review;
#[cfg(test)]
mod tests_devgov;
#[cfg(test)]
mod tests_tpl;
#[cfg(test)]
mod tests_maintenance;
#[cfg(test)]
mod tests_monthly;
#[cfg(test)]
mod tests_bench;
#[cfg(test)]
mod tests_upload;
#[cfg(test)]
mod tests_pilot;
#[cfg(test)]
mod tests_collector;
#[cfg(test)]
mod tests_pg43;
#[cfg(test)]
mod tests_pg43_api;
#[cfg(test)]
mod tests_pg42;
#[cfg(test)]
mod tests_pgweb;
#[cfg(test)]
mod tests_report_jobs;
#[cfg(test)]
mod tests_pg47;
#[cfg(test)]
mod tests_scale;
#[cfg(test)]
mod tests_t55;
#[cfg(test)]
mod tests_t27_30;
#[cfg(test)]
mod tests_recovery;
#[cfg(test)]
mod tests_retention;
#[cfg(test)]
mod tests_t57;
#[cfg(test)]
mod tests_t61;
#[cfg(test)]
mod tests_t65;
#[cfg(test)]
mod tests_t68;
#[cfg(test)]
mod tests_t66;
#[cfg(test)]
mod tests_t67;
#[cfg(test)]
mod tests_t87;
#[cfg(test)]
mod tests_t88;
#[cfg(test)]
mod tests_t89;
#[cfg(test)]
mod tests_fast_reads;
#[cfg(test)]
mod tests_mishaps;
#[cfg(test)]
mod tests_t99;
#[cfg(test)]
mod tests_t70;
#[cfg(test)]
mod tests_t72;
#[cfg(test)]
mod tests_t75;
#[cfg(test)]
mod tests_t76;
#[cfg(test)]
mod tests_t77;
#[cfg(test)]
mod tests_t78;
#[cfg(test)]
mod tests_t79;
#[cfg(test)]
mod tests_t74;
#[cfg(test)]
mod tests_expect;
#[cfg(test)]
mod tests_t82;

/// 备份命令行（在新机器/干净环境上恢复用；环境变量与主系统相同）：
///   `list`                                   列出备份点
///   `run [--new-disk]`                       立即备份一次（手动）；备份盘换了新的，第一次带 --new-disk（backup::disk）
///   `verify <备份编号> [--full]`              校验一个备份点（--full 连照片也逐个重算 SHA-256）
///   `restore <备份编号> [--backup-dir 目录] [--yes]`  恢复，流程与页面上的恢复相同（restore::restore_backup）；
///                                            不带 --yes 只打印将要做什么、不动数据（命令行的「二次确认」）
///   `replay --since '<厂区时间 YYYY-MM-DD HH:MM>' [--yes]`  只重放那一刻之后归档的摆渡包（数据库按时间点恢复之后用，#87 ②）
pub fn backup_cli(config: &MainConfig, args: &[String]) -> anyhow::Result<()> {
    let flag_value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    // PostgreSQL 版（工单 #43）：编排在 backup::pg::PgBackup，后台侧动作用 main_side 的正式实现。
    // 导出用应用账号（MAIN_PG_URL）；恢复写回要迁移账号（MAIN_PG_MIGRATE_URL，只给备份进程与命令行）。
    let pg_config = pg::PgConfig::from_env()?;
    let side = main_side::PgMainSide { config, pg: &pg_config };
    let runner = backup::pg::PgBackup { config, pg: &pg_config, side: &side };
    // 换机恢复：备份目录里的公钥本机还不认时，备份点进不了清单，把该怎么办说清楚（#87 ①）
    let key_hint = |directory: Option<String>| -> anyhow::Result<()> {
        let location = match directory {
            Some(directory) => directory.into(),
            None => backup::load_settings(&backup::open_ops(config)?, config)?.backup_dir,
        };
        let trusted = backup::pg::load_verify_keys(&backup::pg::key_location(config)).unwrap_or_default();
        if let Some(hint) = backup::pg::untrusted_key_hint(&location, &trusted) {
            println!("{hint}");
        }
        Ok(())
    };
    // 要动备份目录或主库的命令：先拿到独占，免得与备份进程互相踩；上一条命令半路被掐断留下的状态先处置掉
    let take_exclusive = || -> anyhow::Result<backup::exclusive::Exclusive> {
        let taken = backup::exclusive::take_or_wait(&config.data_dir, backup::exclusive::COMMAND_WAIT)?;
        runner.settle_interrupted()?;
        Ok(taken)
    };
    match args.first().map(String::as_str) {
        Some("list") => {
            runner.sync_catalog(flag_value("--backup-dir").as_deref().map(Path::new))?;
            key_hint(flag_value("--backup-dir"))?;
            for run in backup::list_runs(&backup::open_ops(config)?, 200)? {
                println!("{}\t{}\t{}\t{}\t{}\t{}", run.id, run.trigger_name, run.state_name, run.total_text, run.verify_state.unwrap_or_default(), run.location);
            }
            Ok(())
        }
        Some("run") => {
            let _exclusive = take_exclusive()?;
            if args.iter().any(|a| a == "--new-disk") {
                let ops = backup::open_ops(config)?;
                let location = backup::load_settings(&ops, config)?.backup_dir;
                backup::disk::forget(&ops, &location)?;
                println!("按换了新的备份盘处理：在 {} 重新开始备份", location.display());
            }
            let outcome = runner.create_backup(backup::TRIGGER_MANUAL, "命令行", true, &[])?;
            println!("{}", outcome.summary);
            anyhow::ensure!(outcome.ok, "备份失败");
            Ok(())
        }
        Some("verify") => {
            let id = args.get(1).ok_or_else(|| anyhow::anyhow!("用法：verify <备份编号> [--full]"))?;
            let _exclusive = take_exclusive()?;
            let problems = runner.verify_backup(id, args.iter().any(|a| a == "--full"))?;
            anyhow::ensure!(problems.is_empty(), "校验不通过：{}", problems.join("；"));
            println!("校验通过");
            Ok(())
        }
        Some("restore") => {
            let id = args.get(1).ok_or_else(|| anyhow::anyhow!("用法：restore <备份编号> [--backup-dir 目录] [--yes]"))?;
            if let Some(dir) = flag_value("--backup-dir") {
                runner.sync_catalog(Some(Path::new(&dir)))?;
            }
            if !args.iter().any(|a| a == "--yes") {
                println!("将把主系统数据库与 {} 下的文件恢复到备份点 {id}（恢复前会自动备份当前状态）。确认无误请加 --yes 再执行。", config.data_dir.display());
                return Ok(());
            }
            let _exclusive = take_exclusive()?;
            let outcome = restore::pg::restore_backup(&runner, id, "命令行", None)?;
            println!("{}", outcome.summary);
            if !outcome.ok {
                key_hint(flag_value("--backup-dir"))?;
            }
            anyhow::ensure!(outcome.ok, "恢复失败");
            Ok(())
        }
        Some("replay") => {
            let since = flag_value("--since").ok_or_else(|| anyhow::anyhow!("用法：replay --since '2026-12-27 08:00' [--yes]"))?;
            if !args.iter().any(|a| a == "--yes") {
                println!("将把 {since} 起归档的摆渡包重新导入一遍（库里已有的记录不会重复入账，不停服务）。确认无误请加 --yes 再执行。");
                return Ok(());
            }
            let _exclusive = take_exclusive()?;
            println!("{}", runner.replay_since(&since, "命令行")?);
            Ok(())
        }
        _ => anyhow::bail!("用法：backup list|run [--new-disk]|verify <编号> [--full]|restore <编号> [--backup-dir 目录] [--yes]|replay --since '时刻' [--yes]"),
    }
}
