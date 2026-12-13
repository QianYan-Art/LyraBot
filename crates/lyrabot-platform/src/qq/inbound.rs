//! 入站 C2C 消息解析：文本、图片与视频（落盘后以 file:// 引用，按目标模型能力在请求时内联或改为提示）、
//! 语音（QQ 自带 asr_refer_text）、文件（落盘并在文字中说明）。
//!
//! 表情：QQ 在正文里用内嵌标记表示，如 `<faceType=6,faceId="0",ext="eyJ0ZXh0IjoiIn0=">`（ext 为 base64 JSON）。
//! 2026-12-13 实测：用户发图片类表情包时，正文是一个 faceType=6 标记、ext 为 `{"text":""}`，图片本身在 attachments 里；
//! 普通照片没有这个标记。据此把图片标成表情包；其他 faceType（如系统小黄脸）尚未实测，按 ext 里的文字转成可读说明。
//! 每张图片都附上落盘文件名，收藏表情包时用这个文件名调用 sticker 工具。

pub use super::api::Download;
use super::api::DOWNLOAD_MAX_BYTES;
use base64::Engine;
use lyrabot_core::ContentPart;
use serde_json::Value;
use std::path::Path;

/// 一条入站消息中需要下载的附件。
#[derive(Debug, Clone, PartialEq)]
pub enum Attachment {
    /// `sticker`：正文带图片类表情标记（faceType=6），说明这张图是用户发的表情包而不是照片
    Image { url: String, ext: String, sticker: bool },
    Voice { asr: Option<String> },
    Video { url: String, name: String },
    File { url: String, name: String },
}

/// 解析结果：发送者、消息 id、文本、附件。
#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    pub openid: String,
    pub msg_id: String,
    pub text: String,
    pub attachments: Vec<Attachment>,
}

/// 图片类表情包的 faceType（实测值）。
const STICKER_FACE_TYPE: u32 = 6;

/// 去掉正文里的表情标记：图片类表情计数（图片在附件里），其他表情换成可读说明。
fn take_faces(content: &str) -> (String, usize) {
    let (mut out, mut stickers, mut rest) = (String::new(), 0, content);
    while let Some(i) = rest.find("<faceType=") {
        let Some(len) = rest[i..].find('>') else { break };
        out.push_str(&rest[..i]);
        let (mut ty, mut text) = (None, String::new());
        for kv in rest[i + 1..i + len].split(',') {
            let Some((k, v)) = kv.split_once('=') else { continue };
            let v = v.trim().trim_matches('"');
            match k.trim() {
                "faceType" => ty = v.parse::<u32>().ok(),
                "ext" => {
                    text = base64::engine::general_purpose::STANDARD
                        .decode(v)
                        .ok()
                        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                        .and_then(|j| j.get("text").and_then(Value::as_str).map(str::to_owned))
                        .unwrap_or_default();
                }
                _ => {}
            }
        }
        match (ty, text.trim()) {
            (Some(STICKER_FACE_TYPE), _) => stickers += 1,
            (_, "") => out.push_str("〔QQ 表情〕"),
            (_, t) => out.push_str(&format!("〔QQ 表情 {t}〕")),
        }
        rest = &rest[i + len + 1..];
    }
    out.push_str(rest);
    (out, stickers)
}

fn fix_url(u: &str) -> String {
    if let Some(rest) = u.strip_prefix("//") { format!("https://{rest}") } else { u.to_owned() }
}

fn is_voice(ct: &str, name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ct.starts_with("audio/") || ct == "voice" || [".silk", ".amr", ".slk", ".wav", ".mp3", ".ogg", ".m4a"].iter().any(|e| n.ends_with(e))
}

