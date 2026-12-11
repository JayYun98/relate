use std::io::{self, Write};
use std::net::SocketAddr;
use std::sync::mpsc::{sync_channel, SyncSender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::http::RequestHead;

const ENDPOINT_ENV: &str = "RELATE_HTTP_OTLP_ENDPOINT";
const TRACE_PATH: &str = "/v1/traces";
const QUERY_ROUTE: &str = "/db/{databaseName}/query/v2";
const SPAN_KIND_SERVER: u8 = 2;
const SPAN_STATUS_ERROR: u8 = 2;
const SPAN_STATUS_UNSET: u8 = 0;
const SAMPLED: u8 = 0x01;
const KNOWN_REMOTE_PARENT: u16 = 0x300;
const QUEUE_CAPACITY: usize = 128;
const EXPORT_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) struct Exporter(SyncSender<CompletedSpan>);

impl Exporter {
    pub(crate) fn from_env() -> Option<Self> {
        let endpoint = match std::env::var(ENDPOINT_ENV) {
            Ok(value) if value.trim().is_empty() => return None,
            Err(std::env::VarError::NotPresent) => return None,
            Ok(value) => loopback_endpoint(value.trim()),
            Err(std::env::VarError::NotUnicode(_)) => None,
        };
        let Some(endpoint) = endpoint else {
            let _ = writeln!(
                io::stderr(),
                "serve: {ENDPOINT_ENV} must be http://<loopback-ip>:<port>{TRACE_PATH}; tracing disabled"
            );
            return None;
        };
        match Self::spawn(endpoint) {
            Ok(exporter) => Some(exporter),
            Err(_) => {
                let _ = writeln!(
                    io::stderr(),
                    "serve: cannot start OTLP worker; tracing disabled"
                );
                None
            }
        }
    }

    fn spawn(endpoint: SocketAddr) -> io::Result<Self> {
        let (send, receive) = sync_channel::<CompletedSpan>(QUEUE_CAPACITY);
        std::thread::Builder::new()
            .name("relate-http-otlp".into())
            .spawn(move || {
                let url = format!("http://{endpoint}{TRACE_PATH}");
                let agent: ureq::Agent = ureq::Agent::config_builder()
                    .proxy(None)
                    .max_redirects(0)
                    .timeout_global(Some(EXPORT_TIMEOUT))
                    .build()
                    .into();
                for span in receive {
                    let _ = agent
                        .post(&url)
                        .header("content-type", "application/json")
                        .header("connection", "close")
                        .send(span.otlp_json().to_string());
                }
            })?;
        Ok(Self(send))
    }

    pub(crate) fn finish(&self, span: QuerySpan, result: &io::Result<QueryResponse>) {
        let _ = self.0.try_send(CompletedSpan {
            end_ns: span.start_ns + span.started.elapsed().as_nanos(),
            span,
            response: result.as_ref().ok().copied(),
        });
    }
}

fn loopback_endpoint(value: &str) -> Option<SocketAddr> {
    let addr: SocketAddr = value
        .strip_prefix("http://")?
        .strip_suffix(TRACE_PATH)?
        .parse()
        .ok()?;
    (addr.ip().is_loopback() && addr.port() != 0).then_some(addr)
}

pub(crate) struct RequestStart {
    unix: SystemTime,
    monotonic: Instant,
}

impl RequestStart {
    pub(crate) fn now() -> Self {
        Self {
            unix: SystemTime::now(),
            monotonic: Instant::now(),
        }
    }

    pub(crate) fn sampled_query(self, head: &RequestHead) -> Option<QuerySpan> {
        let mut parents = head
            .headers
            .iter()
            .filter(|(name, _)| name == "traceparent");
        let (_, value) = parents.next()?;
        if parents.next().is_some() {
            return None;
        }

        let parent = Parent::sampled(value)?;
        let mut bytes = [0; 8];
        getrandom::fill(&mut bytes).ok()?;
        let span_id = u64::from_be_bytes(bytes);
        if span_id == 0 || span_id == parent.span_id {
            return None;
        }
        Some(QuerySpan {
            parent,
            span_id,
            start_ns: self.unix.duration_since(UNIX_EPOCH).ok()?.as_nanos(),
            started: self.monotonic,
        })
    }
}

struct Parent {
    trace_id: u128,
    span_id: u64,
}

impl Parent {
    fn sampled(value: &str) -> Option<Self> {
        let mut fields = value.splitn(5, '-');
        let version = u8::from_str_radix(lower_hex(fields.next()?, 2)?, 16).ok()?;
        let trace_id = u128::from_str_radix(lower_hex(fields.next()?, 32)?, 16).ok()?;
        let span_id = u64::from_str_radix(lower_hex(fields.next()?, 16)?, 16).ok()?;
        let flags = u8::from_str_radix(lower_hex(fields.next()?, 2)?, 16).ok()?;
        if version == 0xff
            || (version == 0 && fields.next().is_some())
            || trace_id == 0
            || span_id == 0
            || flags & SAMPLED == 0
        {
            return None;
        }
        Some(Self { trace_id, span_id })
    }
}

fn lower_hex(value: &str, len: usize) -> Option<&str> {
    (value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(value)
}

pub(crate) struct QuerySpan {
    parent: Parent,
    span_id: u64,
    start_ns: u128,
    started: Instant,
}

#[derive(Clone, Copy)]
pub(crate) struct QueryResponse {
    pub(crate) status: u16,
    pub(crate) query_failed: bool,
}

struct CompletedSpan {
    span: QuerySpan,
    end_ns: u128,
    response: Option<QueryResponse>,
}

impl CompletedSpan {
    fn otlp_json(&self) -> Value {
        let mut attributes = vec![
            json!({"key": "http.request.method", "value": {"stringValue": "POST"}}),
            json!({"key": "http.route", "value": {"stringValue": QUERY_ROUTE}}),
        ];
        let error_type = match self.response {
            Some(response) => {
                attributes.push(json!({"key": "http.response.status_code",
                    "value": {"intValue": response.status.to_string()}}));
                response.query_failed.then_some("query_error")
            }
            None => Some("response_write_error"),
        };
        if let Some(error_type) = error_type {
            attributes.push(json!({"key": "error.type", "value": {"stringValue": error_type}}));
        }

        json!({"resourceSpans": [{
            "resource": {"attributes": [
                {"key": "service.name", "value": {"stringValue": "relate"}}
            ]},
            "scopeSpans": [{
                "scope": {"name": "relate-http"},
                "spans": [{
                    "name": format!("POST {QUERY_ROUTE}"),
                    "kind": SPAN_KIND_SERVER,
                    "traceId": format!("{:032x}", self.span.parent.trace_id),
                    "spanId": format!("{:016x}", self.span.span_id),
                    "parentSpanId": format!("{:016x}", self.span.parent.span_id),
                    "flags": KNOWN_REMOTE_PARENT | u16::from(SAMPLED),
                    "startTimeUnixNano": self.span.start_ns.to_string(),
                    "endTimeUnixNano": self.end_ns.to_string(),
                    "attributes": attributes,
                    "status": {"code": if error_type.is_some() { SPAN_STATUS_ERROR } else { SPAN_STATUS_UNSET }}
                }]
            }]
        }]})
    }
}
