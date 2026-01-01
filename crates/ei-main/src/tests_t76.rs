//! 工单 #76② 验收测试：后台更正（期后修订单同）没有改动的点检项，异常事件链不因这次更正而变。
//!
//! 口径（业务规格 第 4 条「同日修好改回正常，事件不消失、时长照算」；第 5 条与 #27③「以最后一次更正版为准」）：
//!   - 「更正版取代采集端各版」细到点检项：本班被更正过的项（任一次更正相对它当时的底版改了这一项的结论、实测值或说明）
//!     以最后一次更正版为准，晚到的采集端版本不得覆盖；
//!   - 没被更正过的项，更正版里只是照抄底版，不算一次观察，仍按采集端各版的真实先后来算（含更正之后才晚到的版本）。
//!
//! 时间口径：记录用「今天往前几天」的业务日（导入按真实时钟判乱序），更正时刻用显式时刻（本班迟交护栏过后一小时），不随日期过期。

use crate::corrections::ItemInput;
use crate::devices::Device;
use crate::pg::write_tx;
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_submission};
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{FactoryTime, Shift, factory_now, moment_text, shift_times};
use ei_core::contract::Record;
use ei_core::item_rules::{FillKind, Status};
use std::collections::BTreeMap;

/// 一个场景：一台样例设备、两个打勾项（甲 = 出过异常的项，乙 = 无关的项）、业务日（三天前）。
struct Scene {
    fx: PgFixture,
    device: Device,
    /// 甲项：（点检项编号, 名称）
    item_a: (i64, String),
    /// 乙项：（点检项编号, 名称）
    item_b: (i64, String),
    day: NaiveDate,
}

fn scene() -> Option<Scene> {
    let fx = pg_fixture()?;
    let device = fx.device("101-01");
    let device = fx.backdate(&device, 20);
    let mut checks = crate::templates_store::pg::current_items(&mut fx.client(), device.template_id.expect("绑定模板"))
        .expect("查点检项")
        .expect("有点检项")
        .into_iter()
        .filter(|item| item.fill_kind == FillKind::Check)
        .map(|item| (item.id, item.name));
    let (item_a, item_b) = (checks.next().expect("甲项"), checks.next().expect("乙项"));
    let day = factory_now().date_naive() - Duration::days(3);
    Some(Scene { fx, device, item_a, item_b, day })
}

/// 事件的要紧列：（事件编号, 状态, 开始时刻, 关闭时刻, 关闭方式）。
type EventRow = (i64, String, String, Option<String>, Option<String>);

impl Scene {
    /// 早班上班后若干分钟。
    fn early_at(&self, minutes: i64) -> FactoryTime {
        shift_times(self.day, Shift::Early).starts_at + Duration::minutes(minutes)
    }

    /// 早班迟交护栏过后一小时（已锁定、可后台更正的时刻；当天，点检月必未封账）。
    fn after_guard(&self) -> FactoryTime {
        shift_times(self.day, Shift::Early).late_guard_ends_at + Duration::hours(1)
    }

    /// 导入采集端的一版（早班，第 version 版，上班后 minutes 分钟收到，abnormal 列出的项异常），返回记录 id。
    fn import_early(&self, uuid: &str, version: i64, minutes: i64, abnormal: &[&str]) -> i64 {
        self.import(uuid, self.day, Shift::Early, version, self.early_at(minutes), abnormal)
    }

    fn import(&self, uuid: &str, day: NaiveDate, shift: Shift, version: i64, received: FactoryTime, abnormal: &[&str]) -> i64 {
        let mut record = pg_submission(&self.fx, &self.device, uuid, day, shift, received, abnormal);
        if let Record::Submission { data, .. } = &mut record {
            data.version = version;
            if version > 1 {
                data.edit_reason = "本班内修改".into();
            }
        }
        self.fx.import(&record);
        self.fx.client().query_one("SELECT id FROM submissions WHERE submission_uuid=$1", &[&uuid]).expect("已入账").get(0)
    }

    /// 早班的当前版记录 id。
    fn current_early(&self) -> i64 {
        self.fx
            .client()
            .query_one(
                "SELECT id FROM submissions WHERE device_id=$1 AND biz_date=$2 AND shift_key='early' AND record_state='current'",
                &[&self.device.id, &self.day.to_string()],
            )
            .expect("当前版")
            .get(0)
    }

