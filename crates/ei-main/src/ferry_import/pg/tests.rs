//! 摆渡导入 PostgreSQL 版的用例：
//!   - 拿 SQLite 版（现行口径的标尺）造同一串包，两边各导一遍，逐表按业务键对拍（正常、同班改单、乱序晚到、重复到达、令牌作废拦截与放行/作废、
//!     拒收、免检申报、补充上报、带照片、漏检改判、封账后到达、心跳、坏包）；
//!   - 1 个执行者顺序导入与 4 个执行者并行导入同一批包，账面一致、同设备不出重叠事件，并记两种方式的耗时；
//!   - 同一个包被两个执行者先后处理（租约过期被回收重跑）：不重复入账、逐条结果不重写、包级结果只登记一次；
//!   - 事务回滚时暂存照片清掉、正式目录无孤儿；提交后照片在正式位置；归位失败后收拾暂存区能找回；
//!   - 拦截放行两人同时点只成一个，放行与作废同时点只成一个；收件登记并发不重复。

use super::*;
use crate::pg::sqlite_copy::copy_rows;
use crate::pg::testing::TestDb;
use crate::tests::{Fixture, fixture, submission};
use crate::worker::IMPORT_LANE;
use crate::worker::queue::{LeaseKeeper, claim_next, process_available};
use crate::{devices, store, templates_store};
use chrono::Duration as Span;
use ei_core::contract::{PhotoBlob, SupplementItem};
use ei_core::ferry_package::build_package;
use std::sync::{Arc, Barrier};
use std::time::Instant;

/// 抄进 PostgreSQL 的主数据（点检记录不抄，两边各自导入）。
const MASTER_TABLES: &[&str] = &[
    "teams",
    "templates",
    "template_items",
    "template_versions",
    "devices",
    "device_template_bindings",
    "qr_token_history",
    "device_shift_plans",
    "device_status_periods",
    "missed_shift_verdicts",
    "monthly_packages",
];

pub(crate) fn copy_master(fx: &Fixture, db: &TestDb) {
    let mut migrator = db.migrator_client();
    for table in MASTER_TABLES {
        copy_rows(&fx.connection, &mut migrator, table, "");
    }
}

/// PostgreSQL 侧用另一套数据目录与收件箱（照片各存各的）。
pub(crate) fn pg_config(fx: &Fixture, dir: &tempfile::TempDir) -> MainConfig {
    let mut config = fx.config.clone();
    config.data_dir = dir.path().join("main");
    config.ferry_inbox = dir.path().join("bus/inbox");
    config
}

/// 一个包：文件名与字节（两边放同一份）。
#[derive(Clone)]
pub(crate) struct Package {
    pub(crate) filename: String,
    pub(crate) data: Vec<u8>,
}

pub(crate) fn batch(fx: &Fixture, records: &[serde_json::Value]) -> Package {
    let payload = serde_json::json!({ "records": records });
    let (_, filename, data) = build_package(Kind::Batch, &payload, &fx.config.passphrase, chrono::Utc::now());
    Package { filename, data }
}

pub(crate) fn value(record: &Record) -> serde_json::Value {
    serde_json::to_value(record).expect("序列化")
}

pub(crate) fn put(config: &MainConfig, package: &Package) {
    ei_core::ferry_package::write_atomically(&config.ferry_inbox, &package.filename, &package.data).expect("写收件箱");
}

/// SQLite 版：收件 + 导入车道跑到空（与后台同一入口，不跑照片车道）。
fn feed_sqlite(fx: &Fixture, package: &Package) {
    put(&fx.config, package);
    crate::ferry_import::collect_inbox(&fx.config, &fx.connection).expect("SQLite 收件");
    let mut connection = store::open_main(&fx.config).expect("库");
    crate::worker::drain_lane(&fx.config, &mut connection, &IMPORT_LANE).expect("SQLite 导入");
}

pub(crate) fn dispatch(config: &MainConfig) -> impl Fn(&mut Client, &Task, &Executor) -> anyhow::Result<()> + '_ {
    move |client, task, executor| import_package(config, client, task, executor)
}

/// PostgreSQL 版：收件 + 一个执行者把导入车道跑到空。
fn feed_pg(config: &MainConfig, client: &mut Client, package: &Package) {
    put(config, package);
    collect_inbox(config, client).expect("PostgreSQL 收件");
    let executor = Executor::new(&IMPORT_LANE, 0);
    let handler = dispatch(config);
    process_available(client, &IMPORT_LANE, &executor, &LeaseKeeper::new(), &handler, None).expect("PostgreSQL 导入");
}

// ---------------------------------------------------------------------------------------------
// 对拍快照：每张表取业务列，一律转成文本（两边同一条 SQL），排序后比较
// ---------------------------------------------------------------------------------------------

fn t(column: &str) -> String {
    format!("COALESCE(CAST({column} AS TEXT),'-')")
}

fn num(column: &str) -> String {
    format!("COALESCE(CAST(CAST(ROUND({column}*1000) AS INTEGER) AS TEXT),'-')")
}

/// （表名, SQL）。`order_free` 为真时去掉与到达先后有关的列（并行导入的比较用）。
pub(crate) fn snapshot_queries(order_free: bool) -> Vec<(&'static str, String)> {
    let faults = "CAST(CASE WHEN i.fault_files='[]' THEN 0 ELSE LENGTH(i.fault_files)-LENGTH(REPLACE(i.fault_files, ',', ''))+1 END AS TEXT)";
    let mut queries = vec![
        (
            "submissions",
            format!(
                "SELECT s.submission_uuid, {}, s.biz_date, s.shift_key, {}, s.record_state, s.signer, s.received_at, s.timing, s.edit_reason, {}, {}, \
                 CASE WHEN s.plate_file IS NULL THEN 'n' ELSE 'y' END, {}, {}, s.source, s.division, s.team, {}, {}, {} FROM submissions s",
                t("s.device_id"),
                t("s.version"),
                t("s.discovered_at"),
                t("s.form_opened_at"),
                t("s.plate_inherited"),
                t("s.evidence_level"),
                t("s.template_id"),
                t("s.template_version"),
                t("s.trial_run")
            ),
        ),
        (
            "submission_items",
            format!(
                "SELECT s.submission_uuid, {}, i.item_name, i.status, i.value, i.note, {faults}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} \
                 FROM submission_items i JOIN submissions s ON s.id=i.submission_id",
                t("i.item_id"),
                t("i.fault_inherited"),
                t("i.misfiled"),
                t("i.fill_kind"),
                t("i.standard"),
                num("i.range_low"),
                num("i.range_high"),
                t("i.low_inclusive"),
                t("i.high_inclusive"),
                t("i.range_unit"),
                t("i.judge_basis")
            ),
        ),
        (
            "flags",
            format!(
                "SELECT s.submission_uuid, {}, f.kind, f.detail, f.risk, {}, {}, {} FROM flags f JOIN submissions s ON s.id=f.submission_id",
                t("f.device_id"),
                t("f.reviewed_at"),
                t("f.reviewer"),
                t("f.review_note")
            ),
        ),
        (
            "abnormal_events",
            format!(
                "SELECT {}, {}, e.item_name, e.opened_at, e.last_seen_at, {}, e.state, {}, {}, e.void_state, e.division, e.team, {}, {} \
                 FROM abnormal_events e LEFT JOIN submissions o ON o.id=e.opened_submission_id LEFT JOIN submissions c ON c.id=e.closed_submission_id{}",
                t("e.device_id"),
                t("e.item_id"),
                t("e.closed_at"),
                t("e.close_mode"),
                t("e.closed_by"),
                t("o.submission_uuid"),
                t("c.submission_uuid"),
                if order_free { " WHERE e.state<>'retracted'" } else { "" }
            ),
        ),
        (
            "missed_shift_verdicts",
            format!(
                "SELECT {}, biz_date, shift_key, state, {}, {}, {} FROM missed_shift_verdicts",
                t("device_id"),
                t("overturned_to"),
                t("overturn_detail"),
                t("overturned_by")
            ),
        ),
        (
            "shift_exceptions",
            format!(
                "SELECT submission_uuid, {}, biz_date, shift_key, reason, declarer, declared_at, source, division, team FROM shift_exceptions \
                 WHERE submission_uuid IS NOT NULL",
                t("device_id")
            ),
        ),
        (
            "held_records",
            format!(
                "SELECT submission_uuid, record_kind, {}, division, reason, state, {}, {} FROM held_records",
                t("device_id"),
                t("handled_by"),
                t("handle_note")
            ),
        ),
        (
            "ferry_records",
            if order_free {
                format!("SELECT filename, {}, {}, {}, result FROM ferry_records", t("pkg_id"), t("submission_uuid"), t("record_kind"))
            } else {
                format!(
                    "SELECT filename, {}, {}, {}, result, detail, {} FROM ferry_records",
                    t("pkg_id"),
                    t("submission_uuid"),
                    t("record_kind"),
                    t("out_of_order")
                )
            },
        ),
        ("ferry_imports", format!("SELECT filename, {}, {}, result, detail FROM ferry_imports", t("pkg_id"), t("kind"))),
        (
            "photo_files",
            format!(
                "SELECT p.kind, {}, s.submission_uuid, p.partition, {}, CASE WHEN p.processed_at IS NULL THEN 'n' ELSE 'y' END \
                 FROM photo_files p JOIN submissions s ON s.id=p.submission_id",
                t("p.device_id"),
                t("p.original_bytes")
            ),
        ),
        (
            "notifications",
            format!(
                "SELECT kind, title, body, {}, {}, {} FROM notifications WHERE kind IN ('{NOTICE_HELD}','{NOTICE_SUPPLEMENT}','{NOTICE_TRIAL_RUN}')",
                t("device_id"),
                t("division"),
                t("dedupe_key")
            ),
        ),
        ("post_close_adjustments", "SELECT month_label, kind, detail, actor FROM post_close_adjustments".to_string()),
        ("monthly_packages", format!("SELECT month_label, {} FROM monthly_packages", t("stale"))),
        ("photo_tasks", format!("SELECT kind, CAST(COUNT(*) AS TEXT) FROM task_queue WHERE kind='{}' GROUP BY kind", crate::photos::TASK_PROCESS_PHOTO)),
    ];
    if !order_free {
        queries.push((
            "audit_log",
            "SELECT actor, action, detail FROM audit_log WHERE action IN ('重置复核状态','拦截记录放行','拦截记录作废','漏检改判','异常事件重算撤销')"
                .to_string(),
        ));
    }
    queries
}

