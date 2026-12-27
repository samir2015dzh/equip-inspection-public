//! 工单 #33 主系统 PostgreSQL 侧测试空白补齐专项测试：
//!   1. 模拟采集端「写盘后提交前崩溃重跑」产生的重复摆渡包（相同 submission_uuid）导入 PostgreSQL：
//!      首包入账、次包按 submission_uuid 强幂等去重（Outcome::Duplicate），提交与异常事件均不重复；
//!   2. 乱序晚到导入 PostgreSQL（先到 12-10 异常并补录 ERP 单号 → 晚到 12-08 异常起点前移保留 ERP 单号 →
//!      晚到 12-09 正常拆成「已关 + 进行中」两段事件）。

use chrono::NaiveDate;
use ei_core::contract::{PhotoBlob, Record, ResultEntry, SubmissionRecord};
use ei_core::item_rules::FillKind;
use ei_main::devices::{self, NewDevice};
use ei_main::ferry_import::{self, Outcome};
use ei_main::templates_store::{self, ItemDef};
use ei_main::{DEFAULT_MAIN_BIND, MainConfig, pg};

fn make_config(dir: &std::path::Path) -> MainConfig {
    MainConfig {
        data_dir: dir.join("data"),
        ferry_inbox: dir.join("inbox"),
        config_outbox: dir.join("outbox"),
        passphrase: "prod-ferry-passphrase-33-test".into(),
        bind: DEFAULT_MAIN_BIND.into(),
        gateway_secret: "prod-gateway-secret-33-test".into(),
        collector_public_url: "https://collector.example.internal".into(),
        logout_url: "https://auth.example.internal/logout".into(),
    }
}

fn seed_device_and_template(client: &mut postgres::Client) -> (i64, String, i64, i64) {
    let today: NaiveDate = "2026-12-01".parse().expect("日期");
    pg::write_tx(client, "造模板与设备", |tx| {
        let item = ItemDef {
            id: 0,
            seq: 1,
            part: "主轴".into(),
            name: "温升".into(),
            standard: "无异常".into(),
            method: "点检".into(),
            fill_kind: FillKind::Check,
            range: None,
            required: false,
            safety_critical: false,
            range_source: String::new(),
        };
        let published = templates_store::pg::publish_version(tx, "T33模板", vec![item], "测试", "手工测试", false)?;
        let tpl_id = published.template_id;
        let item_id: i64 = tx.query_one("SELECT id FROM template_items WHERE template_id=$1", &[&tpl_id])?.get(0);
        let dev_id = devices::pg::create_device(
            tx,
            &NewDevice {
                code: "T33-PG-01".into(),
                name: "PG测试机".into(),
                division: "总装事业部".into(),
                team: "一班".into(),
                category: "车床".into(),
                template_id: Some(tpl_id),
                shift_plan: None,
                status: None,
            },
            "测试",
            today,
        )?;
        let dev = devices::pg::get_device(tx, dev_id)?.expect("新建设备");
        Ok((dev_id, dev.qr_token, tpl_id, item_id))
    })
    .expect("建主数据")
}

fn make_submission(
    uuid: &str,
    device_id: i64,
    qr_token: &str,
    tpl_id: i64,
    item_id: i64,
    biz_date: &str,
    received_at: &str,
    abnormal: bool,
) -> Record {
    let plate = PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(33, None));
    let fault_photos = if abnormal {
        vec![PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(34, None))]
    } else {
        vec![]
    };
    Record::Submission {
        submission_uuid: uuid.into(),
        data: SubmissionRecord {
            device_code: "T33-PG-01".into(),
            device_id,
            qr_token: qr_token.into(),
            biz_date: biz_date.into(),
            shift_key: "early".into(),
            version: 1,
            signer: "张三".into(),
            received_at: received_at.into(),
            form_opened_at: received_at.into(),
            edit_reason: String::new(),
            discovered_at: String::new(),
            template_id: tpl_id,
            template_version: 1,
            trial_run: false,
            plate_photo: Some(plate),
            results: vec![ResultEntry {
                item_id,
                item_name: "温升".into(),
                status: if abnormal { "abnormal" } else { "normal" }.into(),
                value: String::new(),
                note: if abnormal { "主轴偏热" } else { "" }.into(),
                auto_abnormal: false,
                misfiled: false,
                fault_photos,
            }],
        },
    }
}

