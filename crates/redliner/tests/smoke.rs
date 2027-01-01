/// Scripts take the first `attack:` line as the start of the measured load.
#[test]
fn a_replay_announces_its_attack() {
    let dir = std::env::temp_dir().join(format!("redliner-smoke-replay-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    std::fs::write(dir.join("log.jsonl"), "{\"ts\":\"2026-01-01T00:00:00Z\",\"method\":\"GET\",\"path\":\"/a\"}\n").unwrap();
    std::fs::write(
        dir.join("redliner.yaml"),
        format!(
            "target: {{ url: 'http://127.0.0.1:{port}', protocol: rest }}\nreplay: {{ source: log.jsonl }}\n\
             scenarios: [{{ name: a, match: {{ method: GET, path: /a }}, request: {{ method: GET, path: /a }} }}]\n"
        ),
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_redliner")).current_dir(&dir).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.lines().filter(|l| l.starts_with("attack: replay for ")).count(), 1, "{stderr}");
}

#[test]
fn prints_version() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_redliner"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("redliner"));
}
