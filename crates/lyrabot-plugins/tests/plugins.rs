//! 插件集成测试：wiremock 模拟各提供方。
use base64::Engine;
use lyrabot_agent::{Tool, ToolCtx};
use lyrabot_config::ConfigHandle;
use lyrabot_plugins::{GrokFetch, GrokSearch, Host, ImageGenerate, Speak, WebSearch};
use serde_json::json;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{body_partial_json, body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn ctx() -> ToolCtx {
    ToolCtx { session: 1, call_id: "c".into(), cancel: CancellationToken::new() }
}

fn png(w: u32, h: u32) -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    v.extend(w.to_be_bytes());
    v.extend(h.to_be_bytes());
    v.extend([8, 6, 0, 0, 0]);
    v
}

fn wav() -> Vec<u8> {
    let data = vec![0u8; 64];
    let mut v = b"RIFF".to_vec();
    v.extend(((36 + data.len()) as u32).to_le_bytes());
    v.extend(b"WAVEfmt ");
    v.extend(16u32.to_le_bytes());
    v.extend([1, 0, 1, 0]);
    v.extend(16000u32.to_le_bytes());
    v.extend(32000u32.to_le_bytes());
    v.extend([2, 0, 16, 0]);
    v.extend(b"data");
    v.extend((data.len() as u32).to_le_bytes());
    v.extend(data);
    v
}

struct TempDir(std::path::PathBuf);

impl std::ops::Deref for TempDir {
    type Target = std::path::Path;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn host(base: &str) -> (Host, TempDir) {
    let dir = std::env::temp_dir().join(format!("lyrabot-plugins-{}-{}", std::process::id(), next_dir_id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("k.txt"), "k").unwrap();
    std::fs::write(dir.join("img.key"), "imgkey\n").unwrap();
    std::fs::write(dir.join("yb.txt"), "ybkey\nhttps://ignored.example/SearchPro\n").unwrap();
    let cfg = format!(
        r#"
[llm]
default_provider = "p"
[llm.providers.p]
base_url = "http://x"
key_file = "k.txt"
transport = "chat_completions"
[llm.providers.p.models.m]
context_length = 1000
[llm.providers.p.models.kimi-for-coding]
context_length = 1000
[persona]
model = "m"
effort = "low"
assets_dir = "persona"
[orchestra]
default_model = "m"
worker_prompt = "w.md"
[tools]
media_dir = "media"
[plugins.image]
active = "mock"
[plugins.image.providers.mock]
kind = "openai_images"
base_url = "{base}/v1"
key_file = "img.key"
model = "gpt-image-2.5-flare"
[plugins.tts]
active = "ws"
[plugins.tts.providers.ws]
kind = "gptsovits_http"
base_url = "{base}"
[plugins.search]
active = "yb"
[plugins.search.providers.yb]
kind = "tencent_wsa"
url = "{base}/SearchPro"
key_file = "yb.txt"
[plugins.grok]
active = "g"
[plugins.grok.providers.g]
kind = "openai_chat"
url = "{base}/v1/"
key_file = "k.txt"
model = "grok-chat-fast"
"#
    );
    std::fs::write(dir.join("lyrabot.toml"), cfg).unwrap();
    (Host::new(Arc::new(ConfigHandle::open(dir.join("lyrabot.toml")).unwrap())), TempDir(dir))
}

/// 每个测试独占一个临时目录：按时间取名在并行测试中会撞名（Windows 时钟精度约 100 ns），一个测试结束时会删掉别人的目录。
fn next_dir_id() -> usize {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// 前置 CDN 只等 15 秒响应头：grok 请求必须流式，内容由 SSE 增量拼接。
#[tokio::test]
async fn grok_search_streams_and_assembles_results() {
    let s = MockServer::start().await;
    let delta = |t: &str| format!("data: {}\n\n", json!({"choices": [{"index": 0, "delta": {"content": t}, "finish_reason": null}]}));
    let body = [
        delta("[{\"title\":\"Rust 1.90\",\"url\":\"https://blog.rust-lang.org/a\","),
        delta("\"description\":\"2025-09-18 发布\"}]"),
        format!("data: {}\n\n", json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer k"))
        .and(body_partial_json(json!({"model": "grok-chat-fast", "stream": true})))
        .respond_with(ResponseTemplate::new(200).insert_header("content-type", "text/event-stream").set_body_string(body))
        .expect(1)
        .mount(&s)
        .await;
    let (h, _dir) = host(&s.uri());
    let out = GrokSearch::new(h).call(ctx(), json!({"query": "Rust 1.90 发布日期"})).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(out.text, "1. Rust 1.90\nhttps://blog.rust-lang.org/a\n2025-09-18 发布");
}

/// 输出达到长度上限（finish_reason = "length"）时如实注明可能不完整。
#[tokio::test]
async fn grok_fetch_marks_truncated_output() {
    let s = MockServer::start().await;
    let body = [
        format!("data: {}\n\n", json!({"choices": [{"index": 0, "delta": {"content": "# 标题\n正文前半"}, "finish_reason": null}]})),
        format!("data: {}\n\n", json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "length"}]})),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).insert_header("content-type", "text/event-stream").set_body_string(body))
        .mount(&s)
        .await;
    let (h, _dir) = host(&s.uri());
    let out = GrokFetch::new(h).call(ctx(), json!({"url": "https://example.com/a"})).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.starts_with("# 标题\n正文前半") && out.text.contains("可能不完整"), "{}", out.text);
}

