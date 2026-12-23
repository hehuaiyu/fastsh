//! Best-effort MCP diagnostics. Never send commands, response bodies or session input to disk.
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use rmcp::model::RequestId;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncWrite;
use tokio::sync::{mpsc, oneshot};

use crate::metrics;

const MAX_BYTES: u64 = 2 * 1024 * 1024;
const HEADER_BYTES: usize = 8192;
const MAX_STRING_ID_CHARS: usize = 128;

fn format_req_id(id: &RequestId) -> Value {
    match id {
        RequestId::Number(n) => Value::from(*n),
        RequestId::String(s) => {
            if s.chars().count() <= MAX_STRING_ID_CHARS {
                Value::String(s.to_string())
            } else {
                let mut truncated: String = s.chars().take(MAX_STRING_ID_CHARS).collect();
                truncated.push('…');
                Value::String(truncated)
            }
        }
    }
}

fn trace_enabled_from(trace_env: Option<&str>, metrics_enabled: bool) -> bool {
    match trace_env.map(str::trim) {
        Some("0") | Some("false") | Some("FALSE") | Some("no") => false,
        Some(v) if !v.is_empty() => true,
        _ => metrics_enabled,
    }
}

enum Message {
    Event(Value),
    Drain(oneshot::Sender<()>),
}

#[derive(Clone, Default)]
pub(crate) struct Trace(Option<mpsc::Sender<Message>>);

impl Trace {
    pub(crate) fn from_env() -> Self {
        let trace_env = std::env::var("FASTSH_MCP_TRACE").ok();
        if !trace_enabled_from(trace_env.as_deref(), metrics::metrics_enabled()) {
            return Self::default();
        }
        let path = std::env::var_os("FASTSH_MCP_TRACE_PATH")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| metrics::metrics_path().with_file_name("mcp-trace.jsonl"));
        Self::at_path(path)
    }

    pub(crate) fn at_path(path: PathBuf) -> Self {
        let (tx, mut rx) = mpsc::channel(256);
        let worker = std::thread::Builder::new()
            .name("mcp-trace".into())
            .spawn(move || {
                while let Some(msg) = rx.blocking_recv() {
                    match msg {
                        Message::Event(event) => {
                            let _ = append(&path, event);
                        }
                        Message::Drain(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            });
        Self(worker.ok().map(|_| tx))
    }

    // Only on shutdown. A slow or broken log volume must not hold up exit.
    pub(crate) async fn drain(&self) {
        if let Some(tx) = &self.0 {
            let (ack, rx) = oneshot::channel();
            let _ = tokio::time::timeout(Duration::from_millis(500), async {
                if tx.send(Message::Drain(ack)).await.is_ok() {
                    let _ = rx.await;
                }
            })
            .await;
        }
    }

    fn emit(&self, mut event: Value) {
        if let Some(tx) = &self.0 {
            event["ts"] = metrics::now_unix_ms().into();
            event["pid"] = std::process::id().into();
            let _ = tx.try_send(Message::Event(event));
        }
    }

    pub(crate) fn enter<'a>(
        &'a self,
        id: &RequestId,
        client: &str,
        tool: &'static str,
        timeout_ms: Option<u64>,
        preview: impl FnOnce() -> String,
    ) -> Request<'a> {
        let start = Instant::now();
        let req_id = self.0.as_ref().map(|_| format_req_id(id));
        if let Some(id) = &req_id {
            self.emit(json!({
                "event": "req_enter", "req_id": id, "client": client, "tool": tool,
                "timeout_ms": timeout_ms, "preview": preview().chars().take(120).collect::<String>(),
            }));
        }
        Request {
            trace: self,
            req_id,
            tool,
            start,
        }
    }
}

pub(crate) struct Request<'a> {
    trace: &'a Trace,
    req_id: Option<Value>,
    tool: &'static str,
    start: Instant,
}

