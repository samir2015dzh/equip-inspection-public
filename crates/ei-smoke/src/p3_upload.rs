//! 冒烟「⑰ 上传耗时可测化」段（#20 三期第 5 块，#17 余项）。
//! 断言写法同 main.rs：每条前注释标出对应的 #20 验收点；本地（--local）与 compose 两种模式都要能跑（只走 HTTP，不碰本机文件）。
//!
//! 链路：前面各段已经在采集端做过冒烟提交（带铭牌照）→ 采集端为每次提交记一条请求体接收样本 → 后台心跳顺带捎上 →
//! 摆渡 → 主系统入库 → /upload-stats。这里等样本到达后核对页面与导出。Python 版没有这项（两边都新做），没有对应断言。

use super::{Browser, Run, SmokeCtx, check, first_capture, wait_until};

/// 本段入口。
pub(crate) fn run(_run: &Run, admin: &Browser, _ctx: &SmokeCtx) -> anyhow::Result<()> {
    // 分布页总表第一行：样本数（加粗）后面紧跟 P50
    let overall = r"<td><b>(\d+)</b></td><td>([^<]*)</td>";
    let (samples, p50) = wait_until("摆渡把上传耗时样本送到主系统", || {
        let (status, page) = admin.get("/upload-stats")?;
        if status != 200 {
            return Ok(None);
        }
        let samples: usize = first_capture(overall, &page).and_then(|n| n.parse().ok()).unwrap_or(0);
        let p50 = regex::Regex::new(overall).expect("正则").captures(&page).map(|c| c[2].to_string()).unwrap_or_default();
        Ok((samples >= 1).then_some((samples, p50)))
    })?;
    // #20 验收：冒烟提交之后，/upload-stats 页样本数 ≥1
    check(samples >= 1, &format!("上传耗时页：冒烟提交的耗时样本已随心跳摆渡到主系统（近 7 天 {samples} 条）"))?;
    // #20 验收：显示 P50（秒，两位小数；有样本就不是「—」）
    check(p50.parse::<f64>().is_ok(), &format!("上传耗时页显示接收时长 P50（{p50} 秒）"))?;
    let (_, page) = admin.get("/upload-stats?days=30")?;
    // #20 验收：近 1/7/30 天可选，分布表齐全（体积分档、并发分档、按小时峰值并发）
    check(
        page.contains("<b>近 30 天</b>") && page.contains("按请求体体积分档") && page.contains("按并发占用分档") && page.contains("按小时（厂区时间）的峰值并发"),
        "上传耗时页可切到近 30 天，体积分档、并发分档、按小时峰值并发三张表齐全",
    )?;
    let (status, file) = admin.get_bytes("/upload-stats.xlsx?days=7")?;
    // #20 验收：导出明细 xlsx（先记导出审计 EXPORT_UPLOAD_TIMINGS 才交文件）
    check(status == 200 && file.starts_with(b"PK"), "上传耗时明细可导出（xlsx）")?;
    Ok(())
}
