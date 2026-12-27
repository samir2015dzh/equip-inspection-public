//! 工单 #77①② 验收测试（PostgreSQL 主系统的摆渡导入）。
//!   ① 一条记录的文字里带 NUL（0x00，PostgreSQL 存不了）不许拖垮整包：进门检查直接拒收这一条（第一层），
//!      漏网的由「数据类库错误（SQLSTATE 22 类）按拒收登记」兜底（第二层）；环境类库错误仍整包重试，约束类（23 类）照旧算任务失败。
//!   ② 同班改单版先到、首版后到：故障照沿用、「误填」、「异常改回正常」标红与事件的待确认作废要回补到与顺序到达一致。
//! 需要 PostgreSQL（EI_TEST_PG_URL），CI 里 EI_REQUIRE_PG=1 强制运行；不连库的纯判断用例照常跑。

use crate::MainConfig;
use crate::devices::Device;
use crate::ferry_import::pg::tests::{Rows, assert_photos_in_place, at, batch, devices_for, dispatch, edit, files_under, item_names, jpeg, pg_rows, put, snapshot_queries, value, SecondSystem, second_system_like,
};
use crate::ferry_import::pg::{collect_inbox, data_error_reject_reason, import_record, is_data_class_state, staging_root};
use crate::ferry_import::{Outcome, control_char_reject_reason, without_nul};
use crate::pg::testing::TestDb;
use crate::store::FLAG_ABNORMAL_TO_NORMAL;
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_submission};
use crate::worker::IMPORT_LANE;
use crate::worker::queue::{Executor, LeaseKeeper, process_available, retry_failed};
use chrono::Duration as Span;
use ei_core::calendar::{Shift, factory_now, moment_text};
use ei_core::contract::{ExceptionRecord, HoursRecord, Record, ResultEntry, SubmissionRecord, SupplementItem, SupplementRecord};
use ei_core::ferry_package::list_ready_packages;
use postgres::Client;
use std::collections::BTreeMap;

// ---------------------------------------------------------------------------------------------
// #77①：单条记录的数据类错误不拖垮整包
// ---------------------------------------------------------------------------------------------

/// 收件 + 一个执行者把导入车道跑到空，返回处理（含失败）的任务数。与后台同一入口。
fn run_import_lane(config: &MainConfig, client: &mut Client) -> usize {
    collect_inbox(config, client).expect("收件");
    let handler = dispatch(config);
    process_available(client, &IMPORT_LANE, &Executor::new(&IMPORT_LANE, 0), &LeaseKeeper::new(), &handler, None).expect("导入车道")
}

/// 把退避中的任务拨成立刻可领（测试不等退避时长）。
fn make_due(client: &mut Client) {
    client.execute("UPDATE task_queue SET available_at='2000-01-01T00:00:00.000Z' WHERE state='pending'", &[]).expect("拨到期");
}

/// 导入任务的（状态, 尝试次数）。
fn import_tasks(client: &mut Client) -> Vec<Vec<String>> {
    pg_rows(client, "SELECT state, attempts::text FROM task_queue WHERE kind='import_package' ORDER BY id")
}

/// 逐条结果行：（记录编号, 结果），按登记先后。
fn record_results(client: &mut Client) -> Vec<(String, String)> {
    client
        .query("SELECT COALESCE(submission_uuid,''), result FROM ferry_records ORDER BY id", &[])
        .expect("逐条结果")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter().map(|(uuid, result)| (uuid.to_string(), result.to_string())).collect()
}

fn detail_of(client: &mut Client, uuid: &str) -> String {
    client.query_one("SELECT detail FROM ferry_records WHERE submission_uuid=$1", &[&uuid]).expect("这条的结果行").get(0)
}

fn imported_uuids(client: &mut Client) -> Vec<String> {
    client.query("SELECT submission_uuid FROM submissions ORDER BY submission_uuid", &[]).expect("入账的记录").iter().map(|row| row.get(0)).collect()
}

/// 夹具：点检记录落库时按签名让库报指定 SQLSTATE 的错（数据类 22003、环境类 53100、约束类 23514），用来触发进门检查拦不到的库错误。
const FAULT_TRIGGER: &str = "CREATE FUNCTION t77_fault() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
       IF NEW.signer = '夹具数据类' THEN RAISE EXCEPTION '夹具造的库报错原文' USING ERRCODE = '22003';
       ELSIF NEW.signer = '夹具环境类' THEN RAISE EXCEPTION '夹具造的库报错原文' USING ERRCODE = '53100';
       ELSIF NEW.signer = '夹具约束类' THEN RAISE EXCEPTION '夹具造的库报错原文' USING ERRCODE = '23514';
       END IF; RETURN NEW; END $$;
     CREATE TRIGGER t77_fault BEFORE INSERT ON submissions FOR EACH ROW EXECUTE FUNCTION t77_fault();";
const DROP_FAULT_TRIGGER: &str = "DROP TRIGGER t77_fault ON submissions; DROP FUNCTION t77_fault();";

#[test]
fn t77_1_包里一条记录签名带_nul_只拒收这一条_同包其余照常入账_任务完成_重跑不重复入账() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let d = devices_for(&fx, 3);
    let config = fx.config.clone();
    let mut client = db.app_client();
    let day = factory_now().date_naive() - Span::days(1);
    let first = pg_submission(&fx, &d[0], "77010000000000000000000000000001", day, Shift::Early, at(day, Shift::Early, 20), &[]);
    let poisoned = edit(pg_submission(&fx, &d[1], "77010000000000000000000000000002", day, Shift::Early, at(day, Shift::Early, 21), &[]), |r| {
        r.signer = "测试\u{0}签名".into();
        r.plate_photo = Some(jpeg(71)); // 带照片：拒收后暂存区、正式目录都不许留东西
    });
    let third = pg_submission(&fx, &d[2], "77010000000000000000000000000003", day, Shift::Early, at(day, Shift::Early, 22), &[]);
    let package = batch(&fx, &[value(&first), value(&poisoned), value(&third)]);
    put(&config, &package);
    assert_eq!(run_import_lane(&config, &mut client), 1);

    assert_eq!(imported_uuids(&mut client), ["77010000000000000000000000000001", "77010000000000000000000000000003"], "第一、三条入账");
    assert_eq!(
        record_results(&mut client),
        pairs(&[("77010000000000000000000000000001", "入账"), ("77010000000000000000000000000002", "拒收"), ("77010000000000000000000000000003", "入账")])
    );
    let reason = detail_of(&mut client, "77010000000000000000000000000002");
    assert!(reason.contains("签名") && reason.contains("不可见控制字符"), "拒收原因要让人看得懂是哪个字段、什么毛病：{reason}");
    assert!(!reason.contains("invalid byte") && !reason.contains('\u{0}'), "不许把库报错原文或 NUL 本身写进原因：{reason}");
    assert_eq!(import_tasks(&mut client), [["done", "1"]], "任务一次做完，不是 failed");
    assert_eq!(
        pg_rows(&mut client, "SELECT result, detail FROM ferry_imports"),
        [["部分导入", "共 3 条：入账 2、重复 0、拦截 0、拒收 1"]],
        "包级结果照常登记"
    );
    assert!(list_ready_packages(&config.ferry_inbox).is_empty(), "导完的包离开收件箱");
    assert!(config.data_dir.join(crate::restore::ARCHIVE_DIR).join(&package.filename).is_file(), "包进归档（被拒收的那条留在归档包里可查）");
    assert!(!crate::monthly_package::pg::imports_pending(&config, &mut client).unwrap(), "不再挡月度封账");
    assert!(files_under(&staging_root(&config)).is_empty() && files_under(&crate::store::originals_root(&config)).is_empty(), "拒收的记录不留照片");

    // 同一个包再送一遍（重复摆渡）：不重复入账
    put(&config, &package);
    run_import_lane(&config, &mut client);
    assert_eq!(imported_uuids(&mut client).len(), 2);
    assert_eq!(client.query_one("SELECT COUNT(*) FROM ferry_records WHERE result='入账'", &[]).unwrap().get::<_, i64>(0), 2, "入账只登记过两条");
    assert!(import_tasks(&mut client).iter().all(|task| task[0] == "done"));
}

