//! 工单 #74①：模板草稿与发布、删项护栏的迁移、矩阵按点检月内点检项并集渲染（业务规格 #10 第 3、4、6 条及待裁定项裁定第 4 条）。
//!
//! 现行版原先只有并发用例、对拍和页面用例；这里直接断言各条规则。造草稿、发布等小工具沿用 `tests_tpl` 里现行版夹具用的那几个。

use crate::pg::write_tx;
use crate::template_drafts::{DraftItem, KIND_NUMERIC_RANGE, PublishOutcome, pg as drafts};
use crate::tests_pgweb::{PgFixture, pg_fixture};
use crate::tests_tpl::{
    pg_abnormal_on, pg_draft_removing, pg_load_draft, pg_new_draft_from_current, pg_open_event_on, pg_publish, pg_sample_template_id, pg_version_count, template_xlsx,
};
use crate::{events, reporting, templates_store};
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{Shift, factory_now, inspection_month_of, moment_text, shift_times};

const ACTOR: &str = "测试管理员";

fn upload(fx: &PgFixture, bytes: &[u8], filename: &str) -> Result<(i64, String, usize), crate::template_drafts::DraftProblem> {
    write_tx(&mut fx.client(), "上传模板", |tx| drafts::draft_from_excel(tx, bytes, filename, ACTOR)).expect("库")
}

fn save(fx: &PgFixture, draft_id: i64, items: &[DraftItem]) {
    let seen_at = drafts::load_draft(&mut fx.client(), draft_id).expect("草稿").expect("在").updated_at;
    assert!(write_tx(&mut fx.client(), "保存草稿", |tx| drafts::save_draft_items(tx, draft_id, items, &seen_at, ACTOR)).expect("保存"));
}

fn current_items(fx: &PgFixture, template_id: i64) -> Vec<templates_store::ItemDef> {
    templates_store::pg::current_items(&mut fx.client(), template_id).expect("库").expect("现行")
}

/// #10 第 6 条：上传模板 Excel 只生成待核对的草稿，不立即发布；同名模板的草稿挂到已有模板上，同名项沿用原编号；
/// 坏文件当场报解析失败、不生成草稿。
#[test]
fn 上传只成草稿_不生成新版本_同名项沿用原编号() {
    let Some(fx) = pg_fixture() else { return };
    let template_id = pg_sample_template_id(&fx);
    let before = pg_version_count(&fx, template_id);
    let sample = std::fs::read(crate::tests::sample_dir().join("样例点检表模板-数控机床.xlsx")).expect("样例模板");
    let (draft_id, name, count) = upload(&fx, &sample, "样例点检表模板-数控机床.xlsx").expect("解析");
    assert_eq!(pg_version_count(&fx, template_id), before, "上传只生成草稿，不立即发布");
    let draft = pg_load_draft(&fx, draft_id);
    assert_eq!(draft.template_id, Some(template_id), "同名模板：草稿挂到已有模板上");
    assert_eq!(draft.items.len(), count);
    let current = current_items(&fx, template_id);
    assert!(draft.items.iter().all(|i| i.item_id == current.iter().find(|c| c.name == i.name).map(|c| c.id)), "同名项沿用原编号（核对页显示「沿用」）");
    let open = drafts::open_drafts(&mut fx.client()).expect("库");
    assert!(open.iter().any(|d| d.id == draft_id && d.template_name == name), "模板清单列出待核对草稿");
    let open_before = open.len();
    let problem = upload(&fx, b"not excel", "x.xlsx").expect_err("解析失败");
    assert!(problem.0.contains("Excel"), "{}", problem.0);
    assert_eq!(drafts::open_drafts(&mut fx.client()).expect("库").len(), open_before, "坏文件不生成草稿");
}

/// #10 待裁定项裁定第 4 条（必填项默认口径）：模板 Excel 没有「必填」列时所有项一律不必填，数值项也不默认必填；
/// 有「必填」列时按文件；发布时打勾项的「必填」一律存为不必填（正常/异常开关本身就必选），数值项按勾定。
#[test]
fn 必填默认口径_无必填列一律不必填_数值项也不默认必填_有列按文件() {
    let Some(fx) = pg_fixture() else { return };
    // 三行：数值带范围项、打勾项（都写了必填「是」）、没写必填的打勾项
    let rows = [["主轴", "主轴温度", "温升正常", "20–60 ℃", "是"], ["外观", "外观清洁", "无油污", "", "是"], ["记录", "运行备注", "如实记录", "", ""]];
    let (draft_id, _, _) = upload(&fx, &template_xlsx(false, &rows), "无必填列.xlsx").expect("解析");
    let draft = pg_load_draft(&fx, draft_id);
    assert_eq!(draft.items[0].fill_kind, KIND_NUMERIC_RANGE, "能解析出范围的判数值带范围项");
    assert!(draft.items.iter().all(|i| !i.required), "Excel 无必填列：一律不必填，数值项同样不默认必填");
    let (draft_id, _, _) = upload(&fx, &template_xlsx(true, &rows), "有必填列.xlsx").expect("解析");
    let draft = pg_load_draft(&fx, draft_id);
    assert!(draft.items[0].required && draft.items[1].required && !draft.items[2].required, "模板文件自带必填列时按文件");
    let PublishOutcome::Published { template_id, .. } = pg_publish(&fx, draft_id) else { panic!("新模板应能发布") };
    let items = current_items(&fx, template_id);
    assert!(items[0].required && !items[1].required, "数值项按勾定必填；打勾项存为不必填");
    assert_eq!(templates_store::pg::current_version(&mut fx.client(), template_id).expect("库"), Some(1), "新模板发布为 v1");
}

