use anstream::{adapter::strip_str, println};
use bat::WrappingMode;
use console::{measure_text_width, style, Color, StyledObject, Term};
use goose::config::Config;
use goose::conversation::message::{
    ActionRequiredData, Message, MessageContent, SystemNotificationContent, SystemNotificationType,
    ToolNameParts, ToolRequest, ToolResponse,
};
use goose::providers::canonical::maybe_get_canonical_model;
#[cfg(target_os = "windows")]
use goose::subprocess::SubprocessExt;
use goose::utils::safe_truncate;
use goose_providers::conversation::token_usage::Usage;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use rmcp::model::{CallToolRequestParams, JsonObject, PromptArgument, Role};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fmt::Display;
use std::io::{Error, IsTerminal, Write};
use std::path::Path;
use std::time::Duration;

use super::streaming_buffer::MarkdownBuffer;

pub const DEFAULT_MIN_PRIORITY: f32 = 0.0;
pub const DEFAULT_CLI_LIGHT_THEME: &str = "GitHub";
pub const DEFAULT_CLI_DARK_THEME: &str = "zenburn";
const OUTPUT_TOKEN_LIMIT_WARNING: &str =
    "Warning: Response reached the model's output-token limit and may be incomplete.";

fn accent<T: Display>(value: T) -> StyledObject<T> {
    style(value).cyan()
}

fn success<T: Display>(value: T) -> StyledObject<T> {
    style(value).green()
}

fn warning<T: Display>(value: T) -> StyledObject<T> {
    style(value).yellow()
}

fn danger<T: Display>(value: T) -> StyledObject<T> {
    style(value).red()
}

// Re-export theme for use in main
#[derive(Clone, Copy)]
pub enum Theme {
    Light,
    Dark,
    Ansi,
}

impl Theme {
    fn as_str(&self) -> String {
        match self {
            Theme::Light => Config::global()
                .get_param::<String>("GOOSE_CLI_LIGHT_THEME")
                .unwrap_or(DEFAULT_CLI_LIGHT_THEME.to_string()),
            Theme::Dark => Config::global()
                .get_param::<String>("GOOSE_CLI_DARK_THEME")
                .unwrap_or(DEFAULT_CLI_DARK_THEME.to_string()),
            Theme::Ansi => "base16".to_string(),
        }
    }

    fn from_config_str(val: &str) -> Self {
        if val.eq_ignore_ascii_case("light") {
            Theme::Light
        } else if val.eq_ignore_ascii_case("ansi") {
            Theme::Ansi
        } else {
            Theme::Dark
        }
    }

    fn as_config_string(&self) -> String {
        match self {
            Theme::Light => "light".to_string(),
            Theme::Dark => "dark".to_string(),
            Theme::Ansi => "ansi".to_string(),
        }
    }
}

thread_local! {
    static CURRENT_THEME: RefCell<Theme> = RefCell::new(
        std::env::var("GOOSE_CLI_THEME").ok()
            .map(|val| Theme::from_config_str(&val))
            .unwrap_or_else(||
                Config::global().get_param::<String>("GOOSE_CLI_THEME").ok()
                    .map(|val| Theme::from_config_str(&val))
                    .unwrap_or(Theme::Ansi)
            )
    );
    static SHOW_FULL_TOOL_OUTPUT: RefCell<bool> = RefCell::new(
        Config::global().get_param::<bool>("GOOSE_SHOW_FULL_OUTPUT").unwrap_or(false)
    );
}

pub fn set_theme(theme: Theme) {
    let config = Config::global();
    config
        .set_param("GOOSE_CLI_THEME", theme.as_config_string())
        .expect("Failed to set theme");
    CURRENT_THEME.with(|t| *t.borrow_mut() = theme);

    let config = Config::global();
    let theme_str = match theme {
        Theme::Light => "light",
        Theme::Dark => "dark",
        Theme::Ansi => "ansi",
    };

    if let Err(e) = config.set_param("GOOSE_CLI_THEME", theme_str) {
        eprintln!("Failed to save theme setting to config: {}", e);
    }
}

pub fn get_theme() -> Theme {
    CURRENT_THEME.with(|t| *t.borrow())
}

pub fn toggle_full_tool_output() -> bool {
    SHOW_FULL_TOOL_OUTPUT.with(|s| {
        let mut val = s.borrow_mut();
        *val = !*val;
        *val
    })
}

pub fn get_show_full_tool_output() -> bool {
    SHOW_FULL_TOOL_OUTPUT.with(|s| *s.borrow())
}

// Simple wrapper around spinner to manage its state
#[derive(Default)]
pub struct ThinkingIndicator {
    spinner: Option<cliclack::ProgressBar>,
}

impl ThinkingIndicator {
    pub fn show(&mut self) {
        let spinner = cliclack::spinner();
        let hint = style("(Ctrl+C to interrupt)").dim();
        if Config::global()
            .get_param("RANDOM_THINKING_MESSAGES")
            .unwrap_or(true)
        {
            spinner.start(format!(
                "{}...  {}",
                super::thinking::get_random_thinking_message(),
                hint,
            ));
        } else {
            spinner.start(format!("Thinking...  {}", hint));
        }
        self.spinner = Some(spinner);
    }

    pub fn hide(&mut self) {
        if let Some(spinner) = self.spinner.take() {
            spinner.stop("");
        }
    }

    pub fn is_shown(&self) -> bool {
        self.spinner.is_some()
    }
}

#[derive(Debug, Clone)]
pub struct PromptInfo {
    pub name: String,
    pub description: Option<String>,
    pub arguments: Option<Vec<PromptArgument>>,
    pub extension: Option<String>,
}

// Global thinking indicator
thread_local! {
    static THINKING: RefCell<ThinkingIndicator> = RefCell::new(ThinkingIndicator::default());
}

pub fn show_thinking() {
    if std::io::stdout().is_terminal() {
        THINKING.with(|t| t.borrow_mut().show());
    }
}

pub fn hide_thinking() {
    if std::io::stdout().is_terminal() {
        THINKING.with(|t| t.borrow_mut().hide());
    }
}

pub fn run_status_hook(status: &str) {
    if let Ok(hook) = Config::global().get_param::<String>("GOOSE_STATUS_HOOK") {
        let status = status.to_string();
        std::thread::spawn(move || {
            #[cfg(target_os = "windows")]
            let result = std::process::Command::new("cmd")
                .arg("/C")
                .arg(format!("{} {}", hook, status))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .set_no_window()
                .status();

            #[cfg(not(target_os = "windows"))]
            let result = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("{} {}", hook, status))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();

            let _ = result;
        });
    }
}

pub fn is_showing_thinking() -> bool {
    THINKING.with(|t| t.borrow().is_shown())
}

pub fn set_thinking_message(s: &String) {
    if std::io::stdout().is_terminal() {
        THINKING.with(|t| {
            if let Some(spinner) = t.borrow_mut().spinner.as_mut() {
                spinner.set_message(s);
            }
        });
    }
}

pub fn render_message(message: &Message, debug: bool) {
    if !message.is_user_visible() {
        return;
    }
    let message = message.user_visible_content();
    let theme = get_theme();

    for content in &message.content {
        match content {
            MessageContent::ActionRequired(action) => match &action.data {
                ActionRequiredData::ToolConfirmation { tool_name, .. } => {
                    println!("action_required(tool_confirmation): {}", tool_name)
                }
                ActionRequiredData::Elicitation { message, .. } => {
                    println!("action_required(elicitation): {}", message)
                }
                ActionRequiredData::ElicitationResponse { id, .. } => {
                    println!("action_required(elicitation_response): {}", id)
                }
                ActionRequiredData::ToolConfirmationResponse { id, .. } => {
                    println!("action_required(tool_confirmation_response): {}", id)
                }
            },
            MessageContent::Text(text) => print_markdown(&text.text, theme),
            MessageContent::ToolRequest(req) => render_tool_request(req, theme, debug),
            MessageContent::ToolResponse(resp) => render_tool_response(resp, debug),
            MessageContent::Image(image) => {
                println!("Image: [data: {}, type: {}]", image.data, image.mime_type);
            }
            MessageContent::Thinking(t) => render_thinking(&t.thinking, theme),
            MessageContent::RedactedThinking(_) => {
                println!("\n{}", style("Thinking:").dim().italic());
                print_markdown("Thinking was redacted", theme);
            }
            MessageContent::SystemNotification(notification) => {
                match notification.notification_type {
                    SystemNotificationType::ThinkingMessage
                    | SystemNotificationType::ProgressMessage => {
                        show_thinking();
                        set_thinking_message(&notification.msg);
                    }
                    SystemNotificationType::InlineMessage => {
                        hide_thinking();
                        println!("\n{} {}", style("·").dim(), &notification.msg);
                    }
                    SystemNotificationType::CreditsExhausted => {
                        render_credits_exhausted_notification(notification);
                    }
                }
            }
            MessageContent::Error(error) => {
                hide_thinking();
                println!("\n{} {}", danger("error:").bold(), &error.message);
            }
            _ => {
                eprintln!("WARNING: Message content type could not be rendered");
            }
        }
    }

    if reached_output_token_limit(&message) {
        render_output_token_limit_warning();
    }
    let _ = std::io::stdout().flush();
}

