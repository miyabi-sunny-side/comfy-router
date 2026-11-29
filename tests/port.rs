use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn write_config(dir: &Path) -> PathBuf {
    let path = dir.join("router.yaml");
    std::fs::write(
        &path,
        "backends:\n  - id: gpu0\n    url: http://127.0.0.1:8188\ndefault_backend: gpu0\n",
    )
    .expect("write router.yaml");
    path
}

#[test]
fn check_version_and_port_startup_work() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = write_config(dir.path());

    let ver = Command::new(env!("CARGO_BIN_EXE_comfy-router"))
        .arg("--version")
        .output()
        .expect("version");
    assert!(ver.status.success(), "--version exits 0");
    assert!(
        String::from_utf8_lossy(&ver.stdout).contains("comfy-router"),
        "prints crate name"
    );

    let chk = Command::new(env!("CARGO_BIN_EXE_comfy-router"))
        .args(["--check", config.to_str().expect("utf8")])
        .output()
        .expect("check");
    assert!(chk.status.success(), "--check exits 0");

    let reservation = TcpListener::bind("127.0.0.1:0").expect("reserve");
    let address = reservation.local_addr().expect("addr");
    drop(reservation);

    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_comfy-router"))
            .env("PORT", address.port().to_string())
            .env("LOG_LEVEL", "off")
            .env("ROUTER_CONFIG", &config)
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn"),
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        assert!(
            server.0.try_wait().expect("try_wait").is_none(),
            "server exited early"
        );
        if let Ok(stream) = TcpStream::connect(address) {
            break stream;
        }
        assert!(Instant::now() < deadline, "server did not start");
        thread::sleep(Duration::from_millis(20));
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .expect("write");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read");
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("\r\n\r\nok\n"), "{response}");
}