    /// 以早班当前版为底做一次后台更正：把 item 这一项改成给定的结论与说明（其余项不动）。返回更正版 id。
    fn correct(&self, item: &(i64, String), status: Status, note: &str) -> i64 {
        let input = BTreeMap::from([(item.0, ItemInput { status, value: String::new(), note: note.into() })]);
        let (base, now) = (self.current_early(), self.after_guard());
        write_tx(&mut self.fx.client(), "后台更正", |tx| crate::corrections::pg::correct_record(tx, base, &input, "测试更正", "设备员甲", &now))
            .expect("更正成功")
    }

    /// 某一项的全部事件（含已撤销的），按编号。
    fn events(&self, item: &(i64, String)) -> Vec<EventRow> {
        self.fx
            .client()
            .query(
                "SELECT id, state, opened_at, closed_at, close_mode FROM abnormal_events WHERE device_id=$1 AND item_id=$2 ORDER BY id",
                &[&self.device.id, &item.0],
            )
            .expect("查事件")
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))
            .collect()
    }

    /// 「异常事件重算撤销」留痕条数。
    fn retract_audits(&self) -> i64 {
        self.fx.count("SELECT COUNT(*) FROM audit_log WHERE action='异常事件重算撤销'")
    }
}

/// ① 基本场景：首版甲项异常、同班第二版改回正常（事件关闭，时长 2 小时）；事后后台更正只给乙项补一句说明。
/// 甲项的事件必须原样保留：仍是已关闭、开始与关闭时刻不变、不撤销（业务规格 第 4 条）。
#[test]
fn t76_2_后台更正只改无关项_同班修好的事件保持已关闭_时刻不变() {
    let Some(s) = scene() else { return };
    s.import_early("uuid-t76-basic-1", 1, 30, &[&s.item_a.1]);
    s.import_early("uuid-t76-basic-2", 2, 150, &[]);
    let before = s.events(&s.item_a);
    assert_eq!(before.len(), 1, "同班修好：事件关闭、不消失");
    assert_eq!(
        (before[0].1.as_str(), before[0].2.as_str(), before[0].3.as_deref()),
        ("closed", moment_text(&s.early_at(30)).as_str(), Some(moment_text(&s.early_at(150)).as_str())),
        "事件 = 首版时刻开、第二版时刻关"
    );

    s.correct(&s.item_b, Status::Normal, "补一句说明");
    println!("更正无关项后甲项的事件：{:?}", s.events(&s.item_a));
    assert_eq!(s.events(&s.item_a), before, "只改了无关的乙项，甲项的事件不许变（状态、开始与关闭时刻）");
    assert_eq!(s.retract_audits(), 0, "不许出现「异常事件重算撤销」留痕");
    assert!(s.events(&s.item_b).is_empty(), "乙项只是补说明，没有事件");
}

/// ② 变体：甲项的事件是前一天开的，当班首版仍异常、第二版修好；事后更正只改乙项。
/// 事件的关闭时刻必须仍是第二版的时刻，不许提前到首版时刻（时长不少算）。
#[test]
fn t76_2_后台更正只改无关项_前几天开的事件关闭时刻不提前() {
    let Some(s) = scene() else { return };
    let yesterday = s.day - Duration::days(1);
    let opened = shift_times(yesterday, Shift::Early).starts_at + Duration::minutes(40);
    s.import("uuid-t76-prior-0", yesterday, Shift::Early, 1, opened, &[&s.item_a.1]);
    s.import_early("uuid-t76-prior-1", 1, 30, &[&s.item_a.1]);
    s.import_early("uuid-t76-prior-2", 2, 150, &[]);
    let before = s.events(&s.item_a);
    assert_eq!(before.len(), 1);
    assert_eq!(
        (before[0].1.as_str(), before[0].2.as_str(), before[0].3.as_deref()),
        ("closed", moment_text(&opened).as_str(), Some(moment_text(&s.early_at(150)).as_str())),
        "事件 = 前一天开、当班第二版时刻关"
    );

    s.correct(&s.item_b, Status::Normal, "补一句说明");
    println!("更正无关项后甲项的事件：{:?}", s.events(&s.item_a));
    assert_eq!(s.events(&s.item_a), before, "只改了无关的乙项，甲项事件的关闭时刻不许提前到首版时刻");
}

