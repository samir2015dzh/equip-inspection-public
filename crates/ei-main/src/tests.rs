//! 主系统（内网）单元与流程测试：摆渡导入、判定引擎、异常事件、免检、名单导入、管理端页面与授权。
//!
//! 每个测试用 `tests_pgweb::pg_fixture` 建一套独立的主系统数据（种子导入样例模板、样例设备名单与演示身份映射），互不影响。
//! 时间一律用厂区时区的显式时刻（ei_core::calendar），不依赖本机时区。
//! 本文件覆盖主系统侧的核心规则断言；端到端链路由 ei-smoke 覆盖。
//!
//! 工单 #74：原先直接在旧 SQLite 版上测业务规则的用例已删，等价用例写在现行版上（`tests_t74/shifts.rs、tests_t74/event_chain.rs、tests_t74/backup.rs`）；本文件留下的用例照旧。

use crate::devices::{self};
use crate::ferry_import::Outcome;
use crate::ledger;
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, pg_visit};
use crate::{events, store};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::Duration;
use ei_core::calendar::{Shift, factory_now, shift_times};
use ei_core::contract::Record;
use std::path::PathBuf;
use tower::ServiceExt;

/// 网关共享口令（测试用）。
pub(crate) const GATEWAY_SECRET: &str = "test-gateway-secret";

pub(crate) fn sample_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../sample")
}

// ---------------------------------------------------------------------------------------------
// 种子与名单导入
// ---------------------------------------------------------------------------------------------

// ---------------------------------------------------------------------------------------------
// 摆渡导入：强幂等、作废令牌拦截
// ---------------------------------------------------------------------------------------------

// ---------------------------------------------------------------------------------------------
// 判定引擎：漏检冻结、迟交改判、免检
// ---------------------------------------------------------------------------------------------

// ---------------------------------------------------------------------------------------------
// 异常事件生命周期（业务规格 第 4 条）
// ---------------------------------------------------------------------------------------------

#[test]
pub(crate) fn 持续时长文字() {
    assert_eq!(events::format_duration(45), "45 分");
    assert_eq!(events::format_duration(200), "3 小时 20 分");
    assert_eq!(events::format_duration(3 * 1440 + 125), "3 天 2 小时");
    assert_eq!(events::format_duration(-5), "0 分");
}

// ---------------------------------------------------------------------------------------------
// 管理端页面与授权
// ---------------------------------------------------------------------------------------------

#[test]
pub(crate) fn 管理员能打开全部一期页面_模板都能渲染() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let now = factory_now();
    let (day, shift) = ei_core::calendar::shift_of(&now);
    let item = pg_first_item_name(&fx, &device);
    fx.import(&pg_submission(&fx, &device, "uuid-pages-0001", day, shift, now, &[&item]));
    let record_id = fx.count("SELECT id FROM submissions");
    let template_id = fx.count("SELECT MIN(id) FROM templates");
    let month = ei_core::calendar::inspection_month_of(day).file_label();
    let pages = [
        "/".to_string(),
        "/identities".into(),
        "/templates".into(),
        format!("/templates/{template_id}/versions"),
        "/devices".into(),
        "/devices?q=101".into(),
        "/devices/new".into(),
        format!("/devices/{}", device.id),
        "/teams".into(),
        "/records".into(),
        format!("/records/{record_id}"),
        "/events".into(),
        "/events?state=open".into(),
        "/flags".into(),
        "/flags?reviewed=1".into(),
        "/missing".into(),
        "/reports?mode=day".into(),
        "/reports?mode=week".into(),
        "/reports?mode=month".into(),
        "/matrix".into(),
        format!("/matrix?device_id={}&month={month}", device.id),
        "/report-jobs".into(),
        "/imports".into(),
        "/held".into(),
        "/queue".into(),
        "/notifications".into(),
        // #19 二期页面
        "/labels".into(),
        format!("/labels?device_id={}", device.id),
        format!("/devices/{}/retire", device.id),
        "/api-tokens".into(),
        "/backup".into(),
    ];
    for page in &pages {
        let (status, body) = pg_visit(&fx, Some("it_admin"), "GET", page, None, None);
        assert_eq!(status, StatusCode::OK, "{page} 应能打开：{}", body.chars().take(300).collect::<String>());
    }
    // 矩阵、标签、异常清单都是后台报表任务（#43 第 5 条、#88 ⑦）：发起跳到任务页，后台做完可下载
    for (path, head) in [
        ("/events.xlsx".to_string(), b"PK".as_slice()),
        (format!("/matrix.xlsx?device_id={}&month={month}", device.id), b"PK".as_slice()),
        (format!("/labels.pdf?device_id={}&layout=a4-21&start_cell=5", device.id), b"%PDF".as_slice()),
    ] {
        let (status, data) = crate::tests_pgweb::pg_report_file(&fx, "it_admin", &path);
        assert!(status == StatusCode::OK && data.starts_with(head), "{path} 经报表任务可下载");
    }
    let (_, events_page) = pg_visit(&fx, Some("it_admin"), "GET", "/events", None, None);
    assert!(events_page.contains("101-01") && events_page.contains("进行中"), "异常事件页列出进行中的事件");
    let (_, detail) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/devices/{}", device.id), None, None);
    assert!(detail.contains(&format!("http://collector.example/f/{}", device.qr_token)), "填表链接不被转义成 &#x2f;");
}

