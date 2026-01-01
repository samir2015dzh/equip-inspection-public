//! 冒烟「⑮ 设备员待办工作台与异常清单」段（#20 三期工作台块；#12 第 9、11 条，#2 立即导入与 /queue.json）。
//! 断言写法同 main.rs：每条前注释标出对应的 Python 断言或 #20 验收点；本地（--local）与 compose 两种模式都能跑
//! （只经管理端页面与页内脚本同样的后台请求，不碰本地专属的收件箱或库文件）。

use super::{AUTHELIA_DEMO_PASSWORD, Browser, Run, SmokeCtx, check, first_capture, input_value};
use anyhow::anyhow;
use reqwest::blocking::multipart;

/// 本段入口。
pub(crate) fn run(run: &Run, admin: &Browser, ctx: &SmokeCtx) -> anyhow::Result<()> {
    // #12 第 9 条：首页一屏待办，五张卡登录即见
    let (status, home) = admin.get("/")?;
    let cards = ["todo-flags", "todo-shifts", "todo-events", "todo-ferry", "todo-expiring"];
    check(status == 200 && cards.iter().all(|card| home.contains(card)) && home.contains("今日完成情况"), "首页出现五张待办卡，今日完成情况保留在下方")?;
    // #12 第 9 条：冒烟设备数值超限开的进行中异常出现在「进行中未关闭异常」卡里，卡片直达「只看进行中」
    let events_card = first_capture(r#"(?s)id="todo-events"(.*?)</a>"#, &home).unwrap_or_default();
    check(
        events_card.contains(&ctx.device_code) && events_card.contains(r#"href="/events?state=open""#),
        "冒烟设备的进行中异常出现在异常卡，卡片直达「只看进行中」",
    )?;

    // #12 第 11 条：ERP 单号行内补录——事业部设备员在异常清单里填单号回车，页内脚本带 X-Requested-With: fetch 后台提交
    let mut staff = run.admin_browser()?;
    check(staff.login("staff_jj", AUTHELIA_DEMO_PASSWORD)?, "事业部设备员 staff_jj 登录成功")?;
    let (_, list) = staff.get("/events?erp=empty")?;
    let row_pattern = format!(r#"(?s)<tr><td><a href="/devices/{}">.*?action="(/events/\d+/erp[^"]*)""#, ctx.device_id);
    let action = first_capture(&row_pattern, &list).map(|a| super::html_unescape(&a)).ok_or_else(|| anyhow!("未填单号的异常清单里找不到冒烟设备的行内补录表单"))?;
    check(action.ends_with("?erp=empty"), "行内补录表单地址带着当前筛选（不丢筛选）")?;
    let order = format!("WX-{}", run.run_id);
    let csrf = input_value(&list, "csrf_token").ok_or_else(|| anyhow!("异常清单页找不到 CSRF 令牌"))?;
    let form = multipart::Form::new().text("csrf_token", csrf).text("erp_order", order.clone());
    let response = staff.decorate(staff.client.post(staff.url(&action)).header("X-Requested-With", "fetch").multipart(form)).send()?;
    let status = response.status().as_u16();
    let reply: serde_json::Value = response.json().unwrap_or(serde_json::Value::Null);
    check(
        status == 200 && reply["ok"] == true && reply["erp_order"] == order.as_str() && reply["message"].as_str().is_some_and(|m| m.contains("已保存")),
        "行内补录 ERP 单号：后台请求回 JSON，当场给出「已保存」",
    )?;
    let (_, filled) = staff.get("/events?erp=filled")?;
    check(filled.contains(&format!(r#"value="{order}""#)), "按「已填单号」筛选，列表里可见刚补录的单号")?;
    let (_, empty) = staff.get("/events?erp=empty")?;
    check(empty.contains("筛选：未填 ERP 单号") && !empty.contains(&format!(r#"value="{order}""#)), "按「未填单号」筛选可用，已填的那条不再列出")?;
    // #12 第 11 条：导出沿用筛选
    check(empty.contains(r#"href="/events.xlsx?erp=empty""#), "导出链接沿用当前筛选")?;
    let (status, bytes) = staff.get_bytes("/events.xlsx?erp=filled")?;
    check(status == 200 && bytes.starts_with(b"PK"), "按筛选导出异常清单 Excel 可用")?;

    // Python views_monitoring.py ferry_import_now：「立即导入」只把收件箱的包排进导入车道，请求不等导入
    let form = multipart::Form::new().text("csrf_token", admin.csrf("/")?);
    let (status, body, _) = admin.post_form("/ferry/import-now", form)?;
    check(status == 200 && body.contains("已收件") && body.contains("后台队列里共"), "「立即导入」当场提示收件数与待处理任务数")?;
    // Python queue_json：队列状态的机器可读版
    let (status, text) = admin.get("/queue.json")?;
    let queue: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    check(status == 200 && queue["imported_records"].as_i64().is_some_and(|n| n > 0) && queue["pending"].is_number(), "/queue.json 给出队列计数与已入账记录条数")?;
    Ok(())
}
