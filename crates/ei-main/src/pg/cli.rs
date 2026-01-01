//! 命令行：`main pg migrate` 建表与授权（迁移账号），`main pg check` 用应用账号核对库已是最新（#41）；
//! `main pg health` 用监控账号做一次健康检查（#46，巡检与定时任务用：有「异常」项退出码非 0）。
//!
//! 正式环境的用法：运维在发版时用迁移账号单独跑一次 migrate，应用进程只持有应用账号连接串（MAIN_PG_URL），
//! 启动时只核对、不建表。compose 演示环境里由一次性的 main-migrate 服务代跑。

use anyhow::Context;
use postgres::NoTls;

use super::{PgConfig, grants, main_migrations, migrate, verify_schema};

pub fn cli(args: &[String]) -> anyhow::Result<()> {
    if args.first().map(String::as_str) == Some("health") {
        // 只要监控账号（MAIN_PG_MONITOR_URL），不需要应用账号
        return health_cli();
    }
    let config = PgConfig::from_env()?;
    match args.first().map(String::as_str) {
        Some("migrate") => {
            let migrator = config
                .migrator
                .as_ref()
                .context("未设置环境变量 MAIN_PG_MIGRATE_URL（迁移账号的 PostgreSQL 连接串），不能建表")?;
            let mut client = migrator.connect(NoTls).context("用迁移账号连 PostgreSQL")?;
            let applied = migrate(&mut client, &main_migrations())?;
            grants::grant_app(&mut client, &config.app_role)?;
            println!("迁移完成：本次新执行 {applied} 版；已给应用账号 {} 下发权限", config.app_role);
            check(&config)
        }
        Some("check") => check(&config),
        _ => anyhow::bail!("用法：equip-inspection main pg migrate|check|health"),
    }
}

fn check(config: &PgConfig) -> anyhow::Result<()> {
    let mut client = config.app.connect(NoTls).context("用应用账号连 PostgreSQL")?;
    verify_schema(&mut client, &main_migrations())?;
    migrate::check_no_unfinished_move(&mut client)?;
    let version: i64 = client.query_one("SELECT max(version) FROM schema_migrations", &[])?.get(0);
    let tables: i64 = client
        .query_one(
            "SELECT count(*) FROM information_schema.tables WHERE table_schema IN ('public', 'fingerprints') AND table_type = 'BASE TABLE'",
            &[],
        )?
        .get(0);
    println!("库已是最新：第 {version} 版，{tables} 张表（应用账号可见）");
    Ok(())
}

fn health_cli() -> anyhow::Result<()> {
    let monitor = super::health::Monitor::from_env()?
        .context("未设置环境变量 MAIN_PG_MONITOR_URL（监控账号 equip_monitor 的 PostgreSQL 连接串），见 docs/postgres-ops.md")?;
    let report = monitor.report();
    print!("{}", report.to_text());
    anyhow::ensure!(report.overall != super::health::Level::Bad, "数据库健康检查有「异常」项，按上面的提示处置");
    Ok(())
}
