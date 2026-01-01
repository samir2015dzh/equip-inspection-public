# -*- coding: utf-8 -*-
"""主系统（内网）数据库：表结构、连接、操作留痕。

在双端架构里的位置：主系统是数据的权威落点。采集端只是外网的临时采集点，数据经摆渡包导入这里后，
所有监管（漏检、异常事件、标红、报表）都以本库为准。

表结构总览（字段含义见建表语句里的注释）：
  accounts                后台账号（只有设备员/设备部门/管理员三类，操作者不建账号，需求§3）
  templates/template_items  点检表模板与点检项（需求§1）
  teams                   班组（需求§9）
  devices                 设备名单（单独维护，需求「设备主数据单独维护」）
  device_shift_plans      应检班次的变更历史，按生效日生效、不追溯（需求§9）
  device_status_periods   闲置/封存/停运等长期状态的起止期（需求§8①）
  submissions/submission_items  点检提交（每个版本一行，含后台更正生成的版本）与逐项结果（需求§5）
  shift_returns           设备员退回记录（工单 #4 起退回机制已取消，表只为保留旧数据，不再写入）
  shift_exceptions        班次免检申报（需求§8②；含事后补报，工单 #4 第 3 条）
  flags                   事后校验标红与复核（需求§2）
  abnormal_events         异常事件（需求§4）
  ferry_imports           摆渡包导入流水，含拒收记录
  monthly_packages        点检月汇总包（需求§7）
  audit_log               后台操作留痕
  photo_files             照片存储登记：分区、原图/工作副本大小、处理与轮换状态（工单 #2，见 main/photo_store.py）
  task_queue              后台任务队列：摆渡包导入、照片处理、配置重发（工单 #2，见 common/task_queue.py）
  identity_mappings / identity_mapping_divisions  Authelia 身份 → 角色/事业部映射（工单 #3，见 main/identity.py）
工单 #4 新增：
  missed_shift_verdicts   冻结的漏检结论（班次结束 + 迟交护栏后冻结，被逾期补填/事后补报改记时留痕，见 main/missed_shifts.py）
  record_corrections      后台更正与期后修订的留痕（原值/新值/更正人/原因，见 main/corrections.py）
  record_queries          设备员对存疑记录打的「有疑问」标记（不阻塞统计）
  post_close_revisions    期后修订单（封账后改记录的唯一通道）
  post_close_adjustments  期后调整说明（封账后发生的补数、修订，进修订版汇总包）
  monthly_package_files   点检月汇总包的各个版本（v1 封账版、v2/v3… 修订版，旧版文件不覆盖）
  notifications           系统内通知（事后补报超限等，系统外推送口径未定前只做系统内）
  device_transfers / device_history_grants  设备调拨记录与调拨前历史的显式授权（需求·设备归属固化）
工单 #5 新增：
  api_tokens              对外只读 API 令牌：作用域（事业部 + 接口集）、有效期、吊销（见 main/api_tokens.py）
  api_access_log          API 调用审计（每次调用一行，含被拒的；限流也按它计数）
工单 #6 新增：
  qr_token_history        设备二维码令牌的全程留痕：每个发出过的令牌一行（谁、何时发；谁、何时、为何作废；新旧对应），
                          只存摘要不存明文，摘要唯一保证旧令牌永不复用（见 main/device_registry.py）
工单 #10 新增（点检模板版本化，见 main/template_versions.py）：
  template_versions       模板的每个版本：版本号、全部点检项定义快照、生效时刻、变更人、变更摘要（历史版本只读可查）
  template_drafts         模板草稿：Excel 解析结果或现行版本的编辑稿，先在核对编辑页里改好、确认后才发布成新版本
  device_template_bindings 设备绑定模板的变更留痕（谁、何时、从哪个模板换到哪个）
  item_event_migrations   删点检项前把某设备该项未关闭的异常事件迁移到同模板另一项的留痕（目标项接续该事件）
  submissions 加 template_id/template_version：记录固化填写时所用的模板版本；
  submission_items 加 fill_kind/standard/range_*/judge_basis：固化各项当时的标准、阈值与判定依据，事后改模板不重算
工单 #8 新增：
  ferry_records           摆渡包里逐条记录的导入结果（一个包可装多条，按 submission_uuid 逐条去重，见 main/ferry_import.py）
  held_records            作废令牌拦截待处理区：被拦下的单条记录与放行/作废处置留痕（见 main/held_records.py）
  ferry_heartbeats        采集端心跳（链路状态、已送出数据的水位线、双端时钟比对，见 main/ferry_link.py）
  ferry_link_outages      摆渡链路中断记录：何时断、何时恢复、恢复后何时补跑漏检判定
  submissions/shift_exceptions 的 pkg_id 列改名 submission_uuid（记录的全局唯一编号，不再等于包编号）
工单 #11 新增（平台治理补强）：
  export_audit            批量导出与二维码批量打印审计：操作人、时间、数据范围、条数（第 1 条，见 main/audit_trail.py）
  device_import_batches   设备名单 Excel 导入的两步预检：预检结果（逐行新增/更新/错误）与确认提交后的逐行结果（第 2 条）
  flag_reviews            标红复核动作逐次留痕：事业部复核 / 部门终核 / 部门抽查 / 批量复核（第 3 条，见 main/flag_review.py）
  flags 加 risk 与 staff_review_* / spot_check_*：风险分级、高危项的事业部初核、低危项的部门抽查
  exemption_batches / exemption_terminations  批量免检申报与按批次/按设备提前终止（第 4 条，见 main/exemption_batches.py）
  shift_exceptions 加 batch_id 与 revoked_*：批量申报的归属批次；被提前终止的班次标撤销（留档不删、不再免检）
  devices 重建：id 改 AUTOINCREMENT（不可变、永不复用的 device_id），编号唯一只约束非报废设备（第 5 条）；加 pilot_tag 试点标签（第 8 条）
  device_restorations     停用设备恢复记录：谁、何时、为何恢复，恢复前的停用信息（第 7 条）
  plate_waivers           铭牌损毁临时豁免期：起止、原因、设定人、结束方式（到期自动恢复 / 提前撤销）（第 6 条，见 main/plate_waivers.py）
  pilot_reconciliations   试点双轨对账（纸表 vs 系统）的每次对账结果（第 8 条，见 main/pilot_reconciliation.py）
  trial_purges            试运行数据清理的执行记录（第 8 条，scripts/trial_purge.py）
  只追加：audit_log、record_corrections、api_access_log 与上述留痕表由触发器禁止改删（第 1 条，见 _APPEND_ONLY_TABLES）
工单 #12 新增（易用性补强批，只加列不加表）：
  template_items 加 safety_critical：关键安全项（采集页「本组全部正常」不覆盖，须逐项确认，第 2 条）
  submission_items 加 extra_fault_files：第 2、3 张故障照（第 1 张仍在 fault_file，第 6 条）
  submissions 加 trial_run：封存/停运设备的「临时试车点检」（标黄、通知设备员确认是否恢复在用，第 8 条）
  device_status_periods 加 end_confirmed_by/end_confirmed_at：到期前 24 小时提醒里设备员「确认按期恢复」的留痕（第 10 条）
照片指纹不在本库：存在独立指纹库 fingerprints.db（main/fingerprint_store.py），长期保存、不随照片轮换。
"""
import json
import os
import sqlite3

