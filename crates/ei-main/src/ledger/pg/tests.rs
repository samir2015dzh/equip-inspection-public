//! 判定引擎的用例：用现行版的真实入口造多台设备多天的按时/提前/逾期/漏检/免检/封存/改判，核对逐班判定、归属与统计，
//! 核对漏检冻结的结果（这几条原先与旧 SQLite 版对拍，旧版删除前两版结果相同，已固化成写明的期望值，工单 #74④）；
//! 再测并发冻结只出一份结论、冻结与同班导入并发不误冻、同一班并发申报与并发改判只成功一次。
//!
//! 写明的期望值不能随运行的钟点变：这些用例的判定时刻一律取「昨天 23:50」（见 `tests_pgweb::settled_now`），
//! 期望行里的日期以运行当天为基准往前往后数（`{D-3}` 是三天前）。

use super::*;
use crate::ferry_import::Outcome;
use crate::ferry_import::pg::tests::{copy_tables, second_system_like};
use crate::ledger::{CompletionTally, ShiftLedger, ShiftState};
use crate::tests_expect::{Placeholders, Rows, assert_same_rows, owned, sealed, text_rows};
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_submission, settled_now, test_now};
use chrono::Duration;
use ei_core::calendar::{days_between, factory_now, inspection_month_of, moment_text, shift_times};
use std::sync::{Arc, Barrier};
use std::time::Instant;

const CODES: [&str; 5] = ["101-01", "101-02", "101-03", "101-04", "201-01"];

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

/// 造出来的场景。
struct Scene {
    /// 五台设备（场景改过班组、事业部之后的档案）
    devices: Vec<Device>,
    /// 导入的每条点检记录：（设备编号, 班次归属日, 班次）
    imported: Vec<(String, NaiveDate, Shift)>,
}

/// 造场景（全用现行版的真实入口）：5 台设备（含只检早班的、另一事业部的），backdate 天前建档；
/// 近 days 天每台每班随机：按时、提前填写、窗口后本班内逾期、班后迟交、超出迟交护栏（不算完成）、事后补报免检、什么都没有。
/// 另有：两台设班组、一台改应检班次、一台封存一段（事后补设，不追溯）、一台明天起闲置；收到过心跳（水位线在判定时刻 30 小时前）。
/// freeze 为真时：先冻结一轮，再让几班合格迟交晚到（改判），最后把一台设备调拨到别的事业部（归属按固化的算）。
/// `now` 是判定时刻（见 `tests_pgweb::settled_now`）；日期以运行当天为基准。
fn scenario(fx: &PgFixture, backdate: i64, days: i64, seed: u64, freeze: bool, now: &FactoryTime) -> Scene {
    let today = factory_now().date_naive();
    let mut client = fx.client();
    let mut admin = fx.test_db.migrator_client();
    let devices: Vec<Device> = CODES.iter().map(|code| fx.backdate(&fx.device(code), backdate)).collect();
    write_tx(&mut client, "场景主数据", |tx| {
        crate::devices::pg::set_team(tx, devices[0].id, "一班组", "测试")?;
        crate::devices::pg::set_team(tx, devices[1].id, "二班组", "测试")?;
        crate::devices::pg::set_shift_plan(tx, devices[1].id, "early,mid", today - Duration::days(4), "测试", "改两班")?;
        crate::devices::pg::set_status(tx, devices[2].id, "封存", today - Duration::days(6), Some(today - Duration::days(3)), "测试封存", "测试")?;
        crate::devices::pg::set_status(tx, devices[3].id, "闲置", today + Duration::days(1), None, "测试闲置", "测试")
    })
    .expect("场景主数据");
    // 改应检班次的登记时刻定在判定时刻：班次出结论之后才登记的改动不追溯，按真实时钟登记的话，
    // 它落在今天的哪个钟点不定，今天这几班用新安排还是旧安排会跟着变
    admin.execute("UPDATE device_shift_plans SET changed_at=$1 WHERE note='改两班'", &[&moment_text(now)]).expect("定登记时刻");
    admin
        .execute(
            "INSERT INTO ferry_link(id, last_heartbeat_at, collector_sent_at, watermark, unpacked_records) VALUES (1,$1,$1,$2,0)",
            &[&moment_text(now), &moment_text(&(*now - Duration::hours(30)))],
        )
        .expect("心跳与水位线");
    let devices: Vec<Device> = CODES.iter().map(|code| fx.device(code)).collect();
    let mut random = Lcg(seed);
    let mut skipped = Vec::new();
    let mut imported = Vec::new();
    let mut slot = 0;
    for day in days_between(today - Duration::days(days), today - Duration::days(1)) {
        for shift in SHIFTS_IN_ORDER {
            for device in &devices {
                slot += 1;
                let times = shift_times(day, shift);
                let roll = random.next() % 100;
                let received = match roll {
                    0..35 => Some(times.starts_at + Duration::minutes(30)),
                    35..45 => Some(times.starts_at - Duration::minutes(20)),
                    45..53 => Some(times.window_closes_at + Duration::minutes(10)),
                    53..60 => Some(times.ends_at + Duration::minutes(30)),
                    60..65 => Some(times.late_guard_ends_at + Duration::hours(1)),
                    65..72 => {
                        if times.ends_at < *now {
                            write_tx(&mut client, "免检申报", |tx| declare_exception(tx, device, day, shift, "停机维修", "测试设备员", now)).expect("事后补报");
                        }
                        None
                    }
                    _ => {
                        skipped.push((device.clone(), day, shift));
                        None
                    }
                };
                if let Some(received) = received.filter(|at| *at < *now - Duration::minutes(1)) {
                    let record = pg_submission(fx, device, &format!("uuid-ledger-{seed}-{slot:05}"), day, shift, received, &[]);
                    assert!(matches!(fx.import(&record), Outcome::Imported(..)));
                    imported.push((device.code.clone(), day, shift));
                }
            }
        }
    }
    if freeze {
        freeze_missed_shifts(&mut client, now).expect("冻结");
        // 被冻结的班有几班收到护栏内的合格迟交（摆渡晚到）：改判为逾期补填
        for (index, (device, day, shift)) in skipped.iter().enumerate().filter(|(i, _)| i % 4 == 0) {
            let received = shift_times(*day, *shift).ends_at + Duration::minutes(50);
            if received < *now - Duration::minutes(1) {
                let record = pg_submission(fx, device, &format!("uuid-ledger-late-{seed}-{index:05}"), *day, *shift, received, &[]);
                assert!(matches!(fx.import(&record), Outcome::Imported(..)));
                imported.push((device.code.clone(), *day, *shift));
            }
        }
    }
    admin.execute("UPDATE devices SET division='调入事业部' WHERE id=$1", &[&devices[4].id]).expect("调拨");
    Scene { devices: CODES.iter().map(|code| fx.device(code)).collect(), imported }
}

