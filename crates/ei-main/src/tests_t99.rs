//! 工单 #99（主系统与备份恢复：通读发现的缺陷）验收用例。需要 PostgreSQL。
//! 每条对应一个坏法：改之前会红。照片轮换、到期清理、备份、报表车道、任务队列的几条写在各自模块的用例里。

use crate::devices::pg::{retire_device, set_status, status_on};
use crate::ferry_import::pg::import_record;
use crate::pg::{lock_device, write_tx};
use crate::photos::{OriginalFile, original_path};
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, pg_visit};
use crate::worker::PHOTO_LANE;
use crate::worker::queue::{Executor, LeaseKeeper, Task, process_available};
use axum::http::StatusCode;
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{Shift, factory_now, moment_text, shift_times};
use ei_core::contract::{PhotoBlob, Record, SupplementItem, SupplementRecord};
use postgres::Client;

const CSRF: &str = "abcdefabcdefabcdef";

fn day(text: &str) -> NaiveDate {
    text.parse().expect("日期")
}

fn set(fx: &PgFixture, device_id: i64, status: &str, first: &str, last: Option<&str>) -> anyhow::Result<()> {
    write_tx(&mut fx.client(), "设状态", |tx| {
        lock_device(tx, device_id)?;
        set_status(tx, device_id, status, day(first), last.map(day), "测试", "测试")
    })
}

/// 设备在这几天各是什么状态。
fn statuses(fx: &PgFixture, device_id: i64, days: &[&str]) -> Vec<String> {
    days.iter().map(|on| status_on(&mut fx.client(), device_id, day(on)).expect("状态")).collect()
}

fn post(fx: &PgFixture, user: &str, path: &str, form: &str) -> (StatusCode, String) {
    pg_visit(fx, Some(user), "POST", path, Some(&format!("{form}&csrf_token={CSRF}")), Some(CSRF))
}

// ---------------------------------------------------------------------------------------------
// 设备状态、停用、事件关闭
// ---------------------------------------------------------------------------------------------

/// 长期闲置的设备又登记「停运到 12 日」：到期后要恢复点检，不能落回原来那条长期闲置（那样再也不会判漏检）。
#[test]
fn 长期免检之后再设带止期的状态_到期恢复点检() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    set(&fx, device.id, "闲置", "2026-11-01", None).expect("长期闲置");
    set(&fx, device.id, "停运", "2026-11-10", Some("2026-11-12")).expect("停运");
    assert_eq!(statuses(&fx, device.id, &["2026-11-09", "2026-11-10", "2026-11-12", "2026-11-13"]), ["闲置", "停运", "停运", "在用"]);
}

/// 先登记「20 日起恢复」、又改成「10 日起恢复」：10 到 19 日也要是在用；另外排好的更晚的停运不受「设为免检」影响。
#[test]
fn 改回在用提前_中间几天也恢复_另排的更晚停运不动() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    set(&fx, device.id, "闲置", "2026-11-01", None).expect("闲置");
    set(&fx, device.id, "在用", "2026-11-20", None).expect("20 日恢复");
    set(&fx, device.id, "在用", "2026-11-10", None).expect("改成 10 日恢复");
    assert_eq!(statuses(&fx, device.id, &["2026-11-09", "2026-11-10", "2026-11-19", "2026-11-20"]), ["闲置", "在用", "在用", "在用"]);

    let other = fx.device("101-02");
    set(&fx, other.id, "停运", "2026-12-01", Some("2026-12-05")).expect("先排好 12 月停运");
    set(&fx, other.id, "封存", "2026-11-10", Some("2026-11-15")).expect("再设 11 月封存");
    assert_eq!(statuses(&fx, other.id, &["2026-11-15", "2026-11-16", "2026-12-01", "2026-12-05", "2026-12-06"]), ["封存", "在用", "停运", "停运", "在用"]);
}

