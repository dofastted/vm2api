use super::fixtures::{TempDir, pg::TestPg};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::{fs, process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};

struct Gateway {
    child: Child,
    events: Lines<BufReader<ChildStdout>>,
    uds: Client,
}

impl Gateway {
    async fn start(tmp: &TempDir, pg: &TestPg, role: &str) -> Self {
        let marker = tmp.path.join(format!("{role}.active"));
        if role == "leader" {
            fs::write(&marker, "leader").unwrap();
        }
        let socket = tmp.path.join(format!("{role}.sock"));
        let mut child = Command::new(env!("CARGO_BIN_EXE_kin-gateway"))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOST", "127.0.0.1")
            .env("PORT", "0")
            .env("KIN_NODE_INTERNAL_PORT", "0")
            .env("KIN_PROJECT_ROOT", &tmp.path)
            .env("KIN_DATA_DIR", tmp.path.join("data"))
            .env("KIN_CONTROL_PLANE", "node")
            .env("KIN_SCHEDULER_TOPOLOGY_OWNER", "node")
            .env("KIN_GATEWAY_MANAGE_NODE", "0")
            .env("KIN_STANDBY", "1")
            .env("KIN_STANDBY_ACTIVE_FILE", marker)
            .env("KIN_RUST_DATAPLANE_MODE", "all")
            .env("KIN_SCHEDULER_SOCK", &socket)
            .env("KIN_SCHEDULER_TOKEN", "fake-seat-test")
            .env("VM2API_DATABASE_URL", &pg.url)
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut gateway = Self {
            events: BufReader::new(child.stdout.take().unwrap()).lines(),
            child,
            uds: Client::builder()
                .unix_socket(socket)
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
        };
        gateway.wait_event("vm2api-started").await;
        gateway.bootstrap(role, 1, json!([])).await;
        gateway
    }

    async fn wait_event(&mut self, event: &str) {
        let expected = format!(r#""event":"{event}""#);
        tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(line) = self.events.next_line().await.unwrap() {
                if line.contains(&expected) {
                    return;
                }
            }
            panic!("gateway exited before {event}");
        })
        .await
        .expect("gateway event deadline");
    }

    async fn signal(&mut self, signal: i32, event: &str) {
        let pid = self.child.id().unwrap() as libc::pid_t;
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
        self.wait_event(event).await;
    }

    async fn request(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let url = format!("http://localhost/internal/v1/{path}");
        let req = if path == "live" {
            self.uds.get(url)
        } else {
            self.uds.post(url).json(&body)
        };
        let response = req
            .header("x-kin-internal-token", "fake-seat-test")
            .send()
            .await
            .unwrap();
        (response.status(), response.json().await.unwrap())
    }

    async fn call(&self, path: &str, body: Value) -> Value {
        let (status, result) = self.request(path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {result}");
        result
    }

    async fn bootstrap(&self, role: &str, version: u64, rows: Value) {
        let node = json!({"node_key":"claude_vm:A", "node_id":"A", "node_type":"claude_vm"});
        let mut config = node.clone();
        config["provider"] = json!("anthropic");
        config["capacity"] = json!({"max_concurrency":8,"max_sessions":3,
            "max_primary_sessions":3,"max_subagents_per_session":0});
        self.call(
            "bootstrap",
            json!({
                "controller_epoch":format!("ep-{version}"),"role":role,"config_version":version,
                "config_snapshot":{"config_version":version,"nodes":[config],"pools":[{
                    "id":"p","members":[node],"session_sticky_enabled":true,
                    "session_ttl_seconds":60,"unbound_idle_first_window_seconds":30
                }]},"active_sticky_bindings":rows
            }),
        )
        .await;
    }

    async fn counts(&self) -> [u64; 4] {
        let live = self.call("live", Value::Null).await;
        let node = &live["nodes"][0];
        let sum = |key: &str| {
            node["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row[key].as_u64().unwrap())
                .sum()
        };
        [
            node["online_sessions"].as_u64().unwrap(),
            node["held_sessions"].as_u64().unwrap(),
            sum("subagents_running"),
            sum("subagents_queued"),
        ]
    }
}

#[tokio::test]
async fn automatic_flush_preserves_bootstrap_revocation_through_promotion() {
    let Some(pg) = TestPg::open("seat_flush").await else {
        return;
    };
    let tmp = TempDir::new("seat");
    fs::create_dir(tmp.path.join("data")).unwrap();
    let mut leader = Gateway::start(&tmp, &pg, "leader").await;
    let mut standby = Gateway::start(&tmp, &pg, "standby").await;
    let mut request = json!({
        "request_id":"first","session_id":"P","session_id_source":"explicit","controller_epoch":"ep-1",
        "origin_pool_id":"p","model":"claude-sonnet-4-6","model_family":"claude","protocol":"anthropic",
        "api_key_scope":{"api_key_id":"A","allowed_pool_ids":["p"]},"no_queue":true
    });
    let lease = leader.call("schedule/acquire", request.clone()).await;
    let id = &lease["lease_id"];
    leader.call("schedule/commit", json!({"lease_id":id})).await;
    leader
        .call("schedule/release", json!({"lease_id":id,"outcome":"ok"}))
        .await;
    let batch = leader.call("persistence/drain", json!({})).await;
    assert_eq!(batch["batch_id"], 1);
    let mut row = batch["sticky_upserts"][0].clone();
    assert_eq!(
        row["held_until_ms"].as_u64().unwrap() - row["idle_since_ms"].as_u64().unwrap(),
        30000
    );
    row["idle_since_ms"] = json!(0);
    row.as_object_mut().unwrap().remove("held_until_ms");
    leader.bootstrap("leader", 3, json!([row])).await;
    assert_eq!(leader.counts().await, [0; 4]);
    tokio::time::sleep(Duration::from_millis(1400)).await;
    let client = pg.pool.get().await.unwrap();
    let saved = client.query_one("SELECT idle_since_ms, held_until_ms FROM scheduler_seat_bindings WHERE identity_id='P'", &[]).await.unwrap();
    let stored = (saved.get::<_, i64>(0), saved.get::<_, Option<i64>>(1));
    drop(client);
    leader.signal(libc::SIGUSR1, "handover-released").await;
    standby.signal(libc::SIGUSR2, "standby-activated").await;
    let before = standby.counts().await;
    request["request_id"] = json!("child");
    request["session_id"] = json!("C");
    request["parent_session_id"] = json!("P");
    let (status, _) = standby.request("schedule/acquire", request).await;
    let after = standby.counts().await;
    leader.child.kill().await.unwrap();
    standby.child.kill().await.unwrap();
    pg.cleanup().await;
    assert_eq!(
        (stored, before, status, after),
        ((0, None), [0; 4], StatusCode::OK, [1, 0, 0, 0])
    );
}
