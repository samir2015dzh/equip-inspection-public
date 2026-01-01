//! #20 三期「模板导入可视化核对草稿与删项处置」测试（#10 第 1、3、4、6 条与 #10 待裁定项裁定第 2、3、4 条）。
//!
//! 覆盖：上传只成草稿、核对页逐字段编辑、手机预览数据、发布新版本与稳定编号（同名/改名沿用）、核对期间他人发布则拒绝、
//! 删项护栏三种处置（确认恢复后可发布、迁移接续、因删项行政关闭的通知与留痕）、必填默认口径、矩阵并集灰显与导出同口径。
//! 时间一律用厂区时区的显式时刻（相对 factory_now 的日期 + 班次时刻），不依赖本机时区。

use crate::template_drafts::{self as drafts, DraftItem, KIND_NUMERIC_RANGE, PublishOutcome};
use crate::pg::write_tx;
use crate::tests::{Fixture, fixture, submission};
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, pg_visit};
use crate::{events, reporting, templates_store};
use axum::http::StatusCode;
use chrono::Duration;
use ei_core::calendar::{Shift, factory_now, inspection_month_of, moment_text, shift_times};
use ei_core::item_rules::FillKind;

/// 测试用 CSRF 口令（Cookie 与表单同值）。
const CSRF: &str = "abcdefabcdefabcdef";

