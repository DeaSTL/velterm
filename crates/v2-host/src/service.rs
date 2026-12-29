//! User-level background service installer for `velterm-hostd`:
//! - macOS: `~/Library/LaunchAgents/com.velterm.hostd.plist` (`launchctl`)
//! - Linux: `~/.config/systemd/user/velterm-hostd.service` (`systemctl --user`)

use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct ServiceSpec {
    pub bin_path: PathBuf,
    pub listen: String,
    pub host_id: String,
    pub relay: Option<String>,
    pub relay_token: Option<String>,
    pub log_path: PathBuf,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn render_launchd_plist(spec: &ServiceSpec) -> String {
    let mut args = vec![
        spec.bin_path.to_string_lossy().into_owned(),
        "--listen".to_owned(),
        spec.listen.clone(),
        "--host-id".to_owned(),
        spec.host_id.clone(),
    ];
    if let Some(ref r) = spec.relay {
        args.push("--relay".to_owned());
        args.push(r.clone());
    }
    if let Some(ref tok) = spec.relay_token {
        args.push("--relay-token".to_owned());
        args.push(tok.clone());
    }
    let arg_xml: String = args
        .iter()
        .map(|a| format!("        <string>{}</string>\n", xml_escape(a)))
        .collect();
    let log = xml_escape(&spec.log_path.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.velterm.hostd</string>
    <key>ProgramArguments</key>
    <array>
{arg_xml}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#
    )
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn render_systemd_unit(spec: &ServiceSpec) -> String {
    let mut cmd = format!(
        "{} --listen {} --host-id {}",
        spec.bin_path.display(),
        spec.listen,
        spec.host_id
    );
    if let Some(ref r) = spec.relay {
        cmd.push_str(&format!(" --relay {r}"));
    }
    if let Some(ref tok) = spec.relay_token {
        cmd.push_str(&format!(" --relay-token {tok}"));
    }
    format!(
        "[Unit]\nDescription=Velterm v2 Standalone Host Daemon\nAfter=network-online.target\n\n[Service]\nExecStart={cmd}\nRestart=always\nRestartSec=3\n\n[Install]\nWantedBy=default.target\n"
    )
}

pub fn service_file_path() -> Result<PathBuf> {
    let home = dirs::home_dir().context("resolve home dir")?;
    #[cfg(target_os = "macos")]
    {
        Ok(home.join("Library/LaunchAgents/com.velterm.hostd.plist"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(home.join(".config/systemd/user/velterm-hostd.service"))
    }
}

pub fn install_service(spec: &ServiceSpec) -> Result<PathBuf> {
    let path = service_file_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Some(log_dir) = spec.log_path.parent() {
        fs::create_dir_all(log_dir)?;
    }

    #[cfg(target_os = "macos")]
    {
        fs::write(&path, render_launchd_plist(spec))?;
        let _ = Command::new("launchctl")
            .args(["unload", "-w"])
            .arg(&path)
            .status();
        let _ = Command::new("launchctl")
            .args(["load", "-w"])
            .arg(&path)
            .status();
    }
    #[cfg(not(target_os = "macos"))]
    {
        fs::write(&path, render_systemd_unit(spec))?;
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
        let _ = Command::new("systemctl")
            .args(["--user", "enable", "--now", "velterm-hostd.service"])
            .status();
    }
    Ok(path)
}

pub fn uninstall_service() -> Result<bool> {
    let path = service_file_path()?;
    if !path.is_file() {
        return Ok(false);
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("launchctl")
            .args(["unload", "-w"])
            .arg(&path)
            .status();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = Command::new("systemctl")
            .args(["--user", "disable", "--now", "velterm-hostd.service"])
            .status();
    }
    fs::remove_file(&path)?;
    Ok(true)
}

pub fn print_status(state_dir: &Path) -> Result<()> {
    let svc_path = service_file_path()?;
    let installed = svc_path.is_file();
    let id = velterm_p2p::tls::DeviceIdentity::load_or_generate(state_dir, "velterm-hostd")?;
    let ck = velterm_p2p::vault::load_or_generate_cluster_key(state_dir)?;
    let pinned = velterm_p2p::tls::PinnedClientStore::load_or_init(
        state_dir.join("allowed_clients.json"),
        &[],
    );
    let routes = velterm_p2p::lan::detect_local_routes(velterm_p2p::DEFAULT_HOST_PORT);
    println!("Velterm v2 Host Daemon Status");
    println!("  node_id:        {}", id.node_id.to_canonical());
    println!("  cluster_room:   {}", ck.room_id());
    println!("  pinned_clients: {}", pinned.len());
    println!(
        "  service_unit:   {} ({})",
        svc_path.display(),
        if installed { "installed" } else { "not installed" }
    );
    println!(
        "  local_routes:   {}",
        routes
            .iter()
            .map(|r| format!("{} [{}]", r.endpoint, r.kind.short_label()))
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_valid_launchd_plist_and_systemd_unit() {
        let spec = ServiceSpec {
            bin_path: PathBuf::from("/usr/local/bin/velterm-hostd"),
            listen: "0.0.0.0:7682".to_owned(),
            host_id: "mac-studio".to_owned(),
            relay: Some("wss://peer.example.com".to_owned()),
            relay_token: None,
            log_path: PathBuf::from("/tmp/hostd.log"),
        };
        let plist = render_launchd_plist(&spec);
        assert!(plist.contains("com.velterm.hostd"));
        assert!(plist.contains("wss://peer.example.com"));
        assert!(plist.contains("<key>KeepAlive</key>"));

        let unit = render_systemd_unit(&spec);
        assert!(unit.contains("ExecStart=/usr/local/bin/velterm-hostd --listen 0.0.0.0:7682 --host-id mac-studio --relay wss://peer.example.com"));
        assert!(unit.contains("Restart=always"));
    }
}
