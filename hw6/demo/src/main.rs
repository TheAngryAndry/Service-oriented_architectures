// Run real CLI requests and show the evidence a student would inspect by hand.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    process::{Command, Output},
    thread::sleep,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const WMS: &str = "http://127.0.0.1:18080";
const WORKER: &str = "http://127.0.0.1:18082";
const PROM: &str = "http://127.0.0.1:19090";
const GRAFANA: &str = "http://127.0.0.1:13000";
const REG: &str = "http://127.0.0.1:18081";

fn run(cmd: &mut Command) -> Result<Output> {
    let line = cmd
        .get_args()
        .map(|x| {
            let s = x.to_string_lossy();
            if s.contains('\'') && !s.contains(['"', '$', '\\', '`']) {
                format!("\"{s}\"")
            } else if s.contains([' ', '"', ';', '{']) {
                format!("'{}'", s.replace('\'', "'\"'\"'"))
            } else {
                s.into_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    println!("$ {} {line}", cmd.get_program().to_string_lossy());
    cmd.output().context("не удалось запустить команду")
}
fn checked(cmd: &mut Command) -> Result<String> {
    let out = run(cmd)?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    ensure!(
        out.status.success(),
        "{}\n{}",
        stdout,
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(stdout.trim().into())
}
fn until<T>(label: &str, seconds: u64, mut probe: impl FnMut() -> Result<T>) -> Result<T> {
    let start = Instant::now();
    loop {
        match probe() {
            Ok(value) => {
                println!("PASS · {label}");
                return Ok(value);
            }
            Err(e) if start.elapsed() >= Duration::from_secs(seconds) => {
                return Err(e.context(label.to_owned()));
            }
            Err(e) => {
                println!("  ожидание: {e}");
                sleep(Duration::from_secs(2))
            }
        }
    }
}
fn http(url: &str, body: Option<&Value>, expected: u16) -> Result<String> {
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "--max-time", "15", "-w", r"\n%{http_code}"]);
    if let Some(b) = body {
        cmd.args([
            "-H",
            "Content-Type: application/json",
            "--data",
            &b.to_string(),
        ]);
    }
    let raw = checked(cmd.arg(url))?;
    let (text, status) = raw.rsplit_once('\n').context("нет HTTP-статуса")?;
    println!("HTTP {status}\n{text}");
    ensure!(
        status == expected.to_string(),
        "ожидался HTTP {expected}, получен {status}"
    );
    Ok(text.into())
}
fn get(url: &str) -> Result<Value> {
    Ok(serde_json::from_str(&http(url, None, 200)?)?)
}
fn event(kind: &str, p: &str, version: i64, quantity: i64) -> Value {
    json!({"event_id":Uuid::new_v4().to_string(),"event_type":kind,"version":version,"product_id":p,"zone_id":"A","quantity":quantity})
}
fn post(e: &Value, v: u8) -> Result<i64> {
    let result: Value = serde_json::from_str(&http(&format!("{WMS}/events/{v}"), Some(e), 202)?)?;
    ensure!(
        result["event_id"] == e["event_id"] && result["partition"] == 0,
        "неверная квитанция Kafka"
    );
    result["offset"].as_i64().context("нет offset")
}
fn lag(metrics: &str) -> Result<i64> {
    let line = metrics
        .lines()
        .find(|l| l.starts_with("consumer_lag{partition=\"0\"} "))
        .context("нет consumer_lag")?;
    Ok(line.split_whitespace().last().unwrap().parse()?)
}
fn drained() -> Result<()> {
    until(
        "consumer закоммитил все опубликованные offset",
        90,
        || {
            ensure!(
                lag(&http(&format!("{WMS}/metrics"), None, 200)?)? == 0,
                "lag ещё положительный"
            );
            Ok(())
        },
    )
}
struct Demo {
    sudo: bool,
    run: String,
}
impl Demo {
    fn compose(&self, args: &[&str]) -> Command {
        let mut cmd = if self.sudo {
            let mut cmd = Command::new("sudo");
            cmd.args(["-n", "docker"]);
            cmd
        } else {
            Command::new("docker")
        };
        cmd.arg("compose").args(args);
        cmd
    }
    fn docker(&self, args: &[&str]) -> Result<String> {
        let out = checked(&mut self.compose(args))?;
        if !out.is_empty() {
            println!("{out}")
        }
        Ok(out)
    }
    fn cql(&self, cl: &str, query: &str) -> Command {
        self.compose(&[
            "exec",
            "-T",
            "cassandra-1",
            "cqlsh",
            "-k",
            "warehouse",
            "-e",
            &format!("CONSISTENCY {cl}; {query};"),
        ])
    }
    fn row(&self, query: &str, expected: Value) -> Result<()> {
        let text = checked(&mut self.cql("QUORUM", query))?;
        println!("{text}");
        let line = text
            .lines()
            .map(str::trim)
            .find(|s| s.starts_with('{'))
            .context("пустая выборка")?;
        let actual: Value = serde_json::from_str(line)?;
        ensure!(
            actual == expected,
            "ожидалось {expected}, получено {actual}"
        );
        println!("PASS · {expected}");
        Ok(())
    }
    fn stock(&self, p: &str, z: &str, a: i64, r: i64) -> Result<()> {
        self.row(&format!("SELECT JSON available,reserved FROM inventory_by_product_zone WHERE product_id='{p}' AND zone_id='{z}'"),json!({"available":a,"reserved":r}))
    }
    fn audit(&self, e: &Value, expected: &str) -> Result<()> {
        self.row(
            &format!(
                "SELECT JSON outcome,supplier_id FROM processed_events WHERE event_id='{}'",
                e["event_id"].as_str().unwrap()
            ),
            json!({"outcome":expected,"supplier_id":e["supplier_id"]}),
        )
    }
    fn send(&self, e: &Value) -> Result<()> {
        post(e, 1)?;
        drained()
    }
    fn product(&self, scenario: u8) -> String {
        format!("SKU-{scenario:03}-{}", self.run)
    }
    fn lifecycle(&self) -> Result<()> {
        let p = self.product(1);
        let ord = format!("order-{}", self.run);
        self.send(&event("PRODUCT_RECEIVED", &p, 1, 100))?;
        self.stock(&p, "A", 100, 0)?;
        self.row(
            &format!(
                "SELECT JSON total_available FROM inventory_by_product WHERE product_id='{p}'"
            ),
            json!({"total_available":100}),
        )?;
        self.send(&event("PRODUCT_RESERVED", &p, 2, 30))?;
        self.stock(&p, "A", 70, 30)?;
        let mut movement = event("PRODUCT_MOVED", &p, 3, 20);
        movement["to_zone"] = json!("B");
        self.send(&movement)?;
        self.stock(&p, "A", 50, 30)?;
        self.stock(&p, "B", 20, 0)?;
        self.send(&event("PRODUCT_SHIPPED", &p, 4, 10))?;
        self.stock(&p, "A", 40, 30)?;
        let mut order = event("ORDER_CREATED", &p, 5, 0);
        order["order_id"] = json!(ord);
        order["items"] = json!([{"product_id":p,"zone_id":"A","quantity":15},{"product_id":p,"zone_id":"B","quantity":2}]);
        self.send(&order)?;
        self.stock(&p, "A", 25, 45)?;
        self.stock(&p, "B", 18, 2)?;
        let status = format!("SELECT JSON status FROM orders WHERE order_id='{ord}'");
        self.row(&status, json!({"status":"CREATED"}))?;
        let mut completed = event("ORDER_COMPLETED", &p, 6, 0);
        completed["order_id"] = json!(ord);
        self.send(&completed)?;
        self.stock(&p, "A", 25, 30)?;
        self.stock(&p, "B", 18, 0)?;
        self.row(&status, json!({"status":"COMPLETED"}))?;
        self.send(&event("PRODUCT_RELEASED", &p, 7, 10))?;
        self.stock(&p, "A", 35, 20)?;
        self.send(&event("INVENTORY_COUNTED", &p, 8, 7))?;
        self.stock(&p, "A", 7, 20)
    }
    fn duplicate(&self) -> Result<()> {
        let p = self.product(2);
        let e = event("PRODUCT_RECEIVED", &p, 1, 50);
        self.send(&e)?;
        self.stock(&p, "A", 50, 0)?;
        self.send(&e)?;
        self.stock(&p, "A", 50, 0)?;
        let logs = checked(&mut self.compose(&["logs", "--tail", "20", "consumer"]))?;
        let evidence = logs
            .lines()
            .find(|line| {
                line.contains(e["event_id"].as_str().unwrap()) && line.contains("outcome=duplicate")
            })
            .context("нет подтверждения дедупликации")?;
        println!("PASS · {evidence}");
        Ok(())
    }
    fn projections(&self) -> Result<()> {
        let p = self.product(3);
        self.send(&event("PRODUCT_RECEIVED", &p, 1, 100))?;
        self.stock(&p, "A", 100, 0)?;
        self.row(&format!("SELECT JSON total_available,total_reserved FROM inventory_by_product WHERE product_id='{p}'"),json!({"total_available":100,"total_reserved":0}))?;
        self.row(&format!("SELECT JSON product_id,available,reserved FROM inventory_by_zone WHERE zone_id='A' AND product_id='{p}'"),json!({"product_id":p,"available":100,"reserved":0}))
    }
    fn stale(&self) -> Result<()> {
        let p = self.product(4);
        self.send(&event("PRODUCT_RECEIVED", &p, 1, 100))?;
        self.send(&event("PRODUCT_SHIPPED", &p, 5, 20))?;
        self.stock(&p, "A", 80, 0)?;
        let old = event("PRODUCT_RECEIVED", &p, 2, 50);
        self.send(&old)?;
        self.audit(&old, "stale")?;
        self.stock(&p, "A", 80, 0)
    }
    fn dlq(&self) -> Result<()> {
        let p = self.product(5);
        let end = self.docker(&[
            "exec",
            "-T",
            "kafka",
            "kafka-get-offsets",
            "--bootstrap-server",
            "kafka:9092",
            "--topic",
            "warehouse-events-dlq",
        ])?;
        let offset = end.rsplit(':').next().context("нет offset DLQ")?;
        let invalid = event("PRODUCT_SHIPPED", &p, 1, -5);
        let source = post(&invalid, 1)?;
        drained()?;
        let raw = self.docker(&[
            "exec",
            "-T",
            "kafka",
            "kafka-console-consumer",
            "--bootstrap-server",
            "kafka:9092",
            "--topic",
            "warehouse-events-dlq",
            "--partition",
            "0",
            "--offset",
            offset,
            "--max-messages",
            "1",
            "--timeout-ms",
            "15000",
        ])?;
        let msg: Value = serde_json::from_str(&raw)?;
        for (k, v) in invalid.as_object().unwrap() {
            ensure!(msg["original_event"][k] == *v, "DLQ: поле {k} изменилось")
        }
        ensure!(
            msg["error_reason"]
                .as_str()
                .unwrap_or("")
                .contains("quantity")
                && msg["kafka_metadata"]["partition"] == 0
                && msg["kafka_metadata"]["offset"] == source
                && msg["failed_at"].is_string(),
            "неполная запись DLQ"
        );
        println!("PASS · исходное событие, причина и координаты Kafka совпали");
        self.send(&event("PRODUCT_RECEIVED", &p, 2, 9))?;
        self.stock(&p, "A", 9, 0)
    }
    fn nodes(&self, up: usize) -> Result<()> {
        until("состояние кольца Cassandra", 180, || {
            let s = self.docker(&["exec", "-T", "cassandra-1", "nodetool", "status"])?;
            ensure!(
                s.lines().filter(|l| l.starts_with("UN ")).count() == up,
                "ожидается {up} нод UN"
            );
            Ok(())
        })
    }
    fn stopped(&self, service: &str, task: impl FnOnce() -> Result<()>) -> Result<()> {
        self.docker(&["stop", service])?;
        let result = task();
        self.docker(&["start", service])?;
        result
    }
    fn cluster(&self) -> Result<()> {
        self.nodes(3)?;
        let p = self.product(6);
        self.send(&event("PRODUCT_RECEIVED", &p, 1, 200))?;
        self.stock(&p, "A", 200, 0)?;
        self.stopped("cassandra-2",||{
            self.nodes(2)?;self.send(&event("PRODUCT_SHIPPED",&p,2,50))?;
            let query=format!("SELECT JSON available FROM inventory_by_product_zone WHERE product_id='{p}' AND zone_id='A'");
            for cl in ["ONE","QUORUM","ALL"]{
                let out=run(&mut self.cql(cl,&query))?;
                let text=format!("{}{}",String::from_utf8_lossy(&out.stdout),String::from_utf8_lossy(&out.stderr));println!("{text}");
                if cl=="ALL"{ensure!(!out.status.success() && text.contains("Unavailable"),"ALL должен сообщить о нехватке реплик");}
                else {ensure!(out.status.success() && text.contains("\"available\": 150"),"неверный результат {cl}");}
            }Ok(())
        })?;
        self.nodes(3)
    }
    fn monitoring(&self) -> Result<()> {
        http(&format!("{WORKER}/health"), None, 200)?;
        let metrics = || http(&format!("{WORKER}/metrics"), None, 200);
        let count = |s: &str| -> Result<u64> {
            s.lines()
                .filter(|l| l.starts_with("events_processed_total{"))
                .map(|l| {
                    Ok(l.split_whitespace()
                        .last()
                        .context("значение счётчика")?
                        .parse::<u64>()?)
                })
                .sum()
        };
        let before = count(&metrics()?)?;
        let p = self.product(7);
        for i in 1..=10 {
            let kind = if i % 2 == 1 {
                "PRODUCT_RECEIVED"
            } else {
                "PRODUCT_SHIPPED"
            };
            post(&event(kind, &p, i, 1), 1)?;
        }
        drained()?;
        let after = metrics()?;
        ensure!(
            count(&after)? >= before + 10
                && lag(&after)? == 0
                && after.contains("event_processing_duration_seconds_bucket")
                && after.contains("cassandra_write_errors_total"),
            "неверные метрики"
        );
        let board = get(&format!("{GRAFANA}/api/dashboards/uid/warehouse"))?;
        ensure!(
            board["dashboard"]["panels"]
                .as_array()
                .is_some_and(|p| p.len() >= 3),
            "нет панелей Grafana"
        );
        let from = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() - 15000;
        self.stopped("consumer", || {
            for i in 11..=20 {
                post(&event("PRODUCT_RECEIVED", &p, i, 1), 1)?;
            }
            ensure!(
                lag(&http(&format!("{WMS}/metrics"), None, 200)?)? >= 10,
                "lag не вырос"
            );
            until("Prometheus: WarehouseConsumerBehind firing", 60, || {
                let alerts = get(&format!("{PROM}/api/v1/alerts"))?;
                ensure!(
                    alerts["data"]["alerts"].as_array().is_some_and(|a| a
                        .iter()
                        .any(|v| v["labels"]["alertname"] == "WarehouseConsumerBehind"
                            && v["state"] == "firing")),
                    "ожидание firing"
                );
                Ok(())
            })
        })?;
        drained()?;
        self.stock(&p, "A", 10, 0)?;
        let to = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() + 15000;
        println!(
            "История алерта за этот прогон: {GRAFANA}/d/warehouse/smart-warehouse?from={from}&to={to}"
        );
        Ok(())
    }
    fn evolution(&self) -> Result<()> {
        let versions = get(&format!("{REG}/subjects/warehouse-events-value/versions"))?;
        ensure!(versions == json!([1, 2]), "ожидались версии 1 и 2");
        let p = self.product(8);
        let old = event("PRODUCT_RECEIVED", &p, 1, 4);
        let mut new = event("PRODUCT_RECEIVED", &p, 2, 6);
        new["supplier_id"] = json!("SUP-001");
        post(&old, 1)?;
        post(&new, 2)?;
        drained()?;
        self.stock(&p, "A", 10, 0)?;
        self.audit(&old, "applied")?;
        self.audit(&new, "applied")
    }
}
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args == ["--help"] || args == ["-h"] {
        println!(
            "cargo run --locked --manifest-path hw6/demo/Cargo.toml -- [--pause]\n--pause  Ждать Enter перед каждым из восьми сценариев"
        );
        return Ok(());
    }
    let pause = args == ["--pause"];
    ensure!(
        args.is_empty() || pause,
        "допустимые аргументы: --pause или --help"
    );
    std::env::set_current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))?;
    let sudo = !Command::new("docker")
        .args(["info", "--format", "{{.ServerVersion}}"])
        .output()?
        .status
        .success();
    let demo = Demo {
        sudo,
        run: Uuid::new_v4().simple().to_string()[..12].into(),
    };
    println!("Запуск стенда · серия {}", demo.run);
    println!("$ docker compose up --build -d");
    ensure!(
        demo.compose(&["up", "--build", "-d"]).status()?.success(),
        "не удалось запустить стенд"
    );
    until("consumer готов", 180, || {
        http(&format!("{WORKER}/health"), None, 200)?;
        Ok(())
    })?;
    println!("Kafka UI · http://localhost:18083/ui/clusters/warehouse/all-topics");
    type Step = (&'static str, fn(&Demo) -> Result<()>);
    let steps: [Step; 8] = [
        ("Складской цикл и заказ из двух позиций", Demo::lifecycle),
        ("Повторная доставка", Demo::duplicate),
        ("Три проекции Cassandra", Demo::projections),
        ("Устаревшая версия", Demo::stale),
        ("DLQ и следующее событие", Demo::dlq),
        ("Отказ ноды и ONE / QUORUM / ALL", Demo::cluster),
        ("Метрики, остановка consumer и алерт", Demo::monitoring),
        ("Schema Registry и смешанный поток V1/V2", Demo::evolution),
    ];
    for (i, (name, step)) in steps.iter().enumerate() {
        println!("\n=== {}/8 · {name} ===", i + 1);
        if pause {
            print!("Enter — выполнить шаг: ");
            io::stdout().flush()?;
            let mut line = String::new();
            ensure!(
                io::stdin().read_line(&mut line)? > 0,
                "Ввод закрыт. Для автоматического прогона запустите без --pause"
            );
        }
        if let Err(e) = step(&demo) {
            bail!("Сценарий {} · {name}: {e:#}", i + 1)
        }
    }
    println!("\nPASS · 8/8 сценариев");
    Ok(())
}
