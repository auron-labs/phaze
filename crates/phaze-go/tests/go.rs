#![expect(
    clippy::expect_used,
    reason = "fixture helpers fail the test by panicking"
)]

use std::{fs, path::Path, time::Duration};

use phaze_core::{Cache, Check, Dependency, DependencyKind, Ecosystem, Mode, Release};
use phaze_go::{
    Go, escape, excluded, is_pseudo, parse_manifest, parse_version, retractions, rewrite_manifest,
};
use semver::Version;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

const MANIFEST: &str = "// retain header\r\nmodule example.com/app\r\n\r\ngo 1.22\r\n\r\nrequire github.com/single/mod v1.0.0 // retain comment\r\n\r\nrequire (\r\n\tgithub.com/BurntSushi/toml v1.2.0\r\n\t\"golang.org/x/text\" v0.3.0\r\n\tgithub.com/indirect/mod v1.0.0 // indirect\r\n\tgithub.com/local/mod v1.0.0\r\n\tgithub.com/pinned/mod v1.0.0\r\n\tgithub.com/other/mod v1.0.0\r\n\tgithub.com/pseudo/mod v0.0.0-20230101120000-abcdef123456\r\n\tgithub.com/old/mod v2.0.0+incompatible\r\n\tgopkg.in/yaml.v3 v3.0.1\r\n)\r\n\r\nreplace github.com/local/mod => ../local\r\nreplace github.com/pinned/mod v1.0.0 => github.com/fork/mod v1.1.0\r\nreplace github.com/other/mod v0.9.0 => ../other\r\n\r\nexclude golang.org/x/text v0.3.8\r\n";

fn releases(versions: &[&str], latest: &str) -> Vec<Release> {
    versions
        .iter()
        .map(|version| Release {
            version: parse_version(version).expect("fixture version"),
            latest: *version == latest,
        })
        .collect()
}

fn dependency(current: &str) -> Dependency {
    Dependency {
        name: "example.com/mod".into(),
        current: current.into(),
        kind: DependencyKind::Prod,
        manifest: "go.mod".into(),
    }
}

#[test]
fn manifest_round_trip_and_skips() {
    let deps = parse_manifest(Path::new("go.mod"), MANIFEST);
    let names: Vec<_> = deps.iter().map(|dep| dep.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "github.com/single/mod",
            "github.com/BurntSushi/toml",
            "golang.org/x/text",
            "github.com/other/mod",
            "github.com/pseudo/mod",
            "github.com/old/mod",
            "gopkg.in/yaml.v3",
        ]
    );
    assert!(deps.iter().all(|dep| dep.kind == DependencyKind::Prod));
    assert_eq!(rewrite_manifest(MANIFEST, &[]), MANIFEST);
    let go = Go::new("http://unused.test", "").expect("client");
    let updates: Vec<_> = deps
        .iter()
        .filter(|dep| dep.name == "golang.org/x/text" || dep.name == "github.com/single/mod")
        .map(|dep| {
            go.update(dep, &releases(&["v0.9.0", "v1.4.0"], ""), Mode::Minor)
                .expect("update")
        })
        .collect();
    assert_eq!(
        rewrite_manifest(MANIFEST, &updates),
        MANIFEST
            .replace(
                "\"golang.org/x/text\" v0.3.0",
                "\"golang.org/x/text\" v0.9.0"
            )
            .replace("mod v1.0.0 // retain", "mod v1.4.0 // retain")
    );
    assert_eq!(excluded(MANIFEST, "golang.org/x/text"), ["v0.3.8"]);
    assert_eq!(
        parse_manifest(Path::new("go.mod"), ""),
        [] as [phaze_core::Dependency; 0]
    );
    assert_eq!(
        parse_manifest(Path::new("go.mod"), "require (\n\tbad\n"),
        [] as [phaze_core::Dependency; 0]
    );
}

