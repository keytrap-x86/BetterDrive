//! Command-line prototype of the BetterDrive core.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use bd_auth::policy::{PolicyLayer, DEFAULT_CLIENT_ID};
use bd_auth::{Authenticator, DEFAULT_SCOPES};
use bd_graph::{DeltaSource, FakeDrive, GraphClient, ReadOnly};
use bd_model::AccountKind;
use bd_store::Store;
use bd_sync::{observe_remote, Engine, Kind, Plan};
use clap::{Parser, Subcommand};

#[cfg(any(windows, target_os = "linux"))]
mod mount;

#[derive(Parser)]
#[command(name = "betterdrive", version, about = "Prototype of the BetterDrive sync core")]
struct Cli {
    /// Data folder (state database, token). Default: the user's data folder.
    #[arg(long, global = true, env = "BETTERDRIVE_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// Microsoft Entra ID tenant ID or verified domain (e.g. "common", "organizations", or tenant GUID).
    #[arg(long, global = true)]
    tenant_id: Option<String>,
    /// Microsoft cloud preset (commercial, us-gov-gcc-high, us-gov-dod, china).
    #[arg(long, global = true)]
    cloud: Option<String>,
    /// Custom HTTPS OAuth 2.0 v2.0 authority URL.
    #[arg(long, global = true)]
    authority_url: Option<String>,
    /// Custom HTTPS Microsoft Graph v1.0 base URL.
    #[arg(long, global = true)]
    graph_base_url: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Signs in a personal or work Microsoft account (browser PKCE by default).
    Login {
        /// ID of the application registered in Entra ID (defaults to OS policy, env, or built-in ID).
        #[arg(long)]
        client_id: Option<String>,
        /// Use device code flow instead of a local browser callback (for headless machines).
        #[arg(long)]
        device_code: bool,
    },
    /// Forgets the signed-in account.
    Logout,
    /// Updates the remote tree of the signed-in OneDrive and prints the memory used.
    Scan {
        /// Number of items requested per page of the delta feed (1000 by default, the maximum served).
        #[arg(long)]
        page_size: Option<u32>,
    },
    /// Dry-run preview: compares the signed-in OneDrive with a local folder and
    /// prints what a sync would do. Changes neither the OneDrive nor the folder.
    Preview {
        /// Local folder to compare (for example the existing OneDrive folder).
        #[arg(long)]
        folder: PathBuf,
    },
    /// Read-only diagnostic: shows how OneDrive describes an item
    /// (folder, file, OneNote notebook…) and its first children.
    Inspect {
        /// Path in the OneDrive, for example "Documents/My notebook".
        #[arg(long)]
        path: String,
    },
    /// Windows and Linux: shows the signed-in OneDrive as a folder of
    /// on-demand files until Ctrl-C. Run `scan` first.
    Mount {
        /// Folder to use (empty the first time). Default: BetterDrive in the user's folder.
        #[arg(long)]
        folder: Option<PathBuf>,
        /// Mount read-only: nothing is sent to OneDrive.
        #[arg(long, conflicts_with = "write_folder")]
        read_only: bool,
        /// Optional path in OneDrive to restrict writes to a single folder
        /// (for example "BetterDrive-Test"). By default, the whole drive is writable.
        #[arg(long)]
        write_folder: Option<String>,
    },
    /// Windows: removes the registration made by `mount`. Linux: takes away
    /// a folder that a stopped `mount` left behind. Changes nothing on OneDrive.
    Unmount {
        /// Unregister the main account and every additional account under `accounts/`.
        #[arg(long)]
        all: bool,
    },
    /// Prints what the state database contains.
    Status,
    /// Measures peak memory on a fake drive, without a network.
    Bench {
        /// Number of items in the fake drive.
        #[arg(long, default_value_t = 1_000_000)]
        items: u64,
        /// Keep the database produced instead of deleting it.
        #[arg(long)]
        keep: bool,
    },
}