/// 表单值百分号编码（点检项名称里可能有 + & = 等字符）。
fn enc(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// 造一份模板 Excel：表头可选带「必填」列。
fn template_xlsx(with_required_column: bool, rows: &[[&str; 5]]) -> Vec<u8> {
    let mut workbook = rust_xlsxwriter::Workbook::new();
    let sheet = workbook.add_worksheet();
    sheet.write_string(0, 0, "测试设备日常点检表").expect("写");
    let mut header = vec!["点检部位", "点检项目", "点检标准", "正常范围"];
    if with_required_column {
        header.push("必填");
    }
    for (c, h) in header.iter().enumerate() {
        sheet.write_string(1, c as u16, *h).expect("写");
    }
    for (r, row) in rows.iter().enumerate() {
        for (c, v) in row.iter().take(header.len()).enumerate() {
            sheet.write_string(r as u32 + 2, c as u16, *v).expect("写");
        }
    }
    workbook.save_to_buffer().expect("保存")
}

fn sample_template_id(fx: &Fixture) -> i64 {
    fx.device("101-01").template_id.expect("样例设备绑定了样例模板")
}

fn version_count(fx: &Fixture, template_id: i64) -> i64 {
    fx.count(&format!("SELECT COUNT(*) FROM template_versions WHERE template_id={template_id}"))
}

/// 把草稿逐项内容拼成核对页表单（模拟管理员在页面上原样提交）。
fn draft_form(action: &str, items: &[DraftItem]) -> String {
    let mut fields = vec![format!("csrf_token={CSRF}"), format!("action={action}"), format!("row_count={}", items.len())];
    for (index, item) in items.iter().enumerate() {
        let p = format!("r{index}_");
        fields.push(format!("{p}order={}", index + 1));
        fields.push(format!("{p}item_id={}", item.item_id.map(|id| id.to_string()).unwrap_or_default()));
        for (key, value) in [
            ("part", &item.part),
            ("name", &item.name),
            ("standard", &item.standard),
            ("method", &item.method),
            ("fill_kind", &item.fill_kind),
            ("range_low", &item.range_low),
            ("range_high", &item.range_high),
            ("range_unit", &item.range_unit),
            ("range_source", &item.range_source),
        ] {
            fields.push(format!("{p}{key}={}", enc(value)));
        }
        for (key, on) in [
            ("low_inclusive", item.low_inclusive),
            ("high_inclusive", item.high_inclusive),
            ("required", item.required),
            ("safety_critical", item.safety_critical),
        ] {
            if on {
                fields.push(format!("{p}{key}=1"));
            }
        }
    }
    fields.join("&")
}

fn new_draft_from_current(fx: &Fixture, template_id: i64) -> i64 {
    drafts::draft_from_current(&fx.connection, template_id, "测试管理员").expect("库").expect("起草")
}

fn publish(fx: &Fixture, draft_id: i64) -> PublishOutcome {
    drafts::publish_draft(&fx.connection, draft_id, "测试管理员").expect("库")
}

// ---- PostgreSQL 夹具版小工具（网页用例用）----

fn pg_sample_template_id(fx: &PgFixture) -> i64 {
    fx.device("101-01").template_id.expect("样例设备绑定了样例模板")
}

fn pg_version_count(fx: &PgFixture, template_id: i64) -> i64 {
    fx.count(&format!("SELECT COUNT(*) FROM template_versions WHERE template_id={template_id}"))
}

fn pg_new_draft_from_current(fx: &PgFixture, template_id: i64) -> i64 {
    write_tx(&mut fx.client(), "起草", |tx| drafts::pg::draft_from_current(tx, template_id, "测试管理员")).expect("库").expect("起草")
}

fn pg_load_draft(fx: &PgFixture, draft_id: i64) -> drafts::Draft {
    drafts::pg::load_draft(&mut fx.client(), draft_id).expect("库").expect("草稿")
}

fn pg_publish(fx: &PgFixture, draft_id: i64) -> PublishOutcome {
    write_tx(&mut fx.client(), "发布", |tx| drafts::pg::publish_draft(tx, draft_id, "测试管理员")).expect("库")
}

/// 同 [`abnormal_on`]（PostgreSQL 夹具版）。
fn pg_abnormal_on(fx: &PgFixture, uuid: &str, day: chrono::NaiveDate, shift: Shift, items: &[&str]) {
    let device = fx.device("101-01");
    let at = shift_times(day, shift).starts_at + Duration::minutes(30);
    fx.import(&pg_submission(fx, &device, uuid, day, shift, at, items));
}

fn pg_open_event_on(fx: &PgFixture, item_name: &str) -> i64 {
    fx.client().query_one("SELECT id FROM abnormal_events WHERE item_name=$1 AND state='open'", &[&item_name]).expect("该项有未关闭事件").get(0)
}

/// 同 [`draft_removing`]（PostgreSQL 夹具版）。
fn pg_draft_removing(fx: &PgFixture, template_id: i64, item_name: &str) -> i64 {
    let draft_id = pg_new_draft_from_current(fx, template_id);
    let mut items = pg_load_draft(fx, draft_id).items;
    items.retain(|i| i.name != item_name);
    write_tx(&mut fx.client(), "保存草稿", |tx| drafts::pg::save_draft_items(tx, draft_id, &items, "测试管理员")).expect("保存");
    draft_id
}

#[test]
fn 上传只成草稿_不生成新版本_同名项沿用原编号() {
    let fx = fixture();
    let template_id = sample_template_id(&fx);
    let before = version_count(&fx, template_id);
    let sample = std::fs::read(crate::tests::sample_dir().join("样例点检表模板-数控机床.xlsx")).expect("样例模板");
    let (draft_id, name, count) = drafts::draft_from_excel(&fx.connection, &sample, "样例点检表模板-数控机床.xlsx", "测试管理员").expect("库").expect("解析");
    assert_eq!(version_count(&fx, template_id), before, "上传只生成草稿，不立即发布（#10 第 6 条）");
    let draft = drafts::load_draft(&fx.connection, draft_id).expect("库").expect("草稿");
    assert_eq!(draft.template_id, Some(template_id), "同名模板：草稿挂到已有模板上");
    assert_eq!(draft.items.len(), count);
    let current = templates_store::current_items(&fx.connection, template_id).expect("库").expect("现行");
    assert!(draft.items.iter().all(|i| i.item_id == current.iter().find(|c| c.name == i.name).map(|c| c.id)), "同名项沿用原编号（核对页显示「沿用」）");
    assert!(drafts::open_drafts(&fx.connection).expect("库").iter().any(|d| d.id == draft_id && d.template_name == name), "模板清单列出待核对草稿");
    // 坏文件当场报解析失败，不生成草稿
    let problem = drafts::draft_from_excel(&fx.connection, b"not excel", "x.xlsx", "测试管理员").expect("库").expect_err("解析失败");
    assert!(problem.0.contains("Excel"));
}

#[test]
fn 必填默认口径_无必填列一律不必填_数值项也不默认必填_有列按文件() {
    // #10 待裁定项裁定第 4 条
    let fx = fixture();
    let rows = [["主轴", "主轴温度", "温升正常", "20–60 ℃", "是"], ["外观", "外观清洁", "无油污", "", "是"], ["记录", "运行备注", "如实记录", "", ""]];
    let bytes = template_xlsx(false, &rows);
    let (draft_id, _, _) = drafts::draft_from_excel(&fx.connection, &bytes, "无必填列.xlsx", "测试管理员").expect("库").expect("解析");
    let draft = drafts::load_draft(&fx.connection, draft_id).expect("库").expect("草稿");
    assert_eq!(draft.items[0].fill_kind, KIND_NUMERIC_RANGE, "能解析出范围的判数值带范围项");
    assert!(draft.items.iter().all(|i| !i.required), "Excel 无必填列：一律不必填，数值项同样不默认必填");
    let bytes = template_xlsx(true, &rows);
    let (draft_id, _, _) = drafts::draft_from_excel(&fx.connection, &bytes, "有必填列.xlsx", "测试管理员").expect("库").expect("解析");
    let draft = drafts::load_draft(&fx.connection, draft_id).expect("库").expect("草稿");
    assert!(draft.items[0].required && draft.items[1].required && !draft.items[2].required, "模板文件自带必填列时按文件");
    // 发布时打勾项的「必填」无意义，一律存为不必填（打勾项的正常/异常开关本身就必选）
    let PublishOutcome::Published { template_id, .. } = publish(&fx, draft_id) else { panic!("新模板应能发布") };
    let items = templates_store::current_items(&fx.connection, template_id).expect("库").expect("现行");
    assert!(items[0].required && !items[1].required, "数值项按勾定必填；打勾项存为不必填");
    assert_eq!(templates_store::current_version(&fx.connection, template_id).expect("库"), Some(1), "新模板发布为 v1");
}

#[test]
fn 核对页逐项编辑各字段_发布生成新版本_同名与改名沿用稳定编号() {
    let Some(fx) = pg_fixture() else { return };
    let template_id = pg_sample_template_id(&fx);
    let draft_id = pg_new_draft_from_current(&fx, template_id);
    let draft = pg_load_draft(&fx, draft_id);
    let original = draft.items.clone();
    assert!(original.len() >= 4, "样例模板至少 4 项");
    let mut items = original.clone();
    // 改名 + 改部位 + 改成数值带范围（左开右闭、单位）+ 必填 + 关键安全项
    let renamed_id = items[0].item_id;
    items[0].name = "主轴运转声音（改名）".into();
    items[0].part = "主轴部位".into();
    items[0].fill_kind = KIND_NUMERIC_RANGE.into();
    items[0].range_low = "0.4".into();
    items[0].range_high = "0.6".into();
    items[0].low_inclusive = false;
    items[0].high_inclusive = true;
    items[0].range_unit = "MPa".into();
    items[0].required = true;
    items[0].safety_critical = true;
    // 删一项（无未关闭事件）
    let deleted = items.remove(1);
    // 文字项
    items[1].fill_kind = "text".into();
    // 排序：把最后一项挪到最前
    let last = items.pop().expect("有末项");
    items.insert(0, last.clone());
    // 加一行新增项
    items.push(DraftItem { name: "新增检查项".into(), part: "外观".into(), fill_kind: "check".into(), low_inclusive: true, high_inclusive: true, ..Default::default() });
    let path = format!("/templates/drafts/{draft_id}");
    // 先「保存」：不发布，页面当场提示，采集端仍用现行版本
    let (status, body) = pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&draft_form("save", &items)), Some(CSRF));
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("已保存核对修改"), "保存结果当场提示");
    assert_eq!(pg_version_count(&fx, template_id), 1, "保存不发布");
    let saved = pg_load_draft(&fx, draft_id);
    assert_eq!(saved.items, items, "保存后草稿逐项内容与页面提交一致（含删行、加行、排序）");
    // 再「发布」：生成 v2，跳历史版本页
    let (status, body) = pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&draft_form("publish", &items)), Some(CSRF));
    // 先看库里落了（结果页是历史版本页，归 pages.rs）
    assert_eq!(pg_version_count(&fx, template_id), 2, "发布生成 v2");
    assert_eq!(status, StatusCode::OK, "{}", body.chars().take(500).collect::<String>());
    assert!(body.contains("已发布为 v2") && body.contains("历史版本"), "发布后显示历史版本页并当场提示");
    assert_eq!(templates_store::pg::current_version(&mut fx.client(), template_id).expect("库"), Some(2));
    let published = templates_store::pg::current_items(&mut fx.client(), template_id).expect("库").expect("现行");
    assert_eq!(published.len(), items.len());
    assert_eq!(published[0].name, last.name, "按「序」重排");
    assert_eq!(published[0].id, last.item_id.expect("原编号"), "同名项沿用原编号");
    let renamed = published.iter().find(|i| i.name == "主轴运转声音（改名）").expect("改名项");
    assert_eq!(Some(renamed.id), renamed_id, "改名项带着原编号走，不算删项");
    assert_eq!(renamed.part, "主轴部位");
    assert_eq!(renamed.fill_kind, FillKind::Numeric);
    let range = renamed.range.as_ref().expect("数值带范围");
    assert_eq!((range.low, range.high, range.low_inclusive, range.high_inclusive, range.unit.as_str()), (Some(0.4), Some(0.6), false, true, "MPa"));
    assert!(renamed.required && renamed.safety_critical);
    assert_eq!(published.iter().find(|i| i.name == items[2].name).map(|i| i.fill_kind), Some(FillKind::Text));
    assert!(!published.iter().any(|i| Some(i.id) == deleted.item_id), "删掉的项从新版本消失");
    let added = published.iter().find(|i| i.name == "新增检查项").expect("新增项");
    assert!(original.iter().all(|i| i.item_id != Some(added.id)), "新增项分配新编号");
    let row = fx
        .client()
        .query_one("SELECT change_summary, published_by, source FROM template_versions WHERE template_id=$1 AND version=2", &[&template_id])
        .expect("v2");
    let (summary, by, source): (String, String, String) = (row.get(0), row.get(1), row.get(2));
    assert!(summary.contains("改名「") && summary.contains("新增「新增检查项」") && summary.contains(&format!("删除「{}」", deleted.name)), "变更摘要：{summary}");
    assert!(by.contains("it_admin") && source == drafts::VERSION_SOURCE_EDIT, "版本记发布人与来源");
    // 草稿已发布：不能再改
    let (_, body) = pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&draft_form("save", &items)), Some(CSRF));
    assert!(body.contains("已发布或已放弃，不能再改"));
    // 再按现行版本起草：改名项、新增项都带编号「沿用」
    let again = pg_load_draft(&fx, pg_new_draft_from_current(&fx, template_id));
    assert!(again.items.iter().all(|i| i.item_id.is_some()));
}

