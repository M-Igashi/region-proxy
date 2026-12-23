mod aws;
mod cli;
mod config;
mod proxy;
mod state;
mod store;

use anyhow::{anyhow, bail, Result};
use chrono::Utc;
use clap::{Parser, ValueEnum};
use cli::{Cli, Commands, ConfigAction, UnsetOption};
use config::{
    region_name, require_region, Preferences, DEFAULT_INSTANCE_TYPE, DEFAULT_PORT, REGIONS,
};
use state::ProxyState;
use std::net::TcpStream;
use tokio::signal::ctrl_c;
use tokio::task::JoinSet;
use tracing::{error, info, warn, Level};
use tracing_subscriber::{filter::Targets, fmt, prelude::*};

const ANY_IP: &str = "0.0.0.0/0";

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let level = if cli.verbose {
        Level::DEBUG
    } else {
        Level::INFO
    };
    // Dependencies such as the AWS SDK log credential details at INFO, so only warnings pass through
    tracing_subscriber::registry()
        .with(fmt::layer().with_target(false).without_time())
        .with(
            Targets::new()
                .with_target("region_proxy", level)
                .with_default(Level::WARN),
        )
        .init();

    match cli.command {
        Commands::Start {
            region,
            port,
            instance_type,
            no_system_proxy,
            allow_any_ip,
        } => cmd_start(region, port, instance_type, no_system_proxy, allow_any_ip).await,
        Commands::Reconnect => cmd_reconnect().await,
        Commands::Stop { force } => cmd_stop(force).await,
        Commands::Status => cmd_status(),
        Commands::ListRegions { detailed } => {
            cmd_list_regions(detailed);
            Ok(())
        }
        Commands::Cleanup { region } => cmd_cleanup(region.as_deref()).await,
        Commands::Config { action } => cmd_config(action),
    }
}

async fn cmd_start(
    region: Option<String>,
    port: Option<u16>,
    instance_type: Option<String>,
    no_system_proxy: bool,
    allow_any_ip: bool,
) -> Result<()> {
    let prefs = Preferences::load()?;

    let region = match (region, prefs.default_region) {
        (Some(r), _) => r,
        (None, Some(r)) => {
            info!("Using default region from config: {}", r);
            r
        }
        (None, None) => bail!(
            "No region specified. Use --region or set a default with:\n  region-proxy config set-region <REGION>\n\nUse 'region-proxy list-regions' to see available regions."
        ),
    };

    let port = port.or(prefs.default_port).unwrap_or(DEFAULT_PORT);
    let instance_type = instance_type
        .or(prefs.default_instance_type)
        .unwrap_or_else(|| DEFAULT_INSTANCE_TYPE.to_string());
    let enable_system_proxy = !no_system_proxy && !prefs.no_system_proxy.unwrap_or(false);

    if ProxyState::load()?.is_some() {
        bail!(
            "A proxy is already running. Use 'region-proxy stop' first, or 'region-proxy reconnect' if the tunnel dropped."
        );
    }

    let region_info = require_region(&region)?;
    if TcpStream::connect(("127.0.0.1", port)).is_ok() {
        bail!("Local port {} is already in use", port);
    }
    if enable_system_proxy {
        proxy::ensure_no_other_socks_proxy(port)?;
    }

    info!("🚀 Starting proxy in {} ({})", region_info.name, region);
    info!("   Instance type: {}", instance_type);
    info!("   Local port: {}", port);

    let ec2 = aws::Ec2Manager::new(&aws::load_config(&region).await, &region);
    let mut state = ProxyState {
        region,
        local_port: port,
        started_at: Utc::now(),
        ..Default::default()
    };

    let result = tokio::select! {
        r = provision(&ec2, &mut state, &instance_type, enable_system_proxy, allow_any_ip) => r,
        _ = ctrl_c() => Err(anyhow!(
            "Interrupted. If an instance was being launched, run 'region-proxy cleanup --region {}'",
            state.region
        )),
    };
    if let Err(e) = result {
        error!("Failed to establish proxy: {:#}", e);
        warn!("Cleaning up resources...");
        tokio::select! {
            r = release_resources(&ec2, &state, true) => if r? > 0 {
                warn!("{}", leftover_hint(&state.region));
            },
            _ = ctrl_c() => bail!(
                "Cleanup interrupted. Run 'region-proxy stop --force' and then 'region-proxy cleanup' to finish it."
            ),
        }
        return Err(e);
    }

    println!();
    println!("✅ Proxy is ready!");
    println!();
    println!("   Region:    {} ({})", region_info.name, state.region);
    println!("   Public IP: {}", state.public_ip);
    println!("   SOCKS:     localhost:{}", port);
    println!(
        "   Limit:     the instance terminates after {} hours",
        aws::ec2::MAX_LIFETIME_HOURS
    );
    println!();
    println!("   To stop:   region-proxy stop");
    println!();

    Ok(())
}

