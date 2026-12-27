//! 采集端配置包下发 PostgreSQL 版的用例：造一套覆盖七类内容的数据，生成的配置 JSON 与写明的期望逐字相同；
//! 多个执行者同时发布同一版只发一次（只写一份文件、只记一条）；内容变了再发、force 照发。
//! 工单 #77④：发布记录已提交、暂存文件还没归位进程就退出，下一轮认得出来并补发；被摆渡取走的不误判；几个执行者同时发现只补发一次。

use super::*;
use crate::pg::testing::TestDb;
use crate::tests_expect::Placeholders;
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_submission, settled_now};
use crate::{collector_settings, config_publish, devices};
use chrono::Duration;
use ei_core::calendar::{Shift, factory_now, shift_times};
use ei_core::contract::Record;
use ei_core::ferry_package::{Kind, PACKAGE_SUFFIX, open_package};
use std::sync::{Arc, Barrier};

/// 造齐七类内容（都经现行版的入口）：上一班 / 本班的收件（含同班改单第 2 版）、同一时刻开的两项异常、作废重发的令牌、
/// 停用设备（不下发、令牌进作废清单）、封存区间、改过的应检班次、事业部快捷标签、各事业部的补充上报开关。
/// 返回拼装配置的时刻：固定取「昨天 23:50」（[`settled_now`]），那时的本班是昨天中班、上一班是昨天早班；
/// 八台样例设备的建档时刻都前推 5 天（那天之前就在用，应检班次查得到）。
fn scenario(fx: &PgFixture) -> FactoryTime {
    let mut client = fx.client();
    let all: Vec<_> = devices::pg::all_devices(&mut client).expect("设备").iter().map(|d| fx.backdate(d, 5)).collect();
    let list: Vec<_> = all.iter().filter(|d| d.template_id.is_some()).take(4).cloned().collect();
    assert_eq!(list.len(), 4, "样例设备至少 4 台绑了模板");
    let now = settled_now();
    let day = now.date_naive();
    let [(previous_day, previous_shift), (current_day, current_shift)] = [(day, Shift::Early), (day, Shift::Mid)];
    assert_eq!(config_publish::recent_shift_slots(&now), [(previous_day, previous_shift), (current_day, current_shift)], "配置包带的最近两个班次");
    let items: Vec<String> = crate::templates_store::pg::current_items(&mut client, list[0].template_id.expect("模板"))
        .expect("项")
        .expect("有")
        .into_iter()
        .map(|i| i.name)
        .collect();
    // 设备 0：上一班两项同时异常（同一开始时刻的两条事件），本班仍异常（事件保持进行中）
    let previous_received = shift_times(previous_day, previous_shift).starts_at + Duration::minutes(20);
    fx.import(&pg_submission(fx, &list[0], "uuid-cfg-0001", previous_day, previous_shift, previous_received, &[&items[0], &items[1]]));
    let current_received = shift_times(current_day, current_shift).starts_at + Duration::minutes(1);
    fx.import(&pg_submission(fx, &list[0], "uuid-cfg-0002", current_day, current_shift, current_received, &[&items[0], &items[1]]));
    // 设备 1：上一班先交一版、同班改单交第 2 版（一项异常）
    fx.import(&pg_submission(fx, &list[1], "uuid-cfg-0003", previous_day, previous_shift, previous_received, &[]));
    let mut second = pg_submission(fx, &list[1], "uuid-cfg-0004", previous_day, previous_shift, previous_received + Duration::minutes(30), &[&items[2]]);
    if let Record::Submission { data, .. } = &mut second {
        data.version = 2;
        data.edit_reason = "改单".into();
    }
    fx.import(&second);
    // 设备 1 作废重发令牌；设备 2 停用（报废）；设备 3 封存一段、只检早班；设备 0 的事业部存快捷标签；两个事业部都开补充上报
    write_tx(&mut client, "场景主数据", |tx| {
        devices::pg::reissue_token(tx, list[1].id, "标签污损", "测试设备员")?;
        devices::pg::retire_device(tx, list[2].id, day, "报废", true, "测试设备员")?;
        devices::pg::set_status(tx, list[3].id, "封存", day - Duration::days(1), Some(day + Duration::days(3)), "检修", "测试")?;
        devices::pg::set_shift_plan(tx, list[3].id, "early", day - Duration::days(1), "测试", "只检早班")?;
        collector_settings::pg::save_division_tags(tx, &list[0].division, "漏油\n异响\n温度高", "测试设备员")?.expect("标签合规");
        for division in ["精密加工事业部", "重型装配事业部"] {
            collector_settings::pg::set_abnormal_report(tx, division, true, "试点开启", "测试管理员")?.expect("原因已填");
        }
        Ok(())
    })
    .expect("场景主数据");
    // 夹具建库时种子已经发过一版配置（登记着、文件在夹具自己的发件箱里）。这里的用例都从「还没发过配置」讲起、
    // 各用各的发件箱，先把那条登记清掉
    fx.exec("DELETE FROM config_publications");
    now
}

fn outbox_files(directory: &std::path::Path) -> (Vec<String>, Vec<String>) {
    let names: Vec<String> = std::fs::read_dir(directory)
        .map(|entries| entries.filter_map(|e| e.ok()).filter_map(|e| e.file_name().into_string().ok()).collect())
        .unwrap_or_default();
    let packages = names.iter().filter(|n| n.ends_with(PACKAGE_SUFFIX)).cloned().collect();
    let partial = names.iter().filter(|n| n.ends_with(PARTIAL_SUFFIX)).cloned().collect();
    (packages, partial)
}

