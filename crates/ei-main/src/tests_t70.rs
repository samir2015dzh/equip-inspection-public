//! 工单 #70 验收测试（PostgreSQL 主系统的查询收拢）。
//!   ① 只读接口开一张照片：核对照片归属改走照片登记表（`photos::pg::referenced_within_scope`），不再整表扫点检项；
//!      谁开得了、谁开不了与改动前逐条相同（旧写法原样留在本文件里当标尺对拍），沿用上一版照片、调拨当日两处边界各有用例。
//!   规模实测（手动、release）：`t70_规模实测` 在虚构的规模数据上量 ①②④ 各处的耗时与执行计划（①② 是改动前后对比，
//!   ④ 只量不改），数字记在交付记录里。② 的对拍与守护用例在 `config_publish/pg/tests.rs`。
//! 需要 PostgreSQL（EI_TEST_PG_URL），CI 里 EI_REQUIRE_PG=1 强制运行。样例数据一律虚构（种子样例设备与样例模板）。

use crate::api::ApiRequest;
use crate::api_tokens::RateLimiter;
use crate::corrections::ItemInput;
use crate::devices::Device;
use crate::ferry_import::Outcome;
use crate::pg::write_tx;
use crate::scope::Scope;
use crate::scope::pg::SqlArgs;
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_get_full, pg_submission};
use axum::http::StatusCode;
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{Shift, factory_now, moment_text, shift_times};
use ei_core::contract::{PhotoBlob, Record};
use ei_core::item_rules::Status;
use ei_core::photo::sample_jpeg;
use postgres::GenericClient;
use serde_json::Value;
use std::collections::BTreeMap;

// ---------------------------------------------------------------------------------------------
// 夹具
// ---------------------------------------------------------------------------------------------

/// 种子样例里的两个事业部，和一个名下没有任何记录的（虚构）事业部。
const DIVISION_PRECISION: &str = "精密加工事业部";
const DIVISION_ASSEMBLY: &str = "重型装配事业部";
const DIVISION_UNRELATED: &str = "总装事业部";

/// 只读接口越权开照片的应答文字（与照片不存在同一句，不暴露存在与否）。
const PHOTO_NOT_FOUND_MESSAGE: &str = "照片不存在，或不在本令牌的事业部范围内";

/// 用例里的业务日：前天（早已过了本班迟交护栏，后台更正放得进去；离今天够近，不涉及封账）。
fn business_day() -> NaiveDate {
    factory_now().date_naive() - Duration::days(2)
}

fn jpeg(seed: u32) -> PhotoBlob {
    PhotoBlob::from_bytes(&sample_jpeg(seed, None))
}

/// 一条早班提交：第 version 版，上班后 minutes 分钟收到；`plate_seed` 给了就带铭牌照；
/// `fault_seed` 给了就把第一个点检项判异常并带一张故障照，`first_abnormal` 为真而不带照片时该项仍判异常（沿用上一版的故障照）。
struct Draft<'a> {
    device: &'a Device,
    uuid: &'a str,
    version: i64,
    minutes: i64,
    plate_seed: Option<u32>,
    first_abnormal: bool,
    fault_seed: Option<u32>,
}

fn import_draft(fx: &PgFixture, draft: Draft<'_>) -> i64 {
    let day = business_day();
    let first = pg_first_item_name(fx, draft.device);
    let abnormal: Vec<&str> = if draft.first_abnormal { vec![first.as_str()] } else { Vec::new() };
    let received = shift_times(day, Shift::Early).starts_at + Duration::minutes(draft.minutes);
    let mut record = pg_submission(fx, draft.device, draft.uuid, day, Shift::Early, received, &abnormal);
    if let Record::Submission { data, .. } = &mut record {
        data.version = draft.version;
        if draft.version > 1 {
            data.edit_reason = "补填".into();
        }
        data.plate_photo = draft.plate_seed.map(jpeg);
        if let Some(seed) = draft.fault_seed {
            data.results[0].fault_photos = vec![jpeg(seed)];
        }
    }
    let outcome = fx.import(&record);
    assert!(matches!(outcome, Outcome::Imported(..)), "{}：{outcome:?}", draft.uuid);
    fx.client().query_one("SELECT id FROM submissions WHERE submission_uuid=$1", &[&draft.uuid]).expect("已入账").get(0)
}

/// 当班（早班开始 20 分钟后）把设备调拨到另一个事业部，返回调拨后的档案。记录按点检那一刻设备归谁固化归属，
/// 所以调拨时刻要落在两版之间；后台入口只记此刻，调拨表又只许追加，这里直接落行。
fn transfer(fx: &PgFixture, device: &Device, to_division: &str, to_team: &str) -> Device {
    let at = moment_text(&(shift_times(business_day(), Shift::Early).starts_at + Duration::minutes(20)));
    let mut client = fx.client();
    client
        .execute(
            "INSERT INTO device_transfers(device_id, from_division, from_team, to_division, to_team, transferred_at, transferred_by, reason) VALUES ($1,$2,$3,$4,$5,$6,'测试','测试调拨')",
            &[&device.id, &device.division, &device.team, &to_division, &to_team, &at],
        )
        .expect("调拨");
    client.execute("UPDATE devices SET division=$1, team=$2 WHERE id=$3", &[&to_division, &to_team, &device.id]).expect("改归属");
    fx.device(&device.code)
}

