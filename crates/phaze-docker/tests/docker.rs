#![expect(
    clippy::expect_used,
    reason = "fixture helpers fail the test by panicking"
)]

use std::fs;
use std::path::{MAIN_SEPARATOR, Path};
use std::time::Duration;

use phaze_core::{Cache, Check, Dependency, DependencyKind, Diff, Ecosystem, Mode, Update};
use phaze_docker::Docker;
use serde_json::json;
use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn digest(fill: char) -> String {
    format!("sha256:{}", fill.to_string().repeat(64))
}

async fn mount_tags(server: &MockServer, repo: &str, tags: &[&str]) {
    Mock::given(method("GET"))
        .and(path(format!("/v2/{repo}/tags/list")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "name": repo, "tags": tags })),
        )
        .mount(server)
        .await;
}

async fn mount_digest(server: &MockServer, repo: &str, tag: &str, fill: char) {
    Mock::given(method("HEAD"))
        .and(path(format!("/v2/{repo}/manifests/{tag}")))
        .respond_with(
            ResponseTemplate::new(200).insert_header("Docker-Content-Digest", digest(fill)),
        )
        .mount(server)
        .await;
}

fn dependency(name: &str, current: &str) -> Dependency {
    Dependency {
        name: name.to_owned(),
        current: current.to_owned(),
        kind: DependencyKind::Prod,
        manifest: "compose.yaml".into(),
    }
}

/// The selected `next`, `current`, or the skip reason.
async fn outcome(server: &MockServer, name: &str, current: &str, mode: Mode, pin: bool) -> String {
    let docker = Docker::new(&server.uri()).expect("client");
    match docker
        .check(&dependency(name, current), mode, pin)
        .await
        .expect("check")
    {
        Check::Update(update) => update.next,
        Check::Current => "current".to_owned(),
        Check::Skipped(reason) => format!("skipped: {reason}"),
    }
}

fn write(directory: &Path, name: &str, text: &str) {
    let file = directory.join(name);
    fs::create_dir_all(file.parent().expect("parent")).expect("directory");
    fs::write(file, text).expect("file");
}

fn found(dependencies: &[Dependency], directory: &Path) -> Vec<String> {
    dependencies
        .iter()
        .map(|d| {
            let manifest = d.manifest.strip_prefix(directory).expect("inside");
            let manifest = manifest.display().to_string().replace(MAIN_SEPARATOR, "/");
            format!("{}:{} {manifest}", d.name, d.current)
        })
        .collect()
}

#[tokio::test]
async fn discovers_compose_files_and_images() {
    let directory = tempfile::tempdir().expect("directory");
    let root = directory.path();
    let single = |image: &str| format!("services:\n  app:\n    image: {image}\n");
    write(
        root,
        "docker-compose.yml",
        "services:\n  a:\n    image: nginx:1.25\n  b:\n    image: nginx:1.25\n  c:\n    image: localhost:5000/team/app\n  d:\n    image: ghcr.io/o/r:v1.2@sha256:abc\n  e:\n    image: nginx@sha256:abc\n  f:\n    image: ${REGISTRY}/app:1\n  g:\n    image: built:1\n    build: .\n",
    );
    write(root, "compose.yaml.j2", &single("redis:7"));
    write(
        root,
        "compose.j2",
        "{% if x %}\nservices:\n  a:\n    image: busybox:1\n{% endif %}\n",
    );
    write(root, "compose.yml.j2", "config: [\n");
    write(root, "docker-compose.override.yml", &single("ignored:1"));
    write(root, "stack.yml", &single("ignored:2"));
    write(root, "compose.yml", "other:\n  image: ignored:3\n");
    write(root, "nested/compose.yml", &single("nested:1"));
    write(root, "node_modules/p/compose.yml", &single("modules:1"));
    write(root, ".hidden/compose.yml", &single("hidden:1"));
    let docker = Docker::new("http://unused.invalid").expect("client");

    let flat = docker.detect(root, false).await.expect("detect");
    let top = [
        "busybox:1 compose.j2",
        "redis:7 compose.yaml.j2",
        "ghcr.io/o/r:v1.2@sha256:abc docker-compose.yml",
        "localhost:5000/team/app:latest docker-compose.yml",
        "nginx:1.25 docker-compose.yml",
    ];
    assert_eq!(found(&flat, root), top);
    assert!(flat.iter().all(|d| d.kind == DependencyKind::Prod));

    let deep = docker.detect(root, true).await.expect("detect");
    let mut expected = top.to_vec();
    expected.push("nested:1 nested/compose.yml");
    assert_eq!(found(&deep, root), expected);
}

