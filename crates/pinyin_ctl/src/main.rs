//! `pinyin_ctl.exe` management CLI entry point (`C-06`, `E-11`, `E-12`, `INV-09`, `INV-11`).

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use pinyin_ctl::settings_ui::run_settings_gui;
use pinyin_ctl::{
    collect_status, format_human_status, run_install, run_uninstall, InstallOptions,
    UninstallOptions, WinPrivilegeChecker, WinSystemRegistrar,
};
use pinyin_protocol::ImeError;
use pinyin_store::UserLexiconStore;

#[derive(Debug, Parser)]
#[command(name = "pinyin_ctl", about = "PinyinInput Windows 11 TSF IME management CLI")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Install binaries, COM CLSIDs (x64 & x86), TSF profile, and per-user logon autostart (requires UAC elevation).
    Install {
        #[arg(long)]
        install_dir: Option<PathBuf>,
        #[arg(long)]
        source_dir: Option<PathBuf>,
    },
    /// Stop server, unregister TSF/COM/autostart, and remove program files (requires UAC elevation).
    Uninstall {
        #[arg(long)]
        install_dir: Option<PathBuf>,
        #[arg(long)]
        purge_user_data: bool,
    },
    /// Inspect registration state, live server health, lexicon SHA-256, and SQLite schema version.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Import a UTF-8 TSV user dictionary into %LOCALAPPDATA%\PinyinIme\user_lexicon.db.
    ImportDict { path: PathBuf },
    /// Export user dictionary entries to a UTF-8 TSV file.
    ExportDict { path: PathBuf },
    /// Launch the unprivileged native Win32 settings GUI.
    Settings,
}

fn default_install_dir() -> PathBuf {
    env::var_os("PROGRAMFILES")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
        .join("PinyinIme")
}

fn default_user_data_dir() -> PathBuf {
    env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join("PinyinIme")
}

fn default_source_dir() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn run_cli(cli: Cli) -> Result<(), ImeError> {
    match cli.command {
        Commands::Install {
            install_dir,
            source_dir,
        } => {
            let opts = InstallOptions {
                install_dir: install_dir.unwrap_or_else(default_install_dir),
                source_dir: source_dir.unwrap_or_else(default_source_dir),
            };
            let privileges = WinPrivilegeChecker;
            let mut registrar = WinSystemRegistrar;
            run_install(&opts, &privileges, &mut registrar)?;
            println!("PinyinInput installed to {}", opts.install_dir.display());
            Ok(())
        }
        Commands::Uninstall {
            install_dir,
            purge_user_data,
        } => {
            let opts = UninstallOptions {
                install_dir: install_dir.unwrap_or_else(default_install_dir),
                user_data_dir: default_user_data_dir(),
                purge_user_data,
            };
            let privileges = WinPrivilegeChecker;
            let mut registrar = WinSystemRegistrar;
            run_uninstall(&opts, &privileges, &mut registrar)?;
            println!("PinyinInput uninstalled cleanly.");
            Ok(())
        }
        Commands::Status { json } => {
            let report = collect_status(&default_install_dir(), &default_user_data_dir());
            if json {
                let encoded = serde_json::to_string_pretty(&report).map_err(|err| {
                    ImeError::StorageIoFailure(format!("failed to serialize StatusReport: {err}"))
                })?;
                println!("{encoded}");
            } else {
                println!("{}", format_human_status(&report));
            }
            Ok(())
        }
        Commands::ImportDict { path } => {
            let user_dir = default_user_data_dir();
            fs::create_dir_all(&user_dir).map_err(|err| {
                ImeError::StorageIoFailure(format!(
                    "failed to create user data dir {}: {err}",
                    user_dir.display()
                ))
            })?;
            let db_path = user_dir.join("user_lexicon.db");
            let store = UserLexiconStore::open(&db_path)?;
            let stats = store.import_user_lexicon(&path)?;
            println!(
                "Imported {} rows (skipped {} malformed).",
                stats.imported_rows, stats.skipped_malformed
            );
            Ok(())
        }
        Commands::ExportDict { path } => {
            let user_dir = default_user_data_dir();
            fs::create_dir_all(&user_dir).map_err(|err| {
                ImeError::StorageIoFailure(format!(
                    "failed to create user data dir {}: {err}",
                    user_dir.display()
                ))
            })?;
            let db_path = user_dir.join("user_lexicon.db");
            let store = UserLexiconStore::open(&db_path)?;
            let stats = store.export_user_lexicon(&path)?;
            println!(
                "Exported {} rows to {}.",
                stats.exported_rows,
                path.display()
            );
            Ok(())
        }
        Commands::Settings => {
            let cfg_path = default_user_data_dir().join("config.toml");
            run_settings_gui(&cfg_path)
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run_cli(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("pinyin_ctl error ({}): {err}", err.error_id());
            ExitCode::FAILURE
        }
    }
}