#[test]
fn t77_1_数据类库错误兜底_进门检查拦不到的也只拒收这一条_原因不贴库报错原文() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let d = devices_for(&fx, 3);
    let config = fx.config.clone();
    db.migrator_client().batch_execute(FAULT_TRIGGER).unwrap();
    let mut client = db.app_client();
    let day = factory_now().date_naive() - Span::days(1);
    let first = pg_submission(&fx, &d[0], "77011000000000000000000000000001", day, Shift::Early, at(day, Shift::Early, 20), &[]);
    let refused_by_db = edit(pg_submission(&fx, &d[1], "77011000000000000000000000000002", day, Shift::Early, at(day, Shift::Early, 21), &[]), |r| {
        r.signer = "夹具数据类".into();
        r.plate_photo = Some(jpeg(72));
    });
    let third = pg_submission(&fx, &d[2], "77011000000000000000000000000003", day, Shift::Early, at(day, Shift::Early, 22), &[]);
    assert_eq!(control_char_reject_reason(&refused_by_db), None, "这条过得了进门检查，靠库报错兜底");
    let package = batch(&fx, &[value(&first), value(&refused_by_db), value(&third)]);
    put(&config, &package);
    assert_eq!(run_import_lane(&config, &mut client), 1);

    assert_eq!(imported_uuids(&mut client), ["77011000000000000000000000000001", "77011000000000000000000000000003"]);
    assert_eq!(
        record_results(&mut client),
        pairs(&[("77011000000000000000000000000001", "入账"), ("77011000000000000000000000000002", "拒收"), ("77011000000000000000000000000003", "入账")])
    );
    let reason = detail_of(&mut client, "77011000000000000000000000000002");
    assert!(reason.contains("22003") && reason.contains("数值超出"), "原因带错误码与中文说明：{reason}");
    assert!(!reason.contains("夹具造的库报错原文"), "库报错原文只进日志，不贴给页面：{reason}");
    assert_eq!(import_tasks(&mut client), [["done", "1"]]);
    assert_eq!(pg_rows(&mut client, "SELECT result, detail FROM ferry_imports"), [["部分导入", "共 3 条：入账 2、重复 0、拦截 0、拒收 1"]]);
    assert!(list_ready_packages(&config.ferry_inbox).is_empty());
    assert!(files_under(&staging_root(&config)).is_empty() && files_under(&crate::store::originals_root(&config)).is_empty(), "回滚的那条不留照片");
    assert_eq!(client.query_one("SELECT COUNT(*) FROM photo_files", &[]).unwrap().get::<_, i64>(0), 0);
}

#[test]
fn t77_1_环境类库错误仍整包重试_不占次数_此前已拒收的那条重跑时不再处理() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let d = devices_for(&fx, 4);
    let config = fx.config.clone();
    let mut migrator = db.migrator_client();
    migrator.batch_execute(FAULT_TRIGGER).unwrap();
    let mut client = db.app_client();
    let day = factory_now().date_naive() - Span::days(1);
    let record = |index: usize, uuid: &str, signer: &str| {
        let signer = signer.to_string();
        edit(pg_submission(&fx, &d[index], uuid, day, Shift::Early, at(day, Shift::Early, 20 + index as i64), &[]), move |r| r.signer = signer)
    };
    let (a, nul, env, c) = ("77012000000000000000000000000001", "77012000000000000000000000000002", "77012000000000000000000000000003", "77012000000000000000000000000004");
    let package = batch(
        &fx,
        &[value(&record(0, a, "测试签名")), value(&record(1, nul, "测试\u{0}签名")), value(&record(2, env, "夹具环境类")), value(&record(3, c, "测试签名"))],
    );
    put(&config, &package);
    run_import_lane(&config, &mut client);
    // 第三条遇环境故障：任务放回待处理、不占次数；它既没入账也没被拒收，后面的还没轮到；包留在收件箱
    assert_eq!(import_tasks(&mut client), [["pending", "0"]], "环境故障不算进尝试次数、不转人工");
    assert_eq!(record_results(&mut client), pairs(&[(a, "入账"), (nul, "拒收")]), "环境故障的那条不许登记成拒收");
    assert_eq!(list_ready_packages(&config.ferry_inbox), [package.filename.clone()]);

    // 环境好了：接着做。此前登记过的两条沿用原结果（被拒收的不再试一遍、不多登记一行），剩下两条入账
    migrator.batch_execute(DROP_FAULT_TRIGGER).unwrap();
    make_due(&mut client);
    run_import_lane(&config, &mut client);
    assert_eq!(import_tasks(&mut client), [["done", "1"]]);
    assert_eq!(record_results(&mut client), pairs(&[(a, "入账"), (nul, "拒收"), (env, "入账"), (c, "入账")]));
    assert_eq!(imported_uuids(&mut client), [a, env, c]);
    assert_eq!(pg_rows(&mut client, "SELECT result, detail FROM ferry_imports"), [["部分导入", "共 4 条：入账 3、重复 0、拦截 0、拒收 1"]]);
    assert!(list_ready_packages(&config.ferry_inbox).is_empty());
}

#[test]
fn t77_1_约束类库错误不按拒收处理_照旧算任务失败退避重试() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let d = devices_for(&fx, 2);
    let config = fx.config.clone();
    db.migrator_client().batch_execute(FAULT_TRIGGER).unwrap();
    let mut client = db.app_client();
    let day = factory_now().date_naive() - Span::days(1);
    let (a, b) = ("77013000000000000000000000000001", "77013000000000000000000000000002");
    let first = pg_submission(&fx, &d[0], a, day, Shift::Early, at(day, Shift::Early, 20), &[]);
    let constraint = edit(pg_submission(&fx, &d[1], b, day, Shift::Early, at(day, Shift::Early, 21), &[]), |r| r.signer = "夹具约束类".into());
    let package = batch(&fx, &[value(&first), value(&constraint)]);
    put(&config, &package);
    run_import_lane(&config, &mut client);
    assert_eq!(import_tasks(&mut client), [["pending", "1"]], "约束冲突（23 类）多半是并发或程序问题，照旧记一次失败、退避重试");
    assert_eq!(record_results(&mut client), pairs(&[(a, "入账")]), "这条不登记成拒收");
    assert_eq!(list_ready_packages(&config.ferry_inbox), [package.filename.clone()]);
}

