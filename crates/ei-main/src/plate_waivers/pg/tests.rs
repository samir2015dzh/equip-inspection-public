//! 铭牌豁免的用例：一串设定/撤销/到期补记操作逐步核对结果、豁免表与留痕；铭牌编号核对的三种结论与豁免期；
//! 两人同时撤销同一条、同时给同一台设备设定、两个后台同时补记到期，都只成一个。
//!
//! 前两条原先是与旧 SQLite 版逐条对拍，旧版删除前两版结果相同，已固化成写在用例里的期望值（工单 #74④）。

use super::*;
use crate::devices;
use crate::tests_expect::{Placeholders, Steps, added, changed};
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_submission};
use chrono::Duration;
use ei_core::calendar::{factory_now, parse_moment, shift_of};
use ei_core::contract::{PhotoBlob, Record};
use std::sync::{Arc, Barrier};

/// 一步操作。
#[derive(Clone)]
enum Op {
    Set { device: usize, days: i64, reason: &'static str, at: Duration },
    Revoke { device: usize, waiver: i64, note: &'static str, at: Duration },
    Expire { at: Duration },
}

/// 豁免表逐行：（豁免号, 设备号, 起, 止, 损毁情况, 设定人, 结束时刻, 结束方式, 结束人, 结束说明），没结束的后四列是 "-"。
const WAIVER_ROWS: &str = "SELECT CAST(id AS TEXT), CAST(device_id AS TEXT), starts_at, ends_at, reason, set_by, COALESCE(ended_at,'-'), COALESCE(end_kind,'-'), \
                           COALESCE(ended_by,'-'), COALESCE(end_note,'-') FROM plate_waivers";
/// 豁免相关的留痕：（操作人, 动作, 说明）。
const WAIVER_AUDIT_ROWS: &str = "SELECT actor, action, detail FROM audit_log WHERE action LIKE '%铭牌损毁豁免期%'";

/// 结果写成可比的文字：成功写返回值，失败写报错的第一层文字（页面当场显示的就是它）。
fn outcome<T: std::fmt::Debug, E: std::fmt::Display>(result: Result<T, E>) -> String {
    match result {
        Ok(value) => format!("成功 {value:?}"),
        Err(error) => format!("失败 {error}"),
    }
}

/// 设定、撤销、到期补记各自的校验与落库结果（业务规格 第 6 条铭牌损毁豁免期：1–7 天、要写损毁情况、
/// 一台设备同时只有一条生效、撤销要写原因、到期由后台补记「到期自动恢复」；原工单 #43）。
/// 每一步核对三样：返回给页面的结果（成功的返回值或报错文字）、豁免表多了/变了哪一行、留痕多了哪一条——没写的就是没变。
#[test]
fn 设定撤销到期补记_逐步的结果_豁免表与留痕() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let mut devices_list: Vec<Device> = ["101-01", "101-02", "101-03"].iter().map(|code| fx.device(code)).collect();
    let mut retired = devices_list[0].clone();
    retired.retired_at = Some("2026-01-01T00:00:00.000000+08:00".into());
    devices_list.push(retired);
    // 起点带毫秒：存进去的起止时刻去掉秒以下
    let t0 = parse_moment("2026-12-01T08:00:30.250+08:00").expect("时刻");
    let apply = |client: &mut Client, op: Op| -> String {
        match op {
            Op::Set { device, days, reason, at } => outcome(write_tx(client, "设豁免", |tx| set_waiver(tx, &devices_list[device], days, reason, "测试", &(t0 + at)))),
            Op::Revoke { device, waiver, note, at } => outcome(write_tx(client, "撤豁免", |tx| revoke_waiver(tx, &devices_list[device], waiver, "测试", note, &(t0 + at)))),
            Op::Expire { at } => outcome(expire_due_waivers(client, &(t0 + at))),
        }
    };
    // 场景里的时刻都是写死的，期望值里没有随运行日期变的东西
    let expect = Placeholders::new(t0.date_naive());
    let mut steps = Steps::new(vec![("plate_waivers", WAIVER_ROWS.to_string()), ("audit_log", WAIVER_AUDIT_ROWS.to_string())]);
    assert_eq!(apply(&mut client, Op::Set { device: 0, days: 0, reason: "铭牌脱落", at: Duration::zero() }), "失败 豁免天数只能是 1–7 天");
    steps.check(&mut client, "第 0 步", &expect, &[]);
    assert_eq!(apply(&mut client, Op::Set { device: 0, days: 8, reason: "铭牌脱落", at: Duration::zero() }), "失败 豁免天数只能是 1–7 天");
    steps.check(&mut client, "第 1 步", &expect, &[]);
    assert_eq!(apply(&mut client, Op::Set { device: 0, days: 3, reason: "  ", at: Duration::zero() }), "失败 请写明铭牌损毁情况（如「铭牌被油污覆盖、字迹不清，已报补做」）");
    steps.check(&mut client, "第 2 步", &expect, &[]);
    assert_eq!(apply(&mut client, Op::Set { device: 3, days: 1, reason: "铭牌脱落", at: Duration::zero() }), "失败 设备已停用（报废），不需要设铭牌豁免");
    steps.check(&mut client, "第 3 步", &expect, &[]);
    assert_eq!(apply(&mut client, Op::Set { device: 0, days: 3, reason: "  铭牌被油污覆盖  ", at: Duration::zero() }), "成功 1");
    steps.check(&mut client, "第 4 步", &expect, &[
        added("plate_waivers", &[
            &["1", "1", "2026-12-01T08:00:30.000000+08:00", "2026-12-04T08:00:30.000000+08:00", "铭牌被油污覆盖", "测试", "-", "-", "-", "-"],
        ]),
        added("audit_log", &[
            &["测试", "设铭牌损毁豁免期", "101-01（device_id=1）12-01 08:00 起 3 天，至 12-04 08:00：铭牌被油污覆盖；期间铭牌编号读不清只提示不标红，其他校验照旧"],
        ]),
    ]);
    assert_eq!(apply(&mut client, Op::Set { device: 0, days: 2, reason: "再设一次", at: Duration::hours(1) }), "失败 这台设备已有生效中的铭牌豁免；要改期限请先撤销再重设");
    steps.check(&mut client, "第 5 步", &expect, &[]);
    assert_eq!(apply(&mut client, Op::Set { device: 1, days: 1, reason: "铭牌字迹磨损", at: Duration::minutes(5) }), "成功 2");
    steps.check(&mut client, "第 6 步", &expect, &[
        added("plate_waivers", &[
            &["2", "2", "2026-12-01T08:05:30.000000+08:00", "2026-12-02T08:05:30.000000+08:00", "铭牌字迹磨损", "测试", "-", "-", "-", "-"],
        ]),
        added("audit_log", &[
            &["测试", "设铭牌损毁豁免期", "101-02（device_id=2）12-01 08:05 起 1 天，至 12-02 08:05：铭牌字迹磨损；期间铭牌编号读不清只提示不标红，其他校验照旧"],
        ]),
    ]);
    assert_eq!(apply(&mut client, Op::Set { device: 2, days: 7, reason: "铭牌被撞变形", at: Duration::minutes(10) }), "成功 3");
    steps.check(&mut client, "第 7 步", &expect, &[
        added("plate_waivers", &[
            &["3", "3", "2026-12-01T08:10:30.000000+08:00", "2026-12-08T08:10:30.000000+08:00", "铭牌被撞变形", "测试", "-", "-", "-", "-"],
        ]),
        added("audit_log", &[
            &["测试", "设铭牌损毁豁免期", "101-03（device_id=3）12-01 08:10 起 7 天，至 12-08 08:10：铭牌被撞变形；期间铭牌编号读不清只提示不标红，其他校验照旧"],
        ]),
    ]);
    assert_eq!(apply(&mut client, Op::Revoke { device: 2, waiver: 3, note: "  ", at: Duration::hours(2) }), "失败 请写明撤销原因（如「铭牌已补做」）");
    steps.check(&mut client, "第 8 步", &expect, &[]);
    assert_eq!(apply(&mut client, Op::Revoke { device: 0, waiver: 3, note: "设备对不上", at: Duration::hours(2) }), "失败 这条豁免已结束，不需要撤销");
    steps.check(&mut client, "第 9 步", &expect, &[]);
    assert_eq!(apply(&mut client, Op::Revoke { device: 2, waiver: 3, note: "铭牌已补做", at: Duration::hours(2) }), "成功 ()");
    steps.check(&mut client, "第 10 步", &expect, &[
        changed(
            "plate_waivers",
            &[
                &["3", "3", "2026-12-01T08:10:30.000000+08:00", "2026-12-08T08:10:30.000000+08:00", "铭牌被撞变形", "测试", "-", "-", "-", "-"],
            ],
            &[
                &["3", "3", "2026-12-01T08:10:30.000000+08:00", "2026-12-08T08:10:30.000000+08:00", "铭牌被撞变形", "测试", "2026-12-01T10:00:30.000000+08:00", "提前撤销", "测试", "铭牌已补做"],
            ],
        ),
        added("audit_log", &[
            &["测试", "撤销铭牌损毁豁免期", "101-03（device_id=3）：铭牌已补做"],
        ]),
    ]);
    assert_eq!(apply(&mut client, Op::Revoke { device: 2, waiver: 3, note: "再撤一次", at: Duration::hours(3) }), "失败 这条豁免已结束，不需要撤销");
    steps.check(&mut client, "第 11 步", &expect, &[]);
    assert_eq!(apply(&mut client, Op::Expire { at: Duration::days(2) }), "成功 1");
    steps.check(&mut client, "第 12 步", &expect, &[
        changed(
            "plate_waivers",
            &[
                &["2", "2", "2026-12-01T08:05:30.000000+08:00", "2026-12-02T08:05:30.000000+08:00", "铭牌字迹磨损", "测试", "-", "-", "-", "-"],
            ],
            &[
                &["2", "2", "2026-12-01T08:05:30.000000+08:00", "2026-12-02T08:05:30.000000+08:00", "铭牌字迹磨损", "测试", "2026-12-02T08:05:30.000000+08:00", "到期自动恢复", "系统", "-"],
            ],
        ),
        added("audit_log", &[
            &["系统", "铭牌损毁豁免期到期", "101-02（device_id=2）的豁免于 12-02 08:05 到期，已自动恢复：铭牌编号读不清重新按标红处理"],
        ]),
    ]);
    assert_eq!(apply(&mut client, Op::Revoke { device: 1, waiver: 2, note: "到期后撤销", at: Duration::days(2) }), "失败 这条豁免已结束，不需要撤销");
    steps.check(&mut client, "第 13 步", &expect, &[]);
    assert_eq!(apply(&mut client, Op::Expire { at: Duration::days(4) }), "成功 1");
    steps.check(&mut client, "第 14 步", &expect, &[
        changed(
            "plate_waivers",
            &[
                &["1", "1", "2026-12-01T08:00:30.000000+08:00", "2026-12-04T08:00:30.000000+08:00", "铭牌被油污覆盖", "测试", "-", "-", "-", "-"],
            ],
            &[
                &["1", "1", "2026-12-01T08:00:30.000000+08:00", "2026-12-04T08:00:30.000000+08:00", "铭牌被油污覆盖", "测试", "2026-12-04T08:00:30.000000+08:00", "到期自动恢复", "系统", "-"],
            ],
        ),
        added("audit_log", &[
            &["系统", "铭牌损毁豁免期到期", "101-01（device_id=1）的豁免于 12-04 08:00 到期，已自动恢复：铭牌编号读不清重新按标红处理"],
        ]),
    ]);
    assert_eq!(apply(&mut client, Op::Expire { at: Duration::days(5) }), "成功 0");
    steps.check(&mut client, "第 15 步", &expect, &[]);
    assert_eq!(apply(&mut client, Op::Set { device: 0, days: 7, reason: "铭牌又脱落", at: Duration::days(5) }), "成功 4");
    steps.check(&mut client, "第 16 步", &expect, &[
        added("plate_waivers", &[
            &["4", "1", "2026-12-06T08:00:30.000000+08:00", "2026-12-13T08:00:30.000000+08:00", "铭牌又脱落", "测试", "-", "-", "-", "-"],
        ]),
        added("audit_log", &[
            &["测试", "设铭牌损毁豁免期", "101-01（device_id=1）12-06 08:00 起 7 天，至 12-13 08:00：铭牌又脱落；期间铭牌编号读不清只提示不标红，其他校验照旧"],
        ]),
    ]);
    assert_eq!(apply(&mut client, Op::Revoke { device: 0, waiver: 1, note: "已到期的", at: Duration::days(5) }), "失败 这条豁免已结束，不需要撤销");
    steps.check(&mut client, "第 17 步", &expect, &[]);
    // 豁免列表：新的在前
    let ids = |client: &mut Client, device: &Device| -> Vec<i64> { waivers_of(client, device.id).expect("查").iter().map(|w| w.id).collect() };
    assert_eq!(ids(&mut client, &devices_list[0]), [4, 1]);
    assert_eq!(ids(&mut client, &devices_list[1]), [2]);
    assert_eq!(ids(&mut client, &devices_list[2]), [3]);
    // 豁免判定：从起点前 2 小时到 7 天后 2 小时逐个整点问一遍「这台设备此刻哪条豁免在生效」。
    // 起点当刻就算生效、止点当刻已不算；撤销、到期之后不算（整点比各条的起止晚 30 秒，所以起点那个整点还没生效）
    let active_at = |client: &mut Client, device: &Device, hours: i64| active_waiver(client, device.id, &(t0 + Duration::hours(hours))).expect("查").map(|w| w.id);
    for hours in -2..=24 * 7 + 2 {
        // 101-01：第 1 条 12-01 08:00:30 起 3 天（到期补记）；第 4 条 12-06 08:00:30 起 7 天
        let first = match hours {
            0..=71 => Some(1),
            120.. => Some(4),
            _ => None,
        };
        assert_eq!(active_at(&mut client, &devices_list[0], hours), first, "101-01 在起点后 {hours} 小时");
        // 101-02：第 2 条 08:05:30 起 1 天
        assert_eq!(active_at(&mut client, &devices_list[1], hours), (1..=24).contains(&hours).then_some(2), "101-02 在起点后 {hours} 小时");
        // 101-03：第 3 条 08:10:30 起 7 天，10:00:30 就撤销了
        assert_eq!(active_at(&mut client, &devices_list[2], hours), (hours == 1).then_some(3), "101-03 在起点后 {hours} 小时");
    }
    // 起点带的毫秒不算数：t0（08:00:30.250）当刻第 1 条已生效
    assert_eq!(active_waiver(&mut client, devices_list[0].id, &t0).expect("查").map(|w| w.id), Some(1));
}

/// 带铭牌照的提交（seed 不同照片不同）。
fn plate_submission(fx: &PgFixture, device: &Device, uuid: &str, received_at: FactoryTime, seed: u32) -> Record {
    let (day, shift) = shift_of(&received_at);
    let mut record = pg_submission(fx, device, uuid, day, shift, received_at, &[]);
    if let Record::Submission { data, .. } = &mut record {
        data.plate_photo = Some(PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(seed, None)));
    }
    record
}

