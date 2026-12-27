//! 工单 #72②（主系统一侧）验收测试：导入时不再把整包的记录各拷一份之后，逐条的拒收、计数与重跑口径一个都不变。
//!
//! #72② 把 `import_batch` 从「借着整包的 JSON 逐条拷出来解析」改成「按值拿过来、导一条放一条」；结构不合约定的记录
//! 要写进逐条结果行的编号与种类，改成在解析之前先取。这里用一个什么情形都有的包把口径钉住——这条用例在改动前后都通过：
//!   - 同一个包里同一编号出现两次：第一次入账、第二次重复；
//!   - 结构不合约定的记录：有编号的按编号登记（同一编号出现两次登记两行）、没编号没种类的也登记一行，都是拒收；
//!   - 导到一半遇环境故障整包重试：此前登记过的各条按「编号 + 第几次出现」沿用原结果，不重复入账、不多登记一行；
//!   - 包级结果与说明按逐条结果计数。
//!
//! 内存峰值本身的用例在独立的测试程序里（tests/ticket72_import_memory.rs，要装记账分配器）。
//! 需要 PostgreSQL（EI_TEST_PG_URL），CI 里 EI_REQUIRE_PG=1 强制运行。

use crate::ferry_import::pg::collect_inbox;
use crate::ferry_import::pg::tests::{at, batch, devices_for, dispatch, edit, pg_rows, put, value};
use crate::tests_pgweb::{pg_fixture, pg_submission};
use crate::worker::IMPORT_LANE;
use crate::worker::queue::{Executor, LeaseKeeper, process_available};
use chrono::Duration as Span;
use ei_core::calendar::{Shift, factory_now};
use ei_core::ferry_package::list_ready_packages;

/// 夹具：签名是这个值的点检记录落库时让库报「磁盘满」（环境类，SQLSTATE 53100），模拟导到一半遇环境故障。
const ENVIRONMENT_FAULT_SIGNER: &str = "夹具环境类";
const FAULT_TRIGGER: &str = "CREATE FUNCTION t72_fault() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
       IF NEW.signer = '夹具环境类' THEN RAISE EXCEPTION '夹具造的库报错原文' USING ERRCODE = '53100'; END IF;
       RETURN NEW; END $$;
     CREATE TRIGGER t72_fault BEFORE INSERT ON submissions FOR EACH ROW EXECUTE FUNCTION t72_fault();";
const DROP_FAULT_TRIGGER: &str = "DROP TRIGGER t72_fault ON submissions; DROP FUNCTION t72_fault();";

#[test]
fn t72_2_逐条按值导入后_重复_结构不合约定_重跑沿用此前结果的口径都不变() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let devices = devices_for(&fx, 3);
    let config = fx.config.clone();
    let mut migrator = db.migrator_client();
    migrator.batch_execute(FAULT_TRIGGER).unwrap();
    let mut client = db.app_client();
    let day = factory_now().date_naive() - Span::days(1);
    let (first, malformed, held_up, last) =
        ("72020000000000000000000000000001", "72020000000000000000000000000002", "72020000000000000000000000000003", "72020000000000000000000000000004");
    let good = pg_submission(&fx, &devices[0], first, day, Shift::Early, at(day, Shift::Early, 20), &[]);
    let environment_fault = edit(pg_submission(&fx, &devices[1], held_up, day, Shift::Early, at(day, Shift::Early, 21), &[]), |r| r.signer = ENVIRONMENT_FAULT_SIGNER.into());
    let tail = pg_submission(&fx, &devices[2], last, day, Shift::Early, at(day, Shift::Early, 22), &[]);
    let unknown_kind = serde_json::json!({ "kind": "不认识的种类", "submission_uuid": malformed });
    let package = batch(
        &fx,
        &[
            value(&good),
            value(&good),          // 同包同编号第二次：重复
            unknown_kind.clone(),  // 结构不合约定，有编号
            unknown_kind,          // 同一编号再来一条：另登记一行
            serde_json::json!(42), // 连对象都不是：没编号没种类
            value(&environment_fault),
            value(&tail),
        ],
    );
    put(&config, &package);
    let run = |client: &mut postgres::Client| {
        collect_inbox(&config, client).expect("收件");
        let handler = dispatch(&config);
        process_available(client, &IMPORT_LANE, &Executor::new(&IMPORT_LANE, 0), &LeaseKeeper::new(), &handler, None).expect("导入车道")
    };
    // 逐条结果行：（第几行, 编号, 种类, 结果）。带上行号，登记的先后也在断言里
    let rows = |client: &mut postgres::Client| {
        pg_rows(client, "SELECT (ROW_NUMBER() OVER (ORDER BY id))::text, COALESCE(submission_uuid,''), COALESCE(record_kind,''), result FROM ferry_records")
    };
    let numbered = |list: &[(&str, &str, &str)]| -> Vec<Vec<String>> {
        list.iter().enumerate().map(|(index, (uuid, kind, result))| vec![(index + 1).to_string(), uuid.to_string(), kind.to_string(), result.to_string()]).collect()
    };
    const SUBMISSION: &str = "点检提交";
    const UNKNOWN_KIND: &str = "不认识的种类";

    // 第一轮：前五条各有结果，第六条遇环境故障，任务放回待处理，包留在收件箱
    run(&mut client);
    let before_fault =
        [(first, SUBMISSION, "入账"), (first, SUBMISSION, "重复"), (malformed, UNKNOWN_KIND, "拒收"), (malformed, UNKNOWN_KIND, "拒收"), ("", "", "拒收")];
    assert_eq!(rows(&mut client), numbered(&before_fault));
    assert_eq!(pg_rows(&mut client, "SELECT state FROM task_queue WHERE kind='import_package'"), [["pending"]]);
    let reject_details = pg_rows(&mut client, "SELECT detail FROM ferry_records WHERE result='拒收'");
    assert!(reject_details.iter().all(|detail| detail[0].starts_with("记录结构不合约定：")), "{reject_details:?}");
    assert_eq!(list_ready_packages(&config.ferry_inbox), [package.filename.as_str()], "包留在收件箱等重试");

    // 环境好了重跑：前五条沿用原结果（不再多登记），后两条入账
    migrator.batch_execute(DROP_FAULT_TRIGGER).unwrap();
    client.execute("UPDATE task_queue SET available_at='2000-01-01T00:00:00.000Z' WHERE state='pending'", &[]).expect("拨到期");
    run(&mut client);
    let mut all = before_fault.to_vec();
    all.extend([(held_up, SUBMISSION, "入账"), (last, SUBMISSION, "入账")]);
    assert_eq!(rows(&mut client), numbered(&all));
    assert_eq!(pg_rows(&mut client, "SELECT submission_uuid FROM submissions ORDER BY submission_uuid"), [[first], [held_up], [last]], "同编号的那条只入账一次");
    assert_eq!(pg_rows(&mut client, "SELECT result, detail FROM ferry_imports"), [["部分导入", "共 7 条：入账 3、重复 1、拦截 0、拒收 3"]]);
    assert_eq!(pg_rows(&mut client, "SELECT state FROM task_queue WHERE kind='import_package'"), [["done"]]);
    assert!(list_ready_packages(&config.ferry_inbox).is_empty());
}