#[test]
fn t77_1_连试几次都失败的包_故障排除后在队列页点重试即放行_已入账的不重复() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let d = devices_for(&fx, 3);
    let config = fx.config.clone();
    let mut migrator = db.migrator_client();
    // 模拟库里一时的故障：带 NUL 的那条一碰就让库报 22021、连「拒收」也登记不下来（夹具在逐条结果表上让「拒收」行报同一个错），任务连试 5 次转 failed
    migrator
        .batch_execute(
            "CREATE FUNCTION t77_fault() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
               IF NEW.result = '拒收' THEN RAISE EXCEPTION 'invalid byte sequence for encoding \"UTF8\": 0x00' USING ERRCODE = '22021'; END IF;
               RETURN NEW; END $$;
             CREATE TRIGGER t77_fault BEFORE INSERT ON ferry_records FOR EACH ROW EXECUTE FUNCTION t77_fault();",
        )
        .unwrap();
    let mut client = db.app_client();
    let day = factory_now().date_naive() - Span::days(1);
    let (a, b, c) = ("77014000000000000000000000000001", "77014000000000000000000000000002", "77014000000000000000000000000003");
    let first = pg_submission(&fx, &d[0], a, day, Shift::Early, at(day, Shift::Early, 20), &[]);
    let poisoned = edit(pg_submission(&fx, &d[1], b, day, Shift::Early, at(day, Shift::Early, 21), &[]), |r| r.signer = "测试\u{0}签名".into());
    let third = pg_submission(&fx, &d[2], c, day, Shift::Early, at(day, Shift::Early, 22), &[]);
    let package = batch(&fx, &[value(&first), value(&poisoned), value(&third)]);
    put(&config, &package);
    for _ in 0..ei_core::task_queue::MAX_ATTEMPTS {
        run_import_lane(&config, &mut client);
        make_due(&mut client);
    }
    assert_eq!(import_tasks(&mut client), [["failed", "5"]], "连试 5 次转人工");
    assert_eq!(imported_uuids(&mut client), [a], "只有第一条入了账，第三条被挡在后面");
    assert_eq!(list_ready_packages(&config.ferry_inbox), [package.filename.clone()], "包留在收件箱");
    assert!(crate::monthly_package::pg::imports_pending(&config, &mut client).unwrap(), "挡着月度封账");

    // 故障排除（去掉夹具）：管理员在队列页点「重试」
    migrator.batch_execute("DROP TRIGGER t77_fault ON ferry_records; DROP FUNCTION t77_fault();").unwrap();
    let task_id: i64 = client.query_one("SELECT id FROM task_queue WHERE state='failed'", &[]).unwrap().get(0);
    assert!(retry_failed(&mut client, task_id).unwrap());
    run_import_lane(&config, &mut client);
    assert_eq!(import_tasks(&mut client), [["done", "1"]]);
    assert_eq!(record_results(&mut client), pairs(&[(a, "入账"), (b, "拒收"), (c, "入账")]), "第一条沿用先前的入账结果，不重复入账");
    assert_eq!(imported_uuids(&mut client), [a, c]);
    assert!(list_ready_packages(&config.ferry_inbox).is_empty());
    assert!(!crate::monthly_package::pg::imports_pending(&config, &mut client).unwrap(), "封账不再等");
}

#[test]
fn t77_1_编号或种类本身带_nul_拒收行照样登记得下来_不卡包() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let d = devices_for(&fx, 2);
    let config = fx.config.clone();
    let mut client = db.app_client();
    let day = factory_now().date_naive() - Span::days(1);
    let good = "77016000000000000000000000000001";
    let first = pg_submission(&fx, &d[0], good, day, Shift::Early, at(day, Shift::Early, 20), &[]);
    // 编号带 NUL 的点检记录（带照片：去重预查也不许把带 NUL 的编号送进库）；结构不合约定、种类与编号都带 NUL 的一条
    let bad_uuid = edit(pg_submission(&fx, &d[1], "7701600000000000\u{0}000000000000002", day, Shift::Early, at(day, Shift::Early, 21), &[]), |r| r.plate_photo = Some(jpeg(76)));
    let malformed = serde_json::json!({ "kind": "不认识\u{0}的种类", "submission_uuid": "7701600000000000\u{0}000000000000003" });
    let package = batch(&fx, &[value(&first), value(&bad_uuid), malformed]);
    put(&config, &package);
    assert_eq!(run_import_lane(&config, &mut client), 1);
    assert_eq!(import_tasks(&mut client), [["done", "1"]]);
    assert_eq!(imported_uuids(&mut client), [good]);
    assert_eq!(
        record_results(&mut client),
        pairs(&[(good, "入账"), ("7701600000000000000000000000002", "拒收"), ("7701600000000000000000000000003", "拒收")]),
        "拒收行里的编号去掉了 NUL"
    );
    assert!(detail_of(&mut client, "7701600000000000000000000000002").contains("记录编号里含不可见控制字符"));
    assert!(detail_of(&mut client, "7701600000000000000000000000003").contains("记录结构不合约定"));
    assert!(list_ready_packages(&config.ferry_inbox).is_empty());
    assert!(files_under(&staging_root(&config)).is_empty());
}

#[test]
fn t77_1_拦截区里带_nul_的旧记录放行时给出看得懂的失败原因_拦截行仍待处理() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let device = devices_for(&fx, 1).remove(0);
    let config = fx.config.clone();
    let mut client = db.app_client();
    let day = factory_now().date_naive() - Span::days(1);
    // 升级前进了拦截区的记录原样存成 JSON（NUL 在 JSON 里是转义写法，存得进去），放行时才会碰到库
    let held = edit(pg_submission(&fx, &device, "77017000000000000000000000000001", day, Shift::Early, at(day, Shift::Early, 20), &[]), |r| {
        r.signer = "测试\u{0}签名".into()
    });
    let held_id: i64 = client
        .query_one(
            "INSERT INTO held_records(submission_uuid, record_kind, device_id, division, reason, record_json, held_at) VALUES ($1,$2,$3,$4,'夹具：旧标签提交',$5,$6) RETURNING id",
            &[&held.uuid(), &held.kind_name(), &device.id, &device.division, &serde_json::to_string(&held).unwrap(), &crate::store::now_text()],
        )
        .unwrap()
        .get(0);
    let error = crate::ferry_import::pg::release_held(&config, &mut client, held_id, "测试设备员", "核实无误").expect_err("带 NUL 的记录入不了账");
    let message = format!("{error:#}");
    assert!(message.contains("放行入账失败") && message.contains("签名里含不可见控制字符"), "{message}");
    assert!(!message.contains("invalid byte"), "{message}");
    assert_eq!(client.query_one("SELECT state FROM held_records WHERE id=$1", &[&held_id]).unwrap().get::<_, String>(0), "pending", "放行不成，仍待处理（可作废）");
    assert!(imported_uuids(&mut client).is_empty());
}