/// 封账月的汇总包行（冻结出封账后漏检时要被标为待出修订版）。
fn sealed_month_package(fx: &PgFixture, day: NaiveDate) {
    fx.test_db
        .migrator_client()
        .execute(
            "INSERT INTO monthly_packages(month_label, filename, generated_at, generated_by) VALUES ($1,'v1.xlsx','x','测试')",
            &[&inspection_month_of(day).label()],
        )
        .expect("汇总包");
}

fn sorted(mut rows: Rows) -> Rows {
    rows.sort();
    rows
}

/// 逐班判定表：每台设备每天一行 [设备编号, 日期, 晚班, 早班, 中班]，格子里是状态名，有提交的再带「·几版」。
fn state_grid(ledger: &ShiftLedger, devices: &[Device], first: NaiveDate, last: NaiveDate, now: &FactoryTime) -> Rows {
    let mut grid = Vec::new();
    for device in devices {
        for day in days_between(first, last) {
            let mut row = vec![device.code.clone(), day.to_string()];
            for shift in SHIFTS_IN_ORDER {
                let versions = ledger.record(device.id, day, shift).map(|record| format!("·{}版", record.version_count)).unwrap_or_default();
                row.push(format!("{}{versions}", ledger.state(device, day, shift, now).label().0));
            }
            grid.push(row);
        }
    }
    grid
}

