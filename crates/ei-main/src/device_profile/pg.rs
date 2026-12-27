//! 设备附加列的 PostgreSQL 读写（工单 #61；表结构第 13 版 devices 新增五列）。
//! `save` 只在 `pg::write_tx` 的事务体里调，已有设备须先由调用方锁住（写操作规矩三）；刚在本事务里建的新行不用锁。

use super::DeviceProfile;
use postgres::{GenericClient, Row, Transaction};
use std::collections::HashMap;

const COLUMNS: &str = "special_care, model, maker, made_on, cnc";

/// 由查询行构造；offset = 第一列的位置（列序见 COLUMNS）。
fn from_row(row: &Row, offset: usize) -> anyhow::Result<DeviceProfile> {
    Ok(DeviceProfile {
        special_care: row.try_get::<_, i64>(offset)? != 0,
        model: row.try_get(offset + 1)?,
        maker: row.try_get(offset + 2)?,
        made_on: row.try_get(offset + 3)?,
        cnc: row.try_get::<_, i64>(offset + 4)? != 0,
    })
}

/// 一台设备的现值。
pub fn load(db: &mut impl GenericClient, device_id: i64) -> anyhow::Result<DeviceProfile> {
    from_row(&db.query_one(&format!("SELECT {COLUMNS} FROM devices WHERE id=$1"), &[&device_id])?, 0)
}

/// 若干台设备的现值（{设备 id: 现值}）。
pub fn load_many(db: &mut impl GenericClient, ids: &[i64]) -> anyhow::Result<HashMap<i64, DeviceProfile>> {
    db.query(&format!("SELECT id, {COLUMNS} FROM devices WHERE id = ANY($1)"), &[&ids])?
        .iter()
        .map(|row| Ok((row.try_get(0)?, from_row(row, 1)?)))
        .collect()
}

/// 整体写入新值。
pub fn save(tx: &mut Transaction<'_>, device_id: i64, profile: &DeviceProfile) -> anyhow::Result<()> {
    tx.execute(
        "UPDATE devices SET special_care=$1, model=$2, maker=$3, made_on=$4, cnc=$5 WHERE id=$6",
        &[&(profile.special_care as i64), &profile.model, &profile.maker, &profile.made_on, &(profile.cnc as i64), &device_id],
    )?;
    Ok(())
}