from common.business_calendar import factory_now
from common.task_queue import QUEUE_SCHEMA
from main.identity import IDENTITY_SCHEMA
from common.sqlite_support import LOCK_WAIT_SECONDS, enable_wal_mode

SCHEMA = """
CREATE TABLE IF NOT EXISTS accounts(       -- 内置账号：工单 #3 起只用于开发/应急登录（默认关闭）
    username TEXT PRIMARY KEY,
    password_hash TEXT NOT NULL,          -- werkzeug 加盐哈希，库里不存明文
    role TEXT NOT NULL,                   -- 管理员 / 设备部门 / 事业部设备员
    division TEXT,                        -- 事业部设备员所属事业部；其他角色为空=看全部
    active INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS templates(
    id INTEGER PRIMARY KEY,
    name TEXT UNIQUE NOT NULL,
    imported_at TEXT,                     -- 最近一次发布新版本的时刻
    current_version INTEGER               -- 现行版本号（工单 #10 第 1 条，见 template_versions）
);
CREATE TABLE IF NOT EXISTS template_items(
    id INTEGER PRIMARY KEY,               -- 全局点检项编号，随配置包下发到采集端，提交包按它引用
    template_id INTEGER NOT NULL,
    seq INTEGER NOT NULL,                 -- 表内序号（显示顺序）
    part TEXT, name TEXT NOT NULL, standard TEXT, method TEXT,
    fill_kind TEXT NOT NULL,              -- check 打勾 / numeric 数值 / text 文字
    range_low REAL, range_high REAL, range_unit TEXT,   -- 正常范围；只有一侧边界时另一侧为空
    low_inclusive INTEGER NOT NULL DEFAULT 1,  -- 下限含边界值（默认闭区间，工单 #10 第 5 条）
    high_inclusive INTEGER NOT NULL DEFAULT 1, -- 上限含边界值
    required INTEGER NOT NULL DEFAULT 0,  -- 数值/文字项是否必填（核对编辑页逐项设，工单 #10 第 6 条）
    safety_critical INTEGER NOT NULL DEFAULT 0,  -- 关键安全项：采集页不许「本组全部正常」一键带过，须逐项确认（工单 #12 第 2 条）
    active INTEGER NOT NULL DEFAULT 1,    -- 现行版本里没有这一项时置 0，历史记录仍能对上
    UNIQUE(template_id, name)
);
CREATE TABLE IF NOT EXISTS template_versions(   -- 模板版本（工单 #10 第 1 条）：每次发布一行，只增不改
    id INTEGER PRIMARY KEY,
    template_id INTEGER NOT NULL,
    version_no INTEGER NOT NULL,          -- 1、2、3…
    items_json TEXT NOT NULL,             -- 本版全部点检项的完整定义快照（编号、序号、填法、标准、范围与开闭、必填）
    effective_at TEXT NOT NULL,           -- 生效时刻（发布即生效）；升级前已有的模板补登 v1 时记「版本化之前」
    created_by TEXT, created_at TEXT NOT NULL,
    source TEXT,                          -- Excel 导入 / 核对编辑 / 种子脚本 / 旧库补登
    change_summary TEXT,                  -- 与上一版相比新增/删除/改动了哪些项（换行分隔）
    UNIQUE(template_id, version_no)
);
CREATE TABLE IF NOT EXISTS template_drafts(     -- 模板草稿（工单 #10 第 6 条）：核对编辑页确认后才发布成新版本
    id INTEGER PRIMARY KEY,
    template_name TEXT NOT NULL,
    template_id INTEGER,                  -- 编辑已有模板（或导入同名模板）时指向它；新模板为空
    base_version INTEGER,                 -- 起草时该模板的现行版本号（发布时若已被别人改过，提示重新核对）
    items_json TEXT NOT NULL,             -- 逐项定义（含 item_id：对上已有点检项的编号，改名也保留编号）
    source TEXT NOT NULL,                 -- Excel 导入 / 编辑现行版本
    created_by TEXT, created_at TEXT NOT NULL, updated_at TEXT,
    state TEXT NOT NULL DEFAULT 'draft',  -- draft 待核对 / published 已发布 / discarded 已放弃
    published_version INTEGER
);
CREATE TABLE IF NOT EXISTS device_template_bindings(  -- 设备绑定模板的变更留痕（工单 #10 第 1 条）
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL,
    template_id INTEGER,                  -- 自 changed_at 起绑定的模板
    previous_template_id INTEGER,
    changed_by TEXT, changed_at TEXT NOT NULL, note TEXT
);
CREATE TABLE IF NOT EXISTS item_event_migrations(     -- 删项前的异常事件迁移（工单 #10 第 4 条）
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL,
    from_item_id INTEGER NOT NULL, from_item_name TEXT,
    to_item_id INTEGER NOT NULL, to_item_name TEXT,
    event_id INTEGER NOT NULL,            -- 被迁移的原事件（迁移后标 retracted 留档不计，由目标项上的事件接续）
    opened_at TEXT NOT NULL, opened_submission_id INTEGER,  -- 原事件的开始时刻与开事件的记录：接续事件照此开始，时长不断
    division TEXT, team TEXT,             -- 原事件开事件时固化的归属
    migrated_by TEXT, migrated_at TEXT NOT NULL, reason TEXT,
    UNIQUE(device_id, from_item_id)
);
CREATE TABLE IF NOT EXISTS teams(
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL, division TEXT NOT NULL, leader TEXT,
    UNIQUE(name, division)
);
CREATE TABLE IF NOT EXISTS devices(
    -- id 即 device_id：系统生成的不可变主键（工单 #11 第 5 条）。AUTOINCREMENT 保证编号永不复用，触发器禁止改写；
    -- 点检记录、异常事件、漏检结论、令牌留痕等一律按它关联，不按设备编号关联
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    code TEXT NOT NULL,                   -- 设备编号，与既有资产台账口径一致；唯一性只约束非报废设备（见 idx_devices_code_active）：
                                          -- 老设备报废后新设备可复用原编号，新旧是两份档案（不同 device_id），互不串账
    name TEXT, division TEXT NOT NULL, team TEXT, category TEXT,
    template_id INTEGER,
    qr_token TEXT UNIQUE NOT NULL,        -- 二维码里的随机令牌，可作废重发；设备停用（报废）时作废
    created_at TEXT NOT NULL,             -- 建档时刻：此前的班次不算应检
    retired_at TEXT, retired_by TEXT, retire_reason TEXT,  -- 停用（报废）：只许停用、不许物理删除（工单 #4 第 8 条）
    pilot_tag TEXT                        -- 试点标签（工单 #11 第 8 条）：纸电双轨对账与试运行清库按它圈定范围；空=不在试点
);
CREATE TABLE IF NOT EXISTS device_shift_plans(
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL,
    shift_plan TEXT NOT NULL,             -- 应检班次 key 串，如 early,mid
    effective_date TEXT NOT NULL,         -- 自这一天（含）起生效
    previous_plan TEXT,
    changed_by TEXT, changed_at TEXT, note TEXT
);
CREATE TABLE IF NOT EXISTS device_status_periods(
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL,
    status TEXT NOT NULL,                 -- 闲置 / 封存 / 停运
    first_day TEXT NOT NULL,
    last_day TEXT,                        -- 为空表示尚未恢复在用；被后来的设定收口时改写
    planned_last_day TEXT,                -- 设定当时给的止期（收口前的原值）：判定已出结论的班次时按当时的设置（工单 #4 第 1 条）
    set_by TEXT, set_at TEXT, note TEXT,
    closed_by TEXT, closed_at TEXT,
    end_confirmed_by TEXT, end_confirmed_at TEXT  -- 到期前 24 小时提醒里设备员「确认按期恢复在用」（工单 #12 第 10 条）
);
CREATE TABLE IF NOT EXISTS submissions(
    id INTEGER PRIMARY KEY,
    submission_uuid TEXT UNIQUE NOT NULL, -- 记录的全局唯一编号（采集端收下时生成，工单 #8 第 3 条按它强幂等去重）；
                                          -- 后台更正/期后修订生成的版本为 correction-/revision- 开头的本地编号
    device_id INTEGER NOT NULL,
    biz_date TEXT NOT NULL, shift_key TEXT NOT NULL,
    version INTEGER NOT NULL,             -- 同一设备同一班次的第几版
    record_state TEXT NOT NULL,           -- current 当前版 / superseded 已被新版取代 / supplement 追加异常补充上报（工单 #9）
    signer TEXT, received_at TEXT NOT NULL,
    timing TEXT NOT NULL,                 -- 本版自身的时效；班次时效以第 1 版为准
    edit_reason TEXT, discovered_at TEXT, -- 修改原因、实际发现时间（需求§5）
    return_id INTEGER,                    -- 旧数据：退回后的重提对应 shift_returns.id（退回机制工单 #4 已取消）
    form_opened_at TEXT,                  -- 采集端服务端记录的表单打开时刻（Q7 跨班算原班次的锚点，不取手机时间）
    source TEXT NOT NULL DEFAULT '采集端', -- 采集端 / 后台更正 / 期后修订（工单 #4 第 2 条②⑥）/ 补充上报（工单 #9）
    division TEXT, team TEXT,             -- 生成时固化的所属事业部与班组，统计按它汇总、不随调拨漂移（工单 #4 第 8 条）
    plate_file TEXT, plate_sha256 TEXT, plate_average_hash TEXT, plate_exif_at TEXT,
    plate_inherited INTEGER NOT NULL DEFAULT 0,  -- 本版未重拍铭牌，沿用上一版的照片
    evidence_level TEXT,                  -- 强 / 中 / 待复核（需求§2）；为空=照片校验任务还在排队（页面显示「校验中」）
    imported_at TEXT,
    template_id INTEGER, template_version INTEGER,  -- 固化：填写时所用的模板与版本号（工单 #10 第 2 条）
    plate_hint TEXT,                      -- 铭牌校验的提示（不标红）：如铭牌损毁豁免期内编号读不清（工单 #11 第 6 条）
    trial_run INTEGER NOT NULL DEFAULT 0  -- 封存/闲置/停运设备的「临时试车点检」（标黄、通知设备员确认是否恢复在用，工单 #12 第 8 条）
);
CREATE TABLE IF NOT EXISTS submission_items(
    id INTEGER PRIMARY KEY,
    submission_id INTEGER NOT NULL, item_id INTEGER, item_name TEXT,
    status TEXT NOT NULL,                 -- normal / abnormal
    value TEXT, note TEXT, fault_file TEXT,
    fault_inherited INTEGER NOT NULL DEFAULT 0,  -- 本版没重拍故障照，沿用上一版的（附件随版本保留，工单 #4 第 2 条①）
    misfiled INTEGER NOT NULL DEFAULT 0,  -- 操作者把异常改回正常时注明「误填」（工单 #4 第 6 条①）
    -- 以下固化本项在记录所用模板版本里的定义与判定依据（工单 #10 第 2 条）：查询、导出一律用这里的值，
    -- 不按现行模板重算，模板事后改上下限也不会让历史记录变色
    fill_kind TEXT, standard TEXT,
    range_low REAL, range_high REAL, low_inclusive INTEGER, high_inclusive INTEGER, range_unit TEXT,
    judge_basis TEXT,                     -- 判定依据，如「实测值 0.72 超出正常范围（0.4 ≤ 值 ≤ 0.6 MPa），自动判异常」
    extra_fault_files TEXT                -- 第 2、3 张故障照的文件名（JSON 列表，工单 #12 第 6 条）；第 1 张仍在 fault_file
);
CREATE TABLE IF NOT EXISTS shift_returns(
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL, biz_date TEXT NOT NULL, shift_key TEXT NOT NULL,
    reason TEXT NOT NULL, returned_by TEXT, returned_at TEXT,
    resolved_submission_id INTEGER        -- 操作者重提后填上，为空=待重提
);
CREATE TABLE IF NOT EXISTS shift_exceptions(
    id INTEGER PRIMARY KEY,
    submission_uuid TEXT UNIQUE,          -- 采集端申报带记录编号（工单 #8 第 3 条去重）；后台申报为空
    device_id INTEGER NOT NULL, biz_date TEXT NOT NULL, shift_key TEXT NOT NULL,
    reason TEXT, declarer TEXT, declared_at TEXT,
    source TEXT,                          -- 采集端申报 / 后台申报 / 事后补报（工单 #4 第 3 条，分开计数）
    division TEXT, team TEXT              -- 申报时固化的归属（补报次数按事业部/班组统计）
);
CREATE TABLE IF NOT EXISTS flags(
    id INTEGER PRIMARY KEY,
    submission_id INTEGER, device_id INTEGER NOT NULL,
    kind TEXT NOT NULL, detail TEXT, created_at TEXT,
    reviewed_at TEXT, reviewer TEXT, review_note TEXT,  -- 复核动作本身留痕（需求§2）
    dispute_hold INTEGER NOT NULL DEFAULT 0,  -- 「争议保留」：关联照片原图跳过到期清理（工单 #4 第 7 条）
    dispute_note TEXT, dispute_set_by TEXT, dispute_set_at TEXT,
    dispute_released_at TEXT              -- 解除争议保留的时刻：满 30 天后原图才可清理
);
CREATE TABLE IF NOT EXISTS abnormal_events(
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL, item_id INTEGER, item_name TEXT,
    opened_at TEXT NOT NULL, opened_submission_id INTEGER,
    last_seen_at TEXT,
    closed_at TEXT, closed_submission_id INTEGER,
    close_mode TEXT,                      -- 点检恢复正常 / 设备员确认恢复 / 随停用人工关闭 / 误报作废 / 因删项行政关闭（工单 #11）
    closed_by TEXT,
    erp_no TEXT NOT NULL DEFAULT '',      -- ERP 维修单号（选填，设备员补录）
    state TEXT NOT NULL DEFAULT 'open',   -- open 进行中 / closed 已恢复 / retracted 重算撤销（更正后不再成立，留档不计）
    division TEXT, team TEXT,             -- 开事件时固化的归属（工单 #4 第 8 条）
    void_state TEXT NOT NULL DEFAULT '',  -- '' 正常 / pending 待确认作废（操作者注明误填）/ voided 误报作废（工单 #4 第 6 条①）
    void_note TEXT, void_requested_at TEXT, voided_by TEXT, voided_at TEXT,
    dispute_hold INTEGER NOT NULL DEFAULT 0,  -- 争议保留：关联故障原图跳过轮换（工单 #4 第 7 条）
    dispute_released_at TEXT,
    hold_on_retire INTEGER NOT NULL DEFAULT 0  -- 设备转封存/报废时设备员选择「保持挂起」（工单 #4 第 6 条③）
);
CREATE TABLE IF NOT EXISTS ferry_imports(
    pkg_id TEXT, filename TEXT PRIMARY KEY, kind TEXT,
    result TEXT NOT NULL,                 -- imported 已导入 / rejected 拒收 / duplicate 重复包 / held 作废令牌拦截待处理（工单 #6）
                                          -- 工单 #8 起一包多条：有任一条导入即记 imported，逐条结果见 ferry_records
    detail TEXT, processed_at TEXT
);
CREATE TABLE IF NOT EXISTS ferry_records(   -- 摆渡包里逐条记录的导入结果（工单 #8 第 3 条）
    id INTEGER PRIMARY KEY,
    pkg_id TEXT, filename TEXT NOT NULL,  -- 所在的摆渡包
    submission_uuid TEXT NOT NULL,        -- 记录编号；同一条记录被多次送达会有多行（第 2 次起为 duplicate）
    record_kind TEXT,                     -- submission 点检提交 / exception 免检申报 / supplement 异常补充上报（工单 #9）
    result TEXT NOT NULL,                 -- imported 已入账 / duplicate 重复忽略 / held 作废令牌拦截 / rejected 拒收
    out_of_order INTEGER NOT NULL DEFAULT 0,  -- 乱序晚到：比本设备已入账的更晚收到的记录先到（已自晚到点起重算事件链）
    detail TEXT, processed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_ferry_records_uuid ON ferry_records(submission_uuid);
CREATE INDEX IF NOT EXISTS idx_ferry_records_file ON ferry_records(filename);
CREATE TABLE IF NOT EXISTS held_records(    -- 作废令牌拦截待处理区（工单 #6 起整包拦截，工单 #8 第 2 条改逐条并加处置）
    submission_uuid TEXT PRIMARY KEY,
    pkg_id TEXT, filename TEXT,           -- 来自哪个摆渡包
    record_kind TEXT NOT NULL,
    record_file TEXT NOT NULL,            -- 拦截区里原样保存的记录（JSON，含照片），处置前后都不删
    device_id INTEGER, device_code TEXT, division TEXT,  -- 拦下时设备的所属事业部：设备员只能处置本事业部的
    biz_date TEXT, shift_key TEXT, received_at TEXT,
    reason TEXT NOT NULL, held_at TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending',  -- pending 待处理 / released 已放行入账 / discarded 已作废不入账
    handled_by TEXT, handled_at TEXT, handle_note TEXT,
    import_detail TEXT                    -- 放行后的入账结果
);
CREATE TABLE IF NOT EXISTS ferry_heartbeats(  -- 采集端心跳（工单 #8 第 4 条），保留最近 30 天
    id INTEGER PRIMARY KEY,
    pkg_id TEXT UNIQUE,
    sent_at TEXT NOT NULL,                -- 采集端发出时刻（采集端时钟）
    received_at TEXT NOT NULL,            -- 主系统处理时刻（主系统时钟）
    backlog INTEGER, failed INTEGER,      -- 采集端此刻还没封包的记录数、其中打包失败待重试的
    confirmed_through TEXT NOT NULL,      -- 水位线：这一时刻之前在采集端收到的记录都已封包送出（漏检判定的依据）
    config_generated_at TEXT, config_applied_at TEXT,  -- 采集端回显的配置包生成时刻（主系统时钟）与应用时刻（采集端时钟）
    skew_low_seconds REAL, skew_high_seconds REAL      -- 双端时钟差（采集端减主系统）的确定区间；高端为空=无配置回显
);
CREATE TABLE IF NOT EXISTS ferry_link_outages(  -- 摆渡链路中断（工单 #8 第 4 条）
    id INTEGER PRIMARY KEY,
    down_since TEXT NOT NULL,             -- 最后一次收到心跳的时刻（主系统时钟）
    detected_at TEXT NOT NULL,            -- 超过阈值、判定中断的时刻
    recovered_at TEXT,                    -- 重新收到心跳的时刻；为空=仍中断
    rejudged_at TEXT, rejudge_detail TEXT -- 恢复且积压导入完后补跑漏检判定的时刻与结果
);
CREATE TABLE IF NOT EXISTS monthly_packages(  -- 每个点检月一行，指向最新版本
    month_label TEXT PRIMARY KEY, filename TEXT, generated_at TEXT, generated_by TEXT,
    stale INTEGER NOT NULL DEFAULT 0,     -- 封账后又有期后调整（晚到数据、修订单、补报），需要出修订版
    version INTEGER NOT NULL DEFAULT 1    -- 最新版本号：1 为封账版，2、3… 为修订版（工单 #4 第 5 条③）
);
CREATE TABLE IF NOT EXISTS monthly_package_files(  -- 汇总包各版本：修订版另存新文件，旧版不覆盖
    month_label TEXT NOT NULL, version INTEGER NOT NULL, filename TEXT NOT NULL,
    generated_at TEXT, generated_by TEXT, note TEXT,
    PRIMARY KEY(month_label, version)
);
CREATE TABLE IF NOT EXISTS post_close_adjustments(  -- 期后调整说明：封账后影响该点检月的每一件事
    id INTEGER PRIMARY KEY, month_label TEXT NOT NULL, kind TEXT NOT NULL, detail TEXT,
    actor TEXT, created_at TEXT,
    package_version INTEGER               -- 被收进第几版修订包；为空=还没出修订版
);
CREATE TABLE IF NOT EXISTS post_close_revisions(    -- 期后修订单（工单 #4 第 2 条⑥）
    id INTEGER PRIMARY KEY, month_label TEXT NOT NULL, device_id INTEGER NOT NULL,
    submission_id INTEGER NOT NULL,       -- 被修订的那一版（修订前的当前版）
    revised_submission_id INTEGER,        -- 修订生成的新版本
    reason TEXT NOT NULL, requested_by TEXT, requested_at TEXT
);
CREATE TABLE IF NOT EXISTS missed_shift_verdicts(   -- 冻结的漏检结论（工单 #4 第 5 条①、第 3 条②、第 4 条）
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL, biz_date TEXT NOT NULL, shift_key TEXT NOT NULL,
    division TEXT, team TEXT,             -- 冻结时固化的归属（工单 #4 第 8 条）
    frozen_at TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'missing',  -- missing 漏检 / overturned 已改记（结论变更过程留痕，不删除）
    overturned_at TEXT, overturned_to TEXT, overturn_detail TEXT,
    UNIQUE(device_id, biz_date, shift_key)
);
CREATE TABLE IF NOT EXISTS record_corrections(      -- 后台更正 / 期后修订留痕（工单 #4 第 2 条②⑥）
    id INTEGER PRIMARY KEY,
    submission_id INTEGER NOT NULL,       -- 更正生成的新版本
    previous_submission_id INTEGER NOT NULL,
    device_id INTEGER NOT NULL, biz_date TEXT NOT NULL, shift_key TEXT NOT NULL,
    kind TEXT NOT NULL,                   -- 后台更正 / 期后修订
    corrector TEXT NOT NULL, reason TEXT NOT NULL, corrected_at TEXT NOT NULL,
    changes TEXT                          -- 逐项「点检项：原值 → 新值」，换行分隔
);
CREATE TABLE IF NOT EXISTS record_queries(          -- 「有疑问」标记（工单 #4 第 2 条③，不阻塞统计）
    id INTEGER PRIMARY KEY, submission_id INTEGER NOT NULL, device_id INTEGER NOT NULL,
    note TEXT NOT NULL, raised_by TEXT, raised_at TEXT,
    resolved_by TEXT, resolved_at TEXT, resolution TEXT
);
CREATE TABLE IF NOT EXISTS notifications(           -- 系统内通知（工单 #4 第 3 条③：补报超限通知设备管理部门）
    id INTEGER PRIMARY KEY, kind TEXT NOT NULL, device_id INTEGER, division TEXT,
    title TEXT NOT NULL, detail TEXT, dedupe_key TEXT UNIQUE,  -- 同一件事只通知一次
    created_at TEXT, handled_by TEXT, handled_at TEXT, handle_note TEXT
);
CREATE TABLE IF NOT EXISTS device_transfers(        -- 设备调拨（工单 #4 第 8 条）
    id INTEGER PRIMARY KEY, device_id INTEGER NOT NULL,
    from_division TEXT, from_team TEXT, to_division TEXT, to_team TEXT,
    transferred_at TEXT NOT NULL, transferred_by TEXT, reason TEXT
);
CREATE TABLE IF NOT EXISTS device_history_grants(   -- 调拨后新事业部查看调拨前历史的显式授权（管理员配置）
    id INTEGER PRIMARY KEY, device_id INTEGER NOT NULL, division TEXT NOT NULL,
    granted_by TEXT, granted_at TEXT, revoked_by TEXT, revoked_at TEXT
);
CREATE TABLE IF NOT EXISTS api_tokens(      -- 对外只读 API 令牌（工单 #5）
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,                   -- 用途/对接方说明，如「信息技术部报表平台」
    token_hash TEXT UNIQUE NOT NULL,      -- 令牌明文的 SHA-256；明文不入库
    token_hint TEXT NOT NULL,             -- 明文前几位，页面上核对用
    divisions_json TEXT NOT NULL,         -- 事业部范围：JSON 数组；null 表示全厂（必须在签发时明确勾选）
    endpoint_sets_json TEXT NOT NULL,     -- 授权的接口集：JSON 数组，取值见 ENDPOINT_SETS
    created_by TEXT, created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,             -- 过期时刻（厂区时间），过期即失效
    revoked_by TEXT, revoked_at TEXT, revoke_reason TEXT
);
CREATE TABLE IF NOT EXISTS api_access_log(  -- API 调用审计：每次调用一行，含被拒的（工单 #5 第 3 条）
    id INTEGER PRIMARY KEY,
    ts TEXT NOT NULL,                     -- 调用时刻（UTC，毫秒），限流按它数最近一分钟的调用
    token_id INTEGER,                     -- 认出的令牌；没带令牌或令牌无效为空
    token_name TEXT,
    remote_addr TEXT,
    method TEXT, path TEXT, query TEXT,   -- 调了什么接口、带什么参数（截断到 500 字）
    status INTEGER NOT NULL,              -- HTTP 状态码：200 成功 / 400 参数错 / 401 未认证 / 403 越权 / 429 限流…
    result_count INTEGER,                 -- 本次返回的条数（列表接口）
    duration_ms INTEGER,
    note TEXT                             -- 拒绝原因等
);
CREATE INDEX IF NOT EXISTS idx_api_access_ts ON api_access_log(ts);
CREATE INDEX IF NOT EXISTS idx_api_access_token ON api_access_log(token_id, ts);
CREATE TABLE IF NOT EXISTS qr_token_history(  -- 二维码令牌全程留痕（工单 #6 第 1 条）
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL,
    token_hash TEXT UNIQUE NOT NULL,      -- 令牌明文的 SHA-256：唯一约束保证任何发出过的令牌永不复用；明文只在 devices.qr_token 留现行一份
    token_hint TEXT NOT NULL,             -- 明文前 6 位，页面上核对新旧标签用
    issued_at TEXT NOT NULL, issued_by TEXT,
    issue_note TEXT,                      -- 建档首发 / 作废重发 / 停用占位 / 旧库补登
    revoked_at TEXT, revoked_by TEXT,     -- 为空=现行令牌；作废即刻在主系统生效
    revoke_kind TEXT,                     -- reissued 作废重发 / retired 设备停用（报废）
    revoke_reason TEXT,                   -- 作废原因（标签污损、遗失、设备转移等，必填）
    replaced_by_id INTEGER                -- 作废重发时对应的新令牌行（新旧对应关系）
);
CREATE INDEX IF NOT EXISTS idx_qr_token_history_device ON qr_token_history(device_id, id);
CREATE TABLE IF NOT EXISTS audit_log(
    id INTEGER PRIMARY KEY, ts TEXT, actor TEXT, action TEXT, detail TEXT
);
CREATE TABLE IF NOT EXISTS photo_files(
    name TEXT PRIMARY KEY,                -- 主系统生成的照片名（32 位随机十六进制 + 扩展名），不用包里的任何文件名
    kind TEXT NOT NULL,                   -- plate 铭牌照 / fault 故障照片
    device_id INTEGER NOT NULL,
    submission_id INTEGER NOT NULL,       -- 照片首次出现的那一版记录（后续版本沿用铭牌照时不再登记）
    partition TEXT NOT NULL,              -- 存储分区：服务器收到日期所属点检月的截止月份，如 2026-12
    original_bytes INTEGER NOT NULL,      -- 原图大小
    work_bytes INTEGER,                   -- 压缩工作副本大小；为空=还没生成
    stored_at TEXT NOT NULL,              -- 原图归档时刻
    processed_at TEXT,                    -- 照片处理任务（副本、指纹、EXIF、查重）完成时刻；为空=排队中
    original_purged_at TEXT,              -- 原图到期轮换清理的时刻
    work_purged_at TEXT,                  -- 工作副本到期轮换清理的时刻
    format_pending_review INTEGER NOT NULL DEFAULT 0  -- 图片解不开：原样落盘、跳过压缩/指纹，标「格式待人工核查」（工单 #8 第 5 条）
);
CREATE INDEX IF NOT EXISTS idx_photo_files_partition ON photo_files(partition);
CREATE INDEX IF NOT EXISTS idx_submissions_plate ON submissions(plate_file);
CREATE INDEX IF NOT EXISTS idx_submissions_shift ON submissions(device_id, biz_date, shift_key);
CREATE INDEX IF NOT EXISTS idx_items_submission ON submission_items(submission_id);
CREATE INDEX IF NOT EXISTS idx_events_device ON abnormal_events(device_id, item_id, state);
CREATE INDEX IF NOT EXISTS idx_exceptions_shift ON shift_exceptions(device_id, biz_date, shift_key);
CREATE TABLE IF NOT EXISTS export_audit(    -- 批量导出与二维码批量打印审计（工单 #11 第 1 条），只追加
    id INTEGER PRIMARY KEY,
    ts TEXT NOT NULL, actor TEXT NOT NULL,
    kind TEXT NOT NULL,                   -- 月度矩阵导出 / 异常清单导出 / 汇总包下载 / 二维码标签打印 / 导入错误表下载 / 纸电对账导出
    scope TEXT NOT NULL,                  -- 数据范围：账号范围 + 筛选条件（如「全厂；点检月 2026-12」）
    row_count INTEGER NOT NULL,           -- 条数，单位见 unit
    unit TEXT NOT NULL,                   -- 台设备 / 条事件 / 张标签 / 行 …
    filename TEXT
);
CREATE INDEX IF NOT EXISTS idx_export_audit_ts ON export_audit(ts);
CREATE TABLE IF NOT EXISTS device_import_batches(   -- 设备名单导入两步预检（工单 #11 第 2 条）
    id INTEGER PRIMARY KEY,
    filename TEXT,
    created_by TEXT NOT NULL, created_at TEXT NOT NULL,
    rows_json TEXT NOT NULL,              -- 逐行预检结果：行号、编号、动作（新增/更新/无变化/错误）、改动、忽略说明、错误原因
    state TEXT NOT NULL DEFAULT 'previewed',  -- previewed 待确认 / committed 已提交 / discarded 已放弃
    committed_by TEXT, committed_at TEXT,
    results_json TEXT                     -- 确认提交后的逐行结果（成功 / 失败及原因），页面可查
);
CREATE TABLE IF NOT EXISTS flag_reviews(    -- 标红复核动作逐次留痕（工单 #11 第 3 条），只追加
    id INTEGER PRIMARY KEY,
    flag_id INTEGER NOT NULL,
    stage TEXT NOT NULL,                  -- 事业部复核 / 事业部初核 / 部门终核 / 部门抽查认可 / 部门抽查退回
    actor TEXT NOT NULL, role TEXT,
    note TEXT NOT NULL,
    batch_size INTEGER NOT NULL DEFAULT 1,  -- 同原因批量复核时同一批的条数（单条复核为 1）
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_flag_reviews_flag ON flag_reviews(flag_id);
CREATE TABLE IF NOT EXISTS exemption_batches(   -- 批量免检申报（工单 #11 第 4 条）
    id INTEGER PRIMARY KEY,
    scope_kind TEXT NOT NULL,             -- all 全厂（账号范围内全部）/ division 事业部 / team 班组 / devices 多选设备
    scope_text TEXT NOT NULL,             -- 范围说明（如「事业部：精密加工事业部」）
    first_date TEXT NOT NULL, first_shift TEXT NOT NULL,   -- 起：班次归属日期 + 班次
    last_date TEXT NOT NULL, last_shift TEXT NOT NULL,     -- 止（含）
    reason TEXT NOT NULL,
    device_count INTEGER NOT NULL, shift_count INTEGER NOT NULL,  -- 覆盖设备数、生成的「设备×班次」免检条数
    created_by TEXT NOT NULL, created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS exemption_terminations(  -- 批量免检提前终止（工单 #11 第 4 条），只追加
    id INTEGER PRIMARY KEY,
    batch_id INTEGER NOT NULL,
    device_id INTEGER,                    -- 为空=整批终止；否则只终止这台设备
    from_date TEXT NOT NULL, from_shift TEXT NOT NULL,     -- 自这个班次（含）起不再免检
    revoked_count INTEGER NOT NULL,       -- 撤销的「设备×班次」条数
    note TEXT NOT NULL, terminated_by TEXT NOT NULL, terminated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS device_restorations(     -- 停用（报废）设备恢复（工单 #11 第 7 条），只追加
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL,
    previous_retired_at TEXT, previous_retired_by TEXT, previous_retire_reason TEXT,
    reason TEXT NOT NULL, restored_by TEXT NOT NULL, restored_at TEXT NOT NULL,
    new_token_hint TEXT                   -- 恢复时重新生成的令牌前 6 位（明文只在 devices.qr_token）
);
CREATE TABLE IF NOT EXISTS plate_waivers(   -- 铭牌损毁临时豁免期（工单 #11 第 6 条）
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL,
    starts_at TEXT NOT NULL, ends_at TEXT NOT NULL,   -- 豁免起止时刻（厂区时间），止 - 起 ≤ 7 天
    reason TEXT NOT NULL, set_by TEXT NOT NULL, set_at TEXT NOT NULL,
    ended_at TEXT,                        -- 结束留痕的时刻；为空=尚未登记结束（到期后由后台进程补记「到期自动恢复」）
    end_kind TEXT,                        -- 到期自动恢复 / 提前撤销
    ended_by TEXT, end_note TEXT
);
CREATE INDEX IF NOT EXISTS idx_plate_waivers_device ON plate_waivers(device_id, starts_at);
CREATE TABLE IF NOT EXISTS pilot_reconciliations(   -- 试点双轨对账（工单 #11 第 8 条）：考核以纸表为准，系统出差异
    id INTEGER PRIMARY KEY,
    scope_text TEXT NOT NULL, first_day TEXT NOT NULL, last_day TEXT NOT NULL,
    filename TEXT,                        -- 上传的纸表登记 Excel 文件名
    summary_json TEXT NOT NULL,           -- 各类差异条数
    rows_json TEXT NOT NULL,              -- 逐「设备×班次」的对账结果（只存有差异或有内容的）
    created_by TEXT NOT NULL, created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS trial_purges(    -- 试运行数据清理执行记录（工单 #11 第 8 条），只追加
    id INTEGER PRIMARY KEY,
    scope_text TEXT NOT NULL,             -- 清理范围：设备编号清单或试点标签
    device_ids_json TEXT NOT NULL,
    counts_json TEXT NOT NULL,            -- 各表删除条数、照片文件数、指纹条数
    executed_by TEXT NOT NULL, executed_at TEXT NOT NULL, note TEXT
);
""" + QUEUE_SCHEMA + IDENTITY_SCHEMA