/// Render a streaming message, using a buffer to accumulate text content
/// and only render when markdown constructs are complete.
pub fn render_message_streaming(
    message: &Message,
    buffer: &mut MarkdownBuffer,
    thinking_header_shown: &mut bool,
    debug: bool,
) {
    if !message.is_user_visible() {
        return;
    }
    let message = message.user_visible_content();
    let theme = get_theme();

    for content in &message.content {
        if !matches!(content, MessageContent::Thinking(_)) {
            if *thinking_header_shown {
                println!();
            }
            *thinking_header_shown = false;
        }

        match content {
            MessageContent::Text(text) => {
                if let Some(safe_content) = buffer.push(&text.text) {
                    print_markdown(&safe_content, theme);
                }
            }
            MessageContent::ToolRequest(req) => {
                flush_markdown_buffer(buffer, theme);
                render_tool_request(req, theme, debug);
            }
            MessageContent::ToolResponse(resp) => {
                flush_markdown_buffer(buffer, theme);
                render_tool_response(resp, debug);
            }
            MessageContent::ActionRequired(action) => {
                flush_markdown_buffer(buffer, theme);
                match &action.data {
                    ActionRequiredData::ToolConfirmation { tool_name, .. } => {
                        println!("action_required(tool_confirmation): {}", tool_name)
                    }
                    ActionRequiredData::Elicitation { message, .. } => {
                        println!("action_required(elicitation): {}", message)
                    }
                    ActionRequiredData::ElicitationResponse { id, .. } => {
                        println!("action_required(elicitation_response): {}", id)
                    }
                    ActionRequiredData::ToolConfirmationResponse { id, .. } => {
                        println!("action_required(tool_confirmation_response): {}", id)
                    }
                }
            }
            MessageContent::Image(image) => {
                flush_markdown_buffer(buffer, theme);
                println!("Image: [data: {}, type: {}]", image.data, image.mime_type);
            }
            MessageContent::Thinking(t) => {
                render_thinking_streaming(&t.thinking, buffer, thinking_header_shown, theme);
            }
            MessageContent::RedactedThinking(_) => {
                flush_markdown_buffer(buffer, theme);
                println!("\n{}", style("Thinking:").dim().italic());
                print_markdown("Thinking was redacted", theme);
            }
            MessageContent::SystemNotification(notification) => {
                match notification.notification_type {
                    SystemNotificationType::ThinkingMessage
                    | SystemNotificationType::ProgressMessage => {
                        show_thinking();
                        set_thinking_message(&notification.msg);
                    }
                    SystemNotificationType::InlineMessage => {
                        flush_markdown_buffer(buffer, theme);
                        hide_thinking();
                        println!("\n{} {}", style("·").dim(), &notification.msg);
                    }
                    SystemNotificationType::CreditsExhausted => {
                        flush_markdown_buffer(buffer, theme);
                        render_credits_exhausted_notification(notification);
                    }
                }
            }
            MessageContent::Error(error) => {
                flush_markdown_buffer(buffer, theme);
                hide_thinking();
                println!("\n{} {}", danger("error:").bold(), &error.message);
            }
            _ => {
                flush_markdown_buffer(buffer, theme);
                eprintln!("WARNING: Message content type could not be rendered");
            }
        }
    }

    if reached_output_token_limit(&message) {
        flush_markdown_buffer(buffer, theme);
        render_output_token_limit_warning();
    }
    let _ = std::io::stdout().flush();
}

fn reached_output_token_limit(message: &Message) -> bool {
    message.role == Role::Assistant && message.metadata.output_token_limit_reached
}

fn render_output_token_limit_warning() {
    println!("\n{}", warning(OUTPUT_TOKEN_LIMIT_WARNING));
}

fn render_credits_exhausted_notification(notification: &SystemNotificationContent) {
    hide_thinking();
    println!("\n{} {}", warning("warning:").bold(), &notification.msg);

    if let Some(url) = notification
        .data
        .as_ref()
        .and_then(|d| d.get("top_up_url"))
        .and_then(|v| v.as_str())
    {
        println!("{} {}", style("top up:").dim(), accent(url));
    }
}

pub fn get_credits_top_up_url(message: &Message) -> Option<String> {
    message.content.iter().find_map(|content| {
        let MessageContent::SystemNotification(notification) = content else {
            return None;
        };
        if notification.notification_type != SystemNotificationType::CreditsExhausted {
            return None;
        }
        notification
            .data
            .as_ref()
            .and_then(|d| d.get("top_up_url"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    })
}

pub fn flush_markdown_buffer(buffer: &mut MarkdownBuffer, theme: Theme) {
    let remaining = buffer.flush();
    if !remaining.is_empty() {
        print_markdown(&remaining, theme);
    }
}

pub fn flush_markdown_buffer_current_theme(buffer: &mut MarkdownBuffer) {
    flush_markdown_buffer(buffer, get_theme());
}

pub fn render_text(text: &str, color: Option<Color>, dim: bool) {
    render_text_no_newlines(format!("\n{}\n\n", text).as_str(), color, dim);
}

pub fn render_text_no_newlines(text: &str, color: Option<Color>, dim: bool) {
    if !std::io::stdout().is_terminal() {
        println!("{}", text);
        return;
    }
    let mut styled_text = style(text);
    if dim {
        styled_text = styled_text.dim();
    }
    if let Some(color) = color {
        styled_text = styled_text.fg(color);
    }
    print!("{}", styled_text);
}

pub fn render_enter_plan_mode() {
    println!(
        "\n{} {}\n",
        accent("Entering plan mode.").bold(),
        style("You can provide instructions to create a plan and then act on it. To exit early, type /endplan")
            .dim()
    );
}

pub fn render_act_on_plan() {
    println!(
        "\n{}\n",
        accent("Exiting plan mode and acting on the above plan").bold(),
    );
}

pub fn render_exit_plan_mode() {
    println!("\n{}\n", accent("Exiting plan mode.").bold());
}

pub fn goose_mode_message(text: &str) {
    println!("\n{} {}", accent("mode:"), text);
}

fn should_show_thinking() -> bool {
    Config::global()
        .get_param::<bool>("GOOSE_CLI_SHOW_THINKING")
        .unwrap_or(false)
        && std::io::stdout().is_terminal()
}

fn render_thinking(text: &str, theme: Theme) {
    if should_show_thinking() {
        println!("\n{}", style("Thinking:").dim().italic());
        print_markdown(text, theme);
    }
}

fn render_thinking_streaming(
    text: &str,
    buffer: &mut MarkdownBuffer,
    header_shown: &mut bool,
    theme: Theme,
) {
    if should_show_thinking() {
        flush_markdown_buffer(buffer, theme);
        if !*header_shown {
            println!("\n{}", style("Thinking:").dim().italic());
            *header_shown = true;
        }
        print!("{}", style(text).dim());
        let _ = std::io::stdout().flush();
    }
}

fn render_tool_request(req: &ToolRequest, theme: Theme, debug: bool) {
    match &req.tool_call {
        Ok(call) => match call.name.to_string().as_str() {
            name if is_shell_tool_name(name) => render_shell_request(call, debug),
            name if is_file_tool_name(name) => render_text_editor_request(call, debug),
            "execute_typescript" | "execute_code" => render_execute_code_request(call, debug),
            "delegate" => render_delegate_request(call, debug),
            "subagent" => render_delegate_request(call, debug),
            "todo__write" => render_todo_request(call, debug),
            "load" => {}
            _ => render_default_request(call, debug),
        },
        Err(e) => print_markdown(&e.to_string(), theme),
    }
}

fn render_tool_response(resp: &ToolResponse, debug: bool) {
    let config = Config::global();

    match &resp.tool_result {
        Ok(result) => {
            for content in &result.content {
                let annotations = match content {
                    rmcp::model::ContentBlock::Text(t) => t.annotations.as_ref(),
                    rmcp::model::ContentBlock::Image(i) => i.annotations.as_ref(),
                    rmcp::model::ContentBlock::Audio(a) => a.annotations.as_ref(),
                    rmcp::model::ContentBlock::Resource(r) => r.annotations.as_ref(),
                    rmcp::model::ContentBlock::ResourceLink(r) => r.annotations.as_ref(),
                    _ => None,
                };
                if let Some(audience) = annotations.and_then(|a| a.audience.as_ref()) {
                    if !audience.contains(&rmcp::model::Role::User) {
                        continue;
                    }
                }

                let min_priority = config
                    .get_param::<f32>("GOOSE_CLI_MIN_PRIORITY")
                    .ok()
                    .unwrap_or(DEFAULT_MIN_PRIORITY);

                let priority = annotations.and_then(|a| a.priority);
                if priority.is_some_and(|priority| priority < min_priority)
                    || (priority.is_none() && !debug)
                {
                    continue;
                }

                if debug {
                    println!("{:#?}", content);
                } else if let Some(text) = content.as_text() {
                    print_tool_output(&text.text);
                }
            }
        }
        Err(e) => {
            println!("    {}", style(e.to_string()).red().dim());
        }
    }
}

pub(super) fn sanitize_terminal_line(line: &str) -> String {
    strip_str(line)
        .flat_map(str::chars)
        .filter(|character| *character == '\t' || !character.is_control())
        .collect()
}

fn print_tool_output_line(line: &str) {
    println!("    {}", style(sanitize_terminal_line(line)).dim());
}

fn print_tool_output(text: &str) {
    if text.is_empty() {
        return;
    }
    if !std::io::stdout().is_terminal() {
        print!("{}", text);
        return;
    }
    let max_lines = if get_show_full_tool_output() {
        usize::MAX
    } else {
        20
    };
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        for line in &lines {
            print_tool_output_line(line);
        }
    } else {
        let head = max_lines / 2;
        let tail = max_lines - head;
        for line in &lines[..head] {
            print_tool_output_line(line);
        }
        println!(
            "    {}",
            style(format!(
                "... ({} lines hidden, /toggle to show all)",
                lines.len() - head - tail
            ))
            .dim()
            .italic()
        );
        for line in &lines[lines.len() - tail..] {
            print_tool_output_line(line);
        }
    }
}

fn is_shell_tool_name(name: &str) -> bool {
    matches!(name, "shell")
}

fn is_file_tool_name(name: &str) -> bool {
    matches!(name, "write" | "edit")
}

pub fn render_error(message: &str) {
    println!("\n  {} {}\n", danger("error:").bold(), message);
}

pub fn render_prompts(prompts: &HashMap<String, Vec<String>>) {
    println!();
    for (extension, prompts) in prompts {
        println!(" {}", accent(extension));
        for prompt in prompts {
            println!("  - {}", style(prompt).cyan());
        }
    }
    println!();
}

pub fn render_prompt_info(info: &PromptInfo) {
    println!();
    if let Some(ext) = &info.extension {
        println!(" {}: {}", accent("Extension"), ext);
    }
    println!(" Prompt: {}", style(&info.name).cyan().bold());
    if let Some(desc) = &info.description {
        println!("\n {}", desc);
    }
    render_arguments(info);
    println!();
}

fn render_arguments(info: &PromptInfo) {
    if let Some(args) = &info.arguments {
        println!("\n Arguments:");
        for arg in args {
            let required = arg.required.unwrap_or(false);
            let req_str = if required {
                style("(required)").bold()
            } else {
                style("(optional)").dim()
            };

            println!(
                "  {} {} {}",
                accent(&arg.name),
                req_str,
                arg.description.as_deref().unwrap_or("")
            );
        }
    }
}

pub fn render_extension_success(name: &str) {
    println!();
    println!("  {} extension `{}`", success("added"), accent(name),);
    println!();
}

pub fn render_extension_error(name: &str, error: &str) {
    println!();
    println!("  {} to add extension {}", danger("failed"), danger(name));
    println!();
    println!("{}", style(error).dim());
    println!();
}

pub fn render_builtin_success(names: &str) {
    println!();
    println!(
        "  {} builtin{}: {}",
        success("added"),
        if names.contains(',') { "s" } else { "" },
        accent(names)
    );
    println!();
}

pub fn render_builtin_error(names: &str, error: &str) {
    println!();
    println!(
        "  {} to add builtin{}: {}",
        danger("failed"),
        if names.contains(',') { "s" } else { "" },
        danger(names)
    );
    println!();
    println!("{}", style(error).dim());
    println!();
}

fn render_text_editor_request(call: &CallToolRequestParams, debug: bool) {
    print_tool_header(call);

    if let Some(args) = &call.arguments {
        if let Some(Value::String(path)) = args.get("path") {
            println!(
                "    {} {}",
                style("path").dim(),
                style(shorten_path(path, debug)).dim()
            );
        }

        if let Some(args) = &call.arguments {
            let mut other_args = serde_json::Map::new();
            for (k, v) in args {
                if k != "path" {
                    other_args.insert(k.clone(), v.clone());
                }
            }
            if !other_args.is_empty() {
                print_params(&Some(other_args), 1, debug);
            }
        }
    }
    println!();
}

fn render_shell_request(call: &CallToolRequestParams, debug: bool) {
    print_tool_header(call);
    print_params(&call.arguments, 1, debug);
    println!();
}

fn render_execute_code_request(call: &CallToolRequestParams, debug: bool) {
    let tool_graph = call
        .arguments
        .as_ref()
        .and_then(|args| args.get("tool_graph"))
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty());

    let Some(tool_graph) = tool_graph else {
        return render_default_request(call, debug);
    };

    let count = tool_graph.len();
    let plural = if count == 1 { "" } else { "s" };
    println!();
    println!(
        "  {} {} {} tool call{}",
        style("▸").dim(),
        style("execute").dim(),
        style(count).dim(),
        plural,
    );

    for (i, node) in tool_graph.iter().filter_map(Value::as_object).enumerate() {
        let tool = node
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let desc = node
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let deps: Vec<_> = node
            .get("depends_on")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64)
            .map(|d| (d + 1).to_string())
            .collect();
        let deps_str = if deps.is_empty() {
            String::new()
        } else {
            format!(" (uses {})", deps.join(", "))
        };
        println!(
            "    {}. {} {}{}",
            style(i + 1).dim(),
            style(tool).dim(),
            style(desc).dim(),
            style(deps_str).dim()
        );
    }

    let code = call
        .arguments
        .as_ref()
        .and_then(|args| args.get("code"))
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty());
    if code.is_some_and(|_| debug) {
        println!("{}", code.unwrap_or_default());
    }

    println!();
}

