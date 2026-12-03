use crate::event::{Event, Item};
use anyhow::{Result, anyhow};
use scylla::{
    client::{
        execution_profile::ExecutionProfile, session::Session, session_builder::SessionBuilder,
    },
    statement::Consistency,
};
use std::collections::BTreeMap;

pub async fn connect() -> Result<Session> {
    let profile = ExecutionProfile::builder()
        .consistency(Consistency::Quorum)
        .build();
    let db = SessionBuilder::new()
        .known_nodes(["cassandra-1", "cassandra-2", "cassandra-3"])
        .default_execution_profile_handle(profile.into_handle())
        .build()
        .await?;
    db.use_keyspace("warehouse", false).await?;
    Ok(db)
}

#[derive(Debug)]
pub struct Invalid(pub String);
impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for Invalid {}
fn require(ok: bool, msg: &str) -> Result<()> {
    if !ok {
        return Err(Invalid(msg.into()).into());
    }
    Ok(())
}
fn ident(id: &str) -> Result<()> {
    require(
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)),
        "identifier must contain 1..128 letters, digits, dots, underscores or hyphens",
    )
}
fn sum(a: i64, b: i64) -> Result<i64> {
    a.checked_add(b)
        .ok_or_else(|| Invalid("quantity overflow".into()).into())
}
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[derive(Default)]
struct Change {
    available: i64,
    reserved: i64,
    counted: Option<i64>,
}
type Key = (String, String);

fn line(
    changes: &mut BTreeMap<Key, Change>,
    product: &str,
    zone: &str,
    available: i64,
    reserved: i64,
) -> Result<()> {
    ident(product)?;
    ident(zone)?;
    let delta = changes.entry((product.into(), zone.into())).or_default();
    delta.available = sum(delta.available, available)?;
    delta.reserved = sum(delta.reserved, reserved)?;
    Ok(())
}

struct Plan {
    pub outcome: String,
    pub statements: Vec<String>,
}
impl Plan {
    fn audit(e: &Event, outcome: &str, mut statements: Vec<String>) -> Self {
        let supplier = e
            .supplier_id
            .as_deref()
            .map(quote)
            .unwrap_or_else(|| "null".into());
        statements.push(format!("INSERT INTO processed_events (event_id,event_type,outcome,supplier_id) VALUES ({},{},'{outcome}',{supplier})",quote(&e.event_id),quote(&e.event_type)));
        Self {
            outcome: outcome.into(),
            statements,
        }
    }
}

