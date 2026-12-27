//! 攒批写库：外网随便谁都能触发、又不必当场落盘的几样小账，先记在内存里，每半秒合并成一个短写事务写进本机库。
//!
//! 在双端架构里的位置：只在采集端网页进程里用。点检记录、照片、限额计数不经这里——那些照旧当场落盘才算收妥（#2 收妥口径）。
//!
//! 为什么要有：全库只有一把写锁，每次提交事务都要刷盘。原来打开一次页面、扫一次无效码、要一道滑块题、每次被滑块拦下，
//! 各自占一次写锁、刷一次盘；不用任何凭证就能触发，被人乱刷时正常的点检提交要排在后面。
//!
//! 攒哪几样（口径都没变，只是晚半秒落库；判断要用的，内存里的与库里的一起算）：
//!   - 防滥用计数里的「打开」与「扫了不存在的码」（#9 第 1 条）；「收下」的计数仍与记录同一个事务；
//!   - 表单打开锚点（Q7：提交时按打开那一刻可选的班次校验）；
//!   - 防滥用留痕（#9 第 1 条，运维页可查）：同一来源同一种事件一分钟内合并计次，次数一次不少；
//!   - 上传耗时样本（#20，只用于看分布）。
//!
//! 会丢什么：正常停服务先写完再退；进程被强杀、断电，丢最后不到半秒的这几样。计数与留痕少几笔无碍；锚点丢了，那张表提交时
//! 按「此刻打开」算（原有的兜底口径，见 web.rs 的 resolve_chosen_shift），照样收得下。
//!
//! 没起后台写线程时（[`Ledger::run_in_background`] 只由 `serve` 调用；测试直接用路由时没有）每记一笔当场写库。

use crate::guard;
use crate::pool::Pool;
use crate::upload_timing;
use ei_core::calendar::{FactoryTime, moment_text};
use ei_core::contract::UploadTimingSample;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// 多久写一次库。
const FLUSH_EVERY: Duration = Duration::from_millis(500);
/// 最多攒这么多笔：正常半秒攒不到这个数，只有库一直写不进（磁盘满）时才会到，之后的不再记，免得撑爆内存。
const MAX_PENDING: usize = 20_000;

/// 一笔防滥用计数。
#[derive(Clone)]
pub struct Hit {
    /// 出口 IP
    pub client_ip: String,
    /// 令牌摘要
    pub token_hash: String,
    /// 种类（guard::HIT_OPEN / HIT_UNKNOWN）
    pub kind: &'static str,
    /// 时刻
    pub at: FactoryTime,
}

/// 一个表单打开锚点。
#[derive(Clone)]
pub struct Anchor {
    /// 打开编号
    pub open_id: String,
    /// 设备
    pub device_id: i64,
    /// 打开时刻
    pub opened_at: String,
    /// 当时可选的班次（JSON）
    pub choices_json: String,
}

/// 一条留痕：同一来源同一种事件在内存里已经合并计次。
#[derive(Clone)]
pub struct Event {
    /// 出口 IP
    pub client_ip: String,
    /// 令牌（入库只留前几位提示）
    pub token: String,
    /// 设备编号（知道才有）
    pub device_code: String,
    /// 事件种类
    pub kind: &'static str,
    /// 说明（合并后取最近一次的）
    pub detail: String,
    /// 首次、最近一次的时刻
    pub first_at: FactoryTime,
    /// 最近一次的时刻
    pub last_at: FactoryTime,
    /// 次数
    pub times: i64,
}

#[derive(Clone, Default)]
struct Batch {
    hits: Vec<Hit>,
    anchors: HashMap<String, Anchor>,
    events: HashMap<(String, &'static str), Event>,
    samples: Vec<UploadTimingSample>,
}

impl Batch {
    fn len(&self) -> usize {
        self.hits.len() + self.anchors.len() + self.events.len() + self.samples.len()
    }

    fn add_event(&mut self, event: Event) {
        match self.events.entry((event.client_ip.clone(), event.kind)) {
            std::collections::hash_map::Entry::Occupied(mut kept) => {
                let kept = kept.get_mut();
                (kept.last_at, kept.times, kept.detail) = (event.last_at, kept.times + event.times, event.detail);
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(event);
            }
        }
    }

    /// 把后来攒的接到自己后面（这一批没写成、要重来时）。
    fn append(&mut self, later: Batch) {
        self.hits.extend(later.hits);
        self.anchors.extend(later.anchors);
        self.samples.extend(later.samples);
        later.events.into_values().for_each(|event| self.add_event(event));
    }
}

#[derive(Default)]
struct Pending {
    /// 还没轮到写的
    waiting: Batch,
    /// 正在写的：提交之前库里还看不到，查的时候要算上
    writing: Arc<Batch>,
}

/// 某个来源还没落库的计数。
#[derive(Default)]
pub struct PendingHits {
    /// 打开过几个不同的令牌
    pub tokens: i64,
    /// 指定令牌打开了几次
    pub opens: i64,
    /// 扫了几次不存在的码
    pub unknown: i64,
}

/// 攒批账本。
pub struct Ledger {
    pool: Arc<Pool>,
    pending: Mutex<Pending>,
    /// 同一时间只有一个在写库
    flushing: Mutex<()>,
    background: AtomicBool,
}

impl Ledger {
    /// 建账本。
    pub fn new(pool: Arc<Pool>) -> Ledger {
        Ledger { pool, pending: Mutex::default(), flushing: Mutex::default(), background: AtomicBool::new(false) }
    }

