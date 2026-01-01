//! 设备点检主系统（内网）—— 工单 #18 一期 Rust 重写；#19 二期补备份恢复、二维码令牌管理全套与标签打印、对外只读 API；
//! #20 三期补平台治理、模板导入核对、点检月汇总包、待办工作台、照片轮换、上传耗时（三期各块模块见 schema 迁移第 4–11 版）。
//!
//! 在双端架构里的位置：
//!   【采集端（外网）】─摆渡包→ 模拟摆渡 ─→【主系统（内网，本 crate）】─配置包→ 模拟摆渡 ─→【采集端】
//! 主系统是数据的权威落点：摆渡包导入、判定引擎（按时/逾期/漏检/免检）、异常事件、照片事后校验、管理端页面。
//! 管理端前置 Authelia（只挡管理端，采集端不加）：认证归 Authelia，授权归本应用（identity）。
//!
//! 进程形态（单二进制多角色，见 ei-app）：网页进程 `serve`、后台进程 `run_worker`（导入车道 + 照片车道 + 定时线程）、
//! 备份车道独立进程 `run_backup_worker`（备份、校验、恢复与重放）、种子 `seed`、身份映射命令行 `identity_cli`、备份命令行 `backup_cli`。
//!
//! 模块：schema 表结构 / store 连接与通用 / devices 设备档案 / templates_store 模板与版本 / device_import 名单两步预检 /
//! ferry_import 摆渡导入 / ferry_link 链路心跳 / events 异常事件 / ledger 判定引擎 / photos 照片 / config_publish 配置下发 /
//! reporting 矩阵与报表（页面与 API 同源）/ scope 事业部范围 / identity 身份映射 / worker 后台车道 / web 管理端页面 /
//! labels 二维码标签 PDF / backup 备份 / restore 恢复与重放 / api_tokens 与 api 对外只读 API。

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
pub mod devices;
pub mod events;
pub mod ferry_import;
pub mod ferry_link;
pub mod identity;
pub mod labels;
pub mod ledger;
pub mod photos;
pub mod photo_rotation;
pub mod pilot;
pub mod plate_waivers;
pub mod reporting;
pub mod restore;
pub mod scope;
pub mod schema;
pub mod store;
pub mod templates_store;
pub mod trial_purge;
pub mod web;
pub mod worker;

use std::path::{Path, PathBuf};

pub use web::{AppState, router};
pub use worker::{run_backup_worker, run_worker};

/// 主系统配置（环境变量）。
#[derive(Debug, Clone)]
pub struct MainConfig {
    /// 数据目录（main.db、fingerprints.db、照片、摆渡归档）：MAIN_DATA，默认 ./data/main
    pub data_dir: PathBuf,
    /// 外→内摆渡收件箱：FERRY_INBOX，默认 ./bus/inbox
    pub ferry_inbox: PathBuf,
    /// 内→外配置发件箱：CONFIG_OUTBOX，默认 ./bus/config-outbox
    pub config_outbox: PathBuf,
    /// 两端共享的摆渡口令：FERRY_PASSPHRASE（必填）
    pub passphrase: String,
    /// 网页监听地址：MAIN_BIND，默认 0.0.0.0:5002
    pub bind: String,
    /// 网关共享口令：AUTH_GATEWAY_SECRET（必填）
    pub gateway_secret: String,
    /// 采集端对外地址（设备详情页给出填表链接用）：COLLECTOR_PUBLIC_URL
    pub collector_public_url: String,
    /// Authelia 门户的退出地址：AUTHELIA_LOGOUT_URL
    pub logout_url: String,
}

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
            bind: std::env::var("MAIN_BIND").unwrap_or_else(|_| "0.0.0.0:5002".into()),
            gateway_secret,
            collector_public_url: std::env::var("COLLECTOR_PUBLIC_URL").unwrap_or_else(|_| "http://localhost:5001".into()),
            logout_url: std::env::var("AUTHELIA_LOGOUT_URL").unwrap_or_else(|_| "#".into()),
        })
    }
}

