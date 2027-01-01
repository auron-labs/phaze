use std::fs;

use assert_cmd::Command;
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

fn command() -> Command {
    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("phaze"));
    command.env("PHAZE_CACHE_DIR", "");
    command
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

#[tokio::test]
async fn mixed_ecosystems_and_restriction() {
    let server = MockServer::start().await;
    Mock::given(path("/react"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"dist-tags":{"latest":"2.0.0"},"versions":{"2.0.0":{}}})),
        )
        .mount(&server)
        .await;
    Mock::given(path("/se/rd/serde"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("{\"vers\":\"2.5.0\",\"yanked\":false}\n"),
        )
        .mount(&server)
        .await;
    let directory = tempfile::tempdir().expect("mixed fixture");
    let npm = directory.path().join("package.json");
    let cargo = directory.path().join("Cargo.toml");
    fs::write(&npm, "{\"dependencies\":{\"react\":\"^1.0.0\"}}\n").expect("npm fixture");
    fs::write(&cargo, "[dependencies]\nserde = \"1\" # retain\n").expect("Cargo fixture");
    let output = command()
        .env("npm_config_registry", server.uri())
        .env("PHAZE_CARGO_INDEX", server.uri())
        .args(["major", "--json", "--cwd"])
        .arg(directory.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let updates: Vec<Value> = serde_json::from_slice(&output).expect("mixed JSON");
    assert_eq!(updates.len(), 2);
    assert!(
        updates
            .iter()
            .any(|update| update["ecosystem"] == "npm" && update["next"] == "^2.0.0")
    );
    assert!(
        updates
            .iter()
            .any(|update| update["ecosystem"] == "cargo" && update["next"] == "2")
    );
    let output = command()
        .env("npm_config_registry", server.uri())
        .env("PHAZE_CARGO_INDEX", server.uri())
        .args(["major", "-w", "--json", "--ecosystem", "cargo", "--cwd"])
        .arg(directory.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let updates: Vec<Value> = serde_json::from_slice(&output).expect("filtered JSON");
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0]["ecosystem"], "cargo");
    assert_eq!(
        fs::read_to_string(&cargo).expect("Cargo update"),
        "[dependencies]\nserde = \"2\" # retain\n"
    );
    assert_eq!(
        fs::read_to_string(&npm).expect("npm unchanged"),
        "{\"dependencies\":{\"react\":\"^1.0.0\"}}\n"
    );
    command()
        .args(["--ecosystem", "unknown", "--cwd"])
        .arg(directory.path())
        .assert()
        .code(2);
    let empty = tempfile::tempdir().expect("empty fixture");
    command()
        .args(["--json", "--cwd"])
        .arg(empty.path())
        .assert()
        .success();
}

#[tokio::test]
async fn prints_a_table_per_ecosystem() {
    let server = MockServer::start().await;
    Mock::given(path("/react"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"dist-tags":{"latest":"2.0.0"},"versions":{"2.0.0":{}}})),
        )
        .mount(&server)
        .await;
    Mock::given(path("/se/rd/serde"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("{\"vers\":\"1.0.0\",\"yanked\":false}\n"),
        )
        .mount(&server)
        .await;
    let directory = tempfile::tempdir().expect("fixture directory");
    fs::write(
        directory.path().join("package.json"),
        "{\"dependencies\":{\"react\":\"^1.0.0\"}}\n",
    )
    .expect("npm fixture");
    fs::write(
        directory.path().join("Cargo.toml"),
        "[dependencies]\nserde = \"1\"\n",
    )
    .expect("Cargo fixture");
    let output = command()
        .env("npm_config_registry", server.uri())
        .env("PHAZE_CARGO_INDEX", server.uri())
        .args(["major", "--cwd"])
        .arg(directory.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let output = String::from_utf8(output).expect("UTF-8");
    assert!(output.contains("npm · 1 update(s)"), "{output}");
    assert!(output.contains("Package"), "{output}");
    assert!(
        output.contains("react") && output.contains("^2.0.0"),
        "{output}"
    );
    assert!(output.contains("cargo: up to date"), "{output}");
    assert!(!output.contains('\x1b'), "{output:?}");
}

#[tokio::test]
async fn pin_writes_exact_versions_and_is_idempotent() {
    let server = MockServer::start().await;
    Mock::given(path("/react"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"dist-tags":{"latest":"2.0.0"},"versions":{"1.0.0":{},"1.5.0":{},"2.0.0":{}}}),
        ))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().expect("fixture directory");
    let manifest = dir.path().join("package.json");
    fs::write(&manifest, "{\"dependencies\":{\"react\":\"^1.0.0\"}}\n").expect("fixture manifest");
    command()
        .env("npm_config_registry", server.uri())
        .args(["--pin", "-w", "--cwd"])
        .arg(dir.path())
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&manifest).expect("pinned manifest"),
        "{\"dependencies\":{\"react\":\"1.5.0\"}}\n"
    );
    let output = command()
        .env("npm_config_registry", server.uri())
        .args(["--pin", "--json", "--cwd"])
        .arg(dir.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(String::from_utf8(output).expect("UTF-8"), "[]\n");
}