#[test]
pub(crate) fn 管理端认证与授权() {
    let Some(fx) = pg_fixture() else { return };
    assert_eq!(pg_visit(&fx, None, "GET", "/", None, None).0, StatusCode::UNAUTHORIZED, "没有网关身份头");
    let (status, body) = pg_visit(&fx, Some("newcomer"), "GET", "/", None, None);
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("还没有开通"), "已认证但没有映射：只给无权限页");
    assert_eq!(pg_visit(&fx, Some("dept_lead"), "GET", "/identities", None, None).0, StatusCode::FORBIDDEN);
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", "/queue", None, None).0, StatusCode::FORBIDDEN);
    // 事业部隔离：重型装配的设备员看精密加工的设备一律 404（不暴露存在与否）
    let other = fx.device("101-01");
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "GET", &format!("/devices/{}", other.id), None, None).0, StatusCode::NOT_FOUND);
    let (_, list) = pg_visit(&fx, Some("staff_zp"), "GET", "/devices", None, None);
    assert!(list.contains("201-01") && !list.contains("101-01"), "设备员只看本事业部设备");
    let (_, list) = pg_visit(&fx, Some("staff_multi"), "GET", "/devices", None, None);
    assert!(list.contains("201-01") && list.contains("101-01"), "兼管两个事业部的设备员两边都能看");
}

#[test]
pub(crate) fn 表单要过csrf校验_动作结果当场显示() {
    let Some(fx) = pg_fixture() else { return };
    let form = "name=测试班组&division=精密加工事业部&leader=&csrf_token=abcdefabcdefabcdef";
    let (status, _) = pg_visit(&fx, Some("staff_jj"), "POST", "/teams/new", Some(form), None);
    assert_eq!(status, StatusCode::BAD_REQUEST, "没有 CSRF Cookie 的提交被拒");
    let (status, _) = pg_visit(&fx, Some("staff_jj"), "POST", "/teams/new", Some(form), Some("0000000000000000000"));
    assert_eq!(status, StatusCode::BAD_REQUEST, "表单口令与 Cookie 不符被拒");
    let (status, body) = pg_visit(&fx, Some("staff_jj"), "POST", "/teams/new", Some(form), Some("abcdefabcdefabcdef"));
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("已新建班组「测试班组」"), "成功提示在动作所在页面当场呈现");
    // 设备员不能在别的事业部建班组
    let form = "name=越权班组&division=重型装配事业部&csrf_token=abcdefabcdefabcdef";
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", "/teams/new", Some(form), Some("abcdefabcdefabcdef"));
    assert!(body.contains("只能在本账号管辖的事业部"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM teams WHERE name='越权班组'"), 0);
}

/// 操作者在手机上随手填的文字到了管理端一律转义，不会被浏览器当成页面代码执行。
#[test]
pub(crate) fn 操作者填的文字在管理端页面上转义() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let now = factory_now();
    let (day, shift) = ei_core::calendar::shift_of(&now);
    let mut record = pg_submission(&fx, &device, "uuid-escape-0001", day, shift, now, &[]);
    let Record::Submission { data, .. } = &mut record else { panic!("点检记录") };
    data.signer = "<script>alert(1)</script>".into();
    fx.import(&record);
    let record_id = fx.count("SELECT id FROM submissions");
    for page in ["/records".to_string(), format!("/records/{record_id}")] {
        let (status, body) = pg_visit(&fx, Some("it_admin"), "GET", &page, None, None);
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(body.contains("&lt;script&gt;alert(1)&lt;/script&gt;") && !body.contains("<script>alert(1)"), "{page} 应转义签名");
    }
}