/// 停用当场作废二维码，所以起始日不能写成将来；停用后不能再改状态。提前填写报的异常随停用关闭时，关闭时刻不早于开始时刻。
#[test]
fn 停用起始日不能是将来_停用后不能改状态_关闭时刻不早于开始() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let today = factory_now().date_naive();
    let retire = |first: NaiveDate| write_tx(&mut fx.client(), "停用", |tx| retire_device(tx, device.id, first, "报废", true, "测试"));
    let error = retire(today + Duration::days(1)).expect_err("将来的日子不行");
    assert!(format!("{error:#}").contains("不能晚于今天"), "{error:#}");
    let later = moment_text(&(factory_now() + Duration::hours(3)));
    fx.client()
        .execute(
            "INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, last_seen_at, state, division) VALUES ($1,1,'主轴',$2,$2,'open',$3)",
            &[&device.id, &later, &device.division],
        )
        .expect("还没到点的事件");
    retire(today).expect("停用");
    assert_eq!(fx.count("SELECT COUNT(*) FROM abnormal_events WHERE state='closed' AND closed_at=opened_at"), 1, "时长不能是负的");
    let error = set(&fx, device.id, "在用", &today.to_string(), None).expect_err("停用后不能改状态");
    assert!(format!("{error:#}").contains("已停用"), "{error:#}");
}

// ---------------------------------------------------------------------------------------------
// 网页
// ---------------------------------------------------------------------------------------------

/// 止期填了认不出的日期：报错并把填的内容带回，不能当成没填（那就成了长期免检）。
#[test]
fn 日期填错当场报错_不当成没填_填过的内容带回() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let path = format!("/devices/{}/status", device.id);
    let (_, body) = post(&fx, "staff_jj", &path, "status=停运&first_day=2026-12-01&last_day=2026-13-40&reason=</script>大修");
    assert!(body.contains("2026-13-40") && body.contains("不是有效日期"), "{}", body.chars().take(600).collect::<String>());
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM device_status_periods WHERE device_id={}", device.id)), 0, "没有写库");
    let start = body.find("id=\"refill\">").expect("带回填过的内容") + "id=\"refill\">".len();
    let sent: serde_json::Value = serde_json::from_str(&body[start..start + body[start..].find("</script>").expect("标签收尾")]).expect("内容里的 </script> 不会截断它");
    assert_eq!(sent["path"], path.as_str());
    let fields = sent["fields"].as_array().expect("字段");
    assert!(fields.contains(&serde_json::json!(["reason", "</script>大修"])), "{sent}");
    assert!(!fields.iter().any(|pair| pair[0] == "csrf_token"), "令牌不带回");
}

/// 一屏上两个人先后点「延期」：后点的那位看到的止期已经旧了，不能在新止期上再加几天。
#[test]
fn 免检延期按页面看到的止期办_别人刚延过的不再叠加() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let today = factory_now().date_naive();
    set(&fx, device.id, "停运", &(today - Duration::days(3)).to_string(), Some(&today.to_string())).expect("停运");
    let period = fx.count("SELECT MAX(id) FROM device_status_periods");
    let (_, home) = pg_visit(&fx, Some("staff_jj"), "GET", "/", None, None);
    assert!(home.contains(&format!("name=\"seen_last_day\" value=\"{today}\"")), "表单带着看到的止期");
    let path = format!("/devices/{}/status-periods/{period}/extend", device.id);
    let form = format!("days=3&seen_last_day={today}");
    assert!(post(&fx, "staff_jj", &path, &form).1.contains("延期 3 天"));
    let (_, body) = post(&fx, "staff_jj", &path, &form);
    assert!(body.contains("没有办理"), "{}", body.chars().take(600).collect::<String>());
    let last: String = fx.client().query_one("SELECT last_day FROM device_status_periods WHERE id=$1", &[&period]).expect("区间").get(0);
    assert_eq!(last, (today + Duration::days(3)).to_string(), "只延了一次");
}

