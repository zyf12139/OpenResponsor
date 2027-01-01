use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use openresponsor_core::now;
use openresponsor_router::RoutingState;

fn append_metric(out: &mut String, help: &str, kind: &str, name: &str, value: String) {
    out.push_str(&format!(
        "# HELP {name} {help}\n# TYPE {name} {kind}\n{name} {value}\n"
    ));
}

/// Process-local metrics rendered in Prometheus text exposition format.
#[derive(Debug, Default)]
pub struct Metrics {
    http_requests_total: AtomicU64,
    http_responses_2xx_total: AtomicU64,
    http_responses_4xx_total: AtomicU64,
    http_responses_5xx_total: AtomicU64,
    http_responses_other_total: AtomicU64,
    http_in_flight: AtomicI64,
    http_duration_ms_sum: AtomicU64,
    http_duration_ms_count: AtomicU64,
    input_tokens_total: AtomicU64,
    output_tokens_total: AtomicU64,
    cached_tokens_total: AtomicU64,
    cost_micros_total: AtomicU64,
    rate_limited_rpm_total: AtomicU64,
    rate_limited_tpm_total: AtomicU64,
    rate_limited_concurrency_total: AtomicU64,
    budget_rejections_total: AtomicU64,
    streams_active: AtomicI64,
}

impl Metrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn request_started(&self) {
        self.http_in_flight.fetch_add(1, Ordering::Relaxed);
    }

    pub fn request_finished(&self, status: u16, duration_ms: u64) {
        self.http_in_flight.fetch_sub(1, Ordering::Relaxed);
        self.http_requests_total.fetch_add(1, Ordering::Relaxed);
        self.http_duration_ms_sum
            .fetch_add(duration_ms, Ordering::Relaxed);
        self.http_duration_ms_count.fetch_add(1, Ordering::Relaxed);
        match status {
            200..=299 => {
                self.http_responses_2xx_total
                    .fetch_add(1, Ordering::Relaxed);
            }
            400..=499 => {
                self.http_responses_4xx_total
                    .fetch_add(1, Ordering::Relaxed);
            }
            500..=599 => {
                self.http_responses_5xx_total
                    .fetch_add(1, Ordering::Relaxed);
            }
            _ => {
                self.http_responses_other_total
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn record_usage(
        &self,
        input_tokens: i64,
        output_tokens: i64,
        cached_tokens: i64,
        cost_micros: Option<i64>,
    ) {
        self.input_tokens_total
            .fetch_add(input_tokens.max(0) as u64, Ordering::Relaxed);
        self.output_tokens_total
            .fetch_add(output_tokens.max(0) as u64, Ordering::Relaxed);
        self.cached_tokens_total
            .fetch_add(cached_tokens.max(0) as u64, Ordering::Relaxed);
        if let Some(cost) = cost_micros {
            self.cost_micros_total
                .fetch_add(cost.max(0) as u64, Ordering::Relaxed);
        }
    }

    pub fn record_rate_limited(&self, reason: &str) {
        match reason {
            "rpm" => self.rate_limited_rpm_total.fetch_add(1, Ordering::Relaxed),
            "tpm" => self.rate_limited_tpm_total.fetch_add(1, Ordering::Relaxed),
            "concurrency" => self
                .rate_limited_concurrency_total
                .fetch_add(1, Ordering::Relaxed),
            "budget" => self.budget_rejections_total.fetch_add(1, Ordering::Relaxed),
            _ => 0,
        };
    }

    pub fn stream_started(&self) {
        self.streams_active.fetch_add(1, Ordering::Relaxed);
    }

    pub fn stream_finished(&self) {
        self.streams_active.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn render(&self, routing: &RoutingState) -> String {
        let load = |value: &AtomicU64| value.load(Ordering::Relaxed);
        let duration_count = load(&self.http_duration_ms_count);
        let duration_sum = load(&self.http_duration_ms_sum);
        let open_targets = routing.open_count(now());
        let mut out = String::new();
        append_metric(
            &mut out,
            "Total HTTP requests handled.",
            "counter",
            "openresponsor_http_requests_total",
            load(&self.http_requests_total).to_string(),
        );
        out.push_str(
            "# HELP openresponsor_http_responses_total HTTP responses by status class.\n\
# TYPE openresponsor_http_responses_total counter\n",
        );
        out.push_str(&format!(
            "openresponsor_http_responses_total{{status=\"2xx\"}} {}\n\
openresponsor_http_responses_total{{status=\"4xx\"}} {}\n\
openresponsor_http_responses_total{{status=\"5xx\"}} {}\n\
openresponsor_http_responses_total{{status=\"other\"}} {}\n",
            load(&self.http_responses_2xx_total),
            load(&self.http_responses_4xx_total),
            load(&self.http_responses_5xx_total),
            load(&self.http_responses_other_total),
        ));
        append_metric(
            &mut out,
            "In-flight HTTP requests.",
            "gauge",
            "openresponsor_http_requests_in_flight",
            self.http_in_flight
                .load(Ordering::Relaxed)
                .max(0)
                .to_string(),
        );
        append_metric(
            &mut out,
            "Total HTTP response duration in milliseconds.",
            "counter",
            "openresponsor_http_response_duration_ms_sum",
            duration_sum.to_string(),
        );
        append_metric(
            &mut out,
            "Number of measured HTTP responses.",
            "counter",
            "openresponsor_http_response_duration_ms_count",
            duration_count.to_string(),
        );
        append_metric(
            &mut out,
            "Total input tokens processed.",
            "counter",
            "openresponsor_tokens_input_total",
            load(&self.input_tokens_total).to_string(),
        );
        append_metric(
            &mut out,
            "Total output tokens processed.",
            "counter",
            "openresponsor_tokens_output_total",
            load(&self.output_tokens_total).to_string(),
        );
        append_metric(
            &mut out,
            "Total cached input tokens processed.",
            "counter",
            "openresponsor_tokens_cached_input_total",
            load(&self.cached_tokens_total).to_string(),
        );
        append_metric(
            &mut out,
            "Total recorded cost in micros of pricing currency.",
            "counter",
            "openresponsor_cost_micros_total",
            load(&self.cost_micros_total).to_string(),
        );
        out.push_str(
            "# HELP openresponsor_rate_limited_total Requests rejected by client quota limits.\n\
# TYPE openresponsor_rate_limited_total counter\n",
        );
        out.push_str(&format!(
            "openresponsor_rate_limited_total{{reason=\"rpm\"}} {}\n\
openresponsor_rate_limited_total{{reason=\"tpm\"}} {}\n\
openresponsor_rate_limited_total{{reason=\"concurrency\"}} {}\n\
openresponsor_rate_limited_total{{reason=\"budget\"}} {}\n",
            load(&self.rate_limited_rpm_total),
            load(&self.rate_limited_tpm_total),
            load(&self.rate_limited_concurrency_total),
            load(&self.budget_rejections_total),
        ));
        append_metric(
            &mut out,
            "Active streaming responses.",
            "gauge",
            "openresponsor_streams_active",
            self.streams_active
                .load(Ordering::Relaxed)
                .max(0)
                .to_string(),
        );
        append_metric(
            &mut out,
            "Route targets whose circuit breaker is currently open.",
            "gauge",
            "openresponsor_circuit_open_targets",
            open_targets.to_string(),
        );
        out
    }
}