/// [`scenario`] 应当拼出的配置包（按 JSON 写；`{D}` 是拼装那天，`{D-1}`、`{D+3}` 是前一天、后三天，
/// `{101-02 第1枚令牌}` 之类是那台设备先后发过的二维码令牌的摘要，`{101-02 作废时刻}` 是它的旧令牌作废的时刻）。逐类说明：
///   ① 模板：样例模板现行版与它的 11 个点检项（数值项的上下限按工程单位下发）；
///   ② 设备：停用的 101-03 不下发，其余七台按编号排；101-02 作废重发后下发的是第 2 枚令牌；
///      101-04 封存（起止日）且只检早班；201-02 种子里就是两班；
///   ③ 最近两个班次的收件情况：101-01 两班都收到第 1 版；101-02 上一班同班改单，报的是第 2 版和它的收妥钟点；
///   ④ 未关闭的异常项：101-01 同一时刻开的两项按点检项先后列；101-02 第 2 版报的那一项；
///   ⑤ 作废令牌清单：101-02 作废重发的旧令牌、101-03 停用时作废的两枚；
///   ⑥ 快捷标签只有存过的那个事业部；⑦ 补充上报开关按事业部下发（#35）；⑧ 每班工作时间（#68，业务规格 第 6 条：早 8、中 7.5、晚 8.5 小时）。
const EXPECTED_CONFIG: &str = r#"
{
  "generated_at": "{D}T23:50:00.000000+08:00",
  "templates": [
    {"id": 1, "name": "数控机床日常点检表（样例模板）", "version": 1, "items": [
      {"id": 1, "seq": 1, "part": "主轴系统", "name": "主轴运转声音", "standard": "运转平稳，无异常噪声、振动", "method": "听诊、目视", "fill_kind": "check", "range_low": null, "range_high": null, "low_inclusive": true, "high_inclusive": true, "range_unit": "", "required": false, "safety_critical": false},
      {"id": 2, "seq": 2, "part": "润滑系统", "name": "润滑油油位", "standard": "油位在油标上下刻度线之间", "method": "目视", "fill_kind": "check", "range_low": null, "range_high": null, "low_inclusive": true, "high_inclusive": true, "range_unit": "", "required": false, "safety_critical": false},
      {"id": 3, "seq": 3, "part": "润滑系统", "name": "导轨润滑油膜", "standard": "导轨面油膜均匀，无干摩擦痕迹", "method": "目视", "fill_kind": "check", "range_low": null, "range_high": null, "low_inclusive": true, "high_inclusive": true, "range_unit": "", "required": false, "safety_critical": false},
      {"id": 4, "seq": 4, "part": "液压系统", "name": "液压系统油压", "standard": "压力表读数稳定，无明显波动", "method": "仪表读取", "fill_kind": "numeric", "range_low": 0.4, "range_high": 0.6, "low_inclusive": true, "high_inclusive": true, "range_unit": "MPa", "required": false, "safety_critical": false},
      {"id": 5, "seq": 5, "part": "气动系统", "name": "气源处理压力", "standard": "三联件压力表读数在规定范围", "method": "仪表读取", "fill_kind": "numeric", "range_low": 0.5, "range_high": 0.7, "low_inclusive": true, "high_inclusive": true, "range_unit": "MPa", "required": false, "safety_critical": false},
      {"id": 6, "seq": 6, "part": "电气系统", "name": "电气柜内温度", "standard": "柜内通风良好，温度在规定范围", "method": "温度计", "fill_kind": "numeric", "range_low": 15.0, "range_high": 40.0, "low_inclusive": true, "high_inclusive": true, "range_unit": "℃", "required": false, "safety_critical": false},
      {"id": 7, "seq": 7, "part": "冷却系统", "name": "冷却液液位", "standard": "液位不低于下限刻度，冷却液无变质", "method": "目视", "fill_kind": "check", "range_low": null, "range_high": null, "low_inclusive": true, "high_inclusive": true, "range_unit": "", "required": false, "safety_critical": false},
      {"id": 8, "seq": 8, "part": "防护装置", "name": "防护门安全联锁", "standard": "开门即停机，联锁动作可靠", "method": "试动作", "fill_kind": "check", "range_low": null, "range_high": null, "low_inclusive": true, "high_inclusive": true, "range_unit": "", "required": false, "safety_critical": false},
      {"id": 9, "seq": 9, "part": "安全装置", "name": "急停按钮功能", "standard": "按下急停设备立即停止，复位正常", "method": "试动作", "fill_kind": "check", "range_low": null, "range_high": null, "low_inclusive": true, "high_inclusive": true, "range_unit": "", "required": false, "safety_critical": false},
      {"id": 10, "seq": 10, "part": "排屑系统", "name": "排屑器运转", "standard": "运转正常，无卡滞、异响", "method": "目视", "fill_kind": "check", "range_low": null, "range_high": null, "low_inclusive": true, "high_inclusive": true, "range_unit": "", "required": false, "safety_critical": false},
      {"id": 11, "seq": 11, "part": "紧固状态", "name": "地脚螺栓紧固", "standard": "地脚螺栓无松动，设备无异常晃动", "method": "目视、手感", "fill_kind": "check", "range_low": null, "range_high": null, "low_inclusive": true, "high_inclusive": true, "range_unit": "", "required": false, "safety_critical": false}
    ]}
  ],
  "devices": [
    {"device_id": 1, "code": "101-01", "name": "数控车床 CK6140", "division": "精密加工事业部", "team": "甲班组", "template_id": 1,
     "qr_token_hash": "{101-01 第1枚令牌}", "shift_plan_names": "晚班、早班、中班", "status": "在用", "status_since": "", "status_until": "",
     "recent_shifts": [
       {"biz_date": "{D}", "shift_key": "early", "received_text": "主系统已收到第 1 版（08:50）", "hint": ""},
       {"biz_date": "{D}", "shift_key": "mid", "received_text": "主系统已收到第 1 版（16:31）", "hint": ""}
     ],
     "open_abnormal_items": [
       {"item_id": 1, "item_name": "主轴运转声音", "opened_at": "{D}T08:50:00.000000+08:00"},
       {"item_id": 2, "item_name": "润滑油油位", "opened_at": "{D}T08:50:00.000000+08:00"}
     ]},
    {"device_id": 2, "code": "101-02", "name": "数控车床 CAK5085", "division": "精密加工事业部", "team": "甲班组", "template_id": 1,
     "qr_token_hash": "{101-02 第2枚令牌}", "shift_plan_names": "晚班、早班、中班", "status": "在用", "status_since": "", "status_until": "",
     "recent_shifts": [
       {"biz_date": "{D}", "shift_key": "early", "received_text": "主系统已收到第 2 版（09:20）", "hint": ""},
       {"biz_date": "{D}", "shift_key": "mid", "received_text": "主系统尚未收到", "hint": ""}
     ],
     "open_abnormal_items": [
       {"item_id": 3, "item_name": "导轨润滑油膜", "opened_at": "{D}T09:20:00.000000+08:00"}
     ]},
    {"device_id": 4, "code": "101-04", "name": "数控磨床 MK1332", "division": "精密加工事业部", "team": "乙班组", "template_id": 1,
     "qr_token_hash": "{101-04 第1枚令牌}", "shift_plan_names": "早班", "status": "封存", "status_since": "{D-1}", "status_until": "{D+3}",
     "recent_shifts": [
       {"biz_date": "{D}", "shift_key": "early", "received_text": "主系统尚未收到", "hint": ""},
       {"biz_date": "{D}", "shift_key": "mid", "received_text": "主系统尚未收到", "hint": ""}
     ],
     "open_abnormal_items": []},
    {"device_id": 5, "code": "201-01", "name": "数控车床 CK6150", "division": "重型装配事业部", "team": "丙班组", "template_id": 1,
     "qr_token_hash": "{201-01 第1枚令牌}", "shift_plan_names": "晚班、早班、中班", "status": "在用", "status_since": "", "status_until": "",
     "recent_shifts": [
       {"biz_date": "{D}", "shift_key": "early", "received_text": "主系统尚未收到", "hint": ""},
       {"biz_date": "{D}", "shift_key": "mid", "received_text": "主系统尚未收到", "hint": ""}
     ],
     "open_abnormal_items": []},
    {"device_id": 6, "code": "201-02", "name": "钻攻中心 T-500", "division": "重型装配事业部", "team": "丙班组", "template_id": 1,
     "qr_token_hash": "{201-02 第1枚令牌}", "shift_plan_names": "早班、中班", "status": "在用", "status_since": "", "status_until": "",
     "recent_shifts": [
       {"biz_date": "{D}", "shift_key": "early", "received_text": "主系统尚未收到", "hint": ""},
       {"biz_date": "{D}", "shift_key": "mid", "received_text": "主系统尚未收到", "hint": ""}
     ],
     "open_abnormal_items": []},
    {"device_id": 7, "code": "201-03", "name": "数控铣床 XK7136", "division": "重型装配事业部", "team": "丁班组", "template_id": 1,
     "qr_token_hash": "{201-03 第1枚令牌}", "shift_plan_names": "晚班、早班、中班", "status": "在用", "status_since": "", "status_until": "",
     "recent_shifts": [
       {"biz_date": "{D}", "shift_key": "early", "received_text": "主系统尚未收到", "hint": ""},
       {"biz_date": "{D}", "shift_key": "mid", "received_text": "主系统尚未收到", "hint": ""}
     ],
     "open_abnormal_items": []},
    {"device_id": 8, "code": "201-04", "name": "数控车床 CAK6140", "division": "重型装配事业部", "team": "丁班组", "template_id": 1,
     "qr_token_hash": "{201-04 第1枚令牌}", "shift_plan_names": "晚班、早班、中班", "status": "在用", "status_since": "", "status_until": "",
     "recent_shifts": [
       {"biz_date": "{D}", "shift_key": "early", "received_text": "主系统尚未收到", "hint": ""},
       {"biz_date": "{D}", "shift_key": "mid", "received_text": "主系统尚未收到", "hint": ""}
     ],
     "open_abnormal_items": []}
  ],
  "revoked_tokens": [
    {"token_hash": "{101-02 第1枚令牌}", "device_code": "101-02", "device_name": "数控车床 CAK5085", "kind": "reissued", "revoked_at": "{101-02 作废时刻}"},
    {"token_hash": "{101-03 第1枚令牌}", "device_code": "101-03", "device_name": "立式加工中心 VMC850", "kind": "retired", "revoked_at": "{101-03 作废时刻}"},
    {"token_hash": "{101-03 第2枚令牌}", "device_code": "101-03", "device_name": "立式加工中心 VMC850", "kind": "retired", "revoked_at": "{101-03 作废时刻}"}
  ],
  "fault_tags": [{"division": "精密加工事业部", "tags": ["漏油", "异响", "温度高"]}],
  "abnormal_report_enabled": [{"division": "精密加工事业部", "enabled": true}, {"division": "重型装配事业部", "enabled": true}],
  "shift_work_hours": {"early": 8.0, "mid": 7.5, "night": 8.5}
}
"#;