#[test]
fn t77_1_库报的_nul_错误确实归数据类_环境类与约束类不归() {
    for (state, data_class) in [("22021", true), ("22003", true), ("22P02", true), ("23505", false), ("23514", false), ("40001", false), ("40P01", false), ("08006", false), ("53100", false), ("55P03", false), ("57014", false), ("P0001", false)] {
        assert_eq!(is_data_class_state(state), data_class, "SQLSTATE {state}");
    }
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    // 真让库报一次 22021（文本参数带 NUL），核对错误链上认得出、给人看的原因不带库报错原文
    let error = anyhow::Error::from(client.query_one("SELECT $1::text", &[&"张\u{0}三"]).expect_err("PostgreSQL 的文本存不了 NUL")).context("摆渡导入一条记录");
    let reason = data_error_reject_reason(&error).expect("22021 归数据类");
    assert!(reason.contains("22021") && reason.contains("不可见控制字符"), "{reason}");
    assert!(!reason.contains("invalid byte"), "{reason}");
    assert!(!crate::worker::queue::is_environment(&error), "数据类错误不是环境故障");
    assert_eq!(data_error_reject_reason(&anyhow::anyhow!("包体 SHA-256 校验和不符")), None, "不是库错误的不归这类");
}

/// 四种记录各一条样例（文字全是虚构的）。进门检查是不连库的纯判断，样例也不从库里取：设备与点检项直接写在这里。
fn sample_records() -> Vec<Record> {
    let device = Device {
        id: 1,
        code: "101-01".into(),
        name: "样例设备".into(),
        division: "样例事业部".into(),
        team: "样例班组".into(),
        category: String::new(),
        template_id: Some(1),
        qr_token: "sample-token-0001".into(),
        created_at: String::new(),
        retired_at: None,
    };
    let day = factory_now().date_naive() - Span::days(1);
    let moment = at(day, Shift::Early, 20);
    let item = "主轴润滑油位".to_string();
    let result = |item_id: i64, item_name: &str, status: &str| ResultEntry {
        item_id,
        item_name: item_name.into(),
        status: status.into(),
        value: "0.5".into(),
        note: "备注".into(),
        auto_abnormal: false,
        misfiled: false,
        fault_photos: vec![jpeg(74)],
    };
    let submitted = Record::Submission {
        submission_uuid: "77015000000000000000000000000001".into(),
        data: SubmissionRecord {
            device_code: device.code.clone(),
            device_id: device.id,
            qr_token: device.qr_token.clone(),
            biz_date: day.to_string(),
            shift_key: Shift::Early.key().into(),
            version: 1,
            signer: "测试签名".into(),
            received_at: moment_text(&moment),
            form_opened_at: moment_text(&(moment - Span::minutes(3))),
            edit_reason: "改单".into(),
            discovered_at: moment_text(&moment),
            template_id: 1,
            template_version: 1,
            trial_run: false,
            plate_photo: Some(jpeg(73)),
            results: vec![result(1, &item, "abnormal"), result(2, "气源压力", "normal")],
        },
    };
    let header = |uuid: &str| (uuid.to_string(), device.code.clone(), device.id, device.qr_token.clone(), day.to_string(), Shift::Early.key().to_string());
    let (uuid, device_code, device_id, qr_token, biz_date, shift_key) = header("77015000000000000000000000000002");
    let exception = Record::Exception {
        submission_uuid: uuid,
        data: ExceptionRecord { device_code, device_id, qr_token, biz_date, shift_key, reason: "停机维修".into(), declarer: "测试申报人".into(), declared_at: moment_text(&moment) },
    };
    let (uuid, device_code, device_id, qr_token, biz_date, shift_key) = header("77015000000000000000000000000003");
    let supplement = Record::Supplement {
        submission_uuid: uuid,
        data: SupplementRecord {
            device_code,
            device_id,
            qr_token,
            biz_date,
            shift_key,
            signer: "补报人".into(),
            received_at: moment_text(&moment),
            discovered_at: moment_text(&moment),
            items: vec![SupplementItem { item_id: 0, item_name: item.clone(), note: "现场发现漏油".into(), fault_photos: vec![jpeg(75)] }],
        },
    };
    let (uuid, device_code, device_id, qr_token, biz_date, shift_key) = header("77015000000000000000000000000004");
    let hours = Record::Hours {
        submission_uuid: uuid,
        data: HoursRecord { device_code, device_id, qr_token, biz_date, shift_key, run_hours: Some(7.5), repair_hours: None, signer: "测试签名".into(), received_at: moment_text(&moment) },
    };
    vec![submitted, exception, supplement, hours]
}

/// 把 JSON 里每个文本叶子的路径列出来（照片数据与种类标签除外：照片不进文本列，种类标签带 NUL 的记录本身就解析不出来）。
fn text_leaves(value: &serde_json::Value, path: &mut Vec<String>, found: &mut Vec<Vec<String>>) {
    match value {
        serde_json::Value::String(_) if !matches!(path.last().map(String::as_str), Some("data_b64" | "kind")) => found.push(path.clone()),
        serde_json::Value::Array(list) => {
            for (index, child) in list.iter().enumerate() {
                path.push(index.to_string());
                text_leaves(child, path, found);
                path.pop();
            }
        }
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                path.push(key.clone());
                text_leaves(child, path, found);
                path.pop();
            }
        }
        _ => {}
    }
}

fn leaf_mut<'a>(value: &'a mut serde_json::Value, path: &[String]) -> &'a mut serde_json::Value {
    path.iter().fold(value, |node, key| match node {
        serde_json::Value::Array(list) => &mut list[key.parse::<usize>().expect("下标")],
        other => &mut other[key.as_str()],
    })
}

#[test]
fn t77_1_进门检查_四种记录的每个文本字段带_nul_都判拒收_别的控制字符不拒() {
    for record in sample_records() {
        assert_eq!(control_char_reject_reason(&record), None, "{}：干净的记录不拒", record.kind_name());
        let clean = value(&record);
        let mut leaves = Vec::new();
        text_leaves(&clean, &mut Vec::new(), &mut leaves);
        assert!(leaves.len() >= 7, "{}：样例记录的文本字段都列出来了", record.kind_name());
        for path in leaves {
            let mut dirty = clean.clone();
            let leaf = leaf_mut(&mut dirty, &path);
            *leaf = serde_json::Value::String(format!("前{}后", '\u{0}'));
            let poisoned: Record = serde_json::from_value(dirty).expect("仍是合约定的记录");
            let reason = control_char_reject_reason(&poisoned).unwrap_or_else(|| panic!("{} 的 {} 带 NUL 没被拦下", record.kind_name(), path.join(".")));
            assert!(reason.contains("不可见控制字符") && !reason.contains('\u{0}'), "{reason}");
        }
    }
    // 换行、制表符库存得下，备注里的换行是正常内容，不拒
    let multiline = edit(sample_records().remove(0), |r| r.results[0].note = "第一行\n第二行\t补充".into());
    assert_eq!(control_char_reject_reason(&multiline), None);
    assert_eq!(without_nul("张\u{0}三"), "张三");
    assert_eq!(without_nul("张三"), "张三");
}

