//! 工单 #75 验收测试：摆渡导入的照片原图、照片处理的压缩副本，先落盘再登记进库。
//!
//! 要防的事：数据库提交是强持久的，照片文件若还只在系统缓存里，宿主机这时断电，就成了「账上有这张照片、盘上没有或是空的」，
//! 重新导入又会被提交编号去重挡成「重复」。
//!
//! 这些用例证明了什么：经 `durable_fs` 的观察点记下每一步落盘发生时库里的样子，断言
//!   - 每张原图的文件落盘、暂存目录落盘，都发生在「照片登记与记录入账的事务提交」之前（那一刻另一条连接还查不到登记）；
//!   - 归位改名之后，正式分区目录与暂存目录各再落一次盘（那一刻登记已经查得到）；
//!   - 压缩副本的文件与目录落盘，都发生在「标成已处理」之前；
//!   - 任何一步落盘报错，都不登记、不入账（或不标已处理），重试照常。
//!
//! 没证明什么：真断电时文件系统与磁盘是不是真把数据留住——那要拔电或用故障注入的块设备才验得了，单元测试里的「落盘」
//! 只验到「该调的系统调用按该有的先后调了」。改动前这些用例是红的（没有任何一步落盘，观察点一次都不会被叫到）。
//!
//! 需要 PostgreSQL（EI_TEST_PG_URL），CI 里 EI_REQUIRE_PG=1 强制运行。样例数据一律虚构。

use crate::durable_fs::{SyncStep, probe};
use crate::ferry_import::Outcome;
use crate::ferry_import::pg::{import_record, staging_root};
use crate::photos;
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission};
use chrono::Duration;
use ei_core::calendar::{Shift, factory_now, shift_times};
use ei_core::contract::{PhotoBlob, Record};
use ei_core::photo::sample_jpeg;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

// ---------------------------------------------------------------------------------------------
// 夹具
// ---------------------------------------------------------------------------------------------

/// 一步落盘，连同它发生那一刻另一条连接看到的库（已提交的）状态。
#[derive(Debug, Clone)]
struct Observed {
    step: SyncStep,
    /// 那一刻已登记的照片名
    registered: Vec<String>,
    /// 那一刻已标成处理完的照片名
    processed: Vec<String>,
    /// 那一刻已入账的点检记录数
    submissions: i64,
}

type Journal = Rc<RefCell<Vec<Observed>>>;

/// 装上观察点：本线程每做完一步落盘，就用另一条连接读一次库（读到的只有已提交的内容）并记下来。
/// `fail_at` 给了的话，第一步满足条件的落盘按失败处理（只失败一次）。
fn watch(fx: &PgFixture, fail_at: Option<fn(&SyncStep) -> bool>) -> (Journal, probe::Guard) {
    let journal: Journal = Rc::new(RefCell::new(Vec::new()));
    let (sink, mut observer_client, mut failed_once) = (journal.clone(), fx.client(), false);
    let guard = probe::observe(move |step| {
        let names = |client: &mut postgres::Client, sql: &str| -> Vec<String> { client.query(sql, &[]).expect("观察点读库").iter().map(|row| row.get(0)).collect() };
        let registered = names(&mut observer_client, "SELECT name FROM photo_files ORDER BY name");
        let processed = names(&mut observer_client, "SELECT name FROM photo_files WHERE processed_at IS NOT NULL ORDER BY name");
        let submissions: i64 = observer_client.query_one("SELECT COUNT(*) FROM submissions", &[]).expect("观察点读库").get(0);
        sink.borrow_mut().push(Observed { step: step.clone(), registered, processed, submissions });
        if !failed_once && fail_at.is_some_and(|matches| matches(step)) {
            failed_once = true;
            return Err(std::io::Error::other("模拟落盘失败"));
        }
        Ok(())
    });
    (journal, guard)
}