/// #10 第 6 条：草稿内容不合规（名称重复、范围下限大于上限、范围不是数字、带范围项没填上下限、范围空集、没有点检项）
/// 当场拒绝发布、什么都不改；「数值」不设范围可以发布（只记读数不判定）。
#[test]
fn 草稿内容不合规当场拒绝发布() {
    let Some(fx) = pg_fixture() else { return };
    let template_id = pg_sample_template_id(&fx);
    let draft_id = pg_new_draft_from_current(&fx, template_id);
    let mut items = pg_load_draft(&fx, draft_id).items;
    type Breaker = Box<dyn Fn(&mut Vec<DraftItem>)>;
    let numeric_range = |low: &'static str, high: &'static str, low_inclusive: bool| -> Breaker {
        Box::new(move |i: &mut Vec<DraftItem>| {
            i[0].fill_kind = KIND_NUMERIC_RANGE.into();
            i[0].range_low = low.into();
            i[0].range_high = high.into();
            i[0].low_inclusive = low_inclusive;
        })
    };
    let cases: Vec<(Breaker, &str)> = vec![
        (Box::new(|i: &mut Vec<DraftItem>| i[1].name = i[0].name.clone()), "名称重复"),
        (numeric_range("5", "1", true), "下限大于上限"),
        (numeric_range("abc", "", true), "不是数字"),
        (numeric_range("", "", true), "没填上下限"),
        (numeric_range("3", "3", false), "任何值都会判异常"),
        (Box::new(|i: &mut Vec<DraftItem>| i.clear()), "至少要有一个点检项"),
    ];
    for (break_it, expected) in cases {
        let mut broken = items.clone();
        break_it(&mut broken);
        save(&fx, draft_id, &broken);
        match pg_publish(&fx, draft_id) {
            PublishOutcome::Rejected(text) => assert!(text.contains(expected), "{expected}：{text}"),
            other => panic!("{expected} 应被拒：{other:?}"),
        }
    }
    assert_eq!(pg_version_count(&fx, template_id), 1, "被拒的发布什么都不改");
    items[0].fill_kind = "numeric".into();
    items[0].range_unit = "℃".into();
    save(&fx, draft_id, &items);
    assert!(matches!(pg_publish(&fx, draft_id), PublishOutcome::Published { version: 2, .. }), "「数值」不设范围可发布（只记读数不判定）");
    let first = &current_items(&fx, template_id)[0];
    assert!(first.range.as_ref().is_some_and(|r| r.low.is_none() && r.high.is_none() && r.unit == "℃"));
}

/// #10 第 6 条：核对期间别人已经发布了新版本，旧草稿拒绝发布并提示重新起草；放弃的草稿不再列在待核对里、也不能发布。
#[test]
fn 核对期间他人已发布_旧草稿拒绝发布() {
    let Some(fx) = pg_fixture() else { return };
    let template_id = pg_sample_template_id(&fx);
    let first = pg_new_draft_from_current(&fx, template_id);
    let second = pg_new_draft_from_current(&fx, template_id);
    assert!(matches!(pg_publish(&fx, first), PublishOutcome::Published { version: 2, .. }));
    match pg_publish(&fx, second) {
        PublishOutcome::Rejected(text) => assert!(text.contains("已被发布成 v2") && text.contains("重新起草"), "{text}"),
        other => panic!("旧草稿应被拒：{other:?}"),
    }
    assert_eq!(pg_version_count(&fx, template_id), 2);
    assert!(write_tx(&mut fx.client(), "放弃", |tx| drafts::discard_draft(tx, second, ACTOR)).expect("库"));
    assert!(!drafts::open_drafts(&mut fx.client()).expect("库").iter().any(|d| d.id == second));
    assert!(matches!(pg_publish(&fx, second), PublishOutcome::Rejected(_)));
    assert_eq!(pg_version_count(&fx, template_id), 2, "放弃后现行模板不受影响");
}

