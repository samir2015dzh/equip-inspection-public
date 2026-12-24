//! 工单 #55 用例：后台看图只给重新编码的工作副本、原图收紧、认不出格式的照片不存原件。
//!
//! 覆盖验收①：工作副本未生成时看图不返回原图字节（给「副本生成中」占位）；无权账号（事业部设备员）带 `?original=1` 回 404；
//! 有权账号（系统管理员、设备部门，项目方 2026-12-16 定）以附件下载、文件名由主系统生成、每次下载记一条操作留痕；认不出格式的数据不落原件、记录照常入库并标「照片无法识别」
//! （标红说明带文件哈希与大小）；HEIC 原件照常保留且只走收紧入口；gif 等不在可下载之列的原件不从后台给出。
//! 另对拍 SQLite 版与 PostgreSQL 版导入对认不出格式的照片标红一致。

use crate::photos::{self, OriginalFile, PhotoView};
use crate::store::FLAG_UNREADABLE_PHOTO;
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_get_full, pg_submission, pg_visit};
use crate::web::PHOTO_ORIGINAL_AUDIT_ACTION;
use axum::http::{StatusCode, header};
use ei_core::calendar::{Shift, factory_now, shift_of, shift_times};
use ei_core::contract::{PhotoBlob, Record, SupplementItem, SupplementRecord};

/// 认不出任何图片格式的数据（压缩包文件头开头）：外网机被攻破后最可能夹带进来的那类东西。
const NOT_AN_IMAGE: &[u8] = b"PK\x03\x04\x14\x00\x00\x00 this is a zip archive, not a photo";
/// 只有容器头的 HEIC（iPhone 默认格式；主系统认得出容器、解不开，按「格式待人工核查」保留原件）。
const HEIC: &[u8] = b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00mif1heic placeholder body";
/// GIF 文件头（认得出、但不在可下载原图之列）。
const GIF: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\xff\xff\xff\x00\x00\x00!\xf9\x04\x00\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;";

/// PNG 文件头（判可下载格式只看文件头）。
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";

#[test]
fn 原图可下载格式_只按文件头认() {
    let jpeg = ei_core::photo::sample_jpeg(1, None);
    assert_eq!(photos::original_download_format(&jpeg), Some((".jpg", "image/jpeg")));
    assert_eq!(photos::original_download_format(PNG), Some((".png", "image/png")));
    assert_eq!(photos::original_download_format(b"RIFF\x10\x00\x00\x00WEBPVP8 "), Some((".webp", "image/webp")));
    assert_eq!(photos::original_download_format(HEIC), Some((".heic", "image/heic")));
    // 认得出、但不在可下载之列的；认不出的
    for data in [GIF, b"BM\x00\x00\x00\x00".as_slice(), NOT_AN_IMAGE, b"".as_slice()] {
        assert_eq!(photos::original_download_format(data), None, "{:?}", &data[..data.len().min(8)]);
    }
}

/// 一条判第一项异常的提交：铭牌照与第一项故障照可给。
fn record(fx: &PgFixture, uuid: &str, plate: Option<&[u8]>, faults: &[&[u8]]) -> Record {
    let device = fx.device("101-01");
    let now = factory_now();
    let (day, shift) = shift_of(&now);
    let item = pg_first_item_name(fx, &device);
    let mut record = pg_submission(fx, &device, uuid, day, shift, now, &[&item]);
    if let Record::Submission { data, .. } = &mut record {
        data.plate_photo = plate.map(PhotoBlob::from_bytes);
        data.results[0].fault_photos = faults.iter().map(|f| PhotoBlob::from_bytes(f)).collect();
    }
    record
}

/// 能看 101-01 的事业部设备员（按设备所属事业部挑演示账号）。
fn staff_for(fx: &PgFixture) -> &'static str {
    if fx.device("101-01").division == "精密加工事业部" { "staff_jj" } else { "staff_zp" }
}