#[test]
fn escaping_pseudo_versions_and_retractions() {
    assert_eq!(
        escape("github.com/BurntSushi/toml").as_deref(),
        Some("github.com/!burnt!sushi/toml")
    );
    for invalid in ["", "/abs", "a/../b", "a//b", "a b", "é/x", "a!b"] {
        assert!(escape(invalid).is_none(), "{invalid}");
    }
    for pseudo in [
        "v0.0.0-20230101120000-abcdef123456",
        "v1.2.4-0.20230101120000-abcdef123456",
        "v1.2.4-pre.0.20230101120000-abcdef123456",
    ] {
        assert!(is_pseudo(pseudo), "{pseudo}");
    }
    assert!(!is_pseudo("v1.2.3-beta.1"));
    assert!(parse_version("1.2.3").is_none());
    let retracted = retractions(
        "module x\nretract v1.0.1 // broken\nretract (\n\t[v1.1.0, v1.2.0]\n\t\"v1.3.0\"\n)\n",
    );
    assert_eq!(retracted.len(), 3);
    assert_eq!(retracted[1].1, Version::new(1, 2, 0));
}

#[test]
fn go_selection_modes() {
    let go = Go::new("http://unused.test", "").expect("client");
    let releases = releases(
        &[
            "v0.4.0",
            "v0.9.0",
            "v1.2.4",
            "v1.3.0",
            "v1.9.0",
            "v2.0.0",
            "v2.1.0-rc.1",
            "v3.0.0+incompatible",
        ],
        "v2.0.0",
    );
    for (current, mode, expected) in [
        ("v1.2.3", Mode::Default, Some("v1.9.0")),
        ("v1.2.3", Mode::Minor, Some("v1.9.0")),
        ("v1.2.3", Mode::Patch, Some("v1.2.4")),
        ("v1.2.3", Mode::Major, Some("v2.0.0")),
        ("v1.2.3", Mode::Latest, Some("v2.0.0")),
        ("v1.2.3", Mode::Newest, Some("v2.1.0-rc.1")),
        ("v0.4.0", Mode::Default, Some("v0.9.0")),
        ("v1.9.0", Mode::Patch, None),
        (
            "v0.0.0-20230101120000-abcdef123456",
            Mode::Default,
            Some("v0.9.0"),
        ),
        (
            "v1.2.4-0.20230101120000-abcdef123456",
            Mode::Patch,
            Some("v1.2.4"),
        ),
        ("v2.1.0-beta.1", Mode::Default, Some("v2.1.0-rc.1")),
        (
            "v2.0.0+incompatible",
            Mode::Major,
            Some("v3.0.0+incompatible"),
        ),
        ("v3.0.0", Mode::Major, None),
        ("not-a-version", Mode::Major, None),
    ] {
        assert_eq!(
            go.update(&dependency(current), &releases, mode)
                .as_ref()
                .map(|update| update.next.as_str()),
            expected,
            "{current} {mode:?}"
        );
    }
}

#[test]
fn private_patterns_follow_go_prefix_rules() {
    let go = Go::new("", "*.corp.example,github.com/acme/*").expect("client");
    assert!(go.is_private("git.corp.example/team/mod"));
    assert!(go.is_private("github.com/acme/tool/v2"));
    assert!(!go.is_private("github.com/acme"));
    assert!(!go.is_private("github.com/other/tool"));
    let go = Go::new("", "github.com/acme/").expect("client");
    assert!(go.is_private("github.com/acme/private"));
}