/// 导入预检之后、确认之前，别人改了这台设备的名称：这一行不导入，不能拿预检时的旧样子盖掉。
#[test]
fn 设备导入_预检之后被别人改过的行不导入() {
    let Some(fx) = pg_fixture() else { return };
    let today = factory_now().date_naive();
    let mut client = fx.client();
    let mut devices = crate::reporting::pg::visible_devices(&mut client, &crate::scope::Scope::whole_factory()).expect("设备");
    devices.retain(|device| ["101-01", "101-02"].contains(&device.code.as_str()));
    for device in &mut devices {
        device.name = format!("{}（导入改名）", device.name);
    }
    let data = crate::exemption_batches::pg::device_list_workbook(&mut client, &devices, today).expect("造表");
    let rows = crate::device_import::pg::precheck(&mut client, crate::device_import::parse_rows(&data).expect("解析"), &|_| true, today).expect("预检");
    assert!(rows.iter().all(|row| row.action == crate::device_import::ACTION_UPDATE), "{rows:?}");
    let batch = write_tx(&mut client, "存预检", |tx| crate::device_import::pg::save_preview(tx, "名单.xlsx", &rows, "测试")).expect("批次");
    fx.exec("UPDATE devices SET name='别人刚改的名' WHERE code='101-01'");
    crate::device_import::pg::commit_batch(&mut client, batch, "测试", &|_| true, today).expect("提交");
    assert_eq!(fx.device("101-01").name, "别人刚改的名", "没有盖掉");
    assert!(fx.device("101-02").name.ends_with("（导入改名）"), "没被改过的照常导入");
}

// ---------------------------------------------------------------------------------------------
// 照片、补充上报
// ---------------------------------------------------------------------------------------------

/// 铭牌照查重：同一台设备近处有一张「像」的，不能挡住更早那张一模一样的（拿旧照片充数是高危，不能报成普通的「相似」）。
#[test]
fn 铭牌照查重_一模一样的优先于相似的() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let today = factory_now().date_naive();
    let bytes = ei_core::photo::sample_jpeg(9, None);
    // 三天前交过这一张；前天交的是「像」的另一张（指纹表里直接造：平均哈希相同、内容校验和不同）；昨天又拿三天前那张来交
    let submit = |uuid: &str, days_ago: i64| {
        let on = today - Duration::days(days_ago);
        let received = shift_times(on, Shift::Early).starts_at + Duration::minutes(20);
        let mut record = pg_submission(&fx, &device, uuid, on, Shift::Early, received, &[]);
        if let Record::Submission { data, .. } = &mut record {
            data.plate_photo = Some(PhotoBlob::from_bytes(&bytes));
        }
        fx.import(&record);
        let handler = |client: &mut Client, task: &Task, executor: &Executor| crate::photos::pg::process_photo(&fx.config, client, task, executor);
        process_available(&mut fx.client(), &PHOTO_LANE, &Executor::new(&PHOTO_LANE, 0), &LeaseKeeper::new(), &handler, None).expect("处理照片");
        on
    };
    let original_day = submit("99000000000000000000000000000006", 3);
    let near = today - Duration::days(2);
    fx.exec(&format!(
        "INSERT INTO fingerprints.photo_fingerprints(photo_name, kind, device_id, device_code, submission_id, submission_uuid, biz_date, shift_key, received_at, sha256, average_hash, recorded_at) \
         SELECT 'near.jpg', kind, device_id, device_code, submission_id, submission_uuid, '{near}', shift_key, '{}', repeat('0', 64), average_hash, recorded_at FROM fingerprints.photo_fingerprints",
        moment_text(&(shift_times(near, Shift::Early).starts_at + Duration::minutes(20)))
    ));
    submit("99000000000000000000000000000007", 1);
    let details: Vec<String> = fx.client().query("SELECT detail FROM flags WHERE detail LIKE '%铭牌%' OR detail LIKE '%照片%' ORDER BY id", &[]).expect("标红").iter().map(|row| row.get(0)).collect();
    assert!(details.iter().any(|d| d.contains(&original_day.to_string()) && !d.contains("高度相似")), "{details:?}");
    assert!(!details.iter().any(|d| d.contains("高度相似")), "{details:?}");
}