pub fn parse_c2c(d: &Value) -> Option<Parsed> {
    let openid = d.pointer("/author/user_openid").and_then(Value::as_str)?.to_owned();
    let msg_id = d.get("id").and_then(Value::as_str)?.to_owned();
    let (text, mut stickers) = take_faces(d.get("content").and_then(Value::as_str).unwrap_or_default());
    let text = text.trim().to_owned();
    let mut attachments = Vec::new();
    for a in d.get("attachments").and_then(Value::as_array).into_iter().flatten() {
        let ct = a.get("content_type").and_then(Value::as_str).unwrap_or_default().to_ascii_lowercase();
        let url = fix_url(a.get("url").and_then(Value::as_str).unwrap_or_default());
        let name = a.get("filename").and_then(Value::as_str).unwrap_or_default().to_owned();
        if is_voice(&ct, &name) {
            let asr = a.get("asr_refer_text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
            attachments.push(Attachment::Voice { asr });
        } else if url.is_empty() {
            continue;
        } else if ct.starts_with("image/") {
            let ext = ct.trim_start_matches("image/").replace("jpeg", "jpg");
            let sticker = stickers > 0;
            stickers = stickers.saturating_sub(1);
            attachments.push(Attachment::Image { url, ext: if ext.is_empty() { "jpg".into() } else { ext }, sticker });
        } else if ct.starts_with("video/") {
            attachments.push(Attachment::Video { url, name: if name.is_empty() { "video.mp4".into() } else { name } });
        } else {
            attachments.push(Attachment::File { url, name: if name.is_empty() { "file".into() } else { name } });
        }
    }
    Some(Parsed { openid, msg_id, text, attachments })
}

/// 把解析结果（附件已下载为本地路径）转成模型可读的内容片段。
/// `saved[i]` 对应第 i 个附件的下载结果。
pub fn to_parts(p: &Parsed, saved: &[Download]) -> Vec<ContentPart> {
    let mut notes = Vec::new();
    let mut media = Vec::new();
    let mb = |b: u64| b as f64 / 1048576.0;
    let cap_mb = DOWNLOAD_MAX_BYTES / 1048576;
    for (a, dl) in p.attachments.iter().zip(saved) {
        match (a, dl) {
            (Attachment::Voice { asr: Some(t) }, _) => notes.push(format!("〔语音转文字〕{t}")),
            (Attachment::Voice { asr: None }, _) => notes.push("〔对方发了一段语音，但没有拿到识别文字〕".to_owned()),
            (Attachment::Image { ext, sticker, .. }, Download::Saved(path)) => {
                let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
                let kind = if *sticker { "表情包" } else { "图片" };
                notes.push(if ext == "gif" { format!("〔{kind} {name}，GIF 动图〕") } else { format!("〔{kind} {name}〕") });
                media.push(ContentPart::Image { url: file_url(path) });
            }
            (Attachment::Image { sticker, .. }, Download::TooLarge(b)) => {
                let kind = if *sticker { "表情包" } else { "图片" };
                notes.push(format!("〔一张{kind}（{:.1} MB）超过 {cap_mb} MB 下载上限，未保存〕", mb(*b)));
            }
            (Attachment::Image { sticker, .. }, Download::Failed) => {
                notes.push(format!("〔一张{}下载失败〕", if *sticker { "表情包" } else { "图片" }));
            }
            (Attachment::Video { name, .. }, Download::Saved(path)) => {
                notes.push(format!("〔对方发来视频 {name}，已保存到 {}〕", path.display()));
                media.push(ContentPart::Video { url: file_url(path) });
            }
            (Attachment::File { name, .. }, Download::Saved(path)) => notes.push(format!("〔对方发来文件 {name}，已保存到 {}〕", path.display())),
            (Attachment::Video { name, .. } | Attachment::File { name, .. }, Download::TooLarge(b)) => {
                notes.push(format!("〔附件 {name}（{:.1} MB）超过 {cap_mb} MB 下载上限，未保存〕", mb(*b)));
            }
            (Attachment::Video { name, .. } | Attachment::File { name, .. }, Download::Failed) => notes.push(format!("〔附件 {name} 下载失败〕")),
        }
    }
    let mut text = p.text.clone();
    for n in notes {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&n);
    }
    let mut parts = Vec::new();
    if !text.is_empty() {
        parts.push(ContentPart::text(text));
    }
    parts.extend(media);
    parts
}

