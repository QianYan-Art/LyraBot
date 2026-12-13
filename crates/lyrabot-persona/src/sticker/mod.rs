//! sticker：表情包库。文件名即索引，规则见 [`name`]：`情绪-内容-角色.gif`。
//! 支持按情绪或名字发送、列出全部、把对方发来的图片收藏进库（统一转成 GIF，见 [`gif`]）、删除（移到回收目录）与找回。
//! 每次调用重新扫描目录，收藏后立即可用；工具说明不含库存清单，保证字节稳定、不破坏提示词缓存。

mod gif;
mod name;

pub use name::{EMOTIONS, StickerName};

use async_trait::async_trait;
use lyrabot_agent::{Concurrency, Tool, ToolCtx, ToolOutput};
use lyrabot_core::ToolSpec;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// 收藏时读取原图的上限；转换后的 GIF 还要满足 QQ 单次上传上限。
const SOURCE_MAX_BYTES: u64 = 20 * 1024 * 1024;
const UPLOAD_MAX_BYTES: usize = 9 * 1024 * 1024;
/// 删除的表情包移到库目录下的这个子目录（扫描只看库目录本层文件，不会再被使用），需要时可手动找回。
const TRASH_DIR: &str = ".trash";

pub struct Sticker {
    spec: ToolSpec,
    dir: PathBuf,
    /// 入站图片目录；没有接入能收图的平台时为 `None`，此时不能收藏
    inbox: Option<PathBuf>,
    seed: AtomicU64,
}

/// 一次目录扫描：符合命名规则的 GIF，以及被忽略的文件名。
struct Library {
    files: Vec<(StickerName, PathBuf)>,
    ignored: Vec<String>,
}

fn scan(dir: &Path) -> Library {
    let mut lib = Library { files: Vec::new(), ignored: Vec::new() };
    let Ok(rd) = std::fs::read_dir(dir) else { return lib };
    for p in rd.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.is_file()) {
        let parsed = (p.extension().and_then(|x| x.to_str()) == Some(name::EXT))
            .then(|| p.file_stem().and_then(|s| s.to_str()).and_then(StickerName::parse))
            .flatten();
        match parsed {
            Some(n) => lib.files.push((n, p)),
            None => lib.ignored.push(p.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()),
        }
    }
    lib.files.sort_by_key(|(n, _)| n.stem());
    lib.ignored.sort();
    lib
}