/// 业务规格 第 2 条（采集端配置下发）、#21、#35、#68；#74④ 起整份配置包逐字段与写在用例里的内容核对（见 [`EXPECTED_CONFIG`]）。
#[test]
fn 配置包七类内容_模板_设备_最近班次_未关闭异常_作废令牌_标签_开关逐字段与期望相符() {
    let Some(fx) = pg_fixture() else { return };
    let now = scenario(&fx);
    let mut client = fx.client();
    let actual = build_config(&mut client, &now).expect("拼装");
    // 令牌是随机发的，作废时刻是登记的此刻：期望值里用占位符，按库里登记的先后对上
    let mut expect = Placeholders::new(now.date_naive());
    for device in devices::pg::all_devices(&mut client).expect("设备") {
        let issued = client.query("SELECT token_hash, revoked_at FROM qr_token_history WHERE device_id=$1 ORDER BY id", &[&device.id]).expect("令牌");
        for (row, nth) in issued.iter().zip(1..) {
            expect = expect.with(&format!("{} 第{nth}枚令牌", device.code), row.get::<_, String>(0));
            if let Some(revoked_at) = row.get::<_, Option<String>>(1) {
                expect = expect.with(&format!("{} 作废时刻", device.code), revoked_at);
            }
        }
    }
    expect.assert_json("配置包", &actual, EXPECTED_CONFIG);
    let all = devices::pg::all_devices(&mut client).expect("设备");
    assert_eq!(actual.devices.len(), all.iter().filter(|d| d.retired_at.is_none()).count(), "停用设备不下发");
    assert!(actual.devices.iter().all(|d| actual.abnormal_report_enabled.enabled_for(&d.division)), "每台设备的事业部都开着补充上报");
}

