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
                    .push_back(Err(Error::Model(format!("stream interrupted: {e}")))),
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
    let body = resp.text().await.unwrap_or_default();
    let body: String = body.chars().take(2000).collect();
    Error::Model(format!("{provider} HTTP {status}: {body}"))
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