/// ③ 回归：更正了甲项本身（异常改正常）时仍按 #27③ 口径——以更正版为准，更正版的观察时刻取本班首版时刻：
/// 当班开的事件撤销留档；前一天开的事件在首版时刻关闭。
#[test]
fn t76_2_更正异常项本身_仍以更正版为准_当班开的撤销_此前开的按首版时刻关闭() {
    // 当班开的事件：更正甲项为正常 → 原异常观察作废，事件撤销
    let Some(s) = scene() else { return };
    s.import_early("uuid-t76-self-1", 1, 30, &[&s.item_a.1]);
    assert_eq!(s.events(&s.item_a)[0].1, "open");
    s.correct(&s.item_a, Status::Normal, "核实为误填");
    let after = s.events(&s.item_a);
    assert_eq!((after.len(), after[0].1.as_str()), (1, "retracted"), "更正了甲项本身：以更正版为准，事件重算撤销");
    assert_eq!(s.retract_audits(), 1);

    // 此前开的事件：当班首版仍异常，更正甲项为正常 → 事件在首版时刻关闭
    let Some(s) = scene() else { return };
    let yesterday = s.day - Duration::days(1);
    let opened = shift_times(yesterday, Shift::Early).starts_at + Duration::minutes(40);
    s.import("uuid-t76-self-0", yesterday, Shift::Early, 1, opened, &[&s.item_a.1]);
    s.import_early("uuid-t76-self-2", 1, 30, &[&s.item_a.1]);
    s.correct(&s.item_a, Status::Normal, "核实当班已恢复");
    let after = s.events(&s.item_a);
    assert_eq!(after.len(), 1);
    assert_eq!(
        (after[0].1.as_str(), after[0].2.as_str(), after[0].3.as_deref()),
        ("closed", moment_text(&opened).as_str(), Some(moment_text(&s.early_at(30)).as_str())),
        "以更正版为准：更正版的观察时刻取本班首版时刻"
    );
}

/// ④ 先更正无关的乙项，之后晚到一个采集端高版本：晚到版本不取代更正版（#27③ 照旧标红、通知），甲项的事件仍不变。
#[test]
fn t76_2_更正无关项后晚到采集端高版本_未改动项的事件仍不变() {
    let Some(s) = scene() else { return };
    s.import_early("uuid-t76-late-1", 1, 30, &[&s.item_a.1]);
    s.import_early("uuid-t76-late-2", 2, 150, &[]);
    let before = s.events(&s.item_a);
    let corrected = s.correct(&s.item_b, Status::Normal, "补一句说明");
    // 断流恢复后晚到的第 4 版（版本号高于更正版的 3）：全部正常
    let late = s.import_early("uuid-t76-late-4", 4, 200, &[]);
    assert_eq!(s.current_early(), corrected, "晚到的采集端版本不取代后台更正版（#27③）");
    let late_state: String = s.fx.client().query_one("SELECT record_state FROM submissions WHERE id=$1", &[&late]).unwrap().get(0);
    assert_eq!(late_state, "superseded");
    assert_eq!(s.fx.count(&format!("SELECT COUNT(*) FROM flags WHERE device_id={} AND kind='{}'", s.device.id, crate::store::FLAG_LATE_AFTER_CORRECTION)), 1);
    assert_eq!(s.events(&s.item_a), before, "晚到版本触发重算后，甲项（未被更正过）的事件仍不变");
    assert_eq!(s.retract_audits(), 0);
}

