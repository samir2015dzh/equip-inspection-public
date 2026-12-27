//! 工单 #72②（主系统一侧）「拆包时整包在内存里同时有多份」：用记账分配器量出导入满包时的内存峰值，并把它钉住。
//!
//! 量法与采集端封包那一侧相同（ei-collector/tests/ticket72_pack_memory.rs）：给本测试程序装一个记账的全局分配器，
//! 记下导入期间比开始时多占的内存峰值。两条用例不同时跑（共用一把锁），免得互相干扰读数。
//!
//! 满包怎么造：采集端一个包的体积上限默认 50 MB（按 base64 膨胀后估算）、最多 20 条，所以造 20 条点检提交，
//! 每条带一张铭牌照和一张故障照（带 JPEG 文件头的随机字节——导入车道只按文件头认格式、存原图，不解码），凑到刚好不超过上限。数据全是虚构的。
//! 导入走后台的同一个入口：收件登记 → 导入车道的执行者领任务 → `import_package`。
//!
//! 钉住的口径（改动后）：导入一个包，解析期间只有「文件字节（原地解密成明文）」和「解析出的 JSON」两份，
//! 峰值不超过包大小的 [`COPIES_PER_PACKAGE_LIMIT`] 倍；导入车道默认两个执行者（MAIN_IMPORT_WORKERS），峰值按执行者数算。
//!
//! 两条用例：
//!   - 平时跑的那条把包缩到 10 MB（倍数与包大小无关，调试版里解密、算摘要很慢）；
//!   - 真按 50 MB 满包量的那条默认不跑，要看实际数字时：
//!     `cargo test --locked -p ei-main --test ticket72_import_memory -- --ignored --nocapture`
//!
//! 需要 PostgreSQL（EI_TEST_PG_URL）；没配时跳过，CI 里 EI_REQUIRE_PG=1 强制运行。
//!
//! 实测数字（调试版，49.9 MB 的满包，20 条、每条两张照片）：
//!   - 改动前：1 个执行者 149.9 MB（包大小的 3.00 倍），2 个执行者同时各导一个 296.7 MB（5.94 倍）；
//!   - 改动后：1 个执行者 100.0 MB（2.00 倍），2 个执行者 150.0 MB（3.00 倍）。
//!
//! 两个执行者那个数不是单个的两倍：「两份」只在解析 JSON 的那一会儿，解析完文件字节就放了，两个执行者的这一会儿通常错开；
//! 碰巧完全重合时最坏是单个的两倍（约 200 MB），上限按这个最坏情形定。

use chrono::NaiveDate;
use ei_core::contract::{PhotoBlob, Record, ResultEntry, SubmissionRecord};
use ei_core::ferry_package::{Kind, build_package, write_atomically};
use ei_core::item_rules::FillKind;
use ei_main::devices::{self, NewDevice};
use ei_main::ferry_import::pg::{collect_inbox, import_package};
use ei_main::templates_store::{self, ItemDef};
use ei_main::worker::IMPORT_LANE;
use ei_main::worker::queue::{Executor, LeaseKeeper, process_available};
use ei_main::{DEFAULT_MAIN_BIND, MainConfig, pg};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK.fetch_max(now, Ordering::SeqCst);
        }
        pointer
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc_zeroed(layout) };
        if !pointer.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK.fetch_max(now, Ordering::SeqCst);
        }
        pointer
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::SeqCst);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// 量一段代码执行期间比开始时多占的内存峰值（字节）。
fn peak_during<T>(run: impl FnOnce() -> T) -> (usize, T) {
    let base = CURRENT.load(Ordering::SeqCst);
    PEAK.store(base, Ordering::SeqCst);
    let output = run();
    (PEAK.load(Ordering::SeqCst).saturating_sub(base), output)
}

