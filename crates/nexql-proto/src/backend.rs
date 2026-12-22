// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Async backends injected by the binary (avoids nexql-tools → nexql-proto).

use async_trait::async_trait;
use serde_json::Value;

use crate::cancel::CallHandle;

/// MCP tool hints for clients (readOnlyHint, destructiveHint, …).
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ToolDescriptor {
    pub name: String,
    /// Short human name; left out of `tools/list` when empty.
    pub title: String,
    pub description: String,
    pub input_schema: Value,
    pub annotations: Option<ToolAnnotations>,
    /// Schema of `structuredContent` on success.
    pub output_schema: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct ToolCallResult {
    pub text: String,
    pub structured: Option<Value>,
    pub is_error: bool,
}

/// JSON-RPC failure with an MCP/protocol error code.
#[derive(Debug, Clone)]
pub struct RpcFailure {
    pub code: i32,
    pub message: String,
}

#[async_trait]
pub trait ToolBackend: Send + Sync {
    async fn list_tools(&self) -> Vec<ToolDescriptor>;
    async fn call_tool(&self, name: &str, arguments: Value) -> ToolCallResult;

    /// Whether [`Self::call_tool`] knows `name`, listed or not. MCP 2026-07-28
    /// answers an unknown tool with a protocol error instead of a result.
    fn has_tool(&self, _name: &str) -> bool {
        true
    }

    /// [`Self::call_tool`] for a request the client can cancel. A backend
    /// that does long work overrides this to stop it; the response of a
    /// cancelled request is not sent either way.
    async fn call_tool_cancellable(
        &self,
        name: &str,
        arguments: Value,
        _handle: CallHandle,
    ) -> ToolCallResult {
        self.call_tool(name, arguments).await
    }
}

#[async_trait]
pub trait ResourceBackend: Send + Sync {
    async fn list_resources(&self, cursor: Option<String>) -> Result<Value, RpcFailure>;
    async fn read_resource(&self, uri: &str) -> Result<Value, RpcFailure>;
    fn list_templates(&self) -> Value;
}

#[async_trait]
pub trait PromptBackend: Send + Sync {
    async fn list_prompts(&self) -> Value;
    async fn get_prompt(&self, name: &str, arguments: Value) -> Result<Value, RpcFailure>;
}

#[async_trait]
pub trait CompletionBackend: Send + Sync {
    async fn complete(&self, params: Value) -> Result<Value, RpcFailure>;
}

#[derive(Debug, Clone, Default)]
pub struct ClientCapabilities {
    pub elicitation: bool,
    pub roots: bool,
    pub sampling: bool,
}

#[async_trait]
pub trait ClientRequester: Send + Sync {
    fn client_capabilities(&self) -> ClientCapabilities;
    async fn request_elicitation(
        &self,
        prompt: &str,
        requested_schema: Value,
    ) -> Result<Value, String>;
    async fn request_roots(&self) -> Result<Vec<Value>, String>;
}
