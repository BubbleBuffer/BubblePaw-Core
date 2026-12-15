//! Canonical token counting and bounded excerpt projection for episodes.

/// Legacy proportional summary target for callers outside the configured worker.
/// New episode summaries use `EpisodeConfig::summary_target_tokens`.
/// Returns the nearest multiple of 100 to source tokens / 16.
/// Ties round up, with a minimum target of 100 for short subject-split episodes.
pub fn turn_summary_cap(source_tokens: usize) -> usize {
    let quotient = source_tokens / 1600;
    let remainder = source_tokens % 1600;
    // Divide before rounding so even usize::MAX cannot overflow.
    (quotient + usize::from(remainder >= 800)).max(1) * 100
}

/// Deterministic projection budget; original messages and provider reasoning are untouched.
pub fn text_tokens(text: &str) -> usize {
    token_encoder().encode_ordinary(text).len()
}

pub fn token_encoder() -> &'static tiktoken_rs::CoreBPE {
    tiktoken_rs::bpe_for_tokenizer(tiktoken_rs::tokenizer::Tokenizer::O200kBase)
        .expect("Bundled O200k tokenizer")
}

pub fn token_excerpt(text: &str, budget: usize) -> String {
    let encoder = token_encoder();
    let tokens = encoder.encode_ordinary(text);
    if tokens.len() <= budget {
        return text.into();
    }
    if budget == 0 {
        return String::new();
    }
    let marker = "\n[excerpt clipped; retrieve original by message/call ID]\n";
    let marker_tokens = text_tokens(marker);
    let available = budget.saturating_sub(marker_tokens);
    let mut head = tokens[..if budget <= marker_tokens {
        budget
    } else {
        available.div_ceil(2)
    }]
        .to_vec();
    let head = loop {
        if let Ok(text) = encoder.decode(&head) {
            break text;
        }
        head.pop();
    };
    if budget <= marker_tokens {
        return head;
    }
    let mut tail = tokens[tokens.len() - available / 2..].to_vec();
    let tail = loop {
        if let Ok(text) = encoder.decode(&tail) {
            break text;
        }
        tail.remove(0);
    };
    let mut projected = format!("{head}{marker}{tail}");
    // Token joins can change segmentation. Preserve the strict configured content budget.
    while text_tokens(&projected) > budget {
        projected.pop();
    }
    projected
}