#[test]
fn 草稿内容不合规当场拒绝发布() {
    let fx = fixture();
    let template_id = sample_template_id(&fx);
    let draft_id = new_draft_from_current(&fx, template_id);
    let mut items = drafts::load_draft(&fx.connection, draft_id).expect("库").expect("草稿").items;
    let cases: Vec<(Box<dyn Fn(&mut Vec<DraftItem>)>, &str)> = vec![
        (Box::new(|i: &mut Vec<DraftItem>| i[1].name = i[0].name.clone()), "名称重复"),
        (Box::new(|i: &mut Vec<DraftItem>| {
            i[0].fill_kind = KIND_NUMERIC_RANGE.into();
            i[0].range_low = "5".into();
            i[0].range_high = "1".into();
        }), "下限大于上限"),
        (Box::new(|i: &mut Vec<DraftItem>| {
            i[0].fill_kind = KIND_NUMERIC_RANGE.into();
            i[0].range_low = "abc".into();
        }), "不是数字"),
        (Box::new(|i: &mut Vec<DraftItem>| {
            i[0].fill_kind = KIND_NUMERIC_RANGE.into();
            i[0].range_low = String::new();
            i[0].range_high = String::new();
        }), "没填上下限"),
        (Box::new(|i: &mut Vec<DraftItem>| {
            i[0].fill_kind = KIND_NUMERIC_RANGE.into();
            i[0].range_low = "3".into();
            i[0].range_high = "3".into();
            i[0].low_inclusive = false;
        }), "任何值都会判异常"),
        (Box::new(|i: &mut Vec<DraftItem>| i.clear()), "至少要有一个点检项"),
    ];
    for (mutate, expected) in cases {
        let mut broken = items.clone();
        mutate(&mut broken);
        drafts::save_draft_items(&fx.connection, draft_id, &broken, "测试管理员").expect("保存");
        match publish(&fx, draft_id) {
            PublishOutcome::Rejected(text) => assert!(text.contains(expected), "{expected}：{text}"),
            other => panic!("{expected} 应被拒：{other:?}"),
        }
    }
    assert_eq!(version_count(&fx, template_id), 1, "被拒的发布什么都不改");
    items[0].fill_kind = "numeric".into();
    items[0].range_unit = "℃".into();
    drafts::save_draft_items(&fx.connection, draft_id, &items, "测试管理员").expect("保存");
    assert!(matches!(publish(&fx, draft_id), PublishOutcome::Published { version: 2, .. }), "「数值」不设范围可发布（只记读数不判定）");
    let first = &templates_store::current_items(&fx.connection, template_id).expect("库").expect("现行")[0];
    assert!(first.range.as_ref().is_some_and(|r| r.low.is_none() && r.high.is_none() && r.unit == "℃"));
}