const PASS: &str = "test-ferry-pass-72-import";
const MB: usize = 1024 * 1024;
/// 采集端默认的单包体积上限与条数上限（COLLECTOR_BATCH_MAX_MB=50、COLLECTOR_BATCH_MAX_RECORDS=20）：主系统收到的满包就这么大。
const DEFAULT_PACK_LIMIT_BYTES: usize = 50 * MB;
const RECORDS_PER_PACK: usize = 20;
/// 平时跑的用例把包缩到这么大：倍数照样量得准，调试版里几秒跑完。
const QUICK_PACK_LIMIT_BYTES: usize = 10 * MB;
/// 每条记录留给记录本身文字部分（JSON）的余量，照片按剩下的凑满。
const RECORD_TEXT_ALLOWANCE: usize = 4096;
/// 满包与上限最多差这么多才算「接近上限」。
const FULL_PACK_SLACK_BYTES: usize = RECORD_TEXT_ALLOWANCE * RECORDS_PER_PACK * 2;
/// 导入车道默认的执行者数（MAIN_IMPORT_WORKERS 的默认值）。
const IMPORT_EXECUTORS: usize = 2;
/// 导入一个包时内存里最多同时有几份「包那么大」的数据：文件字节（原地解密成明文）一份、解析出的 JSON 一份，
/// 再留三成余量（逐条落库时的一条记录与它的照片、库连接的缓冲、分配器取整等）。
const COPIES_PER_PACKAGE_LIMIT: f64 = 2.3;
/// 每台设备的记录排在这几天里（每天三班，7 天 21 个班次，够放 20 条）；日子取设备建档之后、今天之前。
const FIRST_DAY: &str = "2026-12-10";
const DEVICE_CREATED_ON: &str = "2026-12-01";
/// 三个班次的键与班内的一个收妥时刻（晚班 00:00–08:30、早班 08:30–16:30、中班 16:30 起）。
const SHIFT_SLOTS: [(&str, &str); 3] = [("night", "01:00:00"), ("early", "09:00:00"), ("mid", "17:00:00")];

/// JPEG 的文件头魔数：导入时按文件头认格式（工单 #55 第 3 条），认不出的不存原件；假照片带上它才会走「存原图」那条路。
const JPEG_MAGIC: [u8; 3] = [0xFF, 0xD8, 0xFF];

