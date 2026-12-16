//! Consistent SQLite backup, verification and restore into a fresh location.
//!
//! The backup uses SQLite's online backup API, so committed WAL contents are
//! included without copying a half-written database file. A restore never
//! overwrites an existing database: the caller chooses a new destination
//! generation, verifies it, then switches the active pointer explicitly.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{backup::Backup, Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::error::{io_error, LifecycleError};
use crate::manager::sha256_file;
use crate::model::{now_millis, SCHEMA};
use crate::store::{copy_file_durable, write_json_atomic};

pub const BACKUP_MANIFEST_FILE: &str = "backup-manifest.json";
pub const BACKUP_DATABASE_FILE: &str = "localreel.db";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableCount {
    pub name: String,
    pub rows: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqliteBackupManifest {
    pub schema: u32,
    pub created_at: u64,
    pub source_db: String,
    pub database_file: String,
    pub bytes: u64,
    pub sha256: String,
    pub integrity_check: String,
    pub tables: Vec<TableCount>,
}

#[derive(Debug, Clone)]
pub struct BackupReport {
    pub directory: PathBuf,
    pub manifest: SqliteBackupManifest,
}

fn db_error(context: &str, error: impl std::fmt::Display) -> LifecycleError {
    LifecycleError::Database {
        context: context.to_string(),
        message: error.to_string(),
    }
}

fn table_counts(connection: &Connection) -> Result<Vec<TableCount>, LifecycleError> {
    let mut statement = connection
        .prepare(
            "SELECT name FROM sqlite_master \
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .map_err(|error| db_error("listing tables", error))?;
    let names: Vec<String> = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| db_error("listing tables", error))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| db_error("listing tables", error))?;
    drop(statement);
    let mut tables = Vec::with_capacity(names.len());
    for name in names {
        let escaped = name.replace('"', "\"\"");
        let sql = format!("SELECT COUNT(*) FROM \"{escaped}\"");
        let rows: i64 = connection
            .query_row(&sql, [], |row| row.get(0))
            .map_err(|error| db_error(&format!("counting table {name}"), error))?;
        tables.push(TableCount {
            name,
            rows: rows.max(0) as u64,
        });
    }
    Ok(tables)
}

fn integrity_check(connection: &Connection) -> Result<String, LifecycleError> {
    let result: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|error| db_error("running integrity_check", error))?;
    Ok(result)
}

fn inspect_database(path: &Path) -> Result<(String, Vec<TableCount>), LifecycleError> {
    // FTS5 integrity checks can issue writes even when checking a valid index.
    // Inspect exactly the archived bytes in a private directory, ignoring any
    // unrelated WAL files beside the archive. Never open the archive for writes.
    let scratch =
        tempfile::tempdir().map_err(|e| io_error("creating verification directory", e))?;
    let copy = scratch.path().join(BACKUP_DATABASE_FILE);
    let mut input = fs::File::open(path).map_err(|e| io_error("opening archive", e))?;
    let mut output =
        fs::File::create(&copy).map_err(|e| io_error("creating inspection copy", e))?;
    std::io::copy(&mut input, &mut output).map_err(|e| io_error("copying archived database", e))?;
    drop(output);
    let connection = Connection::open_with_flags(&copy, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|error| db_error(&format!("opening {}", path.display()), error))?;
    let integrity = integrity_check(&connection)?;
    let tables = if integrity == "ok" {
        table_counts(&connection)?
    } else {
        Vec::new()
    };
    Ok((integrity, tables))
}

/// Create a consistent backup of `source_db` under `destination_dir`.
///
/// The destination must be empty or absent. The source database is opened
/// read-only and never modified; no WAL/SHM files are copied by hand.
pub fn backup_sqlite(
    source_db: &Path,
    destination_dir: &Path,
) -> Result<BackupReport, LifecycleError> {
    if !source_db.is_file() {
        return Err(LifecycleError::Io {
            context: format!("backing up {}", source_db.display()),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "source database does not exist",
            ),
        });
    }
    if destination_dir.exists() {
        let empty = fs::read_dir(destination_dir)
            .map_err(|error| io_error(format!("reading {}", destination_dir.display()), error))?
            .next()
            .is_none();
        if !empty {
            return Err(LifecycleError::UnsafePath(format!(
                "backup destination {} is not empty",
                destination_dir.display()
            )));
        }
    }
    fs::create_dir_all(destination_dir).map_err(|error| {
        io_error(
            format!("creating backup directory {}", destination_dir.display()),
            error,
        )
    })?;
    let database_path = destination_dir.join(BACKUP_DATABASE_FILE);
    if database_path.exists() {
        return Err(LifecycleError::UnsafePath(format!(
            "backup database {} already exists",
            database_path.display()
        )));
    }

    let result = (|| -> Result<SqliteBackupManifest, LifecycleError> {
        let source = Connection::open_with_flags(source_db, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| db_error("opening source database read-only", error))?;
        source
            .busy_timeout(Duration::from_secs(10))
            .map_err(|error| db_error("setting busy timeout", error))?;
        let mut destination = Connection::open(&database_path)
            .map_err(|error| db_error("creating backup database", error))?;
        {
            let backup = Backup::new(&source, &mut destination)
                .map_err(|error| db_error("starting SQLite online backup", error))?;
            backup
                .run_to_completion(100, Duration::from_millis(5), None)
                .map_err(|error| db_error("running SQLite online backup", error))?;
        }
        drop(destination);
        drop(source);

        let (integrity, tables) = inspect_database(&database_path)?;
        if integrity != "ok" {
            return Err(LifecycleError::Database {
                context: "verifying fresh backup".into(),
                message: format!("integrity_check returned {integrity:?}"),
            });
        }
        let metadata = fs::metadata(&database_path)
            .map_err(|error| io_error(format!("checking {}", database_path.display()), error))?;
        let manifest = SqliteBackupManifest {
            schema: SCHEMA,
            created_at: now_millis(),
            source_db: source_db.display().to_string(),
            database_file: BACKUP_DATABASE_FILE.to_string(),
            bytes: metadata.len(),
            sha256: sha256_file(&database_path)?,
            integrity_check: integrity,
            tables,
        };
        write_json_atomic(
            &destination_dir.join(BACKUP_MANIFEST_FILE),
            &manifest,
            "writing backup manifest",
        )?;
        Ok(manifest)
    })();

    match result {
        Ok(manifest) => Ok(BackupReport {
            directory: destination_dir.to_path_buf(),
            manifest,
        }),
        Err(error) => {
            let _ = fs::remove_file(&database_path);
            let _ = fs::remove_file(destination_dir.join(BACKUP_MANIFEST_FILE));
            Err(error)
        }
    }
}