/// ④ 之二，口径细到「项」：断流期间只到了首版（甲项异常），设备员更正了乙项（正常改异常）；之后晚到同班第二版（全部正常）。
/// 乙项被更正过：以更正版为准，晚到的「正常」不关它的事件；甲项没被更正过：按采集端各版的真实先后，在第二版时刻关闭。
#[test]
fn t76_2_晚到采集端版本_被更正过的项以更正版为准_没被更正过的项按采集端真实先后() {
    let Some(s) = scene() else { return };
    s.import_early("uuid-t76-mixed-1", 1, 30, &[&s.item_a.1]);
    s.correct(&s.item_b, Status::Abnormal, "现场复核确有渗油");
    assert_eq!(s.events(&s.item_a)[0].1, "open", "更正乙项不动甲项：甲项事件仍进行中");
    assert_eq!(s.events(&s.item_b)[0].1, "open", "乙项更正为异常：开事件");

    s.import_early("uuid-t76-mixed-2", 2, 150, &[]);
    let item_b = s.events(&s.item_b);
    assert_eq!((item_b.len(), item_b[0].1.as_str()), (1, "open"), "乙项被更正过：晚到的采集端「正常」不得覆盖更正结论（#27③）");
    let item_a = s.events(&s.item_a);
    assert_eq!(item_a.len(), 1);
    assert_eq!(
        (item_a[0].1.as_str(), item_a[0].2.as_str(), item_a[0].3.as_deref()),
        ("closed", moment_text(&s.early_at(30)).as_str(), Some(moment_text(&s.early_at(150)).as_str())),
        "甲项没被更正过：按采集端真实先后，同班修好在第二版时刻关闭（业务规格 第 4 条）"
    );
}

/// ⑤ 先后两次更正。「被更正过」按本班全部更正累计：先更正甲项、后更正乙项，甲项仍算被更正过。
#[test]
fn t76_2_先后两次更正_先甲后乙与先乙后甲_被更正过的项一直以更正版为准() {
    // 先甲（异常改正常，事件撤销）后乙（补说明）：甲项仍以更正版为准，事件不被重新开出来；晚到的采集端「异常」也不覆盖
    let Some(s) = scene() else { return };
    s.import_early("uuid-t76-twice-1", 1, 30, &[&s.item_a.1]);
    s.correct(&s.item_a, Status::Normal, "核实为误填");
    let retracted = s.events(&s.item_a);
    assert_eq!((retracted.len(), retracted[0].1.as_str()), (1, "retracted"));
    s.correct(&s.item_b, Status::Normal, "补一句说明");
    assert_eq!(s.events(&s.item_a), retracted, "第二次更正没动甲项，但甲项此前被更正过：仍以更正版（正常）为准，不重开");
    s.import_early("uuid-t76-twice-2", 2, 150, &[&s.item_a.1]);
    assert_eq!(s.events(&s.item_a), retracted, "甲项被更正过：晚到的采集端版本不得覆盖更正结论（#27③）");

    // 先乙（补说明，甲项事件不变）后甲（把同班已修好的甲项更正回异常）：甲项以更正版为准，事件自首版时刻起进行中
    let Some(s) = scene() else { return };
    s.import_early("uuid-t76-twice-3", 1, 30, &[&s.item_a.1]);
    s.import_early("uuid-t76-twice-4", 2, 150, &[]);
    let before = s.events(&s.item_a);
    s.correct(&s.item_b, Status::Normal, "补一句说明");
    assert_eq!(s.events(&s.item_a), before, "第一次更正只改乙项：甲项事件不变");
    s.correct(&s.item_a, Status::Abnormal, "复查并未修好");
    let after = s.events(&s.item_a);
    assert_eq!(after.len(), 1, "原事件原地承接");
    assert_eq!(
        (after[0].0, after[0].1.as_str(), after[0].2.as_str(), after[0].3.as_deref()),
        (before[0].0, "open", moment_text(&s.early_at(30)).as_str(), None),
        "第二次更正改了甲项：以更正版为准，同班第二版的「正常」不再算数"
    );
}

/// 「改动」的判定范围（项目方 2026-12-23 定）：结论或实测值变了才算更正了这一项；只给甲项本身补一句说明、结论没变，
/// 不算——甲项同班「异常 → 当班修好」的事件原样保留（业务规格 第 4 条）。首版确属误填要撤事件的，走误报作废。
#[test]
fn t76_2_只给甲项自己补说明不算更正了这一项_事件不变() {
    let Some(s) = scene() else { return };
    s.import_early("uuid-t76-note-1", 1, 30, &[&s.item_a.1]);
    s.import_early("uuid-t76-note-2", 2, 150, &[]);
    let before = s.events(&s.item_a);
    assert_eq!((before.len(), before[0].1.as_str()), (1, "closed"), "更正前：同班修好，事件已关闭");
    s.correct(&s.item_a, Status::Normal, "补一句：当班已紧固，复查正常");
    assert_eq!(s.events(&s.item_a), before, "只补了说明、结论没变：事件不撤销，关闭时刻不变");
    assert_eq!(s.retract_audits(), 0);
}