/// 主系统数据目录里所有照片文件（原图、暂存、副本）。
fn photo_files_on_disk(fx: &PgFixture) -> Vec<String> {
    fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(path.display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(&fx.config.data_dir.join("photos"), &mut out);
    out
}

fn plate_name(fx: &PgFixture, uuid: &str) -> String {
    fx.client().query_one("SELECT plate_file FROM submissions WHERE submission_uuid=$1", &[&uuid]).expect("记录").get(0)
}

fn audit_count(fx: &PgFixture, name: &str) -> i64 {
    fx.client()
        .query_one("SELECT COUNT(*) FROM audit_log WHERE action=$1 AND detail LIKE $2", &[&PHOTO_ORIGINAL_AUDIT_ACTION, &format!("%{name}%")])
        .expect("留痕")
        .get(0)
}

#[test]
fn 认不出格式的照片_不存原件_记录照常入库并标红带哈希与大小() {
    let Some(fx) = pg_fixture() else { return };
    let jpeg = ei_core::photo::sample_jpeg(7, None);
    let outcome = fx.import(&record(&fx, "uuid-t55-0001", Some(NOT_AN_IMAGE), &[&NOT_AN_IMAGE[..30], &jpeg]));
    assert!(matches!(outcome, crate::ferry_import::Outcome::Imported(..)), "记录照常入库：{outcome:?}");
    // 只落了那张 jpeg：认不出格式的两份数据既不进暂存也不进归档，更没有 .bin
    assert_eq!(fx.count("SELECT COUNT(*) FROM photo_files"), 1);
    let files = photo_files_on_disk(&fx);
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(files[0].ends_with(".jpg"), "{files:?}");
    // 标红：铭牌照、故障照各一条，说明里带文件哈希与大小
    let flags: Vec<(String, String)> = fx
        .client()
        .query("SELECT kind, detail FROM flags ORDER BY id", &[])
        .expect("标红")
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .filter(|(kind, _): &(String, String)| kind == FLAG_UNREADABLE_PHOTO)
        .collect();
    assert_eq!(flags.len(), 2, "{flags:?}");
    let plate_note = format!("文件哈希 {}，大小 {} 字节", ei_core::photo::sha256_hex(NOT_AN_IMAGE), NOT_AN_IMAGE.len());
    let fault_note = format!("文件哈希 {}，大小 30 字节", ei_core::photo::sha256_hex(&NOT_AN_IMAGE[..30]));
    assert!(flags.iter().any(|(_, d)| d.starts_with("铭牌照片不是可识别的图片数据") && d.contains(&plate_note) && d.contains("未保存原件")), "{flags:?}");
    assert!(flags.iter().any(|(_, d)| d.contains("故障照片不是可识别的图片数据") && d.contains(&fault_note)), "{flags:?}");
    let evidence: Option<String> = fx.client().query_one("SELECT evidence_level FROM submissions", &[]).expect("记录").get(0);
    assert_eq!(evidence.as_deref(), Some(photos::EVIDENCE_NEEDS_REVIEW));
    // 补充上报夹带认不出的照片：同样不存原件，补报记录照常入库并标红
    let device = fx.device("101-01");
    let now = factory_now();
    let (day, shift) = shift_of(&now);
    let supplement = Record::Supplement {
        submission_uuid: "uuid-t55-0002".into(),
        data: SupplementRecord {
            device_code: device.code.clone(),
            device_id: device.id,
            qr_token: device.qr_token.clone(),
            biz_date: day.to_string(),
            shift_key: shift.key().into(),
            signer: "补报人".into(),
            received_at: ei_core::calendar::moment_text(&(now + chrono::Duration::minutes(1))),
            discovered_at: String::new(),
            items: vec![SupplementItem { item_id: 0, item_name: pg_first_item_name(&fx, &device), note: "漏油".into(), fault_photos: vec![PhotoBlob::from_bytes(NOT_AN_IMAGE)] }],
        },
    };
    let outcome = fx.import(&supplement);
    assert!(matches!(outcome, crate::ferry_import::Outcome::Imported(..)), "补报照常入库：{outcome:?}");
    assert_eq!(fx.count("SELECT COUNT(*) FROM photo_files"), 1, "补报的认不出的照片也不落原件");
    let on_supplement = fx.count(&format!(
        "SELECT COUNT(*) FROM flags f JOIN submissions s ON s.id=f.submission_id WHERE s.record_state='supplement' AND f.kind='{FLAG_UNREADABLE_PHOTO}'"
    ));
    assert_eq!(on_supplement, 1);
    assert_eq!(photo_files_on_disk(&fx).len(), 1);
}

#[test]
fn 认不出格式的照片_sqlite版与postgresql版标红一致() {
    let Some(pg) = pg_fixture() else { return };
    let sqlite = crate::tests::fixture();
    let day = factory_now().date_naive() - chrono::Duration::days(1);
    let received = shift_times(day, Shift::Early).starts_at + chrono::Duration::minutes(20);
    // 同一份内容：铭牌照认不出、故障照一张认不出一张是 base64 都解不开的
    let broken = PhotoBlob { data_b64: "!!不是 base64!!".into() };
    let pg_device = pg.device("101-01");
    let sqlite_device = sqlite.device("101-01");
    let pg_item = pg_first_item_name(&pg, &pg_device);
    let sqlite_item = crate::tests::first_item_name(&sqlite, &sqlite_device);
    assert_eq!(pg_item, sqlite_item);
    let fill = |record: &mut Record| {
        if let Record::Submission { data, .. } = record {
            data.plate_photo = Some(PhotoBlob::from_bytes(NOT_AN_IMAGE));
            data.results[0].fault_photos = vec![PhotoBlob::from_bytes(&NOT_AN_IMAGE[..20]), broken.clone()];
        }
    };
    let mut pg_record = pg_submission(&pg, &pg_device, "uuid-t55-cmp", day, Shift::Early, received, &[&pg_item]);
    let mut sqlite_record = crate::tests::submission(&sqlite, &sqlite_device, "uuid-t55-cmp", day, Shift::Early, received, &[&sqlite_item]);
    fill(&mut pg_record);
    fill(&mut sqlite_record);
    pg.import(&pg_record);
    sqlite.import(&sqlite_record);
    let pg_flags: Vec<(String, String)> =
        pg.client().query("SELECT kind, detail FROM flags ORDER BY id", &[]).expect("标红").iter().map(|r| (r.get(0), r.get(1))).collect();
    let sqlite_flags: Vec<(String, String)> = sqlite
        .connection
        .prepare("SELECT kind, detail FROM flags ORDER BY id")
        .expect("查")
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("查")
        .collect::<Result<_, _>>()
        .expect("查");
    assert_eq!(pg_flags, sqlite_flags);
    assert_eq!(pg_flags.iter().filter(|f| f.0 == FLAG_UNREADABLE_PHOTO).count(), 3, "{pg_flags:?}");
    assert!(pg_flags.iter().any(|f| f.1.contains("照片数据无法还原")), "{pg_flags:?}");
    let sqlite_photos: i64 = sqlite.connection.query_row("SELECT COUNT(*) FROM photo_files", [], |r| r.get(0)).expect("计数");
    assert_eq!((pg.count("SELECT COUNT(*) FROM photo_files"), sqlite_photos), (0, 0), "两边都不落原件");
}

#[test]
fn 看图只给工作副本_原图只给有权账号以附件下载并留痕() {
    let Some(fx) = pg_fixture() else { return };
    let jpeg = ei_core::photo::sample_jpeg(11, None);
    fx.import(&record(&fx, "uuid-t55-0101", Some(&jpeg), &[]));
    let name = plate_name(&fx, "uuid-t55-0101");
    let staff = staff_for(&fx);
    let view = format!("/photos/{name}");
    let original = format!("/photos/{name}?original=1");
    // ① 副本还没生成：给占位图，绝不给原图字节
    assert_eq!(
        crate::photos::pg::read_for_view(&fx.config, &mut fx.client(), &name).expect("读").map(|v| v.0),
        Some(PhotoView::Pending)
    );
    for user in [staff, "dept_lead", "it_admin"] {
        let (status, headers, body) = pg_get_full(&fx, Some(user), &view);
        assert_eq!(status, StatusCode::OK, "{user}");
        assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "image/svg+xml");
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store", "占位不缓存，副本生成后刷新即见");
        assert!(String::from_utf8_lossy(&body).contains("副本生成中"));
        assert_ne!(body, jpeg, "副本没生成也不回退给原图");
    }
    // ② 无权账号（事业部设备员，含兼管两个事业部的）带 ?original=1：一律 404，不留痕
    for user in [staff, "staff_multi"] {
        let (status, _, body) = pg_get_full(&fx, Some(user), &original);
        assert_eq!(status, StatusCode::NOT_FOUND, "{user}");
        assert_ne!(body, jpeg);
    }
    assert_eq!(audit_count(&fx, &name), 0);
    // ③ 系统管理员与设备部门（项目方 2026-12-16 定「也给设备部门」）：以附件下载，文件名由主系统生成，内容就是原图；每次下载记一条留痕
    for (round, user) in [(1, "it_admin"), (2, "dept_lead"), (3, "dept_lead")] {
        let (status, headers, body) = pg_get_full(&fx, Some(user), &original);
        assert_eq!(status, StatusCode::OK, "{user}");
        assert_eq!(body, jpeg);
        assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "image/jpeg");
        let disposition = headers.get(header::CONTENT_DISPOSITION).expect("附件方式").to_str().unwrap().to_string();
        let stem = name.split('.').next().unwrap();
        assert_eq!(disposition, format!("attachment; filename*=UTF-8''%E5%8E%9F%E5%9B%BE-{stem}.jpg"));
        assert_eq!(audit_count(&fx, &name), round, "每次下载都留痕");
    }
    let rows: Vec<(String, String)> = fx
        .client()
        .query("SELECT actor, detail FROM audit_log WHERE action=$1 ORDER BY id", &[&PHOTO_ORIGINAL_AUDIT_ACTION])
        .expect("留痕")
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    let actors: Vec<bool> = rows.iter().map(|(actor, _)| actor.contains("dept_lead")).collect();
    assert_eq!(actors, [false, true, true], "留痕记下是谁下载的：{rows:?}");
    assert!(rows[0].0.contains("it_admin"), "{rows:?}");
    for (_, detail) in &rows {
        assert!(detail.contains("101-01") && detail.contains("铭牌照") && detail.contains(&format!("{} 字节", jpeg.len())), "{detail}");
    }
    // 记录详情页：只有有权账号（系统管理员、设备部门）看得到「下载原图」链接
    let record_id = fx.count("SELECT id FROM submissions");
    for user in ["it_admin", "dept_lead"] {
        let (_, page) = pg_visit(&fx, Some(user), "GET", &format!("/records/{record_id}"), None, None);
        assert!(page.contains(&original) && page.contains("下载原图"), "{user} 看得到原图链接");
    }
    for user in [staff, "staff_multi"] {
        let (status, page) = pg_visit(&fx, Some(user), "GET", &format!("/records/{record_id}"), None, None);
        assert_eq!(status, StatusCode::OK);
        assert!(!page.contains("?original=1"), "{user} 看不到原图链接");
    }
    // ④ 处理完：看图给重新编码过的工作副本（JPEG，与原图字节不同）
    fx.run_worker();
    let (status, headers, body) = pg_get_full(&fx, Some(staff), &view);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "image/jpeg");
    assert!(body.starts_with(&[0xFF, 0xD8, 0xFF]) && body != jpeg, "给的是副本");
    assert!(headers.get(header::CONTENT_DISPOSITION).is_none());
    // 越权（别的事业部的设备员）与没登记的照片：404
    let other = if staff == "staff_jj" { "staff_zp" } else { "staff_jj" };
    assert_eq!(pg_get_full(&fx, Some(other), &view).0, StatusCode::NOT_FOUND);
    assert_eq!(pg_get_full(&fx, Some("it_admin"), "/photos/ffffffffffffffffffffffffffffffff.jpg?original=1").0, StatusCode::NOT_FOUND);
    // ⑤ 原图到期轮换清理后：管理员下载如实说明，看图照常给副本
    let partition: String = fx.client().query_one("SELECT partition FROM photo_files WHERE name=$1", &[&name]).expect("分区").get(0);
    let path = photos::original_path(&fx.config, &partition, &name);
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    std::fs::set_permissions(&path, permissions).unwrap();
    std::fs::remove_file(&path).unwrap();
    let (status, page) = pg_visit(&fx, Some("it_admin"), "GET", &original, None, None);
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(page.contains("原图已清理"), "{page}");
    assert_eq!(audit_count(&fx, &name), 3, "没给出文件不记下载留痕");
    assert_eq!(pg_get_full(&fx, Some(staff), &view).0, StatusCode::OK);
}

