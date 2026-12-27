//! 冒烟「⑪ 标红复核分级协同」段（#20 三期·复核分级协同块）。
//! 断言写法同 main.rs：每条前注释标出对应的 #20 验收点；本地（--local）与 compose 两种模式都要能跑（只走管理端页面，不碰本地专属的东西）。
//! 链路：③ 段里冒烟记录的照片事后校验标出「照片拍摄时间异常」（中危）→ 本事业部设备员在 /flags 分档里看到 → 复核即闭环（#11 裁定②）
//! → 复核留痕可见 → 设备部门的抽查清单里出现这条（可抽查）。

use super::{AUTHELIA_DEMO_PASSWORD, Browser, Run, SmokeCtx, check, first_capture};
use regex::Regex;
use reqwest::blocking::multipart;

/// 冒烟记录被标出的中危原因（业务规格 第 2 条第②层：EXIF 拍摄时间与服务器收到时间差太多）。
const EXIF_KIND: &str = "照片拍摄时间异常";

/// 本段入口。
pub(crate) fn run(run: &Run, _admin: &Browser, ctx: &SmokeCtx) -> anyhow::Result<()> {
    let mut staff = run.admin_browser()?;
    // 冒烟设备所在事业部（精密加工）的设备员
    check(staff.login("staff_jj", AUTHELIA_DEMO_PASSWORD)?, "本事业部设备员 staff_jj 登录成功")?;
    let (status, page) = staff.get("/flags")?;
    // #20 验收：冒烟记录产生的标红在 /flags 按「风险 × 原因」分档可见（中危 · 照片拍摄时间异常）
    let row_pattern = format!(r#"<tr id="flag-(\d+)" data-kind="{EXIF_KIND}" data-code="{}""#, regex::escape(&ctx.device_code));
    let flag_id = first_capture(&row_pattern, &page);
    check(
        status == 200 && page.contains(&format!("中危 · {EXIF_KIND}")) && flag_id.is_some(),
        "冒烟记录的「照片拍摄时间异常」在 /flags 中危档可见（设备员视角）",
    )?;
    let flag_id = flag_id.unwrap_or_default();
    // #20 验收（#11 裁定②）：事业部设备员复核中危即闭环，当场在本页顶部提示
    let note = format!("冒烟复核{}", run.run_id);
    let form = multipart::Form::new()
        .text("csrf_token", staff.csrf("/flags")?)
        .text("show", "pending")
        .text("conclusion", "现场误报")
        .text("note", note.clone());
    let (status, body, _) = staff.post_form(&format!("/flags/{flag_id}/review"), form)?;
    check(status == 200 && body.contains(&format!("{} {EXIF_KIND}：已复核闭环", ctx.device_code)), "设备员复核中危标红即闭环，页面当场提示「已复核闭环」")?;
    check(!Regex::new(&format!(r#"<tr id="flag-{flag_id}""#))?.is_match(&body), "闭环后这条不再出现在设备员的待处理清单里")?;
    // #20 验收：复核动作留痕可见（阶段、复核人、结论）
    let (_, all) = staff.get("/flags?show=all")?;
    let row = Regex::new(&format!(r#"(?s)<tr id="flag-{flag_id}".*?</tr>"#))?.find(&all).map(|m| m.as_str().to_string()).unwrap_or_default();
    check(
        row.contains(r#"data-stage="已闭环""#) && row.contains("复核留痕 1 条") && row.contains("事业部复核") && row.contains(&format!("现场误报：{note}")),
        "「全部」视图里这条为已闭环，复核留痕显示「事业部复核」与结论",
    )?;
    // #20 验收：设备部门可抽查事业部已闭环的中危（抽查清单里出现、带抽查按钮）
    let mut department = run.admin_browser()?;
    check(department.login("dept_lead", AUTHELIA_DEMO_PASSWORD)?, "设备部门 dept_lead 登录成功")?;
    let (status, spot) = department.get("/flags?show=spot")?;
    check(
        status == 200 && spot.contains(&format!(r#"<tr id="flag-{flag_id}""#)) && spot.contains(&format!("/flags/{flag_id}/spot-check")),
        "设备部门的抽查清单里出现这条（可认可或退回重核）",
    )?;
    Ok(())
}
