use std::{fs, path::Path, time::Duration};

use phaze_cargo::{Cargo, index_path, parse_manifest, rewrite_manifest};
use phaze_core::{Cache, Dependency, DependencyKind, Ecosystem, Mode, Release};
use semver::Version;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, path},
};

const MANIFEST: &str = r#"# retain header
[package]
name = "fixture"
version = "0.1.0"
[dependencies]
serde = "1.0.100" # retain comment
renamed = { package = "clap", version = "3", features = ["derive"] }
local = { path = "../local" }
inherited = { workspace = true }
source = { git = "https://example.test/a", version = "1" }
private = { registry = "private", version = "1" }
[dev-dependencies]
rand = "0.7"
[build-dependencies]
cc = { version = "1.0" }
[target.'cfg(unix)'.dependencies]
libc = "0.2"
[target.'cfg(windows)'.build-dependencies]
windows = "0.4"
[workspace.dependencies]
tokio = { version = "0.2", features = ["full"] }
"#;

#[test]
fn sparse_paths_and_manifest_round_trip() {
    for (name, expected) in [
        ("A", "1/a"),
        ("CC", "2/cc"),
        ("Syn", "3/s/syn"),
        ("Serde", "se/rd/serde"),
    ] {
        assert_eq!(index_path(name).as_deref(), Some(expected));
    }
    for name in ["", "../bad", "é"] {
        assert!(index_path(name).is_none());
    }
    let deps = parse_manifest(Path::new("Cargo.toml"), MANIFEST).expect("parse fixture");
    assert_eq!(deps.len(), 7);
    assert!(
        deps.iter()
            .any(|dep| dep.name == "clap" && dep.current == "3")
    );
    assert!(
        deps.iter()
            .any(|dep| dep.name == "windows" && dep.kind == DependencyKind::Build)
    );
    assert_eq!(
        rewrite_manifest(MANIFEST, &[]).expect("round trip"),
        MANIFEST
    );
    let cargo = Cargo::new("http://unused.test").expect("client");
    let dep = deps.iter().find(|dep| dep.name == "clap").expect("rename");
    let releases = vec![Release {
        version: Version::new(4, 5, 8),
        latest: true,
    }];
    let update = cargo
        .update(dep, &releases, Mode::Major)
        .expect("major update");
    assert_eq!(update.next, "4");
    assert_eq!(
        rewrite_manifest(MANIFEST, &[update]).expect("write"),
        MANIFEST.replace("version = \"3\"", "version = \"4\"")
    );
    assert!(parse_manifest(Path::new("Cargo.toml"), "[").is_err());
    assert!(rewrite_manifest("[", &[]).is_err());
    assert_eq!(
        parse_manifest(Path::new("Cargo.toml"), "").expect("empty"),
        [] as [phaze_core::Dependency; 0]
    );
}

#[test]
fn cargo_caret_and_precision() {
    let cargo = Cargo::new("http://unused.test").expect("client");
    let releases: Vec<_> = ["0.2.9", "0.5.1", "1.4.9", "2.5.9", "3.0.0-beta.1"]
        .into_iter()
        .map(|version| Release {
            version: Version::parse(version).expect("fixture version"),
            latest: version == "2.5.9",
        })
        .collect();
    for (current, mode, expected) in [
        ("1.0.100", Mode::Default, Some("1.4.9")),
        ("1", Mode::Default, None),
        ("1", Mode::Major, Some("2")),
        ("0.2", Mode::Default, None),
        ("0.4", Mode::Major, Some("2.5")),
        ("1.0", Mode::Minor, Some("1.4")),
        ("^1.2", Mode::Major, Some("^2.5")),
    ] {
        let dep = Dependency {
            name: "fixture".into(),
            current: current.into(),
            kind: DependencyKind::Prod,
            manifest: "Cargo.toml".into(),
        };
        assert_eq!(
            cargo
                .update(&dep, &releases, mode)
                .as_ref()
                .map(|update| update.next.as_str()),
            expected,
            "{current} {mode:?}"
        );
        assert!(cargo.update(&dep, &[], mode).is_none());
    }
}

