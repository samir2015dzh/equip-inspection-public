//! 采集端自检（工单 #65，梳理清单第 10 条）：网页服务挂了，后台进程的心跳照发、水位线照走，内网看着一切正常，
//! 操作者却扫码打不开页面，没填成的班次还会被判漏检。所以后台进程每半分钟访问一次本机网页的 /healthz，结果随心跳带进内网。
//!
//! 单独一个线程查：网页卡住时一次要等几秒，不能拖慢心跳和封包。

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 多久查一次。
const CHECK_EVERY: Duration = Duration::from_secs(30);
/// 一次最多等多久（连接、读各算）。
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);
/// 连着几次不行才算挂了：重启、一时人多不算。
const FAILURES_NEEDED: u32 = 3;

/// 最近的网页自检结论：None = 还没查过或没开；空串 = 正常；其余 = 打不开的原因。
#[derive(Clone, Default)]
pub struct WebHealth(Arc<Mutex<Option<String>>>);

impl WebHealth {
    /// 现在的结论。
    pub fn current(&self) -> Option<String> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    fn set(&self, problem: String) {
        *self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(problem);
    }
}

/// 自检地址：COLLECTOR_HEALTH_URL；没设时按 COLLECTOR_BIND 的端口访问本机；设成 off 不查（网页与后台不在一台机器、又访问不到时用）。
pub fn health_url(bind: &str) -> Option<String> {
    match std::env::var("COLLECTOR_HEALTH_URL").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
        Some(url) if url.eq_ignore_ascii_case("off") => None,
        Some(url) => Some(url),
        None => bind.rsplit_once(':').map(|(_, port)| format!("http://127.0.0.1:{port}/healthz")),
    }
}

/// 查一次：正常返回 Ok，不正常返回给人看的原因。只支持 http（查的是本机服务本身，不经外面的反向代理）。
pub fn check(url: &str) -> Result<(), String> {
    let rest = url.strip_prefix("http://").ok_or("自检地址只支持 http://")?;
    let (host, path) = rest.find('/').map_or((rest, "/"), |at| (&rest[..at], &rest[at..]));
    let address = host.to_socket_addrs().ok().and_then(|mut found| found.next()).ok_or_else(|| format!("自检地址 {host} 解析不了"))?;
    let failed = |_: std::io::Error| "网页服务没有响应".to_string();
    let mut stream = TcpStream::connect_timeout(&address, CHECK_TIMEOUT).map_err(|_| "网页服务连不上，可能没在运行".to_string())?;
    stream.set_read_timeout(Some(CHECK_TIMEOUT)).map_err(failed)?;
    stream.set_write_timeout(Some(CHECK_TIMEOUT)).map_err(failed)?;
    write!(stream, "GET {path} HTTP/1.0\r\nHost: {host}\r\nConnection: close\r\n\r\n").map_err(failed)?;
    let mut answer = Vec::new();
    stream.take(4096).read_to_end(&mut answer).map_err(failed)?;
    let answer = String::from_utf8_lossy(&answer);
    if answer.split_whitespace().nth(1) == Some("200") {
        return Ok(());
    }
    let reason: String = answer.split_once("\r\n\r\n").map_or("", |(_, body)| body).trim().chars().take(100).collect();
    Err(if reason.is_empty() { "网页服务应答不正常".into() } else { format!("网页服务自检不过：{reason}") })
}

/// 起自检线程（随进程结束）。没有地址时不起，结论一直是「没查过」。
pub fn spawn(url: Option<String>) -> WebHealth {
    let health = WebHealth::default();
    if let Some(url) = url {
        let shared = health.clone();
        std::thread::spawn(move || {
            let mut failures = 0;
            loop {
                match check(&url) {
                    Ok(()) => {
                        failures = 0;
                        shared.set(String::new());
                    }
                    Err(problem) => {
                        failures += 1;
                        if failures >= FAILURES_NEEDED {
                            if failures == FAILURES_NEEDED {
                                tracing::error!("[采集端自检] {problem}（{url}）");
                            }
                            shared.set(problem);
                        }
                    }
                }
                // 头几次查得密一点，尽快有结论
                std::thread::sleep(if failures > 0 && failures < FAILURES_NEEDED { Duration::from_secs(5) } else { CHECK_EVERY });
            }
        });
    }
    health
}
