//! #21 收官补遗批主系统测试：故障快捷标签由设备员在「采集端设置」页维护、「异常补充上报」模块开关，
//! 两者进配置包（白名单⑥⑦）、改动留痕、保存后排上重发配置包；页面权限（设备员只管本事业部、越权 404，开关只有设备部门与管理员能改）。
//!
//! 演示账号：it_admin 管理员、dept_lead 设备部门、staff_jj 精密加工事业部设备员、staff_zp 重型装配事业部设备员。

use crate::collector_settings::{self, AUDIT_FAULT_TAGS, AUDIT_SWITCH, PUBLISH_SUBJECT};
use crate::config_publish::{TASK_PUBLISH_CONFIG, build_config};
use crate::tests::{Fixture, fixture, visit};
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

async fn save_tags(fx: &Fixture, user: &str, division: &str, tags: &str, action: &str) -> (StatusCode, String) {
    let form = format!("division={}&tags={}&action={action}&csrf_token={CSRF}", urlencode(division), urlencode(tags));
    visit(fx, Some(user), "POST", "/collector-settings/fault-tags", Some(&form), Some(CSRF)).await
}

async fn switch(fx: &Fixture, user: &str, enabled: &str, reason: &str) -> (StatusCode, String) {
    let form = format!("enabled={enabled}&reason={}&csrf_token={CSRF}", urlencode(reason));
    visit(fx, Some(user), "POST", "/collector-settings/abnormal-report", Some(&form), Some(CSRF)).await
}

fn publish_pending(fx: &Fixture) -> bool {
    ei_core::task_queue::has_open_task(&fx.connection, TASK_PUBLISH_CONFIG, PUBLISH_SUBJECT).expect("查任务")
}

#[test]
fn 配置包带标签与开关_过白名单_默认开关关() {
    let fx = fixture();
    let config = build_config(&fx.connection, &factory_now()).expect("配置包");
    assert!(config.fault_tags.is_empty(), "没维护过：不带任何事业部的标签，采集端沿用初始默认");
    assert!(!config.abnormal_report_enabled, "工单 #21：补充上报默认关");
    collector_settings::save_division_tags(&fx.connection, JJ, "漏油、皮带松", "测试").expect("库").expect("合规");
    collector_settings::set_abnormal_report(&fx.connection, true, "试点车间开用", "测试").expect("库").expect("合规");
    let config = build_config(&fx.connection, &factory_now()).expect("配置包");
    assert_eq!(config.fault_tags.len(), 1);
    assert_eq!(config.fault_tags[0].division, JJ);
    assert_eq!(config.fault_tags[0].tags, vec!["漏油".to_string(), "皮带松".to_string()]);
    assert!(config.abnormal_report_enabled);
    check_config_whitelist(&serde_json::to_value(&config).expect("转 JSON")).expect("封包前自检通过");
}