/// #10 第 4 条删项护栏之「迁移到保留项」：原因必填、目标须是本草稿保留的原有项；接续事件沿用原开始时刻与 ERP 单号、
/// 迁移之前目标项自己的「正常」不关它；原事件留档不计、不能再迁、原项不再单独重算；处置完即可发布。
#[test]
fn 删项护栏_迁移到保留项_接续开始时刻与erp单号_原事件留档不计_迁移前目标项正常不关它() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let device = fx.backdate(&fx.device("101-01"), 6);
    let template_id = device.template_id.expect("模板");
    let items = current_items(&fx, template_id);
    let (source, target) = (&items[0], &items[1]);
    let today = factory_now().date_naive();
    // 原项 4 天前、3 天前早班异常；这两班目标项都「正常」（迁移之前的观察）
    pg_abnormal_on(&fx, "uuid-t74-tpl-mig-1", today - Duration::days(4), Shift::Early, &[&source.name]);
    pg_abnormal_on(&fx, "uuid-t74-tpl-mig-2", today - Duration::days(3), Shift::Early, &[&source.name]);
    let event_id = pg_open_event_on(&fx, &source.name);
    write_tx(&mut client, "补录单号", |tx| events::pg::set_erp_order(tx, event_id, "ERP-0001", "设备员")).expect("补录单号");
    let opened_at: String = client.query_one("SELECT opened_at FROM abnormal_events WHERE id=$1", &[&event_id]).expect("开始").get(0);
    let draft_id = pg_draft_removing(&fx, template_id, &source.name);
    let migrate = |to_item: i64, reason: &str| write_tx(&mut fx.client(), "迁移", |tx| drafts::migrate_event(tx, draft_id, event_id, to_item, "管理员", reason)).expect("库");
    assert!(migrate(target.id, " ").is_err(), "原因必填");
    assert!(migrate(source.id, "并项").is_err(), "目标须是本草稿保留的原有项");
    let successor = migrate(target.id, "并入保留项").expect("迁移");
    let row = client.query_one("SELECT state, opened_at, erp_order, item_id FROM abnormal_events WHERE id=$1", &[&successor]).expect("接续事件");
    let (state, opened, erp, item_id): (String, String, String, i64) = (row.get(0), row.get(1), row.get(2), row.get(3));
    assert_eq!(item_id, target.id);
    assert_eq!(opened, opened_at, "接续事件开始时刻不变，持续时长不断开");
    assert_eq!(erp, "ERP-0001", "ERP 单号随之带过去");
    assert_eq!(state, "open", "迁移前目标项自己的「正常」不关它（钉住到迁移时刻）");
    let row = client.query_one("SELECT state, close_mode FROM abnormal_events WHERE id=$1", &[&event_id]).expect("原事件");
    let (original_state, mode): (String, String) = (row.get(0), row.get(1));
    assert_eq!(original_state, "retracted", "原事件留档不计");
    assert!(mode.contains(&target.name), "{mode}");
    assert!(migrate(target.id, "再迁").is_err(), "已迁移的不能再迁");
    // 原项不再单独重算（不把原事件又开出来）；目标项重算后接续事件仍在
    let rebuild = |item: &templates_store::ItemDef| write_tx(&mut fx.client(), "重算", |tx| events::pg::rebuild_item_events(tx, device.id, item.id, &item.name, "测试", None)).expect("重算");
    assert_eq!(rebuild(source), (0, 0));
    rebuild(target);
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM abnormal_events WHERE item_id={} AND state='open'", target.id)), 1);
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM abnormal_events WHERE item_id={} AND state!='retracted'", source.id)), 0);
    assert_eq!(fx.count("SELECT COUNT(*) FROM item_event_migrations"), 1, "迁移留痕一条");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='删项前迁移异常事件'"), 1);
    // 处置完即可发布；之后由设备员人工关闭接续事件
    assert!(matches!(pg_publish(&fx, draft_id), PublishOutcome::Published { version: 2, .. }));
    write_tx(&mut client, "人工关闭", |tx| events::pg::close_manually(tx, successor, "设备员", "已修复")).expect("人工关闭");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM abnormal_events WHERE item_id={} AND state='open'", target.id)), 0);
}

