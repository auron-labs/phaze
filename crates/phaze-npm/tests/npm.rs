use std::{fs, path::Path, time::Duration};

use phaze_core::{Cache, Dependency, DependencyKind, Diff, Ecosystem, Mode, Release, Update};
use phaze_npm::{Npm, parse_manifest, registry_spec, rewrite_manifest, updated_spec};
use semver::Version;
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

#[test]
fn round_trip_and_skipped_specs() {
    for text in [
        "{\n\t\"name\": \"demo\",\n\t\"dependencies\": {\"a\": \"^1.0.0\"},\n\t\"z\": 1\n}\n",
        "{\"dependencies\":{\"a\":\"^1.0.0\"},\"name\":\"demo\"}",
        "{\r\n    \"dependencies\": {\"a\": \"^1.0.0\"}\r\n}\r\n",
    ] {
        let dependencies = parse_manifest(Path::new("package.json"), text).expect("valid fixture");
        let update = Update {
            dependency: dependencies[0].clone(),
            next: "^1.4.0".into(),
            diff: Diff::Minor,
        };
        assert_eq!(rewrite_manifest(text, &[]).expect("no-op write"), text);
        assert_eq!(
            rewrite_manifest(text, &[update]).expect("write"),
            text.replace("^1.0.0", "^1.4.0")
        );
    }
    for spec in [
        "workspace:*",
        "file:../a",
        "link:../a",
        "git+https://example.org/a",
        "github:a/b",
        "https://a/b.tgz",
        "*",
        "latest",
        "next",
        "a/b",
    ] {
        assert!(registry_spec("a", spec).is_none(), "{spec}");
    }
    assert_eq!(
        registry_spec("alias", "npm:@scope/a@~1.0.0"),
        Some(("@scope/a", "~1.0.0"))
    );
    assert_eq!(
        updated_spec("npm:@scope/a@~1.0.0", "~1.2.0"),
        "npm:@scope/a@~1.2.0"
    );
    assert!(parse_manifest(Path::new("package.json"), "bad json").is_err());
    assert!(rewrite_manifest("bad json", &[]).is_err());
    assert_eq!(
        parse_manifest(Path::new("package.json"), "{}").expect("empty manifest"),
        [] as [phaze_core::Dependency; 0]
    );
}

#[tokio::test]
async fn registry_discovery_write_and_errors() {
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/a")).and(header("accept", "application/vnd.npm.install-v1+json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"dist-tags":{"latest":"2.0.0"},"versions":{"1.0.0":{},"2.0.0":{},"3.0.0":{"deprecated":"broken"},"bad":{}}}))).expect(1).mount(&server).await;
    let npm = Npm::new(&server.uri()).expect("client");
    let dir = tempfile::tempdir().expect("fixture directory");
    fs::create_dir_all(dir.path().join("packages/a")).expect("nested fixture");
    fs::create_dir_all(dir.path().join("node_modules/a")).expect("ignored fixture");
    let text = "{\n  \"dependencies\": {\"a\": \"^1.0.0\"}\n}\n";
    for file in [
        "package.json",
        "packages/a/package.json",
        "node_modules/a/package.json",
    ] {
        fs::write(dir.path().join(file), text).expect("fixture");
    }
    assert_eq!(
        npm.detect(dir.path(), false)
            .await
            .expect("root discovery")
            .len(),
        1
    );
    assert_eq!(
        npm.detect(dir.path(), true)
            .await
            .expect("recursive discovery")
            .len(),
        2
    );
    let dependency = npm
        .detect(dir.path(), false)
        .await
        .expect("discovery")
        .remove(0);
    let releases = npm.resolve(&dependency).await.expect("mock registry");
    assert_eq!(releases.len(), 2);
    assert!(
        releases
            .iter()
            .any(|r| r.latest && r.version.to_string() == "2.0.0")
    );
    let update = Update {
        dependency,
        next: "^2.0.0".into(),
        diff: Diff::Major,
    };
    npm.apply(&dir.path().join("package.json"), &[update])
        .await
        .expect("write update");
    assert_eq!(
        fs::read_to_string(dir.path().join("package.json")).expect("read result"),
        text.replace("^1.0.0", "^2.0.0")
    );
    let missing = Dependency {
        name: "missing".into(),
        current: "^1.0.0".into(),
        kind: DependencyKind::Prod,
        manifest: "package.json".into(),
    };
    assert!(npm.resolve(&missing).await.is_err());
    Mock::given(path("/empty"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"versions":{}})))
        .mount(&server)
        .await;
    assert_eq!(
        npm.resolve(&Dependency {
            name: "empty".into(),
            ..missing
        })
        .await
        .expect("empty metadata"),
        [] as [phaze_core::Release; 0]
    );
}

