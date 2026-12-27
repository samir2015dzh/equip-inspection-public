//! 照片轮换的用例：保护判定逐阶段的结论；整轮轮换逐轮的说明、登记表与留下的文件
//! （这两条原先与旧 SQLite 版对拍，旧版删除前两版结果相同，已固化成写明的期望值，工单 #74④）；
//! 分批短事务、文件在提交之后才删（用触发器让某一批的事务体报错回滚，确认那批的文件还在）；孤儿文件放够久才删；
//! 两个进程同时轮换同一分区每张只删一次；定时入口一小时只跑一轮。

use super::*;
use crate::devices::Device;
use crate::pg::testing::TestDb;
use crate::photo_rotation::Hold;
use crate::photos::{original_path, work_path};
use crate::tests_expect::{Placeholders, Rows, Steps, added, changed, text_rows};
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, test_config};
use chrono::{Months, NaiveDate};
use ei_core::calendar::{factory_now, shift_of};
use ei_core::contract::{PhotoBlob, Record};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};

/// 分区原图到期后的第一天（分区截止日 + 2 个月 + 1 天）。
fn first_expired_day(partition: &str) -> NaiveDate {
    let (year, month) = partition.split_once('-').expect("分区名");
    NaiveDate::from_ymd_opt(year.parse().expect("年"), month.parse().expect("月"), 20).expect("截止日").checked_add_months(Months::new(2)).expect("加月")
        + chrono::Duration::days(1)
}

/// 带一张故障照（挂在第一项上并判异常，导入时开出异常事件）的提交。
fn fault_record(fx: &PgFixture, device: &Device, uuid: &str, seed: u32) -> Record {
    let item = pg_first_item_name(fx, device);
    let now = factory_now();
    let (day, shift) = shift_of(&now);
    let mut record = pg_submission(fx, device, uuid, day, shift, now, &[item.as_str()]);
    if let Record::Submission { data, .. } = &mut record {
        for result in data.results.iter_mut().filter(|r| r.item_name == item) {
            result.fault_photos = vec![PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(seed, None))];
        }
    }
    record
}

/// 带一张铭牌照的提交（此刻收妥，各项正常）。
fn plate_record(fx: &PgFixture, device: &Device, uuid: &str, seed: u32) -> Record {
    let now = factory_now();
    let (day, shift) = shift_of(&now);
    let mut record = pg_submission(fx, device, uuid, day, shift, now, &[]);
    if let Record::Submission { data, .. } = &mut record {
        data.plate_photo = Some(PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(seed, None)));
    }
    record
}

fn submission_id(client: &mut Client, uuid: &str) -> i64 {
    client.query_one("SELECT id FROM submissions WHERE submission_uuid=$1", &[&uuid]).expect("记录").get(0)
}

/// 把文件的修改时间往前推（孤儿文件要放够久才删）。
fn age_file(path: &Path, days: u64) {
    let file = std::fs::File::options().write(true).open(path).expect("打开");
    file.set_modified(SystemTime::now() - Duration::from_secs(days * 24 * 3600)).expect("改修改时间");
}

/// 两台设备：各一张铭牌照、各一张故障照（各开一个异常事件）。返回（照片名, 种类, 设备号），
/// 依次是 101-01 的铭牌照、101-01 的故障照、101-02 的铭牌照、101-02 的故障照。
fn hold_scene(fx: &PgFixture) -> Vec<(String, String, i64)> {
    let a = fx.device("101-01");
    let b = fx.device("101-02");
    fx.import(&plate_record(fx, &a, "uuid-rot-pg-plate-a", 61));
    fx.import(&plate_record(fx, &b, "uuid-rot-pg-plate-b", 62));
    fx.import(&fault_record(fx, &a, "uuid-rot-pg-fault-a", 63));
    fx.import(&fault_record(fx, &b, "uuid-rot-pg-fault-b", 64));
    let mut client = fx.client();
    ["uuid-rot-pg-plate-a", "uuid-rot-pg-fault-a", "uuid-rot-pg-plate-b", "uuid-rot-pg-fault-b"]
        .iter()
        .map(|uuid| {
            let row = client
                .query_one("SELECT p.name, p.kind, p.device_id FROM photo_files p JOIN submissions s ON s.id=p.submission_id WHERE s.submission_uuid=$1", &[uuid])
                .expect("这条记录有一张照片");
            (row.get(0), row.get(1), row.get(2))
        })
        .collect()
}

