-- 第 7 版（工单 #29② + #30①）：
--   1. #29②（项目方 2026-12-14 裁定）：
--      - 未鉴权/无效令牌的 API 拒收改按 IP×分钟聚合进可轮换表 api_rejected_agg（默认保留 30 天），不进 api_access_log 明细；
--      - api_access_log 仅留已鉴权调用明细，180 天后按批归档 JSONL.gz 再清：
--        更新（UPDATE）与整表清空（TRUNCATE）照旧一律禁止；删除（DELETE）只对设置了事务内标记
--        SET LOCAL ei.api_log_archive_purge = 'on' 的归档清理事务放行，平时任何误删仍被护栏拦住。
--      - 补 ts COLLATE "C" 索引支撑按保留期分批归档清理。
--   2. #30①：摆渡链路中断表 ferry_link_outages 增加 last_reminded_at / remind_count，用于每 24 小时持续提醒。

CREATE TABLE api_rejected_agg(                  -- 未鉴权/无效令牌 API 拒收聚合表（#29②，可按 30 天轮换清理）
    bucket_minute TEXT NOT NULL,                -- UTC 分钟桶（YYYY-MM-DDTHH:MMZ）
    remote_addr TEXT NOT NULL,                  -- 调用方来源地址
    status BIGINT NOT NULL,                     -- HTTP 状态码（401/403 等）
    error_code TEXT NOT NULL,                   -- 拒收错误码（token_missing/token_invalid/link_invalid 等）
    hits BIGINT NOT NULL DEFAULT 1,             -- 本分钟同来源同错误码累计次数
    last_path TEXT NOT NULL DEFAULT '',         -- 最近一次请求路径（截断）
    last_seen_at TEXT NOT NULL,                 -- 最近一次命中时刻（UTC RFC3339）
    PRIMARY KEY (bucket_minute, remote_addr, status, error_code)
);

CREATE INDEX idx_api_rejected_agg_minute ON api_rejected_agg(bucket_minute COLLATE "C");
CREATE INDEX idx_api_access_ts ON api_access_log(ts COLLATE "C", id);

CREATE FUNCTION ei_forbid_delete_unless_api_archive() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF current_setting('ei.api_log_archive_purge', true) = 'on' THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION '只追加留痕表，不许改删' USING ERRCODE = 'P0001';
END $$;

DROP TRIGGER api_access_log_append_only ON api_access_log;
CREATE TRIGGER api_access_log_append_only BEFORE UPDATE ON api_access_log FOR EACH ROW EXECUTE FUNCTION ei_forbid_change('只追加留痕表，不许改删');
CREATE TRIGGER api_access_log_archive_purge_only BEFORE DELETE ON api_access_log FOR EACH ROW EXECUTE FUNCTION ei_forbid_delete_unless_api_archive();

ALTER TABLE ferry_link_outages ADD COLUMN last_reminded_at TEXT;
ALTER TABLE ferry_link_outages ADD COLUMN remind_count BIGINT NOT NULL DEFAULT 0;
