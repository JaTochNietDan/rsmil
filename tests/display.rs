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