// ---------------------------------------------------------------------------------------------
// #77②：同班几个版本不按版本号先后到达，最终结果要与顺序到达一致
// ---------------------------------------------------------------------------------------------

/// 按给定先后把几条记录逐条导入一个新库。每种到达顺序各用一个库，设备、记录编号都相同，快照可以直接比。
struct Arrived {
    client: Client,
    config: MainConfig,
    _system: SecondSystem,
}

fn arrive(fx: &PgFixture, order: &[&Record]) -> Option<Arrived> {
    let system = second_system_like(fx)?;
    let config = system.config.clone();
    let mut client = system.test_db.app_client();
    for record in order {
        let outcome = import_record(&config, &mut client, record, true).expect("导入");
        assert!(matches!(outcome, Outcome::Imported(..)), "{outcome:?}");
    }
    Some(Arrived { client, config, _system: system })
}

/// 现行版某项的故障照是哪条记录带来的、各表里与到达先后无关的业务列（不含主键、登记时刻、照片随机文件名）。
fn chain_snapshot(client: &mut Client) -> BTreeMap<&'static str, Rows> {
    let mut snapshot: BTreeMap<&'static str, Rows> = snapshot_queries(true)
        .into_iter()
        .filter(|(table, _)| ["submissions", "submission_items", "flags", "abnormal_events", "photo_files"].contains(table))
        .map(|(table, sql)| (table, pg_rows(client, &sql)))
        .collect();
    snapshot.insert(
        "故障照来源",
        pg_rows(
            client,
            "SELECT s.submission_uuid, i.item_name, COALESCE((SELECT string_agg(o.submission_uuid, ',' ORDER BY o.submission_uuid) \
               FROM json_array_elements_text(i.fault_files::json) AS f(name) JOIN photo_files p ON p.name=f.name JOIN submissions o ON o.id=p.submission_id), '-') \
             FROM submission_items i JOIN submissions s ON s.id=i.submission_id",
        ),
    );
    snapshot.insert("异常事件作废状态", pg_rows(client, "SELECT item_name, state, void_state, opened_at, COALESCE(closed_at,'-') FROM abnormal_events WHERE state<>'retracted'"));
    snapshot
}

fn assert_same_snapshot(expected: &BTreeMap<&'static str, Rows>, actual: &BTreeMap<&'static str, Rows>, label: &str) {
    for (table, rows) in expected {
        assert_eq!(&actual[table], rows, "{label}：{table} 与顺序到达不一致");
    }
}

/// 某条记录某项的（状态, 故障照是否沿用, 误填, 故障照来自哪条记录）。
fn item_row(client: &mut Client, uuid: &str, item: &str) -> (String, i64, i64, String) {
    let row = client
        .query_one(
            "SELECT i.status, i.fault_inherited, i.misfiled, COALESCE((SELECT string_agg(o.submission_uuid, ',' ORDER BY o.submission_uuid) \
               FROM json_array_elements_text(i.fault_files::json) AS f(name) JOIN photo_files p ON p.name=f.name JOIN submissions o ON o.id=p.submission_id), '-') \
             FROM submission_items i JOIN submissions s ON s.id=i.submission_id WHERE s.submission_uuid=$1 AND i.item_name=$2",
            &[&uuid, &item],
        )
        .expect("逐项结果");
    (row.get(0), row.get(1), row.get(2), row.get(3))
}

/// 标红：（记录编号, 种类），排好序。
fn flag_kinds(client: &mut Client) -> Vec<(String, String)> {
    let mut kinds: Vec<(String, String)> = client
        .query("SELECT s.submission_uuid, f.kind FROM flags f JOIN submissions s ON s.id=f.submission_id", &[])
        .expect("标红")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    kinds.sort();
    kinds
}

const V1: &str = "77020000000000000000000000000001";
const V2: &str = "77020000000000000000000000000002";
const V3: &str = "77020000000000000000000000000003";

/// 昨天早班的第 `number` 版：开班后 `minutes` 分钟收到，`abnormal` 列的项判异常，其余正常。
fn version(fx: &PgFixture, device: &Device, uuid: &str, number: i64, minutes: i64, abnormal: &[&str], change: impl FnOnce(&mut SubmissionRecord)) -> Record {
    let day = factory_now().date_naive() - Span::days(1);
    edit(pg_submission(fx, device, uuid, day, Shift::Early, at(day, Shift::Early, minutes), abnormal), |r| {
        r.version = number;
        change(r);
    })
}

fn claim_misfiled(record: &mut SubmissionRecord, item: &str) {
    for result in record.results.iter_mut().filter(|r| r.item_name == item) {
        result.misfiled = true;
    }
}

fn set_fault_photos(record: &mut SubmissionRecord, item: &str, photos: Vec<ei_core::contract::PhotoBlob>) {
    for result in record.results.iter_mut().filter(|r| r.item_name == item) {
        result.fault_photos = photos.clone();
    }
}

#[test]
fn t77_2_甲_首版异常带故障照_改单版仍异常不重拍_顺序与乱序到达结果一致() {
    let Some(fx) = pg_fixture() else { return };
    let device = devices_for(&fx, 1).remove(0);
    let item = item_names(&fx, &device)[0].clone();
    let v1 = version(&fx, &device, V1, 1, 20, &[&item], |r| {
        r.plate_photo = Some(jpeg(81));
        set_fault_photos(r, &item, vec![jpeg(82)]);
    });
    let v2 = version(&fx, &device, V2, 2, 60, &[&item], |_| {});
    let Some(mut in_order) = arrive(&fx, &[&v1, &v2]) else { return };
    let expected = chain_snapshot(&mut in_order.client);
    assert_eq!(item_row(&mut in_order.client, V2, &item), ("abnormal".into(), 1, 0, V1.into()), "顺序到达：现行版沿用首版的故障照（#4 第 2 条①）");

    let mut out_of_order = arrive(&fx, &[&v2, &v1]).unwrap();
    assert_eq!(item_row(&mut out_of_order.client, V2, &item), ("abnormal".into(), 1, 0, V1.into()), "乱序到达：首版后到要给现行版回补故障照");
    assert_same_snapshot(&expected, &chain_snapshot(&mut out_of_order.client), "改单版先到、首版后到");
    assert_photos_in_place(&out_of_order.config, &mut out_of_order.client);
}