#[tokio::test]
async fn image_generate_saves_and_checks_ratio() {
    let s = MockServer::start().await;
    let b64 = base64::engine::general_purpose::STANDARD.encode(png(1024, 1024));
    Mock::given(method("POST"))
        .and(path("/v1/images/generations"))
        .and(header("authorization", "Bearer imgkey"))
        .and(body_partial_json(json!({"model": "gpt-image-2.5-flare", "size": "1536x1024", "quality": "medium"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"b64_json": b64}]})))
        .mount(&s)
        .await;
    let (h, dir) = host(&s.uri());
    let out = ImageGenerate::new(h).call(ctx(), json!({"prompt": "海边", "aspect_ratio": "landscape"})).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(out.media.len(), 1);
    assert!(out.media[0].starts_with(dir.join("media")) && out.media[0].extension().unwrap() == "png");
    assert!(out.text.contains("比例不符"), "1024x1024 与横图不符应提示：{}", out.text);
}

#[tokio::test]
async fn image_error_in_200_is_failure() {
    let s = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"error": {"message": "image_model_unavailable"}})))
        .mount(&s)
        .await;
    let (h, _d) = host(&s.uri());
    let out = ImageGenerate::new(h).call(ctx(), json!({"prompt": "x"})).await;
    assert!(out.is_error && out.text.contains("image_model_unavailable"), "{}", out.text);
}

#[tokio::test]
async fn speak_sends_clean_text_with_scene() {
    // 表情会让工作站合成失败、Markdown 会被读出来；不选语气时固定用 soft，不交给工作站按关键词猜
    let s = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/tts"))
        .and(body_partial_json(json!({"text": "早安呀，今天也要加油", "media_type": "wav", "scene": "soft"})))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wav()))
        .expect(1)
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/tts"))
        .and(body_partial_json(json!({"text": "抱歉让你久等了", "scene": "apology"})))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wav()))
        .expect(1)
        .mount(&s)
        .await;
    let (h, _d) = host(&s.uri());
    let sp = Speak::new(h.clone());
    let out = sp.call(ctx(), json!({"text": "**早安呀**，今天也要加油 😊✨"})).await;
    assert!(!out.is_error && out.media[0].extension().unwrap() == "wav", "{}", out.text);
    let out = sp.call(ctx(), json!({"text": "抱歉让你久等了", "scene": "apology"})).await;
    assert!(!out.is_error, "{}", out.text);

    // 未知语气与只剩符号的文本在本地拒绝，不发请求（上面两个 mock 的 expect(1) 兜底）
    let out = sp.call(ctx(), json!({"text": "你好", "scene": "温柔"})).await;
    assert!(out.is_error && out.text.contains("可选"), "{}", out.text);
    let out = sp.call(ctx(), json!({"text": "😊 **"})).await;
    assert!(out.is_error && out.text.contains("没有可以念出来的文字"), "{}", out.text);
    // 超出单次上限的长文案本地拒绝并提示拆分：合成出的 WAV 会超过 QQ 9 MB 上传上限
    let out = sp.call(ctx(), json!({"text": "念".repeat(601)})).await;
    assert!(out.is_error && out.text.contains("拆开"), "{}", out.text);
}

#[tokio::test]
async fn speak_rejects_truncated_wav() {
    let bad = MockServer::start().await;
    let mut cut = wav();
    cut.truncate(60);
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_body_bytes(cut)).mount(&bad).await;
    let (h2, _d2) = host(&bad.uri());
    let out = Speak::new(h2).call(ctx(), json!({"text": "早安"})).await;
    assert!(out.is_error && out.text.contains("截断"), "{}", out.text);
}