/// 用例里写的保护结论：`Until` 的日期写成「今天往后几天」或写死的日期，核对时再加上「解除后再留几天」。
#[derive(Clone, Copy)]
enum Kept {
    /// 不保护，可以删
    Free,
    /// 一直保护，原因
    Keep(&'static str),
    /// 保护到「今天往后几天」那天（保护解除的那天）
    UntilDay(i64),
    /// 保护到写死的这一天
    UntilDate(&'static str),
}

/// 清理保护的口径（业务规格 第 11 条照片保留与到期清理：关联记录待复核、被标争议保留、有未跟进的疑问，
/// 关联异常事件未关闭或被标争议保留的，照片一直留着；这些都了结之后再留 `release_days` 天；原工单 #43）。
/// 铭牌照看引用它的记录（场景里每台设备的两条记录在同一班，后一条沿用前一条的铭牌照，所以两条记录的标红、
/// 疑问都算在铭牌照头上）；故障照看它所在的记录，另加同设备同项、时间上覆盖这条记录的异常事件。
/// 逐阶段改库里的状态，每阶段把四张照片（两台设备各一张铭牌照、一张故障照）的结论核对一遍。
#[test]
fn 清理保护判定_逐阶段的结论() {
    let Some(fx) = pg_fixture() else { return };
    let photos = hold_scene(&fx);
    // 头一层：处理任务还没做的一律留着——没有压缩副本，原图是唯一一份（工单 #99）
    for photo in &photos {
        assert_eq!(photo_hold(&mut fx.client(), &photo.0, &photo.1, photo.2, 30).expect("判定"), Hold::Indefinite("还没处理过（没有压缩副本）"));
    }
    mark_processed(&fx);
    let mut client = fx.client();
    // 改状态用迁移账号直接改库（应用账号对其中几张表只许插入）
    let mut admin = fx.test_db.migrator_client();
    let plate_b = submission_id(&mut client, "uuid-rot-pg-plate-b");
    let plate_a = submission_id(&mut client, "uuid-rot-pg-plate-a");
    let fault_a = submission_id(&mut client, "uuid-rot-pg-fault-a");
    let today = factory_now().date_naive();
    let day = |offset: i64| (today + chrono::Duration::days(offset)).to_string();
    use Kept::{Free, Keep, UntilDate, UntilDay};
    const REVIEW: &str = "关联记录待复核";
    const RECORD_DISPUTE: &str = "关联记录被标争议保留";
    const QUERY: &str = "关联记录有未跟进的疑问";
    const EVENT_OPEN: &str = "关联异常事件未关闭";
    const EVENT_DISPUTE: &str = "关联异常事件被标争议保留";
    // （这一阶段改什么, [101-01 铭牌照, 101-01 故障照, 101-02 铭牌照, 101-02 故障照] 的结论）
    let stages: Vec<(String, [Kept; 4])> = vec![
        // 起点：两张故障照各自的异常事件还开着
        (String::new(), [Free, Keep(EVENT_OPEN), Free, Keep(EVENT_OPEN)]),
        // 101-01 的两条记录各加一条待复核标红
        (
            format!(
                "INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk) \
                 SELECT id, device_id, '测试', '测试', '2026-01-01T08:00:00+08:00', 'low' FROM submissions WHERE id IN ({plate_a}, {fault_a})"
            ),
            [Keep(REVIEW), Keep(REVIEW), Free, Keep(EVENT_OPEN)],
        ),
        // 全部复核掉：铭牌照从复核那天（2026-01-05）起算；故障照的事件还开着
        (
            "UPDATE flags SET reviewed_at='2026-01-05T09:00:00+08:00', reviewer='测试', review_note='测试'".into(),
            [UntilDate("2026-01-05"), Keep(EVENT_OPEN), Free, Keep(EVENT_OPEN)],
        ),
        // 101-02 铭牌照所在记录：一条 3 天后才复核的标红
        (
            format!(
                "INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk, reviewed_at) \
                 SELECT id, device_id, '测试', '测试', '2026-01-01T08:00:00+08:00', 'low', '{}T09:00:00+08:00' FROM submissions WHERE id={plate_b}",
                day(3)
            ),
            [UntilDate("2026-01-05"), Keep(EVENT_OPEN), UntilDay(3), Keep(EVENT_OPEN)],
        ),
        // 101-01 的两条记录各提一条疑问，没人跟进
        (
            format!(
                "INSERT INTO record_queries(submission_id, device_id, note, raised_by, raised_at) \
                 SELECT id, device_id, '有疑问', '甲', '2026-01-06T09:00:00+08:00' FROM submissions WHERE id IN ({plate_a}, {fault_a})"
            ),
            [Keep(QUERY), Keep(QUERY), UntilDay(3), Keep(EVENT_OPEN)],
        ),
        // 只跟进了前一条记录的疑问（8 天后了结）：沿用铭牌照的后一条记录的疑问还挂着，铭牌照仍然留着
        (
            format!("UPDATE record_queries SET resolved_by='乙', resolved_at='{}T09:00:00+08:00', resolution='已核' WHERE submission_id={plate_a}", day(8)),
            [Keep(QUERY), Keep(QUERY), UntilDay(3), Keep(EVENT_OPEN)],
        ),
        // 后一条记录的疑问也跟进了（2 天后了结）：铭牌照按两条里最晚的了结日（8 天后）算；故障照回到「事件未关闭」
        (
            format!("UPDATE record_queries SET resolved_by='乙', resolved_at='{}T09:00:00+08:00', resolution='已核' WHERE submission_id={fault_a}", day(2)),
            [UntilDay(8), Keep(EVENT_OPEN), UntilDay(3), Keep(EVENT_OPEN)],
        ),
        // 101-02 铭牌照所在记录的标红被标争议保留
        (format!("UPDATE flags SET dispute_hold=1 WHERE submission_id={plate_b}"), [UntilDay(8), Keep(EVENT_OPEN), Keep(RECORD_DISPUTE), Keep(EVENT_OPEN)]),
        // 争议保留 12 天后解除
        (
            format!("UPDATE flags SET dispute_hold=0, dispute_released_at='{}T09:00:00+08:00' WHERE submission_id={plate_b}", day(12)),
            [UntilDay(8), Keep(EVENT_OPEN), UntilDay(12), Keep(EVENT_OPEN)],
        ),
        // 101-01 的异常事件 5 天后关闭
        (
            format!(
                "UPDATE abnormal_events SET state='closed', closed_at='{}T10:00:00+08:00' WHERE device_id=(SELECT device_id FROM submissions WHERE id={fault_a})",
                day(5)
            ),
            [UntilDay(8), UntilDay(5), UntilDay(12), Keep(EVENT_OPEN)],
        ),
        // 还开着的事件（101-02 的）标争议保留：事件没关，原因仍报「未关闭」
        ("UPDATE abnormal_events SET dispute_hold=1 WHERE state='open'".into(), [UntilDay(8), UntilDay(5), UntilDay(12), Keep(EVENT_OPEN)]),
        // 它关闭了（1 天后），争议保留还在
        (
            format!("UPDATE abnormal_events SET state='closed', closed_at='{}T10:00:00+08:00' WHERE state='open'", day(1)),
            [UntilDay(8), UntilDay(5), UntilDay(12), Keep(EVENT_DISPUTE)],
        ),
        // 争议保留 20 天后解除
        (
            format!("UPDATE abnormal_events SET dispute_hold=0, dispute_released_at='{}T10:00:00+08:00' WHERE dispute_hold=1", day(20)),
            [UntilDay(8), UntilDay(5), UntilDay(12), UntilDay(20)],
        ),
        // 把 101-01 的事件挪到 3 天前就关了：关闭在照片所在记录之前的事件不算关联，故障照只剩它那条记录的疑问了结日（2 天后）
        (
            format!(
                "UPDATE abnormal_events SET opened_at='{0}T08:00:00+08:00', closed_at='{0}T09:00:00+08:00' WHERE dispute_hold=0 AND dispute_released_at IS NULL",
                day(-3)
            ),
            [UntilDay(8), UntilDay(2), UntilDay(12), UntilDay(20)],
        ),
    ];
    for (step, (sql, verdicts)) in stages.iter().enumerate() {
        if !sql.is_empty() {
            admin.execute(sql.as_str(), &[]).unwrap_or_else(|e| panic!("第 {step} 阶段改库 {sql}：{e}"));
        }
        for ((name, kind, device_id), verdict) in photos.iter().zip(verdicts) {
            for release_days in [0, 30] {
                let expected = match verdict {
                    Free => Hold::Free,
                    Keep(reason) => Hold::Indefinite(reason),
                    UntilDay(offset) => Hold::Until(today + chrono::Duration::days(offset + release_days)),
                    UntilDate(date) => Hold::Until(date.parse::<NaiveDate>().expect("日期") + chrono::Duration::days(release_days)),
                };
                let hold = photo_hold(&mut client, name, kind, *device_id, release_days).expect("判定");
                assert_eq!(hold, expected, "第 {step} 阶段 设备 {device_id} 的 {kind} 照片，解除后再留 {release_days} 天");
            }
        }
    }
}

/// 一个目录下的全部文件（相对路径，排好序）。
fn files_under(root: &Path) -> Vec<PathBuf> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                out.push(path.strip_prefix(root).expect("相对").to_path_buf());
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

/// 整轮轮换的口径（业务规格 第 11 条：原图保留到所在分区截止日后 2 个月，压缩副本 36 个月；被保护的跳过并记下
/// 「哪天判的、哪天再判」，没到再判日不重复判；孤儿文件放够久才删；有删除的轮次留一条痕；原工单 #43）。
/// 逐轮核对三样：返回的说明、登记表（照片所属记录, 种类, 原图删没删, 副本删没删, 哪天判过保护, 哪天再判）、盘上文件在不在。
/// 期望行里的日期以「原图到期当天」为基准（{D}）。
#[test]
fn 整轮轮换_逐轮的说明_登记表与留下的文件() {
    let Some(fx) = pg_fixture() else { return };
    let photos = hold_scene(&fx);
    assert_eq!(photos.len(), 4);
    fx.run_worker();
    let mut client = fx.client();
    let mut admin = fx.test_db.migrator_client();
    // 铭牌照 a 的标红闭环（可删）；铭牌照 b 另加一条待复核；故障照跟着异常事件（未关闭）
    admin.execute("UPDATE flags SET reviewed_at='2000-01-01T00:00:00+08:00', reviewer='测试', review_note='测试'", &[]).expect("闭环");
    let plate_b = submission_id(&mut client, "uuid-rot-pg-plate-b");
    admin
        .execute(
            "INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk) SELECT id, device_id, '测试', '测试', '2026-01-01T08:00:00+08:00', 'low' FROM submissions WHERE id=$1",
            &[&plate_b],
        )
        .expect("待复核");
    let partition: String = client.query_one("SELECT partition FROM photo_files LIMIT 1", &[]).expect("分区").get(0);
    const ORPHAN: &str = "ffffffffffffffffffffffffffffffff.jpg";
    let orphan = original_path(&fx.config, &partition, ORPHAN);
    std::fs::write(&orphan, b"orphan").expect("孤儿文件");
    age_file(&orphan, 3);
    let policy = RotationPolicy { batch_size: 1, batch_pause: Duration::ZERO, ..RotationPolicy::default() };
    let expire = first_expired_day(&partition);
    let expect = Placeholders::new(expire);
    // 盘上的文件：每张照片的原图、压缩副本在不在，孤儿文件在不在，照片目录下一共几个文件
    let mut file_client = fx.client();
    let mut files = || -> Vec<(&'static str, Rows)> {
        let mut rows: Rows = text_rows(&mut file_client, "SELECT s.submission_uuid, p.kind, p.name, p.partition FROM photo_files p JOIN submissions s ON s.id=p.submission_id")
            .into_iter()
            .map(|row| {
                let original = if original_path(&fx.config, &row[3], &row[2]).is_file() { "原图文件在" } else { "原图文件没了" };
                let work = if work_path(&fx.config, &row[3], &row[2]).is_file() { "副本文件在" } else { "副本文件没了" };
                vec![row[0].clone(), row[1].clone(), original.to_string(), work.to_string()]
            })
            .collect();
        rows.push(vec!["孤儿文件".into(), "-".into(), if orphan.is_file() { "在" } else { "没了" }.into(), "-".into()]);
        rows.push(vec!["文件总数".into(), files_under(&fx.config.data_dir.join("photos")).len().to_string(), "-".into(), "-".into()]);
        vec![("files", rows)]
    };
    let mut steps = Steps::new(vec![(
        "photo_files",
        "SELECT s.submission_uuid, p.kind, CASE WHEN p.original_purged_at IS NOT NULL THEN '原图已删' ELSE '原图在' END, \
                CASE WHEN p.work_purged_at IS NOT NULL THEN '副本已删' ELSE '副本在' END, COALESCE(p.hold_checked_on,'-'), COALESCE(p.hold_recheck_on,'-') \
         FROM photo_files p JOIN submissions s ON s.id=p.submission_id"
            .to_string(),
    )]);
    let done = rotate_expired(&fx.config, &mut client, expire - chrono::Duration::days(1), &policy).expect("轮换");
    assert!(done.is_empty(), "到期前一天：什么都不该做，实际 {done:?}");
    steps.check_with(&mut client, "到期前一天", &expect, files(), &[
        added("photo_files", &[
            &["uuid-rot-pg-fault-a", "fault", "原图在", "副本在", "-", "-"],
            &["uuid-rot-pg-fault-b", "fault", "原图在", "副本在", "-", "-"],
            &["uuid-rot-pg-plate-a", "plate", "原图在", "副本在", "-", "-"],
            &["uuid-rot-pg-plate-b", "plate", "原图在", "副本在", "-", "-"],
        ]),
        added("files", &[
            &["uuid-rot-pg-fault-a", "fault", "原图文件在", "副本文件在"],
            &["uuid-rot-pg-fault-b", "fault", "原图文件在", "副本文件在"],
            &["uuid-rot-pg-plate-a", "plate", "原图文件在", "副本文件在"],
            &["uuid-rot-pg-plate-b", "plate", "原图文件在", "副本文件在"],
            &["孤儿文件", "-", "在", "-"],
            &["文件总数", "9", "-", "-"],
        ]),
    ]);
    let done = rotate_expired(&fx.config, &mut client, expire, &policy).expect("轮换");
    // 跳过的原因按首次遇到的先后列；照片按照片名的字节序逐张判，而照片名是随机生成的，所以先后要按这次的照片名算
    let [_, fault_a, plate_b, fault_b] = [0, 1, 2, 3].map(|index| photos[index].0.as_str());
    let skipped = if plate_b < fault_a.min(fault_b) { "关联记录待复核 1 张、关联异常事件未关闭 2 张" } else { "关联异常事件未关闭 2 张、关联记录待复核 1 张" };
    assert_eq!(done, [format!("原图分区 {partition} 已过保留期（2 个月），删除 1 张、孤儿文件 1 个，共 0.0 MB；跳过 {skipped}")], "到期当天：轮换说明");
    steps.check_with(&mut client, "到期当天", &expect, files(), &[
        changed(
            "photo_files",
            &[
                &["uuid-rot-pg-fault-a", "fault", "原图在", "副本在", "-", "-"],
                &["uuid-rot-pg-fault-b", "fault", "原图在", "副本在", "-", "-"],
                &["uuid-rot-pg-plate-a", "plate", "原图在", "副本在", "-", "-"],
                &["uuid-rot-pg-plate-b", "plate", "原图在", "副本在", "-", "-"],
            ],
            &[
                &["uuid-rot-pg-fault-a", "fault", "原图在", "副本在", "{D}", "{D+1}"],
                &["uuid-rot-pg-fault-b", "fault", "原图在", "副本在", "{D}", "{D+1}"],
                &["uuid-rot-pg-plate-a", "plate", "原图已删", "副本在", "-", "-"],
                &["uuid-rot-pg-plate-b", "plate", "原图在", "副本在", "{D}", "{D+1}"],
            ],
        ),
        changed(
            "files",
            &[
                &["uuid-rot-pg-plate-a", "plate", "原图文件在", "副本文件在"],
                &["孤儿文件", "-", "在", "-"],
                &["文件总数", "9", "-", "-"],
            ],
            &[
                &["uuid-rot-pg-plate-a", "plate", "原图文件没了", "副本文件在"],
                &["孤儿文件", "-", "没了", "-"],
                &["文件总数", "7", "-", "-"],
            ],
        ),
    ]);
    // 复核闭环（到期后第 2 天）、关闭事件（到期后第 5 天）
    let reviewed = expire + chrono::Duration::days(2);
    admin.execute(format!("UPDATE flags SET reviewed_at='{reviewed}T09:00:00+08:00', reviewer='测试', review_note='测试' WHERE reviewed_at IS NULL").as_str(), &[]).expect("复核");
    let closed = expire + chrono::Duration::days(5);
    admin.execute(format!("UPDATE abnormal_events SET state='closed', closed_at='{closed}T10:00:00+08:00' WHERE state='open'").as_str(), &[]).expect("关闭事件");
    let done = rotate_expired(&fx.config, &mut client, expire + chrono::Duration::days(1), &policy).expect("轮换");
    assert!(done.is_empty(), "次日重判：什么都不该做，实际 {done:?}");
    steps.check_with(&mut client, "次日重判", &expect, files(), &[
        changed(
            "photo_files",
            &[
                &["uuid-rot-pg-fault-a", "fault", "原图在", "副本在", "{D}", "{D+1}"],
                &["uuid-rot-pg-fault-b", "fault", "原图在", "副本在", "{D}", "{D+1}"],
                &["uuid-rot-pg-plate-b", "plate", "原图在", "副本在", "{D}", "{D+1}"],
            ],
            &[
                &["uuid-rot-pg-fault-a", "fault", "原图在", "副本在", "{D+1}", "{D+35}"],
                &["uuid-rot-pg-fault-b", "fault", "原图在", "副本在", "{D+1}", "{D+35}"],
                &["uuid-rot-pg-plate-b", "plate", "原图在", "副本在", "{D+1}", "{D+32}"],
            ],
        ),
    ]);
    let done = rotate_expired(&fx.config, &mut client, expire + chrono::Duration::days(20), &policy).expect("轮换");
    assert!(done.is_empty(), "未到重判日：什么都不该做，实际 {done:?}");
    steps.check_with(&mut client, "未到重判日", &expect, files(), &[
    ]);
    let done = rotate_expired(&fx.config, &mut client, closed + chrono::Duration::days(30), &policy).expect("轮换");
    assert_eq!(done, [format!("原图分区 {partition} 已过保留期（2 个月），删除 3 张，共 0.0 MB")], "保留期满：轮换说明");
    steps.check_with(&mut client, "保留期满", &expect, files(), &[
        changed(
            "photo_files",
            &[
                &["uuid-rot-pg-fault-a", "fault", "原图在", "副本在", "{D+1}", "{D+35}"],
                &["uuid-rot-pg-fault-b", "fault", "原图在", "副本在", "{D+1}", "{D+35}"],
                &["uuid-rot-pg-plate-b", "plate", "原图在", "副本在", "{D+1}", "{D+32}"],
            ],
            &[
                &["uuid-rot-pg-fault-a", "fault", "原图已删", "副本在", "{D+1}", "{D+35}"],
                &["uuid-rot-pg-fault-b", "fault", "原图已删", "副本在", "{D+1}", "{D+35}"],
                &["uuid-rot-pg-plate-b", "plate", "原图已删", "副本在", "{D+1}", "{D+32}"],
            ],
        ),
        changed(
            "files",
            &[
                &["uuid-rot-pg-fault-a", "fault", "原图文件在", "副本文件在"],
                &["uuid-rot-pg-fault-b", "fault", "原图文件在", "副本文件在"],
                &["uuid-rot-pg-plate-b", "plate", "原图文件在", "副本文件在"],
                &["文件总数", "7", "-", "-"],
            ],
            &[
                &["uuid-rot-pg-fault-a", "fault", "原图文件没了", "副本文件在"],
                &["uuid-rot-pg-fault-b", "fault", "原图文件没了", "副本文件在"],
                &["uuid-rot-pg-plate-b", "plate", "原图文件没了", "副本文件在"],
                &["文件总数", "4", "-", "-"],
            ],
        ),
    ]);
    let done = rotate_expired(&fx.config, &mut client, first_expired_day(&partition).checked_add_months(Months::new(34)).expect("加月"), &policy).expect("轮换");
    assert_eq!(done, [format!("压缩副本分区 {partition} 已过保留期（36 个月），删除 4 张，共 0.0 MB")], "工作副本到期：轮换说明");
    steps.check_with(&mut client, "工作副本到期", &expect, files(), &[
        changed(
            "photo_files",
            &[
                &["uuid-rot-pg-fault-a", "fault", "原图已删", "副本在", "{D+1}", "{D+35}"],
                &["uuid-rot-pg-fault-b", "fault", "原图已删", "副本在", "{D+1}", "{D+35}"],
                &["uuid-rot-pg-plate-a", "plate", "原图已删", "副本在", "-", "-"],
                &["uuid-rot-pg-plate-b", "plate", "原图已删", "副本在", "{D+1}", "{D+32}"],
            ],
            &[
                &["uuid-rot-pg-fault-a", "fault", "原图已删", "副本已删", "{D+1}", "{D+35}"],
                &["uuid-rot-pg-fault-b", "fault", "原图已删", "副本已删", "{D+1}", "{D+35}"],
                &["uuid-rot-pg-plate-a", "plate", "原图已删", "副本已删", "-", "-"],
                &["uuid-rot-pg-plate-b", "plate", "原图已删", "副本已删", "{D+1}", "{D+32}"],
            ],
        ),
        changed(
            "files",
            &[
                &["uuid-rot-pg-fault-a", "fault", "原图文件没了", "副本文件在"],
                &["uuid-rot-pg-fault-b", "fault", "原图文件没了", "副本文件在"],
                &["uuid-rot-pg-plate-a", "plate", "原图文件没了", "副本文件在"],
                &["uuid-rot-pg-plate-b", "plate", "原图文件没了", "副本文件在"],
                &["文件总数", "4", "-", "-"],
            ],
            &[
                &["uuid-rot-pg-fault-a", "fault", "原图文件没了", "副本文件没了"],
                &["uuid-rot-pg-fault-b", "fault", "原图文件没了", "副本文件没了"],
                &["uuid-rot-pg-plate-a", "plate", "原图文件没了", "副本文件没了"],
                &["uuid-rot-pg-plate-b", "plate", "原图文件没了", "副本文件没了"],
                &["文件总数", "0", "-", "-"],
            ],
        ),
    ]);
    let audit: Vec<String> =
        client.query("SELECT detail FROM audit_log WHERE action='照片到期轮换清理' ORDER BY id", &[]).unwrap().iter().map(|r| r.get(0)).collect();
    assert_eq!(audit.len(), 3, "有删除的轮次各一条留痕：{audit:?}");
}

/// 把照片都记成处理过（只看别的保护层时用）：没处理过的一律不清理（工单 #99）。
fn mark_processed(fx: &PgFixture) {
    fx.exec("UPDATE photo_files SET processed_at='2000-01-01T00:00:00+08:00'");
}

/// 几台设备各一张可删的铭牌照（标红已闭环、已处理过）。返回（分区, 照片名按设备号排）。
fn free_plates(fx: &PgFixture, count: usize) -> (String, Vec<String>) {
    let mut client = fx.client();
    let all: Vec<Device> = crate::devices::pg::all_devices(&mut client).expect("设备").into_iter().filter(|d| d.retired_at.is_none()).collect();
    for index in 0..count {
        let device = &all[index % all.len()];
        fx.import(&plate_record(fx, device, &format!("uuid-rot-pg-free-{index:03}"), 200 + index as u32));
    }
    fx.test_db.migrator_client().execute("UPDATE flags SET reviewed_at='2000-01-01T00:00:00+08:00', reviewer='测试', review_note='测试'", &[]).expect("闭环");
    mark_processed(fx);
    let rows: Vec<(String, String)> =
        client.query("SELECT name, partition FROM photo_files ORDER BY device_id, name", &[]).unwrap().iter().map(|r| (r.get(0), r.get(1))).collect();
    (rows[0].1.clone(), rows.into_iter().map(|r| r.0).collect())
}

fn purged(client: &mut Client, name: &str) -> bool {
    client.query_one("SELECT original_purged_at IS NOT NULL FROM photo_files WHERE name=$1", &[&name]).unwrap().get(0)
}

#[test]
fn 分批短事务_某批事务回滚时文件还在_提交之后才删() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let (partition, names) = free_plates(&fx, 3);
    assert_eq!(names.len(), 3);
    // 第二张登记清理时让事务体报错（触发器模拟提交前失败）：第一批已提交、文件已删；第二批整批回滚、文件原样；第三批没轮到
    let mut migrator = db.migrator_client();
    migrator
        .batch_execute(&format!(
            "CREATE FUNCTION test_fail_purge() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
               IF NEW.name = '{}' AND NEW.original_purged_at IS NOT NULL THEN RAISE EXCEPTION '模拟提交前失败'; END IF; RETURN NEW; END $$; \
             CREATE TRIGGER test_fail_purge BEFORE UPDATE ON photo_files FOR EACH ROW EXECUTE FUNCTION test_fail_purge();",
            names[1]
        ))
        .expect("建触发器");
    let mut client = db.app_client();
    let policy = RotationPolicy { batch_size: 1, batch_pause: Duration::ZERO, ..RotationPolicy::default() };
    let expire = first_expired_day(&partition);
    let error = rotate_expired(&fx.config, &mut client, expire, &policy).expect_err("第二批失败");
    assert!(format!("{error:#}").contains("模拟提交前失败"), "{error:#}");
    let path = |name: &str| original_path(&fx.config, &partition, name);
    assert!(purged(&mut client, &names[0]) && !path(&names[0]).exists(), "第一批：已提交，文件已删");
    assert!(!purged(&mut client, &names[1]) && path(&names[1]).is_file(), "第二批：事务回滚，文件还在");
    assert!(!purged(&mut client, &names[2]) && path(&names[2]).is_file(), "第三批：没轮到");
    assert!(longest_write_tx_of_last_round() > Duration::ZERO, "记下本轮最长写事务");
    migrator.batch_execute("DROP TRIGGER test_fail_purge ON photo_files; DROP FUNCTION test_fail_purge();").expect("删触发器");
    let done = rotate_expired(&fx.config, &mut client, expire, &policy).expect("再轮换");
    assert!(done.len() == 1 && done[0].contains("删除 2 张"), "{done:?}");
    for name in &names {
        assert!(purged(&mut client, name) && !path(name).exists());
    }
    let audits: i64 = client.query_one("SELECT COUNT(*) FROM audit_log WHERE action='照片到期轮换清理'", &[]).unwrap().get(0);
    assert_eq!(audits, 1, "失败的那轮没写留痕，成功的一轮一条");
    // 工作副本区没有文件（照片没处理），指纹不动
    assert!(!work_path(&fx.config, &partition, &names[0]).exists());
}

#[test]
fn 孤儿文件放够久才删_刚写进来的不删() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let (partition, names) = free_plates(&fx, 1);
    // 名单里的一张照片被保护（待复核）；目录里另有两张不在名单的：一张刚写（可能是正在导入、还没提交）、一张放了两天
    let mut client = db.app_client();
    client
        .execute(
            "INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk) SELECT submission_id, device_id, '测试', '测试', '2026-01-01T08:00:00+08:00', 'low' FROM photo_files",
            &[],
        )
        .unwrap();
    let fresh = original_path(&fx.config, &partition, "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee.jpg");
    let stale = original_path(&fx.config, &partition, "dddddddddddddddddddddddddddddddd.jpg");
    std::fs::write(&fresh, b"importing").unwrap();
    std::fs::write(&stale, b"orphan").unwrap();
    age_file(&stale, 2);
    let policy = RotationPolicy { batch_pause: Duration::ZERO, ..RotationPolicy::default() };
    let done = rotate_expired(&fx.config, &mut client, first_expired_day(&partition), &policy).expect("轮换");
    assert!(done.len() == 1 && done[0].contains("删除 0 张") && done[0].contains("孤儿文件 1 个") && done[0].contains("关联记录待复核 1 张"), "{done:?}");
    assert!(!stale.exists(), "放够久的孤儿删掉");
    assert!(fresh.is_file(), "刚写进来的不删（可能是导入还没提交）");
    assert!(original_path(&fx.config, &partition, &names[0]).is_file(), "被保护的照片留着");
}

