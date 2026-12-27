//! 规模造数：在种子库（样例模板 + 样例设备）上直接往 PostgreSQL 批量造历史（数据全是虚构的），
//! 给规模验收（tests_pg47）与逐条查询实测（tests_t70）用。不经业务代码、不判定，只把行摆成日常运行该有的样子。

use crate::pg::write_tx;
use crate::tests_pgweb::PgFixture;
use crate::{events, ledger, photos, store, templates_store};
use chrono::{Datelike, Duration, Months, NaiveDate, NaiveTime};
use ei_core::calendar::{SHIFTS_IN_ORDER, factory_now, moment_text, shift_times};

/// 收到日所属的照片分区名（点检月截止月：20 日及以前归本月，21 日起归下月；业务规格 第 10 条）。
fn partition_of(day: NaiveDate) -> String {
    let month = if day.day() <= 20 { day } else { next_month(day) };
    format!("{:04}-{:02}", month.year(), month.month())
}

/// 下个月的 1 日。
fn next_month(day: NaiveDate) -> NaiveDate {
    day.with_day(1).expect("月初").checked_add_months(Months::new(1)).expect("下月")
}

/// 造规模数据。
///
/// `devices` 台设备（含种子 8 台，其余按 101-01 克隆成 SC-0008 起的虚构设备、同一样例模板）× `days` 天历史 × 每天三班各一版（最近 3 天留空，
/// 压测投递落在这几天）；最老的两个完整点检月分区带铭牌照（每条一张），其中 `fault_photos` 张故障照；标红每 10 条记录一条（其中每 10 条有 1 条
/// 未复核）；故障照 20% 关联进行中异常事件、30% 关联早已关闭的事件，同设备同项不重叠；101-01 的第一项每 50 班异常一天，它的事件链按点检结果重算。
/// 造完收集一次统计信息（ANALYZE）：不收的话头几分钟查询计划很差，量出来的不是正常运行的样子。
pub(crate) fn build_scale_data(fx: &PgFixture, devices: usize, days: usize, fault_photos: usize) {
    let mut client = fx.test_db.migrator_client();
    let anchor = fx.device("101-01");
    let items = templates_store::pg::current_items(&mut client, anchor.template_id.expect("绑定模板")).expect("查点检项").expect("有点检项");
    let created_at = moment_text(&(factory_now() - Duration::days(days as i64 + 10)));
    client.execute("UPDATE devices SET created_at=$1", &[&created_at]).expect("建档时间前推");
    client
        .execute(
            "INSERT INTO devices(code, name, division, team, category, template_id, qr_token, created_at) \
             SELECT 'SC-' || lpad(n::text, 4, '0'), name, division, team, category, template_id, 'scale-token-' || lpad(n::text, 6, '0'), created_at \
             FROM devices, generate_series((SELECT COUNT(*) FROM devices), $2) n WHERE id=$1 ORDER BY n",
            &[&anchor.id, &(devices as i64 - 1)],
        )
        .expect("克隆设备");
    let device_count: i64 = client.query_one("SELECT COUNT(*) FROM devices", &[]).expect("计数").get(0);

    let today = factory_now().date_naive();
    let first_day = today - Duration::days(days as i64);
    // 最老的两个完整分区带照片
    let first_partition = partition_of(next_month(first_day).with_day(21).expect("21 日"));
    let second_partition = partition_of(NaiveDate::parse_from_str(&format!("{first_partition}-21"), "%Y-%m-%d").expect("日期"));
    let photo_partitions = vec![first_partition, second_partition];
    for partition in &photo_partitions {
        std::fs::create_dir_all(store::originals_root(&fx.config).join(partition)).expect("分区目录");
    }
    let shift_keys: Vec<&str> = SHIFTS_IN_ORDER.iter().map(|shift| shift.key()).collect();
    // 每班上班后 30 分钟收到（从当天零点起的分钟数）
    let received_minutes: Vec<i64> = SHIFTS_IN_ORDER
        .iter()
        .map(|shift| (shift_times(first_day, *shift).starts_at.naive_local() - first_day.and_time(NaiveTime::MIN)).num_minutes() + 30)
        .collect();
    let fault_every = (2 * 30 * 3 * device_count / fault_photos.max(1) as i64).max(1);

    // 一条点检记录一行的底表：先后按日、班次、设备；n 是总序号，w 是带照片那两个分区内的序号，fault 是第几张故障照（没有为空）
    client
        .batch_execute(
            "CREATE TEMP TABLE scale_slots(n BIGINT PRIMARY KEY, device_id BIGINT, division TEXT, day_offset BIGINT, day TEXT, shift TEXT, \
             received TEXT, closed TEXT, partition TEXT, w BIGINT, fault BIGINT)",
        )
        .expect("底表");
    let made = client
        .execute(
            "INSERT INTO scale_slots \
             SELECT row_number() OVER (ORDER BY day, position, d.id), d.id, d.division, o, to_char(day, 'YYYY-MM-DD'), shift, \
                    to_char(day + minutes * INTERVAL '1 minute', 'YYYY-MM-DD\"T\"HH24:MI:SS.US') || '+08:00', \
                    to_char(day + minutes * INTERVAL '1 minute' + INTERVAL '1 day', 'YYYY-MM-DD\"T\"HH24:MI:SS.US') || '+08:00', \
                    to_char(CASE WHEN extract(day FROM day) <= 20 THEN day ELSE date_trunc('month', day) + INTERVAL '1 month' END, 'YYYY-MM') \
             FROM (SELECT o, $1::text::timestamp + o * INTERVAL '1 day' AS day FROM generate_series(0, $2::bigint) o) dates \
             CROSS JOIN unnest($3::text[], $4::bigint[]) WITH ORDINALITY AS s(shift, minutes, position) CROSS JOIN devices d",
            &[&first_day.to_string(), &(days as i64 - 4), &shift_keys, &received_minutes],
        )
        .expect("底表各行");
    client
        .execute(
            "UPDATE scale_slots t SET w=x.w, fault=CASE WHEN x.w % $2 = 0 AND x.w / $2 <= $3 THEN x.w / $2 END \
             FROM (SELECT n, row_number() OVER (ORDER BY n) AS w FROM scale_slots WHERE partition = ANY($1)) x WHERE x.n=t.n",
            &[&photo_partitions, &fault_every, &(fault_photos as i64)],
        )
        .expect("带照片的记录");

    // 照片名：铭牌照用总序号、故障照另加一个前缀位，互不相同
    let mut tx = client.transaction().expect("事务");
    tx.execute(
        "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, imported_at, \
         source, division, plate_file) \
         SELECT 'scale-' || device_id || '-' || day || '-' || shift, device_id, day, shift, 1, 'current', '规模测量', received, 'ontime', received, \
         $1, division, CASE WHEN w IS NOT NULL THEN lpad(to_hex(n), 32, '0') || '.jpg' END FROM scale_slots ORDER BY n",
        &[&ledger::SOURCE_COLLECTOR],
    )
    .expect("点检记录");
    tx.batch_execute(
        "CREATE TEMP TABLE scale_made AS SELECT t.*, s.id AS submission_id, 'f' || lpad(to_hex(t.fault), 31, '0') || '.jpg' AS fault_file \
         FROM scale_slots t JOIN submissions s ON s.submission_uuid='scale-' || t.device_id || '-' || t.day || '-' || t.shift; ANALYZE scale_made",
    )
    .expect("记录编号");
    let (item_ids, item_names): (Vec<i64>, Vec<&str>) = items.iter().map(|item| (item.id, item.name.as_str())).unzip();
    tx.execute(
        "INSERT INTO submission_items(submission_id, item_id, item_name, status, fault_files) \
         SELECT m.submission_id, i.id, i.name, \
                CASE WHEN i.position=1 AND (m.fault IS NOT NULL OR (m.device_id=$3 AND (m.day_offset * 3) % 50 < 3)) THEN 'abnormal' ELSE 'normal' END, \
                CASE WHEN i.position=1 AND m.fault IS NOT NULL THEN '[\"' || m.fault_file || '\"]' ELSE '[]' END \
         FROM scale_made m CROSS JOIN unnest($1::bigint[], $2::text[]) WITH ORDINALITY AS i(id, name, position) ORDER BY m.n, i.position",
        &[&item_ids, &item_names, &anchor.id],
    )
    .expect("逐项结果");
    let flags = tx
        .execute(
            "INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk, reviewed_at, reviewer, review_note) \
             SELECT submission_id, device_id, $1, '规模测量', received, 'low', CASE WHEN n % 100 <> 0 THEN received END, '测量', '测量' \
             FROM scale_made WHERE n % 10 = 0 ORDER BY n",
            &[&store::FLAG_EXIF_TIME],
        )
        .expect("标红");
    let photos_made = tx
        .execute(
            "INSERT INTO photo_files(name, kind, device_id, submission_id, partition, original_bytes, stored_at) \
             SELECT lpad(to_hex(n), 32, '0') || '.jpg', $1::text, device_id, submission_id, partition, 1, received FROM scale_made WHERE w IS NOT NULL \
             UNION ALL SELECT fault_file, $2::text, device_id, submission_id, partition, 1, received FROM scale_made WHERE fault IS NOT NULL",
            &[&photos::KIND_PLATE, &photos::KIND_FAULT],
        )
        .expect("照片登记");
    // 故障照带出来的事件：每 10 张 2 条进行中、3 条第二天关闭；101-01 的链在后面按点检结果重算，这里不给它直插
    tx.execute(
        "INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, last_seen_at, closed_at, close_mode, state, division) \
         SELECT device_id, $1, $2, received, received, CASE WHEN fault % 10 > 1 THEN closed END, CASE WHEN fault % 10 > 1 THEN $3 END, \
                CASE WHEN fault % 10 > 1 THEN 'closed' ELSE 'open' END, division \
         FROM scale_made WHERE fault % 10 <= 4 AND device_id <> $4 ORDER BY n",
        &[&item_ids[0], &item_names[0], &events::CLOSED_BY_INSPECTION, &anchor.id],
    )
    .expect("异常事件");
    // 直插的事件可能重叠，正常数据不会这样：同设备同项只留最后一条进行中，其余就地关成零时长；删掉与进行中事件重叠的已关闭事件
    tx.execute(
        "UPDATE abnormal_events SET state='closed', closed_at=opened_at, close_mode=$1 \
         WHERE state='open' AND id NOT IN (SELECT MAX(id) FROM abnormal_events WHERE state='open' GROUP BY device_id, item_id)",
        &[&events::CLOSED_BY_INSPECTION],
    )
    .expect("收拾重复进行中事件");
    tx.batch_execute(
        "DELETE FROM abnormal_events e WHERE state='closed' AND EXISTS (SELECT 1 FROM abnormal_events o WHERE o.state='open' \
         AND o.device_id=e.device_id AND o.item_id=e.item_id AND e.closed_at > o.opened_at)",
    )
    .expect("收拾重叠事件");
    tx.commit().expect("提交");
    write_tx(&mut client, "造数：101-01 的事件链", |tx| {
        for item in &items {
            events::pg::rebuild_item_events(tx, anchor.id, item.id, &item.name, "规模测量", None)?;
        }
        Ok(())
    })
    .expect("事件链");

    for row in client.query("SELECT partition, name FROM photo_files", &[]).expect("照片清单") {
        std::fs::write(photos::original_path(&fx.config, row.get(0), row.get(1)), [0u8]).expect("照片文件");
    }
    client.batch_execute("ANALYZE").expect("统计信息");
    println!(
        "规模数据：设备 {device_count} 台 × {days} 天历史；点检记录 {made} 条 × {} 项；标红 {flags} 条；照片分区 {} 共 {photos_made} 张",
        items.len(),
        photo_partitions.join("、")
    );
}
