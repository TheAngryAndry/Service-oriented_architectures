mod event;
mod state;

use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use event::{DLQ, Event, GROUP, Schemas, TOPIC};
use prometheus::{Histogram, IntCounter, IntCounterVec, IntGaugeVec, TextEncoder};
use rdkafka::{
    ClientConfig, Message, Offset, TopicPartitionList,
    consumer::{BaseConsumer, CommitMode, Consumer, StreamConsumer},
    producer::{FutureProducer, FutureRecord},
};
use scylla::client::session::Session;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

const WAIT: Duration = Duration::from_secs(3);
fn config() -> ClientConfig {
    let mut c = ClientConfig::new();
    c.set("bootstrap.servers", "kafka:9092")
        .set("group.id", GROUP)
        .set("auto.offset.reset", "earliest")
        .set("session.timeout.ms", "10000")
        .set("enable.auto.commit", "false")
        .set("enable.auto.offset.store", "false")
        .set("message.timeout.ms", "10000");
    c
}

struct App {
    producer: FutureProducer,
    observer: Arc<BaseConsumer>,
    schemas: Schemas,
    db: Option<Session>,
    processed: IntCounterVec,
    duration: Histogram,
    write_errors: IntCounter,
    lag: IntGaugeVec,
}
type Shared = Arc<App>;
type ApiError = (StatusCode, String);

async fn publish(
    State(app): State<Shared>,
    Path(version): Path<u8>,
    Json(e): Json<Event>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let bytes = app
        .schemas
        .encode(version, &e)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let delivery = app
        .producer
        .send(
            FutureRecord::to(TOPIC).key(&e.event_id).payload(&bytes),
            WAIT,
        )
        .await
        .map_err(|(e, _)| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    Ok((
        StatusCode::ACCEPTED,
        Json(
            json!({"event_id":e.event_id,"partition":delivery.partition,"offset":delivery.offset}),
        ),
    ))
}

// The observer never subscribes or joins the processing group. It reads the
// group's committed offsets even when the last worker has stopped.
async fn sample(app: &Shared) -> Result<()> {
    let c = app.observer.clone();
    let lag = tokio::task::spawn_blocking(move || -> Result<i64> {
        let (low, head) = c.fetch_watermarks(TOPIC, 0, WAIT)?;
        let mut partitions = TopicPartitionList::new();
        partitions.add_partition(TOPIC, 0);
        let offsets = c.committed_offsets(partitions, WAIT)?;
        let partition = offsets
            .find_partition(TOPIC, 0)
            .ok_or_else(|| anyhow::anyhow!("missing partition in offset response"))?;
        partition.error()?;
        let committed = match partition.offset() {
            Offset::Offset(x) => x,
            Offset::Invalid => low,
            x => anyhow::bail!("unexpected offset: {x:?}"),
        };
        Ok((head - committed).max(0))
    })
    .await??;
    app.lag.with_label_values(&["0"]).set(lag);
    Ok(())
}
async fn metrics(State(app): State<Shared>) -> Result<impl axum::response::IntoResponse, ApiError> {
    sample(&app)
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    let mut families = prometheus::gather();
    if app.db.is_none() {
        families.retain(|metric| metric.name() == "consumer_lag");
    }
    let body = TextEncoder::new().encode_to_string(&families).unwrap();
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    ))
}
async fn health(State(app): State<Shared>) -> Result<&'static str, ApiError> {
    sample(&app)
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    if let Some(db) = &app.db {
        db.query_unpaged(
            "SELECT kafka_offset FROM pending_batch WHERE stream='warehouse-events-0'",
            (),
        )
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    }
    Ok("ok")
}

async fn consume(app: Shared) -> Result<()> {
    let c: StreamConsumer = config().create()?;
    c.subscribe(&[TOPIC])?;
    loop {
        let msg = c.recv().await?;
        ensure!(
            msg.partition() == 0,
            "state updates require a single ordered partition"
        );
        let bytes = msg.payload().unwrap_or_default();
        let timer = app.duration.start_timer();
        let decoded = app.schemas.decode(bytes);
        let (id, kind) = decoded
            .as_ref()
            .map(|e| (e.event_id.clone(), e.event_type.clone()))
            .unwrap_or_else(|_| ("?".into(), "UNKNOWN".into()));
        let started = std::time::Instant::now();
        let result = match &decoded {
            Ok(e) => loop {
                match state::apply(app.db.as_ref().unwrap(), e, msg.offset(), &app.write_errors)
                    .await
                {
                    Ok(outcome) => break Ok(outcome),
                    Err(err) if err.is::<state::Invalid>() => break Err(err.to_string()),
                    Err(err) => {
                        eprintln!(
                            "event_id={id} partition={} offset={} Cassandra: {err:#}",
                            msg.partition(),
                            msg.offset()
                        );
                        // Rejoin the group before a prolonged outage exceeds max.poll.interval.
                        if started.elapsed() > Duration::from_secs(60) {
                            return Err(err);
                        }
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            },
            Err(err) => Err(err.to_string()),
        };
        let outcome = match result {
            Ok(outcome) => {
                if outcome == "applied" {
                    app.processed.with_label_values(&[&kind]).inc()
                }
                outcome
            }
            Err(reason) => {
                let dlq = json!({"original_event":decoded.ok(),"wire_base64":STANDARD.encode(bytes),"error_reason":reason,"failed_at":chrono::Utc::now().to_rfc3339(),"kafka_metadata":{"topic":TOPIC,"partition":msg.partition(),"offset":msg.offset()}});
                app.producer
                    .send(
                        FutureRecord::to(DLQ).key(&id).payload(&dlq.to_string()),
                        WAIT,
                    )
                    .await
                    .map_err(|(e, _)| e)?;
                "dlq".into()
            }
        };
        timer.observe_duration();
        c.commit_message(&msg, CommitMode::Sync)?;
        println!(
            "event_id={id} event_type={kind} partition={} offset={} outcome={outcome}",
            msg.partition(),
            msg.offset()
        );
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let role = std::env::args().nth(1).unwrap_or_default();
    ensure!(
        role == "consumer" || role == "wms",
        "expected consumer or wms"
    );
    let worker = role == "consumer";
    let app = Arc::new(App {
        schemas: Schemas::register().await?,
        db: if worker {
            Some(state::connect().await?)
        } else {
            None
        },
        producer: config().create()?,
        observer: Arc::new(config().create()?),
        processed: prometheus::register_int_counter_vec!(
            "events_processed_total",
            "Applied warehouse events",
            &["event_type"]
        )?,
        lag: prometheus::register_int_gauge_vec!(
            "consumer_lag",
            "High watermark minus group committed offset",
            &["partition"]
        )?,
        duration: prometheus::register_histogram!(
            "event_processing_duration_seconds",
            "Event processing time"
        )?,
        write_errors: prometheus::register_int_counter!(
            "cassandra_write_errors_total",
            "Failed Cassandra writes"
        )?,
    });
    let mut router = Router::new()
        .route("/health", get(health))
        .route("/metrics", get(metrics));
    if !worker {
        router = router.route("/events/{version}", post(publish));
    }
    let server = axum::serve(
        tokio::net::TcpListener::bind("0.0.0.0:8080").await?,
        router.with_state(app.clone()),
    );
    if worker {
        tokio::select! {r=consume(app)=>r?,r=server=>r?}
    } else {
        server.await?
    }
    Ok(())
}