#[test]
fn 核对期间他人已发布_旧草稿拒绝发布() {
    let fx = fixture();
    let template_id = sample_template_id(&fx);
    let first = new_draft_from_current(&fx, template_id);
    let second = new_draft_from_current(&fx, template_id);
    assert!(matches!(publish(&fx, first), PublishOutcome::Published { version: 2, .. }));
    match publish(&fx, second) {
        PublishOutcome::Rejected(text) => assert!(text.contains("已被发布成 v2") && text.contains("重新起草"), "{text}"),
        other => panic!("旧草稿应被拒：{other:?}"),
    }
    assert_eq!(version_count(&fx, template_id), 2);
    // 放弃草稿：现行模板不受影响，放弃后不再列在待核对里
    assert!(drafts::discard_draft(&fx.connection, second, "测试管理员").expect("库"));
    assert!(!drafts::open_drafts(&fx.connection).expect("库").iter().any(|d| d.id == second));
    assert!(matches!(publish(&fx, second), PublishOutcome::Rejected(_)));
}

/// 工单 #76①：Excel 里「正常范围」写「不小于 X」「不得高于 X」的，导入后上下限方向要对；
/// 写法认不出的（「不能低于 X」「不应少于 X」）不猜方向，核对页当场提示手填上下限。
#[test]
fn excel导入_不小于认成下限_认不出的写法核对页提示手填() {
    let Some(fx) = pg_fixture() else { return };
    let bytes = template_xlsx(
        false,
        &[
            ["液压站", "系统油压", "压力表读数", "不小于0.4MPa", ""],
            ["主轴箱", "轴承温度", "测温枪读数", "不得高于80℃", ""],
            ["冷却箱", "冷却液位", "液位计读数", "不能低于5", ""],
            ["润滑站", "润滑油位", "油标读数", "不应少于 3", ""],
            ["气源", "气源压力", "压力表读数", "至少 0.5MPa", ""],
            ["床身", "导轨外观", "目视无异常", "", ""],
        ],
    );
    let (draft_id, _, count) =
        write_tx(&mut fx.client(), "起草", |tx| drafts::pg::draft_from_excel(tx, &bytes, "范围写法.xlsx", "测试管理员")).expect("库").expect("起草");
    assert_eq!(count, 6);
    let draft = pg_load_draft(&fx, draft_id);
    let bounds = |name: &str| {
        let item = draft.items.iter().find(|i| i.name == name).expect("有这一项");
        (item.range_low.clone(), item.range_high.clone(), item.low_inclusive, item.high_inclusive)
    };
    assert_eq!(bounds("系统油压"), ("0.4".to_string(), String::new(), true, true), "不小于 0.4 是下限、含边界");
    assert_eq!(bounds("轴承温度"), (String::new(), "80".to_string(), true, true), "不得高于 80 是上限、含边界");
    assert_eq!(bounds("气源压力"), ("0.5".to_string(), String::new(), true, true), "至少 0.5 是下限、含边界");
    assert_eq!((bounds("冷却液位").0, bounds("冷却液位").1), (String::new(), String::new()), "认不出的否定写法不猜");
    let (status, page) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/templates/drafts/{draft_id}"), None, None);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page.matches("没认出范围").count(), 2, "「不能低于5」「不应少于 3」两行各提示一次，认出来的和没有数字的不提示");
}