impl Sticker {
    pub fn new(dir: PathBuf, inbox: Option<PathBuf>) -> Self {
        let ignored = scan(&dir).ignored;
        if !ignored.is_empty() {
            tracing::warn!(dir = %dir.display(), files = ?ignored, "这些文件不符合表情包命名规则（情绪-内容-角色.gif），不会被使用");
        }
        let spec = ToolSpec {
            name: "sticker".into(),
            description: concat!(
                "表情包库。action=send（默认）发一张，跟在你这条回复后面：适合撒娇、调皮、害羞、无语等情绪节点，偶尔用，不要每条都发。",
                "按 emotion 随机挑，hint 是英文画面关键词，在同一情绪里筛选；知道确切名字时直接填 name。",
                "action=list 列出库里全部表情包，名字格式是“情绪-内容-角色”。",
                "action=save 把对方发来的一张图收藏成表情包：image 填消息里〔表情包 文件名〕或〔图片 文件名〕中的文件名；",
                "emotion 选最贴近的情绪；content 用英文写图上的字或动作（如 why like this、hug），character 用英文写角色外观（如 white hair、pink cat）。",
                "程序会统一转成 GIF（QQ 只把 GIF 显示成表情）并按规则命名。只在对方让你收藏、或明显是想让你学会用的表情包时收藏，照片和截图不要存。",
                "action=remove 删掉一张（填 name）：只在对方明确要删时用，删除前先用 list 核对名字；删掉的会移到回收目录，list 会一并列出。",
                "action=restore 把回收目录里的一张找回库里（填 name）。"
            )
            .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["send", "list", "save", "remove", "restore"]},
                    "emotion": {"type": "string", "enum": EMOTIONS},
                    "hint": {"type": "string", "description": "send：英文画面关键词，在同一情绪里筛选"},
                    "name": {"type": "string", "description": "send / remove / restore：表情包名字（list 里列出的）"},
                    "image": {"type": "string", "description": "save：〔图片 文件名〕里的文件名"},
                    "content": {"type": "string", "description": "save：图上的字或动作，英文"},
                    "character": {"type": "string", "description": "save：角色外观，英文"}
                },
                "additionalProperties": false
            }),
        };
        let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(7) | 1;
        Self { spec, dir, inbox, seed: AtomicU64::new(seed) }
    }

    /// xorshift：只用于在候选里随机挑一张，不需要密码学强度。
    fn next(&self) -> u64 {
        let mut x = self.seed.load(Ordering::Relaxed);
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.seed.store(x, Ordering::Relaxed);
        x
    }

    fn send(&self, args: &Value) -> ToolOutput {
        let lib = scan(&self.dir);
        if lib.files.is_empty() {
            return ToolOutput::err("表情包库是空的");
        }
        let found = if let Some(want) = str_arg(args, "name").map(str::to_ascii_lowercase) {
            lib.files.iter().find(|(n, _)| n.stem() == want).map(|(_, p)| p.clone()).ok_or(format!("没有名为 `{want}` 的表情包，可先 list 查看"))
        } else if let Some(emotion) = str_arg(args, "emotion") {
            let mut cands: Vec<&(StickerName, PathBuf)> = lib.files.iter().filter(|(n, _)| n.emotion == emotion).collect();
            if let Some(h) = str_arg(args, "hint").map(str::to_ascii_lowercase) {
                let narrowed: Vec<_> = cands.iter().copied().filter(|(n, _)| n.content.contains(&h) || n.character.contains(&h)).collect();
                if !narrowed.is_empty() {
                    cands = narrowed;
                }
            }
            if cands.is_empty() {
                let mut have: Vec<&str> = lib.files.iter().map(|(n, _)| n.emotion.as_str()).collect();
                have.dedup();
                Err(format!("没有情绪为 `{emotion}` 的表情包。库里现有情绪：{}", have.join("、")))
            } else {
                Ok(cands[(self.next() % cands.len() as u64) as usize].1.clone())
            }
        } else {
            Err("send 需要 emotion 或 name".into())
        };
        match found {
            Ok(p) => ToolOutput { text: "表情包会跟在你的回复后发出，不用在文字里提它".into(), sticker: Some(p), ..Default::default() },
            Err(e) => ToolOutput::err(e),
        }
    }

    /// 删除：移到回收目录而不是直接删掉，误删可找回；回收目录里重名时加时间戳。
    fn remove(&self, args: &Value) -> ToolOutput {
        let Some(want) = str_arg(args, "name").map(str::to_ascii_lowercase) else { return ToolOutput::err("remove 需要 name") };
        let lib = scan(&self.dir);
        let Some((_, path)) = lib.files.iter().find(|(n, _)| n.stem() == want) else {
            return ToolOutput::err(format!("没有名为 `{want}` 的表情包，可先 list 查看"));
        };
        let trash = self.dir.join(TRASH_DIR);
        if let Err(e) = std::fs::create_dir_all(&trash) {
            return ToolOutput::err(format!("创建回收目录失败：{e}"));
        }
        // 回收目录里已有同名（之前删过同名的另一张）时直接覆盖会丢图：按“名字_序号”另存
        let mut dest = trash.join(format!("{want}.{}", name::EXT));
        for i in 2u32.. {
            if !dest.exists() {
                break;
            }
            dest = trash.join(format!("{want}_{i}.{}", name::EXT));
        }
        match std::fs::rename(path, &dest) {
            Ok(()) => ToolOutput::ok(format!("已删除 {want}（移到了回收目录，需要时可以找回）")),
            Err(e) => ToolOutput::err(format!("删除失败：{e}")),
        }
    }

    /// 找回：从回收目录移回库里；库里已有同名时不覆盖。
    fn restore(&self, args: &Value) -> ToolOutput {
        let Some(want) = str_arg(args, "name").map(str::to_ascii_lowercase) else { return ToolOutput::err("restore 需要 name") };
        let src = self.dir.join(TRASH_DIR).join(format!("{want}.{}", name::EXT));
        // 回收目录里的名字可能带 `_2` 等序号：找回时去掉序号，按原名放回
        let original = want.rsplit_once('_').filter(|(_, n)| n.parse::<u32>().is_ok()).map_or(want.as_str(), |(base, _)| base);
        if !src.is_file() || StickerName::parse(original).is_none() {
            return ToolOutput::err(format!("回收目录里没有 `{want}`，可先 list 查看"));
        }
        let dest = self.dir.join(format!("{original}.{}", name::EXT));
        if dest.exists() {
            return ToolOutput::err(format!("库里已经有 {original}，不覆盖"));
        }
        match std::fs::rename(&src, &dest) {
            Ok(()) => ToolOutput::ok(format!("已找回 {original}")),
            Err(e) => ToolOutput::err(format!("找回失败：{e}")),
        }
    }

    fn list(&self) -> ToolOutput {
        let lib = scan(&self.dir);
        let mut s = if lib.files.is_empty() { "表情包库是空的".to_owned() } else { format!("共 {} 张，按情绪分组：", lib.files.len()) };
        let mut groups: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for (n, _) in &lib.files {
            groups.entry(n.emotion.as_str()).or_default().push(n.stem());
        }
        for (e, names) in groups {
            s.push_str(&format!("\n{e}：{}", names.join("、")));
        }
        if !lib.ignored.is_empty() {
            s.push_str(&format!("\n另有 {} 个文件不符合命名规则，未使用：{}", lib.ignored.len(), lib.ignored.join("、")));
        }
        let mut trashed: Vec<String> = std::fs::read_dir(self.dir.join(TRASH_DIR))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|e| e.path().file_stem().and_then(|s| s.to_str()).map(str::to_owned))
            .collect();
        if !trashed.is_empty() {
            trashed.sort();
            s.push_str(&format!("\n回收目录（已删除，可用 restore 找回）：{}", trashed.join("、")));
        }
        ToolOutput::ok(s)
    }
}