/// 一条带铭牌照、第一项判异常并带一张故障照的早班提交（昨天早班）。
fn record_with_photos(fx: &PgFixture, uuid: &str) -> Record {
    let device = fx.device("101-01");
    let day = factory_now().date_naive() - Duration::days(1);
    let first = pg_first_item_name(fx, &device);
    let received = shift_times(day, Shift::Early).starts_at + Duration::minutes(10);
    let mut record = pg_submission(fx, &device, uuid, day, Shift::Early, received, &[first.as_str()]);
    if let Record::Submission { data, .. } = &mut record {
        data.plate_photo = Some(PhotoBlob::from_bytes(&sample_jpeg(51, None)));
        data.results[0].fault_photos = vec![PhotoBlob::from_bytes(&sample_jpeg(52, None))];
    }
    record
}

/// 已登记的照片：（照片名, 分区）。
fn registered_photos(fx: &PgFixture) -> Vec<(String, String)> {
    fx.client().query("SELECT name, partition FROM photo_files ORDER BY name", &[]).expect("照片").iter().map(|row| (row.get(0), row.get(1))).collect()
}

fn files_in(directory: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(directory).map(|entries| entries.flatten().map(|entry| entry.path()).filter(|path| path.is_file()).collect()).unwrap_or_default()
}

/// 第一条满足条件的落盘在流水里的位置。
fn position(journal: &[Observed], wanted: impl Fn(&Observed) -> bool) -> Option<usize> {
    journal.iter().position(wanted)
}

fn is_file_step(step: &SyncStep) -> bool {
    matches!(step, SyncStep::File(_))
}

fn is_dir_step(step: &SyncStep) -> bool {
    matches!(step, SyncStep::Dir(_))
}

// ---------------------------------------------------------------------------------------------
// 导入：原图
// ---------------------------------------------------------------------------------------------

#[test]
fn t75_原图与暂存目录落盘之后才登记进库_归位后分区目录与暂存目录再落盘() {
    let Some(fx) = pg_fixture() else { return };
    let record = record_with_photos(&fx, "75010000000000000000000000000001");
    let (journal, guard) = watch(&fx, None);
    let outcome = import_record(&fx.config, &mut fx.client(), &record, true).expect("导入");
    drop(guard);
    assert!(matches!(outcome, Outcome::Imported(..)), "{outcome:?}");
    let journal = journal.borrow().clone();
    let photos = registered_photos(&fx);
    assert_eq!(photos.len(), 2, "铭牌照、故障照各一张");
    let staging = staging_root(&fx.config);
    for (name, partition) in &photos {
        // 这张原图在暂存区落盘那一刻：库里还没有它的登记，记录也还没入账
        let file_at = position(&journal, |seen| seen.step == SyncStep::File(staging.join(name))).unwrap_or_else(|| panic!("{name} 没有落盘：{journal:#?}"));
        assert!(journal[file_at].registered.is_empty() && journal[file_at].submissions == 0, "原图落盘时已经登记了：{:?}", journal[file_at]);
        // 之后暂存目录落盘（文件名这条目录项），那一刻仍没登记
        let dir_at = journal
            .iter()
            .enumerate()
            .position(|(index, seen)| index > file_at && seen.step == SyncStep::Dir(staging.clone()) && seen.registered.is_empty())
            .unwrap_or_else(|| panic!("{name} 落盘后、登记前没有同步暂存目录：{journal:#?}"));
        assert_eq!(journal[dir_at].submissions, 0);
        // 归位改名之后：正式分区目录、暂存目录各再落一次盘，那一刻登记已提交
        let partition_dir = crate::store::originals_root(&fx.config).join(partition);
        for directory in [&partition_dir, &staging] {
            assert!(
                journal.iter().any(|seen| seen.step == SyncStep::Dir(directory.to_path_buf()) && seen.registered.len() == 2 && seen.submissions == 1),
                "归位后没有同步 {}：{journal:#?}",
                directory.display()
            );
        }
        // 文件在正式位置、只读、内容完整；暂存区空了
        let placed = photos::original_path(&fx.config, partition, name);
        assert!(std::fs::metadata(&placed).expect("原图在位").permissions().readonly(), "原图只读");
        assert!(std::fs::read(&placed).expect("读原图").starts_with(&[0xFF, 0xD8]));
    }
    assert!(files_in(&staging).is_empty(), "暂存区不留文件");
    // 头一回出现的点检月分区目录：它在上级目录里的目录项也落了盘
    assert!(journal.iter().any(|seen| seen.step == SyncStep::Dir(crate::store::originals_root(&fx.config))), "新建分区目录后同步上级目录：{journal:#?}");
    // 登记之前的每一步落盘都在登记之后的每一步之前（没有交错：先落盘、后登记、再归位）
    let last_before = journal.iter().rposition(|seen| seen.registered.is_empty()).expect("有登记前的落盘");
    let first_after = position(&journal, |seen| !seen.registered.is_empty()).expect("有登记后的落盘");
    assert!(last_before < first_after);
}

