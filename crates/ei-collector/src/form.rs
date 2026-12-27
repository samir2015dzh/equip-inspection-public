//! 表单与上传解析（采集端网页层）：把 multipart（带照片）或普通 urlencoded 表单统一读成「字段 + 文件」。
//!
//! 在双端架构里的位置：采集端网页请求的入口检查。上传大小上限在这里把关（#9 第 1 条）：
//! 单张照片超过上限的不收、记下来由页面当场提示；整个表单超过上限由框架层的请求体上限拦下（413，页面给明确说明）。
//!
//! 文字字段在这里统一去掉看不见的控制字符（工单 #77①，见 [`strip_control_characters`]）：
//! 采集端的 SQLite 和摆渡包的 JSON 都存得下 NUL（0x00），主系统的 PostgreSQL 文本列不收；放进来一条，
//! 主系统那边同包的记录都会受牵连。签字人、备注、实测值、改单原因、免检与补充上报的文字都走这一个入口。

use axum::extract::{FromRequest, Multipart, Request};
use axum::http::header::CONTENT_TYPE;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};

/// 不算「填写内容」的字段（#62①）：表单打开编号、页面提交编号、「确认按修改处理」勾选。
const TRANSIENT_FIELDS: [&str; 3] = ["open_id", "submit_id", "confirm_modify"];

/// 数值项「结论是系统自动判的」标记字段的名字前缀（工单 #79②，字段名 = 前缀 + 点检项编号，值为 1 表示是）。
/// 它记的是「结论由谁选的」这个页面状态，不是填写内容：不进内容摘要（#62①）——
/// 操作者只是点了一下已经选中的结论（标记由 1 变空）再重发，不该被当成「改过内容」。
pub const AUTO_JUDGED_FIELD_PREFIX: &str = "auto_judged_";

const BYTES_PER_MB: f64 = 1024.0 * 1024.0;

/// 上传大小上限（可用环境变量配置）。
#[derive(Debug, Clone, Copy)]
pub struct UploadLimits {
    /// 单张照片上限：手机原图一般 3–10 MB，默认 15 MB（COLLECTOR_MAX_PHOTO_MB）
    pub max_photo_bytes: usize,
    /// 单次提交总大小上限：铭牌照 + 若干故障照，默认 60 MB（COLLECTOR_MAX_FORM_MB）
    pub max_form_bytes: usize,
}

fn megabytes_from_env(name: &str, default_mb: f64) -> usize {
    let value = std::env::var(name).ok().and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(default_mb);
    (value * BYTES_PER_MB) as usize
}

impl UploadLimits {
    /// 从环境变量读。
    pub fn from_env() -> UploadLimits {
        UploadLimits {
            max_photo_bytes: megabytes_from_env("COLLECTOR_MAX_PHOTO_MB", 15.0),
            max_form_bytes: megabytes_from_env("COLLECTOR_MAX_FORM_MB", 60.0),
        }
    }

    /// 单张上限的 MB 数（提示文字用）。
    pub fn photo_mb(&self) -> String {
        format!("{:.0}", self.max_photo_bytes as f64 / BYTES_PER_MB)
    }

    /// 整表上限的 MB 数（提示文字用）。
    pub fn form_mb(&self) -> String {
        format!("{:.0}", self.max_form_bytes as f64 / BYTES_PER_MB)
    }
}

/// 读出来的表单。
#[derive(Debug, Default, Clone)]
pub struct FormData {
    /// 文本字段（同名字段取第一个）
    pub fields: HashMap<String, String>,
    /// 上传的文件（字段名 → 字节）；没选文件的空字段不收
    pub files: HashMap<String, Vec<u8>>,
    /// 超过单张上限被拒收的文件字段名
    pub oversize: Vec<String>,
    /// 内容不是图片、没有收的文件字段名（见 [`looks_like_photo`]）
    pub not_photo: Vec<String>,
}