#[test]
fn cargo_pin_uses_exact_requirement() {
    let cargo = Cargo::new("http://unused.test").expect("client");
    let releases: Vec<_> = ["1.4.9", "1.9.0", "2.5.9"]
        .into_iter()
        .map(|version| Release {
            version: Version::parse(version).expect("fixture version"),
            latest: version == "2.5.9",
        })
        .collect();
    for (current, expected) in [
        ("1.4", Some("=1.9.0")),
        ("^1.9.0", Some("=1.9.0")),
        ("=1.4.9", None),
        ("<2", None),
    ] {
        let dep = Dependency {
            name: "fixture".into(),
            current: current.into(),
            kind: DependencyKind::Prod,
            manifest: "Cargo.toml".into(),
        };
        assert_eq!(
            cargo
                .pin(&dep, &releases, Mode::Default)
                .as_ref()
                .map(|update| update.next.as_str()),
            expected,
            "{current}"
        );
    }
}

#[test]
fn independent_install_roots_and_workspace_deduplication() {
    let cargo = Cargo::new("http://unused.test").expect("client");
    let directory = tempfile::tempdir().expect("fixture directory");
    let mut updates = Vec::new();
    for path in [
        "workspace/members/a",
        "workspace/members/b",
        "independent",
        "workspace/members/excluded",
        "workspace/unlisted",
    ] {
        let root = directory.path().join(path);
        fs::create_dir_all(&root).expect("fixture root");
        let manifest = root.join("Cargo.toml");
        let name = root.file_name().expect("crate name").to_string_lossy();
        fs::write(&manifest, format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\npath = \"lib.rs\"\n[dependencies]\nserde = \"1\"\n")).expect("manifest");
        fs::write(root.join("lib.rs"), "").expect("crate source");
        let dependency = parse_manifest(
            &manifest,
            &fs::read_to_string(&manifest).expect("read manifest"),
        )
        .expect("parse")
        .remove(0);
        updates.push(
            cargo
                .update(
                    &dependency,
                    &[Release {
                        version: Version::new(2, 0, 0),
                        latest: true,
                    }],
                    Mode::Major,
                )
                .expect("update"),
        );
    }
    fs::write(
        directory.path().join("workspace/Cargo.toml"),
        "[workspace]\nmembers = [\"members/*\"]\nexclude = [\"members/excluded\"]\nresolver = \"3\"\n",
    )
    .expect("workspace");
    assert_eq!(
        cargo.install_roots(directory.path(), &updates),
        vec![
            directory.path().join("workspace"),
            directory.path().join("independent"),
            directory.path().join("workspace/members/excluded"),
            directory.path().join("workspace/unlisted"),
        ]
    );
    assert_eq!(
        cargo.install_roots(directory.path(), &[]),
        [] as [std::path::PathBuf; 0]
    );
}

