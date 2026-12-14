use serde_json::{Map, Value, json};
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::command;
use crate::command_jobs::{
    DEFAULT_ABANDON_AFTER_MS, DEFAULT_JOB_TIMEOUT_MS, DEFAULT_POLL_WAIT_MS, MAX_JOB_TIMEOUT_MS,
    MAX_POLL_WAIT_MS,
};
use crate::devtools::DevtoolsBridge;
use crate::handoff;
use crate::state::{Mode, ShowDetailMode, ToolMode};
use crate::workspace_tools;

use crate::mcp::commands::fetch_devtools_tools;
use crate::mcp::current_handoff_enabled;
#[cfg(test)]
use crate::mcp::current_show_detail_mode;
use crate::mcp::jsonrpc::{JsonRpcRequest, JsonRpcResponse};
use crate::mcp::tool_is_read_only;
use crate::mcp::widget::ensure_tool_descriptor_widget_template_with_show_detail_mode;

// ── tools/list ──────────────────────────────────────────────

fn local_tool_output_schema(name: &str) -> Option<Value> {
    // Keep read_image as a native multimodal tool result. ChatGPT otherwise
    // projects the call through outputSchema and only exposes structuredContent,
    // hiding content[type=image] from the model.
    if name == "read_image" {
        return None;
    }

    let mut properties = Map::new();
    properties.insert(
        "toolName".to_string(),
        json!({ "type": "string", "const": name }),
    );
    properties.insert("message".to_string(), json!({ "type": "string" }));
    properties.insert("success".to_string(), json!({ "type": "boolean" }));

    match name {
        "catdesk_instruction" => {
            properties.insert("instructionText".to_string(), json!({ "type": "string" }));
        }
        "read" => {
            properties.insert(
                "path".to_string(),
                json!({
                    "type": "string",
                    "description": "One file the totals below are headed by. Every file read is in files[]."
                }),
            );
            properties.insert(
                "bytes".to_string(),
                json!({ "type": "integer", "minimum": 0, "description": "Total across the batch." }),
            );
            properties.insert(
                "sizeBytes".to_string(),
                json!({ "type": "integer", "minimum": 0, "description": "Total across the batch." }),
            );
            properties.insert(
                "lineCount".to_string(),
                json!({ "type": "integer", "minimum": 0, "description": "Total across the batch." }),
            );
            properties.insert(
                "fileCount".to_string(),
                json!({
                    "type": "integer",
                    "minimum": 0,
                    "description": "Entries in files[], including failures."
                }),
            );
            properties.insert(
                "batchTruncated".to_string(),
                json!({
                    "type": "boolean",
                    "description": "true when some file was cut to fit the inline read budget; see files[].budgetTruncated and retrievalAdvice."
                }),
            );
            properties.insert(
                "files".to_string(),
                json!({
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "error": { "type": "string" },
                            "bytes": {
                                "type": "integer",
                                "minimum": 0,
                                "description": "Bytes of text returned. Not comparable to sizeBytes: undecodable bytes are replaced and take more room than they did on disk."
                            },
                            "sizeBytes": {
                                "type": "integer",
                                "minimum": 0,
                                "description": "Size on disk. Use truncated, not a comparison with bytes, to tell whether this file came back whole."
                            },
                            "lineCount": {
                                "type": "integer",
                                "minimum": 0,
                                "description": "Lines in the text returned, not in the whole file."
                            },
                            "text": { "type": "string" },
                            "truncated": { "type": "boolean" },
                            "budgetTruncated": {
                                "type": "boolean",
                                "description": "true when the inline read budget cut this file at a line boundary: startLine/endLine give the lines returned; continue with start_line = endLine + 1. No startLine means no text was returned."
                            },
                            "startLine": {
                                "type": "integer",
                                "minimum": 1,
                                "description": "Present for ranged or budget-cut reads: the 1-based first line returned."
                            },
                            "endLine": {
                                "type": "integer",
                                "minimum": 1,
                                "description": "Present for ranged or budget-cut reads: the 1-based last line returned, clamped to the file's end."
                            }
                        },
                        "required": ["path", "bytes", "sizeBytes", "lineCount", "text", "truncated", "budgetTruncated"]
                    }
                }),
            );
        }
        "search" => {
            properties.insert("searchPattern".to_string(), json!({ "type": "string" }));
            properties.insert("searchPath".to_string(), json!({ "type": "string" }));
            properties.insert("searchBackend".to_string(), json!({ "type": "string" }));
            properties.insert("searchBackendNote".to_string(), json!({ "type": "string" }));
            properties.insert(
                "matchCount".to_string(),
                json!({ "type": "integer", "minimum": 0 }),
            );
            properties.insert("searchTruncated".to_string(), json!({ "type": "boolean" }));
            properties.insert(
                "searchLimit".to_string(),
                json!({ "type": "integer", "minimum": 0 }),
            );
            properties.insert(
                "searchResults".to_string(),
                json!({
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "line": { "type": "integer", "minimum": 0 },
                            "text": { "type": "string" },
                            "isContext": { "type": "boolean" }
                        },
                        "required": ["path", "line", "text", "isContext"]
                    }
                }),
            );
        }
        "read_result" => {
            for field in ["resultId", "kind", "dataBase64"] {
                properties.insert(field.to_string(), json!({ "type": "string" }));
            }
            properties.insert(
                "contentType".to_string(),
                json!({ "type": ["string", "null"] }),
            );
            properties.insert("text".to_string(), json!({ "type": "string" }));
            for field in [
                "sizeBytes",
                "createdAtMs",
                "expiresAtMs",
                "offset",
                "bytesReturned",
                "nextOffset",
            ] {
                properties.insert(
                    field.to_string(),
                    json!({ "type": "integer", "minimum": 0 }),
                );
            }
            properties.insert("eof".to_string(), json!({ "type": "boolean" }));
            properties.insert("errorCode".to_string(), json!({ "type": "string" }));
        }
        "search_result" => {
            for field in ["resultId", "kind", "query"] {
                properties.insert(field.to_string(), json!({ "type": "string" }));
            }
            properties.insert(
                "contentType".to_string(),
                json!({ "type": ["string", "null"] }),
            );
            for field in [
                "sizeBytes",
                "createdAtMs",
                "expiresAtMs",
                "startOffset",
                "matchCount",
                "nextOffset",
            ] {
                properties.insert(
                    field.to_string(),
                    json!({ "type": "integer", "minimum": 0 }),
                );
            }
            properties.insert("eof".to_string(), json!({ "type": "boolean" }));
            properties.insert("errorCode".to_string(), json!({ "type": "string" }));
            properties.insert(
                "matches".to_string(),
                json!({
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "offset": { "type": "integer", "minimum": 0 },
                            "endOffset": { "type": "integer", "minimum": 0 },
                            "snippetOffset": { "type": "integer", "minimum": 0 },
                            "snippet": { "type": "string" }
                        },
                        "required": ["offset", "endOffset", "snippetOffset", "snippet"]
                    }
                }),
            );
        }
        "write" => {
            properties.insert("path".to_string(), json!({ "type": "string" }));
            properties.insert(
                "bytesWritten".to_string(),
                json!({ "type": "integer", "minimum": 0 }),
            );
            properties.insert("createDirs".to_string(), json!({ "type": "boolean" }));
        }
        "edit" => {
            properties.insert("path".to_string(), json!({ "type": "string" }));
            for field in [
                "operationCount",
                "appliedOperations",
                "replacedOccurrences",
                "bytesWritten",
            ] {
                properties.insert(
                    field.to_string(),
                    json!({ "type": "integer", "minimum": 0 }),
                );
            }
        }
        "create_handoff" => {
            properties.insert("filename".to_string(), json!({ "type": "string" }));
            properties.insert("searchPrefix".to_string(), json!({ "type": "string" }));
            properties.insert("content".to_string(), json!({ "type": "string" }));
            properties.insert(
                "bytes".to_string(),
                json!({ "type": "integer", "minimum": 0 }),
            );
            properties.insert("gitAvailable".to_string(), json!({ "type": "boolean" }));
            properties.insert(
                "gitStatusAvailable".to_string(),
                json!({ "type": "boolean" }),
            );
            properties.insert(
                "gitBranch".to_string(),
                json!({ "type": ["string", "null"] }),
            );
            for field in ["gitStatus", "recentCommits"] {
                properties.insert(
                    field.to_string(),
                    json!({ "type": "array", "items": { "type": "string" } }),
                );
            }
        }
        "delete" => {
            properties.insert("path".to_string(), json!({ "type": "string" }));
            properties.insert("recursive".to_string(), json!({ "type": "boolean" }));
        }
        "start_command" | "poll_command" | "cancel_command" => {
            for field in ["jobId", "command", "cwd", "state"] {
                properties.insert(field.to_string(), json!({ "type": "string" }));
            }
            for field in ["elapsedMs", "nextCursor", "timeoutMs"] {
                properties.insert(
                    field.to_string(),
                    json!({ "type": "integer", "minimum": 0 }),
                );
            }
            properties.insert(
                "exitCode".to_string(),
                json!({ "type": ["integer", "null"] }),
            );
            properties.insert(
                "commandSuccess".to_string(),
                json!({ "type": ["boolean", "null"] }),
            );
            properties.insert("hasMoreOutput".to_string(), json!({ "type": "boolean" }));
            properties.insert("outputTruncated".to_string(), json!({ "type": "boolean" }));
            properties.insert("deduplicated".to_string(), json!({ "type": "boolean" }));
            properties.insert(
                "events".to_string(),
                json!({
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "seq": { "type": "integer", "minimum": 1 },
                            "stream": { "type": "string", "enum": ["stdout", "stderr"] },
                            "text": { "type": "string" }
                        },
                        "required": ["seq", "stream", "text"]
                    }
                }),
            );
        }
        "run_command" => {
            for field in [
                "command",
                "cwd",
                "stdout",
                "stderr",
                "interceptedToolName",
                "interceptedCommandName",
                "from",
                "to",
                "resolvedFrom",
                "resolvedTo",
                "destinationOperand",
                "listPath",
            ] {
                properties.insert(field.to_string(), json!({ "type": "string" }));
            }
            for field in [
                "elapsedMs",
                "listItemCount",
                "listDirectoryCount",
                "listFileCount",
                "listOtherCount",
                "listLimit",
            ] {
                properties.insert(
                    field.to_string(),
                    json!({ "type": "integer", "minimum": 0 }),
                );
            }
            properties.insert(
                "exitCode".to_string(),
                json!({ "type": ["integer", "null"] }),
            );
            for field in [
                "destinationOperandWasDirectory",
                "overwrite",
                "skipped",
                "listTruncated",
                "listTimedOut",
                "timedOut",
                "stdoutTruncated",
                "stderrTruncated",
            ] {
                properties.insert(field.to_string(), json!({ "type": "boolean" }));
            }
            properties.insert(
                "listEntries".to_string(),
                json!({
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "name": { "type": "string" },
                            "kind": { "type": "string" },
                            "depth": { "type": "integer", "minimum": 0 }
                        },
                        "required": ["path", "name", "kind", "depth"]
                    }
                }),
            );
        }
        _ => return None,
    }

    Some(json!({
        "type": "object",
        "properties": properties,
        "required": ["toolName"]
    }))
}

