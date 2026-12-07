// Instruction search: the query, document kinds and relations, the
// response with its matches and root paths, and the internal document and
// graph the search builds. New file, split from wire.rs.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

/// Represents instruction search query.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstructionSearchQuery {
    pub(crate) q: String,
    pub(crate) session_id: String,
}

/// Enumerates instruction document kinds.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum InstructionDocumentKind {
    RootInstruction,
    CommandInstruction,
    ReviewerInstruction,
    RulesInstruction,
    SkillInstruction,
    ReferencedInstruction,
}

/// Defines the instruction relation variants.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum InstructionRelation {
    MarkdownLink,
    FileReference,
    DirectoryDiscovery,
}

/// Represents the instruction search response payload.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstructionSearchResponse {
    pub(crate) matches: Vec<InstructionSearchMatch>,
    pub(crate) query: String,
    pub(crate) workdir: String,
}

/// Represents instruction search match.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstructionSearchMatch {
    pub(crate) line: usize,
    pub(crate) path: String,
    pub(crate) root_paths: Vec<InstructionRootPath>,
    pub(crate) text: String,
}

/// Represents instruction root path.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstructionRootPath {
    pub(crate) root_kind: InstructionDocumentKind,
    pub(crate) root_path: String,
    pub(crate) steps: Vec<InstructionPathStep>,
}

/// Represents instruction path step.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstructionPathStep {
    pub(crate) excerpt: String,
    pub(crate) from_path: String,
    pub(crate) line: usize,
    pub(crate) relation: InstructionRelation,
    pub(crate) to_path: String,
}

/// Represents instruction document internal.
#[derive(Clone, Debug)]
pub(crate) struct InstructionDocumentInternal {
    pub(crate) kind: InstructionDocumentKind,
    pub(crate) lines: Vec<String>,
    pub(crate) path: PathBuf,
}

/// Represents instruction search graph.
#[derive(Clone, Debug, Default)]
pub(crate) struct InstructionSearchGraph {
    pub(crate) documents: HashMap<String, InstructionDocumentInternal>,
    pub(crate) incoming: HashMap<String, Vec<InstructionPathStep>>,
}
