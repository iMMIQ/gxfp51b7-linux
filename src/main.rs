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
    Install {
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        user: String,
        #[arg(long, default_value = ".")]
        source: PathBuf,
    },
    RuntimeReady,
    CaptureCheck,
}

fn main() {
    let _ = nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_CORE, 0, 0);
    let res: Result<()> = match Cli::parse().command {
        Cmd::Calibrate { user } => admin::calibrate(&user),
        Cmd::Check => admin::check(),
        Cmd::Enable => admin::enable(),
        Cmd::Disable => admin::disable(),
        Cmd::Install {
            bundle,
            user,
            source,
        } => admin::install(&bundle, &user, &source),
        Cmd::RuntimeReady => admin::runtime_ready(),
        Cmd::CaptureCheck => (|| {
            let t = Instant::now();
            let src = hardware::capture(&security::private_dir(), None)?;
            let px = codec::decode_image(&src)?;
            println!(
                "{}",
                serde_json::json!({"source_bytes": src.len(), "pixels": px.len(), "elapsed_seconds": t.elapsed().as_secs_f64(), "integrity": "verified"})
            );
            Ok(())
        })(),
    };
    if let Err(e) = res {
        eprintln!("{e:#}");
        std::process::exit(2);
    }
}