/// 启动网页进程（只做收妥/查看；重活在后台进程）。
pub async fn serve(config: MainConfig) -> anyhow::Result<()> {
    store::open_main(&config)?; // 先建好库表，迁移失败启动即报错
    store::open_fingerprints(&config)?;
    let listener = tokio::net::TcpListener::bind(&config.bind).await?;
    tracing::info!("主系统网页进程监听 {}", config.bind);
    // 带上连接来源地址：只读 API 的调用审计要记来源（#5 第 6 条）
    axum::serve(listener, router(AppState::new(config)).into_make_service_with_connect_info::<std::net::SocketAddr>()).await?;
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

/// 种子：导入样例模板与样例设备名单（按编号幂等）、可选演示映射、发一次配置包。可重复执行。
pub fn seed(config: &MainConfig, sample_dir: &Path, demo_identities: bool) -> anyhow::Result<()> {
    let mut connection = store::open_main(config)?;
    store::open_fingerprints(config)?;
    let today = ei_core::calendar::factory_now().date_naive();
    let template_bytes = std::fs::read(sample_dir.join("样例点检表模板-数控机床.xlsx"))?;
    let device_bytes = std::fs::read(sample_dir.join("样例设备名单.xlsx"))?;
    let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let (name, items) = templates_store::parse_template(&template_bytes, "样例点检表模板").map_err(|e| anyhow::anyhow!(e.0))?;
    templates_store::publish_version(&transaction, &name, items, SEED_ACTOR, "样例模板（种子）", true)?;
    for (line, code, parsed) in device_import::parse_rows(&device_bytes).map_err(|e| anyhow::anyhow!(e.0))? {
        let sheet = parsed.map_err(|e| anyhow::anyhow!("样例名单第 {line} 行（{code}）{e}"))?;
        if devices::find_active_by_code(&transaction, &sheet.code)?.is_some() {
            continue; // 已有：种子不改已有档案（可重复执行）
        }
        let template_id = device_import::find_template_id(&transaction, &sheet.template_name)?;
        devices::create_device(
            &transaction,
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
            if identity::find_mapping(&transaction, username)?.is_none() {
                let divisions: Vec<String> = divisions.iter().map(|d| d.to_string()).collect();
                identity::save_mapping(&transaction, username, role, &divisions, true, display, "演示映射（种子）", SEED_ACTOR)?;
            }
        }
    }
    transaction.commit()?;
    config_publish::publish_if_changed(config, &connection, &ei_core::calendar::factory_now(), true)?;
    tracing::info!("种子完成：样例模板、样例设备{}，已发配置包", if demo_identities { "、演示身份映射" } else { "" });
    Ok(())
}

/// 身份映射命令行（初次部署时给第一个管理员建映射，之后在页面上维护）：
/// `set <用户名> --role 管理员|设备部门|事业部设备员 [--division X ...] [--name 显示名]` / `list` / `disable <用户名>`。
pub fn identity_cli(config: &MainConfig, args: &[String]) -> anyhow::Result<()> {
    let connection = store::open_main(config)?;
    match args.first().map(String::as_str) {
        Some("list") => {
            for (account, active, ..) in identity::list_mappings(&connection)? {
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
            identity::disable_mapping(&connection, username, "命令行")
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
            identity::save_mapping(&connection, username, &role, &divisions, true, &name, "命令行建立", "命令行")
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
mod tests_scale;

/// 备份命令行（在新机器/干净环境上恢复用；环境变量与主系统相同）：
///   `list`                                   列出备份点
///   `run`                                    立即备份一次（手动）
///   `verify <备份编号> [--full]`              校验一个备份点（--full 连照片也逐个重算 SHA-256）
///   `restore <备份编号> [--backup-dir 目录] [--yes]`  恢复，流程与页面上的恢复相同（restore::restore_backup）；
///                                            不带 --yes 只打印将要做什么、不动数据（命令行的「二次确认」）
pub fn backup_cli(config: &MainConfig, args: &[String]) -> anyhow::Result<()> {
    let flag_value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    match args.first().map(String::as_str) {
        Some("list") => {
            backup::sync_catalog(config, flag_value("--backup-dir").as_deref().map(Path::new))?;
            for run in backup::list_runs(&backup::open_ops(config)?, 200)? {
                println!("{}\t{}\t{}\t{}\t{}\t{}", run.id, run.trigger_name, run.state_name, run.total_text, run.verify_state.unwrap_or_default(), run.location);
            }
            Ok(())
        }
        Some("run") => {
            let outcome = backup::create_backup(config, backup::TRIGGER_MANUAL, "命令行", true, &[])?;
            println!("{}", outcome.summary);
            anyhow::ensure!(outcome.ok, "备份失败");
            Ok(())
        }
        Some("verify") => {
            let id = args.get(1).ok_or_else(|| anyhow::anyhow!("用法：verify <备份编号> [--full]"))?;
            let problems = backup::verify_backup(config, id, args.iter().any(|a| a == "--full"))?;
            anyhow::ensure!(problems.is_empty(), "校验不通过：{}", problems.join("；"));
            println!("校验通过");
            Ok(())
        }
        Some("restore") => {
            let id = args.get(1).ok_or_else(|| anyhow::anyhow!("用法：restore <备份编号> [--backup-dir 目录] [--yes]"))?;
            if let Some(dir) = flag_value("--backup-dir") {
                backup::sync_catalog(config, Some(Path::new(&dir)))?;
            }
            if !args.iter().any(|a| a == "--yes") {
                println!("将把 {} 下的主系统数据恢复到备份点 {id}（恢复前会自动备份当前状态）。确认无误请加 --yes 再执行。", config.data_dir.display());
                return Ok(());
            }
            let outcome = restore::restore_backup(config, id, "命令行", None)?;
            println!("{}", outcome.summary);
            anyhow::ensure!(outcome.ok, "恢复失败");
            Ok(())
        }
        _ => anyhow::bail!("用法：backup list|run|verify <编号> [--full]|restore <编号> [--backup-dir 目录] [--yes]"),
    }
}
