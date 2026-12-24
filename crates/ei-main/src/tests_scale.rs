//! #23 写锁时长规模测量（照片到期轮换、异常事件重算、摆渡包导入事务），附并发探针。
//!
//! 性质：测量用，不是功能测试，默认 #[ignore] 不随 cargo test 跑。手动运行（务必 release，debug 构建慢一个数量级）：
//!   cargo test --release -p ei-main tests_scale -- --ignored --nocapture
//! 规模口径（可用环境变量调）：EI_SCALE_DEVICES 台设备（默认 300，含种子 8 台，其余按 101-01 克隆、同一样例模板，
//! 所以全厂设备共用 item_id——这正是 #23 问题②的前提）× EI_SCALE_DAYS 天历史（默认 365）× 每天三班各一版；
//! 最老的两个完整点检月分区带铭牌照（每条一张）；其中 EI_SCALE_FAULT_PHOTOS 张故障照（默认 2000）；
//! 标红每 10 条记录一条（其中每 10 条有 1 条未复核）；故障照 20% 关联进行中异常事件、30% 关联早已关闭的事件。
//! 样例数据一律虚构（种子样例模板 + 克隆出的虚构设备 SC-0009 起）。
//!
//! 并发探针（参照 #13 普查报告做法）：另开一个连接，每 20 ms 做一次 BEGIN IMMEDIATE; INSERT; COMMIT，记每次耗时——
//! 它被堵多久，同一时刻网页的写操作（复核、导出审计、API 调用审计等）就会被堵多久。等锁上限是 ei_core::db::LOCK_WAIT（30 秒），
//! 超过就报「库忙」，记为失败次数。
//!
//! 输出：markdown 表格打到标准输出，交付记录引用。EI_SCALE_SKIP_ROTATION=1 时只测事件重算与导入。