/// Create the AWS resources and bring up the tunnel, recording each resource in `state`
/// as soon as it exists so that a failure at any step can be cleaned up
async fn provision(
    ec2: &aws::Ec2Manager,
    state: &mut ProxyState,
    instance_type: &str,
    enable_system_proxy: bool,
    allow_any_ip: bool,
) -> Result<()> {
    info!("🔒 Creating security group...");
    state.security_group_id = ec2.create_security_group().await?;
    state.save()?;
    let cidr = if allow_any_ip {
        ANY_IP.to_string()
    } else {
        match aws::public_ip().await {
            Ok(ip) => format!("{}/32", ip),
            Err(e) => {
                warn!(
                    "Could not look up your public IP address, allowing SSH from any address: {:#}",
                    e
                );
                ANY_IP.to_string()
            }
        }
    };
    ec2.allow_ssh(&state.security_group_id, &cidr).await?;

    info!("🔑 Creating key pair...");
    let (key_name, private_key) = ec2.create_key_pair().await?;
    state.key_pair_name = key_name;
    state.save()?;
    let key_path = store::write_private_key(&state.key_pair_name, &private_key)?;

    info!("🖥️  Launching EC2 instance...");
    state.instance_id = ec2
        .launch_instance(
            instance_type,
            &state.security_group_id,
            &state.key_pair_name,
        )
        .await?;
    state.save()?;

    info!("⏳ Waiting for instance to be ready...");
    state.public_ip = ec2.wait_for_instance(&state.instance_id).await?;
    state.save()?;

    info!("🔗 Starting SSH tunnel...");
    proxy::start_ssh_tunnel(&state.public_ip, &key_path, state.local_port).await?;

    if enable_system_proxy {
        info!("🌐 Configuring system proxy...");
        state.system_proxy_service = Some(proxy::enable_socks_proxy(state.local_port)?);
        state.save()?;
    }

    Ok(())
}

/// Tear down everything recorded in `state`. With `force`, failures are logged and skipped.
/// Returns the number of skipped failures.
async fn release_resources(ec2: &aws::Ec2Manager, state: &ProxyState, force: bool) -> Result<u32> {
    let mut failures = 0;
    let mut tolerate = |result: Result<()>| match result {
        Err(e) if force => {
            warn!("{:#}", e);
            failures += 1;
            Ok(())
        }
        other => other,
    };

    if let Some(service) = &state.system_proxy_service {
        info!("🌐 Disabling system proxy...");
        tolerate(proxy::disable_socks_proxy(service))?;
    }

    info!("🔗 Stopping SSH tunnel...");
    tolerate(proxy::stop_ssh_tunnel(state.local_port))?;

    if !state.instance_id.is_empty() {
        info!("🖥️  Terminating EC2 instance...");
        tolerate(
            ec2.terminate_instances(std::slice::from_ref(&state.instance_id))
                .await,
        )?;
    }

    if !state.key_pair_name.is_empty() {
        info!("🔑 Deleting key pair...");
        tolerate(ec2.delete_key_pair(&state.key_pair_name).await)?;
        let key_path = store::key_path(&state.key_pair_name)?;
        tolerate(store::remove_file_if_exists(&key_path).map(drop))?;
    }

    if !state.security_group_id.is_empty() {
        info!("🔒 Deleting security group...");
        tolerate(ec2.delete_security_group(&state.security_group_id).await)?;
    }

    ProxyState::delete()?;
    Ok(failures)
}

fn leftover_hint(region: &str) -> String {
    format!(
        "Some steps failed. Run 'region-proxy cleanup --region {}' to remove leftover AWS resources.",
        region
    )
}

async fn cmd_stop(force: bool) -> Result<()> {
    let Some(state) = ProxyState::load()? else {
        if force {
            warn!("No active proxy found, but --force was specified. Skipping.");
            return Ok(());
        }
        bail!("No active proxy found. Nothing to stop.");
    };

    info!("🛑 Stopping proxy...");
    let ec2 = aws::Ec2Manager::new(&aws::load_config(&state.region).await, &state.region);
    if release_resources(&ec2, &state, force).await? > 0 {
        bail!("{}", leftover_hint(&state.region));
    }

    println!();
    println!("✅ Proxy stopped and cleaned up!");
    println!();

    Ok(())
}