pub(crate) type Rows = Vec<Vec<String>>;

fn sqlite_rows(connection: &rusqlite::Connection, sql: &str) -> Rows {
    let mut statement = connection.prepare(sql).unwrap_or_else(|e| panic!("{sql}：{e}"));
    let width = statement.column_count();
    let mut rows: Rows =
        statement.query_map([], |row| (0..width).map(|i| row.get::<_, String>(i)).collect()).expect("取行").collect::<Result<_, _>>().expect("取行");
    rows.sort();
    rows
}

pub(crate) fn pg_rows(client: &mut Client, sql: &str) -> Rows {
    let mut rows: Rows =
        client.query(sql, &[]).unwrap_or_else(|e| panic!("{sql}：{e}")).iter().map(|row| (0..row.len()).map(|i| row.get::<_, String>(i)).collect()).collect();
    rows.sort();
    rows
}

fn assert_same_as_sqlite(fx: &Fixture, client: &mut Client, label: &str) {
    for (table, sql) in snapshot_queries(false) {
        let sqlite = sqlite_rows(&fx.connection, &sql);
        let pg = pg_rows(client, &sql);
        assert_eq!(pg, sqlite, "{label}：{table} 与 SQLite 版不一致");
    }
}

/// 照片落地检查：每张登记了的照片都在正式位置，暂存区是空的。
pub(crate) fn assert_photos_in_place(config: &MainConfig, client: &mut Client) {
    for row in client.query("SELECT name, partition FROM photo_files", &[]).expect("照片登记") {
        let (name, partition): (String, String) = (row.get(0), row.get(1));
        assert!(crate::photos::original_path(config, &partition, &name).is_file(), "照片 {name} 应在正式位置");
    }
    let staged = std::fs::read_dir(staging_root(config)).map(|entries| entries.count()).unwrap_or(0);
    assert_eq!(staged, 0, "暂存区应是空的");
}

// ---------------------------------------------------------------------------------------------
// 场景
// ---------------------------------------------------------------------------------------------

/// 带模板、在用的样例设备（建档时间往前推 80 天）。
pub(crate) fn devices_for(fx: &Fixture, count: usize) -> Vec<Device> {
    let list: Vec<Device> = crate::devices::all_devices(&fx.connection)
        .expect("设备")
        .into_iter()
        .filter(|d| d.retired_at.is_none() && d.template_id.is_some())
        .take(count)
        .map(|d| fx.backdate(&d, 80))
        .collect();
    assert_eq!(list.len(), count, "样例设备够用");
    list
}

pub(crate) fn item_names(fx: &Fixture, device: &Device) -> Vec<String> {
    templates_store::current_items(&fx.connection, device.template_id.expect("模板")).expect("项").expect("有").into_iter().map(|i| i.name).collect()
}

pub(crate) fn at(day: NaiveDate, shift: Shift, minutes: i64) -> FactoryTime {
    shift_times(day, shift).starts_at + Span::minutes(minutes)
}

pub(crate) fn edit(mut record: Record, change: impl FnOnce(&mut SubmissionRecord)) -> Record {
    if let Record::Submission { data, .. } = &mut record {
        change(data);
    }
    record
}

pub(crate) fn jpeg(seed: u32) -> PhotoBlob {
    PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(seed, None))
}

fn garbage() -> PhotoBlob {
    PhotoBlob { data_b64: "!!这不是 base64!!".into() }
}

pub(crate) fn with_fault(record: Record, item: &str, photos: Vec<PhotoBlob>) -> Record {
    edit(record, |data| {
        for result in data.results.iter_mut().filter(|r| r.item_name == item) {
            result.fault_photos = photos.clone();
        }
    })
}

fn exception(device: &Device, uuid: &str, day: NaiveDate, shift: Shift, declared_at: FactoryTime) -> Record {
    Record::Exception {
        submission_uuid: uuid.into(),
        data: ExceptionRecord {
            device_code: device.code.clone(),
            device_id: device.id,
            qr_token: device.qr_token.clone(),
            biz_date: day.to_string(),
            shift_key: shift.key().into(),
            reason: "停机维修".into(),
            declarer: "测试申报人".into(),
            declared_at: moment_text(&declared_at),
        },
    }
}

fn supplement(device: &Device, uuid: &str, day: NaiveDate, shift: Shift, received: FactoryTime, item: &str, photos: Vec<PhotoBlob>) -> Record {
    Record::Supplement {
        submission_uuid: uuid.into(),
        data: SupplementRecord {
            device_code: device.code.clone(),
            device_id: device.id,
            qr_token: device.qr_token.clone(),
            biz_date: day.to_string(),
            shift_key: shift.key().into(),
            signer: "补报人".into(),
            received_at: moment_text(&received),
            discovered_at: String::new(),
            items: vec![SupplementItem { item_id: 0, item_name: item.into(), note: "现场发现漏油".into(), fault_photos: photos }],
        },
    }
}

