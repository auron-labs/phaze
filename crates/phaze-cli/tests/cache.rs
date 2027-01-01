#![expect(
    clippy::expect_used,
    reason = "fixture helpers fail the test by panicking"
)]

use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime},
};

use assert_cmd::Command;
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

fn metadata(latest: &str) -> ResponseTemplate {
    let mut versions = serde_json::Map::new();
    for version in ["1.0.0", "1.5.0", latest] {
        versions.insert(version.to_owned(), json!({}));
    }
    ResponseTemplate::new(200)
        .set_body_json(json!({"dist-tags":{"latest":latest},"versions":versions}))
}

fn project() -> tempfile::TempDir {
    let directory = tempfile::tempdir().expect("project");
    fs::write(
        directory.path().join("package.json"),
        "{\"dependencies\":{\"react\":\"^1.0.0\"}}\n",
    )
    .expect("npm fixture");
    directory
}

fn command(server: &MockServer, project: &Path) -> Command {
    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("phaze"));
    command
        .env("npm_config_registry", server.uri())
        .args(["--json", "--cwd"])
        .arg(project);
    command
}

/// Run against the cache in `cache` and return the updates.
fn check(server: &MockServer, project: &Path, cache: &Path, args: &[&str]) -> Value {
    let output = command(server, project)
        .env("PHAZE_CACHE_DIR", cache)
        .args(args)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_slice(&output).expect("JSON output")
}

fn next(updates: &Value) -> &str {
    updates[0]["next"].as_str().expect("one update")
}

async fn requests(server: &MockServer) -> usize {
    server.received_requests().await.expect("recorded").len()
}

/// Make every entry look `seconds` old.
fn age(cache: &Path, seconds: u64) {
    let modified = SystemTime::now() - Duration::from_secs(seconds);
    for entry in fs::read_dir(cache).expect("cache directory") {
        fs::File::options()
            .write(true)
            .open(entry.expect("entry").path())
            .and_then(|file| file.set_modified(modified))
            .expect("set mtime");
    }
}

#[tokio::test]
async fn repeat_runs_reuse_the_cache_until_it_expires() {
    let server = MockServer::start().await;
    Mock::given(path("/react"))
        .respond_with(metadata("2.0.0"))
        .mount(&server)
        .await;
    let (project, cache) = (project(), tempfile::tempdir().expect("cache"));
    let run = |args: &[&str]| check(&server, project.path(), cache.path(), args);

    let first = run(&[]);
    assert_eq!(next(&first), "^1.5.0");
    assert_eq!(run(&[]), first);
    // The registry data is cached, so another mode selects from the same entry.
    assert_eq!(next(&run(&["major"])), "^2.0.0");
    assert_eq!(requests(&server).await, 1);

    // Ten minutes is the default window.
    age(cache.path(), 9 * 60);
    run(&[]);
    assert_eq!(requests(&server).await, 1);
    age(cache.path(), 11 * 60);
    run(&["--cache-ttl", "60"]);
    assert_eq!(requests(&server).await, 1);
    assert_eq!(run(&[]), first);
    assert_eq!(requests(&server).await, 2);
    run(&[]);
    assert_eq!(requests(&server).await, 2);
}

#[tokio::test]
async fn a_zero_ttl_fetches_again_and_updates_the_entry() {
    let server = MockServer::start().await;
    Mock::given(path("/react"))
        .respond_with(metadata("2.0.0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/react"))
        .respond_with(metadata("3.0.0"))
        .mount(&server)
        .await;
    let (project, cache) = (project(), tempfile::tempdir().expect("cache"));
    let run = |args: &[&str]| check(&server, project.path(), cache.path(), args);

    assert_eq!(next(&run(&["major"])), "^2.0.0");
    assert_eq!(next(&run(&["major", "--cache-ttl", "0"])), "^3.0.0");
    assert_eq!(next(&run(&["major"])), "^3.0.0");
    assert_eq!(requests(&server).await, 2);
}

#[tokio::test]
async fn a_failed_lookup_is_retried_on_the_next_run() {
    let server = MockServer::start().await;
    Mock::given(path("/react"))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/react"))
        .respond_with(metadata("2.0.0"))
        .mount(&server)
        .await;
    let (project, cache) = (project(), tempfile::tempdir().expect("cache"));

    command(&server, project.path())
        .env("PHAZE_CACHE_DIR", cache.path())
        .assert()
        .code(2);
    let updates = check(&server, project.path(), cache.path(), &[]);
    assert_eq!(next(&updates), "^1.5.0");
    assert_eq!(requests(&server).await, 2);
}

#[tokio::test]
async fn the_cache_directory_follows_the_environment() {
    let server = MockServer::start().await;
    Mock::given(path("/react"))
        .respond_with(metadata("2.0.0"))
        .mount(&server)
        .await;
    let project = project();
    let root = tempfile::tempdir().expect("cache root");
    let (xdg, home) = (root.path().join("xdg"), root.path().join("home"));
    let entries = |directory: &Path| fs::read_dir(directory).map_or(0, Iterator::count);
    let run = || {
        let mut command = command(&server, project.path());
        command
            .env_remove("PHAZE_CACHE_DIR")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("LOCALAPPDATA")
            .env("HOME", &home);
        command
    };

    // An empty PHAZE_CACHE_DIR turns the cache off, whatever else is set.
    run()
        .env("PHAZE_CACHE_DIR", "")
        .env("XDG_CACHE_HOME", &xdg)
        .assert()
        .success();
    assert!(!xdg.exists() && !home.exists());

    run().env("XDG_CACHE_HOME", &xdg).assert().success();
    assert_eq!(entries(&xdg.join("phaze")), 1);
    assert!(!home.exists());

    run().assert().success();
    assert_eq!(entries(&home.join(".cache/phaze")), 1);
    assert_eq!(requests(&server).await, 3);
}