async fn cmd_reconnect() -> Result<()> {
    let Some(mut state) = ProxyState::load()? else {
        bail!("No active proxy found. Use 'region-proxy start' first.");
    };
    if state.instance_id.is_empty() {
        bail!("The proxy was never fully started. Use 'region-proxy stop --force' first.");
    }

    info!("🔗 Stopping the old SSH tunnel...");
    proxy::stop_ssh_tunnel(state.local_port)?;

    info!("🖥️  Checking EC2 instance...");
    let ec2 = aws::Ec2Manager::new(&aws::load_config(&state.region).await, &state.region);
    state.public_ip = ec2
        .wait_for_instance(&state.instance_id)
        .await
        .map_err(|e| {
            e.context("Could not confirm that the instance is running. If it was terminated, use 'region-proxy stop' and then 'region-proxy start'.")
        })?;
    state.save()?;

    // The previous address stays allowed: removing it would need another IAM permission
    match aws::public_ip().await {
        Ok(ip) => {
            ec2.allow_ssh(&state.security_group_id, &format!("{}/32", ip))
                .await?
        }
        Err(e) => warn!(
            "Could not look up your public IP address, keeping the SSH rules: {:#}",
            e
        ),
    }

    info!("🔗 Starting SSH tunnel...");
    let key_path = store::key_path(&state.key_pair_name)?;
    proxy::start_ssh_tunnel(&state.public_ip, &key_path, state.local_port).await?;

    // The active network service may have changed, for example from Wi-Fi to Ethernet
    if let Some(old_service) = state.system_proxy_service.take() {
        info!("🌐 Configuring system proxy...");
        let service = proxy::enable_socks_proxy(state.local_port)?;
        state.system_proxy_service = Some(service.clone());
        state.save()?;
        if service != old_service {
            if let Err(e) = proxy::disable_socks_proxy(&old_service) {
                warn!("{:#}", e);
            }
        }
    }

    println!();
    println!("✅ Proxy reconnected!");
    println!();

    Ok(())
}

fn cmd_status() -> Result<()> {
    let Some(state) = ProxyState::load()? else {
        println!("No active proxy.");
        return Ok(());
    };

    let duration = Utc::now().signed_duration_since(state.started_at);
    let ssh_running = proxy::find_ssh_pid(state.local_port)?.is_some();
    let proxy_enabled = state
        .system_proxy_service
        .as_deref()
        .is_some_and(|s| proxy::is_socks_proxy_enabled(s).unwrap_or(false));

    println!();
    println!("📊 Proxy Status");
    println!();
    println!(
        "   Region:      {} ({})",
        region_name(&state.region),
        state.region
    );
    println!("   Instance:    {}", state.instance_id);
    println!("   Public IP:   {}", state.public_ip);
    println!("   SOCKS:       localhost:{}", state.local_port);
    println!(
        "   SSH tunnel:  {}",
        if ssh_running {
            "✅ Running"
        } else {
            "❌ Not running"
        }
    );
    println!(
        "   System proxy: {}",
        if proxy_enabled {
            "✅ Enabled"
        } else {
            "❌ Disabled"
        }
    );
    println!(
        "   Running for: {}h {}m",
        duration.num_hours(),
        duration.num_minutes() % 60
    );
    if !ssh_running {
        println!();
        println!("   To restore the tunnel: region-proxy reconnect");
    }
    println!();

    Ok(())
}

fn cmd_list_regions(detailed: bool) {
    println!();
    println!("Available AWS Regions:");
    println!();

    if detailed {
        println!("{:<20} Name", "Code");
        println!("{}", "-".repeat(40));
        for region in REGIONS {
            println!("{:<20} {}", region.code, region.name);
        }
    } else {
        for region in REGIONS {
            println!("  {} ({})", region.code, region.name);
        }
    }
    println!();
}

async fn cmd_cleanup(region: Option<&str>) -> Result<()> {
    if ProxyState::load()?.is_some() {
        bail!("A proxy is running. Use 'region-proxy stop' first.");
    }

    let regions: Vec<&'static str> = match region {
        Some(r) => vec![require_region(r)?.code],
        None => REGIONS.iter().map(|r| r.code).collect(),
    };

    let config = aws::load_config(regions[0]).await;
    let mut set = JoinSet::new();
    for region_code in regions {
        let ec2 = aws::Ec2Manager::new(&config, region_code);
        set.spawn(async move { (region_code, cleanup_region(ec2, region_code).await) });
    }

    let mut total_cleaned = 0u32;
    let mut failures = 0u32;
    while let Some(res) = set.join_next().await {
        match res {
            Ok((_, Ok((cleaned, failed)))) => {
                total_cleaned += cleaned;
                failures += failed;
            }
            Ok((region_code, Err(e))) => {
                warn!("Failed to clean up {}: {:#}", region_code, e);
                failures += 1;
            }
            Err(e) => {
                warn!("Task join error: {}", e);
                failures += 1;
            }
        }
    }

    if total_cleaned > 0 {
        println!();
        println!("Cleaned up {} resource(s).", total_cleaned);
    }
    if failures > 0 {
        bail!(
            "Cleanup incomplete: {} operation(s) failed. AWS resources may still be running.",
            failures
        );
    }
    if total_cleaned == 0 {
        println!("No orphaned resources found.");
    }

    Ok(())
}

