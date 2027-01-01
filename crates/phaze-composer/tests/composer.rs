use phaze_composer::Composer;
use phaze_core::{Cache, Dependency, DependencyKind, Ecosystem, Mode};
use serde_json::json;
use std::{fs, time::Duration};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

#[tokio::test]
async fn resolves_composer_patch_stability_and_partial_tags() {
    let server = MockServer::start().await;
    Mock::given(path("/p2/acme/pkg.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "minified":"composer/2.0", "packages":{"acme/pkg":[
                {"version":"1.2.3"}, {"version":"1.2.3-p1"}, {"version":"1.2.3-pl10"},
                {"version":"2.0.0-b2"}, {"version":"2.0.0-b10"}, {"version":"v3.4"}, {"version":"4"}
            ]}
        })))
        .mount(&server)
        .await;
    let composer = Composer::new(&server.uri()).expect("client");
    let dependency = Dependency {
        name: "acme/pkg".into(),
        current: "^1.2.3".into(),
        kind: DependencyKind::Prod,
        manifest: "composer.json".into(),
    };
    let releases = composer
        .resolve(&dependency)
        .await
        .expect("resolve versions");
    assert_eq!(releases.len(), 7);
    assert_eq!(
        composer
            .update(&dependency, &releases, Mode::Default)
            .expect("stable patch update")
            .next,
        "^1.2.3-patch10"
    );
    assert_eq!(
        composer
            .update(&dependency, &releases, Mode::Latest)
            .expect("latest padded tag")
            .next,
        "^4.0.0"
    );
    assert!(
        releases
            .iter()
            .any(|release| release.version.to_string() == "3.4.0")
    );
    let betas: Vec<_> = releases
        .iter()
        .filter(|release| !release.version.pre.is_empty())
        .cloned()
        .collect();
    assert_eq!(
        composer
            .update(&dependency, &betas, Mode::Newest)
            .expect("newest beta")
            .next,
        "^2.0.0-beta.10"
    );
}

#[tokio::test]
async fn discovery_resolution_and_token_rewrite() {
    let server = MockServer::start().await;
    Mock::given(path("/p2/acme/pkg.json")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "minified":"composer/2.0", "packages":{"acme/pkg":[
            {"version":"v2.3.4","abandoned":true,"name":"acme/pkg"},
            {"version":"1.2.9"}, {"version":"3.0.0-RC1"}, {"version":"dev-main"}, {"version":"1.2.3.4"}
        ]}
    }))).mount(&server).await;
    let composer = Composer::new(&server.uri()).expect("client");
    let directory = tempfile::tempdir().expect("directory");
    let manifest = directory.path().join("composer.json");
    let text = "{\n \"require\": {\"php\": \"^8.2\", \"ext-json\": \"*\", \"acme/pkg\": \"^1.2\"},\n \"require-dev\": {\"acme/pkg\": \"~1.2.3\", \"skip/pkg\": \"1.*\"},\n \"extra\": {\"acme/pkg\": \"^1.2\"}\n}";
    fs::write(&manifest, text).expect("manifest");
    for child in [
        "vendor/nested",
        "node_modules/nested",
        ".git/nested",
        "child",
    ] {
        let path = directory.path().join(child);
        fs::create_dir_all(&path).expect("child directory");
        fs::write(
            path.join("composer.json"),
            r#"{"require":{"child/pkg":"^1"}}"#,
        )
        .expect("child manifest");
    }
    #[cfg(unix)]
    {
        let outside = directory.path().join("vendor/nested");
        std::os::unix::fs::symlink(outside, directory.path().join("linked")).expect("symlink");
    }
    assert_eq!(
        composer
            .detect(directory.path(), true)
            .await
            .expect("recursive")
            .len(),
        3
    );
    let dependencies = composer
        .detect(directory.path(), false)
        .await
        .expect("detect");
    assert_eq!(dependencies.len(), 2);
    assert_eq!(dependencies[1].kind, DependencyKind::Dev);
    let releases = composer.resolve(&dependencies[0]).await.expect("resolve");
    assert_eq!(releases.len(), 3);
    assert_eq!(
        releases
            .iter()
            .find(|r| r.latest)
            .expect("latest")
            .version
            .to_string(),
        "2.3.4"
    );
    let update = composer
        .update(&dependencies[0], &releases, Mode::Major)
        .expect("update");
    composer.apply(&manifest, &[update]).await.expect("apply");
    assert_eq!(
        fs::read_to_string(&manifest).expect("written"),
        text.replacen("\"acme/pkg\": \"^1.2\"", "\"acme/pkg\": \"^2.3\"", 1)
    );
    let update = composer
        .update(&dependencies[0], &releases, Mode::Major)
        .expect("update");
    assert!(composer.apply(&manifest, &[update]).await.is_err());
}

