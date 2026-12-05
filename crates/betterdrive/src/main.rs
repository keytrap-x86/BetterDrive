//! Prototype en ligne de commande du cœur de BetterDrive.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use bd_auth::{Authenticator, DEFAULT_SCOPES};
use bd_graph::{DeltaSource, FakeDrive, GraphClient, ReadOnly};
use bd_model::AccountKind;
use bd_store::Store;
use bd_sync::{observe_remote, Engine, Kind, Plan};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "betterdrive", version, about = "Prototype du cœur de synchro BetterDrive")]
struct Cli {
    /// Dossier des données (base d'état, jeton). Par défaut : dossier de données de l'utilisateur.
    #[arg(long, global = true, env = "BETTERDRIVE_DATA_DIR")]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Connecte un compte Microsoft personnel ou professionnel (flux « device code »).
    Login {
        /// Identifiant de l'application enregistrée dans Entra ID.
        #[arg(long, env = "BETTERDRIVE_CLIENT_ID")]
        client_id: String,
    },
    /// Oublie le compte connecté.
    Logout,
    /// Met à jour l'arbre distant du OneDrive connecté et affiche la mémoire utilisée.
    Scan {
        /// Nombre d'éléments demandés par page du flux delta (1000 par défaut, le maximum servi).
        #[arg(long)]
        page_size: Option<u32>,
    },
    /// Aperçu « à blanc » : compare le OneDrive connecté à un dossier local et
    /// affiche ce qu'une synchronisation ferait. Ne modifie ni le OneDrive ni le dossier.
    Preview {
        /// Dossier local à comparer (par exemple le dossier OneDrive existant).
        #[arg(long)]
        folder: PathBuf,
    },
    /// Diagnostic en lecture seule : montre comment OneDrive décrit un élément
    /// (dossier, fichier, carnet OneNote…) et ses premiers enfants.
    Inspect {
        /// Chemin dans le OneDrive, par exemple "Documents/Mon carnet".
        #[arg(long)]
        path: String,
    },
    /// Affiche ce que contient la base d'état.
    Status,
    /// Mesure le pic de mémoire sur un faux drive, sans réseau.
    Bench {
        /// Nombre d'éléments du faux drive.
        #[arg(long, default_value_t = 1_000_000)]
        items: u64,
        /// Garder la base produite au lieu de la supprimer.
        #[arg(long)]
        keep: bool,
    },
}

fn data_dir(cli: &Cli) -> Result<PathBuf> {
    let dir = match &cli.data_dir {
        Some(d) => d.clone(),
        None => dirs::data_local_dir()
            .context("dossier de données de l'utilisateur introuvable")?
            .join("BetterDrive"),
    };
    std::fs::create_dir_all(&dir).with_context(|| format!("création de {}", dir.display()))?;
    Ok(dir)
}

