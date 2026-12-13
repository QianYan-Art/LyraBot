//! 表情包命名规则（唯一来源）：`情绪-内容-角色.gif`，三段，全部英文小写。
//! 段内多个词用 `_` 连接；情绪只能取 [`EMOTIONS`] 之一；内容写图上的字或动作，角色写外观特征。

/// 情绪词表：模型发送与收藏都只能从这里选，写进工具参数的可选值。
pub const EMOTIONS: &[&str] = &[
    "happy", "laugh", "love", "shy", "cheer", "chill", "bored", "tired", "sad", "cry", "angry", "pouty", "shock", "numb", "helpless",
    "serious", "tease", "praise", "admire",
];

/// 表情包统一存成 GIF：QQ 只把 GIF 显示成表情，静态 JPG/PNG 会显示成普通图片。
pub const EXT: &str = "gif";

const SEGMENT_MAX_CHARS: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StickerName {
    pub emotion: String,
    pub content: String,
    pub character: String,
}

impl StickerName {
    /// 解析文件名（不含扩展名）；不符合规则返回 `None`。
    pub fn parse(stem: &str) -> Option<Self> {
        let mut it = stem.split('-');
        let (emotion, content, character) = (it.next()?, it.next()?, it.next()?);
        if it.next().is_some() || !EMOTIONS.contains(&emotion) || !is_segment(content) || !is_segment(character) {
            return None;
        }
        Some(Self { emotion: emotion.into(), content: content.into(), character: character.into() })
    }

    /// 由模型填写的三项生成名字：情绪必须在词表里，内容与角色规范成英文小写单词。
    pub fn build(emotion: &str, content: &str, character: &str) -> Result<Self, String> {
        let emotion = emotion.trim().to_ascii_lowercase();
        if !EMOTIONS.contains(&emotion.as_str()) {
            return Err(format!("emotion 只能从这些里选：{}", EMOTIONS.join("、")));
        }
        let content = segment(content).ok_or("content 用英文单词写图上的字或动作，如 why、hug、sip tea")?;
        let character = segment(character).ok_or("character 用英文单词写角色外观，如 white hair、pink cat、bear")?;
        Ok(Self { emotion, content, character })
    }

    pub fn stem(&self) -> String {
        format!("{}-{}-{}", self.emotion, self.content, self.character)
    }

    /// 重名时在内容段后加序号（`flower_2`），仍保持三段。
    pub fn numbered(&self, n: u32) -> Self {
        if n <= 1 {
            return self.clone();
        }
        Self { content: format!("{}_{n}", self.content), ..self.clone() }
    }
}

fn is_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= SEGMENT_MAX_CHARS + 4
        && s.split('_').all(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

/// 自由文本转成一段：只留英文字母与数字，转小写，词之间用 `_`，超长时按整词截断。
fn segment(text: &str) -> Option<String> {
    let mut out = String::new();
    for w in text.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()) {
        let w = w.to_ascii_lowercase();
        let extra = if out.is_empty() { w.len() } else { w.len() + 1 };
        if out.len() + extra > SEGMENT_MAX_CHARS {
            break;
        }
        if !out.is_empty() {
            out.push('_');
        }
        out.push_str(&w);
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_three_segment_names_with_known_emotion() {
        let n = StickerName::parse("shy-paws-pink_cat").unwrap();
        assert_eq!((n.emotion.as_str(), n.content.as_str(), n.character.as_str()), ("shy", "paws", "pink_cat"));
        for bad in ["cry-blob", "shy-paws-pink-cat", "look-up-bigshot-whiteear", "eat-watermelon-redeyes", "shy-Paws-cat", "shy--cat", "shy-paws_-cat", "shy-猫-cat"] {
            assert!(StickerName::parse(bad).is_none(), "{bad} 不符合规则");
        }
    }

    #[test]
    fn builds_names_from_free_text() {
        let n = StickerName::build(" Helpless ", "why like this?!", "Manga").unwrap();
        assert_eq!(n.stem(), "helpless-why_like_this-manga");
        assert_eq!(StickerName::parse(&n.stem()), Some(n.clone()), "生成的名字必须能被解析回来");
        assert_eq!(n.numbered(2).stem(), "helpless-why_like_this_2-manga");
        assert!(StickerName::build("grin", "x", "y").unwrap_err().contains("happy"), "情绪不在词表里时给出可选值");
        assert!(StickerName::build("shy", "害羞", "cat").is_err(), "内容不能只有中文");
        let long = StickerName::build("shy", "one two three four five six seven", "cat").unwrap();
        assert!(long.content.len() <= SEGMENT_MAX_CHARS && !long.content.ends_with('_'));
    }
}