/// 记录固化的事业部。
fn division_of(fx: &PgFixture, submission_id: i64) -> String {
    fx.client().query_one("SELECT division FROM submissions WHERE id=$1", &[&submission_id]).expect("记录").get(0)
}

/// 记录的铭牌照名。
fn plate_of(fx: &PgFixture, submission_id: i64) -> String {
    fx.client().query_one("SELECT plate_file FROM submissions WHERE id=$1", &[&submission_id]).expect("记录").get::<_, Option<String>>(0).expect("有铭牌照")
}

/// 记录第一个点检项的故障照名（恰好一张）。
fn fault_of(fx: &PgFixture, submission_id: i64) -> String {
    let text: String =
        fx.client().query_one("SELECT fault_files FROM submission_items WHERE submission_id=$1 ORDER BY id LIMIT 1", &[&submission_id]).expect("第一项").get(0);
    let mut names: Vec<String> = serde_json::from_str(&text).expect("故障照清单是 JSON 数组");
    assert_eq!(names.len(), 1, "第一项恰好一张故障照：{text}");
    names.remove(0)
}

/// 登记这张照片的记录编号。
fn registered_under(fx: &PgFixture, name: &str) -> i64 {
    fx.client().query_one("SELECT submission_id FROM photo_files WHERE name=$1", &[&name]).expect("照片已登记").get(0)
}

/// 签发一个带「点检记录」「照片链接」接口集的只读令牌；divisions 为 None 是全厂。返回（令牌编号, 令牌明文）。
fn issue_token(fx: &PgFixture, name: &str, divisions: Option<&[&str]>) -> (i64, String) {
    let divisions = divisions.map(|list| list.iter().map(|d| d.to_string()).collect::<Vec<_>>());
    let sets = ["records".to_string(), "photo_links".to_string()];
    write_tx(&mut fx.client(), "签发令牌", |tx| crate::api_tokens::pg::issue_token(tx, name, divisions.clone(), &sets, 30, "测试")).expect("签发")
}

/// 调一次只读接口（PostgreSQL 版入口），返回（状态码, 应答体字节）。每次调用各用一个限流器，不让每分钟上限挡住用例。
fn api_get(fx: &PgFixture, target: &str, token: Option<&str>) -> (u16, Vec<u8>) {
    let (path, raw_query) = target.split_once('?').unwrap_or((target, ""));
    let query = raw_query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (key.to_string(), value.to_string())
        })
        .collect();
    let request = ApiRequest {
        method: "GET".into(),
        path: path.into(),
        raw_query: raw_query.into(),
        query,
        authorization: token.map(|t| format!("Bearer {t}")),
        remote_addr: "127.0.0.1".into(),
    };
    let response = crate::api::pg::handle(&fx.config, &RateLimiter::default(), &fx.db, request);
    let status = response.status().as_u16();
    let runtime = tokio::runtime::Builder::new_current_thread().build().expect("读应答体用的运行时");
    (status, runtime.block_on(axum::body::to_bytes(response.into_body(), usize::MAX)).expect("应答体").to_vec())
}

/// 给某个令牌签一条照片链接（与接口明细里给出的链接同一算法；用来替「看不到明细、拿不到链接」的令牌造一条签名有效的链接，
/// 这样测到的是范围核对，而不是签名校验）。
fn signed_photo_link(fx: &PgFixture, token_id: i64, name: &str) -> String {
    let secret = crate::api_tokens::link_secret(&fx.config).expect("链接密钥");
    let expires = chrono::Utc::now().timestamp() + crate::api_tokens::photo_link_seconds();
    let signature = crate::api_tokens::sign_photo_link(&secret, token_id, name, expires);
    format!("/api/v1/photos/{name}?t={token_id}&e={expires}&s={signature}")
}

/// 接口明细里给出的（铭牌照链接, 第一项故障照链接）。
fn detail_links(fx: &PgFixture, submission_id: i64, token: &str) -> (String, String) {
    let (status, body) = api_get(fx, &format!("/api/v1/submissions/{submission_id}"), Some(token));
    assert_eq!(status, 200, "取明细：{}", String::from_utf8_lossy(&body));
    let value: Value = serde_json::from_slice(&body).expect("JSON");
    let plate = value["data"]["photos"]["plate_link"]["path"].as_str().expect("有铭牌照链接").to_string();
    let fault = value["data"]["items"][0]["fault_photo_link"]["path"].as_str().expect("第一项有故障照链接").to_string();
    (plate, fault)
}

/// 应答体里与本次调用无关的部分（去掉每次调用都不同的请求编号、服务器时刻等，只留 error）。
fn error_of(body: &[u8]) -> Value {
    let value: Value = serde_json::from_slice(body).expect("JSON 应答");
    value["error"].clone()
}

/// 改动前的归属核对写法，原样留作标尺（工单 #70① 之前 `api::pg::photo` 里的那条语句）：
/// 全表找「铭牌照是它、或任一点检项的故障照清单里有它」且事业部在范围内的记录。
fn referenced_within_scope_old(db: &mut impl GenericClient, name: &str, scope: &Scope) -> bool {
    let mut args = SqlArgs::new();
    let (plate, fault) = (args.push(name.to_string()), args.push(format!("%\"{name}\"%")));
    let clause = scope.pg_filter("s.division", &mut args);
    let owner = db
        .query_opt(
            &format!("SELECT s.id FROM submissions s WHERE (s.plate_file={plate} OR s.id IN (SELECT submission_id FROM submission_items WHERE fault_files LIKE {fault})){clause} LIMIT 1"),
            &args.as_params(),
        )
        .expect("旧写法查询");
    // 旧写法先查照片登记表，没登记的直接「不存在」
    let registered = db.query_opt("SELECT 1 FROM photo_files WHERE name=$1", &[&name]).expect("查登记").is_some();
    registered && owner.is_some()
}

