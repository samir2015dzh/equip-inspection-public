//! 工单 #74①：照片到期轮换（业务规格 第 2 条；#20 三期；#23 分批短事务与重判日）。
//!
//! 现行版原先只有「逐轮与旧版一致」的对拍和并发、回滚用例，没有写死的期望值；这里直接断言：
//! 原图到期才删、指纹与工作副本保留、孤儿清理、删除留痕；待复核、争议保留、异常事件未关闭的照片跳过，解除或关闭满 30 天后才删；
//! 分批短事务整轮只留一条痕；被保护的照片记重判日；改单沿用的故障照同样受保护。

use crate::flag_review::pg as review;
use crate::identity::ROLE_DIVISION_STAFF;
use crate::photo_rotation::pg::{ORPHAN_MIN_AGE, photo_hold, rotate_expired};
use crate::photo_rotation::{Hold, RotationPolicy, longest_write_tx_of_last_round};
use crate::photos::{OriginalFile, PhotoView, original_path, work_path};
use crate::pg::write_tx;
use crate::store;
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission};
use crate::worker::PHOTO_LANE;
use crate::worker::queue::{Executor, LeaseKeeper, Task, process_available};
use chrono::{Duration, Months, NaiveDate};
use ei_core::calendar::{factory_now, shift_of};
use ei_core::contract::{PhotoBlob, Record};
use postgres::Client;

/// 复核闭环 / 解除争议保留 / 事件关闭之后照片再保留的天数（第 2 条；与轮换策略默认值一致）。
const HOLD_RELEASE_DAYS: i64 = 30;
/// 照片分区的截止日是每月 20 日（点检月口径）。
const PARTITION_CUTOFF_DAY: u32 = 20;
/// 原图保留的月数（第 2 条）。
const ORIGINAL_KEEP_MONTHS: u32 = 2;
/// 压缩工作副本保留的月数（3 年）。
const WORK_COPY_KEEP_MONTHS: u32 = 36;
/// 把现有标红一律记成很久以前已复核闭环（只想看别的保护层时用）。
const CLOSE_ALL_FLAGS: &str = "UPDATE flags SET reviewed_at='2000-01-01T00:00:00+08:00', reviewer='测试', review_note='测试'";

/// 分区原图到期后的第一天（分区截止日 + 保留月数 + 1 天）。
fn first_expired_day(partition: &str) -> NaiveDate {
    let (year, month) = partition.split_once('-').expect("分区名");
    let cutoff = NaiveDate::from_ymd_opt(year.parse().expect("年"), month.parse().expect("月"), PARTITION_CUTOFF_DAY).expect("截止日");
    cutoff.checked_add_months(Months::new(ORIGINAL_KEEP_MONTHS)).expect("加月") + Duration::days(1)
}

/// 导入一条当班提交：`plate_seed` 给了就带铭牌照；`fault_seed` 给了就把第一项判异常并挂一张故障照。返回记录编号。
fn import_with_photos(fx: &PgFixture, code: &str, uuid: &str, plate_seed: Option<u32>, fault_seed: Option<u32>) -> i64 {
    let device = fx.device(code);
    let item = pg_first_item_name(fx, &device);
    let now = factory_now();
    let (on, shift) = shift_of(&now);
    let abnormal: Vec<&str> = if fault_seed.is_some() { vec![item.as_str()] } else { Vec::new() };
    let mut record = pg_submission(fx, &device, uuid, on, shift, now, &abnormal);
    if let Record::Submission { data, .. } = &mut record {
        data.plate_photo = plate_seed.map(|seed| PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(seed, None)));
        if let Some(seed) = fault_seed {
            for result in data.results.iter_mut().filter(|r| r.item_name == item) {
                result.fault_photos = vec![PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(seed, None))];
            }
        }
    }
    fx.import(&record);
    fx.client().query_one("SELECT id FROM submissions WHERE submission_uuid=$1", &[&uuid]).expect("记录").get(0)
}

/// 把照片都记成处理过（只看别的保护层时用）：没处理过的一律不清理（工单 #99）。
fn mark_processed(fx: &PgFixture) {
    fx.exec("UPDATE photo_files SET processed_at='2000-01-01T00:00:00+08:00'");
}

/// 一张照片的登记（名字, 分区）。
fn photo_of(fx: &PgFixture, kind: &str, submission_id: i64) -> (String, String) {
    let row = fx.client().query_one("SELECT name, partition FROM photo_files WHERE kind=$1 AND submission_id=$2", &[&kind, &submission_id]).expect("照片登记");
    (row.get(0), row.get(1))
}

