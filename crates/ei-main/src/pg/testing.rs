//! 测试夹具：每个用例一个独立的库和一对独立账号（迁移账号、应用账号），用完删掉。
//!
//! 连接：环境变量 EI_TEST_PG_URL 给一个能建库建账号的管理连接（如 `postgres://postgres:密码@localhost:5432/postgres`）。
//! 没设时：EI_REQUIRE_PG=1（CI 里这样设）直接失败，否则 [`TestDb::create`] 返回 None、用例打印一行跳过说明后返回，
//! 本机没装 PostgreSQL 也能跑其余测试。
//! 账号是整个数据库集群共用的，所以账号名与库名都带随机后缀，多个用例、多个 CI 任务并行互不干扰。

use super::migrate::DATABASE_LOCALE;
use super::{Db, Pool, SessionSettings, build_pool, grants, main_migrations, migrate};
use anyhow::Context;
use postgres::{Client, NoTls};
use rand::Rng;
use std::time::Duration;

/// 一个测试用的库。
pub struct TestDb {
    admin: postgres::Config,
    name: String,
    /// 迁移账号（库与表的主人）的连接参数
    pub migrator: postgres::Config,
    /// 应用账号的连接参数
    pub app: postgres::Config,
    /// 应用账号名
    pub app_role: String,
}

fn admin_config() -> Option<postgres::Config> {
    match std::env::var("EI_TEST_PG_URL") {
        Ok(url) if !url.trim().is_empty() => Some(url.parse().expect("EI_TEST_PG_URL 不是有效的 PostgreSQL 连接串")),
        _ => {
            assert!(
                std::env::var("EI_REQUIRE_PG").as_deref() != Ok("1"),
                "EI_REQUIRE_PG=1 但没设 EI_TEST_PG_URL：CI 里 PostgreSQL 用例不许跳过"
            );
            eprintln!("未设 EI_TEST_PG_URL，跳过 PostgreSQL 用例");
            None
        }
    }
}

impl TestDb {
    /// 建一个空库与一对账号（还没迁移）。没配测试库时返回 None。
    pub fn create_empty() -> Option<TestDb> {
        let admin = admin_config()?;
        let suffix: String = {
            let mut rng = rand::thread_rng();
            (0..12).map(|_| char::from(b"abcdefghijklmnopqrstuvwxyz0123456789"[rng.gen_range(0..36)])).collect()
        };
        let name = format!("ei_test_{suffix}");
        let migrator_role = format!("{name}_mig");
        let app_role = format!("{name}_app");
        let password = format!("pw_{suffix}");
        let mut client = admin.connect(NoTls).expect("连测试用 PostgreSQL（EI_TEST_PG_URL）");
        client
            .batch_execute(&format!(
                "CREATE ROLE {migrator_role} LOGIN PASSWORD '{password}';
                 CREATE ROLE {app_role} LOGIN PASSWORD '{password}';
                 GRANT {migrator_role} TO CURRENT_USER;"
            ))
            .expect("建测试账号");
        client.batch_execute(&format!("CREATE DATABASE {name} OWNER {migrator_role} {DATABASE_LOCALE}")).expect("建测试库");
        let mut in_db = admin.clone();
        in_db.dbname(&name);
        let mut db_client = in_db.connect(NoTls).expect("连测试库");
        db_client
            .batch_execute(&format!(
                "REVOKE ALL ON DATABASE {name} FROM PUBLIC;
                 GRANT CONNECT ON DATABASE {name} TO {app_role};
                 ALTER SCHEMA public OWNER TO {migrator_role};"
            ))
            .expect("设测试库权限");
        let mut migrator = in_db.clone();
        migrator.user(&migrator_role).password(password.as_str());
        let mut app = in_db;
        app.user(&app_role).password(password.as_str());
        Some(TestDb { admin, name, migrator, app, app_role })
    }

    /// 建库、迁移到最新、给应用账号授权。没配测试库时返回 None。
    pub fn create() -> Option<TestDb> {
        let db = Self::create_empty()?;
        let mut client = db.migrator_client();
        migrate(&mut client, &main_migrations()).expect("迁移");
        grants::grant_app(&mut client, &db.app_role).expect("授权");
        Some(db)
    }

    /// 迁移账号直连。
    pub fn migrator_client(&self) -> Client {
        self.migrator.connect(NoTls).expect("迁移账号连测试库")
    }

    /// 管理账号连到任意一个库（测「别人把库建错了」这类情形用）。
    pub fn admin_client(&self, database: &str) -> Client {
        let mut config = self.admin.clone();
        config.dbname(database);
        config.connect(NoTls).expect("管理账号连库")
    }

    /// 应用账号直连。
    pub fn app_client(&self) -> Client {
        self.app.connect(NoTls).expect("应用账号连测试库")
    }

    /// 应用账号连接池（会话设置同正式口径，等锁上限可调短方便测超时）。
    pub fn app_pool(&self, lock_timeout: Duration, max_size: u32) -> Pool {
        let settings = SessionSettings {
            application_name: "equip-main-test".into(),
            lock_timeout,
            idle_in_transaction: Duration::from_secs(60),
            statement_timeout: Some(Duration::from_secs(30)),
        };
        build_pool(&self.app, &settings, max_size).expect("建测试连接池")
    }

    /// 应用账号的 [`Db`] 句柄（网页、后台两个池）。
    pub fn db(&self) -> Db {
        Db::from_pools(self.app_pool(Duration::from_secs(5), 8), self.app_pool(Duration::from_secs(30), 4))
    }

    /// 库名。
    pub fn name(&self) -> &str {
        &self.name
    }

    fn cleanup(&self) -> anyhow::Result<()> {
        let mut client = self.admin.connect(NoTls).context("连管理库")?;
        client.batch_execute(&format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name))?;
        client.batch_execute(&format!("DROP ROLE IF EXISTS {0}_app; DROP ROLE IF EXISTS {0}_mig;", self.name))?;
        Ok(())
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            eprintln!("清理测试库 {} 失败：{error:#}", self.name);
        }
    }
}
