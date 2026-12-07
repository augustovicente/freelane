//! Response normalisation: remove model-family wrapper artefacts before the
//! caller sees them.
//!
//! Some families wrap their settled answer in pseudo-XML (`<final_answer>`).
//! When the model deliberates twice the blocks stack, and the caller receives
//! both. The tags are an implementation detail of the model family, not part of
//! the contract, so they are stripped here — for non-streamed JSON and for SSE
//! streams alike — without rewriting anything inside the block.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::body::Bytes;
use futures_util::Stream;
use serde_json::Value;

use crate::provider::ByteStream;

/// Default wrapper tags. `answer` and `response` are the other names observed
/// from Copilot-family models.
pub const DEFAULT_WRAPPER_TAGS: &[&str] = &["final_answer", "answer", "response"];

/// Tags that are considered wrappers when no `[responses]` list is configured.
pub fn default_tags() -> Vec<String> {
    DEFAULT_WRAPPER_TAGS
        .iter()
        .map(|tag| (*tag).to_owned())
        .collect()
}

#[derive(Debug, Clone)]
struct Block {
    start: usize,
    content_start: usize,
    content_end: usize,
    end: usize,
}

/// Strip wrapper tags from one assistant content string. Returns `None` when
/// nothing changed, so callers can avoid re-encoding an untouched reply.
///
/// If several blocks are present, the last one wins. Its inner text is returned
/// verbatim; surrounding prose and earlier blocks are discarded because they
/// are part of the model's deliberation, not its answer.
pub fn strip_content(text: &str, tags: &[String]) -> Option<String> {
    let lowered_tags = tags
        .iter()
        .map(|tag| tag.trim().to_ascii_lowercase())
        .filter(|tag| !tag.is_empty())
        .collect::<Vec<_>>();
    let blocks = find_blocks(text, &lowered_tags);
    let last = blocks
        .into_iter()
        .max_by(|left, right| left.end.cmp(&right.end).then(right.start.cmp(&left.start)))?;
    Some(strip_nested(
        &text[last.content_start..last.content_end],
        &lowered_tags,
    ))
}

fn strip_nested(content: &str, tags: &[String]) -> String {
    // A model that deliberated inside a block can nest another block. Strip
    // those too, but preserve everything else byte-for-byte.
    let blocks = find_blocks(content, tags);
    let Some(last) = blocks
        .into_iter()
        .max_by(|left, right| left.end.cmp(&right.end).then(right.start.cmp(&left.start)))
    else {
        return content.to_owned();
    };
    strip_nested(&content[last.content_start..last.content_end], tags)
}

fn find_blocks(text: &str, tags: &[String]) -> Vec<Block> {
    if tags.is_empty() || !text.contains('<') {
        return Vec::new();
    }
    let ignored = ignored_ranges(text);
    let mut stack: Vec<(String, usize, usize)> = Vec::new();
    let mut blocks = Vec::new();
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'<'
            || ignored
                .iter()
                .any(|(start, end)| (*start..*end).contains(&index))
        {
            index += 1;
            continue;
        }
        let mut matched = false;
        for tag in tags {
            let open = format!("<{tag}>");
            let close = format!("</{tag}>");
            if let Some(end) = match_tag(text, index, &open) {
                stack.push((tag.clone(), index, end));
                index = end;
                matched = true;
                break;
            }
            if let Some(end) = match_tag(text, index, &close) {
                if let Some(position) = stack.iter().rposition(|(name, _, _)| name == tag) {
                    let (_, start, content_start) = stack.remove(position);
                    blocks.push(Block {
                        start,
                        content_start,
                        content_end: index,
                        end,
                    });
                }
                index = end;
                matched = true;
                break;
            }
        }
        if !matched {
            index += 1;
        }
    }
    blocks
}

fn match_tag(text: &str, start: usize, pattern: &str) -> Option<usize> {
    let end = start.checked_add(pattern.len())?;
    let slice = text.get(start..end)?;
    slice.eq_ignore_ascii_case(pattern).then_some(end)
}

/// Code fences and inline code are never rewritten: a reply may legitimately
/// mention `<final_answer>` as literal text.
fn ignored_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = fenced_ranges(text);
    let fences = ranges.clone();
    let mut open: Option<(usize, usize)> = None;
    for (index, character) in text.char_indices() {
        if fences
            .iter()
            .any(|(start, end)| (*start..*end).contains(&index))
        {
            continue;
        }
        if character != '`' {
            continue;
        }
        let run = text[index..].chars().take_while(|c| *c == '`').count();
        match open {
            None => open = Some((index, run)),
            Some((start, expected)) if expected == run => {
                ranges.push((start, index + run));
                open = None;
            }
            Some(_) => {}
        }
    }
    if let Some((start, _)) = open {
        ranges.push((start, text.len()));
    }
    ranges.sort_unstable();
    ranges
}