#[test]
fn heic原件照常保留只走收紧入口_gif原件不从后台给出() {
    let Some(fx) = pg_fixture() else { return };
    fx.import(&record(&fx, "uuid-t55-0201", Some(HEIC), &[GIF]));
    let heic = plate_name(&fx, "uuid-t55-0201");
    assert!(heic.ends_with(".heic"), "HEIC 原件照常归档：{heic}");
    let gif: String = fx.client().query_one("SELECT name FROM photo_files WHERE kind='fault'", &[]).expect("故障照").get(0);
    fx.run_worker();
    // HEIC 解不开：看图给「格式待人工核查」占位，不给原件
    assert_eq!(
        crate::photos::pg::read_for_view(&fx.config, &mut fx.client(), &heic).expect("读").map(|v| v.0),
        Some(PhotoView::PendingReview)
    );
    let (status, headers, body) = pg_get_full(&fx, Some("dept_lead"), &format!("/photos/{heic}"));
    assert_eq!((status, headers.get(header::CONTENT_TYPE).unwrap().to_str().unwrap()), (StatusCode::OK, "image/svg+xml"));
    assert!(String::from_utf8_lossy(&body).contains("格式待人工核查"));
    assert_eq!(pg_get_full(&fx, Some(staff_for(&fx)), &format!("/photos/{heic}?original=1")).0, StatusCode::NOT_FOUND);
    // 管理员：HEIC 以附件下载
    let (status, headers, body) = pg_get_full(&fx, Some("it_admin"), &format!("/photos/{heic}?original=1"));
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, HEIC);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "image/heic");
    assert!(headers.get(header::CONTENT_DISPOSITION).unwrap().to_str().unwrap().starts_with("attachment;"));
    assert_eq!(audit_count(&fx, &heic), 1);
    // gif：认得出、照常归档，但不在可下载之列——管理员也拿不到原件，页面说明原因；不记下载留痕
    assert_eq!(
        crate::photos::pg::read_original(&fx.config, &mut fx.client(), &gif).expect("读").map(|v| v.0),
        Some(OriginalFile::FormatNotAllowed)
    );
    let (status, page) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/photos/{gif}?original=1"), None, None);
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(page.contains("原图不提供下载"), "{page}");
    assert_eq!(audit_count(&fx, &gif), 0);
}