fn scope_of(divisions: Option<&[&str]>) -> Scope {
    Scope { divisions: divisions.map(|list| list.iter().map(|d| d.to_string()).collect()) }
}

// ---------------------------------------------------------------------------------------------
// ①：只读接口开照片的归属核对
// ---------------------------------------------------------------------------------------------

/// 调拨当日 + 沿用上一版照片：第 1 版在调出事业部名下入账并带铭牌照、故障照；设备当班调拨；第 2 版在调入事业部名下入账，
/// 没重拍、沿用第 1 版的两张照片。照片登记在第 1 版名下，第 2 版只是引用。
/// 只读接口：两个事业部的令牌各自从看得到的那一版拿到链接、都开得了（改动前即如此，本单不许变）；
/// 不相干事业部的令牌拿着签名有效的链接也开不了，应答与「照片不存在」逐字相同。
#[test]
fn t70_1_调拨当日后一版沿用前一版照片_两边事业部的令牌与设备员都开得了_不相干的回不存在或不在范围内() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    assert_eq!(device.division, DIVISION_PRECISION);
    let first = import_draft(&fx, Draft { device: &device, uuid: "70010000000000000000000000000001", version: 1, minutes: 10, plate_seed: Some(11), first_abnormal: true, fault_seed: Some(12) });
    let moved = transfer(&fx, &device, DIVISION_ASSEMBLY, "丙班组");
    let second = import_draft(&fx, Draft { device: &moved, uuid: "70010000000000000000000000000002", version: 2, minutes: 40, plate_seed: None, first_abnormal: true, fault_seed: None });
    // 对照用：另一台没调拨过的设备（一直在调出事业部），它的照片与调入事业部无关
    let stayed_device = fx.device("101-02");
    let stayed = import_draft(&fx, Draft { device: &stayed_device, uuid: "70010000000000000000000000000003", version: 1, minutes: 10, plate_seed: Some(13), first_abnormal: false, fault_seed: None });
    fx.run_worker(); // 照片车道跑完，压缩副本就位

    // 前提：两版固化的事业部不同；后一版沿用前一版的铭牌照与故障照；两张照片都登记在前一版名下
    assert_eq!((division_of(&fx, first).as_str(), division_of(&fx, second).as_str()), (DIVISION_PRECISION, DIVISION_ASSEMBLY));
    let (plate, fault) = (plate_of(&fx, first), fault_of(&fx, first));
    assert_eq!((plate_of(&fx, second), fault_of(&fx, second)), (plate.clone(), fault.clone()), "后一版沿用前一版的照片");
    assert_eq!((registered_under(&fx, &plate), registered_under(&fx, &fault)), (first, first), "照片登记在前一版名下");

    let (_, precision) = issue_token(&fx, "精密加工对接", Some(&[DIVISION_PRECISION]));
    let (_, assembly) = issue_token(&fx, "重型装配对接", Some(&[DIVISION_ASSEMBLY]));
    let (_, whole) = issue_token(&fx, "全厂对接", None);
    let (unrelated_id, unrelated) = issue_token(&fx, "总装对接", Some(&[DIVISION_UNRELATED]));

    // 调出事业部的令牌看得到第 1 版，调入事业部的令牌看得到第 2 版；各自拿到的链接都能取到同一份压缩副本
    let (plate_via_first, fault_via_first) = detail_links(&fx, first, &precision);
    let (plate_via_second, fault_via_second) = detail_links(&fx, second, &assembly);
    let (status, plate_bytes) = api_get(&fx, &plate_via_first, None);
    assert_eq!(status, 200, "调出事业部开铭牌照：{}", String::from_utf8_lossy(&plate_bytes));
    assert!(plate_bytes.starts_with(&[0xFF, 0xD8]), "给的是 JPEG 压缩副本");
    assert_eq!(api_get(&fx, &plate_via_second, None), (200, plate_bytes.clone()), "调入事业部凭第 2 版的链接开同一张铭牌照");
    let (status, fault_bytes) = api_get(&fx, &fault_via_first, None);
    assert_eq!(status, 200, "调出事业部开故障照");
    assert_eq!(api_get(&fx, &fault_via_second, None), (200, fault_bytes.clone()), "调入事业部凭第 2 版的链接开同一张故障照");
    let (plate_whole, fault_whole) = detail_links(&fx, second, &whole);
    assert_eq!((api_get(&fx, &plate_whole, None).0, api_get(&fx, &fault_whole, None).0), (200, 200), "全厂令牌");
    // 两边互相看不到对方那一版的明细（记录按固化事业部过滤，本单没动）
    assert_eq!(api_get(&fx, &format!("/api/v1/submissions/{second}"), Some(&precision)).0, 404);
    assert_eq!(api_get(&fx, &format!("/api/v1/submissions/{first}"), Some(&assembly)).0, 404);

    // 不相干事业部的令牌：明细看不到（拿不到链接）；就算拿着签名有效的链接，照片也回「不存在或不在范围内」，
    // 状态码与应答内容同「照片根本不存在」逐字相同
    assert_eq!(api_get(&fx, &format!("/api/v1/submissions/{first}"), Some(&unrelated)).0, 404);
    let missing = signed_photo_link(&fx, unrelated_id, "ffffffffffffffffffffffffffffffff.jpg");
    let (missing_status, missing_body) = api_get(&fx, &missing, None);
    assert_eq!(missing_status, 404);
    assert_eq!(error_of(&missing_body), serde_json::json!({"code": "not_found", "message": PHOTO_NOT_FOUND_MESSAGE}));
    for name in [&plate, &fault] {
        let (status, body) = api_get(&fx, &signed_photo_link(&fx, unrelated_id, name), None);
        assert_eq!(status, 404, "{name}");
        assert_eq!(error_of(&body), error_of(&missing_body), "越权与不存在的应答相同");
    }

    // 网页端看图同一口径（项目方 2026-12-24 定：网页向只读接口看齐）：引用这张照片的任一条记录在来人范围内就看得到。
    // 调入事业部的设备员看得到第 2 版记录，也就看得到它沿用的铭牌照与故障照（此前只认登记照片的第 1 版，点开是 404）；
    // 调出事业部的设备员照旧看得到；与这台设备无关的照片（另一台没调拨过的设备的）调入事业部的设备员仍然看不到。
    for name in [&plate, &fault] {
        assert_eq!(pg_get_full(&fx, Some("staff_jj"), &format!("/photos/{name}")).0, StatusCode::OK, "调出事业部设备员：{name}");
        assert_eq!(pg_get_full(&fx, Some("staff_zp"), &format!("/photos/{name}")).0, StatusCode::OK, "调入事业部设备员：{name}");
        assert_eq!(pg_get_full(&fx, Some("dept_lead"), &format!("/photos/{name}")).0, StatusCode::OK, "设备部门：{name}");
    }
    let stayed_plate = plate_of(&fx, stayed);
    assert_eq!(pg_get_full(&fx, Some("staff_jj"), &format!("/photos/{stayed_plate}")).0, StatusCode::OK, "本事业部设备的照片");
    assert_eq!(pg_get_full(&fx, Some("staff_zp"), &format!("/photos/{stayed_plate}")).0, StatusCode::NOT_FOUND, "别的事业部没调拨过的设备的照片仍看不到");
}

