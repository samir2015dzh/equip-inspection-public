//! 工单 #72②「封包时整包在内存里同时有多份」：用记账分配器量出满包封包时的内存峰值，并把它钉住。
//!
//! 量法（沿用 ei-core/tests/photo_decode_memory.rs）：给本测试程序装一个记账的全局分配器，记下封包期间
//! 比开始时多占的内存峰值。两条用例不同时跑（共用一把锁），免得互相干扰读数。
//!
//! 满包怎么造：一个包的体积上限默认 50 MB（按 base64 膨胀后估算）、最多 20 条，所以造 20 条提交记录，
//! 每条带一张铭牌照和一张故障照（随机字节的假照片，不是真图片——封包不解码照片），照片大小凑到
//! 20 条加起来刚好不超过上限。数据全是虚构的。
//!
//! 钉住的口径（改动后）：封一个包，手上只有「装好照片的记录」和「一份包字节」两份，峰值不超过包大小的
//! [`COPIES_PER_PACKAGE_LIMIT`] 倍；默认两个线程并行封包（工单 #65④），峰值按线程数算。
//!
//! 两条用例：
//!   - 平时跑的那条把包的上限缩到 10 MB（倍数与包大小无关，调试版里加密、算摘要很慢，满包跑一遍要近一分钟）；
//!   - 真按 50 MB 满包量的那条默认不跑，要看实际数字时：
//!     `cargo test --locked -p ei-collector --test ticket72_pack_memory -- --ignored --nocapture`
//!
//! 实测（2026-12-23，50 MB 满包，包文件 49.9 MB）：
//!   改动前  封一个包 259.8 MB（5.20 倍）  两个线程各封一个 469.7 MB（9.41 倍）
//!   改动后  封一个包 100.0 MB（2.00 倍）  两个线程各封一个 200.1 MB（4.01 倍）

use ei_collector::CollectorConfig;
use ei_collector::web::TASK_PACKAGE_RECORDS;
use ei_collector::worker::{FixedPackSettings, package_pending};
use ei_core::ferry_package::{INBOUND_KINDS, list_ready_packages, open_package};
use ei_core::task_queue::{PRIORITY_NORMAL, enqueue};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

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

const PASS: &str = "test-ferry-pass-72";
const MB: usize = 1024 * 1024;
/// 后台进程默认的单包体积上限与条数上限（COLLECTOR_BATCH_MAX_MB=50、COLLECTOR_BATCH_MAX_RECORDS=20）。
const DEFAULT_PACK_LIMIT_BYTES: usize = 50 * MB;
const RECORDS_PER_PACK: usize = 20;
/// 平时跑的用例把单包上限缩到这么大：倍数照样量得准，调试版里十秒左右跑完。
const QUICK_PACK_LIMIT_BYTES: usize = 10 * MB;
/// 每条记录留给记录本身文字部分（JSON）的余量，照片按剩下的凑满。
const RECORD_TEXT_ALLOWANCE: usize = 4096;
/// 满包与上限最多差这么多才算「接近上限」（每条的文字余量加起来）。
const FULL_PACK_SLACK_BYTES: usize = RECORD_TEXT_ALLOWANCE * RECORDS_PER_PACK * 2;

/// 一个满包里每条记录的照片大小（原始字节）。
#[derive(Clone, Copy)]
struct PhotoSizes {
    plate: usize,
    fault: usize,
}

impl PhotoSizes {
    /// 凑到 20 条的 base64 体积加起来刚好不超过上限（base64 把 3 个字节变成 4 个字符）；
    /// 铭牌照占每条照片字节的四分之三，其余是一张故障照。
    fn filling(pack_limit_bytes: usize) -> PhotoSizes {
        let per_record = (pack_limit_bytes / RECORDS_PER_PACK - RECORD_TEXT_ALLOWANCE) / 4 * 3;
        let plate = per_record / 4 * 3;
        PhotoSizes { plate, fault: per_record - plate }
    }
}
/// 默认并行封包的线程数（工单 #65④；后台进程的 COLLECTOR_PACK_WORKERS 默认值）。
const PACK_THREADS: usize = 2;
/// 封一个包时内存里最多同时有几份「包那么大」的数据：装好照片的记录一份、包字节一份，再留三成余量
/// （单条记录从结构转成 JSON 树时短暂多出的一条、分配器取整等）。
const COPIES_PER_PACKAGE_LIMIT: f64 = 2.3;

