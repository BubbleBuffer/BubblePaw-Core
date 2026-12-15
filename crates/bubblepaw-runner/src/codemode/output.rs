use super::view::View;
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use tiktoken_rs::{CoreBPE, bpe_for_tokenizer, tokenizer::Tokenizer};

pub(super) const MAX_RETURN_BYTES: usize = 60 * 1024;
pub(super) const MAX_SERIALIZED_RETURN_BYTES: usize = 8 * 1024 * 1024;
pub(super) const DEFAULT_OUTPUT_TOKENS: usize = 10_000;
const MIN_OUTPUT_TOKENS: usize = 256;
const MAX_NOTICE_BYTES: usize = 2048;

pub(super) fn output_tokens(input: &Value) -> Result<usize> {
    match input.get("maxOutputTokens") {
        None => Ok(DEFAULT_OUTPUT_TOKENS),
        Some(value) => {
            let tokens = value
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .context("maxOutputTokens must be an integer of at least 256")?;
            ensure!(
                tokens >= MIN_OUTPUT_TOKENS,
                "maxOutputTokens must be an integer of at least 256"
            );
            Ok(tokens)
        }
    }
}

/// Model previews are separate from the successful JS return and its heap.
/// Spills are session-owned data-directory text files, never UI publications.
pub(super) struct OutputBudget {
    pub(super) spills: crate::spill::SpillStore,
    tokenizer: &'static CoreBPE,
}

impl OutputBudget {
    pub(super) fn new(spills: crate::spill::SpillStore) -> Result<Self> {
        Ok(Self {
            spills,
            tokenizer: bpe_for_tokenizer(Tokenizer::O200kBase)?,
        })
    }

    fn fits(&self, content: &str, tokens: usize) -> bool {
        content.len() <= MAX_RETURN_BYTES && self.tokenizer.encode_ordinary(content).len() <= tokens
    }

    pub(super) fn limit(
        &self,
        session: &str,
        content: &str,
        notices: &[String],
        tokens: usize,
    ) -> String {
        self.limit_inner(session, content, notices, tokens, None)
    }

    pub(super) fn cell_reply(
        &self,
        session: &str,
        value: Value,
        notices: &[String],
        tokens: usize,
        view: &View,
    ) -> String {
        if view.logs.is_empty() && view.logs_omitted == 0 {
            return self.limit(session, &value.to_string(), notices, tokens);
        }
        let mut content =
            json!({"result": value, "logs": view.logs, "logs_omitted": view.logs_omitted});
        // Drop complete lines, never partial JSON or a partial log line. The
        // omission count survives even when the result itself needs a preview.
        while !self.fits(&with_state_notices(content.to_string(), notices), tokens) {
            if content["logs"].as_array_mut().unwrap().pop().is_none() {
                break;
            }
            content["logs_omitted"] = json!(content["logs_omitted"].as_u64().unwrap() + 1);
        }
        self.limit_inner(
            session,
            &content.to_string(),
            notices,
            tokens,
            Some(&content),
        )
    }

    fn limit_inner(
        &self,
        session: &str,
        content: &str,
        notices: &[String],
        tokens: usize,
        logs: Option<&Value>,
    ) -> String {
        let full = with_state_notices(content.to_owned(), notices);
        if self.fits(&full, tokens) {
            return full;
        }
        let mut receipt = json!({
            "truncated": true,
            "previewFormat": "text",
            "preview": "",
            "stateChanges": notices,
            "metadataTruncated": false
        });
        if let Some(logs) = logs {
            receipt["logs"] = logs["logs"].clone();
            receipt["logs_omitted"] = logs["logs_omitted"].clone();
        }
        // Keep process handles and recovery cursors visible when the returned value spills.
        if let Ok(value) = serde_json::from_str::<Value>(content) {
            for key in ["handle", "status", "cursor", "exitCode"] {
                if let Some(value) = value.get(key)
                    && value.to_string().len() <= 1024
                {
                    receipt[key] = value.clone();
                }
            }
        }
        match self.spills.save(session, &full) {
            Ok(reference) => receipt["fullOutput"] = reference,
            Err(error) => {
                receipt["fullOutputError"] = json!(
                    format!("Could not save full output: {error}")
                        .chars()
                        .take(200)
                        .collect::<String>()
                )
            }
        }
        // Metadata shares the same budget. Preserve early notices (including
        // reset notices) and explicitly disclose omitted notice metadata.
        while !self.fits(&receipt.to_string(), tokens) {
            let notices = receipt["stateChanges"].as_array_mut().unwrap();
            if notices.pop().is_none() {
                break;
            }
            receipt["metadataTruncated"] = json!(true);
        }
        if !self.fits(&receipt.to_string(), tokens) {
            // Only a spill failure can make the fixed receipt large. Keep the
            // failure explicit, even at the smallest accepted budget.
            receipt["fullOutputError"] = json!("Could not save full output");
            receipt["metadataTruncated"] = json!(true);
        }
        let chars = content.chars().collect::<Vec<_>>();
        let mut low = 0;
        let mut high = chars.len().min(MAX_RETURN_BYTES);
        let mut best = receipt.to_string();
        while low < high {
            let count = low + (high - low).div_ceil(2);
            let head = count.div_ceil(2);
            let tail = count / 2;
            receipt["preview"] = json!(format!(
                "{}\n[... output preview truncated ...]\n{}",
                chars[..head].iter().collect::<String>(),
                chars[chars.len() - tail..].iter().collect::<String>()
            ));
            let candidate = receipt.to_string();
            if self.fits(&candidate, tokens) {
                low = count;
                best = candidate;
            } else {
                high = count - 1;
            }
        }
        best
    }
}

pub(super) fn bounded_notices(notices: Vec<String>) -> Vec<String> {
    const OMITTED: &str = "additional state notices omitted (size limit)";
    let mut selected = Vec::new();
    let mut bytes = OMITTED.len() + 1;
    for notice in notices {
        if bytes + notice.len() + 1 > MAX_NOTICE_BYTES {
            selected.push(OMITTED.to_owned());
            break;
        }
        bytes += notice.len() + 1;
        selected.push(notice);
    }
    selected
}

pub(super) fn with_state_notices(mut content: String, notices: &[String]) -> String {
    if notices.is_empty() {
        content
    } else {
        content.push_str("\n[---]\n");
        content.push_str(&notices.join("\n"));
        content
    }
}
