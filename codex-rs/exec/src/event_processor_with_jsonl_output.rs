use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_app_server_protocol::CollabAgentTool;
use codex_app_server_protocol::CollabAgentToolCallStatus;
use codex_app_server_protocol::CommandExecutionStatus;
use codex_app_server_protocol::McpToolCallStatus;
use codex_app_server_protocol::PatchApplyStatus;
use codex_app_server_protocol::PatchChangeKind;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::SubAgentActivityKind;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::WebSearchAction as ApiWebSearchAction;
use codex_core::config::Config;
use codex_exec_server::BoundOutput;
use codex_protocol::ToolName;
use codex_protocol::models::LocalShellStatus;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::VIEW_IMAGE_TOOL_NAME;
use codex_protocol::models::WebSearchAction;
use codex_protocol::protocol::SessionConfiguredEvent;
use codex_utils_path_uri::PathUri;
use serde_json::json;

pub use crate::event_processor::CodexStatus;
use crate::event_processor::EventProcessor;
use crate::exec_events::AgentMessageItem;
use crate::exec_events::CollabAgentState;
use crate::exec_events::CollabAgentStatus;
use crate::exec_events::CollabTool;
use crate::exec_events::CollabToolCallItem;
use crate::exec_events::CollabToolCallStatus;
use crate::exec_events::CommandExecutionItem;
use crate::exec_events::CommandExecutionStatus as ExecCommandExecutionStatus;
use crate::exec_events::DeltaField;
use crate::exec_events::DeltaItemType;
use crate::exec_events::ErrorItem;
use crate::exec_events::ErrorSeverity;
use crate::exec_events::FileChangeItem;
use crate::exec_events::FileUpdateChange;
use crate::exec_events::ItemCompletedEvent;
use crate::exec_events::ItemDeltaEvent;
use crate::exec_events::ItemStartedEvent;
use crate::exec_events::ItemUpdatedEvent;
use crate::exec_events::McpToolCallItem;
use crate::exec_events::McpToolCallItemError;
use crate::exec_events::McpToolCallItemResult;
use crate::exec_events::McpToolCallStatus as ExecMcpToolCallStatus;
use crate::exec_events::PatchApplyStatus as ExecPatchApplyStatus;
use crate::exec_events::PatchChangeKind as ExecPatchChangeKind;
use crate::exec_events::ReasoningItem;
use crate::exec_events::ReasoningKind;
use crate::exec_events::SubAgentActivityKind as ExecSubAgentActivityKind;
use crate::exec_events::ThreadErrorEvent;
use crate::exec_events::ThreadEvent;
use crate::exec_events::ThreadItem as ExecThreadItem;
use crate::exec_events::ThreadItemDetails;
use crate::exec_events::ThreadStartedEvent;
use crate::exec_events::TodoItem;
use crate::exec_events::TodoListItem;
use crate::exec_events::TurnCompletedEvent;
use crate::exec_events::TurnFailedEvent;
use crate::exec_events::TurnStartedEvent;
use crate::exec_events::Usage;
use crate::exec_events::WebSearchItem;

pub struct EventProcessorWithJsonOutput {
    output: crate::event_processor::ExecOutput,
    last_message_path: Option<PathBuf>,
    next_item_id: AtomicU64,
    raw_to_exec_item_id: HashMap<String, String>,
    text_item_ids: HashMap<(DeltaItemType, String), String>,
    reasoning_part_indices: HashMap<(String, ReasoningKind), i64>,
    show_agent_reasoning: bool,
    show_raw_agent_reasoning: bool,
    // Keep concurrent calls in invocation order if the turn ends before their results arrive.
    pending_tool_calls: Vec<PendingToolCall>,
    running_mcp_calls: HashMap<String, McpToolCallItem>,
    spawned_thread_ids: HashSet<String>,
    running_todo_list: Option<RunningTodoList>,
    last_total: Usage,
    turn_usage: Usage,
    last_critical_error: Option<ThreadErrorEvent>,
    final_message: Option<String>,
    last_agent_message_id: Option<String>,
    emit_final_message_on_shutdown: bool,
}

// Call IDs are scoped to their output kind. Local shell uses function outputs.
#[derive(PartialEq)]
enum RawCall {
    Function(String),
    Custom(String),
    Search(String),
}

struct PendingToolCall {
    call: RawCall,
    tool: String,
    started_id: Option<String>,
}

#[derive(Debug, Clone)]
struct RunningTodoList {
    item_id: String,
    items: Vec<TodoItem>,
}

#[derive(Debug, PartialEq)]
pub struct CollectedThreadEvents {
    pub events: Vec<ThreadEvent>,
    pub status: CodexStatus,
}