# 旧库升级：CREATE TABLE IF NOT EXISTS 不会给已有表补列，这里逐个补上工单 #4 加的列（表: {列名: 列定义}）。
_ADDED_COLUMNS = {
    "devices": {"retired_at": "TEXT", "retired_by": "TEXT", "retire_reason": "TEXT"},
    "device_status_periods": {"planned_last_day": "TEXT"},
    "submissions": {"form_opened_at": "TEXT", "source": "TEXT NOT NULL DEFAULT '采集端'", "division": "TEXT",
                    "team": "TEXT"},
    "submission_items": {"fault_inherited": "INTEGER NOT NULL DEFAULT 0", "misfiled": "INTEGER NOT NULL DEFAULT 0"},
    "shift_exceptions": {"division": "TEXT", "team": "TEXT"},
    "flags": {"dispute_hold": "INTEGER NOT NULL DEFAULT 0", "dispute_note": "TEXT", "dispute_set_by": "TEXT",
              "dispute_set_at": "TEXT", "dispute_released_at": "TEXT"},
    "abnormal_events": {"division": "TEXT", "team": "TEXT", "void_state": "TEXT NOT NULL DEFAULT ''",
                        "void_note": "TEXT", "void_requested_at": "TEXT", "voided_by": "TEXT", "voided_at": "TEXT",
                        "dispute_hold": "INTEGER NOT NULL DEFAULT 0", "dispute_released_at": "TEXT",
                        "hold_on_retire": "INTEGER NOT NULL DEFAULT 0"},
    "monthly_packages": {"version": "INTEGER NOT NULL DEFAULT 1"},
    "photo_files": {"format_pending_review": "INTEGER NOT NULL DEFAULT 0"},
    # 工单 #10：模板版本化与判定口径
    "templates": {"current_version": "INTEGER"},
    "template_items": {"low_inclusive": "INTEGER NOT NULL DEFAULT 1", "high_inclusive": "INTEGER NOT NULL DEFAULT 1",
                       "required": "INTEGER NOT NULL DEFAULT 0"},
}
# 工单 #11：标红风险分级与分级复核、批量免检的批次与撤销、异常事件行政关闭说明、设备试点标签
_ADDED_COLUMNS["flags"].update({
    "risk": "TEXT", "staff_reviewed_at": "TEXT", "staff_reviewer": "TEXT", "staff_review_note": "TEXT",
    "spot_checked_at": "TEXT", "spot_checker": "TEXT", "spot_check_note": "TEXT"})
