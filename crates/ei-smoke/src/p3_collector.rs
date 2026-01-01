//! 冒烟「⑯ 采集端易用性对齐」段（#20 三期采集端块）：从手机这一侧走一遍 #12 的关键易用性标记与运维页口令。
//! 断言写法同 main.rs：每条前注释标出对应的 #20 验收点；本地（--local）与 compose 两种模式都能跑（不依赖本地专属的东西）。
//!
//! 选设备：冒烟设备本班已在 ② 段提交过（新手机只会看到补充上报页），本段改用设备名单里一台「本班还没人填过」的设备
//! （新手机打开能看到改单表 id="fill-form" 且没有「本班已由…提交过」）；跳过恢复演练专用的 101-01、101-02、201-01，
//! 免得和演练的「备份点前后各提交一条」抢同一班次。同一班次里反复跑 compose 冒烟把样例设备都填过了时，收据页断言按条件断言跳过。

use super::{Browser, Run, SmokeCtx, check, file_part, first_capture, html_unescape, input_value};
use regex::Regex;
use reqwest::blocking::multipart;

/// 恢复演练（main.rs restore_drill）专用的样例设备：本段不碰。
const DRILL_DEVICES: [&str; 3] = ["101-01", "101-02", "201-01"];
/// 最多试几台设备找「本班还没人填过」的（每台要开两三个页面，够用即可）。
const MAX_CANDIDATES: usize = 30;

/// 本段入口。
pub(crate) fn run(run: &Run, admin: &Browser, ctx: &SmokeCtx) -> anyhow::Result<()> {
    let phone = Browser::new(&run.collector_url, false)?;
    match find_fresh_device(admin, &phone, ctx)? {
        Some((token, page)) => {
            // #12 第 4 条：填表页顶部吸顶设备核对条；第 12 条：零培训 3 步引导卡（本机无提交记录时由脚本弹出）
            check(page.contains(r#"id="device-bar""#) && page.contains(r#"class="devbar"#), "采集端填表页含吸顶设备核对条（#12 第 4 条）")?;
            check(page.contains(r#"id="first-guide""#) && page.contains("3 步填完点检"), "采集端填表页含零培训 3 步引导卡（#12 第 12 条）")?;
            // #12 第 5 条：签名栏下最近 3 个姓名快捷切换；第 7 条：铭牌照拍完当场提示「已暂存」
            check(page.contains(r#"id="signer-chips""#) && page.contains(r#"id="plate-saved""#), "填表页含最近姓名快捷切换与铭牌「已暂存」提示位（#12 第 5、7 条）")?;
            let receipt = submit_all_normal(&phone, &token, &page, &format!("易用冒烟{}", run.run_id))?;
            // #12 第 5 条：收据页大号「继续扫下一台」+「本班这部手机已完成 N 台」
            check(
                receipt.contains("提交成功") && receipt.contains(r#"id="scan-next""#) && receipt.contains("继续扫下一台"),
                "收据页含大号「继续扫下一台」（#12 第 5 条）",
            )?;
            check(receipt.contains("本班这部手机已完成") && receipt.contains(r#"id="done-number""#), "收据页含「本班这部手机已完成 N 台」（#12 第 5 条）")?;
        }
        None => {
            // 条件断言：同一班次里反复跑冒烟把样例设备都填过了，收据页断言本轮跳过
            check(true, "本班样例设备都已有人填过，跳过填表页与收据页断言（条件断言）")?;
        }
    }
    // #20 采集端运维页：没带运维口令一律 404（不暴露外网采集端的内部状态）
    let (status, _) = phone.get("/ops/queue")?;
    check(status == 404, "采集端 /ops/queue 无口令被拒（404）")?;
    let (status, _) = phone.get("/ops/guard?key=not-the-key")?;
    check(status == 404, "采集端 /ops/guard 口令不对被拒（404）")?;
    Ok(())
}

/// 在设备名单里找一台这部新手机打开就是改单表、本班还没人提交过的设备，返回（令牌, 填表页）。
fn find_fresh_device(admin: &Browser, phone: &Browser, ctx: &SmokeCtx) -> anyhow::Result<Option<(String, String)>> {
    let (_, devices_page) = admin.get("/devices")?;
    let rows = Regex::new(r#"href="/devices/(\d+)"[^>]*>\s*([^<\s]+)\s*<"#)?;
    let candidates: Vec<(String, String)> = rows
        .captures_iter(&devices_page)
        .map(|c| (c[1].to_string(), c[2].to_string()))
        .filter(|(id, code)| *id != ctx.device_id && !DRILL_DEVICES.contains(&code.as_str()))
        .take(MAX_CANDIDATES)
        .collect();
    for (device_id, _) in candidates {
        let (_, detail) = admin.get(&format!("/devices/{device_id}"))?;
        let Some(token) = first_capture(r"/f/([A-Za-z0-9_-]{16,})", &detail) else { continue };
        let (status, mut page) = phone.get(&format!("/f/{token}"))?;
        if status != 200 {
            continue;
        }
        if page.contains("确认给下一班填写") {
            // 换班前 1 小时内：选「不是，我填当前班」
            let Some(current) = first_capture(r#"href="(/f/[^"]+)">不是，我填当前班"#, &page) else { continue };
            page = phone.get(&html_unescape(&current))?.1;
        }
        if page.contains(r#"id="fill-form""#) && !page.contains("本班已由") {
            return Ok(Some((token, page)));
        }
    }
    Ok(None)
}

/// 按页面上的字段提交一份「全部正常」的点检（数值项留空、带铭牌照；有未关闭异常的项一并勾「确认已修好」），返回收据页。
fn submit_all_normal(phone: &Browser, token: &str, page: &str, signer: &str) -> anyhow::Result<String> {
    let mut item_ids: Vec<String> = Regex::new(r#"name="status_(\d+)""#)?.captures_iter(page).map(|c| c[1].to_string()).collect();
    item_ids.sort();
    item_ids.dedup();
    let mut form = multipart::Form::new()
        .text("signer", signer.to_string())
        .text("biz_date", input_value(page, "biz_date").unwrap_or_default())
        .text("shift_key", input_value(page, "shift_key").unwrap_or_default())
        .text("open_id", input_value(page, "open_id").unwrap_or_default())
        .text("submit_id", uuid::Uuid::new_v4().to_string());
    for id in &item_ids {
        form = form.text(format!("status_{id}"), "normal").text(format!("confirm_recovered_{id}"), "1");
    }
    let plate = ei_core::photo::sample_jpeg(signer.len() as u32 + 3, Some(&ei_core::calendar::factory_now()));
    form = form.part("plate_file", file_part(plate, "plate.jpg", "image/jpeg")?);
    let (status, receipt, _) = phone.post_form(&format!("/f/{token}/submit"), form)?;
    check(status == 200 && receipt.contains("提交成功"), "本班还没人填过的样例设备经采集端提交收妥")?;
    Ok(receipt)
}
