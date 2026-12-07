// File and directory payloads: the file query, the write request, the
// file response and directory listings. New file, split from wire.rs.

use serde::{Deserialize, Serialize};

/// Represents file query.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileQuery {
    pub(crate) path: String,
    pub(crate) project_id: Option<String>,
    pub(crate) session_id: Option<String>,
}

/// Represents the write file request payload.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WriteFileRequest {
    pub(crate) path: String,
    pub(crate) content: String,
    pub(crate) base_hash: Option<String>,
    #[serde(default)]
    pub(crate) overwrite: bool,
    pub(crate) project_id: Option<String>,
    pub(crate) session_id: Option<String>,
}

/// Represents the file response payload.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileResponse {
    pub(crate) path: String,
    pub(crate) content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) content_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mtime_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) language: Option<String>,
}

/// Enumerates file system entry kinds.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum FileSystemEntryKind {
    Directory,
    File,
}

/// Represents directory entry.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DirectoryEntry {
    pub(crate) kind: FileSystemEntryKind,
    pub(crate) name: String,
    pub(crate) path: String,
}

/// Represents the directory response payload.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DirectoryResponse {
    pub(crate) entries: Vec<DirectoryEntry>,
    pub(crate) name: String,
    pub(crate) path: String,
}