/// #10 第 3 条：矩阵的行取点检月内涉及的点检项并集——月中换版删掉的项、新增的项都列出来，当时没有的格灰显「当时无此项」；
/// 没有记录的班次按上班时刻生效的版本判断；导出的 Excel 与页面同口径。
#[test]
fn 矩阵按点检月内点检项并集渲染_月中换版删项加项_未生效格灰显_导出同口径() {
    const ADDED_ITEM: &str = "月中新增项";
    let Some(fx) = pg_fixture() else { return };
    let device = fx.backdate(&fx.device("101-01"), 80);
    let template_id = device.template_id.expect("模板");
    let this_month = inspection_month_of(factory_now().date_naive());
    let month = inspection_month_of(this_month.first_day - Duration::days(1)); // 上一个点检月
    let (day_a, switch_day, day_b) = (month.first_day + Duration::days(2), month.first_day + Duration::days(10), month.last_day - Duration::days(2));
    let removed = current_items(&fx, template_id)[0].clone();
    // 把模板版本的生效时刻改到指定那天早班上班（造数据：用迁移账号改，不依赖应用账号对这张表的权限）
    let set_published_at = |version: i64, on: NaiveDate| {
        fx.test_db
            .migrator_client()
            .execute(
                "UPDATE template_versions SET published_at=$1 WHERE template_id=$2 AND version=$3",
                &[&moment_text(&shift_times(on, Shift::Early).starts_at), &template_id, &version],
            )
            .expect("改生效时刻");
    };
    set_published_at(1, month.first_day - Duration::days(5)); // v1 生效于本点检月之前
    pg_abnormal_on(&fx, "uuid-t74-tpl-matrix-a", day_a, Shift::Early, &[]);
    // 月中换版：删第一项、加一项
    let draft_id = pg_new_draft_from_current(&fx, template_id);
    let mut items = pg_load_draft(&fx, draft_id).items;
    items.remove(0);
    items.push(DraftItem { name: ADDED_ITEM.into(), part: "外观".into(), fill_kind: "check".into(), low_inclusive: true, high_inclusive: true, ..Default::default() });
    save(&fx, draft_id, &items);
    assert!(matches!(pg_publish(&fx, draft_id), PublishOutcome::Published { version: 2, .. }));
    set_published_at(2, switch_day);
    pg_abnormal_on(&fx, "uuid-t74-tpl-matrix-b", day_b, Shift::Early, &[]);
    let added_id = current_items(&fx, template_id).iter().find(|i| i.name == ADDED_ITEM).expect("新增").id;
    let mut client = fx.client();
    let now = factory_now();
    let month_ledger = crate::ledger::pg::load(&mut client, vec![device.clone()], month.first_day, month.last_day).expect("台账");
    let matrix = reporting::pg::build_matrix_from_ledger(&mut client, &month_ledger, &device, month, &now, &crate::pilot::ShiftView::everything()).expect("矩阵");
    let row = |id: i64| matrix.rows.iter().find(|r| r.item_id == id).expect("行取并集：删掉的项与新增的项都在");
    let day_index = |day: NaiveDate| (day - month.first_day).num_days() as usize;
    let early = reporting::SUB_COLUMN_SHIFT_ORDER.iter().position(|s| *s == Shift::Early).expect("早班子列");
    let cell = |id: i64, day: NaiveDate| row(id).days[day_index(day)][early].clone();
    assert_eq!(cell(removed.id, day_a).text, reporting::MARK_NORMAL, "换版前的记录按固化版本 v1 显示该项");
    assert_eq!((cell(removed.id, day_b).text.as_str(), cell(removed.id, day_b).style), (reporting::MARK_NOT_IN_TEMPLATE, "grey"), "换版后删掉的项灰显");
    assert_eq!((cell(added_id, day_a).text.as_str(), cell(added_id, day_a).style), (reporting::MARK_NOT_IN_TEMPLATE, "grey"), "换版前新增项灰显");
    assert_eq!(cell(added_id, day_b).text, reporting::MARK_NORMAL);
    // 没有记录的班次按上班时刻生效的版本判断
    let empty_day = switch_day + Duration::days(1);
    assert_eq!(cell(removed.id, empty_day).text, reporting::MARK_NOT_IN_TEMPLATE);
    assert_ne!(cell(added_id, empty_day).text, reporting::MARK_NOT_IN_TEMPLATE);
    assert!(matrix.versions_note.contains("v1") && matrix.versions_note.contains("v2"), "注明本月涉及的版本");
    // 导出同口径：第一列是项名，之后每天三子列
    let sheet = templates_store::read_first_sheet(&reporting::matrix_xlsx(&matrix).expect("导出")).expect("读回");
    let exported = sheet.iter().find(|r| r.first().is_some_and(|n| *n == removed.name)).expect("导出含删掉的项");
    let sub_columns_per_day = reporting::SUB_COLUMN_SHIFT_ORDER.len();
    let exported_cell = |day: NaiveDate| exported[1 + day_index(day) * sub_columns_per_day + early].as_str();
    assert_eq!(exported_cell(day_b), reporting::MARK_NOT_IN_TEMPLATE);
    assert_eq!(exported_cell(day_a), reporting::MARK_NORMAL);
}