#[test]
fn 多个执行者同时发布同一版_只发一次_只写一份文件_只记一条() {
    let Some(fx) = pg_fixture() else { return };
    let now = scenario(&fx);
    let outbox = tempfile::tempdir().expect("临时发件箱");
    let config = MainConfig { config_outbox: outbox.path().join("config-outbox"), ..fx.config.clone() };
    const THREADS: usize = 6;
    let barrier = Arc::new(Barrier::new(THREADS));
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let (barrier, config) = (barrier.clone(), config.clone());
            let mut client = fx.client();
            std::thread::spawn(move || {
                barrier.wait();
                publish_if_changed(&config, &mut client, &now, false).expect("发布")
            })
        })
        .collect();
    let published = handles.into_iter().map(|h| h.join().expect("线程")).filter(|p| *p).count();
    assert_eq!(published, 1, "同一版只有一个执行者真的发布");
    let mut client = fx.client();
    let records: i64 = client.query_one("SELECT COUNT(*) FROM config_publications", &[]).expect("计数").get(0);
    assert_eq!(records, 1, "只记一条发布记录");
    let (packages, partial) = outbox_files(&config.config_outbox);
    assert_eq!(packages.len(), 1, "只写一份配置包：{packages:?}");
    assert!(partial.is_empty(), "没轮到发布的暂存文件都删了：{partial:?}");
    // 记下的文件名就是发件箱里那一份；解开后就是这一版内容
    let filename: String = client.query_one("SELECT filename FROM config_publications", &[]).expect("文件名").get(0);
    assert_eq!(packages[0], filename);
    let data = std::fs::read(config.config_outbox.join(&filename)).expect("读包");
    let (_, value) = open_package(&filename, &data, &config.passphrase, &[Kind::Config]).expect("解包");
    let payload: ConfigPayload = serde_json::from_value(value).expect("配置包结构");
    assert_eq!(content_hash(&payload).expect("摘要"), last_published_hash(&mut client).expect("摘要").expect("有记录"));

    // 内容没变：不再发；force：照发
    assert!(!publish_if_changed(&config, &mut client, &now, false).expect("再发"));
    assert!(publish_if_changed(&config, &mut client, &now, true).expect("强制发"));
    // 内容变了（关掉补充上报开关）：两个执行者同时发，仍只发一次
    client.execute("UPDATE collector_division_switches SET enabled=0", &[]).expect("改开关");
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let (barrier, config) = (barrier.clone(), config.clone());
            let mut client = fx.client();
            std::thread::spawn(move || {
                barrier.wait();
                publish_if_changed(&config, &mut client, &now, false).expect("发布")
            })
        })
        .collect();
    assert_eq!(handles.into_iter().map(|h| h.join().expect("线程")).filter(|p| *p).count(), 1);
    let records: i64 = client.query_one("SELECT COUNT(*) FROM config_publications", &[]).expect("计数").get(0);
    assert_eq!(records, 3);
    let (packages, partial) = outbox_files(&config.config_outbox);
    assert_eq!((packages.len(), partial.len()), (3, 0));
}

/// #35（补充上报开关由全厂一个改成各事业部各一个）；#74④ 起「升级前发过的那一版」由用例按升级前的样子摆出来。
/// 守的规则：升级前发的那一版里 ⑦ 是全厂一个开关、也不带每班工作时间（#68）；升级后同样的数据 ⑦ 按事业部下发，
/// 内容摘要因此不同，照发一次（采集端收到后各事业部效果不变）；之后同一版不再发。
#[test]
fn 发布判断_升级前发过的旧版_升级后按事业部的开关是新内容照发一次_之后同一版不再发() {
    let Some(fx) = pg_fixture() else { return };
    let now = scenario(&fx);
    let outbox = tempfile::tempdir().expect("临时发件箱");
    let config = MainConfig { config_outbox: outbox.path().join("config-outbox"), ..fx.config.clone() };
    let mut client = fx.client();
    // 升级前按同一刻发过的那一版：同样的数据，⑦ 是全厂一个「开」、不带每班工作时间；配置包在发件箱里，发布记录登记着它的摘要
    let current = build_config(&mut client, &now).expect("拼装");
    let before_upgrade = ConfigPayload { abnormal_report_enabled: ConfigAbnormalReport::Whole(true), shift_work_hours: None, ..current.clone() };
    let (filename, data) = seal(&config, &before_upgrade).expect("封包");
    std::fs::create_dir_all(&config.config_outbox).expect("发件箱");
    std::fs::write(config.config_outbox.join(&filename), data).expect("放进发件箱");
    let published_hash = content_hash(&before_upgrade).expect("摘要");
    client
        .execute("INSERT INTO config_publications(content_hash, filename, published_at) VALUES ($1,$2,$3)", &[&published_hash, &filename, &moment_text(&now)])
        .expect("登记");
    assert_ne!(content_hash(&current).expect("摘要"), published_hash, "⑦ 由全厂一个布尔变成按事业部的清单，摘要变了");
    // 升级后第一次照发；之后同一版不再发
    assert!(publish_if_changed(&config, &mut client, &now, false).expect("升级后第一次"));
    assert!(!publish_if_changed(&config, &mut client, &now, false).expect("再判"));
    assert_eq!(outbox_files(&config.config_outbox).0.len(), 2);
}

#[test]
fn 登记发布串行_后到的等先到的提交后看到同一摘要_写入零行() {
    let Some(db) = TestDb::create() else { return };
    let mut first = db.app_client();
    let mut holder = first.transaction().expect("事务");
    assert!(claim_publication(&mut holder, "摘要-1", "a.pkg", false).expect("先到").is_some());
    // 先到的事务还没提交：后到的在发布锁上等着
    let mut second = db.app_client();
    let waiter = std::thread::spawn(move || write_tx(&mut second, "发布采集端配置包", |tx| claim_publication(tx, "摘要-1", "b.pkg", false)).expect("后到"));
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!waiter.is_finished(), "后到的应在锁上等");
    holder.commit().expect("提交");
    assert_eq!(waiter.join().expect("线程"), None, "同一摘要只记一条");
    let mut client = db.app_client();
    // 摘要不同照记；force 即使相同也记
    assert!(write_tx(&mut client, "发布", |tx| claim_publication(tx, "摘要-2", "c.pkg", false)).expect("新摘要").is_some());
    assert!(write_tx(&mut client, "发布", |tx| claim_publication(tx, "摘要-2", "d.pkg", true)).expect("强制").is_some());
    let files: Vec<String> = client.query("SELECT filename FROM config_publications ORDER BY id", &[]).expect("记录").iter().map(|r| r.get(0)).collect();
    assert_eq!(files, ["a.pkg", "c.pkg", "d.pkg"]);
}