#[tokio::test]
async fn invalid_compose_files_and_templates_are_errors() {
    let docker = Docker::new("http://unused.invalid").expect("client");
    for name in ["compose.yml", "compose.yml.j2"] {
        let directory = tempfile::tempdir().expect("directory");
        write(directory.path(), name, "services: [\n");
        let error = docker
            .detect(directory.path(), false)
            .await
            .expect_err("invalid");
        assert!(error.to_string().contains(name), "{error}");
    }
}

const TEMPLATE: &str = "# generated\nservices:\n{% if db_old %}\n  db:\n    image: postgres:15.2 # keep\n{%- else %}\n  db:\n    image: \"postgres:14\"\n{% endif %}\n{% for n in range(3) %}\n  worker-{{ n }}:\n    image: redis:7.0-alpine\n    command: [\"{{ cmd }}\"]\n    environment:\n      - HOST={{ host\n          | default('é') }}\n      - PORT={{ port\n}}\n{% endfor %}\n  {{ name }}:\n    image: nginx:{{ tag }}\n  web:\n    image: &web {{ image }}\n  other:\n    image: *web\n{{ extra }}\n{# trailing #}";

#[tokio::test]
async fn jinja_templates_round_trip_with_only_tags_changed() {
    let directory = tempfile::tempdir().expect("directory");
    write(directory.path(), "compose.yml.j2", TEMPLATE);
    let manifest = directory.path().join("compose.yml.j2");
    let docker = Docker::new("http://unused.invalid").expect("client");

    let found = docker
        .detect(directory.path(), false)
        .await
        .expect("detect");
    assert_eq!(
        found
            .iter()
            .map(|d| format!("{}:{}", d.name, d.current))
            .collect::<Vec<_>>(),
        ["postgres:14", "postgres:15.2", "redis:7.0-alpine"]
    );
    let updates: Vec<Update> = found
        .into_iter()
        .filter(|d| d.name != "postgres" || d.current == "15.2")
        .zip(["16.1", "7.2-alpine"])
        .map(|(dependency, next)| Update {
            dependency,
            next: next.to_owned(),
            diff: Diff::Major,
        })
        .collect();
    docker.apply(&manifest, &updates).await.expect("apply");
    assert_eq!(
        fs::read_to_string(&manifest).expect("text"),
        TEMPLATE
            .replace("postgres:15.2", "postgres:16.1")
            .replace("redis:7.0-alpine", "redis:7.2-alpine")
    );
}

#[tokio::test]
async fn apply_preserves_formatting_and_appends_to_untagged_images() {
    let directory = tempfile::tempdir().expect("directory");
    let original =
        "services:\r\n  a:\r\n    image: 'nginx:1.25@sha256:old' # c\r\n  b:\r\n    image: alpine";
    write(directory.path(), "compose.yaml", original);
    let manifest = directory.path().join("compose.yaml");
    let docker = Docker::new("http://unused.invalid").expect("client");
    let updates: Vec<_> = docker
        .detect(directory.path(), false)
        .await
        .expect("detect")
        .into_iter()
        .map(|dependency| {
            let next = if dependency.name == "nginx" {
                "1.27@sha256:new"
            } else {
                "latest@sha256:new"
            };
            Update {
                dependency,
                next: next.to_owned(),
                diff: Diff::None,
            }
        })
        .collect();
    docker.apply(&manifest, &updates).await.expect("apply");
    assert_eq!(
        fs::read_to_string(&manifest).expect("text"),
        original
            .replace("1.25@sha256:old", "1.27@sha256:new")
            .replace("alpine", "alpine:latest@sha256:new")
    );
}