#[test]
pub(crate) fn 设备详情页改应检班次只对生效日之后生效() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let today = factory_now().date_naive();
    let cookie = "abcdefabcdefabcdef";
    let yesterday = today - Duration::days(1);
    let form = format!("shift_plan=early&effective_date={yesterday}&csrf_token={cookie}");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("/devices/{}/shift_plan", device.id), Some(&form), Some(cookie));
    assert!(body.contains("生效日不能早于今天"), "不追溯改写已生成的统计（第 9 条）");
    let tomorrow = today + Duration::days(1);
    let form = format!("shift_plan=early&effective_date={tomorrow}&csrf_token={cookie}");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("/devices/{}/shift_plan", device.id), Some(&form), Some(cookie));
    assert!(body.contains(&format!("应检班次自 {tomorrow} 起改为 早班")), "{}", body.chars().take(200).collect::<String>());
    assert_eq!(devices::pg::shift_plan_on(&mut fx.client(), device.id, today).expect("查"), "night,early,mid", "今天仍按原计划");
    assert_eq!(devices::pg::shift_plan_on(&mut fx.client(), device.id, tomorrow).expect("查"), "early");
}

// =============================================================================================
// #19 二期：二维码令牌管理与标签、停用恢复、对外只读 API、备份与恢复
// =============================================================================================

/// 带 Bearer 令牌调一次只读 API（接 PostgreSQL 的夹具），返回（状态码, JSON）。同步函数，用法同 `api_get`
/// （同步的 PostgreSQL 客户端不能在 tokio 运行时线程里用，这里临时起一个运行时发请求，同 `tests_pgweb::pg_visit`）。
pub(crate) fn pg_api_get(fx: &PgFixture, path: &str, token: Option<&str>) -> (StatusCode, serde_json::Value) {
    let mut builder = Request::builder().method("GET").uri(format!("/api/v1{path}"));
    if let Some(token) = token {
        builder = builder.header("Authorization", format!("Bearer {token}"));
    }
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("运行时");
    runtime.block_on(async {
        let response = crate::router(fx.state()).oneshot(builder.body(Body::empty()).expect("请求")).await.expect("应答");
        let status = response.status();
        let text = crate::web::body_text(response).await;
        (status, serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)))
    })
}

/// 经路由发一个原始请求（接 PostgreSQL 的夹具），返回（状态码, 应答头, 应答体字节）。同步函数，做法同 `pg_api_get`
/// （非 GET 请求、照片链接这类不走 `/api/v1` 前缀拼接或要看应答头 / 原始字节的场合用）。
pub(crate) fn pg_api_raw(fx: &PgFixture, request: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("运行时");
    runtime.block_on(async {
        let response = crate::router(fx.state()).oneshot(request).await.expect("应答");
        let status = response.status();
        let headers = response.headers().clone();
        (status, headers, axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("体").to_vec())
    })
}

/// 在 PostgreSQL 测试库里签发一个令牌（直接调业务函数）。divisions 为 None = 全厂。
pub(crate) fn pg_issue(fx: &PgFixture, sets: &[&str], divisions: Option<Vec<&str>>) -> (i64, String) {
    let sets: Vec<String> = sets.iter().map(|s| s.to_string()).collect();
    let divisions: Option<Vec<String>> = divisions.map(|d| d.into_iter().map(String::from).collect());
    crate::pg::write_tx(&mut fx.client(), "签发测试令牌", |tx| crate::api_tokens::pg::issue_token(tx, "测试对接系统", divisions.clone(), &sets, 30, "测试")).expect("签发")
}

/// 精密加工事业部（百分号编码，放进查询串）。
pub(crate) const JJ_ENCODED: &str = "%E7%B2%BE%E5%AF%86%E5%8A%A0%E5%B7%A5%E4%BA%8B%E4%B8%9A%E9%83%A8";

