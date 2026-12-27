//! 端到端冒烟（#18 一期验收、#19 二期扩充、#20 三期扩充）：一键自验「导入 → 采集端填报 → 摆渡 → 主系统导入与判定 → 矩阵可见」整条链路，
//! 二期扩充三块：对外只读 API（与页面同源比对）、二维码令牌作废（间隙提交导入层拦截、旧码 410、标签打印）、备份；
//! 三期扩充九段（⑩–⑱，分别在 p3_*.rs）：操作留痕与后台更正、标红复核分级、批量免检与批量设置、模板导入核对、
//! 点检月汇总包、设备员待办工作台与异常清单、采集端易用性对齐、上传耗时、设备身份与铭牌豁免与试点对账。
//! 另有恢复演练模式（--restore-drill，#7 第 5 条：备份 → 恢复 → 摆渡包重放对账 → 冒烟 → 干净环境恢复 → 冒烟）。
//!
//! 在双端架构里的位置：测试工具，从外部用 HTTP 驱动采集端与主系统（与真人操作走同一条路），只借用 ei-core 的
//! 两个测试辅助（造带 EXIF 的照片、造篡改包），不调用任何业务处理函数。
//! 每条断言前的注释写明它验的是哪条口径。
//!
//! 两种用法：
//!   1) 本地自起全套（开发机一键自验）：
//!        ei-smoke --local --bin target/release/equip-inspection --sample-dir sample [--keep]
//!      在当前目录 .smoke-run/ 下建临时数据目录，跑种子、起摆渡、采集端网页与后台、主系统网页与后台五个进程，
//!      管理端身份按「网关」方式直接带身份头与网关口令（模拟 Authelia 认证通过后的转发），跑完关进程并删临时目录。
//!      主系统库（#43 起只走 PostgreSQL）：每次在 SMOKE_PG_ADMIN_URL（没设时用 EI_TEST_PG_URL）指向的 PostgreSQL 上
//!      新建一个库和一对账号，先跑 `main pg migrate` 再种子，跑完删库（--keep 时保留），见 local_pg.rs。
//!   1b) 本地恢复演练：ei-smoke --restore-drill --bin target/release/equip-inspection --sample-dir sample [--keep]
//!   2) 对已运行的 docker compose 环境（管理端在 Authelia 之后）：
//!        ei-smoke --collector-url http://collector:5001 --main-url https://admin.equip-demo.example.com:8443 \
//!                 --auth-url https://auth.equip-demo.example.com:8443 --insecure
//!      经 Authelia 门户接口登录各演示用户（口令见 README），并额外验收：未登录被拦下跳认证门户、口令错误被拒。
//! 任何一条断言不满足即退出码 1。

mod p3_audit;
mod p3_review;
mod p3_devgov;
mod p3_templates;
mod p3_monthly;
mod p3_workbench;
mod p3_collector;
mod p3_upload;
mod p3_pilot;
mod local_pg;
mod load_test;

use anyhow::{Context, anyhow, bail};
use chrono::Duration as ChronoDuration;
use regex::Regex;
use reqwest::blocking::{Client, Response, multipart};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// 与 ei-main 备份的签名密钥文件名一致（backup::pg::DEFAULT_KEY_FILE；冒烟只依赖 ei-core，这里照抄名字）
mod backup {
    pub const DEFAULT_KEY_FILE: &str = "backup-signing-ed25519.key";
}

/// 冒烟设备挂在样例里的虚构事业部下
const SMOKE_DIVISION: &str = "精密加工事业部";
/// 冒烟设备以外的另一个演示事业部（#35：事业部设备员开关它应被 404）。
const SMOKE_OTHER_DIVISION: &str = "重型装配事业部";
/// 样例模板与设备名单（虚构数据）
const SAMPLE_TEMPLATE: &str = "样例点检表模板-数控机床.xlsx";
const SAMPLE_DEVICES: &str = "样例设备名单.xlsx";
/// Authelia 演示用户口令（deploy/authelia/users_database.yml，演示专用）
const AUTHELIA_DEMO_PASSWORD: &str = "demo-only-Passw0rd";
/// 等待后台链路（打包 → 摆渡 → 导入 → 照片处理）的上限：本地 1 秒一轮，compose 摆渡 10 秒一轮，留足余量
const WAIT_LIMIT: Duration = Duration::from_secs(180);
/// 等待时两次探测之间的间隔，慢档（默认）：1.5 秒。两种探测必须留在慢档，不许调快：
///   1. 打采集端扫码页、补充上报页的探测——每探一次都记进采集端的防滥用计数（ei-collector 的 guard.rs：同一出口 10 分钟内
///      扫到 30 个不存在的码、或同一台设备打开 30 次填表页就要先过滑块），探得密了冒烟自己会被滑块拦下、一直等到超时；
///   2. compose 环境里的全部探测——那边摆渡 10 秒一轮，探密了省不下多少；compose 冒烟又只能在 CI 里验证，这一档保持原样不动。
const PROBE_INTERVAL_SLOW: Duration = Duration::from_millis(1500);
/// 快档：0.25 秒（工单 #73 小项）。只用在本地自起的全套进程上（各轮询周期都压到了 1 秒）、且只探主系统管理端页面与两端的
/// /healthz——这些请求不进任何限额计数。原来每次等待平均多等 0.75 秒，一轮冒烟几十次等待，合计十几秒。
const PROBE_INTERVAL_LOCAL_FAST: Duration = Duration::from_millis(250);
/// 本地模式网关口令（只在冒烟临时环境里用）
const LOCAL_GATEWAY_SECRET: &str = "smoke-only-gateway-secret";
const LOCAL_FERRY_PASSPHRASE: &str = "smoke-only-ferry-passphrase";

/// 一二期段落跑完后交给三期各段的上下文（冒烟设备与那条记录）。
#[allow(dead_code)] // 各段按需取用，未用到的字段不告警
pub(crate) struct SmokeCtx {
    pub device_id: String,
    pub device_code: String,
    pub signer: String,
    pub record_id: String,
    pub biz_date: String,
    pub template_id: String,
}

/// 断言计数
static PASSED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn check(condition: bool, message: &str) -> anyhow::Result<()> {
    if condition {
        PASSED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        println!("  ✔ {message}");
        Ok(())
    } else {
        bail!("✘ 断言失败：{message}")
    }
}

/// 反复探测直到等到结果，两次探测之间停 interval；超过 WAIT_LIMIT 仍没等到就报超时。
fn wait_until_every<T>(description: &str, interval: Duration, mut probe: impl FnMut() -> anyhow::Result<Option<T>>) -> anyhow::Result<T> {
    let started = Instant::now();
    loop {
        if let Some(value) = probe()? {
            return Ok(value);
        }
        if started.elapsed() > WAIT_LIMIT {
            bail!("等待超时（{} 秒）：{description}", WAIT_LIMIT.as_secs());
        }
        std::thread::sleep(interval);
    }
}

/// 慢档等待：打采集端的探测一律用它（原因见 PROBE_INTERVAL_SLOW）。打主系统管理端的探测用 `Browser::wait_until`。
fn wait_until<T>(description: &str, probe: impl FnMut() -> anyhow::Result<Option<T>>) -> anyhow::Result<T> {
    wait_until_every(description, PROBE_INTERVAL_SLOW, probe)
}

/// 管理端身份方式：本地模拟网关（直接带身份头）或经 Authelia 门户登录。
#[derive(Clone)]
enum AuthMode {
    /// 本地：每个请求带 Remote-User 与网关口令（模拟网关认证通过后的转发）
    Gateway { secret: String },
    /// compose：经 Authelia 一步认证接口拿会话 cookie
    Authelia { auth_url: String },
}

/// 一个「浏览器」：自带 cookie，管理端请求按身份方式附带身份。
struct Browser {
    client: Client,
    base: String,
    user: Option<String>,
    auth: Option<AuthMode>,
    /// 用这个浏览器等后台结果时的探测间隔（`Browser::wait_until`）：默认慢档，只有本地模式的管理端浏览器是快档
    probe_interval: Duration,
}

fn client(insecure: bool, follow_redirects: bool) -> anyhow::Result<Client> {
    Ok(Client::builder()
        .cookie_store(true)
        .danger_accept_invalid_certs(insecure)
        .redirect(if follow_redirects { reqwest::redirect::Policy::limited(10) } else { reqwest::redirect::Policy::none() })
        .timeout(Duration::from_secs(60))
        .build()?)
}

impl Browser {
    fn new(base: &str, insecure: bool) -> anyhow::Result<Browser> {
        Ok(Browser {
            client: client(insecure, true)?,
            base: base.trim_end_matches('/').to_string(),
            user: None,
            auth: None,
            probe_interval: PROBE_INTERVAL_SLOW,
        })
    }

