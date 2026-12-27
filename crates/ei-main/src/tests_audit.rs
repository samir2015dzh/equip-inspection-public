//! #20 三期「审计只追加、导出审计、后台更正与有疑问标记」测试（#11 第 1 条，业务规格 第 5 条，#4 第 2 条，#10 第 2 条）。
//!
//! 时间口径：业务函数（后台更正窗口、封账判定）一律用显式时刻驱动；经页面走的用例按「此刻」推算预期（页面用服务器时刻），
//! 不依赖本机时区。
//!
//! 工单 #74：原先直接在旧 SQLite 版上测业务规则的用例已删，等价用例写在现行版上（`tests_t74/audit.rs`）；本文件留下的用例照旧。

use crate::audit_trail::{EXPORT_ABNORMAL, EXPORT_LABELS, EXPORT_MATRIX};
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, pg_visit};
use axum::http::StatusCode;
use chrono::Duration;
use ei_core::calendar::{factory_now, shift_of};

/// 测试用 CSRF 双提交口令。
const CSRF: &str = "abcdefabcdefabcdef";

#[test]
pub(crate) fn 矩阵_异常清单_标签打印都先记导出审计() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let month = ei_core::calendar::inspection_month_of(factory_now().date_naive()).file_label();
    let exports = [
        (format!("/matrix.xlsx?device_id={}&month={month}", device.id), EXPORT_MATRIX),
        ("/events.xlsx".to_string(), EXPORT_ABNORMAL),
        (format!("/labels.pdf?device_id={}&layout=a4-21", device.id), EXPORT_LABELS),
    ];
    for (path, kind) in exports {
        // 都是后台报表任务（#43 第 5 条、#88 ⑦）：审计在下载那一刻记
        let status = crate::tests_pgweb::pg_report_file(&fx, "it_admin", &path).0;
        assert_eq!(status, StatusCode::OK, "{path}");
        let row = fx
            .client()
            .query_opt("SELECT actor, filename, scope FROM export_audit WHERE kind=$1 ORDER BY id DESC LIMIT 1", &[&kind])
            .expect("查导出审计")
            .unwrap_or_else(|| panic!("{kind} 记了导出审计"));
        let (actor, filename, scope): (String, Option<String>, String) = (row.get(0), row.get(1), row.get(2));
        assert!(actor.contains("it_admin") && filename.is_some_and(|f| !f.is_empty()) && !scope.is_empty(), "{kind}：操作人、文件、范围都留痕");
    }
    assert_eq!(fx.count("SELECT COUNT(*) FROM export_audit"), 3, "每次导出各记一笔");
}

#[test]
pub(crate) fn 操作留痕页只读_管理员与设备部门可看_设备员403() {
    let Some(fx) = pg_fixture() else { return };
    crate::pg::write_tx(&mut fx.client(), "造留痕", |tx| {
        crate::audit_trail::pg::record_export(tx, "导出人甲", EXPORT_MATRIX, "全厂；点检月 测试", 1, "台设备", Some("矩阵.xlsx"))?;
        crate::audit_trail::pg::record_export(tx, "导出人乙", EXPORT_LABELS, "精密加工事业部", 3, "张标签", Some("标签.pdf"))?;
        crate::store::pg::audit(tx, "操作人丙", "发布模板版本", "数控车床 v9")
    })
    .expect("写");
    let (status, page) = pg_visit(&fx, Some("it_admin"), "GET", "/audit", None, None);
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("只追加") && page.contains("矩阵.xlsx") && page.contains("数控车床 v9"));
    assert!(!page.contains("method=\"post\""), "留痕页没有任何修改入口");
    assert_eq!(pg_visit(&fx, Some("dept_lead"), "GET", "/audit", None, None).0, StatusCode::OK, "设备部门可看");
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", "/audit", None, None).0, StatusCode::FORBIDDEN, "事业部设备员无权查看");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/audit?kind={}", urlencode(EXPORT_LABELS)), None, None);
    assert!(page.contains("标签.pdf") && !page.contains("矩阵.xlsx"), "按导出种类筛");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/audit?actor={}", urlencode("导出人甲")), None, None);
    assert!(page.contains("矩阵.xlsx") && !page.contains("标签.pdf"), "按操作人筛");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/audit?q={}", urlencode("数控车床")), None, None);
    assert!(page.contains("数控车床 v9"), "按关键字筛操作留痕");
}

