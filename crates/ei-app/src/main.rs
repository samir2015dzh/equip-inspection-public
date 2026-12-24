//! equip-inspection：设备点检系统的单二进制入口（#18 一期技术基线：单二进制部署）。
//!
//! 在双端架构里的位置：同一个可执行文件按子命令以不同角色运行——
//!   采集端（外网 VM）：collector serve / collector worker
//!   主系统（内网 VM）：main serve / main worker / main backup-worker / main seed / main identity
//!   模拟摆渡：ferry；演示网关证书：make-demo-cert；容器健康检查：healthcheck
//!
//! 取舍说明（交付记录同步写明）：选「单二进制多角色」而不是「采集端、主系统各一个二进制」——
//!   ① 镜像与发布物只有一份，compose 里各服务只是启动命令不同，与 Python 版「一个镜像多个命令」的运维形态一致；
//!   ② 双端共用的规则（班次、判定、摆渡包）只编译进一个产物，不会出现两端版本不一致；
//!   ③ 外网 VM 上同样带着主系统代码是代价：采集端部署时只运行 collector 子命令、只挂采集端数据卷，
//!      主系统的数据与密钥不进外网 VM，代码本身不含任何内网数据。正式部署若保密审查要求外网产物不含主系统代码，
//!      可按 crate 边界（ei-collector / ei-main 互不依赖）拆成两个二进制，业务代码不动。
//!
//! 进程划分（任务队列「车道」口径，见 ei_core::task_queue）：网页进程只做收妥/查看；后台进程消费任务队列做重活；
//! 备份类重活规划为独立进程（main backup-worker），不与导入/照片处理共用进程。

mod demo_cert;
mod ferry;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

const USAGE: &str = "用法：equip-inspection <子命令>
  collector serve                 采集端网页（外网，操作者扫码填表）
  collector worker [--once]       采集端后台进程（收配置包、打包摆渡、心跳）
  collector backup list|run|verify <编号>|restore <编号> [--backup-dir 目录] [--yes]
                                  采集端库备份与恢复（#58：升级前必备；采集端程序退版必须配库恢复）
  main serve                      主系统网页（内网管理端，经 Authelia 网关访问）
  main worker [--once]            主系统后台进程（导入车道 + 照片车道 + 定时判定）
  main backup-worker [--once]     主系统备份车道独立进程（定时/立即备份、完整校验、恢复与摆渡包重放）
  main backup list|run|verify <编号> [--full]|restore <编号> [--backup-dir 目录] [--yes]
                                  备份命令行（新机器/干净环境恢复用）
  main trial-purge (--devices 编号,… | --pilot-tag 标签) --operator 执行人 [--dry-run] [--confirm 清理试运行数据]
  main retention (status | plan | run --operator 执行人 --confirm 清理过期点检数据)   点检数据满保留期的到期清理（迁移账号）
                                  试运行数据清理（仅正式投产前；TRIAL_PURGE_DISABLED=1 后拒绝执行）
  main seed [样例目录]            导入样例模板与设备名单、演示身份映射（SEED_DEMO_IDENTITIES=1）、发配置包
  main identity set|list|disable  维护 Authelia 身份映射（初次部署给第一个管理员建映射）
  main pg migrate|check           主系统 PostgreSQL：用迁移账号建表授权 / 用应用账号核对库已是最新（迁移中，#41）
  main migrate-to-pg [--dry-run] [--workers N] [--sqlite-dir 目录] | verify | rollback-list --out 文件 | rollback-verify --list 文件
                                  一次切换：把 SQLite 旧库搬进 PostgreSQL 并校验 / 回切对账（#45，见 docs/cutover-postgres.md）
  ferry [--once]                  模拟摆渡（外→内、内→外两条通道）
  make-demo-cert <目录>           生成管理端网关演示用自签证书
  schema-version main|collector   打印这份程序的表结构版本（发版脚本用）
  healthcheck <http://主机:端口/路径>  容器健康检查（返回 200 才算健康）";

fn init_logging() {
    // 默认 info；RUST_LOG 可调整。输出到标准输出，由容器日志收集
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).with_target(false).init();
}

fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread().enable_all().build()?)
}