/// 假照片：JPEG 文件头 + 随机字节（固定种子的 xorshift，每次跑出来都一样；内容没有任何含义，也解不成图）。
fn fake_photo(bytes: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(bytes + 8);
    out.extend_from_slice(&JPEG_MAGIC);
    while out.len() < bytes {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(bytes);
    out
}

fn make_config(dir: &std::path::Path) -> MainConfig {
    MainConfig {
        data_dir: dir.join("data"),
        ferry_inbox: dir.join("inbox"),
        config_outbox: dir.join("outbox"),
        passphrase: PASS.into(),
        bind: DEFAULT_MAIN_BIND.into(),
        gateway_secret: "test-gateway-secret-72".into(),
        collector_public_url: "https://collector.example.internal".into(),
        logout_url: "https://auth.example.internal/logout".into(),
    }
}

/// 一台测试设备：档案主键、二维码令牌、模板与那一个点检项的编号。
struct SeededDevice {
    code: String,
    id: i64,
    token: String,
    template_id: i64,
    item_id: i64,
}

const ITEM_NAME: &str = "温升";

/// 建一个只有一个打勾项的模板和 `count` 台绑它的设备（每个包用一台，执行者之间不抢同一台设备的锁）。
fn seed_devices(client: &mut postgres::Client, count: usize) -> Vec<SeededDevice> {
    let created_on: NaiveDate = DEVICE_CREATED_ON.parse().expect("日期");
    pg::write_tx(client, "造模板与设备", |tx| {
        let item = ItemDef {
            id: 0,
            seq: 1,
            part: "主轴".into(),
            name: ITEM_NAME.into(),
            standard: "无异常".into(),
            method: "点检".into(),
            fill_kind: FillKind::Check,
            range: None,
            required: false,
            safety_critical: false,
            range_source: String::new(),
        };
        let template_id = templates_store::pg::publish_version(tx, "T72模板", vec![item], "测试", "手工测试", false)?.template_id;
        let item_id: i64 = tx.query_one("SELECT id FROM template_items WHERE template_id=$1", &[&template_id])?.get(0);
        let mut seeded = Vec::new();
        for n in 0..count {
            let code = format!("T72-PG-{n:02}");
            let new = NewDevice {
                code: code.clone(),
                name: "内存测量用机".into(),
                division: "总装事业部".into(),
                team: "一班".into(),
                category: "车床".into(),
                template_id: Some(template_id),
                shift_plan: None,
                status: None,
            };
            let id = devices::pg::create_device(tx, &new, "测试", created_on)?;
            let token = devices::pg::get_device(tx, id)?.expect("新建设备").qr_token;
            seeded.push(SeededDevice { code, id, token, template_id, item_id });
        }
        Ok(seeded)
    })
    .expect("建主数据")
}

/// 给这台设备造一个满包（20 条，每条一张铭牌照 + 一张故障照），写进收件箱，返回包文件的字节数。
/// 包字节写完就放掉，不留在测试自己手里（免得算进导入的峰值）。
fn put_full_package(config: &MainConfig, device: &SeededDevice, pack_limit_bytes: usize) -> usize {
    // 凑到 20 条的 base64 体积加起来刚好不超过上限（base64 把 3 个字节变成 4 个字符）；铭牌照占四分之三，其余是一张故障照
    let photo_bytes = (pack_limit_bytes / RECORDS_PER_PACK - RECORD_TEXT_ALLOWANCE) / 4 * 3;
    let plate_bytes = photo_bytes / 4 * 3;
    let first_day: NaiveDate = FIRST_DAY.parse().expect("日期");
    let records: Vec<serde_json::Value> = (0..RECORDS_PER_PACK)
        .map(|n| {
            let day = first_day + chrono::Duration::days((n / SHIFT_SLOTS.len()) as i64);
            let (shift_key, clock) = SHIFT_SLOTS[n % SHIFT_SLOTS.len()];
            let received_at = format!("{day}T{clock}+08:00");
            let seed = (device.id as u64) * 1000 + n as u64 * 2;
            let record = Record::Submission {
                submission_uuid: format!("uuid-t72-{}-{n:02}", device.code),
                data: SubmissionRecord {
                    device_code: device.code.clone(),
                    device_id: device.id,
                    qr_token: device.token.clone(),
                    biz_date: day.to_string(),
                    shift_key: shift_key.into(),
                    version: 1,
                    signer: "张三".into(),
                    received_at: received_at.clone(),
                    form_opened_at: received_at,
                    edit_reason: String::new(),
                    discovered_at: String::new(),
                    template_id: device.template_id,
                    template_version: 1,
                    trial_run: false,
                    plate_photo: Some(PhotoBlob::from_bytes(&fake_photo(plate_bytes, seed + 1))),
                    results: vec![ResultEntry {
                        item_id: device.item_id,
                        item_name: ITEM_NAME.into(),
                        status: "abnormal".into(),
                        value: String::new(),
                        note: "主轴偏热".into(),
                        auto_abnormal: false,
                        misfiled: false,
                        fault_photos: vec![PhotoBlob::from_bytes(&fake_photo(photo_bytes - plate_bytes, seed + 2))],
                    }],
                },
            };
            serde_json::to_value(&record).expect("序列化")
        })
        .collect();
    let (_, filename, data) = build_package(Kind::Batch, &serde_json::json!({ "records": records }), PASS, chrono::Utc::now());
    write_atomically(&config.ferry_inbox, &filename, &data).expect("写收件箱");
    data.len()
}

/// 用 `executors` 个执行者（各一个线程、一条连接）把导入车道跑到空，返回处理的任务数。
fn run_import_lane(db: &pg::testing::TestDb, config: &MainConfig, executors: usize) -> usize {
    let barrier = Arc::new(Barrier::new(executors));
    let handles: Vec<_> = (0..executors)
        .map(|index| {
            let (barrier, mut client, config) = (barrier.clone(), db.app_client(), config.clone());
            std::thread::spawn(move || {
                let executor = Executor::new(&IMPORT_LANE, index);
                barrier.wait();
                let handler = |client: &mut postgres::Client, task: &ei_main::worker::queue::Task, executor: &Executor| import_package(&config, client, task, executor);
                process_available(&mut client, &IMPORT_LANE, &executor, &LeaseKeeper::new(), &handler, None).expect("导入")
            })
        })
        .collect();
    handles.into_iter().map(|handle| handle.join().expect("执行者线程")).sum()
}

/// 两条用例共用一个记账分配器，不能同时跑。
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 按给定的包大小造满包、导入、量峰值、对照上限。
fn measure_full_package_import(pack_limit_bytes: usize) {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(db) = pg::testing::TestDb::create() else { return };
    let dir = tempfile::tempdir().expect("临时目录");
    let config = make_config(dir.path());
    let mut client = db.app_client();
    let devices = seed_devices(&mut client, 1 + IMPORT_EXECUTORS);
    let count = |client: &mut postgres::Client, sql: &str| -> i64 { client.query_one(sql, &[]).expect("计数").get(0) };

    // ① 一个执行者导一个满包
    let package_bytes = put_full_package(&config, &devices[0], pack_limit_bytes);
    assert!(
        package_bytes <= pack_limit_bytes && package_bytes + FULL_PACK_SLACK_BYTES > pack_limit_bytes,
        "造的应是接近上限 {pack_limit_bytes} 字节的满包，实际 {package_bytes} 字节"
    );
    assert_eq!(collect_inbox(&config, &mut client).expect("收件"), 1);
    let started = std::time::Instant::now();
    let (single_peak, processed) = peak_during(|| run_import_lane(&db, &config, 1));
    let single_seconds = started.elapsed().as_secs_f64();
    assert_eq!(processed, 1);
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM ferry_records WHERE result='入账'"), RECORDS_PER_PACK as i64, "20 条全部入账");
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM photo_files"), RECORDS_PER_PACK as i64 * 2, "每条两张照片都存下了");

    // ② 两个执行者同时各导一个满包（各一台设备）
    for device in &devices[1..] {
        put_full_package(&config, device, pack_limit_bytes);
    }
    assert_eq!(collect_inbox(&config, &mut client).expect("收件"), IMPORT_EXECUTORS);
    let started = std::time::Instant::now();
    let (parallel_peak, processed) = peak_during(|| run_import_lane(&db, &config, IMPORT_EXECUTORS));
    let parallel_seconds = started.elapsed().as_secs_f64();
    assert_eq!(processed, IMPORT_EXECUTORS);
    let total = (RECORDS_PER_PACK * (1 + IMPORT_EXECUTORS)) as i64;
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM ferry_records WHERE result='入账'"), total, "三个包的记录全部入账");
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM ferry_imports WHERE result='导入'"), 1 + IMPORT_EXECUTORS as i64, "三个包都登记为导入");
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM task_queue WHERE kind='import_package' AND state<>'done'"), 0, "导入任务都了结了");

    let copies = |peak: usize| peak as f64 / package_bytes as f64;
    eprintln!(
        "满包 {:.1} MB：1 个执行者导入内存峰值 {:.1} MB（包大小的 {:.2} 倍，{single_seconds:.1} 秒）；2 个执行者同时各导一个 {:.1} MB（{:.2} 倍，{parallel_seconds:.1} 秒）",
        package_bytes as f64 / MB as f64,
        single_peak as f64 / MB as f64,
        copies(single_peak),
        parallel_peak as f64 / MB as f64,
        copies(parallel_peak),
    );
    assert!(copies(single_peak) > 1.0, "记账分配器应量到至少一份包字节，实际 {:.2} 倍", copies(single_peak));
    assert!(
        copies(single_peak) <= COPIES_PER_PACKAGE_LIMIT,
        "导入一个满包内存峰值是包大小的 {:.2} 倍，应不超过 {COPIES_PER_PACKAGE_LIMIT} 倍（文件字节一份 + 解析出的 JSON 一份）",
        copies(single_peak)
    );
    assert!(
        copies(parallel_peak) <= COPIES_PER_PACKAGE_LIMIT * IMPORT_EXECUTORS as f64,
        "两个执行者同时导入内存峰值是包大小的 {:.2} 倍，应不超过 {} 倍（每个执行者一个包）",
        copies(parallel_peak),
        COPIES_PER_PACKAGE_LIMIT * IMPORT_EXECUTORS as f64
    );
}

#[test]
fn t72_2_导入满包的内存峰值_单包不超过两份多一点_并行按执行者数算() {
    measure_full_package_import(QUICK_PACK_LIMIT_BYTES);
}

#[test]
#[ignore = "按 50 MB 满包实测，调试版要跑一分钟左右；要看实际数字时带 --ignored --nocapture 跑"]
fn t72_2_50mb满包导入的内存峰值_实测() {
    measure_full_package_import(DEFAULT_PACK_LIMIT_BYTES);
}
