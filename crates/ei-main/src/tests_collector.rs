//! #21 收官补遗批主系统测试：故障快捷标签由设备员在「采集端设置」页维护、「异常补充上报」模块开关，
//! 两者进配置包（白名单⑥⑦）、改动留痕、保存后排上重发配置包；页面权限（设备员只管本事业部、越权 404，补充上报开关 #35 起按事业部各一个，设备员只开关本事业部）。
//!
//! 演示账号：it_admin 管理员、dept_lead 设备部门、staff_jj 精密加工事业部设备员、staff_zp 重型装配事业部设备员。

use crate::collector_settings::{self, AUDIT_FAULT_TAGS, AUDIT_SWITCH, PUBLISH_SUBJECT};
use crate::config_publish::{TASK_PUBLISH_CONFIG, build_config};
use crate::tests::fixture;
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_visit};
use axum::http::StatusCode;
use ei_core::calendar::factory_now;
use ei_core::contract::check_config_whitelist;

/// 测试用 CSRF 双提交口令。
const CSRF: &str = "abcdefabcdefabcdef";
const JJ: &str = "精密加工事业部";
const ZP: &str = "重型装配事业部";

fn urlencode(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn save_tags(fx: &PgFixture, user: &str, division: &str, tags: &str, action: &str) -> (StatusCode, String) {
    let form = format!("division={}&tags={}&action={action}&csrf_token={CSRF}", urlencode(division), urlencode(tags));
    pg_visit(fx, Some(user), "POST", "/collector-settings/fault-tags", Some(&form), Some(CSRF))
}

fn switch(fx: &PgFixture, user: &str, division: &str, enabled: &str, reason: &str) -> (StatusCode, String) {
    let form = format!("division={}&enabled={enabled}&reason={}&csrf_token={CSRF}", urlencode(division), urlencode(reason));
    pg_visit(fx, Some(user), "POST", "/collector-settings/abnormal-report", Some(&form), Some(CSRF))
}

/// 有没有未了结的重发配置包任务（同 ei_core::task_queue::has_open_task 口径：待处理、处理中、失败待重试都算）。
fn publish_pending(fx: &PgFixture) -> bool {
    fx.client()
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM task_queue WHERE kind=$1 AND subject=$2 AND state IN ('pending','running','failed'))",
            &[&TASK_PUBLISH_CONFIG, &PUBLISH_SUBJECT],
        )
        .expect("查任务")
        .get(0)
}

fn division_tags(fx: &PgFixture, division: &str) -> Option<Vec<String>> {
    collector_settings::pg::division_tags(&mut fx.client(), division).expect("查")
}

fn switch_enabled(fx: &PgFixture, division: &str) -> bool {
    collector_settings::pg::abnormal_report_enabled(&mut fx.client(), division).expect("查")
}

#[test]
fn 配置包带标签与开关_过白名单_默认开关关() {
    let fx = fixture();
    let config = build_config(&fx.connection, &factory_now()).expect("配置包");
    assert!(config.fault_tags.is_empty(), "没维护过：不带任何事业部的标签，采集端沿用初始默认");
    assert!(!config.abnormal_report_enabled.any_enabled(), "工单 #21：补充上报默认关");
    collector_settings::save_division_tags(&fx.connection, JJ, "漏油、皮带松", "测试").expect("库").expect("合规");
    collector_settings::set_abnormal_report(&fx.connection, true, "试点车间开用", "测试").expect("库").expect("合规");
    let config = build_config(&fx.connection, &factory_now()).expect("配置包");
    assert_eq!(config.fault_tags.len(), 1);
    assert_eq!(config.fault_tags[0].division, JJ);
    assert_eq!(config.fault_tags[0].tags, vec!["漏油".to_string(), "皮带松".to_string()]);
    assert!(config.abnormal_report_enabled.any_enabled());
    check_config_whitelist(&serde_json::to_value(&config).expect("转 JSON")).expect("封包前自检通过");
}