#[test]
fn t75_原图落盘失败_不登记不入账_暂存不留残件_重试照常导入() {
    let Some(fx) = pg_fixture() else { return };
    let record = record_with_photos(&fx, "75020000000000000000000000000001");
    for (what, fail_at) in [("文件落盘", is_file_step as fn(&SyncStep) -> bool), ("暂存目录落盘", is_dir_step)] {
        let (journal, guard) = watch(&fx, Some(fail_at));
        let error = import_record(&fx.config, &mut fx.client(), &record, true).expect_err("落盘失败要报错");
        drop(guard);
        assert!(format!("{error:#}").contains("照片落暂存区失败"), "{what}：{error:#}");
        assert!(!journal.borrow().is_empty(), "{what}：观察点被叫到过");
        assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 0, "{what}失败：记录不入账");
        assert_eq!(fx.count("SELECT COUNT(*) FROM photo_files"), 0, "{what}失败：照片不登记");
        assert!(files_in(&staging_root(&fx.config)).is_empty(), "{what}失败：暂存区不留残件");
    }
    // 盘好了再来：照常导入
    let outcome = import_record(&fx.config, &mut fx.client(), &record, true).expect("重试");
    assert!(matches!(outcome, Outcome::Imported(..)), "{outcome:?}");
    for (name, partition) in registered_photos(&fx) {
        assert!(photos::original_path(&fx.config, &partition, &name).is_file());
    }
}

#[test]
fn t75_归位后目录落盘失败_报错让任务重试_记录不重复入账_照片在位() {
    let Some(fx) = pg_fixture() else { return };
    let record = record_with_photos(&fx, "75030000000000000000000000000001");
    // 登记之前也有目录落盘（建暂存目录、同步暂存目录），那些放过；让登记提交之后的第一步目录落盘失败
    let (mut observer_client, mut failed) = (fx.client(), false);
    let guard = probe::observe(move |step| {
        let registered: i64 = observer_client.query_one("SELECT COUNT(*) FROM photo_files", &[]).expect("观察点读库").get(0);
        if !failed && registered > 0 && is_dir_step(step) {
            failed = true;
            return Err(std::io::Error::other("模拟落盘失败"));
        }
        Ok(())
    });
    let error = import_record(&fx.config, &mut fx.client(), &record, true).expect_err("归位后落盘失败要报错");
    drop(guard);
    assert!(format!("{error:#}").contains("照片归位失败"), "{error:#}");
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 1, "记录已入账（登记在落盘失败之前已提交）");
    // 任务重试：只得到重复；收拾暂存区之后照片都在正式位置
    assert_eq!(import_record(&fx.config, &mut fx.client(), &record, true).expect("重试"), Outcome::Duplicate);
    crate::ferry_import::pg::recover_staged_photos(&fx.config, &mut fx.client()).expect("收拾暂存区");
    for (name, partition) in registered_photos(&fx) {
        assert!(photos::original_path(&fx.config, &partition, &name).is_file(), "{name} 在位");
    }
    assert!(files_in(&staging_root(&fx.config)).is_empty());
}