fn fenced_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut open: Option<(usize, char)> = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let marker = trimmed.chars().next().filter(|c| *c == '`' || *c == '~');
        let run = marker.map_or(0, |marker| {
            trimmed.chars().take_while(|c| *c == marker).count()
        });
        match open {
            None if run >= 3 => open = Some((offset, marker.expect("marker"))),
            Some((start, expected)) if marker == Some(expected) && run >= 3 => {
                ranges.push((start, offset + line.len()));
                open = None;
            }
            _ => {}
        }
        offset += line.len();
    }
    if let Some((start, _)) = open {
        ranges.push((start, text.len()));
    }
    ranges
}

/// Rewrite a complete non-streamed JSON body, but only when a wrapper tag is
/// actually present. Untouched replies are returned as the original bytes and
/// never parsed, which keeps the common path allocation-light.
pub fn strip_json_body(bytes: &[u8], tags: &[String]) -> Option<Vec<u8>> {
    if !mentions_tag(bytes, tags) {
        return None;
    }
    let mut value: Value = serde_json::from_slice(bytes).ok()?;
    if !strip_value(&mut value, tags) {
        return None;
    }
    serde_json::to_vec(&value).ok()
}

fn strip_value(value: &mut Value, tags: &[String]) -> bool {
    let mut changed = false;
    let Some(choices) = value.get_mut("choices").and_then(Value::as_array_mut) else {
        return false;
    };
    for choice in choices {
        if let Some(message) = choice.get_mut("message") {
            changed |= strip_field(message, "content", tags);
            changed |= strip_field(message, "reasoning_content", tags);
        }
        if let Some(delta) = choice.get_mut("delta") {
            changed |= strip_field(delta, "content", tags);
            changed |= strip_field(delta, "reasoning_content", tags);
        }
        changed |= strip_field(choice, "text", tags);
    }
    changed
}

fn strip_field(object: &mut Value, field: &str, tags: &[String]) -> bool {
    let Some(content) = object.get_mut(field) else {
        return false;
    };
    strip_content_value(content, tags)
}

fn strip_content_value(content: &mut Value, tags: &[String]) -> bool {
    if let Some(text) = content.as_str() {
        if let Some(stripped) = strip_content(text, tags) {
            if stripped != text {
                *content = Value::String(stripped);
                return true;
            }
        }
        return false;
    }
    if let Some(parts) = content.as_array_mut() {
        let mut changed = false;
        for part in parts {
            changed |= strip_field(part, "text", tags);
        }
        return changed;
    }
    false
}

/// Rewrite a complete SSE body: concatenate each choice's content, keep only
/// the last wrapper block, then place the settled text in the first content
/// event and blank the rest. Structure, usage and finish reasons are preserved.
pub fn strip_sse_body(bytes: &[u8], tags: &[String]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut events = split_events(text);
    let mut contents: std::collections::HashMap<u64, String> = std::collections::HashMap::new();
    let mut parsed: Vec<Option<Value>> = Vec::with_capacity(events.len());
    for event in &events {
        let Some(value) = event_json(event) else {
            parsed.push(None);
            continue;
        };
        if let Some(choices) = value.get("choices").and_then(Value::as_array) {
            for (position, choice) in choices.iter().enumerate() {
                let index = choice
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(position as u64);
                if let Some(content) = choice
                    .get("delta")
                    .and_then(|delta| delta.get("content"))
                    .or_else(|| {
                        choice
                            .get("message")
                            .and_then(|message| message.get("content"))
                    })
                    .and_then(Value::as_str)
                {
                    contents.entry(index).or_default().push_str(content);
                }
            }
        }
        parsed.push(Some(value));
    }
    if contents.is_empty() {
        return None;
    }

    let mut settled = std::collections::HashMap::new();
    let mut changed = false;
    for (index, content) in &contents {
        match strip_content(content, tags) {
            Some(stripped) => {
                changed = true;
                settled.insert(*index, stripped);
            }
            None => {
                settled.insert(*index, content.clone());
            }
        }
    }
    if !changed {
        return None;
    }

    let mut emitted: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut output = String::with_capacity(text.len());
    for (position, event) in events.drain(..).enumerate() {
        let Some(mut value) = parsed.get_mut(position).and_then(Option::take) else {
            output.push_str(&event);
            continue;
        };
        let mut event_changed = false;
        if let Some(choices) = value.get_mut("choices").and_then(Value::as_array_mut) {
            for (choice_position, choice) in choices.iter_mut().enumerate() {
                let index = choice
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(choice_position as u64);
                let Some(settled_text) = settled.get(&index) else {
                    continue;
                };
                let Some(content) = choice
                    .get_mut("delta")
                    .and_then(|delta| delta.get_mut("content"))
                else {
                    continue;
                };
                if content.is_string() {
                    let replacement = if emitted.insert(index) {
                        settled_text.clone()
                    } else {
                        String::new()
                    };
                    *content = Value::String(replacement);
                    event_changed = true;
                }
            }
        }
        if event_changed {
            match serde_json::to_string(&value) {
                Ok(serialized) => {
                    output.push_str(&rewrite_event(&event, &serialized));
                }
                Err(_) => output.push_str(&event),
            }
        } else {
            output.push_str(&event);
        }
    }
    Some(output.into_bytes())
}

