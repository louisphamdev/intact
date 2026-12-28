use std::io::{self, BufRead, Read};
use std::path::PathBuf;
use std::sync::LazyLock;

use bytes::{Buf, Bytes};
use intact_core::net::{Answer, Call, STREAM};
use liblzma::read::XzDecoder;
use tokio::sync::mpsc;

use super::tar::Archive;

/// The Google OAuth client of the Antigravity app.
pub const CLIENT_ID: &str = "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";

/// Google's APT repository for the Antigravity app.
pub const REPOSITORY_URL: &str = "https://us-central1-apt.pkg.dev/projects/antigravity-auto-updater-dev";

const APP_SCRIPT: &str = "resources/app/out/main.js";
const MAX_SCRIPT: u64 = 64 << 20;
const MAX_PACKAGES: usize = 8 << 20;
const MAX_PACKAGE_SIZE: u64 = 1 << 30;

// The bundle holds a second Google client with its own GOCSPX- secret, so take only the literal that follows the
// Antigravity client id.
static SECRET_AFTER_ID: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    let pattern = format!("\"{}\",[A-Za-z_$][0-9A-Za-z_$]*=\"(GOCSPX-[A-Za-z0-9_-]{{20,}})\"", regex::escape(CLIENT_ID));
    regex::bytes::Regex::new(&pattern).expect("a valid expression")
});

/// The secret in the app's main script.
pub fn from_script(script: &[u8]) -> Option<String> {
    SECRET_AFTER_ID.captures(script).map(|c| String::from_utf8_lossy(&c[1]).into_owned())
}

/// The places where the app's main script is after a default install on this system.
pub fn installed_app_paths() -> Vec<PathBuf> {
    let env = |name: &str| PathBuf::from(std::env::var_os(name).unwrap_or_default());
    let dirs: [PathBuf; 3] = if cfg!(target_os = "macos") {
        let home = env("HOME");
        let app = "Applications/Antigravity.app/Contents/Resources";
        [PathBuf::from("/").join(app), home.join(app), PathBuf::new()]
    } else if cfg!(windows) {
        [
            env("LOCALAPPDATA").join("Programs").join("Antigravity").join("resources"),
            env("ProgramFiles").join("Antigravity").join("resources"),
            PathBuf::new(),
        ]
    } else {
        [
            "/usr/share/antigravity/resources".into(),
            "/opt/antigravity/resources".into(),
            env("HOME").join(".local/share/antigravity/resources"),
        ]
    };
    dirs.into_iter().filter(|d| !d.as_os_str().is_empty()).map(|d| d.join("app").join("out").join("main.js")).collect()
}

/// The secret from the first of paths that holds it.
pub fn from_installed_app(paths: &[PathBuf]) -> Option<String> {
    paths.iter().find_map(|path| {
        let mut script = Vec::new();
        // What was read before an error is still searched.
        let _ = std::fs::File::open(path).ok()?.take(MAX_SCRIPT).read_to_end(&mut script);
        from_script(&script)
    })
}

/// The chunks of a download, for the thread that unpacks them.
struct Download {
    chunks: mpsc::Receiver<io::Result<Bytes>>,
    now: Bytes,
}

impl Read for Download {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.now.is_empty() {
            match self.chunks.blocking_recv() {
                Some(chunk) => self.now = chunk?,
                None => return Ok(0),
            }
        }
        let n = out.len().min(self.now.len());
        self.now.copy_to_slice(&mut out[..n]);
        Ok(n)
    }
}

async fn get(url: &str) -> Result<Answer, String> {
    let answer = Call::get(url).bound(STREAM).send().await?;
    if answer.status != 200 {
        let reason = hyper::StatusCode::from_u16(answer.status).ok().and_then(|s| s.canonical_reason()).unwrap_or("");
        return Err(format!("GET {url}: {} {reason}", answer.status));
    }
    Ok(answer)
}

