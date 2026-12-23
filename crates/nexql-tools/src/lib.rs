// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Tool catalog and executors.
//!
//! Tools return typed results; the protocol layer serializes them.
//! This crate must NOT depend on `nexql-proto`.

mod add_database;
pub mod approval;
pub mod audit;
pub mod cancel;
pub mod catalog_guard;
pub mod cell_json;
pub mod completions;
pub mod critique;
pub mod custom;
pub mod dba_guard;
pub mod detect;
pub mod elicitation;
pub mod error;
pub mod exec;
pub mod export;
mod fit;
pub mod format;
mod output_schema;
mod params;
pub mod password_page;
pub mod plan;
pub mod prompts;
pub mod registry;
pub mod resolve;
pub mod resources;
pub mod schema;
pub mod schema_diff;
pub mod session;
pub mod sql;
mod stateless;
pub mod write;

pub use completions::{CompletionResult, CompletionsProvider};
pub use custom::{CUSTOM_TOOL_HINTS, CustomTool, CustomToolSpec, CustomTools};
pub use detect::{ConnectionDetector, DetectedCandidate};
pub use elicitation::{ConfirmationOutcome, ElicitationRequester};
pub use error::{ErrorCode, ToolError};
pub use exec::{ToolOutcome, ToolRouter};
pub use password_page::{OpenedPage, PasswordForm, PasswordPage, SubmitPassword};
pub use prompts::{PromptCatalog, PromptError, PromptGetResult, PromptInfo};
pub use registry::{RENAMED, RenamedTool, ToolHints, ToolName, ToolProfile, renamed};
pub use resources::{
    McpResource, ResourceError, ResourceListResult, ResourceProvider, ResourceReadResult,
    decode_cursor, encode_cursor_state, parse_uri,
};
pub use schema::{
    ToolSpec, active_tools, generate_mermaid_diagram_for_path, generate_mermaid_erd_for_object,
    phase2_catalog_tools, phase3_index_tools, phase4_tools, phase4b_tools, phase9_write_tools,
    tools_for_profile,
};
pub use session::{
    CheckoutTarget, ConnectionInfo, ConnectionPolicy, ScopedContext, ToolSession,
    default_index_root, policy_from_profile,
};
pub use stateless::stateless_specs;