impl EventProcessorWithJsonOutput {
    pub fn new(last_message_path: Option<PathBuf>) -> Self {
        Self {
            output: Default::default(),
            last_message_path,
            next_item_id: AtomicU64::new(0),
            raw_to_exec_item_id: HashMap::new(),
            text_item_ids: HashMap::new(),
            reasoning_part_indices: HashMap::new(),
            show_agent_reasoning: true,
            show_raw_agent_reasoning: false,
            pending_tool_calls: Vec::new(),
            running_mcp_calls: HashMap::new(),
            spawned_thread_ids: HashSet::new(),
            running_todo_list: None,
            last_total: Usage::default(),
            turn_usage: Usage::default(),
            last_critical_error: None,
            final_message: None,
            last_agent_message_id: None,
            emit_final_message_on_shutdown: false,
        }
    }

    pub fn final_message(&self) -> Option<&str> {
        self.final_message.as_deref()
    }

    /// Apply native reasoning visibility without overriding the user's settings.
    pub fn set_reasoning_visibility(
        &mut self,
        hide_agent_reasoning: bool,
        show_raw_agent_reasoning: bool,
    ) {
        self.show_agent_reasoning = !hide_agent_reasoning;
        self.show_raw_agent_reasoning = show_raw_agent_reasoning;
    }

    fn next_item_id(&self) -> String {
        format!("item_{}", self.next_item_id.fetch_add(1, Ordering::SeqCst))
    }

    fn emit(&mut self, event: ThreadEvent) {
        let line = serde_json::to_string(&event).unwrap_or_else(|err| {
            json!({
                "type": "error",
                "message": format!("failed to serialize exec json event: {err}"),
            })
            .to_string()
        });
        self.output.stdout(line);
    }

    pub fn map_todo_items(plan: &[codex_app_server_protocol::TurnPlanStep]) -> Vec<TodoItem> {
        plan.iter()
            .map(|step| TodoItem {
                text: step.step.clone(),
                completed: matches!(
                    step.status,
                    codex_app_server_protocol::TurnPlanStepStatus::Completed
                ),
            })
            .collect()
    }

