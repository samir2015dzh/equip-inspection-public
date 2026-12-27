//! 认备份盘：备份目录是不是上次用的那块盘，盘没挂上时不往里写。
//!
//! 在双端架构里的位置：只有备份进程和 `main backup` 命令行用。生成备份点、抄归档包之前先问一句，备份进程报到时也问一句好让页面告警。
//!
//! 为什么要有：备份盘掉了、重启后没挂上时，挂载点只是系统盘上的一个空目录，照样能写。不认盘的话，备份会一份份写进系统盘还报「成功」，
//! 直到系统盘写满，或者哪天真要恢复时才发现备份盘上什么都没有。
//!
//! 怎么认：第一次往一个目录里备份时，在里面放一个标识文件（随机编号），同时把编号记进备份操作库；以后每次写之前两边对得上才写。
//! 不看设备号、挂载表：设备号重启后会变，挂载方式各处不同（本机盘、网络盘、容器卷），放一个文件哪种都管用。
//!
//! 边界：第一次备份时盘就没挂上，程序无从知道（首次安装说明里要先确认盘挂好，见 docs/deploy.md）；之后再挂上真盘，标识对不上，照样会提醒。

use super::*;

/// 备份盘标识文件名（在备份目录下）。
pub const DISK_ID_FILE: &str = "backup-disk-id.txt";

/// 备份操作库里记标识的状态键：前缀 + 备份目录。按目录记，在备份设置里换到另一个目录算头一回用。
fn state_key(location: &Path) -> String {
    format!("_disk_id:{}", location.display())
}

/// 备份目录里的标识；没有这个文件（或目录都不在）返回 None。
fn read_id(location: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(location.join(DISK_ID_FILE)) {
        Ok(text) => Ok(text.lines().map(str::trim).find(|line| !line.is_empty() && !line.starts_with('#')).map(String::from)),
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(None),
        Err(error) => Err(anyhow::Error::from(error).context(format!("读备份盘标识 {}", location.join(DISK_ID_FILE).display()))),
    }
}

/// 现在能不能往备份目录里写：能（或头一回用这个目录）返回 None，不能返回给人看的原因与办法。只读，每次写之前都可以问。
pub fn problem(ops: &Connection, location: &Path) -> anyhow::Result<Option<String>> {
    let Some(expected) = get_state(ops, &state_key(location))? else { return Ok(None) };
    let why = match read_id(location) {
        Ok(Some(found)) if found == expected => return Ok(None),
        Ok(Some(_)) => "里的备份盘标识和以前的不一样，挂上的可能不是原来那块盘".to_string(),
        Ok(None) => "里没有以前留下的备份盘标识，多半是备份盘没挂上".to_string(),
        Err(error) => format!("里的备份盘标识读不出来（{error:#}），备份盘可能出了故障"),
    };
    Ok(Some(format!(
        "备份目录 {} {why}。为免写到系统盘上，先不往里写。请到服务器上看备份盘，挂好后会自动补做一份；\
         确实换了新盘，就在服务器上执行一次 equip-inspection main backup run --new-disk",
        location.display()
    )))
}

/// 认下这块盘：标识文件没有就放一个，把编号记进操作库。生成备份点时在 [`problem`] 通过、目录建好之后调。
pub fn adopt(ops: &Connection, location: &Path) -> anyhow::Result<()> {
    let id = match read_id(location)? {
        Some(id) => id,
        None => {
            let id = hex::encode(rand::random::<[u8; 16]>());
            let text = format!("# 点检系统的备份盘标识：程序靠它认出备份盘挂没挂上，请不要删、不要改。\n{id}\n");
            crate::durable_fs::replace_durably(&location.join(DISK_ID_FILE), text.as_bytes()).context("在备份目录里放备份盘标识")?;
            id
        }
    };
    if get_state(ops, &state_key(location))?.as_deref() != Some(id.as_str()) {
        set_state(ops, &state_key(location), &id)?;
    }
    Ok(())
}

/// 忘掉记着的标识（人确认换了新盘）：下一次备份按头一回用这个目录算，重新认盘。
pub fn forget(ops: &Connection, location: &Path) -> rusqlite::Result<()> {
    ops.execute("DELETE FROM backup_settings WHERE key=?", [state_key(location)])?;
    Ok(())
}