/// 文件头是不是图片。直拍没成时页面会交来 4 个字节的 "null"，那不是照片，当铭牌照收下就等于没拍（业务规格 第 5 条要拍）。
/// 只挡明显不是图片的：主系统解不开的格式（HEIC、BMP、TIFF 一类）照收，事后标「格式待人工核查」（业务规格 第 2 条：自动校验不拦提交）。
fn looks_like_photo(data: &[u8]) -> bool {
    const HEADS: [&[u8]; 7] = [b"\xff\xd8\xff", b"\x89PNG\r\n\x1a\n", b"RIFF", b"GIF8", b"BM", b"II*\0", b"MM\0*"];
    HEADS.iter().any(|head| data.starts_with(head)) || data.get(4..8) == Some(b"ftyp")
}

/// 去掉文字里的控制字符（工单 #77①）：NUL 等 C0/C1 控制字符与 DEL 一律丢弃，只留换行与制表符。
/// 这些字符手机键盘打不出来，只会来自异常的客户端或粘贴；丢弃而不是拒收，免得操作者对着看不见的字符反复重填。
pub fn strip_control_characters(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect()
}

impl FormData {
    /// 取文本字段（去首尾空白），按字符数截断（防超长输入撑库）。
    pub fn text(&self, name: &str, max_chars: usize) -> String {
        self.fields.get(name).map(|v| v.trim().chars().take(max_chars).collect()).unwrap_or_default()
    }

    /// 勾选框是否勾上（值为 1）。
    pub fn checked(&self, name: &str) -> bool {
        self.fields.get(name).is_some_and(|v| v.trim() == "1")
    }

    /// 取一个非空文件的引用。
    pub fn file(&self, name: &str) -> Option<&Vec<u8>> {
        self.files.get(name).filter(|data| !data.is_empty())
    }

    /// 填写内容的摘要（#62①）：同一提交编号再次到达时，用它分清「原样重发」与「改过内容再发」。
    /// 覆盖全部文字字段与照片字节；[`TRANSIENT_FIELDS`] 里那几个每次打开、每次发送都可能变的不算内容，
    /// 「结论是系统自动判的」标记（[`AUTO_JUDGED_FIELD_PREFIX`]，工单 #79②）也不算。
    /// 要在 [`Self::take_file`] 移走照片之前算。
    pub fn content_digest(&self) -> String {
        let mut hasher = Sha256::new();
        // 每段都先写长度再写内容，相邻字段不会拼出同样的字节串
        let mut put = |data: &[u8]| {
            hasher.update((data.len() as u64).to_le_bytes());
            hasher.update(data);
        };
        let texts: BTreeMap<&String, &String> = self
            .fields
            .iter()
            .filter(|(name, _)| !TRANSIENT_FIELDS.contains(&name.as_str()) && !name.starts_with(AUTO_JUDGED_FIELD_PREFIX))
            .collect();
        for (name, value) in texts {
            put(name.as_bytes());
            put(value.trim().as_bytes());
        }
        put(b"files");
        let files: BTreeMap<&String, &Vec<u8>> = self.files.iter().filter(|(_, data)| !data.is_empty()).collect();
        for (name, data) in files {
            put(name.as_bytes());
            put(data);
        }
        hex::encode(hasher.finalize())
    }

    /// 有文件不是照片时给操作者看的话。
    pub fn not_photo_problem(&self) -> Option<String> {
        let name = self.not_photo.first()?;
        let which = if name.starts_with("plate") { "铭牌照" } else { "故障照" };
        Some(format!("{which}不是照片（可能是没拍成），内容没有提交。请重新拍一张再提交。"))
    }

    /// 移出一个非空文件（#26 问题②：直接转移所有权，去掉把照片整块 clone 一份的多余拷贝）。
    pub fn take_file(&mut self, name: &str) -> Option<Vec<u8>> {
        self.files.remove(name).filter(|data| !data.is_empty())
    }
}

/// 单个文本字段的字节上限（64 KB；表单里最长的滑块轨迹上限 20000 字符，其余文本 300 字以内，防攻击者用超大文本字段撑爆内存，#26 问题②）。
const MAX_TEXT_FIELD_BYTES: usize = 64 * 1024;
/// 整表请求体在照片总量之外给表单文字与 multipart 分隔符预留的余量（1 MB）。
pub const MULTIPART_OVERHEAD_BYTES: usize = 1024 * 1024;

