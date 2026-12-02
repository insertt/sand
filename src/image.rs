//! Downloads nightly images itself instead of leaving the pull to `sbx create`,
//! which shows nothing of it: sand asks the registry for the image's layers,
//! streams them into an OCI archive while it counts and checks every byte, and
//! loads the archive into the sandbox runtime with `sbx template load`. The
//! sandbox is then created from the loaded image with `--pull never`.
//!
//! This is also what lets a newer nightly image download in the background
//! while the agent runs: switching to it then takes only a recreate.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::args;
use crate::paths::Dirs;
use crate::registry::Client;
use crate::sbx::Sbx;
use crate::state;

const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";

/// What sand loaded into the sandbox runtime, per image reference.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Loaded {
    #[serde(default)]
    images: BTreeMap<String, LoadedImage>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct LoadedImage {
    /// Digest of the tag in the registry (the index, for a multi-platform image).
    digest: String,
    loaded_at: u64,
}

fn loaded_file(dirs: &Dirs) -> PathBuf {
    dirs.data.join("images.json")
}

fn read_loaded(dirs: &Dirs) -> Loaded {
    fs::read_to_string(loaded_file(dirs)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// The build of `image` sand last loaded into the sandbox runtime.
pub fn loaded(dirs: &Dirs, image: &str) -> Option<String> {
    read_loaded(dirs).images.get(image).map(|i| i.digest.clone())
}

fn record(dirs: &Dirs, image: &str, digest: &str) -> Result<()> {
    let mut loaded = read_loaded(dirs);
    loaded.images.insert(image.to_string(), LoadedImage { digest: digest.to_string(), loaded_at: state::now() });
    let file = loaded_file(dirs);
    fs::create_dir_all(&dirs.data)?;
    let tmp = file.with_extension(format!("json.{}", std::process::id()));
    fs::write(&tmp, serde_json::to_vec_pretty(&loaded)?)?;
    fs::rename(&tmp, &file).with_context(|| format!("writing {}", file.display()))
}

/// The image's platform in the sandbox runtime: the host's.
fn architecture() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        "arm" => "arm",
        other => other,
    }
}

fn sha256(bytes: &[u8]) -> String {
    hex_digest(Sha256::digest(bytes).as_slice())
}

fn hex_digest(hash: &[u8]) -> String {
    let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

/// A blob the manifest names.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Blob {
    digest: String,
    size: u64,
}

impl Blob {
    fn of(value: &Value) -> Result<Self> {
        let digest = value["digest"].as_str().ok_or_else(|| anyhow!("a manifest entry has no digest"))?;
        let size = value["size"].as_u64().ok_or_else(|| anyhow!("{digest} has no size"))?;
        let hex = digest.strip_prefix("sha256:").ok_or_else(|| anyhow!("unsupported digest {digest}"))?;
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("malformed digest {digest}");
        }
        Ok(Self { digest: digest.to_string(), size })
    }

    fn path(&self) -> String {
        format!("blobs/sha256/{}", &self.digest["sha256:".len()..])
    }
}

/// The entry of an index for `architecture` on Linux.
fn pick_platform<'a>(index: &'a Value, architecture: &str) -> Option<&'a Value> {
    index["manifests"].as_array()?.iter().find(|m| {
        let platform = &m["platform"];
        platform["os"] == "linux" && platform["architecture"] == architecture
    })
}

/// An image manifest's config and layers.
fn blobs_of(manifest: &Value) -> Result<(Blob, Vec<Blob>)> {
    let config = Blob::of(&manifest["config"])?;
    let layers = manifest["layers"]
        .as_array()
        .ok_or_else(|| anyhow!("the manifest has no layers"))?
        .iter()
        .map(Blob::of)
        .collect::<Result<Vec<_>>>()?;
    Ok((config, layers))
}

/// A downloaded image, packed for `sbx template load`.
pub struct Archive {
    pub image: String,
    /// Digest of the tag in the registry when it was downloaded.
    pub digest: String,
    tar: PathBuf,
}

impl Drop for Archive {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.tar);
    }
}

/// How far a download is: bytes done and in all.
pub type Progress<'a> = &'a mut dyn FnMut(u64, u64);

