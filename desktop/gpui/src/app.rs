//! Root application state, event pump, and top-level layout.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::{
    div, prelude::*, px, AnyElement, Context, Entity, IntoElement, ParentElement, Render,
    ScrollHandle, SharedString, Styled, Subscription, Task, Window, WindowAppearance,
};
use serde_json::Value;

use crate::backend::{Backend, ChatFrame};
use crate::icons::icon;
use crate::style::{mono_family, ui_family, BODY_TEXT, MIN_HEIGHT, MIN_WIDTH, TITLEBAR_HEIGHT};
use crate::text_input::{EditorEvent, EditorStyle, TextEditor};
use crate::theme::{Theme, ThemeMode, PRESET_PALETTES};

#[derive(Clone, Debug, Default)]
pub struct StartupOptions {
    pub fixture: bool,
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub theme: Option<String>,
    pub mode: Option<String>,
    pub view: Option<String>,
    pub session: Option<String>,
    pub new_chat: bool,
    pub model_picker_open: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AppView {
    Chat,
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettingsTab {
    Appearance,
    General,
    Providers,
    Skills,
    Cron,
    Logs,
    Environment,
}

impl SettingsTab {
    pub(crate) const ALL: [SettingsTab; 7] = [
        SettingsTab::Appearance,
        SettingsTab::General,
        SettingsTab::Providers,
        SettingsTab::Skills,
        SettingsTab::Cron,
        SettingsTab::Logs,
        SettingsTab::Environment,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            SettingsTab::Appearance => "Appearance",
            SettingsTab::General => "General",
            SettingsTab::Providers => "Providers & Models",
            SettingsTab::Skills => "Skills",
            SettingsTab::Cron => "Cron",
            SettingsTab::Logs => "Logs",
            SettingsTab::Environment => "Environment",
        }
    }

    pub(crate) fn icon_path(self) -> &'static str {
        match self {
            SettingsTab::Appearance => "icons/sun.svg",
            SettingsTab::General => "icons/sliders.svg",
            SettingsTab::Providers => "icons/bot.svg",
            SettingsTab::Skills => "icons/terminal.svg",
            SettingsTab::Cron => "icons/clock.svg",
            SettingsTab::Logs => "icons/file.svg",
            SettingsTab::Environment => "icons/shield.svg",
        }
    }