/// Returns the number of deleted resources and the number of failed deletions
async fn cleanup_region(ec2: aws::Ec2Manager, region_code: &'static str) -> Result<(u32, u32)> {
    info!("Checking region: {}", region_code);
    let orphaned = ec2.find_orphaned_resources().await?;
    if orphaned.is_empty() {
        return Ok((0, 0));
    }

    println!("Found orphaned resources in {}:", region_code);
    let mut cleaned = 0u32;
    let mut failed = 0u32;

    if !orphaned.instance_ids.is_empty() {
        println!(
            "  Terminating instance(s): {}",
            orphaned.instance_ids.join(", ")
        );
        match ec2.terminate_instances(&orphaned.instance_ids).await {
            Ok(()) => cleaned += orphaned.instance_ids.len() as u32,
            Err(e) => {
                warn!("Failed to terminate instances in {}: {:#}", region_code, e);
                failed += 1;
            }
        }
    }

    for name in &orphaned.key_pair_names {
        println!("  Deleting key pair: {}", name);
        match ec2.delete_key_pair(name).await {
            Ok(()) => cleaned += 1,
            Err(e) => {
                warn!("Failed to delete key pair {}: {:#}", name, e);
                failed += 1;
            }
        }
    }

    for id in &orphaned.security_group_ids {
        println!("  Deleting security group: {}", id);
        match ec2.delete_security_group(id).await {
            Ok(()) => cleaned += 1,
            Err(e) => {
                warn!("Failed to delete security group {}: {:#}", id, e);
                failed += 1;
            }
        }
    }

    Ok((cleaned, failed))
}

fn cmd_config(action: ConfigAction) -> Result<()> {
    match action {
        ConfigAction::Show => {
            let prefs = Preferences::load()?;
            println!();
            println!("⚙️  Configuration");
            println!();

            if prefs.is_empty() {
                println!("   No configuration set.");
                println!();
                println!("   Set defaults with:");
                println!("     region-proxy config set-region <REGION>");
                println!("     region-proxy config set-port <PORT>");
            } else {
                if let Some(region) = &prefs.default_region {
                    println!(
                        "   Default region:        {} ({})",
                        region,
                        region_name(region)
                    );
                }
                if let Some(port) = prefs.default_port {
                    println!("   Default port:          {}", port);
                }
                if let Some(instance_type) = &prefs.default_instance_type {
                    println!("   Default instance type: {}", instance_type);
                }
                if let Some(no_system_proxy) = prefs.no_system_proxy {
                    println!("   Skip system proxy:     {}", no_system_proxy);
                }
            }

            println!();
            println!(
                "   Config file: {}",
                Preferences::config_file_path()?.display()
            );
            println!();
        }

        ConfigAction::SetRegion { region } => {
            let name = require_region(&region)?.name;
            Preferences::update(|p| p.default_region = Some(region.clone()))?;
            println!("✅ Default region set to: {} ({})", region, name);
        }

        ConfigAction::SetPort { port } => {
            Preferences::update(|p| p.default_port = Some(port))?;
            println!("✅ Default port set to: {}", port);
        }

        ConfigAction::SetInstanceType { instance_type } => {
            Preferences::update(|p| p.default_instance_type = Some(instance_type.clone()))?;
            println!("✅ Default instance type set to: {}", instance_type);
        }

        ConfigAction::SetNoSystemProxy { value } => {
            Preferences::update(|p| p.no_system_proxy = Some(value))?;
            if value {
                println!("✅ System proxy configuration will be skipped by default");
            } else {
                println!("✅ System proxy will be configured by default");
            }
        }

        ConfigAction::Unset { option } => {
            Preferences::update(|p| match option {
                UnsetOption::Region => p.default_region = None,
                UnsetOption::Port => p.default_port = None,
                UnsetOption::InstanceType => p.default_instance_type = None,
                UnsetOption::NoSystemProxy => p.no_system_proxy = None,
            })?;
            let name = option.to_possible_value().map(|v| v.get_name().to_string());
            println!("✅ Cleared '{}'", name.unwrap_or_default());
        }

        ConfigAction::Reset => {
            if Preferences::delete()? {
                println!("✅ Configuration reset to defaults");
            } else {
                println!("No configuration file to reset.");
            }
        }
    }

    Ok(())
}
