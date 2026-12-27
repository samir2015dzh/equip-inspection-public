//! 冒烟「⑬ 模板导入可视化核对」段（#20 三期，#10 第 1、4、6 条与 #10 裁定第 3 条）。
//! 断言写法同 main.rs：每条前注释标出对应的口径或 #20 验收点；本地（--local）与 compose 两种模式都要能跑
//! （只经页面 HTTP 驱动，不依赖本地文件）。
//! 第 ① 段的「上传 → 核对页 → 发布 → 历史版本页」也用本文件的 draft_form_fields / submit_draft 取表单、提交。
//!
//! 本段对现行模板的改动都会还原：改必填发布后再发布一版改回；删项只验证被拦，随后放弃草稿——后续各段仍按原样填报。

use super::{Browser, Run, SmokeCtx, check, first_capture, html_unescape};
use anyhow::anyhow;
use regex::Regex;
use reqwest::blocking::multipart;

/// 从模板核对编辑页取出逐项输入框的现值（文本框、下拉框、勾选框），原样回填。
pub(crate) fn draft_form_fields(page: &str) -> anyhow::Result<Vec<(String, String)>> {
    let row_count = first_capture(r#"name="row_count"[^>]*value="(\d+)""#, page).ok_or_else(|| anyhow!("核对页上找不到 row_count"))?;
    let seen_at = first_capture(r#"name="seen_at" value="([^"]+)""#, page).ok_or_else(|| anyhow!("核对页上找不到 seen_at"))?;
    let mut fields = vec![("row_count".to_string(), row_count), ("seen_at".to_string(), html_unescape(&seen_at))];
    let name_pattern = Regex::new(r#"name="(r\d+_\w+)""#)?;
    let value_pattern = Regex::new(r#"value="([^"]*)""#)?;
    for tag in Regex::new(r"<input[^>]+>")?.find_iter(page).map(|m| m.as_str()) {
        let Some(name) = name_pattern.captures(tag).map(|c| c[1].to_string()) else { continue };
        let value = value_pattern.captures(tag).map(|c| html_unescape(&c[1])).unwrap_or_default();
        if tag.contains(r#"type="checkbox""#) {
            if tag.contains(" checked") {
                fields.push((name, value));
            }
        } else {
            fields.push((name, value));
        }
    }
    let option_pattern = Regex::new(r#"<option value="([^"]+)" selected"#)?;
    for select in Regex::new(r#"(?s)<select name="(r\d+_\w+)"[^>]*>(.*?)</select>"#)?.captures_iter(page) {
        let chosen = option_pattern.captures(&select[2]).map(|c| c[1].to_string()).unwrap_or_default();
        fields.push((select[1].to_string(), chosen));
    }
    Ok(fields)
}

/// 以 action（save/publish/discard）提交核对页表单，返回（状态, 页面, 最终地址）。
pub(crate) fn submit_draft(admin: &Browser, draft_path: &str, action: &str, fields: &[(String, String)]) -> anyhow::Result<(u16, String, String)> {
    let mut form = multipart::Form::new().text("csrf_token", admin.csrf(draft_path)?).text("action", action.to_string());
    for (name, value) in fields {
        form = form.text(name.clone(), value.clone());
    }
    admin.post_form(draft_path, form)
}

/// 取某行（按名称）的行前缀 r{n}_。
fn row_prefix(fields: &[(String, String)], item_name: &str) -> Option<String> {
    fields.iter().find(|(k, v)| k.ends_with("_name") && v == item_name).map(|(k, _)| k.trim_end_matches("name").to_string())
}

/// 以现行版本起草，返回（草稿地址, 核对页）。
fn draft_from_current(admin: &Browser, template_id: &str) -> anyhow::Result<(String, String)> {
    let form = multipart::Form::new().text("csrf_token", admin.csrf("/templates")?);
    let (status, page, _) = admin.post_form(&format!("/templates/{template_id}/edit"), form)?;
    anyhow::ensure!(status == 200, "以现行版本起草失败（状态 {status}）");
    let path = first_capture(r#"action="(/templates/drafts/\d+)" id="draft-form""#, &page).ok_or_else(|| anyhow!("核对页上找不到草稿地址"))?;
    Ok((path, page))
}

/// 本段入口。
pub(crate) fn run(_run: &Run, admin: &Browser, ctx: &SmokeCtx) -> anyhow::Result<()> {
    // #20 验收（#10 第 6 条）：以现行版本为底起草，进核对编辑页（逐项可改 + 手机预览），发布前不生效
    let (draft_path, page) = draft_from_current(admin, &ctx.template_id)?;
    check(
        page.contains("已按现行版本起草") && page.contains(r#"id="phone-preview""#) && page.contains("数值带范围") && page.contains("发布为新版本"),
        "以现行版本起草：进入核对编辑页（逐项可改、带手机预览）",
    )?;
    // 找一个要填值的项（数值/文字；打勾项的「必填」无意义）
    let mut fields = draft_form_fields(&page)?;
    let target = fields
        .iter()
        .find(|(k, v)| k.ends_with("_fill_kind") && v != "check")
        .map(|(k, _)| k.trim_end_matches("fill_kind").to_string())
        .ok_or_else(|| anyhow!("样例模板里没有数值/文字项"))?;
    let target_name = fields.iter().find(|(k, _)| *k == format!("{target}name")).map(|(_, v)| v.clone()).unwrap_or_default();
    let was_required = fields.iter().any(|(k, _)| *k == format!("{target}required"));
    fields.retain(|(k, _)| *k != format!("{target}required"));
    if !was_required {
        fields.push((format!("{target}required"), "1".into()));
    }
    // #20 验收（#10 第 1 条）：改一项必填后发布为新版本（版本号 + 变更摘要），跳到历史版本页
    let (status, body, _) = submit_draft(admin, &draft_path, "publish", &fields)?;
    let version = first_capture(r"已发布为 v(\d+)", &body);
    check(
        status == 200 && version.is_some() && body.contains(&format!("改动「{target_name}」")) && body.contains("历史版本"),
        &format!("改「{target_name}」必填后发布为新版本 v{}，历史版本页列出变更", version.clone().unwrap_or_default()),
    )?;
    // 还原必填（再发布一版），后续各段的填报口径不受本段影响
    let (restore_path, restore_page) = draft_from_current(admin, &ctx.template_id)?;
    let mut restore = draft_form_fields(&restore_page)?;
    if let Some(prefix) = row_prefix(&restore, &target_name) {
        restore.retain(|(k, _)| *k != format!("{prefix}required"));
        if was_required {
            restore.push((format!("{prefix}required"), "1".into()));
        }
    }
    let (status, body, _) = submit_draft(admin, &restore_path, "publish", &restore)?;
    check(status == 200 && body.contains("已发布为 v"), "再发布一版还原必填：同名项沿用稳定编号，版本号递增")?;

    // #20 验收（#10 第 4 条、裁定第 3 条）：删项时要删的项上有未关闭事件，发布被拦并逐条列出三种处置
    let (draft_path, page) = draft_from_current(admin, &ctx.template_id)?;
    let original = draft_form_fields(&page)?;
    // 先把所有行勾「删」保存一下（不发布），从页面预先列出的挡发布事件里找冒烟设备上那一项
    let mut all_deleted = original.clone();
    for (name, _) in original.iter().filter(|(k, _)| k.ends_with("_name")) {
        all_deleted.push((name.trim_end_matches("name").to_string() + "delete", "1".into()));
    }
    let (_, saved, _) = submit_draft(admin, &draft_path, "save", &all_deleted)?;
    let blocked_item = first_capture(&format!(r"<tr><td>{} [^<]*</td><td>([^<]+)</td>", regex::escape(&ctx.device_code)), &saved).map(|n| html_unescape(&n));
    match blocked_item.as_deref().and_then(|name| row_prefix(&original, name).map(|p| (name.to_string(), p))) {
        Some((item_name, prefix)) => {
            // 上面刚保存过一次：带上保存后那一页的「最近保存时刻」，不然会按「别人又存过」拦下
            let mut one_deleted = original.clone();
            one_deleted.retain(|(name, _)| name != "seen_at");
            one_deleted.extend(draft_form_fields(&saved)?.into_iter().filter(|(name, _)| name == "seen_at"));
            one_deleted.push((format!("{prefix}delete"), "1".into()));
            let (status, body, _) = submit_draft(admin, &draft_path, "publish", &one_deleted)?;
            check(
                status == 409
                    && body.contains("发布被拦下")
                    && body.contains(&ctx.device_code)
                    && body.contains("/events?state=open")
                    && body.contains("migrate-event")
                    && body.contains("因删项行政关闭"),
                &format!("删「{item_name}」：冒烟设备该项有未关闭异常事件，发布被拦（409）并列出三种处置"),
            )?;
        }
        None => println!("  · 冒烟设备此刻没有挂在模板点检项上的未关闭异常事件（可能已被前面各段处置），跳过删项拦截断言"),
    }
    // 放弃草稿：现行模板不受影响
    let (status, body, _) = submit_draft(admin, &draft_path, "discard", &original)?;
    check(status == 200 && body.contains("已放弃草稿"), "放弃删项草稿，现行模板不受影响")?;
    Ok(())
}
