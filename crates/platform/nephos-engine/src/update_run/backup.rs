//! Database backup for an update run: `pg_dump -Fc`, the format of deploy/backup.sh.

use std::os::unix::fs::OpenOptionsExt;
use std::process::Stdio;

use serde_json::json;
use tokio::{fs, io::AsyncReadExt, process::Command};
use uuid::Uuid;

use super::{Config, Detail};

/// Magic bytes at the start of every custom-format archive.
const MAGIC: &[u8] = b"PGDMP";

/// Dump into `<backup_dir>/nephos-preupdate-<run id>.dump`. The name does not
/// match backup.sh's retention pattern, so the scheduled backups never prune it.
/// The archive appears only when complete: dump to a temporary file, check it,
/// then rename.
pub(super) async fn take(config: &Config, run: Uuid) -> Result<Detail, Detail> {
    let fail = |what: &str, e: &dyn std::fmt::Display| Detail::new(format!("{what}: {e}"));
    let temporary = config.backup_dir.join(format!(".nephos-backup.{run}"));
    let archive = config
        .backup_dir
        .join(format!("nephos-preupdate-{run}.dump"));
    // Pre-create the temp file 0600 so pg_dump can never write it world-readable,
    // even for the window between creation and the first chmod. pg_dump opens the
    // path with fopen("wb"), which truncates an existing file and keeps its mode,
    // so the file stays 0600 for the whole dump and is renamed into place only
    // after the PGDMP header check.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|e| fail("cannot create backup file", &e))?;
    let result = async {
        let output = Command::new(&config.pg_dump)
            .arg("-Fc")
            .arg("-f")
            .arg(&temporary)
            .envs(connection_env(&config.database_url)?)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| fail("cannot run pg_dump", &e))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(Detail::new(format!(
                "pg_dump failed ({}): {}",
                output.status,
                stderr.trim()
            )));
        }
        let mut head = [0_u8; 5];
        let mut file = fs::File::open(&temporary)
            .await
            .map_err(|e| fail("backup file missing", &e))?;
        file.read_exact(&mut head)
            .await
            .map_err(|e| fail("backup file unreadable", &e))?;
        if head != MAGIC {
            return Err(Detail::new("backup file is not a pg_dump archive"));
        }
        fs::rename(&temporary, &archive)
            .await
            .map_err(|e| fail("cannot store backup", &e))?;
        let size = fs::metadata(&archive).await.map_or(0, |m| m.len());
        Ok(
            Detail::new(format!("backup written to {}", archive.display()))
                .with("path", json!(archive))
                .with("bytes", json!(size)),
        )
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(&temporary).await;
    }
    result
}

/// `pg_dump` reads `PG*` variables, not a URL in `PGDATABASE`. They also keep
/// the password out of the process arguments.
fn connection_env(url: &str) -> Result<Vec<(&'static str, String)>, Detail> {
    let url = reqwest::Url::parse(url).map_err(|_| Detail::new("database URL is not valid"))?;
    let mut env = Vec::new();
    let mut put = |name, value: String| {
        if !value.is_empty() {
            env.push((name, decode(&value)));
        }
    };
    put("PGHOST", url.host_str().unwrap_or_default().to_owned());
    put(
        "PGPORT",
        url.port().map(|p| p.to_string()).unwrap_or_default(),
    );
    put("PGUSER", url.username().to_owned());
    put("PGPASSWORD", url.password().unwrap_or_default().to_owned());
    put("PGDATABASE", url.path().trim_start_matches('/').to_owned());
    for (key, value) in url.query_pairs() {
        if key == "sslmode" {
            put("PGSSLMODE", value.into_owned());
        }
    }
    Ok(env)
}

/// Undo the percent-encoding of a URL component; a bad escape stays as typed.
fn decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok());
        match (bytes[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
