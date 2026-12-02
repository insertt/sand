//! Asks an image registry which build a tag currently points at, so that a
//! sandbox created from a nightly image can tell when a newer one is published,
//! and downloads images for [`crate::image`].

use std::env;
use std::io::Read;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use ureq::http::{Request, Response};
use ureq::tls::{RootCerts, TlsConfig};
use ureq::{Agent, Body};

const TIMEOUT: Duration = Duration::from_secs(8);
/// How long a blob download may stall before it fails.
const BLOB_STALL: Duration = Duration::from_secs(60);
/// Manifests are small; anything bigger is not one.
const MANIFEST_LIMIT: u64 = 4 << 20;
const MANIFEST_TYPES: &str = "application/vnd.oci.image.index.v1+json, \
    application/vnd.docker.distribution.manifest.list.v2+json, \
    application/vnd.oci.image.manifest.v1+json, \
    application/vnd.docker.distribution.manifest.v2+json";

/// An image reference split into the parts the registry API needs.
#[derive(Debug, PartialEq, Eq)]
struct Reference {
    /// Base URL of the registry API.
    registry: String,
    repository: String,
    tag: String,
}

impl Reference {
    fn parse(image: &str) -> Result<Self> {
        if image.contains('@') {
            bail!("'{image}' is pinned to a digest");
        }
        let (host, rest) = match image.split_once('/') {
            Some((first, rest)) if first.contains(['.', ':']) || first == "localhost" => (Some(first), rest),
            _ => (None, image),
        };
        let (repository, tag) = match rest.rsplit_once(':') {
            Some((repository, tag)) if !tag.contains('/') => (repository, tag),
            _ => (rest, "latest"),
        };
        if repository.is_empty() || tag.is_empty() {
            bail!("'{image}' is not an image reference");
        }
        let (registry, repository) = match host {
            None | Some("docker.io") | Some("index.docker.io") => {
                let official = if repository.contains('/') { "" } else { "library/" };
                ("https://registry-1.docker.io".to_string(), format!("{official}{repository}"))
            }
            Some(host) => (format!("https://{host}"), repository.to_string()),
        };
        Ok(Self { registry, repository, tag: tag.to_string() })
    }

    /// The full name an image store tags the image with.
    fn name(&self) -> String {
        let host = self.registry.trim_start_matches("https://").trim_start_matches("http://");
        let host = if host == "registry-1.docker.io" { "docker.io" } else { host };
        format!("{host}/{}:{}", self.repository, self.tag)
    }
}

/// Value of `key` in a `WWW-Authenticate: Bearer key="value",…` challenge.
fn challenge_param<'a>(challenge: &'a str, key: &str) -> Option<&'a str> {
    let params = challenge.strip_prefix("Bearer ").or_else(|| challenge.strip_prefix("bearer "))?;
    params.split(',').find_map(|part| part.trim().strip_prefix(key)?.strip_prefix("=\"")?.strip_suffix('"'))
}

/// Anonymous pull token for the registry that answered with `challenge`.
fn token(agent: &Agent, challenge: &str) -> Result<String> {
    let realm =
        challenge_param(challenge, "realm").ok_or_else(|| anyhow!("unsupported authentication: {challenge}"))?;
    let mut request = agent.get(realm);
    for key in ["service", "scope"] {
        if let Some(value) = challenge_param(challenge, key) {
            request = request.query(key, value);
        }
    }
    let mut response = request.call()?;
    if !response.status().is_success() {
        bail!("{realm} answered {}", response.status());
    }
    let body: Value = serde_json::from_str(&response.body_mut().read_to_string()?)?;
    ["token", "access_token"]
        .iter()
        .find_map(|key| body[key].as_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("{realm} returned no token"))
}

/// Talks to the registry of one image: an anonymous pull token is fetched
/// when the registry asks for one, and again when it expires.
pub struct Client {
    image: String,
    reference: Reference,
    agent: Agent,
    /// Without a global timeout: a layer can take minutes to download.
    blobs: Agent,
    bearer: Option<String>,
}

impl Client {
    pub fn new(image: &str) -> Result<Self> {
        let mut reference = Reference::parse(image)?;
        // `$SAND_REGISTRY` points sand at a registry mirror.
        if let Some(mirror) = env::var("SAND_REGISTRY").ok().filter(|m| !m.is_empty()) {
            reference.registry = mirror.trim_end_matches('/').to_string();
        }
        let tls = || TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build();
        let agent: Agent = Agent::config_builder()
            .timeout_global(Some(TIMEOUT))
            .http_status_as_error(false)
            .tls_config(tls())
            .build()
            .into();
        let blobs: Agent = Agent::config_builder()
            .timeout_connect(Some(TIMEOUT))
            .timeout_recv_response(Some(BLOB_STALL))
            .timeout_per_read(Some(BLOB_STALL))
            .http_status_as_error(false)
            .tls_config(tls())
            .build()
            .into();
        Ok(Self { image: image.to_string(), reference, agent, blobs, bearer: None })
    }

    /// The image's full name, the one an image store tags it with:
    /// `docker.io/sbx/claude-image:latest`.
    pub fn name(&self) -> String {
        self.reference.name()
    }

