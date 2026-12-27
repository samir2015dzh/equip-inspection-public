//! #43 只读 API（现行 PostgreSQL 版）逐接口的应答。
//!
//! 场景固定在 2026-11-12 上午 10 点（[`scene_now`]）：记录（含第 2 版与更正留痕）、标红（已复核与待复核）、异常事件、
//! 当班免检与事后补报、设备状态、停用设备、通知（有事业部与全厂）、漏检、队列失败任务、带铭牌照（已压缩）的记录，
//! 全部经现行版业务入口造出。对每个接口发请求，状态码与 JSON 逐字段对期望文件 `tests_pg43_api_expected.json`
//! （一行一个请求：「谁 方法 路径」→ 状态码与应答；末尾是已鉴权调用的审计日志）。
//!
//! 期望文件的来历（工单 #74④）：原先这里是两版对拍（工单 #43），同一份数据、同样的请求，旧 SQLite 版与现行版逐字段相同。
//! 旧版删除前，把旧版对这个固定场景给出的应答存成了期望文件，现行版改成对这份文件。文件有两百多 KB，读不出规则，
//! 所以用例里另把能代表规则的关键格逐个点名断言，注释写明守的是哪条。
//!
//! 接口内部按真实时钟取「此刻」（不能注入），随运行时刻变的字段在比较前换成说明文字，见 [`normalized`]；
//! 其中能验的先验它确实符合规则再换（进行中异常事件的持续时长、令牌到期时刻、本点检月）。
//! 需要 PostgreSQL（EI_TEST_PG_URL），没配时跳过（CI 里 EI_REQUIRE_PG=1 不许跳过），见 pg::testing。

use crate::api::{self, ApiRequest};
use crate::api_tokens::RateLimiter;
use crate::pg::write_tx;
use crate::tests::pg_issue;
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission};
use crate::worker::PHOTO_LANE;
use crate::worker::queue::{Executor, LeaseKeeper};
use crate::{devices, ledger, store};
use axum::response::Response;
use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use ei_core::calendar::{FactoryTime, Shift, factory_now, shift_of, shift_times};
use ei_core::contract::Record;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// 期望文件：`"应答"` 按「谁 方法 路径」给状态码与应答，`"审计日志"` 是已鉴权调用按先后的留痕。
const EXPECTED: &str = include_str!("tests_pg43_api_expected.json");

/// 场景里的「此刻」：2026-11-12（周四）上午 10 点，早班中。
fn scene_now() -> FactoryTime {
    ei_core::calendar::parse_moment("2026-11-12T10:00:00+08:00").expect("场景时刻")
}

/// 应答：状态码 + JSON（照片给原始字节）。
#[derive(Debug, PartialEq)]
enum Body {
    Json(Value),
    Bytes(Vec<u8>),
}

fn read(response: Response) -> (u16, Body) {
    let status = response.status().as_u16();
    let is_json = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("json"));
    let runtime = tokio::runtime::Builder::new_current_thread().build().expect("读应答体用的运行时");
    let bytes = runtime
        .block_on(axum::body::to_bytes(response.into_body(), usize::MAX))
        .expect("应答体")
        .to_vec();
    if is_json {
        (status, Body::Json(serde_json::from_slice(&bytes).expect("JSON 应答")))
    } else {
        (status, Body::Bytes(bytes))
    }
}

/// `text` 是不是一个落在 `moment` 前 3 小时到后 5 分钟之间的时刻（按真实时钟盖的戳都落在这里）。
fn is_about(text: &str, moment: DateTime<Utc>) -> bool {
    DateTime::parse_from_rfc3339(text).is_ok_and(|stamp| {
        let gap = moment - stamp.with_timezone(&Utc);
        gap >= Duration::minutes(-5) && gap <= Duration::hours(3)
    })
}

