//! 磁盘余量（两端共用）：主系统告警接口、采集端心跳自检（工单 #65）用。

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

/// 剩余百分比（0–100，向下取整）；取不到返回 None。
pub fn free_percent(path: &std::path::Path) -> Option<i64> {
    let (total, available) = space(path)?;
    (total > 0).then(|| (available as f64 * 100.0 / total as f64) as i64)
}