/// 把（设备号, 班次, 日期, 附带几列）里「同一台同一班、连续几天附带列都一样」的并成一行：[设备编号, 班次, 起日, 止日, 附带几列…]。
fn day_runs(devices: &[Device], mut cells: Vec<(i64, &'static str, NaiveDate, Vec<String>)>) -> Rows {
    cells.sort();
    let mut runs: Vec<(i64, &'static str, NaiveDate, NaiveDate, Vec<String>)> = Vec::new();
    for (id, shift, day, extra) in cells {
        match runs.last_mut() {
            Some(last) if last.0 == id && last.1 == shift && last.4 == extra && last.3 + Duration::days(1) == day => last.3 = day,
            _ => runs.push((id, shift, day, day, extra)),
        }
    }
    runs.into_iter()
        .map(|(id, shift, first, last, extra)| {
            let code = devices.iter().find(|device| device.id == id).map(|device| device.code.clone()).expect("场景里的设备");
            let mut row = vec![code, shift.to_string(), first.to_string(), last.to_string()];
            row.extend(extra);
            row
        })
        .collect()
}

/// 每班结论归到哪个事业部/班组，连续几天相同的并成一行：[设备编号, 班次, 起日, 止日, 事业部/班组]。
fn attribution_runs(ledger: &ShiftLedger, devices: &[Device], first: NaiveDate, last: NaiveDate, now: &FactoryTime) -> Rows {
    let mut cells = Vec::new();
    for device in devices {
        for day in days_between(first, last) {
            for shift in SHIFTS_IN_ORDER {
                let (division, team) = ledger.attribution(device, day, shift, ledger.state(device, day, shift, now));
                cells.push((device.id, shift.key(), day, vec![format!("{division}/{team}")]));
            }
        }
    }
    day_runs(devices, cells)
}

/// 统计的计数：[口径, 名称, 按时（含提前）, 其中提前, 逾期补填, 漏检, 摆渡失败待核, 免检（已申报）, 免检（事后补报）, 免检（设备状态）]。
/// 口径依次是每台设备、每个事业部、每个（事业部/班组）、合计。
fn tally_rows(devices: &[Device], tally: &PeriodTally) -> Rows {
    let row = |scope: &str, name: String, t: &CompletionTally| {
        let mut row = vec![scope.to_string(), name];
        row.extend([t.on_time, t.early, t.late, t.missing, t.ferry_failed, t.exempt_declared, t.exempt_backfilled, t.exempt_device_status].map(|n| n.to_string()));
        row
    };
    let mut rows = Vec::new();
    for device in devices {
        if let Some(t) = tally.by_device.get(&device.id) {
            rows.push(row("设备", device.code.clone(), t));
        }
    }
    rows.extend(tally.by_division.iter().map(|(division, t)| row("事业部", division.clone(), t)));
    rows.extend(tally.by_team.iter().map(|((division, team), t)| row("班组", format!("{division}/{team}"), t)));
    rows.push(row("合计", "-".into(), &tally.overall));
    rows
}

/// 统计里按设备列出的明细：[设备编号, 日期, 班次, 状态名]。
fn detail_rows(devices: &[Device], tally: &PeriodTally) -> Rows {
    let mut rows = Vec::new();
    for device in devices {
        if let Some(t) = tally.by_device.get(&device.id) {
            rows.extend(t.details.iter().map(|d| vec![device.code.clone(), d.biz_date.clone(), d.shift_key.to_string(), d.state_label.to_string()]));
        }
    }
    sorted(rows)
}

/// 统计明细该有哪些：判定表里逾期补填、漏检、摆渡失败待核、事后补报这四种状态的格子，一格一条
/// （周报、月报要「列出哪台、漏了几班、逾期几班」，业务规格 第 10 条）。`counted` 说这台设备这一天计不计入。
fn details_in_grid(grid: &Rows, counted: impl Fn(&str, NaiveDate) -> bool) -> Rows {
    let listed = [ShiftState::Late, ShiftState::Missing, ShiftState::FerryFailed, ShiftState::ExemptBackfilled].map(|state| state.label().0);
    let mut rows = Vec::new();
    for row in grid {
        let day: NaiveDate = row[1].parse().expect("日期");
        for (shift, cell) in SHIFTS_IN_ORDER.iter().zip(&row[2..]) {
            let label = listed.iter().find(|label| cell.starts_with(**label));
            if let Some(label) = label.filter(|_| counted(&row[0], day)) {
                rows.push(vec![row[0].clone(), row[1].clone(), shift.key().to_string(), label.to_string()]);
            }
        }
    }
    sorted(rows)
}

/// 逐班判定与统计的口径（业务规格 第 7 条逐班判定与漏检冻结、第 8 条免检、第 9 条应检班次、第 10 条统计；
/// #4 第 8 条结论归属按当时固化的事业部/班组算；#30② 摆渡积压；原工单 #43）。
/// 场景见 [`scenario`]（先冻结一轮，再有合格迟交改判，最后一台设备调拨）。逐项核对：
/// 判定表（5 台设备、12 天前到明天，每天晚/早/中三班）、每班归属、各口径计数、明细、按可见起始日统计。
#[test]
fn 逐班判定与统计_判定表_归属_各口径计数与明细逐项与期望相符() {
    let Some(fx) = pg_fixture() else { return };
    let now = settled_now();
    let today = factory_now().date_naive();
    let devices = scenario(&fx, 14, 10, 20261213, true, &now).devices;
    let mut client = fx.client();
    let (first, last) = (today - Duration::days(12), today + Duration::days(1));
    let ledger = load(&mut client, devices.clone(), first, last).unwrap();
    assert_eq!(ledger.ferry_watermark, Some(now - Duration::hours(30)), "摆渡水位线");
    let expect = Placeholders::new(today);
    // 判定表：[设备编号, 日期, 晚班, 早班, 中班]。101-02 四天前改成只检早班、中班（登记在判定时刻，只管之后出结论的班）；
    // 101-03 的封存是事后补设的，不追溯；101-04 只检早班，明天起闲置；201-01 是另一个事业部的
    let grid = state_grid(&ledger, &devices, first, last, &now);
    expect.assert_given(
        "逐班判定",
        &grid,
        &[
            &["101-01", "{D-12}", "漏检", "漏检", "漏检"],
            &["101-01", "{D-11}", "漏检", "漏检", "漏检"],
            &["101-01", "{D-10}", "已检·按时·1版", "已检·按时·1版", "已检·按时·1版"],
            &["101-01", "{D-9}", "已检·按时·1版", "已检·按时·1版", "免检（事后补报）"],
            &["101-01", "{D-8}", "已检·提前填写·1版", "漏检·1版", "已检·按时·1版"],
            &["101-01", "{D-7}", "漏检·1版", "已检·提前填写·1版", "已检·逾期补填·1版"],
            &["101-01", "{D-6}", "已检·按时·1版", "已检·按时·1版", "已检·提前填写·1版"],
            &["101-01", "{D-5}", "已检·按时·1版", "已检·提前填写·1版", "已检·提前填写·1版"],
            &["101-01", "{D-4}", "已检·按时·1版", "已检·逾期补填·1版", "已检·按时·1版"],
            &["101-01", "{D-3}", "已检·按时·1版", "已检·按时·1版", "已检·逾期补填·1版"],
            &["101-01", "{D-2}", "已检·提前填写·1版", "已检·提前填写·1版", "已检·逾期补填·1版"],
            &["101-01", "{D-1}", "已检·按时·1版", "已检·提前填写·1版", "未按时·待补填"],
            &["101-01", "{D}", "未到班次", "未到班次", "未到班次"],
            &["101-01", "{D+1}", "未到班次", "未到班次", "未到班次"],
            &["101-02", "{D-12}", "漏检", "漏检", "漏检"],
            &["101-02", "{D-11}", "漏检", "漏检", "漏检"],
            &["101-02", "{D-10}", "已检·按时·1版", "免检（事后补报）", "已检·逾期补填·1版"],
            &["101-02", "{D-9}", "漏检", "漏检", "漏检·1版"],
            &["101-02", "{D-8}", "已检·按时·1版", "已检·逾期补填·1版", "已检·按时·1版"],
            &["101-02", "{D-7}", "已检·按时·1版", "已检·按时·1版", "已检·按时·1版"],
            &["101-02", "{D-6}", "已检·逾期补填·1版", "漏检", "已检·按时·1版"],
            &["101-02", "{D-5}", "已检·提前填写·1版", "已检·逾期补填·1版", "已检·按时·1版"],
            &["101-02", "{D-4}", "已检·逾期补填·1版", "已检·按时·1版", "已检·逾期补填·1版"],
            &["101-02", "{D-3}", "已检·按时·1版", "已检·提前填写·1版", "已检·逾期补填·1版"],
            &["101-02", "{D-2}", "已检·按时·1版", "免检（事后补报）", "已检·提前填写·1版"],
            &["101-02", "{D-1}", "已检·按时·1版", "已检·逾期补填·1版", "未按时·待补填"],
            &["101-02", "{D}", "本班不检", "未到班次", "未到班次"],
            &["101-02", "{D+1}", "本班不检", "未到班次", "未到班次"],
            &["101-03", "{D-12}", "本班不检", "漏检", "漏检"],
            &["101-03", "{D-11}", "本班不检", "漏检", "漏检"],
            &["101-03", "{D-10}", "已检·按时·1版", "已检·逾期补填·1版", "已检·按时·1版"],
            &["101-03", "{D-9}", "已检·提前填写·1版", "已检·提前填写·1版", "已检·按时·1版"],
            &["101-03", "{D-8}", "已检·逾期补填·1版", "已检·提前填写·1版", "已检·按时·1版"],
            &["101-03", "{D-7}", "已检·逾期补填·1版", "已检·按时·1版", "已检·逾期补填·1版"],
            &["101-03", "{D-6}", "本班不检", "免检（事后补报）", "已检·按时·1版"],
            &["101-03", "{D-5}", "已检·逾期补填·1版", "免检（事后补报）", "漏检"],
            &["101-03", "{D-4}", "已检·按时·1版", "已检·提前填写·1版", "免检（事后补报）"],
            &["101-03", "{D-3}", "已检·逾期补填·1版", "已检·逾期补填·1版", "漏检·1版"],
            &["101-03", "{D-2}", "已检·逾期补填·1版", "已检·按时·1版", "已检·逾期补填·1版"],
            &["101-03", "{D-1}", "已检·按时·1版", "待摆渡确认", "已检·按时·1版"],
            &["101-03", "{D}", "本班不检", "未到班次", "未到班次"],
            &["101-03", "{D+1}", "本班不检", "未到班次", "未到班次"],
            &["101-04", "{D-12}", "本班不检", "漏检", "本班不检"],
            &["101-04", "{D-11}", "本班不检", "漏检", "本班不检"],
            &["101-04", "{D-10}", "已检·按时·1版", "免检（事后补报）", "已检·提前填写·1版"],
            &["101-04", "{D-9}", "已检·逾期补填·1版", "已检·按时·1版", "已检·按时·1版"],
            &["101-04", "{D-8}", "本班不检", "已检·逾期补填·1版", "已检·逾期补填·1版"],
            &["101-04", "{D-7}", "已检·提前填写·1版", "已检·提前填写·1版", "本班不检"],
            &["101-04", "{D-6}", "已检·按时·1版", "已检·按时·1版", "已检·按时·1版"],
            &["101-04", "{D-5}", "已检·按时·1版", "漏检", "本班不检"],
            &["101-04", "{D-4}", "本班不检", "漏检", "本班不检"],
            &["101-04", "{D-3}", "本班不检", "已检·提前填写·1版", "已检·逾期补填·1版"],
            &["101-04", "{D-2}", "已检·按时·1版", "已检·按时·1版", "已检·按时·1版"],
            &["101-04", "{D-1}", "已检·提前填写·1版", "已检·提前填写·1版", "已检·按时·1版"],
            &["101-04", "{D}", "本班不检", "未到班次", "本班不检"],
            &["101-04", "{D+1}", "免检（设备状态）", "免检（设备状态）", "免检（设备状态）"],
            &["201-01", "{D-12}", "漏检", "漏检", "漏检"],
            &["201-01", "{D-11}", "漏检", "漏检", "漏检"],
            &["201-01", "{D-10}", "已检·逾期补填·1版", "已检·提前填写·1版", "漏检"],
            &["201-01", "{D-9}", "免检（事后补报）", "已检·逾期补填·1版", "已检·按时·1版"],
            &["201-01", "{D-8}", "漏检", "已检·逾期补填·1版", "漏检"],
            &["201-01", "{D-7}", "已检·按时·1版", "已检·按时·1版", "漏检"],
            &["201-01", "{D-6}", "已检·逾期补填·1版", "免检（事后补报）", "已检·按时·1版"],
            &["201-01", "{D-5}", "免检（事后补报）", "已检·按时·1版", "已检·逾期补填·1版"],
            &["201-01", "{D-4}", "已检·逾期补填·1版", "漏检·1版", "已检·逾期补填·1版"],
            &["201-01", "{D-3}", "已检·逾期补填·1版", "漏检", "漏检"],
            &["201-01", "{D-2}", "漏检", "已检·逾期补填·1版", "待摆渡确认"],
            &["201-01", "{D-1}", "待摆渡确认", "已检·提前填写·1版", "已检·逾期补填·1版"],
            &["201-01", "{D}", "未到班次", "未到班次", "未到班次"],
            &["201-01", "{D+1}", "未到班次", "未到班次", "未到班次"],
        ],
    );
    // 场景确实覆盖到了各种状态
    for state in [
        ShiftState::OnTime,
        ShiftState::Early,
        ShiftState::Late,
        ShiftState::Missing,
        ShiftState::ExemptBackfilled,
        ShiftState::ExemptDeviceStatus,
        ShiftState::NotRequired,
        ShiftState::AwaitingFerry,
    ] {
        assert!(grid.iter().any(|row| row[2..].iter().any(|cell| cell.starts_with(state.label().0))), "场景里应有 {state:?}");
    }
    // 每班归属：[设备编号, 班次, 起日, 止日, 事业部/班组]。201-01 调拨之前已冻结的漏检留在原事业部，之后才出结论的班记新事业部
    expect.assert_given(
        "每班归属",
        &attribution_runs(&ledger, &devices, first, last, &now),
        &[
            &["101-01", "night", "{D-12}", "{D+1}", "精密加工事业部/一班组"],
            &["101-01", "early", "{D-12}", "{D+1}", "精密加工事业部/一班组"],
            &["101-01", "mid", "{D-12}", "{D+1}", "精密加工事业部/一班组"],
            &["101-02", "night", "{D-12}", "{D+1}", "精密加工事业部/二班组"],
            &["101-02", "early", "{D-12}", "{D+1}", "精密加工事业部/二班组"],
            &["101-02", "mid", "{D-12}", "{D+1}", "精密加工事业部/二班组"],
            &["101-03", "night", "{D-12}", "{D+1}", "精密加工事业部/乙班组"],
            &["101-03", "early", "{D-12}", "{D+1}", "精密加工事业部/乙班组"],
            &["101-03", "mid", "{D-12}", "{D+1}", "精密加工事业部/乙班组"],
            &["101-04", "night", "{D-12}", "{D+1}", "精密加工事业部/乙班组"],
            &["101-04", "early", "{D-12}", "{D+1}", "精密加工事业部/乙班组"],
            &["101-04", "mid", "{D-12}", "{D+1}", "精密加工事业部/乙班组"],
            &["201-01", "night", "{D-12}", "{D-11}", "调入事业部/丙班组"],
            &["201-01", "night", "{D-10}", "{D-2}", "重型装配事业部/丙班组"],
            &["201-01", "night", "{D-1}", "{D+1}", "调入事业部/丙班组"],
            &["201-01", "early", "{D-12}", "{D-11}", "调入事业部/丙班组"],
            &["201-01", "early", "{D-10}", "{D-1}", "重型装配事业部/丙班组"],
            &["201-01", "early", "{D}", "{D+1}", "调入事业部/丙班组"],
            &["201-01", "mid", "{D-12}", "{D-10}", "调入事业部/丙班组"],
            &["201-01", "mid", "{D-9}", "{D-3}", "重型装配事业部/丙班组"],
            &["201-01", "mid", "{D-2}", "{D-2}", "调入事业部/丙班组"],
            &["201-01", "mid", "{D-1}", "{D-1}", "重型装配事业部/丙班组"],
            &["201-01", "mid", "{D}", "{D+1}", "调入事业部/丙班组"],
        ],
    );
    // 各口径计数（列见 tally_rows）
    let tally = tally_period(&mut client, devices.clone(), first, last, &now).unwrap();
    expect.assert_given(
        "统计",
        &tally_rows(&devices, &tally),
        &[
            &["设备", "101-01", "22", "8", "4", "8", "0", "0", "1", "0"],
            &["设备", "101-02", "15", "3", "8", "10", "0", "0", "2", "0"],
            &["设备", "101-03", "14", "4", "9", "6", "0", "0", "3", "0"],
            &["设备", "101-04", "17", "6", "4", "4", "0", "0", "1", "3"],
            &["设备", "201-01", "7", "2", "10", "14", "0", "0", "3", "0"],
            &["事业部", "精密加工事业部", "68", "21", "25", "28", "0", "0", "7", "3"],
            &["事业部", "调入事业部", "0", "0", "0", "7", "0", "0", "0", "0"],
            &["事业部", "重型装配事业部", "7", "2", "10", "7", "0", "0", "3", "0"],
            &["班组", "精密加工事业部/一班组", "22", "8", "4", "8", "0", "0", "1", "0"],
            &["班组", "精密加工事业部/乙班组", "31", "10", "13", "10", "0", "0", "4", "3"],
            &["班组", "精密加工事业部/二班组", "15", "3", "8", "10", "0", "0", "2", "0"],
            &["班组", "调入事业部/丙班组", "0", "0", "0", "7", "0", "0", "0", "0"],
            &["班组", "重型装配事业部/丙班组", "7", "2", "10", "7", "0", "0", "3", "0"],
            &["合计", "-", "75", "23", "35", "42", "0", "0", "10", "3"],
        ],
    );
    assert_same_rows("统计明细", &detail_rows(&devices, &tally), &details_in_grid(&grid, |_, _| true));
    // 各事业部只看自己名下的班次：每班恰好归一个事业部，逐个事业部数出来的与全厂表里那一行逐字相同、合计相加等于全厂合计。
    // 201-01 的结论一段记在「重型装配」、一段记在「调入」名下，两边各数各的那一段（#4 第 8 条；用户 2026-12-30 定：原事业部过去的报表照列）
    let mut added = [0; 4];
    for (division, whole) in &tally.by_division {
        let view = crate::pilot::pg::shift_view(&mut client, &crate::scope::Scope::divisions(vec![division.clone()])).unwrap();
        let own = tally_period_visible(&mut client, devices.clone(), first, last, &now, &view).unwrap();
        let numbers = |t: &CompletionTally| [t.on_time, t.late, t.missing, t.exempt_backfilled];
        assert_eq!(own.by_division.len(), 1, "{division} 只看得到自己名下的班次");
        assert_eq!(numbers(&own.overall), numbers(whole), "{division}");
        assert_eq!(own.by_device.values().map(|t| t.missing).sum::<i64>(), whole.missing, "{division} 逐台相加");
        added.iter_mut().zip(numbers(&own.overall)).for_each(|(sum, n)| *sum += n);
    }
    assert_eq!(added, [75, 35, 42, 10], "各事业部相加等于全厂合计");
}

/// 漏检冻结的口径（业务规格 第 7 条：应检而没有提交、也没有免检的班次，出结论后冻结为漏检；封账后才判出的记期后调整，
/// 并把该月汇总包标为待出修订版；#30② 摆渡积压超时的冻结为「摆渡失败待核」；原工单 #43）。
/// 场景：往回看 40 天，只有近 8 天有提交，没有先冻结过。逐项核对：待冻结名单、冻结出的结论、期后调整、汇总包标记、冻结后的统计。
#[test]
fn 漏检冻结_冻结出的结论逐行与期望相符_封账后判出的记期后调整_再跑一轮不重复() {
    let Some(fx) = pg_fixture() else { return };
    let now = settled_now();
    let today = factory_now().date_naive();
    // 往回看 40 天：最早那段一定落在已封账的点检月里
    let first_day = today - Duration::days(40);
    assert!(sealed(first_day, &now));
    let Scene { devices, imported } = scenario(&fx, 45, 8, 7, false, &now);
    let imported_by = factory_now();
    sealed_month_package(&fx, first_day);
    let mut client = fx.client();
    let expect = Placeholders::new(today);
    // 待冻结的班次：[设备编号, 班次, 起日, 止日]（连续几天的并成一行）
    let unfrozen = unfrozen_missing_shifts(&mut client, &now, first_day, today).unwrap();
    expect.assert_given(
        "待冻结的班次",
        &day_runs(&devices, unfrozen.iter().map(|(device, day, shift)| (device.id, shift.key(), *day, Vec::new())).collect()),
        &[
            &["101-01", "night", "{D-40}", "{D-7}"],
            &["101-01", "early", "{D-40}", "{D-9}"],
            &["101-01", "early", "{D-5}", "{D-4}"],
            &["101-01", "mid", "{D-40}", "{D-8}"],
            &["101-01", "mid", "{D-3}", "{D-3}"],
            &["101-02", "night", "{D-40}", "{D-9}"],
            &["101-02", "early", "{D-40}", "{D-7}"],
            &["101-02", "mid", "{D-40}", "{D-8}"],
            &["101-02", "mid", "{D-4}", "{D-3}"],
            &["101-03", "early", "{D-40}", "{D-8}"],
            &["101-03", "early", "{D-4}", "{D-2}"],
            &["101-03", "mid", "{D-40}", "{D-9}"],
            &["101-03", "mid", "{D-6}", "{D-6}"],
            &["101-04", "early", "{D-40}", "{D-9}"],
            &["101-04", "early", "{D-7}", "{D-6}"],
            &["201-01", "night", "{D-40}", "{D-9}"],
            &["201-01", "night", "{D-6}", "{D-5}"],
            &["201-01", "early", "{D-40}", "{D-8}"],
            &["201-01", "early", "{D-5}", "{D-5}"],
            &["201-01", "early", "{D-3}", "{D-2}"],
            &["201-01", "mid", "{D-40}", "{D-9}"],
            &["201-01", "mid", "{D-6}", "{D-6}"],
            &["201-01", "mid", "{D-3}", "{D-3}"],
        ],
    );
    /// 上面这些区间加起来的班次数
    const FROZEN_SHIFTS: usize = 410;
    assert_eq!(unfrozen.len(), FROZEN_SHIFTS);
    assert_eq!(freeze_missed_shifts_since(&mut client, &now, Some(first_day)).unwrap(), FROZEN_SHIFTS);
    // 冻结出的结论：[设备编号, 班次, 起日, 止日, 固化的事业部, 固化的班组, 结论]。
    // 前天早班有两班冻结为「摆渡失败待核」（#30②：可能还压在摆渡途中、且积压超过时限的，单列，不混入漏检）
    let verdicts = client
        .query("SELECT device_id, biz_date, shift_key, division, team, state FROM missed_shift_verdicts", &[])
        .unwrap()
        .iter()
        .map(|row| {
            let shift = SHIFTS_IN_ORDER.into_iter().find(|shift| shift.key() == row.get::<_, String>(2)).expect("班次键");
            (row.get(0), shift.key(), row.get::<_, String>(1).parse::<NaiveDate>().expect("日期"), vec![row.get(3), row.get(4), row.get(5)])
        })
        .collect();
    expect.assert_given(
        "冻结出的结论",
        &day_runs(&devices, verdicts),
        &[
            &["101-01", "night", "{D-40}", "{D-7}", "精密加工事业部", "一班组", "missing"],
            &["101-01", "early", "{D-40}", "{D-9}", "精密加工事业部", "一班组", "missing"],
            &["101-01", "early", "{D-5}", "{D-4}", "精密加工事业部", "一班组", "missing"],
            &["101-01", "mid", "{D-40}", "{D-8}", "精密加工事业部", "一班组", "missing"],
            &["101-01", "mid", "{D-3}", "{D-3}", "精密加工事业部", "一班组", "missing"],
            &["101-02", "night", "{D-40}", "{D-9}", "精密加工事业部", "二班组", "missing"],
            &["101-02", "early", "{D-40}", "{D-7}", "精密加工事业部", "二班组", "missing"],
            &["101-02", "mid", "{D-40}", "{D-8}", "精密加工事业部", "二班组", "missing"],
            &["101-02", "mid", "{D-4}", "{D-3}", "精密加工事业部", "二班组", "missing"],
            &["101-03", "early", "{D-40}", "{D-8}", "精密加工事业部", "乙班组", "missing"],
            &["101-03", "early", "{D-4}", "{D-3}", "精密加工事业部", "乙班组", "missing"],
            &["101-03", "early", "{D-2}", "{D-2}", "精密加工事业部", "乙班组", "ferry_failed"],
            &["101-03", "mid", "{D-40}", "{D-9}", "精密加工事业部", "乙班组", "missing"],
            &["101-03", "mid", "{D-6}", "{D-6}", "精密加工事业部", "乙班组", "missing"],
            &["101-04", "early", "{D-40}", "{D-9}", "精密加工事业部", "乙班组", "missing"],
            &["101-04", "early", "{D-7}", "{D-6}", "精密加工事业部", "乙班组", "missing"],
            &["201-01", "night", "{D-40}", "{D-9}", "调入事业部", "丙班组", "missing"],
            &["201-01", "night", "{D-6}", "{D-5}", "调入事业部", "丙班组", "missing"],
            &["201-01", "early", "{D-40}", "{D-8}", "调入事业部", "丙班组", "missing"],
            &["201-01", "early", "{D-5}", "{D-5}", "调入事业部", "丙班组", "missing"],
            &["201-01", "early", "{D-3}", "{D-3}", "调入事业部", "丙班组", "missing"],
            &["201-01", "early", "{D-2}", "{D-2}", "调入事业部", "丙班组", "ferry_failed"],
            &["201-01", "mid", "{D-40}", "{D-9}", "调入事业部", "丙班组", "missing"],
            &["201-01", "mid", "{D-6}", "{D-6}", "调入事业部", "丙班组", "missing"],
            &["201-01", "mid", "{D-3}", "{D-3}", "调入事业部", "丙班组", "missing"],
        ],
    );
    // 期后调整（封账后影响该点检月的每一件事都记一条）：
    //   - 冻结的班次里，所在点检月在判定时刻已封账的，每班一条「封账后判出的漏检」；
    //   - 场景里导入的记录，所在点检月在导入时已封账的，每条一条「封账后到达的点检记录」。
    // 哪些月已封账随运行当天的日期而定，所以这里按规则从上面核对过的结论与导入清单推出期望行
    let mut adjustments: Rows = Vec::new();
    for (device, day, shift) in unfrozen.iter().filter(|(_, day, _)| sealed(*day, &now)) {
        let detail = format!("{} {} {day} {}：封账后才判出漏检（摆渡数据晚到或断流补判后冻结）", device.code, device.name, shift.name());
        adjustments.push(vec![inspection_month_of(*day).label(), "封账后判出的漏检".into(), detail, "系统定时判定（漏检冻结）".into()]);
    }
    for (code, day, shift) in imported.iter().filter(|(_, day, _)| sealed(*day, &imported_by)) {
        let detail = format!("{code} {day} {} 第 1 版", shift.name());
        adjustments.push(vec![inspection_month_of(*day).label(), "封账后到达的点检记录".into(), detail, "系统导入".into()]);
    }
    assert!(adjustments.iter().any(|row| row[1] == "封账后判出的漏检"), "40 天前那段一定在已封账的月里");
    assert_same_rows("期后调整", &text_rows(&mut client, "SELECT month_label, kind, detail, actor FROM post_close_adjustments"), &sorted(adjustments));
    expect.assert_rows(&mut client, "封账月汇总包标为待出修订版", "SELECT month_label, CAST(stale AS TEXT) FROM monthly_packages", &[&["{点检月 D-40}", "1"]]);
    // 冻结之后的统计（列见 tally_rows）；再跑一轮什么都不冻
    let tally = tally_period(&mut client, devices.clone(), first_day, today, &now).unwrap();
    expect.assert_given(
        "冻结后的统计",
        &tally_rows(&devices, &tally),
        &[
            &["设备", "101-01", "9", "3", "6", "102", "0", "0", "1", "0"],
            &["设备", "101-02", "16", "3", "2", "101", "0", "0", "0", "0"],
            &["设备", "101-03", "8", "0", "6", "68", "1", "0", "1", "0"],
            &["设备", "101-04", "9", "2", "4", "34", "0", "0", "1", "0"],
            &["设备", "201-01", "8", "1", "7", "103", "1", "0", "1", "0"],
            &["事业部", "精密加工事业部", "42", "8", "18", "305", "1", "0", "3", "0"],
            &["事业部", "调入事业部", "0", "0", "0", "103", "1", "0", "0", "0"],
            &["事业部", "重型装配事业部", "8", "1", "7", "0", "0", "0", "1", "0"],
            &["班组", "精密加工事业部/一班组", "9", "3", "6", "102", "0", "0", "1", "0"],
            &["班组", "精密加工事业部/乙班组", "17", "2", "10", "102", "1", "0", "2", "0"],
            &["班组", "精密加工事业部/二班组", "16", "3", "2", "101", "0", "0", "0", "0"],
            &["班组", "调入事业部/丙班组", "0", "0", "0", "103", "1", "0", "0", "0"],
            &["班组", "重型装配事业部/丙班组", "8", "1", "7", "0", "0", "0", "1", "0"],
            &["合计", "-", "50", "9", "25", "408", "2", "0", "4", "0"],
        ],
    );
    assert_eq!(freeze_missed_shifts(&mut client, &now).unwrap(), 0);
    assert!(unfrozen_missing_shifts(&mut client, &now, first_day, today).unwrap().is_empty());
}

/// 几个执行者同时冻结同一批班次：合起来只冻结一遍，结论与期后调整都和单个执行者冻结的一样。
/// 对照是同一份数据抄到另一套库里、由单个执行者冻结出来的结果（单个执行者冻结得对不对由上一条用例守）。
#[test]
fn 两个执行者同时冻结_结论与期后调整都只有一份() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let now = settled_now();
    let first_day = factory_now().date_naive() - Duration::days(40);
    scenario(&fx, 45, 4, 99, false, &now);
    sealed_month_package(&fx, first_day);
    let Some(single) = second_system_like(&fx) else { return };
    copy_tables(db, &single.test_db, &["submissions", "shift_exceptions", "ferry_link", "post_close_adjustments"]);
    let mut single_client = single.test_db.app_client();
    let expected = freeze_missed_shifts_since(&mut single_client, &now, Some(first_day)).unwrap();
    assert!(expected > 100, "40 天往回看，漏检不少：{expected}");
    let threads = 3;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let (barrier, mut client) = (barrier.clone(), db.app_client());
            std::thread::spawn(move || {
                barrier.wait();
                freeze_missed_shifts_since(&mut client, &now, Some(first_day)).unwrap()
            })
        })
        .collect();
    let total: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(total, expected, "几个执行者合起来只冻结一遍");
    let mut client = db.app_client();
    const VERDICTS: &str = "SELECT CAST(device_id AS TEXT), biz_date, shift_key, division, team, state FROM missed_shift_verdicts";
    const ADJUSTMENTS: &str = "SELECT month_label, kind, detail, actor FROM post_close_adjustments";
    assert_same_rows("冻结出的结论", &text_rows(&mut client, VERDICTS), &text_rows(&mut single_client, VERDICTS));
    assert_same_rows("期后调整不重复记", &text_rows(&mut client, ADJUSTMENTS), &text_rows(&mut single_client, ADJUSTMENTS));
}