fn ensure_local_tool_output_schema(tool: &mut Value) {
    let Some(tool_obj) = tool.as_object_mut() else {
        return;
    };
    if tool_obj.contains_key("outputSchema") {
        return;
    }
    let Some(name) = tool_obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return;
    };
    let Some(mut schema) = local_tool_output_schema(&name) else {
        return;
    };
    // Retrieval-hint fields (catdesk-t05): externalized results surface
    // outputRef/outputBytes/outputTruncated inside structuredContent, and
    // ChatGPT projects results through this schema — fields it does not
    // declare here must not be relied on to reach the model. The two
    // store-range tools are exempt from the budget and never externalize.
    if !matches!(
        name.as_str(),
        "read_result" | "search_result" | "catdesk_instruction"
    ) && let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut)
    {
        properties.insert(
            "outputRef".to_string(),
            json!({
                "type": "string",
                "description": "Present when the output was externalized: the result id for read_result, which returns the full stored output in bounded ranges"
            }),
        );
        properties.insert(
            "outputBytes".to_string(),
            json!({
                "type": "integer",
                "minimum": 0,
                "description": "Serialized size of the full stored output behind outputRef"
            }),
        );
        properties.insert(
            "outputTruncated".to_string(),
            json!({
                "type": "boolean",
                "description": "true means the content you saw is a bounded preview, not the whole output"
            }),
        );
        properties.insert(
            "retrievalAdvice".to_string(),
            json!({
                "type": "string",
                "description": "Instructions for recovering omitted material when this reply is only a preview"
            }),
        );
    }
    tool_obj.insert("outputSchema".to_string(), schema);
}