#[test]
pub(crate) fn 标签打印与作废重发页面_越权404_打印留痕() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let cookie = "abcdefabcdefabcdef";
    // 其他事业部设备员：单台补打与指定别的事业部都 404（#6 第 3 条）
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "GET", &format!("/labels.pdf?device_id={}", device.id), None, None).0, StatusCode::NOT_FOUND);
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "GET", &format!("/labels?division={JJ_ENCODED}"), None, None).0, StatusCode::NOT_FOUND);
    let (status, page) = pg_visit(&fx, Some("staff_jj"), "GET", "/labels", None, None);
    assert!(status == StatusCode::OK && page.contains("101-01") && !page.contains("201-01"), "设备员只列本事业部");
    let before = fx.count("SELECT COUNT(*) FROM audit_log WHERE action='打印二维码标签'");
    for layout in ["a4-21", "thermal-60x40"] {
        let (status, pdf) = crate::tests_pgweb::pg_report_file(&fx, "dept_lead", &format!("/labels.pdf?division={JJ_ENCODED}&layout={layout}"));
        assert_eq!(status, StatusCode::OK);
        assert!(pdf.starts_with(b"%PDF"), "版式 {layout} 生成 PDF");
    }
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='打印二维码标签'"), before + 2, "每次打印都记留痕");
    // 作废重发：不选原因被当场拦下；选了原因成功，详情页留痕表显示原因
    let path = format!("/devices/{}/reissue", device.id);
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &path, Some(&format!("reason=&csrf_token={cookie}")), Some(cookie));
    assert!(body.contains("没有保存") && body.contains("请选择作废原因"));
    let form = format!("reason=%E6%A0%87%E7%AD%BE%E6%B1%A1%E6%8D%9F&detail=%E6%B2%B9%E6%B1%A1&csrf_token={cookie}");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &path, Some(&form), Some(cookie));
    assert!(body.contains("旧二维码已作废") && body.contains("标签污损：油污"), "{}", body.chars().take(300).collect::<String>());
    assert_ne!(fx.device("101-01").qr_token, device.qr_token);
}

#[test]
pub(crate) fn 设备停用要二次确认_停用恢复仅管理员() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-03");
    let cookie = "abcdefabcdefabcdef";
    let path = format!("/devices/{}/retire", device.id);
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", &path, None, None).0, StatusCode::OK, "停用确认页");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &path, Some(&format!("reason=x&confirm_code=WRONG&csrf_token={cookie}")), Some(cookie));
    assert!(body.contains("再输一遍设备编号"));
    assert!(fx.device("101-03").retired_at.is_none(), "编号没输对不停用");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &path, Some(&format!("reason=x&confirm_code=101-03&csrf_token={cookie}")), Some(cookie));
    assert!(body.contains("已停用（报废）"), "{}", body.chars().take(300).collect::<String>());
    let restore = format!("/devices/{}/restore", device.id);
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "POST", &restore, Some(&format!("reason=y&csrf_token={cookie}")), Some(cookie)).0, StatusCode::FORBIDDEN);
    let (_, body) = pg_visit(&fx, Some("it_admin"), "POST", &restore, Some(&format!("reason=y&csrf_token={cookie}")), Some(cookie));
    assert!(body.contains("已恢复在用") && body.contains("重新生成了二维码"));
}

#[test]
pub(crate) fn 只读api_鉴权顺序与错误码_调用全量审计() {
    let Some(fx) = pg_fixture() else { return };
    let (status, body) = pg_api_get(&fx, "/reports/daily", None);
    assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::UNAUTHORIZED, Some("token_missing")));
    assert_eq!(pg_api_get(&fx, "/meta", Some("eia_wrong")).1["error"]["code"], "token_invalid");
    let (id, token) = pg_issue(&fx, &["reports", "master"], None);
    assert!(token.starts_with("eia_") && token.len() == 4 + 43);
    let stored = fx.count(&format!("SELECT COUNT(*) FROM api_tokens WHERE token_hash='{}'", crate::api_tokens::token_digest(&token)));
    assert_eq!(stored, 1, "库里只存摘要");
    let (status, body) = pg_api_get(&fx, "/meta", Some(&token));
    assert_eq!(status, StatusCode::OK);
    assert!(body["data"]["token"]["divisions"].is_null(), "全厂令牌");
    assert_eq!(pg_api_get(&fx, "/flags", Some(&token)).1["error"]["code"], "scope_denied", "未授权的接口集 403");
    assert_eq!(pg_api_get(&fx, "/nope", Some(&token)).0, StatusCode::NOT_FOUND);
    assert_eq!(pg_api_get(&fx, "/stats/completion?from=2026-01-01&to=2026-12-31", Some(&token)).1["error"]["code"], "span_too_large");
    assert_eq!(pg_api_get(&fx, "/devices?page_size=999", Some(&token)).1["error"]["code"], "bad_param", "page_size 超上限");
    let (status, body) = pg_api_get(&fx, "/devices?page_size=3", Some(&token));
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["page"]["total"], 8);
    assert_eq!(body["data"].as_array().map(Vec::len), Some(3), "强制分页");
    assert!(!body.to_string().contains(&fx.device("101-01").qr_token), "不对外给二维码令牌");
    let request = Request::builder().method("POST").uri("/api/v1/meta").header("Authorization", format!("Bearer {token}")).body(Body::empty()).expect("请求");
    let (status, headers, _) = pg_api_raw(&fx, request);
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "只读 API 只接受 GET");
    assert_eq!(headers.get("cache-control").and_then(|v| v.to_str().ok()), Some("no-store"));
    // 过期与吊销立即生效
    fx.client().execute("UPDATE api_tokens SET expires_at='2020-01-01T00:00:00.000000+08:00' WHERE id=$1", &[&id]).expect("改过期");
    assert_eq!(pg_api_get(&fx, "/meta", Some(&token)).1["error"]["code"], "token_expired");
    fx.client().execute("UPDATE api_tokens SET expires_at='2099-01-01T00:00:00.000000+08:00' WHERE id=$1", &[&id]).expect("改回");
    crate::pg::write_tx(&mut fx.client(), "吊销测试令牌", |tx| crate::api_tokens::pg::revoke_token(tx, id, "测试", "收尾")).expect("吊销");
    assert_eq!(pg_api_get(&fx, "/meta", Some(&token)).1["error"]["code"], "token_revoked");
    // #29②（项目方 2026-12-14 裁定）：7 次已鉴权调用进 api_access_log 明细，4 次未鉴权/无效/过期/吊销调用按 IP×分钟聚合进 api_rejected_agg
    assert_eq!(fx.count("SELECT COUNT(*) FROM api_access_log"), 7, "已鉴权调用 7 次进明细表");
    assert_eq!(fx.count("SELECT COALESCE(SUM(hits), 0)::BIGINT FROM api_rejected_agg"), 4, "未鉴权/无效/过期/吊销 4 次进拒收聚合表");
    assert_eq!(fx.count("SELECT COALESCE(SUM(hits), 0)::BIGINT FROM api_rejected_agg WHERE error_code='token_missing'"), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action IN ('签发 API 令牌','吊销 API 令牌')"), 2, "签发/吊销写操作留痕");
}