#[test]
fn t75_进程死在提交与归位之间_收拾暂存区归位后也落目录() {
    let Some(fx) = pg_fixture() else { return };
    let record = record_with_photos(&fx, "75040000000000000000000000000001");
    assert!(matches!(import_record(&fx.config, &mut fx.client(), &record, true).expect("导入"), Outcome::Imported(..)));
    // 把已归位的照片挪回暂存区，摆成「登记已提交、还没归位」的样子
    let staging = staging_root(&fx.config);
    let photos = registered_photos(&fx);
    for (name, partition) in &photos {
        std::fs::rename(photos::original_path(&fx.config, partition, name), staging.join(name)).expect("挪回暂存区");
    }
    let (journal, guard) = watch(&fx, None);
    assert_eq!(crate::ferry_import::pg::recover_staged_photos(&fx.config, &mut fx.client()).expect("收拾暂存区"), (2, 0));
    drop(guard);
    let journal = journal.borrow().clone();
    let partition_dir = crate::store::originals_root(&fx.config).join(&photos[0].1);
    for directory in [&partition_dir, &staging] {
        assert!(journal.iter().any(|seen| seen.step == SyncStep::Dir(directory.to_path_buf())), "归位后同步 {}：{journal:#?}", directory.display());
    }
    assert!(files_in(&staging).is_empty());
}

#[test]
fn t75_跨卷只能复制时_副本与目录落盘之后才删暂存里那份() {
    let dir = tempfile::tempdir().expect("临时目录");
    let (from, to) = (dir.path().join("staging").join("a.jpg"), dir.path().join("originals").join("a.jpg"));
    for path in [&from, &to] {
        std::fs::create_dir_all(path.parent().expect("上级")).expect("建目录");
    }
    std::fs::write(&from, sample_jpeg(53, None)).expect("暂存文件");
    // 每一步落盘发生时，暂存里那份都还在
    let seen: Rc<RefCell<Vec<(SyncStep, bool)>>> = Rc::new(RefCell::new(Vec::new()));
    let (sink, source) = (seen.clone(), from.clone());
    let guard = probe::observe(move |step| {
        sink.borrow_mut().push((step.clone(), source.exists()));
        Ok(())
    });
    crate::ferry_import::pg::copy_into_place(&from, &to).expect("复制归位");
    drop(guard);
    assert_eq!(
        *seen.borrow(),
        vec![(SyncStep::File(to.clone()), true), (SyncStep::Dir(to.parent().expect("上级").to_path_buf()), true)],
        "先副本落盘、再目录落盘，这期间暂存里那份一直在"
    );
    assert!(!from.exists(), "都落盘了才删暂存里那份");
    assert_eq!(std::fs::read(&to).expect("副本"), sample_jpeg(53, None));
    assert!(std::fs::metadata(&to).expect("属性").permissions().readonly(), "副本只读");
    // 副本落盘失败：暂存里那份不删，下一轮还能再挪
    std::fs::write(&from, sample_jpeg(53, None)).expect("再放一份");
    let target = dir.path().join("originals").join("b.jpg");
    let guard = probe::observe(|_| Err(std::io::Error::other("模拟落盘失败")));
    assert!(crate::ferry_import::pg::copy_into_place(&from, &target).is_err());
    drop(guard);
    assert!(from.exists(), "副本没落盘，暂存里那份留着");
}

// ---------------------------------------------------------------------------------------------
// 照片处理：压缩副本
// ---------------------------------------------------------------------------------------------

#[test]
fn t75_压缩副本与所在目录落盘之后才标成已处理() {
    let Some(fx) = pg_fixture() else { return };
    let record = record_with_photos(&fx, "75050000000000000000000000000001");
    assert!(matches!(import_record(&fx.config, &mut fx.client(), &record, true).expect("导入"), Outcome::Imported(..)));
    let photos = registered_photos(&fx);
    let (journal, guard) = watch(&fx, None);
    fx.run_worker(); // 照片车道在本线程上跑
    drop(guard);
    let journal = journal.borrow().clone();
    assert_eq!(fx.count("SELECT COUNT(*) FROM photo_files WHERE processed_at IS NOT NULL"), 2, "两张都处理完");
    for (name, partition) in &photos {
        let work = photos::work_path(&fx.config, partition, name);
        let file_at = position(&journal, |seen| seen.step == SyncStep::File(work.clone())).unwrap_or_else(|| panic!("{name} 的压缩副本没有落盘：{journal:#?}"));
        assert!(!journal[file_at].processed.contains(name), "压缩副本落盘时已经标了已处理：{:?}", journal[file_at]);
        let directory = work.parent().expect("上级").to_path_buf();
        assert!(
            journal.iter().enumerate().any(|(index, seen)| index > file_at && seen.step == SyncStep::Dir(directory.clone()) && !seen.processed.contains(name)),
            "{name} 的压缩副本落盘后、标已处理前没有同步目录：{journal:#?}"
        );
        assert!(std::fs::read(&work).expect("压缩副本在位").starts_with(&[0xFF, 0xD8]));
    }
}

