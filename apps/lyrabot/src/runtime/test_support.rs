//! 运行时测试共用：本地假模型服务与指向它的最小运行时（只在测试中编译）。

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};

/// 极简本地模型服务：`status` 为 200 时把 `reply` 作为一次流式回复的正文返回，否则回固定 JSON 错误；记录收到的请求体。
pub(crate) struct FakeLlm {
    pub base: String,
    pub status: AtomicU16,
    pub reply: Mutex<String>,
    pub bodies: Mutex<Vec<String>>,
}

impl FakeLlm {
    pub fn start(status: u16) -> Arc<Self> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let llm = Arc::new(Self {
            base: format!("http://{}", listener.local_addr().unwrap()),
            status: AtomicU16::new(status),
            reply: Mutex::new(String::new()),
            bodies: Mutex::new(Vec::new()),
        });
        let me = llm.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream);
                let mut len = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; len];
                let _ = reader.read_exact(&mut body);
                me.bodies.lock().unwrap().push(String::from_utf8_lossy(&body).into_owned());
                let code = me.status.load(Ordering::SeqCst);
                let (kind, payload) = match code {
                    200 => {
                        let delta = serde_json::json!({"choices": [{"index": 0, "delta": {"content": *me.reply.lock().unwrap()}}]});
                        let done = r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;
                        ("text/event-stream", format!("data: {delta}\n\ndata: {done}\n\ndata: [DONE]\n\n"))
                    }
                    429 => ("application/json", r#"{"error":{"type":"exceeded_current_quota_error","message":"You've reached your 5-hour usage limit."}}"#.to_owned()),
                    _ => ("application/json", r#"{"error":{"message":"bad request"}}"#.to_owned()),
                };
                let resp = format!("HTTP/1.1 {code} X\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}", payload.len());
                let _ = reader.get_mut().write_all(resp.as_bytes());
            }
        });
        llm
    }

    pub fn set_reply(&self, text: &str) {
        self.status.store(200, Ordering::SeqCst);
        *self.reply.lock().unwrap() = text.to_owned();
    }
}

/// 指向 `base` 的最小运行时，返回运行时与其数据目录（测试结束后由调用方删除）。
pub(crate) async fn test_runtime(base: &str, tag: &str) -> (Arc<crate::runtime::Runtime>, PathBuf) {
    let prefix = format!("lyrabot-rt-{tag}-");
    let dir = std::env::temp_dir().join(format!("{prefix}{}", std::process::id()));
    // Windows 上运行时还开着数据库，测试结尾删不掉自己的目录；这里清掉之前几次运行留下的（那些进程已退出、文件已释放）
    for e in std::fs::read_dir(std::env::temp_dir()).into_iter().flatten().flatten() {
        let rest = e.file_name().to_string_lossy().strip_prefix(&prefix).map(str::to_owned);
        if rest.is_some_and(|pid| pid.bytes().all(|b| b.is_ascii_digit())) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
    std::fs::create_dir_all(&dir).unwrap();
    let key = dir.join("k.key");
    std::fs::write(&key, "test-key").unwrap();
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/persona");
    let slash = |p: &Path| p.display().to_string().replace('\\', "/");
    let toml = format!(
        r#"
[paths]
data_dir = '{}'
[llm]
default_provider = "p"
[llm.providers.p]
base_url = "{base}"
key_file = '{}'
transport = "chat_completions"
[llm.providers.p.models.m]
context_length = 8192
video = true
[llm.providers.p.models.v]
context_length = 8192
video = true
[llm.providers.p.models."kimi-for-coding"]
context_length = 8192
[llm.providers.p.models.big]
context_length = 1048576
[persona]
provider = "p"
model = "m"
effort = "low"
assets_dir = '{}'
[persona.keepalive]
interval_minutes = 1
max_count = 9
[tools]
video_model = "v"
[orchestra]
provider = "p"
default_model = "m"
default_effort = "low"
worker_prompt = '{}'
"#,
        slash(&dir),
        slash(&key),
        slash(&assets),
        slash(&assets.join("../agents/worker.md")),
    );
    let cfg_path = dir.join("lyrabot.toml");
    std::fs::write(&cfg_path, toml).unwrap();
    let rt = Arc::new(crate::runtime::Runtime::open(lyrabot_config::ConfigHandle::open(&cfg_path).unwrap()).await.unwrap());
    (rt, dir)
}