/// 原图是否已登记清理。
fn purged(fx: &PgFixture, name: &str) -> bool {
    fx.client().query_one("SELECT original_purged_at IS NOT NULL FROM photo_files WHERE name=$1", &[&name]).expect("登记").get(0)
}

/// 一张照片登记的（判定日, 重判日）。
fn recheck_of(fx: &PgFixture, name: &str) -> (Option<String>, Option<String>) {
    let row = fx.client().query_one("SELECT hold_checked_on, hold_recheck_on FROM photo_files WHERE name=$1", &[&name]).expect("登记");
    (row.get(0), row.get(1))
}

fn add_flag(fx: &PgFixture, submission_id: i64, kind: &str) -> i64 {
    let mut client = fx.client();
    let device_id: i64 = client.query_one("SELECT device_id FROM submissions WHERE id=$1", &[&submission_id]).expect("设备").get(0);
    write_tx(&mut client, "加标红", |tx| {
        store::pg::add_flag(tx, submission_id, device_id, kind, "测试")?;
        Ok(tx.query_one("SELECT MAX(id) FROM flags WHERE submission_id=$1", &[&submission_id])?.get(0))
    })
    .expect("标红")
}

/// 按默认策略、以 `today` 为今天跑一轮轮换，返回本轮的说明（什么都没删为空）。
fn rotate(fx: &PgFixture, today: NaiveDate) -> Vec<String> {
    rotate_expired(&fx.config, &mut fx.client(), today, &RotationPolicy::default()).expect("轮换")
}

fn hold_of(fx: &PgFixture, name: &str, kind: &str, device_id: i64) -> Hold {
    photo_hold(&mut fx.client(), name, kind, device_id, HOLD_RELEASE_DAYS).expect("判断")
}

/// 替身识别函数：铭牌读不清（不依赖本机装没装识别引擎）。
fn ocr_unreadable(_: &[u8]) -> Option<String> {
    Some(String::new())
}

/// 把照片车道里等着的任务处理完（生成压缩工作副本、登记指纹）。
fn process_photos(fx: &PgFixture) {
    let executor = Executor::with_lease(&PHOTO_LANE, 0, std::time::Duration::from_secs(60));
    let keeper = LeaseKeeper::new();
    let handler = |client: &mut Client, task: &Task, executor: &Executor| crate::photos::pg::process_photo_with_ocr(&fx.config, client, task, executor, ocr_unreadable);
    process_available(&mut fx.client(), &PHOTO_LANE, &executor, &keeper, &handler, None).expect("处理照片");
}

/// 第 2 条：原图过了保留期（分区截止日 + 2 个月）才删，到期前一天不动；指纹不删、压缩工作副本按年保留（3 年）；
/// 分区目录里没登记的孤儿文件一并清掉；删除留痕一条、再跑不重复留痕；清理后下载原图如实说明已清理，看图照常（给工作副本）。
#[test]
fn 照片轮换_到期删原图_指纹与工作副本保留_孤儿清理_删除留痕() {
    let Some(fx) = pg_fixture() else { return };
    let submission_id = import_with_photos(&fx, "101-01", "uuid-t74-rotate-000001", Some(7), None);
    process_photos(&fx);
    // 这里只验轮换本身：照片处理产生的标红先闭环（未闭环的标红会保护照片，另有用例）
    fx.exec(CLOSE_ALL_FLAGS);
    let (name, partition) = photo_of(&fx, "plate", submission_id);
    let original = original_path(&fx.config, &partition, &name);
    let work = work_path(&fx.config, &partition, &name);
    assert!(original.is_file() && work.is_file(), "原图与工作副本都在");
    // 孤儿文件：放得够久的才清（刚写进来的可能是导入还没提交）
    let orphan = original.with_file_name("ffffffffffffffffffffffffffffffff.jpg");
    std::fs::write(&orphan, b"orphan").expect("孤儿文件");
    std::fs::File::options().write(true).open(&orphan).expect("打开").set_modified(std::time::SystemTime::now() - ORPHAN_MIN_AGE * 2).expect("改修改时间");
    let expire = first_expired_day(&partition);
    assert!(rotate(&fx, expire - Duration::days(1)).is_empty(), "到期前一天不动");
    assert!(original.is_file());
    let done = rotate(&fx, expire);
    assert_eq!(done.len(), 1, "{done:?}");
    assert!(done[0].contains("原图分区") && done[0].contains("删除 1 张") && done[0].contains("孤儿文件 1 个"), "{done:?}");
    assert!(!original.exists() && !orphan.exists(), "原图与孤儿文件删掉");
    assert!(purged(&fx, &name));
    assert!(work.is_file(), "工作副本按年保留（默认 3 年）");
    assert_eq!(fx.client().query_one("SELECT COUNT(*) FROM fingerprints.photo_fingerprints WHERE photo_name=$1", &[&name]).expect("指纹").get::<_, i64>(0), 1, "指纹不删");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE actor='系统定时任务' AND action='照片到期轮换清理'"), 1, "删除留痕");
    assert!(rotate(&fx, expire).is_empty(), "再跑一轮不重复留痕");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='照片到期轮换清理'"), 1);
    // 页面下载原图：已清理如实说明；看图只给工作副本，照常可看
    let mut client = fx.client();
    assert_eq!(crate::photos::pg::read_original(&fx.config, &mut client, &name).expect("读").map(|r| r.0), Some(OriginalFile::Purged));
    assert!(matches!(crate::photos::pg::read_for_view(&fx.config, &mut client, &name).expect("读"), Some((PhotoView::Copy(_), _))));
    // 工作副本到 3 年才删
    let work_expire = expire.checked_add_months(Months::new(WORK_COPY_KEEP_MONTHS - ORIGINAL_KEEP_MONTHS)).expect("加月");
    assert!(work.is_file());
    rotate(&fx, work_expire);
    assert!(!work.exists(), "工作副本到期删除");
}