impl Request<'_> {
    pub(crate) fn done(self, event: &metrics::MetricEvent) {
        self.finish(
            event.sent_b,
            event.failed > 0,
            event.timed_out > 0,
            event.cancelled,
        );
    }

    pub(crate) fn finish(self, sent_b: u64, failed: bool, timed_out: bool, cancelled: bool) {
        if let Some(id) = self.req_id {
            self.trace.emit(json!({
                "event": "req_done", "req_id": id, "tool": self.tool,
                "ms": self.start.elapsed().as_millis() as u64, "sent_b": sent_b,
                "failed": failed, "timed_out": timed_out, "cancelled": cancelled,
            }));
        }
    }
}

pub(crate) fn preview(cmd: &str) -> String {
    let end = crate::output::floor_char_boundary(cmd, cmd.len().min(512));
    metrics::extract_primary_ops(&cmd[..end]).join(" | ")
}

fn append(path: &Path, event: Value) -> io::Result<()> {
    let mut line = serde_json::to_vec(&event)?;
    line.push(b'\n');
    if line.len() as u64 > MAX_BYTES / 2 {
        return Ok(());
    }
    // Share the ledger's cross-process lock protocol, with a separate lock for this path.
    let Some(_lock) = metrics::acquire_ledger_lock(path, true) else {
        return Ok(());
    };
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(path)?;
    if file.metadata()?.len() + line.len() as u64 <= MAX_BYTES {
        return file.write_all(&line);
    }

    // Keep complete recent lines and append the new record in the same atomic replacement.
    file.seek(SeekFrom::End(-((MAX_BYTES / 2) as i64)))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    drop(file);
    let begin = memchr::memchr(b'\n', &tail).map_or(tail.len(), |n| n + 1);
    let end = memchr::memrchr(b'\n', &tail).map_or(tail.len(), |n| n + 1);
    tail.truncate(end);
    tail.extend_from_slice(&line);
    crate::atomic_fs::write_atomic_safe(path, &tail[begin..], None, false)?;
    Ok(())
}

#[derive(Deserialize)]
struct Response {
    id: RequestId,
    #[serde(rename = "result", alias = "error")]
    _payload: serde::de::IgnoredAny,
}

// rmcp 3.12 emits jsonrpc, id, result/error in that order. Inspect just the envelope
// even for multi-MiB outputs. Accept other field orders for complete small frames.
fn response_id(header: &[u8]) -> Option<Value> {
    if let Some(rest) = header.strip_prefix(br#"{"jsonrpc":"2.0","id":"#) {
        let mut ids = serde_json::Deserializer::from_slice(rest).into_iter::<RequestId>();
        if let Some(Ok(id)) = ids.next() {
            let tail = &rest[ids.byte_offset()..];
            if tail.starts_with(br#","result":"#) || tail.starts_with(br#","error":"#) {
                return Some(format_req_id(&id));
            }
        }
    }
    serde_json::from_slice::<Response>(header)
        .ok()
        .map(|r| format_req_id(&r.id))
}

pub(crate) struct TracingStdout<W> {
    inner: W,
    trace: Trace,
    header: Vec<u8>,
    bytes: usize,
    pending: Vec<(Value, usize)>,
}

impl<W> TracingStdout<W> {
    pub(crate) fn new(inner: W, trace: Trace) -> Self {
        Self {
            inner,
            trace,
            header: Vec::new(),
            bytes: 0,
            pending: Vec::new(),
        }
    }

    fn written(&mut self, buf: &[u8]) {
        if self.trace.0.is_none() {
            return;
        }
        for part in buf.split_inclusive(|&b| b == b'\n') {
            self.bytes += part.len();
            self.header
                .extend_from_slice(&part[..part.len().min(HEADER_BYTES - self.header.len())]);
            if part.ends_with(b"\n") {
                if let Some(id) = response_id(&self.header) {
                    self.pending.push((id, self.bytes));
                }
                self.bytes = 0;
                self.header.clear();
            }
        }
    }