/// 期后修订单与后台更正走同一条重算路径（`corrections::pg::apply_correction`），同样适用：只改无关项，事件不变。
#[test]
fn t76_2_期后修订单只改无关项_事件同样不变() {
    let Some(s) = scene() else { return };
    s.import_early("uuid-t76-revision-1", 1, 30, &[&s.item_a.1]);
    let base = s.import_early("uuid-t76-revision-2", 2, 150, &[]);
    let before = s.events(&s.item_a);
    // 封账之后（业务日所在点检月最晚 31 天后封账，取 60 天后）
    let sealed = s.after_guard() + Duration::days(60);
    let wanted = std::collections::HashMap::from([(
        s.item_b.0,
        crate::monthly_package::WantedItem { status: Status::Normal, value: String::new(), note: "补一句说明".into() },
    )]);
    crate::monthly_package::pg::submit_post_close_revision(&mut s.fx.client(), base, &wanted, "封账后补说明", "测试修订人", &sealed).expect("期后修订");
    let source: String = s.fx.client().query_one("SELECT source FROM submissions WHERE id=$1", &[&s.current_early()]).unwrap().get(0);
    assert_eq!(source, crate::corrections::KIND_POST_CLOSE_REVISION);
    assert_eq!(s.events(&s.item_a), before, "期后修订单只改了无关的乙项，甲项的事件不许变");
    assert_eq!(s.retract_audits(), 0);
}

/// 旧 SQLite 版共用同一份观察口径（`events::observations_from_rows`），基本场景同样成立。
#[test]
fn t76_2_旧_sqlite_版_后台更正只改无关项_事件不变() {
    use crate::tests::{fixture, submission};
    let fx = fixture();
    let device = fx.device("101-01");
    let mut checks = crate::templates_store::current_items(&fx.connection, device.template_id.expect("绑定模板"))
        .expect("查点检项")
        .expect("有点检项")
        .into_iter()
        .filter(|item| item.fill_kind == FillKind::Check)
        .map(|item| (item.id, item.name));
    let (item_a, item_b) = (checks.next().expect("甲项"), checks.next().expect("乙项"));
    let day = crate::tests_audit::business_day();
    let at = |minutes: i64| shift_times(day, Shift::Early).starts_at + Duration::minutes(minutes);
    fx.import(&submission(&fx, &device, "uuid-t76-sqlite-1", day, Shift::Early, at(30), &[&item_a.1]));
    let mut second = submission(&fx, &device, "uuid-t76-sqlite-2", day, Shift::Early, at(150), &[]);
    if let Record::Submission { data, .. } = &mut second {
        data.version = 2;
        data.edit_reason = "本班内修改".into();
    }
    fx.import(&second);
    let events = || -> Vec<(i64, String, String, Option<String>)> {
        let mut statement =
            fx.connection.prepare("SELECT id, state, opened_at, closed_at FROM abnormal_events WHERE device_id=? AND item_id=? ORDER BY id").expect("查事件");
        statement
            .query_map(rusqlite::params![device.id, item_a.0], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .expect("查事件")
            .collect::<Result<_, _>>()
            .expect("查事件")
    };
    let before = events();
    assert_eq!((before.len(), before[0].1.as_str()), (1, "closed"));
    let base: i64 = fx.connection.query_row("SELECT id FROM submissions WHERE submission_uuid='uuid-t76-sqlite-2'", [], |r| r.get(0)).expect("第二版");
    let input = BTreeMap::from([(item_b.0, ItemInput { status: Status::Normal, value: String::new(), note: "补一句说明".into() })]);
    crate::corrections::correct_record(&fx.connection, base, &input, "测试更正", "设备员甲", &crate::tests_audit::after_guard(day)).expect("更正成功");
    assert_eq!(events(), before, "只改了无关的乙项，甲项的事件不许变");
}
