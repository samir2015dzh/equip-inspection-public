-- 第 8 版（工单 #35 第 2 件，项目方 2026-12-12「8各管各的」）：「异常补充上报」模块开关由全厂一个改为各事业部各一个。
--   1. 新表 collector_division_switches：按「模块 × 事业部」各一行；某事业部没有行 = 关（新事业部默认关，同 #21 默认关口径）。
--   2. 老表 collector_switches（#21 的全厂一行）保留不删，加一列 split_at 记它哪天已拆成按事业部的行；应用不再读它的开关值。
--      不删不改结构的原因：从 SQLite 旧库一次性搬数据（#45，`main migrate-to-pg`）按列名照抄、按主键对账，
--      旧库里这张表只有全厂一行；它留着，搬数与校验照旧能过，搬完再由同一个拆分函数拆一次（见 migrate_to_pg::run）。
--   3. 拆分函数 ei_split_collector_switches(时刻, 操作人)：把还没拆过（split_at 为空）的全厂开关，按它当前的值给每个已有事业部
--      （设备档案里出现过的事业部 + 维护过快捷标签的事业部）各写一行，升级前后各事业部的实际效果不变；记上 split_at，
--      并写一条操作留痕。拆过的不再拆，所以重复调用不会把后来新增的事业部也打开。本迁移在末尾调用一次（已在用的库升级时拆），
--      搬数命令校验通过后在同一事务里再调用一次（空库先迁到最新、再搬进旧库的全厂一行时拆）。

CREATE TABLE collector_division_switches(    -- 采集端可开关模块（#35）：每个「模块 × 事业部」一行，没有行 = 关
    module TEXT NOT NULL,                     -- abnormal_report = 异常补充上报
    division TEXT NOT NULL,                   -- 事业部（与设备档案同名）
    enabled BIGINT NOT NULL,                  -- 1 开 / 0 关
    updated_by TEXT NOT NULL, updated_at TEXT NOT NULL,
    PRIMARY KEY (module, division)
);

ALTER TABLE collector_switches ADD COLUMN split_at TEXT;   -- 已拆成按事业部的行的时刻（#35）；为空 = 还没拆

CREATE FUNCTION ei_split_collector_switches(at_text TEXT, actor_text TEXT) RETURNS BIGINT LANGUAGE plpgsql AS $$
DECLARE
    legacy RECORD;
    written BIGINT;
    total BIGINT := 0;
    module_name TEXT;
    word TEXT;
BEGIN
    FOR legacy IN SELECT module, enabled, updated_by, updated_at FROM collector_switches WHERE split_at IS NULL ORDER BY module FOR UPDATE LOOP
        INSERT INTO collector_division_switches(module, division, enabled, updated_by, updated_at)
            SELECT legacy.module, d.division, legacy.enabled, legacy.updated_by, legacy.updated_at
            FROM (SELECT division FROM devices WHERE division <> '' UNION SELECT division FROM fault_tag_lists WHERE division <> '') d
            ON CONFLICT (module, division) DO NOTHING;
        GET DIAGNOSTICS written = ROW_COUNT;
        UPDATE collector_switches SET split_at = at_text WHERE module = legacy.module;
        module_name := CASE legacy.module WHEN 'abnormal_report' THEN '异常补充上报' ELSE legacy.module END;
        word := CASE WHEN legacy.enabled <> 0 THEN '开' ELSE '关' END;
        INSERT INTO audit_log(ts, actor, action, detail) VALUES (
            at_text, actor_text, '采集端模块开关',
            format('%s：全厂一个开关（%s）改为各事业部各一个，%s 个已有事业部各继承「%s」；之后新增的事业部默认关（工单 #35）',
                   module_name, word, written, word));
        total := total + written;
    END LOOP;
    RETURN total;
END $$;

REVOKE EXECUTE ON FUNCTION ei_split_collector_switches(TEXT, TEXT) FROM PUBLIC;

SELECT ei_split_collector_switches(
    to_char(now() AT TIME ZONE 'Asia/Shanghai', 'YYYY-MM-DD"T"HH24:MI:SS.US') || '+08:00',
    '系统（升级迁移，工单 #35）'
);
