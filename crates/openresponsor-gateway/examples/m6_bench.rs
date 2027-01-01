use std::hint::black_box;
use std::time::Instant;

use openresponsor_core::{now, RoutingStrategy};
use openresponsor_protocol::{openai_to_anthropic_request, SseParser};
use openresponsor_router::{RouteCandidate, RoutingState};
use serde_json::json;

fn report(label: &str, iterations: usize, started: Instant) {
    let elapsed = started.elapsed();
    let per_second = iterations as f64 / elapsed.as_secs_f64().max(f64::MIN_POSITIVE);
    println!(
        "{label}: {iterations} iterations in {:?} ({per_second:.0} ops/s)",
        elapsed
    );
}

fn main() {
    let iterations = std::env::args()
        .nth(1)
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(10_000);
    let request = json!({
        "model": "virtual/chat",
        "messages": [
            {"role": "system", "content": "You are concise."},
            {"role": "user", "content": "Measure this request."}
        ],
        "temperature": 0.2,
        "stream": true
    });

    let started = Instant::now();
    for _ in 0..iterations {
        black_box(openresponsor_protocol::openai::prepare_chat_request(
            &request,
            "mock-model",
            true,
            true,
        ));
    }
    report("chat request preparation", iterations, started);

    let started = Instant::now();
    for _ in 0..iterations {
        black_box(openai_to_anthropic_request(&request, "claude-model").expect("valid conversion"));
    }
    report("OpenAI to Anthropic conversion", iterations, started);

    let sse_payload = b"event: message\ndata: {\"delta\":\"hello\"}\n\ndata: [DONE]\n\n";
    let started = Instant::now();
    for _ in 0..iterations {
        let mut parser = SseParser::new();
        black_box(parser.feed(sse_payload).expect("valid SSE"));
        black_box(parser.finish().expect("valid SSE finish"));
    }
    report("SSE parsing", iterations, started);

    let candidates = vec![
        RouteCandidate {
            id: "route-a".to_string(),
            priority: 1,
            weight: 1,
        },
        RouteCandidate {
            id: "route-b".to_string(),
            priority: 1,
            weight: 2,
        },
        RouteCandidate {
            id: "route-c".to_string(),
            priority: 2,
            weight: 1,
        },
        RouteCandidate {
            id: "route-d".to_string(),
            priority: 3,
            weight: 1,
        },
    ];
    let routing = RoutingState::default();
    let started = Instant::now();
    for _ in 0..iterations {
        black_box(routing.order_candidates(
            "benchmark",
            RoutingStrategy::Failover,
            candidates.clone(),
            now(),
        ));
    }
    report("route candidate ordering", iterations, started);
}