/// Downloads the newest app package from the APT repository at base and reads the secret from it as it streams.
/// Nothing is written to disk.
pub async fn from_repository(base: &str) -> Result<String, String> {
    let base = base.strip_suffix('/').unwrap_or(base);
    let mut index = get(&format!("{base}/dists/antigravity-debian/main/binary-amd64/Packages")).await?;
    let raw = index.read(MAX_PACKAGES).await.map_err(|e| format!("read the package index: {e}"))?;
    drop(index);
    let file = newest_package(&String::from_utf8_lossy(&raw));
    if file.is_empty() {
        return Err("the package index lists no antigravity package".to_owned());
    }
    let mut answer = get(&format!("{base}/{file}")).await?;
    let (send, chunks) = mpsc::channel(4);
    // Unpacking takes seconds of CPU: the server must go on meanwhile.
    let reader = tokio::task::spawn_blocking(move || from_deb(Download { chunks, now: Bytes::new() }));
    let mut left = MAX_PACKAGE_SIZE;
    while left > 0 {
        let chunk = match answer.chunk().await {
            Ok(Some(mut chunk)) => {
                chunk.truncate(usize::try_from(left).unwrap_or(usize::MAX).min(chunk.len()));
                left -= chunk.len() as u64;
                Ok(chunk)
            }
            Ok(None) => break,
            Err(err) => Err(io::Error::other(err)),
        };
        let failed = chunk.is_err();
        // The reader is gone once it has the secret.
        if send.send(chunk).await.is_err() || failed {
            break;
        }
    }
    drop(send);
    reader.await.map_err(|e| e.to_string())?
}

/// The Filename of the newest antigravity entry in an APT Packages index, or "".
pub fn newest_package(index: &str) -> String {
    let (mut best, mut best_version) = ("", "");
    for stanza in index.split("\n\n") {
        let (mut name, mut version, mut file) = ("", "", "");
        for line in stanza.split('\n') {
            let (key, value) = line.split_once(": ").unwrap_or((line, ""));
            match key {
                "Package" => name = value,
                "Version" => version = value,
                "Filename" => file = value,
                _ => {}
            }
        }
        if name == "antigravity" && !file.is_empty() && (best.is_empty() || newer(version, best_version)) {
            (best, best_version) = (file, version);
        }
    }
    best.to_owned()
}

/// Whether version a is newer than b, number by number.
pub fn newer(a: &str, b: &str) -> bool {
    let split = |s: &str| -> Vec<i64> {
        s.split(|c: char| !c.is_ascii_digit()).filter(|f| !f.is_empty()).map(|f| f.parse().unwrap_or(i64::MAX)).collect()
    };
    split(a) > split(b)
}

/// Reads the secret from a Debian package: the ar member data.tar.xz, then the app's main script inside it.
pub fn from_deb(package: impl Read) -> Result<String, String> {
    let mut package = io::BufReader::new(package);
    let mut magic = [0; 8];
    if package.read_exact(&mut magic).is_err() || &magic != b"!<arch>\n" {
        return Err("the download is not a Debian package".to_owned());
    }
    let mut header = [0; 60];
    loop {
        if package.read_exact(&mut header).is_err() {
            return Err("the package has no data.tar.xz".to_owned());
        }
        let field = |range: std::ops::Range<usize>| String::from_utf8_lossy(&header[range]).trim().to_owned();
        let name = field(0..16);
        let size = field(48..58).parse::<i64>().ok().and_then(|n| u64::try_from(n).ok());
        let Some(size) = size else { return Err("the package has a bad member header".to_owned()) };
        if name.strip_suffix('/').unwrap_or(&name) == "data.tar.xz" {
            return from_data_tar(package.take(size));
        }
        // Members are padded to an even length.
        let padded = size + size % 2;
        if io::copy(&mut (&mut package).take(padded), &mut io::sink()).ok() != Some(padded) {
            return Err("the package is truncated".to_owned());
        }
    }
}

