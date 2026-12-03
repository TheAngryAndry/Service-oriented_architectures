CREATE KEYSPACE IF NOT EXISTS warehouse WITH replication = {'class':'NetworkTopologyStrategy','dc1':3};
USE warehouse;
CREATE TABLE IF NOT EXISTS inventory_by_product_zone (product_id text, zone_id text, available bigint, reserved bigint, version bigint, PRIMARY KEY (product_id, zone_id));
CREATE TABLE IF NOT EXISTS inventory_by_zone (zone_id text, product_id text, available bigint, reserved bigint, PRIMARY KEY (zone_id, product_id));
CREATE TABLE IF NOT EXISTS inventory_by_product (product_id text PRIMARY KEY, total_available bigint, total_reserved bigint);
CREATE TABLE IF NOT EXISTS orders (order_id text PRIMARY KEY, status text, items text, version bigint);
CREATE TABLE IF NOT EXISTS processed_events (event_id text PRIMARY KEY, event_type text, outcome text);
ALTER TABLE processed_events ADD IF NOT EXISTS supplier_id text;
CREATE TABLE IF NOT EXISTS pending_batch (stream text PRIMARY KEY, kafka_offset bigint, statements text);