#[tokio::test]
async fn mock_sparse_registry_discovery_write_and_failure() {
    let server = MockServer::start().await;
    Mock::given(path("/se/rd/serde")).and(header("user-agent", "phaze/0.1.0 (https://github.com/auron-labs/phaze)"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{\"vers\":\"1.0.100\",\"yanked\":false}\n{\"vers\":\"1.0.200\",\"yanked\":false}\n{\"vers\":\"2.0.0\",\"yanked\":true}\n")).expect(1).mount(&server).await;
    let cargo = Cargo::new(&format!("{}/", server.uri())).expect("client");
    let dir = tempfile::tempdir().expect("fixture directory");
    for folder in [
        "",
        "nested",
        "target/ignored",
        ".git/ignored",
        "node_modules/native",
        "vendor/native",
        ".cache/native",
        "nested/node_modules/native",
        "nested/.hidden/native",
    ] {
        fs::create_dir_all(dir.path().join(folder)).expect("fixture folder");
        fs::write(
            dir.path().join(folder).join("Cargo.toml"),
            "[dependencies]\nserde = \"1.0.100\" # comment\n",
        )
        .expect("fixture manifest");
    }
    assert_eq!(
        cargo
            .detect(dir.path(), true)
            .await
            .expect("recursive detection")
            .len(),
        2
    );
    let dep = cargo
        .detect(dir.path(), false)
        .await
        .expect("detection")
        .remove(0);
    let releases = cargo.resolve(&dep).await.expect("registry");
    assert_eq!(releases.len(), 2);
    assert!(
        releases
            .iter()
            .any(|release| release.latest && release.version == Version::new(1, 0, 200))
    );
    let update = cargo
        .update(&dep, &releases, Mode::Default)
        .expect("patch update");
    cargo
        .apply(&dep.manifest, std::slice::from_ref(&update))
        .await
        .expect("atomic write");
    assert_eq!(
        fs::read_to_string(&dep.manifest).expect("updated manifest"),
        "[dependencies]\nserde = \"1.0.200\" # comment\n"
    );
    let command = cargo
        .install_command(dir.path(), &[update])
        .expect("lock command")
        .expect("changed requirements");
    assert_eq!(command.get_program(), "cargo");
    assert_eq!(
        command.get_args().next().expect("command argument"),
        "metadata"
    );
    assert!(
        cargo
            .install_command(dir.path(), &[])
            .expect("no changes")
            .is_none()
    );
    assert!(
        cargo
            .resolve(&Dependency {
                name: "missing".into(),
                ..dep.clone()
            })
            .await
            .is_err()
    );
    Mock::given(path("/ba/dj/badjson"))
        .respond_with(ResponseTemplate::new(200).set_body_string("bad"))
        .mount(&server)
        .await;
    assert!(
        cargo
            .resolve(&Dependency {
                name: "badjson".into(),
                ..dep.clone()
            })
            .await
            .is_err()
    );
    Mock::given(path("/em/pt/empty"))
        .respond_with(ResponseTemplate::new(200).set_body_string(""))
        .mount(&server)
        .await;
    assert_eq!(
        cargo
            .resolve(&Dependency {
                name: "empty".into(),
                ..dep
            })
            .await
            .expect("empty index"),
        [] as [phaze_core::Release; 0]
    );
}

#[tokio::test]
async fn skips_releases_newer_than_the_cutoff() {
    let server = MockServer::start().await;
    Mock::given(path("/de/mo/demo"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "{\"vers\":\"1.1.0\",\"pubtime\":\"2026-01-01T00:00:00Z\"}\n{\"vers\":\"1.2.0\",\"pubtime\":\"2026-03-01T00:00:00Z\"}\n{\"vers\":\"1.3.0\"}\n",
        ))
        .mount(&server)
        .await;
    Mock::given(path("/un/da/undated"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{\"vers\":\"1.1.0\"}\n"))
        .mount(&server)
        .await;
    let mut cargo = Cargo::new(&server.uri()).expect("client");
    assert!(cargo.require_published_before(
        phaze_core::publish_time("2026-02-01T00:00:00Z").expect("cutoff")
    ));
    let demo = Dependency {
        name: "demo".into(),
        current: "1.0.0".into(),
        kind: DependencyKind::Prod,
        manifest: "Cargo.toml".into(),
    };
    assert_eq!(
        cargo.resolve(&demo).await.expect("dated releases"),
        [Release {
            version: Version::new(1, 1, 0),
            latest: true,
        }]
    );
    let undated = Dependency {
        name: "undated".into(),
        ..demo
    };
    assert!(cargo.resolve(&undated).await.is_err());
}

#[tokio::test]
async fn a_repeat_lookup_is_served_from_the_cache() {
    let server = MockServer::start().await;
    Mock::given(path("/se/rd/serde"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{\"vers\":\"1.2.0\"}\n"))
        .expect(1)
        .mount(&server)
        .await;
    let cache = tempfile::tempdir().expect("cache");
    let dependency = Dependency {
        name: "serde".into(),
        current: "1".into(),
        kind: DependencyKind::Prod,
        manifest: "Cargo.toml".into(),
    };
    for _ in 0..2 {
        let mut cargo = Cargo::new(&server.uri()).expect("client");
        cargo.use_cache(Cache::new(cache.path(), Duration::from_mins(10)));
        let releases = cargo.resolve(&dependency).await.expect("releases");
        assert_eq!(releases[0].version, Version::new(1, 2, 0));
    }
}
