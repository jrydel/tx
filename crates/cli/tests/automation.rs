use serde_json::Value;
use std::process::{Command, Stdio};

fn tx(dir: &tempfile::TempDir, args: &[&str], success: bool) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_tx"))
        .args(args)
        .env("TX_DATA_DIR", dir.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        output.status.success(),
        success,
        "{args:?}: {stdout} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {stdout}"))
}

#[test]
fn unfollow_is_atomic_and_keeps_imported_channels() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("subscriptions.csv");
    let id = "UCaaaaaaaaaaaaaaaaaaaaaa";
    std::fs::write(
        &path,
        format!(
            "Channel Id,Channel Url,Channel Title\n{id},https://youtube.com/channel/{id},Alpha\n"
        ),
    )
    .unwrap();
    tx(
        &dir,
        &["import", "--file", path.to_str().unwrap(), "--json"],
        true,
    );
    tx(&dir, &["--json", "follow", id], true);
    let error = tx(&dir, &["unfollow", id, "@missing", "--json"], false);
    assert!(error["error"].as_str().unwrap().contains("@missing"));
    assert_eq!(tx(&dir, &["--json", "list"], true)[0]["id"], id);
    let result = tx(&dir, &["unfollow", id, id, "--json"], true);
    assert_eq!(result.as_array().unwrap().len(), 1);
    assert_eq!(result[0]["changed"], true);
    assert_eq!(
        tx(&dir, &["unfollow", id, "--json"], true)[0]["changed"],
        false
    );
    assert_eq!(tx(&dir, &["list", "--json"], true), serde_json::json!([]));
    assert_eq!(
        tx(&dir, &["list", "--all", "--json"], true)[0]["enabled"],
        false
    );
}

#[test]
fn machine_mode_distinguishes_empty_history_from_errors() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        ["--json", "history", "-0123456789"],
        ["history", "-0123456789", "--json"],
        ["history", "--json", "-0123456789"],
    ] {
        assert_eq!(tx(&dir, &args, true), serde_json::json!([]));
    }
    assert_eq!(
        tx(&dir, &["digests", "--json"], true),
        serde_json::json!([])
    );
    for args in [
        &["digests", "--limit", "0", "--json"][..],
        &["--json", "transcript", "missing"],
        &["reset", "--json"],
    ] {
        assert!(tx(&dir, args, false)["error"].is_string());
    }
}