#[tokio::test]
async fn 设备员维护本事业部标签_越权404_保存即排重发_留痕() {
    let fx = fixture();
    let (status, page) = visit(&fx, Some("staff_jj"), "GET", "/collector-settings", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(JJ) && !page.contains(ZP), "设备员只看到本事业部");
    assert!(page.contains("未维护：采集端沿用初始默认"));
    assert!(!page.contains("action=\"/collector-settings/abnormal-report\""), "设备员看不到开关按钮");
    // 改别的事业部：一律 404，库里不动
    assert_eq!(save_tags(&fx, "staff_jj", ZP, "液压渗漏", "save").await.0, StatusCode::NOT_FOUND);
    assert_eq!(fx.count("SELECT COUNT(*) FROM fault_tag_lists"), 0);
    // 不合规：当场在本页说明，没有保存
    let (_, page) = save_tags(&fx, "staff_jj", JJ, "这是一个特别特别长的标签", "save").await;
    assert!(page.contains("没有保存"), "{page}");
    assert_eq!(fx.count("SELECT COUNT(*) FROM fault_tag_lists"), 0);
    assert!(!publish_pending(&fx));
    // 保存：当场给结果、排上重发配置包、记留痕
    let (status, page) = save_tags(&fx, "staff_jj", JJ, "漏油，异响 皮带松、异响", "save").await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("已保存「精密加工事业部」的快捷标签：漏油、异响、皮带松") && page.contains("下一次摆渡"), "{page}");
    assert_eq!(collector_settings::division_tags(&fx.connection, JJ).expect("查"), Some(vec!["漏油".into(), "异响".into(), "皮带松".into()]));
    assert!(publish_pending(&fx), "保存后应排上重发配置包");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM audit_log WHERE action='{AUDIT_FAULT_TAGS}' AND actor LIKE '%staff_jj%'")), 1);
    // 别的事业部的设备员看不到这条留痕
    let (_, page) = visit(&fx, Some("staff_zp"), "GET", "/collector-settings", None, None).await;
    assert!(!page.contains("皮带松"));
    // 恢复默认：删掉本事业部的维护，配置包里不再带
    let (_, page) = save_tags(&fx, "staff_jj", JJ, "", "reset").await;
    assert!(page.contains("恢复为采集端初始默认"), "{page}");
    assert_eq!(collector_settings::division_tags(&fx.connection, JJ).expect("查"), None);
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM audit_log WHERE action='{AUDIT_FAULT_TAGS}'")), 2);
    // 设备部门能改任一事业部
    assert_eq!(save_tags(&fx, "dept_lead", ZP, "液压渗漏", "save").await.0, StatusCode::OK);
    assert_eq!(collector_settings::division_tags(&fx.connection, ZP).expect("查"), Some(vec!["液压渗漏".into()]));
}

#[tokio::test]
async fn 补充上报开关_只有设备部门与管理员能改_原因必填_改动留痕() {
    let fx = fixture();
    // 设备员没有开关权限
    assert_eq!(switch(&fx, "staff_jj", "1", "想开").await.0, StatusCode::FORBIDDEN);
    assert!(!collector_settings::abnormal_report_enabled(&fx.connection).expect("查"));
    // 原因必填
    let (_, page) = switch(&fx, "dept_lead", "1", "  ").await;
    assert!(page.contains("没有改动"), "{page}");
    assert!(!collector_settings::abnormal_report_enabled(&fx.connection).expect("查"));
    // 打开
    let (status, page) = switch(&fx, "dept_lead", "1", "试点车间开始用补充上报").await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("已打开「异常补充上报」"), "{page}");
    assert!(collector_settings::abnormal_report_enabled(&fx.connection).expect("查"));
    assert!(publish_pending(&fx));
    let detail: String = fx
        .connection
        .query_row(&format!("SELECT detail FROM audit_log WHERE action='{AUDIT_SWITCH}' ORDER BY id DESC LIMIT 1"), [], |r| r.get(0))
        .expect("留痕");
    assert!(detail.contains("关 → 开") && detail.contains("试点车间开始用补充上报"), "{detail}");
    // 重复打开：不改动、不多记留痕
    let (_, page) = switch(&fx, "it_admin", "1", "再开一次").await;
    assert!(page.contains("本来就是开的"), "{page}");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM audit_log WHERE action='{AUDIT_SWITCH}'")), 1);
    // 管理员关掉；页面显示当前状态与改动人
    let (_, page) = switch(&fx, "it_admin", "0", "试点结束").await;
    assert!(page.contains("已关闭「异常补充上报」") && page.contains("当前：<b>关</b>"), "{page}");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM audit_log WHERE action='{AUDIT_SWITCH}'")), 2);
    // 开关留痕在「操作留痕」页可查
    let (_, audit) = visit(&fx, Some("it_admin"), "GET", &format!("/audit?kind={}", urlencode(AUDIT_SWITCH)), None, None).await;
    assert!(audit.contains("试点结束"), "操作留痕页能查到开关改动");
}
