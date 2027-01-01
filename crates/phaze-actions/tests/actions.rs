#![expect(
    clippy::expect_used,
    clippy::panic,
    reason = "fixture helpers fail the test by panicking"
)]

use std::fs;
use std::path::{MAIN_SEPARATOR, Path};
use std::time::Duration;

use phaze_actions::Actions;
use phaze_core::{Cache, Check, Dependency, DependencyKind, Diff, Ecosystem, Mode, Update};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

const V1: &str = "1111111111111111111111111111111111111111";
const V100: &str = "1010101010101010101010101010101010101010";
const V120: &str = "1212121212121212121212121212121212121212";
const V2: &str = "2222222222222222222222222222222222222222";
const V3: &str = "3333333333333333333333333333333333333333";
/// Annotated tag object for v3.0.0; the commit is `V300`.
const V300_TAG_OBJECT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const V300: &str = "3030303030303030303030303030303030303030";
const BETA: &str = "4444444444444444444444444444444444444444";
const MAIN: &str = "9999999999999999999999999999999999999999";
const STALE: &str = "0000000000000000000000000000000000000000";

fn pkt(line: &str) -> String {
    format!("{:04x}{line}", line.len() + 4)
}

fn advertisement(refs: &[(&str, &str)]) -> String {
    let mut body = pkt("# service=git-upload-pack\n") + "0000";
    for (index, (sha, name)) in refs.iter().enumerate() {
        let caps = if index == 0 {
            "\0multi_ack symref=HEAD:refs/heads/main"
        } else {
            ""
        };
        body += &pkt(&format!("{sha} {name}{caps}\n"));
    }
    body + "0000"
}

