-- 第 9 版（工单 #36；项目方 2026-12-12 定「9三年」；2026-12-14 15:55 改定：留痕表与操作留痕总账 audit_log 的保留期
--   可选，默认永久保留，可设保留几年）：
--   点检数据按点检月满三年后到期清理（清理程序见 crates/ei-main/src/retention/pg.rs）；
--   留痕表、audit_log 只有部署方设了保留年数才清（crates/ei-main/src/retention/trail.rs），不设永久保留。
--
--   1. 删除护栏开口（照第 3 版试运行清理的做法，只给迁移账号放行）：
--      新函数 ei_forbid_delete_unless_owner_purge()：执行账号是表的主人（迁移账号）且本事务设了
--        SET LOCAL ei.trial_purge = 'on'（试运行清理，#43）或 SET LOCAL ei.retention_purge = 'on'（到期清理，本单）
--      的删除放行，其余照旧报「只追加留痕表，不许改删」。
--      覆盖的表：第 3 版已开口的三张（record_queries、post_close_revisions、item_event_migrations）改挂新函数（口径只多不少），
--      另加可设保留期的六张：record_corrections、flag_reviews、exemption_batches、exemption_terminations、monthly_package_files、
--      post_close_adjustments。改（UPDATE）与清空（TRUNCATE）一律照旧禁止；应用账号照旧没有这些表的 DELETE 权限（grants.rs 不变）。
--      audit_log 另挂只认到期清理开关的 ei_forbid_delete_unless_owner_retention()（试运行清理照旧删不了它）。
--      不开口、照旧整行禁删的：export_audit、trial_purges、device_restorations、
--      device_transfers、qr_token_history、api_access_log（另有 #29② 归档口径）。
--
--   2. 清理登记三张表（迁移账号写，应用账号只读，见 grants.rs READ_ONLY）：
--      retention_purges：每个点检月一行，记状态、累计条数、文件数、轮次；
--      retention_purge_devices：每个点检月 × 设备一行，每批删除与本行计数在同一个短事务里提交，
--        中途停止或崩溃后下轮照实际剩余数据接着删，计数不重不漏；按设备分行也让多个清理线程互不争同一行；
--      retention_trail_purges：留痕表 / audit_log 按保留年数清的每一轮（有删除才记一行）。
--
--   3. 清理按「设备 + 点检记录编号」找关联行，补几条索引（建索引在迁移事务里，表大时会短暂挡写，发版窗口执行）。

CREATE FUNCTION ei_forbid_delete_unless_owner_purge() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF (current_setting('ei.trial_purge', true) = 'on' OR current_setting('ei.retention_purge', true) = 'on')
       AND current_user = (SELECT pg_get_userbyid(relowner) FROM pg_class WHERE oid = TG_RELID) THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION '只追加留痕表，不许改删' USING ERRCODE = 'P0001';
END $$;

-- 第 3 版已开口的三张：删除触发器改挂新函数
DROP TRIGGER item_event_migrations_trial_purge_only ON item_event_migrations;
CREATE TRIGGER item_event_migrations_owner_purge_only BEFORE DELETE ON item_event_migrations FOR EACH ROW EXECUTE FUNCTION ei_forbid_delete_unless_owner_purge();
DROP TRIGGER post_close_revisions_trial_purge_only ON post_close_revisions;
CREATE TRIGGER post_close_revisions_owner_purge_only BEFORE DELETE ON post_close_revisions FOR EACH ROW EXECUTE FUNCTION ei_forbid_delete_unless_owner_purge();
DROP TRIGGER record_queries_trial_purge_only ON record_queries;
CREATE TRIGGER record_queries_owner_purge_only BEFORE DELETE ON record_queries FOR EACH ROW EXECUTE FUNCTION ei_forbid_delete_unless_owner_purge();

-- 本单新开口的整行只追加表：拆成「改照旧禁止」+「删只对表主人的清理事务放行」
DROP TRIGGER record_corrections_append_only ON record_corrections;
CREATE TRIGGER record_corrections_append_only BEFORE UPDATE ON record_corrections FOR EACH ROW EXECUTE FUNCTION ei_forbid_change('只追加留痕表，不许改删');
CREATE TRIGGER record_corrections_owner_purge_only BEFORE DELETE ON record_corrections FOR EACH ROW EXECUTE FUNCTION ei_forbid_delete_unless_owner_purge();

DROP TRIGGER flag_reviews_append_only ON flag_reviews;
CREATE TRIGGER flag_reviews_append_only BEFORE UPDATE ON flag_reviews FOR EACH ROW EXECUTE FUNCTION ei_forbid_change('只追加留痕表，不许改删');
CREATE TRIGGER flag_reviews_owner_purge_only BEFORE DELETE ON flag_reviews FOR EACH ROW EXECUTE FUNCTION ei_forbid_delete_unless_owner_purge();

DROP TRIGGER exemption_batches_append_only ON exemption_batches;
CREATE TRIGGER exemption_batches_append_only BEFORE UPDATE ON exemption_batches FOR EACH ROW EXECUTE FUNCTION ei_forbid_change('只追加留痕表，不许改删');
CREATE TRIGGER exemption_batches_owner_purge_only BEFORE DELETE ON exemption_batches FOR EACH ROW EXECUTE FUNCTION ei_forbid_delete_unless_owner_purge();

DROP TRIGGER exemption_terminations_append_only ON exemption_terminations;
CREATE TRIGGER exemption_terminations_append_only BEFORE UPDATE ON exemption_terminations FOR EACH ROW EXECUTE FUNCTION ei_forbid_change('只追加留痕表，不许改删');
CREATE TRIGGER exemption_terminations_owner_purge_only BEFORE DELETE ON exemption_terminations FOR EACH ROW EXECUTE FUNCTION ei_forbid_delete_unless_owner_purge();

