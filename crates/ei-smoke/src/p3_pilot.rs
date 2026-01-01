//! 冒烟「⑱ 设备身份、铭牌豁免、试点对账、调拨」段（#20 三期「设备身份与试点」块）。
//! 断言写法同 main.rs：每条前注释标出对应的 #20 验收点；本地（--local）与 compose 两种模式都要能跑——
//! 试运行清库命令行要在主系统数据目录上直接跑，只有本地模式（run.local_inbox 为 Some）才有，compose 模式跳过该条并注明。

use super::{AUTHELIA_DEMO_PASSWORD, Browser, LOCAL_GATEWAY_SECRET, Run, SmokeCtx, arg_value, check, multipart};
use anyhow::{Context, anyhow};

/// 本段入口。
pub(crate) fn run(run: &Run, admin: &Browser, ctx: &SmokeCtx) -> anyhow::Result<()> {
    // #20 验收点：设备详情页设铭牌损毁豁免期成功，当场提示、留痕可见（权限 set_plate_waiver：设备部门 / 本事业部设备员）
    let mut department = run.admin_browser()?;
    check(department.login("dept_lead", AUTHELIA_DEMO_PASSWORD)?, "设备部门（dept_lead）登录成功（铭牌豁免）")?;
    let detail_path = format!("/devices/{}", ctx.device_id);
    let reason = format!("冒烟：铭牌被油污覆盖 {}", run.run_id);
    let form = multipart::Form::new()
        .text("csrf_token", department.csrf(&detail_path)?)
        .text("days", "3")
        .text("reason", reason.clone());
    let (status, body, _) = department.post_form(&format!("{detail_path}/plate-waiver"), form)?;
    check(
        status == 200 && body.contains("已设铭牌损毁豁免 3 天") && body.contains("生效中") && body.contains(&reason) && body.contains("dept_lead"),
        "设备详情页设铭牌豁免期成功：当场提示，生效中的豁免与设定人留痕可见",
    )?;
    // #20 验收点：/pilot 试点对账页可进，写明考核以纸表为准
    let (status, body) = admin.get("/pilot")?;
    check(status == 200 && body.contains("考核以纸表为准") && body.contains("纸表登记"), "试点对账页（/pilot）可进，写明考核以纸表为准")?;
    // #20 验收点：试运行清库命令 --dry-run 在本地模式可跑（只统计、不清）
    let Some((inbox, passphrase)) = &run.local_inbox else {
        println!("  － 跳过：清库命令 --dry-run 只在本地模式跑（compose 模式下主系统数据目录在容器里）");
        return Ok(());
    };
    let args: Vec<String> = std::env::args().collect();
    let binary = arg_value(&args, "--bin").ok_or_else(|| anyhow!("本地模式缺 --bin"))?;
    let root = inbox.parent().and_then(|bus| bus.parent()).ok_or_else(|| anyhow!("找不到本地环境根目录"))?;
    let output = std::process::Command::new(&binary)
        .args(["main", "trial-purge", "--devices", &ctx.device_code, "--operator", "冒烟", "--dry-run"])
        .env("MAIN_DATA", root.join("main"))
        .env("EI_DEMO_MODE", "1")
        .env("FERRY_PASSPHRASE", passphrase)
        .env("AUTH_GATEWAY_SECRET", LOCAL_GATEWAY_SECRET)
        .env("MAIN_PG_URL", run.local_pg.as_ref().map(|(app, _)| app.as_str()).unwrap_or_default())
        // 试运行清库按用户决定由迁移账号专门放行删留痕表（#43），所以命令行要带迁移账号
        .env("MAIN_PG_MIGRATE_URL", run.local_pg.as_ref().map(|(_, migrate)| migrate.as_str()).unwrap_or_default())
        .env_remove("TRIAL_PURGE_DISABLED")
        .output()
        .context("运行清库命令")?;
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    check(
        output.status.success() && text.contains("（--dry-run：未清理）") && text.contains("submissions:"),
        "试运行清库命令 equip-inspection main trial-purge --dry-run 可跑：列出将清理的条数、未清理",
    )?;
    check(admin.get(&format!("/records/{}", ctx.record_id))?.0 == 200, "--dry-run 之后冒烟记录仍在")?;
    Ok(())
}