#[test]
fn 冻结与同一班的记录刚好导入并发_锁下复核不误冻() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let device = fx.backdate(&fx.device("101-01"), 5);
    let now = test_now();
    let yesterday = now.date_naive() - Duration::days(1);
    let mut client = db.app_client();
    // 计算段：此刻昨天三班都没有提交，都在待冻结名单里
    let candidates = unfrozen_missing_shifts(&mut client, &now, yesterday, yesterday).unwrap();
    assert_eq!(candidates.len(), 3);
    // 导入方：锁住设备、插入昨天早班的按时提交，等冻结方开始写之后再提交
    let barrier = Arc::new(Barrier::new(2));
    let importer = {
        let (barrier, mut client) = (barrier.clone(), db.app_client());
        let device_id = device.id;
        std::thread::spawn(move || {
            let mut tx = client.transaction().unwrap();
            assert!(lock_device(&mut tx, device_id).unwrap());
            let received = moment_text(&(shift_times(yesterday, Shift::Early).starts_at + Duration::minutes(30)));
            tx.execute(
                "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, imported_at, source, division) \
                 VALUES ('uuid-race-0001',$1,$2,'early',1,'current','甲',$3,'on_time',$3,$4,'一部')",
                &[&device_id, &yesterday.to_string(), &received, &crate::ledger::SOURCE_COLLECTOR],
            )
            .unwrap();
            barrier.wait();
            std::thread::sleep(std::time::Duration::from_millis(400));
            tx.commit().unwrap();
        })
    };
    barrier.wait();
    let started = Instant::now();
    let frozen = write_tx(&mut client, "漏检冻结", |tx| freeze_batch(tx, &candidates, &now)).unwrap();
    assert!(started.elapsed() >= std::time::Duration::from_millis(300), "冻结方在设备锁上等到导入提交");
    importer.join().unwrap();
    assert_eq!(frozen, 2, "早班在锁下复核时已有提交，不冻结");
    assert_eq!(text_rows(&mut client, "SELECT shift_key FROM missed_shift_verdicts"), owned(&[&["mid"], &["night"]]));
    let ledger = load(&mut client, vec![device.clone()], yesterday, yesterday).unwrap();
    assert_eq!(ledger.state(&device, yesterday, Shift::Early, &now), ShiftState::OnTime);
}

