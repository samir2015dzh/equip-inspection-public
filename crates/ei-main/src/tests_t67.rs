//! 工单 #67 测试：清单服务器分页给总数（不再只取前 300 行）、按归属/设备/日期筛选、处理完停在原来那一页；
//! 首页与批量操作页几百台设备不平铺；左侧分组导航按权限显示；页面体积与元素个数在设计稿的预算内。
//! 都经网关走真实路由，数据用 SQL 直接造（只求行数，不求来历）。

use crate::tests_pgweb::{PgFixture, pg_fixture, pg_visit};
use axum::http::StatusCode;
use ei_core::calendar::factory_now;
use std::io::Write;

const CSRF: &str = "abcdefabcdefabcdef";
/// 比旧的「前 300 行」多，才看得出截断。
const MANY: i64 = 320;
/// 设计稿预算：后台列表页首下（压缩后）不超过 60 KB、元素不超过 4000 个。
const PAGE_GZIP_BUDGET: usize = 60 * 1024;
const PAGE_NODE_BUDGET: usize = 4000;

fn get(fx: &PgFixture, user: &str, path: &str) -> String {
    let (status, body) = pg_visit(fx, Some(user), "GET", path, None, None);
    assert_eq!(status, StatusCode::OK, "{user} {path}：{}", body.chars().take(400).collect::<String>());
    body
}

fn post(fx: &PgFixture, user: &str, path: &str, form: &str) -> (StatusCode, String) {
    pg_visit(fx, Some(user), "POST", path, Some(&format!("{form}&csrf_token={CSRF}")), Some(CSRF))
}