_ADDED_COLUMNS["shift_exceptions"].update({"batch_id": "INTEGER", "revoked_at": "TEXT", "revoked_by": "TEXT",
                                           "revoke_note": "TEXT"})
_ADDED_COLUMNS["abnormal_events"].update({"close_note": "TEXT"})
_ADDED_COLUMNS["devices"].update({"pilot_tag": "TEXT"})
_ADDED_COLUMNS["submissions"].update({"plate_hint": "TEXT"})   # 铭牌损毁豁免期内「读不清」的提示（第 6 条）
# 工单 #10 同表追加的列与上面同表的列合并（字典同键不能写两次）
_ADDED_COLUMNS["submissions"].update({"template_id": "INTEGER", "template_version": "INTEGER"})
_ADDED_COLUMNS["submission_items"].update({
    "fill_kind": "TEXT", "standard": "TEXT", "range_low": "REAL", "range_high": "REAL", "low_inclusive": "INTEGER",
    "high_inclusive": "INTEGER", "range_unit": "TEXT", "judge_basis": "TEXT"})
# 工单 #12：关键安全项、多张故障照、临时试车点检、免检到期确认（同表合并，字典同键不能写两次）
_ADDED_COLUMNS["template_items"].update({"safety_critical": "INTEGER NOT NULL DEFAULT 0"})
_ADDED_COLUMNS["submission_items"].update({"extra_fault_files": "TEXT"})
_ADDED_COLUMNS["submissions"].update({"trial_run": "INTEGER NOT NULL DEFAULT 0"})
_ADDED_COLUMNS["device_status_periods"].update({"end_confirmed_by": "TEXT", "end_confirmed_at": "TEXT"})
# 旧库升级：工单 #8 把记录编号列从 pkg_id 改名 submission_uuid（一个包从此可装多条记录；旧记录一条一包，值不变）。
# 表: (旧列名, 新列名)。必须在建表脚本之前做：建表脚本里新加的索引用新列名。
_RENAMED_COLUMNS = {"submissions": ("pkg_id", "submission_uuid"), "shift_exceptions": ("pkg_id", "submission_uuid")}


