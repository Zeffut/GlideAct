//! Turns an HTTP SSE response into a stream of [`ModelEvent`]s.
//!
//! Provider-specific logic lives in a pure, synchronous [`Mapper`] state
//! machine; [`Pump`] glues it to the SSE parser and is shared by the async
//! driver and the tests.

use crate::sse::{SseEvent, SseParser};
use bytes::Bytes;
use futures::stream::{BoxStream, StreamExt};
use glide_core::model::ModelEvent;
use glide_core::{Error, Result};
use std::collections::VecDeque;
use std::time::Duration;

pub(crate) trait Mapper: Send + 'static {
    /// Handle one SSE event.
    fn on_event(&mut self, ev: &SseEvent) -> Result<Vec<ModelEvent>>;
    /// The HTTP body ended.
    fn on_end(&mut self) -> Result<Vec<ModelEvent>>;
}

pub(crate) struct Pump<M> {
    parser: SseParser,
    mapper: M,
    failed: bool,
}

impl<M: Mapper> Pump<M> {
    pub(crate) fn new(mapper: M) -> Self {
        Self {
            parser: SseParser::new(),
            mapper,
            failed: false,
        }
    }

    pub(crate) fn feed(&mut self, chunk: &[u8]) -> Vec<Result<ModelEvent>> {
        let events = self.parser.push(chunk);
        self.map(events)
    }

    pub(crate) fn end(&mut self) -> Vec<Result<ModelEvent>> {
        let events: Vec<_> = self.parser.finish().into_iter().collect();
        let mut out = self.map(events);
        if !self.failed {
            match self.mapper.on_end() {
                Ok(evs) => out.extend(evs.into_iter().map(Ok)),
                Err(e) => {
                    self.failed = true;
                    out.push(Err(e));
                }
            }
        }
        out
    }

    fn map(&mut self, events: Vec<SseEvent>) -> Vec<Result<ModelEvent>> {
        let mut out = Vec::new();
        for ev in events {
            if self.failed {
                break;
            }
            match self.mapper.on_event(&ev) {
                Ok(evs) => out.extend(evs.into_iter().map(Ok)),
                Err(e) => {
                    self.failed = true;
                    out.push(Err(e));
                }
            }
        }
        out
    }
}

struct DriverState<M> {
    body: BoxStream<'static, reqwest::Result<Bytes>>,
    pump: Pump<M>,
    pending: VecDeque<Result<ModelEvent>>,
    finished: bool,
}

/// Stream model events out of a successful (2xx) SSE response. The first error
/// ends the stream.
pub(crate) fn drive<M: Mapper>(
    resp: reqwest::Response,
    mapper: M,
) -> BoxStream<'static, Result<ModelEvent>> {
    let state = DriverState {
        body: resp.bytes_stream().boxed(),
        pump: Pump::new(mapper),
        pending: VecDeque::new(),
        finished: false,
    };
    futures::stream::unfold(state, |mut st| async move {
        loop {
            if let Some(ev) = st.pending.pop_front() {
                if ev.is_err() {
                    st.pending.clear();
                    st.finished = true;
                }
                return Some((ev, st));
            }
            if st.finished {
                return None;
            }
            match st.body.next().await {
                Some(Ok(chunk)) => st.pending.extend(st.pump.feed(&chunk)),
                Some(Err(e)) => st
                    .pending
                    .push_back(Err(Error::Connection(format!("stream interrupted: {e}")))),
                None => {
                    st.pending.extend(st.pump.end());
                    st.finished = true;
                }
            }
        }
    })
    .boxed()
}

/// Turn a non-2xx response into an error carrying (a truncated) body.
pub(crate) async fn error_for_status(provider: &str, resp: reqwest::Response) -> Error {
    let status = resp.status();
    let wait = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok()?.trim().parse::<f64>().ok())
        .and_then(|s| Duration::try_from_secs_f64(s).ok());
    let body = resp.text().await.unwrap_or_default();
    let body: String = body.chars().take(2000).collect();
    let text = format!("{provider} HTTP {status}: {body}");
    if status.as_u16() == 429 {
        let message = text;
        return Error::RateLimited { message, wait };
    }
    // Failing on their side, as opposed to a bad request or key.
    if status.is_server_error() {
        Error::Connection(text)
    } else {
        Error::Model(text)
    }
}

/// Parse tool-call arguments. Empty → `{}`. Invalid JSON is passed through as a
/// string so the agent can report the problem back to the model instead of
/// aborting the turn.
pub(crate) fn parse_args(raw: &str) -> serde_json::Value {
    if raw.trim().is_empty() {
        return serde_json::Value::Object(Default::default());
    }
    serde_json::from_str(raw).unwrap_or_else(|_| serde_json::Value::String(raw.to_string()))
}

#[cfg(test)]
pub(crate) fn run_fixture<M: Mapper>(mapper: M, chunks: &[&str]) -> Vec<Result<ModelEvent>> {
    let mut pump = Pump::new(mapper);
    let mut out = Vec::new();
    for c in chunks {
        out.extend(pump.feed(c.as_bytes()));
    }
    out.extend(pump.end());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    async fn answer(head: &'static str) -> Error {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut c, _) = server.accept().unwrap();
            let _ = c.read(&mut [0; 2048]);
            let _ = write!(c, "HTTP/1.1 {head}\r\ncontent-length: 4\r\n\r\nbody");
        });
        error_for_status("p", reqwest::get(url).await.unwrap()).await
    }

    #[tokio::test]
    async fn tells_limits_outages_and_mistakes_apart() {
        let e = answer("429 Too Many Requests\r\nretry-after: 7.5").await;
        let Error::RateLimited { message, wait } = e else {
            panic!("{e:?}");
        };
        assert!(message.contains("body"));
        assert_eq!(wait, Some(Duration::from_millis(7500)));
        let e = answer("429 Too Many Requests").await;
        assert!(matches!(e, Error::RateLimited { wait: None, .. }));
        assert!(matches!(answer("503 Down").await, Error::Connection(_)));
        assert!(matches!(answer("401 No").await, Error::Model(_)));
    }
}