    fn error(&mut self, op: &str, err: &io::Error, unwritten: &[u8]) {
        if self.trace.0.is_none() {
            return;
        }
        let report = |id: Option<Value>| {
            self.trace.emit(json!({
                "event": "wire_error", "req_id": id, "op": op,
                "kind": format!("{:?}", err.kind()), "os_error": err.raw_os_error(),
            }));
        };
        if self.pending.is_empty() || !unwritten.is_empty() {
            let mut header = self.header.clone();
            header.extend_from_slice(&unwritten[..unwritten.len().min(HEADER_BYTES - header.len())]);
            report(response_id(&header));
        }
        for (id, _) in self.pending.drain(..) {
            report(Some(id));
        }
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for TracingStdout<W> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, buf);
        match &result {
            Poll::Ready(Ok(n)) => self.written(&buf[..*n]),
            Poll::Ready(Err(e)) => self.error("write", e, buf),
            Poll::Pending => {}
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        let result = Pin::new(&mut this.inner).poll_flush(cx);
        match &result {
            Poll::Ready(Ok(())) => {
                for (id, bytes) in this.pending.drain(..) {
                    this.trace
                        .emit(json!({"event": "wire_flushed", "req_id": id, "bytes": bytes}));
                }
            }
            Poll::Ready(Err(e)) => this.error("flush", e, &[]),
            Poll::Pending => {}
        }
        result
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn next_event(rx: &mut mpsc::Receiver<Message>) -> Value {
        let Message::Event(event) = rx.try_recv().unwrap() else {
            panic!("expected a trace event");
        };
        event
    }

    #[tokio::test]
    async fn partial_writes_multiple_frames_and_notifications_only_log_after_flush() {
        let (tx, mut rx) = mpsc::channel(8);
        let (writer, mut reader) = tokio::io::duplex(16);
        let mut out = TracingStdout::new(writer, Trace(Some(tx)));
        let first = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":12,\"result\":\"{}\"}}\n",
            "a".repeat(32_000)
        );
        let notice = "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"id\":99}}\n";
        let error = "{\"jsonrpc\":\"2.0\",\"id\":\"a\\\"b\",\"error\":{\"code\":1}}\n";
        let last = "{\"jsonrpc\":\"2.0\",\"id\":77,\"result\":null}\n";
        let n = out.write(first.as_bytes()).await.unwrap();
        assert!(n < first.len());
        out.flush().await.unwrap();
        assert!(rx.try_recv().is_err());
        let bytes = format!("{first}{notice}{error}{last}").into_bytes();
        let mut read = vec![0; bytes.len()];
        let (written, received) = tokio::join!(out.write_all(&bytes[n..]), reader.read_exact(&mut read));
        written.unwrap();
        received.unwrap();
        assert_eq!(read, bytes);
        assert!(rx.try_recv().is_err());
        out.flush().await.unwrap();
        out.flush().await.unwrap();
        for (id, len) in [(json!(12), first.len()), (json!("a\"b"), error.len()), (json!(77), last.len())] {
            let event = next_event(&mut rx);
            assert_eq!(event["event"], "wire_flushed");
            assert_eq!(event["req_id"], id);
            assert_eq!(event["bytes"], len);
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn req_id_preserves_type_truncates_long_strings_and_honors_no_metrics() {
        assert_eq!(format_req_id(&RequestId::Number(77)), json!(77));
        assert_eq!(format_req_id(&RequestId::String("77".into())), json!("77"));
        assert_ne!(
            format_req_id(&RequestId::Number(77)),
            format_req_id(&RequestId::String("77".into()))
        );
        let long_id = "x".repeat(4200);
        let frame = format!("{{\"jsonrpc\":\"2.0\",\"id\":\"{long_id}\",\"result\":{{}}}}\n");
        let parsed = response_id(frame.as_bytes()).expect("long string id parsed");
        assert_eq!(parsed.as_str().unwrap().chars().count(), MAX_STRING_ID_CHARS + 1);
        assert!(parsed.as_str().unwrap().ends_with('…'));

        assert!(!trace_enabled_from(None, false));
        assert!(trace_enabled_from(None, true));
        assert!(!trace_enabled_from(Some("0"), true));
        assert!(trace_enabled_from(Some("1"), false));
    }

    #[tokio::test]
    async fn one_write_can_flush_multiple_responses_and_leave_a_partial_frame() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut out = TracingStdout::new(Vec::new(), Trace(Some(tx)));
        let frames = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{}}"
        );
        assert_eq!(out.write(frames.as_bytes()).await.unwrap(), frames.len());
        assert!(rx.try_recv().is_err());
        out.flush().await.unwrap();
        assert_eq!(next_event(&mut rx)["req_id"], json!(1));
        assert_eq!(next_event(&mut rx)["req_id"], json!(2));
        assert!(rx.try_recv().is_err());
        out.write_all(b"\n").await.unwrap();
        out.flush().await.unwrap();
        assert_eq!(next_event(&mut rx)["req_id"], json!(3));
    }

    #[tokio::test]
    async fn flush_and_write_errors_propagate_without_false_success() {
        let frame = b"{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n";
        let (tx, mut rx) = mpsc::channel(8);
        let (writer, reader) = tokio::io::duplex(16);
        drop(reader);
        let mut out = TracingStdout::new(writer, Trace(Some(tx.clone())));
        assert_eq!(
            out.write_all(frame).await.unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        let event = next_event(&mut rx);
        assert_eq!(event["event"], "wire_error");
        assert_eq!(event["op"], "write");
        assert_eq!(event["req_id"], json!(7));

        // The buffer accepts the frame, then the underlying stream fails during flush.
        let (writer, reader) = tokio::io::duplex(16);
        let mut out = TracingStdout::new(tokio::io::BufWriter::new(writer), Trace(Some(tx)));
        out.write_all(frame).await.unwrap();
        drop(reader);
        assert_eq!(out.flush().await.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        let event = next_event(&mut rx);
        assert_eq!(event["event"], "wire_error");
        assert_eq!(event["op"], "flush");
        assert_eq!(event["req_id"], json!(7));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn preview_is_allowlisted_and_a_full_queue_does_not_wait() {
        let (tx, mut rx) = mpsc::channel(1);
        let trace = Trace(Some(tx));
        let cmd = "curl --user user:secret https://example.test/private | rg secret";
        let request = trace.enter(&RequestId::Number(1), "test", "run", Some(300), || preview(cmd));
        request.finish(123, false, false, false);
        let event = next_event(&mut rx);
        assert_eq!(event["event"], "req_enter");
        assert!(event["preview"].as_str().unwrap().contains("curl"));
        assert!(!event.to_string().contains("secret"));
        assert!(!event.to_string().contains("example.test"));
        assert!(rx.try_recv().is_err());
        Trace::default().enter(&RequestId::Number(1), "test", "run", None, || panic!("disabled"));
    }

    #[tokio::test]
    async fn worker_rotates_complete_lines_at_two_mib_and_recovers_from_io_errors() {
        let path = std::env::temp_dir().join(format!("fastsh-trace-rotate-{}.jsonl", std::process::id()));
        let mut seed = b"{\"old\":true}\n".repeat(MAX_BYTES as usize / 13);
        seed.extend_from_slice(b"{\"recent\":true}\n");
        std::fs::write(&path, seed).unwrap();
        let trace = Trace::at_path(path.clone());
        trace.emit(json!({"event":"wire_flushed", "req_id":"new"}));
        trace.drain().await;
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.len() <= MAX_BYTES as usize);
        assert!(raw.starts_with("{\"old\":true}\n"));
        let mut lines = raw.lines().rev();
        let last: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(last["req_id"], "new");
        assert_eq!(lines.next(), Some("{\"recent\":true}"));
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        trace.emit(json!({"event":"dropped"}));
        trace.drain().await;
        std::fs::remove_dir(&path).unwrap();
        trace.emit(json!({"event":"recovered"}));
        trace.drain().await;
        let event: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(event["event"], "recovered");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("jsonl.lock"));
    }
}