fn render_delegate_request(call: &CallToolRequestParams, debug: bool) {
    print_tool_header(call);

    if let Some(args) = &call.arguments {
        if let Some(Value::String(source)) = args.get("source") {
            println!("    {} {}", style("source").dim(), style(source).dim());
        }

        if let Some(Value::String(instructions)) = args.get("instructions") {
            let display = if instructions.len() > 100 && !debug {
                safe_truncate(instructions, 100)
            } else {
                instructions.clone()
            };
            println!(
                "    {} {}",
                style("instructions").dim(),
                style(display).dim()
            );
        }

        if let Some(Value::Object(params)) = args.get("parameters") {
            println!("    {}:", style("parameters").dim());
            print_params(&Some(params.clone()), 2, debug);
        }

        let skip_keys = ["source", "instructions", "parameters"];
        let mut other_args = serde_json::Map::new();
        for (k, v) in args {
            if !skip_keys.contains(&k.as_str()) {
                other_args.insert(k.clone(), v.clone());
            }
        }
        if !other_args.is_empty() {
            print_params(&Some(other_args), 1, debug);
        }
    }

    println!();
}

fn render_todo_request(call: &CallToolRequestParams, _debug: bool) {
    print_tool_header(call);

    if let Some(args) = &call.arguments {
        if let Some(Value::String(content)) = args.get("content") {
            println!("    {} {}", style("content").dim(), style(content).dim());
        }
    }
    println!();
}

fn render_default_request(call: &CallToolRequestParams, debug: bool) {
    print_tool_header(call);
    print_params(&call.arguments, 1, debug);
    println!();
}

fn extension_display_name(name: &str) -> &str {
    match name {
        "code_execution" => "Code Mode",
        _ => name,
    }
}

pub fn format_subagent_tool_call_message(subagent_id: &str, tool_name: &str) -> String {
    let short_id = subagent_id.rsplit('_').next().unwrap_or(subagent_id);
    let parts = ToolNameParts::from(tool_name);

    match parts.extension_name {
        Some(extension_name) => format!(
            "[subagent:{}] {} | {}",
            short_id,
            parts.tool_name,
            extension_display_name(extension_name)
        ),
        None => format!("[subagent:{}] {}", short_id, parts.tool_name),
    }
}

pub fn render_subagent_tool_call(
    subagent_id: &str,
    tool_name: &str,
    arguments: Option<&JsonObject>,
    debug: bool,
) {
    if tool_name == "code_execution__execute_typescript" {
        let tool_graph = arguments
            .and_then(|args| args.get("tool_graph"))
            .and_then(Value::as_array)
            .filter(|arr| !arr.is_empty());
        if let Some(tool_graph) = tool_graph {
            return render_subagent_tool_graph(subagent_id, tool_graph);
        }
    }
    let tool_header = format!(
        "  {} {}",
        style("▸").dim(),
        style(format_subagent_tool_call_message(subagent_id, tool_name)).dim(),
    );
    println!();
    println!("{}", tool_header);
    print_params(&arguments.cloned(), 1, debug);
    println!();
}

fn render_subagent_tool_graph(subagent_id: &str, tool_graph: &[Value]) {
    let short_id = subagent_id.rsplit('_').next().unwrap_or(subagent_id);
    let count = tool_graph.len();
    let plural = if count == 1 { "" } else { "s" };
    println!();
    println!(
        "  {} {} {} {} tool call{}",
        style("▸").dim(),
        style(format!("[subagent:{}]", short_id)).dim(),
        style("execute_typescript").dim(),
        style(count).dim(),
        plural,
    );

    for (i, node) in tool_graph.iter().filter_map(Value::as_object).enumerate() {
        let tool = node
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let desc = node
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let deps: Vec<_> = node
            .get("depends_on")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64)
            .map(|d| (d + 1).to_string())
            .collect();
        let deps_str = if deps.is_empty() {
            String::new()
        } else {
            format!(" (uses {})", deps.join(", "))
        };
        println!(
            "    {}. {} {}{}",
            style(i + 1).dim(),
            style(tool).dim(),
            style(desc).dim(),
            style(deps_str).dim()
        );
    }
    println!();
}

// Helper functions

fn print_tool_header(call: &CallToolRequestParams) {
    let parts = ToolNameParts::from(call.name.as_ref());
    let tool_header = match parts.extension_name {
        Some(extension_name) => format!(
            "  {} {} {}",
            style("▸").dim(),
            style(parts.tool_name).dim(),
            style(extension_display_name(extension_name))
                .magenta()
                .dim(),
        ),
        None => format!("  {} {}", style("▸").dim(), style(parts.tool_name).dim()),
    };
    println!();
    println!("  {}", style("─".repeat(40)).dim());
    println!("{}", tool_header);
}

