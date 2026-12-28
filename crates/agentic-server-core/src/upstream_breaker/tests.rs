use std::time::Duration;

use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics, ScopeMetrics};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};
use tokio::time::advance;

use super::*;

const WINDOW: Duration = Duration::from_secs(10);
const OPEN: Duration = Duration::from_secs(30);

fn config(threshold: u32) -> UpstreamBreakerConfig {
    UpstreamBreakerConfig {
        failure_threshold: NonZeroU32::new(threshold),
        window: WINDOW,
        open_duration: OPEN,
        failure_statuses: FailureStatuses::default(),
    }
}

fn breaker(threshold: u32) -> UpstreamBreaker {
    UpstreamBreaker::new(config(threshold))
}

impl UpstreamBreaker {
    fn state(&self) -> CircuitState {
        let inner = self.inner.as_ref().expect("an enabled breaker");
        inner.lock().phase.state()
    }
}

fn fail(breaker: &UpstreamBreaker) {
    breaker
        .admit()
        .expect("admitted")
        .settle_status(StatusCode::SERVICE_UNAVAILABLE);
}

fn succeed(breaker: &UpstreamBreaker) {
    breaker.admit().expect("admitted").settle_status(StatusCode::OK);
}

fn retry_after(breaker: &UpstreamBreaker) -> Duration {
    breaker.admit().err().expect("rejected").retry_after()
}

#[tokio::test(start_paused = true)]
async fn a_disabled_breaker_admits_every_request() {
    let breaker = UpstreamBreaker::new(UpstreamBreakerConfig::default());
    for _ in 0..100 {
        fail(&breaker);
    }
    assert!(breaker.admit().is_ok());
}

#[tokio::test(start_paused = true)]
async fn opens_at_the_threshold_and_rejects_until_the_open_duration_passes() {
    let breaker = breaker(3);
    fail(&breaker);
    fail(&breaker);
    assert_eq!(breaker.state(), CircuitState::Closed);
    fail(&breaker);
    assert_eq!(breaker.state(), CircuitState::Open);

    assert_eq!(retry_after(&breaker), OPEN);
    advance(Duration::from_secs(20)).await;
    assert_eq!(
        retry_after(&breaker),
        Duration::from_secs(10),
        "the wait shrinks as time passes"
    );
    let rejected = breaker.admit().err().unwrap();
    assert_eq!(
        rejected.to_string(),
        "the upstream circuit is open and the request was not sent; retry after 10 seconds"
    );
    advance(Duration::from_secs(10)).await;
    assert!(
        breaker.admit().is_ok(),
        "the first request after the open duration is a probe"
    );
}

#[tokio::test(start_paused = true)]
async fn a_success_resets_the_consecutive_failure_count() {
    let breaker = breaker(3);
    fail(&breaker);
    fail(&breaker);
    succeed(&breaker);
    fail(&breaker);
    fail(&breaker);
    assert_eq!(breaker.state(), CircuitState::Closed);
    fail(&breaker);
    assert_eq!(breaker.state(), CircuitState::Open);
}

#[tokio::test(start_paused = true)]
async fn failures_spread_beyond_the_window_do_not_open_the_circuit() {
    let breaker = breaker(3);
    fail(&breaker);
    fail(&breaker);
    advance(WINDOW).await;
    fail(&breaker);
    fail(&breaker);
    assert_eq!(breaker.state(), CircuitState::Closed, "the expired run started over");
    fail(&breaker);
    assert_eq!(breaker.state(), CircuitState::Open);
}

async fn half_open(threshold: u32) -> (UpstreamBreaker, UpstreamPermit) {
    let breaker = breaker(threshold);
    for _ in 0..threshold {
        fail(&breaker);
    }
    advance(OPEN).await;
    let probe = breaker.admit().expect("probe admitted");
    assert_eq!(breaker.state(), CircuitState::HalfOpen);
    (breaker, probe)
}

#[tokio::test(start_paused = true)]
async fn half_open_admits_one_probe_and_closes_on_its_success() {
    let (breaker, probe) = half_open(1).await;
    advance(Duration::from_secs(5)).await;
    assert_eq!(
        retry_after(&breaker),
        Duration::from_secs(25),
        "a second request waits for the probe"
    );
    probe.settle_status(StatusCode::OK);
    assert_eq!(breaker.state(), CircuitState::Closed);
    assert!(breaker.admit().is_ok());
}

