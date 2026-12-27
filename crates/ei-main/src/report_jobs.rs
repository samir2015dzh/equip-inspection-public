//! 报表车道（工单 #42，应 #43 第 5 条「请求线程里同步做重活」）：矩阵导出、标签 PDF、补出汇总包、名单导入确认
//! 异常清单导出（#88）由网页登记成后台任务，后台进程的报表车道执行，页面看进度、取结果。只有 PostgreSQL 版（[`pg`]）。
//!
//! 分工：
//!   - 本模块（#42）：车道与任务种类、登记（去重）、进度、结果文件的落位与下载路径、失败与拒做的区分、到期清理；
//!     后台进程里多一条报表车道（MAIN_REPORT_WORKERS 个执行者，默认 1），与导入、照片车道各领各的，重活再慢也不挡导入和照片。
//!   - [`handlers`]（#43）：每种任务具体怎么做（读数、生成文件、写库），以及网页的登记入口、进度页和下载。
//!
//! 为什么单开一条车道、默认 1 个执行者：这几样都是「一次读很多、算很久」的活（整月矩阵、几百张标签），
//! 放进导入车道会推迟摆渡导入，放在网页请求里会占住请求线程（#34 第 5 条）。1 个执行者时同一时刻只做一件，
//! 占 CPU 与连接都有上限；排队的在页面上看得到排第几、做到哪。要并行就调大 MAIN_REPORT_WORKERS。

use ei_core::task_queue::Lane;

/// 矩阵导出（点检矩阵 Excel）。
pub const TASK_REPORT_MATRIX: &str = "report_matrix_export";
/// 标签 PDF（二维码标签批量生成）。
pub const TASK_REPORT_LABEL_PDF: &str = "report_label_pdf";
/// 页面「补出汇总包」（手动重出点检月汇总包）。
pub const TASK_REPORT_MONTHLY_RESEND: &str = "report_monthly_resend";
/// 名单导入确认（设备名单导入的确认提交）。
pub const TASK_REPORT_ROSTER_CONFIRM: &str = "report_roster_confirm";
/// 点检表印刷版（一台设备一个点检月，#61）。
pub const TASK_REPORT_CHECK_FORM: &str = "report_check_form";
/// 年度点检汇总表（范围内全部设备 × 12 个点检月，#61）。
pub const TASK_REPORT_YEAR_SUMMARY: &str = "report_year_summary";
/// 异常事件清单（带页面筛选的 Excel，#88 ⑦）。
pub const TASK_REPORT_EVENTS: &str = "report_events_export";

/// 报表车道：上面七种。
pub const REPORT_LANE: Lane = Lane {
    name: "报表",
    kinds: &[
        TASK_REPORT_MATRIX,
        TASK_REPORT_LABEL_PDF,
        TASK_REPORT_MONTHLY_RESEND,
        TASK_REPORT_ROSTER_CONFIRM,
        TASK_REPORT_CHECK_FORM,
        TASK_REPORT_YEAR_SUMMARY,
        TASK_REPORT_EVENTS,
    ],
};

/// 结果文件保留时长（小时）：MAIN_REPORT_KEEP_HOURS，默认 72。到期连同登记行一起清掉。
pub fn keep_hours() -> i64 {
    std::env::var("MAIN_REPORT_KEEP_HOURS").ok().and_then(|v| v.trim().parse::<i64>().ok()).filter(|h| *h >= 1).unwrap_or(72)
}

pub mod handlers;
pub mod pg;