// Respect NO_COLOR, as https://crates.io/crates/console already does
pub fn env_no_color() -> bool {
    // if NO_COLOR is defined at all disable colors
    std::env::var_os("NO_COLOR").is_none()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HyperlinkMode {
    On,
    Off,
    Auto,
}

fn hyperlink_mode(param: Option<&str>) -> HyperlinkMode {
    match param.map(str::trim).map(str::to_ascii_lowercase) {
        Some(v) if matches!(v.as_str(), "on" | "true" | "1") => HyperlinkMode::On,
        Some(v) if matches!(v.as_str(), "off" | "false" | "0") => HyperlinkMode::Off,
        _ => HyperlinkMode::Auto,
    }
}

/// Whether the CLI may emit OSC 8 hyperlinks for markdown links.
///
/// `GOOSE_CLI_HYPERLINKS` selects the mode: "on" forces hyperlinks, "off"
/// disables them, and "auto" (the default, also used for unset or
/// unrecognized values) detects support from the terminal's environment.
pub fn terminal_supports_hyperlinks() -> bool {
    let param = Config::global()
        .get_param::<String>("GOOSE_CLI_HYPERLINKS")
        .ok();
    hyperlinks_enabled(param.as_deref(), |key| std::env::var(key).ok())
}

fn hyperlinks_enabled(param: Option<&str>, get: impl Fn(&str) -> Option<String>) -> bool {
    match hyperlink_mode(param) {
        HyperlinkMode::On => true,
        HyperlinkMode::Off => false,
        HyperlinkMode::Auto => detect_hyperlink_support(get),
    }
}

/// Heuristic OSC 8 support detection from the environment alone, with
/// `FORCE_HYPERLINK` as the explicit escape hatch. `TERM_PROGRAM` is checked
/// last: an embedder reports itself, while the terminfo name and the
/// shell-integration variables name the engine it embeds.
fn detect_hyperlink_support(get: impl Fn(&str) -> Option<String>) -> bool {
    if let Some(force) = get("FORCE_HYPERLINK") {
        return force != "0";
    }
    if get("WT_SESSION").is_some() || get("DOMTERM").is_some() || get("KONSOLE_VERSION").is_some() {
        return true;
    }
    if get("VTE_VERSION")
        .and_then(|v| v.parse::<u32>().ok())
        .is_some_and(|v| v >= 5000)
    {
        return true;
    }
    if matches!(
        get("TERM").as_deref(),
        Some("xterm-ghostty" | "ghostty" | "xterm-kitty")
    ) {
        return true;
    }
    if get("GHOSTTY_RESOURCES_DIR").is_some() || get("GHOSTTY_BIN_DIR").is_some() {
        return true;
    }
    matches!(
        get("TERM_PROGRAM").as_deref(),
        Some(
            "ghostty"
                | "iTerm.app"
                | "WezTerm"
                | "vscode"
                | "Hyper"
                | "Tabby"
                | "terminology"
                | "rio"
        )
    )
}

fn print_markdown(content: &str, theme: Theme) {
    if std::io::stdout().is_terminal() {
        if let Some((before, table, after)) = extract_markdown_table(content) {
            if !before.is_empty() {
                print_markdown_raw(&before, theme);
            }
            print_table(&table, theme);
            if !after.is_empty() {
                print_markdown(after, theme);
            }
        } else {
            print_markdown_raw(content, theme);
        }
    } else {
        print!("{}", content);
    }
}

/// Renders markdown content using bat (no table processing)
///
/// The highlighting assets are cached per thread because
/// `HighlightingAssets::from_binary()` deserializes bat's bundled
/// syntax/theme assets; the per-call `Config` produces byte-identical output
/// to the `PrettyPrinter` this replaced (probe-verified across all three
/// themes).
fn print_markdown_raw(content: &str, theme: Theme) {
    let bytes = render_markdown_raw(content, &theme.as_str(), terminal_supports_hyperlinks());
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&bytes).unwrap();
    stdout.flush().unwrap();
}

/// Highlights `content` with bat and, when `hyperlinks` is set, rewrites
/// inline http(s) links as OSC 8 hyperlinks showing their label alone.
pub(super) fn render_markdown_raw(content: &str, theme: &str, hyperlinks: bool) -> Vec<u8> {
    let captured = highlight_markdown(content, theme);
    if hyperlinks {
        rewrite_markdown_links(&captured, content)
    } else {
        captured
    }
}

fn highlight_markdown(content: &str, theme: &str) -> Vec<u8> {
    use bat::assets::HighlightingAssets;
    use bat::config::Config as BatConfig;
    use bat::controller::Controller;
    use bat::output::OutputHandle;
    thread_local! {
        static ASSETS: HighlightingAssets = HighlightingAssets::from_binary();
    }
    let config = BatConfig {
        language: Some("Markdown"),
        colored_output: env_no_color(),
        true_color: true,
        term_width: Term::stdout().size().1 as usize,
        wrapping_mode: WrappingMode::NoWrapping(true),
        theme: theme.to_string(),
        ..Default::default()
    };
    ASSETS.with(|assets| {
        let controller = Controller::new(&config, assets);
        let input =
            bat::Input::from_reader(Box::new(std::io::Cursor::new(content.as_bytes().to_vec())));
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut handle = OutputHandle::IoWrite(&mut buf);
            controller
                .run(vec![input.into()], Some(&mut handle))
                .unwrap();
        }
        buf
    })
}

/// An inline http(s) link in the markdown source: `[` at `open`, label up to
/// `label_end` (the `]`), and the whole construct ending just past `)` at
/// `end`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LinkSpan {
    open: usize,
    label_end: usize,
    end: usize,
    /// The destination, when it is one a terminal can open. A relative or
    /// non-http(s) destination leaves this `None`: the link still renders as
    /// its label, but carries no OSC 8, since a terminal hands the destination
    /// to the system opener and has no base to resolve it against.
    url: Option<String>,
}

/// Finds inline links in markdown source, skipping inline code spans and
/// fenced code blocks, where a link is literal text.
fn scan_links(text: &str) -> Vec<LinkSpan> {
    let mut spans = Vec::new();
    let mut in_fence = false;
    let mut region_start = 0usize;
    let mut pos = 0usize;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            if in_fence {
                in_fence = false;
                region_start = pos + line.len();
            } else {
                let region = text.get(region_start..pos).unwrap_or_default();
                scan_link_region(region, region_start, &mut spans);
                in_fence = true;
            }
        }
        pos += line.len();
    }
    if !in_fence {
        let region = text.get(region_start..).unwrap_or_default();
        scan_link_region(region, region_start, &mut spans);
    }
    spans
}