#[test]
fn t77_2_乙_首版异常_改单版改回正常并注明误填_顺序与乱序到达结果一致() {
    let Some(fx) = pg_fixture() else { return };
    let device = devices_for(&fx, 1).remove(0);
    let item = item_names(&fx, &device)[0].clone();
    let v1 = version(&fx, &device, V1, 1, 20, &[&item], |r| r.plate_photo = Some(jpeg(83)));
    let v2 = version(&fx, &device, V2, 2, 60, &[], |r| claim_misfiled(r, &item));
    let Some(mut in_order) = arrive(&fx, &[&v1, &v2]) else { return };
    let expected = chain_snapshot(&mut in_order.client);
    assert_eq!(item_row(&mut in_order.client, V2, &item).2, 1, "顺序到达：误填标记成立");
    assert_eq!(flag_kinds(&mut in_order.client), [(V2.to_string(), FLAG_ABNORMAL_TO_NORMAL.to_string())], "顺序到达：有「异常改回正常」标红");
    assert_eq!(
        pg_rows(&mut in_order.client, "SELECT state, void_state FROM abnormal_events"),
        [["closed", "pending"]],
        "顺序到达：事件关闭并进「待确认作废」"
    );

    let mut out_of_order = arrive(&fx, &[&v2, &v1]).unwrap();
    assert_eq!(item_row(&mut out_of_order.client, V2, &item).2, 1, "乱序到达：首版后到要回补误填标记");
    assert_eq!(flag_kinds(&mut out_of_order.client), [(V2.to_string(), FLAG_ABNORMAL_TO_NORMAL.to_string())], "乱序到达：要回补「异常改回正常」标红");
    assert_eq!(pg_rows(&mut out_of_order.client, "SELECT state, void_state FROM abnormal_events"), [["closed", "pending"]], "乱序到达：事件同样进「待确认作废」");
    assert_same_snapshot(&expected, &chain_snapshot(&mut out_of_order.client), "改单版先到、首版后到");
}

#[test]
fn t77_2_丙_首版异常_改单版改回正常未注明误填_顺序与乱序到达结果一致() {
    let Some(fx) = pg_fixture() else { return };
    let device = devices_for(&fx, 1).remove(0);
    let item = item_names(&fx, &device)[0].clone();
    let v1 = version(&fx, &device, V1, 1, 20, &[&item], |r| r.plate_photo = Some(jpeg(84)));
    let v2 = version(&fx, &device, V2, 2, 60, &[], |_| {});
    let Some(mut in_order) = arrive(&fx, &[&v1, &v2]) else { return };
    let expected = chain_snapshot(&mut in_order.client);
    assert_eq!(item_row(&mut in_order.client, V2, &item).2, 0);
    assert_eq!(flag_kinds(&mut in_order.client), [(V2.to_string(), FLAG_ABNORMAL_TO_NORMAL.to_string())], "顺序到达：有「异常改回正常」标红");
    assert_eq!(pg_rows(&mut in_order.client, "SELECT state, void_state FROM abnormal_events"), [["closed", ""]], "没注明误填：普通关闭");

    let mut out_of_order = arrive(&fx, &[&v2, &v1]).unwrap();
    assert_eq!(flag_kinds(&mut out_of_order.client), [(V2.to_string(), FLAG_ABNORMAL_TO_NORMAL.to_string())], "乱序到达：要回补「异常改回正常」标红");
    assert_same_snapshot(&expected, &chain_snapshot(&mut out_of_order.client), "改单版先到、首版后到");
}

#[test]
fn t77_2_丁_改单版自带的故障照全都认不出_首版后到不拿首版的照片顶上_与顺序到达一致() {
    let Some(fx) = pg_fixture() else { return };
    let device = devices_for(&fx, 1).remove(0);
    let item = item_names(&fx, &device)[0].clone();
    let v1 = version(&fx, &device, V1, 1, 20, &[&item], |r| {
        r.plate_photo = Some(jpeg(85));
        set_fault_photos(r, &item, vec![jpeg(86)]);
    });
    let unreadable = ei_core::contract::PhotoBlob { data_b64: "!!这不是 base64!!".into() };
    let v2 = version(&fx, &device, V2, 2, 60, &[&item], |r| set_fault_photos(r, &item, vec![unreadable]));
    let Some(mut in_order) = arrive(&fx, &[&v1, &v2]) else { return };
    let expected = chain_snapshot(&mut in_order.client);
    assert_eq!(item_row(&mut in_order.client, V2, &item), ("abnormal".into(), 0, 0, "-".into()), "顺序到达：自带了照片（虽认不出）就不沿用上一版的");
    let mut out_of_order = arrive(&fx, &[&v2, &v1]).unwrap();
    assert_same_snapshot(&expected, &chain_snapshot(&mut out_of_order.client), "改单版先到、首版后到");
}

/// 全排列（版本数很少）。
fn permutations<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
    if items.len() <= 1 {
        return vec![items.to_vec()];
    }
    let mut all = Vec::new();
    for index in 0..items.len() {
        let mut rest = items.to_vec();
        let head = rest.remove(index);
        for mut tail in permutations(&rest) {
            tail.insert(0, head.clone());
            all.push(tail);
        }
    }
    all
}

/// 把几个版本按每一种先后各导进一个新库：返回（到达先后的版本序号, 导完的库），第一个是按版本先后到达的。没配测试库返回 None。
fn every_arrival_order(fx: &PgFixture, in_version_order: &[&Record]) -> Option<Vec<(Vec<usize>, Arrived)>> {
    let numbered: Vec<(usize, &Record)> = in_version_order.iter().copied().enumerate().collect();
    let mut all = Vec::new();
    for order in permutations(&numbered) {
        let records: Vec<&Record> = order.iter().map(|(_, record)| *record).collect();
        all.push((order.iter().map(|(index, _)| index + 1).collect(), arrive(fx, &records)?));
    }
    Some(all)
}

/// 几个版本不论按什么先后到达，最终各表都与按版本先后到达一致。返回按版本先后到达的那个库（供调用方再断言具体数值）；没配测试库返回 None。
fn assert_every_arrival_order_matches(fx: &PgFixture, in_version_order: &[&Record]) -> Option<Arrived> {
    let mut all = every_arrival_order(fx, in_version_order)?.into_iter();
    let (_, mut in_order) = all.next().expect("至少有按版本先后的一种");
    let expected = chain_snapshot(&mut in_order.client);
    for (order, mut arrived) in all {
        assert_same_snapshot(&expected, &chain_snapshot(&mut arrived.client), &format!("到达先后（版本号）{order:?}"));
        assert_photos_in_place(&arrived.config, &mut arrived.client);
    }
    Some(in_order)
}

