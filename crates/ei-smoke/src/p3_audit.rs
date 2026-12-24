//! 冒烟「⑩ 操作留痕与导出审计、后台更正」段（#20 三期「审计」块；#11 第 1 条，业务规格 第 5 条）。
//!
//! 验收点：操作留痕页只读可见（管理员可看、事业部设备员 403）；月度矩阵导出后导出审计多一条；对冒烟记录尝试后台更正——
//! 冒烟记录多半尚在本班内，按 Python 口径断言当场给出的提示（本班内由操作者在采集端扫码自改）；已锁定记录的更正成功路径
//! 由单元测试（tests_audit.rs）覆盖。断言写法同 main.rs：每条前注释标出对应的 Python 断言或 #20 验收点；
//! 本地（--local）与 compose 两种模式都能跑（只经管理端页面，不碰本地专属的东西）。

use super::{AUTHELIA_DEMO_PASSWORD, Browser, Run, SmokeCtx, check, multipart};
use anyhow::anyhow;

/// 留痕页导出审计表里某导出种类的行数（按表格单元格计，不计筛选下拉框里的选项）。
fn export_rows_of(admin: &Browser, kind: &str) -> anyhow::Result<usize> {
    let (status, page) = admin.get("/audit")?;
    if status != 200 {
        return Err(anyhow!("操作留痕页打不开（状态 {status}）"));
    }
    Ok(page.matches(&format!("<td>{kind}</td>")).count())
}

/// 本段入口。
pub(crate) fn run(run: &Run, admin: &Browser, ctx: &SmokeCtx) -> anyhow::Result<()> {
    // #11 第 1 条：操作留痕页只读可见，写明只追加，没有任何修改入口
    let (status, page) = admin.get("/audit")?;
    check(
        status == 200 && page.contains("操作留痕与导出审计（只读）") && page.contains("只追加") && !page.contains("method=\"post\""),
        "操作留痕页只读可见（写明只追加，无修改入口）",
    )?;
    // 对应 Python：留痕页能看到前面各步的操作（如模板发布）
    check(page.contains("发布模板版本"), "操作留痕列出前面各步的后台操作（发布模板版本）")?;
    // #11 第 1 条：留痕页权限 view_audit，事业部设备员 403
    let mut staff = run.admin_browser()?;
    check(staff.login("staff_jj", AUTHELIA_DEMO_PASSWORD)?, "事业部设备员 staff_jj 登录成功")?;
    check(staff.get("/audit")?.0 == 403, "事业部设备员打不开操作留痕页（403）")?;

    // #11 第 1 条：月度矩阵导出先记导出审计再交文件
    let before = export_rows_of(admin, "月度矩阵导出")?;
    let day = ei_core::calendar::parse_date(&ctx.biz_date).ok_or_else(|| anyhow!("冒烟日期认不出：{}", ctx.biz_date))?;
    let month = ei_core::calendar::inspection_month_of(day).file_label();
    let (status, bytes) = admin.report_file(&format!("/matrix.xlsx?device_id={}&month={month}", ctx.device_id))?;
    check(status == 200 && bytes.starts_with(b"PK"), "月度矩阵导出成功")?;
    let after = export_rows_of(admin, "月度矩阵导出")?;
    check(after == before + 1, "矩阵导出后导出审计多一条（月度矩阵导出）")?;
    let (_, page) = admin.get("/audit")?;
    check(page.contains(&format!("设备 {}", ctx.device_code)), "导出审计写明数据范围（含设备编号）")?;

    // 业务规格 第 5 条：记录详情页有「有疑问」与「后台更正」两块
    let detail_path = format!("/records/{}", ctx.record_id);
    let (status, detail) = admin.get(&detail_path)?;
    check(status == 200 && detail.contains("有疑问（不阻塞统计，供复核跟进）"), "记录详情页有「有疑问」一块")?;
    // 对应 Python：本班内后台更正被拒，当场提示须由操作者在采集端扫码自改（或该版已不是当前版：只能以当前版为底更正）
    let form = multipart::Form::new()
        // 本班内详情页不出更正表单（只显示原因），口令从设备详情页取（同一 Cookie 双提交）
        .text("csrf_token", admin.csrf(&format!("/devices/{}", ctx.device_id))?)
        .text("reason", "冒烟：尝试后台更正");
    let (status, body, _) = admin.post_form(&format!("{detail_path}/correct"), form)?;
    check(
        status == 200
            && body.contains("未更正：")
            && (body.contains("内由操作者扫码自改") || body.contains("只能以当前版为底更正")),
        "冒烟记录尚在本班内：后台更正当场提示须在采集端扫码自改",
    )?;
    let (_, page) = admin.get("/audit")?;
    check(!page.contains("冒烟：尝试后台更正"), "被拒的更正不留任何改动痕迹（没有生成版本、没有留痕）")?;
    Ok(())
}
