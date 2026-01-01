//! 设备点检表电子化 —— 双端共用核心库（工单 #18 一期，Rust 重写）。
//!
//! 在双端架构里的位置：
//!   【手机 ─扫码→ 采集端（外网，ei-collector）】─摆渡包→ 模拟摆渡 ─→【主系统（内网，ei-main）】
//! 本库只放两端都要用、且与网页/进程无关的部分：业务日历与判定口径、摆渡包格式、任务队列、库迁移、照片证据。
//! 业务规则的出处一律注明 SPEC.md 条目号（需求文档），行为以 Python 版（主仓 common/）为标尺。

pub mod calendar;
pub mod contract;
pub mod db;
pub mod disk;
pub mod fault;
pub mod ferry_package;
pub mod item_rules;
pub mod photo;
pub mod security;
pub mod task_queue;
pub mod work_hours;

/// 从环境变量读路径，没设就用默认值（数据目录、摆渡目录等）。
pub fn env_path(name: &str, default: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var(name).ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| default.to_string()))
}

/// 从崩溃（panic）信息里取出说明文字。
pub fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        text.to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "没有说明".to_string()
    }
}