/// Replace only the JSON payload of one SSE event, preserving `event:` lines
/// and the trailing blank line.
fn rewrite_event(event: &str, payload: &str) -> String {
    let mut output = String::new();
    for line in event.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        if let Some(rest) = trimmed.strip_prefix("data:") {
            let _ = rest;
            output.push_str("data: ");
            output.push_str(payload);
        } else {
            output.push_str(trimmed);
        }
        let ending = if line.ends_with("\r\n") {
            "\r\n"
        } else if line.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        output.push_str(ending);
    }
    output
}

fn split_events(text: &str) -> Vec<String> {
    let mut events = Vec::new();
    let mut start = 0;
    let mut index = 0;
    let bytes = text.as_bytes();
    while index < bytes.len() {
        let separator = if bytes.get(index..index + 4) == Some(b"\r\n\r\n") {
            4
        } else if bytes.get(index..index + 2) == Some(b"\n\n") {
            2
        } else {
            index += 1;
            continue;
        };
        events.push(text[start..index + separator].to_owned());
        index += separator;
        start = index;
    }
    if start < text.len() {
        events.push(text[start..].to_owned());
    }
    events
}

fn event_json(event: &str) -> Option<Value> {
    let mut data = String::new();
    for line in event.lines() {
        let Some(rest) = line.trim().strip_prefix("data:") else {
            continue;
        };
        let rest = rest.trim();
        if rest.is_empty() || rest == "[DONE]" {
            continue;
        }
        if !data.is_empty() {
            data.push('\n');
        }
        data.push_str(rest);
    }
    if data.is_empty() {
        return None;
    }
    serde_json::from_str(&data).ok()
}

fn mentions_tag(bytes: &[u8], tags: &[String]) -> bool {
    if tags.is_empty() {
        return false;
    }
    let lower = bytes.to_ascii_lowercase();
    tags.iter().any(|tag| {
        let tag = tag.trim().to_ascii_lowercase();
        !tag.is_empty()
            && lower
                .windows(tag.len() + 1)
                .any(|window| window[0] == b'<' && &window[1..] == tag.as_bytes())
    })
}

/// A stream adapter that leaves ordinary streams untouched and buffers only
/// when a wrapper is actually observed. A wrapper may straddle chunk
/// boundaries, so detection deliberately looks at prefixes of the tag.
pub struct WrapperStream {
    inner: ByteStream,
    tags: Vec<String>,
    buffer: Vec<u8>,
    mode: Mode,
    finished: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Detecting,
    Passthrough,
    Buffering,
}

impl WrapperStream {
    pub fn new(inner: ByteStream, tags: Vec<String>) -> Self {
        Self {
            inner,
            tags,
            buffer: Vec::new(),
            mode: Mode::Detecting,
            finished: false,
        }
    }
}

