use std::process::Command;

#[test]
fn takeover_explains_why_it_cannot_exit_after_one_iteration() {
    let result = Command::new(env!("CARGO_BIN_EXE_rsmil"))
        .args(["--fullscreen", "--once"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(
        error.contains("Remove --once") && error.contains("remove --fullscreen"),
        "{error}"
    );
}

#[test]
fn automatic_link_skips_unopened_media_after_natural_audio() {
    // A real, silent PCM stream with no authored duration. Without a seek
    // the sequence reaches the missing asset and --once reports failure.
    let dir = tempfile::tempdir().unwrap();
    let samples = 16000_u32;
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + samples).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend(8000_u32.to_le_bytes());
    wav.extend(8000_u32.to_le_bytes());
    wav.extend(b"\x01\0\x08\0data");
    wav.extend(samples.to_le_bytes());
    wav.resize(44 + samples as usize, 128);
    std::fs::write(dir.path().join("intro.wav"), wav).unwrap();
    let path = dir.path().join("seek.smil");
    std::fs::write(
        &path,
        r##"<smil><body>
        <audio src="intro.wav"><area begin="200ms" href="#menu" actuate="onLoad"/></audio>
        <brush dur="1s"/>
        <video src="missing.webm"/>
        <brush id="menu" color="green" dur="100ms"/>
    </body></smil>"##,
    )
    .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_rsmil"))
        .args(["--headless", "--once"])
        .arg(path)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}