/// Downloads `image` for this host's platform into an OCI archive under sand's
/// data directory, reporting progress as the layers arrive.
pub fn download(dirs: &Dirs, image: &str, progress: Progress) -> Result<Archive> {
    let mut client = Client::new(image)?;
    let (_, top) = client.manifest(None)?;
    let digest = sha256(&top);
    let parsed: Value = serde_json::from_slice(&top).context("parsing the image manifest")?;
    let (media_type, manifest_bytes) = if parsed["manifests"].is_array() {
        let entry = pick_platform(&parsed, architecture())
            .ok_or_else(|| anyhow!("{image} has no build for linux/{}", architecture()))?;
        let wanted = Blob::of(entry)?;
        let (media_type, bytes) = client.manifest(Some(&wanted.digest))?;
        if sha256(&bytes) != wanted.digest {
            bail!("the registry sent a manifest that does not match {}", wanted.digest);
        }
        let media_type = entry["mediaType"].as_str().map(str::to_string).unwrap_or(media_type);
        (media_type, bytes)
    } else {
        let media_type = parsed["mediaType"].as_str().map(str::to_string).unwrap_or_default();
        (media_type, top)
    };
    let manifest: Value = serde_json::from_slice(&manifest_bytes).context("parsing the image manifest")?;
    let (config, layers) = blobs_of(&manifest)?;
    let manifest_blob = Blob { digest: sha256(&manifest_bytes), size: manifest_bytes.len() as u64 };

    let dir = dirs.data.join("images");
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let tar = dir.join(format!("{}-{}.tar", state::sanitize_name(image), std::process::id()));
    let archive = Archive { image: image.to_string(), digest, tar };

    let name = client.name();
    let tag = name.rsplit_once(':').map(|(_, tag)| tag).unwrap_or("latest").to_string();
    let index = json!({
        "schemaVersion": 2,
        "mediaType": OCI_INDEX,
        "manifests": [{
            "mediaType": media_type,
            "digest": manifest_blob.digest,
            "size": manifest_blob.size,
            "annotations": { "io.containerd.image.name": name, "org.opencontainers.image.ref.name": tag },
        }],
    });
    let docker = json!([{
        "Config": config.path(),
        "RepoTags": [name],
        "Layers": layers.iter().map(Blob::path).collect::<Vec<_>>(),
    }]);

    let file = File::create(&archive.tar).with_context(|| format!("creating {}", archive.tar.display()))?;
    let mut out = Tar::new(BufWriter::new(file));
    out.file("oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#)?;
    out.file("index.json", &serde_json::to_vec(&index)?)?;
    out.file("manifest.json", &serde_json::to_vec(&docker)?)?;
    out.file(&manifest_blob.path(), &manifest_bytes)?;

    let total = config.size + layers.iter().map(|l| l.size).sum::<u64>();
    let mut done = 0u64;
    progress(done, total);
    let mut written = std::collections::HashSet::new();
    for blob in std::iter::once(&config).chain(&layers) {
        // A layer can appear twice in a manifest; the archive holds it once.
        if !written.insert(blob.digest.clone()) {
            done += blob.size;
            progress(done, total);
            continue;
        }
        let reader = client.blob(&blob.digest)?;
        out.blob(blob, reader, &mut |n| {
            done += n;
            progress(done, total);
        })?;
    }
    out.finish()?;
    Ok(archive)
}

/// Loads a downloaded image into the sandbox runtime, without a word on the
/// terminal, and remembers which build of the image it is.
pub fn load(sbx: &Sbx, dirs: &Dirs, archive: &Archive) -> Result<()> {
    let out = sbx.output(args!["template", "load", &archive.tar])?;
    if !out.status.success() {
        // All of it: the last line alone rarely says why.
        let said = [String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)].concat();
        let said = said.trim();
        bail!(
            "`sbx template load` failed ({}){}",
            out.status,
            if said.is_empty() { String::new() } else { format!(": {said}") }
        );
    }
    record(dirs, &archive.image, &archive.digest)
}

/// Writes a POSIX tar, one entry at a time.
struct Tar<W: Write> {
    out: W,
}

impl<W: Write> Tar<W> {
    fn new(out: W) -> Self {
        Self { out }
    }

    fn header(&mut self, path: &str, size: u64) -> Result<()> {
        self.out.write_all(&header(path, size)?)?;
        Ok(())
    }