/// 工单 #77④ 的现场：照 [`publish_if_changed`] 的前半段走到「发布记录已提交」为止——封包写在暂存名、发布记录已登记
/// （登记时刻 = 此刻往前 registered_seconds_ago 秒），暂存文件还没改名归位，进程就没了。返回（发件箱所在配置, 文件名）。
fn interrupted_before_placing(fx: &PgFixture, now: &FactoryTime, outbox: &std::path::Path, registered_seconds_ago: i64) -> (MainConfig, String) {
    let config = MainConfig { config_outbox: outbox.join("config-outbox"), ..fx.config.clone() };
    let mut client = fx.client();
    let payload = build_config(&mut client, now).expect("拼装");
    let (filename, data) = seal(&config, &payload).expect("封包");
    stage(&config.config_outbox, &filename, &data).expect("写暂存");
    let registered_at = moment_text(&(factory_now() - Duration::seconds(registered_seconds_ago)));
    client
        .execute(
            "INSERT INTO config_publications(content_hash, filename, published_at) VALUES ($1,$2,$3)",
            &[&content_hash(&payload).expect("摘要"), &filename, &registered_at],
        )
        .expect("登记");
    (config, filename)
}

#[test]
fn t77_4_发布记录已提交_文件还没归位进程就退出_下一轮撤回登记并重发() {
    let Some(fx) = pg_fixture() else { return };
    let now = scenario(&fx);
    let outbox = tempfile::tempdir().expect("临时发件箱");
    let (config, stranded) = interrupted_before_placing(&fx, &now, outbox.path(), 600);
    assert_eq!(outbox_files(&config.config_outbox), (Vec::new(), vec![format!("{stranded}{PARTIAL_SUFFIX}")]), "现场：只有暂存文件，摆渡看不到");

    // 重启后的下一轮：内容摘要与已登记的相同，但那一版其实没放进发件箱——必须发出来
    let mut client = fx.client();
    let published = publish_if_changed(&config, &mut client, &now, false).expect("比对重发");
    let (packages, partial) = outbox_files(&config.config_outbox);
    println!("下一轮：返回 {published}，发件箱正式文件 {packages:?}，暂存文件 {partial:?}");
    assert!(published, "这一版配置没发出去，下一轮要发");
    assert_eq!(packages.len(), 1, "发件箱里要有一份正式的配置包：{packages:?}");
    assert!(partial.is_empty(), "没发出去的旧暂存文件清掉：{partial:?}");
    // 没发出去的那条登记撤回，换成真正发出的这一份；解开就是现行内容
    let records: Vec<String> = client.query("SELECT filename FROM config_publications ORDER BY id", &[]).expect("记录").iter().map(|r| r.get(0)).collect();
    assert_eq!(records, packages, "发布记录只留真正放进发件箱的那一条");
    assert_ne!(packages[0], stranded);
    let data = std::fs::read(config.config_outbox.join(&packages[0])).expect("读包");
    let (_, value) = open_package(&packages[0], &data, &config.passphrase, &[Kind::Config]).expect("解包");
    let payload: ConfigPayload = serde_json::from_value(value).expect("配置包结构");
    assert_eq!(content_hash(&payload).expect("摘要"), last_published_hash(&mut client).expect("摘要").expect("有记录"));
    // 之后同一版不再发
    assert!(!publish_if_changed(&config, &mut client, &now, false).expect("再判"));
    assert_eq!(outbox_files(&config.config_outbox).0.len(), 1);
}

#[test]
fn t77_4_配置包被摆渡取走是正常情况_不当成没发出_不重发() {
    let Some(fx) = pg_fixture() else { return };
    let now = scenario(&fx);
    let outbox = tempfile::tempdir().expect("临时发件箱");
    let config = MainConfig { config_outbox: outbox.path().join("config-outbox"), ..fx.config.clone() };
    let mut client = fx.client();
    assert!(publish_if_changed(&config, &mut client, &now, false).expect("发布"));
    // 摆渡把配置包搬走并删掉源文件：发件箱空了
    for name in outbox_files(&config.config_outbox).0 {
        std::fs::remove_file(config.config_outbox.join(name)).expect("取走");
    }
    // 把登记时刻拨到很久以前，排除「刚登记不久」的宽限起作用
    client.execute("UPDATE config_publications SET published_at=$1", &[&moment_text(&(factory_now() - Duration::hours(3)))]).expect("拨时刻");
    assert!(!publish_if_changed(&config, &mut client, &now, false).expect("再判"), "文件被取走不是没发出");
    assert_eq!(outbox_files(&config.config_outbox), (Vec::new(), Vec::new()));
    assert_eq!(client.query_one("SELECT COUNT(*) FROM config_publications", &[]).expect("计数").get::<_, i64>(0), 1);
}

#[test]
fn t77_4_刚登记不久的发布可能正在归位_本轮不碰_过了宽限才撤回重发() {
    let Some(fx) = pg_fixture() else { return };
    let now = scenario(&fx);
    let outbox = tempfile::tempdir().expect("临时发件箱");
    // 另一个执行者 5 秒前刚登记、正要把暂存文件改名归位
    let (config, in_flight) = interrupted_before_placing(&fx, &now, outbox.path(), 5);
    let mut client = fx.client();
    assert!(!publish_if_changed(&config, &mut client, &now, false).expect("比对"), "宽限内不重发");
    assert_eq!(outbox_files(&config.config_outbox), (Vec::new(), vec![format!("{in_flight}{PARTIAL_SUFFIX}")]), "别人的暂存文件原样留着");
    assert_eq!(client.query_one("SELECT filename FROM config_publications", &[]).expect("记录").get::<_, String>(0), in_flight, "登记原样留着");
    // 过了宽限还卡在暂存名：登记它的进程已经不在了，撤回重发
    let overdue = moment_text(&(factory_now() - Duration::seconds(UNPLACED_GRACE_SECONDS + 5)));
    client.execute("UPDATE config_publications SET published_at=$1", &[&overdue]).expect("拨时刻");
    assert!(publish_if_changed(&config, &mut client, &now, false).expect("比对重发"));
    let (packages, partial) = outbox_files(&config.config_outbox);
    assert_eq!((packages.len(), partial.len()), (1, 0));
}