#[test]
fn 两个进程同时轮换同一分区_每张只删一次() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let (partition, names) = free_plates(&fx, 16);
    let expire = first_expired_day(&partition);
    let threads = 3;
    let barrier = Arc::new(Barrier::new(threads));
    let config = Arc::new(fx.config.clone());
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let (barrier, config) = (barrier.clone(), config.clone());
            let mut client = db.app_client();
            std::thread::spawn(move || {
                let policy = RotationPolicy { batch_size: 2, batch_pause: Duration::ZERO, ..RotationPolicy::default() };
                barrier.wait();
                rotate_expired(&config, &mut client, expire, &policy).expect("轮换")
            })
        })
        .collect();
    let details: Vec<String> = handles.into_iter().flat_map(|h| h.join().expect("线程")).collect();
    let removed: usize =
        details.iter().map(|d| d.split("删除 ").nth(1).and_then(|rest| rest.split(' ').next()).and_then(|n| n.parse::<usize>().ok()).expect("删除张数")).sum();
    assert_eq!(removed, names.len(), "合计每张只删一次：{details:?}");
    let mut client = db.app_client();
    for name in &names {
        assert!(purged(&mut client, name) && !original_path(&fx.config, &partition, name).exists());
    }
}

#[test]
fn 定时入口_一小时内只跑一轮() {
    let Some(db) = TestDb::create() else { return };
    let dir = tempfile::tempdir().expect("临时目录");
    let config = test_config(dir.path());
    let partition = "2020-01";
    let orphan = original_path(&config, partition, "cccccccccccccccccccccccccccccccc.jpg");
    std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    std::fs::write(&orphan, b"orphan").unwrap();
    age_file(&orphan, 2);
    let mut client = db.app_client();
    let done = run_if_due(&config, &mut client).expect("第一轮");
    assert!(done.len() == 1 && done[0].contains("孤儿文件 1 个"), "{done:?}");
    assert!(!orphan.exists());
    std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    std::fs::write(&orphan, b"orphan").unwrap();
    age_file(&orphan, 2);
    assert!(run_if_due(&config, &mut client).expect("第二轮").is_empty(), "没到一小时不跑");
    assert!(orphan.is_file());
}
