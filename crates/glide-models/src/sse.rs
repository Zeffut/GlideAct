//! Minimal, allocation-light Server-Sent Events parser.
//!
//! Bytes are buffered until a full line is available, so multi-byte UTF-8
//! characters and lines split across network chunks are handled. Lines end with
//! `\n` or `\r\n`; an empty line dispatches the event. Comment lines (`:`) and
//! unknown fields (`id`, `retry`) are ignored.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// Value of the `event:` field, if any.
    pub event: Option<String>,
    /// `data:` lines joined with `\n`.
    pub data: String,
}

#[derive(Debug, Default)]
pub struct SseParser {
    buf: Vec<u8>,
    event: Option<String>,
    data: Option<String>,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk of bytes, returning every event completed by it.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        let mut out = Vec::new();
        self.buf.extend_from_slice(chunk);
        let mut start = 0;
        while let Some(pos) = self.buf[start..].iter().position(|&b| b == b'\n') {
            let end = start + pos;
            let mut line = &self.buf[start..end];
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            let line = String::from_utf8_lossy(line).into_owned();
            start = end + 1;
            if let Some(ev) = self.process_line(&line) {
                out.push(ev);
            }
        }
        self.buf.drain(..start);
        out
    }

    /// Flush at end of stream: a final event without a trailing blank line is
    /// still delivered.
    pub fn finish(&mut self) -> Option<SseEvent> {
        if !self.buf.is_empty() {
            let rest = std::mem::take(&mut self.buf);
            let mut line = String::from_utf8_lossy(&rest).into_owned();
            if line.ends_with('\r') {
                line.pop();
            }
            if let Some(ev) = self.process_line(&line) {
                return Some(ev);
            }
        }
        self.dispatch()
    }

    fn process_line(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            return self.dispatch();
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_string()),
            "data" => match &mut self.data {
                Some(d) => {
                    d.push('\n');
                    d.push_str(value);
                }
                None => self.data = Some(value.to_string()),
            },
            _ => {}
        }
        None
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        let event = self.event.take();
        // Per the spec, an event without data is not dispatched.
        let data = self.data.take()?;
        Some(SseEvent { event, data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_all(chunks: &[&[u8]]) -> Vec<SseEvent> {
        let mut p = SseParser::new();
        let mut out = Vec::new();
        for c in chunks {
            out.extend(p.push(c));
        }
        out.extend(p.finish());
        out
    }

    #[test]
    fn basic_events() {
        let evs = parse_all(&[b"event: a\ndata: 1\n\nevent: b\ndata: 2\n\n"]);
        assert_eq!(
            evs,
            vec![
                SseEvent {
                    event: Some("a".into()),
                    data: "1".into()
                },
                SseEvent {
                    event: Some("b".into()),
                    data: "2".into()
                },
            ]
        );
    }

    #[test]
    fn every_split_point_gives_same_result() {
        let src = "event: message_start\r\ndata: {\"x\":\"é\"}\r\n\r\n: keep-alive\n\ndata: a\ndata: b\n\ndata: [DONE]\n\n";
        let bytes = src.as_bytes();
        let expected = parse_all(&[bytes]);
        assert_eq!(expected.len(), 3);
        assert_eq!(expected[0].data, "{\"x\":\"é\"}");
        assert_eq!(
            expected[1],
            SseEvent {
                event: None,
                data: "a\nb".into()
            }
        );
        assert_eq!(expected[2].data, "[DONE]");
        for i in 0..bytes.len() {
            for j in i..bytes.len() {
                let got = parse_all(&[&bytes[..i], &bytes[i..j], &bytes[j..]]);
                assert_eq!(got, expected, "split at {i},{j}");
            }
        }
    }

    #[test]
    fn byte_by_byte() {
        let src = b"data: hello\n\ndata:world\n\n";
        let chunks: Vec<&[u8]> = src.chunks(1).collect();
        let evs = parse_all(&chunks);
        assert_eq!(
            evs.iter().map(|e| e.data.as_str()).collect::<Vec<_>>(),
            ["hello", "world"]
        );
    }

    #[test]
    fn trailing_event_without_blank_line() {
        let evs = parse_all(&[b"data: last"]);
        assert_eq!(
            evs,
            vec![SseEvent {
                event: None,
                data: "last".into()
            }]
        );
    }

    #[test]
    fn ignores_comments_and_unknown_fields() {
        let evs = parse_all(&[b": ping\nid: 3\nretry: 10\n\nevent: x\n\n"]);
        assert!(evs.is_empty());
    }
}
