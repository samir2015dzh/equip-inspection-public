//! 网页接 PostgreSQL 的测试夹具（工单 #43 接线切换）：每个用例一个独立的 PostgreSQL 测试库（`pg::testing::TestDb`），
//! 用 [`crate::seed_pg`] 种同一套样例数据（样例模板 + 样例设备 8 台 + 演示身份映射），网页与只读 API 经 `AppState::with_db` 接上它。
//!
//! 夹具上的 `device`、`backdate`、`import`、`count`、`visit` 与本文件的 `pg_submission`、`pg_first_item_name` 供各测试文件造数与取数。
//! 没配测试库（未设 EI_TEST_PG_URL）时 [`pg_fixture`] 返回 None，用例直接返回。

use crate::devices::{self, Device};
use crate::ferry_import::Outcome;
use crate::pg::testing::TestDb;
use crate::pg::{Db, write_tx};
use crate::tests::GATEWAY_SECRET;
use crate::{MainConfig, templates_store};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::Duration;
use ei_core::calendar::{FactoryTime, Shift, factory_now, moment_text};
use ei_core::contract::{Record, ResultEntry, SubmissionRecord};
use postgres::Client;
use tower::ServiceExt;

/// 一套接 PostgreSQL 的临时主系统：配置（数据目录在临时目录里）、测试库、应用账号的两个连接池。
pub(crate) struct PgFixture {
    pub(crate) config: MainConfig,
    pub(crate) db: Db,
    pub(crate) test_db: TestDb,
    pub(crate) _dir: tempfile::TempDir,
}

/// 测试用主系统配置。
pub(crate) fn test_config(dir: &std::path::Path) -> MainConfig {
    MainConfig {
        data_dir: dir.join("main"),
        ferry_inbox: dir.join("bus/inbox"),
        config_outbox: dir.join("bus/config-outbox"),
        passphrase: "test-ferry-passphrase".into(),
        bind: "127.0.0.1:0".into(),
        gateway_secret: GATEWAY_SECRET.into(),
        collector_public_url: "http://collector.example".into(),
        logout_url: "#".into(),
    }
}

/// 期望值写明的用例的判定时刻：昨天 23:50。固定钟点，判定结果才不随运行的钟点变；取昨天，是为了不晚于真实时钟
/// （场景里的记录都在它之前收妥，不会出现「来自未来」的记录）。
pub(crate) fn settled_now() -> FactoryTime {
    ei_core::calendar::shift_times(factory_now().date_naive(), Shift::Night).starts_at - Duration::minutes(10)
}

/// 用例的「此刻」：真实时钟与当天厂区 12:00 取晚的那个。厂区零点到早班交接后护栏结束这段，
/// 昨天的夜班乃至中班还没出结论，按真实时钟断言「昨天某班已冻结为漏检」会失败；
/// 取不早于正午，昨天三班总已出结论，也不早于夹具按真实时钟建的数据。
pub(crate) fn test_now() -> FactoryTime {
    use chrono::TimeZone;
    let real = factory_now();
    let noon = real.date_naive().and_hms_opt(12, 0, 0).expect("正午是合法时刻");
    let noon = ei_core::calendar::factory_offset().from_local_datetime(&noon).single().expect("固定偏移没有歧义");
    real.max(noon)
}

/// 建库、迁移、授权、种子。没配测试库时返回 None。
pub(crate) fn pg_fixture() -> Option<PgFixture> {
    let test_db = TestDb::create()?;
    let dir = tempfile::tempdir().expect("临时目录");
    let config = test_config(dir.path());
    std::fs::create_dir_all(&config.data_dir).expect("数据目录");
    let db = test_db.db();
    crate::seed_pg(&config, &mut test_db.app_client(), &crate::tests::sample_dir(), true).expect("种子");
    Some(PgFixture { config, db, test_db, _dir: dir })
}

impl PgFixture {
    /// 应用账号直连（造数据、查结果用）。
    pub(crate) fn client(&self) -> Client {
        self.test_db.app_client()
    }

    /// 网页进程状态（接上本测试库）。
    pub(crate) fn state(&self) -> crate::AppState {
        crate::AppState::new(self.config.clone()).with_db(self.db.clone())
    }