#[tokio::test]
async fn yuanbao_search_uses_first_line_key() {
    let s = MockServer::start().await;
    let page = json!({"title": "标题", "url": "https://a.b", "site": "站点", "date": "2026/11/01 10:00:00", "passage": "摘要"}).to_string();
    Mock::given(method("POST"))
        .and(path("/SearchPro"))
        .and(header("authorization", "Bearer ybkey"))
        .and(body_partial_json(json!({"Query": "测试", "Cnt": 10, "Site": "a.b"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"Response": {"Pages": [page], "RequestId": "r"}})))
        .mount(&s)
        .await;
    let (h, _d) = host(&s.uri());
    let out = WebSearch::new(h.clone()).call(ctx(), json!({"query": "测试", "site": "a.b"})).await;
    assert_eq!(out.text, "1. 标题（站点 · 2026-11-01）\nhttps://a.b\n摘要");

    let e = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"Response": {"Error": {"Code": "AuthFailure", "Message": "bad key"}}})))
        .mount(&e)
        .await;
    let (h3, _d3) = host(&e.uri());
    let out = WebSearch::new(h3).call(ctx(), json!({"query": "x"})).await;
    assert!(out.is_error && out.text.contains("AuthFailure"));
}

/// 无 focus 读整页时提示长度上限：超出 12000 字的部分会被截掉，提前告知免得白生成。
#[tokio::test]
async fn grok_fetch_asks_to_stay_within_limit() {
    let s = MockServer::start().await;
    let body = [
        format!("data: {}\n\n", json!({"choices": [{"index": 0, "delta": {"content": "正文"}, "finish_reason": "stop"}]})),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("12000 字以内"))
        .respond_with(ResponseTemplate::new(200).insert_header("content-type", "text/event-stream").set_body_string(body))
        .expect(1)
        .mount(&s)
        .await;
    let (h, _dir) = host(&s.uri());
    let out = GrokFetch::new(h).call(ctx(), json!({"url": "https://example.com/a"})).await;
    assert!(!out.is_error, "{}", out.text);
}

/// 生成接口 5xx/429 自动重试一次；4xx 不重试。
#[tokio::test]
async fn image_retries_once_on_5xx_and_429() {
    let s = MockServer::start().await;
    let b64 = base64::engine::general_purpose::STANDARD.encode(png(1024, 1024));
    Mock::given(method("POST"))
        .and(path("/v1/images/generations"))
        .respond_with(ResponseTemplate::new(503).set_body_string("busy"))
        .up_to_n_times(1)
        .expect(1)
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/images/generations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"b64_json": b64}]})))
        .expect(1)
        .mount(&s)
        .await;
    let (h, _d) = host(&s.uri());
    let out = ImageGenerate::new(h).call(ctx(), json!({"prompt": "x"})).await;
    assert!(!out.is_error && out.media.len() == 1, "{}", out.text);

    // 一直 429：只重试一次，共两次请求后报错
    let s = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(429).set_body_string("slow down")).expect(2).mount(&s).await;
    let (h, _d) = host(&s.uri());
    let out = ImageGenerate::new(h).call(ctx(), json!({"prompt": "x"})).await;
    assert!(out.is_error && out.text.contains("429"), "{}", out.text);

    // 400 不重试
    let s = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(400).set_body_string("bad prompt")).expect(1).mount(&s).await;
    let (h, _d) = host(&s.uri());
    let out = ImageGenerate::new(h).call(ctx(), json!({"prompt": "x"})).await;
    assert!(out.is_error && out.text.contains("bad prompt"), "{}", out.text);
}

/// 结果图下载：非 2xx、不是图片、超过 20 MB 都报错，不把错误页当图片发出。
#[tokio::test]
async fn image_url_result_is_checked() {
    let s = MockServer::start().await;
    let url = |p: &str| format!("{}{p}", s.uri());
    for (p, resp) in [
        ("/gone.png", ResponseTemplate::new(404).set_body_string("not found")),
        ("/page.png", ResponseTemplate::new(200).set_body_string("<html>error</html>")),
        ("/big.png", ResponseTemplate::new(200).set_body_bytes(vec![0u8; 21 * 1024 * 1024])),
        ("/ok.png", ResponseTemplate::new(200).set_body_bytes(png(1024, 1024))),
    ] {
        Mock::given(method("GET")).and(path(p)).respond_with(resp).mount(&s).await;
    }
    for (p, want) in [("/gone.png", "404"), ("/page.png", "不是可识别的图片"), ("/big.png", "20 MB")] {
        let g = MockServer::start().await;
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"url": url(p)}]}))).mount(&g).await;
        let (h, _d) = host(&g.uri());
        let out = ImageGenerate::new(h).call(ctx(), json!({"prompt": "x"})).await;
        assert!(out.is_error && out.text.contains(want), "{p}: {}", out.text);
        assert!(out.media.is_empty());
    }
    // b64 里不是图片同样拒绝
    let g = MockServer::start().await;
    let junk = base64::engine::general_purpose::STANDARD.encode(b"<html>oops</html>");
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"b64_json": junk}]}))).mount(&g).await;
    let (h2, _d2) = host(&g.uri());
    let out = ImageGenerate::new(h2).call(ctx(), json!({"prompt": "x"})).await;
    assert!(out.is_error && out.text.contains("不是可识别的图片"), "{}", out.text);
    // 正常图片照常保存
    let g = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"url": url("/ok.png")}]}))).mount(&g).await;
    let (h3, _d3) = host(&g.uri());
    let out = ImageGenerate::new(h3).call(ctx(), json!({"prompt": "x"})).await;
    assert!(!out.is_error && out.media.len() == 1, "{}", out.text);
}

