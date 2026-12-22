// SPDX-License-Identifier: LGPL-3.0-or-later
mod admin;

use anyhow::Result;
use clap::{Parser, Subcommand};
use gxfp::{codec, hardware, security};
use std::{path::PathBuf, time::Instant};

#[derive(Parser)]
#[command(version, about = "GXFP51B7 capture and fprintd administration")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    Calibrate {
        #[arg(long)]
        user: String,
    },
    Check,
    Enable,
    Disable,
    Doctor,
    Pam {
        action: admin::PamAction,
        target: Option<admin::PamTarget>,
    },
    Upgrade {
        #[arg(long, default_value = ".")]
        source: PathBuf,
        #[arg(long)]
        restart_vm: bool,
    },
    Install {
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        user: String,
        #[arg(long, default_value = ".")]
        source: PathBuf,
    },
    VmExec,
    Prewarm,
    WatchPrewarm,
    RuntimeReady {
        #[arg(long)]
        quick: bool,
    },
    CaptureCheck,
}

fn main() {
    let _ = nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_CORE, 0, 0);
    let res: Result<()> = match Cli::parse().command {
        Cmd::Calibrate { user } => admin::calibrate(&user),
        Cmd::Check => admin::check(),
        Cmd::Enable => admin::enable(),
        Cmd::Disable => admin::disable(),
        Cmd::Doctor => admin::doctor(),
        Cmd::Pam { action, target } => admin::pam(action, target),
        Cmd::Upgrade { source, restart_vm } => admin::upgrade(&source, restart_vm),
        Cmd::Install {
            bundle,
            user,
            source,
        } => admin::install(&bundle, &user, &source),
        Cmd::VmExec => admin::vm_exec(),
        Cmd::Prewarm => admin::prewarm(),
        Cmd::WatchPrewarm => admin::watch_prewarm(),
        Cmd::RuntimeReady { quick } => admin::runtime_ready(quick),
        Cmd::CaptureCheck => (|| {
            let t = Instant::now();
            let src = hardware::capture(&security::private_dir(), None)?;
            let px = codec::decode_image(&src)?;
            let mut out = serde_json::json!({
                "source_bytes": src.len(),
                "pixels": px.len(),
                "elapsed_seconds": t.elapsed().as_secs_f64(),
                "integrity": "verified",
            });
            if let Ok(bg) = security::background()
                && let Ok((drop, contrast)) = codec::quality(&px, &bg)
            {
                out["drop"] = serde_json::json!(drop);
                out["contrast"] = serde_json::json!(contrast);
            }
            println!("{out}");
            Ok(())
        })(),
    };
    if let Err(e) = res {
        eprintln!("{e:#}");
        std::process::exit(2);
    }
}
