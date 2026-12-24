//! 设备锁（写操作规矩三、五）。
//!
//! 口径：写某台设备的点检账（提交版本链、漏检结论、免检）或异常事件链前，先在事务开头锁住这台设备的档案行；
//! 一个事务要动多台设备时，按设备号升序一次锁齐。所有写路径都按「设备行升序 → 设备名下的行 → 全厂共用行（如点检月汇总包）最后」
//! 的顺序拿锁，两条事务就不会互相等成死锁环；同一台设备上的「先查后改」（重算事件链、判漏检）也因此串行，不会两边各算一遍。
//!
//! 为什么用 `FOR NO KEY UPDATE` 行锁而不用咨询锁：
//!   - 行锁就落在设备档案行上，`pg_locks` 里看得见是哪台设备，`lock_timeout` 与死锁检测照常生效；
//!   - 不用另起一套键空间，也不受设备号超出 32 位的限制；
//!   - 不用 `FOR UPDATE`：外键插入（如插入 submissions 引用 devices）会给被引用行加 `FOR KEY SHARE`，
//!     `FOR UPDATE` 与它互斥，会把同设备的普通插入也挡住；`FOR NO KEY UPDATE` 与它不冲突，只与另一个设备锁、改设备档案互斥。
//! 设备档案行不删（只停用），锁的对象始终存在；传入不存在的设备号不报错，返回值里不含它，调用方自行判断。

use postgres::Transaction;

/// 锁一台设备，返回它是否存在。
pub fn lock_device(transaction: &mut Transaction<'_>, device_id: i64) -> anyhow::Result<bool> {
    Ok(!lock_devices(transaction, &[device_id])?.is_empty())
}

/// 按设备号升序锁多台设备（入参顺序、重复都无所谓），返回实际锁到的设备号（升序）。
pub fn lock_devices(transaction: &mut Transaction<'_>, device_ids: &[i64]) -> anyhow::Result<Vec<i64>> {
    let mut ids = device_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // ORDER BY 在加锁之前执行（计划里排序在 LockRows 之下），所以行锁按设备号升序逐个拿
    let rows = transaction.query("SELECT id FROM devices WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE", &[&ids])?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}