/// 新旧写法对拍：同一份库里把各种「照片挂在哪条记录上」的情形都造出来，逐张照片、逐种令牌范围比较
/// 改动前的整表查找（[`referenced_within_scope_old`]）与现行写法，结论必须完全相同。
/// 情形：同事业部内沿用上一版（铭牌照、故障照）；调拨当日沿用（两版事业部不同）；改单版先到、首版后到的回补（#27⑤）；
/// 调拨后的后台更正（更正版照抄底版的照片与固化事业部）；另一个事业部设备的照片；没登记的照片名。
#[test]
fn t70_1_照片归属新旧写法对拍_逐张照片逐种范围结论相同() {
    let Some(fx) = pg_fixture() else { return };
    // 甲：同事业部内两版，后一版沿用
    let a = fx.device("101-01");
    let a1 = import_draft(&fx, Draft { device: &a, uuid: "70020000000000000000000000000001", version: 1, minutes: 10, plate_seed: Some(21), first_abnormal: true, fault_seed: Some(22) });
    import_draft(&fx, Draft { device: &a, uuid: "70020000000000000000000000000002", version: 2, minutes: 30, plate_seed: None, first_abnormal: true, fault_seed: None });
    // 乙：调拨当日，两版事业部不同，后一版沿用
    let b = fx.device("101-02");
    let b1 = import_draft(&fx, Draft { device: &b, uuid: "70020000000000000000000000000003", version: 1, minutes: 10, plate_seed: Some(23), first_abnormal: true, fault_seed: Some(24) });
    let b_moved = transfer(&fx, &b, DIVISION_ASSEMBLY, "丙班组");
    let b2 = import_draft(&fx, Draft { device: &b_moved, uuid: "70020000000000000000000000000004", version: 2, minutes: 30, plate_seed: None, first_abnormal: true, fault_seed: None });
    // 丙：改单版（第 2 版）先到、没有铭牌照；首版后到，铭牌照回补给先到的那一版
    let c = fx.device("101-03");
    let c2 = import_draft(&fx, Draft { device: &c, uuid: "70020000000000000000000000000006", version: 2, minutes: 30, plate_seed: None, first_abnormal: false, fault_seed: None });
    let c1 = import_draft(&fx, Draft { device: &c, uuid: "70020000000000000000000000000005", version: 1, minutes: 10, plate_seed: Some(25), first_abnormal: false, fault_seed: None });
    assert_eq!(plate_of(&fx, c2), plate_of(&fx, c1), "首版晚到，铭牌照回补给先到的改单版");
    // 丁：另一个事业部的设备，带铭牌照与故障照；随后调拨到精密加工，再做一次后台更正（更正版照抄底版的照片与固化事业部）
    let d = fx.device("201-01");
    let d1 = import_draft(&fx, Draft { device: &d, uuid: "70020000000000000000000000000007", version: 1, minutes: 10, plate_seed: Some(26), first_abnormal: true, fault_seed: Some(27) });
    transfer(&fx, &d, DIVISION_PRECISION, "甲班组");
    let d_note_item: i64 = fx.client().query_one("SELECT item_id FROM submission_items WHERE submission_id=$1 ORDER BY id LIMIT 1", &[&d1]).expect("第一项").get(0);
    let mut wanted = BTreeMap::new();
    wanted.insert(d_note_item, ItemInput { status: Status::Abnormal, value: String::new(), note: "更正备注".into() });
    let d_corrected =
        write_tx(&mut fx.client(), "后台更正", |tx| crate::corrections::pg::correct_record(tx, d1, &wanted, "补备注", "测试更正人", &factory_now())).expect("后台更正");
    assert_eq!((plate_of(&fx, d_corrected), fault_of(&fx, d_corrected)), (plate_of(&fx, d1), fault_of(&fx, d1)), "更正版沿用底版照片");
    assert_eq!(division_of(&fx, d_corrected), DIVISION_ASSEMBLY, "更正版照抄底版固化的事业部，不随调拨变");

    let mut names: Vec<String> = fx.client().query("SELECT name FROM photo_files ORDER BY name", &[]).expect("照片").iter().map(|row| row.get(0)).collect();
    assert_eq!(names.len(), 7, "甲 2 张、乙 2 张、丙 1 张、丁 2 张");
    names.push("ffffffffffffffffffffffffffffffff.jpg".into()); // 没登记的
    let scopes: [Option<&[&str]>; 6] = [
        None,
        Some(&[DIVISION_PRECISION]),
        Some(&[DIVISION_ASSEMBLY]),
        Some(&[DIVISION_PRECISION, DIVISION_ASSEMBLY]),
        Some(&[DIVISION_UNRELATED]),
        Some(&[]),
    ];
    let mut client = fx.client();
    let mut verdicts: BTreeMap<(String, String), bool> = BTreeMap::new();
    for name in &names {
        for divisions in scopes {
            let scope = scope_of(divisions);
            let old = referenced_within_scope_old(&mut client, name, &scope);
            let new = crate::photos::pg::referenced_within_scope(&mut client, name, &scope).expect("现行写法");
            assert_eq!(new, old, "照片 {name}、范围 {divisions:?}：现行写法与改动前不同");
            verdicts.insert((name.clone(), format!("{divisions:?}")), new);
        }
    }
    // 对拍不是空转：结论里真假都有，而且覆盖到了「登记它的记录不在范围内、引用它的另一版在范围内」这种情形
    assert!(verdicts.values().any(|v| *v) && verdicts.values().any(|v| !*v));
    let (b_plate, assembly) = (plate_of(&fx, b1), format!("{:?}", Some([DIVISION_ASSEMBLY])));
    assert_eq!((division_of(&fx, b1).as_str(), division_of(&fx, b2).as_str()), (DIVISION_PRECISION, DIVISION_ASSEMBLY));
    assert_eq!(registered_under(&fx, &b_plate), b1);
    assert!(verdicts[&(b_plate, assembly.clone())], "乙的铭牌照登记在精密加工那一版名下，重型装配凭沿用它的第 2 版仍在范围内");
    assert!(!verdicts[&(plate_of(&fx, a1), assembly)], "甲的照片与重型装配无关");
    assert!(!verdicts[&("ffffffffffffffffffffffffffffffff.jpg".to_string(), "None".to_string())], "没登记的照片对全厂令牌也是不存在");
}