    fn parse(name: &str) -> SettingsTab {
        match name.trim().to_ascii_lowercase().as_str() {
            "general" => SettingsTab::General,
            "providers" | "models" => SettingsTab::Providers,
            "skills" => SettingsTab::Skills,
            "cron" => SettingsTab::Cron,
            "logs" => SettingsTab::Logs,
            "environment" | "env" => SettingsTab::Environment,
            _ => SettingsTab::Appearance,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SessionRow {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) model: String,
    pub(crate) message_count: i64,
    pub(crate) last_active_at: i64,
}

impl SessionRow {
    fn from_value(value: &Value) -> Option<Self> {
        let id = value.get("id")?.as_str()?.to_owned();
        Some(Self {
            id,
            title: value
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            model: value
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            message_count: value
                .get("message_count")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            last_active_at: value
                .get("last_active_at")
                .or_else(|| value.get("last_active"))
                .and_then(Value::as_i64)
                .unwrap_or(0),
        })
    }

    pub(crate) fn display_title(&self) -> String {
        let title = self.title.trim();
        if title.is_empty() {
            "Untitled".to_owned()
        } else {
            title.to_owned()
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ToolCallItem {
    pub(crate) name: String,
    pub(crate) arguments: String,
}

#[derive(Clone, Debug)]
pub(crate) struct UiMessage {
    pub(crate) role: String,
    pub(crate) content: String,
    pub(crate) tool_name: Option<String>,
    pub(crate) tool_calls: Vec<ToolCallItem>,
}

impl UiMessage {
    fn from_value(value: &Value) -> Option<Self> {
        let role = value.get("role")?.as_str()?.to_owned();
        let content = match value.get("content") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => serde_json::to_string(other).unwrap_or_default(),
        };
        let tool_name = value
            .get("tool_name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let tool_calls = value
            .get("tool_calls")
            .and_then(parse_tool_calls)
            .unwrap_or_default();
        Some(Self {
            role,
            content,
            tool_name,
            tool_calls,
        })
    }
}

fn parse_tool_calls(value: &Value) -> Option<Vec<ToolCallItem>> {
    let array = value.as_array()?;
    let mut calls = Vec::new();
    for entry in array {
        let function = entry.get("function").unwrap_or(entry);
        let name = function
            .get("name")
            .or_else(|| entry.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_owned();
        let arguments = match function.get("arguments").or_else(|| entry.get("arguments")) {
            Some(Value::String(text)) => text.clone(),
            Some(other) => serde_json::to_string(other).unwrap_or_default(),
            None => String::new(),
        };
        calls.push(ToolCallItem { name, arguments });
    }
    Some(calls)
}

#[derive(Clone, Debug)]
pub(crate) struct LiveToolCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: String,
    pub(crate) result: Option<String>,
    pub(crate) is_error: bool,
    pub(crate) pending: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct ProviderRow {
    pub(crate) slug: String,
    pub(crate) name: String,
    pub(crate) models: Vec<String>,
    pub(crate) authenticated: bool,
    pub(crate) key_env: String,
}

#[derive(Clone, Debug)]
pub(crate) struct ModelOptions {
    pub(crate) provider: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) providers: Vec<ProviderRow>,
}

impl ModelOptions {
    fn from_value(value: &Value) -> Self {
        let mut providers = Vec::new();
        for row in value
            .get("providers")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
        {
            let slug = row
                .get("slug")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if slug.is_empty() {
                continue;
            }
            let name = row
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&slug)
                .to_owned();
            let models = row
                .get("models")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let key_env = row
                .get("key_env")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            providers.push(ProviderRow {
                slug,
                name,
                models,
                authenticated: row
                    .get("authenticated")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                key_env,
            });
        }
        Self {
            provider: value
                .get("provider")
                .and_then(Value::as_str)
                .map(str::to_owned),
            model: value
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned),
            providers,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Attachment {
    pub(crate) name: String,
    pub(crate) size: u64,
}

pub(crate) enum UiEvent {
    Sessions(Result<Value, String>),
    Messages {
        session_id: String,
        result: Result<Value, String>,
    },
    Chat(ChatFrame),
    ChatFinished {
        session_id: String,
        result: Result<Value, String>,
    },
    Models(Result<Value, String>),
    ModelSet {
        provider: String,
        model: String,
        result: Result<Value, String>,
    },
    Status(Result<Value, String>),
    Config(Result<Value, String>),
    ConfigSaved(Result<Value, String>),
    Skills(Result<Value, String>),
    Cron(Result<Value, String>),
    Logs(Result<Value, String>),
    Env(Result<Value, String>),
    EnvMutated(Result<Value, String>),
    EnvRevealed {
        key: String,
        result: Result<Value, String>,
    },
    Uploaded {
        name: String,
        result: Result<Value, String>,
    },
}

pub struct HermexApp {
    pub(crate) backend: Backend,
    pub(crate) tx: tokio::sync::mpsc::UnboundedSender<UiEvent>,
    pub(crate) theme: Theme,
    pub(crate) theme_preset: String,
    pub(crate) theme_mode: ThemeMode,
    pub(crate) system_dark: bool,
    pub(crate) view: AppView,
    pub(crate) settings_tab: SettingsTab,
    // Sessions / transcript.
    pub(crate) sessions: Vec<SessionRow>,
    pub(crate) sessions_loaded: bool,
    pub(crate) sessions_error: Option<String>,
    pub(crate) current_session_id: Option<String>,
    pub(crate) messages: Vec<UiMessage>,
    pub(crate) messages_loading: bool,
    pub(crate) messages_error: Option<String>,
    auto_open_session: Option<String>,
    // Streaming turn.
    pub(crate) streaming: bool,
    pub(crate) pending_finish: bool,
    pub(crate) stream_text: String,
    pub(crate) stream_reasoning: String,
    pub(crate) stream_calls: Vec<LiveToolCall>,
    pub(crate) stream_error: Option<String>,
    pub(crate) stream_session_id: Option<String>,
    chat_handle: Option<tokio::task::JoinHandle<()>>,
    // Composer.
    pub(crate) composer: Entity<TextEditor>,
    pub(crate) attachments: Vec<Attachment>,
    pub(crate) upload_in_flight: usize,
    pub(crate) composer_error: Option<String>,
    // Model picker.
    pub(crate) model_picker_open: bool,
    pub(crate) model_options: Option<ModelOptions>,
    pub(crate) model_error: Option<String>,
    pub(crate) active_model: String,
    // Settings data.
    pub(crate) settings_loaded: bool,
    pub(crate) config: Option<Value>,
    pub(crate) config_editor: Entity<TextEditor>,
    pub(crate) config_status: Option<String>,
    config_preserve_status: bool,
    pub(crate) env_vars: Option<Vec<String>>,
    pub(crate) env_revealed: HashMap<String, String>,
    pub(crate) env_error: Option<String>,
    pub(crate) env_new_key: Entity<TextEditor>,
    pub(crate) env_new_value: Entity<TextEditor>,
    pub(crate) skills: Option<Vec<Value>>,
    pub(crate) cron_jobs: Option<Vec<Value>>,
    pub(crate) logs: Option<Value>,
    pub(crate) general_status: Option<String>,
    // Status line.
    pub(crate) profile_name: String,
    pub(crate) version: String,
    pub(crate) provider_configured: bool,
    pub(crate) status_loaded: bool,
    // Scroll + tasks.
    pub(crate) scroll: ScrollHandle,
    last_scroll_key: (usize, usize),
    _pump: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl HermexApp {
    pub fn new(
        backend: Backend,
        options: StartupOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let system_dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        let (saved_preset, saved_mode) = load_ui_prefs(&backend);
        let theme_preset = options
            .theme
            .clone()
            .filter(|name| PRESET_PALETTES.iter().any(|entry| entry.name == name))
            .unwrap_or(saved_preset);
        let theme_mode = options
            .mode
            .as_deref()
            .map(ThemeMode::from_str)
            .unwrap_or(saved_mode);
        let theme = Theme::resolve(&theme_preset, theme_mode, system_dark);

        let composer_style = editor_style(&theme, false, 13.5, 21.0);
        let composer = cx
            .new(|cx| TextEditor::new("Message Hermex\u{2026}", true, px(72.), composer_style, cx));
        let mono_style = editor_style(&theme, true, 12.0, 18.0);
        let config_editor = cx.new(|cx| {
            TextEditor::new(
                "{\n  \"model\": {}\n}",
                true,
                px(360.),
                mono_style.clone(),
                cx,
            )
        });
        let env_new_key =
            cx.new(|cx| TextEditor::new("ENV_KEY", false, px(24.), mono_style.clone(), cx));
        let env_new_value = cx.new(|cx| TextEditor::new("value", false, px(24.), mono_style, cx));

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
        let pump = cx.spawn(async move |this, cx| {
            while let Some(event) = rx.recv().await {
                if this
                    .update(cx, |this, cx| this.handle_ui_event(event, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        let view = match options.view.as_deref() {
            Some(value) if value.starts_with("settings") => AppView::Settings,
            _ => AppView::Chat,
        };
        let settings_tab = options
            .view
            .as_deref()
            .and_then(|value| value.split_once(':'))
            .map(|(_, tab)| SettingsTab::parse(tab))
            .unwrap_or(SettingsTab::Appearance);

        let subscription = cx.subscribe_in(&composer, window, |this, _, event, window, cx| {
            if matches!(event, EditorEvent::Submit) {
                this.send_message(window, cx);
            }
        });
        let appearance_subscription = cx.observe_window_appearance(window, |this, window, cx| {
            let system_dark = matches!(
                window.appearance(),
                WindowAppearance::Dark | WindowAppearance::VibrantDark
            );
            if this.system_dark != system_dark {
                this.system_dark = system_dark;
                if this.theme_mode == ThemeMode::System {
                    let preset = this.theme_preset.clone();
                    this.apply_theme(preset, ThemeMode::System, window, cx);
                } else {
                    cx.notify();
                }
            }
        });

        let app = Self {
            profile_name: backend.profile_name().to_owned(),
            version: String::new(),
            provider_configured: false,
            status_loaded: false,
            backend,
            tx,
            theme,
            theme_preset,
            theme_mode,
            system_dark,
            view,
            settings_tab,
            sessions: Vec::new(),
            sessions_loaded: false,
            sessions_error: None,
            current_session_id: None,
            messages: Vec::new(),
            messages_loading: false,
            messages_error: None,
            auto_open_session: if options.new_chat {
                None
            } else {
                options.session.clone()
            },
            streaming: false,
            pending_finish: false,
            stream_text: String::new(),
            stream_reasoning: String::new(),
            stream_calls: Vec::new(),
            stream_error: None,
            stream_session_id: None,
            chat_handle: None,
            composer,
            attachments: Vec::new(),
            upload_in_flight: 0,
            composer_error: None,
            model_picker_open: options.model_picker_open,
            model_options: None,
            model_error: None,
            active_model: String::new(),
            settings_loaded: false,
            config: None,
            config_editor,
            config_status: None,
            config_preserve_status: false,
            env_vars: None,
            env_revealed: HashMap::new(),
            env_error: None,
            env_new_key,
            env_new_value,
            skills: None,
            cron_jobs: None,
            logs: None,
            general_status: None,
            scroll: ScrollHandle::new(),
            last_scroll_key: (0, 0),
            _pump: pump,
            _subscriptions: vec![subscription, appearance_subscription],
        };
        app.load_sessions();
        app.load_status();
        app.load_model_options();
        if app.view == AppView::Settings {
            app.load_settings();
        }
        app
    }

    // ----------------------------------------------------------------- async loaders

    pub(crate) fn spawn_get<F>(&self, path: impl Into<String>, map: F)
    where
        F: FnOnce(Result<Value, String>) -> UiEvent + Send + 'static,
    {
        let backend = self.backend.clone();
        let tx = self.tx.clone();
        let path = path.into();
        self.backend.runtime().spawn(async move {
            let result = backend.get(&path).await;
            let _ = tx.send(map(result));
        });
    }

    fn spawn_write<F>(&self, method: &'static str, path: impl Into<String>, body: Value, map: F)
    where
        F: FnOnce(Result<Value, String>) -> UiEvent + Send + 'static,
    {
        let backend = self.backend.clone();
        let tx = self.tx.clone();
        let path = path.into();
        self.backend.runtime().spawn(async move {
            let result = backend.request(method, &path, Some(body)).await;
            let _ = tx.send(map(result));
        });
    }

    pub(crate) fn load_sessions(&self) {
        self.spawn_get("/api/sessions?order=recent&limit=50", UiEvent::Sessions);
    }

    pub(crate) fn load_status(&self) {
        self.spawn_get("/api/status", UiEvent::Status);
    }

    pub(crate) fn load_model_options(&self) {
        self.spawn_get("/api/model/options", UiEvent::Models);
    }

    pub(crate) fn load_env(&self) {
        self.spawn_get("/api/env", UiEvent::Env);
    }

    pub(crate) fn load_settings(&self) {
        self.spawn_get("/api/config", UiEvent::Config);
        self.load_env();
        self.spawn_get("/api/skills", UiEvent::Skills);
        self.spawn_get("/api/cron/jobs", UiEvent::Cron);
        self.spawn_get("/api/logs", UiEvent::Logs);
    }

    pub(crate) fn load_session_messages(&self, session_id: &str) {
        self.spawn_get(format!("/api/sessions/{session_id}?limit=500"), {
            let session_id = session_id.to_owned();
            move |result| UiEvent::Messages { session_id, result }
        });
    }

    pub(crate) fn load_config(&self) {
        self.spawn_get("/api/config", UiEvent::Config);
    }

    // ----------------------------------------------------------------- actions

    pub(crate) fn select_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if self.streaming {
            self.abort_stream();
        }
        self.current_session_id = Some(session_id.clone());
        self.messages.clear();
        self.messages_loading = true;
        self.messages_error = None;
        self.view = AppView::Chat;
        self.model_picker_open = false;
        self.reset_stream();
        self.load_session_messages(&session_id);
        cx.notify();
    }

    pub(crate) fn new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.streaming {
            self.abort_stream();
        }
        self.current_session_id = None;
        self.messages.clear();
        self.messages_loading = false;
        self.messages_error = None;
        self.view = AppView::Chat;
        self.model_picker_open = false;
        self.reset_stream();
        let composer = self.composer.clone();
        cx.focus_view(&composer, window);
        cx.notify();
    }

    fn reset_stream(&mut self) {
        self.streaming = false;
        self.pending_finish = false;
        self.stream_text.clear();
        self.stream_reasoning.clear();
        self.stream_calls.clear();
        self.stream_error = None;
        self.stream_session_id = None;
        self.chat_handle = None;
    }

    fn abort_stream(&mut self) {
        if let Some(handle) = self.chat_handle.take() {
            handle.abort();
        }
        self.streaming = false;
        self.pending_finish = false;
    }

    pub(crate) fn stop_streaming(&mut self, cx: &mut Context<Self>) {
        self.abort_stream();
        self.stream_text.clear();
        self.stream_reasoning.clear();
        self.stream_calls.clear();
        self.stream_error = None;
        self.stream_session_id = None;
        if let Some(session_id) = self.current_session_id.clone() {
            self.load_session_messages(&session_id);
        }
        cx.notify();
    }

    pub(crate) fn send_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.streaming || self.pending_finish {
            return;
        }
        let mut message = self.composer.read(cx).content().trim().to_owned();
        if message.is_empty() && self.attachments.is_empty() {
            return;
        }
        if !self.attachments.is_empty() {
            let files: Vec<String> = self
                .attachments
                .iter()
                .map(|attachment| format!("[Attached file: {}]", attachment.name))
                .collect();
            if message.is_empty() {
                message = format!("Please review the attached file(s):\n{}", files.join("\n"));
            } else {
                message.push_str("\n\n");
                message.push_str(&files.join("\n"));
            }
        }
        self.composer
            .update(cx, |editor, cx| editor.reset(window, cx));
        self.attachments.clear();
        self.composer_error = None;
        self.model_picker_open = false;

        self.messages.push(UiMessage {
            role: "user".to_owned(),
            content: message.clone(),
            tool_name: None,
            tool_calls: Vec::new(),
        });
        self.streaming = true;
        self.pending_finish = false;
        self.stream_text.clear();
        self.stream_reasoning.clear();
        self.stream_calls.clear();
        self.stream_error = None;
        self.stream_session_id = None;
        self.messages_error = None;

        let (frame_tx, mut frame_rx) = tokio::sync::mpsc::unbounded_channel::<ChatFrame>();
        let ui_tx = self.tx.clone();
        self.backend.runtime().spawn(async move {
            while let Some(frame) = frame_rx.recv().await {
                if ui_tx.send(UiEvent::Chat(frame)).is_err() {
                    break;
                }
            }
        });
        let handle = self
            .backend
            .spawn_chat(self.current_session_id.clone(), message, frame_tx);
        self.chat_handle = Some(handle);
        self.scroll.scroll_to_bottom();
        cx.notify();
    }

    pub(crate) fn pick_attachment(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        // Headless test hook: bypass the native file chooser (which needs a
        // desktop portal) and run the exact same upload path for one path.
        let direct_path = std::env::var_os("HERMEX_GPUI_ATTACH_PATH").map(std::path::PathBuf::from);
        let receiver = if direct_path.is_none() {
            Some(cx.prompt_for_paths(gpui::PathPromptOptions {
                files: true,
                directories: false,
                multiple: true,
                prompt: Some(SharedString::from("Attach files")),
            }))
        } else {
            None
        };
        let backend = self.backend.clone();
        let tx = self.tx.clone();
        cx.spawn(async move |_this, _cx| {
            let paths = match (direct_path, receiver) {
                (Some(path), _) => vec![path],
                (None, Some(receiver)) => match receiver.await {
                    Ok(Ok(Some(paths))) => paths,
                    _ => return,
                },
                (None, None) => return,
            };
            for path in paths {
                let Some(name) = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
                else {
                    continue;
                };
                let Ok(bytes) = std::fs::read(&path) else {
                    let _ = tx.send(UiEvent::Uploaded {
                        name,
                        result: Err(format!("Could not read {}", path.display())),
                    });
                    continue;
                };
                let backend_for_task = backend.clone();
                let runtime = backend.runtime().handle().clone();
                let tx = tx.clone();
                let name_for_upload = name.clone();
                runtime.spawn(async move {
                    let result = backend_for_task.upload_file(&name_for_upload, bytes).await;
                    let _ = tx.send(UiEvent::Uploaded { name, result });
                });
            }
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn remove_attachment(&mut self, name: &str, cx: &mut Context<Self>) {
        self.attachments
            .retain(|attachment| attachment.name != name);
        cx.notify();
    }

    pub(crate) fn set_model(&mut self, provider: String, model: String, cx: &mut Context<Self>) {
        self.spawn_write(
            "POST",
            "/api/model/set",
            serde_json::json!({ "scope": "main", "provider": provider, "model": model }),
            {
                let provider = provider.clone();
                let model = model.clone();
                move |result| UiEvent::ModelSet {
                    provider,
                    model,
                    result,
                }
            },
        );
        self.model_error = None;
        cx.notify();
    }

    pub(crate) fn apply_theme(
        &mut self,
        preset: String,
        mode: ThemeMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let system_dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        self.theme_preset = preset;
        self.theme_mode = mode;
        self.system_dark = system_dark;
        self.theme = Theme::resolve(&self.theme_preset, self.theme_mode, self.system_dark);
        let ui_style = editor_style(&self.theme, false, 13.5, 21.0);
        let mono_style = editor_style(&self.theme, true, 12.0, 18.0);
        self.composer
            .update(cx, |editor, cx| editor.set_style(ui_style, cx));
        self.config_editor
            .update(cx, |editor, cx| editor.set_style(mono_style.clone(), cx));
        self.env_new_key
            .update(cx, |editor, cx| editor.set_style(mono_style.clone(), cx));
        self.env_new_value
            .update(cx, |editor, cx| editor.set_style(mono_style, cx));
        save_ui_prefs(&self.backend, &self.theme_preset, self.theme_mode);
        cx.notify();
    }

    pub(crate) fn save_config(&mut self, cx: &mut Context<Self>) {
        let text = self.config_editor.read(cx).content().to_owned();
        match serde_json::from_str::<Value>(&text) {
            Ok(value) if value.is_object() => {
                self.config_status = Some("Saving\u{2026}".to_owned());
                self.spawn_write(
                    "PUT",
                    "/api/config",
                    serde_json::json!({ "config": value }),
                    UiEvent::ConfigSaved,
                );
            }
            Ok(_) => {
                self.config_status = Some("Config root must be a JSON object".to_owned());
            }
            Err(error) => {
                self.config_status = Some(format!("Invalid JSON: {error}"));
            }
        }
        cx.notify();
    }

    pub(crate) fn reveal_env(&mut self, key: String, cx: &mut Context<Self>) {
        if self.env_revealed.contains_key(&key) {
            self.env_revealed.remove(&key);
            cx.notify();
            return;
        }
        let backend = self.backend.clone();
        let tx = self.tx.clone();
        self.backend.runtime().spawn(async move {
            let result = backend
                .post("/api/env/reveal", serde_json::json!({ "key": key }))
                .await;
            let _ = tx.send(UiEvent::EnvRevealed {
                key: key.clone(),
                result,
            });
        });
        cx.notify();
    }

    pub(crate) fn save_env(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.env_new_key.read(cx).content().trim().to_owned();
        let value = self.env_new_value.read(cx).content().trim().to_owned();
        if key.is_empty() {
            self.env_error = Some("Key is required".to_owned());
            cx.notify();
            return;
        }
        self.env_error = None;
        self.env_new_key
            .update(cx, |editor, cx| editor.reset(window, cx));
        self.env_new_value
            .update(cx, |editor, cx| editor.reset(window, cx));
        self.spawn_write(
            "PUT",
            "/api/env",
            serde_json::json!({ "key": key, "value": value }),
            UiEvent::EnvMutated,
        );
        cx.notify();
    }

    pub(crate) fn delete_env(&mut self, key: String, cx: &mut Context<Self>) {
        self.env_revealed.remove(&key);
        self.spawn_write(
            "DELETE",
            "/api/env",
            serde_json::json!({ "key": key }),
            UiEvent::EnvMutated,
        );
        cx.notify();
    }

    // ----------------------------------------------------------------- event pump

    fn handle_ui_event(&mut self, event: UiEvent, cx: &mut Context<Self>) {
        match event {
            UiEvent::Sessions(Ok(value)) => {
                let rows: Vec<SessionRow> = value
                    .get("sessions")
                    .and_then(Value::as_array)
                    .map(|items| items.iter().filter_map(SessionRow::from_value).collect())
                    .unwrap_or_default();
                self.sessions = rows;
                self.sessions_loaded = true;
                self.sessions_error = None;
                if let Some(target) = self.auto_open_session.take() {
                    let session_id = if target == "first" || target == "latest" {
                        self.sessions
                            .iter()
                            .find(|row| row.message_count > 0)
                            .or_else(|| self.sessions.first())
                            .map(|row| row.id.clone())
                    } else {
                        Some(target)
                    };
                    if let Some(session_id) = session_id {
                        let picker_open = self.model_picker_open;
                        self.select_session(session_id, cx);
                        self.model_picker_open = picker_open;
                    }
                }
            }
            UiEvent::Sessions(Err(error)) => {
                self.sessions_loaded = true;
                self.sessions_error = Some(error);
            }
            UiEvent::Messages { session_id, result } => {
                if self.current_session_id.as_deref() != Some(session_id.as_str()) {
                    return;
                }
                self.messages_loading = false;
                match result {
                    Ok(value) => {
                        self.messages = parse_messages(&value);
                        self.messages_error = None;
                        self.scroll.scroll_to_bottom();
                    }
                    Err(error) => {
                        self.messages_error = Some(error);
                    }
                }
            }
            UiEvent::Chat(frame) => {
                self.handle_chat_frame(frame);
            }
            UiEvent::ChatFinished { session_id, result } => {
                self.pending_finish = false;
                if self.current_session_id.as_deref() == Some(session_id.as_str()) {
                    match result {
                        Ok(value) => {
                            self.messages = parse_messages(&value);
                            self.messages_error = None;
                            self.stream_text.clear();
                            self.stream_reasoning.clear();
                            self.stream_calls.clear();
                            self.stream_error = None;
                            self.scroll.scroll_to_bottom();
                        }
                        Err(error) => {
                            self.messages_error = Some(error);
                        }
                    }
                }
            }
            UiEvent::Models(Ok(value)) => {
                let options = ModelOptions::from_value(&value);
                self.active_model = options
                    .model
                    .clone()
                    .or_else(|| {
                        options
                            .providers
                            .iter()
                            .flat_map(|provider| provider.models.first().cloned())
                            .next()
                    })
                    .unwrap_or_else(|| "Select model".to_owned());
                self.model_options = Some(options);
                self.model_error = None;
            }
            UiEvent::Models(Err(error)) => {
                self.model_error = Some(error);
            }
            UiEvent::ModelSet {
                provider,
                model,
                result,
            } => match result {
                Ok(_) => {
                    self.active_model = model;
                    self.model_picker_open = false;
                    self.model_error = None;
                    if let Some(options) = self.model_options.as_mut() {
                        options.provider = Some(provider);
                        options.model = Some(self.active_model.clone());
                    }
                }
                Err(error) => {
                    self.model_error = Some(error);
                }
            },
            UiEvent::Status(Ok(value)) => {
                self.status_loaded = true;
                if let Some(profile) = value.get("profile").and_then(Value::as_str) {
                    self.profile_name = profile.to_owned();
                }
                if let Some(version) = value.get("version").and_then(Value::as_str) {
                    self.version = version.to_owned();
                }
                self.provider_configured = value
                    .get("provider_configured")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            }
            UiEvent::Status(Err(_)) => {
                self.status_loaded = true;
            }
            UiEvent::Config(Ok(value)) => {
                let pretty = serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".into());
                self.config = Some(value);
                // The reload triggered after a successful save must not wipe
                // the "Saved" confirmation before the user can read it.
                if !std::mem::take(&mut self.config_preserve_status) {
                    self.config_status = None;
                }
                self.config_editor
                    .update(cx, |editor, cx| editor.set_text(pretty, cx));
                self.settings_loaded = true;
            }
            UiEvent::Config(Err(error)) => {
                self.config_preserve_status = false;
                self.config_status = Some(format!("Failed to load config: {error}"));
            }
            UiEvent::ConfigSaved(Ok(_)) => {
                self.config_status = Some("Saved".to_owned());
                self.config_preserve_status = true;
                self.load_config();
            }
            UiEvent::ConfigSaved(Err(error)) => {
                self.config_status = Some(format!("Save failed: {error}"));
            }
            UiEvent::Skills(Ok(value)) => {
                self.skills = Some(value.as_array().cloned().unwrap_or_default());
            }
            UiEvent::Skills(Err(error)) => {
                self.general_status = Some(format!("Skills failed to load: {error}"));
                self.skills = Some(Vec::new());
            }
            UiEvent::Cron(Ok(value)) => {
                self.cron_jobs = Some(value.as_array().cloned().unwrap_or_default());
            }
            UiEvent::Cron(Err(_)) => {
                self.cron_jobs = Some(Vec::new());
            }
            UiEvent::Logs(Ok(value)) => {
                self.logs = Some(value);
            }
            UiEvent::Logs(Err(error)) => {
                self.logs = Some(serde_json::json!({ "file": "", "lines": [], "error": error }));
            }
            UiEvent::Env(Ok(value)) => {
                let mut keys: Vec<String> = value
                    .as_object()
                    .map(|map| map.keys().cloned().collect())
                    .unwrap_or_default();
                keys.sort();
                self.env_vars = Some(keys);
                self.env_error = None;
            }
            UiEvent::Env(Err(error)) => {
                self.env_error = Some(error);
            }
            UiEvent::EnvMutated(Ok(_)) => {
                self.env_error = None;
                self.load_env();
            }
            UiEvent::EnvMutated(Err(error)) => {
                self.env_error = Some(error);
            }
            UiEvent::EnvRevealed { key, result } => match result {
                Ok(value) => {
                    if let Some(secret) = value.get("value").and_then(Value::as_str) {
                        self.env_revealed.insert(key, secret.to_owned());
                    }
                }
                Err(error) => {
                    self.env_error = Some(error);
                }
            },
            UiEvent::Uploaded { name, result } => {
                self.upload_in_flight = self.upload_in_flight.saturating_sub(1);
                match result {
                    Ok(value) => {
                        // The upload endpoint returns its generated storage key
                        // as `name`; the composer chip keeps the user's filename.
                        self.attachments.push(Attachment {
                            name,
                            size: value.get("size").and_then(Value::as_u64).unwrap_or(0),
                        });
                        self.composer_error = None;
                    }
                    Err(error) => {
                        self.composer_error = Some(error);
                    }
                }
            }
        }
        cx.notify();
    }

    fn handle_chat_frame(&mut self, frame: ChatFrame) {
        let data = &frame.data;
        match frame.event.as_str() {
            "delta" => {
                append_text_field(data, &mut self.stream_text);
            }
            "reasoning" | "thinking" => {
                append_text_field(data, &mut self.stream_reasoning);
            }
            "tool_start" | "tool_call" => {
                let name = data
                    .get("name")
                    .or_else(|| data.get("tool"))
                    .or_else(|| data.get("tool_name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_owned();
                let id = data
                    .get("id")
                    .or_else(|| data.get("call_id"))
                    .or_else(|| data.get("tool_call_id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("call-{}", self.stream_calls.len()));
                let arguments = match data
                    .get("arguments")
                    .or_else(|| data.get("args"))
                    .or_else(|| data.get("input"))
                {
                    Some(Value::String(text)) => text.clone(),
                    Some(Value::Null) | None => String::new(),
                    Some(other) => serde_json::to_string(other).unwrap_or_default(),
                };
                if let Some(existing) = self.stream_calls.iter_mut().find(|call| call.id == id) {
                    existing.name = name;
                    if !arguments.is_empty() {
                        existing.arguments = arguments;
                    }
                } else {
                    self.stream_calls.push(LiveToolCall {
                        id,
                        name,
                        arguments,
                        result: None,
                        is_error: false,
                        pending: true,
                    });
                }
            }
            "tool_result" | "tool_end" => {
                let id = data
                    .get("id")
                    .or_else(|| data.get("call_id"))
                    .or_else(|| data.get("tool_call_id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let name = data
                    .get("name")
                    .or_else(|| data.get("tool"))
                    .or_else(|| data.get("tool_name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_owned();
                let result = match data
                    .get("content")
                    .or_else(|| data.get("result"))
                    .or_else(|| data.get("output"))
                {
                    Some(Value::String(text)) => text.clone(),
                    Some(Value::Null) | None => String::new(),
                    Some(other) => serde_json::to_string(other).unwrap_or_default(),
                };
                let is_error = data
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || data
                        .get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|status| status == "error");
                let target = id
                    .as_deref()
                    .and_then(|id| self.stream_calls.iter().position(|call| call.id == id))
                    .or_else(|| self.stream_calls.iter().rposition(|call| call.pending));
                if let Some(index) = target {
                    let call = &mut self.stream_calls[index];
                    call.result = Some(result);
                    call.is_error = is_error;
                    call.pending = false;
                } else {
                    self.stream_calls.push(LiveToolCall {
                        id: id.unwrap_or_else(|| format!("call-{}", self.stream_calls.len())),
                        name,
                        arguments: String::new(),
                        result: Some(result),
                        is_error,
                        pending: false,
                    });
                }
            }
            "done" => {
                if let Some(session_id) = data
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                {
                    self.stream_session_id = Some(session_id.clone());
                    if self.current_session_id.is_none() {
                        self.current_session_id = Some(session_id);
                    }
                }
                if self.stream_text.is_empty() {
                    if let Some(content) = data
                        .get("content")
                        .or_else(|| data.get("text"))
                        .and_then(Value::as_str)
                    {
                        self.stream_text.push_str(content);
                    }
                }
            }
            "error" => {
                let message = data
                    .get("message")
                    .or_else(|| data.get("error"))
                    .and_then(Value::as_str)
                    .unwrap_or("Chat turn failed")
                    .to_owned();
                self.stream_error = Some(message);
            }
            "_closed" => {
                self.chat_handle = None;
                self.streaming = false;
                let session_id = self
                    .stream_session_id
                    .clone()
                    .or_else(|| self.current_session_id.clone())
                    .or_else(|| {
                        if frame.event == "_closed" {
                            data.get("session_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        } else {
                            None
                        }
                    });
                if let Some(session_id) = session_id {
                    self.current_session_id = Some(session_id.clone());
                    self.pending_finish = true;
                    let backend = self.backend.clone();
                    let tx = self.tx.clone();
                    self.backend.runtime().spawn(async move {
                        let result = backend
                            .get(&format!("/api/sessions/{session_id}?limit=500"))
                            .await;
                        let _ = tx.send(UiEvent::ChatFinished { session_id, result });
                        let _ = tx.send(UiEvent::Sessions(
                            backend.get("/api/sessions?order=recent&limit=50").await,
                        ));
                    });
                }
            }
            _ => {}
        }
    }

    // ----------------------------------------------------------------- render

    fn render_titlebar(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let _ = window;
        let controls = div()
            .flex()
            .flex_row()
            .h_full()
            .items_center()
            .child(
                div()
                    .id("win-min")
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(44.))
                    .h_full()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.hover()))
                    .on_click(|_, window, _| window.minimize_window())
                    .child(icon("icons/minus.svg", 16.0, theme.text_secondary())),
            )
            .child(
                div()
                    .id("win-max")
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(44.))
                    .h_full()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.hover()))
                    .on_click(|_, window, _| window.zoom_window())
                    .child(icon("icons/maximize.svg", 14.0, theme.text_secondary())),
            )
            .child(
                div()
                    .id("win-close")
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(44.))
                    .h_full()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.destructive()))
                    .on_click(|_, window, _| window.remove_window())
                    .child(icon("icons/x.svg", 16.0, theme.text_secondary())),
            );

        let _ = cx;
        div()
            .flex()
            .flex_row()
            .items_center()
            .w_full()
            .h(px(TITLEBAR_HEIGHT))
            .flex_none()
            .bg(theme.sidebar_bg())
            .border_b_1()
            .border_color(theme.sidebar_border())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .pl(px(14.))
                    .pr(px(12.))
                    .h_full()
                    .child(icon("icons/logo.svg", 18.0, theme.primary()))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("Hermex"),
                    )
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(theme.subtle())
                            .text_size(px(10.))
                            .text_color(theme.text_secondary())
                            .child(self.profile_name.clone()),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
                        window.start_window_move()
                    }),
            )
            .child(controls)
            .into_any_element()
    }

    pub(crate) fn root_content(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme;
        let sidebar = self.render_sidebar(cx);
        let main: AnyElement = match self.view {
            AppView::Chat => self.render_chat(cx),
            AppView::Settings => self.render_settings(cx),
        };
        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .child(sidebar)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .min_h(px(0.))
                    .h_full()
                    .bg(theme.background())
                    .text_color(theme.foreground())
                    .child(main),
            )
            .into_any_element()
    }
}

impl Render for HermexApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Auto-scroll the transcript when messages or streamed text grow.
        let scroll_key = (
            self.messages.len(),
            self.stream_text.len() + self.stream_reasoning.len(),
        );
        if scroll_key != self.last_scroll_key {
            self.last_scroll_key = scroll_key;
            self.scroll.scroll_to_bottom();
        }
        let theme = self.theme;
        let titlebar = self.render_titlebar(_window, cx);
        let content = self.root_content(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background())
            .text_color(theme.foreground())
            .font_family(ui_family())
            .text_size(px(BODY_TEXT))
            .child(titlebar)
            .child(content)
    }
}

// ---------------------------------------------------------------------- helpers

pub(crate) fn editor_style(
    theme: &Theme,
    mono: bool,
    font_size: f32,
    line_height: f32,
) -> EditorStyle {
    EditorStyle {
        font_family: if mono { mono_family() } else { ui_family() },
        font_size: px(font_size),
        line_height: px(line_height),
        text: theme.foreground(),
        placeholder: theme.text_tertiary(),
        selection: theme.selection(),
        cursor: theme.primary(),
        underline: theme.border(),
    }
}

fn append_text_field(data: &Value, target: &mut String) {
    let text = data
        .get("text")
        .or_else(|| data.get("delta"))
        .or_else(|| data.get("content"))
        .and_then(Value::as_str);
    if let Some(text) = text {
        target.push_str(text);
    }
}

fn parse_messages(value: &Value) -> Vec<UiMessage> {
    value
        .get("messages")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(UiMessage::from_value).collect())
        .unwrap_or_default()
}

pub(crate) fn now_epoch() -> i64 {
    if let Some(fixed) = std::env::var("HERMEX_GPUI_FIXED_NOW")
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
    {
        return fixed;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn relative_time(timestamp: i64) -> String {
    if timestamp <= 0 {
        return String::new();
    }
    let now = now_epoch();
    if timestamp > 1_000_000_000_000 {
        // Milliseconds.
        let seconds = timestamp / 1000;
        return relative_time(seconds);
    }
    let delta = now.saturating_sub(timestamp);
    if delta < 60 {
        "now".to_owned()
    } else if delta < 3600 {
        format!("{}m", delta / 60)
    } else if delta < 86_400 {
        format!("{}h", delta / 3600)
    } else if delta < 86_400 * 7 {
        format!("{}d", delta / 86_400)
    } else if delta < 86_400 * 365 {
        format!("{}w", delta / (86_400 * 7))
    } else {
        format!("{}y", delta / (86_400 * 365))
    }
}

fn prefs_path(backend: &Backend) -> std::path::PathBuf {
    backend.profile_home().join("gpui-ui.json")
}

fn load_ui_prefs(backend: &Backend) -> (String, ThemeMode) {
    let fallback = ("nous".to_owned(), ThemeMode::System);
    let Ok(text) = std::fs::read_to_string(prefs_path(backend)) else {
        return fallback;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return fallback;
    };
    let preset = value
        .get("preset")
        .and_then(Value::as_str)
        .filter(|name| PRESET_PALETTES.iter().any(|entry| entry.name == *name))
        .map(str::to_owned)
        .unwrap_or(fallback.0);
    let mode = value
        .get("mode")
        .and_then(Value::as_str)
        .map(ThemeMode::from_str)
        .unwrap_or(fallback.1);
    (preset, mode)
}

fn save_ui_prefs(backend: &Backend, preset: &str, mode: ThemeMode) {
    let payload = serde_json::json!({ "preset": preset, "mode": mode.as_str() });
    let _ = std::fs::write(
        prefs_path(backend),
        serde_json::to_string_pretty(&payload).unwrap_or_default(),
    );
}

pub fn window_size(options: &StartupOptions) -> (f32, f32) {
    let width = options
        .width
        .unwrap_or(crate::style::DEFAULT_WIDTH)
        .max(MIN_WIDTH);
    let height = options
        .height
        .unwrap_or(crate::style::DEFAULT_HEIGHT)
        .max(MIN_HEIGHT);
    (width, height)
}
