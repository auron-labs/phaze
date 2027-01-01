use std::fs;
use std::path::Path;
use std::time::Duration;

use phaze_core::{Cache, DependencyKind, Diff, Ecosystem, Mode, Update};
use phaze_python::{Python, parse_manifest, rewrite_manifest};
use serde_json::json;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

#[tokio::test]
async fn pep621_and_poetry_declarations_share_an_update_target() {
    let server = MockServer::start().await;
    Mock::given(path("/pypi/demo-pkg/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "info": {"version":"2.1"},
            "releases": {"1.9":[{}], "2.1":[{}]}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let path = Path::new("pyproject.toml");
    let source = concat!(
        "[project]\ndependencies = ['Demo_Pkg>=1.2,<2']\n",
        "[tool.poetry.dependencies]\ndemo-pkg = '^1.2'\n",
    );
    let dependencies = parse_manifest(path, source).expect("manifest");
    let adapter = Python::new(&server.uri()).expect("adapter");
    let mut updates = Vec::new();
    for dependency in dependencies {
        let releases = adapter.resolve(&dependency).await.expect("releases");
        updates.extend(adapter.update(&dependency, &releases, Mode::Major));
    }
    assert_eq!(
        rewrite_manifest(path, source, &updates).expect("rewrite"),
        source.replace("1.2", "1.9"),
    );
    assert_eq!(updates.len(), 1);
}

#[tokio::test]
async fn marker_split_pep621_declarations_keep_independent_update_targets() {
    let server = MockServer::start().await;
    Mock::given(path("/pypi/demo/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "info": {"version":"3.8"},
            "releases": {"1.9":[{}], "2.9":[{}], "3.8":[{}]}
        })))
        .mount(&server)
        .await;
    let path = Path::new("pyproject.toml");
    let source = concat!(
        "[project]\ndependencies = [\n",
        "  'demo>=1.2,<2; python_version < \"3.8\"',\n",
        "  'demo>=2.2,<4; python_version >= \"3.8\"',\n",
        "  'demo<2; python_version < \"3.7\"',\n",
        "]\n[tool.poetry.dependencies]\ndemo = '>=1,<3'\n",
    );
    let dependencies = parse_manifest(path, source).expect("manifest");
    let adapter = Python::new(&server.uri()).expect("adapter");
    let mut updates = Vec::new();
    for dependency in dependencies {
        let releases = adapter.resolve(&dependency).await.expect("releases");
        updates.extend(adapter.update(&dependency, &releases, Mode::Major));
    }
    assert_eq!(
        rewrite_manifest(path, source, &updates).expect("rewrite"),
        source.replace(">=1.2", ">=1.9").replace(">=2.2", ">=2.9"),
    );
    assert_eq!(updates.len(), 2);
}

#[test]
fn excludes_non_pypi_sources_from_discovery() {
    let dependencies = parse_manifest(
        Path::new("pyproject.toml"),
        concat!(
            "[project]\ndependencies = ['Private_Pkg>=1.2', 'public-pkg>=1.2']\n",
            "[tool.poetry.dependencies]\n",
            "private-pkg = {version = '^1.2', source = 'internal'}\n",
            "public-pkg = {version = '^1.2', source = 'PyPI'}\n",
        ),
    )
    .expect("pyproject");
    assert_eq!(dependencies.len(), 1);
    assert_eq!(dependencies[0].name, "public-pkg");
}