/// 把随运行时刻变的字段换成说明文字（期望文件里写的就是这些说明文字）：
/// - 服务器时刻、告警检查时刻、队列最老等待秒数、积压告警、磁盘占用：置空（与原对拍相同）；
/// - 照片链接：到期时刻置空，路径截到令牌编号为止（到期与签名随签发时刻变），随机的照片名换成「〈照片名〉」；
/// - 通知流的游标（里面编着时刻）换成「〈游标〉」，翻页是否不重不漏由用例另行断言；
/// - 进行中的异常事件持续时长：先验「= 真实此刻 − 发现时刻」（误差 2 分钟内），对了才换成「〈算到此刻〉」；
/// - 令牌到期时刻：先验「= 签发后第 30 天」，对了才换；
/// - 其余落在真实此刻附近的时刻（建档、申报、设置状态等按真实时钟盖的戳）换成「〈此刻〉」。
fn normalized(mut value: Value) -> Value {
    fn walk(value: &mut Value, real_now: DateTime<Utc>) {
        match value {
            Value::Object(map) => {
                if map.contains_key("variant") {
                    map.insert("expires_at".into(), Value::Null);
                    if let Some(Value::String(path)) = map.get_mut("path") {
                        if let Some(at) = path.find("&e=") {
                            path.truncate(at);
                        }
                        *path = masked_photo_name(path);
                    }
                }
                for key in ["server_time", "checked_at", "oldest_wait_seconds", "backlog_alert", "disk"] {
                    if map.contains_key(key) {
                        map.insert(key.into(), Value::Null);
                    }
                }
                for key in ["next_cursor", "cursor", "after"] {
                    if let Some(Value::String(cursor)) = map.get_mut(key)
                        && cursor != BAD_CURSOR
                    {
                        *cursor = "〈游标〉".into();
                    }
                }
                let open_minutes = (map.get("state").and_then(Value::as_str) == Some("open"))
                    .then(|| map.get("duration_minutes").and_then(Value::as_i64))
                    .flatten();
                let opened_at = map.get("opened_at").and_then(Value::as_str).and_then(|t| DateTime::parse_from_rfc3339(t).ok());
                if let (Some(minutes), Some(opened_at)) = (open_minutes, opened_at)
                    && ((real_now - opened_at.with_timezone(&Utc)).num_minutes() - minutes).abs() <= 2
                {
                    map.insert("duration_minutes".into(), "〈算到此刻〉".into());
                    map.insert("duration_text".into(), "〈算到此刻〉".into());
                }
                if map.contains_key("endpoint_sets")
                    && let Some(Value::String(expires_at)) = map.get_mut("expires_at")
                    && is_about(expires_at, real_now + Duration::days(TOKEN_VALID_DAYS))
                {
                    *expires_at = "〈签发后第 30 天〉".into();
                }
                map.values_mut().for_each(|v| walk(v, real_now));
            }
            Value::Array(list) => list.iter_mut().for_each(|v| walk(v, real_now)),
            Value::String(text) if is_about(text, real_now) => *text = "〈此刻〉".into(),
            _ => {}
        }
    }
    walk(&mut value, Utc::now());
    value
}

/// 测试令牌的有效天数（`pg_issue` 签发时给的）。
const TOKEN_VALID_DAYS: i64 = 30;
/// 故意写坏的游标（参数错误的用例用）。
const BAD_CURSOR: &str = "xyz";

/// 把路径里随机生成的照片名（`/photos/` 与 `.jpg` 之间）换成「〈照片名〉」。
fn masked_photo_name(path: &str) -> String {
    match (path.find("/photos/"), path.find(".jpg")) {
        (Some(start), Some(end)) if start + "/photos/".len() <= end => {
            format!("{}〈照片名〉{}", &path[..start + "/photos/".len()], &path[end..])
        }
        _ => path.to_string(),
    }
}

/// 真实今天所在点检月的说法（上月 21 日至本月 20 日，业务规格 第 10 条），与接口里 `month_label` 同格式。
fn current_inspection_month_label() -> String {
    let today = factory_now().date_naive();
    let this_month = |day: u32| NaiveDate::from_ymd_opt(today.year(), today.month(), day).expect("日期");
    let (first, last) = if today.day() >= 21 {
        let next = this_month(28) + Duration::days(7);
        (this_month(21), NaiveDate::from_ymd_opt(next.year(), next.month(), 20).expect("日期"))
    } else {
        let previous = this_month(1) - Duration::days(1);
        (NaiveDate::from_ymd_opt(previous.year(), previous.month(), 21).expect("日期"), this_month(20))
    };
    format!("{first} ~ {last}")
}

fn request(method: &str, target: &str, token: Option<&str>) -> ApiRequest {
    let (path, raw_query) = target.split_once('?').unwrap_or((target, ""));
    let query = raw_query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (key.to_string(), value.to_string())
        })
        .collect();
    ApiRequest {
        method: method.into(),
        path: format!("/api/v1{path}"),
        raw_query: raw_query.into(),
        query,
        authorization: token.map(|t| format!("Bearer {t}")),
        remote_addr: "127.0.0.1".into(),
    }
}

/// 调用方：期望文件里的叫法 + 带的令牌（没有 = 不带令牌）。
struct Caller {
    who: &'static str,
    token: Option<String>,
}

impl Caller {
    fn issued(fx: &PgFixture, who: &'static str, sets: &[&str], divisions: Option<Vec<&str>>) -> (i64, Caller) {
        let (id, token) = pg_issue(fx, sets, divisions);
        (id, Caller { who, token: Some(token) })
    }
}

/// 一份造好数的库 + 限流器 + 期望文件；每发一次请求就与期望文件里那一条逐字段比，并记下应答供按规则点名断言。
struct Api {
    fx: PgFixture,
    limiter: RateLimiter,
    expected: Value,
    answers: BTreeMap<String, Value>,
    /// 最近一次应答里原样的翻页游标（比较时游标已换成说明文字，真正往下翻要用原样的）。
    next_cursor: Option<String>,
}

impl Api {
    fn raw(&self, method: &str, target: &str, token: Option<&str>) -> (u16, Body) {
        read(api::pg::handle(&self.fx.config, &self.limiter, &self.fx.db, request(method, target, token)))
    }