def _rename_old_columns(connection):
    """旧库列改名；网页进程与后台进程同时启动、同时改名时，另一方已改过的不算错。"""
    for table, (old, new) in _RENAMED_COLUMNS.items():
        columns = {row["name"] for row in connection.execute(f"PRAGMA table_info({table})")}
        if old in columns and new not in columns:
            try:
                connection.execute(f"ALTER TABLE {table} RENAME COLUMN {old} TO {new}")
            except sqlite3.OperationalError as error:
                if "no such column" not in str(error) and "duplicate column" not in str(error):
                    raise


def _add_missing_columns(connection):
    """给旧库补列；网页进程与后台进程同时启动、同时补列时，另一方已补上的不算错。"""
    for table, columns in _ADDED_COLUMNS.items():
        existing = {row["name"] for row in connection.execute(f"PRAGMA table_info({table})")}
        for column, definition in columns.items():
            if column in existing:
                continue
            try:
                connection.execute(f"ALTER TABLE {table} ADD COLUMN {column} {definition}")
            except sqlite3.OperationalError as error:
                if "duplicate column" not in str(error):
                    raise
    # 旧数据补固化归属：工单 #4 之前没有记，按设备当前归属补一次（此前没有调拨功能，当前归属即当时归属）
    for table in ("submissions", "abnormal_events", "shift_exceptions"):
        connection.execute(f"UPDATE {table} SET division=(SELECT division FROM devices d WHERE d.id={table}.device_id),"
                           f" team=(SELECT team FROM devices d WHERE d.id={table}.device_id) WHERE division IS NULL")