/// 铭牌编号核对的三种结论（业务规格 第 6 条；原工单 #43、#74④ 固化）：
///   - 没读（照片没送识别）或读出来就是本机编号（不分大小写、不计首尾空格）：不标红；
///   - 读出别的设备的编号：标「铭牌编号与本设备不符」（高），豁免期内也照标；
///   - 读不清（空白）：标「铭牌编号读不清」（低）；但收到那一刻设备正处在铭牌损毁豁免期的，只在记录上留提示、不标红。
#[test]
fn 铭牌编号核对三种结论_豁免期内读不清只提示不标红() {
    let Some(fx) = pg_fixture() else { return };
    let now = factory_now();
    let codes = ["101-01", "101-02", "101-03", "101-04"];
    let devices_list: Vec<Device> = codes.iter().map(|code| fx.backdate(&fx.device(code), 3)).collect();
    for (index, device) in devices_list.iter().enumerate() {
        fx.import(&plate_submission(&fx, device, &format!("uuid-pw-pg-{index:04}"), now, 40 + index as u32));
    }
    let mut client = fx.client();
    // 101-02（2 天）、101-04（7 天）设豁免，设定在收到之前 2 小时；101-03 的豁免在收到之前已撤销
    let set_at = now - Duration::hours(2);
    write_tx(&mut client, "设豁免", |tx| set_waiver(tx, &devices_list[1], 2, "铭牌被油污覆盖", "测试", &set_at)).expect("设");
    write_tx(&mut client, "设豁免", |tx| set_waiver(tx, &devices_list[3], 7, "铭牌脱落", "测试", &set_at)).expect("设");
    let revoked = write_tx(&mut client, "设豁免", |tx| set_waiver(tx, &devices_list[2], 3, "铭牌字迹磨损", "测试", &set_at)).expect("设");
    write_tx(&mut client, "撤豁免", |tx| revoke_waiver(tx, &devices_list[2], revoked, "测试", "铭牌已补做", &(set_at + Duration::minutes(30)))).expect("撤");
    let waived_when_received_now = ["101-02", "101-04"];
    assert_eq!(client.query_one("SELECT COUNT(*) FROM flags", &[]).unwrap().get::<_, i64>(0), 0, "导入本身没有标红，下面数到的标红都是核对标的");
    let targets: Vec<(i64, i64, String, String)> = client
        .query("SELECT s.id, s.device_id, d.code, s.plate_file FROM submissions s JOIN devices d ON d.id=s.device_id WHERE s.plate_file IS NOT NULL ORDER BY s.id", &[])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect();
    assert_eq!(targets.len(), 4);
    /// 读出来的编号的几种情形
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Reading {
        NotRead,
        Blank(&'static str),
        OtherDevice,
        OwnCode,
    }
    let readings = [Reading::NotRead, Reading::Blank(""), Reading::Blank("   "), Reading::OtherDevice, Reading::OwnCode];
    // 三个收到时刻：此刻（豁免期内）、3 小时前（豁免还没设）、8 天后（最长的豁免也到期了）
    let received_moments = [now, now - Duration::hours(3), now + Duration::days(8)];
    for (submission_id, device_id, code, plate_file) in &targets {
        for reading in readings {
            // 「读对」用本机编号的大小写、空格变体
            let own = format!(" {} ", code.to_lowercase());
            let text = match reading {
                Reading::NotRead => None,
                Reading::Blank(blank) => Some(blank),
                Reading::OtherDevice => Some("999-99"),
                Reading::OwnCode => Some(own.as_str()),
            };
            for received in received_moments {
                let target = PlateTarget { submission_id: *submission_id, device_id: *device_id, device_code: code, plate_file };
                let flagged = write_tx(&mut client, "核对铭牌编号", |tx| {
                    lock_device(tx, *device_id)?;
                    check_plate_code(tx, &target, text, &received)
                })
                .expect("核对");
                let in_waiver = received == now && waived_when_received_now.contains(&code.as_str());
                let expected = match reading {
                    Reading::NotRead | Reading::OwnCode => false,
                    Reading::OtherDevice => true,
                    Reading::Blank(_) => !in_waiver,
                };
                assert_eq!(flagged, expected, "{code} 读成 {reading:?}、收到 {received}：是否标红");
            }
        }
    }
    // 标红逐条：每台设备「不符」3 条（三个收到时刻各一条）；「读不清」是两种空白 × 三个时刻 = 6 条，
    // 其中 101-02、101-04 在「此刻」处在豁免期，少 2 条。同样的标红不合并，核对几次记几条
    let expect = Placeholders::new(now.date_naive());
    let unreadable = "铭牌照片上的设备编号认不出（照片本身可用），请看照片人工核对";
    let other = |code: &str| format!("铭牌照片上读出的编号是「999-99」，与二维码对应的设备 {code} 不符（疑似错拍他机）");
    let flag_counts = "SELECT s.submission_uuid, CAST(f.device_id AS TEXT), f.kind, f.detail, f.risk, CAST(COUNT(*) AS TEXT) FROM flags f JOIN submissions s ON s.id=f.submission_id \
                       GROUP BY s.submission_uuid, f.device_id, f.kind, f.detail, f.risk";
    expect.assert_rows(
        &mut client,
        "核对标的红",
        flag_counts,
        &[
            &["uuid-pw-pg-0000", "1", FLAG_PLATE_OTHER_DEVICE, &other("101-01"), "high", "3"],
            &["uuid-pw-pg-0000", "1", FLAG_PLATE_UNREADABLE, unreadable, "low", "6"],
            &["uuid-pw-pg-0001", "2", FLAG_PLATE_OTHER_DEVICE, &other("101-02"), "high", "3"],
            &["uuid-pw-pg-0001", "2", FLAG_PLATE_UNREADABLE, unreadable, "low", "4"],
            &["uuid-pw-pg-0002", "3", FLAG_PLATE_OTHER_DEVICE, &other("101-03"), "high", "3"],
            &["uuid-pw-pg-0002", "3", FLAG_PLATE_UNREADABLE, unreadable, "low", "6"],
            &["uuid-pw-pg-0003", "4", FLAG_PLATE_OTHER_DEVICE, &other("101-04"), "high", "3"],
            &["uuid-pw-pg-0003", "4", FLAG_PLATE_UNREADABLE, unreadable, "low", "4"],
        ],
    );
    assert_eq!(FLAG_PLATE_OTHER_DEVICE, "铭牌编号与本设备不符");
    assert_eq!(FLAG_PLATE_UNREADABLE, "铭牌编号读不清");
    // 豁免期内读不清的，记录上留提示（写明豁免到哪天几点、当初登记的损毁情况）；别的记录没有提示
    let until = |days: i64| (set_at + Duration::days(days)).format("%Y-%m-%d %H:%M").to_string();
    expect.assert_rows(
        &mut client,
        "豁免提示",
        "SELECT submission_uuid, COALESCE(plate_hint,'-') FROM submissions",
        &[
            &["uuid-pw-pg-0000", "-"],
            &["uuid-pw-pg-0001", &format!("铭牌编号读不清：设备处在铭牌损毁豁免期（至 {}，铭牌被油污覆盖），按豁免只提示、不标红", until(2))],
            &["uuid-pw-pg-0002", "-"],
            &["uuid-pw-pg-0003", &format!("铭牌编号读不清：设备处在铭牌损毁豁免期（至 {}，铭牌脱落），按豁免只提示、不标红", until(7))],
        ],
    );
}

#[test]
fn 两人同时撤销同一豁免_只成一个() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let mut client = db.app_client();
    let device = devices::pg::find_active_by_code(&mut client, "101-01").expect("取").expect("有");
    let now = factory_now();
    let waiver_id = write_tx(&mut client, "设豁免", |tx| set_waiver(tx, &device, 3, "铭牌被油污覆盖", "测试", &(now - Duration::hours(1)))).expect("设");
    for round in 0..5 {
        let threads = 6;
        let barrier = Arc::new(Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|index| {
                let (barrier, device) = (barrier.clone(), device.clone());
                let mut client = db.app_client();
                std::thread::spawn(move || {
                    barrier.wait();
                    write_tx(&mut client, "撤豁免", |tx| revoke_waiver(tx, &device, waiver_id, &format!("设备员{index}"), "铭牌已补做", &factory_now()))
                        .map_err(|e| e.to_string())
                })
            })
            .collect();
        let results: Vec<Result<(), String>> = handles.into_iter().map(|h| h.join().expect("线程")).collect();
        let succeeded = results.iter().filter(|r| r.is_ok()).count();
        if round == 0 {
            assert_eq!(succeeded, 1, "只有一个撤销成功：{results:?}");
        } else {
            assert_eq!(succeeded, 0, "已撤销的再撤都失败：{results:?}");
        }
        for failed in results.iter().filter_map(|r| r.as_ref().err()) {
            assert!(failed.contains(ALREADY_ENDED), "失败的得到「已结束」：{failed}");
        }
    }
    let count = |client: &mut Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM audit_log WHERE action='撤销铭牌损毁豁免期'"), 1, "只留一条撤销痕");
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM plate_waivers WHERE end_kind='提前撤销'"), 1);
}