    pub(crate) fn device(&self, code: &str) -> Device {
        devices::pg::find_active_by_code(&mut self.client(), code).expect("查设备").expect("样例设备存在")
    }

    /// 把设备建档时间往前推（判漏检用），返回改过之后的档案。
    pub(crate) fn backdate(&self, device: &Device, days: i64) -> Device {
        self.set_created_at(device, &(factory_now() - Duration::days(days)))
    }

    /// 把设备的建档时刻定在给定的一刻，返回改过之后的档案。期望值写明的用例用它：按真实时钟往前推的话，
    /// 建档当天哪几班算应检会随运行的钟点变。
    pub(crate) fn set_created_at(&self, device: &Device, moment: &FactoryTime) -> Device {
        write_tx(&mut self.client(), "改建档时间", |tx| devices::pg::backdate_created_at(tx, device.id, moment)).expect("改建档时间");
        self.device(&device.code)
    }

    /// 导入一条记录（与后台导入同一入口，按令牌校验）。
    pub(crate) fn import(&self, record: &Record) -> Outcome {
        crate::ferry_import::pg::import_record(&self.config, &mut self.client(), record, true).expect("导入不出库错误")
    }

    pub(crate) fn count(&self, sql: &str) -> i64 {
        self.client().query_one(sql, &[]).expect("计数").get(0)
    }

    /// 跑一轮主系统后台（与正式 `main worker --once` 同一入口：worker::pg::run_once）。
    pub(crate) fn run_worker(&self) {
        crate::worker::pg::run_once(&self.config, &self.db).expect("后台一轮");
    }

    /// 本测试库的连接参数（应用账号 + 迁移账号），备份进程等要自己连库的地方用。
    pub(crate) fn pg_config(&self) -> crate::pg::PgConfig {
        let session = |name: &str| crate::pg::SessionSettings {
            application_name: name.into(),
            lock_timeout: std::time::Duration::from_secs(30),
            idle_in_transaction: std::time::Duration::from_secs(60),
            statement_timeout: None,
        };
        crate::pg::PgConfig {
            app: self.test_db.app.clone(),
            migrator: Some(self.test_db.migrator.clone()),
            app_role: self.test_db.app_role.clone(),
            web_pool_size: 2,
            background_pool_size: 2,
            web: session("web"),
            background: session("background"),
        }
    }

    /// 跑一轮 PostgreSQL 版备份进程（backup::pg::PgBackup）：启动回收 + 一轮职责。
    /// 后台侧动作（通知、写回后放回任务、重放归档、下发配置）的正式实现归切换工单（#45/#47），这里用不做事的测试版。
    pub(crate) fn run_backup_worker(&self) {
        let pg = self.pg_config();
        let side = QuietSide;
        let backup = crate::backup::pg::PgBackup { config: &self.config, pg: &pg, side: &side };
        backup.recover_interrupted().expect("备份进程启动回收");
        backup.run_backup_duties().expect("备份进程一轮");
    }

    /// 执行一段 SQL（造数据用）。
    pub(crate) fn exec(&self, sql: &str) {
        self.client().batch_execute(sql).expect(sql);
    }
}

/// 备份进程的后台侧动作测试版：什么都不做。
pub(crate) struct QuietSide;