# ---------------------------------------------------------------- 工单 #11 第 5 条：设备主键与编号复用
#
# 旧库的 devices 表是「id INTEGER PRIMARY KEY + code UNIQUE」：
#   - 编号全表唯一，老设备报废后新设备没法复用原编号（只能另起编号，与既有资产台账口径对不上）；
#   - id 没有 AUTOINCREMENT，理论上可能复用已删除行的编号（设备虽不许删，但主键不可复用要由库来保证）。
# SQLite 不能直接去掉列上的 UNIQUE，只能重建表：新表 id 为 AUTOINCREMENT、code 不带 UNIQUE，另建部分唯一索引
# 「非报废设备（retired_at 为空）的编号唯一」。行数据与 id 原样搬过去，所有按 device_id 关联的表不受影响。
_DEVICES_ACTIVE_CODE_INDEX = ("CREATE UNIQUE INDEX IF NOT EXISTS idx_devices_code_active ON devices(code) "
                              "WHERE retired_at IS NULL")


def _rebuild_devices_table_if_old(connection):
    """旧库升级：重建 devices 表（见上）。网页进程与后台进程同时启动时，用 BEGIN IMMEDIATE 串行，另一方再查一遍就跳过。"""
    def is_old():
        row = connection.execute("SELECT sql FROM sqlite_master WHERE type='table' AND name='devices'").fetchone()
        return row is not None and "AUTOINCREMENT" not in row["sql"].upper()
    if not is_old():
        return
    connection.commit()
    connection.execute("BEGIN IMMEDIATE")
    try:
        if is_old():
            create_sql = SCHEMA[SCHEMA.index("CREATE TABLE IF NOT EXISTS devices("):]
            create_sql = create_sql[:create_sql.index(");") + 2]
            new_columns = [row["name"] for row in connection.execute("PRAGMA table_info(devices)")]
            connection.execute(create_sql.replace("IF NOT EXISTS devices(", "devices_rebuild(", 1))
            rebuilt = {row["name"] for row in connection.execute("PRAGMA table_info(devices_rebuild)")}
            columns = ", ".join(column for column in new_columns if column in rebuilt)
            connection.execute(f"INSERT INTO devices_rebuild({columns}) SELECT {columns} FROM devices")
            connection.execute("DROP TABLE devices")
            connection.execute("ALTER TABLE devices_rebuild RENAME TO devices")
        connection.commit()
    except Exception:
        connection.rollback()
        raise


