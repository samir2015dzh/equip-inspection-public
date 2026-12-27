//! 文件与目录的强制落盘（工单 #75）。
//!
//! 职责：给「先把文件写到盘上、再往库里登记它」的流程——摆渡导入存照片原图（`ferry_import::pg`）、照片处理存压缩副本
//! （`photos::pg`）、备份与恢复（`backup`、`restore`）——提供写文件、复制文件、建目录、同步目录、整盘落盘几个动作，每个动作返回时内容与目录项都已交到盘上。
//! 不这么做的话：数据库提交是强持久的（PostgreSQL 默认 `fsync=on, synchronous_commit=on`），照片文件却可能还只在系统缓存里，
//! 宿主机这时断电，账上有这张照片、盘上的文件却没了或是空的，而重新导入又会被提交编号去重挡成「重复」。
//!
//! 规矩：
//!   - 全是磁盘动作，一律在数据库写事务**之外**调（写事务要短，不许把落盘放进事务里）；
//!   - 先后由调用方保证：落盘成功之后才开登记的写事务；落盘失败按写文件失败处理——返回错误、不登记，由任务重试；
//!   - 文件落盘（`sync_all`）只保证内容与文件自身的属性，文件名这条目录项要对所在目录再落一次盘才保得住
//!     （`ei_core::ferry_package::sync_dir`，#26 同一做法；Windows 上目录由文件系统日志保障，那里直接算成功）；
//!   - 一批文件写进同一个目录时，目录落盘由调用方在这批写完后做一次，不必每个文件一次；
//!   - 备份、恢复一次可能写几十万个文件，散在几百个目录里：照常写，全部写完再调一次 [`sync_filesystem`]，之后才许报成功。
//!
//! 测试：每个动作做完都经过一个观察点（[`probe`]，只在测试编译里有），用例可以记下「哪个文件、哪个目录在什么时候落的盘」、
//! 也可以让某一步报错，用来断言落盘与登记的先后；正式编译里观察点不存在、没有任何开销。

use std::io::Write;
use std::path::{Path, PathBuf};

/// 把一段字节写成一个文件并落盘；`read_only` 为真时落盘前设成只读（原图只读归档，防误改）。
/// 文件已存在就覆盖（工作副本按固定路径覆盖写）。所在目录的落盘另调 [`sync_dir`]。
pub fn write_durably(path: &Path, data: &[u8], read_only: bool) -> std::io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    file.write_all(data)?;
    finish_file(file, path, read_only)
}

/// 把一个文件复制到另一处并落盘（跨卷挪不了、只能复制时用）；`read_only` 同 [`write_durably`]。
pub fn copy_durably(from: &Path, to: &Path, read_only: bool) -> std::io::Result<()> {
    let mut source = std::fs::File::open(from)?;
    let mut target = std::fs::File::create(to)?;
    std::io::copy(&mut source, &mut target)?;
    finish_file(target, to, read_only)
}

/// 设只读（如要）、落盘、过观察点。只读要在落盘之前设：落盘把文件属性一并交到盘上。
fn finish_file(file: std::fs::File, path: &Path, read_only: bool) -> std::io::Result<()> {
    if read_only {
        let mut permissions = file.metadata()?.permissions();
        permissions.set_readonly(true);
        file.set_permissions(permissions)?;
    }
    if real_sync_enabled() {
        file.sync_all()?;
    }
    drop(file);
    observed(SyncStep::File(path.to_path_buf()))
}

/// 把目录项落盘：目录里新写了文件、或文件改名挪进挪出之后调。
pub fn sync_dir(directory: &Path) -> std::io::Result<()> {
    if real_sync_enabled() {
        ei_core::ferry_package::sync_dir(directory)?;
    }
    observed(SyncStep::Dir(directory.to_path_buf()))
}

/// 把一个文件换成新内容并落盘：先写同目录的临时名、落盘、改名、目录落盘。任何时刻断电，读到的不是旧的一份就是新的一份，没有半截的。
/// 给「读的人随时会来读」的小文件用（公钥清单、备份盘标识等）。
pub fn replace_durably(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".part");
    let temporary = PathBuf::from(temporary);
    write_durably(&temporary, data, false)?;
    std::fs::rename(&temporary, path)?;
    match path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        Some(parent) => sync_dir(parent),
        None => Ok(()),
    }
}

/// 把 `path` 所在文件系统上写过的全部内容一次落盘（为什么不逐个文件落，见 `ei_core::disk::sync_filesystem`）。
pub fn sync_filesystem(path: &Path) -> std::io::Result<()> {
    if real_sync_enabled() {
        ei_core::disk::sync_filesystem(path)?;
    }
    observed(SyncStep::Filesystem(path.to_path_buf()))
}

/// 建目录（连同缺的上级）并把新建的每一级的目录项落盘；目录本来就在时什么都不做。
/// 新的点检月分区目录头一回出现时要这样建：只同步分区目录自己，它在上级目录里的那条目录项断电后仍可能丢。
pub fn create_dir_durably(directory: &Path) -> std::io::Result<()> {
    if directory.is_dir() {
        return Ok(());
    }
    // 从下往上数出缺了哪几级，建好后逐级同步它们的上级目录
    let missing: Vec<&Path> = directory.ancestors().take_while(|level| !level.as_os_str().is_empty() && !level.exists()).collect();
    std::fs::create_dir_all(directory)?;
    for level in missing.into_iter().rev() {
        if let Some(parent) = level.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            sync_dir(parent)?;
        }
    }
    Ok(())
}

/// 一步落盘动作（观察点上报的内容）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncStep {
    /// 这个文件的内容与属性已落盘
    File(PathBuf),
    /// 这个目录的目录项已落盘
    Dir(PathBuf),
    /// 这个路径所在文件系统上写过的内容已全部落盘
    Filesystem(PathBuf),
}

