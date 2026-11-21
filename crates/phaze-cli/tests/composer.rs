use std::fs;

use assert_cmd::Command;
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

fn command() -> Command {
    Command::new(assert_cmd::cargo::cargo_bin!("phaze"))
}

#[tokio::test]
async fn composer_check_write_filters_and_mixed_project() {
    let server = MockServer::start().await;
    Mock::given(path("/p2/acme/pkg.json")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "minified":"composer/2.0","packages":{"acme/pkg":[{"version":"2.3.4"},{"version":"1.2.9"}]}
    }))).mount(&server).await;
    Mock::given(path("/react"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "dist-tags":{"latest":"2.0.0"},"versions":{"2.0.0":{}}
        })))
        .mount(&server)
        .await;
    let directory = tempfile::tempdir().expect("directory");
    let manifest = directory.path().join("composer.json");
    let original = "{\n \"require\":{\"php\":\"^8\",\"acme/pkg\":\"^1.2\"},\n \"require-dev\":{\"acme/pkg\":\"~1.2.3\"}\n}\n";
    fs::write(&manifest, original).expect("manifest");
    let output = command()
        .env("PHAZE_PACKAGIST_URL", server.uri())
        .args(["major", "--json", "--prod", "--fail-on-outdated", "--cwd"])
        .arg(directory.path())
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let updates: Value = serde_json::from_slice(&output).expect("JSON");
    assert_eq!(updates.as_array().expect("array").len(), 1);
    assert_eq!(updates[0]["next"], "^2.3");
    assert_eq!(updates[0]["dependency"]["kind"], "prod");
    assert_eq!(fs::read_to_string(&manifest).expect("unchanged"), original);
    command()
        .env("PHAZE_PACKAGIST_URL", server.uri())
        .args(["major", "-w", "--dev", "--cwd"])
        .arg(directory.path())
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&manifest).expect("written"),
        original.replace("~1.2.3", "~2.3.4")
    );
    fs::write(
        directory.path().join("package.json"),
        r#"{"dependencies":{"react":"^1.0.0"}}"#,
    )
    .expect("npm");
    let output = command()
        .env("PHAZE_PACKAGIST_URL", server.uri())
        .env("npm_config_registry", server.uri())
        .args(["major", "--json", "--cwd"])
        .arg(directory.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let updates: Value = serde_json::from_slice(&output).expect("JSON");
    assert_eq!(updates.as_array().expect("array").len(), 2);
    let output = command()
        .env("PHAZE_PACKAGIST_URL", server.uri())
        .args(["major", "--ecosystem", "composer", "--json", "--cwd"])
        .arg(directory.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let updates: Value = serde_json::from_slice(&output).expect("JSON");
    assert_eq!(updates.as_array().expect("array").len(), 1);
    assert_eq!(updates[0]["ecosystem"], "composer");
    let output = command()
        .env("PHAZE_PACKAGIST_URL", server.uri())
        .env("npm_config_registry", server.uri())
        .args(["--exclude", "*", "--json", "--cwd"])
        .arg(directory.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(output, b"[]\n");
}

#[tokio::test]
async fn empty_unsupported_missing_and_error_projects() {
    let directory = tempfile::tempdir().expect("directory");
    let output = command()
        .arg("--cwd")
        .arg(directory.path())
        .assert()
        .code(2)
        .get_output()
        .stderr
        .clone();
    assert!(
        String::from_utf8(output)
            .expect("UTF-8")
            .contains("no supported manifest")
    );
    let manifest = directory.path().join("composer.json");
    fs::write(
        &manifest,
        r#"{"require":{"php":"^8","a/b":"*","c/d":"^1@dev"}}"#,
    )
    .expect("manifest");
    let output = command()
        .args(["--json", "--cwd"])
        .arg(directory.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(output, b"[]\n");
    let server = MockServer::start().await;
    fs::write(&manifest, r#"{"require":{"missing/pkg":"^1"}}"#).expect("manifest");
    let output = command()
        .env("PHAZE_PACKAGIST_URL", server.uri())
        .arg("--cwd")
        .arg(directory.path())
        .assert()
        .code(2)
        .get_output()
        .stderr
        .clone();
    let stderr = String::from_utf8(output).expect("UTF-8");
    assert!(stderr.contains("missing/pkg") && stderr.contains("404"));
}

#[cfg(unix)]
#[tokio::test]
async fn composer_install_updates_only_changed_packages_and_reports_failure() {
    use std::os::unix::fs::PermissionsExt;
    let server = MockServer::start().await;
    Mock::given(path("/p2/acme/pkg.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "packages":{"acme/pkg":[{"version":"2.0.0"}]}
        })))
        .mount(&server)
        .await;
    let directory = tempfile::tempdir().expect("directory");
    let bin = directory.path().join("bin");
    fs::create_dir(&bin).expect("bin");
    let installer = bin.join("composer");
    fs::write(
        &installer,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > args.txt\nprintf 'installer output\\n'\n",
    )
    .expect("installer");
    fs::set_permissions(&installer, fs::Permissions::from_mode(0o755)).expect("permissions");
    let manifest = directory.path().join("composer.json");
    fs::write(&manifest, r#"{"require":{"acme/pkg":"^1"}}"#).expect("manifest");
    let path = std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(
        &std::env::var_os("PATH").expect("PATH"),
    )))
    .expect("PATH");
    let output = command()
        .env("PATH", &path)
        .env("PHAZE_PACKAGIST_URL", server.uri())
        .args(["major", "-w", "--install", "--json", "--cwd"])
        .arg(directory.path())
        .assert()
        .success()
        .get_output()
        .clone();
    let _: Value = serde_json::from_slice(&output.stdout).expect("unpolluted JSON");
    assert!(
        String::from_utf8(output.stderr)
            .expect("stderr")
            .contains("installer output")
    );
    assert_eq!(
        fs::read_to_string(directory.path().join("args.txt")).expect("arguments"),
        "update\nacme/pkg\n"
    );
    fs::remove_file(directory.path().join("args.txt")).expect("remove");
    command()
        .env("PATH", &path)
        .env("PHAZE_PACKAGIST_URL", server.uri())
        .args(["major", "-w", "--install", "--cwd"])
        .arg(directory.path())
        .assert()
        .success();
    assert!(!directory.path().join("args.txt").exists());
    fs::write(&installer, "#!/bin/sh\nexit 1\n").expect("failing installer");
    fs::write(&manifest, r#"{"require":{"acme/pkg":"^1"}}"#).expect("manifest");
    command()
        .env("PATH", &path)
        .env("PHAZE_PACKAGIST_URL", server.uri())
        .args(["major", "-w", "--install", "--cwd"])
        .arg(directory.path())
        .assert()
        .code(2);
}