use crate::photo_rotation::{self, RotationPolicy};
use crate::tests::{fixture, submission};
use crate::{events, store, templates_store};
use chrono::{Datelike, Duration as Days, Months, NaiveDate};
use ei_core::calendar::{Shift, factory_now, moment_text, shift_times};
use rusqlite::{Connection, params};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn env_number(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// 收到日所属的分区名（点检月截止月：20 日及以前归本月，21 日起归下月；业务规格 第 10 条）。
fn partition_of(day: NaiveDate) -> String {
    let month = if day.day() <= 20 { day } else { day.with_day(1).expect("月初").checked_add_months(Months::new(1)).expect("下月") };
    format!("{:04}-{:02}", month.year(), month.month())
}

/// 分区第一天到期的日子（截止日 + 2 个月 + 1 天，与 photo_rotation 同口径）。
fn first_expired_day(partition: &str) -> NaiveDate {
    let (year, month) = partition.split_once('-').expect("分区名");
    NaiveDate::from_ymd_opt(year.parse().expect("年"), month.parse().expect("月"), 20).expect("截止日").checked_add_months(Months::new(2)).expect("加月")
        + Days::days(1)
}

/// 探针结果。
pub(crate) struct Probe {
    pub(crate) samples: Vec<Duration>,
    pub(crate) failures: usize,
}

impl Probe {
    pub(crate) fn longest(&self) -> Duration {
        self.samples.iter().copied().max().unwrap_or_default()
    }
    pub(crate) fn p99(&self) -> Duration {
        let mut sorted = self.samples.clone();
        sorted.sort();
        sorted.get(sorted.len().saturating_sub(1) * 99 / 100).copied().unwrap_or_default()
    }
}

/// 一边做 work，一边让探针线程每 20 ms 抢一次写锁，返回 work 的结果、耗时与探针统计。
pub(crate) fn with_probe<T>(config: &crate::MainConfig, work: impl FnOnce() -> T) -> (T, Duration, Probe) {
    let stop = Arc::new(AtomicBool::new(false));
    let probe_config = config.clone();
    let probe_stop = stop.clone();
    let handle = std::thread::spawn(move || {
        let mut connection = store::open_main(&probe_config).expect("探针连接");
        let mut probe = Probe { samples: Vec::new(), failures: 0 };
        while !probe_stop.load(Ordering::Relaxed) {
            // 只计「拿到写锁」这一段（BEGIN IMMEDIATE）：提交时的落盘、顺带的 WAL 检查点不算等锁
            let started = Instant::now();
            let result = (|| -> rusqlite::Result<Duration> {
                let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let waited = started.elapsed();
                transaction.execute("INSERT INTO scale_probe(at) VALUES (datetime('now'))", [])?;
                transaction.commit()?;
                Ok(waited)
            })();
            match result {
                Ok(waited) => probe.samples.push(waited),
                Err(_) => probe.failures += 1,
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        probe
    });
    std::thread::sleep(Duration::from_millis(100)); // 探针先跑起来
    let started = Instant::now();
    let value = work();
    let elapsed = started.elapsed();
    std::thread::sleep(Duration::from_millis(60));
    stop.store(true, Ordering::Relaxed);
    (value, elapsed, handle.join().expect("探针线程"))
}

pub(crate) fn ms(duration: Duration) -> String {
    format!("{:.1} ms", duration.as_secs_f64() * 1000.0)
}

/// 造规模数据（一个大事务批量写，几十秒量级），返回（最老两个照片分区, 种子设备 101-01 的编号, 点检项编号列表）。
pub(crate) fn build_scale_data(fx: &crate::tests::Fixture, devices: usize, days: usize, fault_photos: usize) -> (Vec<String>, i64, Vec<(i64, String)>) {
    let connection = &fx.connection;
    connection.execute_batch("CREATE TABLE IF NOT EXISTS scale_probe(id INTEGER PRIMARY KEY, at TEXT)").expect("探针表");
    let anchor = fx.device("101-01");
    let template_id = anchor.template_id.expect("绑定模板");
    let items: Vec<(i64, String)> =
        templates_store::current_items(connection, template_id).expect("点检项").expect("有").into_iter().map(|i| (i.id, i.name)).collect();
    let seeded: i64 = connection.query_row("SELECT COUNT(*) FROM devices", [], |r| r.get(0)).expect("计数");
    let created_at = moment_text(&(factory_now() - Days::days(days as i64 + 10)));
    connection.execute("UPDATE devices SET created_at=?", [&created_at]).expect("建档时间前推");
    for n in seeded as usize..devices {
        connection
            .execute(
                "INSERT INTO devices(code, name, division, team, category, template_id, qr_token, created_at) \
                 SELECT ?, name, division, team, category, template_id, ?, created_at FROM devices WHERE id=?",
                params![format!("SC-{n:04}"), format!("scale-token-{n:06}"), anchor.id],
            )
            .expect("克隆设备");
    }
    let device_rows: Vec<(i64, String)> = {
        let mut statement = connection.prepare("SELECT id, division FROM devices ORDER BY id").expect("设备");
        statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).expect("设备").collect::<Result<_, _>>().expect("设备")
    };
    let today = factory_now().date_naive();
    let first_day = today - Days::days(days as i64);
    // 最老的两个完整分区带照片
    let p1 = partition_of(first_day.with_day(1).expect("月初").checked_add_months(Months::new(1)).expect("下月").with_day(21).expect("21 日"));
    let p2 = partition_of(NaiveDate::parse_from_str(&format!("{p1}-21"), "%Y-%m-%d").expect("日期"));
    let photo_partitions = [p1.clone(), p2.clone()];
    let window_submissions = 2 * 30 * 3 * device_rows.len();
    let fault_every = (window_submissions / fault_photos.max(1)).max(1);
    let photo_bytes = vec![0u8; 1];
    for partition in &photo_partitions {
        std::fs::create_dir_all(store::originals_root(&fx.config).join(partition)).expect("分区目录");
    }
    let transaction = fx.connection.unchecked_transaction().expect("事务");
    let mut photo_counter = 0u64;
    let mut window_counter = 0usize;
    let mut faults_made = 0usize;
    let (mut submissions_made, mut flags_made) = (0usize, 0usize);
    {
        let mut insert_submission = transaction
            .prepare(
                "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, \
                 imported_at, source, division, plate_file) VALUES (?,?,?,?,1,'current','规模测量',?,'ontime',?,?,?,?)",
            )
            .expect("语句");
        let mut insert_item = transaction
            .prepare("INSERT INTO submission_items(submission_id, item_id, item_name, status, fault_files) VALUES (?,?,?,?,?)")
            .expect("语句");
        let mut insert_flag = transaction
            .prepare("INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk, reviewed_at, reviewer, review_note) VALUES (?,?,?,?,?,'low',?,?,?)")
            .expect("语句");
        let mut insert_photo = transaction
            .prepare("INSERT INTO photo_files(name, kind, device_id, submission_id, partition, original_bytes, stored_at) VALUES (?,?,?,?,?,1,?)")
            .expect("语句");
        let mut insert_event = transaction
            .prepare(
                "INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, last_seen_at, closed_at, close_mode, state, division) \
                 VALUES (?,?,?,?,?,?,?,?,?)",
            )
            .expect("语句");
        for offset in 0..days {
            let day = first_day + Days::days(offset as i64);
            if day > today - Days::days(4) {
                break; // 最近 3 天留给导入测量
            }
            let partition = partition_of(day);
            let with_photo = photo_partitions.contains(&partition);
            for shift in ei_core::calendar::SHIFTS_IN_ORDER {
                let received = shift_times(day, shift).starts_at + Days::minutes(30);
                let received_text = moment_text(&received);
                for (device_id, division) in &device_rows {
                    let uuid = format!("scale-{device_id}-{day}-{}", shift.key());
                    let plate = with_photo.then(|| {
                        photo_counter += 1;
                        format!("{photo_counter:032x}.jpg")
                    });
                    insert_submission
                        .execute(params![uuid, device_id, day.to_string(), shift.key(), received_text, received_text, crate::ledger::SOURCE_COLLECTOR, division, plate])
                        .expect("记录");
                    let submission_id = transaction.last_insert_rowid();
                    submissions_made += 1;
                    let mut fault_here: Option<String> = None;
                    if with_photo {
                        window_counter += 1;
                        if window_counter % fault_every == 0 && faults_made < fault_photos {
                            photo_counter += 1;
                            fault_here = Some(format!("{photo_counter:032x}.jpg"));
                        }
                    }
                    for (index, (item_id, item_name)) in items.iter().enumerate() {
                        // 种子设备 101-01 的第一项每 50 班异常一次（造出真实的事件链给重算测量用）
                        let periodic_abnormal = *device_id == anchor.id && index == 0 && (offset * 3) % 50 < 3;
                        let (status, faults) = match (&fault_here, index) {
                            (Some(name), 0) => ("abnormal", format!("[\"{name}\"]")),
                            _ if periodic_abnormal => ("abnormal", "[]".to_string()),
                            _ => ("normal", "[]".to_string()),
                        };
                        insert_item.execute(params![submission_id, item_id, item_name, status, faults]).expect("逐项");
                    }
                    if submissions_made % 10 == 0 {
                        let reviewed = (submissions_made % 100 != 0).then(|| received_text.clone());
                        insert_flag
                            .execute(params![submission_id, device_id, store::FLAG_EXIF_TIME, "规模测量", received_text, reviewed, "测量", "测量"])
                            .expect("标红");
                        flags_made += 1;
                    }
                    if let Some(name) = &plate {
                        insert_photo.execute(params![name, crate::photos::KIND_PLATE, device_id, submission_id, partition, received_text]).expect("照片登记");
                        std::fs::write(crate::photos::original_path(&fx.config, &partition, name), &photo_bytes).expect("照片文件");
                    }
                    if let Some(name) = &fault_here {
                        faults_made += 1;
                        insert_photo.execute(params![name, crate::photos::KIND_FAULT, device_id, submission_id, partition, received_text]).expect("照片登记");
                        std::fs::write(crate::photos::original_path(&fx.config, &partition, name), &photo_bytes).expect("照片文件");
                        let (item_id, item_name) = &items[0];
                        match faults_made % 10 {
                            0 | 1 => {
                                insert_event
                                    .execute(params![device_id, item_id, item_name, received_text, received_text, None::<String>, None::<String>, "open", division])
                                    .expect("事件");
                            }
                            2..=4 => {
                                let closed = moment_text(&(received + Days::days(1)));
                                insert_event
                                    .execute(params![device_id, item_id, item_name, received_text, received_text, closed, events::CLOSED_BY_INSPECTION, "closed", division])
                                    .expect("事件");
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    transaction.commit().expect("提交");
    // 不跑 ANALYZE：主系统从不收集统计信息，查询计划要按「没有统计」时的样子测（梳理时看到的走 item_id 索引扫全厂就是这种情况）
    println!(
        "规模数据：设备 {} 台 × {} 天历史；点检记录 {submissions_made} 条 × {} 项；标红 {flags_made} 条；照片分区 {p1}、{p2} 共铭牌照 {} 张、故障照 {faults_made} 张",
        device_rows.len(),
        days,
        items.len(),
        photo_counter as usize - faults_made
    );
    // 给 101-01 先整链重算一遍，造出与观察一致的事件链（之后的测量才是「已有事件链 + 新数据」的常态）
    for (item_id, item_name) in &items {
        events::rebuild_item_events(connection, anchor.id, *item_id, item_name, "规模测量", None).expect("建事件链");
    }
    (photo_partitions.to_vec(), anchor.id, items)
}

#[test]
#[ignore = "规模测量，手动运行：cargo test --release -p ei-main tests_scale -- --ignored --nocapture"]
fn 规模测量_写事务时长与并发探针() {
    let devices = env_number("EI_SCALE_DEVICES", 300);
    let days = env_number("EI_SCALE_DAYS", 365);
    let fault_photos = env_number("EI_SCALE_FAULT_PHOTOS", 2000);
    let package_size = env_number("EI_SCALE_PACKAGE", 20);
    let fx = fixture();
    let started = Instant::now();
    let (partitions, anchor_id, items) = build_scale_data(&fx, devices, days, fault_photos);
    println!("造数据耗时 {:.1} 秒\n", started.elapsed().as_secs_f64());
    println!("| 测量项 | 单次写事务最长 | 合计耗时 | 探针最长等锁 | 探针 p99 | 探针失败（库忙） |\n|---|---|---|---|---|---|");

    // ① 异常事件重算：101-01 每个点检项整链重算 / 自本班起增量重算，各在一个写事务里（与导入、页面关闭事件同一调用）
    let mut connection = store::open_main(&fx.config).expect("库");
    let since = Some(shift_times(factory_now().date_naive() - Days::days(1), Shift::Early).starts_at);
    for (label, since) in [("事件重算·整链（每项一个写事务）", None), ("事件重算·自本班起增量（每项一个写事务）", since)] {
        let (longest, total, probe) = {
            let (longest, total, probe) = with_probe(&fx.config, || {
                let mut longest = Duration::ZERO;
                for (item_id, item_name) in &items {
                    let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).expect("事务");
                    let begun = Instant::now();
                    events::rebuild_item_events(&transaction, anchor_id, *item_id, item_name, "规模测量", since).expect("重算");
                    transaction.commit().expect("提交");
                    longest = longest.max(begun.elapsed());
                }
                longest
            });
            (longest, total, probe)
        };
        println!("| {label} | {} | {} | {} | {} | {} |", ms(longest), ms(total), ms(probe.longest()), ms(probe.p99()), probe.failures);
    }

    // ② 摆渡包导入：package_size 条记录（种子 8 台设备最近 3 天的班次，各带一项异常）在一个写事务里逐条导入（同 import_package）
    let seeded: Vec<_> = {
        let mut statement = fx.connection.prepare("SELECT code FROM devices WHERE code NOT LIKE 'SC-%' ORDER BY id").expect("设备");
        let codes: Vec<String> = statement.query_map([], |r| r.get(0)).expect("设备").collect::<Result<_, _>>().expect("设备");
        codes.into_iter().map(|code| fx.device(&code)).collect()
    };
    let mut records = Vec::new();
    'outer: for back in 1..=3 {
        let day = factory_now().date_naive() - Days::days(back);
        for shift in ei_core::calendar::SHIFTS_IN_ORDER {
            for device in &seeded {
                if records.len() >= package_size {
                    break 'outer;
                }
                let received = shift_times(day, shift).starts_at + Days::minutes(30);
                let item = items[records.len() % items.len()].1.clone();
                records.push(submission(&fx, device, &format!("scale-import-{:04}", records.len()), day, shift, received, &[item.as_str()]));
            }
        }
    }
    let ((), total, probe) = with_probe(&fx.config, || {
        let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).expect("事务");
        let mut written = Vec::new();
        for record in &records {
            crate::ferry_import::import_record_savepoint(&fx.config, &transaction, record, &mut written, true).expect("导入");
        }
        transaction.commit().expect("提交");
    });
    println!("| 摆渡包导入（{} 条，无照片，整包一个写事务） | {} | {} | {} | {} | {} |", records.len(), ms(total), ms(total), ms(probe.longest()), ms(probe.p99()), probe.failures);

    // ③ 照片到期轮换：两个分区依次到期，各跑一轮（EI_SCALE_SKIP_ROTATION=1 跳过，只测前两项）
    let policy = RotationPolicy::default();
    let partitions = if std::env::var("EI_SCALE_SKIP_ROTATION").is_ok() { Vec::new() } else { partitions };
    for partition in &partitions {
        let today = first_expired_day(partition);
        let (done, total, probe) = with_probe(&fx.config, || photo_rotation::rotate_expired(&fx.config, &mut connection, today, &policy).expect("轮换"));
        let longest = scale_longest_rotation_tx().unwrap_or(total);
        println!("| 照片轮换·分区 {partition}（{}） | {} | {} | {} | {} | {} |", done.join("；"), ms(longest), ms(total), ms(probe.longest()), ms(probe.p99()), probe.failures);
        // 再跑一轮：只剩被保护的照片（每小时一轮的常态）
        let (_, total, probe) = with_probe(&fx.config, || photo_rotation::rotate_expired(&fx.config, &mut connection, today, &policy).expect("轮换"));
        let longest = scale_longest_rotation_tx().unwrap_or(total);
        println!("| 照片轮换·分区 {partition} 第二轮（只剩被保护的） | {} | {} | {} | {} | {} |", ms(longest), ms(total), ms(probe.longest()), ms(probe.p99()), probe.failures);
    }
    print_query_plans(&fx.connection, anchor_id, items[0].0);
}

/// 轮换本轮最长的单次写事务（#23 起分批计时；改前整分区一个事务，那时取整轮耗时）。
fn scale_longest_rotation_tx() -> Option<Duration> {
    Some(photo_rotation::longest_write_tx_of_last_round())
}

/// 事件重算与照片保护判定所用查询的查询计划（交付记录贴出，证明不再扫全厂 / 全表）。
fn print_query_plans(connection: &Connection, device_id: i64, item_id: i64) {
    let plans = [
        (
            "事件重算取观察",
            crate::events::OBSERVATIONS_SQL
                .replace("?1", &device_id.to_string())
                .replace("?2", &item_id.to_string())
                .replace("?3", "'2026-01-01'")
                .replace("?4", "'2026-01-01 00:00:00'"),
        ),
        ("标红按记录取", "SELECT reviewed_at FROM flags WHERE submission_id=1".to_string()),
    ];
    for (label, sql) in plans {
        let mut statement = connection.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).expect("计划");
        let rows: Vec<String> = statement.query_map([], |r| r.get::<_, String>(3)).expect("计划").collect::<Result<_, _>>().expect("计划");
        println!("\n{label}：{}", rows.join(" / "));
    }
}

/// 简单的确定性伪随机（线性同余），让场景可复现。
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

/// 库里（未撤销的）异常事件快照：设备、项、开始、关闭、状态、关闭方式、开事件的记录。
fn event_snapshot(connection: &Connection) -> Vec<(i64, i64, String, Option<String>, String, Option<String>, Option<i64>)> {
    let mut statement = connection
        .prepare(
            "SELECT device_id, item_id, opened_at, closed_at, state, close_mode, opened_submission_id FROM abnormal_events \
             WHERE state!='retracted' ORDER BY device_id, item_id, opened_at, id",
        )
        .expect("快照");
    statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))
        .expect("快照")
        .collect::<Result<_, _>>()
        .expect("快照")
}

/// #23 改了重算的读取窗口（不再每次读全部历史）：守住「增量重算的结果 = 整链重算的结果」。
/// 场景：两台设备 × 两个点检项 × 20 天三班，随机异常、乱序晚到（约两成的班次晚几天才到）、迟交补填（收到时刻晚四天）、
/// 同班改单（第 2 版翻转结论）、
/// 中途设备员人工关闭进行中的事件；每导入一条，就把每个设备每一项再整链重算一遍（在事务里算完回滚），事件链必须一字不差。
#[test]
fn 增量窗口重算与整链重算结果一致() {
    let fx = fixture();
    let devices: Vec<_> = ["101-01", "101-02"].iter().map(|code| fx.backdate(&fx.device(code), 40)).collect();
    let template_id = devices[0].template_id.expect("模板");
    let items: Vec<(i64, String)> =
        templates_store::current_items(&fx.connection, template_id).expect("项").expect("有").into_iter().take(2).map(|i| (i.id, i.name)).collect();
    let mut random = Lcg(20261212);
    let today = factory_now().date_naive();
    // 生成全部班次的记录，再打乱到达顺序：约两成晚 1–5 天才到
    let mut arrivals: Vec<(usize, Vec<ei_core::contract::Record>)> = Vec::new();
    let mut slot = 0usize;
    for back in (2..22).rev() {
        let day = today - Days::days(back);
        for shift in ei_core::calendar::SHIFTS_IN_ORDER {
            for device in &devices {
                slot += 1;
                let abnormal: Vec<&str> = items.iter().filter(|_| random.chance(30)).map(|(_, name)| name.as_str()).collect();
                // 约一成是迟交补填：收到时刻比本班晚四天（业务日期早、收到晚，重算窗口要靠收到时刻把它补进来）
                let late_fill = back >= 6 && random.chance(10);
                let received = shift_times(day, shift).starts_at + if late_fill { Days::days(4) } else { Days::minutes(30) };
                let mut first = submission(&fx, device, &format!("uuid-equiv-{slot:05}-1"), day, shift, received, &abnormal);
                if late_fill {
                    // 迟交时填了实际发现时间（收到前一小时）：异常观察的时刻落在本班下班之后好几天
                    if let ei_core::contract::Record::Submission { data, .. } = &mut first {
                        data.discovered_at = moment_text(&(received - Days::hours(1)));
                    }
                }
                let mut chain = vec![first];
                if random.chance(15) {
                    // 同班改单：第 2 版把第一项的结论翻过来
                    let flipped: Vec<&str> = items
                        .iter()
                        .filter(|(_, name)| if name == &items[0].1 { !abnormal.contains(&name.as_str()) } else { abnormal.contains(&name.as_str()) })
                        .map(|(_, name)| name.as_str())
                        .collect();
                    let mut second = submission(&fx, device, &format!("uuid-equiv-{slot:05}-2"), day, shift, received + Days::minutes(40), &flipped);
                    if let ei_core::contract::Record::Submission { data, .. } = &mut second {
                        data.version = 2;
                        data.edit_reason = "改单".into();
                    }
                    chain.push(second);
                }
                let delay = if random.chance(20) { 3 * (1 + random.next() as usize % 5) } else { 0 };
                arrivals.push((slot + delay * devices.len(), chain));
            }
        }
    }
    arrivals.sort_by_key(|(order, _)| *order);
    let mut imported = 0usize;
    for (_, chain) in arrivals {
        for record in chain {
            fx.import(&record);
            imported += 1;
            if random.chance(5) {
                let open: Option<i64> = fx
                    .connection
                    .query_row("SELECT id FROM abnormal_events WHERE state='open' ORDER BY id LIMIT 1", [], |r| r.get(0))
                    .ok();
                if let Some(event_id) = open {
                    events::close_manually(&fx.connection, event_id, "设备员甲", "现场确认已修复").expect("人工关闭");
                }
            }
            let incremental = event_snapshot(&fx.connection);
            let transaction = fx.connection.unchecked_transaction().expect("事务");
            for device in &devices {
                for (item_id, item_name) in &items {
                    events::rebuild_item_events(&transaction, device.id, *item_id, item_name, "对照", None).expect("整链重算");
                }
            }
            let full = event_snapshot(&transaction);
            transaction.rollback().expect("回滚");
            assert_eq!(incremental, full, "第 {imported} 条导入后，增量重算与整链重算的事件链不一致");
        }
    }
    assert!(fx.count("SELECT COUNT(*) FROM abnormal_events WHERE state!='retracted'") > 10, "场景要造出足够多的事件");
}