#[test]
fn 一串包两边各导一遍_逐表与sqlite版一致() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let d = devices_for(&fx, 5);
    let names = item_names(&fx, &d[0]);
    let (n0, n1) = (names[0].as_str(), names[1].as_str());
    let today = factory_now().date_naive();
    let day = |back: i64| today - Span::days(back);
    // 主数据准备（抄过去之前在 SQLite 侧做好）：设备 4 作废重发令牌；设备 0 前 3 天早班已冻结为漏检；50 天前所在点检月已出汇总包
    let old_token_device = d[4].clone();
    devices::reissue_token(&fx.connection, d[4].id, "标签污损", "测试").expect("作废重发");
    fx.connection
        .execute(
            "INSERT INTO missed_shift_verdicts(device_id, biz_date, shift_key, frozen_at, division, team) VALUES (?,?,?,?,?,?)",
            rusqlite::params![d[0].id, day(3).to_string(), "early", "2026-01-01T00:00:00+08:00", d[0].division, d[0].team],
        )
        .expect("漏检结论");
    fx.connection
        .execute(
            "INSERT INTO monthly_packages(month_label, filename, generated_at, generated_by) VALUES (?,'v1.xlsx','x','测试')",
            [ei_core::calendar::inspection_month_of(day(50)).label()],
        )
        .expect("汇总包");
    copy_master(&fx, &db);
    let pg_dir = tempfile::tempdir().expect("临时目录");
    let config = pg_config(&fx, &pg_dir);
    let mut client = db.app_client();

    // 包 1：正常、带照片（铭牌照、故障照、解不开的）、缺铭牌照、试车、免检申报、补充上报
    let s1 = with_fault(
        edit(submission(&fx, &d[0], "uuid-cmp-s1", day(5), Shift::Early, at(day(5), Shift::Early, 30), &[n0]), |r| r.plate_photo = Some(jpeg(1))),
        n0,
        vec![jpeg(2), jpeg(3)],
    );
    let s2 = edit(submission(&fx, &d[1], "uuid-cmp-s2", day(5), Shift::Early, at(day(5), Shift::Early, 40), &[]), |r| r.plate_photo = Some(jpeg(4)));
    let s3 = with_fault(submission(&fx, &d[2], "uuid-cmp-s3", day(5), Shift::Mid, at(day(5), Shift::Mid, 30), &[n0, n1]), n0, vec![garbage(), jpeg(5)]);
    let s4 = edit(submission(&fx, &d[3], "uuid-cmp-s4", day(5), Shift::Early, at(day(5), Shift::Early, 20), &[]), |r| {
        r.plate_photo = Some(garbage());
        r.trial_run = true;
    });
    let e1 = exception(&d[0], "uuid-cmp-e1", day(5), Shift::Night, at(day(5), Shift::Night, 10));
    let sup1 = supplement(&d[1], "uuid-cmp-sup1", day(5), Shift::Early, at(day(5), Shift::Early, 90), n1, vec![jpeg(6)]);
    let p1 = batch(&fx, &[value(&s1), value(&s2), value(&s3), value(&s4), value(&e1), value(&sup1)]);
    feed_sqlite(&fx, &p1);
    feed_pg(&config, &mut client, &p1);
    assert_same_as_sqlite(&fx, &mut client, "包 1");

    // 两边把已有标红都复核掉（改回正常时要重置）
    let review = "UPDATE flags SET reviewed_at='2026-01-02T08:00:00+08:00', reviewer='测试复核', review_note='已看'";
    fx.connection.execute(review, []).expect("复核");
    client.execute(review, &[]).expect("复核");

    // 包 2：跨包重复、同班改单（异常改回正常，沿用铭牌照与故障照）、乱序晚到、包内重复、各种拒收
    let s5 = edit(submission(&fx, &d[0], "uuid-cmp-s5", day(5), Shift::Early, at(day(5), Shift::Early, 70), &[]), |r| {
        r.version = 2;
        r.edit_reason = "误判".into();
    });
    let s5b = edit(submission(&fx, &d[2], "uuid-cmp-s5b", day(5), Shift::Mid, at(day(5), Shift::Mid, 80), &[n0]), |r| {
        r.version = 2;
        r.edit_reason = "改单".into();
    });
    let s6 = submission(&fx, &d[1], "uuid-cmp-s6", day(7), Shift::Early, at(day(7), Shift::Early, 30), &[n0]);
    let bad_uuid = submission(&fx, &d[1], "bad id!", day(6), Shift::Early, at(day(6), Shift::Early, 30), &[]);
    let mut stranger = d[1].clone();
    stranger.code = "不存在的编号".into();
    stranger.device_id_reset();
    let unknown = submission(&fx, &stranger, "uuid-cmp-unknown", day(6), Shift::Early, at(day(6), Shift::Early, 30), &[]);
    let broken = serde_json::json!({"kind": "submission", "submission_uuid": "uuid-cmp-broken", "data": {"oops": 1}});
    let too_many = with_fault(submission(&fx, &d[2], "uuid-cmp-many", day(6), Shift::Early, at(day(6), Shift::Early, 30), &[n0]), n0, vec![jpeg(7); 4]);
    let bad_version = edit(submission(&fx, &d[2], "uuid-cmp-v0", day(6), Shift::Mid, at(day(6), Shift::Mid, 30), &[]), |r| r.version = 0);
    let p2 = batch(
        &fx,
        &[value(&s1), value(&s5), value(&s5b), value(&s6), value(&s6), value(&bad_uuid), value(&unknown), broken, value(&too_many), value(&bad_version)],
    );
    feed_sqlite(&fx, &p2);
    feed_pg(&config, &mut client, &p2);
    assert_same_as_sqlite(&fx, &mut client, "包 2");

    // 包 3：作废令牌拦截（两条）、漏检改判、封账后到达的点检记录与免检申报
    let after_revoke = factory_now() + Span::seconds(5);
    let (held_day, held_shift) = ei_core::calendar::shift_of(&after_revoke);
    let held1 = submission(&fx, &old_token_device, "uuid-cmp-held1", held_day, held_shift, after_revoke, &[n1]);
    let held2 = submission(&fx, &old_token_device, "uuid-cmp-held2", held_day, held_shift, after_revoke + Span::seconds(1), &[]);
    let overturn = submission(&fx, &d[0], "uuid-cmp-overturn", day(3), Shift::Early, at(day(3), Shift::Early, 30), &[]);
    let sealed = submission(&fx, &d[1], "uuid-cmp-sealed", day(50), Shift::Mid, at(day(50), Shift::Mid, 30), &[n0]);
    let sealed_exception = exception(&d[2], "uuid-cmp-sealed-e", day(50), Shift::Early, at(day(50), Shift::Early, 5));
    let p3 = batch(&fx, &[value(&held1), value(&held2), value(&overturn), value(&sealed), value(&sealed_exception)]);
    feed_sqlite(&fx, &p3);
    feed_pg(&config, &mut client, &p3);
    assert_same_as_sqlite(&fx, &mut client, "包 3");

    // 拦截区：一条放行入账、一条作废；放行后同一记录再到达按重复处理
    let held_id = |uuid: &str| fx.count(&format!("SELECT id FROM held_records WHERE submission_uuid='{uuid}'"));
    let pg_held_id =
        |client: &mut Client, uuid: &str| -> i64 { client.query_one("SELECT id FROM held_records WHERE submission_uuid=$1", &[&uuid]).unwrap().get(0) };
    let mut connection = store::open_main(&fx.config).expect("库");
    let sqlite_summary =
        crate::ferry_import::release_held(&fx.config, &mut connection, held_id("uuid-cmp-held1"), "设备员甲", "核实为本人").expect("SQLite 放行");
    let id = pg_held_id(&mut client, "uuid-cmp-held1");
    let pg_summary = release_held(&config, &mut client, id, "设备员甲", "核实为本人").expect("PostgreSQL 放行");
    assert_eq!(pg_summary, sqlite_summary);
    crate::ferry_import::void_held(&fx.connection, held_id("uuid-cmp-held2"), "设备员甲", "旧标签误用").expect("SQLite 作废");
    let id = pg_held_id(&mut client, "uuid-cmp-held2");
    write_tx(&mut client, "作废", |tx| void_held(tx, id, "设备员甲", "旧标签误用")).expect("PostgreSQL 作废");
    let p4 = batch(&fx, &[value(&held1), value(&held2)]);
    feed_sqlite(&fx, &p4);
    feed_pg(&config, &mut client, &p4);
    assert_same_as_sqlite(&fx, &mut client, "放行、作废与再到达");

    // 心跳包、坏包
    let now_text = moment_text(&factory_now());
    let (_, filename, data) = build_package(
        Kind::Heartbeat,
        &serde_json::json!({"sent_at": now_text, "watermark": now_text, "unpacked_records": 0}),
        &fx.config.passphrase,
        chrono::Utc::now(),
    );
    let heartbeat = Package { filename, data };
    let mut corrupt = batch(&fx, &[value(&s2)]);
    let middle = corrupt.data.len() / 2;
    corrupt.data[middle] ^= 0xff;
    for package in [&heartbeat, &corrupt] {
        feed_sqlite(&fx, package);
        feed_pg(&config, &mut client, package);
    }
    assert_same_as_sqlite(&fx, &mut client, "心跳与坏包");
    assert_eq!(pg_rows(&mut client, "SELECT result FROM ferry_imports WHERE kind='heartbeat'"), vec![vec!["心跳".to_string()]]);
    assert!(config.data_dir.join("ferry-rejected").join(&corrupt.filename).is_file(), "坏包移入隔离区");
    assert!(!config.ferry_inbox.join(&heartbeat.filename).exists(), "心跳处理完即删");
    for package in [&p1, &p2, &p3, &p4] {
        assert!(config.data_dir.join(crate::restore::ARCHIVE_DIR).join(&package.filename).is_file(), "导入完的包归档");
    }
    assert_photos_in_place(&config, &mut client);
    let state = |client: &mut Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
    assert_eq!(state(&mut client, "SELECT COUNT(*) FROM task_queue WHERE kind='import_package' AND state<>'done'"), 0, "导入任务全部完成");
    assert!(state(&mut client, "SELECT COUNT(*) FROM flags WHERE kind LIKE '%改回正常%'") > 0, "场景覆盖了改回正常");
    assert!(state(&mut client, "SELECT COUNT(*) FROM ferry_records WHERE out_of_order=1") > 0, "场景覆盖了乱序晚到");
    assert!(state(&mut client, "SELECT COUNT(*) FROM missed_shift_verdicts WHERE state='overturned'") > 0, "场景覆盖了漏检改判");
    assert!(state(&mut client, "SELECT COUNT(*) FROM post_close_adjustments") >= 2, "场景覆盖了封账后到达");
}