impl Stream for WrapperStream {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.finished {
            return Poll::Ready(None);
        }
        loop {
            match this.inner.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => match this.mode {
                    Mode::Passthrough => {
                        if contains_tag_start(&chunk, &this.tags)
                            || ends_with_partial_tag(&chunk, &this.tags)
                        {
                            this.buffer.extend_from_slice(&chunk);
                            this.mode = Mode::Buffering;
                        } else {
                            return Poll::Ready(Some(Ok(chunk)));
                        }
                    }
                    Mode::Detecting => {
                        if contains_tag_start(&chunk, &this.tags) {
                            this.buffer.extend_from_slice(&chunk);
                            this.mode = Mode::Buffering;
                        } else if ends_with_partial_tag(&chunk, &this.tags) {
                            this.buffer.extend_from_slice(&chunk);
                        } else if this.buffer.is_empty() {
                            this.mode = Mode::Passthrough;
                            return Poll::Ready(Some(Ok(chunk)));
                        } else {
                            this.buffer.extend_from_slice(&chunk);
                            let flushed = std::mem::take(&mut this.buffer);
                            this.mode = Mode::Passthrough;
                            return Poll::Ready(Some(Ok(Bytes::from(flushed))));
                        }
                    }
                    Mode::Buffering => this.buffer.extend_from_slice(&chunk),
                },
                Poll::Ready(Some(Err(error))) => {
                    this.finished = true;
                    return Poll::Ready(Some(Err(error)));
                }
                Poll::Ready(None) => {
                    this.finished = true;
                    let buffered = std::mem::take(&mut this.buffer);
                    if buffered.is_empty() {
                        return Poll::Ready(None);
                    }
                    let normalized = if this.mode == Mode::Buffering
                        || contains_tag_start(&buffered, &this.tags)
                    {
                        normalize_body(&buffered, &this.tags).unwrap_or(buffered)
                    } else {
                        buffered
                    };
                    return Poll::Ready(Some(Ok(Bytes::from(normalized))));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

fn ends_with_partial_tag(bytes: &[u8], tags: &[String]) -> bool {
    for tag in tags {
        let full = format!("<{}>", tag.trim().to_ascii_lowercase());
        let full = full.as_bytes();
        for length in 1..full.len() {
            if bytes.len() < length {
                continue;
            }
            let tail = &bytes[bytes.len() - length..];
            if tail.eq_ignore_ascii_case(&full[..length]) {
                return true;
            }
        }
    }
    false
}

fn contains_tag_start(bytes: &[u8], tags: &[String]) -> bool {
    if tags.is_empty() {
        return false;
    }
    let lower = bytes.to_ascii_lowercase();
    for (index, byte) in lower.iter().enumerate() {
        if *byte != b'<' {
            continue;
        }
        for tag in tags {
            let tag = tag.trim().as_bytes();
            if tag.is_empty() {
                continue;
            }
            let mut matched = 0;
            while matched < tag.len()
                && index + 1 + matched < lower.len()
                && lower[index + 1 + matched] == tag[matched]
            {
                matched += 1;
            }
            let remaining = lower.len().saturating_sub(index + 1);
            // A complete tag, a long enough prefix (a wrapper split across SSE
            // content events), or a prefix that reaches the end of the buffer.
            if matched == tag.len() || matched >= 4 || (matched > 0 && matched == remaining) {
                return true;
            }
        }
    }
    false
}

/// Normalise a complete body of either kind. `None` means "leave unchanged".
pub fn normalize_body(bytes: &[u8], tags: &[String]) -> Option<Vec<u8>> {
    let first = bytes.iter().find(|byte| !byte.is_ascii_whitespace());
    if first == Some(&b'{') {
        strip_json_body(bytes, tags)
    } else {
        strip_sse_body(bytes, tags)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags() -> Vec<String> {
        default_tags()
    }

    #[test]
    fn stacked_blocks_collapse_to_the_last_and_keep_the_text_verbatim() {
        let text = "<final_answer>first, unsent</final_answer>\n\
                    Some deliberation\n\
                    <final_answer>42 — the answer.</final_answer>";
        assert_eq!(
            strip_content(text, &tags()).as_deref(),
            Some("42 — the answer.")
        );
    }

    #[test]
    fn a_code_fence_that_mentions_a_tag_is_untouched() {
        let text = "Use the wrapper like this:\n```xml\n<final_answer>hello</final_answer>\n```\n";
        assert_eq!(strip_content(text, &tags()), None);
    }

    #[test]
    fn inline_code_and_plain_mentions_are_untouched() {
        assert_eq!(
            strip_content("the `<final_answer>` tag is optional", &tags()),
            None
        );
        assert_eq!(
            strip_content("the final_answer tag is optional", &tags()),
            None
        );
    }

    #[test]
    fn nested_blocks_also_collapse() {
        let text = "<final_answer><final_answer>settled</final_answer></final_answer>";
        assert_eq!(strip_content(text, &tags()).as_deref(), Some("settled"));
    }

    #[test]
    fn non_streamed_json_is_rewritten_without_touching_other_fields() {
        let body = serde_json::to_vec(&serde_json::json!({
            "id": "x",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "<final_answer>a</final_answer>"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2}
        }))
        .expect("json");
        let rewritten = strip_json_body(&body, &tags()).expect("changed");
        let value: Value = serde_json::from_slice(&rewritten).expect("json");
        assert_eq!(value["choices"][0]["message"]["content"], "a");
        assert_eq!(value["usage"]["completion_tokens"], 2);
    }

    #[test]
    fn a_stream_with_a_wrapper_split_across_events_is_stripped() {
        let body = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"<final_\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer>ok</final_answer>\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\
             \"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\n",
            "data: [DONE]\n\n"
        );
        let rewritten = strip_sse_body(body.as_bytes(), &tags()).expect("changed");
        let text = String::from_utf8(rewritten).expect("utf8");
        assert!(!text.contains("<final_"), "{text}");
        assert!(text.contains("\"content\":\"ok\""), "{text}");
        assert!(text.contains("\"usage\""), "{text}");
    }
}