# 只追加的留痕表（工单 #11 第 1 条）：任何角色（含管理员）在应用里都改不了、删不掉——不只是页面上不给按钮，
# 而是库里的触发器直接拒绝 UPDATE/DELETE，哪段代码写错了也改不动。整库恢复（工单 #7，按备份点整体替换数据库文件）
# 不经过这些触发器，那是运维层面的「回到某个时间点」，不是改写历史。
_APPEND_ONLY_TABLES = ("audit_log", "record_corrections", "api_access_log", "export_audit", "flag_reviews",
                       "exemption_terminations", "device_restorations", "trial_purges")


def _install_guard_triggers(connection):
    """建只追加触发器、device_id 不可变与设备不许删除的触发器、非报废设备编号唯一索引（幂等）。"""
    for table in _APPEND_ONLY_TABLES:
        for action in ("UPDATE", "DELETE"):
            connection.execute(
                f"CREATE TRIGGER IF NOT EXISTS {table}_append_only_{action.lower()} BEFORE {action} ON {table} "
                f"BEGIN SELECT RAISE(ABORT, '{table} 只追加，不许改删（工单 #11 第 1 条）'); END")
    connection.execute("CREATE TRIGGER IF NOT EXISTS devices_id_immutable BEFORE UPDATE OF id ON devices "
                       "WHEN NEW.id IS NOT OLD.id "
                       "BEGIN SELECT RAISE(ABORT, 'device_id 不可变（工单 #11 第 5 条）'); END")
    connection.execute("CREATE TRIGGER IF NOT EXISTS devices_no_delete BEFORE DELETE ON devices "
                       "BEGIN SELECT RAISE(ABORT, '设备档案只许停用、不许删除（工单 #4 第 8 条）'); END")
    connection.execute(_DEVICES_ACTIVE_CODE_INDEX)


