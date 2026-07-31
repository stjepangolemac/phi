use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{self, Write},
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEvent, KeyModifiers,
    KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use futures_util::{FutureExt, StreamExt, future::pending};
use phi_runtime::{
    CommandAction, CommandCatalog, CommandExecution, CommandInvocation, Handle, RunOptions,
    RuntimeEvent,
};
use pulldown_cmark::{
    CodeBlockKind, Event as MarkdownEvent, Options as MarkdownOptions, Parser as MarkdownParser,
    Tag as MarkdownTag, TagEnd as MarkdownTagEnd,
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph},
};
use throbber_widgets_tui::{BRAILLE_SIX, Throbber, ThrobberState};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

mod composer;

use composer::Composer;

const MAX_CLIPBOARD_TEXT_BYTES: usize = 64 * 1024;

#[derive(Clone)]
struct PhiMarkdown;

impl tui_markdown::StyleSheet for PhiMarkdown {
    fn heading(&self, _level: u8) -> Style {
        Style::default()
            .fg(Color::Rgb(225, 225, 220))
            .add_modifier(Modifier::BOLD)
    }

    fn code(&self) -> Style {
        Style::default()
            .fg(Color::Rgb(200, 200, 195))
            .bg(Color::Rgb(27, 28, 31))
    }

    fn link(&self) -> Style {
        Style::default()
            .fg(Color::LightBlue)
            .add_modifier(Modifier::UNDERLINED)
    }

    fn blockquote(&self) -> Style {
        Style::default()
            .fg(Color::Gray)
            .add_modifier(Modifier::ITALIC)
    }

    fn heading_meta(&self) -> Style {
        Style::default().fg(Color::DarkGray)
    }

    fn metadata_block(&self) -> Style {
        Style::default().fg(Color::DarkGray)
    }
}

#[derive(Clone)]
enum Picker {
    Session {
        sessions: Vec<phi_runtime::SessionInfo>,
        selected: usize,
    },
    Model {
        selected: usize,
    },
    Reasoning {
        model: String,
        selected: usize,
    },
    ServiceTier {
        model: String,
        reasoning: String,
        selected: usize,
    },
}

struct PickerItem {
    label: String,
    description: String,
    value: String,
}

struct App {
    options: RunOptions,
    catalog: CommandCatalog,
    session_id: Option<String>,
    transcript: Vec<(String, String)>,
    history_hydrated: bool,
    current_model: String,
    current_model_revision: u64,
    current_model_cache: Option<RenderedLiveModel>,
    current_commentary: Option<usize>,
    current_reasoning_summary: Option<usize>,
    composer: Composer,
    handle: Option<Handle>,
    command_task: Option<tokio::task::JoinHandle<Result<CommandExecution>>>,
    picker: Option<Picker>,
    status: String,
    estimated_tokens: Option<u64>,
    token_budget: Option<u64>,
    input_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    output_tokens: Option<u64>,
    compactions: u64,
    turn_started: Option<Instant>,
    compaction_started: Option<Instant>,
    throbber_state: ThrobberState,
    tool_started: HashMap<String, (String, Instant)>,
    tool_blocks: HashMap<String, usize>,
    action_groups: HashMap<String, ActionGroup>,
    compute_jobs: HashSet<String>,
    compute_executions: HashMap<String, String>,
    final_response_rendered: bool,
    command_filter: Option<String>,
    command_selected: usize,
    message_history: Vec<String>,
    steering_queue: VecDeque<String>,
    next_turn_queue: VecDeque<String>,
    restart_after_cancel: Option<Vec<String>>,
    history_index: Option<usize>,
    history_draft: String,
    composer_width: usize,
    scroll: usize,
    follow: bool,
    transcript_cache: Vec<Option<RenderedTranscriptBlock>>,
    transcript_offsets: Vec<usize>,
    selection: Option<TranscriptSelection>,
    selection_viewport: Option<SelectionViewport>,
    #[cfg(test)]
    transcript_render_count: usize,
    #[cfg(test)]
    current_model_render_count: usize,
    quit: bool,
}

struct RenderedTranscriptBlock {
    width: usize,
    kind: TranscriptBlockKind,
    previous_kind: Option<TranscriptBlockKind>,
    lines: Vec<Line<'static>>,
    copy_lines: Vec<CopyLine>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct SelectionPoint {
    row: usize,
    column: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TranscriptSelection {
    anchor: SelectionPoint,
    head: SelectionPoint,
    width: usize,
    dragging: bool,
    drag_occurred: bool,
    edge_scroll: Option<EdgeScroll>,
    mouse_column: u16,
    mouse_row: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EdgeScroll {
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SelectionViewport {
    area: Rect,
    screen_row: u16,
    first_row: usize,
    rows: usize,
    width: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CopyBreak {
    None,
    Hard(usize),
    Block,
}

#[derive(Debug, Eq, PartialEq)]
struct CopyLine {
    column: usize,
    text: Option<String>,
    break_after: CopyBreak,
}

#[derive(Debug, Eq, PartialEq)]
struct ClipboardSelection {
    text: String,
    truncated: bool,
}

impl CopyLine {
    fn content(column: usize, text: String) -> Self {
        Self {
            column,
            text: Some(text),
            break_after: CopyBreak::None,
        }
    }

    fn ui() -> Self {
        Self {
            column: 0,
            text: None,
            break_after: CopyBreak::None,
        }
    }

    fn boundary() -> Self {
        Self {
            break_after: CopyBreak::Block,
            ..Self::ui()
        }
    }
}

struct ActionGroup {
    started: Instant,
    actions: Vec<ActionTrace>,
}

struct ActionTrace {
    call_id: String,
    label: String,
    started: Instant,
    duration_ms: Option<u64>,
    error: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TranscriptBlockKind {
    User,
    Assistant,
    Commentary,
    Reasoning,
    Tool,
    Actions,
    Note,
    Error,
    ResponseStart,
    TurnEnd,
    CompactionEnd,
    Activity,
}

impl TranscriptBlockKind {
    fn from_role(role: &str) -> Self {
        match role {
            "you" => Self::User,
            "phi" => Self::Assistant,
            "commentary" => Self::Commentary,
            "reasoning_summary" => Self::Reasoning,
            "tool" => Self::Tool,
            "actions" => Self::Actions,
            "error" => Self::Error,
            "response_start" => Self::ResponseStart,
            "turn_end" => Self::TurnEnd,
            "compaction_end" => Self::CompactionEnd,
            _ => Self::Note,
        }
    }
}

struct RenderedLiveModel {
    revision: u64,
    block: RenderedTranscriptBlock,
}

impl App {
    fn new(options: RunOptions, catalog: CommandCatalog) -> Self {
        let token_budget = selected_context_window(&catalog);
        let transcript = if options.session_id.is_none() {
            vec![(
                "note".into(),
                format!(
                    "Ready in {}\n\nType / for commands.",
                    compact_path(&options.workspace)
                ),
            )]
        } else {
            Vec::new()
        };
        let transcript_cache = (0..transcript.len()).map(|_| None).collect();
        Self {
            session_id: options.session_id.clone(),
            options,
            catalog,
            transcript,
            history_hydrated: false,
            current_model: String::new(),
            current_model_revision: 0,
            current_model_cache: None,
            current_commentary: None,
            current_reasoning_summary: None,
            composer: Composer::default(),
            handle: None,
            command_task: None,
            picker: None,
            status: "ready".into(),
            estimated_tokens: token_budget.map(|_| 0),
            token_budget,
            input_tokens: None,
            cached_tokens: None,
            cache_write_tokens: None,
            output_tokens: None,
            compactions: 0,
            turn_started: None,
            compaction_started: None,
            throbber_state: ThrobberState::default(),
            tool_started: HashMap::new(),
            tool_blocks: HashMap::new(),
            action_groups: HashMap::new(),
            compute_jobs: HashSet::new(),
            compute_executions: HashMap::new(),
            final_response_rendered: false,
            command_filter: None,
            command_selected: 0,
            message_history: Vec::new(),
            steering_queue: VecDeque::new(),
            next_turn_queue: VecDeque::new(),
            restart_after_cancel: None,
            history_index: None,
            history_draft: String::new(),
            composer_width: 80,
            scroll: 0,
            follow: true,
            transcript_cache,
            transcript_offsets: Vec::new(),
            selection: None,
            selection_viewport: None,
            #[cfg(test)]
            transcript_render_count: 0,
            #[cfg(test)]
            current_model_render_count: 0,
            quit: false,
        }
    }

    fn push_transcript(&mut self, role: impl Into<String>, content: impl Into<String>) {
        self.clear_transcript_selection();
        self.transcript.push((role.into(), content.into()));
        self.transcript_cache.push(None);
    }

    fn transcript_changed(&mut self, index: usize) {
        self.clear_transcript_selection();
        if let Some(cache) = self.transcript_cache.get_mut(index) {
            *cache = None;
        }
    }

    fn current_model_changed(&mut self) {
        self.clear_transcript_selection();
        self.current_model_revision = self.current_model_revision.wrapping_add(1);
        self.current_model_cache = None;
    }

    fn clear_transcript_selection(&mut self) {
        self.selection = None;
        self.selection_viewport = None;
    }

    fn on_tick(&mut self) {
        if self.turn_started.is_some() {
            self.throbber_state.calc_next();
        }
        let executions = self.action_groups.keys().cloned().collect::<Vec<_>>();
        for execution_id in executions {
            self.refresh_action_group(&execution_id, false, None);
        }
        self.auto_scroll_selection();
    }

    fn refresh_action_group(&mut self, execution_id: &str, completed: bool, failure: Option<&str>) {
        let Some(group) = self.action_groups.get(execution_id) else {
            return;
        };
        let Some(index) = self.tool_blocks.get(execution_id).copied() else {
            return;
        };
        let content = action_group_content(group, completed, failure);
        if let Some((_, transcript)) = self.transcript.get_mut(index) {
            *transcript = content;
            self.transcript_changed(index);
        }
    }

    fn submit(&mut self) {
        if self.handle.is_some() {
            self.queue_for_current_turn();
            return;
        }
        if self.busy() {
            return;
        }
        self.command_filter = None;
        self.command_selected = 0;
        let prompt = self.composer.take();
        if prompt.trim().is_empty() {
            return;
        }
        self.options.session_id = self.session_id.clone();
        if let Some(invocation) = CommandInvocation::parse(&prompt) {
            match invocation.name.as_str() {
                "help" if invocation.arguments.is_empty() => {
                    self.push_transcript("note", self.help());
                }
                "keys" if invocation.arguments.is_empty() => {
                    self.push_transcript("note", self.keybinding_help());
                }
                "keys" => self.push_transcript("error", "usage: /keys"),
                "model" if invocation.arguments.is_empty() => self.open_model_picker(),
                _ => self.start_command(invocation),
            }
            self.follow = true;
            return;
        }
        self.push_transcript("you", prompt.clone());
        self.message_history.push(prompt.clone());
        self.history_index = None;
        self.history_draft.clear();
        self.handle = Some(phi_runtime::start(self.options.clone(), prompt));
        self.turn_started = Some(Instant::now());
        self.final_response_rendered = false;
        self.status = "working".into();
        self.follow = true;
    }

    fn take_composer_message(&mut self) -> Option<String> {
        self.command_filter = None;
        self.command_selected = 0;
        let message = self.composer.take();
        (!message.trim().is_empty()).then_some(message)
    }

    fn queue_for_current_turn(&mut self) {
        let Some(message) = self.take_composer_message() else {
            return;
        };
        if let Some(handle) = &self.handle {
            handle.queue_messages(vec![message.clone()]);
        }
        self.steering_queue.push_back(message);
        self.follow = true;
    }

    fn queue_for_next_turn(&mut self) {
        if self.handle.is_none() {
            return;
        }
        let Some(message) = self.take_composer_message() else {
            return;
        };
        self.next_turn_queue.push_back(message);
        self.follow = true;
    }

    fn start_messages(&mut self, messages: Vec<String>) {
        self.start_messages_with_display(messages, true);
    }

    fn start_messages_with_display(&mut self, messages: Vec<String>, display: bool) {
        if messages.is_empty() {
            return;
        }
        self.options.session_id = self.session_id.clone();
        if display {
            self.display_user_messages(&messages);
        }
        self.handle = Some(phi_runtime::start_messages(self.options.clone(), messages));
        self.turn_started = Some(Instant::now());
        self.final_response_rendered = false;
        self.status = "working".into();
        self.follow = true;
    }

    fn display_user_messages(&mut self, messages: &[String]) {
        for message in messages {
            self.push_transcript("you", message.clone());
            self.message_history.push(message.clone());
        }
        self.history_index = None;
        self.history_draft.clear();
        self.follow = true;
    }

    fn remove_displayed_restart_messages(&mut self, messages: &[String]) {
        self.clear_transcript_selection();
        for message in messages.iter().rev() {
            if let Some(index) = self
                .transcript
                .iter()
                .rposition(|(role, content)| role == "you" && content == message)
            {
                self.transcript.remove(index);
                self.transcript_cache.remove(index);
            }
            if let Some(index) = self
                .message_history
                .iter()
                .rposition(|content| content == message)
            {
                self.message_history.remove(index);
            }
        }
        self.transcript_offsets.clear();
    }

    fn start_next_queued_turn(&mut self) {
        if let Some(message) = self.next_turn_queue.pop_front() {
            self.start_messages(vec![message]);
        }
    }

    fn busy(&self) -> bool {
        self.handle.is_some() || self.command_task.is_some() || self.picker.is_some()
    }

    fn composer_locked(&self) -> bool {
        self.command_task.is_some() || self.picker.is_some()
    }

    fn help(&self) -> String {
        self.catalog
            .commands
            .iter()
            .map(|command| format!("{} — {}", command.usage, command.description))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn keybinding_help(&self) -> String {
        let detail =
            |value: Option<u64>| value.map_or_else(|| "—".into(), |value| value.to_string());
        let context = match (self.estimated_tokens, self.token_budget) {
            (Some(used), Some(budget)) => format!("{used} / {budget}"),
            _ => "—".into(),
        };
        format!(
            "## Keys\n\n\
• **Send / steer:** `Enter` sends when idle or queues guidance for the active turn.\n\
• **Queue next turn:** `Tab` during an active turn.\n\
• **New line:** `Shift+Enter` or `Ctrl+Enter`.\n\
• **Move:** arrow keys; `Alt+Left/Right` or `Alt+B/F` by word; `Home/End` or `Ctrl+A/E` by line; `Cmd+Up/Down` to the start/end.\n\
• **Delete:** `Backspace/Delete`; `Alt+Backspace` by word; `Ctrl+U` or `Cmd+Backspace` to line start.\n\
• **History:** `Up/Down` at the first/last composer row.\n\
• **Scroll:** `Shift+Up/Down`, `PageUp/PageDown`, or mouse wheel.\n\
• **Copy transcript:** drag with the left mouse button. Release to copy up to 64 KiB through OSC 52; the terminal must allow clipboard writes and multiplexers must pass them through.\n\
• **Commands:** type `/`, then use `Up/Down` and `Enter`.\n\
• **Cancel:** `Ctrl+C` cancels an active turn and its detached jobs; `Esc` removes queued input before cancelling the turn. `Ctrl+C` quits when idle.\n\
• **Picker:** `Up/Down`, `Enter` to select, `Esc` to cancel.\n\n\
## Token details\n\n\
• Context: {context}\n\
• Input: {}\n\
• Cached input: {}\n\
• Cache write: {}\n\
• Output: {}",
            detail(self.input_tokens),
            detail(self.cached_tokens),
            detail(self.cache_write_tokens),
            detail(self.output_tokens),
        )
    }

    fn start_command(&mut self, invocation: CommandInvocation) {
        let options = self.options.clone();
        self.command_task = Some(tokio::task::spawn_blocking(move || {
            phi_runtime::execute_command(&options, &invocation)
        }));
        self.status = "command".into();
    }

    fn on_command(&mut self, result: Result<CommandExecution>) {
        match result {
            Ok(execution) => {
                self.session_id = Some(execution.session_id);
                self.options.session_id = self.session_id.clone();
                let models = std::mem::take(&mut self.catalog.models);
                self.catalog = execution.catalog;
                self.catalog.models = models;
                self.token_budget = selected_context_window(&self.catalog);
                if execution.action == CommandAction::NewSession {
                    self.reset_chat_state();
                }
                self.push_transcript(execution.role, execution.content);
            }
            Err(error) => self.push_transcript("error", error.to_string()),
        }
        self.status = "ready".into();
    }

    fn reset_chat_state(&mut self) {
        self.clear_transcript_selection();
        self.transcript.clear();
        self.history_hydrated = false;
        self.transcript_cache.clear();
        self.transcript_offsets.clear();
        self.current_model.clear();
        self.current_model_changed();
        self.current_reasoning_summary = None;
        self.estimated_tokens = self.token_budget.map(|_| 0);
        self.input_tokens = None;
        self.cached_tokens = None;
        self.cache_write_tokens = None;
        self.output_tokens = None;
        self.compactions = 0;
        self.turn_started = None;
        self.compaction_started = None;
        self.tool_started.clear();
        self.tool_blocks.clear();
        self.action_groups.clear();
        self.compute_jobs.clear();
        self.compute_executions.clear();
        self.final_response_rendered = false;
        self.command_filter = None;
        self.command_selected = 0;
        self.message_history.clear();
        self.steering_queue.clear();
        self.next_turn_queue.clear();
        self.restart_after_cancel = None;
        self.history_index = None;
        self.history_draft.clear();
        self.scroll = 0;
        self.follow = true;
    }

    fn open_model_picker(&mut self) {
        let selected = self
            .catalog
            .selected_model
            .as_deref()
            .and_then(|current| {
                self.catalog
                    .models
                    .iter()
                    .position(|model| model.id == current)
            })
            .unwrap_or_default();
        self.picker = Some(Picker::Model { selected });
    }

    fn on_picker_key(&mut self, key: KeyEvent) {
        let Some(mut picker) = self.picker.take() else {
            return;
        };
        if matches!(picker, Picker::Session { .. })
            && key.code == KeyCode::Char('c')
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            self.quit = true;
            return;
        }
        let options = picker_options(&picker, &self.catalog);
        let selected = match &mut picker {
            Picker::Session { selected, .. }
            | Picker::Model { selected }
            | Picker::Reasoning { selected, .. }
            | Picker::ServiceTier { selected, .. } => selected,
        };
        match key.code {
            KeyCode::Up => *selected = selected.saturating_sub(1),
            KeyCode::Down => {
                *selected = (*selected + 1).min(options.len().saturating_sub(1));
            }
            KeyCode::Esc => {
                let stage = match picker {
                    Picker::Session { .. } => {
                        self.quit = true;
                        return;
                    }
                    Picker::Model { .. } => "Model",
                    Picker::Reasoning { .. } => "Reasoning",
                    Picker::ServiceTier { .. } => "Service tier",
                };
                self.push_transcript("note", format!("{stage} selection cancelled."));
                self.follow = true;
                return;
            }
            KeyCode::Enter => {
                let Some(value) = options.get(*selected).map(|option| option.value.clone()) else {
                    let message = if matches!(picker, Picker::Session { .. }) {
                        "No saved sessions."
                    } else {
                        "No models available."
                    };
                    self.push_transcript("error", message);
                    self.picker = Some(picker);
                    return;
                };
                picker = match picker {
                    Picker::Session { .. } => match self.resume_session(&value) {
                        Ok(()) => return,
                        Err(error) => {
                            self.push_transcript("error", error.to_string());
                            self.picker = Some(picker);
                            return;
                        }
                    },
                    Picker::Model { .. } => {
                        let model = self
                            .catalog
                            .models
                            .iter()
                            .find(|model| model.id == value)
                            .cloned()
                            .expect("picker model comes from catalog");
                        if model.reasoning.is_empty() {
                            return self.finish_model_picker(
                                model.id,
                                model.default_reasoning,
                                model.default_service_tier,
                            );
                        }
                        let selected = model
                            .reasoning
                            .iter()
                            .position(|option| option.id() == model.default_reasoning)
                            .unwrap_or_default();
                        Picker::Reasoning {
                            model: model.id,
                            selected,
                        }
                    }
                    Picker::Reasoning { model, .. } => {
                        let spec = self
                            .catalog
                            .models
                            .iter()
                            .find(|candidate| candidate.id == model)
                            .cloned()
                            .expect("picker model comes from catalog");
                        if spec.service_tiers.is_empty() {
                            return self.finish_model_picker(
                                model,
                                value,
                                spec.default_service_tier,
                            );
                        }
                        let selected = spec
                            .service_tiers
                            .iter()
                            .position(|option| option.id() == spec.default_service_tier)
                            .unwrap_or_default();
                        Picker::ServiceTier {
                            model,
                            reasoning: value,
                            selected,
                        }
                    }
                    Picker::ServiceTier {
                        model, reasoning, ..
                    } => return self.finish_model_picker(model, reasoning, value),
                };
            }
            _ => {}
        }
        self.picker = Some(picker);
    }

    fn finish_model_picker(&mut self, model: String, reasoning: String, tier: String) {
        self.start_command(model_selection_invocation(model, reasoning, tier));
    }

    fn resume_session(&mut self, id: &str) -> Result<()> {
        let mut options = self.options.clone();
        options.session_id = Some(id.into());
        let history = phi_runtime::session_history(&options, id)?;
        let catalog = phi_runtime::command_catalog(&options)?;
        self.options = options;
        self.session_id = Some(id.into());
        self.catalog = catalog;
        self.token_budget = selected_context_window(&self.catalog);
        self.clear_transcript_selection();
        self.transcript.clear();
        self.transcript_cache.clear();
        self.transcript_offsets.clear();
        self.history_hydrated = false;
        self.restore_history(history);
        self.follow = true;
        Ok(())
    }

    fn on_runtime(&mut self, event: RuntimeEvent) {
        match event {
            RuntimeEvent::Session { id } => self.session_id = Some(id),
            RuntimeEvent::History { messages } => self.restore_history(messages),
            RuntimeEvent::UserMessage { .. } => self.history_hydrated = true,
            RuntimeEvent::QueuedMessagesInjected { contents } => {
                for content in &contents {
                    if self.steering_queue.front() == Some(content) {
                        self.steering_queue.pop_front();
                    } else if let Some(index) = self
                        .steering_queue
                        .iter()
                        .position(|queued| queued == content)
                    {
                        self.steering_queue.remove(index);
                    }
                    let already_displayed = self
                        .restart_after_cancel
                        .as_ref()
                        .is_some_and(|messages| messages.contains(content));
                    if !already_displayed {
                        self.push_transcript("you", content.clone());
                        self.message_history.push(content.clone());
                    }
                }
                self.history_index = None;
                self.history_draft.clear();
                self.follow = true;
            }
            RuntimeEvent::ContextUpdated {
                estimated_tokens,
                token_budget,
                compactions,
                input_tokens,
                cached_tokens,
                cache_write_tokens,
                output_tokens,
            } => {
                if compactions > self.compactions {
                    let before = self.estimated_tokens.unwrap_or_default();
                    let elapsed = self
                        .compaction_started
                        .take()
                        .map_or(Duration::ZERO, |time| time.elapsed());
                    self.push_transcript(
                        "compaction_end",
                        format!(
                            "Compacted in {} · context {} → {} tokens",
                            human_duration(elapsed),
                            before,
                            estimated_tokens
                        ),
                    );
                }
                self.estimated_tokens = Some(estimated_tokens);
                self.token_budget = Some(token_budget);
                self.input_tokens = input_tokens;
                self.cached_tokens = cached_tokens;
                self.cache_write_tokens = cache_write_tokens;
                self.output_tokens = output_tokens;
                self.compactions = compactions;
            }
            RuntimeEvent::CatalogUpdated { catalog } => {
                self.catalog = catalog;
                self.token_budget = selected_context_window(&self.catalog);
            }
            RuntimeEvent::ActivityChanged { activity } => match activity.as_str() {
                "compacting" | "selective_compacting" => {
                    self.final_response_rendered = !self.current_model.trim().is_empty();
                    self.flush_model();
                    self.compaction_started = Some(Instant::now());
                    self.status = "compacting".into();
                }
                "working" => {
                    if self.turn_started.is_none() {
                        self.turn_started = Some(Instant::now());
                    }
                    self.status = activity;
                }
                activity if activity.starts_with("reconnecting ") => {
                    self.status = activity.into();
                }
                _ => {}
            },
            RuntimeEvent::ModelDelta { content } => {
                self.current_commentary = None;
                self.current_reasoning_summary = None;
                let starts_response =
                    self.current_model.trim().is_empty() && !content.trim().is_empty();
                if starts_response {
                    self.mark_response_start_after_activity();
                }
                self.current_model.push_str(&content);
                if self.current_model.trim().is_empty() {
                    return;
                }
                self.current_model_changed();
            }
            RuntimeEvent::CommentaryDelta { content } => {
                self.flush_model();
                let index = if let Some(index) = self.current_commentary {
                    index
                } else {
                    let index = self.transcript.len();
                    self.push_transcript("commentary", "");
                    self.current_commentary = Some(index);
                    index
                };
                if let Some((_, commentary)) = self.transcript.get_mut(index) {
                    commentary.push_str(&content);
                    self.transcript_changed(index);
                }
            }
            RuntimeEvent::CommentaryStarted => {
                self.flush_model();
                self.current_commentary = None;
            }
            RuntimeEvent::ReasoningSummaryDelta { content } => {
                self.current_commentary = None;
                self.flush_model();
                let index = if let Some(index) = self.current_reasoning_summary {
                    index
                } else {
                    let index = self.transcript.len();
                    self.push_transcript("reasoning_summary", "");
                    self.current_reasoning_summary = Some(index);
                    index
                };
                if let Some((_, summary)) = self.transcript.get_mut(index) {
                    summary.push_str(&content);
                    self.transcript_changed(index);
                }
            }
            RuntimeEvent::ToolStarted {
                call_id,
                name,
                arguments: _,
            } => {
                self.current_commentary = None;
                self.current_reasoning_summary = None;
                self.flush_model();
                self.tool_started
                    .insert(call_id.clone(), (name.clone(), Instant::now()));
                let (role, content) = match name.as_str() {
                    "compute" => {
                        self.action_groups.insert(
                            call_id.clone(),
                            ActionGroup {
                                started: Instant::now(),
                                actions: Vec::new(),
                            },
                        );
                        ("actions", "Working".into())
                    }
                    _ => ("tool", format!("Ran `{name}`")),
                };
                let block = self.transcript.len();
                self.push_transcript(role, content);
                self.tool_blocks.insert(call_id, block);
            }
            RuntimeEvent::ToolOutput { .. } => {}
            RuntimeEvent::ToolCompleted {
                call_id,
                name,
                result,
            } => {
                let elapsed = self
                    .tool_started
                    .remove(&call_id)
                    .filter(|(started_name, _)| started_name == &name)
                    .map_or(Duration::ZERO, |(_, started)| started.elapsed());
                let detached = name == "compute"
                    && result["status"] == "running"
                    && self
                        .compute_executions
                        .values()
                        .any(|value| value == &call_id);
                let block = if detached {
                    self.tool_blocks.get(&call_id).copied()
                } else {
                    self.tool_blocks.remove(&call_id)
                };
                if let Some(index) = block
                    && let Some((_, content)) = self.transcript.get_mut(index)
                {
                    if name == "compute" {
                        let failure = result["error"]
                            .as_str()
                            .or_else(|| result["error"]["message"].as_str());
                        if detached {
                            if let Some(group) = self.action_groups.get(&call_id) {
                                *content = action_group_content(group, false, None);
                            }
                        } else if let Some(group) = self.action_groups.remove(&call_id) {
                            *content = action_group_content(&group, true, failure);
                        } else {
                            *content = if let Some(error) = failure {
                                format!("Failed · {}\n× {error}", human_duration(elapsed))
                            } else {
                                format!("Completed · {}", human_duration(elapsed))
                            };
                        }
                    } else {
                        let result = tool_result(&result);
                        if !result.is_empty() {
                            content.push_str("\n\n");
                            content.push_str(&result);
                        }
                    }
                    self.transcript_changed(index);
                }
            }
            RuntimeEvent::CapabilityStarted {
                execution_id,
                call_id,
                name: _,
                label,
            } => {
                if let Some(group) = self.action_groups.get_mut(&execution_id) {
                    group.actions.push(ActionTrace {
                        call_id,
                        label,
                        started: Instant::now(),
                        duration_ms: None,
                        error: None,
                    });
                    self.refresh_action_group(&execution_id, false, None);
                }
            }
            RuntimeEvent::CapabilityCompleted {
                execution_id,
                call_id,
                name: _,
                duration_ms,
                error,
            } => {
                if let Some(group) = self.action_groups.get_mut(&execution_id)
                    && let Some(action) = group
                        .actions
                        .iter_mut()
                        .find(|action| action.call_id == call_id)
                {
                    action.duration_ms = Some(duration_ms);
                    action.error = error;
                    self.refresh_action_group(&execution_id, false, None);
                }
            }
            RuntimeEvent::ComputeDetached {
                job_id,
                execution_id,
            } => {
                self.compute_jobs.insert(job_id.clone());
                self.compute_executions.insert(job_id, execution_id);
                self.status = "waiting for compute jobs".into();
            }
            RuntimeEvent::ComputeCompleted { job_id } => {
                self.compute_jobs.remove(&job_id);
                if let Some(execution_id) = self.compute_executions.remove(&job_id) {
                    self.refresh_action_group(&execution_id, true, None);
                    self.action_groups.remove(&execution_id);
                    self.tool_blocks.remove(&execution_id);
                }
                self.status = "processing compute completion".into();
            }
            RuntimeEvent::Finished { content } => {
                self.history_hydrated = true;
                self.current_commentary = None;
                self.current_reasoning_summary = None;
                if !self.final_response_rendered
                    && self.current_model.trim().is_empty()
                    && !content.trim().is_empty()
                {
                    self.mark_response_start_after_activity();
                    self.current_model = content;
                    self.current_model_changed();
                }
                self.flush_model();
                self.compaction_started = None;
                self.tool_started.clear();
                let detached = self
                    .compute_executions
                    .values()
                    .cloned()
                    .collect::<HashSet<_>>();
                self.tool_blocks
                    .retain(|execution_id, _| detached.contains(execution_id));
                self.action_groups
                    .retain(|execution_id, _| detached.contains(execution_id));
                self.final_response_rendered = false;
                if self.compute_jobs.is_empty() {
                    let elapsed = self
                        .turn_started
                        .take()
                        .map_or(Duration::ZERO, |time| time.elapsed());
                    self.push_transcript(
                        "turn_end",
                        format!("Worked for {}", human_duration(elapsed)),
                    );
                    self.handle = None;
                    self.status = "ready".into();
                    if !self.steering_queue.is_empty() {
                        let messages = self.steering_queue.drain(..).collect();
                        self.start_messages(messages);
                    } else {
                        self.start_next_queued_turn();
                    }
                } else {
                    self.status = "waiting for compute jobs".into();
                }
            }
            RuntimeEvent::Error { message } => {
                self.current_commentary = None;
                self.current_reasoning_summary = None;
                self.flush_model();
                let restarting = message == "cancelled" && self.restart_after_cancel.is_some();
                if !restarting {
                    self.push_transcript(
                        "error",
                        if message == "cancelled" {
                            "Cancelled by user".into()
                        } else {
                            message.clone()
                        },
                    );
                }
                let execution_ids = self.action_groups.keys().cloned().collect::<Vec<_>>();
                for execution_id in execution_ids {
                    if message == "cancelled"
                        && let Some(group) = self.action_groups.get_mut(&execution_id)
                    {
                        for action in &mut group.actions {
                            if action.duration_ms.is_none() {
                                action.duration_ms = Some(
                                    action
                                        .started
                                        .elapsed()
                                        .as_millis()
                                        .min(u128::from(u64::MAX))
                                        as u64,
                                );
                                action.error = Some("Cancelled".into());
                            }
                        }
                    }
                    self.refresh_action_group(&execution_id, true, Some(&message));
                }
                self.handle = None;
                self.turn_started = None;
                self.compaction_started = None;
                self.tool_started.clear();
                self.tool_blocks.clear();
                self.action_groups.clear();
                self.compute_jobs.clear();
                self.compute_executions.clear();
                self.final_response_rendered = false;
                self.status = "ready".into();
                if restarting {
                    let mut messages = self.restart_after_cancel.take().unwrap_or_default();
                    let queued = self.steering_queue.drain(..).collect::<Vec<_>>();
                    self.display_user_messages(&queued);
                    messages.extend(queued);
                    self.start_messages_with_display(messages, false);
                } else {
                    if let Some(messages) = self.restart_after_cancel.take() {
                        self.remove_displayed_restart_messages(&messages);
                    }
                    self.start_next_queued_turn();
                }
            }
        }
    }

    fn flush_model(&mut self) {
        if self.current_model.trim().is_empty() {
            if !self.current_model.is_empty() {
                self.current_model.clear();
                self.current_model_changed();
            }
            return;
        }
        let content = std::mem::take(&mut self.current_model);
        self.current_model_changed();
        self.push_transcript("phi", content);
    }

    fn restore_history(&mut self, messages: Vec<serde_json::Value>) {
        if self.history_hydrated {
            return;
        }
        self.clear_transcript_selection();
        let trailing = std::mem::take(&mut self.transcript);
        self.transcript_cache.clear();
        let mut tool_names = HashMap::new();
        for message in messages {
            match message["kind"].as_str() {
                Some("message") => {
                    let content = message["content"].as_str().unwrap_or_default();
                    if content.trim().is_empty() {
                        continue;
                    }
                    match message["role"].as_str() {
                        Some("user") => self.push_transcript("you", content),
                        Some("assistant") if message["phase"] == "commentary" => {
                            self.push_transcript("commentary", content)
                        }
                        Some("assistant") => {
                            self.mark_response_start_after_activity();
                            self.push_transcript("phi", content);
                        }
                        _ => {}
                    }
                }
                Some("reasoning_summary") => {
                    let content = message["content"].as_str().unwrap_or_default();
                    if !content.trim().is_empty() {
                        self.push_transcript("reasoning_summary", content);
                    }
                }
                Some("tool_call") => {
                    let call_id = message["call_id"].as_str().unwrap_or_default().to_owned();
                    let name = match message["name"].as_str().unwrap_or_default() {
                        // `execute` was the pre-compute lifecycle tool name. Keep
                        // this alias confined to persisted history hydration.
                        "execute" => "compute".to_owned(),
                        name => name.to_owned(),
                    };
                    let arguments = message["arguments"]
                        .as_str()
                        .and_then(|value| serde_json::from_str(value).ok())
                        .unwrap_or_else(|| message["arguments"].clone());
                    tool_names.insert(call_id.clone(), name.clone());
                    self.on_runtime(RuntimeEvent::ToolStarted {
                        call_id,
                        name,
                        arguments,
                    });
                }
                Some("tool_result") => {
                    let call_id = message["call_id"].as_str().unwrap_or_default().to_owned();
                    let name = tool_names.get(&call_id).cloned().unwrap_or_default();
                    let result = message["content"]
                        .as_str()
                        .and_then(|value| serde_json::from_str(value).ok())
                        .unwrap_or_else(|| message["content"].clone());
                    self.on_runtime(RuntimeEvent::ToolCompleted {
                        call_id,
                        name,
                        result,
                    });
                }
                Some("capability_call") => {
                    self.on_runtime(RuntimeEvent::CapabilityStarted {
                        execution_id: message["execution_id"].as_str().unwrap_or_default().into(),
                        call_id: message["call_id"].as_str().unwrap_or_default().into(),
                        name: message["name"].as_str().unwrap_or_default().into(),
                        label: message["label"].as_str().unwrap_or_default().into(),
                    });
                }
                Some("capability_result") => {
                    self.on_runtime(RuntimeEvent::CapabilityCompleted {
                        execution_id: message["execution_id"].as_str().unwrap_or_default().into(),
                        call_id: message["call_id"].as_str().unwrap_or_default().into(),
                        name: message["name"].as_str().unwrap_or_default().into(),
                        duration_ms: message["duration_ms"].as_u64().unwrap_or_default(),
                        error: message["error"].as_str().map(str::to_owned),
                    });
                }
                Some("notification") if message["name"] == "compute.completed" => {
                    self.push_transcript("note", "Compute job finished");
                }
                Some("notification") => {
                    let content = message["content"].as_str().unwrap_or_default();
                    if !content.is_empty() {
                        self.push_transcript("note", content);
                    }
                }
                _ => {}
            }
        }
        for (role, content) in trailing {
            self.push_transcript(role, content);
        }
        self.history_hydrated = true;
    }

    fn mark_response_start_after_activity(&mut self) {
        if !self.current_model.trim().is_empty() {
            return;
        }
        let mut activity_rendered = false;
        for (role, content) in self.transcript.iter().rev() {
            match role.as_str() {
                "you" | "turn_end" => break,
                "response_start" => return,
                "commentary" | "reasoning_summary" if !content.trim().is_empty() => {
                    activity_rendered = true;
                }
                "tool" | "actions" => activity_rendered = true,
                _ => {}
            }
        }
        if activity_rendered {
            self.push_transcript("response_start", "");
        }
    }

    fn command_suggestions(&self) -> Vec<&phi_runtime::CommandSpec> {
        let input = self
            .command_filter
            .as_deref()
            .unwrap_or(&self.composer.text);
        let Some(prefix) = input.strip_prefix('/') else {
            return Vec::new();
        };
        if prefix.chars().any(char::is_whitespace) {
            return Vec::new();
        }
        self.catalog
            .commands
            .iter()
            .filter(|command| command.name.starts_with(prefix))
            .take(5)
            .collect()
    }

    fn navigate_commands(&mut self, down: bool) -> bool {
        if self.busy() || self.command_suggestions().is_empty() {
            return false;
        }
        if self.command_filter.is_none() {
            self.command_filter = Some(self.composer.text.clone());
        }
        let count = self.command_suggestions().len();
        self.command_selected = if down {
            (self.command_selected + 1).min(count.saturating_sub(1))
        } else {
            self.command_selected.saturating_sub(1)
        };
        if let Some(name) = self
            .command_suggestions()
            .get(self.command_selected)
            .map(|command| command.name.clone())
        {
            self.composer.set(format!("/{name}"));
        }
        true
    }

    fn previous_message(&mut self) -> bool {
        if self.message_history.is_empty() {
            return false;
        }
        let index = match self.history_index {
            Some(index) => index.saturating_sub(1),
            None => {
                self.history_draft.clone_from(&self.composer.text);
                self.message_history.len() - 1
            }
        };
        self.history_index = Some(index);
        self.composer.set(self.message_history[index].clone());
        true
    }

    fn next_message(&mut self) -> bool {
        let Some(index) = self.history_index else {
            return false;
        };
        if index + 1 < self.message_history.len() {
            self.history_index = Some(index + 1);
            self.composer.set(self.message_history[index + 1].clone());
        } else {
            self.history_index = None;
            self.composer.set(std::mem::take(&mut self.history_draft));
        }
        true
    }

    fn edit_composer(&mut self) {
        self.command_filter = None;
        self.command_selected = 0;
        self.history_index = None;
        self.history_draft.clear();
    }

    fn scroll_up(&mut self, lines: usize) {
        self.scroll = self.scroll.saturating_sub(lines);
        self.follow = false;
    }

    fn scroll_down(&mut self, lines: usize) {
        self.scroll = self.scroll.saturating_add(lines);
        self.follow = false;
    }

    fn on_mouse(&mut self, event: MouseEvent) -> Option<ClipboardSelection> {
        match event.kind {
            MouseEventKind::ScrollUp => self.scroll_up(3),
            MouseEventKind::ScrollDown => self.scroll_down(3),
            MouseEventKind::Down(MouseButton::Left) => {
                let width = self.selection_viewport.map(|viewport| viewport.width);
                self.selection =
                    self.selection_point(event.column, event.row, false)
                        .map(|point| TranscriptSelection {
                            anchor: point,
                            head: point,
                            width: width.expect("selection point requires a viewport"),
                            dragging: true,
                            drag_occurred: false,
                            edge_scroll: None,
                            mouse_column: event.column,
                            mouse_row: event.row,
                        });
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let moved = self.selection.is_some_and(|selection| {
                    selection.dragging
                        && (selection.mouse_column != event.column
                            || selection.mouse_row != event.row)
                });
                if moved
                    && let Some(point) = self.drag_selection_point(event.column, event.row)
                    && let Some(selection) = &mut self.selection
                {
                    selection.drag_occurred = true;
                    selection.head = point;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self.selection.is_some()
                    && let Some(point) = self.selection_point(event.column, event.row, true)
                    && let Some(selection) = &mut self.selection
                    && selection.dragging
                {
                    selection.head = point;
                    selection.dragging = false;
                    selection.edge_scroll = None;
                    selection.mouse_column = event.column;
                    selection.mouse_row = event.row;
                    if !selection.drag_occurred {
                        self.selection = None;
                        return None;
                    }
                    return self
                        .selected_text()
                        .filter(|selection| !selection.text.is_empty());
                }
            }
            _ => {}
        }
        None
    }

    fn selection_point(&self, column: u16, row: u16, clamp: bool) -> Option<SelectionPoint> {
        let viewport = self.selection_viewport?;
        if viewport.rows == 0 || viewport.width == 0 {
            return None;
        }
        let last_screen_row = viewport.screen_row + viewport.rows as u16 - 1;
        let screen_row = if clamp {
            row.clamp(viewport.screen_row, last_screen_row)
        } else if (viewport.screen_row..=last_screen_row).contains(&row) {
            row
        } else {
            return None;
        };
        let last_column = viewport.area.x + viewport.width as u16 - 1;
        let screen_column = if clamp {
            column.clamp(viewport.area.x, last_column)
        } else if (viewport.area.x..=last_column).contains(&column) {
            column
        } else {
            return None;
        };
        Some(SelectionPoint {
            row: viewport.first_row + (screen_row - viewport.screen_row) as usize,
            column: (screen_column - viewport.area.x) as usize,
        })
    }

    fn drag_selection_point(&mut self, column: u16, row: u16) -> Option<SelectionPoint> {
        let viewport = self.selection_viewport?;
        if viewport.rows == 0 || viewport.width == 0 {
            return None;
        }
        let last_screen_row = viewport.screen_row + viewport.rows as u16 - 1;
        let (edge_scroll, previous_mouse_row) = self
            .selection
            .map(|selection| (selection.edge_scroll, selection.mouse_row))?;
        let scroll_up = row <= viewport.screen_row
            && viewport.first_row > 0
            && (edge_scroll == Some(EdgeScroll::Up) || row < previous_mouse_row);
        if scroll_up {
            let requested = usize::from(viewport.screen_row - row) + 1;
            let target = viewport.first_row.saturating_sub(requested);
            let moved = viewport.first_row - target;
            self.scroll = self.scroll.saturating_sub(moved);
            self.follow = false;
            if let Some(current) = &mut self.selection_viewport {
                current.first_row = target;
            }
            if let Some(selection) = &mut self.selection {
                selection.edge_scroll = Some(EdgeScroll::Up);
                selection.mouse_column = column;
                selection.mouse_row = row;
            }
            return self.selection_point(column, viewport.screen_row, true);
        }
        let max_first = transcript_copy_line_count(self).saturating_sub(viewport.rows);
        let scroll_down = row >= last_screen_row
            && viewport.first_row < max_first
            && (edge_scroll == Some(EdgeScroll::Down) || row > previous_mouse_row);
        if scroll_down {
            let requested = usize::from(row - last_screen_row) + 1;
            let target = viewport.first_row.saturating_add(requested).min(max_first);
            let moved = target - viewport.first_row;
            self.scroll = self.scroll.saturating_add(moved);
            self.follow = false;
            if let Some(current) = &mut self.selection_viewport {
                current.first_row = target;
            }
            if let Some(selection) = &mut self.selection {
                selection.edge_scroll = Some(EdgeScroll::Down);
                selection.mouse_column = column;
                selection.mouse_row = row;
            }
            return self.selection_point(column, last_screen_row, true);
        }
        if let Some(selection) = &mut self.selection {
            selection.edge_scroll = None;
            selection.mouse_column = column;
            selection.mouse_row = row;
        }
        self.selection_point(column, row, true)
    }

    fn auto_scroll_selection(&mut self) {
        let Some((column, row)) = self.selection.and_then(|selection| {
            (selection.dragging && selection.edge_scroll.is_some())
                .then_some((selection.mouse_column, selection.mouse_row))
        }) else {
            return;
        };
        if let Some(point) = self.drag_selection_point(column, row)
            && let Some(selection) = &mut self.selection
        {
            selection.head = point;
        }
    }

    fn selected_text(&self) -> Option<ClipboardSelection> {
        let selection = self.selection?;
        let (start, end) = selection_bounds(selection, selection.width)?;
        let line_count = transcript_copy_line_count(self);
        if start.row >= line_count {
            return None;
        }
        let end = SelectionPoint {
            row: end.row.min(line_count - 1),
            column: end.column,
        };
        let mut output = String::new();
        let mut started = false;
        let mut pending_newlines = 0;
        for row in start.row..=end.row {
            let Some(line) = transcript_copy_line(self, row) else {
                continue;
            };
            let first_column = if row == start.row { start.column } else { 0 };
            let last_column = if row == end.row {
                end.column
            } else {
                usize::MAX
            };
            if let Some(text) = line.text.as_deref() {
                let mut touched =
                    text.is_empty() && first_column <= line.column && line.column <= last_column;
                let mut column = line.column;
                for grapheme in text.graphemes(true) {
                    let grapheme_end = column.saturating_add(UnicodeWidthStr::width(grapheme));
                    if column <= last_column && grapheme_end > first_column {
                        if !started {
                            started = true;
                        }
                        if pending_newlines > MAX_CLIPBOARD_TEXT_BYTES - output.len() {
                            return Some(ClipboardSelection {
                                text: output,
                                truncated: true,
                            });
                        }
                        output.extend(std::iter::repeat_n('\n', pending_newlines));
                        pending_newlines = 0;
                        if grapheme.len() > MAX_CLIPBOARD_TEXT_BYTES - output.len() {
                            return Some(ClipboardSelection {
                                text: output,
                                truncated: true,
                            });
                        }
                        output.push_str(grapheme);
                        touched = true;
                    }
                    column = grapheme_end;
                }
                if touched && !started {
                    if pending_newlines > MAX_CLIPBOARD_TEXT_BYTES - output.len() {
                        return Some(ClipboardSelection {
                            text: output,
                            truncated: true,
                        });
                    }
                    output.extend(std::iter::repeat_n('\n', pending_newlines));
                    pending_newlines = 0;
                    started = true;
                }
                if row == end.row && touched && text.is_empty() {
                    match line.break_after {
                        CopyBreak::None => {}
                        CopyBreak::Hard(count) => pending_newlines += count,
                        CopyBreak::Block => pending_newlines = pending_newlines.max(1),
                    }
                }
            }
            if row < end.row && started {
                match line.break_after {
                    CopyBreak::None => {}
                    CopyBreak::Hard(count) => pending_newlines += count,
                    CopyBreak::Block => pending_newlines = pending_newlines.max(1),
                }
            }
        }
        if pending_newlines > MAX_CLIPBOARD_TEXT_BYTES - output.len() {
            return Some(ClipboardSelection {
                text: output,
                truncated: true,
            });
        }
        output.extend(std::iter::repeat_n('\n', pending_newlines));
        started.then_some(ClipboardSelection {
            text: output,
            truncated: false,
        })
    }

    fn on_key(&mut self, key: KeyEvent) {
        if self.picker.is_some() {
            self.on_picker_key(key);
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if let Some(handle) = &self.handle {
                handle.cancel();
                self.status = "cancelling".into();
            } else if self.command_task.is_some() {
                self.push_transcript(
                    "note",
                    "Slash command cancellation is unavailable; waiting for it to finish.",
                );
                self.follow = true;
            } else if self.command_task.is_none() {
                self.quit = true;
            }
            return;
        }
        match key.code {
            KeyCode::Esc if self.handle.is_some() => {
                if !self.steering_queue.is_empty() {
                    let queued = self.steering_queue.drain(..).collect::<Vec<_>>();
                    self.display_user_messages(&queued);
                    self.restart_after_cancel
                        .get_or_insert_with(Vec::new)
                        .extend(queued);
                    if let Some(handle) = &self.handle {
                        handle.cancel();
                    }
                    self.status = "cancelling".into();
                } else if !self.next_turn_queue.is_empty() {
                    self.next_turn_queue.clear();
                    self.follow = true;
                } else {
                    if self.status == "cancelling" && self.restart_after_cancel.is_some() {
                        let messages = self.restart_after_cancel.take().unwrap_or_default();
                        self.remove_displayed_restart_messages(&messages);
                    }
                    if let Some(handle) = &self.handle {
                        handle.cancel();
                    }
                    self.status = "cancelling".into();
                }
            }
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::SHIFT)
                    && !self.composer_locked() =>
            {
                self.edit_composer();
                self.composer.insert('\n');
            }
            KeyCode::Enter => self.submit(),
            KeyCode::Tab if !self.composer_locked() => self.queue_for_next_turn(),
            KeyCode::Backspace
                if !self.composer_locked() && key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.edit_composer();
                self.composer.delete_word_left();
            }
            KeyCode::Backspace
                if !self.composer_locked() && key.modifiers.contains(KeyModifiers::SUPER) =>
            {
                self.edit_composer();
                self.composer.delete_to_line_start();
            }
            KeyCode::Backspace if !self.composer_locked() => {
                self.edit_composer();
                self.composer.backspace();
            }
            KeyCode::Delete if !self.composer_locked() => {
                self.edit_composer();
                self.composer.delete();
            }
            KeyCode::Char('b')
                if !self.composer_locked() && key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.composer.move_word_left();
            }
            KeyCode::Char('f')
                if !self.composer_locked() && key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.composer.move_word_right();
            }
            KeyCode::Char('a')
                if !self.composer_locked() && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.composer.move_line_start();
            }
            KeyCode::Char('e')
                if !self.composer_locked() && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.composer.move_line_end();
            }
            KeyCode::Char('u')
                if !self.composer_locked() && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.edit_composer();
                self.composer.delete_to_line_start();
            }
            KeyCode::Char(character) if !self.composer_locked() => {
                self.edit_composer();
                self.composer.insert(character);
            }
            KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => self.scroll_up(3),
            KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => self.scroll_down(3),
            KeyCode::Up if self.navigate_commands(false) => {}
            KeyCode::Down if self.navigate_commands(true) => {}
            KeyCode::Left
                if !self.composer_locked() && key.modifiers.intersects(KeyModifiers::ALT) =>
            {
                self.composer.move_word_left();
            }
            KeyCode::Right
                if !self.composer_locked() && key.modifiers.intersects(KeyModifiers::ALT) =>
            {
                self.composer.move_word_right();
            }
            KeyCode::Left
                if !self.composer_locked() && key.modifiers.intersects(KeyModifiers::SUPER) =>
            {
                self.composer.move_line_start();
            }
            KeyCode::Right
                if !self.composer_locked() && key.modifiers.intersects(KeyModifiers::SUPER) =>
            {
                self.composer.move_line_end();
            }
            KeyCode::Up
                if !self.composer_locked() && key.modifiers.intersects(KeyModifiers::SUPER) =>
            {
                self.composer.move_start();
            }
            KeyCode::Down
                if !self.composer_locked() && key.modifiers.intersects(KeyModifiers::SUPER) =>
            {
                self.composer.move_end();
            }
            KeyCode::Home if !self.composer_locked() => self.composer.move_line_start(),
            KeyCode::End if !self.composer_locked() => self.composer.move_line_end(),
            KeyCode::Left if !self.composer_locked() => self.composer.move_left(),
            KeyCode::Right if !self.composer_locked() => self.composer.move_right(),
            KeyCode::Up
                if !self.composer_locked()
                    && self.composer.on_first_visual_row(self.composer_width) =>
            {
                self.previous_message();
            }
            KeyCode::Down if !self.composer_locked() && self.next_message() => {}
            KeyCode::Up if !self.composer_locked() => {
                self.composer.move_up(self.composer_width);
            }
            KeyCode::Down
                if !self.composer_locked()
                    && !self.composer.on_last_visual_row(self.composer_width) =>
            {
                self.composer.move_down(self.composer_width);
            }
            KeyCode::PageUp => {
                self.scroll_up(10);
            }
            KeyCode::PageDown => {
                self.scroll_down(10);
            }
            _ => {}
        }
    }
}