/// 表单读取失败的原因。
#[derive(Debug)]
pub enum FormError {
    /// 整个表单超过上限（或上传中断）
    TooLarge,
    /// 格式不对
    Malformed(String),
}

/// 一次带照片提交的接收进展（工单 #65 第 7 条）：读请求体的循环每收到一块就记一笔，超时中间件据此判断「还在传」还是「断了」。
#[derive(Clone, Debug)]
pub struct UploadProgress(std::sync::Arc<std::sync::Mutex<ProgressState>>);

#[derive(Debug)]
struct ProgressState {
    started: std::time::Instant,
    last: std::time::Instant,
    bytes: usize,
    received: bool,
}

impl UploadProgress {
    /// 从现在开始计。
    pub fn start() -> UploadProgress {
        let now = std::time::Instant::now();
        UploadProgress(std::sync::Arc::new(std::sync::Mutex::new(ProgressState { started: now, last: now, bytes: 0, received: false })))
    }

    fn with<T>(&self, use_state: impl FnOnce(&mut ProgressState) -> T) -> T {
        use_state(&mut self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    fn add(&self, bytes: usize) {
        self.with(|state| {
            state.last = std::time::Instant::now();
            state.bytes = state.bytes.saturating_add(bytes);
        });
    }

    fn finish(&self) {
        self.with(|state| {
            state.last = std::time::Instant::now();
            state.received = true;
        });
    }

    /// 该不该停：该停时返回给操作者看的话。
    pub fn verdict(
        &self,
        idle: std::time::Duration,
        longest: std::time::Duration,
        handling: std::time::Duration,
        min_bytes_per_second: f64,
    ) -> Option<&'static str> {
        self.with(|state| {
            let (total, quiet) = (state.started.elapsed(), state.last.elapsed());
            if state.received {
                return (quiet >= handling).then_some("服务器处理超时，内容没有提交成功。照片和填写内容仍在本页，请点「重试提交」。");
            }
            if quiet >= idle {
                return Some("网络断了，照片没有传完，内容没有提交成功。请检查网络后点「重试提交」。");
            }
            let crawling = total >= std::time::Duration::from_secs(60) && (state.bytes as f64) < min_bytes_per_second * total.as_secs_f64();
            (crawling || total >= longest).then_some("网络太慢，照片没有传完，内容没有提交成功。请换个信号好的地方，再点「重试提交」。")
        })
    }
}

/// 读小表单请求体（不带照片的路由：滑块校验、免检申报、运维重试等，#26 问题②）：
/// 严格按 `max_bytes` 限制整表与单字段大小，不额外叠加 1 MB 照片余量。
pub async fn read_small_form(request: Request, max_bytes: usize) -> Result<FormData, FormError> {
    read_form_inner(request, 0, max_bytes, max_bytes).await
}

/// 读请求体：multipart 逐块流式读（照片一超过单张上限立刻停止缓存并记下，文本字段限制在 64 KB 内，
/// 总量超过整表上限立刻返回 TooLarge，去掉多余整块拷贝，#26 问题②）；否则按 urlencoded 读。
pub async fn read_form(request: Request, limits: UploadLimits) -> Result<FormData, FormError> {
    let total_limit = limits.max_form_bytes.saturating_add(MULTIPART_OVERHEAD_BYTES);
    read_form_inner(request, limits.max_photo_bytes, MAX_TEXT_FIELD_BYTES, total_limit).await
}

/// 判断 MultipartError 是否因超出请求体大小上限引起（#33 第 3 条）：
/// 优先看 HTTP 状态码（413）并沿标准 `Error::source()` 链查找 axum/http-body 长度上限错误，不再只依赖脆弱的错误文本子串。
fn is_multipart_too_large(error: &axum::extract::multipart::MultipartError) -> bool {
    if error.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
        return true;
    }
    let mut current: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(error);
    while let Some(src) = current {
        // http_body_util::LengthLimitError 位于依赖树中，不直接依赖其 crate 时通过类型无关的调试/展示与状态双保险兜底
        let text = src.to_string();
        if text.eq_ignore_ascii_case("length limit exceeded") {
            return true;
        }
        current = src.source();
    }
    false
}