#[test]
fn 同时给同一台设备设豁免_只成一个_并发补记到期不重复() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let mut client = db.app_client();
    let all: Vec<Device> = devices::pg::all_devices(&mut client).expect("设备").into_iter().filter(|d| d.retired_at.is_none()).collect();
    assert!(all.len() >= 6);
    let target = all[0].clone();
    let now = factory_now();
    let threads = 6;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|index| {
            let (barrier, device) = (barrier.clone(), target.clone());
            let mut client = db.app_client();
            std::thread::spawn(move || {
                barrier.wait();
                write_tx(&mut client, "设豁免", |tx| set_waiver(tx, &device, 1 + index as i64, "铭牌脱落", "测试", &now)).map_err(|e| e.to_string())
            })
        })
        .collect();
    let results: Vec<Result<i64, String>> = handles.into_iter().map(|h| h.join().expect("线程")).collect();
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "设备锁让设定排队，只成一个：{results:?}");
    assert!(results.iter().filter_map(|r| r.as_ref().err()).all(|e| e.contains(ALREADY_ACTIVE)));
    // 到期补记：许多台设备各一条早已到期的豁免，两个后台同时补记（批量上限 50，这里不止一批），合计正好每条一次
    let long_ago = now - Duration::days(30);
    let mut expected = 0;
    for device in &all[1..] {
        for back in 0..30 {
            write_tx(&mut client, "设豁免", |tx| set_waiver(tx, device, 1, "铭牌脱落", "测试", &(long_ago - Duration::days(back * 2)))).expect("设");
            expected += 1;
        }
    }
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let barrier = barrier.clone();
            let mut client = db.app_client();
            std::thread::spawn(move || {
                barrier.wait();
                expire_due_waivers(&mut client, &factory_now()).expect("补记")
            })
        })
        .collect();
    let total: usize = handles.into_iter().map(|h| h.join().expect("线程")).sum();
    assert_eq!(total, expected, "两个后台合计每条只补记一次");
    let count = |client: &mut Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM audit_log WHERE action='铭牌损毁豁免期到期'"), expected as i64);
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM plate_waivers WHERE ended_at IS NULL"), 1, "只剩刚设的那条生效中");
    assert_eq!(expire_due_waivers(&mut client, &factory_now()).expect("再补记"), 0);
}
