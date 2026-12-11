use std::env;
use std::fs::TryLockError;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use crate::bootstrap;
use crate::db::{repo, Db};
use crate::error::{AppError, AppResult};
use crate::paths::Paths;
use crate::services::linker;

const HELP: &str = "Usage: longan sync [PROJECT_DIR]\n\nSynchronize a registered project and print the result as JSON.\nPROJECT_DIR defaults to the current directory. Quit the desktop app before syncing.";

pub fn run_cli() -> Option<ExitCode> {
    let mut args = env::args_os().skip(1);
    let command = args.next()?;
    let argument = args.next();
    let status = match (command.to_str(), argument.as_deref(), args.next()) {
        (Some("--help" | "-h"), None, None) => print_help(),
        (Some("sync"), Some(arg), None) if arg == "--help" || arg == "-h" => print_help(),
        (Some("sync"), path, None)
            if path.is_none_or(|path| !path.as_encoded_bytes().starts_with(b"-")) =>
        {
            match sync_project(path.map(Path::new)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("Longan sync failed: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!("Invalid arguments. {HELP}");
            ExitCode::from(2)
        }
    };
    Some(status)
}

fn print_help() -> ExitCode {
    println!("{HELP}");
    ExitCode::SUCCESS
}

fn sync_project(path: Option<&Path>) -> AppResult<()> {
    let config_file = bootstrap::config_file()?;
    let instance_lock = bootstrap::open_instance_lock(&config_file)?;
    match instance_lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err(AppError::Other(
                "Longan is in use. Quit the desktop app or wait for the other sync to finish, then retry."
                    .into(),
            ));
        }
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }

    let requested_path = match path {
        Some(path) => path.to_path_buf(),
        None => env::current_dir()?,
    };
    let project_path = requested_path.canonicalize().map_err(|error| {
        AppError::InvalidInput(format!(
            "cannot resolve project directory {}: {error}",
            requested_path.display()
        ))
    })?;
    if !project_path.is_dir() {
        return Err(AppError::InvalidInput(format!(
            "project path is not a directory: {}",
            project_path.display()
        )));
    }

    let paths = Paths::with_root(bootstrap::load_storage_root(&config_file)?);
    let db_file = paths.db_file();
    if !db_file.is_file() {
        return Err(AppError::NotFound(format!(
            "Longan database at {}. Set up Longan in the desktop app first.",
            db_file.display()
        )));
    }
    let db = Db::open(&db_file)?;
    let conn = db.conn.lock().unwrap();
    let mut projects = repo::list_projects(&conn)?.into_iter().filter(|project| {
        Path::new(&project.path).canonicalize().as_ref().ok() == Some(&project_path)
    });
    let project = projects.next().ok_or_else(|| {
        AppError::NotFound(format!("registered project at {}", project_path.display()))
    })?;
    if projects.next().is_some() {
        return Err(AppError::InvalidInput(format!(
            "multiple projects are registered at {}",
            project_path.display()
        )));
    }

    let report = linker::sync_project(&conn, &paths, project.id)?;
    if report.project_path_missing {
        return Err(AppError::NotFound(format!(
            "project directory at {}",
            project_path.display()
        )));
    }
    let json = serde_json::to_string(&report)
        .map_err(|error| AppError::Other(format!("cannot serialize sync report: {error}")))?;
    writeln!(io::stdout().lock(), "{json}")?;
    Ok(())
}
