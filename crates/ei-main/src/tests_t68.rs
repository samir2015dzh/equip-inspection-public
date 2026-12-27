//! 工单 #68 验收测试（内网端）：补填的工时入账去重、与表里填的合成一个数、更正别的项不冲掉补填的；
//! 交了点检没填工时的单列「工时未填」、不算停运，报表、清单页与只读接口给同一个数。

use crate::corrections::pg::{apply_correction, submission_head};
use crate::corrections::{ItemInput, KIND_BACKEND_CORRECTION};
use crate::devices::Device;
use crate::ferry_import::Outcome;
use crate::pg::write_tx;
use crate::sheets::hours::{HourKind, ShiftHours, hour_kind, month_hours};
use crate::sheets::pg as sheets_pg;
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_visit};
use crate::tests_t61::{add_hour_items, all_shifts, fill, last_month};
use axum::http::StatusCode;
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{FactoryTime, Shift, factory_now, moment_text, neighbor_shift, shift_of, shift_times};
use ei_core::contract::{HoursRecord, Record};
use ei_core::item_rules::Status;
use std::collections::BTreeMap;

fn entry(device: &Device, uuid: &str, day: NaiveDate, shift: Shift, at: FactoryTime, run: Option<f64>, repair: Option<f64>) -> Record {
    Record::Hours {
        submission_uuid: uuid.into(),
        data: HoursRecord {
            device_code: device.code.clone(),
            device_id: device.id,
            qr_token: device.qr_token.clone(),
            biz_date: day.to_string(),
            shift_key: shift.key().into(),
            run_hours: run,
            repair_hours: repair,
            signer: "补填人".into(),
            received_at: moment_text(&at),
        },
    }
}

/// 该班现行记录按报表口径的工时；None = 没有工时项。
fn hours_of(fx: &PgFixture, device: &Device, day: NaiveDate, shift: Shift) -> Option<(Option<f64>, Option<f64>)> {
    let id = current_id(fx, device, day, shift);
    sheets_pg::record_hours(&mut fx.client(), &[device.id], day, day).unwrap().get(&id).copied()
}

fn current_id(fx: &PgFixture, device: &Device, day: NaiveDate, shift: Shift) -> i64 {
    fx.client()
        .query_one(
            "SELECT id FROM submissions WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3 AND record_state='current'",
            &[&device.id, &day.to_string(), &shift.key()],
        )
        .unwrap()
        .get(0)
}

/// 后台更正一项的值。
fn correct(fx: &PgFixture, id: i64, item: impl Fn(&str) -> bool, value: &str, at: FactoryTime) {
    let mut client = fx.client();
    let rows = client.query("SELECT item_id, item_name FROM submission_items WHERE submission_id=$1 ORDER BY id", &[&id]).unwrap();
    let item_id: i64 = rows.iter().find(|row| item(row.get(1))).expect("有这一项").get(0);
    let input = ItemInput { status: Status::Normal, value: value.into(), note: "更正说明".into() };
    write_tx(&mut client, "更正", |tx| {
        let head = submission_head(tx, id)?.expect("有这条");
        apply_correction(tx, &head, &BTreeMap::from([(item_id, input.clone())]), "填错了", "设备员甲", KIND_BACKEND_CORRECTION, &at)
    })
    .expect("更正");
}

