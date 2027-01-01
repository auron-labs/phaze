use std::fs;

use assert_cmd::Command;
use serde_json::Value;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

fn command() -> Command {
    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("phaze"));
    command.env("PHAZE_CACHE_DIR", "");
    command
}

#[tokio::test]
async fn go_check_write_and_ecosystem_filter() {
    let server = MockServer::start().await;
    Mock::given(path("/golang.org/x/text/@v/list"))
        .respond_with(ResponseTemplate::new(200).set_body_string("v0.3.0\nv0.14.0\nv0.15.0\n"))
        .mount(&server)
        .await;
    Mock::given(path("/golang.org/x/text/@v/v0.15.0.mod"))
        .respond_with(ResponseTemplate::new(200).set_body_string("module golang.org/x/text\n"))
        .mount(&server)
        .await;
    let directory = tempfile::tempdir().expect("directory");
    let manifest = directory.path().join("go.mod");
    let original = "module example.com/app\n\ngo 1.22\n\nrequire golang.org/x/text  v0.3.0\n";
    fs::write(&manifest, original).expect("manifest");
    let output = command()
        .env("PHAZE_GOPROXY", server.uri())
        .args(["--json", "--fail-on-outdated", "--ecosystem", "go", "--cwd"])
        .arg(directory.path())
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let updates: Value = serde_json::from_slice(&output).expect("JSON");
    assert_eq!(updates.as_array().expect("array").len(), 1);
    assert_eq!(updates[0]["ecosystem"], "go");
    assert_eq!(updates[0]["next"], "v0.15.0");
    assert_eq!(updates[0]["diff"], "minor");
    assert_eq!(fs::read_to_string(&manifest).expect("unchanged"), original);
    command()
        .env("PHAZE_GOPROXY", server.uri())
        .args(["patch", "-w", "--cwd"])
        .arg(directory.path())
        .assert()
        .success();
    assert_eq!(fs::read_to_string(&manifest).expect("unchanged"), original);
    command()
        .env("PHAZE_GOPROXY", server.uri())
        .args(["-w", "--cwd"])
        .arg(directory.path())
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&manifest).expect("written"),
        original.replace("v0.3.0", "v0.15.0")
    );
    let output = command()
        .env("PHAZE_GOPROXY", server.uri())
        .args(["--ecosystem", "cargo", "--json", "--cwd"])
        .arg(directory.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(output, b"[]\n");
}

#[tokio::test]
async fn go_missing_module_reports_error() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().expect("directory");
    fs::write(
        directory.path().join("go.mod"),
        "module x\n\nrequire example.com/missing v1.0.0\n",
    )
    .expect("manifest");
    let output = command()
        .env("PHAZE_GOPROXY", server.uri())
        .arg("--cwd")
        .arg(directory.path())
        .assert()
        .code(2)
        .get_output()
        .stderr
        .clone();
    let stderr = String::from_utf8(output).expect("UTF-8");
    assert!(
        stderr.contains("example.com/missing") && stderr.contains("404"),
        "{stderr}"
    );
}