    fn map_item_with_id(
        item: ThreadItemPayload,
        show_agent_reasoning: bool,
        show_raw_agent_reasoning: bool,
        allow_empty: bool,
        make_id: impl FnOnce() -> String,
    ) -> Option<ExecThreadItem> {
        match item {
            ThreadItemPayload::AgentMessage { text, phase, .. } => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::AgentMessage(AgentMessageItem { text, phase }),
            }),
            ThreadItemPayload::Reasoning { summary, content, .. } => {
                if !show_agent_reasoning {
                    return None;
                }
                let text = summary.join("\n");
                let raw_text = show_raw_agent_reasoning
                    .then(|| content.join("\n"))
                    .filter(|text| !text.trim().is_empty());
                if !allow_empty && text.trim().is_empty() && raw_text.is_none() {
                    return None;
                }
                Some(ExecThreadItem {
                    id: make_id(),
                    details: ThreadItemDetails::Reasoning(ReasoningItem { text, raw_text }),
                })
            }
            ThreadItemPayload::CommandExecution {
                command,
                aggregated_output,
                exit_code,
                status,
                ..
            } => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::CommandExecution(CommandExecutionItem {
                    command,
                    aggregated_output: aggregated_output.unwrap_or_default(),
                    exit_code,
                    status: match status {
                        CommandExecutionStatus::InProgress => ExecCommandExecutionStatus::InProgress,
                        CommandExecutionStatus::Completed => ExecCommandExecutionStatus::Completed,
                        CommandExecutionStatus::Failed => ExecCommandExecutionStatus::Failed,
                        CommandExecutionStatus::Declined => ExecCommandExecutionStatus::Declined,
                    },
                }),
            }),
            ThreadItemPayload::FileChange {
                changes, status, ..
            } => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::FileChange(FileChangeItem {
                    changes: changes
                        .into_iter()
                        .map(|change| {
                            let (kind, move_path_uri) = match change.kind {
                                PatchChangeKind::Add => (ExecPatchChangeKind::Add, None),
                                PatchChangeKind::Delete => (ExecPatchChangeKind::Delete, None),
                                PatchChangeKind::Update { move_path_uri, .. } => {
                                    (ExecPatchChangeKind::Update, move_path_uri)
                                }
                            };
                            FileUpdateChange {
                                path: change.path,
                                path_uri: change.path_uri,
                                move_path_uri,
                                kind,
                            }
                        })
                        .collect(),
                    status: match status {
                        PatchApplyStatus::InProgress => ExecPatchApplyStatus::InProgress,
                        PatchApplyStatus::Completed => ExecPatchApplyStatus::Completed,
                        PatchApplyStatus::Failed | PatchApplyStatus::Declined => {
                            ExecPatchApplyStatus::Failed
                        }
                    },
                }),
            }),
            ThreadItemPayload::McpToolCall {
                server,
                tool,
                status,
                arguments,
                result,
                error,
                ..
            } => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::McpToolCall(McpToolCallItem {
                    server,
                    tool,
                    status: match status {
                        McpToolCallStatus::InProgress => ExecMcpToolCallStatus::InProgress,
                        McpToolCallStatus::Completed => ExecMcpToolCallStatus::Completed,
                        McpToolCallStatus::Failed => ExecMcpToolCallStatus::Failed,
                    },
                    arguments,
                    progress: None,
                    result: result.map(|result| Box::new(McpToolCallItemResult {
                        content: result.content,
                        meta: result.meta,
                        structured_content: result.structured_content,
                    })),
                    error: error.map(|error| McpToolCallItemError {
                        message: error.message,
                    }),
                }),
            }),
            ThreadItemPayload::CollabAgentToolCall {
                tool,
                sender_thread_id,
                receiver_thread_ids,
                prompt,
                agents_states,
                status,
                ..
            } => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::CollabToolCall(CollabToolCallItem {
                    tool: match tool {
                        CollabAgentTool::SendMessage => CollabTool::SendMessage,
                        CollabAgentTool::FollowupTask => CollabTool::FollowupTask,
                        CollabAgentTool::InterruptAgent => CollabTool::InterruptAgent,
                        CollabAgentTool::ListAgents => CollabTool::ListAgents,
                        CollabAgentTool::SpawnAgent => CollabTool::SpawnAgent,
                        CollabAgentTool::SendInput => CollabTool::SendInput,
                        CollabAgentTool::ResumeAgent => CollabTool::Wait,
                        CollabAgentTool::Wait => CollabTool::Wait,
                        CollabAgentTool::CloseAgent => CollabTool::CloseAgent,
                    },
                    sender_thread_id,
                    receiver_thread_ids,
                    prompt,
                    agents_states: agents_states
                        .into_iter()
                        .map(|(thread_id, state)| {
                            (
                                thread_id,
                                CollabAgentState {
                                    status: match state.status {
                                        codex_app_server_protocol::CollabAgentStatus::PendingInit => {
                                            CollabAgentStatus::PendingInit
                                        }
                                        codex_app_server_protocol::CollabAgentStatus::Running => {
                                            CollabAgentStatus::Running
                                        }
                                        codex_app_server_protocol::CollabAgentStatus::Interrupted => {
                                            CollabAgentStatus::Interrupted
                                        }
                                        codex_app_server_protocol::CollabAgentStatus::Completed => {
                                            CollabAgentStatus::Completed
                                        }
                                        codex_app_server_protocol::CollabAgentStatus::Errored => {
                                            CollabAgentStatus::Errored
                                        }
                                        codex_app_server_protocol::CollabAgentStatus::Shutdown => {
                                            CollabAgentStatus::Shutdown
                                        }
                                        codex_app_server_protocol::CollabAgentStatus::NotFound => {
                                            CollabAgentStatus::NotFound
                                        }
                                    },
                                    message: state.message,
                                },
                            )
                        })
                        .collect(),
                    status: match status {
                        CollabAgentToolCallStatus::InProgress => CollabToolCallStatus::InProgress,
                        CollabAgentToolCallStatus::Completed => CollabToolCallStatus::Completed,
                        CollabAgentToolCallStatus::Failed => CollabToolCallStatus::Failed,
                        CollabAgentToolCallStatus::Interrupted => CollabToolCallStatus::Interrupted,
                    },
                }),
            }),
            ThreadItemPayload::WebSearch(item) => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::WebSearch(WebSearchItem {
                    call_id: item.id,
                    query: item.query,
                    action: match item.action {
                        Some(ApiWebSearchAction::Search { query, queries }) => {
                            WebSearchAction::Search { query, queries }
                        }
                        Some(ApiWebSearchAction::OpenPage { url }) => {
                            WebSearchAction::OpenPage { url }
                        }
                        Some(ApiWebSearchAction::FindInPage { url, pattern }) => {
                            WebSearchAction::FindInPage { url, pattern }
                        }
                        Some(ApiWebSearchAction::Other) | None => WebSearchAction::Other,
                    },
                    results: item.results,
                }),
            }),
            ThreadItemPayload::DynamicToolCall {
                namespace, tool, ..
            } => Some(ExecThreadItem::tool_call(
                make_id(),
                ToolName::new(namespace, tool).to_string(),
            )),
            ThreadItemPayload::ImageView { .. } => {
                Some(ExecThreadItem::tool_call(make_id(), VIEW_IMAGE_TOOL_NAME))
            }
            ThreadItemPayload::ImageGeneration(_) => {
                Some(ExecThreadItem::tool_call(make_id(), "image_generation"))
            }
            ThreadItemPayload::Sleep(_) => Some(ExecThreadItem::tool_call(make_id(), "sleep")),
            ThreadItemPayload::FunctionCallOutput {
                namespace, name, ..
            } => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::FunctionCallOutput {
                    name: ToolName::new(namespace, name).to_string(),
                },
            }),
            ThreadItemPayload::HookPrompt { .. } => Some(ExecThreadItem {
                id: make_id(),
                details: ThreadItemDetails::HookPrompt,
            }),
            ThreadItemPayload::SubAgentActivity { kind, .. } => {
                let kind = match kind {
                    // collect_spawn already emits the complete spawn_agent pair.
                    SubAgentActivityKind::Started => return None,
                    SubAgentActivityKind::Interacted => ExecSubAgentActivityKind::Interacted,
                    SubAgentActivityKind::Interrupted => ExecSubAgentActivityKind::Interrupted,
                    SubAgentActivityKind::Completed => ExecSubAgentActivityKind::Completed,
                };
                Some(ExecThreadItem {
                    id: make_id(),
                    details: ThreadItemDetails::SubAgentActivity { kind },
                })
            }
            ThreadItemPayload::UserMessage { .. }
            | ThreadItemPayload::Plan { .. }
            | ThreadItemPayload::EnteredReviewMode { .. }
            | ThreadItemPayload::ExitedReviewMode { .. }
            | ThreadItemPayload::ContextCompaction { .. } => None,
        }
    }

    // Prefer typed items, which remove their pending call before its raw output arrives.
    // Code Mode's exec has no typed item and starts before its nested tools.
    fn raw_tool_event(&mut self, item: ResponseItem) -> Option<ThreadEvent> {
        let mut code_mode_exec = false;
        let (call, tool) = match item {
            ResponseItem::CustomToolCall {
                call_id,
                namespace,
                name,
                ..
            } => {
                let tool = ToolName::new(namespace, name);
                code_mode_exec = tool.is_default_namespace() && tool.name == "exec";
                (Some(RawCall::Custom(call_id)), tool.to_string())
            }
            ResponseItem::FunctionCall {
                call_id,
                namespace,
                name,
                ..
            } => (
                Some(RawCall::Function(call_id)),
                ToolName::new(namespace, name).to_string(),
            ),
            ResponseItem::ToolSearchCall { call_id, .. } => {
                (call_id.map(RawCall::Search), "tool_search".into())
            }
            // Native image responses have no live typed item. The image tool extension
            // emits a typed item for a function call, which follows the keyed path above.
            ResponseItem::ImageGenerationCall { .. } => (None, "image_generation".into()),
            ResponseItem::LocalShellCall {
                status: LocalShellStatus::Completed,
                ..
            } => (None, "local_shell".into()),
            ResponseItem::LocalShellCall { call_id, .. } => {
                let Some(call_id) = call_id else {
                    let item = ExecThreadItem::tool_call(self.next_item_id(), "local_shell");
                    return Some(ThreadEvent::ItemStarted(ItemStartedEvent { item }));
                };
                (Some(RawCall::Function(call_id)), "local_shell".into())
            }
            ResponseItem::CustomToolCallOutput { call_id, .. } => {
                return self.complete_raw_tool(RawCall::Custom(call_id));
            }
            ResponseItem::FunctionCallOutput {
                call_id: Some(call_id),
                ..
            } => return self.complete_raw_tool(RawCall::Function(call_id)),
            ResponseItem::ToolSearchOutput {
                call_id: Some(call_id),
                ..
            } => return self.complete_raw_tool(RawCall::Search(call_id)),
            _ => return None,
        };
        // Standalone response items have no separate tool output to wait for.
        let Some(call) = call else {
            let item = ExecThreadItem::tool_call(self.next_item_id(), tool);
            return Some(ThreadEvent::ItemCompleted(ItemCompletedEvent { item }));
        };
        let started_id = code_mode_exec.then(|| self.next_item_id());
        let started = started_id.as_ref().map(|id| {
            let item = ExecThreadItem::tool_call(id.clone(), &tool);
            ThreadEvent::ItemStarted(ItemStartedEvent { item })
        });
        self.pending_tool_calls.push(PendingToolCall {
            call,
            tool,
            started_id,
        });
        started
    }

    fn complete_raw_tool(&mut self, call: RawCall) -> Option<ThreadEvent> {
        let index = self
            .pending_tool_calls
            .iter()
            .position(|pending| pending.call == call)?;
        let pending = self.pending_tool_calls.remove(index);
        let id = pending.started_id.unwrap_or_else(|| self.next_item_id());
        let item = ExecThreadItem::tool_call(id, pending.tool);
        Some(ThreadEvent::ItemCompleted(ItemCompletedEvent { item }))
    }

    // Only the first event for a typed item replaces a pending raw call.
    fn new_typed_item_id(&mut self, call_id: &str) -> String {
        // Searches and Code Mode exec never produce a typed tool item.
        if let Some(index) = self.pending_tool_calls.iter().position(|pending| {
            pending.started_id.is_none()
                && matches!(&pending.call, RawCall::Function(id) | RawCall::Custom(id) if id == call_id)
        }) {
            self.pending_tool_calls.remove(index);
        }
        self.next_item_id()
    }

    fn started_item_id(&mut self, raw_id: &str) -> String {
        if let Some(existing) = self.raw_to_exec_item_id.get(raw_id) {
            return existing.clone();
        }
        let exec_id = self.new_typed_item_id(raw_id);
        self.raw_to_exec_item_id
            .insert(raw_id.to_string(), exec_id.clone());
        exec_id
    }

    fn completed_item_id(&mut self, raw_id: &str) -> String {
        self.reasoning_part_indices
            .retain(|(item_id, _), _| item_id != raw_id);
        self.running_mcp_calls.remove(raw_id);
        self.raw_to_exec_item_id
            .remove(raw_id)
            .unwrap_or_else(|| self.new_typed_item_id(raw_id))
    }

    fn text_item_kind(item: &ThreadItemPayload) -> Option<DeltaItemType> {
        match item {
            ThreadItemPayload::AgentMessage { .. } => Some(DeltaItemType::AgentMessage),
            ThreadItemPayload::Reasoning { .. } => Some(DeltaItemType::Reasoning),
            _ => None,
        }
    }

    fn started_text_item_id(&mut self, kind: DeltaItemType, raw_id: &str) -> String {
        let key = (kind, raw_id.to_owned());
        if let Some(existing) = self.text_item_ids.get(&key) {
            return existing.clone();
        }
        let id = self.next_item_id();
        self.text_item_ids.insert(key, id.clone());
        id
    }

    fn map_started_item(&mut self, item: ThreadItemPayload) -> Option<ExecThreadItem> {
        let raw_id = item.id().to_owned();
        let kind = Self::text_item_kind(&item);
        let mapped = Self::map_item_with_id(
            item,
            self.show_agent_reasoning,
            self.show_raw_agent_reasoning,
            true,
            || match kind {
                Some(kind) => self.started_text_item_id(kind, &raw_id),
                None => self.started_item_id(&raw_id),
            },
        )?;
        if let ThreadItemDetails::McpToolCall(call) = &mapped.details {
            self.running_mcp_calls.insert(raw_id, call.clone());
        }
        Some(mapped)
    }

    fn map_completed_item_mut(&mut self, item: ThreadItemPayload) -> Option<ExecThreadItem> {
        let raw_id = item.id().to_owned();
        let kind = Self::text_item_kind(&item);
        let allow_empty = match kind {
            Some(kind) => self.text_item_ids.contains_key(&(kind, raw_id.clone())),
            None => self.raw_to_exec_item_id.contains_key(&raw_id),
        };
        let mapped = Self::map_item_with_id(
            item,
            self.show_agent_reasoning,
            self.show_raw_agent_reasoning,
            allow_empty,
            || match kind {
                Some(kind) => self
                    .text_item_ids
                    .remove(&(kind, raw_id.clone()))
                    .unwrap_or_else(|| self.next_item_id()),
                None => self.completed_item_id(&raw_id),
            },
        );
        if kind.is_some() || mapped.is_none() {
            self.reasoning_part_indices
                .retain(|(item_id, _), _| item_id != &raw_id);
        }
        if mapped.is_none() {
            match kind {
                Some(kind) => {
                    self.text_item_ids.remove(&(kind, raw_id));
                }
                None => {
                    self.raw_to_exec_item_id.remove(&raw_id);
                }
            }
        }
        mapped
    }

    /// Map one exposed fragment to its stable public item ID.
    fn text_delta(
        &mut self,
        raw_id: &str,
        item_type: DeltaItemType,
        field: DeltaField,
        delta: String,
        reasoning_kind: Option<ReasoningKind>,
    ) -> Option<ThreadEvent> {
        if delta.is_empty()
            || reasoning_kind.is_some()
                && (!self.show_agent_reasoning
                    || reasoning_kind == Some(ReasoningKind::Trace)
                        && !self.show_raw_agent_reasoning)
        {
            return None;
        }
        Some(ThreadEvent::ItemDelta(ItemDeltaEvent {
            item_id: match item_type {
                DeltaItemType::AgentMessage | DeltaItemType::Reasoning => {
                    self.started_text_item_id(item_type, raw_id)
                }
                DeltaItemType::CommandExecution => self.started_item_id(raw_id),
            },
            item_type,
            field,
            delta,
            reasoning_kind,
        }))
    }

    /// Preserve the separators used by the completed reasoning item's parts.
    fn reasoning_delta(
        &mut self,
        raw_id: &str,
        index: i64,
        mut delta: String,
        kind: ReasoningKind,
    ) -> Option<ThreadEvent> {
        if !self.show_agent_reasoning
            || kind == ReasoningKind::Trace && !self.show_raw_agent_reasoning
            || delta.is_empty()
        {
            return None;
        }
        let last_index = self
            .reasoning_part_indices
            .entry((raw_id.to_string(), kind))
            .or_insert(0);
        if index > *last_index {
            // Each completed part is joined with a newline, including empty parts.
            delta = format!("{}{}", "\n".repeat((index - *last_index) as usize), delta);
            *last_index = index;
        }
        self.text_delta(
            raw_id,
            DeltaItemType::Reasoning,
            match kind {
                ReasoningKind::Summary => DeltaField::Text,
                ReasoningKind::Trace => DeltaField::RawText,
            },
            delta,
            Some(kind),
        )
    }

    // V2 reports Started only after the child exists. Emit the pair together on
    // first sight because cancellation can prevent the second notification.
    fn collect_spawn(&mut self, thread_id: &str, item: &ThreadItem, events: &mut Vec<ThreadEvent>) {
        let ThreadItemPayload::SubAgentActivity {
            kind: SubAgentActivityKind::Started,
            agent_thread_id,
            ..
        } = &item.payload
        else {
            return;
        };
        if !self.spawned_thread_ids.insert(agent_thread_id.clone()) {
            return;
        }

        let id = self.new_typed_item_id(item.id());
        let item = |status| ExecThreadItem {
            id: id.clone(),
            details: ThreadItemDetails::CollabToolCall(CollabToolCallItem {
                tool: CollabTool::SpawnAgent,
                sender_thread_id: thread_id.to_owned(),
                receiver_thread_ids: vec![agent_thread_id.clone()],
                prompt: None,
                agents_states: HashMap::new(),
                status,
            }),
        };
        events.push(ThreadEvent::ItemStarted(ItemStartedEvent {
            item: item(CollabToolCallStatus::InProgress),
        }));
        events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent {
            item: item(CollabToolCallStatus::Completed),
        }));
    }

    fn recover_final_message(
        &mut self,
        events: &mut Vec<ThreadEvent>,
        items: &[impl std::borrow::Borrow<ThreadItemPayload>],
    ) -> Option<String> {
        items
            .iter()
            .rev()
            .find_map(|item| match item.borrow() {
                ThreadItemPayload::AgentMessage { id, text, .. } => {
                    if self.last_agent_message_id.as_ref() != Some(id)
                        && let Some(item) = self.map_completed_item_mut(item.borrow().clone())
                    {
                        events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent { item }));
                    }
                    Some(text.clone())
                }
                _ => None,
            })
            .or_else(|| {
                items.iter().rev().find_map(|item| match item.borrow() {
                    ThreadItemPayload::Plan { text, .. } => Some(text.clone()),
                    _ => None,
                })
            })
    }

    pub fn thread_started_event(session_configured: &SessionConfiguredEvent) -> ThreadEvent {
        ThreadEvent::ThreadStarted(ThreadStartedEvent {
            thread_id: session_configured.thread_id.to_string(),
        })
    }

    pub fn collect_warning(&mut self, message: String) -> CollectedThreadEvents {
        CollectedThreadEvents {
            events: vec![ThreadEvent::ItemCompleted(ItemCompletedEvent {
                item: ExecThreadItem {
                    id: self.next_item_id(),
                    details: ThreadItemDetails::Error(ErrorItem {
                        message,
                        severity: Some(ErrorSeverity::Warning),
                    }),
                },
            })],
            status: CodexStatus::Running,
        }
    }

    pub fn collect_thread_events(
        &mut self,
        notification: ServerNotification,
    ) -> CollectedThreadEvents {
        let mut events = Vec::new();
        let status = match notification {
            ServerNotification::ConfigWarning(notification) => {
                let message = match notification.details {
                    Some(details) if !details.is_empty() => {
                        format!("{} ({details})", notification.summary)
                    }
                    _ => notification.summary,
                };
                return self.collect_warning(message);
            }
            ServerNotification::Warning(notification) => {
                return self.collect_warning(notification.message);
            }
            ServerNotification::Error(notification) => {
                let message = match notification.error.additional_details {
                    Some(details) if !details.is_empty() => {
                        format!("{} ({details})", notification.error.message)
                    }
                    _ => notification.error.message,
                };
                let error = ThreadErrorEvent { message };
                self.last_critical_error = Some(error.clone());
                events.push(ThreadEvent::Error(error));
                CodexStatus::Running
            }
            ServerNotification::DeprecationNotice(notification) => {
                let message = match notification.details {
                    Some(details) if !details.is_empty() => {
                        format!("{} ({details})", notification.summary)
                    }
                    _ => notification.summary,
                };
                return self.collect_warning(message);
            }
            ServerNotification::HookStarted(_) | ServerNotification::HookCompleted(_) => {
                CodexStatus::Running
            }
            ServerNotification::RawResponseItemCompleted(notification) => {
                events.extend(self.raw_tool_event(notification.item));
                CodexStatus::Running
            }
            ServerNotification::ItemStarted(notification) => {
                self.collect_spawn(&notification.thread_id, &notification.item, &mut events);
                if let Some(item) = self.map_started_item(notification.item.payload) {
                    events.push(ThreadEvent::ItemStarted(ItemStartedEvent { item }));
                }
                CodexStatus::Running
            }
            ServerNotification::McpToolCallProgress(progress) => {
                if let Some(call) = self.running_mcp_calls.get_mut(&progress.item_id)
                    && let Some(id) = self.raw_to_exec_item_id.get(&progress.item_id)
                    && !progress.message.trim().is_empty()
                    && call.progress.as_ref() != Some(&progress.message)
                {
                    call.progress = Some(progress.message);
                    events.push(ThreadEvent::ItemUpdated(ItemUpdatedEvent {
                        item: ExecThreadItem {
                            id: id.clone(),
                            details: ThreadItemDetails::McpToolCall(call.clone()),
                        },
                    }));
                }
                CodexStatus::Running
            }
            ServerNotification::ItemCompleted(notification) => {
                self.collect_spawn(&notification.thread_id, &notification.item, &mut events);
                if let Some(item) = self.map_completed_item_mut(notification.item.payload) {
                    if let ThreadItemDetails::AgentMessage(message) = &item.details {
                        self.final_message = Some(message.text.clone());
                    }
                    events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent { item }));
                }
                CodexStatus::Running
            }
            ServerNotification::AgentMessageDelta(notification) => {
                events.extend(self.text_delta(
                    &notification.item_id,
                    DeltaItemType::AgentMessage,
                    DeltaField::Text,
                    notification.delta,
                    None,
                ));
                CodexStatus::Running
            }
            ServerNotification::CommandExecutionOutputDelta(notification) => {
                events.extend(self.text_delta(
                    &notification.item_id,
                    DeltaItemType::CommandExecution,
                    DeltaField::AggregatedOutput,
                    notification.delta,
                    None,
                ));
                CodexStatus::Running
            }
            ServerNotification::ReasoningSummaryTextDelta(notification) => {
                events.extend(self.reasoning_delta(
                    &notification.item_id,
                    notification.summary_index,
                    notification.delta,
                    ReasoningKind::Summary,
                ));
                CodexStatus::Running
            }
            ServerNotification::ReasoningTextDelta(notification) => {
                events.extend(self.reasoning_delta(
                    &notification.item_id,
                    notification.content_index,
                    notification.delta,
                    ReasoningKind::Trace,
                ));
                CodexStatus::Running
            }
            ServerNotification::ModelRerouted(notification) => {
                events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent {
                    item: ExecThreadItem {
                        id: self.next_item_id(),
                        details: ThreadItemDetails::Error(ErrorItem {
                            severity: None,
                            message: format!(
                                "model rerouted: {} -> {} ({:?})",
                                notification.from_model, notification.to_model, notification.reason
                            ),
                        }),
                    },
                }));
                CodexStatus::Running
            }
            ServerNotification::ModelVerification(_) => CodexStatus::Running,
            ServerNotification::ThreadTokenUsageUpdated(notification) => {
                // Compaction can reset the cumulative counters before completion.
                // Keep tokens already observed and start counting from the reset.
                let total = notification.token_usage.total;
                let previous = &mut self.last_total;
                let delta = |old: &mut i64, new: i64| (new - std::mem::replace(old, new)).max(0);
                let usage = &mut self.turn_usage;
                usage.input_tokens += delta(&mut previous.input_tokens, total.input_tokens);
                usage.cached_input_tokens +=
                    delta(&mut previous.cached_input_tokens, total.cached_input_tokens);
                usage.cache_write_input_tokens += delta(
                    &mut previous.cache_write_input_tokens,
                    total.cache_write_input_tokens,
                );
                usage.output_tokens += delta(&mut previous.output_tokens, total.output_tokens);
                usage.reasoning_output_tokens += delta(
                    &mut previous.reasoning_output_tokens,
                    total.reasoning_output_tokens,
                );
                CodexStatus::Running
            }
            ServerNotification::TurnCompleted(notification) => {
                // Even an aborted call without a result is an attempt. Don't invent a completion.
                for pending in std::mem::take(&mut self.pending_tool_calls) {
                    if pending.started_id.is_none() {
                        events.push(ThreadEvent::ItemStarted(ItemStartedEvent {
                            item: ExecThreadItem::tool_call(self.next_item_id(), pending.tool),
                        }));
                    }
                }
                self.running_mcp_calls.clear();
                if let Some(running) = self.running_todo_list.take() {
                    events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent {
                        item: ExecThreadItem {
                            id: running.item_id,
                            details: ThreadItemDetails::TodoList(TodoListItem {
                                items: running.items,
                            }),
                        },
                    }));
                }
                for item in &notification.turn.items {
                    self.collect_spawn(&notification.thread_id, item, &mut events);
                    if self.raw_to_exec_item_id.contains_key(item.id())
                        && let Some(item) = self.map_completed_item_mut(item.payload.clone())
                    {
                        events.push(ThreadEvent::ItemCompleted(ItemCompletedEvent { item }));
                    }
                }
                match notification.turn.status {
                    TurnStatus::Completed => {
                        if let Some(final_message) =
                            self.recover_final_message(&mut events, &notification.turn.items)
                        {
                            self.final_message = Some(final_message);
                        }
                        self.emit_final_message_on_shutdown = true;
                        events.push(ThreadEvent::TurnCompleted(TurnCompletedEvent {
                            usage: std::mem::take(&mut self.turn_usage),
                        }));
                        CodexStatus::InitiateShutdown
                    }
                    TurnStatus::Failed => {
                        self.final_message = None;
                        self.emit_final_message_on_shutdown = false;
                        let error = notification
                            .turn
                            .error
                            .map(|error| ThreadErrorEvent {
                                message: match error.additional_details {
                                    Some(details) if !details.is_empty() => {
                                        format!("{} ({details})", error.message)
                                    }
                                    _ => error.message,
                                },
                            })
                            .or_else(|| self.last_critical_error.clone())
                            .unwrap_or_else(|| ThreadErrorEvent {
                                message: "turn failed".to_string(),
                            });
                        events.push(ThreadEvent::TurnFailed(TurnFailedEvent { error }));
                        CodexStatus::InitiateShutdown
                    }
                    TurnStatus::Interrupted => {
                        self.final_message = None;
                        self.emit_final_message_on_shutdown = false;
                        CodexStatus::InitiateShutdown
                    }
                    TurnStatus::InProgress => CodexStatus::Running,
                }
            }
            ServerNotification::TurnDiffUpdated(_) => CodexStatus::Running,
            ServerNotification::TurnPlanUpdated(notification) => {
                let items = Self::map_todo_items(&notification.plan);
                if let Some(running) = self.running_todo_list.as_mut() {
                    running.items = items.clone();
                    let item_id = running.item_id.clone();
                    events.push(ThreadEvent::ItemUpdated(ItemUpdatedEvent {
                        item: ExecThreadItem {
                            id: item_id,
                            details: ThreadItemDetails::TodoList(TodoListItem { items }),
                        },
                    }));
                } else {
                    let item_id = self.next_item_id();
                    self.running_todo_list = Some(RunningTodoList {
                        item_id: item_id.clone(),
                        items: items.clone(),
                    });
                    events.push(ThreadEvent::ItemStarted(ItemStartedEvent {
                        item: ExecThreadItem {
                            id: item_id,
                            details: ThreadItemDetails::TodoList(TodoListItem { items }),
                        },
                    }));
                }
                CodexStatus::Running
            }
            ServerNotification::TurnStarted(_) => {
                self.final_message = None;
                self.last_agent_message_id = None;
                self.running_mcp_calls.clear();
                self.spawned_thread_ids.clear();
                events.push(ThreadEvent::TurnStarted(TurnStartedEvent {}));
                CodexStatus::Running
            }
            _ => CodexStatus::Running,
        };

        CollectedThreadEvents { events, status }
    }
}