#[test]
fn 设备员维护本事业部标签_越权404_保存即排重发_留痕() {
    let Some(fx) = pg_fixture() else { return };
    let (status, page) = pg_visit(&fx, Some("staff_jj"), "GET", "/collector-settings", None, None);
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(JJ) && !page.contains(ZP), "设备员只看到本事业部");
    assert!(page.contains("未维护：采集端沿用初始默认"));
    assert!(page.contains("action=\"/collector-settings/abnormal-report\""), "#35 起设备员能开关本事业部的补充上报");
    // 改别的事业部：一律 404，库里不动
    assert_eq!(save_tags(&fx, "staff_jj", ZP, "液压渗漏", "save").0, StatusCode::NOT_FOUND);
    assert_eq!(fx.count("SELECT COUNT(*) FROM fault_tag_lists"), 0);
    // 不合规：当场在本页说明，没有保存
    let (_, page) = save_tags(&fx, "staff_jj", JJ, "这是一个特别特别长的标签", "save");
    assert!(page.contains("没有保存"), "{page}");
    assert_eq!(fx.count("SELECT COUNT(*) FROM fault_tag_lists"), 0);
    assert!(!publish_pending(&fx));
    // 保存：当场给结果、排上重发配置包、记留痕
    let (status, page) = save_tags(&fx, "staff_jj", JJ, "漏油，异响 皮带松、异响", "save");
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("已保存「精密加工事业部」的快捷标签：漏油、异响、皮带松") && page.contains("下一次摆渡"), "{page}");
    assert_eq!(division_tags(&fx, JJ), Some(vec!["漏油".into(), "异响".into(), "皮带松".into()]));
    assert!(publish_pending(&fx), "保存后应排上重发配置包");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM audit_log WHERE action='{AUDIT_FAULT_TAGS}' AND actor LIKE '%staff_jj%'")), 1);
    // 别的事业部的设备员看不到这条留痕
    let (_, page) = pg_visit(&fx, Some("staff_zp"), "GET", "/collector-settings", None, None);
    assert!(!page.contains("皮带松"));
    // 恢复默认：删掉本事业部的维护，配置包里不再带
    let (_, page) = save_tags(&fx, "staff_jj", JJ, "", "reset");
    assert!(page.contains("恢复为采集端初始默认"), "{page}");
    assert_eq!(division_tags(&fx, JJ), None);
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM audit_log WHERE action='{AUDIT_FAULT_TAGS}'")), 2);
    // 设备部门能改任一事业部
    assert_eq!(save_tags(&fx, "dept_lead", ZP, "液压渗漏", "save").0, StatusCode::OK);
    assert_eq!(division_tags(&fx, ZP), Some(vec!["液压渗漏".into()]));
}

