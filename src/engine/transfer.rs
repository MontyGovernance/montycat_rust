//! Keyspace export and import with the export file on this machine.
//!
//! The engine writes and reads export files in its own exports directory;
//! these calls move them with the engine's `export-download` and
//! `export-upload` requests, so callers never touch the server's disk. Every
//! step is an ordinary request with one reply. Requires the superowner.

use super::structure::Engine;
use crate::errors::MontycatClientError;
use serde_json::Value;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// Bytes per upload request, at most (a longer line is sent whole).
const UPLOAD_CHUNK: usize = 4 * 1024 * 1024;

fn parse(reply: Option<Vec<u8>>) -> Result<Value, MontycatClientError> {
    let bytes = reply.ok_or_else(|| {
        MontycatClientError::ClientEngineError("the engine did not answer".to_owned())
    })?;
    serde_json::from_slice(&bytes)
        .map_err(|error| MontycatClientError::ClientValueParsingError(error.to_string()))
}

fn encode(value: &Value) -> Option<Vec<u8>> {
    serde_json::to_vec(value).ok()
}

fn failure(message: String) -> Option<Vec<u8>> {
    encode(&serde_json::json!({ "status": false, "payload": null, "error": message }))
}

fn io_error(context: &str, error: std::io::Error) -> MontycatClientError {
    MontycatClientError::ClientGenericError(format!("{context}: {error}"))
}