async fn plan(db: &Session, e: &Event) -> Result<Plan> {
    ident(&e.event_id)?;
    let seen = db
        .query_unpaged(
            "SELECT outcome FROM processed_events WHERE event_id=?",
            (&e.event_id,),
        )
        .await?
        .into_rows_result()?
        .maybe_first_row::<(String,)>()?;
    if seen.is_some() {
        return Ok(Plan {
            outcome: "duplicate".into(),
            statements: vec![],
        });
    }
    require(e.version > 0, "version must be positive")?;
    if let Some(s) = &e.supplier_id {
        ident(s)?
    }
    let mut changes = BTreeMap::new();
    let mut statements = Vec::new();
    let q = e.quantity;
    match e.event_type.as_str() {
        "ORDER_CREATED" | "ORDER_COMPLETED" => {
            ident(&e.order_id)?;
            let previous = db
                .query_unpaged(
                    "SELECT status,items,version FROM orders WHERE order_id=?",
                    (&e.order_id,),
                )
                .await?
                .into_rows_result()?
                .maybe_first_row::<(String, String, i64)>()?;
            if previous.as_ref().is_some_and(|p| e.version <= p.2) {
                return Ok(Plan::audit(e, "stale", vec![]));
            }
            let creating = e.event_type == "ORDER_CREATED";
            let (items, status) = if creating {
                require(previous.is_none(), "order already exists")?;
                require(
                    !e.items.is_empty() && e.items.len() <= 32,
                    "order requires 1..32 items",
                )?;
                (e.items.clone(), "CREATED")
            } else {
                let (status, items, _) = previous.ok_or_else(|| Invalid("unknown order".into()))?;
                require(status == "CREATED", "order already completed")?;
                (serde_json::from_str::<Vec<Item>>(&items)?, "COMPLETED")
            };
            for i in &items {
                require(i.quantity > 0, "item quantity must be positive")?;
                let (a, r) = if creating {
                    (-i.quantity, i.quantity)
                } else {
                    (0, -i.quantity)
                };
                line(&mut changes, &i.product_id, &i.zone_id, a, r)?;
            }
            statements.push(format!(
                "INSERT INTO orders (order_id,status,items,version) VALUES ({},'{status}',{},{})",
                quote(&e.order_id),
                quote(&serde_json::to_string(&items)?),
                e.version
            ));
        }
        kind => {
            require(
                q > 0 || (kind == "INVENTORY_COUNTED" && q == 0),
                "quantity must be positive (count may be zero)",
            )?;
            let (a, r) = match kind {
                "PRODUCT_RECEIVED" => (q, 0),
                "PRODUCT_SHIPPED" => (-q, 0),
                "PRODUCT_RESERVED" => (-q, q),
                "PRODUCT_RELEASED" => (q, -q),
                "PRODUCT_MOVED" => {
                    require(e.zone_id != e.to_zone, "source and destination coincide")?;
                    line(&mut changes, &e.product_id, &e.to_zone, q, 0)?;
                    (-q, 0)
                }
                "INVENTORY_COUNTED" => (0, 0),
                _ => return Err(Invalid(format!("unknown event_type {kind}")).into()),
            };
            line(&mut changes, &e.product_id, &e.zone_id, a, r)?;
            if kind == "INVENTORY_COUNTED" {
                changes.values_mut().next().unwrap().counted = Some(q)
            }
        }
    }

    let mut totals: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    let mut rows = Vec::new();
    for ((p, z), change) in changes {
        let query = "SELECT available,reserved,version FROM inventory_by_product_zone WHERE product_id=? AND zone_id=?";
        let (a, r, version) = db
            .query_unpaged(query, (&p, &z))
            .await?
            .into_rows_result()?
            .maybe_first_row::<(i64, i64, i64)>()?
            .unwrap_or_default();
        if e.version <= version {
            return Ok(Plan::audit(e, "stale", vec![]));
        }
        rows.push((p, z, change, a, r));
    }
    for (p, z, change, a, r) in rows {
        let available = change.counted.unwrap_or(sum(a, change.available)?);
        let reserved = sum(r, change.reserved)?;
        require(
            available >= 0 && reserved >= 0,
            "insufficient available or reserved stock",
        )?;
        let delta = totals.entry(p.clone()).or_default();
        delta.0 = sum(delta.0, available - a)?;
        delta.1 = sum(delta.1, reserved - r)?;
        statements.push(format!("INSERT INTO inventory_by_product_zone (product_id,zone_id,available,reserved,version) VALUES ({},{},{available},{reserved},{})",quote(&p),quote(&z),e.version));
        statements.push(format!("INSERT INTO inventory_by_zone (zone_id,product_id,available,reserved) VALUES ({},{},{available},{reserved})",quote(&z),quote(&p)));
    }
    for (p, (da, dr)) in totals {
        let query =
            "SELECT total_available,total_reserved FROM inventory_by_product WHERE product_id=?";
        let (a, r) = db
            .query_unpaged(query, (&p,))
            .await?
            .into_rows_result()?
            .maybe_first_row::<(i64, i64)>()?
            .unwrap_or_default();
        statements.push(format!("INSERT INTO inventory_by_product (product_id,total_available,total_reserved) VALUES ({},{},{})",quote(&p),sum(a,da)?,sum(r,dr)?));
    }
    Ok(Plan::audit(e, "applied", statements))
}

// Persist the absolute writes before issuing a multi-partition batch. A timeout can
// leave only part of a logged batch visible while Cassandra replays the batchlog.
pub async fn apply(
    db: &Session,
    e: &Event,
    offset: i64,
    write_errors: &prometheus::IntCounter,
) -> Result<String> {
    let pending = db
        .query_unpaged(
            "SELECT kafka_offset,statements FROM pending_batch WHERE stream='warehouse-events-0'",
            (),
        )
        .await?
        .into_rows_result()?
        .maybe_first_row::<(i64, String)>()?;
    let timestamp = offset
        .checked_add(1)
        .ok_or_else(|| anyhow!("offset overflow"))?;
    let (outcome, statements) = match pending {
        Some((last, _)) if last > offset => return Ok("replayed".into()),
        Some((last, data)) if last == offset => {
            serde_json::from_str::<(String, Vec<String>)>(&data)?
        }
        _ => {
            let p = plan(db, e).await?;
            if p.statements.is_empty() {
                return Ok(p.outcome);
            }
            let data = serde_json::to_string(&(&p.outcome, &p.statements))?;
            let save = "INSERT INTO pending_batch (stream,kafka_offset,statements) VALUES ('warehouse-events-0',?,?) USING TIMESTAMP ?";
            db.query_unpaged(save, (offset, data, timestamp))
                .await
                .inspect_err(|_| write_errors.inc())?;
            (p.outcome, p.statements)
        }
    };
    let batch = format!(
        "BEGIN BATCH USING TIMESTAMP {timestamp} {}; APPLY BATCH",
        statements.join("; ")
    );
    db.query_unpaged(batch, ())
        .await
        .inspect_err(|_| write_errors.inc())?;
    Ok(outcome)
}