#[test]
fn 补充上报开关_35_按事业部各一个_设备员只管本事业部_越权404_原因必填_改动留痕() {
    let Some(fx) = pg_fixture() else { return };
    let audits = |fx: &PgFixture| fx.count(&format!("SELECT COUNT(*) FROM audit_log WHERE action='{AUDIT_SWITCH}'"));
    // 设备员页面只列本事业部的开关；改别的事业部、或不填事业部，一律 404，库里不动
    let (_, page) = pg_visit(&fx, Some("staff_jj"), "GET", "/collector-settings", None, None);
    assert!(page.contains("action=\"/collector-settings/abnormal-report\"") && page.contains(JJ) && !page.contains(ZP), "{page}");
    assert_eq!(switch(&fx, "staff_jj", ZP, "1", "想开").0, StatusCode::NOT_FOUND);
    assert_eq!(switch(&fx, "staff_jj", "", "1", "想开").0, StatusCode::NOT_FOUND);
    assert_eq!(switch(&fx, "staff_jj", "不存在的事业部", "1", "想开").0, StatusCode::NOT_FOUND);
    assert!(!switch_enabled(&fx, ZP) && !switch_enabled(&fx, JJ));
    // 原因必填
    let (_, page) = switch(&fx, "staff_jj", JJ, "1", "  ");
    assert!(page.contains("没有改动"), "{page}");
    assert!(!switch_enabled(&fx, JJ));
    // 设备员打开本事业部：只开本事业部，别的事业部仍关
    let (status, page) = switch(&fx, "staff_jj", JJ, "1", "试点车间开始用补充上报");
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(&format!("已打开「{JJ}」的「异常补充上报」")), "{page}");
    assert!(switch_enabled(&fx, JJ) && !switch_enabled(&fx, ZP));
    assert!(publish_pending(&fx));
    let detail: String = fx
        .client()
        .query_one(&format!("SELECT detail FROM audit_log WHERE action='{AUDIT_SWITCH}' ORDER BY id DESC LIMIT 1"), &[])
        .expect("留痕")
        .get(0);
    assert!(detail.starts_with(&format!("{JJ}：")) && detail.contains("关 → 开") && detail.contains("试点车间开始用补充上报"), "{detail}");
    // 重复打开：不改动、不多记留痕
    let (_, page) = switch(&fx, "it_admin", JJ, "1", "再开一次");
    assert!(page.contains("本来就是开的"), "{page}");
    assert_eq!(audits(&fx), 1);
    // 设备部门能开关全部事业部；设备员页面看不到别的事业部的留痕
    assert_eq!(switch(&fx, "dept_lead", ZP, "1", "装配车间也开").0, StatusCode::OK);
    assert!(switch_enabled(&fx, ZP));
    assert_eq!(audits(&fx), 2);
    let (_, page) = pg_visit(&fx, Some("staff_jj"), "GET", "/collector-settings", None, None);
    assert!(page.contains("试点车间开始用补充上报") && !page.contains("装配车间也开"), "设备员只看本事业部的开关留痕");
    let (_, page) = pg_visit(&fx, Some("dept_lead"), "GET", "/collector-settings", None, None);
    assert!(page.contains("试点车间开始用补充上报") && page.contains("装配车间也开"), "全厂范围看全部");
    // 管理员关掉精密加工；页面显示该事业部的改动人
    let (_, page) = switch(&fx, "it_admin", JJ, "0", "试点结束");
    assert!(page.contains(&format!("已关闭「{JJ}」的「异常补充上报」")), "{page}");
    assert!(!switch_enabled(&fx, JJ) && switch_enabled(&fx, ZP));
    assert_eq!(audits(&fx), 3);
    // 配置包按事业部下发
    let config = crate::config_publish::pg::build_config(&mut fx.client(), &factory_now()).expect("配置包");
    assert!(!config.abnormal_report_enabled.enabled_for(JJ) && config.abnormal_report_enabled.enabled_for(ZP));
    assert!(!config.abnormal_report_enabled.enabled_for("新事业部"), "没有开关行的新事业部默认关");
    check_config_whitelist(&serde_json::to_value(&config).expect("转 JSON")).expect("封包前自检通过");
    // #53：配置包只带现行令牌的摘要，JSON 里找不到任何一台设备的令牌明文
    let text = serde_json::to_string(&config).expect("转 JSON");
    let tokens: Vec<String> =
        fx.client().query("SELECT qr_token FROM devices WHERE retired_at IS NULL", &[]).expect("令牌").iter().map(|row| row.get(0)).collect();
    assert!(!tokens.is_empty() && !config.devices.is_empty());
    assert!(tokens.iter().all(|token| !text.contains(token.as_str())), "配置包里不许出现令牌明文");
    assert!(!text.contains("\"qr_token\""), "配置包里没有明文令牌键");
    for device in &config.devices {
        assert!(
            tokens.iter().any(|token| ei_core::ferry_package::qr_token_digest(token) == device.qr_token_hash),
            "设备 {} 下发的是现行令牌的摘要",
            device.code
        );
    }
    // 开关留痕在「操作留痕」页可查
    let (_, audit) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/audit?kind={}", urlencode(AUDIT_SWITCH)), None, None);
    assert!(audit.contains("试点结束"), "操作留痕页能查到开关改动");
}