/// 查询串里的中文按 UTF-8 百分号编码。
fn urlencode(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

#[test]
pub(crate) fn 有疑问页面_权限_越权404_列表可筛() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let now = factory_now();
    let (day, shift) = shift_of(&now);
    fx.import(&pg_submission(&fx, &device, "uuid-query-web-0001", day, shift, now, &[]));
    let record: i64 = fx.count("SELECT id FROM submissions");
    let path = format!("/records/{record}/query");
    let form = format!("note={}&csrf_token={CSRF}", urlencode("数值可疑请核实"));
    assert_eq!(pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&form), Some(CSRF)).0, StatusCode::FORBIDDEN, "管理员没有「有疑问」权限");
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "POST", &path, Some(&form), Some(CSRF)).0, StatusCode::NOT_FOUND, "别的事业部设备员 404");
    let (status, body) = pg_visit(&fx, Some("staff_jj"), "POST", &path, Some(&form), Some(CSRF));
    // 先看库里落了（结果页是记录详情页，归 pages.rs）
    assert_eq!(fx.count("SELECT COUNT(*) FROM record_queries"), 1, "疑问已登记");
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("已标记「有疑问」") && body.contains("数值可疑请核实"), "动作结果当场显示");
    let (_, list) = pg_visit(&fx, Some("staff_jj"), "GET", "/records?queried=1", None, None);
    assert!(list.contains(&format!("/records/{record}")) && list.contains("有疑问"), "列表可筛有疑问");
    let query_id = fx.count("SELECT id FROM record_queries");
    let form = format!("resolution={}&csrf_token={CSRF}", urlencode("已核实"));
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", &format!("/queries/{query_id}/resolve"), Some(&form), Some(CSRF));
    assert!(body.contains("疑问已跟进完毕") && body.contains("跟进结论：已核实"));
    // 同一条再跟进一次：条件更新没改到，当场提示已跟进过，不多留痕
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", &format!("/queries/{query_id}/resolve"), Some(&form), Some(CSRF));
    assert!(body.contains("这条疑问已经跟进过了"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='疑问已跟进'"), 1);
    let (_, list) = pg_visit(&fx, Some("staff_jj"), "GET", "/records?queried=1", None, None);
    assert!(!list.contains(&format!("/records/{record}\"")), "跟进完毕后不再列为有疑问");
}

#[test]
pub(crate) fn 后台更正页面_本班内当场提示_跨班可更正_api带更正留痕() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let item = pg_first_item_name(&fx, &device);
    let now = factory_now();
    // 本班内的记录：后台更正当场提示须在采集端扫码自改
    let (day, shift) = shift_of(&now);
    fx.import(&pg_submission(&fx, &device, "uuid-correct-web-0001", day, shift, now, &[&item]));
    let current: i64 = fx.count("SELECT id FROM submissions");
    let form = format!("reason={}&csrf_token={CSRF}", urlencode("核实误填"));
    let (status, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("/records/{current}/correct"), Some(&form), Some(CSRF));
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 1, "本班内不生成新版本");
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("未更正：本班（含班后") && body.contains("内由操作者扫码自改"), "{}", body.chars().take(300).collect::<String>());
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "POST", &format!("/records/{current}/correct"), Some(&form), Some(CSRF)).0, StatusCode::NOT_FOUND);

    // 一天前的记录：已过迟交护栏；按此刻所在点检月是否已封账推算预期（页面用服务器时刻）
    let earlier = now - Duration::days(1);
    let (old_day, old_shift) = shift_of(&earlier);
    let device2 = fx.device("101-02");
    let item2 = pg_first_item_name(&fx, &device2);
    fx.import(&pg_submission(&fx, &device2, "uuid-correct-web-0002", old_day, old_shift, earlier, &[&item2]));
    let old: i64 = fx.count("SELECT id FROM submissions WHERE submission_uuid='uuid-correct-web-0002'");
    let (_, detail) = pg_visit(&fx, Some("staff_jj"), "GET", &format!("/records/{old}"), None, None);
    assert!(detail.contains("后台更正") && detail.contains("有疑问"), "记录详情页有后台更正与有疑问两块");
    let item_id: i64 =
        fx.client().query_one("SELECT item_id FROM submission_items WHERE submission_id=$1 AND item_name=$2", &[&old, &item2]).expect("项").get(0);
    let form = format!("status_{item_id}=normal&reason={}&csrf_token={CSRF}", urlencode("经核实为误填"));
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("/records/{old}/correct"), Some(&form), Some(CSRF));
    if crate::monthly_package::is_month_sealed(old_day, &factory_now()) {
        assert!(body.contains("未更正") && body.contains("期后修订单"), "已封账：提示走期后修订单");
        return;
    }
    assert!(body.contains("已更正：生成了新版本") && body.contains("后台更正 / 期后修订留痕") && body.contains("经核实为误填"), "成功提示与更正历史当场显示");
    let new_id: i64 = fx.count("SELECT submission_id FROM record_corrections");
    // 同一底版再提交一次（页面上点了两次）：底版已被取代，拒绝，不再生成新版本
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("/records/{old}/correct"), Some(&form), Some(CSRF));
    assert!(body.contains("未更正") && body.contains("当前版"), "以旧版为底再更正被拒");
    assert_eq!(fx.count("SELECT COUNT(*) FROM record_corrections"), 1);
    let token = pg_issue(&fx, &["records"]);
    let (status, json) = pg_api_get(&fx, &format!("/submissions/{new_id}"), &token);
    assert_eq!(status, StatusCode::OK);
    let corrections = json["data"]["corrections"].as_array().cloned().unwrap_or_default();
    assert_eq!(corrections.len(), 1, "API corrections 填真实留痕：{json}");
    assert_eq!(corrections[0]["kind"], "后台更正");
    assert!(corrections[0]["changes"][0].as_str().is_some_and(|c| c.contains("异常 → 正常")));
    assert_eq!(json["data"]["timing_name"], "后台更正");
}

/// 在 PostgreSQL 测试库里签发一个全厂令牌，返回明文。
fn pg_issue(fx: &PgFixture, sets: &[&str]) -> String {
    let sets: Vec<String> = sets.iter().map(|s| s.to_string()).collect();
    crate::pg::write_tx(&mut fx.client(), "签发测试令牌", |tx| crate::api_tokens::pg::issue_token(tx, "测试对接系统", None, &sets, 30, "测试"))
        .expect("签发")
        .1
}

/// 带 Bearer 令牌经网页路由调一次只读 API（PostgreSQL 版），返回（状态码, JSON）。同步函数，同 `pg_visit` 的写法。
fn pg_api_get(fx: &PgFixture, path: &str, token: &str) -> (StatusCode, serde_json::Value) {
    use tower::ServiceExt;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("运行时");
    runtime.block_on(async {
        let request = axum::http::Request::builder()
            .method("GET")
            .uri(format!("/api/v1{path}"))
            .header("Authorization", format!("Bearer {token}"))
            .body(axum::body::Body::empty())
            .expect("请求");
        let response = crate::router(fx.state()).oneshot(request).await.expect("应答");
        let status = response.status();
        let text = crate::web::body_text(response).await;
        (status, serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)))
    })
}
