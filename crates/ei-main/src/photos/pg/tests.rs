//! 照片处理 PostgreSQL 版的用例：同一批照片在 SQLite 版与 PostgreSQL 版上各处理一遍，逐项对拍标红、证据等级、指纹与处理标记；
//! 多个执行者并行处理同设备的重复铭牌照只标一次重复；同一张照片被登记两个任务只落库一次；登记与看图读登记。

use super::*;
use crate::pg::sqlite_copy::copy_rows;
use crate::pg::testing::TestDb;
use crate::pg::write_tx;
use crate::photos::{archive_original, discard_original};
use crate::plate_waivers;
use crate::tests::{Fixture, fixture, submission};
use crate::worker::PHOTO_LANE;
use crate::worker::queue::{LeaseKeeper, process_available};
use crate::{devices::Device, store};
use chrono::Duration;
use ei_core::calendar::{FactoryTime, factory_now, neighbor_shift, shift_of, shift_times};
use ei_core::contract::{PhotoBlob, Record};
use std::sync::{Arc, Barrier};

/// 一条提交：铭牌照字节可选、故障照（挂在第一项上，并判该项异常）可选；收到时刻定班次。
fn record_with(fx: &Fixture, device: &Device, uuid: &str, received_at: FactoryTime, plate: Option<Vec<u8>>, fault: Option<Vec<u8>>) -> Record {
    let (day, shift) = shift_of(&received_at);
    let item = crate::tests::first_item_name(fx, device);
    let abnormal: Vec<&str> = if fault.is_some() { vec![item.as_str()] } else { Vec::new() };
    let mut record = submission(fx, device, uuid, day, shift, received_at, &abnormal);
    if let Record::Submission { data, .. } = &mut record {
        data.plate_photo = plate.as_deref().map(PhotoBlob::from_bytes);
        if let Some(bytes) = &fault {
            for result in data.results.iter_mut().filter(|r| r.item_name == item) {
                result.fault_photos = vec![PhotoBlob::from_bytes(bytes)];
            }
        }
    }
    record
}

/// 替身识别函数：带 EXIF 的照片当「未运行」，其余按字节数在「读不清 / 读成别的编号 / 未运行」三种结论里轮换
/// （两边同一张照片结论相同）。
fn ocr_by_size(data: &[u8]) -> Option<String> {
    if ei_core::photo::exif_taken_at(data).is_some() {
        return None;
    }
    match data.len() % 3 {
        0 => Some(String::new()),
        1 => Some("999-99".into()),
        _ => None,
    }
}

/// 解不开的「照片」。
const GARBAGE: &[u8] = b"\xff\xd8\xff\xe0 this is not really a jpeg, the decoder must give up";

