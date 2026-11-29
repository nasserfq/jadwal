//! وكيل (AI Agent): a side pane where the person chats with an AI model that edits the open
//! file live, like Copilot in Office. The same pane is in every مكتب app; what the agent may do
//! in this app (its tools, instructions and Undo) is in [`crate::agent_host`].
//!
//! The model runs on a worker thread (`run::run` of the agent crate). Each tool call it makes is
//! sent to this window, and [`drain`] runs it there every frame, so every edit happens in the
//! window as the person watches. A whole turn is one Undo step.
//!
//! Keys are kept in the macOS Keychain (elsewhere in an owner-only file in the settings folder)
//! and sent only to their own service. The web build has no agent: the pane says so.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::agent_host::App;

/// Whether the interface is Arabic now (set every frame by [`drain`]).
static ARABIC: AtomicBool = AtomicBool::new(true);

/// Whether the pane speaks Arabic (the interface language, as of this frame).
#[allow(dead_code)] // Not every app's host needs it.
pub(crate) fn arabic_ui() -> bool {
    ARABIC.load(Ordering::Relaxed)
}

/// Strings: Arabic in the Arabic interface, English otherwise.
pub(crate) fn l(ar: &'static str, en: &'static str) -> &'static str {
    if ARABIC.load(Ordering::Relaxed) { ar } else { en }
}

/// The pane's title and the ribbon button's label.
pub(crate) fn title() -> &'static str {
    l("وكيل", "AI Agent")
}

/// The colours and fonts the pane draws with, from the app's theme.
#[derive(Clone, Copy)]
pub(crate) struct Pal {
    pub text: egui::Color32,
    pub text_dim: egui::Color32,
    pub text_disabled: egui::Color32,
    pub accent: egui::Color32,
    pub on_accent: egui::Color32,
    /// Ticks of finished steps.
    pub accent_text: egui::Color32,
    /// The person's own messages.
    pub bubble: egui::Color32,
    /// Code and quotes.
    pub panel: egui::Color32,
    pub border: egui::Color32,
}

#[derive(Default)]
pub(crate) struct Runtime {
    pub(crate) open: bool,
    /// The window's context, kept from the last frame, for requests that arrive as commands.
    ctx: Option<egui::Context>,
    #[cfg(not(target_arch = "wasm32"))]
    state: Option<native::State>,
}

/// Show or hide the pane (`ui.agentPane`, `{"value": bool}` or a toggle).
pub(crate) fn toggle(app: &mut App, value: Option<bool>) {
    app.agent.open = value.unwrap_or(!app.agent.open);
}

/// The agent's own requests and its worker's news, every frame.
pub(crate) fn drain(app: &mut App, ctx: &egui::Context) {
    ARABIC.store(crate::agent_host::arabic(app, ctx), Ordering::Relaxed);
    if app.agent.ctx.is_none() {
        app.agent.ctx = Some(ctx.clone());
    }
    #[cfg(not(target_arch = "wasm32"))]
    native::drain(app, ctx);
}

/// The pane's body.
pub(crate) fn pane(app: &mut App, ui: &mut egui::Ui) {
    #[cfg(not(target_arch = "wasm32"))]
    native::pane(app, ui);
    #[cfg(target_arch = "wasm32")]
    {
        let _ = app;
        ui.label(l("وكيل متاح في التطبيق على الجهاز، لا في المتصفح.", "The AI Agent is available in the desktop app, not in the web browser."));
    }
}

/// Send `text` as the person's message, as if typed in the pane (`ui.agentPane` with `ask`):
/// for tests and the control channel.
pub(crate) fn ask(app: &mut App, text: &str) -> Result<(), String> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        app.agent.open = true;
        let Some(ctx) = app.agent.ctx.clone() else { return Err("the window isn't drawn yet".into()) };
        native::send(app, &ctx, text.to_string())
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (app, text);
        Err("the AI Agent needs the desktop app".into())
    }
}

impl App {
    /// Whether the AI Agent is working on a turn now (for scripted tests).
    pub fn agent_running(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return self.agent.state.as_ref().is_some_and(native::State::running);
        #[cfg(target_arch = "wasm32")]
        return false;
    }

