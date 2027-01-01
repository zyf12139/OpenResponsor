use thiserror::Error;

pub const DEFAULT_MAX_EVENT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
    pub id: Option<String>,
    pub retry: Option<u64>,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SseError {
    #[error("SSE line or event exceeds the {0} byte limit")]
    EventTooLarge(usize),
    #[error("SSE line is not valid UTF-8")]
    InvalidUtf8,
}

/// Incremental Server-Sent Events decoder that tolerates arbitrary chunk boundaries.
#[derive(Debug)]
pub struct SseParser {
    buffer: Vec<u8>,
    event_type: Option<String>,
    data_lines: Vec<String>,
    id: Option<String>,
    retry: Option<u64>,
    current_event_bytes: usize,
    max_event_bytes: usize,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SseParser {
    pub fn new() -> Self {
        Self::with_limit(DEFAULT_MAX_EVENT_BYTES)
    }

    pub fn with_limit(max_event_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            event_type: None,
            data_lines: Vec::new(),
            id: None,
            retry: None,
            current_event_bytes: 0,
            max_event_bytes: max_event_bytes.max(1),
        }
    }

    pub fn reset(&mut self) {
        self.buffer.clear();
        self.reset_event();
    }

    fn reset_event(&mut self) {
        self.event_type = None;
        self.data_lines.clear();
        self.id = None;
        self.retry = None;
        self.current_event_bytes = 0;
    }

    /// Feed a raw byte chunk and return all complete events decoded so far.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, SseError> {
        if chunk.is_empty() {
            return Ok(Vec::new());
        }
        self.buffer.extend_from_slice(chunk);

