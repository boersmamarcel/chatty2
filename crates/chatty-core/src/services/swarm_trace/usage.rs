use super::*;

/// Tokens spent on one model (by one plugin, if any): a fact, never a
/// price.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UsageLine {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub cache_read_tokens: u32,
    pub cache_write_tokens: u32,
    /// When its last request finished, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<u64>,
}

impl UsageLine {
    /// All four token counts.
    pub fn tokens(&self) -> u64 {
        [
            self.input_tokens,
            self.output_tokens,
            self.cache_read_tokens,
            self.cache_write_tokens,
        ]
        .iter()
        .map(|n| u64::from(*n))
        .sum()
    }

    pub fn to_token_usage(&self) -> TokenUsage {
        TokenUsage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            model: self.model.clone(),
            plugin: self.plugin.clone(),
            at: self.at_ms.map(|ms| UNIX_EPOCH + Duration::from_millis(ms)),
            ..TokenUsage::default()
        }
    }

    /// `usage` as lines: one per request when it has per-request records,
    /// each at its own model, else one.
    pub fn from_token_usage(usage: &TokenUsage) -> Vec<UsageLine> {
        let ms = |at: Option<SystemTime>| {
            at.and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                .map(|since| since.as_millis() as u64)
        };
        if usage.calls.is_empty() {
            return vec![UsageLine {
                model: usage.model.clone(),
                plugin: usage.plugin.clone(),
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                cache_write_tokens: usage.cache_write_tokens,
                at_ms: ms(usage.at),
            }];
        }
        usage
            .calls
            .iter()
            .map(|call| UsageLine {
                model: call.model.clone().or_else(|| usage.model.clone()),
                plugin: usage.plugin.clone(),
                input_tokens: call.input_tokens,
                output_tokens: call.output_tokens,
                cache_read_tokens: call.cache_read_tokens,
                cache_write_tokens: call.cache_write_tokens,
                at_ms: ms(call.at.or(usage.at)),
            })
            .collect()
    }

    fn same_bucket(&self, other: &UsageLine) -> bool {
        self.model == other.model && self.plugin == other.plugin
    }
}

/// `lines` folded to one line per model and plugin, in first-seen order.
pub fn merge_lines<'a>(lines: impl IntoIterator<Item = &'a UsageLine>) -> Vec<UsageLine> {
    let mut merged: Vec<UsageLine> = Vec::new();
    for line in lines {
        match merged.iter_mut().find(|m| m.same_bucket(line)) {
            Some(m) => {
                m.input_tokens = m.input_tokens.saturating_add(line.input_tokens);
                m.output_tokens = m.output_tokens.saturating_add(line.output_tokens);
                m.cache_read_tokens = m.cache_read_tokens.saturating_add(line.cache_read_tokens);
                m.cache_write_tokens = m.cache_write_tokens.saturating_add(line.cache_write_tokens);
                m.at_ms = m.at_ms.max(line.at_ms);
            }
            None => merged.push(line.clone()),
        }
    }
    merged
}

/// `whole` less `part`, per model and plugin; a line left with nothing
/// is dropped.
pub(super) fn subtract(whole: &[UsageLine], part: &[UsageLine]) -> Vec<UsageLine> {
    let part = merge_lines(part);
    merge_lines(whole)
        .into_iter()
        .map(|mut line| {
            if let Some(p) = part.iter().find(|p| p.same_bucket(&line)) {
                line.input_tokens = line.input_tokens.saturating_sub(p.input_tokens);
                line.output_tokens = line.output_tokens.saturating_sub(p.output_tokens);
                line.cache_read_tokens = line.cache_read_tokens.saturating_sub(p.cache_read_tokens);
                line.cache_write_tokens =
                    line.cache_write_tokens.saturating_sub(p.cache_write_tokens);
            }
            line
        })
        .filter(|line| line.tokens() > 0)
        .collect()
}

/// The model `lines` spent most tokens on.
pub(super) fn main_model(lines: &[UsageLine]) -> Option<ModelRef> {
    merge_lines(lines.iter().filter(|l| l.plugin.is_none()))
        .into_iter()
        .filter(|l| l.model.is_some())
        .max_by_key(UsageLine::tokens)
        .and_then(|l| l.model)
}