#[test]
fn t68_补填入账去重_后填的为准_更正别的项不冲掉_更正工时以更正为准() {
    let Some(fx) = pg_fixture() else { return };
    let month = last_month();
    let (day, shift) = (month.first_day, Shift::Early);
    let device = fx.backdate(&fx.device("101-01"), 90);
    all_shifts(&fx, &device);
    add_hour_items(&fx, &device);
    let end = shift_times(day, shift).ends_at;
    // 补填与点检分开摆渡，补填先到也行；重复摆渡只算一次
    let first = entry(&device, "uuid-t68-0001", day, shift, end - Duration::minutes(20), Some(7.0), Some(0.5));
    assert!(matches!(fx.import(&first), Outcome::Imported(..)));
    assert!(matches!(fx.import(&first), Outcome::Duplicate));
    fill(&fx, &device, "uuid-t68-0002", day, shift, "", "");
    assert_eq!(hours_of(&fx, &device, day, shift), Some((Some(7.0), Some(0.5))));
    // 再补只改运行时间；晚些到的旧补填（乱序）不顶掉新的
    fx.import(&entry(&device, "uuid-t68-0004", day, shift, end + Duration::minutes(30), Some(7.5), None));
    fx.import(&entry(&device, "uuid-t68-0003", day, shift, end + Duration::minutes(5), Some(6.0), None));
    assert_eq!(hours_of(&fx, &device, day, shift), Some((Some(7.5), Some(0.5))));
    // 上一个点检月已封账：补填不进汇总包，不登记期后调整，已出的封账版不动
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE detail LIKE '%工时%'"), 0);
    // 点检记录本身没动：时效、版本都不变
    let id = current_id(&fx, &device, day, shift);
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE device_id={} AND version>1", device.id)), 0);
    // 设备员更正别的项：新版本里工时格还是空的，补填的照样算；更正工时本身，以更正为准
    correct(&fx, id, |name| hour_kind(name).is_none(), "", end + Duration::hours(20));
    assert_eq!(hours_of(&fx, &device, day, shift), Some((Some(7.5), Some(0.5))));
    correct(&fx, current_id(&fx, &device, day, shift), |name| hour_kind(name) == Some(HourKind::Run), "6.5", end + Duration::hours(21));
    assert_eq!(hours_of(&fx, &device, day, shift), Some((Some(6.5), Some(0.5))));
    // 只读接口与报表同一个数；旧版本不给，免得被当成又一份
    let (_, token) = write_tx(&mut fx.client(), "签发", |tx| crate::api_tokens::pg::issue_token(tx, "对账", None, &["records".to_string()], 30, "测试")).unwrap();
    let api = |target: String, query: Vec<(String, String)>| {
        let request = crate::api::ApiRequest {
            method: "GET".into(),
            path: format!("/api/v1{target}"),
            raw_query: String::new(),
            query,
            authorization: Some(format!("Bearer {token}")),
            remote_addr: "127.0.0.1".into(),
        };
        let response = crate::api::pg::handle(&fx.config, &crate::api_tokens::RateLimiter::default(), &fx.db, request);
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let bytes = runtime.block_on(axum::body::to_bytes(response.into_body(), usize::MAX)).unwrap();
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
    };
    let wanted = serde_json::json!({"status": "filled", "run_hours": 6.5, "repair_hours": 0.5});
    let now_id = current_id(&fx, &device, day, shift);
    assert_eq!(api(format!("/submissions/{now_id}"), Vec::new())["data"]["shift_hours"], wanted);
    let day_range = vec![("from".to_string(), day.to_string()), ("to".to_string(), day.to_string()), ("versions".to_string(), "all".to_string())];
    let list = api("/submissions".into(), day_range);
    let rows = list["data"].as_array().unwrap_or_else(|| panic!("{list}"));
    for row in rows.iter().filter(|r| r["device"]["id"] == device.id) {
        assert_eq!(row["shift_hours"], if row["id"] == now_id { wanted.clone() } else { serde_json::Value::Null });
    }
    // 记录详情列出三次补填
    let (_, page) = pg_visit(&fx, Some("staff_jj"), "GET", &format!("/records/{id}"), None, None);
    assert!(page.contains("下班前补填的工时") && page.matches("补填人").count() == 3, "{page}");
    // 应用账号改不了、删不了已入账的补填
    for sql in ["UPDATE shift_hour_entries SET run_hours=1", "DELETE FROM shift_hour_entries"] {
        assert!(fx.client().execute(sql, &[]).unwrap_err().to_string().contains("db error"), "{sql}");
    }
    // 不合规的整条拒收：两项都空、超过一天、没有填写人；作废标签交的进拦截区
    for (n, (run, repair)) in [(None, None), (Some(25.0), None), (None, Some(-1.0))].into_iter().enumerate() {
        let outcome = fx.import(&entry(&device, &format!("uuid-t68-01{n:02}"), day, shift, end, run, repair));
        assert!(matches!(outcome, Outcome::Rejected(_)), "{outcome:?}");
    }
    let mut unsigned = entry(&device, "uuid-t68-0110", day, shift, end, Some(1.0), None);
    if let Record::Hours { data, .. } = &mut unsigned {
        data.signer = " ".into();
    }
    assert!(matches!(fx.import(&unsigned), Outcome::Rejected(_)));
}