#[test]
fn t75_压缩副本落盘失败_不标已处理_任务留着重试_重试后处理完() {
    let Some(fx) = pg_fixture() else { return };
    let record = record_with_photos(&fx, "75060000000000000000000000000001");
    assert!(matches!(import_record(&fx.config, &mut fx.client(), &record, true).expect("导入"), Outcome::Imported(..)));
    let (_journal, guard) = watch(&fx, Some(is_file_step));
    fx.run_worker();
    drop(guard);
    assert_eq!(fx.count("SELECT COUNT(*) FROM photo_files WHERE processed_at IS NOT NULL"), 1, "落盘失败的那张不标已处理，另一张照常");
    assert_eq!(fx.count("SELECT COUNT(*) FROM task_queue WHERE kind='process_photo' AND state='pending'"), 1, "失败的任务留着重试");
    fx.client().execute("UPDATE task_queue SET available_at='2000-01-01T00:00:00.000Z' WHERE state='pending'", &[]).expect("拨到期");
    fx.run_worker();
    assert_eq!(fx.count("SELECT COUNT(*) FROM photo_files WHERE processed_at IS NOT NULL"), 2, "重试后处理完");
}

// ---------------------------------------------------------------------------------------------
// 耗时：满包导入，落盘前后对比（手动运行）
// ---------------------------------------------------------------------------------------------

/// 一个满包的条数（采集端一个包最多 20 条）。
const RECORDS_PER_PACK: usize = 20;
/// 满包里每条记录两张照片的原始字节数：采集端一个包按 base64 膨胀后估算不超过 50 MB，20 条、每条约 1.87 MB，
/// 铭牌照占四分之三（与 `tests/ticket72_import_memory.rs` 的满包同一造法）。
const PLATE_BYTES: usize = 1_400_000;
const FAULT_BYTES: usize = 470_000;
/// 每种做法各导几个满包取中位数。
const TIMING_ROUNDS: usize = 5;