    fn pad(&mut self, size: u64) -> io::Result<()> {
        let rest = (512 - size % 512) % 512;
        self.out.write_all(&vec![0u8; rest as usize])
    }

    fn file(&mut self, path: &str, bytes: &[u8]) -> Result<()> {
        self.header(path, bytes.len() as u64)?;
        self.out.write_all(bytes)?;
        self.pad(bytes.len() as u64)?;
        Ok(())
    }

    /// Streams a blob into the archive, checking its size and digest.
    fn blob(&mut self, blob: &Blob, mut reader: impl Read, read: &mut dyn FnMut(u64)) -> Result<()> {
        self.header(&blob.path(), blob.size)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut got = 0u64;
        loop {
            let n = reader.read(&mut buf).with_context(|| format!("downloading {}", blob.digest))?;
            if n == 0 {
                break;
            }
            got += n as u64;
            if got > blob.size {
                bail!("{} is bigger than the manifest says", blob.digest);
            }
            hasher.update(&buf[..n]);
            self.out.write_all(&buf[..n])?;
            read(n as u64);
        }
        if got != blob.size {
            bail!("{} ended after {got} of {} bytes", blob.digest, blob.size);
        }
        if hex_digest(hasher.finalize().as_slice()) != blob.digest {
            bail!("{} does not match its digest", blob.digest);
        }
        self.pad(blob.size)?;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.out.write_all(&[0u8; 1024])?;
        self.out.flush()?;
        Ok(())
    }
}

/// A ustar header for a regular file.
fn header(path: &str, size: u64) -> Result<[u8; 512]> {
    let mut h = [0u8; 512];
    if path.len() > 100 {
        bail!("{path} is too long for the archive");
    }
    // Eleven octal digits: up to 8 GiB.
    if size >= 1 << 33 {
        bail!("{path} is too big for the archive ({size} bytes)");
    }
    let field = |h: &mut [u8; 512], at: usize, text: &str| h[at..at + text.len()].copy_from_slice(text.as_bytes());
    field(&mut h, 0, path);
    field(&mut h, 100, "0000644\0");
    field(&mut h, 108, "0000000\0");
    field(&mut h, 116, "0000000\0");
    field(&mut h, 124, &format!("{size:011o}\0"));
    field(&mut h, 136, &format!("{:011o}\0", state::now()));
    h[156] = b'0';
    field(&mut h, 257, "ustar\0");
    field(&mut h, 263, "00");
    h[148..156].fill(b' ');
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    field(&mut h, 148, &format!("{sum:06o}\0 "));
    Ok(h)
}

/// Removes archives a download that was cut short left behind.
pub fn clean(dirs: &Dirs) {
    let dir = dirs.data.join("images");
    let Ok(entries) = fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let running = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.rsplit_once('-'))
            .and_then(|(_, pid)| pid.parse::<u32>().ok())
            .is_some_and(alive);
        if path.extension().is_some_and(|e| e == "tar") && !running {
            let _ = fs::remove_file(path);
        }
    }
}