/// 造一批照片：同设备跨班次的同一张（文件哈希相同）、相似的一张（感知哈希相近）、EXIF 时间离谱的、豁免期内的、故障照、解不开的、超出解码上限的。
fn scene(fx: &Fixture) {
    let now = factory_now();
    let (day, shift) = shift_of(&now);
    let at = |step: i64| {
        let (d, s) = neighbor_shift(day, shift, step);
        shift_times(d, s).starts_at + Duration::minutes(20)
    };
    let devices: Vec<Device> = crate::devices::all_devices(&fx.connection)
        .expect("设备")
        .into_iter()
        .filter(|d| d.retired_at.is_none())
        .take(5)
        .map(|device| fx.backdate(&device, 5))
        .collect();
    // 101-02 在豁免期内（读不清只提示）
    plate_waivers::set_waiver(&fx.connection, &devices[1], 3, "铭牌被油污覆盖", "测试", &(at(-6) - Duration::hours(1))).expect("设豁免");
    let mut n = 0;
    let mut import = |device: &Device, received: FactoryTime, plate: Option<Vec<u8>>, fault: Option<Vec<u8>>| {
        n += 1;
        fx.import(&record_with(fx, device, &format!("uuid-photo-pg-{n:04}"), received, plate, fault));
    };
    for (index, device) in devices[..4].iter().enumerate() {
        let seed = 100 + index as u32 * 10;
        // 前三个班次：同一张照片原样再用（文件哈希相同）、带吻合的 EXIF、EXIF 差 5 小时
        import(device, at(-5), Some(ei_core::photo::sample_jpeg(seed, None)), None);
        import(device, at(-4), Some(ei_core::photo::sample_jpeg(seed, None)), None);
        import(device, at(-3), Some(ei_core::photo::sample_jpeg(seed + 1, Some(&(at(-3) - Duration::minutes(30))))), None);
        import(device, at(-2), Some(ei_core::photo::sample_jpeg(seed + 2, Some(&(at(-2) - Duration::hours(5))))), None);
        // 同一张照片带不同 EXIF：文件哈希不同、感知哈希相近
        import(
            device,
            at(-1),
            Some(ei_core::photo::sample_jpeg(seed + 1, Some(&(at(-1) - Duration::minutes(10))))),
            Some(ei_core::photo::sample_jpeg(seed + 5, None)),
        );
    }
    import(&devices[3], at(0), Some(GARBAGE.to_vec()), Some(GARBAGE[..40].to_vec()));
    // 头里声称超大像素的特制图片（#54）：不解码，同「解不开的」一样标格式待核查，记录照常在
    import(&devices[4], at(0), Some(ei_core::photo::sample_oversized_jpeg(15_000, 15_000)), Some(ei_core::photo::sample_oversized_jpeg(60_000, 60_000)));
    // 第五台只有一张、EXIF 吻合：证据「强」
    import(&devices[4], at(-1), Some(ei_core::photo::sample_jpeg(500, Some(&(at(-1) - Duration::minutes(15))))), None);
}

/// 把处理前的业务数据抄进 PostgreSQL，并按 SQLite 队列里的顺序给每张照片登记一个处理任务。返回照片名（任务顺序）。
fn copy_scene(fx: &Fixture, db: &TestDb) -> Vec<String> {
    let mut migrator = db.migrator_client();
    for table in ["templates", "template_items", "devices", "submissions", "submission_items", "flags", "plate_waivers", "photo_files"] {
        copy_rows(&fx.connection, &mut migrator, table, "");
    }
    let names: Vec<String> = fx
        .connection
        .prepare("SELECT payload_json FROM task_queue WHERE kind=? AND state='pending' ORDER BY priority, id")
        .unwrap()
        .query_map([TASK_PROCESS_PHOTO], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|payload| serde_json::from_str::<serde_json::Value>(&payload.unwrap()).unwrap()["name"].as_str().unwrap().to_string())
        .collect();
    let mut client = db.app_client();
    write_tx(&mut client, "登记任务", |tx| {
        for name in &names {
            enqueue(tx, TASK_PROCESS_PHOTO, &serde_json::json!({ "name": name }), PRIORITY_LOW, name)?;
        }
        Ok(())
    })
    .expect("登记任务");
    names
}

fn sqlite_process_all(fx: &Fixture) {
    let mut connection = store::open_main(&fx.config).expect("库");
    while let Some(task) = ei_core::task_queue::claim_next(&mut connection, &PHOTO_LANE).expect("取任务") {
        crate::photos::process_photo_with_ocr(&fx.config, &mut connection, &task, ocr_by_size).expect("SQLite 处理照片");
    }
}

fn pg_process_all(config: &MainConfig, client: &mut Client, executor: &Executor) -> usize {
    let keeper = LeaseKeeper::new();
    let handler = |client: &mut Client, task: &Task, executor: &Executor| process_photo_with_ocr(config, client, task, executor, ocr_by_size);
    process_available(client, &PHOTO_LANE, executor, &keeper, &handler, None).expect("PostgreSQL 处理照片")
}

type Flags = Vec<(i64, i64, String, String, String)>;
type Evidence = Vec<(i64, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>)>;
type Files = Vec<(String, bool, Option<i64>, i64)>;
type Prints = Vec<(String, String, i64, String, i64, String, String, String, String, Option<String>, String, String)>;