async fn read_form_inner(
    request: Request,
    max_photo_bytes: usize,
    max_text_bytes: usize,
    total_limit: usize,
) -> Result<FormData, FormError> {
    let progress = request.extensions().get::<UploadProgress>().cloned();
    let outcome = read_form_body(request, max_photo_bytes, max_text_bytes, total_limit, progress.as_ref()).await;
    if let Some(progress) = &progress {
        progress.finish();
    }
    outcome
}

async fn read_form_body(
    request: Request,
    max_photo_bytes: usize,
    max_text_bytes: usize,
    total_limit: usize,
    progress: Option<&UploadProgress>,
) -> Result<FormData, FormError> {
    // 预检 Content-Length：声明值已超上限时直接判 TooLarge，无需依赖下游框架报错文本（#33 第 3 条）
    if let Some(declared) = request
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        if declared > total_limit {
            return Err(FormError::TooLarge);
        }
    }
    let is_multipart = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("multipart/form-data"));
    let mut form = FormData::default();
    if is_multipart {
        let mut total_bytes: usize = 0;
        let mut multipart = Multipart::from_request(request, &()).await.map_err(|e| FormError::Malformed(e.to_string()))?;
        loop {
            let mut field = match multipart.next_field().await {
                Ok(Some(field)) => field,
                Ok(None) => break,
                Err(error) => {
                    return Err(if is_multipart_too_large(&error) {
                        FormError::TooLarge
                    } else {
                        FormError::Malformed(error.to_string())
                    });
                }
            };
            let name = field.name().unwrap_or_default().to_string();
            let is_file = field.file_name().is_some();
            let field_limit = if is_file { max_photo_bytes } else { max_text_bytes };
            let mut buffer: Vec<u8> = Vec::new();
            let mut oversize = false;
            loop {
                match field.chunk().await {
                    Ok(Some(chunk)) => {
                        if let Some(progress) = progress {
                            progress.add(chunk.len());
                        }
                        total_bytes = total_bytes.saturating_add(chunk.len());
                        if total_bytes > total_limit {
                            return Err(FormError::TooLarge);
                        }
                        if oversize {
                            // 已判超单张上限：不再往内存塞，继续排空本字段（若整表也超限由上面的 total_bytes 立刻截停）
                            continue;
                        }
                        if buffer.len().saturating_add(chunk.len()) > field_limit {
                            if is_file && max_photo_bytes > 0 {
                                buffer = Vec::new();
                                oversize = true;
                                continue;
                            }
                            return Err(FormError::TooLarge);
                        }
                        buffer.extend_from_slice(&chunk);
                    }
                    Ok(None) => break,
                    Err(error) => {
                        return Err(if is_multipart_too_large(&error) {
                            FormError::TooLarge
                        } else {
                            FormError::Malformed(error.to_string())
                        });
                    }
                }
            }
            if is_file {
                if oversize {
                    form.oversize.push(name);
                    continue;
                }
                if buffer.is_empty() {
                    continue;
                }
                if !looks_like_photo(&buffer) {
                    form.not_photo.push(name);
                    continue;
                }
                form.files.insert(name, buffer);
            } else {
                form.fields.entry(name).or_insert_with(|| strip_control_characters(&String::from_utf8_lossy(&buffer)));
            }
        }
    } else {
        let axum::Form(pairs): axum::Form<Vec<(String, String)>> =
            axum::Form::from_request(request, &()).await.map_err(|e| {
                if e.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
                    FormError::TooLarge
                } else {
                    FormError::Malformed(e.to_string())
                }
            })?;
        for (name, value) in pairs {
            form.fields.entry(name).or_insert_with(|| strip_control_characters(&value));
        }
    }
    Ok(form)
}
