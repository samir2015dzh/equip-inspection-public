//! 工单 #74①：清理旧 SQLite 版代码之前，把「只在旧版上测过」的业务规则补到现行 PostgreSQL 版上。
//!
//! 每条用例都直接调现行版函数（`模块::pg::…`）或经网页路由走一遍，写死期望值，不拿旧版当对照标尺；
//! 这样旧版实现与旧版用例删掉之后，这些规则仍有用例守着。按业务主题分文件。

pub(crate) mod audit;
mod backup;
mod bench;
mod devgov;
mod event_chain;
mod shifts;
mod monthly;
mod pilot;
mod review;
mod rotation;
mod tpl;
mod upload;

use crate::devices::{self, Device};
use crate::ledger::{self, ShiftState};
use crate::pg::write_tx;
use crate::tests_pgweb::PgFixture;
use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, Shift, parse_date, parse_moment};

/// 样例数据里的两个事业部。
pub(super) const JJ: &str = "精密加工事业部";
pub(super) const ZP: &str = "重型装配事业部";

/// 把设备建档时间统一钉到的时刻：早于各用例里用到的所有班次，过去的班次都算应检。
const CREATED_AT_PINNED: &str = "2026-01-01T00:00:00+08:00";

pub(super) fn moment(text: &str) -> FactoryTime {
    parse_moment(text).expect("合法时刻")
}

pub(super) fn day(text: &str) -> NaiveDate {
    parse_date(text).expect("合法日期")
}

/// 全部设备建档时间钉到年初；返回某事业部的在用设备（按编号排序）。
pub(super) fn backdated_devices(fx: &PgFixture, division: &str) -> Vec<Device> {
    let mut client = fx.client();
    let pinned = moment(CREATED_AT_PINNED);
    for device in devices::pg::all_devices(&mut client).expect("设备") {
        write_tx(&mut client, "改建档时间", |tx| devices::pg::backdate_created_at(tx, device.id, &pinned)).expect("改建档时间");
    }
    let mut list: Vec<Device> =
        devices::pg::all_devices(&mut client).expect("设备").into_iter().filter(|d| d.division == division && d.retired_at.is_none()).collect();
    list.sort_by(|a, b| a.code.cmp(&b.code));
    list
}

/// 某台设备某一班在 `now` 这一刻的判定结论（现行版取数 + 上一级的判定）。
pub(super) fn shift_state(fx: &PgFixture, device: &Device, on: NaiveDate, shift: Shift, now: &FactoryTime) -> ShiftState {
    ledger::pg::load(&mut fx.client(), vec![device.clone()], on, on).expect("台账").state(device, on, shift, now)
}

/// 逐条申报一班免检（当班申报入口）。
pub(super) fn declare(fx: &PgFixture, device: &Device, on: NaiveDate, shift: Shift, reason: &str, now: &FactoryTime) -> &'static str {
    write_tx(&mut fx.client(), "逐条申报", |tx| ledger::pg::declare_exception(tx, device, on, shift, reason, "测试设备员", now)).expect("逐条申报")
}

/// 给设备设一段免检状态（闲置、封存等；`last_day` 为空表示长期），返回这段状态区间的编号。
pub(super) fn set_exemption(fx: &PgFixture, device_id: i64, status: &str, first_day: NaiveDate, last_day: Option<NaiveDate>) -> i64 {
    let mut client = fx.client();
    write_tx(&mut client, "设状态", |tx| {
        crate::pg::lock_device(tx, device_id)?;
        devices::pg::set_status(tx, device_id, status, first_day, last_day, "测试", "测试")
    })
    .expect("设状态");
    client.query_one("SELECT MAX(id) FROM device_status_periods WHERE device_id=$1", &[&device_id]).expect("区间").get(0)
}
