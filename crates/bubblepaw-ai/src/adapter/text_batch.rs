//! Batching of streamed text for the listener. Shared by the HTTP adapters and
//! the extension provider.
use crate::{StreamCallback, StreamEvent};
use std::time::Duration;
use tokio::time::Instant;

/// Pending text reaches the listener at least this often while it streams.
pub(super) const FLUSH_INTERVAL: Duration = Duration::from_millis(75);
/// Pending text reaches the listener once it holds this many characters.
pub(super) const FLUSH_CHARS: usize = 512;

/// Collects text and thinking fragments and hands them to the listener in
/// batches. A batch holds one kind, so the listener sees both in streamed order.
pub struct TextBatch {
    listener: StreamCallback,
    pending: String,
    thinking: bool,
    chars: usize,
    since: Option<Instant>,
}

impl TextBatch {
    pub fn new(listener: StreamCallback) -> Self {
        Self {
            listener,
            pending: String::new(),
            thinking: false,
            chars: 0,
            since: None,
        }
    }

    /// Queue a text fragment; delivers at once when the batch is full or old enough.
    pub fn push(&mut self, fragment: &str) {
        self.queue(false, fragment);
    }

    /// Queue a fragment of readable thinking, as `push` does for text.
    pub fn push_thinking(&mut self, fragment: &str) {
        self.queue(true, fragment);
    }

    fn queue(&mut self, thinking: bool, fragment: &str) {
        if fragment.is_empty() {
            return;
        }
        if self.thinking != thinking {
            self.flush();
            self.thinking = thinking;
        }
        let since = *self.since.get_or_insert_with(Instant::now);
        self.pending.push_str(fragment);
        self.chars += fragment.chars().count();
        if self.chars >= FLUSH_CHARS || since.elapsed() >= FLUSH_INTERVAL {
            self.flush();
        }
    }

    /// When pending text is due for delivery, if any is pending.
    pub fn due(&self) -> Option<Instant> {
        self.since.map(|since| since + FLUSH_INTERVAL)
    }

    /// Deliver pending text now: at block ends, at the terminal event, on errors.
    pub fn flush(&mut self) {
        self.since = None;
        self.chars = 0;
        if !self.pending.is_empty() {
            let text = std::mem::take(&mut self.pending);
            (self.listener)(if self.thinking {
                StreamEvent::ThinkingDelta(&text)
            } else {
                StreamEvent::TextDelta(&text)
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn batches_by_char_limit_timer_and_kind_boundary() {
        let emitted = Arc::new(Mutex::new(Vec::<(bool, String)>::new()));
        let sink = emitted.clone();
        let cb: StreamCallback = Arc::new(move |ev| match ev {
            StreamEvent::TextDelta(t) => sink.lock().unwrap().push((false, t.to_owned())),
            StreamEvent::ThinkingDelta(t) => sink.lock().unwrap().push((true, t.to_owned())),
            _ => {}
        });
        let mut batch = TextBatch::new(cb);

        // Char limit (512 multibyte chars) flushes without waiting for the timer.
        for _ in 0..(FLUSH_CHARS - 1) {
            batch.push("猫");
        }
        assert!(emitted.lock().unwrap().is_empty());
        assert!(batch.due().is_some());
        batch.push("猫");
        assert!(batch.due().is_none());
        {
            let guard = emitted.lock().unwrap();
            assert_eq!(guard.len(), 1);
            assert!(!guard[0].0);
            assert_eq!(guard[0].1.chars().count(), FLUSH_CHARS);
        }

        // Timer flush after FLUSH_INTERVAL (75 ms) on next push.
        batch.push("a");
        assert!(batch.due().is_some());
        if let Some(past) = Instant::now().checked_sub(FLUSH_INTERVAL) {
            batch.since = Some(past);
        } else {
            std::thread::sleep(FLUSH_INTERVAL);
        }
        batch.push("b");
        assert_eq!(emitted.lock().unwrap().len(), 2);
        assert_eq!(emitted.lock().unwrap()[1], (false, "ab".into()));

        // Kind boundary flushes pending text before queuing thinking, then explicit flush.
        batch.push("hi");
        batch.push_thinking("hmm");
        assert_eq!(emitted.lock().unwrap().len(), 3);
        assert_eq!(emitted.lock().unwrap()[2], (false, "hi".into()));
        batch.flush();
        assert_eq!(emitted.lock().unwrap().len(), 4);
        assert_eq!(emitted.lock().unwrap()[3], (true, "hmm".into()));
    }
}