#[test]
fn 核对页带手机预览与逐项输入_预览脚本取数齐全() {
    let Some(fx) = pg_fixture() else { return };
    let template_id = pg_sample_template_id(&fx);
    let draft_id = pg_new_draft_from_current(&fx, template_id);
    let (status, page) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/templates/drafts/{draft_id}"), None, None);
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(r#"id="phone-preview""#) && page.contains("render()"), "右侧手机端实时预览（页内脚本）");
    assert!(page.contains("数值带范围") && page.contains(r#"name="r0_fill_kind""#) && page.contains(r#"name="r0_required""#), "逐项可改填法、必填");
    assert!(page.contains(r#"name="r0_low_inclusive""#) && page.contains(r#"name="r0_range_unit""#) && page.contains(r#"name="r0_safety_critical""#));
    assert!(page.contains("沿用") && page.contains("发布为新版本") && page.contains("放弃草稿"));
    // 预览脚本的填法清单经 data-kinds 交给页面（转义后的 JSON）
    assert!(page.contains("data-kinds=\"[[&quot;check&quot;,&quot;打勾&quot;]"), "预览/加行的填法清单");
    // 设备员能看不能改：输入框全部禁用、没有发布按钮；POST 一律 403
    let (status, page) = pg_visit(&fx, Some("staff_jj"), "GET", &format!("/templates/drafts/{draft_id}"), None, None);
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("disabled") && !page.contains("发布为新版本"));
    let form = format!("csrf_token={CSRF}&action=publish&row_count=0");
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "POST", &format!("/templates/drafts/{draft_id}"), Some(&form), Some(CSRF)).0, StatusCode::FORBIDDEN);
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "POST", &format!("/templates/{template_id}/edit"), Some(&format!("csrf_token={CSRF}")), Some(CSRF)).0, StatusCode::FORBIDDEN);
    assert_eq!(pg_visit(&fx, Some("it_admin"), "GET", "/templates/drafts/99999", None, None).0, StatusCode::NOT_FOUND);
    // 模板清单：列出待核对草稿、给「修改」按钮
    let (_, list) = pg_visit(&fx, Some("it_admin"), "GET", "/templates", None, None);
    assert!(list.contains(&format!("/templates/drafts/{draft_id}")) && list.contains("修改（以现行版本起草）") && list.contains("上传并解析"));
    // 以现行版本起草走页面：直接进核对页
    let (status, page) = pg_visit(&fx, Some("it_admin"), "POST", &format!("/templates/{template_id}/edit"), Some(&format!("csrf_token={CSRF}")), Some(CSRF));
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("已按现行版本起草") && page.contains(r#"id="phone-preview""#));
}

/// 给样例设备在 day 早班导入一条记录，items 里的项判异常；返回事件所在设备。
fn abnormal_on(fx: &Fixture, uuid: &str, day: chrono::NaiveDate, shift: Shift, items: &[&str]) {
    let device = fx.device("101-01");
    let at = shift_times(day, shift).starts_at + Duration::minutes(30);
    fx.import(&submission(fx, &device, uuid, day, shift, at, items));
}

fn open_event_on(fx: &Fixture, item_name: &str) -> i64 {
    fx.connection
        .query_row("SELECT id FROM abnormal_events WHERE item_name=? AND state='open'", [item_name], |r| r.get(0))
        .expect("该项有未关闭事件")
}

/// 删掉 item_name 这一项的草稿。
fn draft_removing(fx: &Fixture, template_id: i64, item_name: &str) -> i64 {
    let draft_id = new_draft_from_current(fx, template_id);
    let mut items = drafts::load_draft(&fx.connection, draft_id).expect("库").expect("草稿").items;
    items.retain(|i| i.name != item_name);
    drafts::save_draft_items(&fx.connection, draft_id, &items, "测试管理员").expect("保存");
    draft_id
}

#[test]
fn 删项护栏_有未关闭事件拒绝发布并逐条列出三种处置_确认恢复后可发布() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.backdate(&fx.device("101-01"), 5);
    let template_id = device.template_id.expect("模板");
    let item = pg_first_item_name(&fx, &device);
    let day = factory_now().date_naive() - Duration::days(2);
    pg_abnormal_on(&fx, "uuid-tpl-block", day, Shift::Early, &[&item]);
    let event_id = pg_open_event_on(&fx, &item);
    let draft_id = pg_draft_removing(&fx, template_id, &item);
    // 打开核对页即列出挡发布的事件与三种处置
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/templates/drafts/{draft_id}"), None, None);
    assert!(page.contains("101-01") && page.contains("/events?state=open") && page.contains("migrate-event") && page.contains("close-event"), "页面列出三种处置");
    assert!(page.contains("发布后将删除"));
    // 点「发布」被拦下：409，库里不改
    let items = pg_load_draft(&fx, draft_id).items;
    let (status, page) = pg_visit(&fx, Some("it_admin"), "POST", &format!("/templates/drafts/{draft_id}"), Some(&draft_form("publish", &items)), Some(CSRF));
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(page.contains("未发布：要删除的点检项上还有 1 条未关闭的异常事件") && page.contains("发布被拦下"));
    assert_eq!(pg_version_count(&fx, template_id), 1);
    match pg_publish(&fx, draft_id) {
        PublishOutcome::Blocked(events) => assert_eq!(events.iter().map(|e| e.id).collect::<Vec<_>>(), vec![event_id], "逐条列出挡发布的事件"),
        other => panic!("应被拦：{other:?}"),
    }
    // 处置①：设备员在「异常事件」页确认恢复后即可发布
    write_tx(&mut fx.client(), "确认恢复", |tx| events::pg::close_manually(tx, event_id, "设备员", "已修复")).expect("确认恢复");
    assert!(matches!(pg_publish(&fx, draft_id), PublishOutcome::Published { version: 2, .. }));
}