#[test]
fn t77_4_几个执行者同时发现上一版没放进发件箱_只重发一次() {
    let Some(fx) = pg_fixture() else { return };
    let now = scenario(&fx);
    let outbox = tempfile::tempdir().expect("临时发件箱");
    let (config, _) = interrupted_before_placing(&fx, &now, outbox.path(), 600);
    const THREADS: usize = 4;
    let barrier = Arc::new(Barrier::new(THREADS));
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let (barrier, config) = (barrier.clone(), config.clone());
            let mut client = fx.client();
            std::thread::spawn(move || {
                barrier.wait();
                publish_if_changed(&config, &mut client, &now, false).expect("发布")
            })
        })
        .collect();
    assert_eq!(handles.into_iter().map(|h| h.join().expect("线程")).filter(|p| *p).count(), 1, "只有一个执行者重发");
    let (packages, partial) = outbox_files(&config.config_outbox);
    assert_eq!((packages.len(), partial.len()), (1, 0), "只多出一份正式配置包，暂存文件都清了：{packages:?} {partial:?}");
    let mut client = fx.client();
    let records: Vec<String> = client.query("SELECT filename FROM config_publications ORDER BY id", &[]).expect("记录").iter().map(|r| r.get(0)).collect();
    assert_eq!(records, packages, "发布记录只留真正发出的那一条");
}

// ---------------------------------------------------------------------------------------------
// 工单 #70②：配置拼装一次取齐
// ---------------------------------------------------------------------------------------------

/// 改动前的拼装写法，原样留作标尺（工单 #70② 之前的 `build_config`：设备状态区间与应检班次逐台各查一次，
/// 最近班次按「业务日 + 班次」全表找）。只在对拍用例与规模实测（`tests_t70`）里用。
pub(crate) fn build_config_old(db: &mut impl GenericClient, now: &FactoryTime) -> anyhow::Result<ConfigPayload> {
    let today = now.date_naive();
    let template_rows: Vec<(i64, String, i64)> = db
        .query("SELECT id, name, current_version FROM templates WHERE current_version IS NOT NULL ORDER BY id", &[])?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
        .collect::<anyhow::Result<_>>()?;
    let mut templates = Vec::with_capacity(template_rows.len());
    for (id, name, version) in template_rows {
        let items = current_items(db, id)?.unwrap_or_default();
        templates.push(config_template(id, name, version, items));
    }
    // ④ 最近 1–2 个班次的当前版：每个班次一条查询取全厂，按设备号分（同一班同设备若有多条当前版取编号最小的一条）
    let slots = recent_shift_slots(now);
    let mut received: Vec<HashMap<i64, (i64, String)>> = Vec::with_capacity(slots.len());
    for (day, shift) in slots {
        let mut by_device = HashMap::new();
        for row in db.query(
            "SELECT device_id, version, received_at FROM submissions WHERE biz_date=$1 AND shift_key=$2 AND record_state='current' ORDER BY device_id, id",
            &[&day.to_string(), &shift.key()],
        )? {
            by_device.entry(row.try_get::<_, i64>(0)?).or_insert((row.try_get(1)?, row.try_get(2)?));
        }
        received.push(by_device);
    }
    // ⑤ 未关闭异常项：一条查询取全厂，按设备分；同一开始时刻按点检项、编号排
    let mut open_items: HashMap<i64, Vec<ConfigOpenItem>> = HashMap::new();
    for row in db.query(
        "SELECT device_id, item_id, item_name, opened_at FROM abnormal_events WHERE state='open' AND void_state<>'voided' \
         ORDER BY device_id, opened_at, item_id, id",
        &[],
    )? {
        open_items.entry(row.try_get(0)?).or_default().push(ConfigOpenItem {
            item_id: row.try_get(1)?,
            item_name: row.try_get(2)?,
            opened_at: row.try_get(3)?,
        });
    }
    let mut devices = Vec::new();
    for device in all_devices(db)?.into_iter().filter(|d| d.retired_at.is_none()) {
        let status_period = crate::devices::pg::current_status_period(db, device.id, today)?;
        let shift_plan = crate::devices::pg::shift_plan_on(db, device.id, today)?;
        let recent_shifts =
            slots.iter().zip(&received).map(|((day, shift), by_device)| recent_shift(*day, *shift, by_device.get(&device.id).cloned())).collect();
        let open = open_items.remove(&device.id).unwrap_or_default();
        devices.push(config_device(device, status_period, &shift_plan, recent_shifts, open));
    }
    let revoked_tokens = db
        .query(
            "SELECT h.token_hash, d.code, d.name, COALESCE(h.revoke_kind,'reissued'), h.revoked_at FROM qr_token_history h \
             JOIN devices d ON d.id=h.device_id WHERE h.revoked_at IS NOT NULL AND h.revoked_at >= $1 ORDER BY h.id",
            &[&revoked_cutoff(now)],
        )?
        .iter()
        .map(|row| {
            Ok(ConfigRevokedToken {
                token_hash: row.try_get(0)?,
                device_code: row.try_get(1)?,
                device_name: row.try_get(2)?,
                kind: row.try_get(3)?,
                revoked_at: row.try_get(4)?,
            })
        })
        .collect::<anyhow::Result<_>>()?;
    // ⑥⑦ 采集端设置（#21）；⑦ #35 起按事业部各一个，下发按事业部的开关表（没有行的事业部采集端按关）
    let fault_tags = all_fault_tags(db)?;
    let abnormal_report_enabled = ConfigAbnormalReport::ByDivision(abnormal_report_switches(db)?);
    // ⑧ #68：本点检月生效的每班工作时间；带上它就是告诉采集端「补填的工时这边收得下」
    let month = ei_core::calendar::inspection_month_of(today);
    let shift_work_hours = Some(crate::sheets::pg::hours_for(&crate::sheets::pg::shift_hours_rows(db)?, &month));
    Ok(ConfigPayload { generated_at: moment_text(now), templates, devices, revoked_tokens, fault_tags, abnormal_report_enabled, shift_work_hours })
}