    /// 发一次请求，状态码与应答同期望文件里「谁 方法 `shown`」那一条逐字段相同。`shown` 是期望文件里对这次请求的叫法：
    /// 一般就是路径，路径里带随机值（游标、照片名）的另起说明性的名字。
    fn check(&mut self, caller: &Caller, method: &str, target: &str, shown: &str) -> (u16, Value) {
        let (status, body) = match self.raw(method, target, caller.token.as_deref()) {
            (status, Body::Json(value)) => (status, value),
            (status, Body::Bytes(_)) => (status, Value::Null),
        };
        self.next_cursor = body["page"]["next_cursor"].as_str().map(str::to_string);
        let mut body = normalized(body);
        if shown == "/exceptions/backfill-statistics" && status == 200 {
            // 不带日期 = 真实今天所在的点检月：先验月份说法对，再换成说明文字
            assert_eq!(body["data"]["month_label"], json!(current_inspection_month_label()), "{shown}");
            body["data"]["month_label"] = "〈本点检月〉".into();
        }
        let key = format!("{} {method} {shown}", caller.who);
        let answer = json!({ "status": status, "body": body });
        let expected = &self.expected["应答"][&key];
        assert!(!expected.is_null(), "期望文件里没有「{key}」；实际应答：{answer}");
        assert_eq!(&answer, expected, "「{key}」的应答与期望文件不同");
        self.answers.insert(key, answer["body"].clone());
        (status, answer["body"].clone())
    }

    fn get(&mut self, caller: &Caller, target: &str) -> (u16, Value) {
        self.check(caller, "GET", target, target)
    }

    /// 已经发过并核对过的某次请求的应答（按规则点名断言用，不再多发请求，免得审计日志多出几条）。
    fn answer(&self, key: &str) -> &Value {
        self.answers.get(key).unwrap_or_else(|| panic!("还没发过「{key}」"))
    }

    /// 应答 `data` 清单里每条的某个字段（按接口给的先后）。
    fn column(&self, key: &str, field: &str) -> Vec<Value> {
        self.answer(key)["data"].as_array().unwrap_or_else(|| panic!("「{key}」的 data 不是清单")).iter().map(|row| row[field].clone()).collect()
    }

    /// 换一个新的限流器（逐接口发的请求多，不让限流挡住；限流本身另有一段专测）。
    fn fresh_limits(&mut self) {
        self.limiter = RateLimiter::default();
    }

    /// 取明细里的铭牌照链接（原样，不抹到期与签名）。
    fn plate_link(&self, submission_id: i64, token: &str) -> String {
        match self.raw("GET", &format!("/submissions/{submission_id}"), Some(token)) {
            (200, Body::Json(value)) => value["data"]["photos"]["plate_link"]["path"]
                .as_str()
                .expect("有链接")
                .trim_start_matches("/api/v1")
                .to_string(),
            other => panic!("取明细：{other:?}"),
        }
    }
}

