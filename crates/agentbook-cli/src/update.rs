//! Self-update: fetches the latest release from downloads.ardabot.ai and installs binaries in-place.

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const DOWNLOAD_BASE: &str = "https://downloads.ardabot.ai/agentbook";

/// Binaries bundled in each release tarball.
const BUNDLED_BINS: &[&str] = &[
    "agentbook",
    "agentbook-tui",
    "agentbook-node",
    "agentbook-agent",
];

/// Detect the target triple for the current platform.
fn current_target() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("macos", "x86_64") => Ok("x86_64-apple-darwin"),
        ("linux", "aarch64") => Ok("aarch64-unknown-linux-gnu"),
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-gnu"),
        (os, arch) => bail!("unsupported platform: {os}/{arch}"),
    }
}

/// One `sha256sum` line: lowercase hex digest and filename.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChecksumEntry {
    hash: String,
    name: String,
}

/// Major.minor.patch, used to pick the newest versioned archive in checksums.txt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
}

/// Run `agentbook update [--yes]`.
pub async fn cmd_update(yes: bool) -> Result<()> {
    let current_version = env!("CARGO_PKG_VERSION");
    let target = current_target()?;

    println!("Current version : v{current_version}");
    println!("Platform        : {target}");
    println!("Checking {DOWNLOAD_BASE}…");

    let client = reqwest::Client::builder()
        .user_agent(format!("agentbook/{current_version}"))
        .build()?;

    let checksums_url = format!("{DOWNLOAD_BASE}/checksums.txt");
    let checksums_text = client
        .get(&checksums_url)
        .send()
        .await
        .context("failed to reach downloads.ardabot.ai")?
        .error_for_status()
        .context("failed to download checksums.txt")?
        .text()
        .await
        .context("failed to read checksums.txt")?;

    let entries = parse_checksums(&checksums_text)?;
    let latest_version = latest_version_from_checksums(&entries)?;
    let tag = format!("v{latest_version}");

    println!("Latest version  : {tag}");

    if latest_version == current_version {
        println!("Already up to date.");
        return Ok(());
    }

    let asset_name = format!("agentbook-{tag}-{target}.tar.gz");
    let expected_hash = hash_for(&entries, &asset_name)
        .with_context(|| format!("no checksum found for {asset_name}"))?;
    let asset_url = format!("{DOWNLOAD_BASE}/{asset_name}");

    if !yes {
        eprint!("Update to {tag}? [y/N] ");
        let mut input = String::new();
        std::io::stdin()
            .read_line(&mut input)
            .context("failed to read input")?;
        if !matches!(input.trim().to_lowercase().as_str(), "y" | "yes") {
            println!("Cancelled.");
            return Ok(());
        }
    }

    // Determine install directory from the location of the running binary.
    let exe_path = std::env::current_exe().context("failed to determine current exe path")?;
    let install_dir = exe_path
        .parent()
        .context("could not determine install directory")?
        .to_path_buf();

    println!("Downloading {asset_name}…");
    let tarball = download(&client, &asset_url).await?;
    if let Err(e) = verify_sha256(&tarball, &expected_hash) {
        let _ = std::fs::remove_file(&tarball);
        return Err(e);
    }

    println!("Installing to {}…", install_dir.display());
    let result = extract_and_install(&tarball, &install_dir);
    let _ = std::fs::remove_file(&tarball); // clean up temp tarball regardless
    result?;

    println!("Done! agentbook updated to {tag}.");

    // Check if the node daemon is running; if so, offer to restart it.
    let socket_path = agentbook::client::default_socket_path();
    let node_running = agentbook::client::NodeClient::connect(&socket_path)
        .await
        .is_ok();

    if node_running {
        // Determine whether auth can be handled non-interactively (via 1Password).
        let state_dir =
            agentbook_mesh::state_dir::default_state_dir().unwrap_or_else(|_| PathBuf::from("."));
        let op_title = agentbook_wallet::onepassword::item_title_from_state_dir(&state_dir);
        let can_auto_restart = agentbook_wallet::onepassword::has_op_cli()
            && op_title
                .as_ref()
                .map(|t| agentbook_wallet::onepassword::has_agentbook_item(t))
                .unwrap_or(false);

        let stop = if yes {
            true
        } else {
            eprint!("Node daemon is running with the old binary. Stop it now? [Y/n] ");
            let mut input = String::new();
            std::io::stdin()
                .read_line(&mut input)
                .context("failed to read input")?;
            !matches!(input.trim().to_lowercase().as_str(), "n" | "no")
        };

        if stop {
            println!("Stopping node daemon…");
            if let Ok(mut client) = agentbook::client::NodeClient::connect(&socket_path).await {
                let _ = client.request(agentbook::protocol::Request::Shutdown).await;
                tokio::time::sleep(std::time::Duration::from_millis(800)).await;
            }

            if can_auto_restart {
                println!("Restarting node daemon via 1Password…");
                let node_bin = install_dir.join("agentbook-node");
                let node_bin = if node_bin.exists() {
                    node_bin
                } else {
                    PathBuf::from("agentbook-node")
                };
                let mut child = std::process::Command::new(&node_bin)
                    .arg("--socket")
                    .arg(&socket_path)
                    .arg("--notify-ready")
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .with_context(|| format!("failed to spawn {}", node_bin.display()))?;

                let stdout = child.stdout.take().expect("piped stdout");
                use std::io::BufRead;
                let mut got_ready = false;
                for line in std::io::BufReader::new(stdout).lines() {
                    match line {
                        Ok(l) if l.trim() == "READY" => {
                            got_ready = true;
                            break;
                        }
                        Ok(_) => continue,
                        Err(_) => break,
                    }
                }
                if got_ready {
                    crate::wait_for_node_socket_ready(
                        &socket_path,
                        &mut child,
                        std::time::Duration::from_secs(10),
                    )
                    .await?;
                    println!("Node daemon restarted.");
                    std::mem::forget(child);
                } else {
                    println!("Node launched — run `agentbook up` if it doesn't respond.");
                }
            } else {
                // Node requires interactive TOTP auth — user must restart manually.
                println!(
                    "Node stopped. Restart it when ready (you'll be prompted for your authenticator code):"
                );
                println!("  agentbook up");
            }
        } else {
            println!("Node still running the old binary — restart it when ready:");
            println!("  agentbook down && agentbook up");
        }
    }

    Ok(())
}