/// 配置包里「最近 1–2 个班次」是哪两个（规模实测造数用）。
pub(crate) fn recent_slots(now: &FactoryTime) -> [(chrono::NaiveDate, ei_core::calendar::Shift); 2] {
    config_publish::recent_shift_slots(now)
}

/// 在 [`scenario`] 之上再往 PostgreSQL 里补几种逐台查询与一次取齐最容易算岔的情形（直接写库，全部虚构）：
///   - 状态区间：已过期的、还没开始的、两条都盖住今天的（取登记在后的）、没有止期的；
///   - 应检班次：同一生效日登记了两次（取登记在后的）、今后才生效的（不算）、一条都没登记过的设备（空）；
///   - 最近班次：同一班同一台设备有两条当前版（取编号小的）、已停用设备在本班也有记录（不下发，不影响别的设备）。
fn add_edge_cases(client: &mut postgres::Client, now: &FactoryTime) {
    let today = now.date_naive();
    let day = |offset: i64| (today + Duration::days(offset)).to_string();
    let ids: Vec<i64> = client.query("SELECT id FROM devices WHERE retired_at IS NULL ORDER BY id", &[]).expect("设备").iter().map(|row| row.get(0)).collect();
    assert!(ids.len() >= 6, "样例设备够用：{ids:?}");
    let retired: i64 = client.query_one("SELECT id FROM devices WHERE retired_at IS NOT NULL ORDER BY id LIMIT 1", &[]).expect("有停用设备").get(0);
    let mut period = |device: i64, status: &str, first: String, last: Option<String>| {
        client
            .execute(
                "INSERT INTO device_status_periods(device_id, status, first_day, last_day, planned_last_day, reason, set_by, set_at) VALUES ($1,$2,$3,$4,$4,'测试','测试',$5)",
                &[&device, &status, &first, &last, &now_text()],
            )
            .expect("状态区间");
    };
    period(ids[0], "闲置", day(-30), Some(day(-10))); // 已过期
    period(ids[0], "封存", day(5), Some(day(9))); // 还没开始
    period(ids[1], "闲置", day(-3), Some(day(3))); // 两条都盖住今天：
    period(ids[1], "停运", day(-1), Some(day(1))); //   取登记在后的这条
    period(ids[4], "封存", day(-2), None); // 没有止期
    let mut plan = |device: i64, effective: String, shift_plan: &str| {
        client
            .execute(
                "INSERT INTO device_shift_plans(device_id, effective_date, shift_plan, changed_by, changed_at, note) VALUES ($1,$2,$3,'测试',$4,'测试')",
                &[&device, &effective, &shift_plan, &now_text()],
            )
            .expect("应检班次");
    };
    plan(ids[0], day(-2), "early,mid"); // 同一生效日登记两次：
    plan(ids[0], day(-2), "mid"); //   取登记在后的这条
    plan(ids[1], day(2), "night"); // 今后才生效，不算
    client.execute("DELETE FROM device_shift_plans WHERE device_id=$1", &[&ids[5]]).expect("删掉一台的全部应检班次");
    // 最近班次：本班多一条当前版（同设备）、停用设备本班也有当前版
    let [_, (current_day, current_shift)] = config_publish::recent_shift_slots(now);
    let mut current_version = |device: i64, uuid: &str, version: i64| {
        client
            .execute(
                "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, imported_at, source, division) \
                 VALUES ($1,$2,$3,$4,$5,'current','测试签名',$6,'ontime',$6,'采集端','测试事业部')",
                &[&uuid, &device, &current_day.to_string(), &current_shift.key(), &version, &moment_text(now)],
            )
            .expect("当前版");
    };
    current_version(ids[3], "uuid-cfg-edge-0001", 7);
    current_version(ids[3], "uuid-cfg-edge-0002", 8);
    current_version(retired, "uuid-cfg-edge-0003", 9);
}

#[test]
fn t70_2_配置拼装新旧写法对拍_同一份库产出逐字节相同() {
    let Some(fx) = pg_fixture() else { return };
    let now = scenario(&fx);
    let mut migrator = fx.test_db.migrator_client();
    add_edge_cases(&mut migrator, &now);
    let mut client = fx.client();
    // 同一个只读快照里各拼一遍（与正式运行同一种事务）
    let mut snapshot = client.build_transaction().isolation_level(IsolationLevel::RepeatableRead).read_only(true).start().expect("快照");
    let old = build_config_old(&mut snapshot, &now).expect("旧写法");
    let new = build_config(&mut snapshot, &now).expect("现行写法");
    snapshot.commit().expect("收尾");
    assert_eq!(serde_json::to_vec(&new).expect("JSON"), serde_json::to_vec(&old).expect("JSON"), "配置内容逐字节相同");
    assert_eq!(content_hash(&new).expect("摘要"), content_hash(&old).expect("摘要"), "内容摘要相同：不会因为换写法多发一次配置包");
    // 封包前的白名单自检两种写法都过得去（封出来的包里有随机数，不逐字节比）
    seal(&fx.config, &new).expect("现行写法的内容封得成包");
    // 对拍不是空转：补进去的几种情形都真的反映在了配置里
    let device = |index: usize| -> &ei_core::contract::ConfigDevice {
        let ids: Vec<i64> = new.devices.iter().map(|d| d.device_id).collect();
        new.devices.iter().find(|d| d.device_id == ids[index]).expect("设备")
    };
    assert_eq!((device(0).status.as_str(), device(0).status_since.as_str()), ("在用", ""), "过期的、还没开始的区间都不算");
    assert_eq!(device(0).shift_plan_names, "中班", "同一生效日取登记在后的");
    assert_eq!(device(1).status, "停运", "两条都盖住今天取登记在后的");
    assert_eq!((device(4).status.as_str(), device(4).status_until.as_str()), ("封存", ""), "没有止期的区间");
    assert_eq!(device(5).shift_plan_names, "（无）", "一条应检班次都没登记过");
    assert!(device(3).recent_shifts.iter().any(|s| s.received_text.contains("第 7 版")), "同一班两条当前版取编号小的：{:?}", device(3).recent_shifts);
    assert!(new.devices.iter().all(|d| !d.recent_shifts.iter().any(|s| s.received_text.contains("第 9 版"))), "停用设备的记录不出现在任何设备名下");
}