#[tokio::test(start_paused = true)]
async fn half_open_reopens_on_a_probe_failure() {
    let (breaker, probe) = half_open(2).await;
    probe.settle_timeout();
    assert_eq!(breaker.state(), CircuitState::Open);
    assert_eq!(retry_after(&breaker), OPEN);
}

#[tokio::test(start_paused = true)]
async fn a_probe_that_ends_without_an_outcome_frees_its_slot() {
    let (breaker, probe) = half_open(1).await;
    drop(probe);
    assert_eq!(breaker.state(), CircuitState::HalfOpen);
    let probe = breaker.admit().expect("a new probe is admitted");
    probe.settle_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        breaker.state(),
        CircuitState::HalfOpen,
        "a client error neither closes nor reopens"
    );
    breaker
        .admit()
        .expect("a new probe is admitted")
        .settle_status(StatusCode::OK);
    assert_eq!(breaker.state(), CircuitState::Closed);
}

#[tokio::test(start_paused = true)]
async fn a_slow_probe_admits_another_and_still_counts_when_it_answers() {
    let (breaker, slow_probe) = half_open(1).await;
    advance(OPEN).await;
    let second_probe = breaker
        .admit()
        .expect("a probe running for the open duration admits another");
    assert_eq!(breaker.state(), CircuitState::HalfOpen);
    assert_eq!(retry_after(&breaker), OPEN, "the second probe holds the slot");
    slow_probe.settle_status(StatusCode::OK);
    assert_eq!(breaker.state(), CircuitState::Closed, "the slow probe's success closes");
    second_probe.settle_status(StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        breaker.state(),
        CircuitState::Closed,
        "an outcome from before closing is ignored"
    );
}

#[tokio::test(start_paused = true)]
async fn only_the_current_probe_frees_the_slot() {
    let (breaker, slow_probe) = half_open(1).await;
    advance(OPEN).await;
    let current = breaker.admit().unwrap();
    drop(slow_probe);
    assert!(breaker.admit().is_err(), "the current probe still holds the slot");
    drop(current);
    assert!(breaker.admit().is_ok());
}

#[tokio::test(start_paused = true)]
async fn recovery_probes_that_never_settle_are_bounded() {
    let (breaker, first) = half_open(1).await;
    let mut probes = vec![first];
    for _ in 1..MAX_RECOVERY_PROBES {
        advance(OPEN).await;
        probes.push(breaker.admit().expect("an expired probe admits another"));
    }
    advance(OPEN).await;
    assert_eq!(
        retry_after(&breaker),
        OPEN,
        "no more probes while the earlier ones are still in flight"
    );
    advance(OPEN).await;
    assert!(breaker.admit().is_err(), "time alone does not free a probe");
    drop(probes.remove(0));
    assert!(breaker.admit().is_ok(), "an ended probe makes room for another");
    assert_eq!(breaker.state(), CircuitState::HalfOpen);
}

#[tokio::test(start_paused = true)]
async fn outcomes_from_an_earlier_state_are_ignored() {
    let breaker = breaker(1);
    let before_trip = breaker.admit().unwrap();
    fail(&breaker);
    before_trip.settle_status(StatusCode::BAD_GATEWAY);
    advance(OPEN).await;
    let probe = breaker.admit().unwrap();
    assert_eq!(
        breaker.state(),
        CircuitState::HalfOpen,
        "the stale failure did not reopen"
    );
    probe.settle_status(StatusCode::OK);

    let in_flight = breaker.admit().unwrap();
    fail(&breaker);
    in_flight.settle_status(StatusCode::OK);
    assert_eq!(breaker.state(), CircuitState::Open, "a stale success does not close");
}

#[tokio::test(start_paused = true)]
async fn breakers_are_isolated() {
    let failing = breaker(1);
    let healthy = breaker(1);
    fail(&failing);
    assert!(failing.admit().is_err());
    assert!(healthy.admit().is_ok());
    assert_eq!(healthy.state(), CircuitState::Closed);
}