#[test]
fn 删项护栏_因删项行政关闭_必填原因_只限要删的项_通知归属事业部并留痕_重算保留() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.backdate(&fx.device("101-01"), 5);
    let template_id = device.template_id.expect("模板");
    let items = templates_store::pg::current_items(&mut fx.client(), template_id).expect("库").expect("现行");
    let (removed, other) = (items[0].name.clone(), items[1].name.clone());
    let day = factory_now().date_naive() - Duration::days(2);
    pg_abnormal_on(&fx, "uuid-tpl-close", day, Shift::Early, &[&removed, &other]);
    let event_id = pg_open_event_on(&fx, &removed);
    let other_event = pg_open_event_on(&fx, &other);
    let draft_id = pg_draft_removing(&fx, template_id, &removed);
    let close = |event: i64, reason: &str| format!("csrf_token={CSRF}&event_id={event}&reason={}", enc(reason));
    let path = format!("/templates/drafts/{draft_id}/close-event");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&close(event_id, "")), Some(CSRF));
    assert!(page.contains("未关闭：请写明行政关闭的原因"), "原因必填");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&close(other_event, "顺手关")), Some(CSRF));
    assert!(page.contains("只能在这里处置本草稿要删除的点检项上的事件"), "只限本草稿要删的项");
    assert_eq!(pg_visit(&fx, Some("dept_lead"), "POST", &path, Some(&close(event_id, "x")), Some(CSRF)).0, StatusCode::FORBIDDEN, "只有管理员");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&close(event_id, "该项随改版删除")), Some(CSRF));
    assert!(page.contains("已因删项行政关闭 101-01") && page.contains("不是现场恢复确认"), "结果当场提示");
    // 再关一次（两人先后点）：事件已不是进行中，不重复关闭、不重复通知
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&close(event_id, "该项随改版删除")), Some(CSRF));
    assert!(page.contains("未关闭"), "{}", page.chars().take(400).collect::<String>());
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM notifications WHERE dedupe_key='item-removal-close:{event_id}'")), 1);
    let row = fx.client().query_one("SELECT state, close_mode, close_note FROM abnormal_events WHERE id=$1", &[&event_id]).expect("事件");
    let (state, mode, note): (String, String, String) = (row.get(0), row.get(1), row.get(2));
    assert_eq!((state.as_str(), mode.as_str(), note.as_str()), ("closed", events::CLOSED_ON_ITEM_REMOVAL, "该项随改版删除"));
    let row = fx
        .client()
        .query_one("SELECT kind, division, body FROM notifications WHERE dedupe_key=$1", &[&format!("item-removal-close:{event_id}")])
        .expect("通知");
    let (kind, division, body): (String, String, String) = (row.get(0), row.get(1), row.get(2));
    assert_eq!(kind, drafts::NOTICE_ITEM_REMOVAL_CLOSE);
    assert_eq!(division, device.division, "通知挂事件固化归属的事业部（该事业部设备员与设备部门可见）");
    assert!(body.contains("不是现场恢复确认"));
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM audit_log WHERE action='{}'", events::CLOSED_ON_ITEM_REMOVAL)), 1, "留痕");
    // 事件链重算时保留为人工关闭
    write_tx(&mut fx.client(), "重算", |tx| events::pg::rebuild_item_events(tx, device.id, items[0].id, &removed, "测试", None)).expect("重算");
    let mode: String = fx.client().query_one("SELECT close_mode FROM abnormal_events WHERE id=$1 AND state='closed'", &[&event_id]).expect("仍关闭").get(0);
    assert_eq!(mode, events::CLOSED_ON_ITEM_REMOVAL);
    assert!(matches!(pg_publish(&fx, draft_id), PublishOutcome::Published { .. }), "处置完即可发布");
}