trait ResetDeviceId {
    fn device_id_reset(&mut self);
}

impl ResetDeviceId for Device {
    /// 造「编号对不上」的记录：令牌、档案主键都不带，只按编号认（认不出就拒收）。
    fn device_id_reset(&mut self) {
        self.id = 0;
        self.qr_token = String::new();
    }
}

// ---------------------------------------------------------------------------------------------
// 并发
// ---------------------------------------------------------------------------------------------

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

/// 一批包：6 台设备 × 14 天 × 3 班，每班一条（三成带铭牌照、随机异常），打乱后分进 32 个包——同一台设备的记录散在许多包里。
pub(crate) fn many_packages(fx: &Fixture) -> Vec<Package> {
    let devices = devices_for(fx, 6);
    let names = item_names(fx, &devices[0]);
    let today = factory_now().date_naive();
    let mut random = Lcg(20261213);
    let mut records = Vec::new();
    for back in 2..16 {
        let day = today - Span::days(back);
        for shift in ei_core::calendar::SHIFTS_IN_ORDER {
            for device in &devices {
                let abnormal: Vec<&str> = names.iter().take(3).filter(|_| random.next() % 100 < 30).map(|s| s.as_str()).collect();
                let late = random.next() % 100 < 15;
                let received = at(day, shift, if late { 60 * 24 } else { 25 });
                let mut record = submission(fx, device, &format!("uuid-many-{}-{back:02}-{}", device.id, shift.key()), day, shift, received, &abnormal);
                if random.next() % 100 < 30 {
                    let seed = (random.next() % 10_000) as u32;
                    record = edit(record, |r| r.plate_photo = Some(jpeg(seed)));
                }
                records.push(value(&record));
            }
        }
    }
    for i in (1..records.len()).rev() {
        let j = random.next() as usize % (i + 1);
        records.swap(i, j);
    }
    records.chunks(records.len().div_ceil(32)).map(|chunk| batch(fx, chunk)).collect()
}

/// 用 `executors` 个执行者（各一个线程、一条连接）把收件箱里的包导完，返回耗时。
pub(crate) fn import_with(db: &TestDb, config: &MainConfig, packages: &[Package], executors: usize) -> std::time::Duration {
    for package in packages {
        put(config, package);
    }
    let mut client = db.app_client();
    assert_eq!(collect_inbox(config, &mut client).expect("收件"), packages.len());
    let barrier = Arc::new(Barrier::new(executors));
    let started = Instant::now();
    let handles: Vec<_> = (0..executors)
        .map(|index| {
            let (barrier, mut client, config) = (barrier.clone(), db.app_client(), config.clone());
            std::thread::spawn(move || {
                let executor = Executor::new(&IMPORT_LANE, index);
                let handler = dispatch(&config);
                barrier.wait();
                process_available(&mut client, &IMPORT_LANE, &executor, &LeaseKeeper::new(), &handler, None).expect("导入")
            })
        })
        .collect();
    let processed: usize = handles.into_iter().map(|h| h.join().expect("执行者线程")).sum();
    let elapsed = started.elapsed();
    assert_eq!(processed, packages.len(), "每个包恰好处理一次");
    elapsed
}