impl crate::backup::pg::MainSide for QuietSide {
    fn notify(&self, _kind: &str, _title: &str, _detail: &str, _dedupe_key: &str, _handled_note: Option<&str>) {}
    fn after_database_restored(&self, _actor: &str, _audit_detail: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn replay_archived(&self, _since_epoch: f64) -> anyhow::Result<crate::restore::ReplayCounts> {
        Ok(crate::restore::ReplayCounts::default())
    }
    fn enqueue_replay(&self, _since_epoch: f64, _actor: &str) -> anyhow::Result<usize> {
        Ok(0)
    }
    fn publish_collector_config(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

/// 以某个用户经网关访问一次，返回（状态码, 页面文字）。参数同 `tests::visit`。
/// 同步函数：同步的 PostgreSQL 客户端不能在 tokio 运行时线程里用，所以用例写成普通 `#[test]`，这里临时起一个运行时发请求
/// （请求处理照正式口径放在阻塞线程池里）。
pub(crate) fn pg_visit(fx: &PgFixture, user: Option<&str>, method: &str, path: &str, form: Option<&str>, csrf_cookie: Option<&str>) -> (StatusCode, String) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("运行时");
    runtime.block_on(pg_visit_async(fx, user, method, path, form, csrf_cookie))
}

async fn pg_visit_async(fx: &PgFixture, user: Option<&str>, method: &str, path: &str, form: Option<&str>, csrf_cookie: Option<&str>) -> (StatusCode, String) {
    let response = pg_response(fx, user, method, path, form, csrf_cookie).await;
    let status = response.status();
    (status, crate::web::body_text(response).await)
}

async fn pg_response(fx: &PgFixture, user: Option<&str>, method: &str, path: &str, form: Option<&str>, csrf_cookie: Option<&str>) -> axum::response::Response {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(user) = user {
        builder = builder.header("Remote-User", user).header("X-Auth-Gateway-Secret", GATEWAY_SECRET);
    }
    if let Some(token) = csrf_cookie {
        builder = builder.header("Cookie", format!("ei_csrf={token}"));
    }
    let body = match form {
        Some(form) => {
            builder = builder.header("Content-Type", "application/x-www-form-urlencoded");
            Body::from(form.to_string())
        }
        None => Body::empty(),
    };
    crate::router(fx.state()).oneshot(builder.body(body).expect("请求")).await.expect("应答")
}

/// 同 [`pg_visit`]，另给跳转去处（Location 头）与应答体原始字节（下载用）。
pub(crate) fn pg_send(fx: &PgFixture, user: Option<&str>, method: &str, path: &str, form: Option<&str>, csrf_cookie: Option<&str>) -> (StatusCode, Option<String>, Vec<u8>) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("运行时");
    runtime.block_on(async {
        let response = pg_response(fx, user, method, path, form, csrf_cookie).await;
        let status = response.status();
        let location = response.headers().get(axum::http::header::LOCATION).and_then(|v| v.to_str().ok()).map(str::to_string);
        (status, location, axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("体").to_vec())
    })
}

/// GET 一次，返回（状态码, 应答头, 应答体原始字节）：看下载方式（Content-Disposition）、类型与缓存头用（#55 看图与原图下载）。
pub(crate) fn pg_get_full(fx: &PgFixture, user: Option<&str>, path: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("运行时");
    runtime.block_on(async {
        let response = pg_response(fx, user, "GET", path, None, None).await;
        let (status, headers) = (response.status(), response.headers().clone());
        (status, headers, axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("体").to_vec())
    })
}

/// 报表任务（#43 第 5 条）：发起（网页应答 303 跳到任务页）→ 跑一轮后台（报表车道在内）→ 返回（任务编号, 任务页文字）。
/// 网页没登记任务（当场 404、403 或回本页提示）时返回 Err（状态码, 页面文字）。
pub(crate) fn pg_report_job(fx: &PgFixture, user: &str, method: &str, path: &str, form: Option<&str>, csrf_cookie: Option<&str>) -> Result<(i64, String), (StatusCode, String)> {
    let (status, location, body) = pg_send(fx, Some(user), method, path, form, csrf_cookie);
    let Some(task_id) = location.as_deref().and_then(|l| l.strip_prefix("/report-jobs/")).and_then(|id| id.parse::<i64>().ok()).filter(|_| status == StatusCode::SEE_OTHER) else {
        return Err((status, String::from_utf8_lossy(&body).to_string()));
    };
    fx.run_worker();
    let (status, page) = pg_visit(fx, Some(user), "GET", &format!("/report-jobs/{task_id}"), None, None);
    assert_eq!(status, StatusCode::OK, "任务页可看");
    Ok((task_id, page))
}

/// 报表任务的结果文件：发起 → 跑后台 → 下载（下载那一刻记导出审计）。没登记任务时原样返回状态码与应答体。
pub(crate) fn pg_report_file(fx: &PgFixture, user: &str, path: &str) -> (StatusCode, Vec<u8>) {
    match pg_report_job(fx, user, "GET", path, None, None) {
        Ok((task_id, page)) => {
            assert!(page.contains("已完成"), "报表任务做完：{}", page.chars().take(600).collect::<String>());
            let (status, _, data) = pg_send(fx, Some(user), "GET", &format!("/report-jobs/{task_id}/download"), None, None);
            (status, data)
        }
        Err((status, page)) => (status, page.into_bytes()),
    }
}

/// 造一条点检提交：abnormal_items 里的项判异常，其余正常。
pub(crate) fn pg_submission(fx: &PgFixture, device: &Device, uuid: &str, day: chrono::NaiveDate, shift: Shift, received_at: FactoryTime, abnormal_items: &[&str]) -> Record {
    let template_id = device.template_id.expect("样例设备绑定了样例模板");
    let mut client = fx.client();
    let version = templates_store::pg::current_version(&mut client, template_id).expect("查版本").expect("有现行版本");
    let items = templates_store::pg::current_items(&mut client, template_id).expect("查点检项").expect("有点检项");
    let results = items
        .iter()
        .map(|item| ResultEntry {
            item_id: item.id,
            item_name: item.name.clone(),
            status: if abnormal_items.contains(&item.name.as_str()) { "abnormal".into() } else { "normal".into() },
            value: String::new(),
            note: String::new(),
            auto_abnormal: false,
            misfiled: false,
            fault_photos: Vec::new(),
        })
        .collect();
    Record::Submission {
        submission_uuid: uuid.into(),
        data: SubmissionRecord {
            device_code: device.code.clone(),
            device_id: device.id,
            qr_token: device.qr_token.clone(),
            biz_date: day.to_string(),
            shift_key: shift.key().into(),
            version: 1,
            signer: "测试签名".into(),
            received_at: moment_text(&received_at),
            form_opened_at: moment_text(&(received_at - Duration::minutes(3))),
            edit_reason: String::new(),
            discovered_at: String::new(),
            template_id,
            template_version: version,
            trial_run: false,
            plate_photo: None,
            results,
        },
    }
}

/// 第一个打勾项的名称（判异常用）。
pub(crate) fn pg_first_item_name(fx: &PgFixture, device: &Device) -> String {
    let items = templates_store::pg::current_items(&mut fx.client(), device.template_id.expect("绑定模板")).expect("查").expect("有");
    items[0].name.clone()
}

/// 样例种子灌进去的主数据（原先是与旧 SQLite 版种子逐项比数，工单 #74④ 改成写明的数）：
/// 八台设备、都绑了点检模板、模板一版、演示账号的身份映射五条。
#[test]
fn 种子_八台设备都绑了模板_模板一版_身份映射五条_可重复执行_网页经_postgresql_认证() {
    let Some(fx) = pg_fixture() else { return };
    for (sql, expected) in [
        ("SELECT COUNT(*) FROM devices", 8),
        ("SELECT COUNT(*) FROM devices WHERE template_id IS NULL", 0),
        ("SELECT COUNT(*) FROM template_versions", 1),
        ("SELECT COUNT(*) FROM identity_mappings", 5),
    ] {
        assert_eq!(fx.count(sql), expected, "{sql}");
    }
    // 种子可重复执行
    crate::seed_pg(&fx.config, &mut fx.client(), &crate::tests::sample_dir(), true).expect("再跑一次种子");
    assert_eq!((fx.count("SELECT COUNT(*) FROM devices"), fx.count("SELECT COUNT(*) FROM template_versions")), (8, 1));
    // 认证走 PostgreSQL 的身份映射：有映射的进得去，没映射的 403，不带身份 401
    assert_eq!(pg_visit(&fx, Some("it_admin"), "GET", "/", None, None).0, StatusCode::OK);
    assert_eq!(pg_visit(&fx, Some("newcomer"), "GET", "/", None, None).0, StatusCode::FORBIDDEN);
    assert_eq!(pg_visit(&fx, None, "GET", "/", None, None).0, StatusCode::UNAUTHORIZED);
    // 在 PostgreSQL 里停用映射，下一次请求即生效（每请求实时查库）
    fx.exec("UPDATE identity_mappings SET active=0 WHERE username='it_admin'");
    assert_eq!(pg_visit(&fx, Some("it_admin"), "GET", "/", None, None).0, StatusCode::FORBIDDEN);
}