fn catdesk_instruction_tool_descriptor() -> Value {
    json!({
        "name": "catdesk_instruction",
        "title": "Get usage instructions",
        "description": "Read CatDesk operating guidance. You must call this tool successfully once after CatDesk starts before calling any other CatDesk tool. Always pass model_id (your model family), variant and environment (the ChatGPT surface you run in); use \"unknown\" for model_id or variant when you do not know it. If your model is not in the model_id list, first call with model_id \"others\" and variant \"unknown\"; CatDesk then asks you to call again with your exact model ID in model_id and variant \"unknown\".",
        "inputSchema": crate::instruction_model::input_schema(),
        "annotations": { "readOnlyHint": true, "openWorldHint": false, "destructiveHint": false }
    })
}

fn create_handoff_tool_descriptor() -> Value {
    json!({
        "name": "create_handoff",
        "title": "Create session handoff",
        "description": "Prepare a workspace-specific Markdown handoff for the ChatGPT Library; save the returned artifact under the returned filename. CatDesk does not write the workspace and automatically records the current Git branch, status, and recent commits. Do not include credentials, tokens, passwords, or other secrets in the handoff.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "goal": { "type": "string", "minLength": 1, "description": "The current task or overall goal that the next session should continue" },
                "completed": {
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 },
                    "maxItems": handoff::MAX_HANDOFF_LIST_ITEMS,
                    "description": "Work already completed in this session"
                },
                "decisions": {
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 },
                    "maxItems": handoff::MAX_HANDOFF_LIST_ITEMS,
                    "description": "Important implementation decisions or constraints that should be preserved"
                },
                "validation": {
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 },
                    "maxItems": handoff::MAX_HANDOFF_LIST_ITEMS,
                    "description": "Tests, builds, checks, or other validation already performed"
                },
                "next_steps": {
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 },
                    "maxItems": handoff::MAX_HANDOFF_LIST_ITEMS,
                    "description": "Concrete next actions for the next session"
                },
                "notes": { "type": "string", "description": "Optional free-form context that does not fit the structured sections" }
            },
            "required": ["goal"]
        },
        "annotations": { "readOnlyHint": true, "openWorldHint": false, "destructiveHint": false }
    })
}

