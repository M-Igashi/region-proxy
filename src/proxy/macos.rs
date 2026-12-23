use anyhow::{bail, Context, Result};
use std::process::Command;
use tracing::{debug, warn};

fn networksetup(args: &[&str]) -> Result<String> {
    let output = Command::new("networksetup")
        .args(args)
        .output()
        .context("Failed to run networksetup")?;

    if !output.status.success() {
        bail!(
            "networksetup {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn active_network_service() -> Result<String> {
    let services = networksetup(&["-listallnetworkservices"])?;

    for service in [
        "Wi-Fi",
        "Ethernet",
        "USB 10/100/1000 LAN",
        "Thunderbolt Ethernet",
    ] {
        if !services.lines().any(|line| line == service) {
            continue;
        }
        let Ok(info) = networksetup(&["-getinfo", service]) else {
            continue;
        };
        let has_ip = info
            .lines()
            .any(|line| line.starts_with("IP address:") && !line.ends_with("none"));
        if has_ip {
            debug!("Found active network service: {}", service);
            return Ok(service.to_string());
        }
    }

    warn!("Could not detect active network service, falling back to Wi-Fi");
    Ok("Wi-Fi".to_string())
}

/// Parse `networksetup -getsocksfirewallproxy` into `server:port` if the proxy is enabled
fn parse_enabled_proxy(output: &str) -> Option<String> {
    let field = |name| output.lines().find_map(|line| line.strip_prefix(name));
    if field("Enabled: ")? != "Yes" {
        return None;
    }
    Some(format!("{}:{}", field("Server: ")?, field("Port: ")?))
}

/// Fail if the active network service uses a SOCKS proxy other than `localhost:port`,
/// because enabling ours would overwrite its settings. Returns the service name.
pub fn ensure_no_other_socks_proxy(port: u16) -> Result<String> {
    let service = active_network_service()?;
    let output = networksetup(&["-getsocksfirewallproxy", &service])?;

    match parse_enabled_proxy(&output) {
        Some(other) if other != format!("localhost:{}", port) => bail!(
            "{} already uses the SOCKS proxy {}. Turn it off in System Settings, or use 'region-proxy start --no-system-proxy' to keep it.",
            service,
            other
        ),
        _ => Ok(service),
    }
}

/// Enable the SOCKS proxy on the active network service and return its name
pub fn enable_socks_proxy(port: u16) -> Result<String> {
    let service = ensure_no_other_socks_proxy(port)?;
    debug!("Enabling SOCKS proxy on {} (localhost:{})", service, port);

    let port = port.to_string();
    networksetup(&["-setsocksfirewallproxy", &service, "localhost", &port])?;
    networksetup(&["-setsocksfirewallproxystate", &service, "on"])?;

    debug!("SOCKS proxy enabled");
    Ok(service)
}

pub fn disable_socks_proxy(service: &str) -> Result<()> {
    debug!("Disabling SOCKS proxy on {}", service);
    networksetup(&["-setsocksfirewallproxystate", service, "off"])?;
    debug!("SOCKS proxy disabled");
    Ok(())
}

pub fn is_socks_proxy_enabled(service: &str) -> Result<bool> {
    Ok(networksetup(&["-getsocksfirewallproxy", service])?.contains("Enabled: Yes"))
}