    fn pending(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn add(&self, put: impl FnOnce(&mut Batch)) -> anyhow::Result<()> {
        {
            let mut pending = self.pending();
            if pending.waiting.len() < MAX_PENDING {
                put(&mut pending.waiting);
            }
        }
        if self.background.load(Ordering::Relaxed) { Ok(()) } else { self.flush() }
    }

    /// 打开了一次页面：记打开计数、表单打开锚点（没有表单的页面没有锚点，提交出错重出的页面不算打开，工单 #71③）。
    pub fn opened(&self, hit: Option<Hit>, anchor: Option<Anchor>) -> anyhow::Result<()> {
        self.add(|batch| {
            batch.hits.extend(hit);
            batch.anchors.extend(anchor.map(|anchor| (anchor.open_id.clone(), anchor)));
        })
    }

    /// 记一条留痕。
    pub fn event(&self, event: Event) -> anyhow::Result<()> {
        self.add(|batch| batch.add_event(event))
    }

    /// 记一条上传耗时样本。
    pub fn sample(&self, sample: UploadTimingSample) -> anyhow::Result<()> {
        self.add(|batch| batch.samples.push(sample))
    }

    /// 还没落库的锚点：（打开时刻, 当时可选的班次）。先查这里、没有再查库：落库之后才从这里拿走，不会两头都查不到。
    pub fn anchor(&self, open_id: &str, device_id: i64) -> Option<(String, String)> {
        let pending = self.pending();
        let found = pending.waiting.anchors.get(open_id).or_else(|| pending.writing.anchors.get(open_id));
        found.filter(|anchor| anchor.device_id == device_id).map(|anchor| (anchor.opened_at.clone(), anchor.choices_json.clone()))
    }

    /// 某个来源还没落库的计数（`token_hash`：这次访问的令牌）。
    pub fn hits_of(&self, client_ip: &str, token_hash: &str) -> PendingHits {
        let pending = self.pending();
        let (mut found, mut tokens) = (PendingHits::default(), HashSet::new());
        for hit in pending.writing.hits.iter().chain(&pending.waiting.hits).filter(|hit| hit.client_ip == client_ip) {
            if hit.kind == guard::HIT_UNKNOWN {
                found.unknown += 1;
            } else {
                tokens.insert(&hit.token_hash);
                found.opens += i64::from(hit.token_hash == token_hash);
            }
        }
        found.tokens = tokens.len() as i64;
        found
    }

    /// 把攒着的写进库（一个短写事务）；写不成的留着下次再写。返回时，调用之前记下的都已在库里。
    pub fn flush(&self) -> anyhow::Result<()> {
        let _one_at_a_time = self.flushing.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let batch = {
            let mut pending = self.pending();
            if pending.waiting.len() == 0 {
                return Ok(());
            }
            pending.writing = Arc::new(std::mem::take(&mut pending.waiting));
            pending.writing.clone()
        };
        let written = self.write(&batch);
        let mut pending = self.pending();
        pending.writing = Arc::default();
        if written.is_err() {
            let later = std::mem::replace(&mut pending.waiting, Arc::unwrap_or_clone(batch));
            pending.waiting.append(later);
        }
        written
    }

    fn write(&self, batch: &Batch) -> anyhow::Result<()> {
        self.pool.write_tx(&mut *self.pool.get()?, |tx| {
            for hit in &batch.hits {
                guard::insert_hit(tx, &hit.client_ip, &hit.token_hash, hit.kind, &hit.at, 0)?;
            }
            for anchor in batch.anchors.values() {
                tx.prepare_cached("INSERT INTO form_opens(open_id, device_id, opened_at, choices_json) VALUES (?,?,?,?)")?
                    .execute(rusqlite::params![anchor.open_id, anchor.device_id, anchor.opened_at, anchor.choices_json])?;
            }
            for event in batch.events.values() {
                guard::log_event_in(tx, event)?;
            }
            for sample in &batch.samples {
                upload_timing::insert_sample(tx, sample)?;
            }
            Ok(())
        })
    }

    /// 起后台写线程（随进程结束），从此记一笔只进内存。
    pub fn run_in_background(self: &Arc<Ledger>) {
        self.background.store(true, Ordering::Relaxed);
        let ledger = self.clone();
        std::thread::spawn(move || {
            let mut failing = false;
            loop {
                std::thread::sleep(FLUSH_EVERY);
                let outcome = ei_core::fault::guard("攒批写库", || ledger.flush());
                match &outcome {
                    // 库一直写不进时只说一次，不半秒刷一行日志
                    Err(error) if !failing => tracing::error!("[采集端] 防滥用计数、打开锚点暂时写不进库，留着再试：{error:#}"),
                    Ok(()) if failing => tracing::info!("[采集端] 防滥用计数、打开锚点恢复落库"),
                    _ => {}
                }
                failing = outcome.is_err();
            }
        });
    }
}

/// 一条只发生了一次的留痕。
pub fn event_once(client_ip: &str, token: &str, device_code: &str, kind: &'static str, detail: String, at: FactoryTime) -> Event {
    Event { client_ip: client_ip.into(), token: token.into(), device_code: device_code.into(), kind, detail, first_at: at, last_at: at, times: 1 }
}

impl Anchor {
    /// 此刻打开的一个锚点。
    pub fn new(open_id: String, device_id: i64, opened_at: &FactoryTime, choices_json: String) -> Anchor {
        Anchor { open_id, device_id, opened_at: moment_text(opened_at), choices_json }
    }
}