#[test]
fn 一个执行者顺序导入与四个执行者并行导入_账面一致_同设备无重叠事件() {
    let (Some(serial_db), Some(parallel_db)) = (TestDb::create(), TestDb::create()) else { return };
    let fx = fixture();
    let packages = many_packages(&fx);
    copy_master(&fx, &serial_db);
    copy_master(&fx, &parallel_db);
    let (serial_dir, parallel_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (serial_config, parallel_config) = (pg_config(&fx, &serial_dir), pg_config(&fx, &parallel_dir));
    let serial = import_with(&serial_db, &serial_config, &packages, 1);
    let parallel = import_with(&parallel_db, &parallel_config, &packages, 4);
    let records: usize = 6 * 14 * 3;
    eprintln!(
        "[摆渡导入耗时] {} 个包 {records} 条记录：1 个执行者 {:.2} 秒，4 个执行者 {:.2} 秒（{:.2} 倍）",
        packages.len(),
        serial.as_secs_f64(),
        parallel.as_secs_f64(),
        serial.as_secs_f64() / parallel.as_secs_f64()
    );
    let (mut serial_client, mut parallel_client) = (serial_db.app_client(), parallel_db.app_client());
    for (table, sql) in snapshot_queries(true) {
        assert_eq!(pg_rows(&mut parallel_client, &sql), pg_rows(&mut serial_client, &sql), "{table}：并行导入与顺序导入不一致");
    }
    let count = |client: &mut Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
    for client in [&mut serial_client, &mut parallel_client] {
        assert_eq!(count(client, "SELECT COUNT(*) FROM submissions"), records as i64);
        assert_eq!(count(client, "SELECT COUNT(*) FROM ferry_records WHERE result='入账'"), records as i64, "每条只入账一次");
        assert_eq!(count(client, "SELECT COUNT(*) FROM ferry_imports"), packages.len() as i64, "每个包只登记一次");
        // 同一设备同一项任何时刻最多一个进行中的事件，且事件区间不重叠
        assert_eq!(
            count(client, "SELECT COUNT(*) FROM (SELECT device_id, item_id FROM abnormal_events WHERE state='open' GROUP BY 1,2 HAVING COUNT(*)>1) x"),
            0
        );
        assert_eq!(
            count(
                client,
                "SELECT COUNT(*) FROM abnormal_events a JOIN abnormal_events b ON a.device_id=b.device_id AND a.item_id=b.item_id AND a.id<b.id \
                 WHERE a.state<>'retracted' AND b.state<>'retracted' \
                   AND a.opened_at COLLATE \"C\" < COALESCE(b.closed_at, '9999') COLLATE \"C\" AND b.opened_at COLLATE \"C\" < COALESCE(a.closed_at, '9999') COLLATE \"C\""
            ),
            0,
            "事件区间不重叠"
        );
    }
    assert_photos_in_place(&parallel_config, &mut parallel_client);
}

#[test]
fn 同一个包被两个执行者先后处理_租约过期回收重跑_不重复入账_包级只登记一次() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let d = devices_for(&fx, 3);
    copy_master(&fx, &db);
    let dir = tempfile::tempdir().unwrap();
    let config = pg_config(&fx, &dir);
    let today = factory_now().date_naive() - Span::days(2);
    let record = |device: &Device, n: usize, shift: Shift| {
        edit(submission(&fx, device, &format!("uuid-lease-{n}"), today, shift, at(today, shift, 20 + n as i64), &[]), |r| r.plate_photo = Some(jpeg(n as u32)))
    };
    // 第 4 条（设备 1）之前都不碰设备 1：执行者甲处理到第 4 条时卡在设备锁上
    let records = [
        record(&d[0], 0, Shift::Night),
        record(&d[0], 1, Shift::Early),
        record(&d[2], 2, Shift::Night),
        record(&d[1], 3, Shift::Night),
        record(&d[2], 4, Shift::Early),
        record(&d[0], 5, Shift::Mid),
    ];
    let package = batch(&fx, &records.iter().map(value).collect::<Vec<_>>());
    put(&config, &package);
    let mut client = db.app_client();
    assert_eq!(collect_inbox(&config, &mut client).unwrap(), 1);
    // 另一个事务锁住设备 1，不提交
    let mut holder = db.app_client();
    let mut holding = holder.transaction().unwrap();
    assert!(crate::pg::lock_device(&mut holding, d[1].id).unwrap());
    // 执行者甲：租期很短，领到任务后开始处理
    let lease = std::time::Duration::from_millis(500);
    let first = Executor::with_lease(&IMPORT_LANE, 0, lease);
    let task = claim_next(&mut client, &IMPORT_LANE, &first).unwrap().expect("领到任务");
    let first_run = {
        let (mut client, config, first) = (db.app_client(), config.clone(), first.clone());
        std::thread::spawn(move || import_package(&config, &mut client, &task, &first))
    };
    // 租约过期后执行者乙回收、接手（读到甲已登记的前三条结果），也卡在第 4 条
    std::thread::sleep(lease + std::time::Duration::from_millis(400));
    let second_run = {
        let (mut client, config) = (db.app_client(), config.clone());
        std::thread::spawn(move || {
            let second = Executor::new(&IMPORT_LANE, 1);
            let handler = dispatch(&config);
            process_available(&mut client, &IMPORT_LANE, &second, &LeaseKeeper::new(), &handler, Some(1))
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(400));
    holding.rollback().unwrap();
    let first_result = first_run.join().unwrap();
    let error = first_result.expect_err("执行者甲租约已失效，不能再写");
    assert!(error.chain().any(|cause| cause.downcast_ref::<LeaseLost>().is_some()), "{error:#}");
    assert_eq!(second_run.join().unwrap().expect("执行者乙处理完"), 1);
    let count = |client: &mut Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM submissions"), 6);
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM ferry_records"), 6, "逐条结果每条一行，重跑不重写");
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM ferry_records WHERE result='入账'"), 6);
    assert_eq!(
        pg_rows(&mut client, "SELECT result, detail FROM ferry_imports"),
        vec![vec!["导入".to_string(), "共 6 条：入账 6、重复 0、拦截 0、拒收 0".to_string()]]
    );
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM task_queue WHERE kind='import_package' AND state='done'"), 1);
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM photo_files"), 6);
    assert_photos_in_place(&config, &mut client);
    assert!(config.data_dir.join(crate::restore::ARCHIVE_DIR).join(&package.filename).is_file());
}

#[test]
fn 重跑时沿用此前逐条结果_同一文件名的旧任务结果不算() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let d = devices_for(&fx, 1);
    copy_master(&fx, &db);
    let dir = tempfile::tempdir().unwrap();
    let config = pg_config(&fx, &dir);
    let today = factory_now().date_naive() - Span::days(2);
    let first = submission(&fx, &d[0], "uuid-rerun-1", today, Shift::Early, at(today, Shift::Early, 20), &[]);
    let second = submission(&fx, &d[0], "uuid-rerun-2", today, Shift::Mid, at(today, Shift::Mid, 20), &[]);
    let package = batch(&fx, &[value(&first), value(&second)]);
    let mut client = db.app_client();
    // 同名包早先导过一次（旧任务、早于本任务登记），留下的逐条结果不能算作本任务的
    client
        .execute(
            "INSERT INTO ferry_records(pkg_id, filename, submission_uuid, record_kind, result, detail, out_of_order, created_at) \
             VALUES ('old', $1, 'uuid-rerun-2', 'submission', '拒收', '旧任务', 0, '2020-01-01T00:00:00.000000+08:00')",
            &[&package.filename],
        )
        .unwrap();
    put(&config, &package);
    collect_inbox(&config, &mut client).unwrap();
    // 第一轮：导入第一条后「进程中断」（模拟：直接用内部函数导一条并写逐条结果，任务放回待处理）
    let executor = Executor::new(&IMPORT_LANE, 0);
    let task = claim_next(&mut client, &IMPORT_LANE, &executor).unwrap().unwrap();
    let row = RowContext { pkg_id: "pkg-x", filename: &package.filename };
    import_in_tx(&config, &mut client, &first, Mode { dedupe: true, check_token: true }, Some(&row), Some((&task, &executor)), None).unwrap();
    client.execute("UPDATE task_queue SET lease_until='2000-01-01T00:00:00.000Z' WHERE id=$1", &[&task.id]).unwrap();
    // 第二轮：回收后重领（第 2 次领取），沿用第一条的结果、只处理第二条
    let handler = dispatch(&config);
    assert_eq!(process_available(&mut client, &IMPORT_LANE, &executor, &LeaseKeeper::new(), &handler, None).unwrap(), 1);
    assert_eq!(
        pg_rows(&mut client, "SELECT submission_uuid, result FROM ferry_records WHERE pkg_id<>'old'"),
        vec![vec!["uuid-rerun-1".to_string(), "入账".to_string()], vec!["uuid-rerun-2".to_string(), "入账".to_string()]]
    );
    assert_eq!(
        pg_rows(&mut client, "SELECT result, detail FROM ferry_imports"),
        vec![vec!["导入".to_string(), "共 2 条：入账 2、重复 0、拦截 0、拒收 0".to_string()]]
    );
}

// ---------------------------------------------------------------------------------------------
// 照片：暂存、归位、回滚、找回
// ---------------------------------------------------------------------------------------------

pub(crate) fn files_under(directory: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Ok(entries) = std::fs::read_dir(directory) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() { found.extend(files_under(&path)) } else { found.push(path) }
        }
    }
    found
}

#[test]
fn 事务回滚时暂存照片清掉_正式目录无孤儿_重来提交后照片归位() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let d = devices_for(&fx, 1);
    copy_master(&fx, &db);
    let dir = tempfile::tempdir().unwrap();
    let config = pg_config(&fx, &dir);
    let names = item_names(&fx, &d[0]);
    let today = factory_now().date_naive() - Span::days(1);
    let record = with_fault(
        edit(submission(&fx, &d[0], "uuid-rollback-1", today, Shift::Early, at(today, Shift::Early, 20), &[&names[0]]), |r| r.plate_photo = Some(jpeg(11))),
        &names[0],
        vec![jpeg(12)],
    );
    // 登记照片时库报错（触发器），整条记录的事务回滚
    let mut migrator = db.migrator_client();
    migrator
        .batch_execute(
            "CREATE FUNCTION test_boom() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION '测试：登记照片失败'; END $$;
             CREATE TRIGGER test_boom BEFORE INSERT ON photo_files FOR EACH ROW EXECUTE FUNCTION test_boom();",
        )
        .unwrap();
    let mut client = db.app_client();
    let error = import_record(&config, &mut client, &record, true).expect_err("登记照片失败，整条回滚");
    assert!(format!("{error:#}").contains("登记照片失败"), "{error:#}");
    assert!(files_under(&staging_root(&config)).is_empty(), "回滚后暂存照片清掉");
    assert!(files_under(&store::originals_root(&config)).is_empty(), "正式目录里没有孤儿");
    assert_eq!(client.query_one("SELECT COUNT(*) FROM submissions", &[]).unwrap().get::<_, i64>(0), 0);
    migrator.batch_execute("DROP TRIGGER test_boom ON photo_files; DROP FUNCTION test_boom();").unwrap();
    assert!(matches!(import_record(&config, &mut client, &record, true).unwrap(), Outcome::Imported(..)));
    assert_eq!(client.query_one("SELECT COUNT(*) FROM photo_files", &[]).unwrap().get::<_, i64>(0), 2);
    assert_photos_in_place(&config, &mut client);
    assert_eq!(files_under(&store::originals_root(&config)).len(), 2, "正式目录只有这两张");
    assert_eq!(import_record(&config, &mut client, &record, true).unwrap(), Outcome::Duplicate);
    assert!(files_under(&staging_root(&config)).is_empty(), "重复到达的记录不留暂存");
    assert_eq!(files_under(&store::originals_root(&config)).len(), 2);
}

