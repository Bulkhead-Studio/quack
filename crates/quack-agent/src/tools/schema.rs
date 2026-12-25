// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::sync::Arc;

use adk_core::{AdkError, ErrorCategory, ErrorComponent, Result as AdkResult, Tool, ToolContext, async_trait};
use adk_tool::FunctionTool;
use serde_json::Value;


pub(super) fn tool_err(msg: impl Into<String>) -> AdkError {
    AdkError::new(
        ErrorComponent::Tool,
        ErrorCategory::InvalidInput,
        "quack.tool.invalid_input",
        msg,
    )
}



/// Thin adapter attaching an explicit Gemini-safe JSON Schema `Value` to an `adk_tool::FunctionTool`.
pub(super) struct SchemaFunctionTool {
    inner: FunctionTool,
    schema: Value,
}

#[async_trait]
impl Tool for SchemaFunctionTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn parameters_schema(&self) -> Option<Value> {
        Some(self.schema.clone())
    }
    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }
    fn is_concurrency_safe(&self) -> bool {
        self.inner.is_concurrency_safe()
    }
    async fn execute(&self, ctx: Arc<dyn ToolContext>, args: Value) -> AdkResult<Value> {
        self.inner.execute(ctx, args).await
    }
}

pub(super) trait FunctionToolSchemaExt {
    fn with_parameters_schema_value(self, schema: Value) -> SchemaFunctionTool;
}

impl FunctionToolSchemaExt for FunctionTool {
    fn with_parameters_schema_value(self, schema: Value) -> SchemaFunctionTool {
        SchemaFunctionTool { inner: self, schema }
    }
}