/// 假照片：JPEG 文件头 + 伪随机字节（固定种子；导入车道只按文件头认格式、存原图，不解码）。内容没有任何含义。
fn fake_photo(bytes: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = vec![0xFF, 0xD8, 0xFF];
    while out.len() < bytes {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(bytes);
    out
}

/// 造一个满包放进收件箱：一台设备、20 条不同班次的提交，每条一张铭牌照、一张故障照。返回包的字节数。
fn put_full_package(fx: &PgFixture, device_code: &str, round: usize) -> usize {
    let device = fx.backdate(&fx.device(device_code), 60);
    let first = pg_first_item_name(fx, &device);
    let first_day = factory_now().date_naive() - Duration::days(30 - (round as i64) * 7);
    let records: Vec<serde_json::Value> = (0..RECORDS_PER_PACK)
        .map(|n| {
            let day = first_day + Duration::days((n / 3) as i64);
            let shift = ei_core::calendar::SHIFTS_IN_ORDER[n % 3];
            let received = shift_times(day, shift).starts_at + Duration::minutes(10);
            let mut record = pg_submission(fx, &device, &format!("t75-full-{device_code}-{round}-{n:02}"), day, shift, received, &[first.as_str()]);
            if let Record::Submission { data, .. } = &mut record {
                let seed = (round * 1000 + n * 2) as u64 + device.id as u64 * 100_000;
                data.plate_photo = Some(PhotoBlob::from_bytes(&fake_photo(PLATE_BYTES, seed + 1)));
                data.results[0].fault_photos = vec![PhotoBlob::from_bytes(&fake_photo(FAULT_BYTES, seed + 2))];
            }
            serde_json::to_value(&record).expect("序列化")
        })
        .collect();
    let (_, filename, data) =
        ei_core::ferry_package::build_package(ei_core::ferry_package::Kind::Batch, &serde_json::json!({ "records": records }), &fx.config.passphrase, chrono::Utc::now());
    ei_core::ferry_package::write_atomically(&fx.config.ferry_inbox, &filename, &data).expect("写收件箱");
    data.len()
}

/// 满包导入耗时，落盘与不落盘各导几个包对比（同一个程序里交替着跑，免得先后顺序、缓存冷热偏向哪一边）。
/// 「不落盘」是把 `durable_fs` 里真正的落盘关掉（其余代码路径相同），等于改动前的做法。只打印数字，不设门槛：
/// 落盘耗时取决于磁盘，本机数字只说明量级。
#[test]
#[ignore = "耗时实测，手动运行（release）：cargo test --release -p ei-main t75_满包导入耗时 -- --ignored --nocapture"]
fn t75_满包导入耗时_落盘前后对比() {
    use crate::worker::IMPORT_LANE;
    use crate::worker::queue::{Executor, LeaseKeeper, process_available};
    let Some(fx) = pg_fixture() else { return };
    let devices = ["101-01", "101-02", "101-03", "101-04", "201-01", "201-02", "201-03", "201-04"];
    let mut client = fx.client();
    let mut samples: [Vec<std::time::Duration>; 2] = [Vec::new(), Vec::new()];
    let mut steps_per_package = 0usize;
    let mut package_bytes = 0usize;
    for round in 0..TIMING_ROUNDS * 2 {
        let real_sync = round % 2 == 1;
        package_bytes = put_full_package(&fx, devices[round % devices.len()], round / devices.len());
        crate::ferry_import::pg::collect_inbox(&fx.config, &mut client).expect("收件");
        let counter = Rc::new(RefCell::new(0usize));
        let sink = counter.clone();
        let guard = probe::observe(move |_| {
            *sink.borrow_mut() += 1;
            Ok(())
        });
        probe::set_real_sync(real_sync);
        let started = std::time::Instant::now();
        let handler = crate::ferry_import::pg::tests::dispatch(&fx.config);
        let handled = process_available(&mut client, &IMPORT_LANE, &Executor::new(&IMPORT_LANE, 0), &LeaseKeeper::new(), &handler, None).expect("导入车道");
        let elapsed = started.elapsed();
        probe::set_real_sync(true);
        drop(guard);
        assert_eq!(handled, 1, "一轮导一个包");
        steps_per_package = *counter.borrow();
        samples[usize::from(real_sync)].push(elapsed);
    }
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions") as usize, RECORDS_PER_PACK * TIMING_ROUNDS * 2, "每个包 20 条都入了账");
    assert_eq!(fx.count("SELECT COUNT(*) FROM photo_files") as usize, RECORDS_PER_PACK * TIMING_ROUNDS * 2 * 2, "每条两张照片都登记了");
    let median = |list: &mut Vec<std::time::Duration>| {
        list.sort_unstable();
        list[list.len() / 2]
    };
    let [without, with] = &mut samples;
    let (before, after) = (median(without), median(with));
    println!(
        "满包 {:.1} MB（{RECORDS_PER_PACK} 条、每条 2 张照片共 {:.2} MB）；每个包落盘 {steps_per_package} 步",
        package_bytes as f64 / 1e6,
        (PLATE_BYTES + FAULT_BYTES) as f64 / 1e6
    );
    println!("导入一个满包（中位数，各 {TIMING_ROUNDS} 个包）：不落盘 {:.0} ms → 落盘 {:.0} ms（多 {:.0} ms，每条记录多 {:.1} ms）", before.as_secs_f64() * 1e3, after.as_secs_f64() * 1e3, (after.as_secs_f64() - before.as_secs_f64()) * 1e3, (after.as_secs_f64() - before.as_secs_f64()) * 1e3 / RECORDS_PER_PACK as f64);
    println!("  不落盘各次：{:?}", without.iter().map(|d| d.as_millis()).collect::<Vec<_>>());
    println!("  落盘各次：{:?}", with.iter().map(|d| d.as_millis()).collect::<Vec<_>>());
}
