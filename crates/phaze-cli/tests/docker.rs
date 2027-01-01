use std::fs;

use assert_cmd::Command;
use serde_json::Value;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

#[tokio::test]
async fn docker_pin_writes_tag_and_digest() {
    let server = MockServer::start().await;
    let digest = format!("sha256:{}", "a".repeat(64));
    Mock::given(path("/v2/library/nginx/tags/list"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"{"tags":["1.25","1.27","2.0","2.0.1","latest"]}"#),
        )
        .mount(&server)
        .await;
    Mock::given(path("/v2/library/nginx/manifests/2.0.1"))
        .respond_with(
            ResponseTemplate::new(200).insert_header("Docker-Content-Digest", digest.as_str()),
        )
        .mount(&server)
        .await;
    let directory = tempfile::tempdir().expect("directory");
    let manifest = directory.path().join("compose.yaml");
    fs::write(
        &manifest,
        "services:\n  web:\n    image: nginx:1.25 # edge\n",
    )
    .expect("manifest");
    let run = |extra: &[&str]| {
        Command::new(assert_cmd::cargo::cargo_bin!("phaze"))
            .env("PHAZE_CACHE_DIR", "")
            .env("PHAZE_DOCKER_REGISTRY", server.uri())
            .args(["--ecosystem", "docker", "--pin", "--json", "--cwd"])
            .arg(directory.path())
            .args(extra)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone()
    };
    let updates: Value = serde_json::from_slice(&run(&["major"])).expect("JSON");
    assert_eq!(updates[0]["ecosystem"], "docker");
    assert_eq!(updates[0]["next"], format!("2.0.1@{digest}"));
    run(&["major", "-w"]);
    assert_eq!(
        fs::read_to_string(&manifest).expect("written"),
        format!("services:\n  web:\n    image: nginx:2.0.1@{digest} # edge\n")
    );
}