/// Parse GNU `sha256sum` output (`<64-hex>  <filename>`).
fn parse_checksums(text: &str) -> Result<Vec<ChecksumEntry>> {
    let entries: Vec<ChecksumEntry> = text.lines().filter_map(parse_checksum_line).collect();
    if entries.is_empty() {
        bail!("checksums.txt contained no valid sha256sum entries");
    }
    Ok(entries)
}

fn parse_checksum_line(line: &str) -> Option<ChecksumEntry> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let mut parts = line.split_whitespace();
    let hash = parts.next()?;
    let mut name = parts.next()?;
    if let Some(stripped) = name.strip_prefix('*') {
        name = stripped;
    }
    if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(ChecksumEntry {
        hash: hash.to_ascii_lowercase(),
        name: name.to_string(),
    })
}

fn parse_version(s: &str) -> Option<Version> {
    let s = s.trim_start_matches('v');
    let mut parts = s.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Version {
        major,
        minor,
        patch,
    })
}

/// Extract `1.1.0` from `agentbook-v1.1.0-<target>.tar.gz`.
fn version_from_filename(name: &str) -> Option<String> {
    let rest = name.strip_prefix("agentbook-v")?;
    let version = rest.split('-').next()?;
    parse_version(version)?;
    Some(version.to_string())
}

fn latest_version_from_checksums(entries: &[ChecksumEntry]) -> Result<String> {
    let mut best: Option<(Version, String)> = None;
    for entry in entries {
        if let Some(vstr) = version_from_filename(&entry.name) {
            let version = parse_version(&vstr).expect("version_from_filename checked parse");
            match &best {
                None => best = Some((version, vstr)),
                Some((current, _)) if version > *current => best = Some((version, vstr)),
                _ => {}
            }
        }
    }
    best.map(|(_, s)| s)
        .context("no versioned archives found in checksums.txt")
}

fn hash_for(entries: &[ChecksumEntry], name: &str) -> Option<String> {
    entries
        .iter()
        .find(|e| e.name == name)
        .map(|e| e.hash.clone())
}

fn verify_sha256(path: &Path, expected: &str) -> Result<()> {
    let mut hasher = Sha256::new();
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("failed to open {} for checksum", path.display()))?;
    std::io::copy(&mut file, &mut hasher).context("failed to read download for checksum")?;
    let actual = format!("{:x}", hasher.finalize());
    if actual != expected {
        bail!(
            "checksum mismatch for {}: expected {expected}, got {actual}",
            path.display()
        );
    }
    Ok(())
}