/// 后台免检申报的口径（业务规格 第 8 条②：已经过去的班次算事后补报，把已冻结的漏检改判并留痕；
/// 还没到的班次最远只能申报到明天；同一班不能重复申报；原因必填；原工单 #43）。
/// 设备在判定时刻 5 天前建档，先冻结一轮；期望行里的日期以判定时刻那天为基准（{D-2} 是它的两天前）。
#[test]
fn 免检申报与漏检改判_各种申报的结果与留痕逐项与期望相符_同一班并发申报只成功一次() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let now = settled_now();
    let device = fx.set_created_at(&fx.device("101-01"), &(now - Duration::days(5)));
    let judged_day = now.date_naive();
    let two_days_ago = judged_day - Duration::days(2);
    let tomorrow = judged_day + Duration::days(1);
    let mut client = db.app_client();
    freeze_missed_shifts(&mut client, &now).unwrap();
    let cases: [(NaiveDate, Shift, &str, Result<&str, &str>); 4] = [
        (two_days_ago, Shift::Mid, "停机维修", Ok("事后补报")),
        (two_days_ago, Shift::Mid, "重复", Err("这一班已经有免检申报了，不用重复申报")),
        (tomorrow, Shift::Early, "计划停机", Ok("后台申报")),
        (tomorrow + Duration::days(5), Shift::Early, "太远", Err("只能申报到明天为止的班次；长期不点检请设设备状态（闲置/封存/停运）")),
    ];
    for (day, shift, reason, expected) in cases {
        let got = write_tx(&mut client, "免检申报", |tx| declare_exception(tx, &device, day, shift, reason, "测试设备员", &now)).map_err(|e| e.to_string());
        assert_eq!(got, expected.map_err(str::to_string), "{day} {reason}");
    }
    assert!(write_tx(&mut client, "空原因", |tx| declare_exception(tx, &device, tomorrow, Shift::Mid, "  ", "测试", &now)).is_err());
    let expect = Placeholders::new(judged_day).with("设备号", device.id.to_string());
    // 漏检结论：[日期, 班次, 事业部, 班组, 状态, 改判为, 改判说明, 改判人]。建档那天的中班起每班都冻结成漏检，事后补报的那一班改判留痕
    expect.assert_rows(
        &mut client,
        "事后补报把已冻结的漏检改判留痕",
        "SELECT biz_date, shift_key, division, team, state, COALESCE(overturned_to,'-'), COALESCE(overturn_detail,'-'), COALESCE(overturned_by,'-') FROM missed_shift_verdicts",
        &[
            &["{D-5}", "mid", "精密加工事业部", "甲班组", "missing", "-", "-", "-"],
            &["{D-4}", "night", "精密加工事业部", "甲班组", "missing", "-", "-", "-"],
            &["{D-4}", "early", "精密加工事业部", "甲班组", "missing", "-", "-", "-"],
            &["{D-4}", "mid", "精密加工事业部", "甲班组", "missing", "-", "-", "-"],
            &["{D-3}", "night", "精密加工事业部", "甲班组", "missing", "-", "-", "-"],
            &["{D-3}", "early", "精密加工事业部", "甲班组", "missing", "-", "-", "-"],
            &["{D-3}", "mid", "精密加工事业部", "甲班组", "missing", "-", "-", "-"],
            &["{D-2}", "night", "精密加工事业部", "甲班组", "missing", "-", "-", "-"],
            &["{D-2}", "early", "精密加工事业部", "甲班组", "missing", "-", "-", "-"],
            &["{D-2}", "mid", "精密加工事业部", "甲班组", "overturned", "免检（事后补报）", "停机维修", "测试设备员"],
            &["{D-1}", "night", "精密加工事业部", "甲班组", "missing", "-", "-", "-"],
            &["{D-1}", "early", "精密加工事业部", "甲班组", "missing", "-", "-", "-"],
            &["{D-1}", "mid", "精密加工事业部", "甲班组", "missing", "-", "-", "-"],
            &["{D}", "night", "精密加工事业部", "甲班组", "missing", "-", "-", "-"],
            &["{D}", "early", "精密加工事业部", "甲班组", "missing", "-", "-", "-"],
        ],
    );
    // 免检申报：[日期, 班次, 原因, 申报人, 来源, 事业部, 班组, 撤销时刻]
    expect.assert_rows(
        &mut client,
        "免检申报",
        "SELECT biz_date, shift_key, reason, declarer, source, division, team, COALESCE(revoked_at,'-') FROM shift_exceptions",
        &[
            &["{D-2}", "mid", "停机维修", "测试设备员", "事后补报", "精密加工事业部", "甲班组", "-"],
            &["{D+1}", "early", "计划停机", "测试设备员", "后台申报", "精密加工事业部", "甲班组", "-"],
        ],
    );
    expect.assert_rows(
        &mut client,
        "改判留痕",
        "SELECT actor, action, detail FROM audit_log WHERE action='漏检改判'",
        &[&["测试设备员", "漏检改判", "设备 {设备号} {D-2} 中班：漏检 → 免检（事后补报）（停机维修）"]],
    );
    // 同一班几人同时申报：设备锁上排队，只成功一次
    let threads = 4;
    let barrier = Arc::new(Barrier::new(threads));
    let day = two_days_ago;
    let handles: Vec<_> = (0..threads)
        .map(|i| {
            let (barrier, mut client, device) = (barrier.clone(), db.app_client(), device.clone());
            std::thread::spawn(move || {
                barrier.wait();
                write_tx(&mut client, "并发免检申报", |tx| declare_exception(tx, &device, day, Shift::Night, &format!("原因{i}"), "测试", &now)).is_ok()
            })
        })
        .collect();
    let succeeded = handles.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count();
    assert_eq!(succeeded, 1);
    let count = |client: &mut Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
    let night = count(&mut client, &format!("SELECT COUNT(*) FROM shift_exceptions WHERE device_id={} AND shift_key='night' AND biz_date='{day}'", device.id));
    assert_eq!(night, 1);
}

