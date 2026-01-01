-- 第 13 版（工单 #61）：出表/导出版式补交付要用、系统里原来没有的两样数据。
--   1. devices 加五列（项目方 2026-12-22 定「设备名单加几列」）：专项维保标记（出表时编号带星号）、型号规格、制造国厂、
--      制造日期、是否数控。都有缺省值，老的名单导入表不带这些列照样能用。
--   2. shift_work_hours：每班工作时间设置（项目方 2026-12-22 定「不要写死，给个可以设置的地方」）。停运时间 =
--      当月班次数 × 每班工作时间 − 运行时间 − 维修时间。按点检月生效：改了只影响生效月及之后，不改写以前月份已经报出去的数。
--      没有行时按班次起止时刻的实际时长（业务规格 第 6 条：早 8、中 7.5、晚 8.5 小时）。
--   新列有缺省值、新表为空，从 SQLite 旧库搬数（#45）的口径不受影响。

ALTER TABLE devices ADD COLUMN special_care BIGINT NOT NULL DEFAULT 0 CHECK (special_care IN (0, 1)); -- 1 = 专项维保设备
ALTER TABLE devices ADD COLUMN model TEXT NOT NULL DEFAULT '';          -- 型号规格
ALTER TABLE devices ADD COLUMN maker TEXT NOT NULL DEFAULT '';          -- 制造国厂
ALTER TABLE devices ADD COLUMN made_on TEXT NOT NULL DEFAULT '';        -- 制造日期（台账写法不一，按原文存，不参与计算）
ALTER TABLE devices ADD COLUMN cnc BIGINT NOT NULL DEFAULT 0 CHECK (cnc IN (0, 1));                   -- 1 = 数控设备

CREATE TABLE shift_work_hours(                          -- 每班工作时间设置（#61），按点检月生效
    effective_month TEXT PRIMARY KEY CHECK (effective_month ~ '^[0-9]{4}-[0-9]{2}$'), -- 生效点检月 YYYY-MM（截止月）
    early_hours DOUBLE PRECISION NOT NULL CHECK (early_hours > 0 AND early_hours <= 24), -- 早班小时数
    mid_hours DOUBLE PRECISION NOT NULL CHECK (mid_hours > 0 AND mid_hours <= 24),       -- 中班小时数
    night_hours DOUBLE PRECISION NOT NULL CHECK (night_hours > 0 AND night_hours <= 24), -- 晚班小时数
    updated_by TEXT NOT NULL,                           -- 最后修改人
    updated_at TEXT NOT NULL                            -- 最后修改时刻
);