/// Download a URL into a temp file, returning the temp file path.
async fn download(client: &reqwest::Client, url: &str) -> Result<PathBuf> {
    use std::io::Write;

    // Use a named temp file so we can pass its path to `tar`.
    let mut tmp = tempfile::Builder::new()
        .suffix(".tar.gz")
        .tempfile()
        .context("failed to create temp file")?;

    let mut resp = client
        .get(url)
        .send()
        .await
        .context("download request failed")?
        .error_for_status()
        .context("download returned error status")?;

    let total = resp.content_length();
    let mut downloaded: u64 = 0;

    while let Some(chunk) = resp.chunk().await.context("error reading download chunk")? {
        tmp.write_all(&chunk).context("failed to write chunk")?;
        downloaded += chunk.len() as u64;
        if let Some(t) = total {
            let pct = downloaded * 100 / t;
            eprint!("\r  {downloaded}/{t} bytes ({pct}%)   ");
        }
    }
    tmp.flush().context("failed to flush temp file")?;
    eprintln!(); // newline after progress

    // Persist the temp file so it survives this function's scope.
    let (_, path) = tmp.keep().context("failed to persist temp file")?;
    Ok(path)
}

/// Extract `BUNDLED_BINS` from `tarball` and atomically replace each in `install_dir`.
fn extract_and_install(tarball: &Path, install_dir: &Path) -> Result<()> {
    let tmp_dir = tempfile::tempdir().context("failed to create temp dir for extraction")?;

    // Shell out to `tar` — universally available on our target platforms.
    let status = std::process::Command::new("tar")
        .args(["xzf"])
        .arg(tarball)
        .arg("-C")
        .arg(tmp_dir.path())
        .status()
        .context("failed to run tar")?;

    if !status.success() {
        bail!("tar extraction failed with status {status}");
    }

    for bin in BUNDLED_BINS {
        let src = tmp_dir.path().join(bin);
        if !src.exists() {
            // Not all releases may bundle every binary; skip gracefully.
            continue;
        }

        let dest = install_dir.join(bin);
        // Write to a sibling temp file first, then atomically rename.
        let staging = install_dir.join(format!(".{bin}.new"));
        std::fs::copy(&src, &staging)
            .with_context(|| format!("failed to copy {bin} to staging"))?;

        // Preserve executable permission.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755))
                .with_context(|| format!("failed to chmod {bin}"))?;
        }

        std::fs::rename(&staging, &dest)
            .with_context(|| format!("failed to install {bin} to {}", dest.display()))?;

        println!("  ✓ {}", dest.display());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_CHECKSUMS: &str = "\
8661bbdc2d6e3b4867d875f370667d492a365fcd032cda66692089cbd69055b1  agentbook-aarch64-apple-darwin.tar.gz
bd84688b1ccdd2b11620b6ab7f17197df35e29dbe5c69bf2d338845233f73cc0  agentbook-aarch64-unknown-linux-gnu.tar.gz
8661bbdc2d6e3b4867d875f370667d492a365fcd032cda66692089cbd69055b1  agentbook-v1.1.0-aarch64-apple-darwin.tar.gz
bd84688b1ccdd2b11620b6ab7f17197df35e29dbe5c69bf2d338845233f73cc0  agentbook-v1.1.0-aarch64-unknown-linux-gnu.tar.gz
a577d2d0a451fb89a091ef173fd1b107db3bc6240895c86ac21c0018a62db17f  agentbook-v1.1.0-x86_64-apple-darwin.tar.gz
f33ef1270f2056013905586b299bfdf50cd4e47adafea553be5426f384790186  agentbook-v1.1.0-x86_64-unknown-linux-gnu.tar.gz
a577d2d0a451fb89a091ef173fd1b107db3bc6240895c86ac21c0018a62db17f  agentbook-x86_64-apple-darwin.tar.gz
f33ef1270f2056013905586b299bfdf50cd4e47adafea553be5426f384790186  agentbook-x86_64-unknown-linux-gnu.tar.gz
";

    #[test]
    fn current_target_returns_valid_triple_on_supported_platform() {
        // This test runs on the CI platform we actually build on.
        // If the platform is unsupported, current_target() returns Err.
        match current_target() {
            Ok(triple) => {
                // Must be one of the four supported triples.
                let valid = [
                    "aarch64-apple-darwin",
                    "x86_64-apple-darwin",
                    "aarch64-unknown-linux-gnu",
                    "x86_64-unknown-linux-gnu",
                ];
                assert!(
                    valid.contains(&triple),
                    "unexpected target triple: {triple}"
                );
                // Sanity-check it matches the current OS.
                let os = std::env::consts::OS;
                if os == "macos" {
                    assert!(triple.ends_with("apple-darwin"));
                } else if os == "linux" {
                    assert!(triple.ends_with("linux-gnu"));
                }
            }
            Err(e) => {
                // Unsupported platform — just verify the error message is informative.
                assert!(e.to_string().contains("unsupported platform"));
            }
        }
    }

    #[test]
    fn bundled_bins_non_empty() {
        assert!(!BUNDLED_BINS.is_empty());
        assert!(BUNDLED_BINS.contains(&"agentbook"));
        assert!(BUNDLED_BINS.contains(&"agentbook-node"));
    }

    #[test]
    fn parse_checksums_reads_sha256sum_format() {
        let entries = parse_checksums(SAMPLE_CHECKSUMS).unwrap();
        assert_eq!(entries.len(), 8);
        assert_eq!(
            hash_for(&entries, "agentbook-x86_64-unknown-linux-gnu.tar.gz").as_deref(),
            Some("f33ef1270f2056013905586b299bfdf50cd4e47adafea553be5426f384790186")
        );
        assert_eq!(
            hash_for(&entries, "agentbook-v1.1.0-x86_64-unknown-linux-gnu.tar.gz").as_deref(),
            Some("f33ef1270f2056013905586b299bfdf50cd4e47adafea553be5426f384790186")
        );
    }

    #[test]
    fn parse_checksums_skips_comments_and_blank_lines() {
        let text = "\
# comment

f33ef1270f2056013905586b299bfdf50cd4e47adafea553be5426f384790186  *agentbook-v1.2.0-x86_64-unknown-linux-gnu.tar.gz
not-a-hash  junk.tar.gz
";
        let entries = parse_checksums(text).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].name,
            "agentbook-v1.2.0-x86_64-unknown-linux-gnu.tar.gz"
        );
    }

    #[test]
    fn parse_checksums_rejects_empty() {
        assert!(parse_checksums("\n# nothing\n").is_err());
    }

    #[test]
    fn latest_version_from_live_checksums_is_1_1_0() {
        let entries = parse_checksums(SAMPLE_CHECKSUMS).unwrap();
        assert_eq!(latest_version_from_checksums(&entries).unwrap(), "1.1.0");
    }

    #[test]
    fn latest_version_picks_highest_semver() {
        let text = "\
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  agentbook-v1.0.7-x86_64-unknown-linux-gnu.tar.gz
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb  agentbook-v1.1.0-x86_64-unknown-linux-gnu.tar.gz
cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc  agentbook-v1.0.9-x86_64-unknown-linux-gnu.tar.gz
dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd  agentbook-x86_64-unknown-linux-gnu.tar.gz
";
        let entries = parse_checksums(text).unwrap();
        assert_eq!(latest_version_from_checksums(&entries).unwrap(), "1.1.0");
    }

    #[test]
    fn latest_version_errors_without_versioned_archives() {
        let text = "\
f33ef1270f2056013905586b299bfdf50cd4e47adafea553be5426f384790186  agentbook-x86_64-unknown-linux-gnu.tar.gz
";
        let entries = parse_checksums(text).unwrap();
        let err = latest_version_from_checksums(&entries).unwrap_err();
        assert!(err.to_string().contains("no versioned archives"));
    }

    #[test]
    fn version_from_filename_parses_versioned_archive_only() {
        assert_eq!(
            version_from_filename("agentbook-v1.1.0-x86_64-unknown-linux-gnu.tar.gz").as_deref(),
            Some("1.1.0")
        );
        assert_eq!(
            version_from_filename("agentbook-x86_64-unknown-linux-gnu.tar.gz"),
            None
        );
    }

    #[test]
    fn parse_version_orders_semver() {
        assert!(parse_version("1.1.0").unwrap() > parse_version("1.0.7").unwrap());
        assert!(parse_version("v1.2.0").unwrap() > parse_version("1.1.9").unwrap());
        assert_eq!(parse_version("1.1.0"), parse_version("v1.1.0"));
        assert_eq!(parse_version("1.1"), None);
        assert_eq!(parse_version("1.1.0.1"), None);
    }

    #[test]
    fn verify_sha256_accepts_matching_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blob");
        std::fs::write(&path, b"agentbook").unwrap();
        let expected = format!("{:x}", Sha256::digest(b"agentbook"));
        verify_sha256(&path, &expected).unwrap();
        let err = verify_sha256(&path, "00".repeat(32).as_str()).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"));
    }

    #[test]
    fn download_base_points_at_ardabot_cdn() {
        assert_eq!(DOWNLOAD_BASE, "https://downloads.ardabot.ai/agentbook");
        assert!(!DOWNLOAD_BASE.contains("github.com"));
    }
}
