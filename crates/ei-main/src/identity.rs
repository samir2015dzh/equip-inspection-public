//! 管理端身份与授权（主系统，内网）：信任 Authelia 认证网关传来的身份，应用内做「身份 → 角色/事业部」映射（#3）。
//!
//! 在双端架构里的位置：只管主系统（管理端）。采集端不经过 Authelia、不建账号——操作者扫码即填（业务规格 第 3 条）。
//!
//! 分工（项目方 2026-12-11 定：认证归 Authelia、授权归应用）：
//!   - 认证（你是谁、密码、失败锁定、会话过期）全部由 Authelia 承担；网关（nginx）把用户名放进请求头 Remote-User 转给主系统；
//!   - 授权由映射表决定：管理员在「身份映射」页维护「用户名 → 角色（管理员/设备部门/事业部设备员）+ 事业部（设备员可兼管多个）」；
//!     映射【每请求实时查库】，改了立即生效；
//!   - 已认证但没有映射（或映射已停用）的用户：只给无权限页，不默认放行任何页面。
//! 信任边界：只有网关能设置身份请求头。网关每次转发还带共享口令头 X-Auth-Gateway-Secret（AUTH_GATEWAY_SECRET），
//! 口令不符（常量时间比较）的身份头一律不信——防止内部网络里别的容器伪造身份头直连主系统。
//! 后台权限三层（业务规格「其他已讨论要点·权限」）：事业部设备员（本事业部）/ 设备部门（全部）/ 管理员。


/// 网关转发身份用的请求头（Authelia 官方 nginx 集成的默认头名）。
pub const USER_HEADER: &str = "remote-user";
/// 网关与主系统之间的共享口令请求头。
pub const GATEWAY_SECRET_HEADER: &str = "x-auth-gateway-secret";

/// 角色：管理员。
pub const ROLE_ADMIN: &str = "管理员";
/// 角色：设备部门（看全部）。
pub const ROLE_DEPARTMENT: &str = "设备部门";
/// 角色：事业部设备员（只看本事业部）。
pub const ROLE_DIVISION_STAFF: &str = "事业部设备员";
/// 全部角色。
pub const ROLES: [&str; 3] = [ROLE_ADMIN, ROLE_DEPARTMENT, ROLE_DIVISION_STAFF];

