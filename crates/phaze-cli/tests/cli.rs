use std::fs;

use assert_cmd::Command;
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

fn command() -> Command {
    Command::new(assert_cmd::cargo::cargo_bin!("phaze"))
}

#[tokio::test]
async fn checks_filters_writes_and_ci_status() {
    let server = MockServer::start().await;
    for name in ["react", "typescript"] {
        Mock::given(path(format!("/{name}"))).respond_with(ResponseTemplate::new(200).set_body_json(json!({"dist-tags":{"latest":"2.0.0"},"versions":{"1.0.0":{},"1.5.0":{},"2.0.0":{}}}))).mount(&server).await;
    }
    let dir = tempfile::tempdir().expect("fixture directory");
    let manifest = dir.path().join("package.json");
    let original = "{\n  \"name\": \"fixture\",\n  \"dependencies\": {\"react\": \"^1.0.0\"},\n  \"devDependencies\": {\"typescript\": \"~1.0.0\"}\n}\n";
    fs::write(&manifest, original).expect("fixture manifest");
    let output = command()
        .env("npm_config_registry", server.uri())
        .arg("--cwd")
        .arg(dir.path())
        .args(["--json", "--prod", "--fail-on-outdated"])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let updates: Value = serde_json::from_slice(&output).expect("JSON output");
    assert_eq!(updates.as_array().expect("array").len(), 1);
    assert_eq!(updates[0]["next"], "^1.5.0");
    assert_eq!(
        fs::read_to_string(&manifest).expect("unchanged manifest"),
        original
    );
    command()
        .env("npm_config_registry", server.uri())
        .args(["major", "-w", "--include", "/^react$/", "--cwd"])
        .arg(dir.path())
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&manifest).expect("updated manifest"),
        original.replace("^1.0.0", "^2.0.0")
    );
    let output = command()
        .env("npm_config_registry", server.uri())
        .args(["--json", "--exclude", "*", "--cwd"])
        .arg(dir.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(String::from_utf8(output).expect("UTF-8"), "[]\n");
    command()
        .env("npm_config_registry", server.uri())
        .args(["--include", "/[/", "--cwd"])
        .arg(dir.path())
        .assert()
        .code(2);
    fs::write(&manifest, "invalid json").expect("invalid fixture");
    command()
        .env("npm_config_registry", server.uri())
        .arg("--cwd")
        .arg(dir.path())
        .assert()
        .code(2);
}