#[test]
fn t68_没填工时的单列不算停运_漏检的仍算_补上以后就不在未填里() {
    let Some(fx) = pg_fixture() else { return };
    let month = last_month();
    let device = fx.backdate(&fx.device("101-01"), 90);
    all_shifts(&fx, &device);
    add_hour_items(&fx, &device);
    fill(&fx, &device, "uuid-t68-1001", month.first_day, Shift::Early, "6", "1");
    fill(&fx, &device, "uuid-t68-1002", month.first_day, Shift::Mid, "", "");
    fill(&fx, &device, "uuid-t68-1003", month.last_day, Shift::Early, "", "");
    let total = || {
        let mut client = fx.client();
        let ledger = crate::ledger::pg::load(&mut client, vec![device.clone()], month.first_day, month.last_day).unwrap();
        let records = sheets_pg::record_hours(&mut client, &[device.id], month.first_day, month.last_day).unwrap();
        month_hours(&ledger, &device, month, &factory_now(), |_| true, &records, &ShiftHours { early: 8.0, mid: 7.0, night: 9.0 })
    };
    let planned = month.days().len() as f64 * 24.0;
    let before = total();
    assert_eq!((before.unfilled_shifts, before.unfilled, before.filled_shifts), (2, 15.0, 1));
    assert_eq!(before.stop(), planned - 15.0 - 7.0, "应检 = 运行 + 维修 + 停运 + 工时未填；其余漏检的班次仍在停运里");
    let at = shift_times(month.first_day, Shift::Mid).ends_at;
    fx.import(&entry(&device, "uuid-t68-1004", month.first_day, Shift::Mid, at, Some(0.0), Some(0.0)));
    let after = total();
    assert_eq!((after.unfilled_shifts, after.unfilled), (1, 8.0), "填 0 也是填了");
    assert_eq!(after.stop(), planned - 8.0 - 7.0, "填了 0 的那个班整班算停运");
}

#[test]
fn t68_清单页与首页列出没填的班次_写明还能不能补_范围过滤_配置包带每班工时() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.backdate(&fx.device("101-01"), 30);
    all_shifts(&fx, &device);
    let now = factory_now();
    let (day, shift) = shift_of(&now);
    let (previous_day, previous_shift) = neighbor_shift(day, shift, -1);
    let old = now.date_naive() - Duration::days(4);
    // 模板还没有工时项时交的，谈不上没填
    let plain = crate::tests_pgweb::pg_submission(&fx, &device, "uuid-t68-2000", old - Duration::days(1), Shift::Early, shift_times(old - Duration::days(1), Shift::Early).starts_at, &[]);
    fx.import(&plain);
    let home = |user: &str| pg_visit(&fx, Some(user), "GET", "/", None, None).1;
    assert!(!home("staff_jj").contains("没填工时的班次"));
    add_hour_items(&fx, &device);
    fill(&fx, &device, "uuid-t68-2001", old, Shift::Early, "", "");
    fill(&fx, &device, "uuid-t68-2002", old, Shift::Mid, "7", "");
    fill(&fx, &device, "uuid-t68-2003", old, Shift::Night, "", "");
    fx.import(&entry(&device, "uuid-t68-2004", old, Shift::Night, shift_times(old, Shift::Night).ends_at, Some(8.0), None));
    // 当前班还没下班，不催；上一班看有没有过下班后 2 小时
    fill(&fx, &device, "uuid-t68-2005", day, shift, "", "");
    fill(&fx, &device, "uuid-t68-2006", previous_day, previous_shift, "", "");
    let (status, page) = pg_visit(&fx, Some("staff_jj"), "GET", "/reports/missing-hours", None, None);
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("共 <b>2</b> 个班次") && page.contains(&old.to_string()), "{page}");
    let fillable = now < shift_times(previous_day, previous_shift).late_guard_ends_at;
    assert_eq!(page.contains("前扫码能补"), fillable, "{page}");
    assert!(home("staff_jj").contains("没填工时的班次") && home("staff_jj").contains("/reports/missing-hours"));
    // 别的事业部看不到；日期范围筛得住；乱写的参数不出错
    let get = |user: &str, query: &str| pg_visit(&fx, Some(user), "GET", &format!("/reports/missing-hours?{query}"), None, None).1;
    assert!(get("staff_zp", "").contains("共 <b>0</b> 个班次"));
    assert!(get("dept_lead", &format!("from={old}&to={old}")).contains("共 <b>1</b> 个班次"));
    assert!(get("dept_lead", "from=abc&to=&page=99&division=x").contains("共 <b>2</b> 个班次"));
    assert!(get("dept_lead", "from=2020-01-01").contains("一次最多看 62 天"));
    // 配置包带上每班工作时间：采集端据此开放补填
    let payload = crate::config_publish::pg::build_config(&mut fx.client(), &now).unwrap();
    assert_eq!(payload.shift_work_hours, Some(ShiftHours::default()));
    ei_core::contract::check_config_whitelist(&serde_json::to_value(&payload).unwrap()).expect("过白名单");
}