const FLAGS_SQL: &str = "SELECT submission_id, device_id, kind, detail, risk FROM flags WHERE id>$1 ORDER BY id";
const EVIDENCE_SQL: &str = "SELECT id, plate_sha256, plate_average_hash, plate_exif_at, evidence_level, plate_hint FROM submissions ORDER BY id";
const FILES_SQL: &str = "SELECT name, processed_at IS NOT NULL, work_bytes, format_pending_review FROM photo_files ORDER BY name";
const PRINTS_SQL: &str = "SELECT photo_name, kind, device_id, device_code, submission_id, submission_uuid, biz_date, shift_key, received_at, exif_taken_at, sha256, \
     average_hash FROM photo_fingerprints ORDER BY photo_name";

fn sqlite_rows<T>(connection: &rusqlite::Connection, sql: &str, params: impl rusqlite::Params, map: impl Fn(&rusqlite::Row) -> rusqlite::Result<T>) -> Vec<T> {
    let sql = sql.replace("$1", "?");
    connection.prepare(&sql).expect("查").query_map(params, map).expect("查").collect::<Result<_, _>>().expect("查")
}

#[test]
fn 照片处理落库结果_与sqlite版一致() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    scene(&fx);
    let flag_baseline = fx.count("SELECT COALESCE(MAX(id),0) FROM flags");
    let names = copy_scene(&fx, &db);
    assert_eq!(names.len(), 4 * 6 + 2 + 1 + 2, "铭牌照 21 张、故障照 4 张、解不开的 2 张、超出解码上限的 2 张");
    sqlite_process_all(&fx);
    let mut client = db.app_client();
    let executor = Executor::with_lease(&PHOTO_LANE, 0, std::time::Duration::from_secs(60));
    assert_eq!(pg_process_all(&fx.config, &mut client, &executor), names.len());
    let pg_flags: Flags = client.query(FLAGS_SQL, &[&flag_baseline]).unwrap().iter().map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4))).collect();
    let sqlite_flags: Flags = sqlite_rows(&fx.connection, FLAGS_SQL, [flag_baseline], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)));
    assert_eq!(pg_flags, sqlite_flags, "标红一致（含先后）");
    for kind in
        [store::FLAG_DUPLICATE_PHOTO, store::FLAG_EXIF_TIME, store::FLAG_FORMAT_PENDING_REVIEW, store::FLAG_PLATE_UNREADABLE, store::FLAG_PLATE_OTHER_DEVICE]
    {
        assert!(sqlite_flags.iter().any(|f| f.2 == kind), "场景要覆盖到「{kind}」：{sqlite_flags:?}");
    }
    let pg_evidence: Evidence = client.query(EVIDENCE_SQL, &[]).unwrap().iter().map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4), r.get(5))).collect();
    let sqlite_evidence: Evidence = sqlite_rows(&fx.connection, EVIDENCE_SQL, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)));
    assert_eq!(pg_evidence, sqlite_evidence, "证据等级、指纹列、豁免提示一致");
    for level in [crate::photos::EVIDENCE_STRONG, crate::photos::EVIDENCE_MEDIUM, crate::photos::EVIDENCE_NEEDS_REVIEW] {
        assert!(sqlite_evidence.iter().any(|e| e.4.as_deref() == Some(level)), "场景要覆盖到证据等级「{level}」：{sqlite_evidence:?}\n{sqlite_flags:?}");
    }
    let pg_files: Files = client.query(FILES_SQL, &[]).unwrap().iter().map(|r| (r.get(0), r.get(1), r.get(2), r.get(3))).collect();
    let sqlite_files: Files = sqlite_rows(&fx.connection, FILES_SQL, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)));
    assert_eq!(pg_files, sqlite_files, "处理标记、副本大小、格式待核查一致");
    assert!(pg_files.iter().all(|f| f.1), "全部处理完");
    let pg_prints: Prints = client
        .query(&PRINTS_SQL.replace("FROM photo_fingerprints", "FROM fingerprints.photo_fingerprints"), &[])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4), r.get(5), r.get(6), r.get(7), r.get(8), r.get(9), r.get(10), r.get(11)))
        .collect();
    let fingerprints = store::open_fingerprints(&fx.config).expect("指纹库");
    let sqlite_prints: Prints = sqlite_rows(&fingerprints, PRINTS_SQL, [], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?))
    });
    assert_eq!(pg_prints, sqlite_prints, "指纹一致");
    assert_eq!(pg_prints.len(), names.len() - 4, "解不开的、超出解码上限的不记指纹");
    let pending: i64 = client.query_one("SELECT COUNT(*) FROM photo_files WHERE format_pending_review=1", &[]).unwrap().get(0);
    assert_eq!(pending, 4, "解不开的与超出解码上限的都标格式待核查");
    let done: i64 = client.query_one("SELECT COUNT(*) FROM task_queue WHERE state='done'", &[]).unwrap().get(0);
    assert_eq!(done, names.len() as i64, "任务全部完成");
    // 看图（只给工作副本）、下载原图、没登记的，两边一致（#55）
    for name in names.iter().map(String::as_str).chain(["no-such-photo.jpg"]) {
        let sqlite = crate::photos::read_for_view(&fx.config, &fx.connection, name).expect("读");
        let pg = read_for_view(&fx.config, &mut client, name).expect("读");
        assert_eq!(pg, sqlite, "{name} 看图");
        let sqlite = crate::photos::read_original(&fx.config, &fx.connection, name).expect("读");
        let pg = read_original(&fx.config, &mut client, name).expect("读");
        assert_eq!(pg, sqlite, "{name} 下载原图");
    }
    // 再跑一遍：已处理的直接跳过，什么都不多写
    write_tx(&mut client, "再登记", |tx| {
        enqueue(tx, TASK_PROCESS_PHOTO, &serde_json::json!({ "name": names[0] }), PRIORITY_LOW, &names[0])?;
        Ok(())
    })
    .unwrap();
    assert_eq!(pg_process_all(&fx.config, &mut client, &executor), 1);
    let again: i64 = client.query_one("SELECT COUNT(*) FROM flags WHERE id>$1", &[&flag_baseline]).unwrap().get(0);
    assert_eq!(again as usize, sqlite_flags.len(), "重复处理不多标红");
}