#[tokio::test]
async fn selection_keeps_variant_precision_and_ignores_dates() {
    let server = MockServer::start().await;
    mount_tags(
        &server,
        "library/nginx",
        &[
            "1.24.0",
            "1.25",
            "1.25.3",
            "1.27",
            "1.27.3",
            "2.0",
            "2.1",
            "1.25-alpine",
            "1.26-alpine",
            "1.28-alpine3.19",
            "v1.2",
            "v1.3",
            "latest",
            "20240329",
        ],
    )
    .await;
    mount_tags(&server, "library/ubuntu", &["24.04", "24.10", "25.04"]).await;
    for (current, mode, expected) in [
        ("1.25", Mode::Default, "1.27"),
        ("1.25", Mode::Minor, "1.27"),
        ("1.25", Mode::Major, "2.1"),
        ("1.25", Mode::Latest, "2.1"),
        ("1.25", Mode::Patch, "current"),
        ("1.25.3", Mode::Default, "1.27.3"),
        ("1.25-alpine", Mode::Default, "1.26-alpine"),
        ("v1.2", Mode::Default, "v1.3"),
        ("2.1", Mode::Newest, "current"),
        ("3", Mode::Major, "current"),
        ("1", Mode::Major, "current"),
        ("latest", Mode::Major, "current"),
    ] {
        let actual = outcome(&server, "nginx", current, mode, false).await;
        assert_eq!(actual, expected, "{current} {mode:?}");
    }
    // Leading zeros survive.
    assert_eq!(
        outcome(&server, "ubuntu", "24.04", Mode::Default, false).await,
        "24.10"
    );
    assert_eq!(
        outcome(&server, "ubuntu", "24.04", Mode::Major, false).await,
        "25.04"
    );
}

#[tokio::test]
async fn non_version_tags_need_no_requests_without_pin() {
    let server = MockServer::start().await;
    assert_eq!(
        outcome(&server, "nginx", "bookworm-slim", Mode::Major, false).await,
        "current"
    );
    assert!(
        server
            .received_requests()
            .await
            .expect("recorded")
            .is_empty()
    );
}

#[tokio::test]
async fn pin_writes_the_digest_of_the_selected_tag() {
    let server = MockServer::start().await;
    mount_tags(
        &server,
        "library/nginx",
        &["1.25", "1.27", "1.27.3", "2.1", "latest"],
    )
    .await;
    mount_digest(&server, "library/nginx", "1.27.3", 'a').await;
    mount_digest(&server, "library/nginx", "1.27", 'b').await;
    mount_digest(&server, "library/nginx", "2.1", 'c').await;
    mount_digest(&server, "library/nginx", "latest", 'd').await;
    let pinned = |tag: &str, fill: char| format!("{tag}@{}", digest(fill));
    let old = digest('0');

    // More precise tags are chosen when pinning, and the major stays put by default.
    assert_eq!(
        outcome(&server, "nginx", "1.25", Mode::Default, true).await,
        pinned("1.27.3", 'a')
    );
    assert_eq!(
        outcome(&server, "nginx", "1.25", Mode::Major, true).await,
        pinned("2.1", 'c')
    );
    // A pinned image keeps its precision without --pin, and updates its digest with the tag.
    assert_eq!(
        outcome(
            &server,
            "nginx",
            &format!("1.25@{old}"),
            Mode::Default,
            false
        )
        .await,
        pinned("1.27", 'b')
    );
    // Nothing newer: pin the current tag; already pinned and current stays untouched.
    assert_eq!(
        outcome(&server, "nginx", "2.1", Mode::Default, true).await,
        pinned("2.1", 'c')
    );
    assert_eq!(
        outcome(&server, "nginx", &format!("2.1@{old}"), Mode::Default, true).await,
        "current"
    );
    assert_eq!(
        outcome(
            &server,
            "nginx",
            &format!("2.1@{old}"),
            Mode::Default,
            false
        )
        .await,
        "current"
    );
    // Non-version tags only gain a digest.
    assert_eq!(
        outcome(&server, "nginx", "latest", Mode::Default, true).await,
        pinned("latest", 'd')
    );
    assert_eq!(
        outcome(
            &server,
            "nginx",
            &format!("latest@{old}"),
            Mode::Default,
            true
        )
        .await,
        "current"
    );
}