/// 造数（都在 [`scene_now`] 这一刻之前，经现行版业务入口）：
/// - 101-01、101-02、201-01 三台的建档时刻定在 11-09 上午 10 点，其余设备是「刚建档」（场景那几天还不用检）；
/// - 11-10：101-01 早班正常、中班第 1 项异常（异常事件至今进行中），早班后来又交了第 2 版；101-02 早班第 1 项异常；201-01 中班正常；
/// - 11-12 早班：101-02 带铭牌照的记录（照片车道跑完，有压缩副本；第 1 项恢复正常，关掉它的异常事件）；
/// - 标红两条（一条已复核）、更正留痕一条、事后补报（101-01 11-09 晚班）与当班免检（201-01 11-12 早班）各一条；
/// - 设备状态：201-01 在 11-07 封存一天；101-02 从 12-10 起闲置（在场景里是「将来才生效」的区间；设备清单给的是真实今天的状态，
///   真实今天早过了 12-10，所以清单里它是「闲置」）；种子里 201-04 的封存改成从 2026-01-01 起；
/// - 101-04 在 11-01 停用；通知三条（两个事业部各一条、全厂运维一条已处理）；冻结漏检；队列里两条失败的摆渡导入任务；
/// - 标红与通知的生成时刻本来按真实时钟盖，这里按编号定到 10:00:01、10:00:02……（通知流按时刻排序，才写得出期望）。
fn build() -> Option<Api> {
    let fx = pg_fixture()?;
    let now = scene_now();
    let created_at = now - Duration::days(3);
    let (a, b, c) = (
        fx.set_created_at(&fx.device("101-01"), &created_at),
        fx.set_created_at(&fx.device("101-02"), &created_at),
        fx.set_created_at(&fx.device("201-01"), &created_at),
    );
    let day = now.date_naive() - Duration::days(2);
    let at = |shift: Shift, minutes: i64| shift_times(day, shift).starts_at + Duration::minutes(minutes);
    let item_a = pg_first_item_name(&fx, &a);
    fx.import(&pg_submission(&fx, &a, "uuid-pgapi-0001", day, Shift::Early, at(Shift::Early, 10), &[]));
    fx.import(&pg_submission(&fx, &a, "uuid-pgapi-0002", day, Shift::Mid, at(Shift::Mid, 20), &[&item_a]));
    fx.import(&pg_submission(&fx, &b, "uuid-pgapi-0003", day, Shift::Early, at(Shift::Early, 30), &[&pg_first_item_name(&fx, &b)]));
    fx.import(&pg_submission(&fx, &c, "uuid-pgapi-0004", day, Shift::Mid, at(Shift::Mid, 5), &[]));
    // 同一班次的第 2 版（版本清单）
    let mut second = pg_submission(&fx, &a, "uuid-pgapi-0005", day, Shift::Early, at(Shift::Early, 40), &[]);
    if let Record::Submission { data, .. } = &mut second {
        data.version = 2;
        data.edit_reason = "补填漏项".into();
    }
    fx.import(&second);
    // 带铭牌照的当班记录，照片车道跑完（有压缩副本）
    let mut plated = pg_submission(&fx, &b, "uuid-pgapi-0006", now.date_naive(), Shift::Early, now, &[]);
    if let Record::Submission { data, .. } = &mut plated {
        data.plate_photo = Some(ei_core::contract::PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(9, None)));
    }
    fx.import(&plated);
    let mut client = fx.client();
    crate::worker::pg::lane_round(
        &fx.config,
        &mut client,
        &PHOTO_LANE,
        &Executor::new(&PHOTO_LANE, 0),
        &LeaseKeeper::new(),
        false,
        None,
    )
    .expect("处理照片");

    let first_id = fx.count("SELECT MIN(id) FROM submissions");
    write_tx(&mut client, "造数", |tx| {
        for detail in ["拍摄时刻对不上", "拍摄时刻偏早"] {
            store::pg::add_flag(tx, first_id, a.id, store::FLAG_EXIF_TIME, detail)?;
        }
        tx.execute(
            "UPDATE flags SET reviewed_at='2026-12-01T09:00:00.000000+08:00', reviewer='设备员', review_note='已核实' WHERE id=(SELECT MIN(id) FROM flags)",
            &[],
        )?;
        tx.execute(
            "INSERT INTO record_corrections(submission_id, previous_submission_id, device_id, biz_date, shift_key, kind, corrector, reason, corrected_at, changes) \
             VALUES ($1, $1, $2, $3, 'early', '后台更正', '设备员', '笔误', '2026-12-01T10:00:00.000000+08:00', E'主轴：正常 → 异常\\n油位：正常 → 正常')",
            &[&first_id, &a.id, &day.to_string()],
        )?;
        ledger::pg::declare_exception(tx, &a, day - Duration::days(1), Shift::Night, "停机", "测试", &now)?;
        let (today, shift) = shift_of(&now);
        ledger::pg::declare_exception(tx, &c, today, shift, "停机检修", "测试", &now)?;
        devices::pg::set_status(tx, c.id, "封存", day - Duration::days(3), Some(day - Duration::days(3)), "季节性停用", "测试")?;
        devices::pg::set_status(tx, b.id, "闲置", day + Duration::days(30), None, "等待订单", "测试")?;
        tx.execute("UPDATE devices SET retired_at='2026-11-01T08:00:00.000000+08:00' WHERE code='101-04'", &[])?;
        store::pg::notify(tx, "测试通知", "精密加工的通知", "正文", Some(a.id), Some("精密加工事业部"), None)?;
        store::pg::notify(tx, "测试通知", "重型装配的通知", "正文", Some(c.id), Some("重型装配事业部"), None)?;
        store::pg::notify(tx, "备份", "全厂运维通知", "正文", None, None, None)?;
        tx.execute(
            "UPDATE notifications SET handled_at=created_at, handled_by='管理员', handle_note='已处理' WHERE title='全厂运维通知'",
            &[],
        )?;
        Ok(())
    })
    .expect("造数");
    ledger::pg::freeze_missed_shifts(&mut client, &now).expect("冻结漏检");
    let stamp = |minutes: i64| (now.with_timezone(&Utc) - Duration::minutes(minutes)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    for (subject, minutes) in [("坏包-1.enc", 90), ("坏包-2.enc", 30)] {
        client
            .execute(
                "INSERT INTO task_queue(kind, priority, subject, payload_json, state, attempts, enqueued_at, available_at, started_at, finished_at, last_error) \
                 VALUES ('ferry_import', 1, $1, '{}', 'failed', 3, $2, $2, $3, $4, '解密失败')",
                &[&subject, &stamp(minutes + 5), &stamp(minutes + 1), &stamp(minutes)],
            )
            .expect("失败任务");
    }
    // 第 n 条的时刻 = 10:00 过 n 秒
    let by_id = "'2026-11-12T10:' || lpad((id / 60)::TEXT, 2, '0') || ':' || lpad((id % 60)::TEXT, 2, '0') || '.000000+08:00'";
    fx.exec(&format!("UPDATE flags SET created_at = {by_id}"));
    fx.exec(&format!("UPDATE notifications SET created_at = {by_id}"));
    fx.exec("UPDATE notifications SET handled_at = created_at WHERE handled_at IS NOT NULL");
    fx.exec("UPDATE device_status_periods SET first_day = '2026-01-01' WHERE set_by = '种子脚本'");
    Some(Api {
        fx,
        limiter: RateLimiter::default(),
        expected: serde_json::from_str(EXPECTED).expect("期望文件是 JSON"),
        answers: BTreeMap::new(),
        next_cursor: None,
    })
}

