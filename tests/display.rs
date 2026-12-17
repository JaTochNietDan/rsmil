//! Requires a live desktop and opens a short-lived presentation window.
#[test]
#[ignore = "requires a graphical session with a connected monitor"]
fn monitor_is_available_before_layout_and_media_selection() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("screen.smil");
    std::fs::write(
        &path,
        r#"<smil><head><switch>
      <layout systemScreenSize="1X1"><root-layout width="800" height="600"/></layout>
      <layout><root-layout width="invalid"/></layout>
    </switch></head><body><switch>
      <brush systemScreenSize="1X1" color="navy" dur="250ms"/>
      <brush color="invalid" dur="250ms"/>
    </switch></body></smil>"#,
    )
    .unwrap();
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_rsmil"))
        .env_remove("RSMIL_SCREEN_SIZE")
        .arg("--once")
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
#[ignore = "requires a graphical session with a connected monitor"]
fn manual_retry_and_check_keep_one_presentation_with_polling_off() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    struct Running(std::process::Child);
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("manual.smil");
    let mut process = Running(
        Command::new(env!("CARGO_BIN_EXE_rsmil"))
            .env("RSMIL_CONTROLLER", "pipe")
            .args(["--refresh-seconds", "0"])
            .arg(&path)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let input = process.0.stdin.as_mut().unwrap();
    let stderr = process.0.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let wait = |event: &str| {
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let line = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|e| panic!("waiting for {event}: {e}"));
            if line.starts_with(event) {
                break;
            }
            if matches!(event, "RSMIL_STALE" | "RSMIL_UNCHANGED") {
                assert_ne!(line, "RSMIL_IDLE", "lost the active presentation");
            }
        }
    };
    wait("RSMIL_RETRY ");
    let good = r#"<smil title="Lobby"><body><brush color="blue" dur="indefinite"/></body></smil>"#;
    std::fs::write(&path, good).unwrap();
    input.write_all(b"R").unwrap();
    wait("RSMIL_READY");
    wait("RSMIL_VISIBLE");
    std::fs::write(&path, "<bad>").unwrap();
    input.write_all(b"R").unwrap();
    wait("RSMIL_STALE");
    std::fs::write(&path, good).unwrap();
    input.write_all(b"R").unwrap();
    wait("RSMIL_UNCHANGED");
    std::fs::write(&path, good.replace("Lobby", "Cafe")).unwrap();
    input.write_all(b"R").unwrap();
    wait("RSMIL_INFO {\"title\":\"Cafe\"");
    wait("RSMIL_UPDATED");
    assert!(process.0.try_wait().unwrap().is_none());
}