    /// The AI Agent's chat so far and its last error, as JSON (for scripted tests).
    pub fn agent_transcript(&self) -> serde_json::Value {
        #[cfg(not(target_arch = "wasm32"))]
        return self.agent.state.as_ref().map(native::State::transcript).unwrap_or_default();
        #[cfg(target_arch = "wasm32")]
        return serde_json::Value::Null;
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Duration;

    use egui::{Align, Color32, Key, KeyboardShortcut, Layout, Modifiers, RichText, Ui};
    use serde_json::{Value, json};

    use super::{Pal, l};
    use crate::agent::providers::{ModelInfo, Provider, default_model, list_models};
    use crate::agent::run::{RunConfig, RunEvent, Tools};
    use crate::agent::settings::Settings;
    use crate::agent::types::{Message, Part, Role, ToolSpec};
    use crate::agent::{Error, INVALID_INPUT, MAX_RESULT, secrets};
    use crate::agent_host::{self as host, App};

    /// How long one tool call may wait for the window (a big file's first layout is slow).
    const TOOL_TIMEOUT: Duration = Duration::from_secs(120);

    /// The services offered on the first-run card, the free one first.
    const SETUP: &[&str] = &["gemini", "openrouter", "anthropic", "groq", "ollama"];

    /// A tool call from the worker, run in the window by [`drain`].
    struct ToolCall {
        name: String,
        input: Value,
        reply: Sender<Result<String, String>>,
    }

    /// The model list being fetched for a provider: its name and the answer to come.
    type ModelList = Receiver<Result<Vec<ModelInfo>, String>>;

    pub(super) struct State {
        dir: Option<PathBuf>,
        settings: Settings,
        /// Keys read so far, by provider id ("" = none saved).
        keys: HashMap<String, String>,
        chat: Vec<Message>,
        input: String,
        key_input: String,
        /// The first-run card is showing, for this provider.
        setup: Option<String>,
        run: Option<Running>,
        /// Models by provider id, once listed.
        models: HashMap<String, Vec<ModelInfo>>,
        loading: Option<(String, ModelList)>,
        /// The worker's tool calls, answered in [`drain`].
        req_tx: Sender<ToolCall>,
        req_rx: Receiver<ToolCall>,
        /// The last error, shown under the chat.
        notice: Option<String>,
        /// Dollars spent in this chat, where the price is known.
        cost: f64,
    }

    struct Running {
        rx: Receiver<Msg>,
        cancel: Arc<AtomicBool>,
        /// The reply as it streams in.
        text: String,
        /// The tool running now: its call id.
        tool: Option<String>,
        /// The model is thinking (its reasoning streams but isn't shown).
        thinking: bool,
        /// The service was busy and the request is being sent again, to this model.
        retrying: Option<String>,
        /// When the turn began, for the seconds shown while waiting.
        started: std::time::Instant,
        /// What the app needs to make the turn one Undo step.
        mark: Option<host::Mark>,
        /// What the app remembers between this turn's tool calls.
        turn: host::Turn,
    }

    enum Msg {
        Event(RunEvent),
        /// The turn ended: why, if it went wrong.
        Done(Option<String>),
    }

    impl State {
        fn new() -> Self {
            let dir = crate::agent::settings::app_dir();
            let settings = dir.as_deref().map(Settings::load).unwrap_or_default();
            let (req_tx, req_rx) = channel();
            State {
                dir,
                settings,
                keys: HashMap::new(),
                chat: Vec::new(),
                input: String::new(),
                key_input: String::new(),
                setup: None,
                run: None,
                models: HashMap::new(),
                loading: None,
                req_tx,
                req_rx,
                notice: None,
                cost: 0.0,
            }
        }

        pub(super) fn running(&self) -> bool {
            self.run.is_some()
        }

        pub(super) fn transcript(&self) -> Value {
            json!({"chat": self.chat, "notice": self.notice})
        }

        fn provider(&self) -> Option<Provider> {
            self.settings.provider(&self.settings.provider)
        }

        fn key(&mut self, id: &str) -> String {
            if let Some(k) = self.keys.get(id) {
                return k.clone();
            }
            let k = self.dir.as_deref().map(|d| secrets::get(d, id)).unwrap_or_default();
            self.keys.insert(id.to_string(), k.clone());
            k
        }

        /// Ready to chat: a service is chosen and has the key it needs.
        fn ready(&mut self) -> bool {
            match self.provider() {
                Some(p) => !p.needs_key || !self.key(&p.id).is_empty(),
                None => false,
            }
        }

        /// The model to use: the chosen one, else the service's default, else its first free model.
        fn model(&self) -> String {
            if !self.settings.model.is_empty() {
                return self.settings.model.clone();
            }
            let Some(p) = self.provider() else { return String::new() };
            let d = default_model(&p);
            if !d.is_empty() {
                return d.to_string();
            }
            let list = self.models.get(&p.id).map(Vec::as_slice).unwrap_or_default();
            list.iter().find(|m| m.free).or(list.first()).map(|m| m.id.clone()).unwrap_or_default()
        }

        fn save(&mut self) {
            if let Some(d) = &self.dir
                && let Err(e) = self.settings.save(d)
            {
                self.notice = Some(format!("{} {e}", l("تعذّر حفظ الإعدادات:", "Couldn't save the settings:")));
            }
        }

        /// List the service's models in the background, once.
        fn load_models(&mut self, ctx: &egui::Context) {
            let Some(p) = self.provider() else { return };
            if self.models.contains_key(&p.id) || self.loading.is_some() {
                return;
            }
            let key = self.key(&p.id);
            if p.needs_key && key.is_empty() {
                return;
            }
            let (tx, rx) = channel();
            self.loading = Some((p.id.clone(), rx));
            let ctx = ctx.clone();
            let spawned = std::thread::Builder::new().name("agent-models".into()).spawn(move || {
                let _ = tx.send(list_models(&p, &key).map_err(|e| e.to_string()));
                ctx.request_repaint();
            });
            if spawned.is_err() {
                self.loading = None;
            }
        }
    }

    fn state(app: &mut App) -> &mut State {
        app.agent.state.get_or_insert_with(State::new)
    }

    /// Answer the worker's tool calls in this window, and take in its news.
    pub(super) fn drain(app: &mut App, ctx: &egui::Context) {
        let Some(st) = app.agent.state.as_mut() else { return };
        if let Some((id, rx)) = &st.loading
            && let Ok(r) = rx.try_recv()
        {
            let id = id.clone();
            st.loading = None;
            match r {
                Ok(mut list) => {
                    list.sort_by(|a, b| b.free.cmp(&a.free).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
                    st.models.insert(id, list);
                }
                Err(e) => {
                    st.models.insert(id, Vec::new());
                    st.notice = Some(friendly(&e));
                }
            }
        }
        let calls: Vec<ToolCall> = st.req_rx.try_iter().collect();
        for call in calls {
            let mut turn = app.agent.state.as_mut().and_then(|s| s.run.as_mut()).map(|r| std::mem::take(&mut r.turn)).unwrap_or_default();
            let r = host::call_tool(app, ctx, &mut turn, &call.name, &call.input).map(|s| crate::agent::error::clip(&s, MAX_RESULT));
            if let Some(run) = app.agent.state.as_mut().and_then(|s| s.run.as_mut()) {
                run.turn = turn;
            }
            let _ = call.reply.send(r);
            ctx.request_repaint();
        }
        let Some(st) = app.agent.state.as_mut() else { return };
        let mut done: Option<Option<String>> = None;
        if let Some(run) = st.run.as_mut() {
            while let Ok(msg) = run.rx.try_recv() {
                match msg {
                    Msg::Event(RunEvent::Text(t)) => {
                        run.thinking = false;
                        run.retrying = None;
                        run.text.push_str(&t);
                    }
                    Msg::Event(RunEvent::Thinking(_)) => {
                        run.thinking = true;
                        run.retrying = None;
                    }
                    Msg::Event(RunEvent::Retrying { model }) => {
                        run.thinking = false;
                        run.retrying = Some(model);
                    }
                    Msg::Event(RunEvent::Assistant(m)) => {
                        run.text.clear();
                        run.thinking = false;
                        st.chat.push(m);
                    }
                    Msg::Event(RunEvent::ToolResults(m)) => st.chat.push(m),
                    Msg::Event(RunEvent::ToolStarted { id, .. }) => run.tool = Some(id),
                    Msg::Event(RunEvent::ToolFinished { .. }) => run.tool = None,
                    Msg::Event(RunEvent::Usage { cost, .. }) => st.cost += cost.unwrap_or(0.0),
                    // The agent's tools never ask; refuse anything that does.
                    Msg::Event(RunEvent::Approve { reply, .. }) => {
                        let _ = reply.send(crate::agent::run::Approval::No);
                    }
                    Msg::Event(RunEvent::Finished(_)) => {}
                    Msg::Done(e) => done = Some(e),
                }
            }
        }
        if let Some(error) = done
            && let Some(run) = st.run.take()
        {
            st.notice = error.as_deref().map(friendly);
            // The whole turn is one Undo step.
            if let Some(mark) = run.mark {
                host::end_turn(app, mark, super::title());
            }
        }
    }

    /// An error as the person should read it.
    fn friendly(e: &str) -> String {
        let has = |s: &str| e.contains(s);
        if has(" 401") || has(" 403") || has("API key not valid") || has("invalid x-api-key") {
            l("المفتاح غير صحيح. افتح «الخدمة» وأدخل مفتاحًا جديدًا.", "The key isn't valid. Open Service and enter a new key.").to_string()
        } else if has("returned 5") || has("high demand") || has("overloaded") || has("Internal error") {
            l(
                "الخدمة مزدحمة الآن ولم تستجب بعد عدة محاولات. حاول بعد دقيقة، أو اختر نموذجًا آخر من القائمة.",
                "The service is busy right now and didn't answer after several tries. Try again in a minute, or choose another model.",
            )
            .to_string()
        } else if has("timed out") || has("timeout") {
            l(
                "تأخرت الخدمة في الرد. حاول مرة أخرى، أو اختر نموذجًا أسرع.",
                "The service took too long to answer. Try again, or choose a faster model.",
            )
            .to_string()
        } else if has(" 429") {
            l(
                "بلغتَ الحد المجاني لنماذج هذه الخدمة الآن (في Gemini نحو ٢٠ طلبًا في اليوم لكل نموذج، وكل مهمة تستهلك عدة طلبات). يتجدد الحد غدًا، أو اختر خدمة أخرى من «الخدمة».",
                "You've reached this service's free limit for now (Gemini gives about 20 requests a day per model, and each task takes several). It renews tomorrow, or choose another service under Service.",
            )
            .to_string()
        } else if has("network") {
            format!("{} {e}", l("تعذّر الاتصال بالخدمة:", "Couldn't reach the service:"))
        } else {
            e.to_string()
        }
    }

    /// Start a turn with the person's `text`.
    pub(super) fn send(app: &mut App, ctx: &egui::Context, text: String) -> Result<(), String> {
        let text = text.trim().to_string();
        if text.is_empty() {
            return Err("nothing to send".into());
        }
        if !host::has_document(app) {
            return Err(l("افتح ملفًا أولًا.", "Open a file first.").into());
        }
        if state(app).run.is_some() {
            return Err(l("وكيل يعمل الآن.", "The agent is working.").into());
        }
        if !state(app).ready() {
            return Err(l("اختر خدمة وأدخل مفتاحها أولًا.", "Choose a service and enter its key first.").into());
        }
        let system = host::system_prompt(app);
        let specs = host::specs();
        let st = state(app);
        let Some(provider) = st.provider() else { return Err("no service".into()) };
        let model = st.model();
        if model.is_empty() {
            return Err(l("اختر نموذجًا أولًا.", "Choose a model first.").into());
        }
        let price = st.models.get(&provider.id).and_then(|v| v.iter().find(|m| m.id == model)).and_then(|m| m.price);
        let cfg = RunConfig { key: st.key(&provider.id), provider, model, system, effort: st.settings.effort.clone(), price };
        st.chat.push(Message::user_text(text));
        st.notice = None;
        let history = st.chat.clone();
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut tools = WindowTools { tx: st.req_tx.clone(), ctx: ctx.clone(), specs };
        let (worker_cancel, worker_ctx) = (cancel.clone(), ctx.clone());
        let spawned = std::thread::Builder::new().name("agent".into()).spawn(move || {
            let mut allowed = std::collections::HashSet::new();
            let r = crate::agent::run::run(&cfg, &mut tools, history, &mut allowed, &worker_cancel, &mut |e| {
                let _ = tx.send(Msg::Event(e));
                worker_ctx.request_repaint();
            });
            let error = match r {
                Ok(()) | Err(Error::Cancelled) => None,
                // Worded in `drain`, on the window's thread, where the interface language is set.
                Err(e) => Some(e.to_string()),
            };
            let _ = tx.send(Msg::Done(error));
            worker_ctx.request_repaint();
        });
        if let Err(e) = spawned {
            state(app).chat.pop();
            return Err(e.to_string());
        }
        let mark = host::begin_turn(app);
        state(app).run = Some(Running {
            rx,
            cancel,
            text: String::new(),
            tool: None,
            thinking: false,
            retrying: None,
            // Native only (this module is not built for wasm, where the clock traps).
            #[allow(clippy::disallowed_methods)]
            started: std::time::Instant::now(),
            mark,
            turn: host::Turn::default(),
        });
        Ok(())
    }

    /// The tools, as the worker sees them: each call is run in the window by [`drain`].
    struct WindowTools {
        tx: Sender<ToolCall>,
        ctx: egui::Context,
        specs: Vec<ToolSpec>,
    }

    impl Tools for WindowTools {
        fn specs(&self) -> Vec<ToolSpec> {
            self.specs.clone()
        }

        fn needs_approval(&self, _name: &str) -> bool {
            false
        }

        fn owner(&self, _name: &str) -> String {
            String::new()
        }

        fn call(&mut self, name: &str, input: &Value) -> crate::agent::Result<String> {
            if input.get(INVALID_INPUT).is_some() {
                return Err(Error::Tool("the arguments were not valid JSON; send an object".into()));
            }
            if !self.specs.iter().any(|s| s.name == name) {
                return Err(Error::Tool(format!("unknown tool `{name}`")));
            }
            let (reply, rx) = channel();
            self.tx.send(ToolCall { name: name.to_string(), input: input.clone(), reply }).map_err(|_| Error::Tool("the window closed".into()))?;
            self.ctx.request_repaint();
            match rx.recv_timeout(TOOL_TIMEOUT) {
                Ok(r) => r.map_err(Error::Tool),
                Err(_) => Err(Error::Tool("the window did not answer".into())),
            }
        }
    }

    pub(super) fn pane(app: &mut App, ui: &mut Ui) {
        let t = host::pal(ui.ctx());
        let ctx = ui.ctx().clone();
        let ready = state(app).ready();
        if !ready || state(app).setup.is_some() {
            setup(app, ui, &t);
            return;
        }
        state(app).load_models(&ctx);
        header(app, ui);
        ui.separator();
        // The chat fills the pane above the input box.
        let input_height = 110.0;
        let chat_height = (ui.available_height() - input_height).max(80.0);
        let mut ask: Option<String> = None;
        egui::ScrollArea::vertical().id_salt("agent_chat").max_height(chat_height).auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if state(app).chat.is_empty() && state(app).run.is_none() {
                ask = welcome(ui, &t);
            } else {
                messages(app, ui, &t);
            }
        });
        if let Some(n) = state(app).notice.clone() {
            ui.colored_label(ui.visuals().error_fg_color, n);
        }
        if let Some(text) = ask.or_else(|| input(app, ui)) {
            if let Err(e) = send(app, &ctx, text) {
                state(app).notice = Some(e);
            } else {
                state(app).input.clear();
            }
        }
    }