pub async fn launch(options: RunOptions, prompt: Option<String>) -> Result<()> {
    let catalog = phi_runtime::command_catalog(&options)?;
    let update_notice = phi_runtime::plugin_update_notice(&options);
    let mut app = App::new(options, catalog);
    if let Some(notice) = update_notice {
        app.transcript.push(("note".into(), notice));
        app.transcript_cache.push(None);
    }
    if let Some(prompt) = prompt {
        app.composer.set(prompt);
        app.submit();
    }

    run_terminal(&mut app).await
}

pub async fn launch_resume_picker(
    options: RunOptions,
    sessions: Vec<phi_runtime::SessionInfo>,
) -> Result<()> {
    let catalog = phi_runtime::command_catalog(&options)?;
    let mut app = App::new(options, catalog);
    let message = if sessions.is_empty() {
        "No saved sessions."
    } else {
        "Select a chat to resume."
    };
    app.transcript = vec![("note".into(), message.into())];
    app.transcript_cache = vec![None];
    app.picker = Some(Picker::Session {
        sessions,
        selected: 0,
    });

    run_terminal(&mut app).await
}

async fn run_terminal(app: &mut App) -> Result<()> {
    let mut terminal = ratatui::init();
    if let Err(error) = crossterm::execute!(std::io::stdout(), EnableMouseCapture) {
        ratatui::restore();
        return Err(error.into());
    }
    let keyboard_enhanced = crossterm::execute!(
        std::io::stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )
    .is_ok();
    let result = event_loop(&mut terminal, app).await;
    if keyboard_enhanced {
        let _ = crossterm::execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = crossterm::execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    result
}

async fn event_loop(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> Result<()> {
    let mut input = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut frame_tick = tokio::time::interval(Duration::from_millis(16));
    frame_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;
    frame_tick.tick().await;
    terminal.draw(|frame| draw(frame, app))?;
    let mut redraw = false;
    while !app.quit {
        tokio::select! {
            biased;
            event = input.next().fuse() => {
                match event.transpose()? {
                    Some(Event::Key(key)) if key.is_press() => app.on_key(key),
                    Some(Event::Mouse(mouse)) => {
                        if let Some(selection) = app.on_mouse(mouse) {
                            copy_selection_to_terminal(
                                app,
                                &mut std::io::stdout(),
                                &selection,
                            );
                        }
                    },
                    Some(Event::Resize(_, _)) => {},
                    Some(_) => {},
                    None => app.quit = true,
                }
                redraw = true;
            }
            _ = tick.tick(), if app.turn_started.is_some()
                || app.selection.is_some_and(|selection| {
                    selection.dragging && selection.edge_scroll.is_some()
                }) => {
                app.on_tick();
                redraw = true;
            },
            _ = frame_tick.tick(), if redraw => {
                terminal.draw(|frame| draw(frame, app))?;
                redraw = false;
            },
            event = next_runtime(&mut app.handle).fuse() => {
                if let Some(event) = event {
                    app.on_runtime(event);
                } else {
                    app.handle = None;
                }
                redraw = true;
            }
            result = next_command(&mut app.command_task).fuse() => {
                app.command_task = None;
                if let Some(result) = result {
                    app.on_command(result);
                }
                redraw = true;
            }
        }
    }
    Ok(())
}

fn write_terminal_clipboard(writer: &mut impl Write, text: &str) -> io::Result<()> {
    if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "clipboard selection exceeds the OSC 52 payload limit",
        ));
    }
    write!(writer, "\x1b]52;c;{}\x07", BASE64.encode(text))?;
    writer.flush()
}

fn copy_selection_to_terminal(
    app: &mut App,
    writer: &mut impl Write,
    selection: &ClipboardSelection,
) {
    match write_terminal_clipboard(writer, &selection.text) {
        Ok(()) => {
            app.clear_transcript_selection();
            app.status = if selection.truncated {
                "copied up to 64 KiB; selection was larger".into()
            } else {
                "copied selection".into()
            };
        }
        Err(_) => app.status = "copy failed; check terminal OSC 52 support".into(),
    }
}

async fn next_command(
    task: &mut Option<tokio::task::JoinHandle<Result<CommandExecution>>>,
) -> Option<Result<CommandExecution>> {
    match task {
        Some(task) => Some(
            task.await
                .map_err(anyhow::Error::from)
                .and_then(|result| result),
        ),
        None => pending().await,
    }
}

async fn next_runtime(handle: &mut Option<Handle>) -> Option<RuntimeEvent> {
    match handle {
        Some(handle) => handle.events.recv().await,
        None => pending().await,
    }
}

fn draw(frame: &mut Frame, app: &mut App) {
    let composer_width = frame.area().width.saturating_sub(4).max(1) as usize;
    app.composer_width = composer_width;
    let composer_layout = app.composer.layout(composer_width);
    let max_composer_rows = frame.area().height.saturating_sub(6).max(1) as usize;
    let composer_rows = composer_layout.row_count().min(max_composer_rows).max(1) as u16;
    let composer_area = draw_content(frame, app, frame.area(), composer_layout, composer_rows + 2);
    if let Some(composer_area) = composer_area {
        draw_command_suggestions(frame, app, composer_area);
    }

    if let (Some(picker), Some(composer_area)) = (&app.picker, composer_area) {
        draw_picker(frame, picker, &app.catalog, composer_area);
    }
}

fn draw_content(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    composer_layout: composer::ComposerLayout,
    composer_height: u16,
) -> Option<Rect> {
    let composer_height = composer_height.min(area.height.saturating_sub(1));
    let width = area.width as usize;
    sync_transcript_cache(app, width);
    sync_live_model_cache(app, width);
    let live_tail = live_transcript_tail(app, width);
    let content_height =
        cached_transcript_height(app) + cached_live_model_height(app) + live_tail.len();
    let minimum_transcript_height = (area.height as usize)
        .saturating_sub(composer_height as usize)
        .saturating_sub(1);
    let padding = minimum_transcript_height.saturating_sub(content_height);
    let transcript_height = padding + content_height;
    let document_height = transcript_height + composer_height as usize + 1;
    let max_scroll = document_height.saturating_sub(area.height as usize);
    if app.follow {
        app.scroll = max_scroll;
    } else {
        app.scroll = app.scroll.min(max_scroll);
        if app.scroll == max_scroll {
            app.follow = true;
        }
    }
    frame.render_widget(Clear, area);

    let viewport_start = app.scroll;
    let viewport_end = viewport_start + area.height as usize;
    let visible_content_start = viewport_start.saturating_sub(padding);
    let visible_content_end = viewport_end.saturating_sub(padding).min(content_height);
    if app
        .selection_viewport
        .is_some_and(|viewport| viewport.width != width)
    {
        app.selection = None;
    }
    app.selection_viewport = None;
    if visible_content_start < visible_content_end {
        let lines = transcript_window(app, &live_tail, visible_content_start, visible_content_end);
        let document_y = padding + visible_content_start;
        let screen_row = area.y + (document_y - viewport_start) as u16;
        app.selection_viewport = Some(SelectionViewport {
            area,
            screen_row,
            first_row: visible_content_start,
            rows: visible_content_end - visible_content_start,
            width,
        });
        frame.render_widget(
            Paragraph::new(lines),
            Rect {
                x: area.x,
                y: screen_row,
                width: area.width,
                height: (visible_content_end - visible_content_start) as u16,
            },
        );
        highlight_transcript_selection(frame, app);
    }

    let composer_offset = transcript_height.saturating_sub(viewport_start);
    let composer_area = if composer_offset < area.height as usize {
        let composer_area = Rect {
            x: area.x,
            y: area.y + composer_offset as u16,
            width: area.width,
            height: composer_height.min(area.height - composer_offset as u16),
        };
        draw_composer(frame, app, composer_area, composer_height, composer_layout);
        Some(composer_area)
    } else {
        None
    };

    let status_offset = transcript_height + composer_height as usize;
    if status_offset >= viewport_start && status_offset < viewport_end {
        draw_status(
            frame,
            app,
            Rect {
                x: area.x,
                y: area.y + (status_offset - viewport_start) as u16,
                width: area.width,
                height: 1,
            },
        );
    }
    composer_area
}