/// 多个执行者并行处理：几台设备各有两张跨班次的同一张铭牌照（还有同一张照片被登记了两个任务），
/// 每台设备的重复只标一次、每张照片只落库一次。
#[test]
fn 多执行者并行处理同设备重复铭牌照_只标一次重复() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let now = factory_now();
    let (day, shift) = shift_of(&now);
    let at = |step: i64| {
        let (d, s) = neighbor_shift(day, shift, step);
        shift_times(d, s).starts_at + Duration::minutes(20)
    };
    let codes: Vec<String> =
        crate::devices::all_devices(&fx.connection).expect("设备").into_iter().filter(|d| d.retired_at.is_none()).map(|d| d.code).take(6).collect();
    assert_eq!(codes.len(), 6);
    for (index, code) in codes.iter().enumerate() {
        let device = fx.backdate(&fx.device(code), 5);
        let bytes = ei_core::photo::sample_jpeg(300 + index as u32, None);
        fx.import(&record_with(&fx, &device, &format!("uuid-photo-race-{index}-a"), at(-2), Some(bytes.clone()), None));
        fx.import(&record_with(&fx, &device, &format!("uuid-photo-race-{index}-b"), at(-1), Some(bytes), None));
    }
    let flag_baseline = fx.count("SELECT COALESCE(MAX(id),0) FROM flags");
    let names = copy_scene(&fx, &db);
    // 每张照片再多登记一个任务：两个执行者可能同时拿到同一张
    let mut client = db.app_client();
    write_tx(&mut client, "重复登记", |tx| {
        for name in &names {
            enqueue(tx, TASK_PROCESS_PHOTO, &serde_json::json!({ "name": name }), PRIORITY_LOW, name)?;
        }
        Ok(())
    })
    .unwrap();
    let workers = 6;
    let barrier = Arc::new(Barrier::new(workers));
    let config = Arc::new(fx.config.clone());
    let handles: Vec<_> = (0..workers)
        .map(|index| {
            let (barrier, config) = (barrier.clone(), config.clone());
            let mut client = db.app_client();
            std::thread::spawn(move || {
                let executor = Executor::with_lease(&PHOTO_LANE, index, std::time::Duration::from_secs(60));
                barrier.wait();
                pg_process_all(&config, &mut client, &executor)
            })
        })
        .collect();
    let processed: usize = handles.into_iter().map(|h| h.join().expect("线程")).sum();
    assert_eq!(processed, names.len() * 2, "每个任务处理一次");
    let duplicates: Vec<(i64, i64)> = client
        .query(
            "SELECT device_id, COUNT(*) FROM flags WHERE id>$1 AND kind=$2 GROUP BY device_id ORDER BY device_id",
            &[&flag_baseline, &store::FLAG_DUPLICATE_PHOTO],
        )
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    assert_eq!(duplicates.len(), codes.len(), "每台设备都抓到重复：{duplicates:?}");
    assert!(duplicates.iter().all(|(_, count)| *count == 1), "每台设备只标一次重复：{duplicates:?}");
    let count = |client: &mut Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM fingerprints.photo_fingerprints") as usize, names.len());
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM photo_files WHERE processed_at IS NULL"), 0);
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM task_queue WHERE state<>'done'"), 0, "重复的任务也都了结");
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM submissions WHERE plate_file IS NOT NULL AND evidence_level IS NULL"), 0);
}

