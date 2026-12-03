//! The only log the relay writes: time, method, status, elapsed ms. One line
//! per request. Never a key, packet, path or client IP: nothing here takes one.

use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;

use crate::app::Clock;

/// Where log lines go. One call per line, without the newline.
pub type LogSink = Arc<dyn Fn(&str) + Send + Sync>;

pub fn stderr_sink() -> LogSink {
    Arc::new(|line| eprintln!("{line}"))
}

pub(crate) struct Logger {
    pub(crate) clock: Clock,
    pub(crate) sink: LogSink,
}

/// Only the methods the relay serves are named.
fn method_label(method: &Method) -> &'static str {
    match *method {
        Method::PUT => "PUT",
        Method::GET => "GET",
        _ => "other",
    }
}

/// Middleware: one line per request, after the response is built.
pub(crate) async fn log_request(
    State(logger): State<Arc<Logger>>,
    request: Request,
    next: Next,
) -> Response {
    let start = Instant::now();
    let method = method_label(request.method());
    let response = next.run(request).await;
    (logger.sink)(&format!(
        "t={} method={method} status={} ms={}",
        (logger.clock)(),
        response.status().as_u16(),
        start.elapsed().as_millis()
    ));
    response
}