class MainPaths:
    """主系统用到的目录，统一由环境变量配置（容器与本地进程方式都靠它）。"""

    def __init__(self):
        base = os.path.dirname(os.path.abspath(__file__))
        self.data_dir = os.environ.get("MAIN_DATA", os.path.join(base, "data"))
        self.ferry_inbox = os.environ.get("FERRY_INBOX", os.path.join(base, "..", "bus", "inbox"))
        self.config_outbox = os.environ.get("CONFIG_OUTBOX", os.path.join(base, "..", "bus", "config-outbox"))
        self.database_file = os.path.join(self.data_dir, "main.db")
        self.photo_dir = os.path.join(self.data_dir, "photos")              # 原图归档与工作副本，见 photo_store.py
        # 导入待处理区：后台进程把收件箱里的包先移到这里再登记导入任务，任务完成后移去归档/隔离区
        self.import_staging_dir = os.path.join(self.data_dir, "ferry-staging")
        self.imported_dir = os.path.join(self.data_dir, "ferry-imported")   # 已导入包归档
        self.rejected_dir = os.path.join(self.data_dir, "ferry-rejected")   # 拒收包隔离区
        # 作废令牌拦截区（工单 #6、#8）：摆渡间隙里用已作废标签提交的记录原样留在这里待处理，不入正式账；
        # 工单 #8 起逐条保存为 JSON（held_records 表登记），设备部门/事业部设备员在「拦截待处理」页放行或作废
        self.held_dir = os.path.join(self.data_dir, "ferry-held")
        self.monthly_dir = os.path.join(self.data_dir, "monthly")           # 点检月汇总包

    def ensure(self):
        for path in (self.data_dir, self.ferry_inbox, self.config_outbox, self.photo_dir, self.import_staging_dir,
                     self.imported_dir, self.rejected_dir, self.held_dir, self.monthly_dir):
            os.makedirs(path, exist_ok=True)


PATHS = MainPaths()


def connect(database_file=None):
    """新建一个数据库连接。每个请求、每个后台线程各用各的连接，不跨线程共享。"""
    connection = sqlite3.connect(database_file or PATHS.database_file, timeout=LOCK_WAIT_SECONDS)
    connection.row_factory = sqlite3.Row
    return connection


def initialize():
    """建目录、建表（含独立指纹库）。WAL 模式让网页读与后台进程写互不阻塞。"""
    from main import fingerprint_store  # 延迟导入：指纹库模块要用本模块的 PATHS
    PATHS.ensure()
    connection = connect()
    enable_wal_mode(connection)
    _rename_old_columns(connection)
    connection.executescript(SCHEMA)
    _add_missing_columns(connection)
    _rebuild_devices_table_if_old(connection)   # 工单 #11 第 5 条
    _install_guard_triggers(connection)          # 工单 #11 第 1、5 条
    from main.device_registry import backfill_token_history  # 延迟导入：设备模块依赖本模块
    backfill_token_history(connection)
    from main.template_versions import backfill_versioning  # 延迟导入：模板版本模块依赖本模块
    backfill_versioning(connection)
    from main.flag_review import backfill_risk  # 延迟导入：工单 #11 第 3 条，旧标红补风险等级
    backfill_risk(connection)
    connection.commit()
    connection.close()
    fingerprint_store.initialize()


# 工单 #9 第 2 条：非原终端的「追加异常补充上报」也存进 submissions 表（照片、标红、异常事件的关联都沿用），
# 用 record_state / source 区分：版本号记 0、不进本班版本链、不当作当前版、不计本班完成，只作为一次独立的「异常」观察
RECORD_STATE_SUPPLEMENT = "supplement"
SOURCE_SUPPLEMENT = "补充上报"


# 「这个文件名是不是某条逐项结果的故障照」的 SQL 条件（工单 #12 第 6 条：第 1 张在 fault_file，第 2、3 张在
# extra_fault_files 的 JSON 列表里）。用法：WHERE {fault_file_match_sql()}，参数传两次同一个文件名；
# 表带别名时传别名（如 fault_file_match_sql("i")）。
# 照片名是主系统生成的「随机十六进制.扩展名」，不含引号与通配符，按带引号的子串查不会误中别的文件。
def fault_file_match_sql(alias=""):
    prefix = f"{alias}." if alias else ""
    return (f"({prefix}fault_file=? OR instr(COALESCE({prefix}extra_fault_files, ''), '\"' || ? || '\"') > 0)")


FAULT_FILE_MATCH_SQL = fault_file_match_sql()


def item_fault_files(item):
    """一条逐项结果的全部故障照文件名（第 1 张在前；工单 #12 第 6 条起最多 3 张）。item 为库行或 dict。"""
    names = [item["fault_file"]] if item["fault_file"] else []
    keys = item.keys()
    if "extra_fault_files" in keys and item["extra_fault_files"]:
        names += [name for name in json.loads(item["extra_fault_files"]) if name]
    return names


def now_text():
    return factory_now().isoformat(timespec="seconds")


def record_audit(connection, actor, action, detail):
    """写一条操作留痕。必须用调用方的同一个连接（随调用方事务一起提交）。

    v0 在这里另开连接写库，而调用方的连接还握着写锁，导致「退回」「批量改应检班次」必然报 database is locked。
    """
    connection.execute("INSERT INTO audit_log(ts, actor, action, detail) VALUES (?,?,?,?)",
                       (now_text(), actor, action, detail))
