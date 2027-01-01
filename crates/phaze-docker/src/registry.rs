//! Anonymous reads from a Docker Registry HTTP API v2.

use std::sync::LazyLock;

use phaze_core::{Cache, EcosystemError, cached};
use regex::Regex;
use reqwest::header::{ACCEPT, LINK, WWW_AUTHENTICATE};
use reqwest::{Client, Method, Response, StatusCode, Url};
use serde::Deserialize;

use crate::error;

const MANIFEST_TYPES: &str = "application/vnd.oci.image.index.v1+json, \
    application/vnd.docker.distribution.manifest.list.v2+json, \
    application/vnd.oci.image.manifest.v1+json, \
    application/vnd.docker.distribution.manifest.v2+json";

#[expect(clippy::expect_used, reason = "the pattern is a constant")]
static AUTH_PARAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(\w+)="([^"]*)""#).expect("valid challenge pattern"));

/// Why a registry request did not produce data.
#[derive(Debug)]
pub enum Fault {
    /// The registry refuses anonymous access or does not know the image.
    Denied(String),
    Failed(EcosystemError),
}

impl From<EcosystemError> for Fault {
    fn from(error: EcosystemError) -> Self {
        Self::Failed(error)
    }
}

#[derive(Deserialize)]
struct TagList {
    tags: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Token {
    token: Option<String>,
    access_token: Option<String>,
}

/// One image repository, with the bearer token earned while reading it.
#[derive(Debug)]
pub struct Registry<'a> {
    client: &'a Client,
    cache: Option<&'a Cache>,
    base: String,
    repo: String,
    host: String,
    image: &'a str,
    token: Option<String>,
}

impl<'a> Registry<'a> {
    /// Locate the registry of an image name; `hub` is the Docker Hub API base URL.
    pub fn new(client: &'a Client, cache: Option<&'a Cache>, hub: &str, image: &'a str) -> Self {
        let (host, repo) = match image.split_once('/') {
            Some((first, rest)) if first.contains(['.', ':']) || first == "localhost" => {
                (Some(first), rest)
            }
            _ => (None, image),
        };
        let (base, host, repo) = match host {
            Some(host) if !matches!(host, "docker.io" | "index.docker.io") => {
                let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
                let scheme = if matches!(name, "localhost" | "127.0.0.1") {
                    "http"
                } else {
                    "https"
                };
                (format!("{scheme}://{host}"), host, repo.to_owned())
            }
            _ => {
                let repo = if repo.contains('/') {
                    repo.to_owned()
                } else {
                    format!("library/{repo}")
                };
                (hub.trim_end_matches('/').to_owned(), "docker.io", repo)
            }
        };
        Self {
            client,
            cache,
            base,
            repo,
            host: host.to_owned(),
            image,
            token: None,
        }
    }

    pub async fn tags(&mut self) -> Result<Vec<String>, Fault> {
        let first = format!("{}/v2/{}/tags/list?n=1000", self.base, self.repo);
        // One entry holds every page, stored only once the last has arrived.
        let key = format!("docker {first}");
        if let Some(tags) = self
            .cache
            .and_then(|cache| cache.get(&key))
            .and_then(|stored| serde_json::from_slice(&stored).ok())
        {
            return Ok(tags);
        }
        let mut next = Some(self.url(&first)?);
        let mut tags = Vec::new();
        while let Some(url) = next {
            let response = self.send(Method::GET, &url, "application/json").await?;
            next = next_page(&response, &url);
            let page: TagList = response
                .json()
                .await
                .map_err(|e| error(format!("reading tag list of {}", self.image), e))?;
            tags.extend(page.tags.unwrap_or_default());
        }
        if let Some(cache) = self.cache
            && let Ok(body) = serde_json::to_vec(&tags)
        {
            cache.put(&key, &body);
        }
        Ok(tags)
    }