/// 页面报表「合计」行的（按时, 其中提前, 逾期补填, 漏检）。
pub(crate) fn page_totals(page: &str) -> (i64, i64, i64, i64) {
    let pattern = regex::Regex::new(r#"<tr><td>合计</td><td><b>[^<]*</b></td><td>(\d+)</td><td>(\d+)</td><td class="orange">(\d+)</td><td class="red">(\d+)</td>"#).expect("正则");
    let found = pattern.captures(page).expect("页面有合计行");
    (found[1].parse().unwrap(), found[2].parse().unwrap(), found[3].parse().unwrap(), found[4].parse().unwrap())
}

pub(crate) fn api_totals(body: &serde_json::Value) -> (i64, i64, i64, i64) {
    let overall = &body["data"]["overall"];
    let get = |key: &str| overall[key].as_i64().unwrap_or(-1);
    (get("on_time"), get("early"), get("late"), get("missing"))
}

#[test]
pub(crate) fn 只读api_与页面报表同源_三方比对() {
    let Some(fx) = pg_fixture() else { return };
    // 造数：两台设备（两个事业部）往回四天建档，有按时、有漏检、有事后补报
    let now = factory_now();
    let device = fx.backdate(&fx.device("101-01"), 4);
    let other = fx.backdate(&fx.device("201-01"), 4);
    let day = now.date_naive() - Duration::days(2);
    fx.import(&pg_submission(&fx, &device, "uuid-same-source-1", day, Shift::Early, shift_times(day, Shift::Early).starts_at + Duration::minutes(10), &[]));
    fx.import(&pg_submission(&fx, &other, "uuid-same-source-2", day, Shift::Mid, shift_times(day, Shift::Mid).starts_at + Duration::minutes(5), &[]));
    crate::pg::write_tx(&mut fx.client(), "事后补报", |tx| ledger::pg::declare_exception(tx, &device, day, Shift::Mid, "停机", "测试", &now)).expect("事后补报");
    ledger::pg::freeze_missed_shifts(&mut fx.client(), &now).expect("冻结漏检");
    let (_, token) = pg_issue(&fx, &["reports"], None);
    let whole = crate::scope::Scope::whole_factory();
    for (mode, kind) in [("day", "daily"), ("week", "weekly"), ("month", "monthly")] {
        let (_, page) = pg_visit(&fx, Some("dept_lead"), "GET", &format!("/reports?mode={mode}&date={day}"), None, None);
        let (status, body) = pg_api_get(&fx, &format!("/reports/{kind}?date={day}"), Some(&token));
        assert_eq!(status, StatusCode::OK);
        // 第三方：直接调判定引擎的计算
        let (first, last, _) = crate::reporting::report_period(mode, day);
        let mut client = fx.client();
        let devices = crate::reporting::pg::visible_devices(&mut client, &whole).expect("设备");
        let direct = ledger::pg::tally_period(&mut client, devices, first, last, &factory_now()).expect("计算").overall;
        assert_eq!(page_totals(&page), api_totals(&body), "{kind}：页面 = API");
        assert_eq!(api_totals(&body), (direct.on_time, direct.early, direct.late, direct.missing), "{kind}：API = 直接计算");
        assert_eq!(body["data"]["overall"]["exempt_backfilled"].as_i64(), Some(direct.exempt_backfilled));
    }
    let daily = pg_api_get(&fx, &format!("/reports/daily?date={day}"), Some(&token)).1;
    assert!(api_totals(&daily).3 > 0 && api_totals(&daily).0 > 0, "造的数里有按时也有漏检：{daily}");
    // 事业部范围的令牌：只统计范围内设备，与该事业部设备员看页面一致
    let (_, scoped) = pg_issue(&fx, &["reports"], Some(vec!["重型装配事业部"]));
    let (_, page) = pg_visit(&fx, Some("staff_zp"), "GET", &format!("/reports?mode=week&date={day}"), None, None);
    let body = pg_api_get(&fx, &format!("/reports/weekly?date={day}"), Some(&scoped)).1;
    assert_eq!(page_totals(&page), api_totals(&body), "事业部令牌 = 事业部设备员页面");
    // 任意期间完成统计 = 逐日直接计算之和
    let body = pg_api_get(&fx, &format!("/stats/completion?from={}&to={day}", day - Duration::days(1)), Some(&token)).1;
    let mut sum = 0;
    for single in [day - Duration::days(1), day] {
        let mut client = fx.client();
        let devices = crate::reporting::pg::visible_devices(&mut client, &whole).expect("设备");
        sum += ledger::pg::tally_period(&mut client, devices, single, single, &factory_now()).expect("计算").overall.missing;
    }
    assert_eq!(body["data"]["overall"]["missing"].as_i64(), Some(sum));
    assert_eq!(body["page"]["total"], 8, "by_device 分页总数 = 范围内设备数");
}

#[test]
pub(crate) fn 只读api_事业部范围_明细不给照片_签名链接只给压缩副本() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let now = factory_now();
    let (day, shift) = ei_core::calendar::shift_of(&now);
    // 带铭牌照的提交（同 `submission_with_plate`：照片是带 EXIF 的样例 JPEG）
    let mut record = pg_submission(&fx, &device, "uuid-api-photo-01", day, shift, now, &[]);
    if let Record::Submission { data, .. } = &mut record {
        data.plate_photo = Some(ei_core::contract::PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(3, None)));
    }
    assert!(matches!(fx.import(&record), Outcome::Imported(..)));
    let submission_id = fx.count("SELECT id FROM submissions");
    let (_, plain) = pg_issue(&fx, &["records"], None);
    let body = pg_api_get(&fx, &format!("/submissions?from={}&to={day}&versions=all", day - Duration::days(1)), Some(&plain)).1;
    let row = &body["data"][0];
    assert_eq!(row["photos"]["plate"], true, "{body}");
    assert!(row["photos"].get("plate_link").is_none(), "未授权照片链接：不给任何链接");
    // 其他事业部的令牌：取不到这条（404，与不存在不区分）
    let (_, scoped) = pg_issue(&fx, &["records", "master"], Some(vec!["重型装配事业部"]));
    assert_eq!(pg_api_get(&fx, &format!("/submissions/{submission_id}"), Some(&scoped)).0, StatusCode::NOT_FOUND);
    let devices = pg_api_get(&fx, "/devices?page_size=200", Some(&scoped)).1;
    assert!(devices["data"].as_array().expect("列表").iter().all(|d| d["division"] == "重型装配事业部"));
    // 带照片链接：给相对路径；照片还没压缩（照片任务未跑）→ 409，不退回原图
    let (token_id, with_photos) = pg_issue(&fx, &["records", "photo_links"], None);
    let body = pg_api_get(&fx, &format!("/submissions/{submission_id}"), Some(&with_photos)).1;
    let link = body["data"]["photos"]["plate_link"]["path"].as_str().expect("有链接").to_string();
    assert!(link.starts_with("/api/v1/photos/"));
    let open = |path: String| {
        let (status, _, bytes) = pg_api_raw(&fx, Request::builder().uri(path).body(Body::empty()).expect("请求"));
        (status, bytes)
    };
    assert_eq!(open(link.clone()).0, StatusCode::CONFLICT, "压缩副本还在生成：409");
    fx.run_worker(); // 后台一轮（含照片车道）
    let (status, bytes) = open(link.clone());
    assert_eq!(status, StatusCode::OK);
    assert!(bytes.starts_with(&[0xFF, 0xD8]), "给的是 JPEG 压缩副本");
    assert_eq!(open(link.replace("&s=", "&s=0")).0, StatusCode::FORBIDDEN, "签名被改即失效");
    crate::pg::write_tx(&mut fx.client(), "吊销测试令牌", |tx| crate::api_tokens::pg::revoke_token(tx, token_id, "测试", "收尾")).expect("吊销");
    assert_eq!(open(link).0, StatusCode::FORBIDDEN, "签发令牌吊销后链接立即失效");
}