#[test]
fn 提交后归位失败_报错_收拾暂存区找回_重试只得到重复() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let d = devices_for(&fx, 1);
    copy_master(&fx, &db);
    let dir = tempfile::tempdir().unwrap();
    let config = pg_config(&fx, &dir);
    let received = at(factory_now().date_naive() - Span::days(1), Shift::Mid, 20);
    let (day, shift) = ei_core::calendar::shift_of(&received);
    let record = edit(submission(&fx, &d[0], "uuid-move-1", day, shift, received, &[]), |r| r.plate_photo = Some(jpeg(21)));
    // 正式分区目录的位置被一个普通文件占着：归位（建目录、改名）失败
    let blocker = store::originals_root(&config).join(crate::photos::partition_of(received.date_naive()));
    std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
    std::fs::write(&blocker, b"x").unwrap();
    let mut client = db.app_client();
    let error = import_record(&config, &mut client, &record, true).expect_err("归位失败要报错");
    assert!(format!("{error:#}").contains("照片归位失败"), "{error:#}");
    assert_eq!(client.query_one("SELECT COUNT(*) FROM photo_files", &[]).unwrap().get::<_, i64>(0), 1, "记录已入账");
    assert_eq!(files_under(&staging_root(&config)).len(), 1, "照片留在暂存区");
    // 再收拾一次：还挪不动就留着
    assert_eq!(recover_staged_photos(&config, &mut client).unwrap(), (0, 0));
    std::fs::remove_file(&blocker).unwrap();
    // 暂存区里另放两张没登记的：一张放了很久（孤儿，删）、一张刚写的（可能是别的事务正在用，不动）
    let orphan = staging_root(&config).join("0123456789abcdef0123456789abcdef.jpg");
    let fresh = staging_root(&config).join("fedcba9876543210fedcba9876543210.jpg");
    std::fs::write(&orphan, b"orphan").unwrap();
    std::fs::write(&fresh, b"fresh").unwrap();
    let old = std::time::SystemTime::now() - STAGING_ORPHAN_AGE - std::time::Duration::from_secs(60);
    std::fs::File::options().write(true).open(&orphan).unwrap().set_modified(old).unwrap();
    assert_eq!(recover_staged_photos(&config, &mut client).unwrap(), (1, 1));
    assert!(!orphan.exists() && fresh.exists());
    std::fs::remove_file(&fresh).unwrap();
    assert_photos_in_place(&config, &mut client);
    assert_eq!(import_record(&config, &mut client, &record, true).unwrap(), Outcome::Duplicate, "重试不重复入账");
}

// ---------------------------------------------------------------------------------------------
// 拦截区放行 / 作废并发；收件登记并发
// ---------------------------------------------------------------------------------------------

/// 两条用旧令牌、作废之后才收妥的记录进拦截区（PostgreSQL 侧导入），返回它们的拦截行号。
fn held_scene(fx: &Fixture, db: &TestDb, config: &MainConfig) -> Vec<i64> {
    let d = devices_for(fx, 1);
    let old = d[0].clone();
    devices::reissue_token(&fx.connection, d[0].id, "标签污损", "测试").expect("作废重发");
    copy_master(fx, db);
    let mut client = db.app_client();
    let received = factory_now() + Span::seconds(5);
    let (day, shift) = ei_core::calendar::shift_of(&received);
    let names = item_names(fx, &old);
    (0..2)
        .map(|n| {
            let record = with_fault(
                edit(submission(fx, &old, &format!("uuid-held-race-{n}"), day, shift, received + Span::seconds(n), &[&names[0]]), |r| {
                    r.plate_photo = Some(jpeg(30 + n as u32))
                }),
                &names[0],
                vec![jpeg(40 + n as u32)],
            );
            assert!(matches!(import_record(config, &mut client, &record, true).unwrap(), Outcome::Held(_)));
            client.query_one("SELECT id FROM held_records WHERE submission_uuid=$1", &[&format!("uuid-held-race-{n}")]).unwrap().get(0)
        })
        .collect()
}