fn read_manifest(directory: &Path) -> Result<SqliteBackupManifest, LifecycleError> {
    let path = directory.join(BACKUP_MANIFEST_FILE);
    let manifest: SqliteBackupManifest = crate::store::read_json(&path)?.ok_or_else(|| {
        LifecycleError::UnsafePath(format!("backup manifest {} is missing", path.display()))
    })?;
    if manifest.schema != SCHEMA {
        return Err(LifecycleError::InvalidManifest(
            "unsupported backup manifest schema".into(),
        ));
    }
    if manifest.database_file != BACKUP_DATABASE_FILE {
        return Err(LifecycleError::InvalidManifest(
            "backup database file name is not the expected localreel.db".into(),
        ));
    }
    Ok(manifest)
}

/// Verify the manifest, byte digest, SQLite integrity and table counts of a
/// backup directory.
pub fn verify_backup(directory: &Path) -> Result<SqliteBackupManifest, LifecycleError> {
    let manifest = read_manifest(directory)?;
    let database_path = directory.join(&manifest.database_file);
    let metadata = fs::metadata(&database_path)
        .map_err(|error| io_error(format!("checking {}", database_path.display()), error))?;
    if metadata.len() != manifest.bytes {
        return Err(LifecycleError::PayloadMismatch {
            path: database_path.display().to_string(),
            expected: format!("{} bytes", manifest.bytes),
            actual: format!("{} bytes", metadata.len()),
        });
    }
    let actual_hash = sha256_file(&database_path)?;
    if actual_hash != manifest.sha256 {
        return Err(LifecycleError::PayloadMismatch {
            path: database_path.display().to_string(),
            expected: manifest.sha256.clone(),
            actual: actual_hash,
        });
    }
    let (integrity, tables) = inspect_database(&database_path)?;
    if integrity != manifest.integrity_check || integrity != "ok" {
        return Err(LifecycleError::Database {
            context: "verifying backup".into(),
            message: format!(
                "integrity_check returned {integrity:?}, manifest expected {:?}",
                manifest.integrity_check
            ),
        });
    }
    if tables != manifest.tables {
        return Err(LifecycleError::Database {
            context: "verifying backup".into(),
            message: "table row counts differ from the backup manifest".into(),
        });
    }
    Ok(manifest)
}

/// Restore a verified backup into a fresh database path. Existing targets are
/// never overwritten; choose a new generation directory instead.
pub fn restore_sqlite(
    backup_dir: &Path,
    destination_db: &Path,
) -> Result<SqliteBackupManifest, LifecycleError> {
    let manifest = verify_backup(backup_dir)?;
    if destination_db.exists() {
        return Err(LifecycleError::UnsafePath(format!(
            "refusing to overwrite existing database {}; restore into a new data generation",
            destination_db.display()
        )));
    }
    let source = backup_dir.join(&manifest.database_file);
    copy_file_durable(&source, destination_db)?;
    let restored_hash = sha256_file(destination_db)?;
    if restored_hash != manifest.sha256 {
        let _ = fs::remove_file(destination_db);
        return Err(LifecycleError::PayloadMismatch {
            path: destination_db.display().to_string(),
            expected: manifest.sha256.clone(),
            actual: restored_hash,
        });
    }
    let (integrity, tables) = inspect_database(destination_db)?;
    if integrity != "ok" || tables != manifest.tables {
        let _ = fs::remove_file(destination_db);
        return Err(LifecycleError::Database {
            context: "verifying restored database".into(),
            message: format!(
                "integrity_check returned {integrity:?}; restored rows differ from manifest"
            ),
        });
    }
    Ok(manifest)
}