#[tokio::test]
async fn empty_malformed_missing_and_http_errors() {
    let server = MockServer::start().await;
    for (name, body) in [("empty/pkg", "{}"), ("bad/pkg", "invalid")] {
        Mock::given(path(format!("/p2/{name}.json")))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
    }
    let composer = Composer::new(&server.uri()).expect("client");
    let directory = tempfile::tempdir().expect("directory");
    assert_eq!(
        composer
            .detect(directory.path(), true)
            .await
            .expect("empty"),
        [] as [phaze_core::Dependency; 0]
    );
    let manifest = directory.path().join("composer.json");
    fs::write(&manifest, "broken").expect("manifest");
    assert!(composer.detect(directory.path(), false).await.is_err());
    assert!(composer.apply(&manifest, &[]).await.is_err());
    for name in ["empty/pkg", "bad/pkg", "missing/pkg"] {
        let dep = Dependency {
            name: name.into(),
            current: "^1".into(),
            kind: DependencyKind::Prod,
            manifest: manifest.clone(),
        };
        let result = composer.resolve(&dep).await;
        if name == "empty/pkg" {
            assert_eq!(
                result.expect("empty metadata"),
                [] as [phaze_core::Release; 0]
            );
        } else {
            assert!(result.expect_err("error").to_string().contains(name));
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn writing_follows_manifest_symlink_and_preserves_permissions() {
    let directory = tempfile::tempdir().expect("directory");
    let target = directory.path().join("actual.json");
    let manifest = directory.path().join("composer.json");
    fs::write(&target, "{\"require\":{\"a/b\":\"^1\"}}\n").expect("manifest");
    let permissions = fs::metadata(&target).expect("metadata").permissions();
    std::os::unix::fs::symlink(&target, &manifest).expect("symlink");
    let composer = Composer::new("http://localhost").expect("client");
    let dependencies = composer
        .detect(directory.path(), false)
        .await
        .expect("detect");
    let update = phaze_core::Update {
        dependency: dependencies[0].clone(),
        next: "^2".into(),
        diff: phaze_core::Diff::Major,
    };
    composer.apply(&manifest, &[update]).await.expect("apply");
    assert!(
        fs::symlink_metadata(&manifest)
            .expect("metadata")
            .is_symlink()
    );
    assert_eq!(
        fs::metadata(&target).expect("metadata").permissions(),
        permissions
    );
    assert_eq!(
        fs::read_to_string(&target).expect("content"),
        "{\"require\":{\"a/b\":\"^2\"}}\n"
    );
}

#[tokio::test]
async fn skips_releases_newer_than_the_cutoff() {
    let server = MockServer::start().await;
    // The minified format omits a time equal to the previous entry's.
    Mock::given(path("/p2/acme/pkg.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "minified":"composer/2.0", "packages":{"acme/pkg":[
                {"version":"1.4.0","time":"2026-03-01T00:00:00+00:00"}, {"version":"1.3.0"},
                {"version":"1.2.0","time":"2026-01-01T00:00:00+00:00"}, {"version":"1.1.0"}
            ]}
        })))
        .mount(&server)
        .await;
    let mut composer = Composer::new(&server.uri()).expect("client");
    assert!(composer.require_published_before(
        phaze_core::publish_time("2026-02-01T00:00:00Z").expect("cutoff")
    ));
    let releases = composer
        .resolve(&Dependency {
            name: "acme/pkg".into(),
            current: "^1.0".into(),
            kind: DependencyKind::Prod,
            manifest: "composer.json".into(),
        })
        .await
        .expect("dated releases");
    let kept: Vec<_> = releases
        .iter()
        .map(|release| (release.version.to_string(), release.latest))
        .collect();
    assert_eq!(kept, [("1.2.0".into(), true), ("1.1.0".into(), false)]);
}

#[tokio::test]
async fn a_repeat_lookup_is_served_from_the_cache() {
    let server = MockServer::start().await;
    Mock::given(path("/p2/acme/pkg.json"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"packages":{"acme/pkg":[{"version":"1.2.0"}]}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let cache = tempfile::tempdir().expect("cache");
    let dependency = Dependency {
        name: "acme/pkg".into(),
        current: "^1".into(),
        kind: DependencyKind::Prod,
        manifest: "composer.json".into(),
    };
    for _ in 0..2 {
        let mut composer = Composer::new(&server.uri()).expect("client");
        composer.use_cache(Cache::new(cache.path(), Duration::from_mins(10)));
        let releases = composer.resolve(&dependency).await.expect("releases");
        assert_eq!(releases[0].version.to_string(), "1.2.0");
    }
}