#[test]
pub(crate) fn 通知流_按游标翻页不重不漏() {
    let Some(fx) = pg_fixture() else { return };
    for index in 0..5 {
        let detail = format!("第 {index} 条");
        crate::pg::write_tx(&mut fx.client(), "测试通知", |tx| store::pg::notify(tx, "测试通知", &detail, "", None, Some("精密加工事业部"), None)).expect("通知");
    }
    let device = fx.device("101-01");
    let now = factory_now();
    let (day, shift) = ei_core::calendar::shift_of(&now);
    fx.import(&pg_submission(&fx, &device, "uuid-feed-000001", day, shift, now, &[]));
    let submission_id = fx.count("SELECT id FROM submissions");
    for _ in 0..3 {
        crate::pg::write_tx(&mut fx.client(), "测试标红", |tx| store::pg::add_flag(tx, submission_id, device.id, store::FLAG_EXIF_TIME, "测试标红")).expect("标红");
    }
    let expected = fx.count("SELECT COUNT(*) FROM notifications") + fx.count("SELECT COUNT(*) FROM flags");
    let (_, token) = pg_issue(&fx, &["notifications"], None);
    let mut seen = std::collections::BTreeSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..30 {
        let path = match &cursor {
            Some(c) => format!("/notifications?after={c}&page_size=2&sources=notice,flag"),
            None => format!("/notifications?from={}&to={}&page_size=2&sources=notice,flag", day - Duration::days(1), day + Duration::days(1)),
        };
        let body = pg_api_get(&fx, &path, Some(&token)).1;
        let items = body["data"].as_array().expect("条目").clone();
        for item in &items {
            assert!(seen.insert(item["id"].as_str().expect("编号").to_string()), "不重：{item}");
        }
        cursor = body["page"]["next_cursor"].as_str().map(str::to_string);
        if items.is_empty() || cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen.len() as i64, expected, "不漏：{seen:?}");
    // 当前告警只给全厂令牌
    let (_, scoped) = pg_issue(&fx, &["notifications"], Some(vec!["重型装配事业部"]));
    assert_eq!(pg_api_get(&fx, "/alerts/current", Some(&scoped)).1["error"]["code"], "scope_denied");
    let body = pg_api_get(&fx, "/alerts/current", Some(&token)).1;
    assert!(body["data"]["disk"]["percent"].is_number() && body["data"]["queue"]["waiting"].is_number(), "{body}");
    assert_eq!(pg_api_get(&fx, "/notifications?after=xyz", Some(&token)).1["error"]["code"], "bad_param");
}