#[tokio::test]
async fn failures_are_reported_to_the_environment_dsn() {
    let server = MockServer::start().await;
    Mock::given(path("/api/1/envelope/"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().expect("fixture directory");
    command()
        .env(
            "PHAZE_SENTRY_DSN",
            format!("http://key@{}/1", server.address()),
        )
        .arg("--cwd")
        .arg(dir.path().join("missing"))
        .assert()
        .code(2);
    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(requests.len(), 1);
    assert!(String::from_utf8_lossy(&requests[0].body).contains("opening "));
}

async fn react_registry() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/react"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"dist-tags":{"latest":"2.0.0"},"versions":{"1.0.0":{},"2.0.0":{}}}),
        ))
        .mount(&server)
        .await;
    server
}

const REACT_MANIFEST: &str = "{\"dependencies\":{\"react\":\"^1.0.0\"}}\n";

#[tokio::test]
async fn a_failed_lookup_writes_nothing() {
    let server = react_registry().await;
    let directory = tempfile::tempdir().expect("fixture");
    let npm = directory.path().join("package.json");
    fs::write(&npm, REACT_MANIFEST).expect("npm fixture");
    // Composer is checked after npm, and its package is unknown to the registry.
    fs::write(
        directory.path().join("composer.json"),
        "{\"require\":{\"vendor/missing\":\"^1.0\"}}\n",
    )
    .expect("Composer fixture");
    command()
        .env("npm_config_registry", server.uri())
        .env("PHAZE_PACKAGIST_URL", server.uri())
        .args(["major", "-w", "--cwd"])
        .arg(directory.path())
        .assert()
        .code(2);
    assert_eq!(
        fs::read_to_string(&npm).expect("npm manifest"),
        REACT_MANIFEST
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_write_restores_earlier_manifests() {
    use std::os::unix::fs::PermissionsExt;

    let server = react_registry().await;
    let directory = tempfile::tempdir().expect("fixture");
    let manifests = ["a", "b"].map(|name| {
        let project = directory.path().join(name);
        fs::create_dir(&project).expect("project directory");
        fs::write(project.join("package.json"), REACT_MANIFEST).expect("npm fixture");
        project.join("package.json")
    });
    let locked = directory.path().join("b");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).expect("lock directory");
    let assert = command()
        .env("npm_config_registry", server.uri())
        .args(["major", "-rw", "--cwd"])
        .arg(directory.path())
        .assert();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("unlock directory");
    assert.code(2);
    for manifest in manifests {
        assert_eq!(
            fs::read_to_string(manifest).expect("npm manifest"),
            REACT_MANIFEST
        );
    }
}

#[tokio::test]
async fn min_age_counts_days_and_rejects_undated_ecosystems() {
    let released = time::OffsetDateTime::now_utc() - time::Duration::days(5);
    let server = MockServer::start().await;
    Mock::given(path("/react"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "dist-tags":{"latest":"1.5.0"},
            "versions":{"1.0.0":{},"1.5.0":{}},
            "time":{"1.0.0":"2020-01-01T00:00:00Z","1.5.0":format!("{}T00:00:00Z", released.date())}
        })))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().expect("fixture directory");
    fs::write(dir.path().join("package.json"), REACT_MANIFEST).expect("npm fixture");
    let check = |args: &[&str]| {
        command()
            .env("npm_config_registry", server.uri())
            .args(["--fail-on-outdated", "--cwd"])
            .arg(dir.path())
            .args(args)
            .assert()
    };
    check(&["--min-age", "3"]).code(1);
    check(&["--min-age", "8"]).code(0);

    fs::write(
        dir.path().join("compose.yaml"),
        "services:\n  web:\n    image: nginx:1.25\n",
    )
    .expect("Compose fixture");
    let output = check(&["--min-age", "8"]).code(2).get_output().clone();
    let stderr = String::from_utf8(output.stderr).expect("UTF-8");
    assert!(stderr.contains("docker"), "{stderr}");
    check(&["--min-age", "8", "--ecosystem", "npm"]).code(0);
    check(&["--min-age", "8", "--exclude", "nginx"]).code(0);
}
