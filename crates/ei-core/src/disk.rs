//! 磁盘余量与整盘落盘（两端共用）：余量给主系统告警接口、采集端心跳自检（工单 #65）用，整盘落盘给主系统备份与恢复用。

/// 某个目录所在磁盘：(总字节, 可用字节)。取不到返回 None。
pub fn space(path: &std::path::Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let text = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY：text 是以 0 结尾的路径，stat 是本函数栈上的输出缓冲
        if unsafe { libc::statvfs(text.as_ptr(), &mut stat) } != 0 {
            return None;
        }
        let unit = stat.f_frsize as u64;
        Some((stat.f_blocks as u64 * unit, stat.f_bavail as u64 * unit))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let (mut available, mut total, mut free) = (0u64, 0u64, 0u64);
        // SAFETY：wide 以 0 结尾；三个输出参数都是本函数栈上的 u64
        let ok = unsafe { windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) };
        (ok != 0).then_some((total, available))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// 把 `path` 所在文件系统上所有还在系统缓存里的内容（文件和目录项）一次写到盘上，写不下去就报错。
///
/// 给「一口气写了几万、几十万个小文件」的场合用：逐个文件落盘在机械盘上每个要几毫秒到十几毫秒，几十万张照片要多等一两个小时；
/// 写完统一落一次，盘可以合并着写，快得多，效果一样。只写几个文件时用普通的逐个落盘就行。
#[cfg(target_os = "linux")]
pub fn sync_filesystem(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let handle = std::fs::File::open(path)?;
    // SAFETY：handle 在调用期间一直开着，syncfs 只读这个描述符
    if unsafe { libc::syncfs(handle.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// 正式部署只在 Linux 上（docs/deploy.md）；别的系统没有对应的接口，开发机上由系统自己择时落盘。
#[cfg(not(target_os = "linux"))]
pub fn sync_filesystem(_path: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

/// 剩余百分比（0–100，向下取整）；取不到返回 None。
pub fn free_percent(path: &std::path::Path) -> Option<i64> {
    let (total, available) = space(path)?;
    (total > 0).then(|| (available as f64 * 100.0 / total as f64) as i64)
}