#[tokio::test]
async fn bearer_token_is_fetched_once_and_reused() {
    let server = MockServer::start().await;
    let challenge = format!(
        "Bearer realm=\"{}/token\",service=\"registry\",scope=\"repository:team/app:pull\"",
        server.uri()
    );
    Mock::given(path("/token"))
        .and(query_param("service", "registry"))
        .and(query_param("scope", "repository:team/app:pull"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "access_token": "secret" })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(header("authorization", "Bearer secret"))
        .and(path("/v2/team/app/tags/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "tags": ["1.0", "1.1"] })))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(header("authorization", "Bearer secret"))
        .and(path("/v2/team/app/manifests/1.1"))
        .respond_with(
            ResponseTemplate::new(200).insert_header("Docker-Content-Digest", digest('e')),
        )
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(401).insert_header("WWW-Authenticate", challenge))
        .mount(&server)
        .await;
    assert_eq!(
        outcome(&server, "team/app", "1.0", Mode::Default, true).await,
        format!("1.1@{}", digest('e'))
    );
}

#[tokio::test]
async fn tag_list_pages_are_followed() {
    let server = MockServer::start().await;
    Mock::given(path("/v2/library/nginx/tags/list"))
        .and(query_param_is_missing("last"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "Link",
                    "</v2/library/nginx/tags/list?n=1000&last=1.1>; rel=\"next\"",
                )
                .set_body_json(json!({ "tags": ["1.0", "1.1"] })),
        )
        .mount(&server)
        .await;
    Mock::given(path("/v2/library/nginx/tags/list"))
        .and(query_param("last", "1.1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "tags": ["1.2"] })))
        .mount(&server)
        .await;
    assert_eq!(
        outcome(&server, "nginx", "1.0", Mode::Default, false).await,
        "1.2"
    );
}

#[tokio::test]
async fn denied_registries_are_skipped_and_server_errors_fail() {
    let server = MockServer::start().await;
    Mock::given(path("/v2/library/private/tags/list"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    Mock::given(path("/v2/library/broken/tags/list"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let skipped = outcome(&server, "private", "1.0", Mode::Default, false).await;
    assert_eq!(skipped, "skipped: docker.io denied anonymous access (401)");
    assert!(
        outcome(&server, "unknown", "1.0", Mode::Default, false)
            .await
            .starts_with("skipped:")
    );

    let docker = Docker::new(&server.uri()).expect("client");
    let error = docker
        .check(&dependency("broken", "1.0"), Mode::Default, false)
        .await
        .expect_err("server error");
    assert!(
        error.to_string().contains("broken") && error.to_string().contains("503"),
        "{error}"
    );
}

#[tokio::test]
async fn cached_tags_include_every_page_and_digests_are_reused() {
    let server = MockServer::start().await;
    let tags = "/v2/library/nginx/tags/list";
    Mock::given(path(tags))
        .and(query_param_is_missing("last"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "tags": ["1.25"] }))
                .insert_header("Link", format!("<{tags}?last=1.25>; rel=\"next\"")),
        )
        .expect(2)
        .mount(&server)
        .await;
    // The second page fails once, so the first page must not be kept on its own.
    Mock::given(path(tags))
        .and(query_param("last", "1.25"))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path(tags))
        .and(query_param("last", "1.25"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "tags": ["1.27.3"] })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .and(path("/v2/library/nginx/manifests/1.27.3"))
        .respond_with(
            ResponseTemplate::new(200).insert_header("Docker-Content-Digest", digest('a')),
        )
        .expect(1)
        .mount(&server)
        .await;
    let cache = tempfile::tempdir().expect("cache");
    let adapter = || {
        let mut docker = Docker::new(&server.uri()).expect("client");
        docker.use_cache(Cache::new(cache.path(), Duration::from_mins(10)));
        docker
    };
    let dependency = dependency("nginx", "1.25");
    adapter()
        .check(&dependency, Mode::Default, true)
        .await
        .expect_err("failed page");
    for _ in 0..2 {
        let check = adapter()
            .check(&dependency, Mode::Default, true)
            .await
            .expect("check");
        let Check::Update(update) = check else {
            panic!("expected an update: {check:?}");
        };
        assert_eq!(update.next, format!("1.27.3@{}", digest('a')));
    }
}