/// 同一班的漏检结论几人同时改判：只成功一次、只留一条痕（改判是条件更新，业务规格 第 7 条「被迟交改判时留痕不删」）。
/// 设备在判定时刻 5 天前建档，先冻结一轮；期望行里的日期以判定时刻那天为基准。
#[test]
fn 同一班并发改判_条件更新只成功一次_结论表逐行与期望相符() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let now = settled_now();
    let device = fx.set_created_at(&fx.device("101-01"), &(now - Duration::days(5)));
    freeze_missed_shifts(&mut db.app_client(), &now).unwrap();
    let day = (now.date_naive() - Duration::days(2)).to_string();
    let threads = 4;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|i| {
            let (barrier, mut client, day) = (barrier.clone(), db.app_client(), day.clone());
            let device_id = device.id;
            std::thread::spawn(move || {
                barrier.wait();
                write_tx(&mut client, "并发改判", |tx| {
                    lock_device(tx, device_id)?;
                    overturn_verdict(tx, device_id, &day, Shift::Early, "逾期补填", &format!("迟交{i}"), "测试")
                })
                .unwrap()
            })
        })
        .collect();
    let changed = handles.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count();
    assert_eq!(changed, 1);
    let mut client = db.app_client();
    let audits: i64 = client.query_one("SELECT COUNT(*) FROM audit_log WHERE action='漏检改判'", &[]).unwrap().get(0);
    assert_eq!(audits, 1);
    // 漏检结论：[日期, 班次, 事业部, 班组, 状态, 改判为, 改判人]。只有那一班改判了，别的原样
    Placeholders::new(now.date_naive()).assert_rows(
        &mut client,
        "改判一次之后的结论表",
        "SELECT biz_date, shift_key, division, team, state, COALESCE(overturned_to,'-'), COALESCE(overturned_by,'-') FROM missed_shift_verdicts",
        &[
            &["{D-5}", "mid", "精密加工事业部", "甲班组", "missing", "-", "-"],
            &["{D-4}", "night", "精密加工事业部", "甲班组", "missing", "-", "-"],
            &["{D-4}", "early", "精密加工事业部", "甲班组", "missing", "-", "-"],
            &["{D-4}", "mid", "精密加工事业部", "甲班组", "missing", "-", "-"],
            &["{D-3}", "night", "精密加工事业部", "甲班组", "missing", "-", "-"],
            &["{D-3}", "early", "精密加工事业部", "甲班组", "missing", "-", "-"],
            &["{D-3}", "mid", "精密加工事业部", "甲班组", "missing", "-", "-"],
            &["{D-2}", "night", "精密加工事业部", "甲班组", "missing", "-", "-"],
            &["{D-2}", "early", "精密加工事业部", "甲班组", "overturned", "逾期补填", "测试"],
            &["{D-2}", "mid", "精密加工事业部", "甲班组", "missing", "-", "-"],
            &["{D-1}", "night", "精密加工事业部", "甲班组", "missing", "-", "-"],
            &["{D-1}", "early", "精密加工事业部", "甲班组", "missing", "-", "-"],
            &["{D-1}", "mid", "精密加工事业部", "甲班组", "missing", "-", "-"],
            &["{D}", "night", "精密加工事业部", "甲班组", "missing", "-", "-"],
            &["{D}", "early", "精密加工事业部", "甲班组", "missing", "-", "-"],
        ],
    );
    let detail: String = client.query_one("SELECT overturn_detail FROM missed_shift_verdicts WHERE state='overturned'", &[]).unwrap().get(0);
    assert!(detail.starts_with("迟交"), "改判说明是抢到的那一个人填的：{detail}");
}

