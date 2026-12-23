//! Request counters in the Prometheus text format, and the access log. Labels hold
//! only route templates, never index names, document IDs, queries or keys.
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use axum::{
    extract::{MatchedPath, Request, State},
    http::Method,
    middleware::Next,
    response::Response,
};

use crate::{api::Shared, request::Lanes};

/// The client left before it got an answer. Proxies such as nginx use this number, too.
const ABANDONED: u16 = 499;

const BUCKETS: [f64; 11] = [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1., 2.5, 5., 10.];

type Labels = (&'static str, String, u16);

#[derive(Default)]
pub(crate) struct Metrics {
    requests: Mutex<BTreeMap<Labels, Histogram>>,
    pages: Mutex<BTreeMap<&'static str, u64>>,
    optimizations: Mutex<BTreeMap<&'static str, u64>>,
    optimization_tasks: Mutex<BTreeMap<&'static str, u64>>,
    prunes: Mutex<BTreeMap<&'static str, u64>>,
}

#[derive(Default)]
struct Histogram {
    buckets: [u64; BUCKETS.len()],
    count: u64,
    seconds: f64,
}

// A panic while counting cannot leave these maps in a harmful state.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Metrics {
    fn request(&self, labels: Labels, elapsed: Duration) {
        let seconds = elapsed.as_secs_f64();
        let mut requests = lock(&self.requests);
        let histogram = requests.entry(labels).or_default();
        histogram.count += 1;
        histogram.seconds += seconds;
        for (count, limit) in histogram.buckets.iter_mut().zip(BUCKETS) {
            *count += u64::from(seconds <= limit);
        }
    }

    /// Count where a result page came from.
    pub fn page(&self, status: &'static str) {
        *lock(&self.pages).entry(status).or_default() += 1;
    }

    /// Count a finished background optimization.
    pub fn optimization(&self, outcome: &'static str) {
        *lock(&self.optimizations).entry(outcome).or_default() += 1;
    }

    /// Count a request to the queue that starts optimizations.
    pub fn optimization_task(&self, outcome: &'static str) {
        *lock(&self.optimization_tasks).entry(outcome).or_default() += 1;
    }

    /// Count a finished removal of old versions in the background.
    pub fn prune(&self, outcome: &'static str) {
        *lock(&self.prunes).entry(outcome).or_default() += 1;
    }

    pub fn render(&self, lanes: &Lanes, file_reads: [(&'static str, u64); 2]) -> String {
        let mut out = String::from(
            "# HELP textq_request_duration_seconds Time from request headers to response headers.\n\
             # TYPE textq_request_duration_seconds histogram\n",
        );
        // Writing to a String cannot fail.
        for ((method, route, status), histogram) in &*lock(&self.requests) {
            let labels = format!("method=\"{method}\",route=\"{route}\",status=\"{status}\"");
            let name = "textq_request_duration_seconds";
            for (count, limit) in histogram.buckets.iter().zip(BUCKETS) {
                let _ = writeln!(out, "{name}_bucket{{{labels},le=\"{limit}\"}} {count}");
            }
            let Histogram { count, seconds, .. } = histogram;
            let _ = writeln!(out, "{name}_bucket{{{labels},le=\"+Inf\"}} {count}");
            let _ = writeln!(out, "{name}_sum{{{labels}}} {seconds}");
            let _ = writeln!(out, "{name}_count{{{labels}}} {count}");
        }
        out.push_str(
            "# HELP textq_result_pages_total Result pages by cache outcome.\n\
             # TYPE textq_result_pages_total counter\n",
        );
        for (status, count) in &*lock(&self.pages) {
            let _ = writeln!(
                out,
                "textq_result_pages_total{{cache=\"{status}\"}} {count}"
            );
        }
        out.push_str(
            "# HELP textq_file_reads_total Reads of table files in remote storage by source.\n\
             # TYPE textq_file_reads_total counter\n",
        );
        for (source, count) in file_reads {
            let _ = writeln!(out, "textq_file_reads_total{{source=\"{source}\"}} {count}");
        }
        out.push_str(
            "# HELP textq_automatic_optimizations_total Background optimizations by outcome.\n\
             # TYPE textq_automatic_optimizations_total counter\n",
        );
        for (outcome, count) in &*lock(&self.optimizations) {
            let _ = writeln!(
                out,
                "textq_automatic_optimizations_total{{outcome=\"{outcome}\"}} {count}"
            );
        }
        out.push_str(
            "# HELP textq_optimization_tasks_total Requests to queue an optimization by outcome.\n\
             # TYPE textq_optimization_tasks_total counter\n",
        );
        for (outcome, count) in &*lock(&self.optimization_tasks) {
            let _ = writeln!(
                out,
                "textq_optimization_tasks_total{{outcome=\"{outcome}\"}} {count}"
            );
        }
        out.push_str(
            "# HELP textq_automatic_prunes_total Background removals of old versions by outcome.\n\
             # TYPE textq_automatic_prunes_total counter\n",
        );
        for (outcome, count) in &*lock(&self.prunes) {
            let _ = writeln!(
                out,
                "textq_automatic_prunes_total{{outcome=\"{outcome}\"}} {count}"
            );
        }
        out.push_str(
            "# HELP textq_active_requests Work slots in use, one per request and one more per additional query that runs.\n\
             # TYPE textq_active_requests gauge\n",
        );
        for lane in lanes.iter() {
            let (name, active) = (lane.name, lane.active());
            let _ = writeln!(out, "textq_active_requests{{lane=\"{name}\"}} {active}");
        }
        out
    }
}

pub(crate) async fn observe(State(app): State<Shared>, request: Request, next: Next) -> Response {
    let method = match *request.method() {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::DELETE => "DELETE",
        // A client can invent methods. Keep the number of series fixed.
        _ => "OTHER",
    };
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| "unmatched".to_owned(), |path| path.as_str().to_owned());
    let mut record = Record {
        app,
        method,
        route,
        status: ABANDONED,
        started: Instant::now(),
    };
    let response = next.run(request).await;
    record.status = response.status().as_u16();
    response
}

/// The server drops the future of a request whose client disconnects, so record the
/// outcome on drop.
struct Record {
    app: Shared,
    method: &'static str,
    route: String,
    status: u16,
    started: Instant,
}

impl Drop for Record {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed();
        let Self { method, status, .. } = *self;
        let route = std::mem::take(&mut self.route);
        let milliseconds = elapsed.as_secs_f64() * 1000.;
        if status >= 500 {
            tracing::warn!(method, route, status, milliseconds, "request failed");
        } else {
            tracing::debug!(method, route, status, milliseconds, "request");
        }
        self.app.metrics.request((method, route, status), elapsed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histograms_are_cumulative() {
        let metrics = Metrics::default();
        for milliseconds in [4, 30, 20_000] {
            let labels = ("POST", "/multi-search".to_owned(), 200);
            metrics.request(labels, Duration::from_millis(milliseconds));
        }
        metrics.page("miss");
        let text = metrics.render(&Lanes::default(), [("memory", 7), ("storage", 2)]);
        let labels = r#"{method="POST",route="/multi-search",status="200""#;
        for (le, count) in [
            ("0.005", 1),
            ("0.025", 1),
            ("0.05", 2),
            ("10", 2),
            ("+Inf", 3),
        ] {
            let line =
                format!("textq_request_duration_seconds_bucket{labels},le=\"{le}\"}} {count}\n");
            assert!(text.contains(&line), "{line}{text}");
        }
        assert!(text.contains("textq_result_pages_total{cache=\"miss\"} 1\n"));
        assert!(text.contains("textq_file_reads_total{source=\"memory\"} 7\n"));
        assert!(text.contains("textq_active_requests{lane=\"trusted\"} 0\n"));
        assert!(text.contains("textq_active_requests{lane=\"optimizer\"} 0\n"));
    }
}