#[test]
fn 拦截放行两人同时点只成一个_放行与作废同时点只成一个() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let dir = tempfile::tempdir().unwrap();
    let config = pg_config(&fx, &dir);
    let held = held_scene(&fx, &db, &config);
    assert!(files_under(&store::originals_root(&config)).is_empty(), "拦截的记录不在正式区留照片");
    assert!(files_under(&staging_root(&config)).is_empty());
    // 两人同时放行同一条
    let barrier = Arc::new(Barrier::new(2));
    let results: Vec<anyhow::Result<String>> = (0..2)
        .map(|n| {
            let (barrier, mut client, config, id) = (barrier.clone(), db.app_client(), config.clone(), held[0]);
            std::thread::spawn(move || {
                barrier.wait();
                release_held(&config, &mut client, id, &format!("设备员{n}"), "核实")
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|h| h.join().unwrap())
        .collect();
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "只成一个：{results:?}");
    assert!(results.iter().any(|r| r.as_ref().is_err_and(|e| format!("{e:#}").contains(ALREADY_HANDLED))));
    let mut client = db.app_client();
    let count = |client: &mut Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM submissions WHERE submission_uuid='uuid-held-race-0'"), 1);
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM audit_log WHERE action='拦截记录放行'"), 1);
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM photo_files"), 2);
    assert_photos_in_place(&config, &mut client);
    // 放行与作废同时点
    let barrier = Arc::new(Barrier::new(2));
    let releaser = {
        let (barrier, mut client, config, id) = (barrier.clone(), db.app_client(), config.clone(), held[1]);
        std::thread::spawn(move || {
            barrier.wait();
            release_held(&config, &mut client, id, "设备员甲", "核实").is_ok()
        })
    };
    let voider = {
        let (barrier, mut client, id) = (barrier.clone(), db.app_client(), held[1]);
        std::thread::spawn(move || {
            barrier.wait();
            write_tx(&mut client, "作废", |tx| void_held(tx, id, "设备员乙", "误用旧标签")).is_ok()
        })
    };
    let (released, voided) = (releaser.join().unwrap(), voider.join().unwrap());
    assert!(released ^ voided, "放行与作废只成一个（放行 {released}，作废 {voided}）");
    let state: String = client.query_one("SELECT state FROM held_records WHERE id=$1", &[&held[1]]).unwrap().get(0);
    let imported = count(&mut client, "SELECT COUNT(*) FROM submissions WHERE submission_uuid='uuid-held-race-1'");
    assert_eq!((state.as_str(), imported), if released { ("released", 1) } else { ("voided", 0) });
    assert_photos_in_place(&config, &mut client);
    assert_eq!(files_under(&store::originals_root(&config)).len() as i64, count(&mut client, "SELECT COUNT(*) FROM photo_files"), "正式目录没有孤儿");
    // 已处理过的再点：放行、作废都报已处理过
    let error = release_held(&config, &mut client, held[0], "设备员丙", "再点").unwrap_err();
    assert!(format!("{error:#}").contains(ALREADY_HANDLED));
    let error = write_tx(&mut client, "作废", |tx| void_held(tx, held[0], "设备员丙", "再点")).unwrap_err();
    assert!(format!("{error:#}").contains(ALREADY_HANDLED));
    let error = write_tx(&mut client, "作废", |tx| void_held(tx, held[0], "设备员丙", " ")).unwrap_err();
    assert!(format!("{error:#}").contains("作废说明"));
}

#[test]
fn 收件登记_几个执行者同时收件不重复_已有未了结任务不再登记() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let dir = tempfile::tempdir().unwrap();
    let config = pg_config(&fx, &dir);
    for n in 0..3 {
        put(&config, &batch(&fx, &[serde_json::json!({"n": n})]));
    }
    let barrier = Arc::new(Barrier::new(4));
    let total: usize = (0..4)
        .map(|_| {
            let (barrier, mut client, config) = (barrier.clone(), db.app_client(), config.clone());
            std::thread::spawn(move || {
                barrier.wait();
                collect_inbox(&config, &mut client).unwrap()
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|h| h.join().unwrap())
        .sum();
    assert_eq!(total, 3);
    let mut client = db.app_client();
    assert_eq!(collect_inbox(&config, &mut client).unwrap(), 0);
    assert_eq!(client.query_one("SELECT COUNT(*) FROM task_queue WHERE kind=$1", &[&TASK_IMPORT_PACKAGE]).unwrap().get::<_, i64>(0), 3);
}

#[test]
fn 单条导入_与sqlite版import_record_savepoint结果一致() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let d = devices_for(&fx, 2);
    copy_master(&fx, &db);
    let dir = tempfile::tempdir().unwrap();
    let config = pg_config(&fx, &dir);
    let names = item_names(&fx, &d[0]);
    let today = factory_now().date_naive() - Span::days(1);
    let records = [
        submission(&fx, &d[0], "uuid-single-1", today, Shift::Early, at(today, Shift::Early, 10), &[&names[0]]),
        submission(&fx, &d[0], "uuid-single-1", today, Shift::Early, at(today, Shift::Early, 10), &[&names[0]]),
        submission(&fx, &d[1], "short", today, Shift::Early, at(today, Shift::Early, 10), &[]),
        exception(&d[1], "uuid-single-e", today, Shift::Mid, at(today, Shift::Mid, 5)),
        exception(&d[1], "uuid-single-e2", today, Shift::Night, at(today, Shift::Night, 5)),
    ];
    let mut client = db.app_client();
    for record in &records {
        let sqlite = fx.import(record);
        let pg = import_record(&config, &mut client, record, true).unwrap();
        assert_eq!(pg, sqlite);
        assert_eq!(record_already_seen(&mut client, record.uuid()).unwrap(), crate::ferry_import::record_already_seen(&fx.connection, record.uuid()).unwrap());
    }
    // 免检申报缺原因：拒收
    let mut no_reason = exception(&d[1], "uuid-single-e3", today, Shift::Early, at(today, Shift::Early, 5));
    if let Record::Exception { data, .. } = &mut no_reason {
        data.reason = " ".into();
    }
    assert_eq!(import_record(&config, &mut client, &no_reason, true).unwrap(), fx.import(&no_reason));
    for (table, sql) in snapshot_queries(false) {
        if ["ferry_records", "ferry_imports"].contains(&table) {
            continue;
        }
        assert_eq!(pg_rows(&mut client, &sql), sqlite_rows(&fx.connection, &sql), "{table}");
    }
}

// ---------------------------------------------------------------------------------------------
// #56 取包时间对账
// ---------------------------------------------------------------------------------------------

/// 直接记一条心跳流水（主系统处理时刻 `processed`、水位线 `watermark`、采集端偏快量下界 `skew`）。
fn seed_heartbeat(client: &mut Client, processed: FactoryTime, watermark: FactoryTime, skew: f64) {
    client
        .execute(
            "INSERT INTO ferry_heartbeats(sent_at, received_at, backlog, watermark, skew_low_seconds) VALUES ($1,$1,0,$2,$3)",
            &[&moment_text(&processed), &moment_text(&watermark), &skew],
        )
        .unwrap();
}

fn pickup_flags(client: &mut Client) -> Rows {
    pg_rows(client, &format!("SELECT s.submission_uuid FROM flags f JOIN submissions s ON s.id=f.submission_id WHERE f.kind='{}' ORDER BY 1", store::FLAG_PICKUP_MISMATCH))
}

fn record_at(fx: &Fixture, device: &Device, uuid: &str, received: FactoryTime) -> Record {
    let (day, shift) = ei_core::calendar::shift_of(&received);
    submission(fx, device, uuid, day, shift, received, &[])
}

#[test]
fn 取包时间对账_早于已确认水位线的旧记录与未来时间标红_正常顺序不标红_一个包只通知一次() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let d = devices_for(&fx, 2);
    copy_master(&fx, &db);
    let dir = tempfile::tempdir().unwrap();
    let config = pg_config(&fx, &dir);
    let mut client = db.app_client();
    let now = factory_now();
    // 两小时前处理的心跳报：两个半小时前收到的记录都已送出
    seed_heartbeat(&mut client, now - Span::hours(2), now - Span::minutes(150), 0.0);
    let item = item_names(&fx, &d[1])[0].clone();
    let old = record_at(&fx, &d[0], "pickup-old-0000001", now - Span::hours(30));
    let normal = record_at(&fx, &d[0], "pickup-new-0000001", now - Span::minutes(20));
    let future = record_at(&fx, &d[1], "pickup-future-00001", now + Span::minutes(30));
    let old_supplement = supplement(&d[1], "pickup-supp-old-001", (now - Span::hours(30)).date_naive(), Shift::Early, now - Span::hours(30), &item, vec![]);
    let package = batch(&fx, &[value(&old), value(&normal), value(&future), value(&old_supplement)]);
    feed_pg(&config, &mut client, &package);
    assert_eq!(pg_rows(&mut client, "SELECT COUNT(*)::text FROM submissions"), vec![vec!["4".to_string()]], "对账只标红、不拒收");
    assert_eq!(
        pickup_flags(&mut client),
        vec![vec!["pickup-future-00001".to_string()], vec!["pickup-old-0000001".to_string()], vec!["pickup-supp-old-001".to_string()]]
    );
    let details = pg_rows(&mut client, &format!("SELECT detail FROM flags WHERE kind='{}' ORDER BY id", store::FLAG_PICKUP_MISMATCH));
    assert!(details[0][0].contains("早于已确认的摆渡水位线"), "{details:?}");
    assert!(details[1][0].contains("早于已确认的摆渡水位线"), "{details:?}");
    assert!(details[2][0].contains("还晚"), "{details:?}");
    assert_eq!(
        pg_rows(&mut client, &format!("SELECT dedupe_key FROM notifications WHERE kind='{}'", store::NOTICE_PICKUP_MISMATCH)),
        vec![vec![format!("pickup-mismatch:{}", package.filename)]],
        "一个包只通知一次"
    );
}

#[test]
fn 取包时间对账_心跳还在余量内不算已确认_采集端整体偏快不逐条标红() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let d = devices_for(&fx, 1);
    copy_master(&fx, &db);
    let dir = tempfile::tempdir().unwrap();
    let config = pg_config(&fx, &dir);
    let mut client = db.app_client();
    let now = factory_now();
    // 心跳刚刚才处理（同一轮摆渡里包与心跳先后到达），水位线虽已越过旧记录，也还不算「已确认」；采集端偏快约 10 分钟
    seed_heartbeat(&mut client, now - Span::minutes(1), now - Span::minutes(5), 600.0);
    let behind = record_at(&fx, &d[0], "pickup-slack-000001", now - Span::hours(3));
    let fast_clock = record_at(&fx, &d[0], "pickup-fast-0000001", now + Span::minutes(9));
    feed_pg(&config, &mut client, &batch(&fx, &[value(&behind), value(&fast_clock)]));
    assert_eq!(pg_rows(&mut client, "SELECT COUNT(*)::text FROM submissions"), vec![vec!["2".to_string()]]);
    assert!(pickup_flags(&mut client).is_empty(), "{:?}", pickup_flags(&mut client));
}

// ---------------------------------------------------------------------------------------------
// 工单 #64：短暂故障自己恢复、不误判漏检、收件箱没有删除权限
// ---------------------------------------------------------------------------------------------

/// 收件 + 导入车道跑一轮。
fn drain_pg(config: &MainConfig, client: &mut Client) -> usize {
    collect_inbox(config, client).expect("收件");
    let handler = dispatch(config);
    process_available(client, &IMPORT_LANE, &Executor::new(&IMPORT_LANE, 0), &LeaseKeeper::new(), &handler, None).expect("导入")
}