#[cfg(test)]
pub(crate) async fn handle_tools_list(
    req: &JsonRpcRequest,
    mode: Mode,
    tool_mode: ToolMode,
    devtools: &Option<Arc<Mutex<DevtoolsBridge>>>,
) -> JsonRpcResponse {
    handle_tools_list_with_show_detail_mode(
        req,
        mode,
        tool_mode,
        devtools,
        current_show_detail_mode(),
    )
    .await
}

pub(crate) async fn handle_tools_list_with_show_detail_mode(
    req: &JsonRpcRequest,
    mode: Mode,
    tool_mode: ToolMode,
    devtools: &Option<Arc<Mutex<DevtoolsBridge>>>,
    show_detail_mode: ShowDetailMode,
) -> JsonRpcResponse {
    let handoff_enabled = current_handoff_enabled();
    let mut tools: Vec<Value> = Vec::new();

    // Computer tools
    if mode.computer_enabled() {
        if tool_mode.run_command_enabled() {
            tools.push(json!({
                "name": "run_command",
                "title": "Run command",
                "description": "Execute a short shell command inside the workspace root. Keep foreground commands to work that should normally finish within about 20 seconds; use start_command for anything likely to take longer. Common directory-listing commands are parsed before execution and may return structured workspace listings instead of raw shell output. Returns stdout and stderr for non-intercepted commands.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "The shell command to execute" },
                        "cwd": { "type": "string", "description": "Working directory relative to workspace root or absolute path within it" },
                        "timeout": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": command::MAX_TIMEOUT_MS,
                            "description": format!(
                                "Timeout in milliseconds for short commands. Prefer start_command when work may take more than about 20 seconds. Hard maximum {} ms.",
                                command::MAX_TIMEOUT_MS
                            )
                        }
                    },
                    "required": ["command"]
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": true, "destructiveHint": true }
            }));
            tools.push(json!({
                "name": "start_command",
                "title": "Start command",
                "description": format!(
                    "Start a long-running shell command inside the workspace and return a job ID immediately. Prefer this for builds, compilation, dependency installation, long test suites, and development servers instead of keeping run_command open. Polling keeps a job alive: a running job with no poll_command for {} minutes is ended as state \"abandoned\", so poll while you still need it.",
                    DEFAULT_ABANDON_AFTER_MS / 60_000
                ),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "The shell command to start" },
                        "cwd": { "type": "string", "description": "Working directory relative to workspace root or absolute path within it" },
                        "timeout": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": MAX_JOB_TIMEOUT_MS,
                            "description": format!(
                                "Maximum command runtime in milliseconds. Defaults to {} ms; maximum is {} ms. The job's state and exit code survive a CatDesk restart; a job the restart took down reports state \"interrupted\".",
                                DEFAULT_JOB_TIMEOUT_MS,
                                MAX_JOB_TIMEOUT_MS
                            )
                        }
                    },
                    "required": ["command"]
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": true, "destructiveHint": true }
            }));
            tools.push(json!({
                "name": "poll_command",
                "title": "Poll command",
                "description": format!(
                    "Read incremental output and current status from a command previously started with start_command. Pass the returned nextCursor as after on the next poll so output is not repeated. If hasMoreOutput is true, poll again even if the job is already terminal so the remaining buffered output can be drained. A job that was running when CatDesk exited reports state \"interrupted\" with no further output; finished job state and exit code survive a restart. Each poll also refreshes the job's keep-alive: a running job nobody polls for {} minutes is ended as state \"abandoned\".",
                    DEFAULT_ABANDON_AFTER_MS / 60_000
                ),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "job_id": { "type": "string", "description": "Opaque command job ID returned by start_command" },
                        "after": { "type": "integer", "minimum": 0, "description": "Return only output events after this cursor (default 0)" },
                        "wait_ms": {
                            "type": "integer",
                            "minimum": 0,
                            "maximum": MAX_POLL_WAIT_MS,
                            "description": format!(
                                "Wait for new output or completion before returning (default {DEFAULT_POLL_WAIT_MS} ms, maximum {MAX_POLL_WAIT_MS} ms). Pass 0 for a non-blocking check."
                            )
                        }
                    },
                    "required": ["job_id"]
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false, "destructiveHint": false }
            }));
            tools.push(json!({
                "name": "cancel_command",
                "title": "Cancel command",
                "description": "Cancel a command started with start_command and terminate its complete child process tree.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "job_id": { "type": "string", "description": "Opaque command job ID returned by start_command" }
                    },
                    "required": ["job_id"]
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false, "destructiveHint": true }
            }));
        }

        tools.push(catdesk_instruction_tool_descriptor());
        tools.push(json!({
            "name": "read",
            "title": "Read files",
            "description": "Read complete text files by default. To read just a fragment, pass an object with start_line and/or end_line. Name every file you need in one call. A reply carries a bounded amount of text: files that do not fit are cut at a line boundary and marked budgetTruncated, with endLine telling where to continue. Reads past the per-call safety ceiling fail with a per-file error; use start_line/end_line for those.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "paths": {
                        "type": "array",
                        "items": {
                            "oneOf": [
                                { "type": "string", "minLength": 1 },
                                {
                                    "type": "object",
                                    "properties": {
                                        "path": { "type": "string", "minLength": 1 },
                                        "start_line": {
                                            "type": "integer",
                                            "minimum": 1,
                                            "description": "1-based first line to read (default 1)"
                                        },
                                        "end_line": {
                                            "type": "integer",
                                            "minimum": 1,
                                            "description": "1-based inclusive last line; larger than the file is clamped to its last line"
                                        }
                                    },
                                    "required": ["path"]
                                }
                            ]
                        },
                        "minItems": 1,
                        "maxItems": workspace_tools::MAX_READ_BATCH_FILES,
                        "description": format!(
                            "File paths relative to workspace root, or absolute paths within it. A plain path reads the entire file by default; specify start_line/end_line (1-based, inclusive) only when you want a portion. Identical file/range requests are deduplicated. About {} bytes of text come back per call: smaller files whole first, the rest cut at a line boundary (budgetTruncated, endLine) for a follow-up ranged read. Files totalling more than the {}-byte safety ceiling in one call fail with explicit per-file errors instead.",
                            workspace_tools::read_inline_budget(),
                            workspace_tools::MAX_READ_BATCH_BYTES
                        )
                    }
                },
                "required": ["paths"]
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false, "destructiveHint": false }
        }));
        tools.push(json!({
            "name": "read_image",
            "title": "Read image",
            "description": "Read an image from the workspace and return it as native MCP image content for visual/vision analysis.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "minLength": 1, "description": "Image path relative to workspace root, or an absolute path within it" },
                    "max_width": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": workspace_tools::MAX_IMAGE_OUTPUT_DIMENSION,
                        "description": format!(
                            "Maximum returned image width in pixels (default {}, maximum {})",
                            workspace_tools::DEFAULT_IMAGE_MAX_WIDTH,
                            workspace_tools::MAX_IMAGE_OUTPUT_DIMENSION
                        )
                    },
                    "max_height": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": workspace_tools::MAX_IMAGE_OUTPUT_DIMENSION,
                        "description": format!(
                            "Maximum returned image height in pixels (default {}, maximum {})",
                            workspace_tools::DEFAULT_IMAGE_MAX_HEIGHT,
                            workspace_tools::MAX_IMAGE_OUTPUT_DIMENSION
                        )
                    },
                    "analyze": {
                        "oneOf": [
                            { "type": "boolean" },
                            { "type": "string", "minLength": 1 }
                        ],
                        "description": "Optionally describe the image with a server-side vision model and return the description as text (structuredContent.analysis.description). true uses a default prompt; a non-empty string is used as the custom prompt. Requires the vision backend to be configured (GEMINI_API_KEY)."
                    }
                },
                "required": ["path"]
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false, "destructiveHint": false }
        }));
        tools.push(json!({
            "name": "search",
            "title": "Search text",
            "description": "Search text across files in workspace. Uses rg when available, then grep, then built-in search.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Ripgrep regex pattern" },
                    "path": { "type": "string", "description": "File or directory path (default: workspace root)" },
                    "glob": { "type": "string", "description": "Ripgrep glob filter, for example '*.rs' or 'src/**/*.ts'" },
                    "fixed_strings": { "type": "boolean", "description": "Treat pattern as a literal string" },
                    "case_insensitive": { "type": "boolean", "description": "Use case-insensitive matching" },
                    "context": { "type": "integer", "description": "Context lines before and after each match (0..20). When set, before/after are ignored." },
                    "before": { "type": "integer", "description": "Context lines before each match (0..20)" },
                    "after": { "type": "integer", "description": "Context lines after each match (0..20)" },
                    "max_matches": { "type": "integer", "description": "Max returned matches (1..500, default 100)" },
                    "max_matches_per_file": { "type": "integer", "description": "Max matches per file (1..500)" },
                    "include_hidden": { "type": "boolean", "description": "Include dotfiles and dot-directories" },
                    "no_ignore": { "type": "boolean", "description": "Do not respect ignore files" }
                },
                "required": ["pattern"]
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false, "destructiveHint": false }
        }));

        tools.push(json!({
            "name": "read_result",
            "title": "Read stored result range",
            "description": "Read a bounded byte range from a CatDesk large-result reference. Offsets are bytes. format selects the output mode: dataBase64 is always lossless; text is included when the selected bytes are valid UTF-8; format=text ships only the text mirror and errors with text_range_not_utf8 when the range is not valid UTF-8.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "result_id": { "type": "string", "minLength": 1, "description": "Opaque CatDesk result ID" },
                    "offset": { "type": "integer", "minimum": 0, "description": "Byte offset (default 0)" },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": crate::result_store::DEFAULT_MAX_RANGE_BYTES,
                        "description": format!("Maximum bytes to return (default and maximum {})", crate::result_store::DEFAULT_MAX_RANGE_BYTES)
                    },
                    "format": {
                        "type": "string",
                        "enum": ["text", "base64", "both"],
                        "default": "both",
                        "description": "Output mode. both (default) returns lossless dataBase64 plus the text mirror when the range is valid UTF-8; text returns only the lossless UTF-8 mirror and errors with text_range_not_utf8 otherwise; base64 returns only the byte-exact dataBase64 mirror."
                    }
                },
                "required": ["result_id"]
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false, "destructiveHint": false }
        }));
        tools.push(json!({
            "name": "search_result",
            "title": "Search stored text result",
            "description": "Search a UTF-8 CatDesk large-result reference using an exact literal query without loading the whole result into one MCP response. Matches are byte offsets with bounded snippets; continue from nextOffset until eof.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "result_id": { "type": "string", "minLength": 1, "description": "Opaque CatDesk result ID" },
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": crate::mcp::result_tools::MAX_SEARCH_RESULT_QUERY_CHARS,
                        "description": format!("Exact literal text to search for, at most {} characters", crate::mcp::result_tools::MAX_SEARCH_RESULT_QUERY_CHARS)
                    },
                    "start_offset": { "type": "integer", "minimum": 0, "description": "Byte offset to begin searching (default 0)" },
                    "max_matches": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": crate::result_store::DEFAULT_MAX_SEARCH_MATCHES,
                        "description": format!("Maximum matches to return (default 20, maximum {})", crate::result_store::DEFAULT_MAX_SEARCH_MATCHES)
                    }
                },
                "required": ["result_id", "query"]
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false, "destructiveHint": false }
        }));

        if tool_mode.write_tools_enabled() {
            tools.push(json!({
                "name": "write",
                "title": "Write file",
                "description": "Create or overwrite a file in workspace.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" },
                        "create_dirs": { "type": "boolean", "description": "Create parent directories if missing" }
                    },
                    "required": ["path", "content"]
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false, "destructiveHint": true }
            }));
            tools.push(json!({
                "name": "edit",
                "title": "Edit file",
                "description": "Apply one or more guarded edits to a workspace file atomically. Operations run in order in memory and the file is written only if every operation succeeds. Use replace for exact literal replacement and range for a 1-based inclusive line range guarded by exact old_text.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "edits": {
                            "type": "array",
                            "minItems": 1,
                            "description": "Ordered edit operations. The whole batch is atomic.",
                            "items": {
                                "oneOf": [
                                    {
                                        "type": "object",
                                        "properties": {
                                            "type": { "type": "string", "const": "replace" },
                                            "old_string": { "type": "string", "description": "Exact literal text to replace" },
                                            "new_string": { "type": "string", "description": "Exact literal replacement text" },
                                            "replace_all": { "type": "boolean", "description": "Replace all occurrences of old_string (default false)" }
                                        },
                                        "required": ["type", "old_string", "new_string"]
                                    },
                                    {
                                        "type": "object",
                                        "properties": {
                                            "type": { "type": "string", "const": "range" },
                                            "start_line": { "type": "integer", "minimum": 1, "description": "1-based first line of the guarded range" },
                                            "end_line": { "type": "integer", "minimum": 1, "description": "1-based inclusive last line of the guarded range" },
                                            "old_text": { "type": "string", "description": "Exact current text spanning the selected complete lines, including existing line endings" },
                                            "new_text": { "type": "string", "description": "Replacement text for the selected line range" }
                                        },
                                        "required": ["type", "start_line", "end_line", "old_text", "new_text"]
                                    }
                                ]
                            }
                        }
                    },
                    "required": ["path", "edits"]
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false, "destructiveHint": true }
            }));
            if handoff_enabled {
                tools.push(create_handoff_tool_descriptor());
            }
            tools.push(json!({
                "name": "delete",
                "title": "Delete path",
                "description": "Delete file or directory in workspace.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "recursive": { "type": "boolean", "description": "Delete directories recursively" }
                    },
                    "required": ["path"]
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false, "destructiveHint": true }
            }));
        }
        if tool_mode.read_only() && handoff_enabled {
            tools.push(create_handoff_tool_descriptor());
        }
    }

    if !mode.computer_enabled() && mode.browser_enabled() {
        tools.push(catdesk_instruction_tool_descriptor());
    }

    // Browser tools — get from devtools bridge
    if mode.browser_enabled() {
        if let Some(bridge) = devtools {
            if let Some(dt_tools) = fetch_devtools_tools(bridge).await {
                if tool_mode.read_only() {
                    tools.extend(dt_tools.into_iter().filter(tool_is_read_only));
                } else {
                    tools.extend(dt_tools);
                }
            }
        }
    }

    for tool in &mut tools {
        ensure_local_tool_output_schema(tool);
        ensure_tool_descriptor_widget_template_with_show_detail_mode(tool, show_detail_mode);
    }

    JsonRpcResponse::success(req.id.clone(), json!({ "tools": tools }))
}
