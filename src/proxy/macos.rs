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

/// Parse `networksetup -listnetworkserviceorder` into (service, device) pairs, skipping
/// disabled services
fn parse_service_order(output: &str) -> Vec<(&str, &str)> {
    let lines: Vec<&str> = output.lines().collect();
    lines
        .windows(2)
        .filter(|pair| !pair[0].starts_with("(*)") && pair[1].starts_with("(Hardware Port:"))
        .filter_map(|pair| {
            let (_, service) = pair[0].split_once(") ")?;
            let (_, device) = pair[1].strip_suffix(')')?.rsplit_once("Device: ")?;
            Some((service, device))
        })
        .collect()
}

fn default_route_device() -> Option<String> {
    let output = Command::new("route")
        .args(["-n", "get", "default"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.trim().strip_prefix("interface: ").map(str::to_string))
}

fn has_ip_address(service: &str) -> bool {
    networksetup(&["-getinfo", service]).is_ok_and(|info| {
        info.lines()
            .any(|line| line.starts_with("IP address:") && !line.ends_with("none"))
    })
}

/// macOS uses the proxy settings of the primary service, which owns the default route.
/// A VPN device has no entry in the service list, so fall back to the service order.
fn active_network_service() -> Result<String> {
    let output = networksetup(&["-listnetworkserviceorder"])?;
    let services = parse_service_order(&output);
    let default_device = default_route_device();

    let active = services
        .iter()
        .find(|(_, device)| Some(*device) == default_device.as_deref())
        .or_else(|| services.iter().find(|(service, _)| has_ip_address(service)));

    if let Some((service, device)) = active {
        debug!("Found active network service: {} ({})", service, device);
        return Ok(service.to_string());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_service_order() {
        let output = "An asterisk (*) denotes that a network service is disabled.
(1) USB 10/100/1G/2.5G LAN
(Hardware Port: USB 10/100/1G/2.5G LAN, Device: en10)

(*) Thunderbolt Bridge
(Hardware Port: Thunderbolt Bridge, Device: bridge0)

(2) Wi-Fi (home)
(Hardware Port: Wi-Fi, Device: en0)
";
        assert_eq!(
            parse_service_order(output),
            [("USB 10/100/1G/2.5G LAN", "en10"), ("Wi-Fi (home)", "en0")]
        );
    }
}
