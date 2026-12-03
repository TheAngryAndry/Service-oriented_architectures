use anyhow::{Result, ensure};
use apache_avro::{Schema, from_avro_datum, from_value, to_avro_datum, to_value, types::Value};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const TOPIC: &str = "warehouse-events";
pub const GROUP: &str = "warehouse-state-consumer";
pub const DLQ: &str = "warehouse-events-dlq";
pub const SUBJECT: &str = "warehouse-events-value";
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub product_id: String,
    pub zone_id: String,
    pub quantity: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub event_id: String,
    pub event_type: String,
    pub version: i64,
    #[serde(default)]
    pub product_id: String,
    #[serde(default)]
    pub zone_id: String,
    #[serde(default)]
    pub to_zone: String,
    #[serde(default)]
    pub quantity: i64,
    #[serde(default)]
    pub order_id: String,
    #[serde(default)]
    pub items: Vec<Item>,
    #[serde(default)]
    pub supplier_id: Option<String>,
}

pub struct Schemas(Vec<(u32, Schema)>);
impl Schemas {
    pub async fn register() -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(8))
            .build()?;
        let root = "http://registry:8081";
        http.put(format!("{root}/config/{SUBJECT}"))
            .json(&json!({"compatibility":"BACKWARD"}))
            .send()
            .await?
            .error_for_status()?;
        let mut versions = Vec::new();
        for raw in [
            include_str!("../schemas/v1.avsc"),
            include_str!("../schemas/v2.avsc"),
        ] {
            let response = http
                .post(format!("{root}/subjects/{SUBJECT}/versions"))
                .json(&json!({"schema":raw}))
                .send()
                .await?
                .error_for_status()?
                .json::<serde_json::Value>()
                .await?;
            let id = response["id"]
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("registry response: {response}"))?;
            versions.push((id.try_into()?, Schema::parse_str(raw)?));
        }
        Ok(Self(versions))
    }
    pub fn encode(&self, version: u8, e: &Event) -> Result<Vec<u8>> {
        ensure!((1..=2).contains(&version), "schema version must be 1 or 2");
        ensure!(
            version == 2 || e.supplier_id.is_none(),
            "supplier_id requires V2"
        );
        let (id, schema) = &self.0[version as usize - 1];
        let mut fields = serde_json::to_value(e)?;
        if version == 1 {
            fields.as_object_mut().unwrap().remove("supplier_id");
        }
        let value: Value = to_value(fields)?.resolve(schema)?;
        let mut bytes = vec![0];
        bytes.extend(id.to_be_bytes());
        bytes.extend(to_avro_datum(schema, value)?);
        Ok(bytes)
    }
    pub fn decode(&self, bytes: &[u8]) -> Result<Event> {
        ensure!(
            bytes.len() >= 5 && bytes[0] == 0,
            "invalid Confluent framing"
        );
        let id = u32::from_be_bytes(bytes[1..5].try_into()?);
        let (_, writer) = self
            .0
            .iter()
            .find(|(key, _)| *key == id)
            .ok_or_else(|| anyhow::anyhow!("unsupported schema id {id}"))?;
        let mut input = &bytes[5..];
        // Resolve V1 with the V2 reader: supplier_id receives its null default.
        let datum = from_avro_datum(writer, &mut input, Some(&self.0[1].1))?;
        ensure!(input.is_empty(), "unexpected bytes after datum");
        Ok(from_value(&datum)?)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_writer_versions() -> Result<()> {
        let schemas = Schemas(vec![
            (11, Schema::parse_str(include_str!("../schemas/v1.avsc"))?),
            (22, Schema::parse_str(include_str!("../schemas/v2.avsc"))?),
        ]);
        let mut e: Event = serde_json::from_value(
            json!({"event_id":"x","event_type":"PRODUCT_RECEIVED","version":1}),
        )?;
        assert_eq!(schemas.decode(&schemas.encode(1, &e)?)?.supplier_id, None);
        e.supplier_id = Some("SUP-001".into());
        assert_eq!(
            schemas.decode(&schemas.encode(2, &e)?)?.supplier_id,
            e.supplier_id
        );
        Ok(())
    }
}