/// 中文放进网址。
fn enc(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// 体积（压缩后）与元素个数在预算内。
fn within_budget(what: &str, page: &str) {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(page.as_bytes()).expect("压缩");
    let size = encoder.finish().expect("压缩").len();
    let nodes = page.match_indices('<').filter(|(at, _)| page[at + 1..].starts_with(|c: char| c.is_ascii_alphabetic())).count();
    assert!(size <= PAGE_GZIP_BUDGET, "{what} 压缩后 {size} 字节，超出 {PAGE_GZIP_BUDGET}");
    assert!(nodes <= PAGE_NODE_BUDGET, "{what} 有 {nodes} 个元素，超出 {PAGE_NODE_BUDGET}");
}

/// 造几百台设备（编号 T0001 起，分到四个事业部、每个事业部两个班组），今天起三班都检。
fn many_devices(fx: &PgFixture, count: i64) {
    fx.exec(&format!(
        "INSERT INTO devices(code, name, division, team, category, template_id, qr_token, created_at) \
         SELECT 'T'||lpad(g::text,4,'0'), '测试机床', (ARRAY['精密加工事业部','重型装配事业部','甲事业部','乙事业部'])[1+g%4], (ARRAY['一班组','二班组'])[1+(g/4)%2], \
         '机床', (SELECT MIN(id) FROM templates), md5('t67-'||g), '2026-01-01T08:00:00+08:00' FROM generate_series(1,{count}) g; \
         INSERT INTO device_shift_plans(device_id, shift_plan, effective_date, changed_by, changed_at) \
         SELECT id, 'night,early,mid', '2026-01-01', '测试', '2026-01-01T08:00:00+08:00' FROM devices WHERE code LIKE 'T%'"
    ));
}

/// 给一台设备造 count 条点检记录（签名带序号，一天一条往回排）。
fn many_records(fx: &PgFixture, code: &str, count: i64) {
    let device = fx.device(code);
    fx.exec(&format!(
        "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, imported_at, source, division, team) \
         SELECT 'uuid-t67-'||g, {id}, to_char(DATE '2026-12-01' - (({count}-g)::int), 'YYYY-MM-DD'), 'early', 1, 'current', '签名'||lpad(g::text,4,'0'), \
         to_char(DATE '2026-12-01' - (({count}-g)::int), 'YYYY-MM-DD')||'T09:00:00+08:00', 'ontime', '2026-12-01T09:00:00+08:00', '采集端', '{division}', '{team}' \
         FROM generate_series(1,{count}) g",
        id = device.id,
        division = device.division,
        team = device.team,
    ));
}

#[test]
fn t67_1_点检记录超过三百条_总数是真的_最后一页看得到最早的() {
    let Some(fx) = pg_fixture() else { return };
    many_records(&fx, "101-01", MANY);
    let first = get(&fx, "it_admin", "/records");
    assert!(first.contains("共 320 条 · 7 页"), "总数按全部数，不是取到的行数");
    assert!(first.contains("签名0320") && first.contains("签名0271") && !first.contains("签名0270"), "一页 50 条，新的在前");
    within_budget("点检记录", &first);
    let last = get(&fx, "it_admin", "/records?page=7");
    assert!(last.contains("签名0001") && last.contains("签名0020") && !last.contains("签名0021"), "旧版第 300 条之后的现在看得到");
    // 页码超出范围落到最后一页，不给空白页
    assert!(get(&fx, "it_admin", "/records?page=99").contains("签名0001"));

    // 按日期、归属、设备筛选，翻页带着筛选
    let ranged = get(&fx, "it_admin", "/records?from=2026-08-01&to=2026-11-30&q=101-01");
    assert!(ranged.contains("共 122 条 · 3 页"), "8 月 1 日到 11 月 30 日共 122 天");
    assert!(ranged.contains("from=2026-08-01&amp;to=2026-11-30&amp;q=101-01&amp;page=2#list"), "翻页不丢筛选");
    let one_day = get(&fx, "it_admin", "/records?date=2026-12-01");
    assert!(one_day.contains("签名0320") && one_day.contains("共 1 条"), "原来的单日链接照旧能用");
    let unit = enc("精密加工事业部");
    assert!(get(&fx, "it_admin", &format!("/records?unit={unit}")).contains("共 320 条"));
    assert!(get(&fx, "it_admin", &format!("/records?unit={}", enc("重型装配事业部"))).contains("共 0 条"));
    // 事业部设备员改网址也看不到别的事业部
    assert!(get(&fx, "staff_zp", &format!("/records?unit={unit}")).contains("共 0 条"));
}

#[test]
fn t67_1_标红各档条数按全部数_翻页后批量复核停在原页() {
    let Some(fx) = pg_fixture() else { return };
    many_records(&fx, "101-01", MANY);
    fx.exec(
        "DELETE FROM flags; INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk) \
         SELECT id, device_id, '照片拍摄时间异常', '说明'||signer, received_at, 'medium' FROM submissions WHERE submission_uuid LIKE 'uuid-t67-%'",
    );
    let page = get(&fx, "dept_lead", "/flags");
    assert!(page.contains("中危 320 条") && page.contains("中危 · 照片拍摄时间异常 · 320 条"), "旧版只数取到的 300 条");
    assert!(page.contains("（本页 100 条）") && page.contains("共 320 条 · 4 页"));
    within_budget("标红待复核", &page);
    let third = get(&fx, "dept_lead", "/flags?page=3");
    assert!(third.contains(r#"action="/flags/batch-review?page=3""#), "表单地址带着页码");
    let ids: Vec<i64> = fx.client().query("SELECT id FROM flags ORDER BY created_at DESC, id DESC OFFSET 200 LIMIT 2", &[]).expect("标红").iter().map(|r| r.get(0)).collect();
    let form = format!("flag_ids={}&flag_ids={}&conclusion=现场误报&note=&show=pending", ids[0], ids[1]);
    let (_, body) = post(&fx, "dept_lead", "/flags/batch-review?page=3", &form);
    assert!(body.contains("已复核闭环 2 条") || body.contains("已终核闭环 2 条"), "{}", body.chars().take(500).collect::<String>());
    assert!(body.contains(r#"<b aria-current="page">3</b>"#) && body.contains("中危 318 条"), "处理完仍在第 3 页");
    // 按天筛选
    assert!(get(&fx, "dept_lead", "/flags?from=2026-12-01&to=2026-12-01").contains("中危 1 条"));
}

#[test]
fn t67_1_漏检与免检各自分页_选日期能查更早的() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let today = factory_now().date_naive();
    fx.exec(&format!(
        "INSERT INTO missed_shift_verdicts(device_id, biz_date, shift_key, frozen_at, division, team, state) \
         SELECT {id}, to_char(DATE '{today}' - g, 'YYYY-MM-DD'), s, '2026-01-01T00:00:00+08:00', '{div}', '{team}', 'missing' FROM generate_series(1,120) g, unnest(ARRAY['night','early','mid']) s; \
         INSERT INTO shift_exceptions(device_id, biz_date, shift_key, reason, declarer, declared_at, source, division, team) \
         SELECT {id}, to_char(DATE '{today}' - g, 'YYYY-MM-DD'), 'mid', '停机维修', '张三', '2026-01-01T00:00:00+08:00', '后台申报', '{div}', '{team}' FROM generate_series(1,120) g",
        id = device.id,
        div = device.division,
        team = device.team,
    ));
    let page = get(&fx, "it_admin", "/missing");
    assert!(page.contains("漏检名单 93") && page.contains("免检申报 31"), "默认近 31 天");
    let from = today - chrono::Duration::days(200);
    let all = get(&fx, "it_admin", &format!("/missing?from={from}&vpage=8&xpage=3"));
    assert!(all.contains("漏检名单 360") && all.contains("免检申报 120"), "选了日期就按选的查，超过 300 行也数得全");
    assert_eq!(all.matches(r#"<b aria-current="page">8</b>"#).count(), 1, "漏检在第 8 页");
    assert_eq!(all.matches(r#"<b aria-current="page">3</b>"#).count(), 1, "免检在第 3 页，互不影响");
    assert!(get(&fx, "it_admin", &format!("/missing?from={from}&q=201-01")).contains("漏检名单 0"));
}

#[test]
fn t67_1_异常事件分页_存单号等动作带着筛选与页码_导出沿用归属筛选() {
    let Some(fx) = pg_fixture() else { return };
    many_records(&fx, "101-01", MANY);
    fx.exec(
        "INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, opened_submission_id, last_seen_at, state, division, team) \
         SELECT device_id, (SELECT MIN(id) FROM template_items), '项'||signer, received_at, id, received_at, 'open', division, team FROM submissions WHERE submission_uuid LIKE 'uuid-t67-%'",
    );
    let page = get(&fx, "staff_jj", "/events?erp=empty&page=2");
    assert!(page.contains("共 320 条 · 7 页") && page.contains("共 320 条（筛选：未填 ERP 单号）"));
    assert!(page.contains("/erp?erp=empty&amp;page=2") && page.contains("/close?erp=empty&amp;page=2"));
    within_budget("异常事件", &page);
    let id = fx.count("SELECT id FROM abnormal_events ORDER BY opened_at DESC, id DESC OFFSET 60 LIMIT 1");
    // 用争议保留验（造的事件没有对应的逐项结果，确认恢复会触发事件链重算、把它们都撤掉）
    let (_, body) = post(&fx, "staff_jj", &format!("/events/{id}/dispute?erp=empty&page=2"), "hold=1&note=要对质");
    assert!(body.contains("已标争议保留") && body.contains(r#"<b aria-current="page">2</b>"#) && body.contains("争议保留中"), "处理完仍在第 2 页，看得到刚处理的那条");
    let other = enc("重型装配事业部");
    assert!(get(&fx, "it_admin", &format!("/events?unit={other}")).contains("共 0 条"));
    let narrowed = get(&fx, "it_admin", "/events?q=101-01&state=open");
    assert!(narrowed.contains(r#"href="/events.xlsx?state=open&amp;q=101-01""#), "导出沿用设备筛选");
    let (status, _) = crate::tests_pgweb::pg_report_file(&fx, "it_admin", &format!("/events.xlsx?unit={other}"));
    assert_eq!(status, StatusCode::OK);
    let row = fx.client().query_one("SELECT scope, row_count FROM export_audit ORDER BY id DESC LIMIT 1", &[]).expect("导出审计");
    let (scope, rows): (String, i64) = (row.get(0), row.get(1));
    assert!(scope.contains("重型装配事业部") && rows == 0, "导出条数与审计范围都按筛选：{scope} {rows}");
}

#[test]
fn t67_1_通知留痕摆渡流水都能翻到底() {
    let Some(fx) = pg_fixture() else { return };
    fx.exec(
        "INSERT INTO notifications(kind, title, body, division, created_at, dedupe_key) SELECT '测试', '通知'||lpad(g::text,4,'0'), '', '', '2026-12-01T09:00:00+08:00', 't67-'||g FROM generate_series(1,320) g; \
         INSERT INTO audit_log(ts, actor, action, detail) SELECT '2026-12-01T09:00:00+08:00', '甲', '翻页测试', '第'||lpad(g::text,4,'0')||'条' FROM generate_series(1,320) g; \
         INSERT INTO ferry_imports(filename, kind, result, detail, imported_at) SELECT 'pkg-'||g, 'data', CASE WHEN g%4=0 THEN '导入' ELSE '心跳' END, '', '2026-12-01T09:00:00+08:00' FROM generate_series(1,320) g",
    );
    let page = get(&fx, "it_admin", "/notifications?page=7");
    assert!(page.contains("共 320 条 · 7 页") && page.contains("通知0001"));
    let (_, body) = {
        let id = fx.count("SELECT id FROM notifications WHERE title='通知0001'");
        post(&fx, "dept_lead", &format!("/notifications/{id}/handle?page=7"), "note=看过")
    };
    assert!(body.contains("已标记处理") && body.contains(r#"<b aria-current="page">7</b>"#));
    assert!(get(&fx, "it_admin", "/notifications?state=open").contains("共 319 条"));
    let audit = get(&fx, "it_admin", &format!("/audit?q={}&page=7", enc("翻页测试")));
    assert!(audit.contains("共 320 条 · 7 页") && audit.contains("第0001条"));
    let imports = get(&fx, "it_admin", "/imports");
    assert!(imports.contains("共 80 条") && !imports.contains("<td>pkg-1</td>"), "默认只看数据包，几分钟一次的心跳不刷屏");
    assert!(get(&fx, "it_admin", "/imports?beats=1").contains("共 320 条"));
}

#[test]
fn t67_2_四百台设备首页不平铺_按事业部汇总_只列要处理的() {
    let Some(fx) = pg_fixture() else { return };
    many_devices(&fx, 400);
    let page = get(&fx, "dept_lead", "/?shift=night");
    within_budget("首页", &page);
    for division in ["精密加工事业部", "重型装配事业部", "甲事业部", "乙事业部"] {
        assert!(page.contains(&format!("<b>{division}</b>")), "{division} 有一条汇总");
    }
    assert!(page.matches("class=\"mc ").count() >= 400, "方阵一台一格");
    let listed = page.split("id=\"board-list\"").nth(1).expect("清单").matches("<tr><td><a href=\"/devices/").count();
    assert!(listed <= 5, "清单一页最多 5 台：{listed}");
    // 提醒里只点名头几台，其余给总数和去处
    let names = page.split("id=\"shift-reminders\"").nth(1).and_then(|rest| rest.split("id=\"ferry-status\"").next()).unwrap_or_default().matches("<a href=\"/devices/").count();
    assert!(names <= 20, "本班、上一班各最多点名 10 台：{names}");
    // 只看一个事业部、按编号搜、看全部
    let one = get(&fx, "dept_lead", &format!("/?shift=night&division={}&state=all&q=T0002", enc("甲事业部")));
    assert!(one.contains("现在只看甲事业部") && one.contains(">T0002</a>") && one.contains("共 1 台"));
    assert!(one.matches("class=\"mc ").count() < 150, "方阵只画这个事业部的");
    // 设备员改网址看别的事业部：什么都没有
    let other = get(&fx, "staff_jj", &format!("/?division={}&state=all", enc("甲事业部")));
    assert!(!other.contains(">T0002</a>") && other.contains("共 0 台"));
    // 设备名单分页、按班组筛
    let devices = get(&fx, "dept_lead", &format!("/devices?unit={}", enc("甲事业部|一班组")));
    assert!(devices.contains("共 50 台 · 1 页") && devices.contains(r#"selected>甲事业部 · 一班组"#));
    let devices = get(&fx, "dept_lead", "/devices?page=9");
    assert!(devices.contains("共 408 台 · 9 页"));
    within_budget("设备名单", &devices);
}

#[test]
fn t67_2_批量页按事业部收起勾选_单台手填编号_填错绝不当成整批() {
    let Some(fx) = pg_fixture() else { return };
    many_devices(&fx, 400);
    for path in ["/exemption-batches", "/exemption-batches?tab=declare", "/exemption-batches?tab=backfill", "/matrix"] {
        within_budget(path, &get(&fx, "dept_lead", path));
    }
    within_budget("/devices/batch", &get(&fx, "it_admin", "/devices/batch"));
    let page = get(&fx, "dept_lead", "/exemption-batches");
    assert!(page.contains("甲事业部（100 台") && page.contains("name=\"device_ids\"") && !page.contains("id=\"backfill\""), "三个分区分开打开");
    // 后台申报没成功：勾选留着、停在申报那一栏；成功后清空
    let id = fx.device("T0002").id;
    let day = factory_now().date_naive() + chrono::Duration::days(2);
    let form = format!("device_ids={id}&first_day={day}&last_day={day}&shifts=mid&reason=其他&detail=");
    let (_, body) = post(&fx, "dept_lead", "/exemption-batches/declare", &form);
    assert!(body.contains("id=\"declare\"") && body.contains(&format!("value=\"{id}\" checked")), "{}", body.chars().take(400).collect::<String>());
    let (_, body) = post(&fx, "dept_lead", "/exemption-batches/declare", &form.replace("detail=", "detail=检修"));
    assert!(body.contains("已申报 1 个") && !body.contains(&format!("value=\"{id}\" checked")));

    // 建一个两台的批次，提前终止时手填编号
    let other = fx.device("T0006").id;
    let batch = format!("scope_kind=devices&scope_value=&first_date={day}&first_shift=night&last_date={day}&last_shift=early&reason=停机维修&detail=&device_ids={id}&device_ids={other}");
    let (_, body) = post(&fx, "dept_lead", "/exemption-batches", &format!("{batch}&confirmed=2x2"));
    assert!(body.contains("批次 1 已生效"), "{}", body.chars().take(600).collect::<String>());
    let live = || fx.count("SELECT COUNT(*) FROM shift_exceptions WHERE batch_id=1 AND revoked_at IS NULL");
    assert_eq!(live(), 4);
    let terminate = |device: &str| post(&fx, "dept_lead", "/exemption-batches/1/terminate", &format!("device={device}&from_date={day}&from_shift=night&note=复工")).1;
    assert!(terminate("T9999").contains("批次 1 里没有设备「T9999」"));
    assert_eq!(live(), 4, "编号填错：一条都不撤，更不能当成整批");
    assert!(terminate("T0002 测试机床").contains("（单台）"));
    assert_eq!(live(), 2);
    assert!(terminate("").contains("（整批）"));
    assert_eq!(live(), 0);

    // 事后补报、矩阵：编号或名称对得上唯一一台才算
    let (_, body) = post(&fx, "dept_lead", "/exemption-batches/backfill", &format!("device=测试机床&biz_date={day}&shifts=mid&reason=停机维修&detail="));
    assert!(body.contains("对得上不止一台设备") && body.contains("id=\"backfill\""));
    assert!(get(&fx, "dept_lead", "/matrix?device=T0002").contains("<b>T0002 测试机床</b>"));
    assert!(get(&fx, "dept_lead", "/matrix?device=nothing").contains("没有找到设备「nothing」"));
    assert!(get(&fx, "staff_jj", "/matrix?device=T0002").contains("没有找到设备「T0002」"), "设备员选不到别的事业部的设备");
}

#[test]
fn t67_3_左侧分组导航_按权限显示_标出当前页_样式单独缓存() {
    let Some(fx) = pg_fixture() else { return };
    let admin = get(&fx, "it_admin", "/events?state=open");
    for group in ["看板", "点检与异常", "计划", "设备与模板", "系统"] {
        assert!(admin.contains(&format!("<h4>{group}</h4>")), "导航分组 {group}");
    }
    assert!(admin.contains(r#"<a href="/events" class="on" aria-current="page""#) && admin.matches("class=\"on\" aria-current=\"page\"").count() == 1);
    let device = fx.device("101-01").id;
    assert!(get(&fx, "it_admin", &format!("/devices/{device}")).contains(r#"<a href="/devices" class="on""#), "详情页归到所属入口");
    let staff = get(&fx, "staff_jj", "/");
    assert!(staff.contains(r#"href="/exemption-batches""#) && !staff.contains(r#"href="/identities""#) && !staff.contains(r#"href="/backup""#));
    assert!(staff.contains(r#"<label class="menu" for="nav">"#) && !staff.contains("<style>"), "手机菜单按钮在；样式不在页面里重复传");
    // 静态文件不用登录、能长期缓存；页面引用的网址带指纹
    let css = admin.split("rel=\"stylesheet\" href=\"").nth(1).and_then(|rest| rest.split('"').next()).expect("样式网址");
    let runtime = tokio::runtime::Runtime::new().expect("运行时");
    let state = fx.state();
    let response = runtime.block_on(async {
        use tower::ServiceExt;
        crate::web::router(state).oneshot(axum::http::Request::get(css).header("accept-encoding", "gzip").body(axum::body::Body::empty()).unwrap()).await.unwrap()
    });
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "public, max-age=31536000, immutable");
    assert_eq!(response.headers()["content-encoding"], "gzip");
    drop(fx);
}