    /// Sends a request, with a token if the registry answers 401 without one.
    fn send(&mut self, method: &str, path: &str, accept: &str, blob: bool) -> Result<Response<Body>> {
        let url = format!("{}/v2/{}/{path}", self.reference.registry, self.reference.repository);
        let agent = if blob { &self.blobs } else { &self.agent };
        let (registry, image) = (&self.reference.registry, &self.image);
        let call = |bearer: Option<&str>| -> Result<Response<Body>> {
            let mut request = Request::builder().method(method).uri(&url).header("Accept", accept);
            if let Some(bearer) = bearer {
                request = request.header("Authorization", format!("Bearer {bearer}"));
            }
            let request = request.body(()).map_err(|e| anyhow!(e))?;
            agent.run(request).with_context(|| format!("asking {registry} about {image}"))
        };
        let mut response = call(self.bearer.as_deref())?;
        if response.status().as_u16() == 401 {
            let challenge =
                response.headers().get("www-authenticate").and_then(|v| v.to_str().ok()).unwrap_or_default();
            let token = token(&self.agent, challenge).context("getting a registry token")?;
            response = call(Some(&token))?;
            self.bearer = Some(token);
        }
        if !response.status().is_success() {
            bail!("{registry} answered {} for {image}", response.status());
        }
        Ok(response)
    }

    /// Digest the tag points at right now.
    pub fn digest(&mut self) -> Result<String> {
        let path = format!("manifests/{}", self.reference.tag);
        let response = self.send("HEAD", &path, MANIFEST_TYPES, false)?;
        response
            .headers()
            .get("docker-content-digest")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
            .ok_or_else(|| anyhow!("{} did not report a digest for {}", self.reference.registry, self.image))
    }

    /// The manifest (or index) the tag, or a digest, names: its media type and bytes.
    pub fn manifest(&mut self, reference: Option<&str>) -> Result<(String, Vec<u8>)> {
        let path = format!("manifests/{}", reference.unwrap_or(&self.reference.tag));
        let mut response = self.send("GET", &path, MANIFEST_TYPES, false)?;
        let media_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(|t| t.split(';').next().unwrap_or(t).trim().to_string())
            .unwrap_or_default();
        let body = response.body_mut().with_config().limit(MANIFEST_LIMIT).read_to_vec()?;
        Ok((media_type, body))
    }

    /// A blob, read as it arrives.
    pub fn blob(&mut self, digest: &str) -> Result<impl Read + use<>> {
        let response = self.send("GET", &format!("blobs/{digest}"), "*/*", true)?;
        Ok(response.into_body().into_reader())
    }
}

/// Digest the tag of `image` points at in its registry right now.
pub fn digest(image: &str) -> Result<String> {
    Client::new(image)?.digest()
}

/// A digest shortened for display: `sha256:0f6658689635`.
pub fn short(digest: &str) -> &str {
    digest.get(..19).unwrap_or(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(image: &str) -> (String, String, String) {
        let r = Reference::parse(image).unwrap();
        (r.registry, r.repository, r.tag)
    }

    #[test]
    fn references_are_split_for_the_registry_api() {
        let hub = "https://registry-1.docker.io".to_string();
        assert_eq!(
            parts("docker.io/sbx/claude-image:latest"),
            (hub.clone(), "sbx/claude-image".into(), "latest".into())
        );
        assert_eq!(
            parts("docker/sandbox-templates:shell-docker-nightly"),
            (hub.clone(), "docker/sandbox-templates".into(), "shell-docker-nightly".into())
        );
        assert_eq!(parts("ubuntu"), (hub, "library/ubuntu".into(), "latest".into()));
        assert_eq!(
            parts("localhost:5000/team/agent"),
            ("https://localhost:5000".into(), "team/agent".into(), "latest".into())
        );
        assert_eq!(parts("ghcr.io/acme/agent:3"), ("https://ghcr.io".into(), "acme/agent".into(), "3".into()));
        assert!(Reference::parse("ghcr.io/acme/agent@sha256:abc").is_err());
        assert_eq!(Reference::parse("ubuntu").unwrap().name(), "docker.io/library/ubuntu:latest");
        assert_eq!(Reference::parse("ghcr.io/acme/agent:3").unwrap().name(), "ghcr.io/acme/agent:3");
    }

    /// Needs network access: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn docker_hub_reports_a_digest() {
        let digest = digest("docker.io/sbx/claude-image:latest").unwrap();
        assert!(digest.starts_with("sha256:") && digest.len() == 71, "{digest}");
    }

    #[test]
    fn bearer_challenges_are_parsed() {
        let challenge = r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:sbx/claude-image:pull""#;
        assert_eq!(challenge_param(challenge, "realm"), Some("https://auth.docker.io/token"));
        assert_eq!(challenge_param(challenge, "scope"), Some("repository:sbx/claude-image:pull"));
        assert_eq!(challenge_param("Basic realm=\"x\"", "realm"), None);
        assert_eq!(short("sha256:0f6658689635aaaaaaaaaaaaaaaa"), "sha256:0f6658689635");
    }
}