/// 第 2 条：关联记录有待复核标红、或被标争议保留的，照片无限期跳过；解除后从复核日与解除日中较晚的一天起再留 30 天才删。
#[test]
fn 照片轮换_待复核与争议保留的记录照片跳过_解除满30天后删() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let submission_id = import_with_photos(&fx, "101-01", "uuid-t74-rotate-000002", Some(8), None);
    mark_processed(&fx);
    let (name, partition) = photo_of(&fx, "plate", submission_id);
    let flag_id = add_flag(&fx, submission_id, store::FLAG_EXIF_TIME);
    let flag = |fx: &PgFixture| review::load_flag(&mut fx.client(), flag_id).expect("查").expect("有");
    let set_dispute = |hold: bool, note: &str| {
        write_tx(&mut fx.client(), "争议保留", |tx| review::set_flag_dispute(tx, &flag(&fx), hold, "设备员甲", note).map_err(anyhow::Error::from)).expect("争议保留")
    };
    let expire = first_expired_day(&partition);
    assert_eq!(hold_of(&fx, &name, "plate", device.id), Hold::Indefinite("关联记录待复核"));
    rotate(&fx, expire);
    assert!(!purged(&fx, &name), "待复核跳过");
    write_tx(&mut fx.client(), "复核", |tx| review::review(tx, &flag(&fx), ROLE_DIVISION_STAFF, "设备员甲", "现场误报", 1).map_err(anyhow::Error::from)).expect("复核");
    set_dispute(true, "申诉");
    assert_eq!(hold_of(&fx, &name, "plate", device.id), Hold::Indefinite("关联记录被标争议保留"));
    rotate(&fx, expire + Duration::days(400));
    assert!(!purged(&fx, &name), "争议保留无限期跳过");
    set_dispute(false, "");
    // 钉住复核与解除时刻（相对分区到期日，不依赖当前日期）：取两者中较晚的解除日起算 30 天
    let (reviewed, released) = (expire + Duration::days(3), expire + Duration::days(10));
    fx.client()
        .execute(
            "UPDATE flags SET reviewed_at=$1, dispute_released_at=$2 WHERE id=$3",
            &[&format!("{reviewed}T09:00:00+08:00"), &format!("{released}T09:00:00+08:00"), &flag_id],
        )
        .expect("钉住时刻");
    assert_eq!(hold_of(&fx, &name, "plate", device.id), Hold::Until(released + Duration::days(HOLD_RELEASE_DAYS)));
    let done = rotate(&fx, released + Duration::days(HOLD_RELEASE_DAYS - 1));
    assert!(!purged(&fx, &name) && done.is_empty(), "未满 30 天不删、也不写留痕");
    rotate(&fx, released + Duration::days(HOLD_RELEASE_DAYS));
    assert!(purged(&fx, &name), "解除满 30 天后删");
}

