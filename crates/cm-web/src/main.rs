use std::sync::Arc;

use clap::Parser;
use cm_colab::CliColabClient;
use cm_core::{AppPaths, Database};
use cm_web::manager::{ManagerState, spawn_background_loops};
use cm_web::{build_router, default_pid_file, ensure_asset_bundle};
use tokio::net::TcpListener;
use tracing::{info, warn};

#[derive(Debug, Parser)]
#[command(
    name = "colab-managerd",
    about = "Local daemon and Topcoat UI for colab-manager"
)]
struct Args {
    /// Listen host (overrides CM_HOST / HOST)
    #[arg(long)]
    host: Option<String>,
    /// Listen port (overrides CM_PORT / PORT)
    #[arg(long)]
    port: Option<u16>,
    /// Bundle the web assets next to the binary and exit (used when building
    /// container images, where the crate sources are only present at build time).
    #[arg(long)]
    bundle_assets: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        // No color codes when stdout is the daemon log file.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                "colab_managerd=info,cm_web=info,cm_bridge=info,cm_colab=info".into()
            }),
        )
        .init();

    let args = Args::parse();
    if args.bundle_assets {
        ensure_asset_bundle()?;
        info!("web assets bundled");
        return Ok(());
    }
    let mut paths = AppPaths::resolve();
    if let Some(h) = args.host {
        paths.daemon_host = h;
    }
    if let Some(p) = args.port {
        paths.daemon_port = p;
    }
    paths.ensure_dirs()?;

    let pid_file = default_pid_file(&paths.data_dir);
    let _ = std::fs::write(&pid_file, std::process::id().to_string());

    let db = Database::open(&paths.db_path)?;
    let secrets_backend = cm_core::secrets::install_secrets_backend(&db)?;
    info!("template secrets are kept in: {secrets_backend}");
    let colab = Arc::new(CliColabClient::resolve(
        paths.colab_sessions_file.clone(),
        paths.colab_adc_file.clone(),
    ));
    let state = ManagerState::new(paths.clone(), db, colab, true)?;

    // Sample initial Colab usage in the background so startup is instant.
    let init_state = Arc::clone(&state);
    tokio::spawn(async move {
        init_state.sample_usage().await;
    });
    spawn_background_loops(Arc::clone(&state));

    let assets = match tokio::task::spawn_blocking(ensure_asset_bundle).await? {
        Ok(bundle) => Some(bundle),
        Err(e) => {
            warn!("failed to bundle assets automatically: {e}");
            None
        }
    };

    let router = build_router(state, assets);
    let addr = format!("{}:{}", paths.daemon_host, paths.daemon_port);
    let listener = TcpListener::bind(&addr).await?;
    info!("colab-managerd listening on http://{addr}");

    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    topcoat::serve_until(listener, router, ctrl_c).await?;
    let _ = std::fs::remove_file(&pid_file);
    Ok(())
}