/// 归属核对的查询不再有只能整表扫的写法：关掉顺序扫描（只要有索引可走，规划器就不选整表扫）之后看执行计划，
/// 现行写法里没有顺序扫描；改动前的写法（标尺）即便关掉顺序扫描，点检项表仍只能整表扫（`LIKE '%…%'` 用不上任何索引）。
/// 小库上规划器本来就爱选顺序扫描，所以不看默认计划，只看「有没有索引路径」。
#[test]
fn t70_1_照片归属查询有索引可走_不再整表扫点检项() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let first = import_draft(&fx, Draft { device: &device, uuid: "70030000000000000000000000000001", version: 1, minutes: 10, plate_seed: Some(31), first_abnormal: true, fault_seed: Some(32) });
    let name = fault_of(&fx, first);
    let scope = scope_of(Some(&[DIVISION_PRECISION]));
    let mut client = fx.client();
    let mut tx = client.transaction().expect("事务");
    tx.batch_execute("SET LOCAL enable_seqscan = off").expect("关顺序扫描");
    let plan_of = |tx: &mut postgres::Transaction<'_>, sql: &str, args: &SqlArgs| -> String {
        tx.query(&format!("EXPLAIN {sql}"), &args.as_params()).expect("执行计划").iter().map(|row| row.get::<_, String>(0)).collect::<Vec<_>>().join("\n")
    };
    let (sql, args) = crate::photos::pg::referenced_within_scope_query(&name, &scope);
    let plan = plan_of(&mut tx, &sql, &args);
    assert!(!plan.contains("Seq Scan"), "现行写法不该有顺序扫描：\n{plan}");
    for index in ["photo_files_pkey", "idx_items_submission_item"] {
        assert!(plan.contains(index), "现行写法应走 {index}：\n{plan}");
    }
    // 不关顺序扫描、几乎是空表：最容易被规划成「整表扫一遍点检项再对」的时候，也只有逐版取本版点检项这一种走法
    tx.batch_execute("SET LOCAL enable_seqscan = on").expect("恢复顺序扫描");
    let free_plan = plan_of(&mut tx, &sql, &args);
    assert!(!free_plan.contains("hashed SubPlan"), "点检项不能先整表扫出来：\n{free_plan}");
    tx.batch_execute("SET LOCAL enable_seqscan = off").expect("关顺序扫描");
    // 标尺：改动前的语句
    let mut old_args = SqlArgs::new();
    let (plate, fault) = (old_args.push(name.clone()), old_args.push(format!("%\"{name}\"%")));
    let clause = scope.pg_filter("s.division", &mut old_args);
    let old_sql = format!(
        "SELECT s.id FROM submissions s WHERE (s.plate_file={plate} OR s.id IN (SELECT submission_id FROM submission_items WHERE fault_files LIKE {fault})){clause} LIMIT 1"
    );
    let old_plan = plan_of(&mut tx, &old_sql, &old_args);
    assert!(old_plan.contains("Seq Scan on submission_items"), "改动前的写法只能整表扫点检项：\n{old_plan}");
}