/// 最小 HTTP 健康检查（运行镜像里不装 curl）：GET 指定地址，状态码 200 返回 Ok。
fn healthcheck(url: &str) -> anyhow::Result<()> {
    let rest = url.strip_prefix("http://").ok_or_else(|| anyhow::anyhow!("只支持 http:// 地址"))?;
    let (host_port, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let mut stream = TcpStream::connect(host_port)?;
    // 健康检查 5 秒内必须有回应，否则判不健康
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(stream, "GET {path} HTTP/1.0\r\nHost: {host_port}\r\nConnection: close\r\n\r\n")?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let status_line = response.lines().next().unwrap_or_default();
    if status_line.split_whitespace().nth(1) == Some("200") {
        Ok(())
    } else {
        anyhow::bail!("不健康：{status_line}")
    }
}

fn main() -> anyhow::Result<()> {
    init_logging();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let once = words.contains(&"--once");
    match words.as_slice() {
        ["collector", "serve", ..] => {
            ei_core::security::enforce_production_guard("collector serve")?;
            let config = ei_collector::CollectorConfig::from_env()?;
            runtime()?.block_on(ei_collector::serve(config))
        }
        ["collector", "worker", ..] => {
            ei_core::security::enforce_production_guard("collector worker")?;
            ei_collector::run_worker(&ei_collector::CollectorConfig::from_env()?, once)
        }
        ["collector", "backup", ..] => {
            ei_core::security::enforce_production_guard("collector backup")?;
            ei_collector::backup::cli(&args[2..])
        }
        ["main", "serve", ..] => {
            ei_core::security::enforce_production_guard("main serve")?;
            let config = ei_main::MainConfig::from_env()?;
            runtime()?.block_on(ei_main::serve(config))
        }
        ["main", "worker", ..] => {
            ei_core::security::enforce_production_guard("main worker")?;
            ei_main::run_worker_pg(&ei_main::MainConfig::from_env()?, &ei_main::pg::PgConfig::from_env()?, once)
        }
        ["main", "backup-worker", ..] => {
            ei_core::security::enforce_production_guard("main backup-worker")?;
            ei_main::run_backup_worker_pg(&ei_main::MainConfig::from_env()?, &ei_main::pg::PgConfig::from_env()?, once)
        }
        ["main", "seed", rest @ ..] => {
            ei_core::security::enforce_production_guard("main seed")?;
            let sample_dir = rest.first().map(PathBuf::from).unwrap_or_else(|| ei_core::env_path("SAMPLE_DIR", "sample"));
            let demo = std::env::var("SEED_DEMO_IDENTITIES").as_deref() == Ok("1");
            ei_main::seed_cli(&ei_main::MainConfig::from_env()?, &sample_dir, demo)
        }
        ["main", "pg", ..] => {
            ei_core::security::enforce_production_guard("main pg")?;
            ei_main::pg::cli::cli(&args[2..])
        }
        ["main", "migrate-to-pg", ..] => {
            ei_core::security::enforce_production_guard("main migrate-to-pg")?;
            ei_main::migrate_to_pg::cli(&args[2..])
        }
        ["main", "identity", ..] => {
            ei_core::security::enforce_production_guard("main identity")?;
            ei_main::identity_cli(&args[2..])
        }
        ["main", "backup", ..] => {
            ei_core::security::enforce_production_guard("main backup")?;
            ei_main::backup_cli(&ei_main::MainConfig::from_env()?, &args[2..])
        }
        ["main", "retention", ..] => {
            ei_core::security::enforce_production_guard("main retention")?;
            ei_main::retention::pg::cli(&ei_main::MainConfig::from_env()?, &ei_main::pg::PgConfig::from_env()?, &args[2..])
        }
        ["main", "trial-purge", ..] => {
            ei_core::security::enforce_production_guard("main trial-purge")?;
            ei_main::trial_purge::pg::cli(&ei_main::MainConfig::from_env()?, &ei_main::pg::PgConfig::from_env()?, &args[2..])
        }
        ["ferry", ..] => {
            ei_core::security::enforce_production_guard("ferry")?;
            ferry::run(once)
        }
        ["make-demo-cert", target, ..] => demo_cert::make(&PathBuf::from(target)).map(|_| ()),
        ["healthcheck", url, ..] => healthcheck(url),
        // 发版脚本用：这份程序认得的表结构版本，判断退回上一版要不要连数据一起恢复（工单 #66 ⑤）
        ["schema-version", "main", ..] => {
            println!("{}", ei_main::pg::main_migrations().last().map_or(0, |m| m.version));
            Ok(())
        }
        ["schema-version", "collector", ..] => {
            println!("{}", ei_collector::store::MIGRATIONS.last().map_or(0, |m| m.version));
            Ok(())
        }
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}
