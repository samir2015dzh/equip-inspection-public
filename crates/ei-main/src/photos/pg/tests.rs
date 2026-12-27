//! 照片处理的用例：一批照片处理后的标红、证据等级、指纹、处理标记、看图与下载原图（原先与旧 SQLite 版对拍，已固化成写明的期望值，工单 #74④）；
//! 多个执行者并行处理同设备的重复铭牌照只标一次重复；同一张照片被登记两个任务只落库一次；登记与看图读登记。

use super::*;
use crate::devices::Device;
use crate::pg::write_tx;
use crate::photos::{KIND_FAULT, Stored, partition_of};
use crate::plate_waivers;
use crate::store;
use crate::tests_expect::Placeholders;
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission};
use crate::worker::PHOTO_LANE;
use crate::worker::queue::{LeaseKeeper, process_available};
use chrono::Duration;
use ei_core::calendar::{FactoryTime, factory_now, neighbor_shift, shift_of, shift_times};
use ei_core::contract::{PhotoBlob, Record};
use std::sync::{Arc, Barrier};

/// 一条提交：铭牌照字节可选、故障照（挂在第一项上，并判该项异常）可选；收到时刻定班次。
fn record_with(fx: &PgFixture, device: &Device, uuid: &str, received_at: FactoryTime, plate: Option<Vec<u8>>, fault: Option<Vec<u8>>) -> Record {
    let (day, shift) = shift_of(&received_at);
    let item = pg_first_item_name(fx, device);
    let abnormal: Vec<&str> = if fault.is_some() { vec![item.as_str()] } else { Vec::new() };
    let mut record = pg_submission(fx, device, uuid, day, shift, received_at, &abnormal);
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

/// 替身识别函数：带 EXIF 的照片当「未运行」，其余按字节数在「读不清 / 读成别的编号 / 未运行」三种结论里轮换。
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

/// 一张上传的照片：（记录编号, 种类, 上传的原始字节）。
type Uploaded = (String, &'static str, Vec<u8>);

/// 造一批照片：同设备跨班次的同一张（文件哈希相同）、相似的一张（感知哈希相近）、EXIF 时间离谱的、豁免期内的、故障照、解不开的、超出解码上限的。
/// 班次以「昨天早班」为第 0 班往前数（at(-1) 是昨天晚班、at(-2) 是前天中班……），每条记录在上班后 20 分钟收妥。
/// 返回上传的每张照片，按导入先后。
fn scene(fx: &PgFixture) -> Vec<Uploaded> {
    let (day, shift) = (factory_now().date_naive() - Duration::days(1), ei_core::calendar::Shift::Early);
    let at = |step: i64| {
        let (d, s) = neighbor_shift(day, shift, step);
        shift_times(d, s).starts_at + Duration::minutes(20)
    };
    let mut client = fx.client();
    let devices: Vec<Device> = crate::devices::pg::all_devices(&mut client)
        .expect("设备")
        .into_iter()
        .filter(|d| d.retired_at.is_none())
        .take(5)
        .map(|device| fx.backdate(&device, 5))
        .collect();
    // 101-02 在豁免期内（读不清只提示）
    write_tx(&mut client, "设豁免", |tx| plate_waivers::pg::set_waiver(tx, &devices[1], 3, "铭牌被油污覆盖", "测试", &(at(-6) - Duration::hours(1)))).expect("设豁免");
    let mut uploaded: Vec<Uploaded> = Vec::new();
    let mut n = 0;
    let mut import = |device: &Device, received: FactoryTime, plate: Option<Vec<u8>>, fault: Option<Vec<u8>>| {
        n += 1;
        let uuid = format!("uuid-photo-pg-{n:04}");
        fx.import(&record_with(fx, device, &uuid, received, plate.clone(), fault.clone()));
        uploaded.extend(plate.map(|bytes| (uuid.clone(), KIND_PLATE, bytes)));
        uploaded.extend(fault.map(|bytes| (uuid.clone(), KIND_FAULT, bytes)));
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
    uploaded
}

/// 一张照片在库里登记的照片名。
fn photo_name(client: &mut Client, uuid: &str, kind: &str) -> String {
    client
        .query_one("SELECT p.name FROM photo_files p JOIN submissions s ON s.id=p.submission_id WHERE s.submission_uuid=$1 AND p.kind=$2", &[&uuid, &kind])
        .expect("照片已登记")
        .get(0)
}

fn pg_process_all(config: &MainConfig, client: &mut Client, executor: &Executor) -> usize {
    let keeper = LeaseKeeper::new();
    let handler = |client: &mut Client, task: &Task, executor: &Executor| process_photo_with_ocr(config, client, task, executor, ocr_by_size);
    process_available(client, &PHOTO_LANE, executor, &keeper, &handler, None).expect("PostgreSQL 处理照片")
}

/// 照片处理的落库结果（业务规格 第 6 条照片证据：重复照片、EXIF 时间、铭牌编号核对与豁免、证据等级；
/// #8 第 5 条格式待核查；#54 超出解码上限；#55 看图只给副本、原图另走下载；原工单 #43）。
/// 原先是同一批照片旧 SQLite 版与现行版各处理一遍逐表对拍；旧版删除前两版结果相同，固化成下面写明的期望值（#74④）。
/// 期望行里的日期以今天为基准；各张照片的文件哈希、感知哈希由上传的原始字节另算一遍来核对。
#[test]
fn 照片处理落库结果_标红_证据等级_副本_指纹_看图与下载原图() {
    let Some(fx) = pg_fixture() else { return };
    let uploaded = scene(&fx);
    assert_eq!(uploaded.len(), 4 * 6 + 2 + 1 + 2, "铭牌照 21 张、故障照 4 张、解不开的 2 张、超出解码上限的 2 张");
    let mut client = fx.client();
    let count = |client: &mut Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM flags"), 0, "导入本身没有标红，下面的标红都是照片处理标的");
    let executor = Executor::with_lease(&PHOTO_LANE, 0, std::time::Duration::from_secs(60));
    assert_eq!(pg_process_all(&fx.config, &mut client, &executor), uploaded.len());
    let expect = Placeholders::new(factory_now().date_naive());
    // 标红，按标的先后（第一列是先后序号）：记录, 设备号, 种类, 说明, 风险
    expect.assert_rows(
        &mut client,
        "照片处理标的红",
        "SELECT LPAD(CAST(ROW_NUMBER() OVER (ORDER BY f.id) AS TEXT), 3, '0'), s.submission_uuid, CAST(f.device_id AS TEXT), f.kind, f.detail, f.risk \
         FROM flags f JOIN submissions s ON s.id=f.submission_id",
        &[
            &["001", "uuid-photo-pg-0001", "1", "铭牌编号读不清", "铭牌照片上的设备编号认不出（照片本身可用），请看照片人工核对", "low"],
            &["002", "uuid-photo-pg-0002", "1", "铭牌编号读不清", "铭牌照片上的设备编号认不出（照片本身可用），请看照片人工核对", "low"],
            &["003", "uuid-photo-pg-0002", "1", "铭牌照片重复使用", "文件哈希完全一致：与 {D-3} 中班 的铭牌照疑似同一张照片", "high"],
            &["004", "uuid-photo-pg-0004", "1", "铭牌照片重复使用", "感知哈希高度相似（相差 0 位）：与 {D-2} 晚班 的铭牌照疑似同一张照片", "medium"],
            &["005", "uuid-photo-pg-0004", "1", "照片拍摄时间异常", "EXIF 拍摄时间 {D-2} 11:50 与服务器收到时间 {D-2} 16:50 相差 5.0 小时", "medium"],
            &["006", "uuid-photo-pg-0005", "1", "铭牌照片重复使用", "感知哈希高度相似（相差 0 位）：与 {D-2} 早班 的铭牌照疑似同一张照片", "medium"],
            &["007", "uuid-photo-pg-0007", "2", "铭牌照片重复使用", "文件哈希完全一致：与 {D-3} 中班 的铭牌照疑似同一张照片", "high"],
            &["008", "uuid-photo-pg-0009", "2", "铭牌照片重复使用", "感知哈希高度相似（相差 0 位）：与 {D-2} 晚班 的铭牌照疑似同一张照片", "medium"],
            &["009", "uuid-photo-pg-0009", "2", "照片拍摄时间异常", "EXIF 拍摄时间 {D-2} 11:50 与服务器收到时间 {D-2} 16:50 相差 5.0 小时", "medium"],
            &["010", "uuid-photo-pg-0010", "2", "铭牌照片重复使用", "感知哈希高度相似（相差 0 位）：与 {D-2} 早班 的铭牌照疑似同一张照片", "medium"],
            &["011", "uuid-photo-pg-0011", "3", "铭牌编号与本设备不符", "铭牌照片上读出的编号是「999-99」，与二维码对应的设备 101-03 不符（疑似错拍他机）", "high"],
            &["012", "uuid-photo-pg-0012", "3", "铭牌编号与本设备不符", "铭牌照片上读出的编号是「999-99」，与二维码对应的设备 101-03 不符（疑似错拍他机）", "high"],
            &["013", "uuid-photo-pg-0012", "3", "铭牌照片重复使用", "文件哈希完全一致：与 {D-3} 中班 的铭牌照疑似同一张照片", "high"],
            &["014", "uuid-photo-pg-0014", "3", "铭牌照片重复使用", "感知哈希高度相似（相差 0 位）：与 {D-2} 晚班 的铭牌照疑似同一张照片", "medium"],
            &["015", "uuid-photo-pg-0014", "3", "照片拍摄时间异常", "EXIF 拍摄时间 {D-2} 11:50 与服务器收到时间 {D-2} 16:50 相差 5.0 小时", "medium"],
            &["016", "uuid-photo-pg-0015", "3", "铭牌照片重复使用", "感知哈希高度相似（相差 0 位）：与 {D-2} 早班 的铭牌照疑似同一张照片", "medium"],
            &["017", "uuid-photo-pg-0017", "4", "铭牌照片重复使用", "文件哈希完全一致：与 {D-3} 中班 的铭牌照疑似同一张照片", "high"],
            &["018", "uuid-photo-pg-0019", "4", "铭牌照片重复使用", "感知哈希高度相似（相差 0 位）：与 {D-2} 晚班 的铭牌照疑似同一张照片", "medium"],
            &["019", "uuid-photo-pg-0019", "4", "照片拍摄时间异常", "EXIF 拍摄时间 {D-2} 11:50 与服务器收到时间 {D-2} 16:50 相差 5.0 小时", "medium"],
            &["020", "uuid-photo-pg-0020", "4", "铭牌照片重复使用", "感知哈希高度相似（相差 0 位）：与 {D-2} 早班 的铭牌照疑似同一张照片", "medium"],
            &["021", "uuid-photo-pg-0021", "4", "格式待人工核查", "铭牌照片的图片格式无法解码（可能是损坏的文件或暂不支持的手机图片格式），已原样保存，未做压缩、指纹查重与拍摄时间核对，请由有原图下载权限的账号（默认系统管理员与设备部门）下载原件人工核查", "medium"],
            &["022", "uuid-photo-pg-0021", "4", "格式待人工核查", "故障照片的图片格式无法解码（可能是损坏的文件或暂不支持的手机图片格式），已原样保存，未做压缩、指纹查重与拍摄时间核对，请由有原图下载权限的账号（默认系统管理员与设备部门）下载原件人工核查", "medium"],
            &["023", "uuid-photo-pg-0022", "5", "格式待人工核查", "铭牌照片的图片格式无法解码（可能是损坏的文件或暂不支持的手机图片格式），已原样保存，未做压缩、指纹查重与拍摄时间核对，请由有原图下载权限的账号（默认系统管理员与设备部门）下载原件人工核查", "medium"],
            &["024", "uuid-photo-pg-0022", "5", "格式待人工核查", "故障照片的图片格式无法解码（可能是损坏的文件或暂不支持的手机图片格式），已原样保存，未做压缩、指纹查重与拍摄时间核对，请由有原图下载权限的账号（默认系统管理员与设备部门）下载原件人工核查", "medium"],
        ],
    );
    // 每条记录的铭牌照证据：记录, 有没有文件哈希, 有没有感知哈希, EXIF 拍摄时刻, 证据等级, 豁免提示
    expect.assert_rows(
        &mut client,
        "铭牌照证据",
        "SELECT submission_uuid, CASE WHEN plate_sha256 IS NULL THEN '无' ELSE '有' END, CASE WHEN plate_average_hash IS NULL THEN '无' ELSE '有' END, \
                COALESCE(plate_exif_at,'-'), COALESCE(evidence_level,'-'), COALESCE(plate_hint,'-') FROM submissions",
        &[
            &["uuid-photo-pg-0001", "有", "有", "-", "待复核", "-"],
            &["uuid-photo-pg-0002", "有", "有", "-", "待复核", "-"],
            &["uuid-photo-pg-0003", "有", "有", "{D-2}T08:20:00.000000+08:00", "强", "-"],
            &["uuid-photo-pg-0004", "有", "有", "{D-2}T11:50:00.000000+08:00", "待复核", "-"],
            &["uuid-photo-pg-0005", "有", "有", "{D-1}T00:10:00.000000+08:00", "待复核", "-"],
            &["uuid-photo-pg-0006", "有", "有", "-", "中", "铭牌编号读不清：设备处在铭牌损毁豁免期（至 {D} 07:50，铭牌被油污覆盖），按豁免只提示、不标红"],
            &["uuid-photo-pg-0007", "有", "有", "-", "待复核", "铭牌编号读不清：设备处在铭牌损毁豁免期（至 {D} 07:50，铭牌被油污覆盖），按豁免只提示、不标红"],
            &["uuid-photo-pg-0008", "有", "有", "{D-2}T08:20:00.000000+08:00", "强", "-"],
            &["uuid-photo-pg-0009", "有", "有", "{D-2}T11:50:00.000000+08:00", "待复核", "-"],
            &["uuid-photo-pg-0010", "有", "有", "{D-1}T00:10:00.000000+08:00", "待复核", "-"],
            &["uuid-photo-pg-0011", "有", "有", "-", "待复核", "-"],
            &["uuid-photo-pg-0012", "有", "有", "-", "待复核", "-"],
            &["uuid-photo-pg-0013", "有", "有", "{D-2}T08:20:00.000000+08:00", "强", "-"],
            &["uuid-photo-pg-0014", "有", "有", "{D-2}T11:50:00.000000+08:00", "待复核", "-"],
            &["uuid-photo-pg-0015", "有", "有", "{D-1}T00:10:00.000000+08:00", "待复核", "-"],
            &["uuid-photo-pg-0016", "有", "有", "-", "中", "-"],
            &["uuid-photo-pg-0017", "有", "有", "-", "待复核", "-"],
            &["uuid-photo-pg-0018", "有", "有", "{D-2}T08:20:00.000000+08:00", "强", "-"],
            &["uuid-photo-pg-0019", "有", "有", "{D-2}T11:50:00.000000+08:00", "待复核", "-"],
            &["uuid-photo-pg-0020", "有", "有", "{D-1}T00:10:00.000000+08:00", "待复核", "-"],
            &["uuid-photo-pg-0021", "无", "无", "-", "待复核", "-"],
            &["uuid-photo-pg-0022", "无", "无", "-", "待复核", "-"],
            &["uuid-photo-pg-0023", "有", "有", "{D-1}T00:05:00.000000+08:00", "强", "-"],
        ],
    );
    // 照片登记：记录, 种类, 处理没有, 压缩副本字节数, 是否格式待核查
    expect.assert_rows(
        &mut client,
        "照片登记",
        "SELECT s.submission_uuid, p.kind, CASE WHEN p.processed_at IS NULL THEN '未处理' ELSE '已处理' END, COALESCE(CAST(p.work_bytes AS TEXT),'-'), \
                CAST(p.format_pending_review AS TEXT) FROM photo_files p JOIN submissions s ON s.id=p.submission_id",
        &[
            &["uuid-photo-pg-0001", "plate", "已处理", "2571", "0"],
            &["uuid-photo-pg-0002", "plate", "已处理", "2571", "0"],
            &["uuid-photo-pg-0003", "plate", "已处理", "2599", "0"],
            &["uuid-photo-pg-0004", "plate", "已处理", "2588", "0"],
            &["uuid-photo-pg-0005", "fault", "已处理", "2584", "0"],
            &["uuid-photo-pg-0005", "plate", "已处理", "2599", "0"],
            &["uuid-photo-pg-0006", "plate", "已处理", "2570", "0"],
            &["uuid-photo-pg-0007", "plate", "已处理", "2570", "0"],
            &["uuid-photo-pg-0008", "plate", "已处理", "2643", "0"],
            &["uuid-photo-pg-0009", "plate", "已处理", "2562", "0"],
            &["uuid-photo-pg-0010", "fault", "已处理", "2533", "0"],
            &["uuid-photo-pg-0010", "plate", "已处理", "2643", "0"],
            &["uuid-photo-pg-0011", "plate", "已处理", "2594", "0"],
            &["uuid-photo-pg-0012", "plate", "已处理", "2594", "0"],
            &["uuid-photo-pg-0013", "plate", "已处理", "2669", "0"],
            &["uuid-photo-pg-0014", "plate", "已处理", "2550", "0"],
            &["uuid-photo-pg-0015", "fault", "已处理", "2532", "0"],
            &["uuid-photo-pg-0015", "plate", "已处理", "2669", "0"],
            &["uuid-photo-pg-0016", "plate", "已处理", "2552", "0"],
            &["uuid-photo-pg-0017", "plate", "已处理", "2552", "0"],
            &["uuid-photo-pg-0018", "plate", "已处理", "2589", "0"],
            &["uuid-photo-pg-0019", "plate", "已处理", "2576", "0"],
            &["uuid-photo-pg-0020", "fault", "已处理", "2582", "0"],
            &["uuid-photo-pg-0020", "plate", "已处理", "2589", "0"],
            &["uuid-photo-pg-0021", "fault", "已处理", "-", "1"],
            &["uuid-photo-pg-0021", "plate", "已处理", "-", "1"],
            &["uuid-photo-pg-0022", "fault", "已处理", "-", "1"],
            &["uuid-photo-pg-0022", "plate", "已处理", "-", "1"],
            &["uuid-photo-pg-0023", "plate", "已处理", "2618", "0"],
        ],
    );
    // 指纹：记录, 种类, 设备号, 设备编号, 业务日, 班次, 收妥时刻, EXIF 拍摄时刻。解不开的、超出解码上限的不记指纹
    expect.assert_rows(
        &mut client,
        "指纹",
        "SELECT submission_uuid, kind, CAST(device_id AS TEXT), device_code, biz_date, shift_key, received_at, COALESCE(exif_taken_at,'-') FROM fingerprints.photo_fingerprints",
        &[
            &["uuid-photo-pg-0001", "plate", "1", "101-01", "{D-3}", "mid", "{D-3}T16:50:00.000000+08:00", "-"],
            &["uuid-photo-pg-0002", "plate", "1", "101-01", "{D-2}", "night", "{D-2}T00:20:00.000000+08:00", "-"],
            &["uuid-photo-pg-0003", "plate", "1", "101-01", "{D-2}", "early", "{D-2}T08:50:00.000000+08:00", "{D-2}T08:20:00.000000+08:00"],
            &["uuid-photo-pg-0004", "plate", "1", "101-01", "{D-2}", "mid", "{D-2}T16:50:00.000000+08:00", "{D-2}T11:50:00.000000+08:00"],
            &["uuid-photo-pg-0005", "fault", "1", "101-01", "{D-1}", "night", "{D-1}T00:20:00.000000+08:00", "-"],
            &["uuid-photo-pg-0005", "plate", "1", "101-01", "{D-1}", "night", "{D-1}T00:20:00.000000+08:00", "{D-1}T00:10:00.000000+08:00"],
            &["uuid-photo-pg-0006", "plate", "2", "101-02", "{D-3}", "mid", "{D-3}T16:50:00.000000+08:00", "-"],
            &["uuid-photo-pg-0007", "plate", "2", "101-02", "{D-2}", "night", "{D-2}T00:20:00.000000+08:00", "-"],
            &["uuid-photo-pg-0008", "plate", "2", "101-02", "{D-2}", "early", "{D-2}T08:50:00.000000+08:00", "{D-2}T08:20:00.000000+08:00"],
            &["uuid-photo-pg-0009", "plate", "2", "101-02", "{D-2}", "mid", "{D-2}T16:50:00.000000+08:00", "{D-2}T11:50:00.000000+08:00"],
            &["uuid-photo-pg-0010", "fault", "2", "101-02", "{D-1}", "night", "{D-1}T00:20:00.000000+08:00", "-"],
            &["uuid-photo-pg-0010", "plate", "2", "101-02", "{D-1}", "night", "{D-1}T00:20:00.000000+08:00", "{D-1}T00:10:00.000000+08:00"],
            &["uuid-photo-pg-0011", "plate", "3", "101-03", "{D-3}", "mid", "{D-3}T16:50:00.000000+08:00", "-"],
            &["uuid-photo-pg-0012", "plate", "3", "101-03", "{D-2}", "night", "{D-2}T00:20:00.000000+08:00", "-"],
            &["uuid-photo-pg-0013", "plate", "3", "101-03", "{D-2}", "early", "{D-2}T08:50:00.000000+08:00", "{D-2}T08:20:00.000000+08:00"],
            &["uuid-photo-pg-0014", "plate", "3", "101-03", "{D-2}", "mid", "{D-2}T16:50:00.000000+08:00", "{D-2}T11:50:00.000000+08:00"],
            &["uuid-photo-pg-0015", "fault", "3", "101-03", "{D-1}", "night", "{D-1}T00:20:00.000000+08:00", "-"],
            &["uuid-photo-pg-0015", "plate", "3", "101-03", "{D-1}", "night", "{D-1}T00:20:00.000000+08:00", "{D-1}T00:10:00.000000+08:00"],
            &["uuid-photo-pg-0016", "plate", "4", "101-04", "{D-3}", "mid", "{D-3}T16:50:00.000000+08:00", "-"],
            &["uuid-photo-pg-0017", "plate", "4", "101-04", "{D-2}", "night", "{D-2}T00:20:00.000000+08:00", "-"],
            &["uuid-photo-pg-0018", "plate", "4", "101-04", "{D-2}", "early", "{D-2}T08:50:00.000000+08:00", "{D-2}T08:20:00.000000+08:00"],
            &["uuid-photo-pg-0019", "plate", "4", "101-04", "{D-2}", "mid", "{D-2}T16:50:00.000000+08:00", "{D-2}T11:50:00.000000+08:00"],
            &["uuid-photo-pg-0020", "fault", "4", "101-04", "{D-1}", "night", "{D-1}T00:20:00.000000+08:00", "-"],
            &["uuid-photo-pg-0020", "plate", "4", "101-04", "{D-1}", "night", "{D-1}T00:20:00.000000+08:00", "{D-1}T00:10:00.000000+08:00"],
            &["uuid-photo-pg-0023", "plate", "5", "201-01", "{D-1}", "night", "{D-1}T00:20:00.000000+08:00", "{D-1}T00:05:00.000000+08:00"],
        ],
    );
    // 指纹里与记录上的哈希，就是上传的那份原始字节的哈希
    for (uuid, kind, bytes) in &uploaded {
        let print = client.query_opt("SELECT sha256, average_hash FROM fingerprints.photo_fingerprints WHERE submission_uuid=$1 AND kind=$2", &[uuid, kind]).unwrap();
        let Some(print) = print else { continue };
        let hashes = (print.get::<_, String>(0), print.get::<_, String>(1));
        assert_eq!(hashes, (ei_core::photo::sha256_hex(bytes), ei_core::photo::average_hash_hex(bytes)), "{uuid} {kind} 的指纹");
        if *kind == KIND_PLATE {
            let row = client.query_one("SELECT plate_sha256, plate_average_hash FROM submissions WHERE submission_uuid=$1", &[uuid]).unwrap();
            assert_eq!((row.get::<_, Option<String>>(0), row.get::<_, Option<String>>(1)), (Some(hashes.0), Some(hashes.1)), "{uuid} 记录上的铭牌照哈希");
        }
    }
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM task_queue WHERE state='done'"), uploaded.len() as i64, "任务全部完成");
    // 看图只给压缩副本（盘上那份副本文件的内容）；格式待核查的没有副本。下载原图给回上传的原始字节（#55）
    for (uuid, kind, bytes) in &uploaded {
        let name = photo_name(&mut client, uuid, kind);
        let row = client.query_one("SELECT partition, device_id, format_pending_review FROM photo_files WHERE name=$1", &[&name]).unwrap();
        let (partition, device_id, pending): (String, i64, i64) = (row.get(0), row.get(1), row.get(2));
        let view = if pending == 1 { PhotoView::PendingReview } else { PhotoView::Copy(std::fs::read(work_path(&fx.config, &partition, &name)).expect("副本文件")) };
        assert_eq!(read_for_view(&fx.config, &mut client, &name).expect("读"), Some((view, device_id)), "{uuid} {kind} 看图");
        let original = OriginalFile::Ready { bytes: bytes.clone(), mime: "image/jpeg", extension: ".jpg" };
        assert_eq!(read_original(&fx.config, &mut client, &name).expect("读"), Some((original, device_id)), "{uuid} {kind} 下载原图");
    }
    assert_eq!(read_for_view(&fx.config, &mut client, "no-such-photo.jpg").expect("读"), None, "没登记的照片");
    assert_eq!(read_original(&fx.config, &mut client, "no-such-photo.jpg").expect("读"), None, "没登记的照片");
    // 再跑一遍：已处理的直接跳过，什么都不多写
    let flagged = count(&mut client, "SELECT COUNT(*) FROM flags");
    let first = photo_name(&mut client, &uploaded[0].0, uploaded[0].1);
    write_tx(&mut client, "再登记", |tx| {
        enqueue(tx, TASK_PROCESS_PHOTO, &serde_json::json!({ "name": first }), PRIORITY_LOW, &first)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(pg_process_all(&fx.config, &mut client, &executor), 1);
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM flags"), flagged, "重复处理不多标红");
}

/// 多个执行者并行处理：几台设备各有两张跨班次的同一张铭牌照（还有同一张照片被登记了两个任务），
/// 每台设备的重复只标一次、每张照片只落库一次。
#[test]
fn 多执行者并行处理同设备重复铭牌照_只标一次重复() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let now = factory_now();
    let (day, shift) = shift_of(&now);
    let at = |step: i64| {
        let (d, s) = neighbor_shift(day, shift, step);
        shift_times(d, s).starts_at + Duration::minutes(20)
    };
    let codes: Vec<String> =
        crate::devices::pg::all_devices(&mut fx.client()).expect("设备").into_iter().filter(|d| d.retired_at.is_none()).map(|d| d.code).take(6).collect();
    assert_eq!(codes.len(), 6);
    for (index, code) in codes.iter().enumerate() {
        let device = fx.backdate(&fx.device(code), 5);
        let bytes = ei_core::photo::sample_jpeg(300 + index as u32, None);
        fx.import(&record_with(&fx, &device, &format!("uuid-photo-race-{index}-a"), at(-2), Some(bytes.clone()), None));
        fx.import(&record_with(&fx, &device, &format!("uuid-photo-race-{index}-b"), at(-1), Some(bytes), None));
    }
    // 导入时每张照片已各登记一个处理任务；每张再多登记一个：两个执行者可能同时拿到同一张
    let mut client = db.app_client();
    let flag_baseline: i64 = client.query_one("SELECT COALESCE(MAX(id),0) FROM flags", &[]).unwrap().get(0);
    let names: Vec<String> = client.query("SELECT name FROM photo_files ORDER BY name", &[]).unwrap().iter().map(|r| r.get(0)).collect();
    assert_eq!(names.len(), codes.len() * 2);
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
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    // 一张已经归档到原图目录的照片（导入时由导入环节归档，这里直接摆一份）
    let data = ei_core::photo::sample_jpeg(5, None);
    let stored = Stored { name: "0123456789abcdef0123456789abcdef.jpg".into(), partition: partition_of(factory_now().date_naive()), size: data.len() as i64 };
    let archived = original_path(&fx.config, &stored.partition, &stored.name);
    std::fs::create_dir_all(archived.parent().expect("上级目录")).expect("建目录");
    std::fs::write(&archived, &data).expect("归档");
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
    std::fs::remove_file(&archived).expect("删原图");
    assert_eq!(read_original(&fx.config, &mut client, &stored.name).expect("读"), Some((OriginalFile::Purged, 1)), "原图没了如实说明已清理");
}
