//! CLI commands for Computer Use diagnostics (`anda computer doctor|status|stop|sandbox`).

use anda_core::{BoxError, Json, ToolInput};
use clap::{Args, Subcommand};
use serde_json::json;

use crate::{
    daemon::Daemon, engine::computer::COMPUTER_API_NAME, gateway::Client as GatewayClient,
};

#[derive(Args)]
pub struct ComputerCommand {
    #[command(subcommand)]
    pub action: ComputerAction,
}

#[derive(Subcommand)]
pub enum ComputerAction {
    /// Diagnose OS permissions (Accessibility / Screen Recording / UIA / Portal), helper binary, and daemon connection.
    Doctor {
        /// Print diagnostic report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show live Computer Use readiness and active window leases from the daemon.
    Status {
        /// Print status as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Emergency-stop and revoke all active Computer Use leases on the running daemon.
    Stop,
    /// Inspect isolated sandbox backend readiness for unattended /goal and cron GUI tasks.
    Sandbox {
        #[arg(long)]
        json: bool,
    },
}

pub async fn run(
    daemon: &Daemon,
    client: Option<&GatewayClient>,
    cmd: ComputerCommand,
) -> Result<(), BoxError> {
    match cmd.action {
        ComputerAction::Doctor { json: as_json } => {
            let mut report = build_local_doctor(daemon);
            if let Some(client) = client
                && let Ok(live) = query_daemon_status(client, "doctor").await
            {
                report["daemon"] = live;
            }
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_doctor_human(&report);
            }
            Ok(())
        }
        ComputerAction::Status { json: as_json } => {
            let client = client.ok_or("anda daemon is not running; start it with `anda start`.")?;
            let out = query_daemon_status(client, "health").await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!(
                    "Computer Use status:\n{}",
                    serde_json::to_string_pretty(&out)?
                );
            }
            Ok(())
        }
        ComputerAction::Stop => {
            let client = client.ok_or("anda daemon is not running.")?;
            let out = query_daemon_status(client, "stop_all").await?;
            println!(
                "Revoked active Computer Use leases:\n{}",
                serde_json::to_string_pretty(&out)?
            );
            Ok(())
        }
        ComputerAction::Sandbox { json: as_json } => {
            let cfg = &daemon.cfg.computer_use.sandbox;
            let mut report = json!({
                "enabled": cfg.enabled,
                "backend": cfg.backend,
                "endpoint": cfg.endpoint,
                "allowUnattendedGoalAndCron": cfg.allow_unattended_goal_and_cron,
            });
            if let Some(client) = client
                && let Ok(live) = query_daemon_status(client, "doctor").await
            {
                report["live"] = live
                    .get("result")
                    .and_then(|d| d.get("sandbox"))
                    .cloned()
                    .unwrap_or(Json::Null);
            }
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("Computer Use Sandbox:");
                println!("  enabled: {}", cfg.enabled);
                println!("  backend: {:?}", cfg.backend);
                println!(
                    "  endpoint: {}",
                    cfg.endpoint.as_deref().unwrap_or("(unset)")
                );
                println!(
                    "  allow_unattended_goal_and_cron: {}",
                    cfg.allow_unattended_goal_and_cron
                );
            }
            Ok(())
        }
    }
}

async fn query_daemon_status(client: &GatewayClient, action: &str) -> Result<Json, BoxError> {
    let input = ToolInput::new(COMPUTER_API_NAME.to_string(), json!({ "action": action }));
    let output = client.tool_call::<Json, Json>(&input).await?;
    if let Some(message) = output
        .output
        .pointer("/error/message")
        .and_then(Json::as_str)
    {
        return Err(message.to_owned().into());
    }
    Ok(output.output)
}

fn build_local_doctor(daemon: &Daemon) -> Json {
    let cfg = &daemon.cfg.computer_use;
    let platform = std::env::consts::OS;
    let arch = std::env::consts::ARCH;

    let mut hints: Vec<String> = Vec::new();
    if !cfg.enabled {
        hints.push(
            "Set `computer_use.enabled: true` in ~/.anda/config.yaml and run `anda restart` to opt in."
                .into(),
        );
    }
    if platform == "macos" {
        hints.push(
            "Grant Accessibility & Screen Recording to Anda.app (signed helper), NOT to raw ~/.local/bin/anda."
                .into(),
        );
        hints.push(
            "Open System Settings -> Privacy & Security -> Accessibility: x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
                .into(),
        );
        hints.push(
            "Open System Settings -> Privacy & Security -> Screen Recording: x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
                .into(),
        );
    } else if platform == "windows" {
        hints.push(
            "Run Anda Desktop as a standard user; elevated/UAC windows automatically pause Computer Use per UIPI."
                .into(),
        );
    } else {
        hints.push(
            "On Linux Wayland, ScreenCast/RemoteDesktop portal grants are requested per session; AT-SPI2 enables background AX inspection."
                .into(),
        );
    }

    json!({
        "platform": platform,
        "arch": arch,
        "configEnabled": cfg.enabled,
        "defaultTarget": cfg.default_target.as_str(),
        "groundingModelLabel": cfg.grounding_model_label,
        "blockTerminalAppsOnHost": cfg.safety.block_terminal_apps_on_host,
        "allowClipboardFallback": cfg.safety.allow_clipboard_fallback,
        "sandboxEnabled": cfg.sandbox.enabled,
        "sandboxUnattendedAllowed": cfg.sandbox.allow_unattended_goal_and_cron,
        "hints": hints,
    })
}

fn print_doctor_human(report: &Json) {
    println!("Anda Computer Use Doctor");
    println!(
        "  Platform: {}/{}",
        report["platform"].as_str().unwrap_or("unknown"),
        report["arch"].as_str().unwrap_or("unknown")
    );
    println!(
        "  Config enabled: {}",
        report["configEnabled"].as_bool().unwrap_or(false)
    );
    println!(
        "  Default target: {}",
        report["defaultTarget"].as_str().unwrap_or("host_window")
    );
    println!(
        "  Host terminals blocked: {}",
        report["blockTerminalAppsOnHost"].as_bool().unwrap_or(true)
    );
    println!(
        "  Sandbox enabled: {} (unattended /goal & cron: {})",
        report["sandboxEnabled"].as_bool().unwrap_or(false),
        report["sandboxUnattendedAllowed"]
            .as_bool()
            .unwrap_or(false)
    );
    if let Some(daemon_info) = report.get("daemon") {
        println!(
            "  Live daemon status:\n{}",
            serde_json::to_string_pretty(daemon_info).unwrap_or_default()
        );
    } else {
        println!("  Live daemon: not reachable (run `anda start` and open Anda Desktop)");
    }
    if let Some(hints) = report["hints"].as_array() {
        println!("  Guidance:");
        for h in hints {
            if let Some(text) = h.as_str() {
                println!("    - {text}");
            }
        }
    }
}