pub fn file_url(p: &Path) -> String {
    format!("file://{}", p.display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn sample() -> Value {
        json!({
            "id": "ROBOT1.0_abc",
            "content": " 看看这个 ",
            "author": {"user_openid": "OPENID1"},
            "attachments": [
                {"content_type": "image/jpeg", "url": "//multimedia.nt.qq.com.cn/x.jpg", "filename": "x.jpg"},
                {"content_type": "voice", "url": "https://v/1.amr", "filename": "1.amr", "asr_refer_text": "晚上吃什么"},
                {"content_type": "video/mp4", "url": "https://v/2.mp4", "filename": "猫.mp4"},
                {"content_type": "application/pdf", "url": "https://f/3.pdf", "filename": "报告.pdf"}
            ]
        })
    }

    #[test]
    fn parses_c2c_payload() {
        let p = parse_c2c(&sample()).unwrap();
        assert_eq!((p.openid.as_str(), p.msg_id.as_str(), p.text.as_str()), ("OPENID1", "ROBOT1.0_abc", "看看这个"));
        assert_eq!(p.attachments[0], Attachment::Image { url: "https://multimedia.nt.qq.com.cn/x.jpg".into(), ext: "jpg".into(), sticker: false });
        assert_eq!(p.attachments[1], Attachment::Voice { asr: Some("晚上吃什么".into()) });
        assert!(matches!(&p.attachments[2], Attachment::Video { name, .. } if name == "猫.mp4"));
        assert!(matches!(&p.attachments[3], Attachment::File { name, .. } if name == "报告.pdf"));
        assert!(parse_c2c(&json!({"id": "x"})).is_none(), "缺少发送者时忽略");
    }

    #[test]
    fn parts_for_model() {
        let p = parse_c2c(&sample()).unwrap();
        let saved = vec![
            Download::Saved(PathBuf::from("/m/a.jpg")),
            Download::Failed,
            Download::Saved(PathBuf::from("/m/b.mp4")),
            Download::TooLarge(60 * 1024 * 1024),
        ];
        let parts = to_parts(&p, &saved);
        let ContentPart::Text { text } = &parts[0] else { panic!() };
        assert!(text.starts_with("看看这个\n〔图片 a.jpg〕\n〔语音转文字〕晚上吃什么\n〔对方发来视频 猫.mp4"));
        assert!(text.ends_with("〔附件 报告.pdf（60.0 MB）超过 50 MB 下载上限，未保存〕"));
        assert_eq!(parts[1], ContentPart::Image { url: "file:///m/a.jpg".into() });
        assert_eq!(parts[2], ContentPart::Video { url: "file:///m/b.mp4".into() });
    }

    /// 2026-12-13 实测载荷：用户发表情包时正文只有 faceType=6 标记，图片在附件里。
    #[test]
    fn sticker_marker_labels_the_image_and_is_removed_from_text() {
        let p = parse_c2c(&json!({
            "id": "m", "author": {"user_openid": "o"},
            "content": "<faceType=6,faceId=\"0\",ext=\"eyJ0ZXh0IjoiIn0=\">",
            "attachments": [{"content_type": "image/jpeg", "url": "https://x/1.jpg", "filename": "1.jpg"}]
        }))
        .unwrap();
        assert_eq!(p.text, "", "原始标记不进入模型看到的文字");
        let parts = to_parts(&p, &[Download::Saved(PathBuf::from("/in/17-4-image.jpg"))]);
        assert_eq!(parts[0], ContentPart::text("〔表情包 17-4-image.jpg〕"));
        assert_eq!(parts[1], ContentPart::Image { url: "file:///in/17-4-image.jpg".into() });
    }

    /// 没有表情标记的图片按照片处理；带文件名供收藏，GIF 注明动图。
    #[test]
    fn plain_images_stay_photos() {
        let p = parse_c2c(&json!({
            "id": "m", "content": "", "author": {"user_openid": "o"},
            "attachments": [{"content_type": "image/gif", "url": "https://x/1.gif", "filename": "1.gif"}]
        }))
        .unwrap();
        let parts = to_parts(&p, &[Download::Saved(PathBuf::from("/in/17-0-image.gif"))]);
        assert_eq!(parts[0], ContentPart::text("〔图片 17-0-image.gif，GIF 动图〕"));
    }

    /// 其他类型的表情标记（未实测）换成可读说明，不把原始标记交给模型。
    #[test]
    fn other_face_markers_become_readable() {
        // ext = base64({"text":"/呲牙"})
        let ext = base64::engine::general_purpose::STANDARD.encode(r#"{"text":"/呲牙"}"#);
        let (text, stickers) = take_faces(&format!("好的<faceType=1,faceId=\"13\",ext=\"{ext}\">哈<faceType=2,faceId=\"1\",ext=\"bad\">"));
        assert_eq!((text.as_str(), stickers), ("好的〔QQ 表情 /呲牙〕哈〔QQ 表情〕", 0));
        assert_eq!(take_faces("a<faceType=6 没闭合"), ("a<faceType=6 没闭合".into(), 0), "残缺标记原样保留");
    }
}