#[test]
pub(crate) fn 备份页仅管理员_请求排队防连点_恢复二次确认_恢复期间暂停页面() {
    let Some(fx) = pg_fixture() else { return };
    let cookie = "abcdefabcdefabcdef";
    assert_eq!(pg_visit(&fx, Some("dept_lead"), "GET", "/backup", None, None).0, StatusCode::FORBIDDEN, "设备部门看不到");
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", "/backup", None, None).0, StatusCode::FORBIDDEN);
    let (status, page) = pg_visit(&fx, Some("it_admin"), "GET", "/backup", None, None);
    assert!(status == StatusCode::OK && page.contains("备份服务从未运行过"), "明示备份服务状态");
    let run = Some(format!("csrf_token={cookie}"));
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", "/backup/run", run.as_deref(), Some(cookie));
    assert!(page.contains("已提交「立即备份」"));
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", "/backup/run", run.as_deref(), Some(cookie));
    assert!(page.contains("不用重复点"));
    fx.run_backup_worker();
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", "/backup", None, None);
    assert!(page.contains("备份服务运行中") && page.contains("已完成") && page.contains("生成后自动校验通过"), "{}", page.split("<body").nth(1).unwrap_or("").chars().take(3000).collect::<String>());
    let ops = crate::backup::open_ops(&fx.config).expect("备份操作库");
    let backup_id: String = ops.query_row("SELECT id FROM backup_runs WHERE state='ok'", [], |r| r.get(0)).expect("备份点");
    // 设置：时间改完即生效；不合格式当场拦下
    let bad = format!("enabled=1&frequency=daily&weekday=0&time=25:99&retention_days=30&archive_retention_days=14&backup_dir=&csrf_token={cookie}");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", "/backup/settings", Some(&bad), Some(cookie));
    assert!(page.contains("没有保存") && page.contains("时:分"));
    let good = format!("enabled=1&frequency=weekly&weekday=2&time=03:30&retention_days=20&archive_retention_days=7&backup_dir=&csrf_token={cookie}");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", "/backup/settings", Some(&good), Some(cookie));
    assert!(page.contains("已保存，立即生效") && page.contains("每周 周三 03:30"), "{}", page.chars().take(400).collect::<String>());
    // 恢复：不勾选/编号不对被拦下；对了才登记
    let path = format!("/backup/{backup_id}/restore");
    assert!(pg_visit(&fx, Some("it_admin"), "GET", &path, None, None).1.contains("恢复前系统先把"));
    let wrong = format!("understood=1&confirm_id=wrong&csrf_token={cookie}");
    assert!(pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&wrong), Some(cookie)).1.contains("没有恢复"));
    let right = format!("understood=1&confirm_id={backup_id}&csrf_token={cookie}");
    assert!(pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&right), Some(cookie)).1.contains("已提交「恢复」"));
    // 恢复期间（维护标记在）：其他页面暂停，备份页照常可看进度
    crate::restore::set_maintenance_flag(&fx.config, "正在恢复（测试）").expect("立标记");
    assert_eq!(pg_visit(&fx, Some("it_admin"), "GET", "/", None, None).0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(pg_visit(&fx, Some("it_admin"), "GET", "/backup", None, None).0, StatusCode::OK);
    crate::restore::clear_maintenance_flag(&fx.config);
    fx.run_backup_worker();
    let (state, safety): (String, Option<String>) = ops.query_row("SELECT state, safety_backup_id FROM restore_log", [], |r| Ok((r.get(0)?, r.get(1)?))).expect("留痕");
    assert!(state == "ok" && safety.is_some(), "恢复成功且恢复前自动备份");
}

