use std::fs;

use assert_cmd::Command;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

const V2_SHA: &str = "2222222222222222222222222222222222222222";

fn pkt(line: &str) -> String {
    format!("{:04x}{line}", line.len() + 4)
}

#[tokio::test]
async fn actions_pin_to_commit_sha_with_major_mode() {
    let server = MockServer::start().await;
    let body = pkt("# service=git-upload-pack\n")
        + "0000"
        + &pkt(&format!("{} refs/tags/v1\0caps\n", "1".repeat(40)))
        + &pkt(&format!("{V2_SHA} refs/tags/v2\n"))
        + "0000";
    Mock::given(path("/acme/tool.git/info/refs"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;
    let directory = tempfile::tempdir().expect("directory");
    let workflows = directory.path().join(".github/workflows");
    fs::create_dir_all(&workflows).expect("directories");
    let workflow = workflows.join("ci.yml");
    fs::write(
        &workflow,
        "jobs:\n  a:\n    steps:\n      - uses: acme/tool@v1\n",
    )
    .expect("workflow");
    Command::new(assert_cmd::cargo::cargo_bin!("phaze"))
        .env("PHAZE_CACHE_DIR", "")
        .env("PHAZE_GITHUB_URL", server.uri())
        .args(["major", "-w", "--pin", "--ecosystem", "actions", "--cwd"])
        .arg(directory.path())
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(workflow).expect("written"),
        format!("jobs:\n  a:\n    steps:\n      - uses: acme/tool@{V2_SHA} # v2\n")
    );
}