#[test]
fn t77_2_三个版本六种到达先后_逐表结果都与按版本先后到达一致() {
    let Some(fx) = pg_fixture() else { return };
    let device = devices_for(&fx, 1).remove(0);
    let names = item_names(&fx, &device);
    let (a, b) = (names[0].clone(), names[1].clone());
    // 第 1 版：甲、乙两项异常，甲带故障照；第 2 版：甲仍异常不重拍，乙改回正常并注明误填；第 3 版：甲也改回正常（没注明误填）
    let v1 = version(&fx, &device, V1, 1, 20, &[&a, &b], |r| {
        r.plate_photo = Some(jpeg(87));
        set_fault_photos(r, &a, vec![jpeg(88)]);
    });
    let v2 = version(&fx, &device, V2, 2, 60, &[&a], |r| claim_misfiled(r, &b));
    let v3 = version(&fx, &device, V3, 3, 100, &[], |_| {});
    let Some(mut in_order) = assert_every_arrival_order_matches(&fx, &[&v1, &v2, &v3]) else { return };
    let client = &mut in_order.client;
    assert_eq!(item_row(client, V2, &a), ("abnormal".into(), 1, 0, V1.into()), "第 2 版的甲项沿用第 1 版的故障照");
    assert_eq!(item_row(client, V2, &b).2, 1, "第 2 版的乙项误填成立");
    assert_eq!(item_row(client, V3, &b).2, 0, "第 3 版没人注明误填");
    assert_eq!(
        flag_kinds(client),
        [(V2.to_string(), FLAG_ABNORMAL_TO_NORMAL.to_string()), (V3.to_string(), FLAG_ABNORMAL_TO_NORMAL.to_string())],
        "「异常改回正常」各记在真正改回的那一版上"
    );
    let details = pg_rows(client, "SELECT s.submission_uuid, f.detail FROM flags f JOIN submissions s ON s.id=f.submission_id");
    assert!(details[0][1].contains(&b) && !details[0][1].contains(&a), "第 2 版改回的是乙项：{details:?}");
    assert!(details[1][1].contains(&a) && !details[1][1].contains(&b), "第 3 版改回的是甲项：{details:?}");
    let mut events = pg_rows(client, "SELECT item_name, state, void_state FROM abnormal_events WHERE state<>'retracted'");
    events.sort();
    let mut expected_events = vec![vec![a.clone(), "closed".to_string(), String::new()], vec![b.clone(), "closed".to_string(), "pending".to_string()]];
    expected_events.sort();
    assert_eq!(events, expected_events, "甲项普通关闭，乙项进「待确认作废」");
}

#[test]
fn t77_2_三个版本都异常只有首版带故障照_六种到达先后_沿用的故障照都顺着版本链传到现行版() {
    let Some(fx) = pg_fixture() else { return };
    let device = devices_for(&fx, 1).remove(0);
    let item = item_names(&fx, &device)[0].clone();
    let v1 = version(&fx, &device, V1, 1, 20, &[&item], |r| set_fault_photos(r, &item, vec![jpeg(89), jpeg(90)]));
    let v2 = version(&fx, &device, V2, 2, 60, &[&item], |_| {});
    let v3 = version(&fx, &device, V3, 3, 100, &[&item], |_| {});
    let Some(mut in_order) = assert_every_arrival_order_matches(&fx, &[&v1, &v2, &v3]) else { return };
    let from_first = format!("{V1},{V1}");
    assert_eq!(item_row(&mut in_order.client, V2, &item), ("abnormal".into(), 1, 0, from_first.clone()));
    assert_eq!(item_row(&mut in_order.client, V3, &item), ("abnormal".into(), 1, 0, from_first), "现行版沿用的是首版那两张");
}

#[test]
fn t77_2_首版后到回补异常改回正常时_本班已复核的标红同样重置并留痕() {
    let Some(fx) = pg_fixture() else { return };
    let device = devices_for(&fx, 1).remove(0);
    let item = item_names(&fx, &device)[0].clone();
    // 两版都没带铭牌照：改单版先到时有一条「铭牌照片缺失」标红，设备员已复核
    let v1 = version(&fx, &device, V1, 1, 20, &[&item], |_| {});
    let v2 = version(&fx, &device, V2, 2, 60, &[], |_| {});
    let Some(mut arrived) = arrive(&fx, &[&v2]) else { return };
    let client = &mut arrived.client;
    assert_eq!(client.execute("UPDATE flags SET reviewed_at='2026-01-02T08:00:00+08:00', reviewer='测试复核', review_note='已看'", &[]).unwrap(), 1);
    assert!(matches!(import_record(&arrived.config, client, &v1, true).unwrap(), Outcome::Imported(..)));
    let reviewed_flag = pg_rows(
        client,
        &format!("SELECT COALESCE(f.reviewed_at,'-'), f.detail FROM flags f JOIN submissions s ON s.id=f.submission_id WHERE s.submission_uuid='{V2}' AND f.kind<>'{FLAG_ABNORMAL_TO_NORMAL}'"),
    );
    assert_eq!(reviewed_flag.len(), 1);
    assert_eq!(reviewed_flag[0][0], "-", "已复核的标红重新进待复核");
    assert!(reviewed_flag[0][1].contains("测试复核") && reviewed_flag[0][1].contains("重置"), "原复核人与重置原因留在说明里：{:?}", reviewed_flag[0][1]);
    assert_eq!(
        pg_rows(client, &format!("SELECT s.submission_uuid FROM flags f JOIN submissions s ON s.id=f.submission_id WHERE f.kind='{FLAG_ABNORMAL_TO_NORMAL}'")),
        [[V2]],
        "「异常改回正常」记在改回正常的那一版上"
    );
    let audits = pg_rows(client, "SELECT action FROM audit_log WHERE action IN ('重置复核状态','同班早版晚到回补比较结论')");
    assert_eq!(audits, [["同班早版晚到回补比较结论"], ["重置复核状态"]], "回补与复核重置都留痕");
}

#[test]
fn t77_2_本班已有后台更正时_晚到的首版不回补_不改写更正版与先到的版本() {
    let Some(fx) = pg_fixture() else { return };
    let device = devices_for(&fx, 1).remove(0);
    let names = item_names(&fx, &device);
    let (a, b) = (names[0].clone(), names[1].clone());
    // 改单版（甲项仍异常、没重拍；乙项正常并勾了误填）先到 → 设备员做后台更正（只给乙项补备注）→ 首版（甲、乙都异常，甲带故障照）才到
    let v1 = version(&fx, &device, V1, 1, 20, &[&a, &b], |r| set_fault_photos(r, &a, vec![jpeg(91)]));
    let v2 = version(&fx, &device, V2, 2, 60, &[&a], |r| claim_misfiled(r, &b));
    let Some(mut arrived) = arrive(&fx, &[&v2]) else { return };
    let client = &mut arrived.client;
    let v2_id: i64 = client.query_one("SELECT id FROM submissions WHERE submission_uuid=$1", &[&V2]).unwrap().get(0);
    let b_row: i64 = client.query_one("SELECT id FROM submission_items WHERE submission_id=$1 AND item_name=$2", &[&v2_id, &b]).unwrap().get(0);
    let mut changes = BTreeMap::new();
    changes.insert(b_row, crate::corrections::ItemInput { status: ei_core::item_rules::Status::Normal, value: String::new(), note: "现场复核无异常".into() });
    let day = factory_now().date_naive() - Span::days(1);
    let corrected_at = ei_core::calendar::shift_times(day, Shift::Early).ends_at + Span::hours(3);
    crate::pg::write_tx(client, "后台更正", |tx| crate::corrections::pg::correct_record(tx, v2_id, &changes, "补备注", "测试设备员", &corrected_at)).expect("后台更正");
    let items_sql = format!(
        "SELECT s.submission_uuid, s.record_state, i.item_name, i.status, i.fault_files, i.fault_inherited::text, i.misfiled::text \
         FROM submission_items i JOIN submissions s ON s.id=i.submission_id WHERE s.submission_uuid<>'{V1}'"
    );
    let before = pg_rows(client, &items_sql);
    let flags_before = flag_kinds(client);

    assert!(matches!(import_record(&arrived.config, client, &v1, true).unwrap(), Outcome::Imported(..)));
    assert_eq!(pg_rows(client, &items_sql), before, "更正版与先到的改单版逐项结果一个字都不许动（#27③）");
    assert_eq!(client.query_one("SELECT record_state FROM submissions WHERE submission_uuid=$1", &[&V1]).unwrap().get::<_, String>(0), "superseded");
    let mut expected_flags = flags_before;
    expected_flags.push((V1.to_string(), crate::store::FLAG_LATE_AFTER_CORRECTION.to_string()));
    expected_flags.push((V1.to_string(), crate::store::FLAG_UNREADABLE_PHOTO.to_string())); // 首版自己没带铭牌照，照常标红
    expected_flags.sort();
    assert_eq!(flag_kinds(client), expected_flags, "只多出晚到这一版自己的标红，没有回补出「异常改回正常」");
    assert_eq!(client.query_one("SELECT COUNT(*) FROM audit_log WHERE action='同班早版晚到回补比较结论'", &[]).unwrap().get::<_, i64>(0), 0);
}