    fn header(app: &mut App, ui: &mut Ui) {
        let st = state(app);
        let providers = st.settings.providers();
        let current = st.provider().map(|p| p.name).unwrap_or_default();
        let model = st.model();
        let models = st.provider().and_then(|p| st.models.get(&p.id).cloned());
        let mut pick_provider: Option<String> = None;
        let mut pick_model: Option<String> = None;
        let mut new_chat = false;
        let w = ui.available_width();
        ui.horizontal(|ui| {
            craft_ui::ComboBox::from_id_salt("agent_provider").width((w * 0.35).max(60.0)).selected_text(current).show_ui(ui, |ui| {
                for p in &providers {
                    if ui.selectable_label(false, &p.name).clicked() {
                        pick_provider = Some(p.id.clone());
                    }
                }
            });
            let label = models.as_ref().and_then(|v| v.iter().find(|m| m.id == model)).map(|m| m.name.clone()).unwrap_or_else(|| model.clone());
            craft_ui::ComboBox::from_id_salt("agent_model").width((w * 0.45).max(60.0)).selected_text(label).show_ui(ui, |ui| match &models {
                None => {
                    ui.label(l("جارٍ تحميل النماذج…", "Loading models…"));
                }
                Some(list) => {
                    egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                        for m in list {
                            let name = if m.free { format!("{} · {}", m.name, l("مجاني", "free")) } else { m.name.clone() };
                            if ui.selectable_label(m.id == model, name).clicked() {
                                pick_model = Some(m.id.clone());
                            }
                        }
                    });
                }
            });
            if ui.button("+").on_hover_text(l("محادثة جديدة", "New chat")).clicked() {
                new_chat = true;
            }
        });
        if let Some(id) = pick_provider {
            st.settings.provider = id;
            st.settings.model.clear();
            st.notice = None;
            if !st.ready() {
                st.setup = Some(st.settings.provider.clone());
            }
            st.save();
        }
        if let Some(m) = pick_model {
            st.settings.model = m;
            st.save();
        }
        if new_chat && st.run.is_none() {
            st.chat.clear();
            st.notice = None;
            st.cost = 0.0;
        }
    }

    /// The empty chat: what the agent does, and requests to start from.
    fn welcome(ui: &mut Ui, t: &Pal) -> Option<String> {
        ui.add_space(8.0);
        ui.label(RichText::new(l("مرحبًا، أنا وكيل.", "Hi, I'm your AI Agent.")).font(host::semibold(16.0)).color(t.text));
        ui.label(RichText::new(host::welcome()).color(t.text_dim));
        ui.add_space(10.0);
        let mut ask = None;
        for (label, request) in host::suggestions() {
            let b = egui::Button::new(RichText::new(label).color(t.text)).min_size(egui::vec2(ui.available_width(), 28.0));
            if ui.add(b).clicked() {
                ask = Some(request.to_string());
            }
        }
        ask
    }

    fn messages(app: &mut App, ui: &mut Ui, t: &Pal) {
        let labels: HashMap<String, String> = app
            .agent
            .state
            .as_ref()
            .map(|st| {
                st.chat
                    .iter()
                    .flat_map(|m| m.parts.iter())
                    .filter_map(|p| match p {
                        Part::ToolCall { id, name, input } => Some((id.clone(), host::step_label(app, name, input))),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let Some(st) = app.agent.state.as_ref() else { return };
        // Which tool calls failed, from their results.
        let mut failed: HashMap<&str, bool> = HashMap::new();
        for m in &st.chat {
            for p in &m.parts {
                if let Part::ToolResult { id, is_error, .. } = p {
                    failed.insert(id.as_str(), *is_error);
                }
            }
        }
        let running_tool = st.run.as_ref().and_then(|r| r.tool.clone());
        let copy = l("نسخ", "Copy");
        for m in &st.chat {
            match m.role {
                Role::User => {
                    let text = m.text();
                    if text.trim().is_empty() {
                        continue;
                    }
                    ui.add_space(6.0);
                    ui.with_layout(Layout::top_down(Align::Max), |ui| {
                        egui::Frame::new().fill(t.bubble).corner_radius(10).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
                            ui.set_max_width(ui.available_width() * 0.85);
                            ui.label(RichText::new(text).color(t.text));
                        });
                    });
                }
                Role::Assistant => {
                    for p in &m.parts {
                        match p {
                            Part::Text { text } if !text.trim().is_empty() => {
                                ui.add_space(4.0);
                                crate::agent_markdown::show(ui, text, t, copy);
                            }
                            Part::ToolCall { id, name, .. } => {
                                let (mark, color) = match failed.get(id.as_str()) {
                                    Some(false) => ("✓", t.accent_text),
                                    Some(true) => ("✗", ui.visuals().error_fg_color),
                                    None if running_tool.as_deref() == Some(id) => ("…", t.text_dim),
                                    None => ("·", t.text_dim),
                                };
                                let label = labels.get(id).cloned().unwrap_or_else(|| name.clone());
                                ui.label(RichText::new(format!("{mark} {label}")).small().color(color));
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if let Some(run) = &st.run {
            ui.add_space(4.0);
            if run.text.is_empty() {
                let secs = run.started.elapsed().as_secs();
                let status = match &run.retrying {
                    Some(m) => format!("{} ({m})", l("الخدمة مشغولة، أعيد المحاولة…", "The service is busy, trying again…")),
                    None if run.thinking => l("يفكّر…", "Thinking…").to_string(),
                    None => l("يعمل…", "Working…").to_string(),
                };
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new(status).color(t.text_dim));
                    if secs >= 3 {
                        ui.label(RichText::new(format!("{secs} {}", l("ث", "s"))).small().color(t.text_dim));
                    }
                });
                // Keep the seconds counting while nothing else changes.
                ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
            } else {
                crate::agent_markdown::show(ui, &run.text, t, copy);
            }
        }
        if st.cost > 0.0 {
            ui.add_space(6.0);
            ui.label(RichText::new(format!("${:.4}", st.cost)).small().color(t.text_dim));
        }
    }

    /// The message box and Send/Stop. Returns the text to send.
    fn input(app: &mut App, ui: &mut Ui) -> Option<String> {
        let st = state(app);
        let running = st.run.is_some();
        let w = ui.available_width();
        let edit = egui::TextEdit::multiline(&mut st.input)
            .id_salt("agent_input")
            .hint_text(l("اطلب من وكيل…", "Ask the AI Agent…"))
            .desired_rows(3)
            .desired_width(w)
            // Enter sends; Shift+Enter starts a new line.
            .return_key(Some(KeyboardShortcut::new(Modifiers::SHIFT, Key::Enter)));
        let r = ui.add(edit);
        let enter = r.has_focus() && ui.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.shift);
        let mut send = None;
        ui.horizontal(|ui| {
            if running {
                if ui.button(l("إيقاف", "Stop")).clicked()
                    && let Some(run) = &st.run
                {
                    run.cancel.store(true, Ordering::Relaxed);
                }
            } else if (ui.add_enabled(!st.input.trim().is_empty(), egui::Button::new(l("إرسال", "Send"))).clicked() || enter)
                && !st.input.trim().is_empty()
            {
                send = Some(st.input.clone());
            }
            if ui.small_button(l("الخدمة", "Service")).clicked() {
                st.setup = Some(st.settings.provider.clone());
                st.key_input.clear();
            }
        });
        send
    }

    /// Choosing a service and entering its key.
    fn setup(app: &mut App, ui: &mut Ui, t: &Pal) {
        let st = state(app);
        let providers = st.settings.providers();
        let mut chosen = st
            .setup
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| if st.settings.provider.is_empty() { "gemini".into() } else { st.settings.provider.clone() });
        ui.add_space(6.0);
        ui.label(RichText::new(l("اختر خدمة الذكاء الاصطناعي", "Choose an AI service")).font(host::semibold(15.0)).color(t.text));
        ui.label(
            RichText::new(l(
                "‏Gemini مجاني: أنشئ مفتاحًا من Google AI Studio والصقه هنا. ويقدّم OpenRouter نماذج مجانية أيضًا.",
                "Gemini is free: create a key in Google AI Studio and paste it here. OpenRouter has free models too.",
            ))
            .color(t.text_dim),
        );
        ui.add_space(6.0);
        for id in SETUP {
            let Some(p) = providers.iter().find(|p| p.id == *id) else { continue };
            let name = match *id {
                "gemini" => format!("{} ({})", p.name, l("مجاني", "free")),
                "openrouter" => format!("{} ({})", p.name, l("فيه نماذج مجانية", "has free models")),
                "ollama" => format!("{} ({})", p.name, l("على جهازك", "on this computer")),
                _ => p.name.clone(),
            };
            if ui.radio(chosen == p.id, name).clicked() {
                chosen = p.id.clone();
                st.key_input.clear();
            }
        }
        st.setup = Some(chosen.clone());
        let Some(p) = providers.iter().find(|p| p.id == chosen).cloned() else { return };
        ui.add_space(6.0);
        let has_key = !st.key(&p.id).is_empty();
        if p.needs_key {
            ui.horizontal(|ui| {
                ui.label(l("المفتاح:", "Key:"));
                ui.hyperlink_to(l("احصل على مفتاح", "Get a key"), &p.key_url);
            });
            let hint = if has_key {
                l("محفوظ. الصق مفتاحًا جديدًا لتغييره.", "Saved. Paste a new key to change it.")
            } else {
                l("الصق المفتاح هنا", "Paste the key here")
            };
            ui.add(
                egui::TextEdit::singleline(&mut st.key_input).id_salt("agent_key").password(true).hint_text(hint).desired_width(ui.available_width()),
            );
        } else {
            ui.label(
                RichText::new(l("شغّل Ollama على جهازك أولًا، ثم اضغط «ابدأ».", "Start Ollama on this computer first, then press Start."))
                    .color(t.text_dim),
            );
        }
        ui.add_space(6.0);
        let can = !p.needs_key || has_key || !st.key_input.trim().is_empty();
        let mut start = false;
        let mut cancel = false;
        ui.horizontal(|ui| {
            start = ui
                .add_enabled(
                    can,
                    egui::Button::new(RichText::new(l("ابدأ", "Start")).color(if can { t.on_accent } else { t.text_disabled })).fill(if can {
                        t.accent
                    } else {
                        Color32::TRANSPARENT
                    }),
                )
                .clicked();
            if st.ready() && ui.button(l("إلغاء", "Cancel")).clicked() {
                cancel = true;
            }
        });
        if cancel {
            st.setup = None;
            st.key_input.clear();
        }
        if start {
            let key = st.key_input.trim().to_string();
            if !key.is_empty() {
                let saved = st.dir.as_deref().map(|d| secrets::set(d, &p.id, &key));
                match saved {
                    Some(Ok(())) => {
                        st.keys.insert(p.id.clone(), key);
                    }
                    Some(Err(e)) => {
                        st.notice = Some(format!("{} {e}", l("تعذّر حفظ المفتاح:", "Couldn't save the key:")));
                        return;
                    }
                    None => {
                        // No settings folder: keep the key for this run only.
                        st.keys.insert(p.id.clone(), key);
                    }
                }
            }
            if st.settings.provider != p.id {
                st.settings.model.clear();
            }
            st.settings.provider = p.id.clone();
            st.models.remove(&p.id);
            st.setup = None;
            st.key_input.clear();
            st.notice = None;
            st.save();
        }
        if let Some(n) = &st.notice {
            ui.colored_label(ui.visuals().error_fg_color, n);
        }
        ui.add_space(8.0);
        ui.label(
            RichText::new(l(
                "يُحفظ مفتاحك في سلسلة مفاتيح جهازك ولا يُرسل إلا إلى الخدمة التي اخترتها.",
                "Your key is kept in this computer's keychain and only ever sent to the service you chose.",
            ))
            .small()
            .color(t.text_dim),
        );
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn unknown_and_junk_calls_never_reach_the_window() {
            let (tx, rx) = channel();
            let specs = host::specs();
            assert!(!specs.is_empty());
            let mut tools = WindowTools { tx, ctx: egui::Context::default(), specs };
            assert!(tools.call("screenshot_everything", &json!({})).is_err());
            assert!(tools.call(&tools.specs[0].name.clone(), &json!({INVALID_INPUT: "x"})).is_err());
            assert!(rx.try_recv().is_err(), "nothing was sent to the window");
        }

        #[test]
        fn errors_read_plainly() {
            super::super::ARABIC.store(true, Ordering::Relaxed);
            assert!(friendly("Gemini returned 401: bad").contains("المفتاح"));
            assert!(friendly("OpenRouter returned 429: slow down").contains("الحد"));
            let busy = friendly("Gemini returned 503: This model is currently experiencing high demand");
            assert!(busy.contains("مزدحمة"), "{busy}");
        }
    }
}