#[test]
fn 删项护栏_迁移到保留项_接续开始时刻与erp单号_原事件留档不计_迁移前目标项正常不关它() {
    let fx = fixture();
    let device = fx.backdate(&fx.device("101-01"), 6);
    let template_id = device.template_id.expect("模板");
    let items = templates_store::current_items(&fx.connection, template_id).expect("库").expect("现行");
    let (source, target) = (&items[0], &items[1]);
    let today = factory_now().date_naive();
    // 原项 4 天前早班异常；之后两班目标项都「正常」（迁移之前的观察）
    abnormal_on(&fx, "uuid-tpl-mig-1", today - Duration::days(4), Shift::Early, &[&source.name]);
    abnormal_on(&fx, "uuid-tpl-mig-2", today - Duration::days(3), Shift::Early, &[&source.name]);
    let event_id = open_event_on(&fx, &source.name);
    events::set_erp_order(&fx.connection, event_id, "ERP-0001", "设备员").expect("补录单号");
    let opened_at: String = fx.connection.query_row("SELECT opened_at FROM abnormal_events WHERE id=?", [event_id], |r| r.get(0)).expect("开始");
    let draft_id = draft_removing(&fx, template_id, &source.name);
    // 原因必填；目标须是本草稿保留的原有项
    assert!(drafts::migrate_event(&fx.connection, draft_id, event_id, target.id, "管理员", " ").expect("库").is_err());
    assert!(drafts::migrate_event(&fx.connection, draft_id, event_id, source.id, "管理员", "并项").expect("库").is_err());
    let successor = drafts::migrate_event(&fx.connection, draft_id, event_id, target.id, "管理员", "并入保留项").expect("库").expect("迁移");
    let (state, opened, erp, item_id): (String, String, String, i64) = fx
        .connection
        .query_row("SELECT state, opened_at, erp_order, item_id FROM abnormal_events WHERE id=?", [successor], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .expect("接续事件");
    assert_eq!(item_id, target.id);
    assert_eq!(opened, opened_at, "接续事件开始时刻不变，持续时长不断开");
    assert_eq!(erp, "ERP-0001", "ERP 单号随之带过去");
    assert_eq!(state, "open", "迁移前目标项自己的「正常」不关它（钉住到迁移时刻）");
    let (original_state, mode): (String, String) =
        fx.connection.query_row("SELECT state, close_mode FROM abnormal_events WHERE id=?", [event_id], |r| Ok((r.get(0)?, r.get(1)?))).expect("原事件");
    assert_eq!(original_state, "retracted", "原事件留档不计");
    assert!(mode.contains(&target.name));
    assert!(drafts::migrate_event(&fx.connection, draft_id, event_id, target.id, "管理员", "再迁").expect("库").is_err(), "已迁移的不能再迁");
    // 原项不再单独重算（不把原事件又开出来）；目标项重算后接续事件仍在
    assert_eq!(events::rebuild_item_events(&fx.connection, device.id, source.id, &source.name, "测试", None).expect("重算"), (0, 0));
    events::rebuild_item_events(&fx.connection, device.id, target.id, &target.name, "测试", None).expect("重算");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM abnormal_events WHERE item_id={} AND state='open'", target.id)), 1);
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM abnormal_events WHERE item_id={} AND state!='retracted'", source.id)), 0);
    // 迁移留痕只追加：改删一律被拒
    assert!(fx.connection.execute("UPDATE item_event_migrations SET reason='改'", []).is_err());
    assert!(fx.connection.execute("DELETE FROM item_event_migrations", []).is_err());
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='删项前迁移异常事件'"), 1);
    // 处置完即可发布；之后由设备员人工关闭接续事件
    assert!(matches!(publish(&fx, draft_id), PublishOutcome::Published { version: 2, .. }));
    events::close_manually(&fx.connection, successor, "设备员", "已修复").expect("人工关闭");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM abnormal_events WHERE item_id={} AND state='open'", target.id)), 0);
}

#[test]
fn 矩阵按点检月内点检项并集渲染_月中换版删项加项_未生效格灰显_导出同口径() {
    // #10 第 3 条：行取点检月内涉及的点检项并集，当时没有的项灰显「当时无此项」
    let fx = fixture();
    let device = fx.backdate(&fx.device("101-01"), 80);
    let template_id = device.template_id.expect("模板");
    let this_month = inspection_month_of(factory_now().date_naive());
    let month = inspection_month_of(this_month.first_day - Duration::days(1));
    let (day_a, switch_day, day_b) = (month.first_day + Duration::days(2), month.first_day + Duration::days(10), month.last_day - Duration::days(2));
    let v1_items = templates_store::current_items(&fx.connection, template_id).expect("库").expect("现行");
    let removed = v1_items[0].clone();
    // v1 生效于本点检月之前
    fx.connection
        .execute("UPDATE template_versions SET published_at=? WHERE template_id=? AND version=1", rusqlite::params![moment_text(&shift_times(month.first_day - Duration::days(5), Shift::Early).starts_at), template_id])
        .expect("改 v1 生效时刻");
    abnormal_on(&fx, "uuid-tpl-matrix-a", day_a, Shift::Early, &[]);
    // 月中换版：删第一项、加一项
    let draft_id = new_draft_from_current(&fx, template_id);
    let mut items = drafts::load_draft(&fx.connection, draft_id).expect("库").expect("草稿").items;
    items.remove(0);
    items.push(DraftItem { name: "月中新增项".into(), part: "外观".into(), fill_kind: "check".into(), low_inclusive: true, high_inclusive: true, ..Default::default() });
    drafts::save_draft_items(&fx.connection, draft_id, &items, "测试管理员").expect("保存");
    assert!(matches!(publish(&fx, draft_id), PublishOutcome::Published { version: 2, .. }));
    fx.connection
        .execute("UPDATE template_versions SET published_at=? WHERE template_id=? AND version=2", rusqlite::params![moment_text(&shift_times(switch_day, Shift::Early).starts_at), template_id])
        .expect("改 v2 生效时刻");
    abnormal_on(&fx, "uuid-tpl-matrix-b", day_b, Shift::Early, &[]);
    let added_id = templates_store::current_items(&fx.connection, template_id).expect("库").expect("现行").iter().find(|i| i.name == "月中新增项").expect("新增").id;
    let matrix = reporting::build_matrix(&fx.connection, &device, month, &factory_now()).expect("矩阵");
    let row = |id: i64| matrix.rows.iter().find(|r| r.item_id == id).expect("行取并集：删掉的项与新增的项都在");
    let day_index = |day: chrono::NaiveDate| (day - month.first_day).num_days() as usize;
    let early = reporting::SUB_COLUMN_SHIFT_ORDER.iter().position(|s| *s == Shift::Early).expect("早班子列");
    let cell = |id: i64, day: chrono::NaiveDate| row(id).days[day_index(day)][early].clone();
    assert_eq!(cell(removed.id, day_a).text, reporting::MARK_NORMAL, "换版前的记录按固化版本 v1 显示该项");
    assert_eq!((cell(removed.id, day_b).text.as_str(), cell(removed.id, day_b).style), (reporting::MARK_NOT_IN_TEMPLATE, "grey"), "换版后删掉的项灰显");
    assert_eq!((cell(added_id, day_a).text.as_str(), cell(added_id, day_a).style), (reporting::MARK_NOT_IN_TEMPLATE, "grey"), "换版前新增项灰显");
    assert_eq!(cell(added_id, day_b).text, reporting::MARK_NORMAL);
    // 没有记录的班次按上班时刻生效的版本判断：换版日之后删掉的项同样灰显
    let empty_day = switch_day + Duration::days(1);
    assert_eq!(cell(removed.id, empty_day).text, reporting::MARK_NOT_IN_TEMPLATE);
    assert_ne!(cell(added_id, empty_day).text, reporting::MARK_NOT_IN_TEMPLATE);
    assert!(matrix.versions_note.contains("v1") && matrix.versions_note.contains("v2"), "注明本月涉及的版本");
    // 导出同口径：Excel 里同一行同样是「无」
    let sheet = templates_store::read_first_sheet(&reporting::matrix_xlsx(&matrix).expect("导出")).expect("读回");
    let exported = sheet.iter().find(|r| r.first().is_some_and(|n| *n == removed.name)).expect("导出含删掉的项");
    let column = 1 + day_index(day_b) * 3 + early;
    assert_eq!(exported[column], reporting::MARK_NOT_IN_TEMPLATE);
    assert_eq!(exported[1 + day_index(day_a) * 3 + early], reporting::MARK_NORMAL);
}
