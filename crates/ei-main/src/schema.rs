//! 主系统（内网）库表结构与迁移清单。
//!
//! 在双端架构里的位置：主系统是数据的权威落点。采集端只是外网的临时采集点，数据经摆渡包导入这里后，
//! 所有监管（漏检、异常事件、标红、报表）都以本库为准。#18 一期按口径重新落表，不兼容 Python 版旧演示库。
//! 迁移机制见 ei_core::db：只追加新条目，不改写已发布的条目。
//!
//! 时刻口径：业务时刻（收到时间、开关事件、申报时间等）一律存厂区时区 RFC 3339 文本（calendar::moment_text），
//! 任务队列时刻存 UTC（见 ei_core::task_queue）。

use ei_core::db::Migration;

/// 第 1 版：一期全部业务表。
const V1_CORE: &str = "
CREATE TABLE audit_log(                     -- 后台操作留痕（只追加）
    id INTEGER PRIMARY KEY, ts TEXT NOT NULL, actor TEXT NOT NULL, action TEXT NOT NULL, detail TEXT NOT NULL
);
CREATE TABLE identity_mappings(             -- Authelia 身份 → 角色（#3：认证归 Authelia、授权归应用）
    username TEXT PRIMARY KEY,              -- Authelia 用户名（网关请求头 Remote-User）
    display_name TEXT NOT NULL DEFAULT '',
    role TEXT NOT NULL,                     -- 管理员 / 设备部门 / 事业部设备员
    active INTEGER NOT NULL DEFAULT 1,      -- 0 = 停用：已认证也只给无权限页
    note TEXT NOT NULL DEFAULT '',
    updated_by TEXT, updated_at TEXT
);
CREATE TABLE identity_mapping_divisions(    -- 事业部设备员可兼管多个事业部（多对多）
    username TEXT NOT NULL, division TEXT NOT NULL, PRIMARY KEY(username, division)
);
CREATE TABLE templates(                      -- 点检表模板（业务规格 第 1 条）
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE,
    current_version INTEGER,                -- 现行版本号（最新发布的版本）
    created_at TEXT NOT NULL
);
CREATE TABLE template_items(                 -- 点检项的稳定编号：同一模板内按名称对位，改版不换编号（历史记录对得上）
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    template_id INTEGER NOT NULL REFERENCES templates(id),
    name TEXT NOT NULL,
    UNIQUE(template_id, name)
);
CREATE TABLE template_versions(              -- 模板版本快照（#10：记录固化所用版本，事后改模板不重算历史）
    id INTEGER PRIMARY KEY,
    template_id INTEGER NOT NULL REFERENCES templates(id),
    version INTEGER NOT NULL,
    items_json TEXT NOT NULL,               -- 该版本全部点检项定义（编号、序号、部位、标准、填法、范围开闭、必填、关键安全项）
    change_summary TEXT NOT NULL DEFAULT '',
    source TEXT NOT NULL DEFAULT '',        -- 来源（上传文件名 / 种子）
    published_by TEXT NOT NULL, published_at TEXT NOT NULL,
    UNIQUE(template_id, version)
);
CREATE TABLE teams(                          -- 班组（业务规格 第 9 条：分组管理与统计维度，不维护成员、不限制填写）
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL, division TEXT NOT NULL, leader TEXT NOT NULL DEFAULT '',
    created_by TEXT NOT NULL, created_at TEXT NOT NULL,
    UNIQUE(division, name)
);
CREATE TABLE devices(                        -- 设备名单（单独维护，不与既有资产台账同步）
    id INTEGER PRIMARY KEY AUTOINCREMENT,    -- 不复用的档案主键（#11 第 5 条：编号可被报废后的新设备复用）
    code TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    division TEXT NOT NULL,
    team TEXT NOT NULL DEFAULT '',
    category TEXT NOT NULL DEFAULT '',
    template_id INTEGER REFERENCES templates(id),
    qr_token TEXT NOT NULL UNIQUE,           -- 现行二维码令牌（明文只在这里，留痕表只存摘要）
    created_at TEXT NOT NULL,
    retired_at TEXT, retired_by TEXT, retire_reason TEXT
);
CREATE UNIQUE INDEX idx_devices_code_active ON devices(code) WHERE retired_at IS NULL;
CREATE TABLE device_shift_plans(             -- 应检班次变更历史（业务规格 第 9 条：按生效日生效、不追溯）
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL REFERENCES devices(id),
    effective_date TEXT NOT NULL,
    shift_plan TEXT NOT NULL,               -- 班次键串，如 night,early,mid
    changed_by TEXT NOT NULL, changed_at TEXT NOT NULL, note TEXT NOT NULL DEFAULT ''
);
CREATE TABLE device_status_periods(          -- 闲置/封存/停运区间（业务规格 第 8 条①：期间自动免检）
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL REFERENCES devices(id),
    status TEXT NOT NULL,
    first_day TEXT NOT NULL,
    last_day TEXT,                          -- 为空 = 长期，改回在用才收口
    planned_last_day TEXT,                  -- 被提前收口时记下原止期（已出结论的班次按原止期，不追溯）
    reason TEXT NOT NULL DEFAULT '',
    set_by TEXT NOT NULL, set_at TEXT NOT NULL,
    closed_by TEXT, closed_at TEXT
);
CREATE TABLE device_template_bindings(       -- 模板绑定变更留痕
    id INTEGER PRIMARY KEY, device_id INTEGER NOT NULL, template_id INTEGER, previous_template_id INTEGER,
    changed_by TEXT NOT NULL, changed_at TEXT NOT NULL, note TEXT NOT NULL DEFAULT ''
);
CREATE TABLE qr_token_history(               -- 二维码令牌全程留痕（#6）：只存摘要，摘要唯一保证旧令牌永不复用
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL REFERENCES devices(id),
    token_hash TEXT NOT NULL UNIQUE,
    token_hint TEXT NOT NULL,               -- 令牌前 6 位，给人对照用
    issued_at TEXT NOT NULL, issued_by TEXT NOT NULL, issue_note TEXT NOT NULL,
    revoked_at TEXT, revoked_by TEXT,
    revoke_kind TEXT,                       -- reissued 作废重发 / retired 设备停用
    revoke_reason TEXT,
    replaced_by_id INTEGER
);
CREATE TABLE submissions(                    -- 点检提交：每个版本一行（业务规格 第 5 条：每次修改都留版本）
    id INTEGER PRIMARY KEY,
    submission_uuid TEXT NOT NULL UNIQUE,   -- 采集端生成的全局唯一编号（#8 第 3 条强幂等）
    device_id INTEGER NOT NULL REFERENCES devices(id),
    biz_date TEXT NOT NULL, shift_key TEXT NOT NULL,
    version INTEGER NOT NULL,               -- 本班第几版；补充上报为 0（不进版本链）
    record_state TEXT NOT NULL,             -- current 当前版 / superseded 已取代 / supplement 补充上报
    signer TEXT NOT NULL,
    received_at TEXT NOT NULL,              -- 采集端服务器收妥时刻（权威时间）
    timing TEXT NOT NULL,                   -- 时效键（ei_core::calendar::Timing）
    edit_reason TEXT NOT NULL DEFAULT '',
    discovered_at TEXT,
    form_opened_at TEXT,
    plate_file TEXT, plate_sha256 TEXT, plate_average_hash TEXT, plate_exif_at TEXT,
    plate_inherited INTEGER NOT NULL DEFAULT 0,  -- 改单沿用本班首次提交的铭牌照（#4 第 9 条）
    evidence_level TEXT,                    -- 强 / 中 / 待复核 / 不适用；为空 = 校验中
    plate_hint TEXT,
    imported_at TEXT NOT NULL,
    source TEXT NOT NULL,                   -- 采集端 / 补充上报
    division TEXT NOT NULL, team TEXT NOT NULL DEFAULT '',  -- 生成时固化的归属（#4 第 8 条）
    template_id INTEGER, template_version INTEGER,           -- 固化所用模板版本（#10）
    trial_run INTEGER NOT NULL DEFAULT 0    -- 临时试车点检（#12 第 8 条）
);
CREATE INDEX idx_submissions_shift ON submissions(device_id, biz_date, shift_key);
CREATE INDEX idx_submissions_plate ON submissions(plate_file);
CREATE TABLE submission_items(               -- 逐项结果，带固化的标准、阈值与判定依据（#10 第 2 条）
    id INTEGER PRIMARY KEY,
    submission_id INTEGER NOT NULL REFERENCES submissions(id),
    item_id INTEGER, item_name TEXT NOT NULL,
    status TEXT NOT NULL, value TEXT NOT NULL DEFAULT '', note TEXT NOT NULL DEFAULT '',
    fault_files TEXT NOT NULL DEFAULT '[]', -- 故障照文件名（JSON 数组，1–3 张）
    fault_inherited INTEGER NOT NULL DEFAULT 0,
    misfiled INTEGER NOT NULL DEFAULT 0,    -- 操作者注明「误填」（#4 第 6 条①）
    fill_kind TEXT, standard TEXT, range_low REAL, range_high REAL, low_inclusive INTEGER, high_inclusive INTEGER,
    range_unit TEXT, judge_basis TEXT
);
CREATE INDEX idx_items_submission ON submission_items(submission_id);
CREATE INDEX idx_items_item ON submission_items(item_id);
CREATE TABLE shift_exceptions(               -- 班次免检申报（业务规格 第 8 条②）
    id INTEGER PRIMARY KEY,
    submission_uuid TEXT UNIQUE,
    device_id INTEGER NOT NULL REFERENCES devices(id),
    biz_date TEXT NOT NULL, shift_key TEXT NOT NULL,
    reason TEXT NOT NULL, declarer TEXT NOT NULL, declared_at TEXT NOT NULL,
    source TEXT NOT NULL,                   -- 采集端申报 / 后台申报 / 事后补报
    division TEXT NOT NULL, team TEXT NOT NULL DEFAULT '',
    revoked_at TEXT
);
CREATE INDEX idx_exceptions_shift ON shift_exceptions(device_id, biz_date, shift_key);
CREATE TABLE flags(                          -- 事后校验标红与复核（业务规格 第 2 条）
    id INTEGER PRIMARY KEY,
    submission_id INTEGER NOT NULL, device_id INTEGER NOT NULL,
    kind TEXT NOT NULL, detail TEXT NOT NULL, created_at TEXT NOT NULL,
    risk TEXT NOT NULL,                     -- high 高危 / medium 中危 / low 低危（#11 第 3 条）
    reviewed_at TEXT, reviewer TEXT, review_note TEXT
);
CREATE TABLE abnormal_events(                -- 异常事件（业务规格 第 4 条）
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL, item_id INTEGER NOT NULL, item_name TEXT NOT NULL,
    opened_at TEXT NOT NULL, opened_submission_id INTEGER, last_seen_at TEXT NOT NULL,
    closed_at TEXT, closed_submission_id INTEGER, close_mode TEXT, closed_by TEXT, close_note TEXT,
    state TEXT NOT NULL,                    -- open 进行中 / closed 已关闭 / retracted 重算撤销（留档不计）
    division TEXT NOT NULL, team TEXT NOT NULL DEFAULT '',
    erp_order TEXT NOT NULL DEFAULT '',     -- ERP 维修单号（选填，设备员补录）
    void_state TEXT NOT NULL DEFAULT '',    -- '' / pending 待确认作废 / voided 误报作废
    void_requested_at TEXT, void_note TEXT, voided_by TEXT, voided_at TEXT
);
CREATE INDEX idx_events_device ON abnormal_events(device_id, item_id, state);
CREATE TABLE missed_shift_verdicts(          -- 冻结的漏检结论（业务规格 第 7 条；被迟交改判时留痕不删）
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL, biz_date TEXT NOT NULL, shift_key TEXT NOT NULL,
    frozen_at TEXT NOT NULL, division TEXT NOT NULL, team TEXT NOT NULL DEFAULT '',
    state TEXT NOT NULL DEFAULT 'missing',  -- missing 漏检 / overturned 已改判
    overturned_at TEXT, overturned_to TEXT, overturn_detail TEXT, overturned_by TEXT,
    UNIQUE(device_id, biz_date, shift_key)
);
CREATE TABLE ferry_imports(                  -- 摆渡包导入流水（含拒收）
    id INTEGER PRIMARY KEY,
    filename TEXT NOT NULL, pkg_id TEXT, kind TEXT,
    result TEXT NOT NULL,                   -- 导入 / 部分导入 / 重复 / 拒收 / 心跳
    detail TEXT NOT NULL, imported_at TEXT NOT NULL
);
CREATE TABLE ferry_records(                  -- 包内逐条结果（#8 第 3 条）
    id INTEGER PRIMARY KEY,
    pkg_id TEXT, filename TEXT NOT NULL, submission_uuid TEXT, record_kind TEXT,
    result TEXT NOT NULL,                   -- 入账 / 重复 / 拒收 / 拦截
    detail TEXT NOT NULL, out_of_order INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL
);
CREATE TABLE held_records(                   -- 作废令牌拦截待处理区（#8 第 2 条）
    id INTEGER PRIMARY KEY,
    submission_uuid TEXT NOT NULL UNIQUE,
    record_kind TEXT NOT NULL, device_id INTEGER NOT NULL, division TEXT NOT NULL,
    reason TEXT NOT NULL, record_json TEXT NOT NULL,   -- 原样保存的记录（含照片）
    held_at TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending',  -- pending 待处理 / released 已放行入账 / voided 已作废不入账
    handled_by TEXT, handled_at TEXT, handle_note TEXT
);
CREATE TABLE ferry_link(                     -- 摆渡链路状态（#8 第 4 条），只有一行
    id INTEGER PRIMARY KEY CHECK(id = 1),
    last_heartbeat_at TEXT,                 -- 主系统处理最近一次心跳的时刻
    collector_sent_at TEXT,                 -- 那次心跳的采集端发出时刻
    watermark TEXT,                         -- 水位线：此前于采集端收妥的记录都已送出
    unpacked_records INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE photo_files(                    -- 照片存储登记（#2 双存）
    name TEXT PRIMARY KEY,                  -- 主系统生成的照片名（随机 + 按文件头识别的扩展名），不用包里的文件名
    kind TEXT NOT NULL,                     -- plate 铭牌照 / fault 故障照
    device_id INTEGER NOT NULL, submission_id INTEGER NOT NULL,
    partition TEXT NOT NULL,                -- 收到日所属点检月的截止月，如 2026-12
    original_bytes INTEGER NOT NULL, work_bytes INTEGER,
    stored_at TEXT NOT NULL, processed_at TEXT,
    format_pending_review INTEGER NOT NULL DEFAULT 0   -- 解不开：原样落盘、跳过压缩/指纹（#8 第 5 条）
);
CREATE TABLE notifications(                  -- 系统内通知（推送渠道未定前只做系统内，业务规格 待明确第 2 项）
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL,
    device_id INTEGER, division TEXT,       -- 事业部为空 = 只给设备部门/管理员
    dedupe_key TEXT UNIQUE,
    created_at TEXT NOT NULL,
    handled_at TEXT, handled_by TEXT, handle_note TEXT
);
CREATE TABLE device_import_batches(          -- 设备名单导入两步预检（#11 第 2 条）
    id INTEGER PRIMARY KEY,
    filename TEXT NOT NULL, created_by TEXT NOT NULL, created_at TEXT NOT NULL,
    rows_json TEXT NOT NULL,                -- 逐行预检结果
    state TEXT NOT NULL DEFAULT 'previewed',-- previewed 待确认 / committed 已提交
    committed_by TEXT, committed_at TEXT, results_json TEXT
);
CREATE TABLE config_publications(            -- 采集端配置包发出记录（内容摘要比对，有变化才重发）
    id INTEGER PRIMARY KEY, content_hash TEXT NOT NULL, filename TEXT NOT NULL, published_at TEXT NOT NULL
);
";

/// 第 3 版（#19 二期）：对外只读 API 令牌与调用审计（#5）、停用设备恢复留痕（#11 第 7 条）。
/// 备份设置、备份点清单与恢复留痕不在主库里，在独立的备份操作库（见 backup.rs 模块说明：恢复会把主库整体换回备份点）。
const V3_PHASE2: &str = "
CREATE TABLE api_tokens(                     -- 对外只读 API 令牌（#5）：只存摘要，明文只在签发当场显示一次
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,                     -- 用途（对接哪个系统），最长 100 字
    token_hash TEXT NOT NULL UNIQUE,        -- SHA-256 摘要
    token_hint TEXT NOT NULL,               -- 前缀 eia_ + 前 6 位，给人核对
    divisions_json TEXT NOT NULL,           -- 事业部范围：JSON 数组；JSON null = 全厂（必须显式勾选）
    endpoint_sets_json TEXT NOT NULL,       -- 接口集（reports/records/lists/master/notifications/photo_links）
    created_by TEXT NOT NULL, created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,               -- 到期时刻（厂区时区）：签发时必须给，不提供永不过期
    revoked_by TEXT, revoked_at TEXT, revoke_reason TEXT
);
CREATE TABLE api_access_log(                 -- API 调用审计（#5）：每次调用（含被拒的）一行，只追加
    id INTEGER PRIMARY KEY,
    ts TEXT NOT NULL,                       -- UTC 毫秒时刻（与本机时区无关）
    token_id INTEGER, token_name TEXT,      -- 没带令牌/令牌无效时为空
    remote_addr TEXT, method TEXT NOT NULL, path TEXT NOT NULL, query TEXT NOT NULL DEFAULT '',
    status INTEGER NOT NULL, result_count INTEGER, duration_ms INTEGER NOT NULL,
    note TEXT NOT NULL DEFAULT ''           -- 拒绝原因代码（token_missing、scope_denied、rate_limited …）
);
CREATE INDEX idx_api_access_token ON api_access_log(token_id, ts);
CREATE TABLE device_restorations(            -- 停用（报废）设备恢复留痕（#11 第 7 条）
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL REFERENCES devices(id),
    previous_retired_at TEXT, previous_retired_by TEXT, previous_retire_reason TEXT,
    reason TEXT NOT NULL, restored_by TEXT NOT NULL, restored_at TEXT NOT NULL,
    new_token_hint TEXT NOT NULL            -- 恢复时重发的新令牌前 6 位
);
";

/// 第 13 版（#23 缩短写锁）：照片保护判定与异常事件重算改走索引、被保护照片记重判日。
///   - flags(submission_id)：照片保护判定按记录查标红，原来每张照片全表扫 flags；
///   - submission_items(submission_id, item_id) 取代 (submission_id)：异常事件重算按设备驱动后，内层按「记录 + 点检项」点查
///     （前缀 submission_id 照旧服务所有按记录取逐项的查询，所以旧索引删掉，少维护一个索引）；
///   - submissions(device_id, received_at)：重算只读窗口内的班次，迟交补填（业务日期早、收到晚）的班次靠它补进窗口；
///   - photo_files.hold_checked_on / hold_recheck_on：被保护照片的判定日与下次重判日（到期前轮换不再逐小时重判）。
/// 老库升级时建索引是一次性的，按 300 台 × 一年历史的规模几秒量级（主系统启动迁移时做，不在业务写事务里）。
const V13_WRITE_LOCK: &str = "
CREATE INDEX idx_flags_submission ON flags(submission_id);
CREATE INDEX idx_items_submission_item ON submission_items(submission_id, item_id);
DROP INDEX idx_items_submission;
CREATE INDEX idx_submissions_device_received ON submissions(device_id, received_at);
ALTER TABLE photo_files ADD COLUMN hold_checked_on TEXT;   -- 上次判定清理保护的厂区日期（YYYY-MM-DD）
ALTER TABLE photo_files ADD COLUMN hold_recheck_on TEXT;   -- 被保护时下次重判的日期：保留到某天的取那天，无限期保留的取次日
";

/// 主系统业务库迁移清单。
pub fn main_migrations() -> Vec<Migration> {
    vec![
        Migration { version: 1, name: "一期业务表", sql: V1_CORE },
        Migration { version: 2, name: "任务队列", sql: ei_core::task_queue::QUEUE_SCHEMA },
        Migration { version: 3, name: "二期：API 令牌与调用审计、停用恢复留痕", sql: V3_PHASE2 },
        Migration { version: 4, name: "三期·审计只追加、导出审计、后台更正与有疑问标记", sql: crate::audit_trail::SCHEMA },
        Migration { version: 5, name: "三期·标红复核分级协同、争议保留、照片轮换", sql: crate::flag_review::SCHEMA },
        Migration { version: 6, name: "三期·批量免检、设备身份、铭牌豁免、试点对账与清库、调拨", sql: crate::exemption_batches::SCHEMA },
        Migration { version: 7, name: "三期·模板导入可视化核对草稿与删项处置", sql: crate::template_drafts::SCHEMA },
        Migration { version: 8, name: "三期·点检月汇总包、封账与期后修订", sql: crate::monthly_package::SCHEMA },
        Migration { version: 9, name: "三期·设备员待办工作台、免检到期提醒、链路告警", sql: crate::workbench::SCHEMA },
        Migration { version: 10, name: "三期·上传耗时可测化", sql: crate::upload_metrics::SCHEMA },
        Migration { version: 11, name: "三期·设备身份、铭牌豁免、试点对账与清库、调拨", sql: crate::pilot::SCHEMA },
        Migration { version: 12, name: "#21·故障快捷标签设备员维护、采集端模块开关", sql: crate::collector_settings::SCHEMA },
        Migration { version: 13, name: "#23·缩短写锁：照片保护判定与事件重算走索引、被保护照片记重判日", sql: V13_WRITE_LOCK },
    ]
}

/// 独立指纹库（照片轮换不删指纹，业务规格 第 2 条第③层：相册旧图复用照样能抓）。
const FINGERPRINT_V1: &str = "
CREATE TABLE photo_fingerprints(
    photo_name TEXT PRIMARY KEY,            -- 与主库 photo_files.name 对应
    kind TEXT NOT NULL,                     -- plate / fault
    device_id INTEGER NOT NULL, device_code TEXT NOT NULL,
    submission_id INTEGER NOT NULL, submission_uuid TEXT NOT NULL,
    biz_date TEXT NOT NULL, shift_key TEXT NOT NULL,
    received_at TEXT NOT NULL, exif_taken_at TEXT,
    sha256 TEXT NOT NULL, average_hash TEXT NOT NULL DEFAULT '',
    recorded_at TEXT NOT NULL
);
CREATE INDEX idx_fingerprints_device ON photo_fingerprints(device_id, kind);
";

/// 指纹库迁移清单。
pub fn fingerprint_migrations() -> Vec<Migration> {
    vec![Migration { version: 1, name: "照片指纹", sql: FINGERPRINT_V1 }]
}