// ---------------------------------------------------------------------------------------------
// 规模实测（手动运行）
// ---------------------------------------------------------------------------------------------

fn env_number(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// 每项量几遍取中位数。
const MEASURE_ROUNDS: usize = 9;

/// 跑 [`MEASURE_ROUNDS`] 遍，返回（中位数, 最后一遍的结果）。
fn median_of<T>(mut work: impl FnMut() -> T) -> (std::time::Duration, T) {
    let mut samples = Vec::with_capacity(MEASURE_ROUNDS);
    let mut last = None;
    for _ in 0..MEASURE_ROUNDS {
        let started = std::time::Instant::now();
        last = Some(work());
        samples.push(started.elapsed());
    }
    samples.sort_unstable();
    (samples[samples.len() / 2], last.expect("至少一遍"))
}

fn ms(duration: std::time::Duration) -> String {
    format!("{:.2} ms", duration.as_secs_f64() * 1000.0)
}

/// 执行计划（实际执行）里的要点：执行耗时、读了多少页、用了哪种扫描。
fn explain_analyze(db: &mut impl GenericClient, sql: &str, params: &[&(dyn postgres::types::ToSql + Sync)]) -> String {
    let lines: Vec<String> = db.query(&format!("EXPLAIN (ANALYZE, BUFFERS) {sql}"), params).expect("执行计划").iter().map(|row| row.get(0)).collect();
    let pages: i64 = lines
        .iter()
        .find(|line| line.trim_start().starts_with("Buffers:"))
        .map(|line| {
            line.split_whitespace()
                .filter_map(|word| word.strip_prefix("hit=").or_else(|| word.strip_prefix("read=")))
                .filter_map(|n| n.parse::<i64>().ok())
                .sum()
        })
        .unwrap_or(0);
    let time = lines.iter().find(|line| line.starts_with("Execution Time")).cloned().unwrap_or_default();
    let scans: Vec<&str> = lines
        .iter()
        .filter(|line| line.contains("Scan"))
        .map(|line| line.trim().trim_start_matches("->").trim().split("  (").next().unwrap_or_default())
        .collect();
    format!("{time}；读 {pages} 页；{}", scans.join(" / "))
}

/// 规模实测：种子库上造虚构的规模数据（[`crate::tests_scale`]，造完自带 ANALYZE）→ 逐项量。
/// 默认 300 台 × 1095 天（三年，与立单时的量法同档）；EI_T70_DEVICES / EI_T70_DAYS 可调。只打印数字，不设门槛。
#[test]
#[ignore = "规模实测，手动运行（release）：cargo test --release -p ei-main t70_规模实测 -- --ignored --nocapture"]
fn t70_规模实测_照片归属_配置拼装_漏检冻结_其余逐条查询() {
    use std::time::Instant;
    let Some(fx) = crate::tests_pgweb::pg_fixture() else { return };
    let (devices, days) = (env_number("EI_T70_DEVICES", 300), env_number("EI_T70_DAYS", 1095));
    let started = Instant::now();
    crate::tests_scale::build_scale_data(&fx, devices, days, 2000);
    println!("[造数] {:.1} 秒", started.elapsed().as_secs_f64());
    let test_db = &fx.test_db;
    let mut client = test_db.app_client();
    let now = factory_now();
    let count = |client: &mut postgres::Client, table: &str| -> i64 { client.query_one(&format!("SELECT COUNT(*) FROM {table}"), &[]).expect("计数").get(0) };
    let size = |client: &mut postgres::Client, table: &str| -> String {
        client.query_one("SELECT pg_size_pretty(pg_table_size($1::text::regclass))", &[&table]).expect("表大小").get(0)
    };
    println!(
        "[规模] 设备 {} 台；点检记录 {} 条（{}）；点检项 {} 条（{}）；照片登记 {} 条；异常事件 {} 条",
        count(&mut client, "devices"),
        count(&mut client, "submissions"),
        size(&mut client, "submissions"),
        count(&mut client, "submission_items"),
        size(&mut client, "submission_items"),
        count(&mut client, "photo_files"),
        count(&mut client, "abnormal_events"),
    );

    // ---- ① 照片归属 ----
    println!("\n== ① 只读接口开一张照片：核对归属 ==");
    let scope = scope_of(Some(&[DIVISION_PRECISION]));
    for kind in [crate::photos::KIND_PLATE, crate::photos::KIND_FAULT] {
        let name: String = client
            .query_one("SELECT p.name FROM photo_files p JOIN submissions s ON s.id=p.submission_id WHERE p.kind=$1 AND s.division=$2 ORDER BY p.name DESC LIMIT 1", &[&kind, &DIVISION_PRECISION])
            .expect("挑一张照片")
            .get(0);
        let mut old_args = SqlArgs::new();
        let (plate, fault) = (old_args.push(name.clone()), old_args.push(format!("%\"{name}\"%")));
        let clause = scope.pg_filter("s.division", &mut old_args);
        let old_sql = format!(
            "SELECT s.id FROM submissions s WHERE (s.plate_file={plate} OR s.id IN (SELECT submission_id FROM submission_items WHERE fault_files LIKE {fault})){clause} LIMIT 1"
        );
        let (new_sql, new_args) = crate::photos::pg::referenced_within_scope_query(&name, &scope);
        println!("  [{kind}] 旧写法：{}", explain_analyze(&mut client, &old_sql, &old_args.as_params()));
        println!("  [{kind}] 现行写法：{}", explain_analyze(&mut client, &new_sql, &new_args.as_params()));
        let (old_time, old_verdict) = median_of(|| referenced_within_scope_old(&mut client, &name, &scope));
        let (new_time, new_verdict) = median_of(|| crate::photos::pg::referenced_within_scope(&mut client, &name, &scope).expect("现行写法"));
        assert_eq!((old_verdict, new_verdict), (true, true), "两种写法结论相同");
        println!("  [{kind}] 中位数：旧 {} → 新 {}", ms(old_time), ms(new_time));
    }

    // ---- ② 配置拼装 ----
    println!("\n== ② 配置比对：拼装一次 ==");
    // 规模造数把最近几天留空；补上最近两个班次全厂各一条当前版（虚构），最近班次那条查询才有东西可取
    {
        let mut migrator = test_db.migrator_client();
        for (index, (day, shift)) in crate::config_publish::pg::tests::recent_slots(&now).into_iter().enumerate() {
            let received = ei_core::calendar::moment_text(&(shift_times(day, shift).starts_at + Duration::minutes(5)).min(now));
            migrator
                .execute(
                    "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, imported_at, source, division) \
                     SELECT 't70-recent-' || $1::text || '-' || id, id, $2, $3, 1, 'current', '规模测量', $4, 'ontime', $4, '采集端', division FROM devices",
                    &[&(index as i64).to_string(), &day.to_string(), &shift.key(), &received],
                )
                .expect("最近班次的当前版");
        }
        migrator.batch_execute("ANALYZE submissions").expect("统计信息");
    }
    let ids: Vec<i64> = client.query("SELECT id FROM devices WHERE retired_at IS NULL ORDER BY id", &[]).expect("设备").iter().map(|row| row.get(0)).collect();
    let [_, (day, shift)] = crate::config_publish::pg::tests::recent_slots(&now);
    println!(
        "  最近班次查询·旧写法：{}",
        explain_analyze(
            &mut client,
            "SELECT device_id, version, received_at FROM submissions WHERE biz_date=$1 AND shift_key=$2 AND record_state='current' ORDER BY device_id, id",
            &[&day.to_string(), &shift.key()]
        )
    );
    println!("  最近班次查询·现行写法：{}", explain_analyze(&mut client, crate::config_publish::pg::RECENT_SHIFT_SQL, &[&ids, &day.to_string(), &shift.key()]));
    let (old_time, old_payload) = median_of(|| crate::config_publish::pg::tests::build_config_old(&mut client, &now).expect("旧写法"));
    let (new_time, new_payload) = median_of(|| crate::config_publish::pg::build_config(&mut client, &now).expect("现行写法"));
    assert_eq!(serde_json::to_vec(&new_payload).expect("JSON"), serde_json::to_vec(&old_payload).expect("JSON"), "规模数据上两种写法产出逐字节相同");
    assert!(new_payload.devices.iter().all(|d| d.recent_shifts.iter().any(|s| s.received_text.contains("第 1 版"))), "最近班次都取到了");
    println!("  拼装一次（{} 台）中位数：旧 {} → 新 {}", new_payload.devices.len(), ms(old_time), ms(new_time));

    // ---- ② 漏检冻结：一轮要多久 ----
    println!("\n== ② 漏检冻结：定时线程每轮 ==");
    // 规模造数克隆出来的设备没有应检班次，种子设备的应检班次又是今天才生效的（造数只把建档时间前推了）：
    // 不排班就没有漏检可判。照种子设备给每台补上，并把生效日、登记时刻都前推到建档那天，回看窗口里才有东西可判
    {
        let mut migrator = test_db.migrator_client();
        let planned = migrator
            .execute(
                "INSERT INTO device_shift_plans(device_id, effective_date, shift_plan, changed_by, changed_at, note) \
                 SELECT d.id, p.effective_date, p.shift_plan, p.changed_by, p.changed_at, p.note FROM devices d \
                 CROSS JOIN (SELECT * FROM device_shift_plans ORDER BY id LIMIT 1) p \
                 WHERE NOT EXISTS (SELECT 1 FROM device_shift_plans x WHERE x.device_id=d.id)",
                &[],
            )
            .expect("补应检班次");
        migrator
            .execute(
                "UPDATE device_shift_plans p SET effective_date=substr(d.created_at, 1, 10), changed_at=d.created_at FROM devices d WHERE d.id=p.device_id",
                &[],
            )
            .expect("应检班次前推到建档那天");
        migrator.batch_execute("ANALYZE device_shift_plans").expect("统计信息");
        println!("  （给 {planned} 台克隆设备补了应检班次）");
    }
    let started = Instant::now();
    let frozen = crate::workbench::pg::freeze_with_rejudge(&mut client, &now).expect("冻结");
    println!("  第一轮（把留空的几天判下来）：冻结 {frozen} 条，{}", ms(started.elapsed()));
    let (idle_time, idle_frozen) = median_of(|| crate::workbench::pg::freeze_with_rejudge(&mut client, &now).expect("冻结"));
    println!("  之后每轮（没有可冻结的）：冻结 {idle_frozen} 条，中位数 {}", ms(idle_time));
    let window_first = now.date_naive() - Duration::days(crate::ledger::FREEZE_LOOKBACK_DAYS);
    let window_rows: i64 = client.query_one("SELECT COUNT(*) FROM submissions WHERE biz_date >= $1", &[&window_first.to_string()]).expect("计数").get(0);
    let window_verdicts: i64 =
        client.query_one("SELECT COUNT(*) FROM missed_shift_verdicts WHERE biz_date >= $1", &[&window_first.to_string()]).expect("计数").get(0);
    println!("  回看窗口内：点检记录 {window_rows} 条、冻结结论 {window_verdicts} 条");

    // ---- ④ 其余逐条查询 ----
    println!("\n== ④ 其余逐条查询 ==");
    let whole = Scope::whole_factory();
    // 异常事件的期间免检班次数：网页导出是全部、接口一页最多 200 条
    let filter = crate::reporting::EventFilter::default();
    let (rows_time, rows) = median_of(|| crate::reporting::pg::event_rows(&mut client, &whole, &filter, &now, None).expect("事件清单"));
    let event_devices: std::collections::BTreeSet<i64> = rows.iter().map(|row| row.device_id).collect();
    let open = rows.iter().filter(|row| row.closed_at.is_none()).count();
    println!("  异常事件清单：{} 条（进行中 {open} 条，涉及 {} 台设备），取清单 {}", rows.len(), event_devices.len(), ms(rows_time));
    let started = Instant::now();
    let all_counts = crate::reporting::pg::event_exempt_shift_counts(&mut client, &rows, &now).expect("免检班次数");
    println!("  免检班次数·全部事件（网页导出）：{}", ms(started.elapsed()));
    for page_size in [50usize, 200] {
        let page: Vec<_> = rows.iter().take(page_size).cloned().collect();
        let page_devices: std::collections::BTreeSet<i64> = page.iter().map(|row| row.device_id).collect();
        let started = Instant::now();
        let counts = crate::reporting::pg::event_exempt_shift_counts(&mut client, &page, &now).expect("免检班次数");
        assert_eq!(counts[..], all_counts[..page.len()]);
        println!("  免检班次数·接口一页 {page_size} 条（{} 台设备）：{}", page_devices.len(), ms(started.elapsed()));
    }
    // 点检月汇总包：取数（上一个点检月）
    let month = crate::monthly_package::previous_inspection_month(now.date_naive());
    let started = Instant::now();
    let data = crate::monthly_package::pg::package_data(&mut client, &month, &now).expect("汇总包取数");
    println!("  点检月汇总包取数（{}，异常清单 {} 条、矩阵 {} 页）：{}", month.label(), data.events.len(), data.matrices.len(), ms(started.elapsed()));
    // 其中「逐事件各载一次判定数据」那一段单独量：照 package_data 里的写法逐条载一遍
    let by_id: std::collections::HashMap<i64, Device> = data.devices.iter().map(|device| (device.id, device.clone())).collect();
    let moment = |text: &str| ei_core::calendar::parse_moment(text).map(|moment| moment.date_naive());
    let span = |event: &crate::reporting::EventRow| moment(&event.opened_at).map(|first| (first, event.closed_at.as_deref().and_then(moment).unwrap_or(now.date_naive())));
    let started = Instant::now();
    for (event, exempt) in &data.events {
        if let (Some(device), Some((first, last))) = (by_id.get(&event.device_id), span(event)) {
            let ledger = crate::ledger::pg::load(&mut client, vec![device.clone()], first, last).expect("判定账");
            let counted = ei_core::calendar::days_between(first, last).into_iter().flat_map(|day| ei_core::calendar::SHIFTS_IN_ORDER.map(|shift| (day, shift)));
            assert_eq!(counted.filter(|(day, shift)| ledger.state(device, *day, *shift, &now).is_exempt()).count() as i64, *exempt);
        }
    }
    let longest_days = data.events.iter().filter_map(|(event, _)| span(event)).map(|(first, last)| (last - first).num_days()).max().unwrap_or(0);
    println!("    其中逐事件载判定数据（{} 条，最长的一条跨 {longest_days} 天）：{}", data.events.len(), ms(started.elapsed()));
    // 年度汇总
    let year = chrono::Datelike::year(&now.date_naive());
    let started = Instant::now();
    let divisions = crate::sheets::pg::summary_divisions(&mut client, &whole, year, &now).expect("年度汇总");
    let listed: usize = divisions.iter().map(|d| d.devices.len()).sum();
    println!("  年度汇总取数（{year} 年，{listed} 台）：{}", ms(started.elapsed()));
    let (status_time, _) = median_of(|| {
        for id in &ids {
            crate::devices::pg::status_on(&mut client, *id, now.date_naive()).expect("状态");
        }
    });
    println!("    其中逐台查状态（{} 台各一条）：{}", ids.len(), ms(status_time));
    // 标签 PDF：逐台取设备档案
    let (fetch_time, _) = median_of(|| {
        for id in &ids {
            crate::devices::pg::get_device(&mut client, *id).expect("设备");
        }
    });
    println!("  标签 PDF 逐台取设备档案（{} 台各一条）：{}", ids.len(), ms(fetch_time));
}