impl EventProcessor for EventProcessorWithJsonOutput {
    fn output(&mut self) -> &mut crate::event_processor::ExecOutput {
        &mut self.output
    }

    fn print_config_summary(
        &mut self,
        config: &Config,
        _: &str,
        session_configured: &SessionConfiguredEvent,
        _: &[PathUri],
    ) {
        self.set_reasoning_visibility(config.hide_agent_reasoning, config.show_raw_agent_reasoning);
        self.emit(Self::thread_started_event(session_configured));
    }

    fn print_thread_started(&mut self, thread_id: &str) {
        self.emit(ThreadEvent::ThreadStarted(ThreadStartedEvent {
            thread_id: thread_id.to_owned(),
        }));
    }

    fn process_server_notification(&mut self, notification: ServerNotification) -> CodexStatus {
        let collected = self.collect_thread_events(notification);
        for event in collected.events {
            self.emit(event);
        }
        collected.status
    }

    fn process_warning(&mut self, message: String) -> CodexStatus {
        let collected = self.collect_warning(message);
        for event in collected.events {
            self.emit(event);
        }
        collected.status
    }

    fn print_final_output(&mut self, output: Option<BoundOutput>) -> anyhow::Result<()> {
        if self.emit_final_message_on_shutdown
            && let (Some(path), Some(file)) = (self.last_message_path.as_deref(), output)
        {
            self.output
                .handle_last_message(self.final_message.as_deref(), path, file)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "event_processor_with_jsonl_output_tests.rs"]
mod tests;