fn draw_composer(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    full_height: u16,
    layout: composer::ComposerLayout,
) {
    let visible_height = full_height.saturating_sub(2) as usize;
    let row_offset = layout
        .cursor_row()
        .saturating_add(1)
        .saturating_sub(visible_height);
    let lines = layout
        .visible_rows(&app.composer.text, row_offset, visible_height)
        .map(|row| Line::raw(row.to_owned()))
        .collect::<Vec<_>>();
    frame.render_widget(
        Block::default().style(Style::default().bg(Color::Rgb(30, 30, 34))),
        area,
    );

    let text_height = area.height.saturating_sub(1).min(visible_height as u16);
    if text_height > 0 {
        frame.render_widget(
            Paragraph::new(lines),
            Rect {
                x: area.x + 2,
                y: area.y + 1,
                width: area.width.saturating_sub(4),
                height: text_height,
            },
        );
    }

    if !app.composer_locked() && visible_height > 0 {
        let inner_width = area.width.saturating_sub(4).max(1);
        let x = area.x + 2 + (layout.cursor_column() as u16).min(inner_width.saturating_sub(1));
        let y = area.y + 1 + layout.cursor_row().saturating_sub(row_offset) as u16;
        if y < area.bottom() {
            frame.set_cursor_position((x, y));
        }
    }
}

fn draw_command_suggestions(frame: &mut Frame, app: &App, composer: Rect) {
    let suggestions = if app.picker.is_none() {
        app.command_suggestions()
    } else {
        Vec::new()
    };
    if !suggestions.is_empty() {
        let height = (suggestions.len() as u16).min(composer.y);
        let area = Rect {
            x: composer.x,
            y: composer.y.saturating_sub(height),
            width: composer.width,
            height,
        };
        let content = suggestions
            .iter()
            .enumerate()
            .map(|(index, command)| {
                let marker = if index == app.command_selected {
                    "› "
                } else {
                    "  "
                };
                Line::raw(truncate_width(
                    &format!("{marker}{}  {}", command.usage, command.description),
                    area.width as usize,
                ))
            })
            .collect::<Vec<_>>();
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(content).style(Style::default().bg(Color::Rgb(30, 30, 34))),
            area,
        );
    }
}

fn draw_status(frame: &mut Frame, app: &App, area: Rect) {
    let context = match (app.estimated_tokens, app.token_budget) {
        (Some(used), Some(budget)) => {
            format!("{}/{} tokens", human_tokens(used), human_tokens(budget))
        }
        _ => "—".into(),
    };
    let model = app.catalog.selected_model.as_deref().unwrap_or("model —");
    let reasoning = app.catalog.selected_reasoning.as_deref().unwrap_or("—");
    let tier = app.catalog.selected_service_tier.as_deref();
    let selection = tier.map_or_else(
        || format!("{model} {reasoning}"),
        |tier| format!("{model} {reasoning} {tier}"),
    );
    let mut status = vec![selection];
    if app.status != "ready" {
        status.push(app.status.clone());
    }
    status.extend([context, format!("{} compactions", app.compactions)]);
    frame.render_widget(
        Paragraph::new(status.join(" · ")).style(Style::default().fg(Color::DarkGray)),
        area,
    );
}