fn one(client: &mut Client, sql: &str) -> String {
    client.query_one(sql, &[]).unwrap().get(0)
}

// 用指向自己的软链接造「读不出来」，只有 Unix 有这个办法；Windows 工作站上跳过（#69）
#[cfg(unix)]
#[test]
fn t64_包到了却导不进_不判漏检_满24小时待核_修好后自己导入且不误标() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let device = devices_for(&fx, 1).remove(0);
    copy_master(&fx, &db);
    let dir = tempfile::tempdir().unwrap();
    let config = pg_config(&fx, &dir);
    let mut client = db.app_client();
    let day = factory_now().date_naive() - Span::days(3);
    let times = shift_times(day, Shift::Early);
    let received = at(day, Shift::Early, 20);
    let record = submission(&fx, &device, "uuid-t64-stuck", day, Shift::Early, received, &[]);
    // 与采集端一样：包的生成时刻 = 包内最早收到时刻
    let (_, filename, data) = build_package(
        Kind::Batch,
        &serde_json::json!({ "records": [value(&record)] }),
        &config.passphrase,
        received.with_timezone(&chrono::Utc),
    );
    // 读不出来的包：指向自己的软链接（以 root 跑测试时去不掉读权限），系统报「链接套了太多层」
    std::fs::create_dir_all(&config.ferry_inbox).unwrap();
    let path = config.ferry_inbox.join(&filename);
    std::os::unix::fs::symlink(&path, &path).unwrap();
    for _ in 0..7 {
        client.execute("UPDATE task_queue SET available_at='2000-01-01T00:00:00.000Z'", &[]).unwrap();
        drain_pg(&config, &mut client);
    }
    let waiting = one(&mut client, "SELECT state || attempts || last_error FROM task_queue");
    assert!(waiting.starts_with("pending0读摆渡包"), "读不出来不算「没有这个包」，也不占重试次数：{waiting}");
    // 包是早班当天 08:50 收、约一小时后到的；之后心跳照常到，水位线早过了这一班
    let arrived = received + Span::hours(1);
    let utc = |moment: FactoryTime| moment.with_timezone(&chrono::Utc).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    client.execute("UPDATE task_queue SET enqueued_at=$1", &[&utc(arrived)]).unwrap();
    let watermark = times.missing_frozen_at() + Span::hours(20);
    write_tx(&mut client, "心跳", |tx| {
        tx.execute("INSERT INTO ferry_link(id, last_heartbeat_at, watermark, unpacked_records) VALUES (1, $1, $1, 0)", &[&moment_text(&watermark)])?;
        crate::workbench::pg::log_heartbeat(tx, &watermark, 0, &moment_text(&watermark), &watermark)
    })
    .unwrap();
    let state = |client: &mut Client, shift: Shift, now: &FactoryTime| crate::ledger::pg::load(client, vec![device.clone()], day, day).unwrap().state(&device, day, shift, now);
    let soon = times.missing_frozen_at() + Span::hours(2);
    use crate::ledger::ShiftState;
    assert_eq!(state(&mut client, Shift::Early, &soon), ShiftState::AwaitingFerry, "包已到、没导成，不能判漏检");
    assert_eq!(state(&mut client, Shift::Early, &(times.missing_frozen_at() + Span::hours(24))), ShiftState::FerryFailed, "满 24 小时单列待核");
    let after_mid = shift_times(day, Shift::Mid).missing_frozen_at() + Span::hours(1);
    assert_eq!(state(&mut client, Shift::Mid, &after_mid), ShiftState::Missing, "包到达之后才开的班次照常判漏检");
    crate::ledger::pg::freeze_missed_shifts_since(&mut client, &after_mid, Some(day)).unwrap();
    let frozen = format!("SELECT string_agg(shift_key, ',' ORDER BY shift_key) FROM missed_shift_verdicts WHERE device_id={} AND biz_date='{day}'", device.id);
    assert!(!one(&mut client, &frozen).contains("early"), "没有误冻早班");
    assert!(crate::workbench::pg::import_tasks_waiting(&mut client).unwrap());

    // 环境修好：不用人点，下一轮自己导入；取包时刻按第一次看见它算，不标「收到时间对不上」
    std::fs::remove_file(&path).unwrap();
    put(&config, &Package { filename: filename.clone(), data });
    client.execute("UPDATE task_queue SET available_at='2000-01-01T00:00:00.000Z'", &[]).unwrap();
    drain_pg(&config, &mut client);
    assert_eq!(state(&mut client, Shift::Early, &after_mid), ShiftState::OnTime);
    let flags: i64 = client.query_one("SELECT COUNT(*) FROM flags WHERE kind=$1", &[&FLAG_PICKUP_MISMATCH]).unwrap().get(0);
    assert_eq!(flags, 0);
}

#[test]
fn t64_收件箱删不掉_只导一次并给出说明_权限修好后自己清掉_旧心跳不刷新链路() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let device = devices_for(&fx, 1).remove(0);
    copy_master(&fx, &db);
    let dir = tempfile::tempdir().unwrap();
    let config = pg_config(&fx, &dir);
    let mut client = db.app_client();
    let day = factory_now().date_naive() - Span::days(2);
    let package = batch(&fx, &[value(&submission(&fx, &device, "uuid-t64-perm", day, Shift::Early, at(day, Shift::Early, 20), &[]))]);
    // 挪不进归档目录（用普通文件占住它），效果与收件目录没有删除权限一样：包留在收件箱里
    std::fs::create_dir_all(&config.data_dir).unwrap();
    let archive = config.data_dir.join(crate::restore::ARCHIVE_DIR);
    std::fs::write(&archive, b"x").unwrap();
    put(&config, &package);
    for _ in 0..3 {
        drain_pg(&config, &mut client);
    }
    assert_eq!(one(&mut client, "SELECT COUNT(*)::TEXT FROM ferry_imports"), "1", "没有一遍遍重导");
    assert!(!inbox_has_unimported(&config.ferry_inbox), "已导入完，不挡封账版");
    let message = undeletable_message(&config.ferry_inbox).expect("给出说明");
    assert!(message.contains("1 个包已经处理完但删不掉"), "{message}");
    let round = crate::worker::pg::lane_round(&config, &mut client, &IMPORT_LANE, &Executor::new(&IMPORT_LANE, 0), &LeaseKeeper::new(), true, None);
    assert!(round.unwrap_err().to_string().contains("删除权限"), "收件的执行者每轮报错，连续十分钟就上页面告警");
    std::fs::remove_file(&archive).unwrap();
    for (path, entry) in undeletable().iter_mut() {
        if path.starts_with(&config.ferry_inbox) {
            entry.1 = Instant::now().checked_sub(UNDELETABLE_RETRY).unwrap();
        }
    }
    drain_pg(&config, &mut client);
    assert_eq!(undeletable_message(&config.ferry_inbox), None);
    assert!(archive.join(&package.filename).is_file() && list_ready_packages(&config.ferry_inbox).is_empty());

    // 同一个心跳包再来一遍：不当成新心跳
    let sent = moment_text(&factory_now());
    let payload = serde_json::json!({ "sent_at": sent, "watermark": sent, "unpacked_records": 0 });
    let (_, filename, data) = build_package(Kind::Heartbeat, &payload, &config.passphrase, chrono::Utc::now());
    let heartbeat = Package { filename, data };
    put(&config, &heartbeat);
    drain_pg(&config, &mut client);
    client.execute("UPDATE ferry_link SET last_heartbeat_at='2026-01-01T00:00:00+08:00'", &[]).unwrap();
    put(&config, &heartbeat);
    drain_pg(&config, &mut client);
    assert_eq!(one(&mut client, "SELECT last_heartbeat_at FROM ferry_link"), "2026-01-01T00:00:00+08:00");
    assert_eq!(one(&mut client, "SELECT COUNT(*)::TEXT FROM ferry_heartbeats"), "1");
    assert_eq!(one(&mut client, "SELECT string_agg(result, ',' ORDER BY id) FROM ferry_imports WHERE kind='heartbeat'"), "心跳,重复");
}
