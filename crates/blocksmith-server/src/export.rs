//! Disk-backed build exporter used by the MCP server.

use crate::coordinator::BuildSession;
use blocksmith_harness::litematic_io::{write_json, write_litematic, SnapshotLayout};
use blocksmith_harness::tools::BuildExporter;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

pub struct DirectoryExporter {
    dir: String,
    build: Arc<BuildSession>,
}

impl DirectoryExporter {
    pub fn for_build(dir: impl Into<String>, build: Arc<BuildSession>) -> Self {
        Self {
            dir: dir.into(),
            build,
        }
    }
}

impl BuildExporter for DirectoryExporter {
    fn export(
        &self,
        litematic: bool,
        name: &str,
        layout: &SnapshotLayout,
    ) -> Result<Value, String> {
        let extension = if litematic { ".litematic" } else { ".json" };
        let path = Path::new(&self.dir).join(format!("{name}{extension}"));
        if litematic {
            write_litematic(&path, name, layout)?;
        } else {
            write_json(&path, name, layout)?;
        }
        self.build
            .handle()
            .record_activity()
            .map_err(|error| error.to_string())?;
        Ok(json!({
            "path": path.display().to_string(),
            "session_id": self.build.id(),
        }))
    }
}
