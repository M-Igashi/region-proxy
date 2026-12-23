use anyhow::{bail, Context, Result};
use std::net::Ipv4Addr;
use tokio::process::Command;

const CHECK_IP_URL: &str = "https://checkip.amazonaws.com";

/// Look up the public IPv4 address that EC2 sees, ignoring curl's config file and proxy
/// variables because the SSH connection does not use them either
pub async fn public_ip() -> Result<Ipv4Addr> {
    let output = Command::new("curl")
        .args(["-q", "-4", "-fsS", "--noproxy", "*", "--max-time", "10"])
        .arg(CHECK_IP_URL)
        .kill_on_drop(true)
        .output()
        .await
        .context("Failed to run curl")?;

    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }

    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .with_context(|| format!("Unexpected response from {}", CHECK_IP_URL))
}