/// 原工单 #43（只读 API）、#29②（审计口径）、#74④（期望值取自旧版）。
#[test]
fn 只读api_逐接口的状态码与_json_与期望文件逐字段相同_关键格按规则点名() {
    let Some(mut api) = build() else {
        return;
    };
    let all_sets = ["reports", "records", "lists", "master", "notifications", "photo_links"];
    let (_, whole) = Caller::issued(&api.fx, "全厂", &all_sets, None);
    let (_, scoped) = Caller::issued(&api.fx, "重型装配", &all_sets, Some(vec!["重型装配事业部"]));
    let (_, reports_only) = Caller::issued(&api.fx, "仅报表", &["reports"], None);
    let today = scene_now().date_naive();
    let day = today - Duration::days(2);
    let (from, to) = (today - Duration::days(6), today);
    let a = api.fx.device("101-01");
    let range = format!("from={from}&to={to}");
    let status_periods = format!("/device-status-periods?from={}&to={}", day - Duration::days(5), today + Duration::days(40));

    let mut targets: Vec<String> = vec!["/meta".into()];
    for kind in ["daily", "weekly", "monthly"] {
        targets.push(format!("/reports/{kind}?date={day}"));
    }
    targets.extend([
        format!("/reports/daily?date={day}&page_size=1&page=2"),
        format!("/reports/weekly?date={day}&division=精密加工事业部"),
        format!("/reports/daily?date={day}&team=一班组"),
        format!("/stats/completion?{range}"),
        format!("/stats/completion?from={day}&to={day}&device_id={}", a.id),
        format!("/submissions?{range}"),
        format!("/submissions?{range}&versions=all"),
        format!("/submissions?{range}&versions=all&page_size=2&page=2"),
        format!("/submissions?{range}&abnormal_only=1"),
        format!("/submissions?{range}&device_id={}&versions=all", a.id),
        format!("/submissions?{range}&shift=early"),
        format!("/submissions?{range}&division=重型装配事业部"),
        format!("/submissions?{range}&team=一班组"),
        format!("/abnormal-events?{range}"),
        format!("/abnormal-events?{range}&state=open&page_size=1"),
        format!("/abnormal-events?{range}&state=closed"),
        format!("/abnormal-events?{range}&device_id={}&include_voided=1", a.id),
        format!("/flags?{range}"),
        format!("/flags?{range}&state=all"),
        format!("/flags?{range}&state=reviewed&device_id={}", a.id),
        format!("/exceptions?{range}"),
        format!("/exceptions?{range}&source=backfill"),
        format!("/exceptions?{range}&source=on_shift&page_size=1"),
        format!("/exceptions/backfill-statistics?date={day}"),
        "/exceptions/backfill-statistics".into(),
        status_periods.clone(),
        format!("/device-status-periods?{range}&page_size=1"),
        "/devices".into(),
        "/devices?include_retired=1".into(),
        "/devices?page_size=3&page=2".into(),
        "/devices?division=重型装配事业部&team=一班组".into(),
        "/teams".into(),
        "/teams?page_size=2&page=2".into(),
        format!("/notifications?{range}"),
        format!("/notifications?{range}&state=open"),
        format!("/notifications?{range}&sources=queue,missed"),
        "/alerts/current".into(),
    ]);
    // 参数错误、记录不存在与接口不存在（400 / 404）
    let refused: Vec<(String, u16)> = vec![
        (format!("/submissions?{range}&shift=dawn"), 400),
        ("/submissions/999999".into(), 404),
        ("/submissions/abc".into(), 404),
        (format!("/notifications?after={BAD_CURSOR}"), 400),
        ("/devices?page_size=999".into(), 400),
        ("/stats/completion?from=2026-01-01&to=2026-12-31".into(), 400),
        ("/nope".into(), 404),
    ];
    let ids: Vec<i64> = api.fx.client().query("SELECT id FROM submissions ORDER BY id", &[]).unwrap().iter().map(|row| row.get(0)).collect();
    targets.extend(ids.iter().map(|id| format!("/submissions/{id}")));
    let mut checked = 0;
    for caller in [&whole, &scoped] {
        for target in &targets {
            api.fresh_limits();
            let (status, body) = api.get(caller, target);
            if caller.who == whole.who {
                assert_eq!(status, 200, "{target}：{body}");
            }
            checked += 1;
        }
        for (target, expected) in &refused {
            api.fresh_limits();
            assert_eq!(api.get(caller, target).0, *expected, "{target}");
            checked += 1;
        }
    }
    api.fresh_limits();
    // 造的数确实覆盖到了：各清单非空（全厂令牌）
    for (target, least) in [
        (format!("/submissions?{range}&versions=all"), 6),
        (format!("/abnormal-events?{range}"), 1),
        (format!("/flags?{range}&state=all"), 2),
        (format!("/exceptions?{range}"), 2),
        (status_periods.clone(), 2),
        (format!("/notifications?{range}"), 6),
    ] {
        let (status, body) = api.get(&whole, &target);
        assert_eq!(status, 200, "{target}：{body}");
        assert!(body["data"].as_array().map_or(0, Vec::len) >= least, "{target} 造数不足：{body}");
    }
    let detail = api.get(&whole, &format!("/submissions/{}", ids[0])).1;
    assert!(
        !detail["data"]["versions"].as_array().unwrap().is_empty() && !detail["data"]["corrections"].as_array().unwrap().is_empty(),
        "{detail}"
    );

    // —— 以下按规则点名（应答都已在上面同期望文件逐字段比过，这里写明其中守的是哪几条规则）——

    // 版本（#43）：记录清单默认每个班次只列最新一版——101-01 在 11-10 早班交过两版，只列第 2 版（5 号），被顶掉的第 1 版（1 号）不列；
    // versions=all 才把它列出来。先后：业务日新的在前。
    let submissions = format!("全厂 GET /submissions?{range}");
    assert_eq!(api.column(&submissions, "id"), [json!(6), json!(2), json!(4), json!(5), json!(3)]);
    assert_eq!(api.column(&format!("{submissions}&versions=all"), "id"), [json!(6), json!(2), json!(4), json!(5), json!(3), json!(1)]);
    // 明细带出本班各版本与更正留痕：第 1 版已被顶掉、第 2 版现行；更正的改动逐行给出
    let detail = &api.answer("全厂 GET /submissions/1")["data"];
    assert_eq!(
        detail["versions"],
        json!([
            {"id": 1, "received_at": "2026-11-10T08:40:00.000000+08:00", "record_state": "superseded", "signer": "测试签名", "source": "采集端", "version": 1},
            {"id": 5, "received_at": "2026-11-10T09:10:00.000000+08:00", "record_state": "current", "signer": "测试签名", "source": "采集端", "version": 2},
        ])
    );
    assert_eq!(
        detail["corrections"],
        json!([{"changes": ["主轴：正常 → 异常", "油位：正常 → 正常"], "corrected_at": "2026-12-01T10:00:00.000000+08:00", "corrector": "设备员", "kind": "后台更正", "reason": "笔误"}])
    );

    // 事业部范围（#43）：只授权「重型装配事业部」的令牌只看得到本事业部的设备与记录；别的事业部的记录按「不存在」答 404，
    // 不透露它存在；涉及全厂运维状态的当前告警整个不给（403）。
    assert_eq!(api.column("重型装配 GET /devices", "code"), [json!("201-01"), json!("201-02"), json!("201-03"), json!("201-04")]);
    assert_eq!(api.column(&format!("重型装配 GET /submissions?{range}"), "id"), [json!(4)]);
    assert_eq!(api.answer("重型装配 GET /submissions/1")["error"], json!({"code": "not_found", "message": "记录不存在，或不在本令牌的事业部范围内"}));
    assert_eq!(api.answer("重型装配 GET /alerts/current")["error"]["code"], "scope_denied");
    // 停用的设备默认不列，include_retired=1 才列（101-04 在 11-01 停用）
    assert!(!api.column("全厂 GET /devices", "code").contains(&json!("101-04")));
    assert!(api.column("全厂 GET /devices?include_retired=1", "code").contains(&json!("101-04")));

    // 按时率（业务规格 第 7 条）= 按时 ÷（按时 + 逾期补填 + 漏检），免检不计入。11-10 这天：
    // 精密加工两台各三班，按时 3、漏检 3 → 50%；重型装配一台三班，按时 1、漏检 2 → 33%；全厂按时 4、漏检 5 → 44%。
    let daily = &api.answer(&format!("全厂 GET /reports/daily?date={day}"))["data"];
    let rate = |row: &Value| json!([row["on_time"], row["missing"], row["concluded"], row["on_time_rate_text"]]);
    assert_eq!(rate(&daily["by_division"][0]), json!([3, 3, 6, "50%"]), "精密加工事业部");
    assert_eq!(rate(&daily["by_division"][1]), json!([1, 2, 3, "33%"]), "重型装配事业部");
    assert_eq!(rate(&daily["overall"]), json!([4, 5, 9, "44%"]), "全厂");

    // 异常事件（业务规格 第 4 条）：101-01 的还没恢复，状态「进行中」、持续时长算到此刻（见 normalized）；
    // 101-02 的在 11-12 上午 10 点那条记录恢复正常时关闭，从 11-10 09:00 起共 2940 分钟 =「2 天 1 小时」。
    let events = &api.answer(&format!("全厂 GET /abnormal-events?{range}"))["data"];
    assert_eq!(json!([events[0]["state_text"], events[0]["duration_text"]]), json!(["进行中", "〈算到此刻〉"]));
    assert_eq!(
        json!([events[1]["state_text"], events[1]["opened_at"], events[1]["closed_at"], events[1]["duration_minutes"], events[1]["duration_text"]]),
        json!(["已关闭（点检恢复正常）", "2026-11-10T09:00:00.000000+08:00", "2026-11-12T10:00:00.000000+08:00", 2940, "2 天 1 小时"])
    );

    // 免检申报（业务规格 第 8 条②）：当班申报记「后台申报」，班次过后才报的记「事后补报」并计入事后补报统计——
    // 11-10 所在点检月（10-21 至 11-20）里 101-01 补报 1 次，没到提醒线 3 次。
    let exceptions = format!("全厂 GET /exceptions?{range}");
    assert_eq!(api.column(&exceptions, "source"), [json!("后台申报"), json!("事后补报")]);
    assert_eq!(api.column(&exceptions, "backfilled"), [json!(false), json!(true)]);
    let backfill = &api.answer(&format!("全厂 GET /exceptions/backfill-statistics?date={day}"))["data"];
    assert_eq!(json!([backfill["month_label"], backfill["threshold"]]), json!(["2026-10-21 ~ 2026-11-20", 3]));
    assert_eq!(backfill["by_device"], json!([{"count": 1, "device": {"code": "101-01", "id": 1, "name": "数控车床 CK6140"}, "over_threshold": false}]));

    // 标红（业务规格 第 2 条）：默认只列待复核的；已复核的那条（1 号）要 state=all 或 state=reviewed 才列。新的在前。
    assert_eq!(api.column(&format!("全厂 GET /flags?{range}"), "id"), [7, 6, 5, 4, 3, 2].map(|id| json!(id)));
    assert_eq!(api.column(&format!("全厂 GET /flags?{range}&state=all"), "id"), [7, 6, 5, 4, 3, 2, 1].map(|id| json!(id)));
    assert_eq!(api.column(&format!("全厂 GET /flags?{range}&state=reviewed&device_id={}", a.id), "id"), [json!(1)]);

    // 设备状态区间：与查询日期段有交集的都列——只封存 11-07 一天的、12-10 才开始的闲置、种子里一直封存的
    let periods = api.answer(&format!("全厂 GET {status_periods}"))["data"].as_array().unwrap().clone();
    assert_eq!(
        periods.iter().map(|p| json!([p["device"]["code"], p["status"], p["first_day"], p["last_day"]])).collect::<Vec<_>>(),
        [
            json!(["101-02", "闲置", "2026-12-10", null]),
            json!(["201-01", "封存", "2026-11-07", "2026-11-07"]),
            json!(["201-04", "封存", "2026-01-01", null]),
        ]
    );

    // 通知流（#43）：队列告警、系统内通知、标红合成一条流，按发生时刻先后；事业部令牌只见本事业部的通知与标红，
    // 见不到队列告警和不属于任何事业部的全厂运维通知；state=open 不列已处理的（全厂运维通知那条）。
    let feed = format!("全厂 GET /notifications?{range}");
    assert_eq!(
        api.column(&feed, "source"),
        ["queue", "queue", "notice", "flag", "notice", "flag", "notice", "flag", "flag", "flag", "flag", "flag"].map(|source| json!(source))
    );
    assert_eq!(
        api.column(&format!("重型装配 GET /notifications?{range}"), "title"),
        [json!("重型装配的通知"), json!("201-01 数控车床 CK6150 标红：照片无法识别")]
    );
    assert!(api.column(&feed, "title").contains(&json!("全厂运维通知")));
    assert!(!api.column(&format!("{feed}&state=open"), "title").contains(&json!("全厂运维通知")));
    // 当前告警：队列里失败待重试的任务 2 条
    assert_eq!(api.answer("全厂 GET /alerts/current")["data"]["queue"]["failed"], 2);

    // 通知流游标翻页：每页 2 条，照上一页给的游标往下取，不重不漏、先后不变。带日期段的第一页起，前 12 条与按日期段一次取全的
    // 清单逐条相同；游标本身不带日期上限，接着往后是日期段之后的——冻结漏检那一刻（冻结时刻按真实时钟盖）记下的 20 个漏检班次。
    // 取完以后仍给游标（供对接方轮询），再取是空页。
    let everything = api.column(&feed, "id");
    let mut cursor: Option<String> = None;
    let mut paged: Vec<Value> = Vec::new();
    const MAX_PAGES: usize = 30;
    for page in 1..=MAX_PAGES {
        let (target, shown) = match &cursor {
            Some(c) => (format!("/notifications?after={c}&page_size=2"), format!("/notifications?after=〈上一页给的游标〉&page_size=2 第{page}页")),
            None => (format!("/notifications?{range}&page_size=2"), format!("/notifications?{range}&page_size=2")),
        };
        let body = api.check(&whole, "GET", &target, &shown).1;
        let rows = body["data"].as_array().cloned().unwrap_or_default();
        assert!(rows.len() <= 2, "{shown}");
        paged.extend(rows.iter().map(|row| row["id"].clone()));
        cursor = api.next_cursor.clone();
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(paged[..everything.len()], everything, "前 12 条 = 按日期段一次取全");
    assert_eq!(paged[everything.len()..], (1..=20).map(|n| json!(format!("missed-{n}"))).collect::<Vec<_>>(), "之后是 20 个漏检班次，按编号先后");
    assert!(cursor.is_some(), "取完仍给游标");

    // 鉴权与放行：没带令牌、令牌不对 → 401；令牌没授权这个接口集 → 403；不是 GET → 405
    let (nobody, wrong) = (Caller { who: "无令牌", token: None }, Caller { who: "错令牌", token: Some("eia_wrong".into()) });
    assert_eq!(api.get(&nobody, "/meta").1["error"]["code"], "token_missing");
    assert_eq!(api.get(&wrong, "/meta").1["error"]["code"], "token_invalid");
    assert_eq!(api.get(&reports_only, &format!("/flags?{range}")).1["error"]["code"], "scope_denied");
    assert_eq!(api.get(&scoped, "/alerts/current").1["error"]["code"], "scope_denied");
    assert_eq!(api.check(&whole, "POST", "/meta", "/meta").0, 405);

    // 照片签名链接：明细里给的链接不带令牌就能取到压缩副本（同一链接有效期内可重复取）；
    // 签名被改、照片名不对、签发它的令牌被吊销后都取不到
    let plate_id = api.fx.count("SELECT id FROM submissions WHERE plate_file IS NOT NULL");
    let (photo_token_id, photo_caller) = Caller::issued(&api.fx, "照片", &["records", "photo_links"], None);
    let link = api.plate_link(plate_id, photo_caller.token.as_deref().unwrap());
    let stored = api.fx.client().query_one("SELECT partition, name FROM photo_files", &[]).expect("登记了一张照片");
    let copy = std::fs::read(crate::photos::work_path(&api.fx.config, stored.get::<_, String>(0).as_str(), stored.get::<_, String>(1).as_str())).expect("压缩副本");
    for round in ["第一次取", "有效期内再取"] {
        assert_eq!(api.raw("GET", &link, None), (200, Body::Bytes(copy.clone())), "{round}：给的是压缩副本的字节");
    }
    assert_eq!(api.check(&nobody, "GET", &link.replace("&s=", "&s=0"), "〈照片链接·签名被改〉").0, 403);
    assert_eq!(api.check(&nobody, "GET", &link.replacen("/photos/", "/photos/0", 1), "〈照片链接·没有这张照片〉").0, 403);
    write_tx(&mut api.fx.client(), "吊销", |tx| crate::api_tokens::pg::revoke_token(tx, photo_token_id, "测试", "收尾")).expect("吊销");
    let (status, body) = api.check(&nobody, "GET", &link, "〈照片链接·令牌吊销后〉");
    assert_eq!((status, body["error"]["message"].as_str()), (403, Some("签发该链接的令牌已吊销或过期")));

    // 限流：同一令牌每分钟 60 次，第 61 次起 429
    let (_, limited) = Caller::issued(&api.fx, "限流", &["reports"], None);
    for index in 0..=crate::api_tokens::rate_limit_per_minute() {
        let within = index < crate::api_tokens::rate_limit_per_minute();
        let (status, _) = api.check(&limited, "GET", "/meta", if within { "/meta" } else { "/meta 超过每分钟上限" });
        assert_eq!(status, if within { 200 } else { 429 }, "第 {} 次", index + 1);
    }

    // 审计（#29② 口径）：已鉴权的调用逐条进 api_access_log（方法、路径、查询串、状态码、条数、拒绝原因）；
    // 没带令牌、令牌无效与照片链接无效的调用不逐条记，按 IP×分钟聚合进 api_rejected_agg——上面共 5 次。
    let log: Vec<Value> = api
        .fx
        .client()
        .query("SELECT method, path, query, status, result_count, note FROM api_access_log ORDER BY id", &[])
        .unwrap()
        .iter()
        .map(|row| {
            let (path, query): (String, String) = (row.get(1), row.get(2));
            // 照片链接的查询串（到期与签名）随签发时刻变，不比；通知流查询串里的游标换成说明文字
            let query = if path.contains("/photos/") {
                String::new()
            } else if let Some(rest) = query.strip_prefix("after=").filter(|rest| !rest.starts_with(BAD_CURSOR)) {
                format!("after=〈游标〉{}", rest.find('&').map_or("", |at| &rest[at..]))
            } else {
                query
            };
            json!([row.get::<_, String>(0), masked_photo_name(&path), query, row.get::<_, i64>(3), row.get::<_, Option<i64>>(4), row.get::<_, String>(5)])
        })
        .collect();
    assert!(log.len() > checked);
    let expected_log = api.expected["审计日志"].as_array().expect("期望文件里的审计日志").clone();
    for (index, (actual, expected)) in log.iter().zip(&expected_log).enumerate() {
        assert_eq!(actual, expected, "第 {} 条审计", index + 1);
    }
    assert_eq!(log.len(), expected_log.len(), "审计条数");
    let rejected_hits: i64 = api.fx.client().query_one("SELECT COALESCE(SUM(hits), 0)::BIGINT FROM api_rejected_agg", &[]).unwrap().get(0);
    assert_eq!(rejected_hits, 5, "无令牌 1 次、错令牌 1 次、无效的照片链接 3 次");

    // 期望文件里的每一条都确实发过请求核对过（文件里不留没人对的陈旧条目）
    let listed: BTreeSet<&String> = api.expected["应答"].as_object().expect("期望文件").keys().collect();
    let answered: BTreeSet<&String> = api.answers.keys().collect();
    assert_eq!(answered, listed, "期望文件的条目与实际发过的请求一一对应");
}

#[test]
fn 只读api_多线程同时调用不出错_审计条数等于请求数() {
    let Some(api) = build() else {
        return;
    };
    const THREADS: usize = 8;
    const CALLS: usize = 12;
    let tokens: Vec<String> = (0..THREADS).map(|_| pg_issue(&api.fx, &["reports", "records", "master", "notifications"], None).1).collect();
    let today = scene_now().date_naive();
    let targets = [
        format!("/reports/daily?date={}", today - Duration::days(2)),
        format!("/submissions?from={}&to={today}&versions=all", today - Duration::days(6)),
        "/devices".to_string(),
        format!("/notifications?from={}&to={today}", today - Duration::days(6)),
    ];
    let barrier = std::sync::Barrier::new(THREADS);
    let (config, limiter, db) = (&api.fx.config, &api.limiter, &api.fx.db);
    let statuses: Vec<u16> = std::thread::scope(|scope| {
        let handles: Vec<_> = tokens
            .iter()
            .map(|token| {
                let (barrier, targets) = (&barrier, &targets);
                scope.spawn(move || {
                    barrier.wait();
                    (0..CALLS)
                        .map(|index| read(api::pg::handle(config, limiter, db, request("GET", &targets[index % targets.len()], Some(token)))).0)
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().expect("线程")).collect()
    });
    assert!(statuses.iter().all(|s| *s == 200), "{statuses:?}");
    assert_eq!(api.fx.count("SELECT COUNT(*) FROM api_access_log WHERE status=200") as usize, THREADS * CALLS, "每次调用一条审计");
}
