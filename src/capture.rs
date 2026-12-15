//! Response capture for the ledger.
//!
//! [`tee`] passes an upstream body through to the client unchanged while keeping
//! a copy; when the stream ends (or the client disconnects) the copy is handed to
//! a callback. [`extract`] then pulls the reply text and token usage out of that
//! copy, for OpenAI, Anthropic and Gemini wire formats, streamed (SSE) or not.

use axum::body::Bytes;
use futures_util::{Stream, StreamExt};
use serde_json::{Map, Value};

/// Responses larger than this are still passed through in full, but only this
/// much is kept for the ledger.
const MAX_CAPTURE_BYTES: usize = 16 * 1024 * 1024;

/// Wire format of a provider's responses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireFormat {
    OpenAi,
    Anthropic,
    Gemini,
}

/// What a finished response contained.
#[derive(Debug, Default)]
pub struct Captured {
    /// Concatenated reply text (not yet redacted).
    pub text: String,
    /// Usage normalized to `{prompt_tokens, completion_tokens, total_tokens}`.
    pub usage: Option<Value>,
    /// Usage exactly as the provider reported it (merged across stream events).
    pub raw_usage: Option<Value>,
    /// Model name reported by the provider, if any.
    pub model: Option<String>,
}

/// Passes `stream` through unchanged and calls `on_done` with everything that
/// went through (up to [`MAX_CAPTURE_BYTES`]) once the stream is dropped, which
/// happens both when it completes and when the client disconnects.
pub fn tee<S, E>(stream: S, on_done: impl FnOnce(Vec<u8>) + Send + 'static) -> impl Stream<Item = Result<Bytes, E>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    struct Sink {
        buf: Vec<u8>,
        on_done: Option<Box<dyn FnOnce(Vec<u8>) + Send>>,
    }
    impl Drop for Sink {
        fn drop(&mut self) {
            if let Some(f) = self.on_done.take() {
                f(std::mem::take(&mut self.buf));
            }
        }
    }

    let mut sink = Sink { buf: Vec::new(), on_done: Some(Box::new(on_done)) };
    stream.map(move |chunk| {
        if let Ok(ref bytes) = chunk {
            let room = MAX_CAPTURE_BYTES.saturating_sub(sink.buf.len());
            sink.buf.extend_from_slice(&bytes[..bytes.len().min(room)]);
        }
        chunk
    })
}

/// Extracts reply text and usage from a captured response body.
/// `is_sse` selects `data:`-line parsing; otherwise the body is one JSON value
/// (or a JSON array of chunks, as Gemini returns without `alt=sse`).
pub fn extract(format: WireFormat, body: &[u8], is_sse: bool) -> Captured {
    let mut acc = Accumulator::default();
    let text = String::from_utf8_lossy(body);
    if is_sse {
        for line in text.lines() {
            let Some(data) = line.strip_prefix("data:") else { continue };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(data) {
                acc.absorb(format, &v);
            }
        }
    } else if let Ok(v) = serde_json::from_str::<Value>(&text) {
        match v {
            Value::Array(items) => items.iter().for_each(|i| acc.absorb(format, i)),
            other => acc.absorb(format, &other),
        }
    }
    acc.finish(format)
}

/// Truncates to at most `max` characters, marking the cut.
pub fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((idx, _)) => format!("{}… [truncated]", &s[..idx]),
        None => s.to_string(),
    }
}

#[derive(Default)]
struct Accumulator {
    text: String,
    usage: Map<String, Value>,
    model: Option<String>,
}

impl Accumulator {
    fn merge_usage(&mut self, usage: Option<&Value>) {
        if let Some(Value::Object(u)) = usage {
            for (k, v) in u {
                if !v.is_null() {
                    self.usage.insert(k.clone(), v.clone());
                }
            }
        }
    }

    fn set_model(&mut self, v: Option<&Value>) {
        if let Some(m) = v.and_then(Value::as_str) {
            self.model = Some(m.to_string());
        }
    }