/// 收藏：入站目录里的图 → 规范命名 → 转 GIF → 去重 → 写入库目录。纯阻塞 IO 与 CPU，调用方放进 `spawn_blocking`。
fn save(dir: &Path, inbox: Option<&Path>, args: &Value) -> Result<String, String> {
    let inbox = inbox.ok_or("当前平台收不到图片，无法收藏")?;
    let image = str_arg(args, "image").ok_or("save 需要 image（消息里〔图片 文件名〕中的文件名）")?;
    let name = StickerName::build(
        str_arg(args, "emotion").unwrap_or_default(),
        str_arg(args, "content").unwrap_or_default(),
        str_arg(args, "character").unwrap_or_default(),
    )?;
    // 只取文件名部分、只在入站目录里找，防止借路径读取别处的文件
    let src = inbox.join(Path::new(image).file_name().ok_or("image 只填文件名")?);
    let meta = std::fs::symlink_metadata(&src).ok().filter(|m| m.is_file()).ok_or("找不到这张图片（入站图片只保留一天）")?;
    if meta.len() > SOURCE_MAX_BYTES {
        return Err(format!("原图超过 {} MB，不收藏", SOURCE_MAX_BYTES / 1024 / 1024));
    }
    let raw = std::fs::read(&src).map_err(|e| format!("读取图片失败：{e}"))?;
    let bytes = gif::to_sticker_gif(&raw)?;
    if bytes.len() > UPLOAD_MAX_BYTES {
        return Err(format!("转换后超过 {} MB，QQ 发不出去，不收藏", UPLOAD_MAX_BYTES / 1024 / 1024));
    }
    let lib = scan(dir);
    for (n, p) in &lib.files {
        if std::fs::metadata(p).is_ok_and(|m| m.len() == bytes.len() as u64) && std::fs::read(p).is_ok_and(|b| b == bytes) {
            return Ok(format!("这张已经在库里了，名字是 {}", n.stem()));
        }
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("创建表情包目录失败：{e}"))?;
    for i in 1u32.. {
        let stem = name.numbered(i).stem();
        if lib.files.iter().any(|(n, _)| n.stem() == stem) {
            continue;
        }
        // create_new：并发收藏同名时不会互相覆盖
        match std::fs::OpenOptions::new().write(true).create_new(true).open(dir.join(format!("{stem}.{}", name::EXT))) {
            Ok(mut f) => {
                f.write_all(&bytes).map_err(|e| format!("写入表情包失败：{e}"))?;
                return Ok(format!("已收藏为 {stem}，以后用 name 或情绪 {} 就能发", name.emotion));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("写入表情包失败：{e}")),
        }
    }
    unreachable!("序号用尽")
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

#[async_trait]
impl Tool for Sticker {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }
    async fn call(&self, _ctx: ToolCtx, args: Value) -> ToolOutput {
        match str_arg(&args, "action").unwrap_or("send") {
            "send" => self.send(&args),
            "list" => self.list(),
            "remove" => self.remove(&args),
            "restore" => self.restore(&args),
            "save" => {
                let (dir, inbox) = (self.dir.clone(), self.inbox.clone());
                match tokio::task::spawn_blocking(move || save(&dir, inbox.as_deref(), &args)).await {
                    Ok(Ok(msg)) => ToolOutput::ok(msg),
                    Ok(Err(msg)) => ToolOutput::err(msg),
                    Err(e) => ToolOutput::err(format!("收藏中断：{e}")),
                }
            }
            other => ToolOutput::err(format!("未知 action `{other}`，可用 send、list、save、remove、restore")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, ImageFormat, RgbImage};

    fn jpg(w: u32, h: u32, shade: u8) -> Vec<u8> {
        let mut out = Vec::new();
        DynamicImage::ImageRgb8(RgbImage::from_pixel(w, h, image::Rgb([shade, 80, 80]))).write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Jpeg).unwrap();
        out
    }

    fn a_gif(shade: u8) -> Vec<u8> {
        gif::to_sticker_gif(&jpg(16, 16, shade)).unwrap()
    }

    struct Fixture {
        root: PathBuf,
        tool: Sticker,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn fixture(tag: &str, stickers: &[&str]) -> Fixture {
        let root = std::env::temp_dir().join(format!("lyrabot-sticker-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (lib, inbox) = (root.join("stickers"), root.join("inbox"));
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::create_dir_all(&inbox).unwrap();
        for (i, f) in stickers.iter().enumerate() {
            std::fs::write(lib.join(f), a_gif(i as u8 * 10)).unwrap();
        }
        Fixture { tool: Sticker::new(lib, Some(inbox)), root }
    }

    fn call(t: &Sticker, args: Value) -> ToolOutput {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let ctx = ToolCtx { session: 0, call_id: "c".into(), cancel: Default::default() };
        rt.block_on(t.call(ctx, args))
    }

    fn sent_name(o: &ToolOutput) -> String {
        assert!(!o.is_error, "{}", o.text);
        assert!(o.media.is_empty(), "表情包不走普通媒体通道");
        o.sticker.as_ref().unwrap().file_name().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn sends_by_emotion_hint_or_name() {
        let f = fixture("send", &["shy-flower-bear.gif", "shy-paws-pink_cat.gif", "cry-wobble-blob.gif"]);
        for _ in 0..10 {
            assert!(sent_name(&call(&f.tool, json!({"emotion": "shy"}))).starts_with("shy-"));
        }
        assert_eq!(sent_name(&call(&f.tool, json!({"emotion": "shy", "hint": "cat"}))), "shy-paws-pink_cat.gif");
        assert_eq!(sent_name(&call(&f.tool, json!({"action": "send", "name": "cry-wobble-blob"}))), "cry-wobble-blob.gif");
        let miss = call(&f.tool, json!({"emotion": "angry"}));
        assert!(miss.is_error && miss.text.contains("cry、shy"), "找不到时告诉模型库里有哪些情绪：{}", miss.text);
    }

    #[test]
    fn only_rule_conforming_gifs_are_used() {
        let f = fixture("rule", &["shy-flower-bear.gif", "look-up-bigshot-whiteear.gif", "eat-watermelon-redeyes.gif"]);
        std::fs::write(f.root.join("stickers/shy-paws-cat.jpg"), jpg(8, 8, 1)).unwrap();
        let o = call(&f.tool, json!({"action": "list"}));
        assert!(o.text.starts_with("共 1 张") && o.text.contains("\nshy：shy-flower-bear"), "{}", o.text);
        assert!(o.text.contains("另有 3 个文件不符合命名规则") && o.text.contains("shy-paws-cat.jpg"), "静态图与不合规名字都不用：{}", o.text);
        for _ in 0..5 {
            assert_eq!(sent_name(&call(&f.tool, json!({"emotion": "shy"}))), "shy-flower-bear.gif");
        }
        let empty = fixture("empty", &[]);
        assert!(call(&empty.tool, json!({"action": "list"})).text.contains("空"));
        assert!(call(&empty.tool, json!({"emotion": "shy"})).is_error);
    }

    #[test]
    fn saving_a_static_image_stores_a_named_gif() {
        let f = fixture("save", &["happy-hug-bear.gif"]);
        let inbox = f.root.join("inbox");
        std::fs::write(inbox.join("17-0-image.jpg"), jpg(900, 600, 200)).unwrap();
        let o = call(&f.tool, json!({"action": "save", "image": "17-0-image.jpg", "emotion": "helpless", "content": "Why like this?", "character": "white hair"}));
        assert!(!o.is_error && o.text.contains("helpless-why_like_this-white_hair"), "{}", o.text);
        let stored = std::fs::read(f.root.join("stickers/helpless-why_like_this-white_hair.gif")).unwrap();
        assert_eq!(image::guess_format(&stored).unwrap(), ImageFormat::Gif, "静态图转成 GIF 才会显示成表情");
        assert_eq!(sent_name(&call(&f.tool, json!({"emotion": "helpless"}))), "helpless-why_like_this-white_hair.gif");
        // 同一张图不重复收藏；不同的图同名时内容段加序号，仍是三段
        let again = call(&f.tool, json!({"action": "save", "image": "17-0-image.jpg", "emotion": "helpless", "content": "x", "character": "y"}));
        assert!(again.text.contains("已经在库里"), "{}", again.text);
        std::fs::write(inbox.join("18-0-image.gif"), a_gif(99)).unwrap();
        let second = call(&f.tool, json!({"action": "save", "image": "18-0-image.gif", "emotion": "happy", "content": "hug", "character": "bear"}));
        assert!(second.text.contains("happy-hug_2-bear"), "{}", second.text);
        assert_eq!(std::fs::read(f.root.join("stickers/happy-hug_2-bear.gif")).unwrap(), a_gif(99), "GIF 原样保存");
        assert!(call(&f.tool, json!({"action": "list"})).text.starts_with("共 3 张"));
    }

    #[test]
    fn remove_moves_sticker_to_trash_and_stops_using_it() {
        let f = fixture("remove", &["shy-flower-bear.gif", "shy-paws-pink_cat.gif"]);
        let before = std::fs::read(f.root.join("stickers/shy-flower-bear.gif")).unwrap();
        let o = call(&f.tool, json!({"action": "remove", "name": "shy-flower-bear"}));
        assert!(!o.is_error && o.text.contains("已删除"), "{}", o.text);
        assert_eq!(std::fs::read(f.root.join("stickers/.trash/shy-flower-bear.gif")).unwrap(), before, "移到回收目录，可找回");
        assert!(call(&f.tool, json!({"action": "list"})).text.starts_with("共 1 张"), "删除后不再列出");
        for _ in 0..5 {
            assert_eq!(sent_name(&call(&f.tool, json!({"emotion": "shy"}))), "shy-paws-pink_cat.gif", "删除后不再发送");
        }
        assert!(call(&f.tool, json!({"action": "remove", "name": "shy-flower-bear"})).is_error, "删过的不能再删");
        assert!(call(&f.tool, json!({"action": "remove"})).is_error);
        assert!(call(&f.tool, json!({"action": "list"})).text.contains("回收目录（已删除，可用 restore 找回）：shy-flower-bear"));

        let back = call(&f.tool, json!({"action": "restore", "name": "shy-flower-bear"}));
        assert!(!back.is_error, "{}", back.text);
        assert_eq!(std::fs::read(f.root.join("stickers/shy-flower-bear.gif")).unwrap(), before, "找回原图");
        assert!(call(&f.tool, json!({"action": "list"})).text.starts_with("共 2 张"));
        assert!(call(&f.tool, json!({"action": "restore", "name": "shy-flower-bear"})).is_error, "回收目录里已经没有了");
    }

    /// 同名删两次不互相覆盖；找回时去掉序号放回原名，库里已有同名则拒绝。
    #[test]
    fn trash_keeps_same_name_deletions_apart() {
        let f = fixture("trash", &["shy-flower-bear.gif"]);
        let lib = f.root.join("stickers");
        let first = std::fs::read(lib.join("shy-flower-bear.gif")).unwrap();
        call(&f.tool, json!({"action": "remove", "name": "shy-flower-bear"}));
        std::fs::write(lib.join("shy-flower-bear.gif"), a_gif(77)).unwrap();
        call(&f.tool, json!({"action": "remove", "name": "shy-flower-bear"}));
        assert_eq!(std::fs::read(lib.join(".trash/shy-flower-bear.gif")).unwrap(), first);
        assert_eq!(std::fs::read(lib.join(".trash/shy-flower-bear_2.gif")).unwrap(), a_gif(77));
        assert!(!call(&f.tool, json!({"action": "restore", "name": "shy-flower-bear_2"})).is_error);
        assert_eq!(std::fs::read(lib.join("shy-flower-bear.gif")).unwrap(), a_gif(77), "按原名放回");
        assert!(call(&f.tool, json!({"action": "restore", "name": "shy-flower-bear"})).text.contains("不覆盖"));
        assert!(call(&f.tool, json!({"action": "restore", "name": "../../x"})).is_error);
    }

    #[test]
    fn save_rejects_bad_input_without_writing() {
        let f = fixture("reject", &[]);
        let inbox = f.root.join("inbox");
        std::fs::write(inbox.join("doc.jpg"), b"not an image").unwrap();
        std::fs::write(inbox.join("ok.jpg"), jpg(8, 8, 3)).unwrap();
        std::fs::write(f.root.join("secret.jpg"), jpg(8, 8, 4)).unwrap();
        let save = |image: &str, emotion: &str, content: &str| {
            call(&f.tool, json!({"action": "save", "image": image, "emotion": emotion, "content": content, "character": "cat"}))
        };
        assert!(save("doc.jpg", "shy", "paws").text.contains("不是"), "非图片不收藏");
        let escaped = save("../secret.jpg", "shy", "paws");
        assert!(escaped.is_error && escaped.text.contains("找不到"), "不能借路径读入站目录以外的文件：{}", escaped.text);
        assert!(save("ok.jpg", "grin", "paws").text.contains("只能从这些里选"), "情绪必须在词表里");
        assert!(save("ok.jpg", "shy", "害羞").text.contains("英文"), "内容要能当文件名");
        let no_inbox = Sticker::new(f.root.join("stickers"), None);
        assert!(call(&no_inbox, json!({"action": "save", "image": "ok.jpg", "emotion": "shy"})).text.contains("收不到图片"));
        assert_eq!(std::fs::read_dir(f.root.join("stickers")).unwrap().count(), 0, "拒绝时不写入任何文件");
    }
}
