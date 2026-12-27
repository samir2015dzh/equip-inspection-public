//! 后台左侧导航（工单 #67 ③，按设计稿分组：看板 / 点检与异常 / 计划 / 设备与模板 / 系统）。
//! 电脑上固定在左侧，手机上收进「菜单」抽屉；每项按权限显示，当前所在页高亮。
//! 这里只列入口与显示条件，画法在 base.html 与 static/app.css。

use crate::identity::Account;
use serde_json::{Value, json};

/// 一个入口：图标（static/icons.svg 里的名字）、文字、地址、需要的权限（任一即可；空 = 登录就能看）。
struct Item(&'static str, &'static str, &'static str, &'static [&'static str]);

const GROUPS: &[(&str, &[Item])] = &[
    (
        "看板",
        &[
            Item("grid", "完成情况", "/", &[]),
            Item("chart", "日/周/月报", "/reports", &[]),
            Item("cal", "点检月矩阵", "/matrix", &[]),
            Item("file", "报表任务", "/report-jobs", &[]),
        ],
    ),
    (
        "点检与异常",
        &[
            Item("list", "点检记录", "/records", &[]),
            Item("warn", "异常事件", "/events", &[]),
            Item("flag", "标红待复核", "/flags", &[]),
            Item("clock", "漏检与免检", "/missing", &[]),
            Item("list", "批量免检", "/exemption-batches", &["declare_shift_exceptions"]),
            Item("bell", "通知", "/notifications", &[]),
            // 有待处理的拦截记录时，没有处理权限的账号也看得到入口（与旧导航一致）
            Item("no", "拦截待处理", "/held", &["handle_held_records"]),
        ],
    ),
    (
        "计划",
        &[
            Item("cal", "保养与精度计划", "/maintenance-plans", &[]),
            Item("file", "点检月汇总包", "/monthly", &["monthly_package"]),
        ],
    ),
    (
        "设备与模板",
        &[
            Item("box", "设备名单", "/devices", &[]),
            Item("users", "班组", "/teams", &[]),
            Item("list", "点检模板", "/templates", &[]),
            Item("scan", "标签打印", "/labels", &["manage_qr_codes"]),
        ],
    ),
    (
        "系统",
        &[
            Item("gear", "采集端设置", "/collector-settings", &["maintain_fault_tags", "switch_collector_modules"]),
            Item("link", "摆渡导入", "/imports", &["view_ferry_log"]),
            Item("list", "队列", "/queue", &["view_queue"]),
            Item("chart", "数据库健康", "/db-health", &["view_queue"]),
            Item("chart", "上传耗时", "/upload-stats", &["view_upload_stats"]),
            Item("clock", "到期清理", "/retention", &["view_queue"]),
            Item("file", "备份与恢复", "/backup", &["manage_backup"]),
            Item("file", "操作留痕", "/audit", &["view_audit"]),
            Item("list", "试点对账", "/pilot", &["pilot_reconcile"]),
            Item("users", "身份映射", "/identities", &["manage_identities"]),
            Item("link", "API 令牌", "/api-tokens", &["manage_api_tokens"]),
        ],
    ),
];

/// 导航上的待办条数，都只数账号看得到的事业部（#88 ③④）。
#[derive(Debug, Clone, Copy, Default)]
pub struct Pending {
    /// 拦截待处理
    pub held: i64,
    /// 未处理通知；没有处理权限的账号不数（他点不掉，一直挂着数字只会让人习惯不看）
    pub notices: i64,
}

/// 给模板画导航用：按权限筛过的分组；path 所在的那一项标为当前页。
pub fn view(account: &Account, path: &str, pending: Pending) -> Value {
    // 最长匹配的入口算当前页（/devices/12 属于「设备名单」，首页只认「/」）
    let current = GROUPS
        .iter()
        .flat_map(|(_, items)| items.iter())
        .map(|item| item.2)
        .filter(|href| path == *href || (*href != "/" && path.starts_with(&format!("{href}/"))))
        .max_by_key(|href| href.len());
    let groups: Vec<Value> = GROUPS
        .iter()
        .filter_map(|(title, items)| {
            let shown: Vec<Value> = items
                .iter()
                .filter(|item| item.3.is_empty() || item.3.iter().any(|p| account.can(p)) || (item.2 == "/held" && pending.held > 0))
                .map(|item| {
                    let count = match item.2 {
                        "/held" => pending.held,
                        "/notifications" => pending.notices,
                        _ => 0,
                    };
                    let badge = (count > 0).then_some(count);
                    json!({"icon": item.0, "name": item.1, "href": item.2, "on": Some(item.2) == current, "badge": badge})
                })
                .collect();
            (!shown.is_empty()).then(|| json!({"title": title, "items": shown}))
        })
        .collect();
    json!(groups)
}