/// #25 问题①：恢复在主库写回之后失败（需人工处置）时维护态保持，管理员在备份页写明处置情况才解除。
#[test]
pub(crate) fn 恢复需人工处置时维护态保持_管理员写明处置后解除() {
    let Some(fx) = pg_fixture() else { return };
    let cookie = "abcdefabcdefabcdef";
    let ops = crate::backup::open_ops(&fx.config).expect("运维库");
    ops.execute(
        "INSERT INTO restore_log(backup_id, requested_by, started_at, state, db_written, detail) VALUES ('20261213-020000-scheduled','管理员','t','attention',1,'重放失败')",
        [],
    )
    .expect("留痕");
    crate::restore::pg::sync_maintenance_flag(&fx.config, &ops).expect("维护标记");
    let (status, _) = pg_visit(&fx, Some("it_admin"), "GET", "/", None, None);
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "维护态下其他页面暂停"
    );
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", "/backup", None, None);
    assert!(
        page.contains("需人工处置") && page.contains("处置完，解除维护"),
        "备份页给出解除入口"
    );
    let empty = format!("csrf_token={cookie}&note=");
    let (_, page) = pg_visit(
        &fx,
        Some("it_admin"),
        "POST",
        "/backup/restores/1/release",
        Some(&empty),
        Some(cookie),
    );
    assert!(page.contains("没有解除"), "处置说明必填");
    assert!(crate::restore::maintenance_message(&fx.config).is_some());
    let form = format!("csrf_token={cookie}&note=%E5%B7%B2%E9%87%8D%E6%96%B0%E6%81%A2%E5%A4%8D");
    let (_, page) = pg_visit(
        &fx,
        Some("it_admin"),
        "POST",
        "/backup/restores/1/release",
        Some(&form),
        Some(cookie),
    );
    assert!(
        page.contains("服务已恢复") && page.contains("已重新恢复"),
        "{}",
        page.chars().take(800).collect::<String>()
    );
    assert!(crate::restore::maintenance_message(&fx.config).is_none());
    let (status, _) = pg_visit(&fx, Some("it_admin"), "GET", "/", None, None);
    assert_eq!(status, StatusCode::OK);
}