/// Whether a process with this id runs (the download that writes an archive).
fn alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    #[cfg(unix)]
    {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
            || std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// `412 MB / 1.31 GB`.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["B", "kB", "MB", "GB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    match unit {
        0 => format!("{n} B"),
        _ if value >= 100.0 => format!("{value:.0} {}", UNITS[unit]),
        _ if value >= 10.0 => format!("{value:.1} {}", UNITS[unit]),
        _ => format!("{value:.2} {}", UNITS[unit]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_platform_is_picked_from_an_index() {
        let index = json!({ "manifests": [
            { "digest": "sha256:a", "platform": { "os": "linux", "architecture": "amd64" } },
            { "digest": "sha256:b", "platform": { "os": "linux", "architecture": "arm64", "variant": "v8" } },
            { "digest": "sha256:c", "platform": { "os": "unknown", "architecture": "unknown" } },
        ] });
        assert_eq!(pick_platform(&index, "arm64").unwrap()["digest"], "sha256:b");
        assert_eq!(pick_platform(&index, "amd64").unwrap()["digest"], "sha256:a");
        assert!(pick_platform(&index, "riscv64").is_none());
    }

    #[test]
    fn blobs_need_a_sha256_digest_and_a_size() {
        let hex = "a".repeat(64);
        let blob = Blob::of(&json!({ "digest": format!("sha256:{hex}"), "size": 3 })).unwrap();
        assert_eq!(blob.path(), format!("blobs/sha256/{hex}"));
        assert!(Blob::of(&json!({ "digest": "sha256:../../etc", "size": 3 })).is_err());
        assert!(Blob::of(&json!({ "digest": format!("sha512:{hex}"), "size": 3 })).is_err());
        assert!(Blob::of(&json!({ "digest": format!("sha256:{hex}") })).is_err());
    }

    #[test]
    fn sizes_read_like_a_download() {
        assert_eq!(bytes(512), "512 B");
        assert_eq!(bytes(1_500), "1.50 kB");
        assert_eq!(bytes(412_000_000), "412 MB");
        assert_eq!(bytes(1_310_000_000), "1.31 GB");
        assert_eq!(bytes(22_400_000), "22.4 MB");
    }

    /// The entries of a ustar archive, its headers' checksums checked.
    fn entries(tar: &[u8]) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        let mut at = 0;
        while at + 512 <= tar.len() && tar[at..at + 512].iter().any(|&b| b != 0) {
            let h = &tar[at..at + 512];
            let text = |range: std::ops::Range<usize>| {
                String::from_utf8_lossy(&h[range]).trim_end_matches(['\0', ' ']).to_string()
            };
            let sum: u32 =
                h.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { 32 } else { u32::from(b) }).sum();
            assert_eq!(u32::from_str_radix(&text(148..154), 8).unwrap(), sum, "checksum");
            assert_eq!(&h[257..263], b"ustar\0");
            let size = u64::from_str_radix(&text(124..135), 8).unwrap() as usize;
            out.push((text(0..100), tar[at + 512..at + 512 + size].to_vec()));
            at += 512 + size.div_ceil(512) * 512;
        }
        assert!(tar[at..].len() >= 1024 && tar[at..].iter().all(|&b| b == 0), "two empty blocks end it");
        out
    }

    /// A valid archive, with blobs checked as they stream in.
    #[test]
    fn blobs_stream_into_a_valid_archive() {
        let content = b"layer bytes".to_vec();
        let blob = Blob { digest: sha256(&content), size: content.len() as u64 };
        let mut buf = Vec::new();
        let mut tar = Tar::new(&mut buf);
        tar.file("index.json", b"{}").unwrap();
        let mut seen = 0;
        tar.blob(&blob, content.as_slice(), &mut |n| seen += n).unwrap();
        tar.finish().unwrap();
        assert_eq!(seen, content.len() as u64);
        assert_eq!(entries(&buf), vec![("index.json".to_string(), b"{}".to_vec()), (blob.path(), content.clone())]);

        let mut tar = Tar::new(Vec::new());
        let wrong = Blob { digest: sha256(b"other"), size: content.len() as u64 };
        assert!(tar.blob(&wrong, content.as_slice(), &mut |_| {}).unwrap_err().to_string().contains("digest"));
        let short = Blob { digest: blob.digest.clone(), size: 99 };
        assert!(tar.blob(&short, content.as_slice(), &mut |_| {}).is_err());
    }

    /// Needs network access: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn a_small_image_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let dirs = Dirs { home: root.join("home"), data: root.join("data"), config_file: root.join("c.toml") };
        let mut last = (0, 0);
        let archive = download(&dirs, "docker.io/library/busybox:latest", &mut |d, t| last = (d, t)).unwrap();
        assert!(last.1 > 0 && last.0 == last.1, "{last:?}");
        let listed = std::process::Command::new("tar").arg("-tf").arg(&archive.tar).output().unwrap();
        let listed = String::from_utf8_lossy(&listed.stdout);
        assert!(listed.contains("index.json") && listed.contains("manifest.json"), "{listed}");
        // An image store takes it as it takes `docker image save`'s.
        if std::process::Command::new("docker").arg("info").output().is_ok_and(|o| o.status.success()) {
            let loaded = std::process::Command::new("docker").arg("load").arg("-i").arg(&archive.tar).output().unwrap();
            let said = String::from_utf8_lossy(&loaded.stdout);
            assert!(loaded.status.success(), "{said}{}", String::from_utf8_lossy(&loaded.stderr));
            assert!(said.contains("busybox:latest"), "{said}");
        }
    }
}