/// 第 2 条：故障原图跟随它的异常事件——事件未关闭、或被标争议保留的无限期跳过；事件关闭（且解除保留）满 30 天后才删。
#[test]
fn 照片轮换_故障原图跟随异常事件_未关闭与争议保留跳过_关闭满30天后删() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let submission_id = import_with_photos(&fx, "101-01", "uuid-t74-rotate-000003", None, Some(9));
    mark_processed(&fx);
    let (name, partition) = photo_of(&fx, "fault", submission_id);
    // 这条记录不带铭牌照，导入时标出「照片缺失」：先闭环，只看异常事件这一层保护
    fx.exec(CLOSE_ALL_FLAGS);
    let event_id = fx.count("SELECT id FROM abnormal_events WHERE state='open'");
    let expire = first_expired_day(&partition);
    let done = rotate(&fx, expire);
    assert!(!purged(&fx, &name) && done.is_empty(), "关联异常事件未关闭：跳过");
    assert_eq!(hold_of(&fx, &name, "fault", device.id), Hold::Indefinite("关联异常事件未关闭"));
    write_tx(&mut fx.client(), "人工关闭", |tx| crate::events::pg::close_manually(tx, event_id, "设备员甲", "已修好")).expect("关闭");
    let set_dispute = |hold: bool, note: &str| write_tx(&mut fx.client(), "事件争议保留", |tx| review::set_event_dispute(tx, event_id, hold, "设备员甲", note)).expect("争议保留");
    set_dispute(true, "待鉴定");
    assert_eq!(hold_of(&fx, &name, "fault", device.id), Hold::Indefinite("关联异常事件被标争议保留"));
    set_dispute(false, "");
    // 钉住关闭与解除时刻：关闭满 30 天之前不删、满了删
    let closed = expire + Duration::days(5);
    fx.client()
        .execute("UPDATE abnormal_events SET closed_at=$1, dispute_released_at=$1 WHERE id=$2", &[&format!("{closed}T10:00:00+08:00"), &event_id])
        .expect("钉住时刻");
    assert_eq!(hold_of(&fx, &name, "fault", device.id), Hold::Until(closed + Duration::days(HOLD_RELEASE_DAYS)));
    let done = rotate(&fx, closed + Duration::days(HOLD_RELEASE_DAYS - 1));
    assert!(!purged(&fx, &name) && done.is_empty());
    let done = rotate(&fx, closed + Duration::days(HOLD_RELEASE_DAYS));
    assert!(purged(&fx, &name), "事件关闭满 30 天后删：{done:?}");
}

/// #23：清理分批、每批一个短写事务——每批上限 1 张时 3 张照片分 3 批登记，照样全删、文件在提交之后删掉、
/// 整轮只留一条痕，并记下本轮最长的一次写事务。
#[test]
fn 照片轮换_分批短事务删除_每批一个事务_整轮只留一条痕() {
    let Some(fx) = pg_fixture() else { return };
    let codes = ["101-01", "101-02", "101-03"];
    let names: Vec<(String, String)> = codes
        .iter()
        .enumerate()
        .map(|(index, code)| photo_of(&fx, "plate", import_with_photos(&fx, code, &format!("uuid-t74-rotate-batch-{index:02}"), Some(20 + index as u32), None)))
        .collect();
    fx.exec(CLOSE_ALL_FLAGS);
    mark_processed(&fx);
    let partition = names[0].1.clone();
    let one_per_batch = RotationPolicy { batch_size: 1, batch_pause: std::time::Duration::ZERO, ..RotationPolicy::default() };
    let done = rotate_expired(&fx.config, &mut fx.client(), first_expired_day(&partition), &one_per_batch).expect("轮换");
    assert_eq!(done.len(), 1, "{done:?}");
    assert!(done[0].contains(&format!("删除 {} 张", codes.len())), "{done:?}");
    for (name, _) in &names {
        assert!(purged(&fx, name));
        assert!(!original_path(&fx.config, &partition, name).exists(), "提交之后删文件");
    }
    // 每批一个事务：每批 1 张，三张照片的清理登记就该是三个不同的事务写下的（xmin = 最后写这一行的事务号）
    assert_eq!(fx.count("SELECT COUNT(DISTINCT xmin::text) FROM photo_files"), codes.len() as i64, "每批各自一个写事务，不攒成一个长事务");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='照片到期轮换清理'"), 1, "分批不分留痕");
    assert!(longest_write_tx_of_last_round() > std::time::Duration::ZERO, "记下本轮最长写事务");
}