DROP TRIGGER monthly_package_files_append_only ON monthly_package_files;
CREATE TRIGGER monthly_package_files_append_only BEFORE UPDATE ON monthly_package_files FOR EACH ROW EXECUTE FUNCTION ei_forbid_change('只追加留痕表，不许改删');
CREATE TRIGGER monthly_package_files_owner_purge_only BEFORE DELETE ON monthly_package_files FOR EACH ROW EXECUTE FUNCTION ei_forbid_delete_unless_owner_purge();

-- 期后调整说明：补写一次的更新护栏（ei_post_close_adjustments_guard）不动，只换删除护栏
DROP TRIGGER post_close_adjustments_append_only_delete ON post_close_adjustments;
CREATE TRIGGER post_close_adjustments_owner_purge_only BEFORE DELETE ON post_close_adjustments FOR EACH ROW EXECUTE FUNCTION ei_forbid_delete_unless_owner_purge();

-- 操作留痕总账：改照旧禁止，删除只对「表的主人 + 到期清理开关」放行（部署方设了 MAIN_RETENTION_AUDIT_YEARS 才会去删）
CREATE FUNCTION ei_forbid_delete_unless_owner_retention() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF current_setting('ei.retention_purge', true) = 'on'
       AND current_user = (SELECT pg_get_userbyid(relowner) FROM pg_class WHERE oid = TG_RELID) THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION '只追加留痕表，不许改删' USING ERRCODE = 'P0001';
END $$;
DROP TRIGGER audit_log_append_only ON audit_log;
CREATE TRIGGER audit_log_append_only BEFORE UPDATE ON audit_log FOR EACH ROW EXECUTE FUNCTION ei_forbid_change('只追加留痕表，不许改删');
CREATE TRIGGER audit_log_owner_retention_only BEFORE DELETE ON audit_log FOR EACH ROW EXECUTE FUNCTION ei_forbid_delete_unless_owner_retention();

CREATE TABLE retention_purges(                  -- 点检数据到期清理登记（#36）：每个点检月一行
    month_label TEXT PRIMARY KEY,                -- 点检月区间文字，如 2023-10-21 ~ 2023-11-20（同 monthly_packages）
    month_start TEXT NOT NULL,                   -- 点检月首日 YYYY-MM-DD
    month_end TEXT NOT NULL,                     -- 点检月截止日 YYYY-MM-DD
    due_on TEXT NOT NULL,                        -- 到期日：截止日满保留年数后的第一天，当天起清
    retention_years BIGINT NOT NULL,             -- 清理时用的保留年数
    status TEXT NOT NULL,                        -- running 清理中（中途停了下轮接着清）/ done 本月已清完（扣下的行另计）
    rounds BIGINT NOT NULL DEFAULT 0,            -- 清过几轮（争议解除等扣下的行放开后，下轮会再清一次）
    counts_json TEXT NOT NULL DEFAULT '{}',      -- 各表累计删除条数（收尾时按设备行汇总）
    files_removed BIGINT NOT NULL DEFAULT 0,     -- 累计删除的照片与汇总包文件数
    kept_shifts BIGINT NOT NULL DEFAULT 0,       -- 最近一轮收尾时仍扣着没清的班次数（待复核、争议保留、未跟进疑问、关联事件未到期）
    kept_detail TEXT NOT NULL DEFAULT '',        -- 扣下的原因与条数
    started_at TEXT NOT NULL,
    finished_at TEXT,
    checked_on TEXT,                             -- 最近一次清完收尾的清理日（清理轮的「今天」，YYYY-MM-DD）：同一清理日不再复查
    duration_ms BIGINT NOT NULL DEFAULT 0,       -- 累计耗时（毫秒，含批间停顿）
    executed_by TEXT NOT NULL                    -- 执行者（后台清理线程 / 命令行执行人）
);

CREATE TABLE retention_purge_devices(           -- 到期清理按设备的进度与计数（#36）：每批删除与本行计数同一个短事务提交
    month_label TEXT NOT NULL,
    device_id BIGINT NOT NULL,
    counts_json TEXT NOT NULL DEFAULT '{}',      -- 本设备本月各表累计删除条数
    batches BIGINT NOT NULL DEFAULT 0,           -- 已提交的批数
    files_pending TEXT NOT NULL DEFAULT '[]',    -- 已删登记、待删的照片文件（[分区, 文件名]，提交后删文件，删完清空；崩溃后下轮补删）
    updated_at TEXT NOT NULL,
    PRIMARY KEY (month_label, device_id)
);

CREATE TABLE retention_trail_purges(            -- 留痕表 / 操作留痕总账按保留年数清理的登记（项目方 2026-12-14 定可选、默认永久）
    id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    kind TEXT NOT NULL,                          -- trail 留痕表 / audit 操作留痕总账
    retention_years BIGINT NOT NULL,             -- 这一轮用的保留年数
    cutoff TEXT NOT NULL,                        -- 记录日期不晚于这天的才清
    status TEXT NOT NULL,                        -- done 清到头 / partial 中途停了，下轮接着清
    counts_json TEXT NOT NULL DEFAULT '{}',      -- 各表删除条数
    batches BIGINT NOT NULL DEFAULT 0,
    longest_batch_ms BIGINT NOT NULL DEFAULT 0,
    started_at TEXT NOT NULL,
    finished_at TEXT NOT NULL,
    duration_ms BIGINT NOT NULL DEFAULT 0,
    executed_by TEXT NOT NULL
);

CREATE INDEX idx_photo_files_submission ON photo_files(submission_id);
CREATE INDEX idx_exemption_terminations_batch ON exemption_terminations(batch_id);
CREATE INDEX idx_held_records_device ON held_records(device_id, held_at COLLATE "C");
