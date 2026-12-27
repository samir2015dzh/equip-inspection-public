//! 采集端本机库（collector.db）的基准表结构：第 1 版迁移，一次建出全部表。
//!
//! 现场首次安装前把开发期逐版追加的迁移合成了这一份（没有任何已部署的库要升级）；逐版的来历见提交 580ee1a 的
//! store.rs、ops.rs、upload_timing.rs。表和列后面括号里的 #N 是工单号。
//!
//! 以后改表结构：**不改这里**（已执行的迁移按 SHA-256 校验和比对，改了启动即拒绝），
//! 在本文件末尾加一个新常量（如 `V2`），并追加到 store.rs 的 `MIGRATIONS` 与它的 PINNED 测试。
//! 公开仓导出脚本按整段字面量认迁移文本，所以每一版写成一个完整的字符串字面量，不要用 `concat!` 之类拼。

/// 第 1 版：基准表结构。
pub const BASELINE: &str = "
-- ==================== 主系统下发的配置（收到新配置包整体替换） ====================
CREATE TABLE devices(                     -- 设备（来自主系统配置包，整体替换）
    device_id INTEGER PRIMARY KEY,        -- 主系统设备档案主键：提交时回带，主系统按它认档案（编号可被报废后的新设备复用）
    code TEXT NOT NULL, name TEXT NOT NULL, division TEXT NOT NULL, team TEXT NOT NULL,
    template_id INTEGER,                  -- 未绑模板为空：扫码只给明确提示，不出空表
    qr_token_hash TEXT NOT NULL UNIQUE,   -- 现行二维码令牌的 SHA-256 摘要（#53：采集端不存令牌明文，扫码时当场算摘要再查）
    shift_plan_names TEXT NOT NULL,       -- 应检班次中文
    status TEXT NOT NULL, status_since TEXT NOT NULL, status_until TEXT NOT NULL,
    recent_shifts_json TEXT NOT NULL,     -- 最近班次收到情况（白名单④）
    open_abnormal_json TEXT NOT NULL      -- 未关闭异常项（白名单⑤）
);
CREATE TABLE templates(id INTEGER PRIMARY KEY, name TEXT NOT NULL, version INTEGER NOT NULL);
CREATE TABLE template_items(              -- 现行版本的点检项（只含填表所需字段，白名单②）
    template_id INTEGER NOT NULL, id INTEGER NOT NULL, seq INTEGER NOT NULL,
    part TEXT NOT NULL, name TEXT NOT NULL, standard TEXT NOT NULL, method TEXT NOT NULL,
    fill_kind TEXT NOT NULL, range_low REAL, range_high REAL,
    low_inclusive INTEGER NOT NULL, high_inclusive INTEGER NOT NULL, range_unit TEXT NOT NULL,
    required INTEGER NOT NULL, safety_critical INTEGER NOT NULL,
    PRIMARY KEY(template_id, id)
);
CREATE TABLE revoked_tokens(              -- 已作废令牌（只有摘要，#6：旧标签扫码明确提示）
    token_hash TEXT PRIMARY KEY, device_code TEXT NOT NULL, device_name TEXT NOT NULL,
    kind TEXT NOT NULL, revoked_at TEXT NOT NULL
);
CREATE TABLE fault_tag_lists(             -- 故障快捷标签（#21，配置白名单⑥，按事业部，随配置包整体替换）
    division TEXT PRIMARY KEY,            -- 某事业部没有行 = 主系统没维护，沿用环境变量 COLLECTOR_FAULT_TAGS 的初始默认
    tags_json TEXT NOT NULL               -- 有行但标签为空 = 设备员明确不用快捷标签
);
CREATE TABLE config_state(                -- 当前生效的配置包
    id INTEGER PRIMARY KEY CHECK(id = 1), generated_at TEXT NOT NULL, imported_at TEXT NOT NULL,
    abnormal_report_enabled INTEGER NOT NULL DEFAULT 0, -- 「异常补充上报」模块开关（#21，配置白名单⑦），默认关；配置包只给单个布尔时用它
    abnormal_report_divisions TEXT,       -- 同一开关按事业部各一个的开关表（#35，JSON）；为空 = 按 abnormal_report_enabled 全部事业部同值
    shift_work_hours TEXT                 -- 每班工作时间（#68，JSON）；为空 = 配置包没带这一项，补填工时入口不开
);