#[test]
fn t77_2_与上一版比较的判定_入账与回补共用同一份() {
    use crate::ferry_import::{AgainstPrevious, compare_with_previous};
    use ei_core::item_rules::Status::{Abnormal, Normal};
    let abnormal_with_photo = ("abnormal".to_string(), r#"["a.jpg"]"#.to_string());
    let normal = ("normal".to_string(), "[]".to_string());
    let own = || vec!["own.jpg".to_string()];
    let result = |fault_files: &[&str], fault_inherited, misfiled, back_to_normal| AgainstPrevious {
        fault_files: fault_files.iter().map(|name| name.to_string()).collect(),
        fault_inherited,
        misfiled,
        back_to_normal,
    };
    // 仍异常、没重拍：沿用上一版的故障照；没有上一版或上一版没有照片就没得沿用
    assert_eq!(compare_with_previous(Abnormal, false, Vec::new(), false, Some(&abnormal_with_photo)), result(&["a.jpg"], true, false, false));
    assert_eq!(compare_with_previous(Abnormal, false, Vec::new(), false, None), result(&[], false, false, false));
    assert_eq!(compare_with_previous(Abnormal, false, Vec::new(), false, Some(&normal)), result(&[], false, false, false));
    // 自带了故障照（哪怕一张都没存下来）：用自己的，不沿用
    assert_eq!(compare_with_previous(Abnormal, true, own(), false, Some(&abnormal_with_photo)), result(&["own.jpg"], false, false, false));
    assert_eq!(compare_with_previous(Abnormal, true, Vec::new(), false, Some(&abnormal_with_photo)), result(&[], false, false, false));
    // 异常改回正常：标红；勾了误填才算误填
    assert_eq!(compare_with_previous(Normal, false, Vec::new(), true, Some(&abnormal_with_photo)), result(&[], false, true, true));
    assert_eq!(compare_with_previous(Normal, false, Vec::new(), false, Some(&abnormal_with_photo)), result(&[], false, false, true));
    // 「误填」只对由异常改回正常有意义：没有上一版、上一版本来就正常、本版仍异常，勾了也不成立
    assert_eq!(compare_with_previous(Normal, false, Vec::new(), true, None), result(&[], false, false, false));
    assert_eq!(compare_with_previous(Normal, false, Vec::new(), true, Some(&normal)), result(&[], false, false, false));
    assert_eq!(compare_with_previous(Abnormal, false, Vec::new(), true, Some(&abnormal_with_photo)), result(&["a.jpg"], true, false, false));
}

#[test]
fn t77_2_中间版晚到_改回正常其实发生在中间版_误填与标红从后一版挪回中间版() {
    let Some(fx) = pg_fixture() else { return };
    let device = devices_for(&fx, 1).remove(0);
    let item = item_names(&fx, &device)[0].clone();
    // 第 1 版异常；第 2 版改回正常（没注明误填）；第 3 版仍正常、却勾了误填。上一版已经是正常，这个「误填」不成立——
    // 正常的采集端只在上一版是异常时才让勾，这种记录只会来自不守约定的包（包内字段一律当不可信输入）。
    let v1 = version(&fx, &device, V1, 1, 20, &[&item], |r| r.plate_photo = Some(jpeg(92)));
    let v2 = version(&fx, &device, V2, 2, 60, &[], |_| {});
    let v3 = version(&fx, &device, V3, 3, 100, &[], |r| claim_misfiled(r, &item));
    let Some(all) = every_arrival_order(&fx, &[&v1, &v2, &v3]) else { return };
    let mut expected: Option<BTreeMap<&'static str, Rows>> = None;
    for (order, mut arrived) in all {
        let client = &mut arrived.client;
        let label = format!("到达先后（版本号）{order:?}");
        assert_eq!((item_row(client, V2, &item).2, item_row(client, V3, &item).2), (0, 0), "{label}：两版的误填都不成立");
        assert_eq!(flag_kinds(client), [(V2.to_string(), FLAG_ABNORMAL_TO_NORMAL.to_string())], "{label}：「异常改回正常」只记在第 2 版");
        // 逐项、标红、照片、事件的开关时刻与开关记录：每种先后都一样
        let mut snapshot = chain_snapshot(client);
        let void_states = pg_rows(client, "SELECT state, void_state FROM abnormal_events WHERE state<>'retracted'");
        snapshot.remove("abnormal_events");
        snapshot.remove("异常事件作废状态");
        snapshot.insert("异常事件开关", pg_rows(client, "SELECT e.item_name, e.state, e.opened_at, COALESCE(e.closed_at,'-'), c.submission_uuid FROM abnormal_events e LEFT JOIN submissions c ON c.id=e.closed_submission_id WHERE e.state<>'retracted'"));
        match &expected {
            None => expected = Some(snapshot),
            Some(expected) => assert_same_snapshot(expected, &snapshot, &label),
        }
        // 已知的出入（留给项目方定口径，见交付记录）：第 2 版最后到时，第 3 版曾经直接跟第 1 版比过、误填一度成立，事件进过「待确认作废」；
        // 第 2 版到后误填标记已撤回，但事件上的「待确认作废」申请现行口径是一经提出就留着等人确认（events 重算从不自动撤回），这里不擅自撤。
        let transient_request_stays = order.last() == Some(&2);
        assert_eq!(void_states, [["closed", if transient_request_stays { "pending" } else { "" }]], "{label}：事件普通关闭；待确认作废申请的去留见上");
    }
}