    fn absorb(&mut self, format: WireFormat, v: &Value) {
        match format {
            WireFormat::OpenAi => {
                self.set_model(v.get("model"));
                let choice = v.pointer("/choices/0");
                let content = choice
                    .and_then(|c| c.pointer("/message/content").or_else(|| c.pointer("/delta/content")))
                    .and_then(Value::as_str);
                if let Some(t) = content {
                    self.text.push_str(t);
                }
                self.merge_usage(v.get("usage"));
            }
            WireFormat::Anthropic => match v.get("type").and_then(Value::as_str) {
                Some("message") => {
                    self.set_model(v.get("model"));
                    for block in v.get("content").and_then(Value::as_array).into_iter().flatten() {
                        if block.get("type").and_then(Value::as_str) == Some("text") {
                            if let Some(t) = block.get("text").and_then(Value::as_str) {
                                self.text.push_str(t);
                            }
                        }
                    }
                    self.merge_usage(v.get("usage"));
                }
                Some("message_start") => {
                    self.set_model(v.pointer("/message/model"));
                    self.merge_usage(v.pointer("/message/usage"));
                }
                Some("content_block_delta") => {
                    if v.pointer("/delta/type").and_then(Value::as_str) == Some("text_delta") {
                        if let Some(t) = v.pointer("/delta/text").and_then(Value::as_str) {
                            self.text.push_str(t);
                        }
                    }
                }
                Some("message_delta") => self.merge_usage(v.get("usage")),
                _ => {}
            },
            WireFormat::Gemini => {
                self.set_model(v.get("modelVersion"));
                for part in v.pointer("/candidates/0/content/parts").and_then(Value::as_array).into_iter().flatten() {
                    if part.get("thought").and_then(Value::as_bool) == Some(true) {
                        continue;
                    }
                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                        self.text.push_str(t);
                    }
                }
                self.merge_usage(v.get("usageMetadata"));
            }
        }
    }

    fn finish(self, format: WireFormat) -> Captured {
        let raw = (!self.usage.is_empty()).then(|| Value::Object(self.usage.clone()));
        let n = |k: &str| self.usage.get(k).and_then(Value::as_i64).unwrap_or(0);
        let usage = raw.as_ref().map(|_| {
            let (prompt, completion, total) = match format {
                WireFormat::OpenAi => {
                    let (p, c) = (n("prompt_tokens"), n("completion_tokens"));
                    (p, c, if self.usage.contains_key("total_tokens") { n("total_tokens") } else { p + c })
                }
                WireFormat::Anthropic => {
                    let p = n("input_tokens") + n("cache_creation_input_tokens") + n("cache_read_input_tokens");
                    let c = n("output_tokens");
                    (p, c, p + c)
                }
                WireFormat::Gemini => {
                    let (p, c) = (n("promptTokenCount"), n("candidatesTokenCount") + n("thoughtsTokenCount"));
                    (p, c, if self.usage.contains_key("totalTokenCount") { n("totalTokenCount") } else { p + c })
                }
            };
            serde_json::json!({ "prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": total })
        });
        Captured { text: self.text, usage, raw_usage: raw, model: self.model }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;
    use std::sync::{Arc, Mutex};

    #[test]
    fn openai_stream_with_usage() {
        let body = concat!(
            "data: {\"model\":\"qwen\",\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":2,\"total_tokens\":9}}\n\n",
            "data: [DONE]\n\n",
        );
        let c = extract(WireFormat::OpenAi, body.as_bytes(), true);
        assert_eq!(c.text, "Hello");
        assert_eq!(c.model.as_deref(), Some("qwen"));
        assert_eq!(c.usage.unwrap()["total_tokens"], 9);
    }

    #[test]
    fn openai_json_response() {
        let body = r#"{"model":"m","choices":[{"message":{"content":"hi"}}],"usage":{"prompt_tokens":3,"completion_tokens":1}}"#;
        let c = extract(WireFormat::OpenAi, body.as_bytes(), false);
        assert_eq!(c.text, "hi");
        assert_eq!(c.usage.unwrap()["total_tokens"], 4);
    }

    #[test]
    fn anthropic_stream_merges_usage_across_events() {
        let body = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-x\",\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":90,\"output_tokens\":1}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi \"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"there\"}}\n\n",
            "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}\n\n",
        );
        let c = extract(WireFormat::Anthropic, body.as_bytes(), true);
        assert_eq!(c.text, "Hi there");
        assert_eq!(c.model.as_deref(), Some("claude-x"));
        let u = c.usage.unwrap();
        assert_eq!(u["prompt_tokens"], 100);
        assert_eq!(u["completion_tokens"], 42);
        assert_eq!(c.raw_usage.unwrap()["output_tokens"], 42);
    }

    #[test]
    fn anthropic_json_response() {
        let body = r#"{"type":"message","model":"claude-x","content":[{"type":"thinking","thinking":"x"},{"type":"text","text":"ok"}],"usage":{"input_tokens":5,"output_tokens":2}}"#;
        let c = extract(WireFormat::Anthropic, body.as_bytes(), false);
        assert_eq!(c.text, "ok");
        assert_eq!(c.usage.unwrap()["total_tokens"], 7);
    }

    #[test]
    fn gemini_sse_and_json_array() {
        let sse = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"plan\",\"thought\":true},{\"text\":\"A\"}]}}],\"modelVersion\":\"gemini-x\"}\r\n\r\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"B\"}]}}],\"usageMetadata\":{\"promptTokenCount\":4,\"candidatesTokenCount\":2,\"totalTokenCount\":6}}\r\n\r\n",
        );
        let c = extract(WireFormat::Gemini, sse.as_bytes(), true);
        assert_eq!(c.text, "AB");
        assert_eq!(c.model.as_deref(), Some("gemini-x"));
        assert_eq!(c.usage.unwrap()["total_tokens"], 6);

        let arr = r#"[{"candidates":[{"content":{"parts":[{"text":"x"}]}}]},{"candidates":[{"content":{"parts":[{"text":"y"}]}}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1}}]"#;
        let c = extract(WireFormat::Gemini, arr.as_bytes(), false);
        assert_eq!(c.text, "xy");
        assert_eq!(c.usage.unwrap()["total_tokens"], 2);
    }

    #[test]
    fn no_usage_reported_means_none() {
        let c = extract(WireFormat::OpenAi, b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n", true);
        assert!(c.usage.is_none());
    }

    #[test]
    fn clip_respects_char_boundaries() {
        assert_eq!(clip("abc", 5), "abc");
        assert_eq!(clip("žžžž", 2), "žž… [truncated]");
    }

    #[tokio::test]
    async fn tee_passes_through_and_reports_on_completion_and_on_drop() {
        let seen = Arc::new(Mutex::new(None));
        let s = seen.clone();
        let chunks = vec![Ok::<_, std::io::Error>(Bytes::from("ab")), Ok(Bytes::from("cd"))];
        let out: Vec<_> = tee(stream::iter(chunks), move |b| *s.lock().unwrap() = Some(b)).collect().await;
        assert_eq!(out.len(), 2);
        assert_eq!(seen.lock().unwrap().as_deref(), Some(&b"abcd"[..]));

        // Client disconnects after the first chunk: callback still fires with what was sent.
        let seen = Arc::new(Mutex::new(None));
        let s = seen.clone();
        let chunks = vec![Ok::<_, std::io::Error>(Bytes::from("ab")), Ok(Bytes::from("cd"))];
        let mut t = Box::pin(tee(stream::iter(chunks), move |b| *s.lock().unwrap() = Some(b)));
        let _ = t.next().await;
        drop(t);
        assert_eq!(seen.lock().unwrap().as_deref(), Some(&b"ab"[..]));
    }
}
