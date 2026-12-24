-- 第 3 版（工单 #43；用户 2026-12-13 定「迁移账号专门放行」）：试运行清理清得掉三张禁删留痕表里范围内设备的记录。
--   涉及的表：「有疑问」标记 record_queries、期后修订单 post_close_revisions、删项迁移 item_event_migrations。
--   原护栏：整行禁删（第 1 版触发器，对所有账号生效）；应用账号也没有 DELETE 权限。
--   改后：只有同时满足两条的删除放行，其余照旧报「只追加留痕表，不许改删」：
--     ① 执行账号是表的主人（迁移账号）；应用账号连 DELETE 权限都没有，这条护栏之外还有授权那一道；
--     ② 本事务里设了 SET LOCAL ei.trial_purge = 'on'（只有试运行清理命令设，事务结束自动失效），
--        迁移账号平时误删一样被拦。
--   改（UPDATE）与清空（TRUNCATE）一律照旧禁止；正式投产后设 TRIAL_PURGE_DISABLED=1，清理命令整体拒绝执行。
CREATE FUNCTION ei_forbid_delete_unless_trial_purge() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF current_setting('ei.trial_purge', true) = 'on'
       AND current_user = (SELECT pg_get_userbyid(relowner) FROM pg_class WHERE oid = TG_RELID) THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION '只追加留痕表，不许改删' USING ERRCODE = 'P0001';
END $$;

DROP TRIGGER item_event_migrations_append_only ON item_event_migrations;
CREATE TRIGGER item_event_migrations_append_only BEFORE UPDATE ON item_event_migrations FOR EACH ROW EXECUTE FUNCTION ei_forbid_change('只追加留痕表，不许改删');
CREATE TRIGGER item_event_migrations_trial_purge_only BEFORE DELETE ON item_event_migrations FOR EACH ROW EXECUTE FUNCTION ei_forbid_delete_unless_trial_purge();

DROP TRIGGER post_close_revisions_append_only ON post_close_revisions;
CREATE TRIGGER post_close_revisions_append_only BEFORE UPDATE ON post_close_revisions FOR EACH ROW EXECUTE FUNCTION ei_forbid_change('只追加留痕表，不许改删');
CREATE TRIGGER post_close_revisions_trial_purge_only BEFORE DELETE ON post_close_revisions FOR EACH ROW EXECUTE FUNCTION ei_forbid_delete_unless_trial_purge();

DROP TRIGGER record_queries_append_only_delete ON record_queries;
CREATE TRIGGER record_queries_trial_purge_only BEFORE DELETE ON record_queries FOR EACH ROW EXECUTE FUNCTION ei_forbid_delete_unless_trial_purge();