/// 随机字节的假照片（固定种子的 xorshift，每次跑出来都一样；内容没有任何含义）。
fn fake_photo(bytes: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(bytes + 8);
    while out.len() < bytes {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(bytes);
    out
}

fn setup() -> (tempfile::TempDir, CollectorConfig) {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = CollectorConfig {
        data_dir: dir.path().join("data"),
        ferry_outbox: dir.path().join("outbox"),
        config_inbox: dir.path().join("config-inbox"),
        passphrase: PASS.into(),
        bind: "127.0.0.1:0".into(),
    };
    config.initialize().expect("建库");
    (dir, config)
}

/// 登记 `count` 条待封包的提交记录（每条一张铭牌照、一张故障照），编号从 `first` 起。
fn enqueue_full_records(config: &CollectorConfig, connection: &rusqlite::Connection, photos: PhotoSizes, first: usize, count: usize) {
    for n in first..first + count {
        let uuid = format!("uuid-t72-{n:04}");
        let spool = config.spool_dir().join(&uuid);
        std::fs::create_dir_all(&spool).expect("暂存目录");
        std::fs::write(spool.join("plate"), fake_photo(photos.plate, n as u64 * 2 + 1)).expect("铭牌照");
        std::fs::write(spool.join("fault_1_0"), fake_photo(photos.fault, n as u64 * 2 + 2)).expect("故障照");
        let record = serde_json::json!({"kind": "submission", "submission_uuid": uuid, "data": {
            "device_code": format!("EQ-{n:04}"), "device_id": n as i64 + 1, "qr_token": format!("tok-{n:04}"),
            "biz_date": "2026-12-21", "shift_key": "early", "version": 1, "signer": "张三",
            "received_at": format!("2026-12-21T09:{:02}:00+08:00", n % 60), "form_opened_at": "2026-12-21T09:00:00+08:00",
            "edit_reason": "", "discovered_at": "", "template_id": 1, "template_version": 1, "trial_run": false,
            "plate_photo": null,
            "results": [{"item_id": 1, "item_name": "主轴温升", "status": "abnormal", "value": "", "note": "温升偏高",
                         "auto_abnormal": false, "misfiled": false, "fault_photos": []}]
        }});
        let payload = serde_json::json!({"submission_uuid": uuid, "record": record, "photos": ["plate", "fault_1_0"]});
        enqueue(connection, TASK_PACKAGE_RECORDS, &payload, PRIORITY_NORMAL, &uuid).expect("登记");
    }
}

/// 发件箱里各包的字节数（从小到大）。
fn sealed_package_sizes(config: &CollectorConfig) -> Vec<usize> {
    let mut sizes: Vec<usize> = list_ready_packages(&config.ferry_outbox)
        .iter()
        .map(|name| std::fs::metadata(config.ferry_outbox.join(name)).expect("包文件").len() as usize)
        .collect();
    sizes.sort_unstable();
    sizes
}

/// 解开发件箱里唯一的那个包，确认 20 条都在、照片原样在里面（省内存不能省出错包）。
fn assert_only_package_intact(config: &CollectorConfig, photos: PhotoSizes) {
    let names = list_ready_packages(&config.ferry_outbox);
    assert_eq!(names.len(), 1);
    let data = std::fs::read(config.ferry_outbox.join(&names[0])).expect("读包");
    let (_, payload) = open_package(&names[0], &data, PASS, &INBOUND_KINDS).expect("解包");
    let records = payload["records"].as_array().expect("记录");
    assert_eq!(records.len(), RECORDS_PER_PACK, "满包 20 条");
    let photo_bytes = |value: &serde_json::Value| -> Vec<u8> {
        ei_core::contract::PhotoBlob { data_b64: value["data_b64"].as_str().expect("照片").to_string() }.bytes().expect("base64")
    };
    for record in records {
        let n: u64 = record["submission_uuid"].as_str().expect("编号").trim_start_matches("uuid-t72-").parse().expect("序号");
        assert!(photo_bytes(&record["data"]["plate_photo"]) == fake_photo(photos.plate, n * 2 + 1), "铭牌照原样");
        assert!(photo_bytes(&record["data"]["results"][0]["fault_photos"][0]) == fake_photo(photos.fault, n * 2 + 2), "故障照原样");
    }
}

/// 两条用例共用一个记账分配器，不能同时跑。
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 按给定的单包上限造满包、量峰值、对照上限。
fn measure_full_packages(pack_limit_bytes: usize) {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_dir, config) = setup();
    let mut connection = config.connect().expect("连库");
    let settings = FixedPackSettings { records: RECORDS_PER_PACK, bytes: pack_limit_bytes };
    let photos = PhotoSizes::filling(pack_limit_bytes);

    // ① 一个满包（只有一组，只起一个线程）
    enqueue_full_records(&config, &connection, photos, 0, RECORDS_PER_PACK);
    let started = std::time::Instant::now();
    let (single_peak, written) = peak_during(|| package_pending(&config, &mut connection, &settings).expect("封包"));
    let single_seconds = started.elapsed().as_secs_f64();
    assert_eq!(written, 1, "20 条刚好装一个包");
    assert_only_package_intact(&config, photos);
    let package_bytes = sealed_package_sizes(&config)[0];
    assert!(
        package_bytes <= pack_limit_bytes && package_bytes + FULL_PACK_SLACK_BYTES > pack_limit_bytes,
        "造的应是接近上限 {pack_limit_bytes} 字节的满包，实际 {package_bytes} 字节"
    );

    // ② 两个满包同时封（默认两个线程，各封一个）
    enqueue_full_records(&config, &connection, photos, RECORDS_PER_PACK, RECORDS_PER_PACK * PACK_THREADS);
    let started = std::time::Instant::now();
    let (parallel_peak, written) = peak_during(|| package_pending(&config, &mut connection, &settings).expect("封包"));
    let parallel_seconds = started.elapsed().as_secs_f64();
    assert_eq!(written, PACK_THREADS, "一轮两个线程各封一个包");
    let sizes = sealed_package_sizes(&config);
    assert_eq!(sizes.len(), 1 + PACK_THREADS);
    assert!(sizes.iter().all(|bytes| bytes.abs_diff(package_bytes) < RECORD_TEXT_ALLOWANCE), "三个包一样满：{sizes:?}");

    let copies = |peak: usize| peak as f64 / package_bytes as f64;
    eprintln!(
        "满包 {:.1} MB：封一个包内存峰值 {:.1} MB（包大小的 {:.2} 倍，{single_seconds:.1} 秒）；两个线程同时各封一个 {:.1} MB（{:.2} 倍，{parallel_seconds:.1} 秒）",
        package_bytes as f64 / MB as f64,
        single_peak as f64 / MB as f64,
        copies(single_peak),
        parallel_peak as f64 / MB as f64,
        copies(parallel_peak),
    );
    assert!(copies(single_peak) > 1.0, "记账分配器应量到至少一份包字节，实际 {:.2} 倍", copies(single_peak));
    assert!(
        copies(single_peak) <= COPIES_PER_PACKAGE_LIMIT,
        "封一个满包内存峰值是包大小的 {:.2} 倍，应不超过 {COPIES_PER_PACKAGE_LIMIT} 倍（记录一份 + 包字节一份）",
        copies(single_peak)
    );
    assert!(
        copies(parallel_peak) <= COPIES_PER_PACKAGE_LIMIT * PACK_THREADS as f64,
        "两个线程并行封包内存峰值是包大小的 {:.2} 倍，应不超过 {} 倍（每个线程一个包）",
        copies(parallel_peak),
        COPIES_PER_PACKAGE_LIMIT * PACK_THREADS as f64
    );
}

#[test]
fn t72_2_封包的内存峰值_单包不超过两份多一点_并行按线程数算() {
    measure_full_packages(QUICK_PACK_LIMIT_BYTES);
}

#[test]
#[ignore = "按 50 MB 满包实测，调试版要跑近一分钟；要看实际数字时带 --ignored --nocapture 跑"]
fn t72_2_默认上限50mb满包封包的内存峰值_实测() {
    measure_full_packages(DEFAULT_PACK_LIMIT_BYTES);
}
