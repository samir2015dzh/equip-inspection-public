//! 冒烟「⑭ 点检月汇总包」段（#20 三期；业务规格 第 7、10 条）。
//! 断言写法同 main.rs：每条前注释标出对应的 Python 断言或 #20 验收点；本地（--local）与 compose 两种模式都要能跑
//! （只经管理端页面驱动，不碰本地专属的东西）。
//! 口径（Python main/views_monitoring.monthly）：汇总包 = 封账归档件，进行中的点检月不出包；所以对冒烟记录所在的点检月断言「还没封账」，
//! 再对上一点检月手动补出（冒烟环境里通常是空数据包；后台若已在 21 日封账时自动出过，则提示「已是最新版」），断言可下载、文件头为 PK。

use super::{Browser, Run, SmokeCtx, check, wait_until};
use ei_core::calendar::{InspectionMonth, inspection_month_of};
use reqwest::blocking::multipart;

/// 在 /monthly 页提交一次「手动补出」，返回页面文字（登记成报表任务的，返回做完后的任务页文字）。
fn request_package(admin: &Browser, date: &str) -> anyhow::Result<String> {
    let csrf = admin.csrf("/monthly")?;
    let form = multipart::Form::new().text("csrf_token", csrf).text("date", date.to_string());
    let (_, body, _) = admin.post_form("/monthly", form)?;
    // 能出的补出在后台报表车道做（主系统 #43 第 5 条）：跳到任务页，等做完取结论；当场不出的（未封账、已是最新等）就是本页提示
    Ok(match admin.wait_report_job(&body)? {
        Some((_, job)) => job,
        None => body,
    })
}

fn previous(month: &InspectionMonth) -> InspectionMonth {
    inspection_month_of(month.first_day.pred_opt().expect("合法日期"))
}

/// 本段入口。
pub(crate) fn run(_run: &Run, admin: &Browser, ctx: &SmokeCtx) -> anyhow::Result<()> {
    let (status, page) = admin.get("/monthly")?;
    // #20 验收：/monthly 页（权限 monthly_package）可打开
    check(status == 200 && page.contains("点检月汇总包") && page.contains("手动补出"), "管理员能打开「点检月汇总包」页")?;
    let record_day = chrono::NaiveDate::parse_from_str(&ctx.biz_date, "%Y-%m-%d")?;
    let current = inspection_month_of(record_day);
    let body = request_package(admin, &ctx.biz_date)?;
    // 对应 Python views_monitoring.monthly：未封账的点检月不出汇总包，当场提示「还没封账」
    check(body.contains("还没封账") && body.contains(&current.label()), "冒烟记录所在点检月（进行中）不出包，当场提示还没封账")?;
    // 上一点检月：21 日 06:00 前（封账时刻未到）再往前推一个月
    let mut month = previous(&current);
    let mut body = request_package(admin, &month.first_day.to_string())?;
    if body.contains("还没封账") {
        month = previous(&month);
        body = request_package(admin, &month.first_day.to_string())?;
    }
    // #20 验收：已结束（已封账）的点检月可手动补出；后台已自动出过时提示已是最新版，不重复出版本
    check(
        body.contains(&format!("已生成 点检月汇总_{}", month.file_label())) || body.contains("已是最新版 v") || body.contains("刚由后台生成"),
        &format!("上一点检月 {} 手动补出汇总包（或后台已出、不重复出）", month.label()),
    )?;
    let path = format!("/monthly/download/{}", month.file_label());
    let data = wait_until("汇总包可下载", || {
        let (status, data) = admin.get_bytes(&path)?;
        Ok((status == 200).then_some(data))
    })?;
    // #20 验收：下载得到的是 xlsx（Office Open XML 是 zip 包，文件头 PK）
    check(data.starts_with(b"PK"), "汇总包可下载，文件头为 PK（xlsx）")?;
    let (_, page) = admin.get("/monthly")?;
    // 业务规格 第 7 条：列表列出该点检月及其版本
    check(page.contains(&month.label()) && page.contains("封账版"), "汇总包列表列出该点检月与封账版 v1")?;
    Ok(())
}