-- ==================== 本机收下的记录 ====================
CREATE TABLE form_opens(                  -- 表单打开锚点（Q7：提交按打开时可选的班次校验，不信手机自报）
    open_id TEXT PRIMARY KEY, device_id INTEGER NOT NULL, opened_at TEXT NOT NULL,
    choices_json TEXT NOT NULL            -- 打开时可选的班次取值，如 [\"2026-12-21.early\"]
);
CREATE TABLE records(                     -- 本机收下的记录（点检提交 / 补充上报 / 免检申报）
    submission_uuid TEXT PRIMARY KEY,     -- 全局唯一记录编号（#8 第 3 条），跟着记录走完全程
    record_kind TEXT NOT NULL,            -- submission / supplement / exception
    device_id INTEGER NOT NULL, device_code TEXT NOT NULL,
    biz_date TEXT NOT NULL, shift_key TEXT NOT NULL,
    version INTEGER NOT NULL,             -- 点检提交的本班版本号；补充上报与免检申报为 0（不进版本链）
    signer TEXT NOT NULL,
    received_at TEXT NOT NULL,            -- 服务器收妥时刻（权威时间，业务规格 第 2 条第①层）
    results_json TEXT NOT NULL,           -- 逐项结论摘要（不含照片），收据页与「上一版」比较用
    client_submit_id TEXT UNIQUE,         -- 页面生成的提交编号：重发命中直接给同一收据（弱网幂等）
    edit_token_hash TEXT,                 -- 本班修改凭证摘要（#9 第 2 条；明文只在提交那部手机的 Cookie 里）
    packaged_at TEXT,                     -- 封进摆渡包的时刻；为空=还在排队
    content_digest TEXT                   -- 填写内容摘要（#62①）：同一提交编号改过内容再发时认得出来
);
CREATE INDEX idx_records_shift ON records(device_id, biz_date, shift_key, record_kind, version);
-- 同设备同班的点检提交版本号不许重（#28②）；补充上报与免检申报的 version 恒为 0、允许同班多条，所以只管点检提交
CREATE UNIQUE INDEX uq_records_submission_version ON records(device_id, biz_date, shift_key, version) WHERE record_kind = 'submission';

-- ==================== 防滥用（#9 第 1 条） ====================
CREATE TABLE token_hits(                  -- 令牌维度的收件计数与拒收留痕（#9 第 1 条限流）
    id INTEGER PRIMARY KEY, token_hash TEXT NOT NULL, -- 令牌摘要（#53）
    outcome TEXT NOT NULL,                -- accepted 已收下 / refused 超限拒收
    photos INTEGER NOT NULL, at TEXT NOT NULL, note TEXT NOT NULL DEFAULT ''
);
CREATE INDEX idx_token_hits ON token_hits(token_hash, outcome, at);
CREATE TABLE guard_hits(                  -- #9 第 1 条：滑块分级的计数登记（滑动窗口，保留 2 小时）
    id INTEGER PRIMARY KEY,
    at TEXT NOT NULL,                     -- 采集端服务器时间
    client_ip TEXT NOT NULL,
    token_hash TEXT NOT NULL,             -- 二维码令牌的 SHA-256（不存明文；不存在的令牌也只记摘要）
    kind TEXT NOT NULL,                   -- open 打开填表页 / accepted 收下一条记录 / unknown 不存在的令牌
    photos INTEGER NOT NULL DEFAULT 0     -- 收下的这条记录带的照片张数
);
CREATE INDEX idx_guard_hits_ip ON guard_hits(client_ip, at);
CREATE INDEX idx_guard_hits_token ON guard_hits(token_hash, at);
-- guard_events 是防滥用留痕：同一 IP 同种事件 1 分钟内合并计次（只许改 times/last_at/detail），满 30 天由例行清理删除，
-- 所以触发器只禁改「谁、何时、何事」这些身份列，不禁删除。
CREATE TABLE guard_events(                -- 超限、滑块触发与结果的留痕（保留 30 天，运维页 /ops/guard 可查）
    id INTEGER PRIMARY KEY,
    at TEXT NOT NULL, last_at TEXT NOT NULL,   -- 首次与最近一次发生的时刻（1 分钟内同 IP 同种事件合并成一条）
    times INTEGER NOT NULL DEFAULT 1,     -- 合并的次数
    client_ip TEXT NOT NULL DEFAULT '', token_hint TEXT NOT NULL DEFAULT '',  -- 令牌只留前 6 位提示
    device_code TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL, detail TEXT NOT NULL DEFAULT ''
);
CREATE INDEX idx_guard_events_at ON guard_events(last_at);
CREATE TRIGGER guard_events_identity_fixed BEFORE UPDATE ON guard_events
WHEN NEW.at IS NOT OLD.at OR NEW.client_ip IS NOT OLD.client_ip OR NEW.token_hint IS NOT OLD.token_hint
  OR NEW.device_code IS NOT OLD.device_code OR NEW.kind IS NOT OLD.kind OR NEW.times < OLD.times
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TABLE slider_passes(               -- 滑块通过凭证（Cookie 明文只在手机上，库里只存摘要）
    pass_hash TEXT PRIMARY KEY, client_ip TEXT NOT NULL, expires_at TEXT NOT NULL
);

-- ==================== 运维 ====================
CREATE TABLE ops_sessions(                -- 运维页短期会话（#31：网址里不带运维口令），库里只存会话编号的摘要
    session_hash TEXT PRIMARY KEY, client_ip TEXT NOT NULL, expires_at TEXT NOT NULL
);
CREATE TABLE upload_timings(              -- 提交请求的请求体接收样本（#20 三期，#17 余项；不含令牌与任何个人信息）
    sample_id TEXT PRIMARY KEY,           -- 样本编号（UUID），主系统按它幂等入库
    kind TEXT NOT NULL,                   -- submit 点检提交（含铭牌照/故障照）/ supplement 异常补充上报
    started_at TEXT NOT NULL,             -- 开始读请求体的时刻（UTC，RFC 3339 到毫秒，如 2026-12-12T01:02:03.456Z）
    receive_ms INTEGER NOT NULL,          -- 开始读请求体到读完的时长（毫秒）
    body_bytes INTEGER NOT NULL,          -- 请求体字节数
    concurrent INTEGER NOT NULL,          -- 本次接收期间同时在接收请求体的请求数峰值（含自身）
    outcome TEXT NOT NULL,                -- 收妥结果（见 ei_core::contract::UPLOAD_OUTCOMES）
    shipped_at TEXT                       -- 随心跳包送出的时刻（UTC）；为空 = 还没送出
);
CREATE INDEX idx_upload_timings_started ON upload_timings(started_at);
CREATE INDEX idx_upload_timings_unshipped ON upload_timings(shipped_at, started_at);

-- ==================== 任务队列（读写代码在 ei_core::task_queue，文本与其 QUEUE_SCHEMA 一致） ====================
CREATE TABLE task_queue(
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,                   -- 任务种类；种类决定所属车道（见 Lane）
    priority INTEGER NOT NULL,            -- 数字越小越先处理
    subject TEXT NOT NULL DEFAULT '',     -- 给人看的处理对象（设备编号、包文件名、照片名），队列页显示用
    payload_json TEXT NOT NULL,           -- 处理所需的参数（JSON）；照片等大文件只存路径，不存内容
    state TEXT NOT NULL DEFAULT 'pending',
    attempts INTEGER NOT NULL DEFAULT 0,  -- 已尝试次数
    enqueued_at TEXT NOT NULL,            -- 登记时刻（UTC），「最老一条等待时长」按它算
    available_at TEXT NOT NULL,           -- 最早可被取走的时刻（UTC），失败退避用
    started_at TEXT, finished_at TEXT,
    last_error TEXT                       -- 最近一次失败的原因
);
CREATE INDEX idx_task_queue_pick ON task_queue(state, kind, priority, available_at, id);
";