#[test]
fn 登记照片与任务同事务_回滚则都不留() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let mut client = db.app_client();
    let stored = archive_original(&fx.config, &ei_core::photo::sample_jpeg(5, None), factory_now().date_naive()).expect("归档");
    // 事务体出错：照片登记与任务一起回滚
    let failed: anyhow::Result<()> = write_tx(&mut client, "登记照片", |tx| {
        register(tx, &stored, KIND_PLATE, 1, 1)?;
        anyhow::bail!("模拟导入失败")
    });
    assert!(failed.is_err());
    let count = |client: &mut Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM photo_files") + count(&mut client, "SELECT COUNT(*) FROM task_queue"), 0);
    write_tx(&mut client, "登记照片", |tx| register(tx, &stored, KIND_PLATE, 1, 1)).expect("登记");
    let row = client.query_one("SELECT kind, partition, original_bytes, processed_at FROM photo_files WHERE name=$1", &[&stored.name]).unwrap();
    assert_eq!(
        (row.get::<_, String>(0), row.get::<_, String>(1), row.get::<_, i64>(2), row.get::<_, Option<String>>(3)),
        (KIND_PLATE.to_string(), stored.partition.clone(), stored.size, None)
    );
    let task = client.query_one("SELECT kind, priority, subject, payload_json, state FROM task_queue", &[]).unwrap();
    assert_eq!(task.get::<_, String>(0), TASK_PROCESS_PHOTO);
    assert_eq!(task.get::<_, i64>(1), PRIORITY_LOW);
    assert_eq!(task.get::<_, String>(2), stored.name);
    assert_eq!(serde_json::from_str::<serde_json::Value>(task.get(3)).unwrap()["name"], stored.name.as_str());
    assert_eq!(task.get::<_, String>(4), "pending");
    // 没处理之前看图：副本生成中，不回退给原图（#55 第 1 条）
    assert_eq!(read_for_view(&fx.config, &mut client, &stored.name).expect("读"), Some((PhotoView::Pending, 1)));
    // 下载原图：按文件头认出 jpeg
    let (original, device_id) = read_original(&fx.config, &mut client, &stored.name).expect("读").expect("有");
    assert_eq!(device_id, 1);
    let OriginalFile::Ready { bytes, mime, extension } = original else { panic!("应可下载：{original:?}") };
    assert_eq!((bytes.len() as i64, mime, extension), (stored.size, "image/jpeg", ".jpg"));
    discard_original(&fx.config, &stored);
    assert_eq!(read_original(&fx.config, &mut client, &stored.name).expect("读"), Some((OriginalFile::Purged, 1)), "原图没了如实说明已清理");
}
