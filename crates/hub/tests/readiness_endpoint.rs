//! End-to-end test of `GET /ready` on `metrics_addr`: runs the hub binary,
//! pushes configs the way HAPTIC does (atomic rename), and checks that the
//! endpoint reports whether the hub runs the config file on disk.

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use haproxy_spoa_hub::test_support::workspace_target_dir;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(10);

struct Hub {
    child: Child,
    log: mpsc::Receiver<String>,
    addr: SocketAddr,
    config: PathBuf,
    _dir: TempDir,
}

impl Drop for Hub {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Hub {
    fn start(plugins: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let config = dir.path().join("config.toml");
        fs::write(&config, config_toml(dir.path(), addr, 100, plugins)).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_haproxy-spoa-hub"))
            .arg("--config")
            .arg(&config)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, log) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        Self {
            child,
            log,
            addr,
            config,
            _dir: dir,
        }
    }

    fn push(&self, content: &str) {
        let tmp = self.config.with_extension("tmp");
        fs::write(&tmp, content).unwrap();
        fs::rename(&tmp, &self.config).unwrap();
    }

    fn toml(&self, timeout_ms: u64, plugins: &str) -> String {
        config_toml(
            self.config.parent().unwrap(),
            self.addr,
            timeout_ms,
            plugins,
        )
    }

    fn get(&self, path: &str) -> Option<(u16, String)> {
        let mut stream = TcpStream::connect(self.addr).ok()?;
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .ok()?;
        let mut response = String::new();
        stream.read_to_string(&mut response).ok()?;
        let status = response.split(' ').nth(1)?.parse().ok()?;
        let body = response.split_once("\r\n\r\n")?.1.to_owned();
        Some((status, body))
    }

    fn wait_for_status(&self, want: u16) -> String {
        let started = Instant::now();
        loop {
            match self.get("/ready") {
                Some((status, body)) if status == want => return body,
                last => assert!(
                    started.elapsed() < TIMEOUT,
                    "/ready did not answer {want}; last response: {last:?}"
                ),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for_log(&self, needle: &str) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.log.recv_timeout(remaining) {
                Ok(line) if line.contains(needle) => return,
                Ok(_) => {}
                Err(e) => panic!("hub never logged {needle:?}: {e}"),
            }
        }
    }
}

fn config_toml(dir: &Path, addr: SocketAddr, timeout_ms: u64, plugins: &str) -> String {
    format!(
        "plugin_dir = \"{}\"\ndefault_timeout_ms = {timeout_ms}\nmetrics_addr = \"{addr}\"\n\n\
         [[listeners]]\ntype = \"unix\"\naddress = \"{}\"\n{plugins}",
        workspace_target_dir().display(),
        dir.join("hub.sock").display(),
    )
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

const NOOP: &str = r#"
[[plugins]]
name = "noop"
library = "libnoop_plugin.so"
messages = ["check-request"]
"#;
const MISSING_LIBRARY: &str = r#"
[[plugins]]
name = "missing"
library = "libmissing_plugin.so"
messages = ["check-request"]
"#;
const FAILING_INIT: &str = r#"
[[plugins]]
name = "failing"
library = "libvalidating_noop_plugin.so"
messages = ["check-request"]
params = { make_me_fail = true }
"#;

#[test]
fn ready_reports_whether_the_hub_runs_the_config_on_disk() {
    let hub = Hub::start(NOOP);
    let body = hub.wait_for_status(200);
    assert!(
        body.contains(&sha256_hex(&fs::read(&hub.config).unwrap())),
        "{body}"
    );

    // Rejected reload: the hub keeps its previous config.
    hub.push(&hub.toml(100, MISSING_LIBRARY));
    hub.wait_for_log("config reload failed, keeping current config");
    let (status, body) = hub.get("/ready").unwrap();
    assert_eq!(status, 503, "{body}");

    // A valid config is applied.
    let applied = hub.toml(250, NOOP);
    hub.push(&applied);
    hub.wait_for_status(200);

    // Rewriting identical content is skipped and stays ready.
    hub.push(&applied);
    hub.wait_for_log("content unchanged; skipping reload");
    assert_eq!(hub.get("/ready").unwrap().0, 200);

    // An unreadable config file is not ready.
    fs::remove_file(&hub.config).unwrap();
    assert_eq!(hub.get("/ready").unwrap().0, 503);
}

#[test]
fn ready_fails_while_a_configured_plugin_did_not_load() {
    let hub = Hub::start(NOOP);
    hub.wait_for_status(200);

    hub.push(&hub.toml(100, &format!("{NOOP}{FAILING_INIT}")));
    hub.wait_for_log("configuration reloaded successfully");
    let (status, body) = hub.get("/ready").unwrap();
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("failing"), "{body}");
}

#[test]
fn metrics_and_health_stay_on_the_listener() {
    let hub = Hub::start(NOOP);
    hub.wait_for_status(200);

    let (status, body) = hub.get("/metrics").unwrap();
    assert_eq!(status, 200);
    assert!(body.contains("service=\"haproxy-spoa-hub\""), "{body}");
    assert_eq!(hub.get("/health").unwrap(), (200, "OK".to_owned()));
}