/// 生成接口响应体超过 32 MB 时中止，不整块读入内存。
#[tokio::test]
async fn image_response_over_limit_is_rejected() {
    let s = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b' '; 33 * 1024 * 1024])).mount(&s).await;
    let (h, _d) = host(&s.uri());
    let out = ImageGenerate::new(h).call(ctx(), json!({"prompt": "x"})).await;
    assert!(out.is_error && out.text.contains("32 MB"), "{}", out.text);
}

/// 本地参考图只允许媒体/收件/工作目录内的文件；目录外（含 .. 绕出）拒绝且不发请求。参考图 URL 也检查状态码。
#[tokio::test]
async fn image_input_paths_are_confined() {
    let s = MockServer::start().await;
    let b64 = base64::engine::general_purpose::STANDARD.encode(png(1024, 1024));
    Mock::given(method("POST"))
        .and(path("/v1/images/edits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"b64_json": b64}]})))
        .expect(1)
        .mount(&s)
        .await;
    Mock::given(method("GET")).and(path("/ref-missing.png")).respond_with(ResponseTemplate::new(404)).mount(&s).await;
    let (h, dir) = host(&s.uri());
    std::fs::create_dir_all(dir.join("media")).unwrap();
    std::fs::write(dir.join("media/ref.png"), png(64, 64)).unwrap();
    let g = ImageGenerate::new(h);

    let outside = dir.join("k.txt");
    let sneaky = dir.join("media").join("..").join("k.txt");
    let file_url = format!("file://{}", outside.display());
    for r in [outside.display().to_string(), sneaky.display().to_string(), file_url] {
        let out = g.call(ctx(), json!({"prompt": "x", "input_images": [r]})).await;
        assert!(out.is_error && out.text.contains("拒绝读取"), "{r}: {}", out.text);
    }
    let out = g.call(ctx(), json!({"prompt": "x", "input_images": [format!("{}/ref-missing.png", s.uri())]})).await;
    assert!(out.is_error && out.text.contains("404"), "{}", out.text);

    let out = g.call(ctx(), json!({"prompt": "改成水彩", "input_images": [dir.join("media/ref.png").display().to_string()]})).await;
    assert!(!out.is_error, "{}", out.text);
}

/// 语音：5xx 重试一次后成功；4xx 不重试。
#[tokio::test]
async fn speak_retries_once_on_5xx_only() {
    let s = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(502).set_body_string("bridge down")).up_to_n_times(1).expect(1).mount(&s).await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_body_bytes(wav())).expect(1).mount(&s).await;
    let (h, _d) = host(&s.uri());
    let out = Speak::new(h).call(ctx(), json!({"text": "早安"})).await;
    assert!(!out.is_error && out.media.len() == 1, "{}", out.text);

    let s = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(400).set_body_string("bad scene")).expect(1).mount(&s).await;
    let (h, _d) = host(&s.uri());
    let out = Speak::new(h).call(ctx(), json!({"text": "早安"})).await;
    assert!(out.is_error && out.text.contains("400") && out.text.contains("bad scene"), "{}", out.text);
}

/// 搜索接口非 2xx 时报出状态码与正文，而不是笼统的解析失败。
#[tokio::test]
async fn web_search_reports_http_status() {
    let s = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(502).set_body_string("upstream wsa timeout")).mount(&s).await;
    let (h, _d) = host(&s.uri());
    let out = WebSearch::new(h).call(ctx(), json!({"query": "x"})).await;
    assert!(out.is_error && out.text.contains("502") && out.text.contains("upstream wsa timeout"), "{}", out.text);
}
