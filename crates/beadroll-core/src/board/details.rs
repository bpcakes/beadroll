use unicode_width::UnicodeWidthChar as _;

use super::{BOARD_MAX_BODY_BYTES, BoardLink};
use crate::json::{self, Format};
use crate::text::is_terminal_control;

const START: &str = "\n\n[bead board v1]\n";
const END: &str = "\n[/bead board]";
pub const MAX_LINKS: usize = 16;
const MAX_OPTIONS: usize = 9;
const MAX_LABEL_BYTES: usize = 512;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageDetails {
    pub options: Vec<QuestionOption>,
    pub recommend: Option<String>,
    pub links: Vec<BoardLink>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionOption {
    pub key: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DetailsError {
    #[error("use at most {MAX_LINKS} issue and pull request links")]
    LinkCount,
    #[error("invalid issue or pull request link")]
    InvalidLink,
    #[error("the same issue or pull request cannot be linked twice")]
    DuplicateLink,
    #[error("a question must have 2 to {MAX_OPTIONS} options")]
    Count,
    #[error("option keys must match [a-z][a-z0-9_-]{{0,31}}")]
    Key,
    #[error("duplicate option key {0:?}")]
    Duplicate(String),
    #[error("each option needs a visible label of at most {MAX_LABEL_BYTES} UTF-8 bytes")]
    Label,
    #[error(
        "option labels cannot contain bidirectional controls, Unicode line separators, DEL or C1 controls"
    )]
    Control,
    #[error("the recommendation must name one of the supplied option keys")]
    Recommendation,
    #[error("the message text already contains a board details block")]
    ExistingBlock,
    #[error("message including board details must be 1 to {BOARD_MAX_BODY_BYTES} bytes")]
    BodySize,
}

fn valid_key(key: &str) -> bool {
    key.len() <= 32
        && key.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

impl QuestionOption {
    fn validate_label(&self) -> Result<(), DetailsError> {
        if self.label.len() > MAX_LABEL_BYTES
            || !self.label.chars().any(|c| {
                !c.is_whitespace() && !is_terminal_control(c) && c.width().unwrap_or(0) > 0
            })
        {
            return Err(DetailsError::Label);
        }
        if self
            .label
            .chars()
            .any(|c| c >= '\u{7f}' && is_terminal_control(c))
        {
            return Err(DetailsError::Control);
        }
        Ok(())
    }

    fn decode(raw: &str) -> Option<Self> {
        let (key, quoted) = raw.split_once(' ')?;
        if quoted.len() > 6 * MAX_LABEL_BYTES + 2 || !valid_key(key) {
            return None;
        }
        Some(Self {
            key: key.to_owned(),
            label: json::deserialize(quoted.as_bytes()).ok()?,
        })
    }

    pub(super) fn canonical(raw: &str) -> Option<Self> {
        let option = Self::decode(raw)?;
        option.validate_label().ok()?;
        (option.quoted_label() == raw.split_once(' ')?.1).then_some(option)
    }

    pub(super) fn quoted_label(&self) -> String {
        let mut quoted = String::new();
        json::write_chars(&mut quoted, self.label.chars(), Format::COMPACT);
        // Older readers scan the whole body for mentions, including generated labels.
        quoted.replace('@', "\\u0040")
    }
}

impl MessageDetails {
    pub fn validate(&self) -> Result<(), DetailsError> {
        if self.links.len() > MAX_LINKS {
            return Err(DetailsError::LinkCount);
        }
        for (index, link) in self.links.iter().enumerate() {
            if BoardLink::parse(&link.to_string()).as_ref() != Some(link) {
                return Err(DetailsError::InvalidLink);
            }
            if self.links[..index]
                .iter()
                .any(|other| other.same_target(link))
            {
                return Err(DetailsError::DuplicateLink);
            }
        }
        if !self.options.is_empty() && !(2..=MAX_OPTIONS).contains(&self.options.len()) {
            return Err(DetailsError::Count);
        }
        for (index, option) in self.options.iter().enumerate() {
            if !valid_key(&option.key) {
                return Err(DetailsError::Key);
            }
            if self.options[..index]
                .iter()
                .any(|other| other.key == option.key)
            {
                return Err(DetailsError::Duplicate(option.key.clone()));
            }
            option.validate_label()?;
        }
        if let Some(recommend) = &self.recommend
            && !self.options.iter().any(|option| &option.key == recommend)
        {
            return Err(DetailsError::Recommendation);
        }
        Ok(())
    }

    fn block(&self) -> String {
        let mut block = String::new();
        for option in &self.options {
            if !block.is_empty() {
                block.push('\n');
            }
            block.push_str("option ");
            block.push_str(&option.key);
            block.push(' ');
            block.push_str(&option.quoted_label());
        }
        if let Some(key) = &self.recommend {
            block.push_str("\nrecommend ");
            block.push_str(key);
        }
        for link in &self.links {
            if !block.is_empty() {
                block.push('\n');
            }
            block.push_str(&link.to_string());
        }
        block
    }

    pub fn append_to(&self, mut body: String) -> Result<String, DetailsError> {
        if body.is_empty() || body.len() > BOARD_MAX_BODY_BYTES {
            return Err(DetailsError::BodySize);
        }
        if self.options.is_empty() && self.recommend.is_none() && self.links.is_empty() {
            return Ok(body);
        }
        self.validate()?;
        if Self::contains_block(&body) {
            return Err(DetailsError::ExistingBlock);
        }
        body.push_str(START);
        body.push_str(&self.block());
        body.push_str(END);
        if body.len() > BOARD_MAX_BODY_BYTES {
            return Err(DetailsError::BodySize);
        }
        Ok(body)
    }

    /// Only interpret a complete, canonical suffix. Unknown or malformed blocks stay literal.
    pub fn parse(body: &str) -> Option<(&str, Self)> {
        if body.len() > BOARD_MAX_BODY_BYTES {
            return None;
        }
        let (text, details) = Self::decode_suffix(body)?;
        (!text.is_empty() && !Self::contains_block(text)).then_some((text, details))
    }

    fn contains_block(text: &str) -> bool {
        text.split_inclusive(END)
            .any(|part| Self::decode_suffix(part).is_some())
    }

    fn decode_suffix(body: &str) -> Option<(&str, Self)> {
        let (text, block) = body.strip_suffix(END)?.rsplit_once(START)?;
        let mut details = Self::default();
        for line in block.split('\n') {
            if let Some(raw) = line.strip_prefix("option ") {
                if details.options.len() >= MAX_OPTIONS {
                    return None;
                }
                details.options.push(QuestionOption::decode(raw)?);
            } else if let Some(key) = line.strip_prefix("recommend ")
                && details.recommend.is_none()
            {
                details.recommend = Some(key.to_owned());
            } else if details.links.len() < MAX_LINKS {
                details.links.push(BoardLink::parse(line)?);
            } else {
                return None;
            }
        }
        details.validate().ok()?;
        (details.block() == block).then_some((text, details))
    }
}
