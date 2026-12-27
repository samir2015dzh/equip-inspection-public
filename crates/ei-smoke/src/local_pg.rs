//! 本地冒烟与恢复演练用的主系统 PostgreSQL 库（工单 #43 起主系统只走 PostgreSQL）。
//!
//! 每套本地环境建一个独立的库和一对账号（迁移账号、应用账号），口径与 ei-main 的测试夹具 pg::testing 一致：
//! 迁移账号是库与表的主人，只给 `main pg migrate`、命令行恢复、备份进程（恢复写回）与试运行清库用；
//! 其余进程只拿应用账号。名字带时间戳与进程号，多次冒烟、并行任务互不干扰；收尾删库删账号（--keep 时保留）。
//!
//! 管理连接：环境变量 SMOKE_PG_ADMIN_URL（没设时用 EI_TEST_PG_URL），要能建库建账号，如
//! `postgres://postgres:密码@127.0.0.1:5432/postgres`。只支持 TCP 主机（连接串里给主机与端口）。

use anyhow::{Context, anyhow, bail};
use postgres::config::Host;
use postgres::{Config, NoTls};

pub struct SmokeDb {
    admin: Config,
    name: String,
    /// 应用账号连接串（MAIN_PG_URL）
    pub app_url: String,
    /// 迁移账号连接串（MAIN_PG_MIGRATE_URL）
    pub migrate_url: String,
    keep: bool,
}

fn admin_url() -> anyhow::Result<String> {
    for key in ["SMOKE_PG_ADMIN_URL", "EI_TEST_PG_URL"] {
        if let Ok(url) = std::env::var(key) {
            if !url.trim().is_empty() {
                return Ok(url);
            }
        }
    }
    bail!("本地冒烟要一个能建库建账号的 PostgreSQL 管理连接：请设环境变量 SMOKE_PG_ADMIN_URL（或 EI_TEST_PG_URL），如 postgres://postgres:密码@127.0.0.1:5432/postgres")
}

impl SmokeDb {
    /// 建空库与一对账号（还没迁移：迁移由 `main pg migrate` 命令自己跑，冒烟顺带验这条发版步骤）。
    pub fn create(keep: bool) -> anyhow::Result<SmokeDb> {
        let admin: Config = admin_url()?.parse().context("PostgreSQL 管理连接串无效")?;
        let host = match admin.get_hosts().first() {
            Some(Host::Tcp(host)) => host.clone(),
            _ => bail!("PostgreSQL 管理连接串要写 TCP 主机（如 127.0.0.1）"),
        };
        let port = admin.get_ports().first().copied().unwrap_or(5432);
        let suffix = format!("{}{}", chrono::Utc::now().format("%Y%m%d%H%M%S%3f"), std::process::id());
        let name = format!("ei_smoke_{suffix}");
        let (migrator, app) = (format!("{name}_mig"), format!("{name}_app"));
        let password = format!("pw{suffix}");
        let mut client = admin.connect(NoTls).context("连 PostgreSQL 管理连接（SMOKE_PG_ADMIN_URL / EI_TEST_PG_URL）")?;
        client.batch_execute(&format!(
            "CREATE ROLE {migrator} LOGIN PASSWORD '{password}';
             CREATE ROLE {app} LOGIN PASSWORD '{password}';
             GRANT {migrator} TO CURRENT_USER;"
        ))?;
        client.batch_execute(&format!(
            // 按字节序排序：与 deploy/postgres/bootstrap.sql 同一写法，不是这样建的库主系统拒绝建表
            "CREATE DATABASE {name} OWNER {migrator} TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER libc LC_COLLATE 'C' LC_CTYPE 'C.UTF-8'"
        ))?;
        let mut in_db = admin.clone();
        in_db.dbname(&name);
        in_db.connect(NoTls).context("连冒烟库")?.batch_execute(&format!(
            "REVOKE ALL ON DATABASE {name} FROM PUBLIC;
             GRANT CONNECT ON DATABASE {name} TO {app};
             ALTER SCHEMA public OWNER TO {migrator};
             REVOKE CREATE ON SCHEMA public FROM PUBLIC;"
        ))?;
        let url = |role: &str| format!("postgres://{role}:{password}@{host}:{port}/{name}");
        Ok(SmokeDb { app_url: url(&app), migrate_url: url(&migrator), admin, name, keep })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn cleanup(&self) -> anyhow::Result<()> {
        let mut client = self.admin.connect(NoTls).map_err(|e| anyhow!("连管理库：{e}"))?;
        client.batch_execute(&format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name))?;
        client.batch_execute(&format!("DROP ROLE IF EXISTS {0}_app; DROP ROLE IF EXISTS {0}_mig;", self.name))?;
        Ok(())
    }
}

impl Drop for SmokeDb {
    fn drop(&mut self) {
        if self.keep {
            println!("保留冒烟库 {}（--keep）：迁移账号连接串 {}", self.name, self.migrate_url);
        } else if let Err(error) = self.cleanup() {
            eprintln!("清理冒烟库 {} 失败：{error:#}", self.name);
        }
    }
}
