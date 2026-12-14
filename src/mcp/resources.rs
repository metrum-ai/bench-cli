// Copyright (c) 2026 Metrum AI, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::{invalid, io_error, rows, Config, Context, Result, Server, FILES};
use base64::Engine;
use parquet::file::reader::{FileReader, SerializedFileReader};
use parquet::record::Field;
use rmcp::model::*;
use rmcp::service::SubscriptionContext;
use std::path::{Path, PathBuf};
use tokio::sync::broadcast;

pub(super) const STATUS: &str = "status.json";
const TABLES: [&str; 6] = [
    "request",
    "summary",
    "provenance",
    "sut",
    "telemetry",
    "sse_trace",
];

pub(super) const MAX_TABLES: u64 = TABLES.len() as u64;

fn split_uri(uri: &str) -> Result<(&str, &str)> {
    uri.strip_prefix("bench://runs/")
        .and_then(|s| s.split_once('/'))
        .ok_or_else(|| invalid("unknown resource"))
}

fn parquet_path(dir: &Path, id: &str, modality: &str, table: &str) -> PathBuf {
    dir.join("parquet")
        .join(table)
        .join(format!("modality={modality}"))
        .join(format!("run_id={id}"))
        .join("part-0.parquet")
}

impl Server {
    pub(super) fn list_resources(&self) -> ListResourcesResult {
        let mut resources = Vec::new();
        for (id, run) in &self.state.lock().unwrap().runs {
            let resource =
                |file: &str| Resource::new(format!("bench://runs/{id}/{file}"), file.to_owned());
            resources.push(resource(STATUS));
            for file in FILES {
                if run.dir.join(file).is_file() {
                    resources.push(resource(file));
                }
            }
            if run.parquet {
                for table in TABLES {
                    if parquet_path(&run.dir, id, run.modality, table).is_file() {
                        resources.push(resource(&format!("{table}.parquet")));
                    }
                }
            }
        }
        ListResourcesResult::with_all_items(resources)
    }

    pub(super) fn read_resource(&self, uri: String) -> Result<ReadResourceResponse> {
        let (id, file) = split_uri(&uri)?;
        let dir = self.dir(id)?;
        let content = if file == STATUS {
            ResourceContents::text(self.status(id)?.to_string(), uri)
                .with_mime_type("application/json")
        } else if FILES.contains(&file) && dir.join(file).is_file() {
            let mut out = String::new();
            for mut row in rows(&dir, file)? {
                self.config.redact(&mut row);
                out.push_str(&serde_json::to_string(&row).map_err(|_| io_error())?);
                out.push('\n');
            }
            ResourceContents::text(out, uri).with_mime_type("application/x-ndjson")
        } else {
            let table = file
                .strip_suffix(".parquet")
                .filter(|t| TABLES.contains(t))
                .ok_or_else(|| invalid("unknown resource"))?;
            let path = {
                let state = self.state.lock().unwrap();
                let run = state
                    .runs
                    .get(id)
                    .filter(|run| run.parquet)
                    .ok_or_else(|| invalid("unknown resource"))?;
                parquet_path(&dir, id, run.modality, table)
            };
            let bytes: bytes::Bytes = std::fs::read(path)
                .map_err(|_| invalid("unknown resource"))?
                .into();
            check_parquet(&self.config, bytes.clone())?;
            ResourceContents::blob(base64::engine::general_purpose::STANDARD.encode(bytes), uri)
                .with_mime_type("application/vnd.apache.parquet")
        };
        Ok(ReadResourceResult::new(vec![content]).into())
    }

    fn status_uri(&self, uri: &str) -> bool {
        split_uri(uri).is_ok_and(|(id, file)| file == STATUS && self.dir(id).is_ok())
    }

    pub(super) fn accepted(&self, request: &SubscriptionFilter) -> SubscriptionFilter {
        let uris = request
            .resource_subscriptions
            .iter()
            .flatten()
            .filter(|uri| self.status_uri(uri))
            .cloned()
            .collect::<Vec<_>>();
        SubscriptionFilter::builder()
            .resource_subscriptions(uris)
            .build()
    }

    pub(super) async fn listen(&self, context: SubscriptionContext) -> Result<()> {
        let mut updates = self.updates.subscribe();
        loop {
            tokio::select! {
                _ = context.cancelled() => return Ok(()),
                event = updates.recv() => match event {
                    Ok(uri) if context.accepted().resource_subscriptions.as_ref().is_some_and(|uris|uris.contains(&uri)) => {
                        if context.sink().notify_resource_updated(uri).await.is_err() {return Ok(());}
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                    _ => {}
                }
            }
        }
    }

    pub(super) fn subscribe(&self, uri: String, context: Context) -> Result<()> {
        if !self.status_uri(&uri) {
            return Err(invalid("unknown progress resource"));
        }
        let mut updates = self.updates.subscribe();
        let mut state = self.state.lock().unwrap();
        if state.subscriptions.contains_key(&uri) {
            return Ok(());
        }
        let subscribed = uri.clone();
        let task = tokio::spawn(async move {
            loop {
                match updates.recv().await {
                    Ok(uri) if uri == subscribed => {
                        if context
                            .peer
                            .notify_resource_updated(ResourceUpdatedNotificationParam::new(uri))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                    _ => {}
                }
            }
        });
        state.subscriptions.insert(uri, task.abort_handle());
        Ok(())
    }
}

// Binary resources cannot be text-redacted in place. Inspect decoded values,
// including nested JSON columns, before releasing the exact original file.
fn check_parquet(config: &Config, bytes: bytes::Bytes) -> Result<()> {
    let reader = SerializedFileReader::new(bytes).map_err(|_| io_error())?;
    for row in reader.get_row_iter(None).map_err(|_| io_error())? {
        for (_, field) in row.map_err(|_| io_error())?.into_columns() {
            let text = match &field {
                Field::Str(s) => s,
                Field::Bytes(b) => std::str::from_utf8(b.data()).map_err(|_| io_error())?,
                Field::Group(_) | Field::MapInternal(_) | Field::ListInternal(_) => {
                    return Err(io_error())
                }
                _ => continue,
            };
            if config.contains_secret(text) {
                return Err(invalid("binary resource requires redaction"));
            }
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
                let mut redacted = value.clone();
                config.redact(&mut redacted);
                if redacted != value {
                    return Err(invalid("binary resource requires redaction"));
                }
            }
        }
    }
    Ok(())
}