/// A name for the server-side upload that no other upload will use.
fn upload_name() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0);
    format!(
        "upload.{millis}.{:x}{:x}.mcx",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

impl Engine {
    async fn raw(&self, command: Vec<String>) -> Result<Value, MontycatClientError> {
        parse(self.execute_governance_command(command).await?)
    }

    fn store_name(&self, store: Option<&str>) -> Result<String, MontycatClientError> {
        store
            .map(str::to_owned)
            .or_else(|| self.store.clone())
            .ok_or(MontycatClientError::ClientStoreNotSet)
    }

    /// Exports `keyspace` and saves it to the local file `path`, which must not
    /// exist. The server's copy is removed afterwards.
    ///
    /// Returns the export reply (`file`, `count`, `bytes`, `sha256`) with
    /// `saved_to` added, or the first failed reply.
    pub async fn export_keyspace(
        &self,
        keyspace: &str,
        path: &Path,
        no_freeze: bool,
        store: Option<&str>,
    ) -> Result<Option<Vec<u8>>, MontycatClientError> {
        self.export_to_file(Some(keyspace), path, no_freeze, store)
            .await
    }

    /// Exports every keyspace of a store to the local file `path`. The reply
    /// lists each keyspace under `keyspaces`.
    pub async fn export_store(
        &self,
        path: &Path,
        no_freeze: bool,
        store: Option<&str>,
    ) -> Result<Option<Vec<u8>>, MontycatClientError> {
        self.export_to_file(None, path, no_freeze, store).await
    }

    /// Imports every keyspace in the local export file `path`, each under its
    /// own name. Other keyspaces of the store are kept.
    pub async fn import_store(
        &self,
        path: &Path,
        allow_dangling: bool,
        store: Option<&str>,
    ) -> Result<Option<Vec<u8>>, MontycatClientError> {
        self.import_from_file(None, path, allow_dangling, store)
            .await
    }

    async fn export_to_file(
        &self,
        keyspace: Option<&str>,
        path: &Path,
        no_freeze: bool,
        store: Option<&str>,
    ) -> Result<Option<Vec<u8>>, MontycatClientError> {
        if path.exists() {
            return Ok(failure(format!("{} already exists", path.display())));
        }
        let mut command = vec![
            "export".to_owned(),
            "store".to_owned(),
            self.store_name(store)?,
        ];
        if let Some(keyspace) = keyspace {
            command.extend(["keyspace".to_owned(), keyspace.to_owned()]);
        }
        if no_freeze {
            command.push("no-freeze".to_owned());
        }
        let mut exported = self.raw(command).await?;
        if exported["status"] != true {
            return Ok(encode(&exported));
        }
        let name = exported["payload"]["file"]
            .as_str()
            .and_then(|file| Path::new(file).file_name())
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                MontycatClientError::ClientEngineError("the engine named no export file".into())
            })?
            .to_owned();

        let partial = path.with_extension("mcx.partial");
        let result = self.download(&name, &partial).await;
        let result = match result {
            Ok(None) => tokio::fs::rename(&partial, path)
                .await
                .map(|_| None)
                .map_err(|error| io_error("saving the export", error)),
            other => other,
        };
        let _ = tokio::fs::remove_file(&partial).await;
        let _ = self
            .raw(vec!["export-remove".into(), "file".into(), name])
            .await;
        if let Some(failed) = result? {
            return Ok(encode(&failed));
        }
        exported["payload"]["saved_to"] = Value::String(path.display().to_string());
        Ok(encode(&exported))
    }

    /// Downloads `name` to `partial`. Returns a failed reply, if any.
    async fn download(
        &self,
        name: &str,
        partial: &Path,
    ) -> Result<Option<Value>, MontycatClientError> {
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // Raw database contents: readable by this user only.
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options
            .open(partial)
            .await
            .map_err(|error| io_error("creating the export file", error))?;
        let mut offset: u64 = 0;
        loop {
            let chunk = self
                .raw(vec![
                    "export-download".into(),
                    "file".into(),
                    name.to_owned(),
                    "offset".into(),
                    offset.to_string(),
                ])
                .await?;
            if chunk["status"] != true {
                return Ok(Some(chunk));
            }
            let data = chunk["payload"]["data"].as_str().unwrap_or_default();
            file.write_all(data.as_bytes())
                .await
                .map_err(|error| io_error("writing the export file", error))?;
            if chunk["payload"]["done"] == true {
                break;
            }
            offset = chunk["payload"]["next"].as_u64().unwrap_or(offset);
        }
        file.flush()
            .await
            .map_err(|error| io_error("writing the export file", error))?;
        Ok(None)
    }

    /// Replaces `keyspace` with the local export file `path`. The engine checks
    /// the whole file before changing anything; the server's copy is removed
    /// afterwards.
    ///
    /// Returns the import reply, or the first failed reply.
    pub async fn import_keyspace(
        &self,
        keyspace: &str,
        path: &Path,
        allow_dangling: bool,
        store: Option<&str>,
    ) -> Result<Option<Vec<u8>>, MontycatClientError> {
        self.import_from_file(Some(keyspace), path, allow_dangling, store)
            .await
    }

    async fn import_from_file(
        &self,
        keyspace: Option<&str>,
        path: &Path,
        allow_dangling: bool,
        store: Option<&str>,
    ) -> Result<Option<Vec<u8>>, MontycatClientError> {
        let store = self.store_name(store)?;
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|error| io_error("opening the export file", error))?;
        let name = upload_name();
        let result = async {
            if let Some(failed) = self.upload(file, &name).await? {
                return Ok(failed);
            }
            let mut command = vec!["import".to_owned(), "store".to_owned(), store];
            if let Some(keyspace) = keyspace {
                command.extend(["keyspace".to_owned(), keyspace.to_owned()]);
            }
            command.extend(["file".to_owned(), name.clone()]);
            if allow_dangling {
                command.push("allow-dangling".to_owned());
            }
            self.raw(command).await
        }
        .await;
        let _ = self
            .raw(vec!["export-remove".into(), "file".into(), name])
            .await;
        Ok(encode(&result?))
    }

    /// Uploads `file` as `name`. Returns a failed reply, if any.
    async fn upload(
        &self,
        file: tokio::fs::File,
        name: &str,
    ) -> Result<Option<Value>, MontycatClientError> {
        let mut reader = BufReader::new(file);
        let mut offset: u64 = 0;
        let mut chunk = String::new();
        let mut at_end = false;
        while !at_end {
            chunk.clear();
            while chunk.len() < UPLOAD_CHUNK {
                let read = reader
                    .read_line(&mut chunk)
                    .await
                    .map_err(|error| io_error("reading the export file", error))?;
                if read == 0 {
                    at_end = true;
                    break;
                }
            }
            let mut command = vec![
                "export-upload".to_owned(),
                "file".to_owned(),
                name.to_owned(),
                "offset".to_owned(),
                offset.to_string(),
                "data".to_owned(),
                chunk.clone(),
            ];
            if at_end {
                command.push("final".to_owned());
            }
            let reply = self.raw(command).await?;
            if reply["status"] != true {
                return Ok(Some(reply));
            }
            offset = reply["payload"]["size"].as_u64().unwrap_or(offset);
        }
        Ok(None)
    }
}