fn from_data_tar(mut data: impl BufRead) -> Result<String, String> {
    const MAGIC: &[u8] = b"\xfd7zXZ\0";
    let mut header = [0; 12];
    if data.read_exact(&mut header).is_err() || !header.starts_with(MAGIC) {
        return Err("data.tar.xz: xz: invalid stream header".to_owned());
    }
    let mut archive = Archive(XzDecoder::new_multi_decoder(Read::chain(&header[..], data)));
    let missing = || format!("the package has no {APP_SCRIPT} with the Antigravity client");
    let wanted = format!("/{APP_SCRIPT}");
    loop {
        let Ok(Some(mut entry)) = archive.next() else { return Err(missing()) };
        if entry.name.ends_with(&wanted) {
            let mut script = Vec::new();
            archive.data(&mut entry, MAX_SCRIPT, &mut script).map_err(|e| format!("read {}: {e}", entry.name))?;
            if let Some(secret) = from_script(&script) {
                return Ok(secret);
            }
        }
        if archive.skip(entry).is_err() {
            return Err(missing());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::test_server::serve_bytes;

    const WANT: &str = "GOCSPX-right0000000000000000000000";
    const OTHER: &str = "GOCSPX-wrong0000000000000000000000";

    /// The app's bundle holds two Google clients; the secret is the literal right after the Antigravity client id.
    fn script() -> Vec<u8> {
        format!(
            "ee({{\"x/oauthClient.js\"(){{\"use strict\";kfe=\"{CLIENT_ID}\",_fe=\"{WANT}\",\
             z_e=\"884354919052-x.apps.googleusercontent.com\",H_e=\"{OTHER}\"}}}});"
        )
        .into_bytes()
    }

    fn tar_entry(out: &mut Vec<u8>, name: &str, kind: u8, body: &[u8]) {
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[124..135].copy_from_slice(format!("{:011o}", body.len()).as_bytes());
        header[156] = kind;
        out.extend_from_slice(&header);
        out.extend_from_slice(body);
        out.resize(out.len().next_multiple_of(512), 0);
    }

    /// A Debian package like the official one: an ar archive whose data.tar.xz holds the app.
    fn deb(main_js: &[u8]) -> Vec<u8> {
        let mut tar = Vec::new();
        tar_entry(&mut tar, "./usr/share/antigravity/resources/app/package.json", b'0', b"{}");
        let long = format!("./usr/share/{}/resources/app/out/main.js", "antigravity".repeat(12));
        tar_entry(&mut tar, "././@LongLink", b'L', long.as_bytes());
        tar_entry(&mut tar, &long[..100], b'0', main_js);
        tar.resize(tar.len() + 1024, 0);
        let mut xz = liblzma::write::XzEncoder::new(Vec::new(), 1);
        xz.write_all(&tar).unwrap();
        let data = xz.finish().unwrap();
        let mut ar = b"!<arch>\n".to_vec();
        for (name, body) in [("debian-binary", &b"2.0\n"[..]), ("control.tar.xz", b"odd"), ("data.tar.xz", &data)] {
            writeln!(ar, "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`", 0, 0, 0, "100644", body.len()).unwrap();
            ar.extend_from_slice(body);
            ar.resize(ar.len().next_multiple_of(2), b'\n');
        }
        ar
    }

    #[test]
    fn the_secret_of_the_antigravity_client_is_found() {
        assert_eq!(from_script(&script()).as_deref(), Some(WANT));
        assert_eq!(from_script(format!("a=\"884354919052-x.apps.googleusercontent.com\",b=\"{OTHER}\"").as_bytes()), None);
        assert_eq!(from_deb(&deb(&script())[..]).as_deref(), Ok(WANT));
        assert!(from_deb(&deb(b"no client here")[..]).unwrap_err().contains("has no resources/app/out/main.js"));
        assert_eq!(from_deb(&b"not an ar archive"[..]).unwrap_err(), "the download is not a Debian package");
        let cut = deb(&script());
        assert!(from_deb(&cut[..134]).unwrap_err().contains("truncated"));
        let data = cut.windows(6).position(|w| w == b"\xfd7zXZ\0").unwrap();
        assert_eq!(from_deb(&cut[..data + 9]).unwrap_err(), "data.tar.xz: xz: invalid stream header");
    }

    #[test]
    fn the_installed_app_that_exists_is_read() {
        let file = std::env::temp_dir().join(format!("intact-agsecret-{}", std::process::id()));
        std::fs::write(&file, script()).unwrap();
        assert_eq!(from_installed_app(&[file.join("missing.js"), file.clone()]).as_deref(), Some(WANT));
        assert_eq!(from_installed_app(&[file.join("missing.js")]), None);
        std::fs::remove_file(file).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_newest_package_of_the_repository_is_read() {
        let package = deb(&script());
        let server = serve_bytes(move |request| match request.path.as_str() {
            "/dists/antigravity-debian/main/binary-amd64/Packages" => (
                200,
                "Package: antigravity\nVersion: 1.9.0-1\nFilename: pool/old.deb\n\n\
                 Package: antigravity\nVersion: 1.23.2-1776332190\nFilename: pool/new.deb\n\n\
                 Package: antigravity\nVersion: 1.22.9-1\nFilename: pool/mid.deb\n"
                    .into(),
            ),
            "/pool/new.deb" => (200, package.clone()),
            _ => (404, Vec::new()),
        })
        .await;
        assert_eq!(from_repository(&format!("{}/", server.url)).await.as_deref(), Ok(WANT));
        assert_eq!(from_repository(&format!("{}/x", server.url)).await.unwrap_err().split(": ").nth(1), Some("404 Not Found"));
        assert!(newer("1.23.2-2", "1.23.2-1") && !newer("1.9.0-1", "1.23.2-1") && !newer("1.23.2-1", "1.23.2-1"));
    }
}
