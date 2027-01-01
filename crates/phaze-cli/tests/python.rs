use std::fs;

use assert_cmd::Command;
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

#[tokio::test]
async fn checks_and_writes_python_in_a_mixed_project() {
    let server = MockServer::start().await;
    Mock::given(path("/pypi/demo/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "info": {"version":"2.4.1"},
            "releases": {"2.4.1":[{"yanked":false}]}
        })))
        .expect(3)
        .mount(&server)
        .await;
    Mock::given(path("/react"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "dist-tags":{"latest":"2.0.0"},"versions":{"2.0.0":{}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let directory = tempfile::tempdir().expect("directory");
    let pyproject = directory.path().join("pyproject.toml");
    let requirements = directory.path().join("requirements-ci.txt");
    let source = "# keep\n[dependency-groups]\nqa = ['demo==1.2']\n";
    let pins = "demo[extra]==1.2  # keep";
    fs::write(&pyproject, source).expect("pyproject");
    fs::write(&requirements, pins).expect("requirements");
    fs::write(
        directory.path().join("package.json"),
        r#"{"dependencies":{"react":"^1.0.0"}}"#,
    )
    .expect("package.json");

    let command = || {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin!("phaze"));
        command
            .env("PHAZE_CACHE_DIR", "")
            .env("PHAZE_PYPI_URL", server.uri())
            .env("npm_config_registry", server.uri())
            .args(["major", "--json", "--cwd"])
            .arg(directory.path());
        command
    };
    let output = command()
        .arg("--fail-on-outdated")
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let updates: Vec<Value> = serde_json::from_slice(&output).expect("JSON");
    assert_eq!(updates.len(), 3);
    assert_eq!(updates[0]["ecosystem"], "npm");
    assert_eq!(updates[1]["ecosystem"], "python");
    assert_eq!(updates[1]["dependency"]["kind"], "dev");
    assert_eq!(updates[2]["next"], "==2.4.1");
    assert_eq!(fs::read_to_string(&requirements).expect("dry run"), pins);

    command()
        .args(["--ecosystem", "python", "--dev", "-w", "--install"])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&pyproject).expect("updated"),
        source.replace("1.2", "2.4.1")
    );
    assert_eq!(
        fs::read_to_string(&requirements).expect("filtered out"),
        pins
    );
}