#[test]
fn pin_writes_exact_versions() {
    let npm = Npm::new("http://unused.test").expect("client");
    let releases: Vec<_> = ["1.2.3", "1.9.0", "2.0.0"]
        .into_iter()
        .map(|version| Release {
            version: Version::parse(version).expect("fixture version"),
            latest: version == "2.0.0",
        })
        .collect();
    for (name, current, kind, expected) in [
        (
            "a",
            "^1.2.3",
            DependencyKind::Prod,
            Some(("1.9.0", Diff::Minor)),
        ),
        (
            "a",
            "~1.2",
            DependencyKind::Dev,
            Some(("1.2.3", Diff::Patch)),
        ),
        (
            "a",
            "npm:real@^1.2.3",
            DependencyKind::Prod,
            Some(("npm:real@1.9.0", Diff::Minor)),
        ),
        (
            "a",
            "^1.9.0",
            DependencyKind::Prod,
            Some(("1.9.0", Diff::None)),
        ),
        ("a", "1.9.0", DependencyKind::Prod, None),
        ("a", "<2.0.0", DependencyKind::Prod, None),
        (
            "a",
            "^1.2.3",
            DependencyKind::Peer,
            Some(("^1.9.0", Diff::Minor)),
        ),
    ] {
        let dependency = Dependency {
            name: name.into(),
            current: current.into(),
            kind,
            manifest: "package.json".into(),
        };
        let actual = npm
            .pin(&dependency, &releases, Mode::Default)
            .map(|update| (update.next, update.diff));
        assert_eq!(
            actual,
            expected.map(|(next, diff)| (next.to_owned(), diff)),
            "{current} {kind:?}"
        );
    }
}

#[tokio::test]
async fn latest_falls_back_when_the_tagged_release_is_too_new() {
    let server = MockServer::start().await;
    Mock::given(path("/a"))
        .and(header("accept", "application/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "dist-tags": {"latest": "2.1.0"},
            "versions": {"1.0.0": {}, "2.0.0": {}, "2.1.0-rc.1": {}, "2.1.0": {}, "3.0.0": {}},
            "time": {
                "created": "2025-01-01T00:00:00.000Z",
                "1.0.0": "2025-01-01T00:00:00.000Z",
                "2.0.0": "2026-01-01T00:00:00.000Z",
                "2.1.0-rc.1": "2026-01-02T00:00:00.000Z",
                "2.1.0": "2026-03-01T00:00:00.000Z",
                "3.0.0": "2026-01-03T00:00:00.000Z"
            }
        })))
        .mount(&server)
        .await;
    let mut npm = Npm::new(&server.uri()).expect("client");
    assert!(npm.require_published_before(
        phaze_core::publish_time("2026-02-01T00:00:00Z").expect("cutoff")
    ));
    let dependency = Dependency {
        name: "a".into(),
        current: "^1.0.0".into(),
        kind: DependencyKind::Prod,
        manifest: "package.json".into(),
    };
    let releases = npm.resolve(&dependency).await.expect("dated releases");
    let next = |mode| {
        npm.update(&dependency, &releases, mode)
            .map(|update| update.next)
    };
    assert_eq!(next(Mode::Latest).as_deref(), Some("^2.0.0"));
    assert_eq!(next(Mode::Major).as_deref(), Some("^3.0.0"));
}

#[tokio::test]
async fn cached_metadata_is_kept_apart_by_format() {
    let server = MockServer::start().await;
    let versions = json!({"1.0.0":{},"1.5.0":{}});
    for (accept, body) in [
        (
            "application/vnd.npm.install-v1+json",
            json!({"versions":versions}),
        ),
        (
            "application/json",
            json!({"versions":versions,"time":{"1.0.0":"2020-01-01T00:00:00Z"}}),
        ),
    ] {
        Mock::given(path("/a"))
            .and(header("accept", accept))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
    }
    let cache = tempfile::tempdir().expect("cache");
    let dependency = Dependency {
        name: "a".into(),
        current: "^1.0.0".into(),
        kind: DependencyKind::Prod,
        manifest: "package.json".into(),
    };
    let cutoff = time::OffsetDateTime::now_utc();
    // The publish times are only in the full metadata, which the first entry must not stand in for.
    for (cutoff, expected) in [(None, 2), (Some(cutoff), 1)] {
        for _ in 0..2 {
            let mut npm = Npm::new(&server.uri()).expect("client");
            npm.use_cache(Cache::new(cache.path(), Duration::from_mins(10)));
            if let Some(cutoff) = cutoff {
                npm.require_published_before(cutoff);
            }
            let releases = npm.resolve(&dependency).await.expect("releases");
            assert_eq!(releases.len(), expected);
        }
    }
}