/// Suit le pic de mémoire résidente du processus.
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
        // Sous Linux le noyau connaît le vrai pic (VmHWM), plus fiable que l'échantillonnage.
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
            eprintln!(
                "  {} pages, {} éléments, mémoire {:.0} Mo",
                s.pages,
                s.upserted,
                mb(now)
            );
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
    println!("Changements reçus  : {} ajouts ou mises à jour, {} suppressions, {} pages", scan.upserted, scan.deleted, scan.pages);
    if scan.resynced {
        println!("Réénumération      : oui (jeton delta expiré)");
    }
    println!("Arbre distant      : {} fichiers, {} dossiers, {:.1} Go", counts.files, counts.folders, counts.bytes as f64 / 1e9);
    println!("Durée              : {:.1} s ({:.0} éléments/s)", secs, scan.upserted as f64 / secs.max(0.001));
    println!("Pic de mémoire     : {:.0} Mo", rss.peak_mb());
    println!("Base sur disque    : {:.0} Mo", db_size as f64 / (1024.0 * 1024.0));
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter_or_default()
        .init();
    let cli = Cli::parse();
    let dir = data_dir(&cli)?;
    let token_path = dir.join("token.json");
    let db_path = dir.join("state.db");

    match &cli.command {
        Command::Login { client_id } => {
            let auth = Authenticator::new(&token_path);
            let code = auth.begin_device_login(client_id, DEFAULT_SCOPES).await?;
            println!("Ouvre {} et saisis le code {}", code.verification_uri, code.user_code);
            println!("En attente de la validation…");
            auth.finish_device_login(client_id, &code).await?;
            let graph = GraphClient::new(Arc::new(auth))?;
            let info = graph.drive_info().await?;
            let store = Store::open(&db_path)?;
            let acc = store.upsert_account(info.kind, None, &info.owner)?;
            store.upsert_drive(acc, &info.id)?;
            println!("Connecté : {} (compte {})", info.owner, kind_label(info.kind));
        }
        Command::Logout => {
            Authenticator::new(&token_path).logout()?;
            println!("Compte oublié. La base d'état est conservée dans {}", dir.display());
        }
        Command::Scan { page_size } => {
            let auth = Authenticator::new(&token_path);
            let mut graph = GraphClient::new(Arc::new(auth))?;
            if page_size.is_some() {
                graph = graph.with_delta_page_size(*page_size);
            }
            let info = graph.drive_info().await?;
            let mut store = Store::open(&db_path)?;
            let acc = store.upsert_account(info.kind, None, &info.owner)?;
            let drive = store.upsert_drive(acc, &info.id)?;
            eprintln!("Lecture du OneDrive de {}…", info.owner);
            run_scan(&mut graph, &mut store, drive, &db_path).await?;
        }
        Command::Preview { folder } => {
            anyhow::ensure!(folder.is_dir(), "{} n'est pas un dossier", folder.display());
            let auth = Authenticator::new(&token_path);
            let graph = GraphClient::new(Arc::new(auth))?;
            let info = graph.drive_info().await?;
            let store = Store::open(&db_path)?;
            let acc = store.upsert_account(info.kind, None, &info.owner)?;
            let drive = store.upsert_drive(acc, &info.id)?;
            eprintln!("Lecture du OneDrive de {} et de {}…", info.owner, folder.display());
            eprintln!("Aperçu seulement : rien ne sera modifié, ni sur OneDrive ni dans le dossier.");
            let start = Instant::now();
            // ReadOnly refuse toute écriture vers Graph, quoi que fasse le moteur.
            let mut engine = Engine::new(store, ReadOnly(graph), drive, folder, dir.join("corbeille"), "aperçu");
            let plan = engine.preview().await?;
            print_plan(&plan);
            // Hors Linux c'est la mémoire en fin de traitement, pas le pic exact.
            println!("Durée : {:.1} s, mémoire : {:.0} Mo", start.elapsed().as_secs_f64(), PeakRss::new().peak_mb());
        }
        Command::Inspect { path } => {
            let graph = GraphClient::new(Arc::new(Authenticator::new(&token_path)))?;
            let (item, children) = graph.inspect_path(path).await?;
            println!("{}", serde_json::to_string_pretty(&item)?);
            println!("Premiers enfants :");
            println!("{}", serde_json::to_string_pretty(&children)?);
        }
        Command::Status => {
            let store = Store::open(&db_path)?;
            let drives = store.list_drives()?;
            if drives.is_empty() {
                println!("Aucun compte. Lancer `betterdrive login --client-id <id>`.");
            }
            for d in drives {
                let c = store.counts(d.drive_id)?;
                println!(
                    "{} ({}) : {} fichiers, {} dossiers, {:.1} Go, {} en attente de traitement, delta {}",
                    d.username,
                    d.kind,
                    c.files,
                    c.folders,
                    c.bytes as f64 / 1e9,
                    c.dirty,
                    if d.has_delta_link { "à jour" } else { "à faire ou interrompu" }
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
                eprintln!("Faux drive de {items} éléments, sans réseau…");
                run_scan(&mut fake, &mut store, drive, &bench_db).await?;
            }
            if *keep {
                println!("Base conservée : {}", bench_db.display());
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
        println!("Tout est à jour : une synchronisation ne ferait rien.");
        return;
    }
    let labels = [
        (Kind::Compare, "Présents des deux côtés, à comparer (aucun transfert si identiques)"),
        (Kind::Download, "À télécharger"),
        (Kind::Upload, "À envoyer"),
        (Kind::FolderLocal, "Dossiers à créer ici"),
        (Kind::FolderRemote, "Dossiers à créer sur OneDrive"),
        (Kind::MoveLocal, "Renommages ou déplacements à rejouer ici"),
        (Kind::MoveRemote, "Renommages ou déplacements à envoyer"),
        (Kind::TrashLocal, "Supprimés sur OneDrive, iraient dans la corbeille BetterDrive"),
        (Kind::DeleteRemote, "Supprimés ici, iraient dans la corbeille OneDrive"),
        (Kind::Conflict, "Modifiés des deux côtés, les deux versions seraient gardées"),
    ];
    for (kind, label) in labels {
        let Some(t) = plan.totals.get(&kind) else { continue };
        if t.bytes > 0 {
            println!("{label} : {} ({:.1} Mo)", t.count, t.bytes as f64 / 1e6);
        } else {
            println!("{label} : {}", t.count);
        }
        let samples = &plan.samples[&kind];
        for path in samples {
            println!("    {path}");
        }
        if t.count as usize > samples.len() {
            println!("    … et {} autres", t.count as usize - samples.len());
        }
    }
    if !plan.unreadable.is_empty() {
        println!(
            "Dossiers qui n'ont pas répondu, non comptés ci-dessus (une vraie synchro refuserait de partir) : {}",
            plan.unreadable.len()
        );
        for (path, why) in plan.unreadable.iter().take(50) {
            println!("    {path} : {why}");
        }
    }
    if !plan.blocked.is_empty() {
        println!("Noms refusés par OneDrive, laissés tels quels : {}", plan.blocked.len());
        for (path, why) in plan.blocked.iter().take(50) {
            println!("    {path} : {why}");
        }
        if plan.blocked.len() > 50 {
            println!("    … et {} autres", plan.blocked.len() - 50);
        }
    }
}

fn kind_label(kind: AccountKind) -> &'static str {
    match kind {
        AccountKind::Personal => "personnel",
        AccountKind::Business => "professionnel",
    }
}

trait EnvFilterExt {
    fn with_env_filter_or_default(self) -> Self;
}

impl<N, E, W> EnvFilterExt
    for tracing_subscriber::fmt::SubscriberBuilder<N, E, tracing_subscriber::filter::LevelFilter, W>
{
    fn with_env_filter_or_default(self) -> Self {
        let level = match std::env::var("BETTERDRIVE_LOG").as_deref() {
            Ok("debug") => tracing::Level::DEBUG,
            Ok("info") => tracing::Level::INFO,
            _ => tracing::Level::WARN,
        };
        self.with_max_level(level)
    }
}