#[tokio::test]
async fn proxy_resolution_detection_and_write() {
    let server = MockServer::start().await;
    Mock::given(path("/github.com/!burnt!sushi/toml/@v/list"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "v1.2.0\nv1.3.0\nv1.3.1\nv1.4.0\nv1.5.0-rc.1\nv0.0.0-20230101120000-abcdef123456\n",
        ))
        .mount(&server)
        .await;
    Mock::given(path("/github.com/!burnt!sushi/toml/@v/v1.4.0.mod"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("module github.com/BurntSushi/toml\n\nretract v1.4.0 // oops\n"),
        )
        .mount(&server)
        .await;
    let directory = tempfile::tempdir().expect("directory");
    let manifest = directory.path().join("go.mod");
    let original = "module example.com/app\n\ngo 1.22\n\nrequire (\n\tgithub.com/BurntSushi/toml v1.2.0\n\tgit.corp.example/private v1.0.0\n)\n\nexclude github.com/BurntSushi/toml v1.3.1\n";
    fs::write(&manifest, original).expect("manifest");
    let nested = directory.path().join("tools");
    fs::create_dir_all(nested.join("vendor/x")).expect("nested");
    fs::write(nested.join("go.mod"), "module tools\n").expect("nested manifest");
    fs::write(
        nested.join("vendor/x/go.mod"),
        "module vendored\nrequire a.example/b v1.0.0\n",
    )
    .expect("vendored manifest");
    let go = Go::new(
        &format!("http://127.0.0.1:1|{}/,direct", server.uri()),
        "*.corp.example",
    )
    .expect("client");
    let deps = go.detect(directory.path(), true).await.expect("detect");
    assert_eq!(deps.len(), 2);
    assert_eq!(
        go.detect(&nested, false).await.expect("nested"),
        [] as [phaze_core::Dependency; 0]
    );
    let toml = deps
        .iter()
        .find(|dep| dep.name == "github.com/BurntSushi/toml")
        .expect("toml");
    let releases = go.resolve(toml).await.expect("resolve");
    let versions: Vec<_> = releases.iter().map(|r| r.version.to_string()).collect();
    assert_eq!(versions, ["1.2.0", "1.3.0", "1.5.0-rc.1"]);
    assert!(
        releases
            .iter()
            .any(|r| r.latest && r.version == Version::new(1, 3, 0))
    );
    let private = deps
        .iter()
        .find(|dep| dep.name == "git.corp.example/private")
        .expect("private");
    assert_eq!(
        go.resolve(private).await.expect("private"),
        [] as [phaze_core::Release; 0]
    );
    let update = go.update(toml, &releases, Mode::Major).expect("update");
    assert_eq!(update.next, "v1.3.0");
    go.apply(&manifest, std::slice::from_ref(&update))
        .await
        .expect("apply");
    assert_eq!(
        fs::read_to_string(&manifest).expect("written"),
        original.replace("toml v1.2.0", "toml v1.3.0")
    );
    let command = go
        .install_command(directory.path(), std::slice::from_ref(&update))
        .expect("command")
        .expect("tidy");
    assert_eq!(command.get_program(), "go");
    assert_eq!(command.get_args().collect::<Vec<_>>(), ["mod", "tidy"]);
    assert!(
        go.install_command(&nested, &[update])
            .expect("other root")
            .is_none()
    );

    let missing = Dependency {
        name: "example.com/missing".into(),
        current: "v1.0.0".into(),
        kind: DependencyKind::Prod,
        manifest: manifest.clone(),
    };
    let message = go.resolve(&missing).await.expect_err("missing").to_string();
    assert!(
        message.contains("example.com/missing") && message.contains("404"),
        "{message}"
    );
    let off = Go::new("off", "").expect("client");
    assert!(
        off.resolve(&missing)
            .await
            .expect_err("off")
            .to_string()
            .contains("off")
    );
    let local = Go::new("file:///srv/modules", "").expect("client");
    let message = local.resolve(&missing).await.expect_err("file").to_string();
    assert!(
        message.contains("unsupported GOPROXY entry (file)"),
        "{message}"
    );
    let fallback = Go::new(&format!("file:///srv/modules|{}", server.uri()), "").expect("client");
    let message = fallback
        .resolve(&missing)
        .await
        .expect_err("missing")
        .to_string();
    assert!(message.contains("404"), "{message}");
    assert_ne!(
        fallback.resolve(toml).await.expect("fallback"),
        [] as [phaze_core::Release; 0]
    );
    let secret = server.uri().replace("http://", "http://user:hunter2@");
    for proxy in [
        secret.clone(),
        format!("http://user:hunter2@127.0.0.1:1|{secret}"),
        "http://user:hunter2@127.0.0.1:1".to_owned(), // betterleaks:allow (fake credential for the redaction test)
    ] {
        let credentialed = Go::new(&proxy, "").expect("client");
        let message = credentialed
            .resolve(&missing)
            .await
            .expect_err("missing")
            .to_string();
        assert!(!message.contains("hunter2"), "{message}");
    }
}

#[tokio::test]
async fn excluded_newest_release_still_supplies_retractions() {
    let server = MockServer::start().await;
    Mock::given(path("/example.com/mod/@v/list"))
        .respond_with(ResponseTemplate::new(200).set_body_string("v1.0.0\nv1.1.0\nv1.2.0\n"))
        .mount(&server)
        .await;
    Mock::given(path("/example.com/mod/@v/v1.2.0.mod"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("module example.com/mod\n\nretract v1.1.0\n"),
        )
        .mount(&server)
        .await;
    let directory = tempfile::tempdir().expect("directory");
    let manifest = directory.path().join("go.mod");
    fs::write(
        &manifest,
        "module example.com/app\n\nrequire example.com/mod v1.0.0\n\nexclude example.com/mod v1.2.0\n",
    )
    .expect("manifest");
    let go = Go::new(&server.uri(), "").expect("client");
    let mut dep = dependency("v1.0.0");
    dep.manifest = manifest;
    let releases = go.resolve(&dep).await.expect("resolve");
    let versions: Vec<_> = releases.iter().map(|r| r.version.to_string()).collect();
    assert_eq!(versions, ["1.0.0"]);
}

#[tokio::test]
async fn moves_down_to_a_version_older_than_the_cutoff() {
    let server = MockServer::start().await;
    for (file, body) in [
        ("list", "v1.0.0\nv1.1.0\nv1.2.0\nv1.3.0\n"),
        ("v1.3.0.mod", "module example.com/mod\n"),
        ("v1.3.0.info", r#"{"Time":"2026-03-02T00:00:00Z"}"#),
        ("v1.2.0.info", r#"{"Time":"2026-03-01T00:00:00Z"}"#),
        ("v1.1.0.info", r#"{"Time":"2026-01-01T00:00:00Z"}"#),
    ] {
        Mock::given(path(format!("/example.com/mod/@v/{file}")))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
    }
    let directory = tempfile::tempdir().expect("directory");
    let manifest = directory.path().join("go.mod");
    fs::write(
        &manifest,
        "module example.com/app\n\nrequire example.com/mod v1.0.0\n",
    )
    .expect("manifest");
    let mut go = Go::new(&server.uri(), "").expect("client");
    let mut dep = dependency("v1.0.0");
    dep.manifest = manifest;
    assert!(go.require_published_before(
        phaze_core::publish_time("2026-02-01T00:00:00Z").expect("cutoff")
    ));
    for mode in [Mode::Default, Mode::Latest] {
        let Check::Update(update) = go.check(&dep, mode, false).await.expect("check") else {
            panic!("no update in {mode:?}");
        };
        assert_eq!(update.next, "v1.1.0", "{mode:?}");
    }
    dep.current = "v1.1.0".into();
    assert_eq!(
        go.check(&dep, Mode::Default, false).await.expect("check"),
        Check::Current
    );
}

#[tokio::test]
async fn a_repeat_lookup_is_served_from_the_cache() {
    let missing = MockServer::start().await;
    let server = MockServer::start().await;
    for (file, body) in [
        ("list", "v1.0.0\nv1.1.0\n"),
        ("v1.1.0.mod", "module example.com/mod\n"),
        ("v1.1.0.info", r#"{"Time":"2020-01-01T00:00:00Z"}"#),
    ] {
        let file = format!("/example.com/mod/@v/{file}");
        Mock::given(path(file.as_str()))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&missing)
            .await;
        Mock::given(path(file.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;
    }
    let cache = tempfile::tempdir().expect("cache");
    let directory = tempfile::tempdir().expect("directory");
    let manifest = directory.path().join("go.mod");
    fs::write(&manifest, "require example.com/mod v1.0.0\n").expect("manifest");
    let dependency = Dependency {
        manifest,
        ..dependency("v1.0.0")
    };
    let proxies = format!("{},{}", missing.uri(), server.uri());
    let adapter = |proxies: &str| {
        let mut go = Go::new(proxies, "").expect("client");
        go.use_cache(Cache::new(cache.path(), Duration::from_mins(10)));
        go.require_published_before(time::OffsetDateTime::now_utc());
        go
    };
    for _ in 0..2 {
        let check = adapter(&proxies)
            .check(&dependency, Mode::Default, false)
            .await
            .expect("check");
        let Check::Update(update) = check else {
            panic!("expected an update: {check:?}");
        };
        assert_eq!(update.next, "v1.1.0");
    }
    // Another source list has its own entries, so turning lookups off is still honored.
    let error = adapter("off")
        .resolve(&dependency)
        .await
        .expect_err("disabled");
    assert!(error.to_string().contains("GOPROXY=off"), "{error}");
}