    /// 用这个浏览器反复探测、等后台把事情做完（摆渡导入、照片处理、报表任务、备份等）。只给打主系统管理端的探测用：
    /// 间隔取本浏览器的 probe_interval（本地模式快档、compose 慢档）。打采集端的探测用慢档的 `wait_until`。
    fn wait_until<T>(&self, description: &str, probe: impl FnMut() -> anyhow::Result<Option<T>>) -> anyhow::Result<T> {
        wait_until_every(description, self.probe_interval, probe)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    fn decorate(&self, request: reqwest::blocking::RequestBuilder) -> reqwest::blocking::RequestBuilder {
        match (&self.auth, &self.user) {
            (Some(AuthMode::Gateway { secret }), Some(user)) => {
                request.header("Remote-User", user).header("X-Auth-Gateway-Secret", secret)
            }
            _ => request,
        }
    }

    fn get(&self, path: &str) -> anyhow::Result<(u16, String)> {
        let response = self.decorate(self.client.get(self.url(path))).send().with_context(|| format!("GET {path}"))?;
        page(response)
    }

    fn get_bytes(&self, path: &str) -> anyhow::Result<(u16, Vec<u8>)> {
        let response = self.decorate(self.client.get(self.url(path))).send().with_context(|| format!("GET {path}"))?;
        let status = response.status().as_u16();
        Ok((status, response.bytes()?.to_vec()))
    }

    fn post_form(&self, path: &str, form: multipart::Form) -> anyhow::Result<(u16, String, String)> {
        let response = self.decorate(self.client.post(self.url(path)).multipart(form)).send().with_context(|| format!("POST {path}"))?;
        let final_url = response.url().to_string();
        let (status, body) = page(response)?;
        Ok((status, body, final_url))
    }

    /// 管理端登录：本地模拟网关时只是记下用户名；Authelia 时调门户的一步认证接口拿会话 cookie。
    fn login(&mut self, user: &str, password: &str) -> anyhow::Result<bool> {
        self.user = Some(user.to_string());
        if let Some(AuthMode::Authelia { auth_url }) = self.auth.clone() {
            let body = serde_json::json!({"username": user, "password": password, "keepMeLoggedIn": false, "targetURL": self.url("/")});
            let response = self.client.post(format!("{}/api/firstfactor", auth_url.trim_end_matches('/'))).json(&body).send()?;
            if response.status().as_u16() != 200 {
                return Ok(false);
            }
        }
        let (status, body) = self.get("/")?;
        Ok(status == 200 && body.contains("退出"))
    }

    /// 报表任务（主系统 #43 第 5 条：矩阵导出、标签 PDF、补出汇总包、名单导入确认在后台报表车道做）：
    /// 发起后网页跳到任务页（data-report-job），这里等它做完（任务页不再自动刷新），返回（任务编号, 任务页文字）。
    /// 给的页面不是任务页时返回 None（当场被拒、404 等）。
    fn wait_report_job(&self, first_page: &str) -> anyhow::Result<Option<(String, String)>> {
        let Some(id) = first_capture(r#"data-report-job="(\d+)""#, first_page) else { return Ok(None) };
        let page = self.wait_until(&format!("报表任务 {id} 做完"), || {
            let (status, page) = self.get(&format!("/report-jobs/{id}"))?;
            Ok((status == 200 && !page.contains("本页每 3 秒自动刷新")).then_some(page))
        })?;
        Ok(Some((id, page)))
    }

    /// 报表文件：发起 → 等后台做完 → 下载（下载那一刻记导出审计）。没进任务页时原样返回状态码与应答体。
    fn report_file(&self, path: &str) -> anyhow::Result<(u16, Vec<u8>)> {
        let (status, page) = self.get(path)?;
        match self.wait_report_job(&page)? {
            Some((id, done)) if done.contains("已完成") => self.get_bytes(&format!("/report-jobs/{id}/download")),
            Some((id, done)) => bail!("报表任务 {id} 没做成：{}", done.chars().take(400).collect::<String>()),
            None => Ok((status, page.into_bytes())),
        }
    }

    /// 从管理端某页取 CSRF 令牌（隐藏字段 csrf_token，与 cookie 双提交）。
    fn csrf(&self, path: &str) -> anyhow::Result<String> {
        let (status, body) = self.get(path)?;
        input_value(&body, "csrf_token").ok_or_else(|| anyhow!("{path} 页面上找不到 CSRF 令牌（状态 {status}）"))
    }
}

fn page(response: Response) -> anyhow::Result<(u16, String)> {
    let status = response.status().as_u16();
    Ok((status, response.text().unwrap_or_default()))
}

/// 取页面里某个 input 的 value（属性顺序不限）。
fn input_value(page: &str, name: &str) -> Option<String> {
    let tag = Regex::new(r"<input[^>]*>").expect("正则");
    let name_attr = format!("name=\"{name}\"");
    let value = Regex::new(r#"value="([^"]*)""#).expect("正则");
    tag.find_iter(page)
        .map(|m| m.as_str())
        .find(|t| t.contains(&name_attr))
        .and_then(|t| value.captures(t).map(|c| html_unescape(&c[1])))
}

fn html_unescape(text: &str) -> String {
    text.replace("&amp;", "&").replace("&quot;", "\"").replace("&#x27;", "'").replace("&#39;", "'").replace("&lt;", "<").replace("&gt;", ">")
}

fn first_capture(pattern: &str, text: &str) -> Option<String> {
    Regex::new(pattern).expect("正则").captures(text).map(|c| c[1].to_string())
}

fn file_part(bytes: Vec<u8>, filename: &str, mime: &str) -> anyhow::Result<multipart::Part> {
    Ok(multipart::Part::bytes(bytes).file_name(filename.to_string()).mime_str(mime)?)
}

const XLSX_MIME: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

/// 本次冒烟的上下文（跨步骤共享）。
struct Run {
    run_id: String,
    collector_url: String,
    main_url: String,
    insecure: bool,
    auth: AuthMode,
    /// 本地模式下的摆渡收件箱（篡改包断言用）与摆渡口令
    local_inbox: Option<(PathBuf, String)>,
    /// 本地模式下主系统库的（应用账号, 迁移账号）连接串：命令行直跑主系统子命令（如试运行清库）时要带上
    local_pg: Option<(String, String)>,
}

impl Run {
    /// 是不是本地自起的全套进程（--local、--restore-drill、--load-test --local）：只有这种环境才有本地摆渡收件箱。
    fn is_local(&self) -> bool {
        self.local_inbox.is_some()
    }

    fn admin_browser(&self) -> anyhow::Result<Browser> {
        let mut browser = Browser::new(&self.main_url, self.insecure)?;
        browser.auth = Some(self.auth.clone());
        if self.is_local() {
            browser.probe_interval = PROBE_INTERVAL_LOCAL_FAST;
        }
        Ok(browser)
    }
}

fn run_scenario(run: &Run) -> anyhow::Result<()> {
    let device_code = format!("SMK-{}", run.run_id);
    let signer = format!("冒烟{}", run.run_id);

    println!("① 主系统登录、导入样例模板与设备名单、新增冒烟设备");
    let mut admin = run.admin_browser()?;
    // 管理员登录成功 / 管理员可进入身份映射页
    check(admin.login("it_admin", AUTHELIA_DEMO_PASSWORD)?, "管理员 it_admin 登录成功")?;
    check(admin.get("/identities")?.0 == 200, "管理员可进入身份映射页")?;
    // 样例点检表模板上传后进入核对编辑页（未生效、带手机预览，工单 #10；#20 三期起上传只成草稿）
    let sample_dir = sample_dir();
    let template_bytes = std::fs::read(sample_dir.join(SAMPLE_TEMPLATE)).context("读样例模板")?;
    let form = multipart::Form::new()
        .text("csrf_token", admin.csrf("/templates")?)
        .part("file", file_part(template_bytes, SAMPLE_TEMPLATE, XLSX_MIME)?);
    let (status, body, _) = admin.post_form("/templates/upload", form)?;
    check(
        status == 200 && body.contains("尚未生效") && body.contains(r#"id="phone-preview""#) && body.contains(r#"id="draft-table""#),
        "样例点检表模板上传后进入核对编辑页（未生效、逐项可改、带手机预览，#10 第 6 条）",
    )?;
    // 模板清单列出待核对的草稿（按新到旧列，第一条即刚上传的）
    let (_, list) = admin.get("/templates")?;
    let draft_path = first_capture(r#"href="(/templates/drafts/\d+)""#, &list);
    check(draft_path.is_some(), "模板清单列出待核对的草稿")?;
    let draft_path = draft_path.unwrap_or_default();
    // 核对后（按页面上的解析结果原样）发布为新版本，跳到历史版本页
    let fields = p3_templates::draft_form_fields(&admin.get(&draft_path)?.1)?;
    let (status, body, final_url) = p3_templates::submit_draft(&admin, &draft_path, "publish", &fields)?;
    check(status == 200 && body.contains("已发布为 v") && body.contains("历史版本"), "核对后发布为新版本，跳到历史版本页")?;
    let template_id = first_capture(r"/templates/(\d+)/versions", &final_url)
        .or_else(|| first_capture(r"/templates/(\d+)/versions", &body))
        .ok_or_else(|| anyhow!("发布后找不到模板编号"))?;
    // 名单导入两步预检 → 确认提交，逐行结果可查
    let devices_bytes = std::fs::read(sample_dir.join(SAMPLE_DEVICES)).context("读样例设备名单")?;
    let form = multipart::Form::new()
        .text("csrf_token", admin.csrf("/devices")?)
        .part("file", file_part(devices_bytes, SAMPLE_DEVICES, XLSX_MIME)?);
    let (status, body, _) = admin.post_form("/devices/import", form)?;
    check(
        status == 200 && body.contains("预检结果") && body.contains("错误 0") && body.contains("确认提交"),
        "样例设备名单预检：逐行结果、错误 0、可确认提交（尚未落库）",
    )?;
    let commit_path = first_capture(r#"(/devices/import/\d+/commit)"#, &body).ok_or_else(|| anyhow!("预检页找不到确认提交地址"))?;
    let csrf = input_value(&body, "csrf_token").ok_or_else(|| anyhow!("预检页找不到 CSRF 令牌"))?;
    let (_, body, _) = admin.post_form(&commit_path, multipart::Form::new().text("csrf_token", csrf))?;
    // 确认提交在后台报表车道做（主系统 #43 第 5 条）：跳到任务页等做完，再看批次页的逐行结果
    let (_, job) = admin.wait_report_job(&body)?.ok_or_else(|| anyhow!("确认提交后没跳到报表任务页"))?;
    check(job.contains("已提交：成功") && job.contains("失败 0 行"), "确认提交（后台报表任务）完成：样例设备名单导入成功")?;
    let batch_path = commit_path.trim_end_matches("/commit");
    let (status, body) = admin.get(batch_path)?;
    check(status == 200 && body.contains("提交结果（逐行）"), "批次页逐行结果可查")?;
    // #21：事业部设备员在「采集端设置」维护本事业部的故障快捷标签（随配置包下发，② 断言采集端填表页以它为准）
    let smoke_tag = format!("烟{}", run.run_id);
    let mut jj_staff = run.admin_browser()?;
    check(jj_staff.login("staff_jj", AUTHELIA_DEMO_PASSWORD)?, "本事业部设备员 staff_jj 登录成功")?;
    let form = multipart::Form::new()
        .text("csrf_token", jj_staff.csrf("/collector-settings")?)
        .text("division", SMOKE_DIVISION)
        .text("tags", format!("漏油、异响、{smoke_tag}"))
        .text("action", "save");
    let (status, body, _) = jj_staff.post_form("/collector-settings/fault-tags", form)?;
    check(
        status == 200 && body.contains(&format!("已保存「{SMOKE_DIVISION}」的快捷标签")) && body.contains(&smoke_tag) && body.contains("下一次摆渡"),
        "事业部设备员在「采集端设置」维护本事业部故障快捷标签，当场提示已安排重发配置包（#21）",
    )?;
    let (status, body) = jj_staff.get("/collector-settings")?;
    check(
        status == 200
            && body.contains(r#"action="/collector-settings/abnormal-report""#)
            && body.contains(&format!(r#"name="division" value="{SMOKE_DIVISION}""#))
            && body.contains("<b>关</b>")
            && !body.contains(SMOKE_OTHER_DIVISION),
        "「异常补充上报」按事业部各一个、默认关；事业部设备员只看到本事业部的开关（#21、#35）",
    )?;
    // #35：事业部设备员开关别的事业部一律 404，库里不动
    let form = multipart::Form::new()
        .text("csrf_token", jj_staff.csrf("/collector-settings")?)
        .text("division", SMOKE_OTHER_DIVISION)
        .text("enabled", "1")
        .text("reason", "越权试一下");
    let (status, _, _) = jj_staff.post_form("/collector-settings/abnormal-report", form)?;
    check(status == 404, "事业部设备员开关别的事业部的补充上报被拒（404，#35）")?;
    // 新增冒烟设备
    let form = multipart::Form::new()
        .text("csrf_token", admin.csrf("/devices")?)
        .text("code", device_code.clone())
        .text("name", format!("冒烟测试机 {}", run.run_id))
        .text("division", SMOKE_DIVISION)
        .text("team", "")
        .text("category", "冒烟")
        .text("template_id", template_id.clone())
        .text("shift_plan", "night")
        .text("shift_plan", "early")
        .text("shift_plan", "mid");
    let (status, body, _) = admin.post_form("/devices/new", form)?;
    check(status == 200 && body.contains(&format!("已新增设备 {device_code}")), &format!("新增冒烟设备 {device_code}"))?;
    let (_, devices_page) = admin.get(&format!("/devices?q={device_code}"))?;
    let device_id = Regex::new(&format!(r#"href="/devices/(\d+)"[^>]*>\s*{}\s*<"#, regex::escape(&device_code)))?
        .captures(&devices_page)
        .map(|c| c[1].to_string());
    check(device_id.is_some(), "设备名单里能找到冒烟设备")?;
    let device_id = device_id.unwrap_or_default();
    let (_, detail) = admin.get(&format!("/devices/{device_id}"))?;
    let token = first_capture(r"/f/([A-Za-z0-9_-]{16,})", &detail);
    check(token.is_some(), "设备详情页给出填表链接（二维码令牌）")?;
    let token = token.unwrap_or_default();

    println!("② 配置包经摆渡下发到采集端，操作者扫码填报");
    let phone = Browser::new(&run.collector_url, false)?;
    let tag_button = format!(r#"data-tag="{smoke_tag}""#);
    // 换班前 1 小时内运行时，扫码页先弹「确认给下一班填写」框（框里没有填表表单与快捷标签），所以这里等「设备到了」即可：
    // 填表页带上标签、或确认框出现，都说明新增设备已随配置包到达；标签是否生效在进入填表页后再断言（#24 修正此处的钟点依赖）
    let form_page = wait_until("新增设备随配置包到达采集端", || {
        let (status, body) = phone.get(&format!("/f/{token}"))?;
        let arrived = status == 200 && body.contains("冒烟测试机") && (body.contains(&tag_button) || body.contains("确认给下一班填写"));
        Ok(arrived.then_some(body))
    })?;
    check(true, "采集端扫码页可打开（新增设备已经配置包同步）")?;
    let mut form_page = form_page;
    if form_page.contains("确认给下一班填写") {
        // 默认落到下一班时先弹二次确认框（条件断言：只在换班前 1 小时内运行时出现）
        check(true, "默认落到下一班时先弹二次确认框")?;
        let next = first_capture(r#"href="(/f/[^"]*\?shift=[^"]+)""#, &form_page).ok_or_else(|| anyhow!("确认框里找不到下一班链接"))?;
        form_page = phone.get(&html_unescape(&next))?.1;
    }
    check(form_page.contains(&tag_button), "故障快捷标签随配置包下发并生效：填表页显示设备员维护的标签（#21）")?;
    check(form_page.contains("正在填写："), "填表页顶部显示所选班次的完整归属标签（Q7）")?;
    let item_ids: Vec<String> = {
        let mut ids: Vec<String> = Regex::new(r#"name="status_(\d+)""#)?.captures_iter(&form_page).map(|c| c[1].to_string()).collect();
        ids.dedup();
        ids.sort();
        ids.dedup();
        ids
    };
    let numeric_ids: Vec<String> = Regex::new(r"<input[^>]*>")?
        .find_iter(&form_page)
        .map(|m| m.as_str())
        .filter(|t| t.contains(r#"data-fill-kind="numeric""#))
        .filter_map(|t| first_capture(r#"name="value_(\d+)""#, t))
        .collect();
    check(item_ids.len() >= 5 && !numeric_ids.is_empty(), &format!("填表页列出 {} 个点检项，含数值项", item_ids.len()))?;
    let biz_date = input_value(&form_page, "biz_date").ok_or_else(|| anyhow!("找不到 biz_date"))?;
    let shift_key = input_value(&form_page, "shift_key").ok_or_else(|| anyhow!("找不到 shift_key"))?;
    let shift_value = format!("{biz_date}.{shift_key}");
    let check_ids: Vec<String> = item_ids.iter().filter(|id| !numeric_ids.contains(id)).cloned().collect();
    let flip_id = check_ids.first().cloned().ok_or_else(|| anyhow!("没有打勾项可做互改"))?;
    // 铭牌照：EXIF 拍摄时间是 30 天前（事后校验应标红「照片拍摄时间异常」，但提交不被拦）
    let stale = ei_core::calendar::factory_now() - ChronoDuration::days(30);
    let plate = ei_core::photo::sample_jpeg(run.run_id.len() as u32 + 7, Some(&stale));
    let build_form = |page: &str, overrides: &[(&str, &str)], with_plate: bool| -> anyhow::Result<multipart::Form> {
        let mut form = multipart::Form::new()
            .text("signer", signer.clone())
            .text("biz_date", biz_date.clone())
            .text("shift_key", shift_key.clone())
            .text("open_id", input_value(page, "open_id").unwrap_or_default())
            .text("submit_id", uuid::Uuid::new_v4().to_string());
        for id in &item_ids {
            let status = overrides.iter().find(|(k, _)| *k == id.as_str()).map(|(_, v)| *v).unwrap_or("normal");
            form = form.text(format!("status_{id}"), status.to_string());
        }
        // 第一个数值项填超限值（任何正常范围都容不下），提交后应自动判异常
        if let Some(first) = numeric_ids.first() {
            form = form.text(format!("value_{first}"), "9999");
        }
        for id in numeric_ids.iter().skip(1) {
            form = form.text(format!("value_{id}"), "");
        }
        for (key, value) in overrides.iter().filter(|(k, _)| k.contains('_') || !k.chars().all(|c| c.is_ascii_digit())) {
            form = form.text(key.to_string(), value.to_string());
        }
        if with_plate {
            form = form.part("plate_file", file_part(plate.clone(), "plate.jpg", "image/jpeg")?);
        }
        Ok(form)
    };
    // 采集端提交（数值超限 + 铭牌照 EXIF 时间很旧），收妥后跳到收据页显示提交成功
    let (status, receipt, _) = phone.post_form(&format!("/f/{token}/submit"), build_form(&form_page, &[], true)?)?;
    check(status == 200 && receipt.contains("提交成功") && receipt.contains("自动判为异常"), "提交收妥：收据页显示提交成功，数值超限自动判为异常")?;
    // 再次提交先提醒「本班已提交过」，确认后按修改处理
    let (_, again_page) = phone.get(&format!("/f/{token}?shift={shift_value}"))?;
    let (status, body, _) = phone.post_form(&format!("/f/{token}/submit"), build_form(&again_page, &[], false)?)?;
    check(
        status == 200 && body.contains(&format!("本班已由 {signer} 于")) && body.contains("确认按修改处理"),
        "本班再次提交先明确提醒「本班已由（姓名）于（时间）提交过」，要求确认按修改处理",
    )?;
    // 正常↔异常互改不填原因被当场拦下，已填内容（签名）原样保留
    let (status, body, _) = phone.post_form(
        &format!("/f/{token}/submit"),
        build_form(&again_page, &[(flip_id.as_str(), "abnormal"), ("confirm_modify", "1")], false)?,
    )?;
    check(status == 200 && body.contains("请填写修改原因") && body.contains(&signer), "未填修改原因被拦下，已填内容（签名）原样保留")?;
    // #21：「异常补充上报」默认关——另一部手机扫码看不到补充上报入口，直接打开、直接提交都被拦下
    let other_phone = Browser::new(&run.collector_url, false)?;
    let supplement_page = format!("/f/{token}/supplement?shift={shift_value}");
    let (status, closed_page) = other_phone.get(&format!("/f/{token}?shift={shift_value}"))?;
    check(
        status == 200
            && closed_page.contains("暂未开通「异常补充上报」")
            && !closed_page.contains(r#"id="supplement-form""#)
            && !closed_page.contains(r#"id="fill-form""#),
        "补充上报关着时：另一部手机扫码只看到「本班已提交」说明，没有补充上报入口（#21）",
    )?;
    let (status, body) = other_phone.get(&supplement_page)?;
    check(status == 403 && body.contains("暂未开通"), "补充上报关着时：直接打开补充上报页被拦下（403）并提示联系设备员（#21）")?;
    let form = multipart::Form::new()
        .text("signer", format!("补报人{}", run.run_id))
        .text("biz_date", biz_date.clone())
        .text("shift_key", shift_key.clone())
        .text("submit_id", uuid::Uuid::new_v4().to_string())
        .text(format!("abnormal_{flip_id}"), "1")
        .text(format!("note_{flip_id}"), "关着时偷偷补报");
    let (status, body, _) = other_phone.post_form(&format!("/f/{token}/supplement"), form)?;
    check(status == 403 && body.contains("暂未开通"), "补充上报关着时：直接提交补充上报被拦下（403），不收（#21）")?;
    let (status, body, _) = other_phone.post_form(&format!("/f/{token}/submit"), build_form(&form_page, &[], true)?)?;
    check(
        status == 409 && body.contains("原记录只能在当时提交的那个手机浏览器里改") && body.contains("暂未开通") && !body.contains("改用「追加异常补充上报」"),
        "补充上报关着时：另一部手机直接改单被拒（409），提示里不再引导去补充上报（#21）",
    )?;
    // 管理员打开冒烟设备所在事业部的补充上报（#35 起按事业部各一个；原因必填、记留痕），随配置包送到采集端后入口出现
    let form = multipart::Form::new()
        .text("csrf_token", admin.csrf("/collector-settings")?)
        .text("division", SMOKE_DIVISION)
        .text("enabled", "1")
        .text("reason", format!("冒烟{}：验证补充上报全链路", run.run_id));
    let (status, body, _) = admin.post_form("/collector-settings/abnormal-report", form)?;
    check(
        status == 200 && body.contains(&format!("已打开「{SMOKE_DIVISION}」的「异常补充上报」")),
        "管理员在「采集端设置」打开冒烟设备所在事业部的补充上报（原因必填，#21、#35）",
    )?;
    wait_until("补充上报开关随配置包到达采集端", || {
        // 关着时这个地址在计数之前就被拦下，轮询不占「打开填表页」的滑块计数
        let (status, body) = other_phone.get(&supplement_page)?;
        Ok((status == 200 && body.contains(r#"id="supplement-form""#)).then_some(()))
    })?;
    check(true, "补充上报打开随配置包到达采集端：补充上报页可打开（#21）")?;
    // 另一部手机扫同一张码，只看到补充上报页；直接改单被拒（409）
    let (status, other_page) = other_phone.get(&format!("/f/{token}?shift={shift_value}"))?;
    check(
        status == 200 && other_page.contains("追加异常补充上报") && !other_page.contains(r#"id="fill-form""#),
        "另一部手机扫码：本班已有记录，只给「追加异常补充上报」",
    )?;
    let (status, body, _) = other_phone.post_form(&format!("/f/{token}/submit"), build_form(&form_page, &[], true)?)?;
    check(status == 409 && body.contains("原记录只能在当时提交的那个手机浏览器里改"), "另一部手机直接提交改单被拒（409），提示改用补充上报")?;
    let supplement_note = format!("补报{}：现场异响", run.run_id);
    let form = multipart::Form::new()
        .text("signer", format!("补报人{}", run.run_id))
        .text("biz_date", biz_date.clone())
        .text("shift_key", shift_key.clone())
        .text("open_id", input_value(&other_page, "open_id").unwrap_or_default())
        .text("submit_id", uuid::Uuid::new_v4().to_string())
        .text(format!("abnormal_{flip_id}"), "1")
        .text(format!("note_{flip_id}"), supplement_note.clone());
    let (status, body, supplement_receipt) = other_phone.post_form(&format!("/f/{token}/supplement"), form)?;
    check(status == 200 && body.contains("异常补充上报已提交"), "补充上报收妥后显示收据页")?;

    println!("③ 摆渡后主系统导入、判定、事后校验");
    let record_id = admin.wait_until("主系统导入本次提交", || {
        let (_, records) = admin.get("/records")?;
        if !records.contains(&signer) {
            return Ok(None);
        }
        for id in Regex::new(r#"/records/(\d+)"#)?.captures_iter(&records).map(|c| c[1].to_string()).take(30) {
            let (_, detail) = admin.get(&format!("/records/{id}"))?;
            if detail.contains(&signer) && detail.contains(&device_code) {
                return Ok(Some(id));
            }
        }
        Ok(None)
    })?;
    check(true, "主系统点检记录里出现本次提交")?;
    let detail = admin.wait_until("照片处理任务完成事后校验", || {
        let (_, detail) = admin.get(&format!("/records/{record_id}"))?;
        Ok((detail.contains("待复核") && detail.contains("照片拍摄时间异常")).then_some(detail))
    })?;
    check(true, "记录详情：证据等级=待复核，并显示标红原因「照片拍摄时间异常」")?;
    let photo = first_capture(r#"(/photos/[^"?\s]+)\?original=1"#, &detail).ok_or_else(|| anyhow!("详情页找不到原图链接"))?;
    let (status, bytes) = admin.get_bytes(&format!("{photo}?original=1"))?;
    check(status == 200 && bytes.starts_with(&[0xFF, 0xD8]), "原图可从只读归档区打开")?;
    // #55：看图只给重新编码过的工作副本；原图只给有「下载照片原图」权限的角色（系统管理员与设备部门），事业部设备员带 ?original=1 一律 404
    let (status, copy) = admin.get_bytes(&photo)?;
    check(status == 200 && copy.starts_with(&[0xFF, 0xD8]) && copy != bytes, "后台看图给的是重新编码过的工作副本，不是原图（#55）")?;
    let mut department = run.admin_browser()?;
    department.login("dept_lead", AUTHELIA_DEMO_PASSWORD)?;
    check(department.get_bytes(&format!("{photo}?original=1"))? == (200, bytes.clone()), "设备部门可下载原图（#55，项目方 2026-12-16 定）")?;
    let mut division_staff = run.admin_browser()?;
    division_staff.login("staff_multi", AUTHELIA_DEMO_PASSWORD)?;
    check(division_staff.get_bytes(&format!("{photo}?original=1"))?.0 == 404, "事业部设备员取不到原图（404，#55）")?;
    let (status, body) = admin.get("/queue")?;
    check(status == 200 && body.contains("最老一条等待"), "队列页可用（队列深度、最老等待）")?;
    let (_, events) = admin.get("/events")?;
    check(
        Regex::new(&format!(r"(?s){}.*?进行中", regex::escape(&device_code)))?.is_match(&events),
        "数值超限的点检项开启异常事件（进行中）",
    )?;
    let (_, flags) = admin.get("/flags")?;
    check(
        flags.contains(&device_code) && Regex::new(r"(?s)照片拍摄时间异常.*?中危|中危.*?照片拍摄时间异常")?.is_match(&flags),
        "待复核清单按原因分组：「照片拍摄时间异常」中危，含冒烟设备",
    )?;
    admin.wait_until("补充上报导入并通知设备员", || {
        let (_, notices) = admin.get("/notifications")?;
        Ok((notices.contains("收到异常补充上报") && notices.contains(&device_code)).then_some(()))
    })?;
    check(true, "补充上报导入后通知设备员「收到异常补充上报」（#9）")?;
    let (_, detail) = admin.get(&format!("/records/{record_id}"))?;
    check(detail.contains("本班异常补充上报") && detail.contains(&supplement_note), "原记录详情页单列本班补充上报，原记录不被改动")?;
    // #21：关掉补充上报，已有的补充上报与异常事件照常查看、处理；改动留痕可查
    let form = multipart::Form::new()
        .text("csrf_token", admin.csrf("/collector-settings")?)
        .text("division", SMOKE_DIVISION)
        .text("enabled", "0")
        .text("reason", format!("冒烟{}：验证完毕恢复默认关", run.run_id));
    let (status, body, _) = admin.post_form("/collector-settings/abnormal-report", form)?;
    check(
        status == 200 && body.contains(&format!("已关闭「{SMOKE_DIVISION}」的「异常补充上报」")),
        "管理员关闭冒烟设备所在事业部的补充上报（#21、#35）",
    )?;
    check(
        body.contains("关 → 开") && body.contains("开 → 关") && body.contains(&smoke_tag),
        "「采集端设置」页列出开关两次改动与快捷标签维护的留痕（#21）",
    )?;
    let (_, detail) = admin.get(&format!("/records/{record_id}"))?;
    check(detail.contains("本班异常补充上报") && detail.contains(&supplement_note), "关掉补充上报后：原记录详情页仍显示已有的补充上报（#21）")?;
    let (_, events) = admin.get("/events")?;
    check(
        Regex::new(&format!(r"(?s){}.*?进行中", regex::escape(&device_code)))?.is_match(&events),
        "关掉补充上报后：已有异常事件照常在列、可处理（#21）",
    )?;
    wait_until("补充上报关闭随配置包到达采集端", || {
        let (status, _) = other_phone.get(&supplement_page)?;
        Ok((status == 403).then_some(()))
    })?;
    check(true, "补充上报关闭随配置包到达采集端：直接访问再次被拦下（#21）")?;
    let receipt_path = supplement_receipt.trim_start_matches(run.collector_url.as_str()).to_string();
    let (status, body) = other_phone.get(&receipt_path)?;
    check(status == 200 && body.contains(&supplement_note), "关掉补充上报后：手机上已收下的补充上报收据照常可看（#21）")?;
    if let Some((inbox, passphrase)) = &run.local_inbox {
        // 仅 --local：篡改过的摆渡包被导入端拒收并记录原因
        let (_, filename, mut data) = ei_core::ferry_package::build_package(
            ei_core::ferry_package::Kind::Batch,
            &serde_json::json!({"records": []}),
            passphrase,
            chrono::Utc::now(),
        );
        let last = data.len() - 1;
        data[last] ^= 0x01;
        ei_core::ferry_package::write_atomically(inbox, &filename, &data)?;
        admin.wait_until("篡改包被拒收", || {
            let (_, imports) = admin.get("/imports")?;
            Ok((imports.contains("拒收") && imports.contains("校验和不符")).then_some(()))
        })?;
        check(true, "篡改包被拒收，原因「校验和不符」可在摆渡导入记录页查到")?;
    }
    admin.wait_until("摆渡链路通畅（采集端心跳已送达）", || {
        let (_, imports) = admin.get("/imports")?;
        Ok(imports.contains("链路通畅").then_some(()))
    })?;
    check(true, "摆渡导入页显示「链路通畅」（采集端心跳已送达）")?;

    println!("④ 日报、点检月矩阵与导出；事业部隔离");
    let (status, body) = admin.get("/reports?mode=day")?;
    check(status == 200 && body.contains(SMOKE_DIVISION) && body.contains("按时率"), "日报可用（按事业部、按时率口径）")?;
    let month = ei_core::calendar::inspection_month_of(ei_core::calendar::parse_date(&biz_date).ok_or_else(|| anyhow!("日期"))?).file_label();
    let (status, body) = admin.get(&format!("/matrix?device_id={device_id}&month={month}"))?;
    check(status == 200 && body.contains('✗'), "点检月矩阵（早/中/晚三子列）显示异常格")?;
    let (status, bytes) = admin.report_file(&format!("/matrix.xlsx?device_id={device_id}&month={month}"))?;
    check(status == 200 && bytes.starts_with(b"PK"), "点检月矩阵 Excel 导出可用")?;
    let mut other_staff = run.admin_browser()?;
    check(other_staff.login("staff_zp", AUTHELIA_DEMO_PASSWORD)?, "另一事业部设备员 staff_zp 登录成功")?;
    check(other_staff.get(&format!("/devices/{device_id}"))?.0 == 404, "其他事业部设备员看不到这台设备（404）")?;
    check(!other_staff.get("/records")?.1.contains(&signer), "其他事业部设备员的点检记录里没有这条")?;

    println!("⑦ 对外只读 API：令牌鉴权、报表与页面同源、明细、事业部范围、审计、吊销");
    check_readonly_api(run, &admin, &device_id, &device_code, &signer, &record_id)?;

    println!("⑧ 二维码令牌作废：间隙提交由导入层拦截、旧码 410、标签打印与越权");
    let division_query = percent(SMOKE_DIVISION);
    let (status, page) = admin.get(&format!("/labels?division={division_query}"))?;
    // 标签批量打印页按事业部列出设备（含按组核对说明）
    check(status == 200 && page.contains(&device_code) && page.contains("张贴核对单"), "标签批量打印页按事业部列出设备（含按组核对说明）")?;
    for layout in ["a4-21", "thermal-60x40"] {
        // 批量打印 PDF 可生成（两种版式）
        let (status, bytes) = admin.report_file(&format!("/labels.pdf?division={division_query}&layout={layout}"))?;
        check(status == 200 && bytes.starts_with(b"%PDF"), &format!("批量打印 PDF 可生成（版式 {layout}）"))?;
    }
    // 其他事业部设备员打不了这台设备的标签（404）
    check(other_staff.report_file(&format!("/labels.pdf?device_id={device_id}"))?.0 == 404, "其他事业部设备员打不了这台设备的标签（404）")?;
    // 作废重发不填原因被当场拦下
    let form = multipart::Form::new().text("csrf_token", admin.csrf(&format!("/devices/{device_id}"))?).text("reason", "");
    let (_, body, _) = admin.post_form(&format!("/devices/{device_id}/reissue"), form)?;
    check(body.contains("没有保存") && body.contains("请选择作废原因"), "作废重发不选原因被当场拦下")?;
    // 间隙提交的准备：先在采集端打开旧码的改单页（采集端此刻还没收到作废），作废后立即提交
    let (_, gap_page) = phone.get(&format!("/f/{token}?shift={shift_value}"))?;
    let gap_note = format!("间隙{}", run.run_id);
    let gap_form = build_form(&gap_page, &[("confirm_modify", "1"), ("edit_reason", gap_note.as_str())], false)?;
    let form = multipart::Form::new()
        .text("csrf_token", admin.csrf(&format!("/devices/{device_id}"))?)
        .text("reason", "标签污损")
        .text("detail", "冒烟：油污盖住");
    let (status, body, _) = admin.post_form(&format!("/devices/{device_id}/reissue"), form)?;
    // 作废重发成功，设备详情页留痕表显示原因
    check(status == 200 && body.contains("旧二维码已作废") && body.contains("标签污损：冒烟：油污盖住"), "作废重发成功，设备详情页留痕表显示原因")?;
    let (status, receipt, _) = phone.post_form(&format!("/f/{token}/submit"), gap_form)?;
    check(status == 200 && receipt.contains("提交成功"), "作废后、采集端收到新配置前用旧码提交：采集端照常收下（摆渡间隙）")?;
    let new_token = first_capture(r"/f/([A-Za-z0-9_-]{16,})", &body).unwrap_or_default();
    // 生成了新令牌
    check(!new_token.is_empty() && new_token != token, "生成了新令牌")?;
    admin.wait_until("间隙提交被主系统导入层拦截进待处理区", || {
        let (_, held) = admin.get("/held")?;
        Ok((held.contains(&device_code) && held.contains("待处理")).then_some(()))
    })?;
    check(true, "间隙提交被导入层拦截：进「拦截待处理」，不入正式账（#6 第①层、#8 第 2 条）")?;
    let (_, notices) = admin.get("/notifications")?;
    check(notices.contains("作废令牌拦截") && notices.contains(&device_code), "拦截同时通知（系统内通知「作废令牌拦截」）")?;
    let (_, detail) = admin.get(&format!("/records/{record_id}"))?;
    check(!detail.contains(&gap_note), "被拦截的间隙提交没有入账（原记录没有多出新版本）")?;
    wait_until("采集端收到含新令牌的配置包", || Ok((phone.get(&format!("/f/{new_token}"))?.0 == 200).then_some(())))?;
    let (_, mut new_page) = phone.get(&format!("/f/{new_token}"))?;
    if new_page.contains("确认给下一班填写") {
        let current = first_capture(r#"href="(/f/[^"]+)">不是，我填当前班"#, &new_page).map(|p| html_unescape(&p));
        if let Some(path) = current {
            new_page = phone.get(&path)?.1;
        }
    }
    // 新令牌可正常打开填表页
    // 本班已有记录、修改凭证 Cookie 只随旧令牌地址发送，新令牌地址打开的是「本班已提交」页：补充上报开着时是补充上报表，
    // 关着时（#21 默认）是只读说明——两种都说明新令牌已能认出这台设备
    check(
        new_page.contains("冒烟测试机") && (new_page.contains(r#"name="signer""#) || new_page.contains("本班已提交")),
        "新令牌可正常打开填表页",
    )?;
    let (status, page) = phone.get(&format!("/f/{token}"))?;
    // 旧令牌扫码明确提示「该标签已作废，请使用新标签」（410，不跳到别的设备）
    check(status == 410 && page.contains("该标签已作废，请使用新标签") && page.contains(&device_code), "旧令牌扫码明确提示「该标签已作废，请使用新标签」（410）")?;

    // ---- #20 三期各段 ----
    let smoke = SmokeCtx { device_id, device_code, signer, record_id, biz_date, template_id };
    println!("⑩ 操作留痕与导出审计、后台更正");
    p3_audit::run(run, &admin, &smoke)?;
    println!("⑪ 标红复核分级协同");
    p3_review::run(run, &admin, &smoke)?;
    println!("⑫ 批量免检与批量申报、批量设班次与班组、名单导出");
    p3_devgov::run(run, &admin, &smoke)?;
    println!("⑬ 模板导入可视化核对");
    p3_templates::run(run, &admin, &smoke)?;
    println!("⑭ 点检月汇总包");
    p3_monthly::run(run, &admin, &smoke)?;
    println!("⑮ 设备员待办工作台与异常清单");
    p3_workbench::run(run, &admin, &smoke)?;
    println!("⑯ 采集端易用性对齐");
    p3_collector::run(run, &admin, &smoke)?;
    println!("⑰ 上传耗时可测化");
    p3_upload::run(run, &admin, &smoke)?;
    println!("⑱ 设备身份、铭牌豁免、试点对账、调拨");
    p3_pilot::run(run, &admin, &smoke)?;
    Ok(())
}

/// URL 查询参数的百分号编码（中文事业部名放进地址用）。
fn percent(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// 调对外只读 API：带 Bearer 令牌的 GET，返回（状态码, JSON）。经网关时 /api/v1/ 不走 Authelia。
fn api_get(run: &Run, path: &str, token: Option<&str>) -> anyhow::Result<(u16, serde_json::Value)> {
    let client = client(run.insecure, false)?;
    let mut request = client.get(format!("{}/api/v1{path}", run.main_url));
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let response = request.send().with_context(|| format!("API {path}"))?;
    let status = response.status().as_u16();
    let text = response.text()?;
    Ok((status, serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text))))
}

/// 日/周/月报页面「合计」行的（按时, 其中提前, 逾期补填, 漏检）。
fn page_totals(page: &str) -> Option<(i64, i64, i64, i64)> {
    let found = Regex::new(r#"<tr><td>合计</td><td><b>[^<]*</b></td><td>(\d+)</td><td>(\d+)</td><td class="orange">(\d+)</td><td class="red">(\d+)</td>"#).ok()?.captures(page)?;
    Some((found[1].parse().ok()?, found[2].parse().ok()?, found[3].parse().ok()?, found[4].parse().ok()?))
}

fn api_totals(body: &serde_json::Value) -> Option<(i64, i64, i64, i64)> {
    let overall = &body["data"]["overall"];
    Some((overall["on_time"].as_i64()?, overall["early"].as_i64()?, overall["late"].as_i64()?, overall["missing"].as_i64()?))
}

/// 在「API 令牌」页签发令牌，返回明文（页面只显示这一次）。divisions 为空时勾「全厂」。
fn issue_api_token(admin: &Browser, name: &str, sets: &[&str], divisions: &[&str]) -> anyhow::Result<Option<String>> {
    let mut form = multipart::Form::new().text("csrf_token", admin.csrf("/api-tokens")?).text("name", name.to_string()).text("valid_days", "1");
    for set in sets {
        form = form.text("endpoint_sets", set.to_string());
    }
    if divisions.is_empty() {
        form = form.text("whole_factory", "1");
    }
    for division in divisions {
        form = form.text("divisions", division.to_string());
    }
    let (status, page, _) = admin.post_form("/api-tokens", form)?;
    Ok(if status == 200 { first_capture(r#"id="new-token"[^>]*>(eia_[^<]+)<"#, &page) } else { None })
}

/// ⑦ 对外只读 API（#5 口径）。
fn check_readonly_api(run: &Run, admin: &Browser, device_id: &str, device_code: &str, signer: &str, record_id: &str) -> anyhow::Result<()> {
    let (status, body) = api_get(run, "/reports/daily", None)?;
    // 不带令牌调 API 被拒（401）
    check(status == 401 && body["error"]["code"] == "token_missing", "不带令牌调 API 被拒（401 token_missing）")?;
    let token = issue_api_token(admin, &format!("冒烟全厂令牌 {device_code}"), &["reports", "records", "master", "notifications"], &[])?;
    // 管理员在「API 令牌」页签发全厂令牌，明文当场显示
    check(token.is_some(), "管理员在「API 令牌」页签发全厂令牌，明文当场显示")?;
    let token = token.unwrap_or_default();
    let (status, body) = api_get(run, "/meta", Some(&token))?;
    // 令牌自查接口可用（全厂范围）
    check(status == 200 && body["data"]["token"]["divisions"].is_null(), "令牌自查接口可用（全厂范围）")?;
    let today: String = body["data"]["server_time"].as_str().unwrap_or_default().chars().take(10).collect();
    // API 日报合计与页面一致（页面与 API 之间若恰好跨过某班的判定时点，数字会动一下：取 API 前后各一次页面）
    let before = page_totals(&admin.get(&format!("/reports?mode=day&date={today}"))?.1);
    let (status, body) = api_get(run, &format!("/reports/daily?date={today}"), Some(&token))?;
    let after = page_totals(&admin.get(&format!("/reports?mode=day&date={today}"))?.1);
    let api = api_totals(&body);
    check(status == 200 && api.is_some() && (api == before || api == after), &format!("API 日报合计与页面一致（按时/提前/逾期/漏检 = {api:?}）"))?;
    let previous = ei_core::calendar::parse_date(&today).map(|d| (d - ChronoDuration::days(40)).to_string()).unwrap_or_default();
    let (status, body) = api_get(run, &format!("/reports/monthly?date={previous}"), Some(&token))?;
    let page = page_totals(&admin.get(&format!("/reports?mode=month&date={previous}"))?.1);
    // API 上一点检月（已封账）月报合计与页面一致
    check(status == 200 && body["data"]["period"]["sealed"] == true && api_totals(&body) == page, "API 上一点检月（已封账）月报合计与页面一致")?;
    let yesterday = ei_core::calendar::parse_date(&today).map(|d| (d - ChronoDuration::days(1)).to_string()).unwrap_or_default();
    // 换班前 1 小时内运行时本次提交落在下一班，可能已是明天（23 点后填的是次日晚班），所以查到明天（#24 修正此处的钟点依赖）
    let tomorrow = ei_core::calendar::parse_date(&today).map(|d| (d + ChronoDuration::days(1)).to_string()).unwrap_or_default();
    let (status, body) = api_get(run, &format!("/submissions?from={yesterday}&to={tomorrow}&device_id={device_id}&versions=all"), Some(&token))?;
    let records = if status == 200 { body["data"].as_array().cloned().unwrap_or_default() } else { Vec::new() };
    // API 点检记录明细取得到本次提交（含签名）
    check(records.iter().any(|r| r["id"].to_string() == record_id && r["signer"] == signer), "API 点检记录明细取得到本次提交（含签名）")?;
    // 未授权照片链接的令牌拿不到任何照片链接
    check(records.iter().all(|r| r["photos"].get("plate_link").is_none()), "未授权照片链接的令牌拿不到任何照片链接")?;
    // 令牌未授权的接口集被拒（403）
    check(api_get(run, "/flags", Some(&token))?.0 == 403, "令牌未授权的接口集被拒（403）")?;
    let (_, body) = api_get(run, "/devices?page_size=200", Some(&token))?;
    let other_division = body["data"].as_array().into_iter().flatten().filter_map(|d| d["division"].as_str()).find(|d| *d != SMOKE_DIVISION).map(str::to_string);
    if let Some(other) = other_division {
        let scoped = issue_api_token(admin, &format!("冒烟事业部令牌 {device_code}"), &["records", "master"], &[other.as_str()])?.unwrap_or_default();
        let (status, body) = api_get(run, "/devices?page_size=200", Some(&scoped))?;
        // 限定其他事业部的令牌看不到冒烟设备
        check(status == 200 && !body["data"].as_array().into_iter().flatten().any(|d| d["code"] == device_code), &format!("限定「{other}」的令牌看不到冒烟设备"))?;
        // 限定其他事业部的令牌取不到本次记录（404）
        check(api_get(run, &format!("/submissions/{record_id}"), Some(&scoped))?.0 == 404, "限定其他事业部的令牌取不到本次记录（404）")?;
    }
    let (_, page) = admin.get("/api-tokens")?;
    // API 调用（含被拒的）写进审计，管理员页面可查
    check(page.contains("/api/v1/reports/daily") && page.contains("token_missing"), "API 调用（含被拒的）写进审计，管理员页面可查")?;
    let token_id = Regex::new(&format!(r"<tr><td>(\d+)</td><td>冒烟全厂令牌 {}</td>", regex::escape(device_code)))?.captures(&page).map(|c| c[1].to_string()).unwrap_or_default();
    let form = multipart::Form::new().text("csrf_token", admin.csrf("/api-tokens")?).text("reason", "冒烟收尾");
    admin.post_form(&format!("/api-tokens/{token_id}/revoke"), form)?;
    let (status, body) = api_get(run, "/meta", Some(&token))?;
    // 页面一键吊销后令牌立即被拒
    check(status == 401 && body["error"]["code"] == "token_revoked", "页面一键吊销后令牌立即被拒")?;
    Ok(())
}

/// ⑨ 备份（#7）：仅管理员可见、立即备份由独立备份进程执行、生成后自动校验、服务状态明示。
fn check_backup(run: &Run) -> anyhow::Result<String> {
    println!("⑨ 数据备份：仅管理员、独立备份进程执行、生成后自动校验");
    let mut department = run.admin_browser()?;
    department.login("dept_lead", AUTHELIA_DEMO_PASSWORD)?;
    check(department.get("/backup")?.0 == 403, "设备部门看不到备份与恢复入口（403，#7 第 6 条）")?;
    let mut admin = run.admin_browser()?;
    admin.login("it_admin", AUTHELIA_DEMO_PASSWORD)?;
    let backup_id = request_backup(&admin)?;
    let (_, page) = admin.get("/backup")?;
    check(page.contains("备份服务运行中"), "备份页明示备份服务状态（独立备份进程在跑）")?;
    Ok(backup_id)
}

/// 在备份页点「立即备份」，等备份进程做完，返回新备份点编号。
fn request_backup(admin: &Browser) -> anyhow::Result<String> {
    let (_, before) = admin.get("/backup")?;
    let known: Vec<String> = Regex::new(r"<td><code>(\d{8}-\d{6}-[a-z-]+(?:-\d+)?)</code></td>")?.captures_iter(&before).map(|c| c[1].to_string()).collect();
    let form = multipart::Form::new().text("csrf_token", admin.csrf("/backup")?);
    let (status, page, _) = admin.post_form("/backup/run", form)?;
    check(status == 200 && page.contains("已提交「立即备份」"), "页面「立即备份」只登记请求，当场提示已提交")?;
    let backup_id = admin.wait_until("备份进程完成立即备份", || {
        let (_, page) = admin.get("/backup")?;
        let fresh = Regex::new(r"<td><code>(\d{8}-\d{6}-manual(?:-\d+)?)</code></td>")?.captures_iter(&page).map(|c| c[1].to_string()).find(|id| !known.contains(id));
        Ok(fresh.filter(|_| page.contains("生成后自动校验通过")))
    })?;
    check(true, &format!("立即备份完成并通过生成后自动校验（{backup_id}）"))?;
    Ok(backup_id)
}

/// 角色与映射（与网关无关的那部分，本地与 compose 都跑）。
fn check_roles(run: &Run) -> anyhow::Result<()> {
    println!("⑤ 身份映射：各角色权限与未开通用户");
    let mut department = run.admin_browser()?;
    check(department.login("dept_lead", AUTHELIA_DEMO_PASSWORD)?, "设备部门（dept_lead）登录成功")?;
    check(
        department.get("/reports?mode=week")?.0 == 200 && department.get("/queue")?.0 == 200,
        "设备部门可看周报与队列页",
    )?;
    check(department.get("/identities")?.0 == 403, "设备部门不能管理身份映射（403）")?;
    let mut staff = run.admin_browser()?;
    check(staff.login("staff_multi", AUTHELIA_DEMO_PASSWORD)?, "兼管两个事业部的设备员（staff_multi）登录成功")?;
    let (status, body) = staff.get("/devices")?;
    check(status == 200 && body.contains("101-01") && body.contains("201-01"), "设备员能看到所兼管的两个事业部的设备")?;
    check(staff.get("/queue")?.0 == 403 && staff.get("/identities")?.0 == 403, "设备员不能看队列、不能管映射")?;
    let mut newcomer = run.admin_browser()?;
    newcomer.login("newcomer", AUTHELIA_DEMO_PASSWORD)?;
    let (status, body) = newcomer.get("/")?;
    check(status == 403 && body.contains("还没有开通"), "已认证但未开通映射的用户（newcomer）只得到无权限页")?;
    Ok(())
}

/// 网关挡门：本地模式验「无身份头/口令错 → 401」，compose 验跳认证门户。
fn check_gate(run: &Run) -> anyhow::Result<()> {
    println!("⑥ 管理端认证闸门；采集端免登录");
    let bare = Client::builder().danger_accept_invalid_certs(run.insecure).redirect(reqwest::redirect::Policy::none()).build()?;
    match &run.auth {
        AuthMode::Gateway { .. } => {
            let status = bare.get(format!("{}/", run.main_url)).send()?.status().as_u16();
            check(status == 401, "没有网关身份头的请求被拒（401）")?;
            let status = bare
                .get(format!("{}/", run.main_url))
                .header("Remote-User", "it_admin")
                .header("X-Auth-Gateway-Secret", "forged")
                .send()?
                .status()
                .as_u16();
            check(status == 401, "网关口令不符的身份头一律不信（401）")?;
        }
        AuthMode::Authelia { auth_url } => {
            let response = bare.get(format!("{}/", run.main_url)).send()?;
            let location = response.headers().get("location").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
            check(response.status().as_u16() == 302 && location.starts_with(auth_url.as_str()), "未登录访问管理端被拦下，跳转到 Authelia 认证门户")?;
            let mut wrong = run.admin_browser()?;
            check(!wrong.login("it_admin", "wrong-password")?, "口令错误时 Authelia 拒绝登录")?;

            // #33 网关回归①：已登录普通角色（staff_jj）伪造 Remote-User: it_admin，网关必须用 Authelia 实名覆盖而非透传 → /identities 仍 403
            let mut staff = run.admin_browser()?;
            check(staff.login("staff_jj", AUTHELIA_DEMO_PASSWORD)?, "设备员 staff_jj 经 Authelia 登录成功")?;
            let spoof = staff
                .client
                .get(staff.url("/identities"))
                .header("Remote-User", "it_admin")
                .send()?;
            check(
                spoof.status().as_u16() == 403,
                "已登录 staff_jj 伪造 Remote-User: it_admin 被网关覆盖，访问 /identities 仍 403",
            )?;

            // #33 网关回归②：/api/v1/ 路径带伪造 Remote-User + X-Auth-Gateway-Secret（无 Bearer 令牌），网关剥头后主系统回 401 token_missing
            let api_spoof = bare
                .get(format!("{}/api/v1/reports/daily", run.main_url))
                .header("Remote-User", "it_admin")
                .header("X-Auth-Gateway-Secret", "demo-only-gateway-secret-change-me")
                .send()?;
            let api_status = api_spoof.status().as_u16();
            let api_body = api_spoof.text().unwrap_or_default();
            check(
                api_status == 401 && api_body.contains("token_missing"),
                "/api/v1/ 带伪造身份头与网关口令（无令牌）被网关剥头并拒绝（401 token_missing）",
            )?;
        }
    }
    let (status, body) = Browser::new(&run.collector_url, false)?.get("/")?;
    check(status == 200 && body.contains("扫描设备上的二维码"), "采集端无需任何登录即可访问")?;
    Ok(())
}

fn sample_dir() -> PathBuf {
    std::env::var("SMOKE_SAMPLE_DIR").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("/app/sample"))
}

/// 本地自起全套的进程管理：收尾时一并结束。
struct LocalStack {
    children: Vec<(String, Child)>,
    root: PathBuf,
    keep: bool,
    /// 主系统库：放在最后，进程全部结束后再删库
    database: Option<local_pg::SmokeDb>,
}

impl Drop for LocalStack {
    fn drop(&mut self) {
        for (_, child) in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.root);
        }
        self.database.take();
    }
}

fn free_port() -> anyhow::Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

/// 本地环境的环境变量。app_url 为 None 时不设 MAIN_PG_URL（只跑采集端命令时用）。
fn local_env(root: &Path, collector_port: u16, main_port: u16, app_url: Option<&str>, backup_dir: &Path) -> Vec<(&'static str, String)> {
    let bus = root.join("bus");
    let mut env: Vec<(&'static str, String)> = vec![
        ("EI_DEMO_MODE", "1".into()),
        ("FERRY_PASSPHRASE", LOCAL_FERRY_PASSPHRASE.into()),
        ("AUTH_GATEWAY_SECRET", LOCAL_GATEWAY_SECRET.into()),
        ("MAIN_DATA", root.join("main").display().to_string()),
        ("COLLECTOR_DATA", root.join("collector").display().to_string()),
        ("FERRY_OUTBOX", bus.join("outbox").display().to_string()),
        ("FERRY_INBOX", bus.join("inbox").display().to_string()),
        ("CONFIG_OUTBOX", bus.join("config-outbox").display().to_string()),
        ("CONFIG_INBOX", bus.join("config-inbox").display().to_string()),
        ("COLLECTOR_BIND", format!("127.0.0.1:{collector_port}")),
        ("MAIN_BIND", format!("127.0.0.1:{main_port}")),
        ("COLLECTOR_PUBLIC_URL", format!("http://127.0.0.1:{collector_port}")),
        // 本地冒烟把各轮询周期压到 1 秒级，链路几秒内走完
        ("FERRY_INTERVAL", "1".into()),
        ("COLLECTOR_WORKER_INTERVAL", "1".into()),
        ("MAIN_WORKER_INTERVAL", "1".into()),
        ("HEARTBEAT_INTERVAL", "2".into()),
        // 冒烟从同一出口对冒烟设备连续收下多条（② 提交与补报、⑧ 间隙提交等），是测试动作不是滥用：放宽滑块主维度阈值
        // （#9 第 1 条，默认第 3 次起出滑块）；滑块的触发/验证/放行由 ei-collector 的 ticket20 流程测试覆盖
        ("COLLECTOR_SLIDER_IP_TOKEN_SUBMITS", "50".into()),
        ("SEED_DEMO_IDENTITIES", "1".into()),
        ("MAIN_BACKUP_DIR", backup_dir.display().to_string()),
    ];
    if let Some(url) = app_url {
        env.push(("MAIN_PG_URL", url.to_string()));
    }
    env
}

/// 起一个进程（输出写 根目录/名字.log）。migrate_url 给了且是要迁移账号的子命令时带上迁移账号连接串。
fn spawn_logged(binary: &Path, root: &Path, env: &[(&str, String)], migrate_url: Option<&str>, name: &str, args: &[&str]) -> anyhow::Result<Child> {
    let log = std::fs::File::create(root.join(format!("{name}.log")))?;
    let mut command = Command::new(binary);
    command.args(args).stdout(Stdio::from(log.try_clone()?)).stderr(Stdio::from(log));
    for (key, value) in env {
        command.env(key, value);
    }
    if let Some(url) = migrate_url {
        if matches!(name, "restore-cli" | "main-backup-worker") || name.starts_with("pg-migrate") {
            command.env("MAIN_PG_MIGRATE_URL", url);
        }
    }
    command.spawn().with_context(|| format!("启动 {name}"))
}

/// 起一个一次性命令并等它结束，返回（是否成功, 输出）。
fn run_logged(binary: &Path, root: &Path, env: &[(&str, String)], migrate_url: Option<&str>, name: &str, args: &[&str]) -> anyhow::Result<(bool, String)> {
    let status = spawn_logged(binary, root, env, migrate_url, name, args)?.wait()?;
    Ok((status.success(), std::fs::read_to_string(root.join(format!("{name}.log"))).unwrap_or_default()))
}

/// 起常驻的六个进程并等两端网页就绪。
fn start_processes(
    binary: &Path,
    root: &Path,
    env: &[(&str, String)],
    migrate_url: Option<&str>,
    ports: (u16, u16),
    keep: bool,
    local_pg: Option<(String, String)>,
) -> anyhow::Result<(LocalStack, Run)> {
    let mut stack = LocalStack { children: Vec::new(), root: root.to_path_buf(), keep, database: None };
    for (name, args) in [
        ("ferry", vec!["ferry"]),
        ("collector", vec!["collector", "serve"]),
        ("collector-worker", vec!["collector", "worker"]),
        ("main", vec!["main", "serve"]),
        ("main-worker", vec!["main", "worker"]),
        ("main-backup-worker", vec!["main", "backup-worker"]),
    ] {
        let child = spawn_logged(binary, root, env, migrate_url, name, &args)?;
        stack.children.push((name.to_string(), child));
    }
    let (collector_port, main_port) = ports;
    let run = Run {
        run_id: format!("{}", chrono::Utc::now().format("%H%M%S")),
        collector_url: format!("http://127.0.0.1:{collector_port}"),
        main_url: format!("http://127.0.0.1:{main_port}"),
        insecure: false,
        auth: AuthMode::Gateway { secret: LOCAL_GATEWAY_SECRET.into() },
        local_inbox: Some((root.join("bus").join("inbox"), LOCAL_FERRY_PASSPHRASE.into())),
        local_pg,
    };
    let probe = Client::new();
    for url in [format!("{}/healthz", run.collector_url), format!("{}/healthz", run.main_url)] {
        // 本地自起的进程等就绪：/healthz 不进任何限额计数，用快档
        if let Err(error) = wait_until_every(&format!("{url} 就绪"), PROBE_INTERVAL_LOCAL_FAST, || Ok(probe.get(&url).send().ok().filter(|r| r.status().is_success()).map(|_| ()))) {
            dump_logs(&stack);
            return Err(error);
        }
    }
    Ok((stack, run))
}

/// 本地自起全套。clean 给了（根目录, 已有备份目录, 备份编号）时是「干净环境恢复」：不跑种子，先用命令行
/// `main backup restore <编号> --backup-dir <目录> --yes` 把空数据目录恢复到该备份点，再起各进程（#7 第 5 条恢复演练）。
/// 主系统库（#43 起只走 PostgreSQL）每次新建一个空库，先用迁移账号跑 `main pg migrate`（与发版步骤同），
/// 再种子或恢复；keep_db 为 true 时收尾不删库。迁移账号连接串只给迁移、命令行恢复与备份进程（恢复写回），
/// 其余进程只拿应用账号。
fn start_local(binary: &Path, keep: bool, keep_db: bool, clean: Option<(&Path, &Path, &str)>) -> anyhow::Result<(LocalStack, Run)> {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S").to_string();
    let root = match clean {
        Some((root, _, _)) => root.to_path_buf(),
        None => std::env::current_dir()?.join(".smoke-run").join(&stamp),
    };
    std::fs::create_dir_all(&root)?;
    let backup_dir = clean.map(|(_, dir, _)| dir.to_path_buf()).unwrap_or_else(|| root.join("backup"));
    let ports = (free_port()?, free_port()?);
    let database = local_pg::SmokeDb::create(keep_db)?;
    println!("  主系统库：{}", database.name());
    let mut env = local_env(&root, ports.0, ports.1, Some(&database.app_url), &backup_dir);
    let migrate_url = Some(database.migrate_url.as_str());
    let (ok, _) = run_logged(binary, &root, &env, migrate_url, "pg-migrate", &["main", "pg", "migrate"])?;
    if !ok {
        bail!("主系统库迁移失败，见 {}", root.join("pg-migrate.log").display());
    }
    let sample = sample_dir();
    if let Some((_, dir, backup_id)) = clean {
        // 换机恢复只带原机的公钥（README「MAIN_BACKUP_PUBLIC_KEY_FILE」），私钥留在原机：新机恢复前的自动备份用它自己新生成的私钥签
        let old_root = dir.parent().ok_or_else(|| anyhow!("备份目录没有上级目录"))?;
        let public = root.join("old-backup-key.pub");
        std::fs::copy(old_root.join("main").join(format!("{}.pub", backup::DEFAULT_KEY_FILE)), &public).context("拷原机的备份验签公钥到干净环境")?;
        env.push(("MAIN_BACKUP_PUBLIC_KEY_FILE", public.display().to_string()));
        let dir_text = dir.display().to_string();
        let (ok, log) = run_logged(binary, &root, &env, migrate_url, "restore-cli", &["main", "backup", "restore", backup_id, "--backup-dir", &dir_text, "--yes"])?;
        check(ok && log.contains("已恢复到备份点"), "干净环境命令行恢复成功（equip-inspection main backup restore … --yes）")?;
    } else {
        let (ok, _) = run_logged(binary, &root, &env, migrate_url, "seed", &["main", "seed", &sample.display().to_string()])?;
        if !ok {
            bail!("种子初始化失败，见 {}", root.join("seed.log").display());
        }
    }
    let local_pg = Some((database.app_url.clone(), database.migrate_url.clone()));
    let (mut stack, run) = start_processes(binary, &root, &env, migrate_url, ports, keep, local_pg)?;
    stack.database = Some(database);
    Ok((stack, run))
}

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") || args.is_empty() {
        println!("用法：ei-smoke --local --bin <equip-inspection 路径> --sample-dir <样例目录> [--keep]");
        println!("      ei-smoke --restore-drill --bin <equip-inspection 路径> --sample-dir <样例目录> [--keep]");
        println!("      ei-smoke --load-test [--local --bin <路径> --sample-dir <目录> | --collector-url URL --main-url URL --ops-key KEY] [--users 300 --duration 600]");
        println!("      ei-smoke --collector-url URL --main-url URL [--auth-url URL] [--insecure]");
        return;
    }
    if let Some(dir) = arg_value(&args, "--sample-dir") {
        // SAFETY 说明：单线程启动阶段设置本进程环境变量，之后才派生线程与子进程
        unsafe { std::env::set_var("SMOKE_SAMPLE_DIR", dir) };
    }
    let started = Instant::now();
    let outcome = (|| -> anyhow::Result<()> {
        if args.iter().any(|a| a == "--load-test") {
            load_test::run_cli(&args)
        } else if args.iter().any(|a| a == "--restore-drill") {
            let binary = PathBuf::from(arg_value(&args, "--bin").ok_or_else(|| anyhow!("--restore-drill 需要 --bin"))?);
            restore_drill(&binary, args.iter().any(|a| a == "--keep"))
        } else if args.iter().any(|a| a == "--local") {
            let binary = PathBuf::from(arg_value(&args, "--bin").ok_or_else(|| anyhow!("--local 需要 --bin"))?);
            let (stack, run) = start_local(&binary, args.iter().any(|a| a == "--keep"), args.iter().any(|a| a == "--keep"), None)?;
            let result = run_scenario(&run).and_then(|_| check_roles(&run)).and_then(|_| check_gate(&run)).and_then(|_| check_backup(&run).map(|_| ()));
            if result.is_err() {
                dump_logs(&stack);
            }
            result
        } else {
            let collector_url = arg_value(&args, "--collector-url").ok_or_else(|| anyhow!("需要 --collector-url"))?;
            let main_url = arg_value(&args, "--main-url").ok_or_else(|| anyhow!("需要 --main-url"))?;
            let auth = match arg_value(&args, "--auth-url") {
                Some(url) => AuthMode::Authelia { auth_url: url },
                None => AuthMode::Gateway { secret: std::env::var("AUTH_GATEWAY_SECRET").unwrap_or_default() },
            };
            let run = Run {
                run_id: format!("{}", chrono::Utc::now().format("%H%M%S")),
                collector_url: collector_url.trim_end_matches('/').to_string(),
                main_url: main_url.trim_end_matches('/').to_string(),
                insecure: args.iter().any(|a| a == "--insecure"),
                auth,
                local_inbox: None,
                local_pg: None,
            };
            run_scenario(&run)?;
            check_roles(&run)?;
            check_gate(&run)?;
            check_backup(&run).map(|_| ())
        }
    })();
    let passed = PASSED.load(std::sync::atomic::Ordering::SeqCst);
    match outcome {
        Ok(()) => {
            if args.iter().any(|a| a == "--load-test") {
                println!("压测通过（用时 {:.0} 秒）", started.elapsed().as_secs_f64());
                return;
            }
            let what = if args.iter().any(|a| a == "--restore-drill") {
                "恢复演练通过"
            } else {
                "冒烟通过"
            };
            println!("{what}：{passed} 条断言全部通过（用时 {:.0} 秒）", started.elapsed().as_secs_f64())
        }
        Err(error) => {
            eprintln!("失败（已通过 {passed} 条）：{error:#}");
            std::process::exit(1);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 恢复演练（#7 第 5 条、#19 验收：没演练过的备份功能按未完成计）
// ---------------------------------------------------------------------------------------------

/// 一台样例设备经采集端提交一条（全部正常、带铭牌照），等主系统导入。用于恢复演练造「备份点前/后」的数据。
fn submit_via_collector(run: &Run, admin: &Browser, code: &str, signer: &str) -> anyhow::Result<()> {
    let (_, devices_page) = admin.get(&format!("/devices?q={code}"))?;
    let device_id = Regex::new(&format!(r#"href="/devices/(\d+)"[^>]*>\s*{}\s*<"#, regex::escape(code)))?
        .captures(&devices_page)
        .map(|c| c[1].to_string())
        .ok_or_else(|| anyhow!("设备名单里找不到 {code}"))?;
    let (_, detail) = admin.get(&format!("/devices/{device_id}"))?;
    let token = first_capture(r"/f/([A-Za-z0-9_-]{16,})", &detail).ok_or_else(|| anyhow!("{code} 详情页没有填表链接"))?;
    let phone = Browser::new(&run.collector_url, false)?;
    let mut page = wait_until(&format!("{code} 在采集端可扫码"), || {
        let (status, body) = phone.get(&format!("/f/{token}"))?;
        Ok((status == 200 && (body.contains("正在填写") || body.contains("确认给下一班填写"))).then_some(body))
    })?;
    if page.contains("确认给下一班填写") {
        let next = first_capture(r#"href="(/f/[^"]*\?shift=[^"]+)""#, &page).ok_or_else(|| anyhow!("确认框里找不到班次链接"))?;
        page = phone.get(&html_unescape(&next))?.1;
    }
    let mut item_ids: Vec<String> = Regex::new(r#"name="status_(\d+)""#)?.captures_iter(&page).map(|c| c[1].to_string()).collect();
    item_ids.sort();
    item_ids.dedup();
    let numeric_ids: Vec<String> = Regex::new(r"<input[^>]*>")?
        .find_iter(&page)
        .map(|m| m.as_str())
        .filter(|t| t.contains(r#"data-fill-kind="numeric""#))
        .filter_map(|t| first_capture(r#"name="value_(\d+)""#, t))
        .collect();
    let mut form = multipart::Form::new()
        .text("signer", signer.to_string())
        .text("biz_date", input_value(&page, "biz_date").unwrap_or_default())
        .text("shift_key", input_value(&page, "shift_key").unwrap_or_default())
        .text("open_id", input_value(&page, "open_id").unwrap_or_default())
        .text("submit_id", uuid::Uuid::new_v4().to_string());
    for id in &item_ids {
        form = form.text(format!("status_{id}"), "normal");
    }
    for id in &numeric_ids {
        form = form.text(format!("value_{id}"), "");
    }
    let plate = ei_core::photo::sample_jpeg(signer.len() as u32, Some(&ei_core::calendar::factory_now()));
    form = form.part("plate_file", file_part(plate, "plate.jpg", "image/jpeg")?);
    let (status, receipt, _) = phone.post_form(&format!("/f/{token}/submit"), form)?;
    if status != 200 || !receipt.contains("提交成功") {
        bail!("{code} 提交未收妥（{status}）：{}", receipt.chars().take(300).collect::<String>());
    }
    admin.wait_until(&format!("主系统导入 {signer}"), || Ok(admin.get("/records")?.1.contains(signer).then_some(())))?;
    Ok(())
}

/// 恢复留痕里第一行（最新）的对账数字：（应补回, 新导入, 未补回）。
fn restore_reconciliation(page: &str) -> Option<(i64, i64, i64)> {
    let found = Regex::new(r"应补回 (\d+)；候选包 \d+；新导入 (\d+)、重复 \d+、拒收 \d+、拦截 \d+；<b>未补回 (\d+)</b>").ok()?.captures(page)?;
    Some((found[1].parse().ok()?, found[2].parse().ok()?, found[3].parse().ok()?))
}

/// 恢复演练全程：页面立即备份 → 备份点之后两台设备经采集端提交并导入 → 页面二次确认恢复 →
/// 重放对账应补回 2、新导入 2、未补回 0 → 恢复后冒烟通过 → 干净环境命令行恢复同一备份点、备份点之后的记录从备份目录里的归档包补回、冒烟通过 →
/// 采集端库的命令行备份、校验、恢复（#58，在干净环境上做）。
fn restore_drill(binary: &Path, keep: bool) -> anyhow::Result<()> {
    let (stack, run) = start_local(binary, keep, keep, None)?;
    let result = (|| -> anyhow::Result<()> {
        let mut admin = run.admin_browser()?;
        admin.login("it_admin", AUTHELIA_DEMO_PASSWORD)?;
        let before = format!("演练备份前{}", run.run_id);
        let (after_1, after_2) = (format!("演练备份后甲{}", run.run_id), format!("演练备份后乙{}", run.run_id));
        println!("演练① 备份点之前一台设备提交 → 页面立即备份");
        submit_via_collector(&run, &admin, "101-01", &before)?;
        let backup_id = request_backup(&admin)?;
        println!("演练② 备份点之后两台设备经采集端提交并导入");
        submit_via_collector(&run, &admin, "101-02", &after_1)?;
        submit_via_collector(&run, &admin, "201-01", &after_2)?;
        check(true, "备份点之后两台设备经采集端提交并已导入主系统")?;
        println!("演练③ 页面二次确认恢复到备份点 {backup_id}");
        let path = format!("/backup/{backup_id}/restore");
        let (status, page) = admin.get(&path)?;
        check(status == 200 && page.contains("恢复前系统先把"), "恢复确认页写明后果（恢复前自动备份、直接改动需重做）")?;
        let form = multipart::Form::new().text("csrf_token", admin.csrf(&path)?).text("understood", "1").text("confirm_id", "错误编号");
        check(admin.post_form(&path, form)?.1.contains("没有恢复"), "二次确认：编号不对不恢复")?;
        let form = multipart::Form::new().text("csrf_token", admin.csrf(&path)?).text("understood", "1").text("confirm_id", backup_id.clone());
        check(admin.post_form(&path, form)?.1.contains("已提交「恢复」"), "勾选知情并再输一遍备份编号后登记恢复")?;
        let page = admin.wait_until("备份进程完成恢复与重放", || {
            let (_, page) = admin.get("/backup")?;
            Ok((page.contains(r#"<td class="green" data-restore-state="ok">"#) && restore_reconciliation(&page).is_some()).then_some(page))
        })?;
        let (expected, imported, missing) = restore_reconciliation(&page).unwrap_or((-1, -1, -1));
        println!("  重放对账：应补回 {expected}、新导入 {imported}、未补回 {missing}");
        check(expected == 2 && imported == 2 && missing == 0, "重放对账：应补回 2、新导入 2、未补回 0")?;
        check(page.contains("pre-restore"), "恢复前自动备份了当前状态（清单里有「恢复前自动备份」）")?;
        let (_, records) = admin.get("/records")?;
        check(records.contains(&before) && records.contains(&after_1) && records.contains(&after_2), "恢复后备份点前的记录在、备份点后的两条经重放补回")?;
        println!("演练④ 恢复后冒烟");
        run_scenario(&run)?;
        check_roles(&run)?;
        check_gate(&run)?;
        println!("演练⑤ 干净环境：命令行恢复同一备份点");
        let backup_dir = stack.root.join("backup");
        let (clean_stack, clean_run) = start_local(binary, true, keep, Some((&stack.root.join("clean"), &backup_dir, &backup_id)))?;
        let mut clean_admin = clean_run.admin_browser()?;
        check(clean_admin.login("it_admin", AUTHELIA_DEMO_PASSWORD)?, "干净环境恢复后管理员可登录（身份映射随备份恢复）")?;
        let (_, records) = clean_admin.get("/records")?;
        // 归档的摆渡包随到随抄到备份目录（#87 ⑤），新机器取得回来重放，备份点之后的点检记录也不丢
        check(records.contains(&before), "干净环境恢复后备份点前的记录在")?;
        check(records.contains(&after_1) && records.contains(&after_2), "干净环境恢复后备份点之后的两条也从备份目录里的归档包补回")?;
        run_scenario(&clean_run)?;
        check_roles(&clean_run)?;
        check_gate(&clean_run)?;
        println!("演练⑥ 采集端库：命令行备份、校验、恢复（#58）");
        let clean_root = clean_stack.root.clone();
        let mut env = local_env(&clean_root, 0, 0, None, &backup_dir);
        env.push(("COLLECTOR_BACKUP_DIR", clean_root.join("collector-backup").display().to_string()));
        let collector_backup = |name: &str, args: &[&str]| run_logged(binary, &clean_root, &env, None, name, &[&["collector", "backup"], args].concat());
        let (ok, log) = collector_backup("collector-backup-run", &["run"])?;
        let id = log.split("采集端库已备份：").nth(1).and_then(|rest| rest.split('（').next()).map(str::to_string).filter(|_| ok);
        let id = id.ok_or_else(|| anyhow!("采集端库备份失败：{log}"))?;
        let (ok, log) = collector_backup("collector-backup-verify", &["verify", &id])?;
        check(ok && log.contains("校验通过"), &format!("采集端网页与后台开着时备份 {id}，校验通过"))?;
        let (ok, log) = collector_backup("collector-backup-restore-refused", &["restore", &id, "--yes"])?;
        check(!ok && !log.contains("采集端库已恢复到备份"), "采集端还在跑时拒绝恢复，库不动（#87）")?;
        drop(clean_stack);
        let (mut ok, mut log) = collector_backup("collector-backup-restore", &["restore", &id, "--yes"])?;
        if !ok {
            // 停下来那一刻刚好还有点检没封包：应当拒绝并说明，确认不要了才恢复
            check(log.contains("没有封包送走"), "还有没送走的点检时拒绝恢复并说明")?;
            (ok, log) = collector_backup("collector-backup-restore-discard", &["restore", &id, "--yes", "--discard-unsent"])?;
        }
        check(ok && log.contains("采集端库已恢复到备份"), "停了采集端之后恢复成功")?;
        Ok(())
    })();
    if result.is_err() {
        dump_logs(&stack);
    }
    result
}

fn dump_logs(stack: &LocalStack) {
    for (name, _) in &stack.children {
        let log = std::fs::read_to_string(stack.root.join(format!("{name}.log"))).unwrap_or_default();
        let tail: Vec<&str> = log.lines().rev().take(25).collect();
        eprintln!("---- {name}.log（末 25 行）----");
        for line in tail.iter().rev() {
            eprintln!("{line}");
        }
    }
}