/// #23：被保护跳过的照片记下判定日与重判日，到重判日之前的各轮不再逐张判；到了重判日按当时的保护重判；
/// 时钟回拨（今天早于上次判定日）时照判，不被重判日挡住；保留期满即删。
#[test]
fn 照片轮换_被保护的照片记重判日_到日子前不重判_时钟回拨照判() {
    let Some(fx) = pg_fixture() else { return };
    let submission_id = import_with_photos(&fx, "101-01", "uuid-t74-rotate-recheck1", Some(31), None);
    mark_processed(&fx);
    let (name, partition) = photo_of(&fx, "plate", submission_id);
    fx.exec(CLOSE_ALL_FLAGS);
    let flag_id = add_flag(&fx, submission_id, store::FLAG_EXIF_TIME);
    let expire = first_expired_day(&partition);
    let next_day = expire + Duration::days(1);
    // 第一轮：待复核 → 无限期保留，次日再判
    assert!(rotate(&fx, expire).is_empty());
    assert_eq!(recheck_of(&fx, &name), (Some(expire.to_string()), Some(next_day.to_string())));
    // 复核闭环（钉在到期日当天）：照片保留到闭环后 30 天
    fx.client()
        .execute("UPDATE flags SET reviewed_at=$1, reviewer='测试', review_note='测试' WHERE id=$2", &[&format!("{expire}T09:00:00+08:00"), &flag_id])
        .expect("闭环");
    // 当天再跑：未到重判日，不重判（重判日不变）
    rotate(&fx, expire);
    assert_eq!(recheck_of(&fx, &name).1, Some(next_day.to_string()), "未到重判日不重判");
    // 次日：重判 → 保留到闭环后 30 天，重判日改为那天
    let until = expire + Duration::days(HOLD_RELEASE_DAYS);
    rotate(&fx, next_day);
    assert_eq!(recheck_of(&fx, &name), (Some(next_day.to_string()), Some(until.to_string())));
    // 时钟回拨（今天早于上次判定日）：照判，不被重判日挡住
    rotate(&fx, expire);
    assert_eq!(recheck_of(&fx, &name).0, Some(expire.to_string()), "回拨后按今天重判并改写判定日");
    assert!(!purged(&fx, &name));
    rotate(&fx, until);
    assert!(purged(&fx, &name), "保留期满删除");
}

/// #23：改单没重拍、沿用到后一版的故障照，后一版上有待复核标红时同样受保护（保护判定要顺着这一班的版本链找引用）。
#[test]
fn 照片轮换_改单沿用的故障照_后一版待复核同样保护() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let item = pg_first_item_name(&fx, &device);
    let first_id = import_with_photos(&fx, "101-01", "uuid-t74-rotate-inherit-1", None, Some(41));
    mark_processed(&fx);
    // 第 2 版：仍异常、没重拍故障照 → 沿用第 1 版的故障照
    let now = factory_now();
    let (on, shift) = shift_of(&now);
    let mut second = pg_submission(&fx, &device, "uuid-t74-rotate-inherit-2", on, shift, now + Duration::seconds(30), &[item.as_str()]);
    if let Record::Submission { data, .. } = &mut second {
        data.version = 2;
        data.edit_reason = "补充说明".into();
    }
    fx.import(&second);
    let mut client = fx.client();
    let second_id: i64 = client.query_one("SELECT id FROM submissions WHERE submission_uuid='uuid-t74-rotate-inherit-2'", &[]).expect("记录").get(0);
    let (name, _) = photo_of(&fx, "fault", first_id);
    let inherited: i64 = client
        .query_one("SELECT fault_inherited::BIGINT FROM submission_items WHERE submission_id=$1 AND fault_files LIKE $2", &[&second_id, &format!("%{name}%")])
        .expect("沿用")
        .get(0);
    assert_eq!(inherited, 1, "第 2 版沿用了第 1 版的故障照");
    // 只看标红这一层：先把所有标红闭环、把事件关掉（钉在很久以前），此时照片没有任何保护
    fx.exec(CLOSE_ALL_FLAGS);
    fx.exec("UPDATE abnormal_events SET state='closed', closed_at=opened_at");
    assert!(!matches!(hold_of(&fx, &name, "fault", device.id), Hold::Indefinite(_)), "标红都闭环、事件已关：不再无限期保留");
    // 给第 2 版加一个待复核标红：照片登记在第 1 版名下，也要保护
    add_flag(&fx, second_id, store::FLAG_EXIF_TIME);
    assert_eq!(hold_of(&fx, &name, "fault", device.id), Hold::Indefinite("关联记录待复核"));
}