/// 权限 → 允许的角色。
/// 事业部设备员拿到的权限一律只作用于本事业部设备（由 `can_see_division` 在服务端强制，越权一律 404）。
const PERMISSIONS: &[(&str, &[&str])] = &[
    ("manage_templates", &[ROLE_ADMIN]),                                         // 模板导入（管理员）
    ("maintain_device_list", &[ROLE_ADMIN, ROLE_DIVISION_STAFF]),                // 设备增改/Excel 导入
    ("set_shift_plan", &[ROLE_ADMIN, ROLE_DEPARTMENT, ROLE_DIVISION_STAFF]),      // 应检班次（第 9 条）
    ("set_device_status", &[ROLE_ADMIN, ROLE_DEPARTMENT, ROLE_DIVISION_STAFF]),   // 闲置/封存/停运（第 8 条①）
    ("manage_teams", &[ROLE_ADMIN, ROLE_DEPARTMENT, ROLE_DIVISION_STAFF]),        // 建班组、设备归属班组（第 9 条）
    ("manage_qr_codes", &[ROLE_ADMIN, ROLE_DEPARTMENT, ROLE_DIVISION_STAFF]),     // 标签打印/补打、令牌作废重发（#6 第 3 条：设备员管本事业部）
    ("review_flags", &[ROLE_DEPARTMENT, ROLE_DIVISION_STAFF]),                    // 标红复核（第 2 条：部门与本事业部设备员）
    ("maintain_abnormal_events", &[ROLE_DEPARTMENT, ROLE_DIVISION_STAFF]),        // ERP 单号、确认恢复、误报作废（第 4 条）
    ("handle_held_records", &[ROLE_DEPARTMENT, ROLE_DIVISION_STAFF]),             // 拦截记录放行/作废（#8 第 2 条）
    ("declare_shift_exceptions", &[ROLE_DEPARTMENT, ROLE_DIVISION_STAFF]),        // 后台申报班次免检（第 8 条②，设备员与部门）
    ("handle_notifications", &[ROLE_ADMIN, ROLE_DEPARTMENT]),                     // 处理系统内通知
    ("publish_config", &[ROLE_ADMIN]),                                            // 手动重发采集端配置包
    ("view_ferry_log", &[ROLE_ADMIN, ROLE_DEPARTMENT]),                           // 摆渡导入流水（含全厂）
    ("view_queue", &[ROLE_ADMIN, ROLE_DEPARTMENT]),                               // 队列状态
    ("manage_identities", &[ROLE_ADMIN]),                                         // 身份映射
    ("manage_api_tokens", &[ROLE_ADMIN]),                                         // 只读 API 令牌签发/吊销、看调用审计（#5）
    ("manage_backup", &[ROLE_ADMIN]),                                             // 备份设置、立即备份、恢复（#7 第 6 条：仅管理员）
    ("restore_device", &[ROLE_ADMIN]),                                            // 停用（报废）设备恢复、重发令牌（#11 第 7 条：管理员侧入口）
    // ---- #20 三期 ----
    ("correct_records", &[ROLE_ADMIN, ROLE_DEPARTMENT, ROLE_DIVISION_STAFF]),     // 跨班后台更正（业务规格 第 5 条）
    ("query_records", &[ROLE_DEPARTMENT, ROLE_DIVISION_STAFF]),                   // 「有疑问」标记与跟进
    ("post_close_revision", &[ROLE_ADMIN, ROLE_DEPARTMENT]),                      // 封账后期后修订单（第 7 条：修订走修订版不静默改写）
    ("transfer_device", &[ROLE_ADMIN, ROLE_DEPARTMENT]),                          // 设备跨事业部调拨
    ("grant_device_history", &[ROLE_ADMIN]),                                      // 调拨前历史可见权（管理员显式配置）
    ("monthly_package", &[ROLE_ADMIN, ROLE_DEPARTMENT]),                          // 全厂点检月汇总包（第 7、10 条）
    ("view_audit", &[ROLE_ADMIN, ROLE_DEPARTMENT]),                               // 操作留痕与导出审计只读查看（#11 第 1 条）
    ("spot_check_flags", &[ROLE_DEPARTMENT]),                                     // 抽查事业部已闭环的低/中危标红（#11 第 3 条）
    ("set_plate_waiver", &[ROLE_DEPARTMENT, ROLE_DIVISION_STAFF]),                // 铭牌损毁临时豁免期（#11 第 6 条）
    ("manage_pilot", &[ROLE_ADMIN]),                                              // 设备试点标签（#11 第 8 条）
    ("pilot_reconcile", &[ROLE_ADMIN, ROLE_DEPARTMENT]),                          // 纸电双轨对账（#11 第 8 条）
    ("view_upload_stats", &[ROLE_ADMIN, ROLE_DEPARTMENT]),                        // 上传耗时分布（#20 第 5 块，#17 余项）
    // ---- #21 收官补遗批 ----
    ("maintain_fault_tags", &[ROLE_ADMIN, ROLE_DEPARTMENT, ROLE_DIVISION_STAFF]),  // 故障快捷标签（#12 裁定②：设备员维护本事业部）
    ("switch_collector_modules", &[ROLE_ADMIN, ROLE_DEPARTMENT, ROLE_DIVISION_STAFF]), // 采集端「异常补充上报」模块开关（#35 起各事业部各一个：设备员管本事业部）
    // ---- #38 保养与精度检测计划（看计划不设权限，按事业部范围过滤）----
    ("report_maintenance_plans", &[ROLE_DEPARTMENT, ROLE_DIVISION_STAFF]), // 上报/撤回计划、导入上次精度检测时间（设备员管本事业部）
    ("manage_maintenance_quotas", &[ROLE_ADMIN, ROLE_DEPARTMENT]), // 一级保养年度指标、精度检测间隔阈值与出表时点
    // ---- #61 出表版式（各张表谁能看到页面谁就能导出，按事业部范围过滤；这里只有设置要权限）----
    ("manage_shift_hours", &[ROLE_ADMIN, ROLE_DEPARTMENT]), // 每班工作时间（算停运时间用，影响全厂报表）
    // ---- #55 照片原图收紧 ----
    // 下载照片原图（看图一律只给重新编码过的工作副本，原图来自外网、可能被做过手脚）。
    // 项目方 2026-12-15 定先只给系统管理员，2026-12-16 定也给设备部门（原话「也给设备部门」）；事业部设备员不给。
    // 要再调整只改这一行（页面链接与服务端校验都按它走）。设备部门照常受记录可见范围约束，每次下载照常留痕。
    ("download_original_photos", &[ROLE_ADMIN, ROLE_DEPARTMENT]),
];

/// 已登录账号（每请求实时由映射表得出）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct Account {
    /// Authelia 用户名
    pub username: String,
    /// 显示名
    pub display_name: String,
    /// 角色
    pub role: String,
    /// 事业部（只有事业部设备员有）
    pub divisions: Vec<String>,
}

impl Account {
    /// 是否有某项权限。
    pub fn can(&self, permission: &str) -> bool {
        PERMISSIONS.iter().any(|(name, roles)| *name == permission && roles.contains(&self.role.as_str()))
    }

    /// 是否能看/管某事业部的设备（设备部门与管理员看全部）。
    pub fn can_see_division(&self, division: &str) -> bool {
        self.role != ROLE_DIVISION_STAFF || self.divisions.iter().any(|d| d == division)
    }

    /// 范围说明。
    pub fn scope_text(&self) -> String {
        if self.role == ROLE_DIVISION_STAFF { self.divisions.join("、") } else { "全厂".into() }
    }
}

/// 认证结果。
#[derive(Debug)]
pub enum AuthOutcome {
    /// 映射有效
    Allowed(Account),
    /// 没有身份头或网关口令不符（401）
    Unauthenticated,
    /// 已认证但没有开通映射或已停用（403）
    NoMapping(String),
}

/// 常量时间比较：比较耗时与首个不同字节的位置无关，防止按耗时猜口令。
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