#[tokio::test]
async fn poetry_pypi_source_without_version_leaves_pep621_spec_updatable() {
    let server = MockServer::start().await;
    Mock::given(path("/pypi/demo/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "info": {"version":"2.0"},
            "releases": {"2.0":[{}]}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let path = Path::new("pyproject.toml");
    let source = concat!(
        "[project]\ndependencies = ['demo>=1.2']\n",
        "[tool.poetry.dependencies]\ndemo = { source = 'PyPI' }\n",
    );
    let dependencies = parse_manifest(path, source).expect("manifest");
    assert_eq!(dependencies.len(), 1);
    let dependency = &dependencies[0];
    let adapter = Python::new(&server.uri()).expect("adapter");
    let releases = adapter.resolve(dependency).await.expect("releases");
    let update = adapter
        .update(dependency, &releases, Mode::Major)
        .expect("update");
    assert_eq!(
        rewrite_manifest(path, source, &[update]).expect("rewrite"),
        source.replace(">=1.2", ">=2.0"),
    );
}

#[test]
fn checks_requirements_only_when_the_primary_index_is_pypi() {
    let path = Path::new("requirements.txt");
    for option in [
        "--index-url https://user:pass@packages.example.com/simple",
        "--index-url=https://pypi.org.packages.example.com/simple",
        "--trusted-host packages.example.com --index-url https://packages.example.com/simple",
        "-i https://packages.example.com/simple",
        "-ihttps://packages.example.com/simple",
        "--no-index",
        "--index-url \\\nhttps://packages.example.com/simple",
    ] {
        let text = format!("private-pkg>=1.2\n{option}\nother-pkg==1.2\n");
        let dependencies = parse_manifest(path, &text).expect("requirements");
        assert!(
            dependencies.is_empty(),
            "queried a private index's dependencies"
        );
    }
    for option in [
        "--index-url 'https://pypi.org/simple' # public",
        "--index-url \\\n https://pypi.org/simple/",
        "-i https://pypi.org/simple",
        "# --index-url https://packages.example.com/simple",
    ] {
        let text = format!("{option}\npublic-pkg>=1.2\n");
        assert_eq!(parse_manifest(path, &text).expect("requirements").len(), 1);
    }
}

#[test]
fn requirements_use_the_last_primary_index_unless_indexes_are_disabled() {
    let path = Path::new("requirements.txt");
    let alternate = "--index-url=https://packages.example.com/simple";
    let pypi = "-i https://pypi.org/simple";
    for (options, expected) in [
        (format!("{alternate}\n{pypi}"), 1),
        (format!("{alternate} {pypi}"), 1),
        (format!("{pypi}\n{alternate}"), 0),
        (format!("--no-index\n{pypi}"), 0),
    ] {
        let text = format!("{options}\ndemo>=1.2\n");
        assert_eq!(
            parse_manifest(path, &text).expect("requirements").len(),
            expected,
            "{options}"
        );
    }
}

#[test]
fn pyproject_sections_preserve_source_formatting() {
    use DependencyKind::{Dev, Optional, Prod};
    let path = Path::new("pyproject.toml");
    let source = r#"[project]
dependencies = [
  'demo[http] ( >= 1.2 , < 3 ) ; python_version > "3.10"', # keep
  "demo>=1.2; sys_platform == \"linux\"",
  "ignored @ https://example.org/archive",
  "unversioned",
]
[project.optional-dependencies]
docs = ["sphinx~=6.1"]
[dependency-groups]
lint = ["ruff==0.8", { include-group = "base" }]
[tool.poetry.dependencies]
python = "^3.10"
cli = { version = '^1.5', optional = true, extras = ["terminal"] }
remote = {version = "^3", source = "internal"}
inline = {version = "^3", git = "https://example.org/repo"}
[tool.poetry.dependencies.table]
version = "~1.2"
[tool.poetry.dev-dependencies]
legacy = "1.4"
[tool.poetry.group.test.dependencies]
pytest = "^7"
"#;
    let dependencies = parse_manifest(path, source).expect("valid manifest");
    assert_eq!(
        dependencies
            .iter()
            .map(|dep| (dep.name.as_str(), dep.current.as_str(), dep.kind))
            .collect::<Vec<_>>(),
        [
            ("demo", ">= 1.2 , < 3", Prod),
            ("demo", ">=1.2", Prod),
            ("sphinx", "~=6.1", Optional),
            ("ruff", "==0.8", Dev),
            ("cli", "^1.5", Optional),
            ("table", "~1.2", Prod),
            ("legacy", "1.4", Dev),
            ("pytest", "^7", Dev),
        ]
    );
    let updates = dependencies
        .into_iter()
        .zip([
            ">= 2.1 , < 3",
            ">=2.1",
            "~=7.2",
            "==0.9.2",
            "^2.1",
            "~2.1",
            "2.1.0",
            "^8",
        ])
        .map(|(dependency, next)| Update {
            dependency,
            next: next.to_owned(),
            diff: Diff::Major,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rewrite_manifest(path, source, &updates).expect("rewrite"),
        source
            .replace(">= 1.2 , < 3", ">= 2.1 , < 3")
            .replace(">=1.2;", ">=2.1;")
            .replace("~=6.1", "~=7.2")
            .replace("==0.8", "==0.9.2")
            .replace("^1.5", "^2.1")
            .replace("~1.2", "~2.1")
            .replace("\"1.4\"", "\"2.1.0\"")
            .replace("\"^7\"", "\"^8\"")
    );
}

#[test]
fn requirements_preserve_line_endings_and_leave_unsupported_lines() {
    let path = Path::new("requirements-dev.txt");
    let source = concat!(
        "# install these\r\n",
        "  Demo_Pkg[tests] == 1.2 ; python_version > '3.10'  # keep\r\n",
        "-r other.txt\r\n",
        "-e git+https://example.org/repo#egg=editable\r\n",
        "pkg==1.0 --hash=sha256:abc\r\n",
        "pkg==1.0; python_version > '3.10' --hash=sha256:abc\r\n",
        "hashed==1.0 \\\r\n",
        "   --hash=sha256:abc\r\n",
        "wild==1.*\r\n",
        "bounded<2\r\n",
        "final>=1.0",
    );
    let dependencies = parse_manifest(path, source).expect("requirements");
    assert_eq!(
        dependencies
            .iter()
            .map(|dep| (dep.name.as_str(), dep.current.as_str()))
            .collect::<Vec<_>>(),
        [("Demo_Pkg", "== 1.2"), ("final", ">=1.0")]
    );
    let update = Update {
        dependency: dependencies[0].clone(),
        next: "== 2.0.0".to_owned(),
        diff: Diff::Major,
    };
    assert_eq!(
        rewrite_manifest(path, source, &[update]).expect("rewrite"),
        source.replace("== 1.2", "== 2.0.0")
    );
}

#[test]
fn requirements_bom_utf8_keeps_the_first_line_and_bom() {
    let path = Path::new("requirements.txt");
    let source = "\u{feff}demo==1.2\r\n# keep\r\n";
    let mut dependencies = parse_manifest(path, source).expect("requirements");
    assert_eq!(dependencies.len(), 1);
    let update = Update {
        dependency: dependencies.remove(0),
        next: "==2.0".to_owned(),
        diff: Diff::Major,
    };
    assert_eq!(
        rewrite_manifest(path, source, &[update]).expect("rewrite"),
        source.replace("1.2", "2.0"),
    );
    let alternate = "\u{feff}--index-url https://packages.example.com/simple\ndemo>=1.2";
    assert_eq!(
        parse_manifest(path, alternate).expect("requirements"),
        [] as [phaze_core::Dependency; 0]
    );
}

#[tokio::test]
async fn requirements_bom_utf16_round_trips_both_byte_orders() {
    let directory = tempfile::tempdir().expect("tempdir");
    let source = "demo==1.2\r\n# café 🐍\r\n";
    let encode = |text: &str, little_endian: bool| {
        let bytes = if little_endian {
            u16::to_le_bytes
        } else {
            u16::to_be_bytes
        };
        std::iter::once(0xfeff)
            .chain(text.encode_utf16())
            .flat_map(bytes)
            .collect::<Vec<_>>()
    };
    for (file, little_endian) in [
        ("requirements-le.txt", true),
        ("requirements-be.txt", false),
    ] {
        fs::write(directory.path().join(file), encode(source, little_endian)).expect("manifest");
    }
    let adapter = Python::new("https://pypi.org").expect("Python");
    let dependencies = adapter
        .detect(directory.path(), false)
        .await
        .expect("discovery");
    assert_eq!(dependencies.len(), 2);
    for dependency in dependencies {
        let path = dependency.manifest.clone();
        let update = Update {
            dependency,
            next: "==2.0".to_owned(),
            diff: Diff::Major,
        };
        adapter.apply(&path, &[update]).await.expect("write");
        assert_eq!(
            fs::read(&path).expect("manifest bytes"),
            encode(
                &source.replace("1.2", "2.0"),
                path.ends_with("requirements-le.txt")
            ),
        );
    }
}

#[tokio::test]
async fn resolves_pep440_release_order_and_applies_mode_constraints() {
    let server = MockServer::start().await;
    Mock::given(path("/pypi/demo-pkg/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "info": {"version":"2.1"},
            "releases": {
                "1.2.0": [{"yanked":false}],
                "1.2.0.post1": [{"yanked":false}],
                "1.2.0.post10": [{"yanked":true},{"yanked":false}],
                "1.3.1.1": [{"yanked":false}],
                "2.1": [{"yanked":false}],
                "3.0.dev2": [{"yanked":false}],
                "3.0rc1": [{"yanked":false}],
                "4.0": [{"yanked":true}],
                "5.0": [],
                "invalid": [{"yanked":false}]
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let adapter = Python::new(&server.uri()).expect("Python");
    let deps = parse_manifest(
        Path::new("requirements.txt"),
        "Demo.._Pkg==1.2.0\nDemo.._Pkg>= 1.2 , < 2\nDemo.._Pkg~=1.2.0\nDemo.._Pkg> 1.2",
    )
    .expect("requirements");
    let releases = adapter.resolve(&deps[0]).await.expect("PyPI metadata");
    assert_eq!(releases.len(), 7);
    let next = |index: usize, mode| {
        adapter
            .update(&deps[index], &releases, mode)
            .map(|update| (update.next, update.diff))
    };
    assert_eq!(next(0, Mode::Default), None);
    assert_eq!(
        next(0, Mode::Patch),
        Some(("==1.2.0.post10".to_owned(), Diff::Patch))
    );
    assert_eq!(
        next(0, Mode::Minor),
        Some(("==1.3.1.1".to_owned(), Diff::Minor))
    );
    assert_eq!(
        next(0, Mode::Major),
        Some(("==2.1".to_owned(), Diff::Major))
    );
    assert_eq!(
        next(0, Mode::Latest),
        Some(("==2.1".to_owned(), Diff::Major))
    );
    assert_eq!(
        next(0, Mode::Newest),
        Some(("==3.0rc1".to_owned(), Diff::Major))
    );
    assert_eq!(
        next(1, Mode::Major),
        Some((">= 1.3 , < 2".to_owned(), Diff::Minor))
    );
    assert_eq!(next(1, Mode::Latest), None);
    assert_eq!(
        next(2, Mode::Default),
        Some(("~=1.2.0.post10".to_owned(), Diff::Patch))
    );
    assert_eq!(
        next(2, Mode::Newest),
        Some(("~=3.0.0rc1".to_owned(), Diff::Major))
    );
    assert_eq!(
        next(3, Mode::Default),
        Some((">= 2.1".to_owned(), Diff::Major))
    );

    let poetry = parse_manifest(
        Path::new("pyproject.toml"),
        "[tool.poetry.dependencies]\nDemo_Pkg = '^1.2'\nother = '~1.2.0'",
    )
    .expect("Poetry");
    assert_eq!(
        adapter
            .update(&poetry[0], &releases, Mode::Default)
            .expect("caret update")
            .next,
        "^1.3"
    );
    assert_eq!(
        adapter
            .update(&poetry[1], &releases, Mode::Default)
            .expect("tilde update")
            .next,
        "~1.2.0.post10"
    );
}

#[tokio::test]
async fn discovers_nested_projects_but_not_virtual_environments() {
    let temp = tempfile::tempdir().expect("tempdir");
    for directory in ["", "nested", ".hidden", "runtime", "node_modules"] {
        let project = temp.path().join(directory);
        fs::create_dir_all(&project).expect("directory");
        fs::write(project.join("requirements-ci.txt"), "demo==1.0").expect("requirements");
    }
    fs::write(temp.path().join("runtime/pyvenv.cfg"), "").expect("venv config");
    fs::write(temp.path().join("requirements.in"), "ignored==1.0").expect("other file");
    let adapter = Python::new("https://pypi.org").expect("Python");
    let root = adapter.detect(temp.path(), false).await.expect("root");
    assert_eq!(root.len(), 1);
    let nested = adapter.detect(temp.path(), true).await.expect("recursive");
    assert_eq!(nested.len(), 2);
    assert!(
        nested
            .iter()
            .any(|dep| dep.manifest.ends_with("nested/requirements-ci.txt"))
    );
}

#[tokio::test]
async fn pin_replaces_whole_constraints_and_is_idempotent() {
    let server = MockServer::start().await;
    Mock::given(path("/pypi/demo-pkg/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "info": {"version":"2.1"},
            "releases": {"1.2":[{}], "1.9":[{}], "2.1":[{}]}
        })))
        .mount(&server)
        .await;
    let adapter = Python::new(&server.uri()).expect("adapter");
    let pin = |path: &'static str, source: String| {
        let adapter = &adapter;
        async move {
            let mut updates = Vec::new();
            for dependency in parse_manifest(Path::new(path), &source).expect("manifest") {
                let releases = adapter.resolve(&dependency).await.expect("releases");
                updates.extend(adapter.pin(&dependency, &releases, Mode::Default));
            }
            (
                updates.clone(),
                rewrite_manifest(Path::new(path), &source, &updates).expect("rewrite"),
            )
        }
    };

    for (path, source, expected) in [
        ("requirements.txt", "demo-pkg~=1.2\n", "demo-pkg==1.9\n"),
        (
            "pyproject.toml",
            "[tool.poetry.dependencies]\ndemo-pkg = '^1.2'\n",
            "[tool.poetry.dependencies]\ndemo-pkg = '==1.9'\n",
        ),
        (
            "pyproject.toml",
            concat!(
                "[project]\ndependencies = ['Demo_Pkg>=1.2,<2']\n",
                "[tool.poetry.dependencies]\ndemo-pkg = '^1.2'\n",
            ),
            concat!(
                "[project]\ndependencies = ['Demo_Pkg==1.9']\n",
                "[tool.poetry.dependencies]\ndemo-pkg = '==1.9'\n",
            ),
        ),
    ] {
        let (updates, rewritten) = pin(path, source.to_owned()).await;
        assert_eq!(rewritten, expected);
        assert_eq!(updates.len(), 1, "{source}");
        assert!(pin(path, rewritten).await.0.is_empty(), "{expected}");
    }
    let (updates, _) = pin("requirements.txt", "demo-pkg>=1.2\n".into()).await;
    assert_eq!(updates[0].next, "==2.1");
    let (updates, _) = pin("requirements.txt", "demo-pkg>2.1\n".into()).await;
    assert!(updates.is_empty(), "{updates:?}");
    let (updates, _) = pin("requirements.txt", "demo-pkg~=1.9\n".into()).await;
    assert_eq!(
        (updates[0].next.as_str(), updates[0].diff),
        ("==1.9", Diff::None)
    );
}

#[tokio::test]
async fn ages_a_release_by_its_first_available_file() {
    let server = MockServer::start().await;
    Mock::given(path("/pypi/demo-pkg/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "info": {"version":"2.2"},
            "releases": {
                "2.0": [
                    {"upload_time_iso_8601":"2026-03-01T00:00:00.000000Z"},
                    {"upload_time_iso_8601":"2026-01-01T00:00:00.123456Z"}
                ],
                "2.1": [
                    {"upload_time_iso_8601":"2026-01-01T00:00:00.000000Z","yanked":true},
                    {"upload_time_iso_8601":"2026-03-01T00:00:00.000000Z"}
                ],
                "2.2": [{"upload_time_iso_8601":"2026-03-01T00:00:00.000000Z"}]
            }
        })))
        .mount(&server)
        .await;
    let mut python = Python::new(&server.uri()).expect("client");
    assert!(python.require_published_before(
        phaze_core::publish_time("2026-02-01T00:00:00Z").expect("cutoff")
    ));
    let deps =
        parse_manifest(Path::new("requirements.txt"), "demo-pkg==1.0").expect("requirements");
    let releases = python.resolve(&deps[0]).await.expect("dated releases");
    for mode in [Mode::Major, Mode::Latest] {
        let next = python
            .update(&deps[0], &releases, mode)
            .map(|update| update.next);
        assert_eq!(next.as_deref(), Some("==2.0"), "{mode:?}");
    }
}

#[tokio::test]
async fn a_repeat_lookup_is_served_from_the_cache() {
    let server = MockServer::start().await;
    Mock::given(path("/pypi/demo/json"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"info":{"version":"1.2"},"releases":{"1.2":[{}]}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let cache = tempfile::tempdir().expect("cache");
    let dependencies =
        parse_manifest(Path::new("requirements.txt"), "demo==1.0\n").expect("manifest");
    for _ in 0..2 {
        let mut adapter = Python::new(&server.uri()).expect("adapter");
        adapter.use_cache(Cache::new(cache.path(), Duration::from_mins(10)));
        let releases = adapter.resolve(&dependencies[0]).await.expect("releases");
        assert_eq!(releases[0].version.minor, 2);
    }
}
