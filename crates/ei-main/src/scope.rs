//! 事业部范围（主系统，内网）：页面账号与只读 API 令牌共用的「能看哪些事业部」口径。
//!
//! 在双端架构里的位置：管理端页面（identity::Account）与对外只读 API（api_tokens::ApiToken）是两种来访者，
//! 但「事业部设备员只看本事业部（可兼管多个）、设备部门与管理员看全厂」这条过滤规则只能有一份（#5 第 1 条：
//! API 与页面口径同源）。两边都先转成 `Scope`，再交给 reporting 里的同一组取数函数。
//!   - 页面：事业部设备员 → 限定为其事业部；设备部门、管理员 → 全厂；
//!   - API：令牌绑定的事业部 → 限定；签发时显式勾选「全厂」→ 全厂（#5：不会因为漏选而变成全厂）。

use crate::identity::{Account, ROLE_DIVISION_STAFF};
use rusqlite::types::Value as SqlValue;

/// 可见的事业部范围。divisions 为 None = 全厂。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// 限定的事业部；None 表示全厂
    pub divisions: Option<Vec<String>>,
}

impl Scope {
    /// 全厂范围。
    pub fn whole_factory() -> Scope {
        Scope { divisions: None }
    }

    /// 限定若干事业部（空列表 = 什么都看不到）。
    pub fn divisions(divisions: Vec<String>) -> Scope {
        Scope { divisions: Some(divisions) }
    }

    /// 页面账号的范围：事业部设备员限定其事业部，其余角色全厂。
    pub fn of_account(account: &Account) -> Scope {
        if account.role == ROLE_DIVISION_STAFF { Scope::divisions(account.divisions.clone()) } else { Scope::whole_factory() }
    }

    /// 是否全厂。
    pub fn is_whole_factory(&self) -> bool {
        self.divisions.is_none()
    }

    /// 某事业部是否在范围内。
    pub fn can_see(&self, division: &str) -> bool {
        self.divisions.as_ref().is_none_or(|list| list.iter().any(|d| d == division))
    }

    /// SQL 过滤片段：限定范围时追加「AND 列 IN (…)」，全厂为空串；限定为空列表时「AND 0」（一条都不给）。
    pub fn sql(&self, column: &str) -> (String, Vec<SqlValue>) {
        match &self.divisions {
            None => (String::new(), Vec::new()),
            Some(list) if list.is_empty() => (" AND 0".into(), Vec::new()),
            Some(list) => {
                let marks = vec!["?"; list.len()].join(",");
                (format!(" AND {column} IN ({marks})"), list.iter().map(|d| SqlValue::Text(d.clone())).collect())
            }
        }
    }

    /// 范围说明文字（全厂 / 事业部列表）。
    pub fn text(&self) -> String {
        match &self.divisions {
            None => "全厂".into(),
            Some(list) => list.join("、"),
        }
    }

    /// 取数层第二道防线（#29①，参照 #37 CMMS CompanyAudit 归属复核）：在数据访问层再断言一次目标事业部在当前范围内，
    /// 即使上层路由漏了校验，越权读写也会在取数/落库前被直接拒绝。
    pub fn assert_division(&self, division: &str) -> anyhow::Result<()> {
        anyhow::ensure!(self.can_see(division), "越权拒绝：事业部「{division}」不在当前范围（{}）内", self.text());
        Ok(())
    }
}

/// 批次归属第二道防线（#29①）：导入批次只允许发起人本人或拥有全局模板管理权限的管理员查看与提交。
pub fn batch_owner_allowed(created_by: &str, actor: &str, is_admin: bool) -> bool {
    is_admin || (!actor.is_empty() && created_by == actor)
}

/// PostgreSQL 写法（#43；迁移期间与本文件并存）。
pub mod pg;