fn data_dir(cli: &Cli) -> Result<PathBuf> {
    let dir = match &cli.data_dir {
        Some(d) => d.clone(),
        None => {
            let base = dirs::data_local_dir().context("the user's data folder was not found")?;
            std::fs::create_dir_all(&base).with_context(|| format!("creating {}", base.display()))?;
            base.join("BetterDrive")
        }
    };
    bd_model::private_fs::create_private_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// Tracks the peak resident memory of the process.
struct PeakRss(usize);

impl PeakRss {
    fn new() -> Self {
        let mut p = Self(0);
        p.sample();
        p
    }
    fn sample(&mut self) -> usize {
        let now = memory_stats::memory_stats().map(|m| m.physical_mem).unwrap_or(0);
        self.0 = self.0.max(now);
        now
    }
    fn peak_mb(&self) -> f64 {
        // On Linux the kernel knows the real peak (VmHWM), more reliable than sampling.
        #[cfg(target_os = "linux")]
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            if let Some(kb) = status
                .lines()
                .find_map(|l| l.strip_prefix("VmHWM:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<f64>().ok())
            {
                return kb / 1024.0;
            }
        }
        self.0 as f64 / (1024.0 * 1024.0)
    }
}

fn mb(bytes: usize) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

async fn run_scan(
    source: &mut dyn DeltaSource,
    store: &mut Store,
    drive: i64,
    db_path: &std::path::Path,
) -> Result<()> {
    let mut rss = PeakRss::new();
    let start = Instant::now();
    let mut last_print = Instant::now();
    let scan = observe_remote(source, store, drive, |s| {
        let now = rss.sample();
        if last_print.elapsed().as_secs() >= 2 {
            last_print = Instant::now();
            eprintln!("  {} pages, {} items, memory {:.0} MB", s.pages, s.upserted, mb(now));
        }
    })
    .await?;
    let secs = start.elapsed().as_secs_f64();
    let counts = store.counts(drive)?;
    let db_size: u64 = ["", "-wal"]
        .iter()
        .filter_map(|suffix| {
            let mut p = db_path.as_os_str().to_owned();
            p.push(suffix);
            std::fs::metadata(p).ok().map(|m| m.len())
        })
        .sum();
    println!(
        "Changes received : {} additions or updates, {} deletions, {} pages",
        scan.upserted, scan.deleted, scan.pages
    );
    if scan.resynced {
        println!("Re-enumeration   : yes (delta token expired)");
    }
    println!(
        "Remote tree      : {} files, {} folders, {:.1} GB",
        counts.files,
        counts.folders,
        counts.bytes as f64 / 1e9
    );
    println!(
        "Duration         : {:.1} s ({:.0} items/s)",
        secs,
        scan.upserted as f64 / secs.max(0.001)
    );
    println!("Peak memory      : {:.0} MB", rss.peak_mb());
    println!("Database on disk : {:.0} MB", db_size as f64 / (1024.0 * 1024.0));
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let dir = data_dir(&cli)?;
    let default_spec = std::env::var("BETTERDRIVE_LOG").unwrap_or_else(|_| "info".to_owned());
    bd_log::init(bd_log::LogConfig {
        logs_dir: dir.join("logs"),
        process: "cli",
        version: env!("CARGO_PKG_VERSION"),
        default_spec,
        stderr: std::env::var_os("BETTERDRIVE_LOG").is_some(),
    });
    let cmd_name = match &cli.command {
        Command::Login { .. } => "login",
        Command::Logout => "logout",
        Command::Scan { .. } => "scan",
        Command::Preview { .. } => "preview",
        Command::Inspect { .. } => "inspect",
        Command::Mount { .. } => "mount",
        Command::Unmount { .. } => "unmount",
        Command::Status => "status",
        Command::Bench { .. } => "bench",
    };
    let started = Instant::now();
    tracing::info!(target: "bd::cli", command = cmd_name, "CLI command starting");
    let res = run_cli(&cli, &dir).await;
    let duration_ms = started.elapsed().as_millis() as u64;
    match &res {
        Ok(()) => tracing::info!(target: "bd::cli", command = cmd_name, duration_ms, "CLI command completed"),
        Err(err) => {
            tracing::error!(target: "bd::cli", command = cmd_name, duration_ms, error = %err, "CLI command failed")
        }
    }
    bd_log::flush();
    res
}

async fn run_cli(cli: &Cli, dir: &std::path::Path) -> Result<()> {
    let token_path = dir.join("token.json");
    let db_path = dir.join("state.db");
    let cli_layer = PolicyLayer {
        client_id: match &cli.command {
            Command::Login { client_id, .. } => client_id.clone(),
            _ => None,
        },
        tenant_id: cli.tenant_id.clone(),
        cloud: cli.cloud.clone(),
        authority_url: cli.authority_url.clone(),
        graph_base_url: cli.graph_base_url.clone(),
    };
    let os_layer = bd_auth::policy::load_os_policy()?;
    let env_layer = cli_layer.with_fallback(bd_auth::policy::load_env_policy());
    let policy = bd_auth::policy::resolve_from_layers(os_layer, env_layer, DEFAULT_CLIENT_ID)?;

    #[cfg(windows)]
    let _profile_guard = if matches!(cli.command, Command::Logout | Command::Login { .. }) {
        let journal = bd_ffi::known_folders::Journal::open(dir)?;
        if journal.protects(dir) {
            anyhow::bail!("This account hosts Windows folders. Reconnect in BetterDrive or restore them before changing the account.");
        }
        Some(journal)
    } else {
        None
    };

    match &cli.command {
        Command::Login { device_code, .. } => {
            let client_id = policy.client_id.as_str();
            let auth = Authenticator::from_policy(&token_path, &policy);
            if *device_code {
                let code = auth.begin_device_login(client_id, DEFAULT_SCOPES).await?;
                println!("Open {} and enter the code {}", code.verification_uri, code.user_code);
                println!("Waiting for confirmation…");
                auth.finish_device_login(client_id, &code).await?;
            } else {
                match auth.begin_browser_login(client_id, DEFAULT_SCOPES, None).await {
                    Ok(login) => {
                        println!("Open this URL in your browser to sign in:\n{}", login.authorize_url);
                        println!("Waiting for confirmation…");
                        auth.finish_browser_login(client_id, login).await?;
                    }
                    Err(e) => {
                        eprintln!("Local browser callback unavailable ({e}); falling back to device code.");
                        let code = auth.begin_device_login(client_id, DEFAULT_SCOPES).await?;
                        println!("Open {} and enter the code {}", code.verification_uri, code.user_code);
                        println!("Waiting for confirmation…");
                        auth.finish_device_login(client_id, &code).await?;
                    }
                }
            }
            let graph = GraphClient::from_policy(Arc::new(auth), &policy)?;
            let info = graph.drive_info().await?;
            let store = Store::open(&db_path)?;
            let acc = store.upsert_account(info.kind, None, &info.owner)?;
            store.upsert_drive(acc, &info.id)?;
            println!("Signed in: {} ({} account)", info.owner, kind_label(info.kind));
        }
        Command::Logout => {
            Authenticator::from_policy(&token_path, &policy).logout()?;
            println!("Account forgotten. The state database is kept in {}", dir.display());
        }
        Command::Scan { page_size } => {
            let auth = Authenticator::from_policy(&token_path, &policy);
            let mut graph = GraphClient::from_policy(Arc::new(auth), &policy)?;
            if page_size.is_some() {
                graph = graph.with_delta_page_size(*page_size);
            }
            let info = graph.drive_info().await?;
            let mut store = Store::open(&db_path)?;
            let acc = store.upsert_account(info.kind, None, &info.owner)?;
            let drive = store.upsert_drive(acc, &info.id)?;
            eprintln!("Reading the OneDrive of {}…", info.owner);
            run_scan(&mut graph, &mut store, drive, &db_path).await?;
        }
        Command::Preview { folder } => {
            anyhow::ensure!(folder.is_dir(), "{} is not a folder", folder.display());
            let auth = Authenticator::from_policy(&token_path, &policy);
            let graph = GraphClient::from_policy(Arc::new(auth), &policy)?;
            let info = graph.drive_info().await?;
            let store = Store::open(&db_path)?;
            let acc = store.upsert_account(info.kind, None, &info.owner)?;
            let drive = store.upsert_drive(acc, &info.id)?;
            eprintln!("Reading the OneDrive of {} and {}…", info.owner, folder.display());
            eprintln!("Preview only: nothing will be changed, neither on OneDrive nor in the folder.");
            let start = Instant::now();
            // ReadOnly refuses every write to Graph, whatever the engine does.
            let mut engine = Engine::new(store, ReadOnly(graph), drive, folder, dir.join("trash"), "preview");
            let plan = engine.preview().await?;
            print_plan(&plan);
            // Outside Linux this is the memory at the end of the run, not the exact peak.
            println!(
                "Duration: {:.1} s, memory: {:.0} MB",
                start.elapsed().as_secs_f64(),
                PeakRss::new().peak_mb()
            );
        }
        Command::Inspect { path } => {
            let graph = GraphClient::from_policy(Arc::new(Authenticator::from_policy(&token_path, &policy)), &policy)?;
            let (item, children) = graph.inspect_path(path).await?;
            println!("{}", serde_json::to_string_pretty(&item)?);
            println!("First children:");
            println!("{}", serde_json::to_string_pretty(&children)?);
        }
        #[cfg(any(windows, target_os = "linux"))]
        Command::Mount {
            folder,
            read_only,
            write_folder,
        } => {
            let folder = match folder {
                Some(folder) => folder.clone(),
                None => bd_mount::folder_path(dir, &dirs::home_dir().context("the user's folder was not found")?),
            };
            mount::run(dir, &folder, *read_only, write_folder.as_deref()).await?;
        }
        #[cfg(any(windows, target_os = "linux"))]
        Command::Unmount { all } => {
            if *all {
                mount::unmount_all(dir)?;
            } else {
                mount::unmount(dir)?;
            }
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        Command::Mount { .. } | Command::Unmount { .. } => {
            anyhow::bail!("this command exists on Windows and Linux only (on macOS, use the BetterDrive app)");
        }
        Command::Status => {
            let store = Store::open(&db_path)?;
            let drives = store.list_drives()?;
            if drives.is_empty() {
                println!("No account. Run `betterdrive login --client-id <id>`.");
            }
            for d in drives {
                let c = store.counts(d.drive_id)?;
                println!(
                    "{} ({}): {} files, {} folders, {:.1} GB, {} pending, delta {}",
                    d.username,
                    d.kind,
                    c.files,
                    c.folders,
                    c.bytes as f64 / 1e9,
                    c.dirty,
                    if d.has_delta_link {
                        "up to date"
                    } else {
                        "to do or interrupted"
                    }
                );
            }
        }
        Command::Bench { items, keep } => {
            let bench_db = dir.join(format!("bench-{}.db", std::process::id()));
            {
                let mut store = Store::open(&bench_db)?;
                let acc = store.upsert_account(AccountKind::Business, None, "bench@example.invalid")?;
                let drive = store.upsert_drive(acc, "bench")?;
                let mut fake = FakeDrive::new(*items);
                eprintln!("Fake drive of {items} items, without a network…");
                run_scan(&mut fake, &mut store, drive, &bench_db).await?;
            }
            if *keep {
                println!("Database kept: {}", bench_db.display());
            } else {
                for suffix in ["", "-wal", "-shm"] {
                    let mut p = bench_db.as_os_str().to_owned();
                    p.push(suffix);
                    let _ = std::fs::remove_file(p);
                }
            }
        }
    }
    Ok(())
}

fn print_plan(plan: &Plan) {
    if plan.is_empty() {
        println!("Everything is up to date: a sync would do nothing.");
        return;
    }
    let labels = [
        (
            Kind::Compare,
            "Present on both sides, to compare (no transfer if identical)",
        ),
        (Kind::Download, "To download"),
        (Kind::Upload, "To upload"),
        (Kind::FolderLocal, "Folders to create here"),
        (Kind::FolderRemote, "Folders to create on OneDrive"),
        (Kind::MoveLocal, "Renames or moves to replay here"),
        (Kind::MoveRemote, "Renames or moves to send"),
        (
            Kind::TrashLocal,
            "Deleted on OneDrive, would go to the BetterDrive trash",
        ),
        (Kind::DeleteRemote, "Deleted here, would go to the OneDrive recycle bin"),
        (Kind::Conflict, "Modified on both sides, both versions would be kept"),
    ];
    for (kind, label) in labels {
        let Some(t) = plan.totals.get(&kind) else {
            continue;
        };
        if t.bytes > 0 {
            println!("{label}: {} ({:.1} MB)", t.count, t.bytes as f64 / 1e6);
        } else {
            println!("{label}: {}", t.count);
        }
        let samples = &plan.samples[&kind];
        for path in samples {
            println!("    {path}");
        }
        if t.count as usize > samples.len() {
            println!("    … and {} more", t.count as usize - samples.len());
        }
    }
    if !plan.unreadable.is_empty() {
        println!(
            "Folders that did not answer, not counted above (a real sync would refuse to start): {}",
            plan.unreadable.len()
        );
        for (path, why) in plan.unreadable.iter().take(50) {
            println!("    {path}: {why}");
        }
    }
    if !plan.blocked.is_empty() {
        println!("Names refused by OneDrive, left as they are: {}", plan.blocked.len());
        for (path, why) in plan.blocked.iter().take(50) {
            println!("    {path}: {why}");
        }
        if plan.blocked.len() > 50 {
            println!("    … and {} more", plan.blocked.len() - 50);
        }
    }
}

fn kind_label(kind: AccountKind) -> &'static str {
    match kind {
        AccountKind::Personal => "personal",
        AccountKind::Business => "work",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_subcommands_and_global_flags() {
        let cli = Cli::try_parse_from(["betterdrive", "--data-dir", "/tmp/bd", "status"]).unwrap();
        assert_eq!(cli.data_dir, Some(PathBuf::from("/tmp/bd")));
        assert!(matches!(cli.command, Command::Status));

        let cli = Cli::try_parse_from(["betterdrive", "bench"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Bench {
                items: 1_000_000,
                keep: false
            }
        ));

        let cli = Cli::try_parse_from(["betterdrive", "bench", "--items", "250", "--keep"]).unwrap();
        assert!(matches!(cli.command, Command::Bench { items: 250, keep: true }));

        let cli = Cli::try_parse_from(["betterdrive", "preview", "--folder", "/tmp/local"]).unwrap();
        match cli.command {
            Command::Preview { folder } => assert_eq!(folder, PathBuf::from("/tmp/local")),
            _ => panic!("expected Preview"),
        }

        let cli = Cli::try_parse_from(["betterdrive", "login", "--client-id", "abc-123", "--device-code"]).unwrap();
        match cli.command {
            Command::Login { client_id, device_code } => {
                assert_eq!(client_id.as_deref(), Some("abc-123"));
                assert!(device_code);
            }
            _ => panic!("expected Login"),
        }

        let cli = Cli::try_parse_from(["betterdrive", "scan", "--page-size", "200"]).unwrap();
        assert!(matches!(cli.command, Command::Scan { page_size: Some(200) }));

        let cli = Cli::try_parse_from(["betterdrive", "mount", "--read-only"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Mount {
                folder: None,
                read_only: true,
                write_folder: None
            }
        ));

        let cli = Cli::try_parse_from(["betterdrive", "mount", "--write-folder", "Docs/Sub"]).unwrap();
        match cli.command {
            Command::Mount {
                read_only,
                write_folder,
                ..
            } => {
                assert!(!read_only);
                assert_eq!(write_folder.as_deref(), Some("Docs/Sub"));
            }
            _ => panic!("expected Mount"),
        }

        let cli = Cli::try_parse_from(["betterdrive", "unmount", "--all"]).unwrap();
        assert!(matches!(cli.command, Command::Unmount { all: true }));
    }

    #[test]
    fn rejects_conflicting_and_invalid_cli_flags() {
        // --read-only conflicts with --write-folder
        assert!(Cli::try_parse_from(["betterdrive", "mount", "--read-only", "--write-folder", "Docs"]).is_err());
        // preview requires --folder
        assert!(Cli::try_parse_from(["betterdrive", "preview"]).is_err());
        // inspect requires --path
        assert!(Cli::try_parse_from(["betterdrive", "inspect"]).is_err());
        // unknown subcommand
        assert!(Cli::try_parse_from(["betterdrive", "bogus"]).is_err());
        // non-numeric bench --items
        assert!(Cli::try_parse_from(["betterdrive", "bench", "--items", "abc"]).is_err());
    }

    #[test]
    fn helpers_format_account_kind_and_create_data_dir() {
        assert_eq!(kind_label(AccountKind::Personal), "personal");
        assert_eq!(kind_label(AccountKind::Business), "work");

        let tmp = std::env::temp_dir().join(format!("bd-cli-datadir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let cli = Cli {
            data_dir: Some(tmp.clone()),
            tenant_id: None,
            cloud: None,
            authority_url: None,
            graph_base_url: None,
            command: Command::Status,
        };
        let resolved = data_dir(&cli).unwrap();
        assert_eq!(resolved, tmp);
        assert!(tmp.is_dir());
        let _ = std::fs::remove_dir_all(&tmp);

        // Smoke test print_plan on an empty plan.
        print_plan(&Plan::default());
    }
}