        let mut lines: Vec<Vec<u8>> = Vec::new();
        while let Some(pos) = self.buffer.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = self.buffer.drain(..=pos).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            lines.push(line);
        }

        let mut events = Vec::new();
        for line in lines {
            self.process_line(&line, &mut events)?;
        }
        // Guard against an unterminated line growing without bound.
        if self.current_event_bytes + self.buffer.len() > self.max_event_bytes {
            return Err(SseError::EventTooLarge(self.max_event_bytes));
        }
        Ok(events)
    }

    /// Flush any buffered line and pending event at end of stream.
    pub fn finish(&mut self) -> Result<Vec<SseEvent>, SseError> {
        let mut events = Vec::new();
        if !self.buffer.is_empty() {
            let mut line = std::mem::take(&mut self.buffer);
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            self.process_line(&line, &mut events)?;
        }
        self.dispatch(&mut events);
        Ok(events)
    }

    fn process_line(&mut self, line: &[u8], events: &mut Vec<SseEvent>) -> Result<(), SseError> {
        if line.is_empty() {
            self.dispatch(events);
            return Ok(());
        }
        if line[0] == b':' {
            return Ok(());
        }
        self.current_event_bytes += line.len();
        if self.current_event_bytes > self.max_event_bytes {
            return Err(SseError::EventTooLarge(self.max_event_bytes));
        }

        let text = std::str::from_utf8(line).map_err(|_| SseError::InvalidUtf8)?;
        let (field, value) = match text.find(':') {
            Some(index) => {
                let value = &text[index + 1..];
                (&text[..index], value.strip_prefix(' ').unwrap_or(value))
            }
            None => (text, ""),
        };

        match field {
            "data" => self.data_lines.push(value.to_string()),
            "event" => self.event_type = Some(value.to_string()),
            "id" => {
                if !value.contains('\0') {
                    self.id = Some(value.to_string());
                }
            }
            "retry" => {
                if let Ok(ms) = value.parse::<u64>() {
                    self.retry = Some(ms);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn dispatch(&mut self, events: &mut Vec<SseEvent>) {
        if !self.data_lines.is_empty() {
            let data = self.data_lines.join("\n");
            events.push(SseEvent {
                event: self.event_type.take(),
                data,
                id: self.id.take(),
                retry: self.retry.take(),
            });
        }
        self.reset_event();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_all(parser: &mut SseParser, chunks: &[&[u8]]) -> Vec<SseEvent> {
        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(parser.feed(chunk).expect("feed"));
        }
        events.extend(parser.finish().expect("finish"));
        events
    }

    #[test]
    fn parses_simple_event() {
        let mut parser = SseParser::new();
        let events = feed_all(&mut parser, &[b"data: hello\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "hello");
        assert_eq!(events[0].event, None);
    }

    #[test]
    fn parses_multiline_data_and_crlf() {
        let mut parser = SseParser::new();
        let events = feed_all(
            &mut parser,
            &[b"event: message\r\ndata: line1\r\ndata: line2\r\n\r\n"],
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("message"));
        assert_eq!(events[0].data, "line1\nline2");
    }

    #[test]
    fn parses_split_chunks_and_utf8() {
        let payload = "data: 你好世界\n\n".as_bytes();
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        for byte in payload {
            events.extend(parser.feed(&[*byte]).expect("feed"));
        }
        events.extend(parser.finish().expect("finish"));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "你好世界");
    }

    #[test]
    fn ignores_comments_and_handles_multiple_events() {
        let mut parser = SseParser::new();
        let events = feed_all(
            &mut parser,
            &[b": keep-alive\ndata: one\n\ndata: two\n\ndata: [DONE]\n\n"],
        );
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].data, "one");
        assert_eq!(events[1].data, "two");
        assert_eq!(events[2].data, "[DONE]");
    }

    #[test]
    fn parses_id_and_retry_fields() {
        let mut parser = SseParser::new();
        let events = feed_all(&mut parser, &[b"id: 42\nretry: 1500\ndata: x\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id.as_deref(), Some("42"));
        assert_eq!(events[0].retry, Some(1500));
    }

    #[test]
    fn flushes_event_without_trailing_blank_line() {
        let mut parser = SseParser::new();
        let events = feed_all(&mut parser, &[b"data: last"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "last");
    }

    #[test]
    fn enforces_event_size_limit() {
        let mut parser = SseParser::with_limit(16);
        let result = parser.feed(b"data: this line is way too long\n");
        assert!(matches!(result, Err(SseError::EventTooLarge(16))));
    }

    #[test]
    fn large_chunk_with_multiple_small_events_is_accepted() {
        let chunk = b"data: 1234567890\n\ndata: 0987654321\n\n";
        assert!(chunk.len() > 25);
        let mut parser = SseParser::with_limit(25);
        let events = parser.feed(chunk).expect("each event fits the limit");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "1234567890");
        assert_eq!(events[1].data, "0987654321");
    }

    #[test]
    fn empty_data_line_still_dispatches_after_data() {
        let mut parser = SseParser::new();
        let events = feed_all(&mut parser, &[b"data:\ndata:\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "\n");
    }

    #[test]
    fn every_two_chunk_partition_decodes_the_same_event() {
        let payload = b"id: 7\r\nevent: message\r\ndata: hello\r\ndata: world\r\n\r\n";
        let expected = feed_all(&mut SseParser::new(), &[payload]);
        for split in 0..=payload.len() {
            let mut parser = SseParser::new();
            let events = feed_all(&mut parser, &[&payload[..split], &payload[split..]]);
            assert_eq!(events, expected, "split at byte {split}");
        }
    }

    #[test]
    fn rejects_invalid_utf8_and_oversized_unterminated_lines() {
        let mut parser = SseParser::new();
        assert_eq!(parser.feed(b"data: \xff\n"), Err(SseError::InvalidUtf8));

        let mut parser = SseParser::with_limit(10);
        assert_eq!(
            parser.feed(b"data: abc"),
            Ok(Vec::new()),
            "the line is still below the limit"
        );
        assert_eq!(parser.feed(b"def"), Err(SseError::EventTooLarge(10)));
    }
}