fn picker_options(picker: &Picker, catalog: &CommandCatalog) -> Vec<PickerItem> {
    match picker {
        Picker::Session { sessions, .. } => sessions
            .iter()
            .map(|session| PickerItem {
                label: human_age(session.updated_at),
                description: session.title.clone(),
                value: session.id.clone(),
            })
            .collect(),
        Picker::Model { .. } => catalog
            .models
            .iter()
            .map(|model| PickerItem {
                label: model.id.clone(),
                description: model.description.clone(),
                value: model.id.clone(),
            })
            .collect(),
        Picker::Reasoning { model, .. } => catalog
            .models
            .iter()
            .find(|candidate| candidate.id == *model)
            .map(|model| {
                model
                    .reasoning
                    .iter()
                    .map(|option| PickerItem {
                        label: option.id().into(),
                        description: option.description().into(),
                        value: option.id().into(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        Picker::ServiceTier { model, .. } => catalog
            .models
            .iter()
            .find(|candidate| candidate.id == *model)
            .map(|model| {
                model
                    .service_tiers
                    .iter()
                    .map(|option| PickerItem {
                        label: option.id().into(),
                        description: option.description().into(),
                        value: option.id().into(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
    }
}

fn model_selection_invocation(
    model: String,
    reasoning: String,
    service_tier: String,
) -> CommandInvocation {
    CommandInvocation {
        name: "model".into(),
        arguments: format!("{model} {reasoning} {service_tier}"),
    }
}

fn draw_picker(frame: &mut Frame, picker: &Picker, catalog: &CommandCatalog, composer: Rect) {
    let options = picker_options(picker, catalog);
    let selected = match picker {
        Picker::Session { selected, .. }
        | Picker::Model { selected }
        | Picker::Reasoning { selected, .. }
        | Picker::ServiceTier { selected, .. } => *selected,
    };
    let label_width = picker_label_width(picker, &options);
    let header = matches!(picker, Picker::Session { .. })
        .then(|| Line::raw(format!("  {:label_width$}  Chat / Session ID", "Age")));
    let header_height = usize::from(header.is_some());
    let visible_rows = (composer.y as usize).saturating_sub(header_height).max(1);
    let start = selected
        .saturating_add(1)
        .saturating_sub(visible_rows)
        .min(options.len().saturating_sub(visible_rows));
    let mut lines = header.into_iter().collect::<Vec<_>>();
    lines.extend(
        options
            .iter()
            .enumerate()
            .skip(start)
            .take(visible_rows)
            .map(|(index, option)| {
                picker_line(
                    index == selected,
                    option,
                    label_width,
                    composer.width as usize,
                )
            }),
    );
    let height = (lines.len() as u16).min(composer.y);
    let area = picker_area(composer, height);
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(Color::Rgb(30, 30, 34))),
        area,
    );
}

fn picker_label_width(picker: &Picker, options: &[PickerItem]) -> usize {
    options
        .iter()
        .map(|option| UnicodeWidthStr::width(option.label.as_str()))
        .max()
        .unwrap_or_default()
        .max(usize::from(matches!(picker, Picker::Session { .. })) * 3)
}

fn human_age(updated_at: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let seconds = now.saturating_sub(updated_at);
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3_599 => format!("{}m", seconds / 60),
        3_600..=86_399 => format!("{}h", seconds / 3_600),
        86_400..=604_799 => format!("{}d", seconds / 86_400),
        604_800..=31_535_999 => format!("{}w", seconds / 604_800),
        _ => format!("{}y", seconds / 31_536_000),
    }
}

fn picker_line(
    selected: bool,
    option: &PickerItem,
    label_width: usize,
    width: usize,
) -> Line<'static> {
    let marker = if selected { "› " } else { "  " };
    let actual_label_width = UnicodeWidthStr::width(option.label.as_str());
    let gap = label_width.saturating_sub(actual_label_width) + 2;
    let prefix_width = 2 + actual_label_width + gap;
    let description = truncate_width(&option.description, width.saturating_sub(prefix_width));
    Line::raw(format!(
        "{marker}{}{}{description}",
        option.label,
        " ".repeat(gap)
    ))
}

fn truncate_width(value: &str, width: usize) -> String {
    if UnicodeWidthStr::width(value) <= width {
        return value.into();
    }
    if width == 0 {
        return String::new();
    }
    let mut output = String::new();
    let mut used = 0;
    for character in value.chars() {
        let character_width = character.width().unwrap_or_default();
        if used + character_width + 1 > width {
            break;
        }
        output.push(character);
        used += character_width;
    }
    output.push('…');
    output
}

fn compact_path(path: &std::path::Path) -> String {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return path.display().to_string();
    };
    match path.strip_prefix(&home) {
        Ok(relative) if relative.as_os_str().is_empty() => "~".into(),
        Ok(relative) => format!("~/{}", relative.display()),
        Err(_) => path.display().to_string(),
    }
}

fn picker_area(composer: Rect, height: u16) -> Rect {
    Rect {
        x: composer.x,
        y: composer.y.saturating_sub(height),
        width: composer.width,
        height,
    }
}

fn sync_transcript_cache(app: &mut App, width: usize) {
    let mut first_changed = (app.transcript_offsets.len() != app.transcript.len())
        .then_some(app.transcript_offsets.len().min(app.transcript.len()));
    app.transcript_cache.truncate(app.transcript.len());
    app.transcript_cache
        .resize_with(app.transcript.len(), || None);
    let mut previous_kind = None;
    for (index, (role, content)) in app.transcript.iter().enumerate() {
        let kind = TranscriptBlockKind::from_role(role);
        let stale = app.transcript_cache[index].as_ref().is_none_or(|cache| {
            cache.width != width || cache.kind != kind || cache.previous_kind != previous_kind
        });
        if stale {
            first_changed = Some(first_changed.map_or(index, |changed| changed.min(index)));
            let mut lines = Vec::new();
            let copy_lines =
                push_transcript_block(&mut lines, previous_kind, kind, role, content, width);
            debug_assert_eq!(lines.len(), copy_lines.len());
            app.transcript_cache[index] = Some(RenderedTranscriptBlock {
                width,
                kind,
                previous_kind,
                lines,
                copy_lines,
            });
            #[cfg(test)]
            {
                app.transcript_render_count += 1;
            }
        }
        if app.transcript_cache[index]
            .as_ref()
            .is_some_and(|cache| !cache.lines.is_empty())
        {
            previous_kind = Some(kind);
        }
    }
    let geometry_changed = first_changed.is_some();
    if let Some(first_changed) = first_changed {
        app.transcript_offsets.truncate(first_changed);
        let mut offset = app.transcript_offsets.last().copied().unwrap_or_default();
        for block in app.transcript_cache[first_changed..]
            .iter()
            .filter_map(Option::as_ref)
        {
            offset += block.lines.len();
            app.transcript_offsets.push(offset);
        }
    }
    if geometry_changed {
        app.clear_transcript_selection();
    }
}

fn cached_transcript_height(app: &App) -> usize {
    app.transcript_offsets.last().copied().unwrap_or_default()
}

fn sync_live_model_cache(app: &mut App, width: usize) {
    if !app.current_model.trim().is_empty() {
        let previous_kind = app
            .transcript_cache
            .iter()
            .rev()
            .filter_map(Option::as_ref)
            .find(|block| !block.lines.is_empty())
            .map(|block| block.kind);
        let stale = app.current_model_cache.as_ref().is_none_or(|cache| {
            cache.revision != app.current_model_revision
                || cache.block.width != width
                || cache.block.previous_kind != previous_kind
        });
        if stale {
            app.clear_transcript_selection();
            let mut model_lines = Vec::new();
            let copy_lines = push_transcript_block(
                &mut model_lines,
                previous_kind,
                TranscriptBlockKind::Assistant,
                "phi",
                &app.current_model,
                width,
            );
            app.current_model_cache = Some(RenderedLiveModel {
                revision: app.current_model_revision,
                block: RenderedTranscriptBlock {
                    width,
                    kind: TranscriptBlockKind::Assistant,
                    previous_kind,
                    lines: model_lines,
                    copy_lines,
                },
            });
            #[cfg(test)]
            {
                app.current_model_render_count += 1;
            }
        }
    }
}

fn cached_live_model_height(app: &App) -> usize {
    app.current_model_cache
        .as_ref()
        .map_or(0, |cache| cache.block.lines.len())
}

fn trailing_actions_are_working(app: &App, previous_kind: Option<TranscriptBlockKind>) -> bool {
    if previous_kind != Some(TranscriptBlockKind::Actions) {
        return false;
    }
    app.transcript
        .iter()
        .rev()
        .find_map(|(role, content)| {
            (TranscriptBlockKind::from_role(role) == TranscriptBlockKind::Actions).then_some(
                content
                    .lines()
                    .next()
                    .unwrap_or("Working")
                    .starts_with("Working"),
            )
        })
        .unwrap_or(false)
}

fn live_transcript_tail(app: &App, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut previous_kind = app
        .current_model_cache
        .as_ref()
        .filter(|cache| !cache.block.lines.is_empty())
        .map(|cache| cache.block.kind)
        .or_else(|| {
            app.transcript_cache
                .iter()
                .rev()
                .filter_map(Option::as_ref)
                .find(|block| !block.lines.is_empty())
                .map(|block| block.kind)
        });
    // An active actions block renders its own live status. Use the rendered tail
    // rather than the lifecycle map: normal and detached cleanup do not end together.
    let actions_own_activity = trailing_actions_are_working(app, previous_kind)
        && !matches!(
            app.status.as_str(),
            "compacting" | "waiting for compute jobs"
        );
    if let Some(turn_started) = app.turn_started
        && !actions_own_activity
    {
        let label = if app.status == "compacting" {
            format!(
                "Compacting for {}",
                human_duration(app.compaction_started.unwrap_or(turn_started).elapsed())
            )
        } else if app.status == "waiting for compute jobs" {
            format!(
                "Waiting for compute jobs · {}",
                human_duration(turn_started.elapsed())
            )
        } else {
            format!("Working for {}", human_duration(turn_started.elapsed()))
        };
        let kind = TranscriptBlockKind::Activity;
        push_block_separator(&mut lines, previous_kind, kind, width);
        lines.push(activity_indicator(&app.throbber_state, &label, width));
        previous_kind = Some(kind);
    }
    if push_message_queue(
        &mut lines,
        previous_kind,
        "Queued after tool call:",
        &app.steering_queue,
        width,
        Color::LightYellow,
    ) {
        previous_kind = Some(TranscriptBlockKind::Note);
    }
    if push_message_queue(
        &mut lines,
        previous_kind,
        "Queued for next turn:",
        &app.next_turn_queue,
        width,
        Color::LightBlue,
    ) {
        previous_kind = Some(TranscriptBlockKind::Note);
    }
    if previous_kind.is_some() {
        lines.push(Line::raw(" ".repeat(width)));
    }
    lines
}

fn push_message_queue(
    lines: &mut Vec<Line<'static>>,
    previous_kind: Option<TranscriptBlockKind>,
    label: &str,
    messages: &VecDeque<String>,
    width: usize,
    color: Color,
) -> bool {
    if messages.is_empty() || width == 0 {
        return false;
    }
    push_block_separator(lines, previous_kind, TranscriptBlockKind::Note, width);
    let style = Style::default().fg(color);
    lines.push(Line::styled(
        truncate_width(&format!("• {label}"), width),
        style.add_modifier(Modifier::BOLD),
    ));
    for message in messages {
        let message = message.split_whitespace().collect::<Vec<_>>().join(" ");
        lines.push(Line::styled(
            truncate_width(&format!("  └ {message}"), width),
            style,
        ));
    }
    true
}

fn transcript_window(
    app: &App,
    live_tail: &[Line<'static>],
    start: usize,
    end: usize,
) -> Vec<Line<'static>> {
    let mut output = Vec::with_capacity(end.saturating_sub(start));
    let first_block = app
        .transcript_offsets
        .partition_point(|offset| *offset <= start);
    let mut offset = first_block
        .checked_sub(1)
        .and_then(|index| app.transcript_offsets.get(index))
        .copied()
        .unwrap_or_default();
    for lines in app.transcript_cache[first_block..]
        .iter()
        .filter_map(Option::as_ref)
        .map(|block| block.lines.as_slice())
        .chain(
            app.current_model_cache
                .as_ref()
                .map(|cache| cache.block.lines.as_slice()),
        )
        .chain(std::iter::once(live_tail))
    {
        let block_end = offset + lines.len();
        if block_end > start && offset < end {
            let local_start = start.saturating_sub(offset);
            let local_end = (end - offset).min(lines.len());
            output.extend(lines[local_start..local_end].iter().cloned());
        }
        offset = block_end;
        if offset >= end {
            break;
        }
    }
    output
}

#[cfg(test)]
fn transcript_text(app: &mut App, width: usize) -> ratatui::text::Text<'static> {
    sync_transcript_cache(app, width);
    sync_live_model_cache(app, width);
    let live_tail = live_transcript_tail(app, width);
    let height = cached_transcript_height(app) + cached_live_model_height(app) + live_tail.len();
    ratatui::text::Text::from(transcript_window(app, &live_tail, 0, height))
}

fn transcript_copy_line_count(app: &App) -> usize {
    cached_transcript_height(app) + cached_live_model_height(app)
}

fn transcript_copy_line(app: &App, row: usize) -> Option<&CopyLine> {
    let block_index = app
        .transcript_offsets
        .partition_point(|block_end| *block_end <= row);
    if let Some(block) = app
        .transcript_cache
        .get(block_index)
        .and_then(Option::as_ref)
    {
        let block_start = block_index
            .checked_sub(1)
            .and_then(|index| app.transcript_offsets.get(index))
            .copied()
            .unwrap_or_default();
        if let Some(line) = block.copy_lines.get(row.saturating_sub(block_start)) {
            return Some(line);
        }
    }
    let live_row = row.checked_sub(cached_transcript_height(app))?;
    app.current_model_cache
        .as_ref()?
        .block
        .copy_lines
        .get(live_row)
}

/// Mouse drag coordinates identify the active endpoint cell. The active cell
/// is excluded and the anchor cell is included. Entering either adjacent cell
/// therefore selects exactly the anchor, without requiring terminals to emit a
/// same-coordinate drag event.
fn selection_bounds(
    selection: TranscriptSelection,
    width: usize,
) -> Option<(SelectionPoint, SelectionPoint)> {
    if !selection.drag_occurred || width == 0 {
        return None;
    }
    if selection.anchor < selection.head {
        let end = if selection.head.column > 0 {
            SelectionPoint {
                row: selection.head.row,
                column: selection.head.column - 1,
            }
        } else {
            SelectionPoint {
                row: selection.head.row.checked_sub(1)?,
                column: width - 1,
            }
        };
        Some((selection.anchor, end))
    } else if selection.head < selection.anchor {
        let start = if selection.head.column + 1 < width {
            SelectionPoint {
                row: selection.head.row,
                column: selection.head.column + 1,
            }
        } else {
            SelectionPoint {
                row: selection.head.row.saturating_add(1),
                column: 0,
            }
        };
        Some((start, selection.anchor))
    } else {
        Some((selection.anchor, selection.anchor))
    }
}

fn selected_column_ranges(line: &CopyLine, first: usize, last: usize) -> Vec<(usize, usize)> {
    let Some(text) = line.text.as_deref() else {
        return Vec::new();
    };
    let mut ranges = Vec::new();
    let mut column = line.column;
    for grapheme in text.graphemes(true) {
        let width = UnicodeWidthStr::width(grapheme);
        let end = column.saturating_add(width);
        if width > 0 && column <= last && end > first {
            let start = column;
            let selected_end = end;
            if let Some((_, previous_end)) = ranges.last_mut()
                && *previous_end == start
            {
                *previous_end = selected_end;
            } else {
                ranges.push((start, selected_end));
            }
        }
        column = end;
    }
    ranges
}

fn highlight_transcript_selection(frame: &mut Frame, app: &App) {
    let (Some(selection), Some(viewport)) = (app.selection, app.selection_viewport) else {
        return;
    };
    let Some((start, end)) = selection_bounds(selection, selection.width) else {
        return;
    };
    let visible_end = viewport.first_row + viewport.rows;
    let first_row = start.row.max(viewport.first_row);
    let last_row = end.row.min(visible_end.saturating_sub(1));
    if first_row > last_row || first_row >= transcript_copy_line_count(app) {
        return;
    }
    let style = Style::default().add_modifier(Modifier::REVERSED);
    for row in first_row..=last_row.min(transcript_copy_line_count(app) - 1) {
        let Some(line) = transcript_copy_line(app, row) else {
            continue;
        };
        let first_column = if row == start.row { start.column } else { 0 };
        let last_column = if row == end.row {
            end.column
        } else {
            viewport.width.saturating_sub(1)
        };
        for (range_start, range_end) in selected_column_ranges(line, first_column, last_column) {
            frame.buffer_mut().set_style(
                Rect {
                    x: viewport.area.x + range_start as u16,
                    y: viewport.screen_row + (row - viewport.first_row) as u16,
                    width: (range_end - range_start) as u16,
                    height: 1,
                },
                style,
            );
        }
    }
}

/// Transcript blocks always have exactly one blank line between them and no
/// leading separator at the start of the document. Blank lines emitted while
/// rendering a block are therefore meaningful internal content layout.
fn transcript_separator_lines(
    previous: Option<TranscriptBlockKind>,
    _next: TranscriptBlockKind,
) -> usize {
    usize::from(previous.is_some())
}

fn push_block_separator(
    lines: &mut Vec<Line<'static>>,
    previous: Option<TranscriptBlockKind>,
    next: TranscriptBlockKind,
    width: usize,
) {
    lines.extend(
        std::iter::repeat_with(|| Line::raw(" ".repeat(width)))
            .take(transcript_separator_lines(previous, next)),
    );
}

fn push_transcript_block(
    lines: &mut Vec<Line<'static>>,
    previous: Option<TranscriptBlockKind>,
    kind: TranscriptBlockKind,
    role: &str,
    content: &str,
    width: usize,
) -> Vec<CopyLine> {
    let mut content_lines = Vec::new();
    let content_copy_lines = push_message(&mut content_lines, role, content, width);
    debug_assert_eq!(content_lines.len(), content_copy_lines.len());
    if content_lines.is_empty() {
        return Vec::new();
    }
    let separator_lines = transcript_separator_lines(previous, kind);
    push_block_separator(lines, previous, kind, width);
    lines.extend(content_lines);
    let mut copy_lines = Vec::with_capacity(separator_lines + content_copy_lines.len());
    copy_lines.extend(std::iter::repeat_with(CopyLine::boundary).take(separator_lines));
    copy_lines.extend(content_copy_lines);
    copy_lines
}

fn push_message(
    lines: &mut Vec<Line<'static>>,
    role: &str,
    content: &str,
    width: usize,
) -> Vec<CopyLine> {
    if role == "turn_end" || role == "compaction_end" {
        lines.push(Line::raw(turn_divider(content, width)));
        return vec![CopyLine::ui()];
    }
    if role == "response_start" {
        lines.push(Line::raw(turn_divider("", width)));
        return vec![CopyLine::ui()];
    }
    if role == "tool" {
        return push_tool(lines, content, width);
    }
    if role == "actions" {
        return push_actions(lines, content, width);
    }
    if role == "reasoning_summary" {
        return push_reasoning_summary(lines, content, width);
    }
    if role == "commentary" {
        return push_commentary(lines, content, width);
    }
    if role == "you" || role == "phi" {
        return push_markdown(lines, role, content, width);
    }
    let style = match role {
        "note" => Style::default().fg(Color::DarkGray),
        "error" => Style::default().fg(Color::Red),
        _ => Style::default(),
    };
    let content_width = width.saturating_sub(2).max(1);
    let mut first = true;
    let mut copy_lines: Vec<CopyLine> = Vec::new();
    for content_line in content.split('\n') {
        let wrapped_lines = wrap_line(content_line, content_width);
        let wrapped_count = wrapped_lines.len();
        for (index, wrapped) in wrapped_lines.into_iter().enumerate() {
            let used = UnicodeWidthStr::width(wrapped.as_str()).min(content_width);
            let marker = if first && role == "you" {
                "‣ "
            } else if first {
                "• "
            } else {
                "  "
            };
            lines.push(Line::styled(
                format!(
                    "{marker}{wrapped}{}",
                    " ".repeat(width.saturating_sub(2 + used))
                ),
                style,
            ));
            let mut copy_line = CopyLine::content(2, wrapped);
            if index + 1 == wrapped_count {
                copy_line.break_after = CopyBreak::Hard(1);
            }
            copy_lines.push(copy_line);
            first = false;
        }
    }
    if let Some(last) = copy_lines.last_mut() {
        last.break_after = CopyBreak::None;
    }
    copy_lines
}

fn push_reasoning_summary(
    lines: &mut Vec<Line<'static>>,
    content: &str,
    width: usize,
) -> Vec<CopyLine> {
    if content.trim().is_empty() {
        return Vec::new();
    }
    let content_style = Style::default()
        .fg(Color::Gray)
        .add_modifier(Modifier::ITALIC);
    push_markdown_content(
        lines,
        content,
        width,
        MarkdownBlockStyle {
            normal: Color::Gray,
            strong: Color::Gray,
            block: Style::default(),
            base: content_style,
            marker: "  ",
            code_inset: 0,
            vertical_inset: 0,
        },
    )
}

fn push_commentary(lines: &mut Vec<Line<'static>>, content: &str, width: usize) -> Vec<CopyLine> {
    if content.trim().is_empty() {
        return Vec::new();
    }
    push_markdown_content(
        lines,
        content,
        width,
        MarkdownBlockStyle {
            normal: Color::DarkGray,
            strong: Color::Gray,
            block: Style::default(),
            base: Style::default().fg(Color::DarkGray),
            marker: "  ",
            code_inset: 0,
            vertical_inset: 0,
        },
    )
}

fn activity_indicator(state: &ThrobberState, label: &str, width: usize) -> Line<'static> {
    const INSET: usize = 2;

    let mut line = Line::from(Span::raw(" ".repeat(width.min(INSET))));
    let content_width = width.saturating_sub(INSET);
    if content_width == 0 {
        return line;
    }
    let throbber = Throbber::default().throbber_set(BRAILLE_SIX);
    if content_width == 1 {
        let mut symbol = throbber.to_symbol_span(state);
        symbol.content = symbol.content.chars().take(1).collect::<String>().into();
        line.spans.push(symbol);
        return line;
    }
    let label_width = content_width - 2;
    let mut label = truncate_width(label, label_width);
    let used = UnicodeWidthStr::width(label.as_str());
    label.push_str(&" ".repeat(label_width.saturating_sub(used)));
    line.spans
        .extend(throbber.label(label).to_line(state).spans);
    line
}

fn push_markdown(
    lines: &mut Vec<Line<'static>>,
    role: &str,
    content: &str,
    width: usize,
) -> Vec<CopyLine> {
    if role == "phi" && content.trim().is_empty() {
        return Vec::new();
    }
    let block_style = if role == "you" {
        Style::default().bg(Color::Rgb(38, 40, 45))
    } else {
        Style::default()
    };
    push_markdown_content(
        lines,
        content,
        width,
        MarkdownBlockStyle {
            normal: Color::Rgb(190, 190, 185),
            strong: Color::Rgb(235, 235, 230),
            block: block_style,
            base: Style::default(),
            marker: if role == "you" { "‣ " } else { "• " },
            code_inset: 0,
            vertical_inset: usize::from(role == "you"),
        },
    )
}

#[derive(Clone, Copy)]
struct MarkdownBlockStyle {
    normal: Color,
    strong: Color,
    block: Style,
    base: Style,
    marker: &'static str,
    code_inset: usize,
    vertical_inset: usize,
}

#[derive(Clone, Copy)]
enum MarkdownLineRole {
    Other,
    CodeOpen(Option<usize>),
    Code,
    CodeClose(Option<usize>),
}

struct SourceCodeBlock {
    info: String,
    lines: Vec<String>,
    rendered_lines: Vec<String>,
    first_source_line: usize,
    last_source_line: usize,
    before_newlines: Option<usize>,
    after_newlines: Option<usize>,
}

fn markdown_parse_options() -> MarkdownOptions {
    MarkdownOptions::ENABLE_STRIKETHROUGH
        | MarkdownOptions::ENABLE_TASKLISTS
        | MarkdownOptions::ENABLE_HEADING_ATTRIBUTES
        | MarkdownOptions::ENABLE_YAML_STYLE_METADATA_BLOCKS
        | MarkdownOptions::ENABLE_SUPERSCRIPT
        | MarkdownOptions::ENABLE_SUBSCRIPT
}

fn source_code_blocks(content: &str) -> Vec<SourceCodeBlock> {
    let source_lines = content.split('\n').collect::<Vec<_>>();
    let mut current = None::<(String, bool, std::ops::Range<usize>, Vec<String>)>;
    let mut blocks = Vec::new();
    for (event, range) in
        MarkdownParser::new_ext(content, markdown_parse_options()).into_offset_iter()
    {
        match event {
            MarkdownEvent::Start(MarkdownTag::CodeBlock(kind)) => {
                let (info, indented) = match kind {
                    CodeBlockKind::Fenced(info) => (info.into_string(), false),
                    CodeBlockKind::Indented => (String::new(), true),
                };
                current = Some((info, indented, range, Vec::new()));
            }
            MarkdownEvent::Text(text) => {
                if let Some((_, _, _, events)) = &mut current {
                    events.push(text.into_string());
                }
            }
            MarkdownEvent::End(MarkdownTagEnd::CodeBlock) => {
                let Some((info, indented, range, events)) = current.take() else {
                    continue;
                };
                let first_line = content[..range.start]
                    .bytes()
                    .filter(|byte| *byte == b'\n')
                    .count();
                let mut last_line = content[..range.end]
                    .bytes()
                    .filter(|byte| *byte == b'\n')
                    .count();
                if range.end > range.start && content.as_bytes()[range.end - 1] == b'\n' {
                    last_line = last_line.saturating_sub(1);
                }
                // pulldown-cmark excludes terminal blank lines from indented
                // blocks. Preserve only EOF rows that retain code indentation;
                // ordinary trailing prose blanks remain outside the block.
                let terminal_indented_blanks = if indented && !content.ends_with('\n') {
                    let trailing_source = &source_lines[last_line.saturating_add(1)..];
                    if trailing_source.iter().all(|line| {
                        line.trim().is_empty()
                            && (line.starts_with("    ") || line.starts_with('\t'))
                    }) {
                        trailing_source.len()
                    } else {
                        0
                    }
                } else {
                    0
                };
                last_line += terminal_indented_blanks;
                let blank_before = source_lines[..first_line]
                    .iter()
                    .rev()
                    .take_while(|line| line.trim().is_empty())
                    .count();
                let blank_after = source_lines[last_line.saturating_add(1)..]
                    .iter()
                    .take_while(|line| line.trim().is_empty())
                    .count();
                let has_before = source_lines[..first_line.saturating_sub(blank_before)]
                    .iter()
                    .any(|line| !line.trim().is_empty());
                let has_after = source_lines[last_line.saturating_add(1 + blank_after)..]
                    .iter()
                    .any(|line| !line.trim().is_empty());
                let mut rendered_lines = Vec::<String>::new();
                for event in &events {
                    let mut event_lines = event.lines();
                    if let Some(first) = event_lines.next() {
                        if let Some(last) = rendered_lines.last_mut() {
                            last.push_str(first);
                        } else {
                            rendered_lines.push(first.to_owned());
                        }
                    }
                    rendered_lines.extend(event_lines.map(str::to_owned));
                }
                let code = events.concat();
                let mut code_lines = code.lines().map(str::to_owned).collect::<Vec<_>>();
                code_lines.extend(std::iter::repeat_n(String::new(), terminal_indented_blanks));
                blocks.push(SourceCodeBlock {
                    info,
                    lines: code_lines,
                    rendered_lines,
                    first_source_line: first_line,
                    last_source_line: last_line,
                    before_newlines: has_before.then_some(blank_before + 1),
                    after_newlines: has_after.then_some(blank_after + 1),
                });
            }
            _ => {}
        }
    }
    blocks
}

fn markdown_line_roles(content: &str, lines: &mut Vec<Line<'_>>) -> Vec<MarkdownLineRole> {
    let mut roles = vec![MarkdownLineRole::Other; lines.len()];
    let mut search_start = 0;
    for block in source_code_blocks(content) {
        let opening = format!("```{}", block.info);
        let rendered_sequence_len = block.rendered_lines.len() + 2;
        let found = (search_start..lines.len()).find(|index| {
            if index.saturating_add(rendered_sequence_len) > lines.len() {
                return false;
            }
            let rendered = lines[*index].to_string();
            let Some(prefix) = rendered.strip_suffix(&opening) else {
                return false;
            };
            block
                .rendered_lines
                .iter()
                .enumerate()
                .all(|(offset, source)| {
                    lines[index + offset + 1].to_string() == format!("{prefix}{source}")
                })
                && lines[index + rendered_sequence_len - 1].to_string() == format!("{prefix}```")
        });
        let Some(open_index) = found else {
            debug_assert!(
                false,
                "CommonMark code block did not match rendered lines: info={:?}, source={:?}, rendered={:?}",
                block.info,
                block.lines,
                lines.iter().map(Line::to_string).collect::<Vec<_>>()
            );
            continue;
        };
        let rendered = lines[open_index].to_string();
        let prefix = rendered
            .strip_suffix(&opening)
            .expect("matched code block opening");
        if block.lines != block.rendered_lines {
            let style = lines[open_index + 1].style;
            let replacements = block
                .lines
                .iter()
                .map(|source| Line::styled(format!("{prefix}{source}"), style));
            lines.splice(
                open_index + 1..open_index + rendered_sequence_len - 1,
                replacements,
            );
            roles.splice(
                open_index + 1..open_index + rendered_sequence_len - 1,
                std::iter::repeat_n(MarkdownLineRole::Other, block.lines.len()),
            );
        }
        let sequence_len = block.lines.len() + 2;
        roles[open_index] = MarkdownLineRole::CodeOpen(block.before_newlines);
        for role in &mut roles[open_index + 1..open_index + sequence_len - 1] {
            *role = MarkdownLineRole::Code;
        }
        roles[open_index + sequence_len - 1] = MarkdownLineRole::CodeClose(block.after_newlines);
        search_start = open_index + sequence_len;
    }
    roles
}

fn push_markdown_content(
    lines: &mut Vec<Line<'static>>,
    content: &str,
    width: usize,
    block: MarkdownBlockStyle,
) -> Vec<CopyLine> {
    let content_start = lines.len();
    let mut copy_lines: Vec<CopyLine> = Vec::new();
    let code_padding = block.code_inset;
    let options = tui_markdown::Options::new(PhiMarkdown);
    let mut markdown = tui_markdown::from_str_with_options(content, &options);
    let markdown_roles = markdown_line_roles(content, &mut markdown.lines);
    let content_width = width.saturating_sub(2).max(1);
    let mut marked = false;
    let mut in_code = false;
    let mut list_markers = 0;
    let mut list_item_indents = Vec::new();
    let mut continuation_hints = list_continuation_hints(content).into_iter().peekable();
    let mut previous_was_blank = false;
    let mut suppress_post_fence_blanks = false;
    let mut last_source_row_is_blank_code = false;
    let mut markdown_lines = markdown.lines.into_iter().zip(markdown_roles).peekable();
    while let Some((mut line, line_role)) = markdown_lines.next() {
        let marker_text = line.to_string();
        if is_list_marker_only(&marker_text)
            && let Some((next, _)) = markdown_lines.peek()
            && !next.to_string().trim().is_empty()
        {
            let (item, _) = markdown_lines.next().expect("peeked list item");
            if !marker_text.chars().last().is_some_and(char::is_whitespace) {
                line.spans.push(Span::raw(" "));
            }
            line.spans.extend(item.spans);
        }
        let plain = line.to_string();
        match line_role {
            MarkdownLineRole::CodeClose(after_newlines) => {
                if let Some(newlines) = after_newlines
                    && let Some(last) = copy_lines.iter_mut().rev().find(|line| {
                        line.text
                            .as_deref()
                            .is_some_and(|text| !text.trim().is_empty())
                    })
                {
                    last.break_after = CopyBreak::Hard(newlines);
                }
                in_code = false;
                suppress_post_fence_blanks = true;
                continue;
            }
            MarkdownLineRole::CodeOpen(before_newlines) => {
                last_source_row_is_blank_code = false;
                // tui-markdown inserts one blank line before every non-leading
                // code block. Replace that renderer-owned padding with our single
                // intentional prose/code separator, while leaving any blank
                // lines inside the preceding code block untouched.
                if lines
                    .last()
                    .is_some_and(|line| line.to_string().trim().is_empty())
                {
                    lines.pop();
                    copy_lines.pop();
                }
                for copy_line in copy_lines.iter_mut().rev().take_while(|line| {
                    line.text
                        .as_deref()
                        .is_some_and(|text| text.trim().is_empty())
                }) {
                    *copy_line = CopyLine::ui();
                }
                if let Some(newlines) = before_newlines
                    && let Some(last) = copy_lines.iter_mut().rev().find(|line| {
                        line.text
                            .as_deref()
                            .is_some_and(|text| !text.trim().is_empty())
                    })
                {
                    last.break_after = CopyBreak::Hard(newlines);
                }
                if !lines.is_empty() {
                    lines.push(Line::styled(
                        " ".repeat(width),
                        block.block.patch(block.base),
                    ));
                    copy_lines.push(CopyLine::ui());
                }
                in_code = true;
                suppress_post_fence_blanks = false;
                continue;
            }
            MarkdownLineRole::Code => in_code = true,
            MarkdownLineRole::Other => {}
        }
        let renderer_fence_padding = suppress_post_fence_blanks && plain.trim().is_empty();
        if !renderer_fence_padding {
            last_source_row_is_blank_code =
                matches!(line_role, MarkdownLineRole::Code) && plain.trim().is_empty();
        }
        if !plain.trim().is_empty() {
            suppress_post_fence_blanks = false;
        }
        let list_marker = (!in_code).then(|| list_marker(&plain)).flatten();
        let continuation_depth = if !in_code && previous_was_blank {
            continuation_hints
                .next_if(|hint| hint.after_marker == list_markers)
                .map(|hint| hint.depth)
        } else {
            None
        };
        let hanging_list = list_marker.filter(|marker| width > 2 + marker.prefix_width);
        let line_width = if let Some(marker) = hanging_list {
            width.saturating_sub(2 + marker.prefix_width)
        } else if list_marker.is_some() {
            width.saturating_sub(2).max(1)
        } else if let Some(depth) = continuation_depth {
            width
                .saturating_sub(list_item_indents.get(depth).copied().unwrap_or(2))
                .max(1)
        } else if in_code && block.code_inset > 0 {
            width
                .saturating_sub(block.code_inset * 2 + code_padding * 2)
                .max(1)
        } else {
            content_width
        };
        let (line_prefix, line) = if let Some(marker) = hanging_list {
            split_styled_line(&line, marker.prefix_width)
        } else {
            (Line::default(), line)
        };
        let wrapped_lines = wrap_styled_line(&line, line_width);
        let wrapped_count = wrapped_lines.len();
        for (wrap_index, wrapped) in wrapped_lines.into_iter().enumerate() {
            let has_content = !wrapped.to_string().trim().is_empty();
            let prefix = if let Some(marker) = hanging_list {
                if has_content {
                    marked = true;
                }
                if wrap_index == 0 {
                    "  ".to_owned()
                } else {
                    " ".repeat(2 + marker.prefix_width)
                }
            } else if list_marker.is_some() {
                if has_content {
                    marked = true;
                }
                " ".repeat(width.min(2))
            } else if let Some(depth) = continuation_depth {
                if has_content {
                    marked = true;
                }
                " ".repeat(list_item_indents.get(depth).copied().unwrap_or(2))
            } else if !marked && has_content {
                marked = true;
                block.marker.to_owned()
            } else {
                "  ".to_owned()
            };
            let inherited = wrapped.style.fg.unwrap_or(block.normal);
            let style = Style::default()
                .fg(inherited)
                .patch(block.block)
                .patch(block.base)
                .patch(wrapped.style);
            let prefix_style = if in_code && block.code_inset > 0 {
                block.block
            } else {
                style
            };
            let line_style = if in_code && block.code_inset > 0 {
                block.block
            } else {
                style
            };
            let prefix_width = UnicodeWidthStr::width(prefix.as_str());
            let mut copy_text = wrapped.to_string();
            let mut copy_column = prefix_width + usize::from(in_code) * code_padding;
            if hanging_list.is_some() && wrap_index == 0 {
                copy_text.insert_str(0, &line_prefix.to_string());
                copy_column = prefix_width;
            }
            let mut spans = vec![Span::styled(prefix, prefix_style)];
            if hanging_list.is_some() && wrap_index == 0 {
                spans.extend(line_prefix.spans.iter().map(|span| {
                    Span::styled(
                        span.content.clone().into_owned(),
                        Style::default()
                            .fg(inherited)
                            .patch(block.block)
                            .patch(block.base)
                            .patch(span.style),
                    )
                }));
            }
            if in_code && code_padding > 0 {
                spans.push(Span::styled(" ".repeat(code_padding), style));
            }
            spans.extend(wrapped.spans.into_iter().map(|span| {
                let mut span_style = Style::default()
                    .fg(inherited)
                    .patch(block.block)
                    .patch(block.base)
                    .patch(span.style);
                if span_style.add_modifier.contains(Modifier::BOLD) {
                    span_style = span_style.fg(block.strong);
                }
                Span::styled(span.content.into_owned(), span_style)
            }));
            let used = spans
                .iter()
                .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
                .sum::<usize>();
            if in_code && block.code_inset > 0 {
                spans.push(Span::styled(
                    " ".repeat(width.saturating_sub(used + block.code_inset)),
                    style,
                ));
                spans.push(Span::styled(" ".repeat(block.code_inset), block.block));
            } else {
                spans.push(Span::styled(" ".repeat(width.saturating_sub(used)), style));
            }
            lines.push(Line::from(spans).style(line_style));
            let mut copy_line = if renderer_fence_padding {
                CopyLine::ui()
            } else {
                CopyLine::content(copy_column, copy_text)
            };
            if wrap_index + 1 == wrapped_count && copy_line.text.is_some() {
                copy_line.break_after = CopyBreak::Hard(1);
            }
            copy_lines.push(copy_line);
        }
        if let Some(marker) = list_marker {
            list_markers += 1;
            let item_indent = width.min(2 + marker.prefix_width);
            list_item_indents.truncate(marker.depth);
            list_item_indents.resize(marker.depth + 1, item_indent);
            list_item_indents[marker.depth] = item_indent;
        }
        previous_was_blank = plain.trim().is_empty();
    }
    if !marked && !content.is_empty() {
        lines.push(Line::styled(
            format!("{}{}", block.marker, " ".repeat(width.saturating_sub(2))),
            block.block.patch(block.base),
        ));
        copy_lines.push(CopyLine::content(2, String::new()));
    }
    let trailing_blank_lines = content
        .bytes()
        .rev()
        .take_while(|byte| *byte == b'\n')
        .count()
        .saturating_sub(1);
    for _ in 0..trailing_blank_lines {
        if let Some(last) = copy_lines.iter_mut().rev().find(|line| line.text.is_some()) {
            last.break_after = CopyBreak::Hard(1);
        }
        lines.push(Line::styled(
            " ".repeat(width),
            block.block.patch(block.base),
        ));
        let mut blank = CopyLine::content(width.min(2), String::new());
        blank.break_after = CopyBreak::Hard(1);
        copy_lines.push(blank);
    }
    if lines.len() > content_start && block.vertical_inset > 0 {
        let padding = || Line::styled(" ".repeat(width), block.block.patch(block.base));
        lines.splice(
            content_start..content_start,
            std::iter::repeat_with(padding).take(block.vertical_inset),
        );
        lines.extend(std::iter::repeat_with(padding).take(block.vertical_inset));
        copy_lines.splice(
            0..0,
            std::iter::repeat_with(CopyLine::ui).take(block.vertical_inset),
        );
        copy_lines.extend(std::iter::repeat_with(CopyLine::ui).take(block.vertical_inset));
    }
    // A selected empty code row contributes its own break. Other terminal
    // content must not add a newline when selection continues into UI padding.
    if trailing_blank_lines == 0
        && !last_source_row_is_blank_code
        && let Some(last) = copy_lines.iter_mut().rev().find(|line| line.text.is_some())
    {
        last.break_after = CopyBreak::None;
    }
    debug_assert_eq!(lines.len() - content_start, copy_lines.len());
    copy_lines
}

#[derive(Clone, Copy)]
struct ListMarker {
    depth: usize,
    prefix_width: usize,
}

fn list_marker(line: &str) -> Option<ListMarker> {
    let leading = line.len() - line.trim_start_matches(' ').len();
    let trimmed = &line[leading..];
    let marker_width = if trimmed.starts_with("- ") {
        2
    } else {
        let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || !trimmed[digits..].starts_with(". ") {
            return None;
        }
        digits + 2
    };
    Some(ListMarker {
        depth: leading / 4,
        prefix_width: leading + marker_width,
    })
}

fn is_list_marker_only(line: &str) -> bool {
    list_marker(line)
        .is_some_and(|marker| UnicodeWidthStr::width(line.trim_end()) < marker.prefix_width)
}

#[derive(Clone, Copy)]
struct ListContinuationHint {
    after_marker: usize,
    depth: usize,
}

fn list_continuation_hints(content: &str) -> Vec<ListContinuationHint> {
    #[derive(Clone, Copy)]
    struct Item {
        indent: usize,
        content_indent: usize,
        depth: usize,
    }

    let mut items = Vec::<Item>::new();
    let mut hints = Vec::new();
    let mut marker = 0;
    let mut after_blank = false;
    let code_lines = source_code_blocks(content)
        .into_iter()
        .flat_map(|block| block.first_source_line..=block.last_source_line)
        .collect::<HashSet<_>>();
    for (line_index, line) in content.lines().enumerate() {
        if code_lines.contains(&line_index) {
            continue;
        }
        if line.trim().is_empty() {
            after_blank = true;
            continue;
        }
        if let Some((indent, marker_width)) = source_list_marker(line) {
            while items.last().is_some_and(|item| item.indent >= indent) {
                items.pop();
            }
            let depth = items.len();
            marker += 1;
            items.push(Item {
                indent,
                content_indent: indent + marker_width,
                depth,
            });
            after_blank = false;
            continue;
        }
        if after_blank {
            let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
            if let Some(item) = items
                .iter()
                .rev()
                .find(|item| indent >= item.content_indent)
            {
                hints.push(ListContinuationHint {
                    after_marker: marker,
                    depth: item.depth,
                });
            } else {
                items.clear();
            }
        }
        after_blank = false;
    }
    hints
}

fn source_list_marker(line: &str) -> Option<(usize, usize)> {
    let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
    let trimmed = &line[indent..];
    if matches!(trimmed.as_bytes(), [b'-' | b'+' | b'*', b' ', ..]) {
        return Some((indent, 2));
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    (digits > 0 && trimmed[digits..].starts_with(". ")).then_some((indent, digits + 2))
}

fn split_styled_line(line: &Line<'_>, prefix_width: usize) -> (Line<'static>, Line<'static>) {
    let mut prefix = Vec::new();
    let mut content = Vec::new();
    let mut used = 0;
    for span in &line.spans {
        let mut before = String::new();
        let mut after = String::new();
        for character in span.content.chars() {
            if used < prefix_width {
                before.push(character);
                used += character.width().unwrap_or_default();
            } else {
                after.push(character);
            }
        }
        if !before.is_empty() {
            prefix.push(Span::styled(before, span.style));
        }
        if !after.is_empty() {
            content.push(Span::styled(after, span.style));
        }
    }
    (
        Line::from(prefix).style(line.style),
        Line::from(content).style(line.style),
    )
}

fn wrap_styled_line(line: &Line<'_>, width: usize) -> Vec<Line<'static>> {
    let mut output = Vec::new();
    let mut spans = Vec::new();
    let mut used = 0;
    for span in &line.spans {
        let mut segment = String::new();
        for grapheme in span.content.graphemes(true) {
            let grapheme_width = UnicodeWidthStr::width(grapheme);
            if used + grapheme_width > width && used > 0 {
                if !segment.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut segment), span.style));
                }
                output.push(Line::from(std::mem::take(&mut spans)).style(line.style));
                used = 0;
            }
            segment.push_str(grapheme);
            used += grapheme_width;
        }
        if !segment.is_empty() {
            spans.push(Span::styled(segment, span.style));
        }
    }
    if !spans.is_empty() || output.is_empty() {
        output.push(Line::from(spans).style(line.style));
    }
    output
}

fn push_tool(lines: &mut Vec<Line<'static>>, content: &str, width: usize) -> Vec<CopyLine> {
    let command_style = Style::default().fg(Color::Rgb(190, 190, 185));
    let output_style = Style::default().fg(Color::Rgb(125, 125, 122));
    let (command, output) = content
        .split_once("\n\n")
        .map_or((content, None), |(command, output)| (command, Some(output)));
    let mut copy_lines = Vec::new();
    for (index, command) in wrap_line(command, width.saturating_sub(2).max(1))
        .iter()
        .enumerate()
    {
        if index == 0 {
            lines.push(Line::from(vec![
                Span::styled("• ", Style::default().fg(Color::Green)),
                Span::styled(command.clone(), command_style),
            ]));
        } else {
            lines.push(Line::styled(format!("  {command}"), command_style));
        }
        copy_lines.push(CopyLine::content(2, command.clone()));
    }
    if let Some(output) = output {
        if let Some(command) = copy_lines.last_mut() {
            command.break_after = CopyBreak::Hard(1);
        }
        lines.push(Line::styled(String::new(), output_style));
        let mut blank = CopyLine::content(2, String::new());
        blank.break_after = CopyBreak::Hard(1);
        copy_lines.push(blank);
        let output_lines = output
            .split('\n')
            .map(|line| truncate_middle_width(line, width.saturating_sub(4).max(1)))
            .collect::<Vec<_>>();
        let output_count = output_lines.len();
        for (index, output) in output_lines.iter().enumerate() {
            let prefix = if index == 0 { "  └ " } else { "    " };
            lines.push(Line::styled(format!("{prefix}{output}"), output_style));
            let mut copy_line = CopyLine::content(4, output.clone());
            if index + 1 < output_count {
                copy_line.break_after = CopyBreak::Hard(1);
            }
            copy_lines.push(copy_line);
        }
    }
    copy_lines
}

fn push_actions(lines: &mut Vec<Line<'static>>, content: &str, width: usize) -> Vec<CopyLine> {
    let mut content = content.lines();
    let heading = content.next().unwrap_or("Working");
    lines.push(Line::styled(
        truncate_width(&format!("◆ {heading}"), width),
        Style::default()
            .fg(Color::Rgb(190, 190, 185))
            .add_modifier(Modifier::BOLD),
    ));
    let mut copy_lines = vec![CopyLine::content(
        2,
        truncate_width(heading, width.saturating_sub(2)),
    )];
    for row in content {
        if let Some(error) = row.strip_prefix("! ") {
            lines.push(Line::styled(
                truncate_width(&format!("    {error}"), width),
                Style::default().fg(Color::Red),
            ));
            copy_lines.last_mut().expect("heading exists").break_after = CopyBreak::Hard(1);
            copy_lines.push(CopyLine::content(
                4,
                truncate_width(error, width.saturating_sub(4)),
            ));
            continue;
        }
        let mut characters = row.chars();
        let status = characters.next().unwrap_or('◌');
        let detail = characters.as_str().trim_start();
        let color = match status {
            '✓' => Color::Green,
            '×' => Color::Red,
            _ => Color::DarkGray,
        };
        lines.push(Line::from(vec![
            Span::styled(format!("  {status} "), Style::default().fg(color)),
            Span::styled(
                truncate_width(detail, width.saturating_sub(4)),
                Style::default().fg(Color::Rgb(165, 165, 160)),
            ),
        ]));
        copy_lines.last_mut().expect("heading exists").break_after = CopyBreak::Hard(1);
        copy_lines.push(CopyLine::content(
            4,
            truncate_width(detail, width.saturating_sub(4)),
        ));
    }
    copy_lines
}

fn turn_divider(label: &str, width: usize) -> String {
    if label.is_empty() {
        return "─".repeat(width);
    }
    let label_width = UnicodeWidthStr::width(label);
    if width <= label_width + 2 {
        return label.chars().take(width).collect();
    }
    format!("─ {label} {}", "─".repeat(width - label_width - 3))
}

fn wrap_line(line: &str, width: usize) -> Vec<String> {
    if line.is_empty() {
        return vec![String::new()];
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0;
    for grapheme in line.graphemes(true) {
        let grapheme_width = UnicodeWidthStr::width(grapheme);
        if current_width + grapheme_width > width && !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
        }
        current.push_str(grapheme);
        current_width += grapheme_width;
    }
    lines.push(current);
    lines
}

fn truncate_middle_width(value: &str, width: usize) -> String {
    if UnicodeWidthStr::width(value) <= width {
        return value.to_owned();
    }
    if width <= 1 {
        return "…".chars().take(width).collect();
    }
    let available = width - 1;
    let left_width = available.div_ceil(2);
    let right_width = available / 2;
    let left = value
        .chars()
        .scan(0, |used, character| {
            *used += character.width().unwrap_or_default();
            (*used <= left_width).then_some(character)
        })
        .collect::<String>();
    let mut right = value
        .chars()
        .rev()
        .scan(0, |used, character| {
            *used += character.width().unwrap_or_default();
            (*used <= right_width).then_some(character)
        })
        .collect::<String>();
    right = right.chars().rev().collect();
    format!("{left}…{right}")
}

fn tool_result(result: &serde_json::Value) -> String {
    truncate_display(&raw_process_result(result), 2_000)
}

fn action_group_content(group: &ActionGroup, completed: bool, failure: Option<&str>) -> String {
    let elapsed = action_duration(
        group
            .started
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64,
    );
    let count = group.actions.len();
    let noun = if count == 1 { "action" } else { "actions" };
    let mut content = if failure == Some("cancelled") {
        format!("Cancelled after {count} {noun} · {elapsed}")
    } else if let Some(error) = failure {
        format!("Failed after {count} {noun} · {elapsed}\n! {error}")
    } else if completed {
        format!("Completed {count} {noun} · {elapsed}")
    } else {
        format!("Working · {elapsed}")
    };
    for action in &group.actions {
        let (status, duration) = match action.duration_ms {
            Some(duration) if action.error.as_deref() == Some("Cancelled") => ('–', duration),
            Some(duration) if action.error.is_some() => ('×', duration),
            Some(duration) => ('✓', duration),
            None => (
                '◌',
                action
                    .started
                    .elapsed()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
            ),
        };
        content.push_str(&format!(
            "\n{status} {} · {}",
            action.label,
            action_duration(duration)
        ));
        if let Some(error) = &action.error
            && error != "Cancelled"
        {
            content.push_str(&format!("\n! {error}"));
        }
    }
    content
}

fn action_duration(milliseconds: u64) -> String {
    if milliseconds < 1_000 {
        format!("{milliseconds}ms")
    } else if milliseconds < 10_000 {
        format!("{:.1}s", milliseconds as f64 / 1_000.0)
    } else {
        human_duration(Duration::from_millis(milliseconds))
    }
}

fn raw_process_result(result: &serde_json::Value) -> String {
    if let Some(error) = result.get("error").and_then(serde_json::Value::as_str) {
        return error.to_owned();
    }
    let mut output = String::new();
    for field in ["stdout", "stderr"] {
        if let Some(value) = result.get(field).and_then(serde_json::Value::as_str)
            && !value.trim().is_empty()
        {
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(value.trim_end());
        }
    }
    if output.is_empty()
        && let Some(code) = result.get("exit_code").and_then(serde_json::Value::as_i64)
    {
        output = format!("Exited with code {code}");
    }
    output
}

fn truncate_display(value: &str, max_chars: usize) -> String {
    let mut characters = value.chars();
    let value: String = characters.by_ref().take(max_chars).collect();
    if characters.next().is_some() {
        format!("{value}\n… output truncated")
    } else {
        value
    }
}

fn human_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds >= 3_600 {
        format!(
            "{}h {}m {}s",
            seconds / 3_600,
            seconds % 3_600 / 60,
            seconds % 60
        )
    } else if seconds >= 60 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

fn selected_context_window(catalog: &CommandCatalog) -> Option<u64> {
    let selected = catalog.selected_model.as_deref()?;
    catalog
        .models
        .iter()
        .find(|model| model.id == selected)
        .map(|model| model.context_window)
}

fn human_tokens(tokens: u64) -> String {
    if tokens < 1_000 {
        return tokens.to_string();
    }
    let thousands = tokens as f64 / 1_000.0;
    let formatted = if thousands >= 100.0 {
        return format!("{thousands:.0}K");
    } else if thousands >= 10.0 {
        format!("{thousands:.1}")
    } else {
        format!("{thousands:.2}")
    };
    format!("{}K", formatted.trim_end_matches('0').trim_end_matches('.'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend, layout::Position};

    fn app() -> App {
        App::new(
            RunOptions {
                workspace: ".".into(),
                config_path: "phi.json".into(),
                session_id: Some("00000000-0000-4000-8000-000000000000".into()),
                output_schema: None,
                observability: None,
            },
            CommandCatalog {
                commands: vec![
                    phi_runtime::CommandSpec {
                        name: "help".into(),
                        usage: "/help".into(),
                        description: "List commands.".into(),
                        source: "core".into(),
                    },
                    phi_runtime::CommandSpec {
                        name: "model".into(),
                        usage: "/model".into(),
                        description: "Select model.".into(),
                        source: "core".into(),
                    },
                ],
                models: vec![phi_runtime::ModelSpec {
                    provider: "test".into(),
                    id: "test/model".into(),
                    model: "model".into(),
                    label: "Test".into(),
                    description: "Test model.".into(),
                    context_window: 1_000,
                    compaction_token_limit: 900,
                    strict_json_schema_capable: false,
                    function_tools: true,
                    hosted_tools: Vec::new(),
                    reasoning: vec![
                        phi_runtime::PickerOptionSpec::Detailed {
                            id: "low".into(),
                            description: "Fast.".into(),
                        },
                        phi_runtime::PickerOptionSpec::Detailed {
                            id: "high".into(),
                            description: "Thorough.".into(),
                        },
                    ],
                    default_reasoning: "low".into(),
                    service_tiers: vec![
                        phi_runtime::PickerOptionSpec::Detailed {
                            id: "default".into(),
                            description: "Standard.".into(),
                        },
                        phi_runtime::PickerOptionSpec::Detailed {
                            id: "fast".into(),
                            description: "Faster.".into(),
                        },
                    ],
                    default_service_tier: "default".into(),
                }],
                selected_model: Some("test/model".into()),
                selected_reasoning: Some("low".into()),
                selected_service_tier: Some("default".into()),
            },
        )
    }

    fn trimmed(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| line.to_string().trim_end().to_owned())
            .collect()
    }

    fn is_user_background(line: &Line<'_>) -> bool {
        line.style.bg == Some(Color::Rgb(38, 40, 45))
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn copy_row(app: &App, text: &str) -> usize {
        (0..transcript_copy_line_count(app))
            .find(|row| {
                transcript_copy_line(app, *row).and_then(|line| line.text.as_deref()) == Some(text)
            })
            .unwrap_or_else(|| panic!("missing copy row {text:?}"))
    }

    fn screen_point(app: &App, row: usize, column: usize) -> (u16, u16) {
        let viewport = app.selection_viewport.expect("selection viewport");
        assert!((viewport.first_row..viewport.first_row + viewport.rows).contains(&row));
        (
            viewport.area.x + column as u16,
            viewport.screen_row + (row - viewport.first_row) as u16,
        )
    }

    fn drag_selection(app: &mut App, start: (usize, usize), end: (usize, usize)) -> String {
        let (start_column, start_row) = screen_point(app, start.0, start.1);
        let width = app.selection_viewport.expect("selection viewport").width;
        let endpoint = if start < end {
            if end.1 + 1 < width {
                (end.0, end.1 + 1)
            } else {
                (end.0 + 1, 0)
            }
        } else if end < start {
            if end.1 > 0 {
                (end.0, end.1 - 1)
            } else {
                (end.0 - 1, width - 1)
            }
        } else if end.1 + 1 < width {
            (end.0, end.1 + 1)
        } else {
            (end.0, end.1 - 1)
        };
        let (end_column, end_row) = screen_point(app, endpoint.0, endpoint.1);
        assert_eq!(
            app.on_mouse(mouse(
                MouseEventKind::Down(MouseButton::Left),
                start_column,
                start_row,
            )),
            None
        );
        assert_eq!(
            app.on_mouse(mouse(
                MouseEventKind::Drag(MouseButton::Left),
                end_column,
                end_row,
            )),
            None
        );
        let selection = app
            .on_mouse(mouse(
                MouseEventKind::Up(MouseButton::Left),
                end_column,
                end_row,
            ))
            .expect("copied selection");
        assert!(!selection.truncated);
        selection.text
    }

    #[test]
    fn separator_policy_is_deterministic_for_every_block_kind() {
        let kinds = [
            TranscriptBlockKind::User,
            TranscriptBlockKind::Assistant,
            TranscriptBlockKind::Reasoning,
            TranscriptBlockKind::Tool,
            TranscriptBlockKind::Tool,
            TranscriptBlockKind::Note,
            TranscriptBlockKind::Error,
            TranscriptBlockKind::Note,
            TranscriptBlockKind::ResponseStart,
            TranscriptBlockKind::TurnEnd,
            TranscriptBlockKind::CompactionEnd,
            TranscriptBlockKind::Activity,
        ];

        for next in kinds {
            assert_eq!(transcript_separator_lines(None, next), 0);
            for previous in kinds {
                assert_eq!(
                    transcript_separator_lines(Some(previous), next),
                    1,
                    "separator for {previous:?} -> {next:?}"
                );
            }
        }
    }

    #[test]
    fn non_user_block_renderers_do_not_add_outer_padding() {
        let cases = [
            ("phi", "assistant"),
            ("reasoning_summary", "reasoning"),
            ("tool", "tool"),
            ("tool", "tool"),
            ("note", "note"),
            ("error", "error"),
            ("phi", "process"),
            ("response_start", ""),
            ("turn_end", "done"),
            ("compaction_end", "compacted"),
        ];

        for (role, content) in cases {
            let mut lines = Vec::new();
            push_message(&mut lines, role, content, 40);
            assert!(!lines.is_empty(), "renderer for {role}");
            assert!(
                !lines.first().unwrap().to_string().trim().is_empty(),
                "leading padding from {role}"
            );
            assert!(
                !lines.last().unwrap().to_string().trim().is_empty(),
                "trailing padding from {role}"
            );
        }
    }

    #[test]
    fn user_renderer_adds_one_full_width_background_inset() {
        for (content, width) in [
            ("hello", 20),
            ("first\nsecond", 20),
            ("a message that wraps", 8),
            ("**bold** and `code`", 20),
            ("- list item\n\n```text\ncode\n```", 20),
            ("hello", 1),
            ("hello", 0),
        ] {
            let mut lines = Vec::new();
            push_message(&mut lines, "you", content, width);
            assert!(lines.len() >= 3, "rendering {content:?} at width {width}");
            assert!(lines[0].to_string().trim().is_empty());
            assert!(lines.last().unwrap().to_string().trim().is_empty());
            assert!(is_user_background(&lines[0]));
            assert!(is_user_background(lines.last().unwrap()));
            assert_eq!(lines[0].width(), width);
            assert_eq!(lines.last().unwrap().width(), width);
            assert!(lines.iter().all(is_user_background));
            assert!(
                lines[1..lines.len() - 1]
                    .iter()
                    .any(|line| !line.to_string().trim().is_empty())
            );
        }
    }

    #[test]
    fn empty_user_block_has_no_orphan_inset() {
        let mut lines = Vec::new();
        push_message(&mut lines, "you", "", 20);
        assert!(lines.is_empty());
    }

    #[test]
    fn user_inset_does_not_consume_markdown_edge_blank_lines() {
        let content = "\nhello\n\n";
        let mut user = Vec::new();
        let mut assistant = Vec::new();
        push_message(&mut user, "you", content, 20);
        push_message(&mut assistant, "phi", content, 20);

        assert_eq!(user.len(), assistant.len() + 2);
        assert!(is_user_background(&user[0]));
        assert!(is_user_background(user.last().unwrap()));
        assert_eq!(
            trimmed(&user[1..user.len() - 1])
                .into_iter()
                .map(|line| line.replacen('‣', "•", 1))
                .collect::<Vec<_>>(),
            trimmed(&assistant)
        );
    }

    #[test]
    fn adjacent_blocks_have_exactly_one_compositor_separator() {
        let cases = [
            ("reasoning_summary", "reasoning", "tool", "tool"),
            ("reasoning_summary", "reasoning", "phi", "assistant"),
            (
                "reasoning_summary",
                "reasoning one",
                "reasoning_summary",
                "reasoning two",
            ),
            ("you", "user", "reasoning_summary", "reasoning"),
            ("you", "user", "phi", "assistant"),
            ("you", "user", "tool", "tool"),
            ("tool", "tool one", "tool", "tool two"),
            ("tool", "tool", "phi", "assistant"),
            ("tool", "tool", "tool", "tool"),
            ("tool", "tool", "tool", "tool"),
            ("note", "note", "error", "error"),
            ("error", "error", "phi", "process"),
            ("phi", "process", "note", "note"),
            ("response_start", "", "phi", "assistant"),
            ("turn_end", "done", "you", "user"),
            ("compaction_end", "compacted", "turn_end", "done"),
        ];

        for width in [8, 40] {
            for (first_role, first_content, second_role, second_content) in cases {
                let mut first = Vec::new();
                push_message(&mut first, first_role, first_content, width);
                let mut second = Vec::new();
                push_message(&mut second, second_role, second_content, width);
                let mut expected = trimmed(&first);
                expected.push(String::new());
                expected.extend(trimmed(&second));
                expected.push(String::new());

                let mut app = app();
                app.push_transcript(first_role, first_content);
                app.push_transcript(second_role, second_content);
                assert_eq!(
                    trimmed(&transcript_text(&mut app, width).lines),
                    expected,
                    "rendering {first_role} -> {second_role} at width {width}"
                );
            }
        }
    }

    #[test]
    fn user_transitions_keep_container_insets_distinct_from_separators() {
        let other_blocks = [
            ("phi", "assistant"),
            ("reasoning_summary", "reasoning"),
            ("tool", "tool"),
            ("tool", "tool"),
            ("phi", "process"),
            ("note", "note"),
            ("error", "error"),
            ("turn_end", "done"),
        ];

        for (role, content) in other_blocks {
            for transcript in [
                [("you", "user"), (role, content)],
                [(role, content), ("you", "user")],
            ] {
                let mut app = app();
                for (role, content) in transcript {
                    app.push_transcript(role, content);
                }
                let lines = transcript_text(&mut app, 20).lines;
                let user = lines
                    .iter()
                    .position(|line| line.to_string().contains("user"))
                    .unwrap();
                assert!(is_user_background(&lines[user - 1]), "before {role}");
                assert!(is_user_background(&lines[user + 1]), "after {role}");
                let separator = if transcript[0].0 == "you" {
                    &lines[user + 2]
                } else {
                    &lines[user - 2]
                };
                assert!(separator.to_string().trim().is_empty(), "role {role}");
                assert_eq!(separator.style.bg, None, "role {role}");
            }
        }

        let mut app = app();
        app.push_transcript("you", "first");
        app.push_transcript("you", "second");
        let lines = transcript_text(&mut app, 20).lines;
        assert_eq!(lines.len(), 8);
        assert!(is_user_background(&lines[0]));
        assert!(is_user_background(&lines[2]));
        assert_eq!(lines[3].style.bg, None);
        assert!(is_user_background(&lines[4]));
        assert!(is_user_background(&lines[6]));
        assert_eq!(lines[7].style.bg, None);
    }

    #[test]
    fn streamed_assistant_spacing_is_stable_when_cached() {
        let mut app = app();
        app.push_transcript("reasoning_summary", "because");
        app.current_model = "final answer".into();
        app.current_model_changed();
        let streaming = trimmed(&transcript_text(&mut app, 20).lines);

        app.current_model.clear();
        app.current_model_changed();
        app.push_transcript("phi", "final answer");
        let cached = trimmed(&transcript_text(&mut app, 20).lines);

        assert_eq!(streaming, cached);
        let answer = cached
            .iter()
            .position(|line| line.contains("final"))
            .unwrap();
        assert!(!cached[answer - 2].is_empty());
        assert!(cached[answer - 1].is_empty());
    }

    #[test]
    fn empty_blocks_do_not_create_or_double_separators() {
        let mut with_empty = app();
        with_empty.push_transcript("reasoning_summary", "because");
        with_empty.push_transcript("phi", "");
        with_empty.push_transcript("tool", "tool");

        let mut without_empty = app();
        without_empty.push_transcript("reasoning_summary", "because");
        without_empty.push_transcript("tool", "tool");

        assert_eq!(
            trimmed(&transcript_text(&mut with_empty, 20).lines),
            trimmed(&transcript_text(&mut without_empty, 20).lines)
        );
        assert!(
            with_empty.transcript_cache[1]
                .as_ref()
                .unwrap()
                .lines
                .is_empty()
        );
    }

    #[test]
    fn mixed_transcript_window_matches_full_composition() {
        let mut app = app();
        for (role, content) in [
            ("you", "a wrapped user message"),
            ("reasoning_summary", "reasoning\ncontinued"),
            ("tool", "Ran `test`\n\nline one\nline two"),
            ("tool", "patch output"),
            ("phi", "```text\nanswer\n```"),
            ("turn_end", "done"),
        ] {
            app.push_transcript(role, content);
        }
        sync_transcript_cache(&mut app, 12);
        sync_live_model_cache(&mut app, 12);
        let tail = live_transcript_tail(&app, 12);
        let height = cached_transcript_height(&app) + tail.len();
        let full = transcript_window(&app, &tail, 0, height);

        assert_eq!(full.len(), height);
        assert!(
            app.transcript_offsets
                .windows(2)
                .all(|pair| pair[0] < pair[1])
        );
        for start in 0..=height {
            let end = (start + 5).min(height);
            assert_eq!(
                transcript_window(&app, &tail, start, end),
                full[start..end],
                "window {start}..{end}"
            );
        }
    }

    #[test]
    fn user_insets_are_included_in_cached_heights_offsets_windows_and_resizes() {
        let mut app = app();
        app.push_transcript("you", "abcdefghijk");
        app.push_transcript("phi", "ok");

        sync_transcript_cache(&mut app, 20);
        assert_eq!(app.transcript_offsets, [3, 5]);
        assert_eq!(cached_transcript_height(&app), 5);
        let full = transcript_window(&app, &[], 0, 5);
        assert!(is_user_background(&full[0]));
        assert!(is_user_background(&full[2]));
        assert_eq!(full[3].style.bg, None);
        assert_eq!(transcript_window(&app, &[], 1, 4), full[1..4]);

        sync_transcript_cache(&mut app, 8);
        assert_eq!(app.transcript_offsets, [4, 6]);
        assert_eq!(cached_transcript_height(&app), 6);
        let resized = transcript_window(&app, &[], 0, 6);
        assert!(is_user_background(&resized[0]));
        assert!(is_user_background(&resized[3]));
        assert_eq!(resized[4].style.bg, None);
    }

    #[test]
    fn reduces_stream_and_tool_events() {
        let mut app = app();
        app.on_runtime(RuntimeEvent::ModelDelta {
            content: "hi".into(),
        });
        app.on_runtime(RuntimeEvent::ToolStarted {
            call_id: "read".into(),
            name: "compute".into(),
            arguments: serde_json::json!({ "path": "src/main.rs" }),
        });
        assert_eq!(app.transcript[0], ("phi".into(), "hi".into()));
        assert_eq!(app.transcript[1], ("actions".into(), "Working".into()));
    }

    #[test]
    fn capability_actions_update_live_and_keep_start_order() {
        let mut app = app();
        app.on_runtime(RuntimeEvent::ToolStarted {
            call_id: "compute-1".into(),
            name: "compute".into(),
            arguments: serde_json::json!({ "code": "Promise.all([])" }),
        });
        app.on_runtime(RuntimeEvent::CapabilityStarted {
            execution_id: "compute-1".into(),
            call_id: "cap-1".into(),
            name: "files.read".into(),
            label: "files.read README.md".into(),
        });
        app.on_runtime(RuntimeEvent::CapabilityStarted {
            execution_id: "compute-1".into(),
            call_id: "cap-2".into(),
            name: "search.text".into(),
            label: "search.text \"PluginHost\"".into(),
        });

        let live = &app.transcript[0].1;
        assert!(live.starts_with("Working · "));
        assert!(live.find("files.read").unwrap() < live.find("search.text").unwrap());
        assert_eq!(live.matches('◌').count(), 2);

        app.on_runtime(RuntimeEvent::CapabilityCompleted {
            execution_id: "compute-1".into(),
            call_id: "cap-2".into(),
            name: "search.text".into(),
            duration_ms: 8,
            error: Some("pattern rejected".into()),
        });
        app.on_runtime(RuntimeEvent::CapabilityCompleted {
            execution_id: "compute-1".into(),
            call_id: "cap-1".into(),
            name: "files.read".into(),
            duration_ms: 2,
            error: None,
        });
        app.on_runtime(RuntimeEvent::ToolCompleted {
            call_id: "compute-1".into(),
            name: "compute".into(),
            result: serde_json::json!({ "files": 1 }),
        });

        let completed = &app.transcript[0].1;
        assert!(completed.starts_with("Completed 2 actions · "));
        assert!(completed.find("files.read").unwrap() < completed.find("search.text").unwrap());
        assert!(completed.contains("✓ files.read README.md · 2ms"));
        assert!(completed.contains("× search.text \"PluginHost\" · 8ms"));
        assert!(completed.contains("pattern rejected"));
        assert!(app.action_groups.is_empty());
    }

    #[tokio::test]
    async fn compute_completion_after_finished_keeps_the_original_turn_active() {
        let mut app = app();
        app.handle = Some(phi_runtime::start(app.options.clone(), "work".into()));
        let turn_started = Instant::now() - Duration::from_secs(2);
        app.turn_started = Some(turn_started);
        app.on_runtime(RuntimeEvent::ComputeDetached {
            job_id: "compute-12345678".into(),
            execution_id: "compute-call".into(),
        });
        app.on_runtime(RuntimeEvent::Finished {
            content: "started it".into(),
        });
        assert_eq!(app.status, "waiting for compute jobs");
        assert!(app.handle.is_some());
        assert_eq!(app.turn_started, Some(turn_started));
        assert_eq!(
            app.transcript
                .iter()
                .filter(|(role, _)| role == "turn_end")
                .count(),
            0
        );
        assert!(
            transcript_text(&mut app, 60)
                .to_string()
                .contains("Waiting for compute jobs · 2s")
        );

        app.composer.set("resume before completion".into());
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            app.steering_queue,
            VecDeque::from(["resume before completion".into()])
        );
        app.on_runtime(RuntimeEvent::QueuedMessagesInjected {
            contents: vec!["resume before completion".into()],
        });
        assert!(app.steering_queue.is_empty());

        app.on_runtime(RuntimeEvent::ComputeCompleted {
            job_id: "compute-12345678".into(),
        });

        assert_eq!(app.status, "processing compute completion");
        assert!(app.compute_jobs.is_empty());
        assert!(app.handle.is_some());
        assert_eq!(app.turn_started, Some(turn_started));

        app.on_runtime(RuntimeEvent::ActivityChanged {
            activity: "working".into(),
        });
        assert_eq!(app.status, "working");
        assert_eq!(app.turn_started, Some(turn_started));
        app.on_runtime(RuntimeEvent::Finished {
            content: "compute result handled".into(),
        });
        assert_eq!(app.status, "ready");
        assert!(app.handle.is_none());
        assert!(app.turn_started.is_none());
        assert_eq!(
            app.transcript
                .iter()
                .filter(|(role, _)| role == "turn_end")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn cancelling_a_waiting_turn_clears_detached_state_after_runtime_cleanup() {
        let mut app = app();
        app.handle = Some(phi_runtime::start(app.options.clone(), "work".into()));
        app.turn_started = Some(Instant::now());
        app.on_runtime(RuntimeEvent::ComputeDetached {
            job_id: "job-1".into(),
            execution_id: "compute-1".into(),
        });

        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(app.status, "cancelling");
        assert!(app.handle.is_some());
        assert!(app.compute_jobs.contains("job-1"));

        app.on_runtime(RuntimeEvent::Error {
            message: "cancelled".into(),
        });
        assert!(app.handle.is_none());
        assert!(app.compute_jobs.is_empty());
        assert!(app.compute_executions.is_empty());
        assert!(app.turn_started.is_none());
        assert_eq!(app.status, "ready");
    }

    #[test]
    fn detached_compute_keeps_late_actions_live_until_terminal_completion() {
        let mut app = app();
        app.on_runtime(RuntimeEvent::ToolStarted {
            call_id: "compute-1".into(),
            name: "compute".into(),
            arguments: serde_json::json!({ "code": "await delayed()" }),
        });
        app.on_runtime(RuntimeEvent::ComputeDetached {
            job_id: "job-1".into(),
            execution_id: "compute-1".into(),
        });
        app.on_runtime(RuntimeEvent::ToolCompleted {
            call_id: "compute-1".into(),
            name: "compute".into(),
            result: serde_json::json!({ "jobId": "job-1", "status": "running" }),
        });
        app.on_runtime(RuntimeEvent::Finished {
            content: "The computation is detached.".into(),
        });

        assert!(app.action_groups.contains_key("compute-1"));
        assert!(app.tool_blocks.contains_key("compute-1"));
        assert_eq!(app.compute_executions["job-1"], "compute-1");

        app.on_runtime(RuntimeEvent::CapabilityStarted {
            execution_id: "compute-1".into(),
            call_id: "cap-late".into(),
            name: "process.exec".into(),
            label: "process.exec delayed".into(),
        });
        assert!(app.transcript[0].1.contains("◌ process.exec delayed"));
        app.on_runtime(RuntimeEvent::CapabilityCompleted {
            execution_id: "compute-1".into(),
            call_id: "cap-late".into(),
            name: "process.exec".into(),
            duration_ms: 12,
            error: None,
        });
        assert!(
            app.transcript[0]
                .1
                .contains("✓ process.exec delayed · 12ms")
        );
        assert!(app.transcript[0].1.starts_with("Working · "));

        app.on_runtime(RuntimeEvent::ComputeCompleted {
            job_id: "job-1".into(),
        });
        assert!(app.transcript[0].1.starts_with("Completed 1 action · "));
        assert!(app.action_groups.is_empty());
        assert!(app.tool_blocks.is_empty());
        assert!(app.compute_jobs.is_empty());
        assert!(app.compute_executions.is_empty());
    }

    #[test]
    fn working_activity_follows_the_rendered_actions_tail() {
        let mut app = app();
        app.turn_started = Some(Instant::now());
        app.status = "working".into();
        app.on_runtime(RuntimeEvent::ToolStarted {
            call_id: "compute-1".into(),
            name: "compute".into(),
            arguments: serde_json::json!({ "code": "return await files.read({path: 'README.md'})" }),
        });
        app.on_runtime(RuntimeEvent::CapabilityStarted {
            execution_id: "compute-1".into(),
            call_id: "cap-1".into(),
            name: "files.read".into(),
            label: "files.read README.md".into(),
        });

        let active = transcript_text(&mut app, 60).to_string();
        assert!(active.contains("Working ·"));
        assert!(!active.contains("Working for"));

        app.on_runtime(RuntimeEvent::CapabilityCompleted {
            execution_id: "compute-1".into(),
            call_id: "cap-1".into(),
            name: "files.read".into(),
            duration_ms: 4,
            error: None,
        });
        app.on_runtime(RuntimeEvent::ToolCompleted {
            call_id: "compute-1".into(),
            name: "compute".into(),
            result: serde_json::json!({ "content": "README" }),
        });
        assert!(app.action_groups.is_empty());

        let completed = transcript_text(&mut app, 60).to_string();
        let completed_action = completed.find("Completed 1 action").unwrap();
        let activity = completed.find("Working for").unwrap();
        assert!(activity > completed_action);

        app.on_runtime(RuntimeEvent::ModelDelta {
            content: "The model resumed.".into(),
        });
        let resumed = transcript_text(&mut app, 60).to_string();
        let model = resumed.find("The model resumed.").unwrap();
        let activity = resumed.find("Working for").unwrap();
        assert!(
            activity > model,
            "activity rendered before model: {resumed:?}"
        );
    }

    #[test]
    fn rendered_live_actions_own_activity_without_lifecycle_state() {
        let mut app = app();
        app.turn_started = Some(Instant::now());
        app.status = "working".into();
        app.push_transcript("actions", "Working · 4ms");

        let rendered = transcript_text(&mut app, 40).to_string();
        assert!(!rendered.contains("Working for"));
    }

    #[test]
    fn detached_actions_show_waiting_then_model_activity_after_terminal_cleanup() {
        let mut app = app();
        app.turn_started = Some(Instant::now() - Duration::from_secs(2));
        app.status = "working".into();
        app.on_runtime(RuntimeEvent::ToolStarted {
            call_id: "compute-1".into(),
            name: "compute".into(),
            arguments: serde_json::json!({}),
        });
        app.on_runtime(RuntimeEvent::ComputeDetached {
            job_id: "job-1".into(),
            execution_id: "compute-1".into(),
        });
        app.on_runtime(RuntimeEvent::ToolCompleted {
            call_id: "compute-1".into(),
            name: "compute".into(),
            result: serde_json::json!({ "jobId": "job-1", "status": "running" }),
        });
        app.on_runtime(RuntimeEvent::Finished {
            content: String::new(),
        });
        let rendered = transcript_text(&mut app, 60).to_string();
        let actions = rendered.find("Working").unwrap();
        let waiting = rendered.find("Waiting for compute jobs · 2s").unwrap();
        assert!(waiting > actions);
        assert!(app.action_groups.contains_key("compute-1"));

        app.on_runtime(RuntimeEvent::ComputeCompleted {
            job_id: "job-1".into(),
        });
        let rendered = transcript_text(&mut app, 40).to_string();
        let completed = rendered.find("Completed 0 actions").unwrap();
        let activity = rendered.find("Working for").unwrap();
        assert!(activity > completed);
    }

    #[test]
    fn whitespace_model_deltas_do_not_displace_a_live_actions_tail() {
        let mut app = app();
        app.turn_started = Some(Instant::now());
        app.status = "working".into();
        app.on_runtime(RuntimeEvent::ToolStarted {
            call_id: "compute-1".into(),
            name: "compute".into(),
            arguments: serde_json::json!({}),
        });
        app.on_runtime(RuntimeEvent::ModelDelta {
            content: " \n\t".into(),
        });

        let whitespace = transcript_text(&mut app, 40);
        assert!(app.current_model_cache.is_none());
        assert!(!whitespace.to_string().contains("Working for"));

        app.on_runtime(RuntimeEvent::ModelDelta {
            content: "The response.".into(),
        });
        let resumed = transcript_text(&mut app, 40).to_string();
        let response = resumed.find("The response.").unwrap();
        let activity = resumed.find("Working for").unwrap();
        assert!(
            activity > response,
            "activity rendered before response: {resumed:?}"
        );
    }

    #[test]
    fn whitespace_model_deltas_do_not_suppress_a_compaction_fallback() {
        let mut app = app();
        app.turn_started = Some(Instant::now());
        app.status = "working".into();
        app.on_runtime(RuntimeEvent::ModelDelta {
            content: " \n\t".into(),
        });
        app.on_runtime(RuntimeEvent::ActivityChanged {
            activity: "selective_compacting".into(),
        });
        app.on_runtime(RuntimeEvent::Finished {
            content: "Final fallback.".into(),
        });

        assert!(
            app.transcript
                .iter()
                .any(|(role, content)| role == "phi" && content == "Final fallback.")
        );
    }

    #[test]
    fn compaction_activity_is_not_hidden_by_a_trailing_actions_block() {
        let mut app = app();
        app.turn_started = Some(Instant::now());
        app.status = "compacting".into();
        app.push_transcript("actions", "Working · 4ms");

        let rendered = transcript_text(&mut app, 40).to_string();
        assert!(rendered.contains("Compacting for"));
    }

    #[test]
    fn cancellation_finalizes_running_actions() {
        let mut app = app();
        app.on_runtime(RuntimeEvent::ToolStarted {
            call_id: "compute-1".into(),
            name: "compute".into(),
            arguments: serde_json::json!({}),
        });
        app.on_runtime(RuntimeEvent::CapabilityStarted {
            execution_id: "compute-1".into(),
            call_id: "cap-1".into(),
            name: "process.exec".into(),
            label: "process.exec \"cargo test\"".into(),
        });

        app.on_runtime(RuntimeEvent::Error {
            message: "cancelled".into(),
        });

        assert!(
            app.transcript[0]
                .1
                .starts_with("Cancelled after 1 action · ")
        );
        assert!(app.transcript[0].1.contains("– process.exec"));
        assert_eq!(app.transcript[1].1, "Cancelled by user");
        assert!(app.action_groups.is_empty());
    }

    #[test]
    fn restored_history_reconstructs_completed_actions() {
        let mut app = app();
        app.restore_history(vec![
            serde_json::json!({
                "kind": "tool_call", "call_id": "compute-1", "name": "compute",
                "arguments": "{\"code\":\"return await files.read({path:'README.md'})\"}"
            }),
            serde_json::json!({
                "kind": "capability_call", "execution_id": "compute-1",
                "call_id": "cap-1", "name": "files.read",
                "label": "files.read README.md"
            }),
            serde_json::json!({
                "kind": "capability_result", "execution_id": "compute-1",
                "call_id": "cap-1", "name": "files.read",
                "duration_ms": 3, "error": null
            }),
            serde_json::json!({
                "kind": "tool_result", "call_id": "compute-1",
                "content": "{\"content\":\"# Phi\"}"
            }),
        ]);

        assert_eq!(app.transcript[0].0, "actions");
        assert!(app.transcript[0].1.starts_with("Completed 1 action · "));
        assert!(app.transcript[0].1.contains("✓ files.read README.md · 3ms"));
    }

    #[test]
    fn restored_history_hides_compute_completion_snapshot() {
        let mut app = app();
        let sensitive = "sensitive terminal result ".repeat(2_000);
        app.on_runtime(RuntimeEvent::History {
            messages: vec![serde_json::json!({
                "kind": "notification",
                "name": "compute.completed",
                "content": serde_json::json!({
                    "jobId": "job-sensitive",
                    "status": "completed",
                    "result": { "value": sensitive },
                }).to_string(),
            })],
        });

        assert_eq!(
            app.transcript,
            [("note".into(), "Compute job finished".into())]
        );
        assert!(!app.transcript[0].1.contains("sensitive"));
        assert!(!app.transcript[0].1.contains("job-sensitive"));
    }

    #[test]
    fn restored_history_aliases_legacy_execute_actions_to_compute() {
        let mut app = app();
        app.restore_history(vec![
            serde_json::json!({
                "kind": "tool_call", "call_id": "execute-1", "name": "execute",
                "arguments": "{\"code\":\"return await files.read({path:'README.md'})\"}"
            }),
            serde_json::json!({
                "kind": "capability_call", "execution_id": "execute-1",
                "call_id": "cap-1", "name": "files.read",
                "label": "files.read README.md"
            }),
            serde_json::json!({
                "kind": "capability_result", "execution_id": "execute-1",
                "call_id": "cap-1", "name": "files.read",
                "duration_ms": 3, "error": null
            }),
            serde_json::json!({
                "kind": "tool_result", "call_id": "execute-1",
                "content": "{\"content\":\"# Phi\"}"
            }),
        ]);

        assert_eq!(app.transcript.len(), 1);
        assert_eq!(app.transcript[0].0, "actions");
        assert!(app.transcript[0].1.starts_with("Completed 1 action · "));
        assert!(app.transcript[0].1.contains("✓ files.read README.md · 3ms"));
    }

    #[test]
    fn streams_reasoning_summaries_separately_and_preserves_event_order() {
        let mut app = app();
        app.on_runtime(RuntimeEvent::ReasoningSummaryDelta {
            content: "Checked **the ".into(),
        });
        app.on_runtime(RuntimeEvent::ReasoningSummaryDelta {
            content: "request**.".into(),
        });
        app.on_runtime(RuntimeEvent::ToolStarted {
            call_id: "read".into(),
            name: "compute".into(),
            arguments: serde_json::json!({ "path": "src/main.rs" }),
        });
        app.on_runtime(RuntimeEvent::ModelDelta {
            content: "Final answer".into(),
        });
        app.on_runtime(RuntimeEvent::Finished {
            content: "Final answer".into(),
        });

        assert_eq!(
            &app.transcript[..3],
            &[
                (
                    "reasoning_summary".into(),
                    "Checked **the request**.".into()
                ),
                ("actions".into(), "Working".into()),
                ("response_start".into(), String::new()),
            ]
        );
        assert_eq!(app.transcript[3], ("phi".into(), "Final answer".into()));
        let lines = transcript_text(&mut app, 48).lines;
        assert_eq!(lines[0].to_string().trim_end(), "  Checked the request.");
        let rendered = lines.iter().map(Line::to_string).collect::<String>();
        assert!(!rendered.contains("Provider reasoning summary"));
        assert!(rendered.contains("Checked the request."));
        assert!(!rendered.contains("**"));
        assert_eq!(rendered.matches("Final answer").count(), 1);
    }

    #[test]
    fn separates_streamed_final_response_after_reasoning_only() {
        let mut app = app();
        app.on_runtime(RuntimeEvent::ReasoningSummaryDelta {
            content: "Checked the request.".into(),
        });
        app.on_runtime(RuntimeEvent::ModelDelta {
            content: "Final ".into(),
        });
        app.on_runtime(RuntimeEvent::ModelDelta {
            content: "answer".into(),
        });
        app.on_runtime(RuntimeEvent::Finished {
            content: "Final answer".into(),
        });

        assert_eq!(
            app.transcript
                .iter()
                .map(|(role, content)| (role.as_str(), content.as_str()))
                .collect::<Vec<_>>(),
            [
                ("reasoning_summary", "Checked the request."),
                ("response_start", ""),
                ("phi", "Final answer"),
                ("turn_end", "Worked for 0s"),
            ]
        );
        assert_eq!(
            trimmed(&transcript_text(&mut app, 18).lines)[..6],
            [
                "  Checked the requ",
                "  est.",
                "",
                "──────────────────",
                "",
                "• Final answer",
            ]
        );
    }

    #[test]
    fn separates_finished_fallback_after_tool_events() {
        for name in ["compute", "tool"] {
            let mut app = app();
            app.on_runtime(RuntimeEvent::ToolStarted {
                call_id: name.into(),
                name: name.into(),
                arguments: serde_json::json!({ "path": "src/main.rs" }),
            });
            app.on_runtime(RuntimeEvent::ToolCompleted {
                call_id: name.into(),
                name: name.into(),
                result: if name == "tool" {
                    serde_json::json!({ "changes": [] })
                } else {
                    serde_json::json!({ "content": "source" })
                },
            });
            app.on_runtime(RuntimeEvent::Finished {
                content: "Fallback answer".into(),
            });

            assert_eq!(
                app.transcript
                    .iter()
                    .filter(|(role, _)| role == "response_start")
                    .count(),
                1,
                "{name} fallback"
            );
            assert_eq!(app.transcript[1].0, "response_start", "{name} fallback");
            assert_eq!(app.transcript[2], ("phi".into(), "Fallback answer".into()));
        }
    }

    #[test]
    fn inserts_one_response_divider_after_multiple_activity_cycles() {
        let mut app = app();
        app.on_runtime(RuntimeEvent::ReasoningSummaryDelta {
            content: "Planning.".into(),
        });
        app.on_runtime(RuntimeEvent::ToolStarted {
            call_id: "read".into(),
            name: "compute".into(),
            arguments: serde_json::json!({ "path": "src/main.rs" }),
        });
        app.on_runtime(RuntimeEvent::ToolCompleted {
            call_id: "read".into(),
            name: "compute".into(),
            result: serde_json::json!({ "content": "source" }),
        });
        app.on_runtime(RuntimeEvent::ReasoningSummaryDelta {
            content: "Reviewing.".into(),
        });
        app.on_runtime(RuntimeEvent::ModelDelta {
            content: "Final ".into(),
        });
        app.on_runtime(RuntimeEvent::ModelDelta {
            content: "answer".into(),
        });
        app.on_runtime(RuntimeEvent::Finished {
            content: "Final answer".into(),
        });

        assert_eq!(
            app.transcript
                .iter()
                .filter(|(role, _)| role == "response_start")
                .count(),
            1
        );
        assert_eq!(
            app.transcript
                .iter()
                .map(|(role, _)| role.as_str())
                .collect::<Vec<_>>(),
            [
                "reasoning_summary",
                "actions",
                "reasoning_summary",
                "response_start",
                "phi",
                "turn_end",
            ]
        );
    }

    #[test]
    fn does_not_separate_final_response_without_prior_activity() {
        for fallback in [false, true] {
            let mut app = app();
            if fallback {
                app.on_runtime(RuntimeEvent::Finished {
                    content: "Ordinary answer".into(),
                });
            } else {
                app.on_runtime(RuntimeEvent::ModelDelta {
                    content: "Ordinary answer".into(),
                });
                app.on_runtime(RuntimeEvent::Finished {
                    content: "Ordinary answer".into(),
                });
            }
            assert!(
                app.transcript
                    .iter()
                    .all(|(role, _)| role != "response_start")
            );
            assert_eq!(app.transcript[0], ("phi".into(), "Ordinary answer".into()));
        }
    }

    #[test]
    fn streams_commentary_around_tools_with_one_final_response_divider() {
        let mut app = app();
        app.on_runtime(RuntimeEvent::CommentaryDelta {
            content: "Inspecting **the config**.".into(),
        });
        app.on_runtime(RuntimeEvent::ToolStarted {
            call_id: "read".into(),
            name: "compute".into(),
            arguments: serde_json::json!({ "path": "config.js" }),
        });
        app.on_runtime(RuntimeEvent::ToolCompleted {
            call_id: "read".into(),
            name: "compute".into(),
            result: serde_json::json!({ "content": "config" }),
        });
        app.on_runtime(RuntimeEvent::ToolStarted {
            call_id: "status".into(),
            name: "compute".into(),
            arguments: serde_json::json!({}),
        });
        app.on_runtime(RuntimeEvent::ToolCompleted {
            call_id: "status".into(),
            name: "compute".into(),
            result: serde_json::json!({ "phi": [] }),
        });
        app.on_runtime(RuntimeEvent::CommentaryDelta {
            content: "The summary request is enabled.".into(),
        });
        app.on_runtime(RuntimeEvent::ModelDelta {
            content: "Updated it.".into(),
        });
        app.on_runtime(RuntimeEvent::Finished {
            content: "Updated it.".into(),
        });

        assert_eq!(
            app.transcript
                .iter()
                .map(|(role, _)| role.as_str())
                .collect::<Vec<_>>(),
            [
                "commentary",
                "actions",
                "actions",
                "commentary",
                "response_start",
                "phi",
                "turn_end"
            ]
        );
        assert_eq!(
            app.transcript
                .iter()
                .filter(|(role, _)| role == "response_start")
                .count(),
            1
        );
        let rendered = transcript_text(&mut app, 48)
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<String>();
        assert!(rendered.contains("Inspecting the config."));
        assert!(!rendered.contains("**"));
    }

    #[test]
    fn keeps_multiple_commentary_message_items_distinct_before_a_tool() {
        let mut app = app();
        app.on_runtime(RuntimeEvent::CommentaryStarted);
        app.on_runtime(RuntimeEvent::CommentaryDelta {
            content: "First checkpoint.".into(),
        });
        app.on_runtime(RuntimeEvent::CommentaryStarted);
        app.on_runtime(RuntimeEvent::CommentaryDelta {
            content: "Second checkpoint.".into(),
        });
        app.on_runtime(RuntimeEvent::ToolStarted {
            call_id: "read".into(),
            name: "compute".into(),
            arguments: serde_json::json!({ "path": "config.js" }),
        });

        assert_eq!(
            app.transcript
                .iter()
                .map(|(role, content)| (role.as_str(), content.as_str()))
                .collect::<Vec<_>>(),
            [
                ("commentary", "First checkpoint."),
                ("commentary", "Second checkpoint."),
                ("actions", "Working")
            ]
        );
    }

    #[test]
    fn streamed_commentary_matches_cached_rendering_at_narrow_widths() {
        let mut streamed = app();
        streamed.on_runtime(RuntimeEvent::CommentaryStarted);
        streamed.on_runtime(RuntimeEvent::CommentaryDelta {
            content: "Checking **the narrow transcript** carefully.".into(),
        });
        let live = transcript_text(&mut streamed, 16).lines;

        let mut cached = app();
        cached.push_transcript(
            "commentary",
            "Checking **the narrow transcript** carefully.",
        );
        let finalized = transcript_text(&mut cached, 16).lines;

        assert_eq!(live, finalized);
        assert_eq!(streamed.transcript_offsets, cached.transcript_offsets);
    }

    #[test]
    fn empty_commentary_has_no_layout_effect() {
        let mut with_empty = app();
        with_empty.on_runtime(RuntimeEvent::CommentaryDelta {
            content: " \n\t".into(),
        });
        with_empty.on_runtime(RuntimeEvent::ToolStarted {
            call_id: "read".into(),
            name: "compute".into(),
            arguments: serde_json::json!({ "path": "config.js" }),
        });

        let mut without_empty = app();
        without_empty.on_runtime(RuntimeEvent::ToolStarted {
            call_id: "read".into(),
            name: "compute".into(),
            arguments: serde_json::json!({ "path": "config.js" }),
        });

        assert_eq!(
            trimmed(&transcript_text(&mut with_empty, 30).lines),
            trimmed(&transcript_text(&mut without_empty, 30).lines)
        );

        let mut before_answer = app();
        before_answer.on_runtime(RuntimeEvent::CommentaryStarted);
        before_answer.on_runtime(RuntimeEvent::CommentaryDelta {
            content: " \n\t".into(),
        });
        before_answer.on_runtime(RuntimeEvent::ModelDelta {
            content: "Answer".into(),
        });
        assert!(
            !before_answer
                .transcript
                .iter()
                .any(|(role, _)| role == "response_start")
        );
    }

    #[test]
    fn cancellation_keeps_streamed_commentary_visible() {
        let mut app = app();
        app.on_runtime(RuntimeEvent::CommentaryStarted);
        app.on_runtime(RuntimeEvent::CommentaryDelta {
            content: "Work completed before cancellation.".into(),
        });
        app.on_runtime(RuntimeEvent::Error {
            message: "cancelled".into(),
        });

        assert_eq!(app.transcript[0].0, "commentary");
        assert_eq!(app.transcript[1].1, "Cancelled by user");
    }

    #[test]
    fn restored_history_preserves_commentary_tool_and_final_order() {
        let mut app = app();
        app.push_transcript("you", "new question");
        app.on_runtime(RuntimeEvent::History {
            messages: vec![
                serde_json::json!({
                    "kind": "message", "role": "user", "content": "old question"
                }),
                serde_json::json!({
                    "kind": "message", "role": "assistant",
                    "phase": "commentary", "content": "Checking."
                }),
                serde_json::json!({
                    "kind": "tool_call", "call_id": "read", "name": "compute",
                    "arguments": "{\"path\":\"config.js\"}"
                }),
                serde_json::json!({
                    "kind": "tool_result", "call_id": "read",
                    "content": "{\"content\":\"config\"}"
                }),
                serde_json::json!({
                    "kind": "message", "role": "assistant",
                    "phase": "final_answer", "content": "Done."
                }),
            ],
        });

        assert_eq!(
            app.transcript
                .iter()
                .map(|(role, _)| role.as_str())
                .collect::<Vec<_>>(),
            [
                "you",
                "commentary",
                "actions",
                "response_start",
                "phi",
                "you"
            ]
        );
        assert_eq!(app.transcript.last().unwrap().1, "new question");
    }

    #[tokio::test]
    async fn restored_history_does_not_duplicate_an_already_rendered_turn() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut app = app();
                app.push_transcript("you", "old question");
                app.on_runtime(RuntimeEvent::Finished {
                    content: "old answer".into(),
                });
                app.composer.text = "new question".into();
                app.submit();

                app.on_runtime(RuntimeEvent::History {
                    messages: vec![
                        serde_json::json!({
                            "kind": "message", "role": "user",
                            "content": "old question"
                        }),
                        serde_json::json!({
                            "kind": "message", "role": "assistant",
                            "phase": "final_answer", "content": "old answer"
                        }),
                    ],
                });

                assert_eq!(
                    app.transcript,
                    [
                        ("you".into(), "old question".into()),
                        ("phi".into(), "old answer".into()),
                        ("turn_end".into(), "Worked for 0s".into()),
                        ("you".into(), "new question".into()),
                    ]
                );
            })
            .await;
    }

    #[test]
    fn an_error_before_history_does_not_suppress_later_hydration() {
        let mut app = app();
        app.on_runtime(RuntimeEvent::Error {
            message: "initialization failed".into(),
        });
        app.on_runtime(RuntimeEvent::History {
            messages: vec![serde_json::json!({
                "kind": "message", "role": "user", "content": "old question"
            })],
        });

        assert_eq!(
            app.transcript,
            [
                ("you".into(), "old question".into()),
                ("error".into(), "initialization failed".into()),
            ]
        );
    }

    #[test]
    fn restored_history_keeps_legacy_reasoning_summaries_readable() {
        let mut app = app();
        app.on_runtime(RuntimeEvent::History {
            messages: vec![
                serde_json::json!({
                    "kind": "reasoning_summary", "content": "Legacy **summary**."
                }),
                serde_json::json!({
                    "kind": "message", "role": "assistant",
                    "phase": "final_answer", "content": "Answer."
                }),
            ],
        });

        assert_eq!(app.transcript[0].0, "reasoning_summary");
        assert_eq!(app.transcript[1].0, "response_start");
        assert_eq!(app.transcript[2].1, "Answer.");
        let rendered = transcript_text(&mut app, 30)
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<String>();
        assert!(rendered.contains("Legacy summary."));
    }

    #[test]
    fn streamed_reasoning_matches_finalized_cached_rendering() {
        let mut streamed = app();
        streamed.on_runtime(RuntimeEvent::ReasoningSummaryDelta {
            content: "Checked **the ".into(),
        });
        let partial = transcript_text(&mut streamed, 18).lines;
        assert!(partial[0].to_string().starts_with("  Checked"));
        assert!(
            !partial
                .iter()
                .any(|line| line.to_string().contains("Provider"))
        );

        streamed.on_runtime(RuntimeEvent::ReasoningSummaryDelta {
            content: "request** carefully.".into(),
        });
        streamed.on_runtime(RuntimeEvent::ModelDelta {
            content: "Final answer".into(),
        });
        let live = transcript_text(&mut streamed, 18).lines;

        let mut cached = app();
        cached.push_transcript("reasoning_summary", "Checked **the request** carefully.");
        cached.push_transcript("response_start", "");
        cached.current_model = "Final answer".into();
        cached.current_model_changed();
        let finalized = transcript_text(&mut cached, 18).lines;

        assert_eq!(live, finalized);
        assert_eq!(streamed.transcript_offsets, cached.transcript_offsets);
        assert_eq!(streamed.transcript_offsets, [2, 4]);
        assert_eq!(
            trimmed(&live),
            [
                "  Checked the requ",
                "  est carefully.",
                "",
                "──────────────────",
                "",
                "• Final answer",
                ""
            ]
        );
    }

    #[test]
    fn labels_user_cancellation_clearly() {
        let mut app = app();
        app.on_runtime(RuntimeEvent::Error {
            message: "cancelled".into(),
        });
        assert_eq!(
            app.transcript[0],
            ("error".into(), "Cancelled by user".into())
        );
    }

    #[test]
    fn renders_small_terminal() {
        let mut app = app();
        app.transcript.push(("you".into(), "hello".into()));
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let content = terminal.backend().to_string();
        assert!(content.contains("hello"));
        assert!(!content.contains("conversation"));
    }

    #[test]
    fn mouse_selection_clips_one_line_and_excludes_ui_cells() {
        let mut app = app();
        app.push_transcript("phi", "abcdef");
        let mut terminal = Terminal::new(TestBackend::new(20, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let row = copy_row(&app, "abcdef");

        assert_eq!(drag_selection(&mut app, (row, 3), (row, 5)), "bcd");
        assert_eq!(drag_selection(&mut app, (row, 0), (row, 9)), "abcdef");

        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let viewport = app.selection_viewport.unwrap();
        let y = viewport.screen_row + (row - viewport.first_row) as u16;
        let buffer = terminal.backend().buffer();
        assert!(
            !buffer
                .cell((0, y))
                .unwrap()
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert!(
            buffer
                .cell((2, y))
                .unwrap()
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert!(
            !buffer
                .cell((8, y))
                .unwrap()
                .modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn selection_joins_soft_wraps_without_newlines() {
        let mut app = app();
        app.push_transcript("phi", "abcdefghij");
        let mut terminal = Terminal::new(TestBackend::new(10, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let first = copy_row(&app, "abcdefgh");
        let second = copy_row(&app, "ij");

        assert_eq!(
            drag_selection(&mut app, (first, 2), (second, 3)),
            "abcdefghij"
        );
    }

    #[test]
    fn selection_preserves_hard_breaks_blank_lines_and_block_boundaries() {
        let mut transcript = app();
        transcript.push_transcript("phi", "alpha\n\nbeta");
        transcript.push_transcript("phi", "gamma");
        let mut terminal = Terminal::new(TestBackend::new(24, 14)).unwrap();
        terminal.draw(|frame| draw(frame, &mut transcript)).unwrap();
        let alpha = copy_row(&transcript, "alpha");
        let gamma = copy_row(&transcript, "gamma");

        assert_eq!(
            drag_selection(&mut transcript, (alpha, 2), (gamma, 6)),
            "alpha\n\nbeta\ngamma"
        );

        let mut across_turn = app();
        across_turn.push_transcript("phi", "first message");
        across_turn.push_transcript("turn_end", "Worked for 1s");
        across_turn.push_transcript("response_start", "");
        across_turn.push_transcript("you", "second message");
        let mut terminal = Terminal::new(TestBackend::new(30, 18)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut across_turn))
            .unwrap();
        let first = copy_row(&across_turn, "first message");
        let second = copy_row(&across_turn, "second message");
        assert_eq!(
            drag_selection(&mut across_turn, (first, 2), (second, 15)),
            "first message\nsecond message"
        );
    }

    #[test]
    fn fenced_code_selection_preserves_code_lines_without_fences() {
        let mut app = app();
        app.push_transcript(
            "phi",
            "Before\n\n```text\nfirst code line\nsecond code line\n```\n\nAfter",
        );
        let mut terminal = Terminal::new(TestBackend::new(30, 14)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let first = copy_row(&app, "first code line");
        let second = copy_row(&app, "second code line");

        assert_eq!(
            drag_selection(&mut app, (first, 2), (second, 17)),
            "first code line\nsecond code line"
        );
    }

    #[test]
    fn fenced_code_copy_uses_source_blank_lines_instead_of_renderer_padding() {
        for (content, expected) in [
            ("before\n```text\ncode\n```\nafter", "before\ncode\nafter"),
            (
                "before\n\n```text\ncode\n```\n\nafter",
                "before\n\ncode\n\nafter",
            ),
        ] {
            let mut app = app();
            app.push_transcript("phi", content);
            let mut terminal = Terminal::new(TestBackend::new(30, 14)).unwrap();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let before = copy_row(&app, "before");
            let after = copy_row(&app, "after");

            assert_eq!(
                drag_selection(&mut app, (before, 2), (after, 6)),
                expected,
                "copying {content:?}"
            );
        }
    }

    #[test]
    fn commonmark_code_blocks_copy_content_and_source_spacing() {
        let cases = [
            (
                "before\n\n~~~text\ntilde code\n~~~\n\nafter",
                "before\n\ntilde code\n\nafter",
            ),
            (
                "before\n\n````text\n```\ncode\n````\n\nafter",
                "before\n\n```\ncode\n\nafter",
            ),
            (
                "before\n\n    indented code\n    second line\n\nafter",
                "before\n\nindented code\nsecond line\n\nafter",
            ),
        ];
        for (content, expected) in cases {
            let mut app = app();
            app.push_transcript("phi", content);
            let mut terminal = Terminal::new(TestBackend::new(40, 16)).unwrap();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let before = copy_row(&app, "before");
            let after = copy_row(&app, "after");

            assert_eq!(
                drag_selection(&mut app, (before, 2), (after, 6)),
                expected,
                "copying {content:?}"
            );
        }
    }

    #[test]
    fn terminal_blank_code_rows_preserve_their_hard_break() {
        let cases = [
            ("```text\nalpha\n\n```", "alpha\n\n"),
            ("~~~text\nalpha\n\n~~~", "alpha\n\n"),
            ("````text\nalpha\n```\n\n````", "alpha\n```\n\n"),
            ("    alpha\n    ", "alpha\n\n"),
        ];
        for (content, expected) in cases {
            let mut app = app();
            app.push_transcript("phi", content);
            let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let alpha = copy_row(&app, "alpha");
            let blank = (alpha + 1..transcript_copy_line_count(&app))
                .find(|row| {
                    transcript_copy_line(&app, *row).and_then(|line| line.text.as_deref())
                        == Some("")
                })
                .unwrap_or_else(|| panic!("missing trailing blank code row for {content:?}"));

            assert_eq!(
                drag_selection(&mut app, (alpha, 2), (blank, 2)),
                expected,
                "copying {content:?}"
            );
        }
    }

    #[test]
    fn ordinary_terminal_content_has_no_copy_break() {
        for content in ["alpha", "```text\nalpha\n```"] {
            let mut lines = Vec::new();
            let copy_lines = push_message(&mut lines, "phi", content, 30);
            let last = copy_lines
                .iter()
                .rev()
                .find(|line| line.text.is_some())
                .expect("content copy row");

            assert_eq!(last.text.as_deref(), Some("alpha"), "mapping {content:?}");
            assert_eq!(last.break_after, CopyBreak::None, "mapping {content:?}");
        }
    }

    #[test]
    fn selecting_a_trailing_blank_source_line_preserves_its_newline() {
        let mut app = app();
        app.push_transcript("phi", "alpha\n\n");
        let mut terminal = Terminal::new(TestBackend::new(20, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let alpha = copy_row(&app, "alpha");
        let blank = copy_row(&app, "");

        assert_eq!(
            drag_selection(&mut app, (alpha, 2), (blank, 2)),
            "alpha\n\n"
        );
    }

    #[test]
    fn selection_uses_graphemes_and_double_width_terminal_cells() {
        let mut app = app();
        app.push_transcript("phi", "a界🙂e\u{301}z");
        let mut terminal = Terminal::new(TestBackend::new(20, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let row = copy_row(&app, "a界🙂e\u{301}z");

        assert_eq!(drag_selection(&mut app, (row, 4), (row, 7)), "界🙂e\u{301}");
    }

    #[test]
    fn adjacent_cell_drag_selects_one_ascii_or_wide_grapheme() {
        let mut ascii = app();
        ascii.push_transcript("phi", "abc");
        let mut terminal = Terminal::new(TestBackend::new(20, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut ascii)).unwrap();
        let row = copy_row(&ascii, "abc");
        assert_eq!(drag_selection(&mut ascii, (row, 4), (row, 4)), "c");

        let mut wide = app();
        wide.push_transcript("phi", "a👩‍💻b");
        terminal.draw(|frame| draw(frame, &mut wide)).unwrap();
        let row = copy_row(&wide, "a👩‍💻b");
        assert_eq!(drag_selection(&mut wide, (row, 4), (row, 4)), "👩‍💻");
    }

    #[test]
    fn wrapping_preserves_extended_grapheme_clusters_at_narrow_widths() {
        for (text, width, expected) in [
            ("👩‍💻x", 1, vec!["👩‍💻", "x"]),
            ("🇺🇸x", 1, vec!["🇺🇸", "x"]),
            ("e\u{301}x", 1, vec!["e\u{301}", "x"]),
        ] {
            assert_eq!(wrap_line(text, width), expected, "wrapping {text:?}");
            let styled = wrap_styled_line(&Line::styled(text, Style::default()), width)
                .into_iter()
                .map(|line| line.to_string())
                .collect::<Vec<_>>();
            assert_eq!(styled, expected, "styled wrapping {text:?}");
        }
    }

    #[test]
    fn wheel_scrolling_keeps_selection_coordinates_in_the_visible_viewport() {
        let mut app = app();
        app.push_transcript(
            "phi",
            (0..30)
                .map(|index| format!("line{index:02}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let mut terminal = Terminal::new(TestBackend::new(16, 8)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let bottom_scroll = app.scroll;
        assert_eq!(app.on_mouse(mouse(MouseEventKind::ScrollUp, 0, 0)), None);
        assert_eq!(app.scroll, bottom_scroll - 3);
        assert!(!app.follow);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();

        let viewport = app.selection_viewport.unwrap();
        let row = (viewport.first_row..viewport.first_row + viewport.rows)
            .find(|row| {
                transcript_copy_line(&app, *row)
                    .expect("visible copy line")
                    .text
                    .as_ref()
                    .is_some_and(|text| !text.is_empty())
            })
            .expect("visible transcript content");
        let copy_line = transcript_copy_line(&app, row).unwrap();
        let line = copy_line.text.as_deref().unwrap().to_owned();
        let column = copy_line.column;
        let end = column + UnicodeWidthStr::width(line.as_str()) - 1;
        assert_eq!(drag_selection(&mut app, (row, column), (row, end)), line);
    }

    #[test]
    fn dragging_past_viewport_edge_auto_scrolls_across_blocks() {
        let mut app = app();
        for index in 0..40 {
            app.push_transcript("phi", format!("block{index:02}"));
        }
        app.follow = false;
        app.scroll = 0;
        let mut terminal = Terminal::new(TestBackend::new(20, 8)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let first = copy_row(&app, "block00");
        let (column, row) = screen_point(&app, first, 2);
        assert_eq!(
            app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), column, row,)),
            None
        );

        let viewport = app.selection_viewport.unwrap();
        assert_eq!(
            app.on_mouse(mouse(
                MouseEventKind::Drag(MouseButton::Left),
                viewport.area.x + 10,
                viewport.screen_row + viewport.rows as u16,
            )),
            None
        );
        for _ in 0..100 {
            app.on_tick();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            if app
                .selection
                .is_some_and(|selection| selection.edge_scroll.is_none())
            {
                break;
            }
        }

        assert!(app.scroll > 0);
        assert!(
            app.selection
                .is_some_and(|selection| selection.edge_scroll.is_none())
        );
        let viewport = app.selection_viewport.unwrap();
        let selection = app
            .on_mouse(mouse(
                MouseEventKind::Up(MouseButton::Left),
                viewport.area.x + 10,
                viewport.screen_row + viewport.rows as u16 - 1,
            ))
            .expect("auto-scrolled selection");
        assert!(selection.text.starts_with("block00"), "{}", selection.text);
        assert!(selection.text.contains("block05"), "{}", selection.text);
        assert!(selection.text.lines().count() > 5, "{}", selection.text);
    }

    #[test]
    fn dragging_at_top_edge_auto_scrolls_up_across_blocks() {
        let mut app = app();
        for index in 0..40 {
            app.push_transcript("phi", format!("block{index:02}"));
        }
        let mut terminal = Terminal::new(TestBackend::new(20, 8)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let initial_scroll = app.scroll;
        let last = copy_row(&app, "block39");
        let (column, row) = screen_point(&app, last, 8);
        assert_eq!(
            app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), column, row)),
            None
        );

        let viewport = app.selection_viewport.unwrap();
        assert_eq!(
            app.on_mouse(mouse(
                MouseEventKind::Drag(MouseButton::Left),
                viewport.area.x + 2,
                viewport.screen_row,
            )),
            None
        );
        for _ in 0..100 {
            app.on_tick();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            if app
                .selection
                .is_some_and(|selection| selection.edge_scroll.is_none())
            {
                break;
            }
        }

        assert!(app.scroll < initial_scroll);
        assert!(
            app.selection
                .is_some_and(|selection| selection.edge_scroll.is_none())
        );
        let viewport = app.selection_viewport.unwrap();
        let selection = app
            .on_mouse(mouse(
                MouseEventKind::Up(MouseButton::Left),
                viewport.area.x + 2,
                viewport.screen_row,
            ))
            .expect("upward auto-scrolled selection");
        assert!(selection.text.ends_with("block39"), "{}", selection.text);
        assert!(selection.text.contains("block34"), "{}", selection.text);
        assert!(selection.text.lines().count() > 5, "{}", selection.text);
    }

    #[test]
    fn edge_auto_scroll_stops_when_the_pointer_leaves_or_releases() {
        let mut app = app();
        for index in 0..30 {
            app.push_transcript("phi", format!("block{index:02}"));
        }
        app.follow = false;
        app.scroll = 0;
        let mut terminal = Terminal::new(TestBackend::new(20, 8)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let first = copy_row(&app, "block00");
        let (column, row) = screen_point(&app, first, 2);
        app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), column, row));
        let viewport = app.selection_viewport.unwrap();
        app.on_mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            viewport.area.x + 8,
            viewport.screen_row + viewport.rows as u16,
        ));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();

        let viewport = app.selection_viewport.unwrap();
        app.on_mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            viewport.area.x + 8,
            viewport.screen_row + 1,
        ));
        let after_leave = app.scroll;
        app.on_tick();
        assert_eq!(app.scroll, after_leave);

        let viewport = app.selection_viewport.unwrap();
        app.on_mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            viewport.area.x + 8,
            viewport.screen_row + viewport.rows as u16,
        ));
        let viewport = app.selection_viewport.unwrap();
        app.on_mouse(mouse(
            MouseEventKind::Up(MouseButton::Left),
            viewport.area.x + 8,
            viewport.screen_row + viewport.rows as u16 - 1,
        ));
        let after_release = app.scroll;
        app.on_tick();
        assert_eq!(app.scroll, after_release);
    }

    #[test]
    fn reset_and_resumed_history_clear_transcript_selection() {
        let mut app = app();
        app.push_transcript("phi", "old transcript");
        let mut terminal = Terminal::new(TestBackend::new(24, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let row = copy_row(&app, "old transcript");
        let (column, screen_row) = screen_point(&app, row, 2);
        app.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            column,
            screen_row,
        ));
        app.on_mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            column + 1,
            screen_row,
        ));
        assert!(app.selection.is_some());

        app.reset_chat_state();
        assert!(app.selection.is_none());

        app.push_transcript("phi", "temporary transcript");
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let row = copy_row(&app, "temporary transcript");
        let (column, screen_row) = screen_point(&app, row, 2);
        app.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            column,
            screen_row,
        ));
        app.on_mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            column + 1,
            screen_row,
        ));
        app.history_hydrated = false;
        app.restore_history(vec![serde_json::json!({
            "kind": "message",
            "role": "assistant",
            "content": "resumed transcript"
        })]);
        assert!(app.selection.is_none());
    }

    #[test]
    fn mid_drag_line_count_change_clears_selection_during_cache_sync() {
        let mut app = app();
        app.push_transcript("phi", "one line");
        let mut terminal = Terminal::new(TestBackend::new(24, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let row = copy_row(&app, "one line");
        let (column, screen_row) = screen_point(&app, row, 2);
        app.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            column,
            screen_row,
        ));
        app.on_mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            column + 1,
            screen_row,
        ));
        assert!(app.selection.is_some_and(|selection| selection.dragging));

        app.transcript[0].1 = "one line\n\nsecond line".into();
        app.transcript_cache[0] = None;
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();

        assert!(app.selection.is_none());
        assert!(transcript_copy_line_count(&app) > 1);
    }

    #[test]
    fn resizing_rebuilds_selection_coordinates_for_the_new_wrap_width() {
        let mut app = app();
        app.push_transcript("phi", "abcdefghijklmno");
        let mut terminal = Terminal::new(TestBackend::new(20, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let row = copy_row(&app, "abcdefghijklmno");
        let _ = drag_selection(&mut app, (row, 2), (row, 4));

        drop(terminal);
        let mut terminal = Terminal::new(TestBackend::new(12, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(app.selection.is_none());
        assert_eq!(app.selection_viewport.unwrap().width, 12);
        let first = copy_row(&app, "abcdefghij");
        let second = copy_row(&app, "klmno");
        assert_eq!(
            drag_selection(&mut app, (first, 2), (second, 6)),
            "abcdefghijklmno"
        );
    }

    #[test]
    fn mouse_drag_lifecycle_ignores_unstarted_and_non_left_drags() {
        let mut app = app();
        app.push_transcript("phi", "copy me");
        let mut terminal = Terminal::new(TestBackend::new(20, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let row = copy_row(&app, "copy me");
        let (column, screen_row) = screen_point(&app, row, 2);

        assert_eq!(
            app.on_mouse(mouse(
                MouseEventKind::Drag(MouseButton::Left),
                column,
                screen_row,
            )),
            None
        );
        assert_eq!(
            app.on_mouse(mouse(
                MouseEventKind::Down(MouseButton::Right),
                column,
                screen_row,
            )),
            None
        );
        assert!(app.selection.is_none());
        assert_eq!(
            app.on_mouse(mouse(
                MouseEventKind::Down(MouseButton::Left),
                column,
                screen_row,
            )),
            None
        );
        assert_eq!(
            app.on_mouse(mouse(
                MouseEventKind::Up(MouseButton::Left),
                column,
                screen_row,
            )),
            None
        );
        assert!(app.selection.is_none());
        assert_eq!(drag_selection(&mut app, (row, 8), (row, 2)), "copy me");
    }

    #[test]
    fn clipboard_copy_emits_osc_52_plain_text() {
        let mut output = Vec::new();
        write_terminal_clipboard(&mut output, "first\nsecond").unwrap();
        assert_eq!(output, b"\x1b]52;c;Zmlyc3QKc2Vjb25k\x07");
    }

    #[test]
    fn clipboard_payload_limit_is_enforced_at_the_byte_boundary() {
        let mut output = Vec::new();
        write_terminal_clipboard(&mut output, &"a".repeat(MAX_CLIPBOARD_TEXT_BYTES)).unwrap();
        assert!(output.len() > MAX_CLIPBOARD_TEXT_BYTES);

        let error =
            write_terminal_clipboard(&mut Vec::new(), &"a".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1))
                .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn oversized_selection_truncates_on_a_grapheme_boundary() {
        let mut app = app();
        app.push_transcript(
            "phi",
            format!("{}🙂z", "a".repeat(MAX_CLIPBOARD_TEXT_BYTES - 1)),
        );
        let _ = transcript_text(&mut app, 80);
        let line_count = transcript_copy_line_count(&app);
        let first = (0..line_count)
            .find(|row| transcript_copy_line(&app, *row).is_some_and(|line| line.text.is_some()))
            .unwrap();
        let last = (0..line_count)
            .rev()
            .find(|row| transcript_copy_line(&app, *row).is_some_and(|line| line.text.is_some()))
            .unwrap();
        app.selection = Some(TranscriptSelection {
            anchor: SelectionPoint {
                row: first,
                column: transcript_copy_line(&app, first).unwrap().column,
            },
            head: SelectionPoint {
                row: last,
                column: usize::MAX,
            },
            width: 80,
            dragging: false,
            drag_occurred: true,
            edge_scroll: None,
            mouse_column: 0,
            mouse_row: 0,
        });

        let selection = app.selected_text().unwrap();
        assert!(selection.truncated);
        assert_eq!(selection.text.len(), MAX_CLIPBOARD_TEXT_BYTES - 1);
        assert!(selection.text.chars().all(|character| character == 'a'));
    }

    #[test]
    fn clipboard_write_failure_is_non_fatal_and_visible() {
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut app = app();
        app.selection = Some(TranscriptSelection {
            anchor: SelectionPoint { row: 0, column: 0 },
            head: SelectionPoint { row: 0, column: 4 },
            width: 20,
            dragging: false,
            drag_occurred: true,
            edge_scroll: None,
            mouse_column: 4,
            mouse_row: 0,
        });
        copy_selection_to_terminal(
            &mut app,
            &mut FailingWriter,
            &ClipboardSelection {
                text: "copy".into(),
                truncated: false,
            },
        );
        assert_eq!(app.status, "copy failed; check terminal OSC 52 support");
        assert!(app.selection.is_some());

        copy_selection_to_terminal(
            &mut app,
            &mut Vec::new(),
            &ClipboardSelection {
                text: "copy".into(),
                truncated: true,
            },
        );
        assert_eq!(app.status, "copied up to 64 KiB; selection was larger");
        assert!(app.selection.is_none());
    }

    #[test]
    fn selected_redraw_does_not_rebuild_large_history() {
        let mut app = app();
        app.push_transcript(
            "phi",
            (0..4_000)
                .map(|index| format!("history{index:04}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let mut terminal = Terminal::new(TestBackend::new(24, 8)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let rendered = app.transcript_render_count;
        let viewport = app.selection_viewport.unwrap();
        let row = (viewport.first_row..viewport.first_row + viewport.rows)
            .find(|row| {
                transcript_copy_line(&app, *row)
                    .and_then(|line| line.text.as_deref())
                    .is_some_and(|text| !text.is_empty())
            })
            .unwrap();
        let copy_line = transcript_copy_line(&app, row).unwrap();
        let column = copy_line.column;
        let expected = copy_line
            .text
            .as_deref()
            .unwrap()
            .graphemes(true)
            .next()
            .unwrap()
            .to_owned();
        assert_eq!(
            drag_selection(&mut app, (row, column), (row, column)),
            expected
        );

        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.transcript_render_count, rendered);
    }

    #[test]
    fn renders_one_row_terminal_without_hiding_status() {
        let mut app = app();
        app.push_transcript("phi", "hello");
        let mut terminal = Terminal::new(TestBackend::new(40, 1)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(terminal.backend().to_string().contains("test/model"));
    }

    #[test]
    fn short_history_is_anchored_above_input() {
        let mut app = app();
        app.transcript.push(("phi".into(), "hello".into()));
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer.cell((2, 4)).unwrap().symbol(), "h");
        assert_eq!(buffer.cell((0, 5)).unwrap().symbol(), " ");
        assert_eq!(buffer.cell((0, 6)).unwrap().bg, Color::Rgb(30, 30, 34));
    }

    #[test]
    fn composer_grows_upward_for_soft_wrapped_input() {
        let mut app = app();
        app.composer.set("alpha beta gamma delta".into());
        let mut terminal = Terminal::new(TestBackend::new(20, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();

        let buffer = terminal.backend().buffer();
        assert_eq!(buffer.cell((0, 7)).unwrap().bg, Color::Rgb(30, 30, 34));
        assert_eq!(buffer.cell((2, 8)).unwrap().symbol(), "a");
        assert_eq!(buffer.cell((2, 9)).unwrap().symbol(), "d");
        assert_eq!(terminal.backend().cursor_position(), Position::new(7, 9));
    }

    #[test]
    fn tall_composer_scrolls_internally_to_keep_cursor_visible() {
        let mut app = app();
        app.composer.set("one\ntwo\nthree\nfour\nfive\nsix".into());
        let mut terminal = Terminal::new(TestBackend::new(20, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();

        let buffer = terminal.backend().buffer();
        assert_eq!(buffer.cell((2, 4)).unwrap().symbol(), "t");
        assert_eq!(buffer.cell((2, 5)).unwrap().symbol(), "f");
        assert_eq!(buffer.cell((2, 6)).unwrap().symbol(), "f");
        assert_eq!(buffer.cell((2, 7)).unwrap().symbol(), "s");
        assert_eq!(terminal.backend().cursor_position(), Position::new(5, 7));
    }

    #[test]
    fn composer_scrolls_below_the_viewport_with_the_transcript() {
        let mut app = app();
        app.transcript.push(("phi".into(), "word ".repeat(200)));
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(
            terminal.backend().buffer().cell((0, 6)).unwrap().bg,
            Color::Rgb(30, 30, 34)
        );

        app.scroll_up(3);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();

        let buffer = terminal.backend().buffer();
        assert!((0..9).all(|y| buffer.cell((0, y)).unwrap().bg != Color::Rgb(30, 30, 34)));
        assert!(!app.follow);
    }

    #[test]
    fn status_bar_scrolls_with_the_document() {
        let mut app = app();
        app.push_transcript("phi", "word ".repeat(200));
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(terminal.backend().to_string().contains("test/model"));

        app.scroll_up(3);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(!terminal.backend().to_string().contains("test/model"));
        assert!(!app.follow);

        app.scroll_down(usize::MAX);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(terminal.backend().to_string().contains("test/model"));
        assert!(app.follow);
    }

    #[test]
    fn shows_context_without_cache_or_output_counts() {
        let mut app = app();
        app.on_runtime(RuntimeEvent::ContextUpdated {
            estimated_tokens: 1_500,
            token_budget: 6_000,
            compactions: 0,
            input_tokens: Some(1_500),
            cached_tokens: Some(1_024),
            cache_write_tokens: Some(128),
            output_tokens: Some(50),
        });
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let content = terminal.backend().to_string();
        assert!(content.contains("1.5K/6K tokens"));
        assert!(!content.contains("context"));
        assert!(!content.contains("cache"));
        assert!(!content.contains("output"));
    }

    #[test]
    fn keys_view_documents_interactions_and_exposes_detailed_tokens() {
        let mut app = app();
        app.on_runtime(RuntimeEvent::ContextUpdated {
            estimated_tokens: 1_500,
            token_budget: 6_000,
            compactions: 0,
            input_tokens: Some(1_234),
            cached_tokens: Some(1_024),
            cache_write_tokens: Some(128),
            output_tokens: Some(50),
        });
        app.composer.text = "/keys".into();

        app.submit();

        assert!(app.command_task.is_none());
        let (role, content) = app.transcript.last().unwrap();
        assert_eq!(role, "note");
        for expected in [
            "Send / steer",
            "History",
            "Scroll",
            "Copy transcript",
            "OSC 52",
            "terminal must allow clipboard writes",
            "Queue next turn",
            "Cancel",
            "Picker",
            "Context: 1500 / 6000",
            "Input: 1234",
            "Cached input: 1024",
            "Cache write: 128",
            "Output: 50",
        ] {
            assert!(
                content.contains(expected),
                "missing {expected:?}: {content}"
            );
        }
    }

    #[test]
    fn keys_command_rejects_arguments_locally() {
        let mut app = app();
        app.composer.text = "/keys now".into();
        app.submit();
        assert_eq!(
            app.transcript.last().unwrap(),
            &("error".into(), "usage: /keys".into())
        );
    }

    #[test]
    fn shows_model_directed_compaction_and_keeps_a_completion_marker() {
        let mut app = app();
        app.turn_started = Some(Instant::now());
        app.current_model = "answer".into();
        app.on_runtime(RuntimeEvent::ContextUpdated {
            estimated_tokens: 1_500,
            token_budget: 2_000,
            compactions: 0,
            input_tokens: None,
            cached_tokens: None,
            cache_write_tokens: None,
            output_tokens: None,
        });
        app.on_runtime(RuntimeEvent::ActivityChanged {
            activity: "selective_compacting".into(),
        });
        assert_eq!(app.status, "compacting");
        assert_eq!(
            app.transcript.last().unwrap(),
            &("phi".into(), "answer".into())
        );
        assert!(app.current_model.is_empty());
        assert!(
            transcript_text(&mut app, 80)
                .lines
                .iter()
                .any(|line| line.to_string().contains("Compacting for"))
        );

        app.on_runtime(RuntimeEvent::ContextUpdated {
            estimated_tokens: 200,
            token_budget: 2_000,
            compactions: 1,
            input_tokens: None,
            cached_tokens: None,
            cache_write_tokens: None,
            output_tokens: None,
        });
        assert_eq!(app.transcript.last().unwrap().0, "compaction_end");
        assert!(
            app.transcript
                .last()
                .unwrap()
                .1
                .contains("context 1500 → 200 tokens")
        );

        app.on_runtime(RuntimeEvent::Finished {
            content: "answer".into(),
        });
        assert_eq!(
            app.transcript
                .iter()
                .filter(|(role, content)| role == "phi" && content == "answer")
                .count(),
            1
        );
        assert_eq!(app.transcript[0], ("phi".into(), "answer".into()));
        assert_eq!(app.transcript[1].0, "compaction_end");
        assert_eq!(app.transcript[2].0, "turn_end");
    }

    #[test]
    fn retry_activity_is_visible_until_work_resumes() {
        let mut app = app();
        app.turn_started = Some(Instant::now());
        app.push_transcript("actions", "Completed 1 action · 4ms");
        app.on_runtime(RuntimeEvent::ActivityChanged {
            activity: "reconnecting 1/4 in 200ms".into(),
        });
        assert_eq!(app.status, "reconnecting 1/4 in 200ms");
        assert!(
            transcript_text(&mut app, 40)
                .to_string()
                .contains("Working for")
        );
        app.on_runtime(RuntimeEvent::ActivityChanged {
            activity: "working".into(),
        });
        assert_eq!(app.status, "working");
    }

    #[test]
    fn preserves_model_line_breaks() {
        let mut app = app();
        app.current_model = "Question?\n\nAnswer.".into();
        let text = transcript_text(&mut app, 20);
        assert_eq!(text.lines.len(), 4);
        assert_eq!(text.lines[0].to_string().trim(), "• Question?");
        assert_eq!(text.lines[1].to_string().trim(), "");
        assert_eq!(text.lines[2].to_string().trim(), "Answer.");
    }

    #[test]
    fn live_model_only_rerenders_when_content_or_width_changes() {
        let mut app = app();
        app.on_runtime(RuntimeEvent::ModelDelta {
            content: "partial".into(),
        });
        transcript_text(&mut app, 80);
        let render_count = app.current_model_render_count;

        transcript_text(&mut app, 80);
        assert_eq!(app.current_model_render_count, render_count);

        app.on_runtime(RuntimeEvent::ModelDelta {
            content: " response".into(),
        });
        transcript_text(&mut app, 80);
        assert_eq!(app.current_model_render_count, render_count + 1);

        transcript_text(&mut app, 40);
        assert_eq!(app.current_model_render_count, render_count + 2);
    }

    #[test]
    fn user_background_spans_the_full_block() {
        let mut app = app();
        app.transcript.push(("you".into(), "hello".into()));
        let text = transcript_text(&mut app, 20);
        assert_eq!(text.lines.len(), 4);
        assert!(
            text.lines[..3]
                .iter()
                .all(|line| { UnicodeWidthStr::width(line.to_string().as_str()) == 20 })
        );
        assert!(
            text.lines[..3]
                .iter()
                .all(|line| line.style.bg == Some(Color::Rgb(38, 40, 45)))
        );
        assert!(text.lines[0].to_string().trim().is_empty());
        assert!(text.lines[1].to_string().starts_with("‣ hello"));
        assert!(text.lines[2].to_string().trim().is_empty());
        assert_eq!(text.lines[3].style.bg, None);
    }

    #[test]
    fn renders_markdown_styles_and_highlighted_code() {
        let mut lines = Vec::new();
        push_message(
            &mut lines,
            "phi",
            "plain **bold** *italic* ~~gone~~ `inline` [link](https://example.com)\n\n```rust\nfn main() {}\n```",
            80,
        );
        let spans = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .collect::<Vec<_>>();
        assert!(spans.iter().any(|span| {
            span.content == "bold"
                && span.style.add_modifier.contains(Modifier::BOLD)
                && span.style.fg == Some(Color::Rgb(235, 235, 230))
        }));
        assert!(spans.iter().any(|span| {
            span.content == "plain " && span.style.fg == Some(Color::Rgb(190, 190, 185))
        }));
        assert!(spans.iter().any(|span| {
            span.content == "italic" && span.style.add_modifier.contains(Modifier::ITALIC)
        }));
        assert!(spans.iter().any(|span| {
            span.content == "gone" && span.style.add_modifier.contains(Modifier::CROSSED_OUT)
        }));
        assert!(spans.iter().any(|span| {
            span.content.contains("https://example.com")
                && span.style.add_modifier.contains(Modifier::UNDERLINED)
        }));
        assert!(spans.iter().any(|span| {
            span.content == "inline" && span.style.bg == Some(Color::Rgb(27, 28, 31))
        }));
        assert!(!lines.iter().any(|line| line.to_string().contains("```")));
        let code = lines
            .iter()
            .find(|line| line.to_string().contains("fn main"))
            .unwrap();
        assert_eq!(code.style.bg, None);
        assert!(code.spans.iter().all(|span| span.style.bg.is_none()));
        assert!(code.spans.iter().any(|span| {
            !span.content.trim().is_empty() && span.style.fg != Some(Color::Rgb(190, 190, 185))
        }));
        let code_index = lines
            .iter()
            .position(|line| line.to_string().contains("fn main"))
            .unwrap();
        assert_eq!(lines[code_index - 1].style.bg, None);
        assert_eq!(code_index, lines.len() - 1);
    }

    #[test]
    fn fenced_code_uses_one_separator_only_when_adjacent_to_markdown_content() {
        let cases = [
            ("```text\none\n```", vec!["• one"]),
            ("before\n\n```text\none\n```", vec!["• before", "", "  one"]),
            ("```text\none\n```\n\nafter", vec!["• one", "", "  after"]),
            (
                "before\n\n```text\none\n```\n\nafter",
                vec!["• before", "", "  one", "", "  after"],
            ),
            (
                "```text\none\n```\n\n```text\ntwo\n```",
                vec!["• one", "", "  two"],
            ),
        ];

        for (content, expected) in cases {
            let mut lines = Vec::new();
            push_message(&mut lines, "phi", content, 30);
            assert_eq!(trimmed(&lines), expected, "rendering {content:?}");
        }
    }

    #[test]
    fn fenced_code_does_not_stack_with_transcript_block_separators() {
        let adjacent_blocks = [
            ("tool", "before", "tool", "after"),
            ("tool", "before", "reasoning_summary", "after"),
            ("reasoning_summary", "before", "turn_end", "after"),
            ("turn_end", "before", "tool", "after"),
        ];
        for role in ["you", "phi", "phi", "reasoning_summary"] {
            for (before_role, before, after_role, after) in adjacent_blocks {
                let mut app = app();
                app.push_transcript(before_role, before);
                app.push_transcript(role, "```text\ncode\n```");
                app.push_transcript(after_role, after);
                let lines = transcript_text(&mut app, 30).lines;
                let rendered = trimmed(&lines);
                let code = rendered
                    .iter()
                    .position(|line| line.contains("code"))
                    .unwrap();

                assert!(rendered[code - 1].is_empty(), "before {role} code");
                assert!(rendered[code + 1].is_empty(), "after {role} code");
                if role == "you" {
                    assert!(is_user_background(&lines[code - 1]));
                    assert_eq!(lines[code - 2].style.bg, None);
                    assert!(is_user_background(&lines[code + 1]));
                    assert_eq!(lines[code + 2].style.bg, None);
                } else {
                    assert!(
                        !rendered[code - 2].is_empty(),
                        "duplicate separator before {role} code"
                    );
                    assert!(
                        !rendered[code + 2].is_empty(),
                        "duplicate separator after {role} code"
                    );
                }
            }
        }
    }

    #[test]
    fn non_user_fenced_code_at_markdown_content_edges_has_no_outer_padding() {
        for role in ["phi", "phi", "reasoning_summary"] {
            let mut lines = Vec::new();
            push_message(&mut lines, role, "```text\ncode\n```\n\nafter", 30);
            let rendered = trimmed(&lines);
            let code = rendered
                .iter()
                .position(|line| line.contains("code"))
                .unwrap();
            assert_eq!(rendered[code + 1], "", "code -> prose for {role}");
            assert!(!rendered[code + 2].is_empty(), "prose after {role} code");

            lines.clear();
            push_message(&mut lines, role, "before\n\n```text\ncode\n```", 30);
            let rendered = trimmed(&lines);
            let code = rendered
                .iter()
                .position(|line| line.contains("code"))
                .unwrap();
            assert_eq!(rendered[code - 1], "", "prose -> code for {role}");
            assert_eq!(code, rendered.len() - 1, "trailing padding for {role}");
        }
    }

    #[test]
    fn fenced_code_preserves_content_blank_lines_and_narrow_wrapping() {
        let mut lines = Vec::new();
        push_message(&mut lines, "phi", "```text\n\nalpha\n\n```", 30);
        assert_eq!(trimmed(&lines), ["", "• alpha", ""]);

        lines.clear();
        push_message(&mut lines, "phi", "```text\nabcdefghij\n```", 8);
        assert_eq!(trimmed(&lines), ["• abcdef", "  ghij"]);

        lines.clear();
        push_message(&mut lines, "phi", "```\n```", 8);
        assert_eq!(trimmed(&lines), ["•"]);
    }

    #[test]
    fn streamed_fenced_code_spacing_is_stable_when_cached() {
        let mut app = app();
        app.push_transcript("reasoning_summary", "because");
        app.current_model = "before\n\n```text\nanswer\n```".into();
        app.current_model_changed();
        let streaming = trimmed(&transcript_text(&mut app, 20).lines);

        app.current_model.clear();
        app.current_model_changed();
        app.push_transcript("phi", "before\n\n```text\nanswer\n```");
        let cached = trimmed(&transcript_text(&mut app, 20).lines);

        assert_eq!(streaming, cached);
        assert_eq!(cached, ["  because", "", "• before", "", "  answer", ""]);
    }

    #[test]
    fn renders_reasoning_summary_markdown_with_italic_base_style() {
        let mut lines = Vec::new();
        push_message(
            &mut lines,
            "reasoning_summary",
            "plain **bold** *italic* ***both*** `inline` [link](https://example.com)\n\n- list item\n\n```rust\nfn main() {}\n```",
            80,
        );

        let rendered = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(lines[0].to_string().starts_with("  plain "));
        assert!(!rendered.contains("Provider reasoning summary"));
        assert!(!rendered.contains("**"));
        assert!(!rendered.contains("*italic*"));
        assert!(!rendered.contains("`inline`"));
        assert!(!rendered.contains("[link]"));
        assert!(!rendered.contains("```"));
        assert!(rendered.contains("list item"));
        assert!(rendered.contains("fn main"));

        let spans = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .collect::<Vec<_>>();
        let plain = spans.iter().find(|span| span.content == "plain ").unwrap();
        assert_eq!(plain.style.fg, Some(Color::Gray));
        assert!(plain.style.add_modifier.contains(Modifier::ITALIC));

        for content in ["bold", "both"] {
            let span = spans.iter().find(|span| span.content == content).unwrap();
            assert!(span.style.add_modifier.contains(Modifier::BOLD));
            assert!(span.style.add_modifier.contains(Modifier::ITALIC));
            assert_eq!(span.style.fg, Some(Color::Gray));
        }
        let italic = spans.iter().find(|span| span.content == "italic").unwrap();
        assert!(italic.style.add_modifier.contains(Modifier::ITALIC));
        let inline = spans.iter().find(|span| span.content == "inline").unwrap();
        assert!(inline.style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(inline.style.bg, Some(Color::Rgb(27, 28, 31)));
        let link = spans
            .iter()
            .find(|span| span.content.contains("https://example.com"))
            .unwrap();
        assert!(link.style.add_modifier.contains(Modifier::ITALIC));
        assert!(link.style.add_modifier.contains(Modifier::UNDERLINED));
        let code = lines
            .iter()
            .find(|line| line.to_string().contains("fn main"))
            .unwrap();
        assert!(
            code.spans
                .iter()
                .filter(|span| !span.content.trim().is_empty())
                .all(|span| span.style.add_modifier.contains(Modifier::ITALIC))
        );
    }

    #[test]
    fn reasoning_summary_plain_text_is_the_first_rendered_line() {
        let mut lines = Vec::new();
        push_message(
            &mut lines,
            "reasoning_summary",
            "First paragraph\n\nSecond paragraph",
            40,
        );

        assert_eq!(
            trimmed(&lines),
            ["  First paragraph", "", "  Second paragraph"]
        );
        assert!(lines[0].to_string().contains("First paragraph"));
        assert!(
            !lines
                .iter()
                .any(|line| line.to_string().contains("Provider"))
        );
    }

    #[test]
    fn wraps_formatted_reasoning_without_losing_styles() {
        let mut lines = Vec::new();
        push_message(
            &mut lines,
            "reasoning_summary",
            "**This formatted reasoning is long enough to wrap across several narrow lines.**",
            18,
        );

        assert!(lines.len() > 1);
        assert!(
            lines
                .iter()
                .all(|line| UnicodeWidthStr::width(line.to_string().as_str()) == 18)
        );
        assert!(
            lines
                .iter()
                .flat_map(|line| line.spans.iter())
                .filter(|span| !span.content.trim().is_empty())
                .all(|span| {
                    span.style.add_modifier.contains(Modifier::BOLD)
                        && span.style.add_modifier.contains(Modifier::ITALIC)
                })
        );
    }

    #[test]
    fn empty_reasoning_summaries_render_no_orphan_block() {
        for content in ["", " ", " \n\t"] {
            let mut lines = Vec::new();
            push_message(&mut lines, "reasoning_summary", content, 40);
            assert!(lines.is_empty(), "rendering {content:?}");
        }

        let mut with_empty = app();
        with_empty.push_transcript("you", "question");
        with_empty.push_transcript("reasoning_summary", " \n\t");
        with_empty.push_transcript("tool", "tool");
        let mut without_empty = app();
        without_empty.push_transcript("you", "question");
        without_empty.push_transcript("tool", "tool");
        assert_eq!(
            transcript_text(&mut with_empty, 40).lines,
            transcript_text(&mut without_empty, 40).lines
        );
    }

    #[test]
    fn renders_untagged_code_with_normal_text_color_and_background() {
        let mut lines = Vec::new();
        push_message(&mut lines, "phi", "```\nlet value = mystery();\n```", 80);

        let code = lines
            .iter()
            .find(|line| line.to_string().contains("let value"))
            .unwrap();
        assert_eq!(code.style.bg, None);
        assert!(code.spans.iter().all(|span| span.style.bg.is_none()));
        let content = code
            .spans
            .iter()
            .find(|span| span.content.contains("let value"))
            .unwrap();
        assert_eq!(content.style.fg, Some(Color::Rgb(190, 190, 185)));
    }

    #[test]
    fn streaming_does_not_override_manual_scroll() {
        let mut app = app();
        app.follow = false;
        app.on_runtime(RuntimeEvent::ModelDelta {
            content: "partial".into(),
        });
        assert!(!app.follow);
    }

    #[test]
    fn rapid_model_deltas_render_once_per_frame_and_preserve_scroll_input() {
        let mut app = app();
        app.follow = false;
        app.scroll = 12;
        for _ in 0..10_000 {
            app.on_runtime(RuntimeEvent::ModelDelta {
                content: "x".into(),
            });
        }

        assert_eq!(app.current_model_render_count, 0);
        app.scroll_up(3);
        transcript_text(&mut app, 80);

        assert_eq!(app.scroll, 9);
        assert!(!app.follow);
        assert_eq!(app.current_model_render_count, 1);
    }

    #[tokio::test]
    async fn enter_queues_input_for_the_current_turn() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut app = app();
                app.handle = Some(phi_runtime::start(app.options.clone(), "work".into()));
                for character in "next".chars() {
                    app.on_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
                }
                app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                assert!(app.composer.text.is_empty());
                assert_eq!(app.steering_queue, VecDeque::from(["next".into()]));
                assert!(app.handle.is_some());
                app.handle.as_ref().unwrap().cancel();
            })
            .await;
    }

    #[tokio::test]
    async fn tab_queues_input_for_a_later_turn() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut app = app();
                app.handle = Some(phi_runtime::start(app.options.clone(), "work".into()));
                app.composer.set("later".into());

                app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));

                assert!(app.composer.text.is_empty());
                assert_eq!(app.next_turn_queue, VecDeque::from(["later".into()]));
                app.handle.as_ref().unwrap().cancel();
            })
            .await;
    }

    #[test]
    fn renders_both_message_queues_as_single_line_entries() {
        let mut app = app();
        app.steering_queue
            .push_back("change direction and inspect the other implementation".into());
        app.next_turn_queue
            .push_back("write a follow-up summary\nwith details".into());

        let rendered = transcript_text(&mut app, 32).to_string();

        assert!(rendered.contains("• Queued after tool call:"));
        assert!(rendered.contains("• Queued for next turn:"));
        assert!(rendered.contains("  └ change direction"));
        assert!(rendered.contains("  └ write a follow-up"));
        assert!(rendered.matches('…').count() >= 2);
        assert!(!rendered.contains("with details\n"));
    }

    #[tokio::test]
    async fn escape_prioritizes_steering_then_future_queue_then_cancellation() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut app = app();
                app.handle = Some(phi_runtime::start(app.options.clone(), "work".into()));
                app.steering_queue.push_back("steer".into());
                app.next_turn_queue.push_back("later".into());

                app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                assert!(app.steering_queue.is_empty());
                assert_eq!(app.restart_after_cancel, Some(vec!["steer".into()]));
                assert_eq!(app.next_turn_queue, VecDeque::from(["later".into()]));
                assert!(
                    app.transcript
                        .iter()
                        .any(|entry| entry == &("you".into(), "steer".into()))
                );

                app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                assert!(app.next_turn_queue.is_empty());
                assert_eq!(app.restart_after_cancel, Some(vec!["steer".into()]));

                app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                assert_eq!(app.restart_after_cancel, None);
                assert!(
                    !app.transcript
                        .iter()
                        .any(|entry| entry == &("you".into(), "steer".into()))
                );
            })
            .await;
    }

    #[tokio::test]
    async fn escape_displays_preserved_steering_before_cancellation_finishes() {
        let mut app = app();
        app.handle = Some(phi_runtime::start(app.options.clone(), "work".into()));
        app.steering_queue.push_back("steer now".into());

        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        assert_eq!(app.status, "cancelling");
        assert_eq!(app.restart_after_cancel, Some(vec!["steer now".into()]));
        assert_eq!(
            app.transcript
                .iter()
                .filter(|entry| entry == &&("you".into(), "steer now".into()))
                .count(),
            1
        );

        app.on_runtime(RuntimeEvent::QueuedMessagesInjected {
            contents: vec!["steer now".into()],
        });
        app.on_runtime(RuntimeEvent::Error {
            message: "cancelled".into(),
        });

        assert_eq!(
            app.transcript
                .iter()
                .filter(|entry| entry == &&("you".into(), "steer now".into()))
                .count(),
            1
        );
        app.handle.as_ref().unwrap().cancel();
    }

    #[test]
    fn injected_messages_leave_the_steering_queue_and_enter_history() {
        let mut app = app();
        app.steering_queue.extend(["one".into(), "two".into()]);

        app.on_runtime(RuntimeEvent::QueuedMessagesInjected {
            contents: vec!["one".into(), "two".into()],
        });

        assert!(app.steering_queue.is_empty());
        assert_eq!(
            app.transcript,
            vec![("you".into(), "one".into()), ("you".into(), "two".into())]
        );
        assert_eq!(app.message_history, vec!["one", "two"]);
    }

    #[tokio::test]
    async fn a_finished_turn_prefers_undelivered_steering_messages() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut app = app();
                app.handle = Some(phi_runtime::start(app.options.clone(), "work".into()));
                app.turn_started = Some(Instant::now());
                app.steering_queue.extend(["one".into(), "two".into()]);
                app.next_turn_queue.push_back("later".into());

                app.on_runtime(RuntimeEvent::Finished {
                    content: "done".into(),
                });

                assert!(app.steering_queue.is_empty());
                assert_eq!(app.next_turn_queue, VecDeque::from(["later".into()]));
                assert!(app.handle.is_some());
                assert_eq!(
                    app.transcript
                        .iter()
                        .filter(|(role, _)| role == "you")
                        .map(|(_, content)| content.as_str())
                        .collect::<Vec<_>>(),
                    vec!["one", "two"]
                );
                app.handle.as_ref().unwrap().cancel();
            })
            .await;
    }

    #[tokio::test]
    async fn a_cancelled_turn_starts_the_next_queued_turn() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut app = app();
                app.handle = Some(phi_runtime::start(app.options.clone(), "work".into()));
                app.next_turn_queue
                    .extend(["first".into(), "second".into()]);

                app.on_runtime(RuntimeEvent::Error {
                    message: "cancelled".into(),
                });

                assert_eq!(app.next_turn_queue, VecDeque::from(["second".into()]));
                assert!(app.handle.is_some());
                assert!(
                    app.transcript
                        .iter()
                        .any(|entry| entry == &("you".into(), "first".into()))
                );
                app.handle.as_ref().unwrap().cancel();
            })
            .await;
    }

    #[test]
    fn scrolling_reuses_the_rendered_transcript() {
        let mut app = app();
        app.push_transcript("phi", "**history**\n".repeat(10_000));
        transcript_text(&mut app, 80);
        let rendered = app.transcript_cache[0].as_ref().unwrap().lines.as_ptr();
        let render_count = app.transcript_render_count;

        app.scroll_up(3);
        transcript_text(&mut app, 80);
        assert_eq!(
            app.transcript_cache[0].as_ref().unwrap().lines.as_ptr(),
            rendered
        );
        assert_eq!(app.transcript_render_count, render_count);

        app.push_transcript("phi", "new message");
        transcript_text(&mut app, 80);
        assert_eq!(
            app.transcript_cache[0].as_ref().unwrap().lines.as_ptr(),
            rendered
        );
        assert_eq!(app.transcript_render_count, render_count + 1);
    }

    #[test]
    fn large_viewport_scroll_does_not_rerender_cached_blocks() {
        let mut app = app();
        for index in 0..500 {
            app.push_transcript("phi", format!("**message {index}**\nbody"));
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let render_count = app.transcript_render_count;
        assert_eq!(render_count, 500);

        app.scroll_up(10);
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.transcript_render_count, render_count);

        app.push_transcript("phi", "new message");
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.transcript_render_count, render_count + 1);
        assert_eq!(app.transcript_offsets.len(), app.transcript.len());
    }

    #[test]
    fn updating_one_block_only_rerenders_that_block() {
        let mut app = app();
        app.push_transcript("phi", "first");
        app.push_transcript("tool", "Running");
        transcript_text(&mut app, 80);
        let first = app.transcript_cache[0].as_ref().unwrap().lines.as_ptr();
        let render_count = app.transcript_render_count;

        app.transcript[1].1 = "Finished\n\noutput".into();
        app.transcript_changed(1);
        transcript_text(&mut app, 80);

        assert_eq!(
            app.transcript_cache[0].as_ref().unwrap().lines.as_ptr(),
            first
        );
        assert_eq!(app.transcript_render_count, render_count + 1);

        transcript_text(&mut app, 40);
        assert_eq!(app.transcript_render_count, render_count + 3);
    }

    #[test]
    fn scroll_stops_at_end_of_history() {
        let mut app = app();
        app.transcript.push(("phi".into(), "hello".into()));
        app.follow = false;
        app.scroll = usize::MAX;
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.scroll, 0);
        assert!(app.follow);
    }

    #[test]
    fn reaching_bottom_resumes_following_streamed_output() {
        let mut app = app();
        app.transcript.push((
            "phi".into(),
            (0..30).map(|n| format!("line {n}\n")).collect(),
        ));
        app.follow = false;
        app.scroll = usize::MAX;
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(app.follow);

        app.on_runtime(RuntimeEvent::ModelDelta {
            content: "more ".repeat(100),
        });
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(app.follow);
    }

    #[test]
    fn leaves_one_blank_line_between_tool_calls() {
        let mut lines = Vec::new();
        push_transcript_block(
            &mut lines,
            None,
            TranscriptBlockKind::Tool,
            "tool",
            "Ran `one`",
            40,
        );
        push_transcript_block(
            &mut lines,
            Some(TranscriptBlockKind::Tool),
            TranscriptBlockKind::Tool,
            "tool",
            "Ran `two`",
            40,
        );

        assert_eq!(lines.len(), 3);
        assert!(lines[0].to_string().contains("Ran `one`"));
        assert!(lines[1].to_string().trim().is_empty());
        assert!(lines[2].to_string().contains("Ran `two`"));
    }

    #[test]
    fn normalizes_tool_errors() {
        let result = serde_json::json!({
            "error": "command failed",
            "stdout": "ignored output",
            "stderr": "ignored error"
        });

        assert_eq!(raw_process_result(&result), "command failed");
        assert_eq!(tool_result(&result), "command failed");
    }

    #[test]
    fn joins_tool_stdout_and_stderr() {
        let result = serde_json::json!({
            "exit_code": 1,
            "stdout": "standard output\n",
            "stderr": "standard error\n"
        });

        assert_eq!(
            raw_process_result(&result),
            "standard output\nstandard error"
        );
        assert_eq!(tool_result(&result), "standard output\nstandard error");
    }

    #[test]
    fn leaves_empty_tool_output_empty() {
        let result = serde_json::json!({
            "stdout": " \n",
            "stderr": ""
        });

        assert_eq!(raw_process_result(&result), "");
        assert_eq!(tool_result(&result), "");
    }

    #[test]
    fn falls_back_to_nonzero_tool_exit_code() {
        let result = serde_json::json!({
            "exit_code": 7,
            "stdout": "",
            "stderr": "\n"
        });

        assert_eq!(raw_process_result(&result), "Exited with code 7");
        assert_eq!(tool_result(&result), "Exited with code 7");
    }

    #[test]
    fn chat_history_scrolls_independently_of_input_history() {
        let mut app = app();
        app.scroll = 30;
        app.follow = true;

        app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
        assert_eq!(app.scroll, 27);
        assert!(!app.follow);

        app.on_mouse(mouse(MouseEventKind::ScrollDown, 0, 0));
        assert_eq!(app.scroll, 30);
        assert!(!app.follow);
    }

    #[test]
    fn formats_turn_duration_and_divider() {
        assert_eq!(human_duration(Duration::from_secs(152)), "2m 32s");
        let divider = turn_divider("Worked for 2m 32s", 40);
        assert_eq!(UnicodeWidthStr::width(divider.as_str()), 40);
        assert!(divider.starts_with("─ Worked for 2m 32s "));
        assert!(divider.ends_with('─'));

        let mut lines = Vec::new();
        push_message(&mut lines, "turn_end", "Worked for 2m 32s", 40);
        assert_eq!(lines.len(), 1);

        assert_eq!(turn_divider("", 40), "─".repeat(40));
    }

    #[test]
    fn separates_a_response_that_starts_after_tool_calls() {
        let mut streaming_app = app();
        streaming_app
            .transcript
            .push(("tool".into(), "Ran `test`".into()));

        streaming_app.on_runtime(RuntimeEvent::ModelDelta {
            content: "Final answer".into(),
        });

        assert_eq!(streaming_app.transcript.last().unwrap().0, "response_start");
        let text = transcript_text(&mut streaming_app, 40);
        let rendered = text
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let divider = rendered
            .iter()
            .position(|line| line == &"─".repeat(40))
            .unwrap();
        assert!(!rendered[divider - 2].trim().is_empty());
        assert!(rendered[divider - 1].trim().is_empty());
        assert!(rendered[divider + 1].trim().is_empty());
        assert!(!rendered[divider + 2].trim().is_empty());

        let mut fallback_app = app();
        fallback_app
            .transcript
            .push(("tool".into(), "Updated file".into()));
        fallback_app.on_runtime(RuntimeEvent::Finished {
            content: "Fallback final answer".into(),
        });
        assert_eq!(fallback_app.transcript[1].0, "response_start");
        assert_eq!(fallback_app.transcript[2].0, "phi");
    }

    #[test]
    fn response_divider_has_no_leading_gap_without_preceding_transcript() {
        let mut app = app();
        app.transcript
            .push(("response_start".into(), String::new()));
        app.transcript.push(("phi".into(), "Final answer".into()));

        let text = transcript_text(&mut app, 40);
        assert_eq!(text.lines[0].to_string(), "─".repeat(40));
        assert!(text.lines[1].to_string().trim().is_empty());
        assert!(!text.lines[2].to_string().trim().is_empty());
    }

    #[test]
    fn keeps_ordered_list_markers_with_their_first_line() {
        let mut lines = Vec::new();
        push_message(
            &mut lines,
            "phi",
            "Intro\n\n1. First numbered item\n2. Second numbered item",
            12,
        );

        assert!(
            lines
                .iter()
                .any(|line| line.to_string().starts_with("• Intro"))
        );

        assert!(
            lines
                .iter()
                .any(|line| line.to_string().starts_with("  1. First"))
        );
        assert!(
            lines
                .iter()
                .any(|line| line.to_string().starts_with("  2. Second"))
        );
        assert!(!lines.iter().any(|line| line.to_string().trim() == "1."));
        assert!(!lines.iter().any(|line| line.to_string().trim() == "2."));
    }

    #[test]
    fn markdown_lists_have_consistent_inset_and_hanging_indent() {
        let cases = [
            (
                "1. First numbered item\n2. Second numbered item",
                vec![
                    "  1. First numbe",
                    "     red item",
                    "  2. Second numb",
                    "     ered item",
                ],
            ),
            (
                "- first unordered item\n- second unordered item",
                vec![
                    "  - first unorde",
                    "    red item",
                    "  - second unord",
                    "    ered item",
                ],
            ),
        ];
        for (content, expected) in cases {
            let mut lines = Vec::new();
            push_message(&mut lines, "phi", content, 16);
            assert_eq!(trimmed(&lines), expected, "rendering {content:?}");
            assert!(lines.iter().all(|line| line.width() == 16));
        }

        for marker in ['-', '+', '*'] {
            let mut lines = Vec::new();
            push_message(&mut lines, "phi", &format!("{marker} item"), 16);
            assert_eq!(trimmed(&lines), ["  - item"]);
        }

        let mut narrow = Vec::new();
        push_message(&mut narrow, "phi", "10. item", 4);
        assert_eq!(trimmed(&narrow), ["  10", "  .", "  it", "  em"]);
        assert!(narrow.iter().all(|line| line.width() == 4));
    }

    #[test]
    fn markdown_lists_preserve_nested_and_paragraph_indentation() {
        let mut lines = Vec::new();
        push_message(
            &mut lines,
            "phi",
            "10. outer item\n    - nested item\n\n      nested paragraph\n\n11. final outer item",
            24,
        );
        assert_eq!(
            trimmed(&lines),
            [
                "  10. outer item",
                "      - nested item",
                "",
                "        nested paragraph",
                "  11. final outer item",
            ]
        );
        assert!(lines.iter().all(|line| line.width() == 24));
    }

    #[test]
    fn markdown_list_layout_is_shared_and_stable_when_cached() {
        let content = "- an item that wraps across lines";
        for role in ["you", "phi", "phi"] {
            let mut lines = Vec::new();
            push_message(&mut lines, role, content, 18);
            let expected = if role == "you" {
                vec![
                    "",
                    "  - an item that w",
                    "    raps across li",
                    "    nes",
                    "",
                ]
            } else {
                vec!["  - an item that w", "    raps across li", "    nes"]
            };
            assert_eq!(trimmed(&lines), expected, "role {role}");
        }

        let mut reasoning = Vec::new();
        push_message(&mut reasoning, "reasoning_summary", content, 18);
        assert_eq!(
            trimmed(&reasoning),
            ["  - an item that w", "    raps across li", "    nes"]
        );

        let mut app = app();
        app.current_model = content.into();
        app.current_model_changed();
        let live = trimmed(&transcript_text(&mut app, 18).lines);
        app.current_model.clear();
        app.current_model_changed();
        app.push_transcript("phi", content);
        let cached = trimmed(&transcript_text(&mut app, 18).lines);
        assert_eq!(live, cached);
        assert_eq!(
            cached,
            ["  - an item that w", "    raps across li", "    nes", ""]
        );
    }

    #[test]
    fn markdown_lists_keep_inset_without_adding_block_spacing() {
        let mut app = app();
        app.push_transcript("phi", "before\n\n- item\n\n```text\ncode\n```");
        app.push_transcript("tool", "Ran `test`");
        app.push_transcript("tool", "Updated file");
        app.push_transcript("reasoning_summary", "1. reason");
        app.push_transcript("turn_end", "done");

        let rendered = trimmed(&transcript_text(&mut app, 24).lines);
        for expected in ["  - item", "  1. reason"] {
            let index = rendered.iter().position(|line| line == expected).unwrap();
            assert_eq!(
                rendered[index].chars().position(|char| char != ' '),
                Some(2)
            );
        }
        assert!(
            !rendered
                .windows(2)
                .any(|lines| lines[0].is_empty() && lines[1].is_empty())
        );
    }

    #[test]
    fn keeps_spaced_ordered_list_markers_with_their_items() {
        let mut lines = Vec::new();
        push_message(
            &mut lines,
            "phi",
            "1. one\n\n2. two\n\n3. three\n4. four",
            40,
        );

        let rendered = lines.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert!(
            rendered.iter().any(|line| line.starts_with("  1. one")),
            "rendered lines: {rendered:#?}"
        );
        assert!(rendered.iter().any(|line| line.starts_with("  2. two")));
        assert!(rendered.iter().any(|line| line.starts_with("  3. three")));
        assert!(rendered.iter().any(|line| line.starts_with("  4. four")));
        assert!(
            !rendered
                .iter()
                .any(|line| matches!(line.trim(), "1." | "2." | "3." | "4.")),
            "rendered lines: {rendered:#?}"
        );
    }

    #[test]
    fn shows_live_working_throbber_at_end_of_history() {
        let mut app = app();
        app.current_model = "partial response".into();
        app.turn_started = Some(Instant::now() - Duration::from_secs(133));
        let text = transcript_text(&mut app, 40);
        let activity = text.lines[text.lines.len() - 2].to_string();
        assert!(activity.starts_with("  ⠷ Working for 2m "));
        assert!(!activity.contains('─'));
        assert_eq!(UnicodeWidthStr::width(activity.as_str()), 40);
        assert!(text.lines.last().unwrap().to_string().trim().is_empty());
    }

    #[test]
    fn working_throbber_has_a_gap_after_user_block() {
        let mut app = app();
        app.transcript.push(("you".into(), "hello".into()));
        app.turn_started = Some(Instant::now());
        let text = transcript_text(&mut app, 40);
        let gap = &text.lines[text.lines.len() - 3];
        assert!(gap.to_string().trim().is_empty());
        assert_eq!(gap.style.bg, None);
        assert!(
            text.lines[text.lines.len() - 2]
                .to_string()
                .starts_with("  ⠷ Working for ")
        );
    }

    #[test]
    fn working_throbber_has_one_gap_after_tool_block() {
        let mut app = app();
        app.transcript.push(("tool".into(), "Ran `test`".into()));
        app.turn_started = Some(Instant::now());

        let text = transcript_text(&mut app, 40);
        let tail = &text.lines[text.lines.len() - 4..];
        assert!(!tail[0].to_string().trim().is_empty());
        assert!(tail[1].to_string().trim().is_empty());
        assert!(tail[2].to_string().starts_with("  ⠷ Working for "));
        assert!(tail[3].to_string().trim().is_empty());
    }

    #[test]
    fn shows_live_compaction_throbber() {
        let mut app = app();
        app.turn_started = Some(Instant::now());
        app.compaction_started = Some(Instant::now() - Duration::from_secs(3));
        app.status = "compacting".into();

        let text = transcript_text(&mut app, 32);
        let activity = text.lines[text.lines.len() - 2].to_string();
        assert!(activity.starts_with("  ⠷ Compacting for 3s"));
        assert!(!activity.contains('─'));
        assert_eq!(UnicodeWidthStr::width(activity.as_str()), 32);
        assert_eq!(text.lines.len(), 2);
        assert!(text.lines.last().unwrap().to_string().trim().is_empty());
    }

    #[test]
    fn compacting_throbber_has_one_gap_after_tool_block() {
        let mut app = app();
        app.transcript.push(("tool".into(), "Ran `test`".into()));
        app.turn_started = Some(Instant::now());
        app.compaction_started = Some(Instant::now());
        app.status = "compacting".into();

        let text = transcript_text(&mut app, 40);
        let tail = &text.lines[text.lines.len() - 4..];
        assert!(!tail[0].to_string().trim().is_empty());
        assert!(tail[1].to_string().trim().is_empty());
        assert!(tail[2].to_string().starts_with("  ⠷ Compacting for "));
        assert!(tail[3].to_string().trim().is_empty());
    }

    #[test]
    fn activity_tick_advances_braille_six_without_rerendering_history() {
        let mut app = app();
        app.push_transcript("phi", "cached history");
        app.turn_started = Some(Instant::now());
        let before = transcript_text(&mut app, 40);
        let before_activity = before.lines[before.lines.len() - 2].to_string();
        let render_count = app.transcript_render_count;

        app.on_tick();
        let after = transcript_text(&mut app, 40);
        let after_activity = after.lines[after.lines.len() - 2].to_string();

        assert!(before_activity.starts_with(&format!("  {}", BRAILLE_SIX.symbols[0])));
        assert!(after_activity.starts_with(&format!("  {}", BRAILLE_SIX.symbols[1])));
        assert_eq!(app.transcript_render_count, render_count);
    }

    #[test]
    fn activity_indicator_pads_and_truncates_to_narrow_display_widths() {
        let state = ThrobberState::default();
        for width in 0..=24 {
            let line = activity_indicator(&state, "Working for 12s", width).to_string();
            assert_eq!(
                UnicodeWidthStr::width(line.as_str()),
                width,
                "line at width {width}: {line:?}"
            );
            assert!(!line.contains('─'));
            match width {
                0 => assert!(line.is_empty()),
                1 => assert_eq!(line, " "),
                2 => assert_eq!(line, "  "),
                _ => assert!(
                    line.starts_with(&format!("  {}", BRAILLE_SIX.symbols[0])),
                    "line at width {width}: {line:?}"
                ),
            }
        }
    }

    #[tokio::test]
    async fn echoes_submitted_message_immediately() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut app = app();
                app.composer.text = "hello".into();
                app.submit();
                assert_eq!(app.transcript, vec![("you".into(), "hello".into())]);
            })
            .await;
    }

    #[test]
    fn new_session_command_clears_chat_state() {
        let mut app = app();
        app.transcript.push(("you".into(), "old message".into()));
        app.current_model = "partial response".into();
        app.estimated_tokens = Some(700);
        app.input_tokens = Some(600);
        app.cached_tokens = Some(500);
        app.cache_write_tokens = Some(400);
        app.output_tokens = Some(300);
        app.compactions = 2;
        app.message_history.push("old message".into());
        app.history_index = Some(0);
        app.history_draft = "draft".into();
        app.scroll = 12;
        app.follow = false;
        let catalog = app.catalog.clone();

        app.on_command(Ok(CommandExecution {
            session_id: "11111111-1111-4111-8111-111111111111".into(),
            content: "Started a new chat.".into(),
            role: "note".into(),
            catalog,
            action: CommandAction::NewSession,
        }));

        assert_eq!(
            app.session_id.as_deref(),
            Some("11111111-1111-4111-8111-111111111111")
        );
        assert_eq!(
            app.transcript,
            vec![("note".into(), "Started a new chat.".into())]
        );
        assert!(app.current_model.is_empty());
        assert_eq!(app.estimated_tokens, Some(0));
        assert_eq!(app.input_tokens, None);
        assert_eq!(app.cached_tokens, None);
        assert_eq!(app.cache_write_tokens, None);
        assert_eq!(app.output_tokens, None);
        assert_eq!(app.compactions, 0);
        assert!(app.message_history.is_empty());
        assert_eq!(app.history_index, None);
        assert!(app.history_draft.is_empty());
        assert_eq!(app.scroll, 0);
        assert!(app.follow);
        assert_eq!(app.status, "ready");
    }

    #[test]
    fn model_picker_advances_through_provider_options() {
        let mut app = app();
        app.composer.text = "/model".into();
        app.submit();
        assert!(matches!(app.picker, Some(Picker::Model { .. })));

        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.picker, Some(Picker::Reasoning { .. })));

        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.picker, Some(Picker::ServiceTier { .. })));
    }

    #[test]
    fn session_picker_shows_age_and_chat_title() {
        let app = app();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let picker = Picker::Session {
            sessions: vec![phi_runtime::SessionInfo {
                id: "00000000-0000-4000-8000-000000000001".into(),
                updated_at: now - 120,
                title: "Fix resume".into(),
            }],
            selected: 0,
        };

        let options = picker_options(&picker, &app.catalog);

        assert_eq!(options[0].label, "2m");
        assert_eq!(options[0].description, "Fix resume");
        assert_eq!(options[0].value, "00000000-0000-4000-8000-000000000001");
        assert_eq!(picker_label_width(&picker, &options), 3);
    }

    #[test]
    fn escape_closes_the_session_picker() {
        let mut app = app();
        app.picker = Some(Picker::Session {
            sessions: vec![phi_runtime::SessionInfo {
                id: "00000000-0000-4000-8000-000000000001".into(),
                updated_at: 0,
                title: "Chat".into(),
            }],
            selected: 0,
        });

        app.on_picker_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        assert!(app.quit);
        assert!(app.picker.is_none());
    }

    #[test]
    fn ctrl_c_closes_the_session_picker() {
        let mut app = app();
        app.picker = Some(Picker::Session {
            sessions: Vec::new(),
            selected: 0,
        });

        app.on_picker_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));

        assert!(app.quit);
        assert!(app.picker.is_none());
    }

    #[test]
    fn empty_session_picker_stays_open_on_enter() {
        let mut app = app();
        app.picker = Some(Picker::Session {
            sessions: Vec::new(),
            selected: 0,
        });

        app.on_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(matches!(app.picker, Some(Picker::Session { .. })));
        assert_eq!(app.transcript.last().unwrap().1, "No saved sessions.");
    }

    #[test]
    fn completed_model_picker_submits_all_provider_settings() {
        assert_eq!(
            model_selection_invocation("test/model".into(), "high".into(), "fast".into()),
            CommandInvocation {
                name: "model".into(),
                arguments: "test/model high fast".into(),
            }
        );
    }

    #[test]
    fn model_command_keeps_the_live_plugin_catalog() {
        let mut app = app();
        app.on_command(Ok(CommandExecution {
            session_id: "session".into(),
            content: "Model selected.".into(),
            role: "note".into(),
            catalog: CommandCatalog {
                commands: Vec::new(),
                models: Vec::new(),
                selected_model: Some("test/model".into()),
                selected_reasoning: Some("high".into()),
                selected_service_tier: Some("fast".into()),
            },
            action: CommandAction::Display,
        }));

        assert_eq!(app.catalog.models.len(), 1);
        assert_eq!(app.catalog.models[0].id, "test/model");
        assert_eq!(app.catalog.selected_reasoning.as_deref(), Some("high"));
        assert_eq!(app.catalog.selected_service_tier.as_deref(), Some("fast"));
    }

    #[test]
    fn picker_cancellation_names_the_active_stage() {
        let cases = [
            (Picker::Model { selected: 0 }, "Model selection cancelled."),
            (
                Picker::Reasoning {
                    model: "test/model".into(),
                    selected: 0,
                },
                "Reasoning selection cancelled.",
            ),
            (
                Picker::ServiceTier {
                    model: "test/model".into(),
                    reasoning: "low".into(),
                    selected: 0,
                },
                "Service tier selection cancelled.",
            ),
        ];

        for (picker, expected) in cases {
            let mut app = app();
            app.picker = Some(picker);
            app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            assert!(app.picker.is_none());
            assert_eq!(app.transcript.last().unwrap().1, expected);
        }
    }

    #[tokio::test]
    async fn ctrl_c_during_slash_command_reports_unavailable_cancellation() {
        let mut app = app();
        app.command_task = Some(tokio::spawn(async {
            pending::<Result<CommandExecution>>().await
        }));

        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));

        assert!(!app.quit);
        assert!(app.command_task.is_some());
        assert_eq!(
            app.transcript.last().unwrap(),
            &(
                "note".into(),
                "Slash command cancellation is unavailable; waiting for it to finish.".into()
            )
        );
        app.command_task.take().unwrap().abort();
    }

    #[test]
    fn help_uses_loaded_catalog_without_starting_command_work() {
        let mut app = app();
        app.composer.text = "/help".into();
        app.submit();
        assert!(app.command_task.is_none());
        assert_eq!(
            app.transcript.last().unwrap().1,
            "/help — List commands.\n/model — Select model."
        );
        assert_eq!(app.transcript.last().unwrap().0, "note");
        assert!(!app.transcript.iter().any(|(role, _)| role == "you"));
    }

    #[test]
    fn arrows_select_and_prefill_command_suggestions() {
        let mut app = app();
        app.on_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        assert_eq!(app.command_suggestions().len(), 2);
        app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.composer.text, "/model");
        app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.composer.text, "/help");
        app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.composer.text, "/help");
    }

    #[test]
    fn model_picker_and_status_use_qualified_model_id() {
        let app = app();
        assert_eq!(app.estimated_tokens, Some(0));
        assert_eq!(app.token_budget, Some(1_000));
        let options = picker_options(&Picker::Model { selected: 0 }, &app.catalog);
        assert_eq!(options[0].label, "test/model");

        let mut app = app;
        let mut terminal = Terminal::new(TestBackend::new(100, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let content = terminal.backend().to_string();
        assert!(content.contains("test/model low default"));
        assert!(content.contains("0/1K tokens"));
        assert!(!content.contains(" · ready · "));
    }

    #[test]
    fn formats_token_counts_with_three_significant_digits() {
        assert_eq!(human_tokens(999), "999");
        assert_eq!(human_tokens(1_000), "1K");
        assert_eq!(human_tokens(4_812), "4.81K");
        assert_eq!(human_tokens(27_200), "27.2K");
        assert_eq!(human_tokens(272_000), "272K");
        assert_eq!(human_tokens(500_000), "500K");
    }

    #[test]
    fn composer_moves_by_character_word_and_line() {
        let mut app = app();
        app.composer.set("one two".into());

        app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT));
        assert_eq!(app.composer.cursor, 4);
        app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SUPER));
        assert_eq!(app.composer.cursor, 0);
        app.on_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SUPER));
        assert_eq!(app.composer.cursor, 7);
        app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        app.on_key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE));
        assert_eq!(app.composer.text, "one tw!o");
    }

    #[test]
    fn shift_enter_inserts_a_newline_without_submitting() {
        let mut app = app();
        app.composer.set("first".into());
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert_eq!(app.composer.text, "first\n");
        assert!(app.handle.is_none());
        assert!(app.transcript.is_empty());
    }

    #[test]
    fn word_right_stops_at_the_current_word_end() {
        let mut app = app();
        app.composer.set("one two".into());
        app.composer.cursor = 1;

        app.on_key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT));

        assert_eq!(app.composer.cursor, 3);
    }

    #[test]
    fn modified_backspace_deletes_by_word_or_line() {
        let mut app = app();
        app.composer.set("one two".into());
        app.on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(app.composer.text, "one ");

        app.composer.set("one two\nthree".into());
        app.on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::SUPER));
        assert_eq!(app.composer.text, "one two\n");

        app.composer.set("before\nalpha beta\nafter".into());
        app.composer.cursor = 12;
        app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.composer.text, "before\n beta\nafter");
        assert_eq!(app.composer.cursor, 7);
    }

    #[test]
    fn up_and_down_browse_user_message_history() {
        let mut app = app();
        app.message_history = vec!["first".into(), "second".into()];
        app.composer.set("draft".into());

        app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.composer.text, "second");
        app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.composer.text, "first");
        app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.composer.text, "second");
        app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.composer.text, "draft");
    }

    #[test]
    fn up_moves_within_multiline_input_before_history() {
        let mut app = app();
        app.message_history.push("previous".into());
        app.composer.set("top\nbottom".into());

        app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.composer.text, "top\nbottom");
        assert!(app.composer.on_first_visual_row(app.composer_width));
        app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.composer.text, "previous");
    }

    #[test]
    fn welcome_is_local_to_new_threads() {
        let resumed = app();
        let mut options = resumed.options.clone();
        options.session_id = None;
        let fresh = App::new(options, resumed.catalog.clone());
        assert_eq!(fresh.transcript.len(), 1);
        assert_eq!(fresh.transcript[0].0, "note");
        assert!(fresh.transcript[0].1.starts_with("Ready in "));
        assert!(fresh.transcript[0].1.ends_with("Type / for commands."));
        assert!(resumed.transcript.is_empty());
    }

    #[test]
    fn picker_is_anchored_directly_above_composer() {
        let composer = Rect::new(0, 20, 80, 3);
        assert_eq!(picker_area(composer, 8), Rect::new(0, 12, 80, 8));
    }

    #[test]
    fn picker_descriptions_align_and_truncate() {
        let low = PickerItem {
            label: "low".into(),
            description: "Fast responses".into(),
            value: "low".into(),
        };
        let medium = PickerItem {
            label: "medium".into(),
            description: "Balanced".into(),
            value: "medium".into(),
        };
        let low = picker_line(true, &low, 6, 15).to_string();
        let medium = picker_line(false, &medium, 6, 15).to_string();
        let low_start = low.find("Fast").unwrap();
        let medium_start = medium.find("Bala").unwrap();
        assert_eq!(
            UnicodeWidthStr::width(&low[..low_start]),
            UnicodeWidthStr::width(&medium[..medium_start])
        );
        assert!(low.ends_with('…'));
        assert_eq!(truncate_width("abcdef", 4), "abc…");
    }
}