/// 数免检班次用的省读法（[`load_for_exemptions`] 只读一部分提交）与整段载入，逐班「算不算免检」必须一致。
/// 场景之外再给两台设备加非在用区间：一段提前收口的（收口前后按不同的止期算），一段仍开着的，期间都有点检记录。
#[test]
fn 只为数免检班次的省读法_逐班与整段载入一致() {
    let Some(fx) = pg_fixture() else { return };
    let now = settled_now();
    let today = factory_now().date_naive();
    let devices = scenario(&fx, 14, 10, 20261213, true, &now).devices;
    let mut client = fx.client();
    let day = |ago: i64| (today - Duration::days(ago)).to_string();
    for (device, first, planned, last, closed) in [(0, 9, Some(2), Some(6), Some(5)), (1, 4, None, None, None)] {
        client
            .execute(
                "INSERT INTO device_status_periods(device_id, status, first_day, planned_last_day, last_day, set_at, set_by, closed_at) VALUES ($1,'封存',$2,$3,$4,$5,'t',$6)",
                &[&devices[device].id, &day(first), &planned.map(day), &last.map(day), &format!("{}T08:00:00.000000+08:00", day(first + 1)), &closed.map(|ago| format!("{}T15:00:00.000000+08:00", day(ago)))],
            )
            .unwrap();
    }
    let (first, last) = (today - Duration::days(12), today + Duration::days(1));
    let whole = load(&mut client, devices.clone(), first, last).unwrap();
    let narrow = load_for_exemptions(&mut client, devices.clone(), first, last).unwrap();
    let mut exempt = 0;
    for device in &devices {
        for day in days_between(first, last) {
            for shift in SHIFTS_IN_ORDER {
                let expected = whole.state(device, day, shift, &now).is_exempt();
                assert_eq!(narrow.state(device, day, shift, &now).is_exempt(), expected, "{} {day} {shift:?}", device.code);
                exempt += expected as usize;
            }
        }
    }
    assert!(exempt > 10, "场景里要有足够多的免检班次才核对得出差别：{exempt}");
}
