//! 身份映射的 PostgreSQL 版（工单 #43）。
//!
//! 角色、权限表、网关口令常量时间比较都用 `super::`。认证每个网页请求都要查一次，
//! 所以账号与事业部一条语句取齐（列表页也一条取齐，不逐个账号再查）。
//! 并发：保存映射用 `ON CONFLICT … DO UPDATE`，同一用户名两人同时保存时第二个在该行上排队，按提交先后各成一次、各留痕一次，
//! 事业部列表随各自的事务整体替换，不会两份混在一起。

use super::{Account, AuthOutcome, ROLE_ADMIN, ROLE_DIVISION_STAFF, ROLES, constant_time_eq};
use crate::store::now_text;
use crate::store::pg::audit;
use postgres::{GenericClient, Row, Transaction};

/// 按请求头认出身份（每请求实时查库）。
pub fn authenticate(db: &mut impl GenericClient, gateway_secret: &str, user: Option<&str>, given_secret: Option<&str>) -> anyhow::Result<AuthOutcome> {
    let (Some(user), Some(given)) = (user.map(str::trim).filter(|u| !u.is_empty()), given_secret) else {
        return Ok(AuthOutcome::Unauthenticated);
    };
    if gateway_secret.is_empty() || !constant_time_eq(given.as_bytes(), gateway_secret.as_bytes()) {
        return Ok(AuthOutcome::Unauthenticated);
    }
    match find_mapping(db, user)? {
        Some((account, true)) => Ok(AuthOutcome::Allowed(account)),
        _ => Ok(AuthOutcome::NoMapping(user.to_string())),
    }
}

/// 账号与事业部一起取的列（事业部按字节序）。
const MAPPING_SELECT: &str = "SELECT m.username, m.display_name, m.role, m.active, m.note, COALESCE(m.updated_by,''), COALESCE(m.updated_at,''), \
     COALESCE(array_agg(d.division ORDER BY d.division) FILTER (WHERE d.division IS NOT NULL), '{}') \
     FROM identity_mappings m LEFT JOIN identity_mapping_divisions d ON d.username=m.username";

fn account_from_row(row: &Row) -> anyhow::Result<(Account, bool)> {
    let active: i64 = row.try_get(3)?;
    Ok((Account { username: row.try_get(0)?, display_name: row.try_get(1)?, role: row.try_get(2)?, divisions: row.try_get(7)? }, active != 0))
}

/// 查一个映射：（账号, 是否启用）。
pub fn find_mapping(db: &mut impl GenericClient, username: &str) -> anyhow::Result<Option<(Account, bool)>> {
    let sql = format!("{MAPPING_SELECT} WHERE m.username=$1 GROUP BY m.username");
    match db.query_opt(&sql, &[&username])? {
        Some(row) => Ok(Some(account_from_row(&row)?)),
        None => Ok(None),
    }
}

/// 全部映射（页面用）：（账号, 启用, 备注, 更新人, 更新时刻），按用户名字节序。
pub fn list_mappings(db: &mut impl GenericClient) -> anyhow::Result<Vec<(Account, bool, String, String, String)>> {
    let sql = format!("{MAPPING_SELECT} GROUP BY m.username ORDER BY m.username");
    db.query(&sql, &[])?
        .iter()
        .map(|row| {
            let (account, active) = account_from_row(row)?;
            Ok((account, active, row.try_get(4)?, row.try_get(5)?, row.try_get(6)?))
        })
        .collect()
}

/// 名单里现有的事业部（在用设备的归属），加上已经配给账号的：身份映射页的勾选项（#87 ⑨），按字节序。
pub fn known_divisions(db: &mut impl GenericClient) -> anyhow::Result<Vec<String>> {
    let sql = "SELECT division FROM devices WHERE retired_at IS NULL UNION SELECT division FROM identity_mapping_divisions ORDER BY 1";
    let mut names = db.query(sql, &[])?.iter().map(|row| Ok(row.try_get(0)?)).collect::<anyhow::Result<Vec<String>>>()?;
    names.sort();
    Ok(names)
}

/// 至少留一个启用的管理员（#87 ⑧）：这次改动要让 username 不再是启用的管理员时，别的启用管理员一个都没有就拒绝。
/// 先锁住全部启用管理员的行再看：两个管理员同时互相停用，第二个要等第一个提交、看到的是改完的结果，不会两边都成、一个不剩。
/// 建账号很少，锁的只是几行映射；平时每个请求认身份是普通读，不受影响。
fn ensure_admin_remains(tx: &mut Transaction<'_>, username: &str) -> anyhow::Result<()> {
    let admins: Vec<String> = tx
        .query("SELECT username FROM identity_mappings WHERE role=$1 AND active=1 ORDER BY username FOR UPDATE", &[&ROLE_ADMIN])?
        .iter()
        .map(|row| row.get(0))
        .collect();
    anyhow::ensure!(admins.iter().any(|name| name != username) || admins.is_empty(), "{username} 是最后一个启用的管理员，请先再设一个管理员");
    Ok(())
}

/// 新建或修改映射（留痕）。事业部设备员必须至少有一个事业部；其他角色不带事业部。
#[allow(clippy::too_many_arguments)]
pub fn save_mapping(
    tx: &mut Transaction<'_>,
    username: &str,
    role: &str,
    divisions: &[String],
    active: bool,
    display_name: &str,
    note: &str,
    actor: &str,
) -> anyhow::Result<()> {
    let username = username.trim();
    anyhow::ensure!(!username.is_empty(), "用户名不能为空");
    anyhow::ensure!(ROLES.contains(&role), "角色只能是 管理员/设备部门/事业部设备员");
    let divisions: Vec<String> = divisions.iter().map(|d| d.trim().to_string()).filter(|d| !d.is_empty()).collect();
    anyhow::ensure!(role != ROLE_DIVISION_STAFF || !divisions.is_empty(), "事业部设备员至少要选一个事业部");
    if role != ROLE_ADMIN || !active {
        ensure_admin_remains(tx, username)?;
    }
    tx.execute(
        "INSERT INTO identity_mappings(username, display_name, role, active, note, updated_by, updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7) \
         ON CONFLICT(username) DO UPDATE SET display_name=excluded.display_name, role=excluded.role, active=excluded.active, \
         note=excluded.note, updated_by=excluded.updated_by, updated_at=excluded.updated_at",
        &[&username, &display_name.trim(), &role, &(active as i64), &note.trim(), &actor, &now_text()],
    )?;
    tx.execute("DELETE FROM identity_mapping_divisions WHERE username=$1", &[&username])?;
    if role == ROLE_DIVISION_STAFF {
        tx.execute(
            "INSERT INTO identity_mapping_divisions(username, division) SELECT $1, unnest($2::text[]) ON CONFLICT DO NOTHING",
            &[&username, &divisions],
        )?;
    }
    audit(
        tx,
        actor,
        "身份映射变更",
        &format!("{username} → {role}{}（{}）", if divisions.is_empty() { String::new() } else { format!("·{}", divisions.join("、")) }, if active { "启用" } else { "停用" }),
    )?;
    Ok(())
}

/// 停用映射。
pub fn disable_mapping(tx: &mut Transaction<'_>, username: &str, actor: &str) -> anyhow::Result<()> {
    ensure_admin_remains(tx, username)?;
    let changed = tx.execute("UPDATE identity_mappings SET active=0, updated_by=$1, updated_at=$2 WHERE username=$3", &[&actor, &now_text(), &username])?;
    anyhow::ensure!(changed > 0, "没有 {username} 的映射");
    audit(tx, actor, "身份映射停用", username)?;
    Ok(())
}