/// 拼装一次要读几回库，不随设备台数涨：设备状态区间表、应检班次表各读 1 回，点检记录表每个最近班次读 1 回（共 2 回）。
/// 量法：同一个事务里关掉索引扫描，让每条语句对它用到的表恰好做一次顺序扫描，再看拼装前后顺序扫描次数涨了多少
/// （`pg_stat_xact_user_tables`：本会话还没汇总上报的计数，取前后之差）。改动前逐台查询时，前两张表各要读「设备台数」回。
#[test]
fn t70_2_配置拼装读库次数不随设备台数增加() {
    let Some(fx) = pg_fixture() else { return };
    let now = scenario(&fx);
    let mut client = fx.client();
    let scans = |tx: &mut postgres::Transaction<'_>, table: &str| -> i64 {
        tx.query_one("SELECT COALESCE(seq_scan, 0) FROM pg_stat_xact_user_tables WHERE relname=$1", &[&table]).expect("本事务扫描次数").get(0)
    };
    let per_table = |tx: &mut postgres::Transaction<'_>| -> [i64; 3] { ["device_status_periods", "device_shift_plans", "submissions"].map(|table| scans(tx, table)) };
    let grown = |before: [i64; 3], after: [i64; 3]| -> [i64; 3] { [after[0] - before[0], after[1] - before[1], after[2] - before[2]] };
    let in_service: i64 = client.query_one("SELECT COUNT(*) FROM devices WHERE retired_at IS NULL", &[]).expect("台数").get(0);
    assert!(in_service >= 5, "台数要明显多于 1 才分得出逐台与一次取齐：{in_service}");
    // 现行写法
    let mut tx = client.transaction().expect("事务");
    tx.batch_execute("SET LOCAL enable_indexscan = off; SET LOCAL enable_bitmapscan = off; SET LOCAL enable_indexonlyscan = off").expect("关索引扫描");
    let before = per_table(&mut tx);
    build_config(&mut tx, &now).expect("现行写法");
    assert_eq!(grown(before, per_table(&mut tx)), [1, 1, 2], "状态区间、应检班次各读 1 回，点检记录每个最近班次读 1 回");
    tx.rollback().expect("收尾");
    // 标尺：旧写法前两张表各读「设备台数」回（证明这个量法分得出两种写法）
    let mut tx = client.transaction().expect("事务");
    tx.batch_execute("SET LOCAL enable_indexscan = off; SET LOCAL enable_bitmapscan = off; SET LOCAL enable_indexonlyscan = off").expect("关索引扫描");
    let before = per_table(&mut tx);
    build_config_old(&mut tx, &now).expect("旧写法");
    assert_eq!(grown(before, per_table(&mut tx)), [in_service, in_service, 2], "旧写法逐台各查一次");
}

/// 取最近班次当前版的查询只读那一个业务日的记录，不随历史数据变慢：索引条件里必须有业务日（工单 #70②、#95 评审意见）。
///
/// 不指定走哪条索引：「设备号 + 业务日 + 班次」与「业务日 + 编号」两条都行，由规划器按数据分布挑。
/// 300 台、三年数据上它选后者，读约 60 页；硬要按设备号逐台进前者要读约 920 页。所以别把断言改成「必须带设备号」。
/// 只有设备号、没有业务日的走法不算数：那是把每台设备的全部历史读一遍再过滤。
/// 小库上规划器爱选顺序扫描，所以关掉顺序扫描再看（只看「有没有这样的走法」）。
#[test]
fn t70_2_最近班次的查询按业务日走索引() {
    let Some(fx) = pg_fixture() else { return };
    let now = scenario(&fx);
    let mut client = fx.client();
    let ids: Vec<i64> = client.query("SELECT id FROM devices WHERE retired_at IS NULL ORDER BY id", &[]).expect("设备").iter().map(|row| row.get(0)).collect();
    let [_, (day, shift)] = config_publish::recent_shift_slots(&now);
    let mut tx = client.transaction().expect("事务");
    tx.batch_execute("SET LOCAL enable_seqscan = off").expect("关顺序扫描");
    let plan_of = |tx: &mut postgres::Transaction<'_>, sql: &str, params: &[&(dyn postgres::types::ToSql + Sync)]| -> String {
        tx.query(&format!("EXPLAIN {sql}"), params).expect("执行计划").iter().map(|row| row.get::<_, String>(0)).collect::<Vec<_>>().join("\n")
    };
    let plan = plan_of(&mut tx, RECENT_SHIFT_SQL, &[&ids, &day.to_string(), &shift.key()]);
    assert!(!plan.contains("Seq Scan"), "不该有顺序扫描：\n{plan}");
    let narrowed_by_date = |plan: &str| plan.lines().any(|line| line.contains("Index Cond:") && line.contains("(biz_date = "));
    assert!(narrowed_by_date(&plan), "索引条件里该有业务日：\n{plan}");
    // 标尺：业务日外面套一层运算就进不了索引，这个量法要能看出来（证明上面那条断言会红）
    let unindexed = RECENT_SHIFT_SQL.replace("biz_date=$2", "biz_date || '' = $2");
    assert_ne!(unindexed, RECENT_SHIFT_SQL, "标尺的写法要真的换掉");
    let plan = plan_of(&mut tx, &unindexed, &[&ids, &day.to_string(), &shift.key()]);
    assert!(!narrowed_by_date(&plan), "标尺：业务日套了运算，索引条件里不该有它：\n{plan}");
}