/// 原图读不出来（这里换成一个一读就报「输入输出错误」的系统文件，等同坏盘）：页面不能说成「已清理」；照片处理按环境故障处理，不占重试次数。
#[test]
fn 原图读不出来_不说已清理_处理任务不占次数() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let now = factory_now();
    let (on, shift) = ei_core::calendar::shift_of(&now);
    let mut record = pg_submission(&fx, &device, "99000000000000000000000000000001", on, shift, now, &[]);
    if let Record::Submission { data, .. } = &mut record {
        data.plate_photo = Some(PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(7, None)));
    }
    fx.import(&record);
    let mut client = fx.client();
    let row = client.query_one("SELECT name, partition FROM photo_files", &[]).expect("照片");
    let (name, partition): (String, String) = (row.get(0), row.get(1));
    let path = original_path(&fx.config, &partition, &name);
    crate::backup::remove_path(&path).expect("删原图");
    std::os::unix::fs::symlink("/proc/self/mem", &path).expect("占位");
    assert_eq!(crate::photos::pg::read_original(&fx.config, &mut client, &name).expect("读").map(|r| r.0), Some(OriginalFile::Unreadable));
    let handler = |client: &mut Client, task: &Task, executor: &Executor| crate::photos::pg::process_photo(&fx.config, client, task, executor);
    process_available(&mut client, &PHOTO_LANE, &Executor::new(&PHOTO_LANE, 0), &LeaseKeeper::new(), &handler, None).expect("一轮");
    let row = client.query_one("SELECT state, attempts FROM task_queue WHERE kind='process_photo'", &[]).expect("任务");
    assert_eq!((row.get::<_, String>(0).as_str(), row.get::<_, i64>(1)), ("pending", 0));
}

fn supplement(fx: &PgFixture, code: &str, uuid: &str, on: NaiveDate, item: &str) -> Record {
    let device = fx.device(code);
    Record::Supplement {
        submission_uuid: uuid.into(),
        data: SupplementRecord {
            device_code: device.code.clone(),
            device_id: device.id,
            qr_token: device.qr_token.clone(),
            biz_date: on.to_string(),
            shift_key: Shift::Early.key().into(),
            signer: "补报人".into(),
            received_at: moment_text(&(shift_times(on, Shift::Early).starts_at + Duration::minutes(40))),
            discovered_at: String::new(),
            items: vec![SupplementItem { item_id: 0, item_name: item.into(), note: "漏油".into(), fault_photos: Vec::new() }],
        },
    }
}

/// 表打开之后模板删了一项，补报的正是这一项：按收到那一刻的模板认得出来，照样开事件；
/// 哪一版都没有的项开不了事件，通知里如实写，不能说「已按上报开启」。
#[test]
fn 补充上报_按收到时的模板认项_开不了事件的如实通知() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.backdate(&fx.device("101-01"), 5);
    let on = factory_now().date_naive() - Duration::days(1);
    let gone = pg_first_item_name(&fx, &device);
    let received = shift_times(on, Shift::Early).starts_at + Duration::minutes(20);
    fx.import(&pg_submission(&fx, &device, "99000000000000000000000000000002", on, Shift::Early, received, &[]));
    // 样例模板这一版在上报之前就生效，今天换成删掉这一项的新版
    fx.exec(&format!("UPDATE template_versions SET published_at='{}'", moment_text(&(received - Duration::days(3)))));
    let draft = crate::tests_tpl::pg_draft_removing(&fx, device.template_id.expect("模板"), &gone);
    crate::tests_tpl::pg_publish(&fx, draft);
    let mut client = fx.client();
    import_record(&fx.config, &mut client, &supplement(&fx, "101-01", "99000000000000000000000000000003", on, &gone), true).expect("补报");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM abnormal_events WHERE item_name='{gone}' AND state='open'")), 1, "已删的项照样开事件");
    import_record(&fx.config, &mut client, &supplement(&fx, "101-01", "99000000000000000000000000000004", on, "从没有过的项"), true).expect("补报");
    let body: String = client.query_one("SELECT body FROM notifications WHERE dedupe_key='补充上报:99000000000000000000000000000004'", &[]).expect("通知").get(0);
    assert!(body.contains("没有开异常事件") && !body.contains("已按上报开启"), "{body}");
}