#[tokio::test(start_paused = true)]
async fn only_configured_statuses_count_as_failures() {
    let breaker = breaker(1);
    for status in [
        StatusCode::BAD_REQUEST,
        StatusCode::UNAUTHORIZED,
        StatusCode::NOT_FOUND,
        StatusCode::PAYLOAD_TOO_LARGE,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::INTERNAL_SERVER_ERROR,
    ] {
        breaker.admit().unwrap().settle_status(status);
        assert_eq!(breaker.state(), CircuitState::Closed, "{status}");
    }
    for status in [
        StatusCode::BAD_GATEWAY,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::GATEWAY_TIMEOUT,
    ] {
        let breaker = self::breaker(1);
        breaker.admit().unwrap().settle_status(status);
        assert_eq!(breaker.state(), CircuitState::Open, "{status}");
    }

    let counting_429 = UpstreamBreaker::new(UpstreamBreakerConfig {
        failure_statuses: FailureStatuses::new(&[429]).unwrap(),
        ..config(1)
    });
    counting_429
        .admit()
        .unwrap()
        .settle_status(StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(counting_429.state(), CircuitState::Closed);
    counting_429
        .admit()
        .unwrap()
        .settle_status(StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(counting_429.state(), CircuitState::Open);
}

#[tokio::test]
async fn connect_errors_count_and_other_send_errors_do_not() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = format!("http://{}/", listener.local_addr().unwrap());
    drop(listener);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let builder_error = client.get("http://[::1").send().await.unwrap_err();
    assert!(!builder_error.is_connect() && !builder_error.is_timeout());
    let breaker = breaker(1);
    breaker.admit().unwrap().settle_error(&builder_error);
    assert_eq!(breaker.state(), CircuitState::Closed);

    let connect_error = client.get(&closed).send().await;
    assert!(connect_error.as_ref().unwrap_err().is_connect());
    breaker.admit().unwrap().settle_sent(&connect_error);
    assert_eq!(breaker.state(), CircuitState::Open);
}

#[tokio::test]
async fn a_failed_upload_is_not_a_failure() {
    use tokio::io::AsyncReadExt as _;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = [0; 4096];
        while socket.read(&mut buffer).await.is_ok_and(|read| read > 0) {}
    });
    let upload = futures::stream::iter([
        Ok(bytes::Bytes::from_static(b"part of an upload")),
        Err(std::io::Error::other("the client went away")),
    ]);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let sent = client.post(&url).body(reqwest::Body::wrap_stream(upload)).send().await;
    let error = sent.as_ref().expect_err("the upload fails");
    assert!(!error.is_connect() && !error.is_timeout(), "{error:?}");

    let breaker = breaker(1);
    breaker.admit().unwrap().settle_sent(&sent);
    assert_eq!(breaker.state(), CircuitState::Closed);
    server.abort();
}

fn state_of<'a>(mut attributes: impl Iterator<Item = &'a KeyValue>) -> String {
    attributes
        .find(|kv| kv.key.as_str() == ATTR_CIRCUIT_STATE)
        .map(|kv| kv.value.to_string())
        .unwrap_or_default()
}

fn sums(export: &ResourceMetrics, name: &str) -> Vec<(String, i64)> {
    let mut points = Vec::new();
    for metric in export.scope_metrics().flat_map(ScopeMetrics::metrics) {
        if metric.name() != name {
            continue;
        }
        match metric.data() {
            AggregatedMetrics::I64(MetricData::Sum(data)) => {
                points.extend(data.data_points().map(|p| (state_of(p.attributes()), p.value())));
            }
            AggregatedMetrics::U64(MetricData::Sum(data)) => points.extend(
                data.data_points()
                    .map(|p| (state_of(p.attributes()), i64::try_from(p.value()).unwrap())),
            ),
            other => panic!("{name}: unexpected aggregation {other:?}"),
        }
    }
    points.sort();
    points
}

#[tokio::test(start_paused = true)]
async fn state_and_transitions_are_recorded() {
    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_reader(PeriodicReader::builder(exporter.clone()).build())
        .build();
    let breaker = UpstreamBreaker::with_meter(config(1), &provider.meter("test"));
    fail(&breaker);
    advance(OPEN).await;
    breaker.admit().unwrap().settle_status(StatusCode::OK);
    provider.force_flush().unwrap();
    let finished = exporter.get_finished_metrics().unwrap();
    let export = finished.last().expect("one export");

    let state = |name: &str| (name.to_owned(), 0);
    assert_eq!(
        sums(export, "agentic.upstream.circuit.state"),
        [("closed".to_owned(), 1), state("half_open"), state("open")]
    );
    assert_eq!(
        sums(export, "agentic.upstream.circuit.transitions"),
        [
            ("closed".to_owned(), 1),
            ("half_open".to_owned(), 1),
            ("open".to_owned(), 1)
        ]
    );
}