#[cfg(not(test))]
fn real_sync_enabled() -> bool {
    true
}

#[cfg(not(test))]
fn observed(_step: SyncStep) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
fn real_sync_enabled() -> bool {
    probe::real_sync_enabled()
}

#[cfg(test)]
fn observed(step: SyncStep) -> std::io::Result<()> {
    probe::report(step)
}

/// 测试用的观察点：按线程装一个观察函数，本线程里每做完一步落盘就调它一次；它返回错误时，这一步按落盘失败处理。
/// 另有一个全进程的开关可以关掉真正的落盘（只给手动跑的耗时对比用，量「不落盘时要多久」）。
#[cfg(test)]
pub(crate) mod probe {
    use super::SyncStep;
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, Ordering};

    type Observer = Box<dyn FnMut(&SyncStep) -> std::io::Result<()>>;

    thread_local! {
        static OBSERVER: RefCell<Option<Observer>> = const { RefCell::new(None) };
    }

    static REAL_SYNC_OFF: AtomicBool = AtomicBool::new(false);

    /// 装上观察函数，返回的守卫析构时卸掉（用例结束、中途失败都会卸）。
    pub(crate) fn observe(observer: impl FnMut(&SyncStep) -> std::io::Result<()> + 'static) -> Guard {
        OBSERVER.with(|slot| *slot.borrow_mut() = Some(Box::new(observer)));
        Guard
    }

    pub(crate) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            OBSERVER.with(|slot| *slot.borrow_mut() = None);
        }
    }

    pub(super) fn report(step: SyncStep) -> std::io::Result<()> {
        // 观察函数里可能又触发落盘（比如它去读库、读文件不会，但保险起见）：调用期间先取出来，不重入
        let Some(mut observer) = OBSERVER.with(|slot| slot.borrow_mut().take()) else { return Ok(()) };
        let outcome = observer(&step);
        OBSERVER.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_none() {
                *slot = Some(observer);
            }
        });
        outcome
    }

    pub(super) fn real_sync_enabled() -> bool {
        !REAL_SYNC_OFF.load(Ordering::Relaxed)
    }

    /// 关掉 / 打开真正的落盘（全进程）。只许手动跑的耗时对比用例用，用完必须打开。
    pub(crate) fn set_real_sync(enabled: bool) {
        REAL_SYNC_OFF.store(!enabled, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn journal() -> (std::rc::Rc<std::cell::RefCell<Vec<SyncStep>>>, probe::Guard) {
        let steps = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = steps.clone();
        let guard = probe::observe(move |step| {
            sink.borrow_mut().push(step.clone());
            Ok(())
        });
        (steps, guard)
    }

    #[test]
    fn 写文件_落盘后上报_只读照设_覆盖已有文件() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("a.bin");
        let (steps, _guard) = journal();
        write_durably(&path, b"first", false).expect("写");
        write_durably(&path, b"second", false).expect("覆盖");
        assert_eq!(std::fs::read(&path).expect("读"), b"second");
        assert!(!std::fs::metadata(&path).expect("属性").permissions().readonly());
        let locked = dir.path().join("b.bin");
        write_durably(&locked, b"photo", true).expect("写只读");
        assert!(std::fs::metadata(&locked).expect("属性").permissions().readonly());
        assert_eq!(*steps.borrow(), vec![SyncStep::File(path.clone()), SyncStep::File(path), SyncStep::File(locked)]);
    }

    #[test]
    fn 复制文件_内容相同_落盘后上报() {
        let dir = tempfile::tempdir().expect("临时目录");
        let (from, to) = (dir.path().join("from.bin"), dir.path().join("to.bin"));
        std::fs::write(&from, vec![7u8; 100_000]).expect("源文件");
        let (steps, _guard) = journal();
        copy_durably(&from, &to, true).expect("复制");
        assert_eq!(std::fs::read(&to).expect("读"), vec![7u8; 100_000]);
        assert!(std::fs::metadata(&to).expect("属性").permissions().readonly());
        assert_eq!(*steps.borrow(), vec![SyncStep::File(to)]);
    }

    #[test]
    fn 建目录_新建的每一级都同步上级目录_已有的目录不动() {
        let dir = tempfile::tempdir().expect("临时目录");
        let (steps, _guard) = journal();
        let deep = dir.path().join("photos").join("originals").join("2026-01");
        create_dir_durably(&deep).expect("建目录");
        assert!(deep.is_dir());
        assert_eq!(
            *steps.borrow(),
            vec![
                SyncStep::Dir(dir.path().to_path_buf()),
                SyncStep::Dir(dir.path().join("photos")),
                SyncStep::Dir(dir.path().join("photos").join("originals")),
            ],
            "从上往下：每个新建目录的上级各同步一次"
        );
        steps.borrow_mut().clear();
        create_dir_durably(&deep).expect("已有");
        assert!(steps.borrow().is_empty(), "目录本来就在，不用再同步");
        create_dir_durably(&dir.path().join("photos").join("originals").join("2026-02")).expect("同级再建一个");
        assert_eq!(*steps.borrow(), vec![SyncStep::Dir(dir.path().join("photos").join("originals"))]);
    }

    #[test]
    fn 观察点报错_这一步按落盘失败处理() {
        let dir = tempfile::tempdir().expect("临时目录");
        let _guard = probe::observe(|_| Err(std::io::Error::other("模拟落盘失败")));
        assert!(write_durably(&dir.path().join("a.bin"), b"x", false).is_err());
        assert!(sync_dir(dir.path()).is_err());
    }
}