async fn server() -> MockServer {
    let server = MockServer::start().await;
    let body = advertisement(&[
        (MAIN, "HEAD"),
        (MAIN, "refs/heads/main"),
        (V1, "refs/tags/v1"),
        (V100, "refs/tags/v1.0.0"),
        (V120, "refs/tags/v1.2.0"),
        (V2, "refs/tags/v2"),
        (BETA, "refs/tags/v3.1.0-beta.1"),
        (V3, "refs/tags/v3"),
        (V300_TAG_OBJECT, "refs/tags/v3.0.0"),
        (V300, "refs/tags/v3.0.0^{}"),
    ]);
    Mock::given(path("/acme/tool.git/info/refs"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;
    Mock::given(path("/acme/private.git/info/refs"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    server
}

fn dependency(name: &str, current: &str) -> Dependency {
    Dependency {
        name: name.to_owned(),
        current: current.to_owned(),
        kind: DependencyKind::Dev,
        manifest: "ci.yml".into(),
    }
}

async fn check(server: &MockServer, current: &str, mode: Mode, pin: bool) -> Check {
    Actions::new(&server.uri())
        .expect("adapter")
        .check(&dependency("acme/tool", current), mode, pin)
        .await
        .expect("check")
}

async fn next(server: &MockServer, current: &str, mode: Mode, pin: bool) -> Option<(String, Diff)> {
    match check(server, current, mode, pin).await {
        Check::Update(Update { next, diff, .. }) => Some((next, diff)),
        Check::Current => None,
        Check::Skipped(reason) => panic!("skipped: {reason}"),
    }
}

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().expect("parent")).expect("directory");
    fs::write(path, text).expect("file");
}

async fn detected(root: &Path, recursive: bool) -> Vec<(String, String)> {
    let found = Actions::new("http://unused")
        .expect("adapter")
        .detect(root, recursive)
        .await
        .expect("detect");
    let mut found: Vec<_> = found
        .into_iter()
        .map(|d| {
            let manifest = d.manifest.strip_prefix(root).expect("relative");
            (
                manifest.display().to_string().replace(MAIN_SEPARATOR, "/"),
                format!("{}@{}", d.name, d.current),
            )
        })
        .collect();
    found.sort();
    found
}

#[tokio::test]
async fn detects_only_remote_uses_in_workflow_and_action_files() {
    let root = tempfile::tempdir().expect("directory");
    write(
        root.path(),
        ".github/workflows/ci.yml",
        &format!(
            r#"jobs:
  build:
    steps:
      - uses: actions/checkout@v4
      - uses: actions/checkout@v4
      - uses: "a/b@{V120}" # v1.2.0
      - uses: a/b@{V120} # v1.2.0
      - uses: c/d@{V1}
      - uses: ./local
      - uses: docker://alpine:3
      - uses: e/f@${{{{ matrix.ref }}}}
      - uses: g/h
      - uses: i/j@v1
        with:
          uses: k/l@v1
      - {{uses: m/n@v1, name: inline}}
  call:
    uses: o/p/.github/workflows/x.yml@main
"#
        ),
    );
    write(
        root.path(),
        ".github/workflows/action.yml",
        "jobs:\n  a:\n    uses: y/y@v8\n",
    );
    write(
        root.path(),
        ".github/workflows/nested/skip.yml",
        "jobs:\n  a:\n    uses: z/z@v1\n",
    );
    write(
        root.path(),
        ".github/workflows/readme.md",
        "jobs:\n  a:\n    uses: z/z@v1\n",
    );
    write(
        root.path(),
        "action.yaml",
        "runs:\n  steps:\n    - uses: q/r@v2\n",
    );
    write(
        root.path(),
        ".github/actions/deep/er/action.yml",
        "runs:\n  steps:\n    - uses: s/t@v3\n",
    );
    write(
        root.path(),
        "tools/action.yml",
        "runs:\n  steps:\n    - uses: u/v@v4\n",
    );
    write(
        root.path(),
        "pkg/.github/workflows/w.yml",
        "jobs:\n  a:\n    uses: w/x@v5\n",
    );
    write(
        root.path(),
        "node_modules/m/action.yml",
        "runs:\n  steps:\n    - uses: n/m@v6\n",
    );
    write(
        root.path(),
        ".hidden/action.yml",
        "runs:\n  steps:\n    - uses: h/h@v7\n",
    );

    let flat = detected(root.path(), false).await;
    assert_eq!(
        flat,
        [
            (".github/actions/deep/er/action.yml", "s/t@v3"),
            (".github/workflows/action.yml", "y/y@v8"),
            (
                ".github/workflows/ci.yml",
                "a/b@1212121212121212121212121212121212121212 # v1.2.0"
            ),
            (".github/workflows/ci.yml", "actions/checkout@v4"),
            (".github/workflows/ci.yml", "i/j@v1"),
            (
                ".github/workflows/ci.yml",
                "o/p/.github/workflows/x.yml@main"
            ),
            ("action.yaml", "q/r@v2"),
        ]
        .map(|(m, d)| (m.to_owned(), d.to_owned()))
    );
    let all = detected(root.path(), true).await;
    let added: Vec<_> = all
        .iter()
        .filter(|e| !flat.contains(e))
        .map(|(_, d)| d.as_str())
        .collect();
    assert_eq!(added, ["w/x@v5", "u/v@v4"]);
}

#[tokio::test]
async fn invalid_yaml_names_the_file() {
    let root = tempfile::tempdir().expect("directory");
    write(root.path(), ".github/workflows/bad.yml", "jobs: [\n");
    let error = Actions::new("http://unused")
        .expect("adapter")
        .detect(root.path(), false)
        .await
        .expect_err("invalid YAML");
    assert!(error.to_string().contains("bad.yml"), "{error}");
}

#[tokio::test]
async fn tags_keep_their_precision_per_mode() {
    let server = server().await;
    for (current, mode, expected) in [
        ("v1", Mode::Default, None),
        ("v1", Mode::Major, Some(("v3", Diff::Major))),
        ("v1.0.0", Mode::Default, Some(("v1.2.0", Diff::Minor))),
        ("v1.0.0", Mode::Patch, None),
        ("v1.0.0", Mode::Major, Some(("v3.0.0", Diff::Major))),
        ("v1.0.0", Mode::Newest, Some(("v3.1.0-beta.1", Diff::Major))),
        ("1.0.0", Mode::Major, None),
    ] {
        let actual = next(&server, current, mode, false).await;
        assert_eq!(
            actual,
            expected.map(|(next, diff)| (next.to_owned(), diff)),
            "{current} {mode:?}"
        );
    }
}

#[tokio::test]
async fn pinning_uses_commit_shas_and_repins_in_place() {
    let server = server().await;
    let sha = |sha: &str, tag: &str, diff| Some((format!("{sha} # {tag}"), diff));
    assert_eq!(
        next(&server, "v1", Mode::Default, true).await,
        sha(V120, "v1.2.0", Diff::Minor)
    );
    assert_eq!(
        next(&server, "v1", Mode::Patch, true).await,
        sha(V120, "v1.2.0", Diff::Minor)
    );
    assert_eq!(
        next(&server, "v1", Mode::Major, true).await,
        sha(V300, "v3.0.0", Diff::Major)
    );
    assert_eq!(
        next(&server, "v1.2.0", Mode::Default, true).await,
        sha(V120, "v1.2.0", Diff::None)
    );
    let pinned = format!("{STALE} # v1");
    assert_eq!(
        next(&server, &pinned, Mode::Default, false).await,
        sha(V120, "v1.2.0", Diff::Minor)
    );
    assert_eq!(
        next(&server, &pinned, Mode::Major, false).await,
        sha(V300, "v3.0.0", Diff::Major)
    );
    let current = format!("{STALE} # v1.2.0");
    assert_eq!(next(&server, &current, Mode::Default, false).await, None);
}

#[tokio::test]
async fn branches_pin_only_on_request() {
    let server = server().await;
    assert_eq!(
        check(&server, "main", Mode::Major, false).await,
        Check::Current
    );
    assert!(
        server
            .received_requests()
            .await
            .expect("requests")
            .is_empty()
    );
    assert_eq!(
        next(&server, "main", Mode::Major, true).await,
        Some((format!("{MAIN} # main"), Diff::None))
    );
    assert_eq!(
        check(&server, "gone", Mode::Major, true).await,
        Check::Skipped("ref gone not found".into())
    );
}

#[tokio::test]
async fn private_repositories_are_skipped() {
    let server = server().await;
    let check = Actions::new(&server.uri())
        .expect("adapter")
        .check(&dependency("acme/private", "v1"), Mode::Major, false)
        .await
        .expect("check");
    assert_eq!(check, Check::Skipped("not found or private (401)".into()));
}

#[tokio::test]
async fn pinning_a_workflow_preserves_formatting_and_is_stable() {
    let server = server().await;
    let adapter = Actions::new(&server.uri()).expect("adapter");
    let root = tempfile::tempdir().expect("directory");
    let source = format!(
        "jobs:\n  build:\n    steps:\n      - uses: \"acme/tool@v1\"\n      - uses: acme/tool@v1 # keep me\n      - uses: 'acme/tool@{STALE}' # v1.2.0 # also kept\n      - uses: acme/private@v1\n  call:\n    uses: acme/tool/.github/workflows/x.yml@v1.2.0"
    )
    .replace('\n', "\r\n");
    write(root.path(), ".github/workflows/ci.yml", &source);
    let manifest = root.path().join(".github/workflows/ci.yml");

    for _ in 0..2 {
        let mut updates = Vec::new();
        for dependency in adapter.detect(root.path(), false).await.expect("detect") {
            if let Check::Update(update) = adapter
                .check(&dependency, Mode::Major, true)
                .await
                .expect("check")
            {
                updates.push(update);
            }
        }
        adapter.apply(&manifest, &updates).await.expect("apply");
    }

    let expected = format!(
        "jobs:\n  build:\n    steps:\n      - uses: \"acme/tool@{V300}\" # v3.0.0\n      - uses: acme/tool@{V300} # v3.0.0 # keep me\n      - uses: 'acme/tool@{V300}' # v3.0.0 # also kept\n      - uses: acme/private@v1\n  call:\n    uses: acme/tool/.github/workflows/x.yml@{V300} # v3.0.0"
    )
    .replace('\n', "\r\n");
    assert_eq!(fs::read_to_string(manifest).expect("written"), expected);
}

#[tokio::test]
async fn refs_are_cached_per_repository_but_refusals_are_not() {
    let server = MockServer::start().await;
    Mock::given(path("/acme/tool.git/info/refs"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(advertisement(&[(V1, "refs/tags/v1"), (V2, "refs/tags/v2")])),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/acme/private.git/info/refs"))
        .respond_with(ResponseTemplate::new(404))
        .expect(2)
        .mount(&server)
        .await;
    let cache = tempfile::tempdir().expect("cache");
    for name in [
        "acme/tool",
        "acme/tool/nested",
        "acme/private",
        "acme/private",
    ] {
        let mut actions = Actions::new(&server.uri()).expect("adapter");
        actions.use_cache(Cache::new(cache.path(), Duration::from_mins(10)));
        let check = actions
            .check(&dependency(name, "v1"), Mode::Major, false)
            .await
            .expect("check");
        assert_eq!(
            matches!(check, Check::Skipped(_)),
            name == "acme/private",
            "{name}: {check:?}"
        );
    }
}