    /// The digest of a tag's manifest; multi-arch images yield the index digest.
    pub async fn digest(&mut self, tag: &str) -> Result<String, Fault> {
        let url = self.url(&format!("{}/v2/{}/manifests/{tag}", self.base, self.repo))?;
        let image = self.image;
        cached(
            self.cache,
            &format!("docker {url}"),
            async {
                let response = self.send(Method::HEAD, &url, MANIFEST_TYPES).await?;
                Ok(response
                    .headers()
                    .get("docker-content-digest")
                    .map(|value| value.as_bytes().to_vec())
                    .unwrap_or_default())
            },
            |value| {
                str::from_utf8(value)
                    .ok()
                    .filter(|digest| {
                        digest.strip_prefix("sha256:").is_some_and(|hex| {
                            hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
                        })
                    })
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        error(
                            format!("reading digest of {image}:{tag}"),
                            std::io::Error::other(
                                "missing or invalid Docker-Content-Digest header",
                            ),
                        )
                        .into()
                    })
            },
        )
        .await
    }

    fn url(&self, url: &str) -> Result<Url, Fault> {
        Url::parse(url)
            .map_err(|e| error(format!("building registry URL for {}", self.image), e).into())
    }

    /// Request with the current token, answering one bearer challenge.
    async fn send(&mut self, method: Method, url: &Url, accept: &str) -> Result<Response, Fault> {
        let mut response = self.request(&method, url, accept).await?;
        if response.status() == StatusCode::UNAUTHORIZED
            && let Some(challenge) = response
                .headers()
                .get(WWW_AUTHENTICATE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "))
                .map(str::to_owned)
        {
            self.token = Some(self.fetch_token(&challenge).await?);
            response = self.request(&method, url, accept).await?;
        }
        self.check_status(&response, &method, url)?;
        Ok(response)
    }

    async fn request(&self, method: &Method, url: &Url, accept: &str) -> Result<Response, Fault> {
        let mut request = self
            .client
            .request(method.clone(), url.clone())
            .header(ACCEPT, accept);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        request
            .send()
            .await
            .map_err(|e| error(format!("requesting {method} {url} for {}", self.image), e).into())
    }

    async fn fetch_token(&self, challenge: &str) -> Result<String, Fault> {
        let params = |key: &str| {
            AUTH_PARAM
                .captures_iter(challenge)
                .find(|capture| &capture[1] == key)
                .map(|capture| capture[2].to_owned())
        };
        let realm = params("realm").ok_or_else(|| {
            error(
                format!("authenticating to {} for {}", self.host, self.image),
                std::io::Error::other("bearer challenge without a realm"),
            )
        })?;
        let mut url = self.url(&realm)?;
        url.query_pairs_mut().extend_pairs(
            ["service", "scope"]
                .into_iter()
                .filter_map(|key| params(key).map(|value| (key, value))),
        );
        let response = self
            .client
            .get(url.clone())
            .send()
            .await
            .map_err(|e| error(format!("requesting token {url} for {}", self.image), e))?;
        self.check_status(&response, &Method::GET, &url)?;
        let token: Token = response
            .json()
            .await
            .map_err(|e| error(format!("reading token from {url} for {}", self.image), e))?;
        token.token.or(token.access_token).ok_or_else(|| {
            error(
                format!("reading token from {url} for {}", self.image),
                std::io::Error::other("response has no token"),
            )
            .into()
        })
    }

    fn check_status(&self, response: &Response, method: &Method, url: &Url) -> Result<(), Fault> {
        let status = response.status();
        match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(Fault::Denied(format!(
                "{} denied anonymous access ({})",
                self.host,
                status.as_u16()
            ))),
            StatusCode::NOT_FOUND => Err(Fault::Denied(format!(
                "{} not found on {} (404)",
                self.repo, self.host
            ))),
            _ if !status.is_success() => Err(error(
                format!("querying {} for {}", self.host, self.image),
                std::io::Error::other(format!("{method} {url} returned {status}")),
            )
            .into()),
            _ => Ok(()),
        }
    }
}

/// The `rel="next"` page of a tag list, if it stays on the same origin.
fn next_page(response: &Response, current: &Url) -> Option<Url> {
    let link = response.headers().get(LINK)?.to_str().ok()?;
    let (target, params) = link.split_once('>')?;
    if !params.replace('"', "").contains("rel=next") {
        return None;
    }
    current
        .join(target.trim_start_matches('<'))
        .ok()
        .filter(|next| next.origin() == current.origin())
}