#[test]
fn t33_pg_重复摆渡包强幂等去重() {
    let Some(tdb) = pg::testing::TestDb::create() else {
        return;
    };
    let dir = tempfile::tempdir().expect("临时目录");
    let cfg = make_config(dir.path());
    let mut client = tdb.app_client();
    let (dev_id, token, tpl_id, item_id) = seed_device_and_template(&mut client);

    let rec = make_submission(
        "11111111-1111-4111-8111-111111111111",
        dev_id,
        &token,
        tpl_id,
        item_id,
        "2026-12-10",
        "2026-12-10T09:00:00+08:00",
        true,
    );

    // 第一次导入：正常入账
    let first = ferry_import::pg::import_record(&cfg, &mut client, &rec, true).expect("首次导入");
    assert!(matches!(first, Outcome::Imported(_, _)), "首次应入账，实际：{first:?}");

    // 模拟崩溃重跑后的重复摆渡包（相同 submission_uuid）：必须强幂等跳过
    let second = ferry_import::pg::import_record(&cfg, &mut client, &rec, true).expect("重复导入");
    assert!(matches!(second, Outcome::Duplicate), "重复 submission_uuid 必须判重复，实际：{second:?}");

    let sub_count: i64 = client.query_one("SELECT COUNT(*) FROM submissions", &[]).expect("查提交数").get(0);
    let ev_count: i64 = client
        .query_one("SELECT COUNT(*) FROM abnormal_events WHERE state!='retracted'", &[])
        .expect("查事件数")
        .get(0);
    assert_eq!(sub_count, 1, "重复包不得产生重复提交");
    assert_eq!(ev_count, 1, "重复包不得产生重复异常事件");
}

#[test]
fn t33_pg_乱序晚到前移保留erp单号且拆段正确() {
    let Some(tdb) = pg::testing::TestDb::create() else {
        return;
    };
    let dir = tempfile::tempdir().expect("临时目录");
    let cfg = make_config(dir.path());
    let mut client = tdb.app_client();
    let (dev_id, token, tpl_id, item_id) = seed_device_and_template(&mut client);

    // 1. 先到 12-10 异常 → 开出一条进行中事件，设备员补录 ERP 单号
    let r_late = make_submission(
        "22222222-2222-4222-8222-222222222221",
        dev_id,
        &token,
        tpl_id,
        item_id,
        "2026-12-10",
        "2026-12-10T09:00:00+08:00",
        true,
    );
    assert!(matches!(ferry_import::pg::import_record(&cfg, &mut client, &r_late, true).expect("导12-10"), Outcome::Imported(_, false)));
    let ev_id: i64 = client
        .query_one("SELECT id FROM abnormal_events WHERE state='open'", &[])
        .expect("查进行中事件")
        .get(0);
    client
        .execute("UPDATE abnormal_events SET erp_order='ERP-T33-01' WHERE id=$1", &[&ev_id])
        .expect("补录 ERP 单号");

    // 2. 乱序晚到 12-08 异常 → 起点前移到 12-08，且原地承接保留 ERP 单号
    let r_earlier = make_submission(
        "22222222-2222-4222-8222-222222222222",
        dev_id,
        &token,
        tpl_id,
        item_id,
        "2026-12-08",
        "2026-12-08T09:00:00+08:00",
        true,
    );
    let out2 = ferry_import::pg::import_record(&cfg, &mut client, &r_earlier, true).expect("导12-08乱序异常");
    assert!(matches!(out2, Outcome::Imported(_, true)), "晚到更早班次应标记 out_of_order=true：{out2:?}");
    let row = client
        .query_one("SELECT id, opened_at, erp_order, state FROM abnormal_events WHERE state!='retracted'", &[])
        .expect("查前移后事件");
    let (id_after, opened_after, erp_after, state_after): (i64, String, String, String) =
        (row.get(0), row.get(1), row.get(2), row.get(3));
    assert_eq!(id_after, ev_id, "乱序前移应原地承接同一事件行");
    assert!(opened_after.starts_with("2026-12-08T09:00:00"), "起点应前移到 12-08：{opened_after}");
    assert_eq!(erp_after, "ERP-T33-01", "原地承接必须保留 ERP 单号");
    assert_eq!(state_after, "open");

    // 3. 乱序晚到 12-09 正常 → 拆成「12-08~12-09 已关」+「12-10~进行中」两段事件
    let r_mid_normal = make_submission(
        "22222222-2222-4222-8222-222222222223",
        dev_id,
        &token,
        tpl_id,
        item_id,
        "2026-12-09",
        "2026-12-09T09:00:00+08:00",
        false,
    );
    assert!(matches!(
        ferry_import::pg::import_record(&cfg, &mut client, &r_mid_normal, true).expect("导12-09乱序正常"),
        Outcome::Imported(_, true)
    ));
    let rows = client
        .query(
            "SELECT opened_at, closed_at, state FROM abnormal_events WHERE state!='retracted' ORDER BY opened_at",
            &[],
        )
        .expect("查拆段后事件");
    assert_eq!(rows.len(), 2, "晚到中间正常观察应拆成 2 段独立事件");
    let (o1, c1, s1): (String, Option<String>, String) = (rows[0].get(0), rows[0].get(1), rows[0].get(2));
    let (o2, c2, s2): (String, Option<String>, String) = (rows[1].get(0), rows[1].get(1), rows[1].get(2));
    assert!(o1.starts_with("2026-12-08") && c1.as_deref().is_some_and(|c| c.starts_with("2026-12-09")) && s1 == "closed");
    assert!(o2.starts_with("2026-12-10") && c2.is_none() && s2 == "open");
}