fn scan_link_region(region: &str, base: usize, spans: &mut Vec<LinkSpan>) {
    let b = region.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'`' => {
                let run = b[i..].iter().take_while(|&&c| c == b'`').count();
                let mut j = i + run;
                while j < b.len() {
                    if b[j] == b'`' && b[j..].iter().take_while(|&&c| c == b'`').count() == run {
                        j += run;
                        break;
                    }
                    j += 1;
                }
                i = j.max(i + run);
            }
            b'[' => {
                if let Some(span) = parse_link_at(region, i) {
                    i = span.end;
                    spans.push(LinkSpan {
                        open: span.open + base,
                        label_end: span.label_end + base,
                        end: span.end + base,
                        url: span.url,
                    });
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
}

fn parse_link_at(text: &str, open: usize) -> Option<LinkSpan> {
    let b = text.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < b.len() {
        match b[i] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            b'\n' => return None,
            _ => {}
        }
        i += 1;
    }
    if i >= b.len() || i + 1 >= b.len() || b[i + 1] != b'(' {
        return None;
    }
    let label_end = i;
    if label_end == open + 1 {
        return None;
    }
    let dest_start = i + 2;
    let mut j = dest_start;
    let mut parens = 1usize;
    while j < b.len() {
        match b[j] {
            b'(' => parens += 1,
            b')' => {
                parens -= 1;
                if parens == 0 {
                    break;
                }
            }
            b'\n' => return None,
            _ => {}
        }
        j += 1;
    }
    if j >= b.len() || j == dest_start {
        return None;
    }
    let destination = text.get(dest_start..j)?;
    let url = destination
        .split(|c: char| c.is_ascii_whitespace())
        .next()?;
    let url = (url.starts_with("http://") || url.starts_with("https://")).then(|| url.to_string());
    Some(LinkSpan {
        open,
        label_end,
        end: j + 1,
        url,
    })
}

enum AnsiSeg<'a> {
    Esc(&'a [u8]),
    Text(&'a [u8]),
}

const LINK_STYLE_OFF: &[u8] = b"\x1b[24;39m";

fn is_sgr(esc: &[u8]) -> bool {
    esc.starts_with(b"\x1b[") && esc.ends_with(b"m")
}

/// The style the theme puts on each link's destination, read out of bat's own
/// output. Every theme has an opinion about what a link looks like and spends
/// it on the URL, which is the run the rewrite drops, so the label inherits it
/// rather than keeping the colour of the `[]()` syntax around it.
fn destination_styles(captured: &[u8], spans: &[LinkSpan]) -> Vec<Option<Vec<u8>>> {
    let mut styles = vec![None; spans.len()];
    let mut current: Option<Vec<u8>> = None;
    let mut vis = 0usize;
    let mut si = 0usize;
    for seg in tokenize_ansi(captured) {
        match seg {
            AnsiSeg::Esc(e) if is_sgr(e) => current = Some(e.to_vec()),
            AnsiSeg::Esc(_) => {}
            AnsiSeg::Text(t) => {
                for _ in 0..t.len() {
                    if spans.get(si).is_some_and(|s| vis == s.label_end + 2) {
                        styles[si] = current.clone().filter(|c| c != b"\x1b[0m");
                        si += 1;
                    }
                    vis += 1;
                }
            }
        }
    }
    styles
}

fn tokenize_ansi(out: &[u8]) -> Vec<AnsiSeg<'_>> {
    let mut segs = Vec::new();
    let mut i = 0;
    while i < out.len() {
        if out[i] == 0x1b {
            let start = i;
            i += 1;
            if i < out.len() && out[i] == b'[' {
                i += 1;
                while i < out.len() && !(0x40..=0x7e).contains(&out[i]) {
                    i += 1;
                }
                i += 1;
            } else if i < out.len() && out[i] == b']' {
                i += 1;
                while i < out.len() {
                    if out[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if out[i] == 0x1b && i + 1 < out.len() && out[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            } else {
                i += 1;
            }
            segs.push(AnsiSeg::Esc(&out[start..i]));
        } else {
            let start = i;
            while i < out.len() && out[i] != 0x1b {
                i += 1;
            }
            segs.push(AnsiSeg::Text(&out[start..i]));
        }
    }
    segs
}

pub(super) fn strip_ansi(out: &[u8]) -> Vec<u8> {
    let mut plain = Vec::new();
    for seg in tokenize_ansi(out) {
        if let AnsiSeg::Text(t) = seg {
            plain.extend_from_slice(t);
        }
    }
    plain
}

/// Rewrites the links `scan_links` found in `source` into OSC 8 hyperlinks
/// inside bat's highlighted output. The rewrite stands on bat reproducing the
/// input byte-for-byte once escape sequences are stripped; on any mismatch
/// the captured bytes pass through unmodified rather than mangling the text.
fn rewrite_markdown_links(captured: &[u8], source: &str) -> Vec<u8> {
    let spans = scan_links(source);
    if spans.is_empty() || strip_ansi(captured) != source.as_bytes() {
        return captured.to_vec();
    }
    rewrite_links(captured, &spans)
}

/// Walks the captured bytes by visible-text offset: at `[` emit the OSC 8 open
/// with the URL (dropping the bracket), copy the label through wearing the
/// destination's style plus an underline, at `]` emit the OSC 8 close and drop
/// `](url)`. The style is re-asserted after every SGR inside the label, since
/// the theme's own colour runs end in a reset that would drop it mid-word.
fn rewrite_links(captured: &[u8], spans: &[LinkSpan]) -> Vec<u8> {
    let styles = destination_styles(captured, spans);
    let mut out = Vec::with_capacity(captured.len());
    let mut vis = 0usize;
    let mut si = 0usize;
    let mut drop_remaining = 0usize;
    let mut label_style: Option<&[u8]> = None;
    for seg in tokenize_ansi(captured) {
        match seg {
            AnsiSeg::Esc(e) => {
                out.extend_from_slice(e);
                if let (true, Some(style)) = (is_sgr(e), label_style) {
                    out.extend_from_slice(style);
                }
            }
            AnsiSeg::Text(t) => {
                let mut p = 0usize;
                while p < t.len() {
                    if drop_remaining > 0 {
                        let skip = drop_remaining.min(t.len() - p);
                        p += skip;
                        vis += skip;
                        drop_remaining -= skip;
                        continue;
                    }
                    let a = vis;
                    if let Some(s) = spans.get(si) {
                        if a == s.open {
                            if let Some(url) = &s.url {
                                out.extend_from_slice(b"\x1b]8;;");
                                out.extend_from_slice(url.as_bytes());
                                out.extend_from_slice(b"\x1b\\");
                            }
                            let style = styles.get(si).and_then(|s| s.as_deref()).unwrap_or(b"");
                            out.extend_from_slice(style);
                            label_style = Some(style);
                            p += 1;
                            vis += 1;
                            continue;
                        }
                        if a == s.label_end {
                            out.extend_from_slice(LINK_STYLE_OFF);
                            label_style = None;
                            if s.url.is_some() {
                                out.extend_from_slice(b"\x1b]8;;\x1b\\");
                            }
                            drop_remaining = s.end - s.label_end;
                            si += 1;
                            continue;
                        }
                    }
                    let boundary = match spans.get(si) {
                        Some(s) if s.open < a && a < s.label_end => s.label_end,
                        Some(s) => s.open,
                        None => usize::MAX,
                    };
                    let take = boundary.saturating_sub(a).clamp(1, t.len() - p);
                    out.extend_from_slice(&t[p..p + take]);
                    p += take;
                    vis += take;
                }
            }
        }
    }
    out
}

fn extract_markdown_table(content: &str) -> Option<(String, Vec<&str>, &str)> {
    let lines: Vec<&str> = content.lines().collect();

    // Track newline positions for safe slicing later
    let newline_indices: Vec<usize> = content
        .bytes()
        .enumerate()
        .filter_map(|(i, b)| if b == b'\n' { Some(i) } else { None })
        .collect();

    // Skip tables inside code blocks
    let mut in_code_block = false;
    let mut table_start = None;
    let mut table_end = None;

    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();

        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_code_block = !in_code_block;
            continue;
        }

        if in_code_block {
            continue;
        }

        if trimmed.starts_with('|') && trimmed.ends_with('|') {
            if table_start.is_none() {
                table_start = Some(i);
            }
            table_end = Some(i);
        } else if table_start.is_some() {
            break;
        }
    }

    let start = table_start?;
    let end = table_end?;

    // Need at least header + separator (2 rows minimum)
    if end < start + 1 {
        return None;
    }

    // Require separator to be the second row with proper format
    let separator_line = lines.get(start + 1)?;
    let is_valid_separator = separator_line.trim().starts_with('|')
        && separator_line.trim().ends_with('|')
        && separator_line
            .trim()
            .trim_matches('|')
            .split('|')
            .all(|cell| {
                let t = cell.trim();
                !t.is_empty() && t.chars().all(|c| c == '-' || c == ':' || c == ' ')
            });

    if !is_valid_separator {
        return None;
    }

    let before = lines[..start].join("\n");
    let before = if before.is_empty() {
        before
    } else {
        before + "\n"
    };
    let table = lines[start..=end].to_vec();

    let after = if end + 1 >= lines.len() {
        ""
    } else if let Some(&newline_pos) = newline_indices.get(end) {
        content.get(newline_pos + 1..).unwrap_or("")
    } else {
        ""
    };

    Some((before, table, after))
}

fn print_table(table_lines: &[&str], theme: Theme) {
    print_markdown_raw(&render_table(table_lines), theme);
}

fn render_table(table_lines: &[&str]) -> String {
    use comfy_table::{presets, Cell, CellAlignment, ContentArrangement, Table};

    let mut table = Table::new();
    table.set_content_arrangement(ContentArrangement::Dynamic);

    table.load_preset(presets::ASCII_MARKDOWN);

    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut alignments: Vec<CellAlignment> = Vec::new();
    let mut separator_idx = None;

    for (i, line) in table_lines.iter().enumerate() {
        let cells: Vec<String> = line
            .trim()
            .trim_matches('|')
            .split('|')
            .map(|s| s.trim().to_string())
            .collect();

        let is_separator = cells.iter().all(|c| {
            let t = c.trim();
            t.chars().all(|ch| ch == '-' || ch == ':') && t.contains('-')
        });
        if is_separator {
            separator_idx = Some(i);
            alignments = cells
                .iter()
                .map(|c| {
                    let t = c.trim();
                    if t.starts_with(':') && t.ends_with(':') {
                        CellAlignment::Center
                    } else if t.ends_with(':') {
                        CellAlignment::Right
                    } else {
                        CellAlignment::Left
                    }
                })
                .collect();
        } else {
            rows.push(cells);
        }
    }

    if separator_idx.is_none() && !rows.is_empty() {
        alignments = vec![CellAlignment::Left; rows[0].len()];
    }

    if let Some(header) = rows.first() {
        let header_cells: Vec<Cell> = header
            .iter()
            .enumerate()
            .map(|(i, text)| {
                let cell = Cell::new(text);
                if let Some(align) = alignments.get(i) {
                    cell.set_alignment(*align)
                } else {
                    cell
                }
            })
            .collect();
        table.set_header(header_cells);
    }

    for row in rows.iter().skip(1) {
        let cells: Vec<Cell> = row
            .iter()
            .enumerate()
            .map(|(i, text)| {
                let cell = Cell::new(text);
                if let Some(align) = alignments.get(i) {
                    cell.set_alignment(*align)
                } else {
                    cell
                }
            })
            .collect();
        table.add_row(cells);
    }

    table.to_string()
}

const INDENT: &str = "    ";

fn print_value_with_prefix(prefix: &String, value: &Value, debug: bool) {
    let prefix_width = measure_text_width(prefix.as_str());
    print!("{}", prefix);
    print_value(value, debug, prefix_width)
}

fn print_value(value: &Value, debug: bool, reserve_width: usize) {
    let max_width = Term::stdout()
        .size_checked()
        .map(|(_h, w)| (w as usize).saturating_sub(reserve_width));
    let show_full = get_show_full_tool_output();
    let formatted = match value {
        Value::String(s) => match (max_width, debug || show_full) {
            (Some(w), false) if s.len() > w => style(safe_truncate(s, w)),
            _ => style(s.to_string()),
        }
        .green(),
        Value::Number(n) => style(n.to_string()).yellow(),
        Value::Bool(b) => style(b.to_string()).yellow(),
        Value::Null => style("null".to_string()).dim(),
        _ => unreachable!(),
    };
    println!("{}", formatted);
}

fn print_params(value: &Option<JsonObject>, depth: usize, debug: bool) {
    let indent = INDENT.repeat(depth);

    if let Some(json_object) = value {
        for (key, val) in json_object.iter() {
            match val {
                Value::Object(obj) => {
                    println!("{}{}:", indent, style(key).dim());
                    print_params(&Some(obj.clone()), depth + 1, debug);
                }
                Value::Array(arr) => {
                    // Check if all items are simple values (not objects or arrays)
                    let all_simple = arr.iter().all(|item| {
                        matches!(
                            item,
                            Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null
                        )
                    });

                    if all_simple {
                        // Render inline for simple arrays, truncation will be handled by print_value if needed
                        let values: Vec<String> = arr
                            .iter()
                            .map(|item| match item {
                                Value::String(s) => s.clone(),
                                Value::Number(n) => n.to_string(),
                                Value::Bool(b) => b.to_string(),
                                Value::Null => "null".to_string(),
                                _ => unreachable!(),
                            })
                            .collect();
                        let joined_values = values.join(", ");
                        print_value_with_prefix(
                            &format!("{}{}: ", indent, style(key).dim()),
                            &Value::String(joined_values),
                            debug,
                        );
                    } else {
                        // Use the original multi-line format for complex arrays
                        println!("{}{}:", indent, style(key).dim());
                        for item in arr.iter() {
                            if let Value::Object(obj) = item {
                                println!("{}{}- ", indent, INDENT);
                                print_params(&Some(obj.clone()), depth + 2, debug);
                            } else {
                                println!("{}{}- {}", indent, INDENT, item);
                            }
                        }
                    }
                }
                _ => {
                    print_value_with_prefix(
                        &format!("{}{}: ", indent, style(key).dim()),
                        val,
                        debug,
                    );
                }
            }
        }
    }
}

fn shorten_path(path: &str, debug: bool) -> String {
    // In debug mode, return the full path
    if debug {
        return path.to_string();
    }

    let path = Path::new(path);

    // First try to convert to ~ if it's in home directory
    let home = etcetera::home_dir().ok();
    let path_str = if let Some(home) = home {
        if let Ok(stripped) = path.strip_prefix(home) {
            format!("~/{}", stripped.display())
        } else {
            path.display().to_string()
        }
    } else {
        path.display().to_string()
    };

    // If path is already short enough, return as is
    if path_str.len() <= 60 {
        return path_str;
    }

    let parts: Vec<_> = path_str.split('/').collect();

    // If we have 3 or fewer parts, return as is
    if parts.len() <= 3 {
        return path_str;
    }

    // Keep the first component (empty string before root / or ~) and last two components intact
    let mut shortened = vec![parts[0].to_string()];

    // Shorten middle components to their first letter
    for component in &parts[1..parts.len() - 2] {
        if !component.is_empty() {
            shortened.push(component.chars().next().unwrap_or('?').to_string());
        }
    }

    // Add the last two components
    shortened.push(parts[parts.len() - 2].to_string());
    shortened.push(parts[parts.len() - 1].to_string());

    shortened.join("/")
}

pub fn display_session_info(
    resume: bool,
    provider: &str,
    model: &str,
    session_id: &Option<String>,
) {
    set_terminal_title();

    let status = if resume {
        "resuming"
    } else if session_id.is_none() {
        "ephemeral"
    } else {
        "new session"
    };

    let model_display = model.to_string();

    let cwd_display = std::env::current_dir()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    // ASCII art goose with session info on the right
    println!();
    println!(
        "  {}  {} {} {} {} {}",
        style("  __( O)>").white(),
        style("●").green(),
        style(status).dim(),
        style("·").dim(),
        style(provider).dim(),
        style(&model_display).cyan(),
    );

    if let Some(id) = session_id {
        println!(
            "  {}  {} {} {}",
            style(r" \____)").white(),
            style(" ").dim(),
            style(id).dim(),
            style(format!("· {}", cwd_display)).dim(),
        );
    } else {
        println!(
            "  {}  {} {}",
            style(r" \____)").white(),
            style(" ").dim(),
            style(format!("  {}", cwd_display)).dim(),
        );
    }
    println!(
        "  {}  {}",
        style("   L L").white(),
        style("   goose is ready").white()
    );
}

fn set_terminal_title() {
    if !std::io::stdout().is_terminal() {
        return;
    }
    let dir_name = std::env::current_dir()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    // Sanitize: strip control characters (ESC, BEL, etc.) to prevent terminal escape injection
    let sanitized: String = dir_name.chars().filter(|c| !c.is_control()).collect();
    // OSC 0 sets the terminal window/tab title
    print!("\x1b]0;🪿 {}\x07", sanitized);
    let _ = std::io::stdout().flush();
}

pub fn display_banner(banners: &[String]) {
    for banner in banners {
        for line in banner.lines() {
            println!("{}", line);
        }
    }
}

pub fn display_context_usage(total_tokens: usize, context_limit: usize) {
    use console::style;

    if context_limit == 0 {
        println!(
            "  {}",
            style("context usage unavailable (context limit is 0)").dim()
        );
        return;
    }

    let percentage =
        (((total_tokens as f64 / context_limit as f64) * 100.0).round() as usize).min(100);

    let bar_width = 20;
    let filled = ((percentage as f64 / 100.0) * bar_width as f64).round() as usize;
    let empty = bar_width - filled.min(bar_width);

    let bar = format!("{}{}", "━".repeat(filled), "╌".repeat(empty));
    let colored_bar = if percentage < 50 {
        style(bar).green().dim()
    } else if percentage < 85 {
        style(bar).yellow()
    } else {
        style(bar).red()
    };

    fn format_tokens(n: usize) -> String {
        if n >= 1_000_000 {
            format!("{:.1}M", n as f64 / 1_000_000.0)
        } else if n >= 1_000 {
            format!("{:.0}k", n as f64 / 1_000.0)
        } else {
            n.to_string()
        }
    }

    println!(
        "  {} {} {}",
        colored_bar,
        style(format!("{}%", percentage)).dim(),
        style(format!(
            "{}/{}",
            format_tokens(total_tokens),
            format_tokens(context_limit)
        ))
        .dim(),
    );
}

fn estimate_cost_usd(provider: &str, model: &str, usage: &Usage) -> Option<f64> {
    let canonical_model = maybe_get_canonical_model(provider, model)?;
    canonical_model.cost.estimate_cost(usage)
}

/// Display cost information, if price data is available.
pub fn display_cost_usage(provider: &str, model: &str, usage: &Usage) {
    if let Some(cost) = estimate_cost_usd(provider, model, usage) {
        use console::style;
        let input_tokens = usage.input_tokens.unwrap_or(0);
        let output_tokens = usage.output_tokens.unwrap_or(0);
        let cache_read = usage.cache_read_input_tokens.unwrap_or(0);
        let cache_write = usage.cache_write_input_tokens.unwrap_or(0);

        let cache_breakdown = match (cache_read, cache_write) {
            (0, 0) => String::new(),
            (read, 0) => format!(" ({} cache read)", read),
            (0, write) => format!(" ({} cache write)", write),
            (read, write) => format!(" ({} cache read, {} cache write)", read, write),
        };

        eprintln!(
            "Cost: {} USD ({} tokens: in {}{}, out {})",
            style(format!("${:.4}", cost)).cyan(),
            input_tokens + output_tokens,
            input_tokens,
            cache_breakdown,
            output_tokens
        );
    }
}

pub struct McpSpinners {
    bars: HashMap<String, ProgressBar>,
    log_spinner: Option<ProgressBar>,
    shell_output_lines: VecDeque<String>,
    multi_bar: MultiProgress,
}

impl McpSpinners {
    pub fn new() -> Self {
        McpSpinners {
            bars: HashMap::new(),
            log_spinner: None,
            shell_output_lines: VecDeque::new(),
            multi_bar: MultiProgress::new(),
        }
    }

    pub fn log(&mut self, message: &str) {
        let spinner = self.log_spinner.get_or_insert_with(|| {
            let bar = self.multi_bar.add(
                ProgressBar::new_spinner()
                    .with_style(
                        ProgressStyle::with_template("{spinner:.green} {msg}")
                            .unwrap()
                            .tick_chars("⠋⠙⠚⠛⠓⠒⠊⠉"),
                    )
                    .with_message(message.to_string()),
            );
            bar.enable_steady_tick(Duration::from_millis(100));
            bar
        });

        spinner.set_message(message.to_string());
    }

    pub fn log_shell_output(&mut self, lines: Vec<String>, max_lines: usize) {
        let message = update_recent_lines(&mut self.shell_output_lines, lines, max_lines);
        if !message.is_empty() {
            self.log(&message);
        }
    }

    pub fn update(&mut self, token: &str, value: f64, total: Option<f64>, message: Option<&str>) {
        let bar = self.bars.entry(token.to_string()).or_insert_with(|| {
            if let Some(total) = total {
                self.multi_bar.add(
                    ProgressBar::new((total * 100_f64) as u64).with_style(
                        ProgressStyle::with_template("[{elapsed}] {bar:40} {pos:>3}/{len:3} {msg}")
                            .unwrap(),
                    ),
                )
            } else {
                self.multi_bar.add(ProgressBar::new_spinner())
            }
        });
        bar.set_position((value * 100_f64) as u64);
        if let Some(msg) = message {
            bar.set_message(msg.to_string());
        }
    }

    pub fn hide(&mut self) -> Result<(), Error> {
        self.bars.iter_mut().for_each(|(_, bar)| {
            bar.disable_steady_tick();
        });
        if let Some(spinner) = self.log_spinner.as_mut() {
            spinner.disable_steady_tick();
        }
        self.shell_output_lines.clear();
        self.multi_bar.clear()
    }
}

fn update_recent_lines(
    recent_lines: &mut VecDeque<String>,
    lines: impl IntoIterator<Item = String>,
    max_lines: usize,
) -> String {
    recent_lines.extend(lines);
    while recent_lines.len() > max_lines {
        recent_lines.pop_front();
    }
    recent_lines
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n  ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::env;

    #[test]
    fn recent_lines_accumulate_across_updates() {
        let mut recent_lines = VecDeque::new();
        let mut rendered = String::new();

        for line in ["one", "two", "three", "four"] {
            rendered = update_recent_lines(&mut recent_lines, [line.to_string()], 3);
        }

        assert_eq!(rendered, "two\n  three\n  four");
    }

    #[test]
    fn terminal_line_sanitizer_removes_escape_sequences_and_controls() {
        assert_eq!(
            sanitize_terminal_line(
                "\x1b[31mred\x1b[0m \x1b[2J\x1b[H\
                 \x1b]0;spoofed title\x07\
                 \x1b]52;c;Y2xpcGJvYXJk\x1b\\safe"
            ),
            "red safe"
        );
        assert_eq!(
            sanitize_terminal_line("before\x08after\x07\r\tvisible"),
            "beforeafter\tvisible"
        );
    }

    #[test]
    fn terminal_line_sanitizer_preserves_plain_unicode_text() {
        assert_eq!(
            sanitize_terminal_line("goose 🪿\t日本語"),
            "goose 🪿\t日本語"
        );
    }

    #[test]
    fn formats_subagent_tool_call_names() {
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "read"),
            "[subagent:42] read"
        );
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "developer__shell"),
            "[subagent:42] shell | developer"
        );
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "code_execution__execute_typescript"),
            "[subagent:42] execute_typescript | Code Mode"
        );
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "calendar__events__list"),
            "[subagent:42] events__list | calendar"
        );
    }

    #[test]
    fn test_short_paths_unchanged() {
        assert_eq!(shorten_path("/usr/bin", false), "/usr/bin");
        assert_eq!(shorten_path("/a/b/c", false), "/a/b/c");
        assert_eq!(shorten_path("file.txt", false), "file.txt");
    }

    #[test]
    fn test_debug_mode_returns_full_path() {
        assert_eq!(
            shorten_path("/very/long/path/that/would/normally/be/shortened", true),
            "/very/long/path/that/would/normally/be/shortened"
        );
    }

    #[test]
    fn test_home_directory_conversion() {
        // Save the current home dir
        let original_home = env::var("HOME").ok();

        // Set a test home directory
        env::set_var("HOME", "/Users/testuser");

        assert_eq!(
            shorten_path("/Users/testuser/documents/file.txt", false),
            "~/documents/file.txt"
        );

        // A path that starts similarly to home but isn't in home
        assert_eq!(
            shorten_path("/Users/testuser2/documents/file.txt", false),
            "/Users/testuser2/documents/file.txt"
        );

        // Restore the original home dir
        if let Some(home) = original_home {
            env::set_var("HOME", home);
        } else {
            env::remove_var("HOME");
        }
    }

    #[test]
    fn test_toggle_full_tool_output() {
        let initial = get_show_full_tool_output();

        let after_first_toggle = toggle_full_tool_output();
        assert_eq!(after_first_toggle, !initial);
        assert_eq!(get_show_full_tool_output(), after_first_toggle);

        let after_second_toggle = toggle_full_tool_output();
        assert_eq!(after_second_toggle, initial);
        assert_eq!(get_show_full_tool_output(), initial);
    }

    #[test]
    fn test_long_path_shortening() {
        assert_eq!(
            shorten_path(
                "/vvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvv/long/path/with/many/components/file.txt",
                false
            ),
            "/v/l/p/w/m/components/file.txt"
        );
    }

    #[test]
    fn test_get_credits_top_up_url_from_credits_notification() {
        let message = Message::assistant().with_system_notification_with_data(
            SystemNotificationType::CreditsExhausted,
            "Insufficient credits",
            json!({"top_up_url": "https://router.tetrate.ai/billing"}),
        );
        assert_eq!(
            get_credits_top_up_url(&message).as_deref(),
            Some("https://router.tetrate.ai/billing")
        );
    }

    #[test]
    fn test_get_credits_top_up_url_ignores_non_credits_notification() {
        let message = Message::assistant().with_system_notification_with_data(
            SystemNotificationType::InlineMessage,
            "hello",
            json!({"top_up_url": "https://router.tetrate.ai/billing"}),
        );
        assert_eq!(get_credits_top_up_url(&message), None);
    }

    fn env_with<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn hyperlink_mode_parses_explicit_on_off_and_defaults_to_auto() {
        assert_eq!(hyperlink_mode(Some("on")), HyperlinkMode::On);
        assert_eq!(hyperlink_mode(Some("TRUE")), HyperlinkMode::On);
        assert_eq!(hyperlink_mode(Some(" 1 ")), HyperlinkMode::On);
        assert_eq!(hyperlink_mode(Some("off")), HyperlinkMode::Off);
        assert_eq!(hyperlink_mode(Some("False")), HyperlinkMode::Off);
        assert_eq!(hyperlink_mode(Some("0")), HyperlinkMode::Off);
        assert_eq!(hyperlink_mode(Some("auto")), HyperlinkMode::Auto);
        assert_eq!(hyperlink_mode(Some("bogus")), HyperlinkMode::Auto);
        assert_eq!(hyperlink_mode(Some("")), HyperlinkMode::Auto);
        assert_eq!(hyperlink_mode(None), HyperlinkMode::Auto);
    }

    #[test]
    fn hyperlink_knob_overrides_detection_both_ways() {
        assert!(hyperlinks_enabled(Some("on"), |_| None));
        assert!(!hyperlinks_enabled(
            Some("off"),
            env_with(&[("TERM_PROGRAM", "ghostty")])
        ));
    }

    #[test]
    fn force_hyperlink_is_the_escape_hatch() {
        assert!(hyperlinks_enabled(
            None,
            env_with(&[("FORCE_HYPERLINK", "1")])
        ));
        assert!(!hyperlinks_enabled(
            None,
            env_with(&[("FORCE_HYPERLINK", "0"), ("TERM_PROGRAM", "ghostty")])
        ));
    }

    #[test]
    fn detection_recognizes_term_programs_with_osc8_support() {
        for term_program in [
            "ghostty",
            "iTerm.app",
            "WezTerm",
            "vscode",
            "Hyper",
            "Tabby",
            "terminology",
            "rio",
        ] {
            assert!(
                hyperlinks_enabled(None, env_with(&[("TERM_PROGRAM", term_program)])),
                "TERM_PROGRAM={term_program}"
            );
        }
    }

    #[test]
    fn detection_rejects_unknown_and_plain_term_programs() {
        for term_program in ["some-embedder", "Apple_Terminal", "tmux"] {
            assert!(
                !hyperlinks_enabled(None, env_with(&[("TERM_PROGRAM", term_program)])),
                "TERM_PROGRAM={term_program}"
            );
        }
        assert!(!hyperlinks_enabled(None, |_| None));
    }

    #[test]
    fn detection_uses_vte_version_konsole_windows_terminal_and_kitty() {
        assert!(hyperlinks_enabled(
            None,
            env_with(&[("VTE_VERSION", "5000")])
        ));
        assert!(!hyperlinks_enabled(
            None,
            env_with(&[("VTE_VERSION", "4999")])
        ));
        assert!(!hyperlinks_enabled(
            None,
            env_with(&[("VTE_VERSION", "not-a-number")])
        ));
        assert!(hyperlinks_enabled(
            None,
            env_with(&[("KONSOLE_VERSION", "1")])
        ));
        assert!(hyperlinks_enabled(
            None,
            env_with(&[("WT_SESSION", "guid")])
        ));
        assert!(hyperlinks_enabled(None, env_with(&[("DOMTERM", "1")])));
        assert!(hyperlinks_enabled(
            None,
            env_with(&[("TERM", "xterm-kitty")])
        ));
    }

    #[test]
    fn detection_recognizes_engine_terminfo_behind_an_unknown_embedder() {
        assert!(hyperlinks_enabled(
            None,
            env_with(&[("TERM", "xterm-ghostty"), ("TERM_PROGRAM", "some-embedder"),])
        ));
    }

    #[test]
    fn detection_recognizes_engine_shell_integration_when_term_is_rewritten() {
        assert!(hyperlinks_enabled(
            None,
            env_with(&[
                ("TERM", "xterm-256color"),
                ("TERM_PROGRAM", "some-embedder"),
                ("GHOSTTY_RESOURCES_DIR", "/Applications/E.app/ghostty"),
            ])
        ));
        assert!(hyperlinks_enabled(
            None,
            env_with(&[("GHOSTTY_BIN_DIR", "/Applications/E.app/Contents/MacOS")])
        ));
    }

    fn osc8_open(url: &str) -> Vec<u8> {
        format!("\x1b]8;;{url}\x1b\\").into_bytes()
    }

    const OSC8_CLOSE: &[u8] = b"\x1b]8;;\x1b\\";

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    #[test]
    fn scan_links_finds_inline_http_links() {
        let text = "See [the ticket](https://example.com/item/1) now.\n";
        let spans = scan_links(text);
        assert_eq!(spans.len(), 1);
        let span = &spans[0];
        assert_eq!(span.url.as_deref(), Some("https://example.com/item/1"));
        assert_eq!(
            text.get(span.open + 1..span.label_end).unwrap(),
            "the ticket"
        );
        assert_eq!(text.get(span.end - 1..span.end).unwrap(), ")");
    }

    #[test]
    fn scan_links_finds_multiple_links_in_order() {
        let text = "[one](http://a.com) mid [two](https://b.com/x_(y))\n";
        let urls: Vec<String> = scan_links(text).into_iter().flat_map(|s| s.url).collect();
        assert_eq!(urls, ["http://a.com", "https://b.com/x_(y)"]);
    }

    #[test]
    fn scan_links_finds_relative_destinations_but_gives_them_no_url() {
        for text in [
            "[Title](/item/601)",
            "[doc](guide.md)",
            "[mail](mailto:a@b.c)",
            "[anchor](#section)",
        ] {
            let spans = scan_links(text);
            assert_eq!(spans.len(), 1, "text={text}");
            assert_eq!(spans[0].url, None, "text={text}");
        }
    }

    #[test]
    fn scan_links_skips_code_spans_and_fenced_blocks() {
        let text = "`[not a link](https://example.com)` and [real](https://e.com)\n\
                    ```\n[fenced](https://example.com)\n```\n\
                    ~~~\n[also fenced](https://example.com)\n~~~\n\
                    [after](https://after.com)\n";
        let urls: Vec<String> = scan_links(text).into_iter().flat_map(|s| s.url).collect();
        assert_eq!(urls, ["https://e.com", "https://after.com"]);
    }

    #[test]
    fn scan_links_skips_empty_label_and_empty_destination() {
        assert!(scan_links("[](https://example.com)").is_empty());
        assert!(scan_links("[label]()").is_empty());
    }

    #[test]
    fn scan_links_uses_destination_before_optional_title() {
        let spans = scan_links("[label](https://example.com \"a title\")");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].url.as_deref(), Some("https://example.com"));
    }

    #[test]
    fn scan_links_handles_nested_brackets_in_label() {
        let text = "[a [b] c](https://example.com)";
        let spans = scan_links(text);
        assert_eq!(spans.len(), 1);
        assert_eq!(
            text.get(spans[0].open + 1..spans[0].label_end).unwrap(),
            "a [b] c"
        );
    }

    #[test]
    fn rewrite_links_emits_osc8_around_label_and_drops_source_syntax() {
        let source = "See [label](https://example.com) now.\n";
        // Synthetic highlighted stream: SGRs interleaved inside the label.
        let captured = b"See \x1b[1m[lab\x1b[0mel](https://example.com) now.\n";
        let spans = scan_links(source);
        let out = rewrite_links(captured, &spans);
        let mut expected = Vec::new();
        expected.extend_from_slice(b"See \x1b[1m");
        expected.extend_from_slice(&osc8_open("https://example.com"));
        expected.extend_from_slice(b"lab\x1b[0mel");
        expected.extend_from_slice(LINK_STYLE_OFF);
        expected.extend_from_slice(OSC8_CLOSE);
        expected.extend_from_slice(b" now.\n");
        assert_eq!(out, expected);
    }

    #[test]
    fn rewrite_links_dresses_the_label_in_the_destination_style() {
        let source = "[L](https://e.co)\n";
        // The theme styles the destination and not the label, as most do.
        let captured = b"\x1b[31m[L](\x1b[4;35mhttps://e.co\x1b[0m)\n";
        let spans = scan_links(source);
        let out = rewrite_links(captured, &spans);
        let mut expected = Vec::new();
        expected.extend_from_slice(b"\x1b[31m");
        expected.extend_from_slice(&osc8_open("https://e.co"));
        expected.extend_from_slice(b"\x1b[4;35m");
        expected.extend_from_slice(b"L");
        expected.extend_from_slice(LINK_STYLE_OFF);
        expected.extend_from_slice(OSC8_CLOSE);
        expected.extend_from_slice(b"\x1b[4;35m\x1b[0m\n");
        assert_eq!(out, expected);
    }

    #[test]
    fn rewrite_links_renders_a_relative_destination_without_osc8() {
        let source = "See [the guides](/docs/guides) now.\n";
        let captured = b"See \x1b[31m[the guides](/docs/guides)\x1b[0m now.\n";
        let spans = scan_links(source);
        let out = rewrite_links(captured, &spans);
        let mut expected = Vec::new();
        expected.extend_from_slice(b"See \x1b[31m");
        expected.extend_from_slice(b"\x1b[31m");
        expected.extend_from_slice(b"the guides");
        expected.extend_from_slice(LINK_STYLE_OFF);
        expected.extend_from_slice(b"\x1b[0m now.\n");
        assert_eq!(out, expected);
        assert!(find_subslice(&out, OSC8_CLOSE).is_none());
    }

    #[test]
    fn rewrite_links_handles_multiple_links() {
        let source = "[one](http://a.com) and [two](https://b.com)\n";
        let captured = b"\x1b[32m[one](http://a.com)\x1b[0m and [two](https://b.com)\n";
        let spans = scan_links(source);
        let out = rewrite_links(captured, &spans);
        let mut expected = Vec::new();
        expected.extend_from_slice(b"\x1b[32m");
        expected.extend_from_slice(&osc8_open("http://a.com"));
        expected.extend_from_slice(b"\x1b[32m");
        expected.extend_from_slice(b"one");
        expected.extend_from_slice(LINK_STYLE_OFF);
        expected.extend_from_slice(OSC8_CLOSE);
        expected.extend_from_slice(b"\x1b[0m and ");
        expected.extend_from_slice(&osc8_open("https://b.com"));
        expected.extend_from_slice(b"two");
        expected.extend_from_slice(LINK_STYLE_OFF);
        expected.extend_from_slice(OSC8_CLOSE);
        expected.extend_from_slice(b"\n");
        assert_eq!(out, expected);
    }

    #[test]
    fn rewritten_render_wraps_label_in_osc8_across_themes() {
        let source = "See [the ticket](https://example.com/item/1) now.\n";
        for theme in ["GitHub", "zenburn", "base16"] {
            let out = render_markdown_raw(source, theme, true);
            assert_eq!(strip_ansi(&out), b"See the ticket now.\n", "theme={theme}");
            let open = osc8_open("https://example.com/item/1");
            let open_pos = find_subslice(&out, &open)
                .unwrap_or_else(|| panic!("OSC 8 open missing, theme={theme}"));
            let close_pos = find_subslice(&out, OSC8_CLOSE)
                .unwrap_or_else(|| panic!("OSC 8 close missing, theme={theme}"));
            assert!(open_pos < close_pos, "theme={theme}");
            assert_eq!(
                strip_ansi(&out[open_pos + open.len()..close_pos]),
                b"the ticket",
                "theme={theme}"
            );
        }
    }

    #[test]
    fn rewritten_render_gives_the_label_the_theme_destination_style() {
        // Dracula and zenburn both style a link destination and leave the
        // label the colour of the surrounding syntax.
        for (theme, style) in [
            ("Dracula", b"\x1b[4;38;2;189;147;249m".as_slice()),
            ("zenburn", b"\x1b[4;38;2;64;128;160m".as_slice()),
        ] {
            let out = render_markdown_raw("[the ticket](https://e.co)\n", theme, true);
            let open = osc8_open("https://e.co");
            let open_pos = find_subslice(&out, &open).expect("OSC 8 open");
            let label = &out[open_pos + open.len()..];
            assert!(
                label.starts_with(style),
                "theme={theme} label did not open with the destination style"
            );
        }
    }

    #[test]
    fn render_with_hyperlinks_off_is_bat_output_unchanged() {
        let source = "See [the ticket](https://example.com/item/1) now.\n";
        let out = render_markdown_raw(source, "GitHub", false);
        assert_eq!(out, highlight_markdown(source, "GitHub"));
        assert_eq!(strip_ansi(&out), source.as_bytes());
        assert!(find_subslice(&out, b"\x1b]8;").is_none());
    }

    #[test]
    fn render_with_hyperlinks_on_but_no_links_is_bat_output_unchanged() {
        let source = "No links here, just **bold** text.\n";
        let out = render_markdown_raw(source, "GitHub", true);
        assert_eq!(out, highlight_markdown(source, "GitHub"));
        assert!(find_subslice(&out, b"\x1b]8;").is_none());
    }

    #[test]
    fn invariant_guard_passes_captured_bytes_through_on_mismatch() {
        let source = "See [label](https://example.com)\n";
        let captured: &[u8] = b"different visible text\n";
        assert_eq!(rewrite_markdown_links(captured, source), captured);
    }

    #[test]
    fn table_cell_links_are_rewritten_relative_ones_carry_no_osc8() {
        let lines = [
            "| Name | Link |",
            "| ---- | ---- |",
            "| rel | [Title](/item/601) |",
            "| abs | [doc](https://example.com) |",
        ];
        let table_str = render_table(&lines);
        let out = render_markdown_raw(&table_str, "GitHub", true);
        let stripped = String::from_utf8(strip_ansi(&out)).unwrap();
        assert!(!stripped.contains("[Title](/item/601)"));
        assert!(stripped.contains("Title"));
        assert!(!stripped.contains("[doc](https://example.com)"));
        assert!(stripped.contains("doc"));
        assert!(find_subslice(&out, &osc8_open("https://example.com")).is_some());
        assert!(find_subslice(&out, b"\x1b]8;;/item/601").is_none());
    }
}
