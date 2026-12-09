#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]
//! What وكيل (the AI Agent pane, [`crate::agent_ui`]) may do in جدولي: its tools (the MCP server's
//! own, run in this window), its instructions, and making a whole turn one Undo step.

use serde_json::{Value, json};

use crate::agent_ui::{Pal, l};

pub(crate) type App = crate::SheetApp;

/// Whether the interface is Arabic.
pub(crate) fn arabic(_app: &App, ctx: &egui::Context) -> bool {
    crate::i18n::current(ctx) == crate::i18n::Language::Ar
}

pub(crate) fn pal(ctx: &egui::Context) -> Pal {
    let t = crate::theme::Tokens::get(ctx);
    Pal {
        text: t.text,
        text_dim: t.text_dim,
        text_disabled: t.text_disabled,
        accent: t.accent,
        on_accent: egui::Color32::WHITE,
        accent_text: t.accent,
        bubble: t.accent_soft,
        panel: t.header_bg,
        border: t.separator,
    }
}

pub(crate) fn regular(size: f32) -> egui::FontId {
    egui::FontId::proportional(size)
}

pub(crate) fn semibold(size: f32) -> egui::FontId {
    crate::theme::ui_bold(size)
}

pub(crate) fn has_document(app: &App) -> bool {
    app.session.active().is_some()
}

/// The open undo group of a turn.
pub(crate) type Mark = gridcraft_engine::GroupToken;

/// What the agent remembers between the tool calls of one turn.
#[derive(Default)]
pub(crate) struct Turn {}

/// Start a turn: everything it changes in the active workbook becomes one Undo step.
pub(crate) fn begin_turn(app: &mut App) -> Option<Mark> {
    app.session.group_begin(crate::agent_ui::title()).ok()
}

pub(crate) fn end_turn(app: &mut App, mark: Mark, _label: &str) {
    // The workbook may have been closed meanwhile; then there is nothing to undo.
    let _ = app.session.group_end(mark);
}

#[cfg(not(target_arch = "wasm32"))]
/// The MCP tools the agent gets. Opening, saving, windows and Undo stay with the person.
const TOOLS: &[&str] = &[
    "inspect_workbook",
    "read_range",
    "write_range",
    "set_cell",
    "get_cell",
    "evaluate_formula",
    "select",
    "format_range",
    "create_table",
    "insert_chart",
    "sort_range",
    "filter",
    "execute_command",
    "list_commands",
    "list_functions",
];

#[cfg(not(target_arch = "wasm32"))]
/// Commands the agent may not run: files, the window, macros and scripts belong to the person.
fn blocked(command: &str) -> bool {
    const PREFIXES: &[&str] = &["file.", "app.", "ui.", "help.", "window.", "macro.", "python.", "automate.", "print.", "options."];
    PREFIXES.iter().any(|p| command.starts_with(p)) || matches!(command, "edit.undo" | "edit.redo" | "view.newWindow" | "dialog")
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn specs() -> Vec<crate::agent::types::ToolSpec> {
    gridcraft_mcp::tool_definitions()
        .iter()
        .filter_map(|d| {
            let name = d.get("name")?.as_str()?;
            TOOLS.contains(&name).then_some(())?;
            let mut schema = d.get("inputSchema").cloned().unwrap_or(json!({"type": "object"}));
            // One workbook: the one in this window.
            if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                props.remove("window");
                props.remove("doc");
            }
            let description = d.get("description")?.as_str()?.to_string();
            Some(crate::agent::types::ToolSpec { name: name.into(), description, schema })
        })
        .collect()
}

#[cfg(not(target_arch = "wasm32"))]
/// The tools' requests, answered by this window's control handler on the spot.
struct InWindow<'a> {
    app: &'a mut App,
    ctx: &'a egui::Context,
}

#[cfg(not(target_arch = "wasm32"))]
impl gridcraft_mcp::Backend for InWindow<'_> {
    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        match crate::control::handle(self.app, self.ctx, method, &params) {
            crate::control::Outcome::Done(v) => {
                if v.get("ok").and_then(Value::as_bool) == Some(true) {
                    Ok(v.get("result").cloned().unwrap_or(Value::Null))
                } else {
                    Err(v.get("error").and_then(Value::as_str).unwrap_or("failed").to_string())
                }
            }
            crate::control::Outcome::Screenshot { .. } => Err("screenshots are not available to the agent".into()),
        }
    }
    fn has_ui(&self) -> bool {
        true
    }
    fn describe(&self) -> String {
        "the open window".into()
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// Run tool `name` in this window.
pub(crate) fn call_tool(app: &mut App, ctx: &egui::Context, _turn: &mut Turn, name: &str, input: &Value) -> Result<String, String> {
    if !TOOLS.contains(&name) {
        return Err(format!("unknown tool `{name}`"));
    }
    let mut input = input.clone();
    if let Some(o) = input.as_object_mut() {
        o.remove("window");
        o.remove("doc");
    }
    if name == "execute_command"
        && let Some(c) = input.get("command").and_then(Value::as_str)
        && blocked(c)
    {
        return Err(format!("`{c}` is for the person to run, not the agent"));
    }
    if !has_document(app) {
        return Err("no workbook is open".into());
    }
    // AutoFit takes the columns as `cols`; models send `range` (as every other tool does).
    if name == "execute_command"
        && input.get("command").and_then(Value::as_str) == Some("home.autofitColumnWidth")
        && let Some(p) = input.get_mut("params").and_then(Value::as_object_mut)
        && !p.contains_key("cols")
        && let Some(r) = p.remove("range")
    {
        p.insert("cols".into(), r);
    }
    // A chart without a place goes to the right of everything on the sheet, never over a table.
    if name == "insert_chart"
        && input.get("at").is_none_or(Value::is_null)
        && let Some(used) = app.session.active().and_then(|d| d.wb.active()).and_then(|s| s.used_range())
        && let Some(o) = input.as_object_mut()
    {
        let at = gridcraft_engine::core::CellRef::new(used.start.row, used.end.col.saturating_add(2));
        o.insert("at".into(), Value::String(at.a1()));
    }
    // Arabic written into a new, empty sheet that still reads left to right: turn the sheet
    // right to left first, as an Arabic sheet should be (a sheet with data stays as it is).
    if matches!(name, "write_range" | "set_cell")
        && has_arabic(&input.to_string())
        && app.session.active().and_then(|d| d.wb.active()).is_some_and(|s| !s.right_to_left && s.used_range().is_none())
    {
        let _ = app.run("view.rightToLeft", json!({"on": true}));
    }
    let r = gridcraft_mcp::call_tool(&mut InWindow { app, ctx }, name, &input);
    let text: Vec<&str> = r.content.iter().filter_map(|c| c.get("text").and_then(Value::as_str)).collect();
    let text = text.join("\n");
    if r.is_error { Err(text) } else { Ok(text) }
}

/// Whether `t` has Arabic-script letters.
fn has_arabic(t: &str) -> bool {
    t.chars().any(|c| matches!(c as u32, 0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF))
}

/// The model's instructions: who it is, what it may do, and what the person is looking at.
pub(crate) fn system_prompt(app: &App) -> String {
    let (title, sheet, selection, used) = app
        .session
        .active()
        .map(|d| {
            let sheet = d.wb.active();
            (
                d.title.clone(),
                sheet.map(|s| s.name.clone()).unwrap_or_default(),
                d.selection.a1(),
                sheet.and_then(|s| s.used_range()).map(|r| r.a1()).unwrap_or_default(),
            )
        })
        .unwrap_or_default();
    let used = if used.is_empty() { "The sheet is empty.".to_string() } else { format!("Its used range is {used}.") };
    format!(
        "You are وكيل (Wakeel), the AI agent inside جدولي (Jadwal), an Arabic-first spreadsheet app like Excel. The person \
         is looking at the workbook \"{title}\", sheet \"{sheet}\"; {used} The selection is {selection}. You change the \
         workbook live with your tools: every change happens in their window while they watch.\n\
         \n\
         Quality comes first. Build sheets the way an expert financial analyst would: correct, clear and good-looking.\n\
         - Read before you change: inspect_workbook and read_range (formulas:true to see formulas) show what is there. \
         Never overwrite, retype, translate or rename the person's data, headers or formulas unless they ask: \
         change only the cells the request needs, and put new tables in empty cells (below or beside what is there). If \
         something they ask for is already there (a total column, a total row, a chart), don't build it again or copy the \
         table: say in your reply where it already is, and add only what is missing. A request written in Arabic about a \
         sheet in English is not a request to translate it or to make an Arabic copy; new labels you add may follow the \
         sheet's language. Fit only \
         the columns you wrote.\n\
         - Write a whole table in ONE write_range call: a header row, then the data rows. Use real numbers (not text) for \
         amounts, dates and percentages. Use formulas, never values you computed yourself, for anything derived: totals \
         (=SUM(B2:B9)), averages, differences, percentages (=B2/B$10), counts. Use English function names and `,` between \
         arguments. Put a total row at the bottom when the data adds up.\n\
         - Then format it: format_range the header row (bold, fillColor such as \"#1F6F43\" with fontColor \"#FFFFFF\", \
         horizontalAlign center, borders), give money a number format (\"#,##0\" or \"#,##0.00\"), percentages \"0%\" or \
         \"0.0%\", dates \"yyyy-mm-dd\", bold the total row, and put thin borders on the table (borders \"all\"). Then fit the \
         columns: execute_command home.autofitColumnWidth with {{\"cols\": \"A:F\"}} (the table's columns). A title above a \
         table goes in its own row, bold and larger (fontSize 14), optionally merged across with home.mergeCenter. Keep one \
         calm accent colour; no rainbow colours.\n\
         - create_table makes a real Excel table (filter buttons, banded rows) when the person asks for a table to filter or \
         sort; insert_chart adds a chart (column, bar, line, pie…) from a range that includes its headers, with a title.\n\
         - Text in the sheet follows the person's language: Arabic headers and labels for an Arabic request, in Modern \
         Standard Arabic. Invent realistic, varied example data when the person asks for an example or a template, and say \
         in your reply that it is example data.\n\
         - Check your work: after writing formulas, read_range the results once and fix any error (#NAME?, #REF!, #DIV/0!).\n\
         - execute_command runs any command by id (list_commands finds them: sort, filter, conditional formatting, freeze \
         panes, sheet.insert, sheet.rename…). Don't open, save, close or print files: the person does that. Everything you do \
         in one turn is one Undo step for the person.\n\
         \n\
         When you're done, reply in the person's language in one to three short sentences: what you made or changed and \
         where (the cells). Only describe changes your tool calls actually made; if you still need to change something, \
         call the tool first, then reply. Don't paste the table into the chat. If the person only asks a question about their data, read \
         it and answer in the chat without changing anything."
    )
}

/// A tool call as one short line.
pub(crate) fn step_label(app: &App, name: &str, input: &Value) -> String {
    let range = || input.get("range").or(input.get("cell")).and_then(Value::as_str).map(|r| format!(" {r}")).unwrap_or_default();
    match name {
        "execute_command" => {
            let id = input.get("command").and_then(Value::as_str).unwrap_or("");
            let _ = app;
            let language = if crate::agent_ui::arabic_ui() { crate::i18n::Language::Ar } else { crate::i18n::Language::En };
            gridcraft_engine::find_command(id).map(|c| language.tr(c.label).replace('\n', " ")).unwrap_or_else(|| id.to_string())
        }
        "inspect_workbook" => l("فحص المصنف", "Inspecting the workbook").into(),
        "read_range" => format!("{}{}", l("قراءة الخلايا", "Reading cells"), range()),
        "write_range" => format!("{}{}", l("كتابة البيانات", "Writing data"), range()),
        "set_cell" => format!("{}{}", l("كتابة خلية", "Writing a cell"), range()),
        "get_cell" => format!("{}{}", l("قراءة خلية", "Reading a cell"), range()),
        "evaluate_formula" => l("حساب صيغة", "Evaluating a formula").into(),
        "select" => format!("{}{}", l("تحديد", "Selecting"), range()),
        "format_range" => format!("{}{}", l("تنسيق", "Formatting"), range()),
        "create_table" => format!("{}{}", l("إنشاء جدول", "Creating a table"), range()),
        "insert_chart" => l("إدراج مخطط", "Inserting a chart").into(),
        "sort_range" => l("فرز", "Sorting").into(),
        "filter" => l("تصفية", "Filtering").into(),
        "list_commands" | "list_functions" => l("البحث عن أمر", "Looking up commands").into(),
        other => other.into(),
    }
}

/// What the agent does, under its greeting.
pub(crate) fn welcome() -> &'static str {
    l(
        "اطلب مني ما تريد في هذا المصنف، فأبني الجداول وأكتب الصيغ وأنسّق وأرسم المخططات أمامك. يمكنك التراجع عن كل ما أفعله بضغطة واحدة.",
        "Ask me for anything in this workbook and I'll build tables, write formulas, format and chart it as you watch. One Undo takes back everything I did.",
    )
}

/// The suggestions shown on an empty chat: label and request.
pub(crate) fn suggestions() -> [(&'static str, &'static str); 5] {
    [
        (
            l("ميزانية شهرية", "Monthly budget"),
            l(
                "أنشئ ميزانية شهرية لأسرة: الدخل والمصروفات بالفئات والمجموع والفرق.",
                "Create a monthly family budget: income, expenses by category, totals and the difference.",
            ),
        ),
        (
            l("لخّص البيانات", "Summarize the data"),
            l(
                "لخّص البيانات في هذه الورقة: المجموع والمتوسط وأعلى قيمة.",
                "Summarize the data on this sheet: totals, averages and the highest values.",
            ),
        ),
        (
            l("نسّق كجدول", "Format as a table"),
            l("نسّق البيانات في هذه الورقة كجدول احترافي.", "Format the data on this sheet as a professional table."),
        ),
        (l("أضف مخططًا", "Add a chart"), l("أضف مخططًا مناسبًا للبيانات في هذه الورقة.", "Add a chart that suits the data on this sheet.")),
        (l("اشرح الصيغ", "Explain the formulas"), l("اشرح الصيغ المستخدمة في هذه الورقة.", "Explain the formulas used on this sheet.")),
    ]
}

/// The pane at the window's side, while it is open.
pub(crate) fn panel(app: &mut App, ui: &mut egui::Ui) {
    if !app.agent.open {
        return;
    }
    let t = crate::theme::Tokens::get(ui.ctx());
    // Capped at half the window so it never covers the sheet.
    let max = (ui.available_width() / 2.0).max(320.0);
    let panel = egui::Panel::right("agent_pane").default_size(360.0).min_size(280.0).max_size(max).resizable(true);
    panel.frame(egui::Frame::NONE.fill(t.ribbon).inner_margin(10)).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(crate::agent_ui::title()).font(crate::theme::ui_bold(15.0)));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if crate::widgets::icon_button(ui, crate::icons::Icon::Close, t.text_dim, l("إغلاق", "Close"), egui::vec2(22.0, 22.0)).clicked()
                {
                    app.agent.open = false;
                }
            });
        });
        ui.separator();
        crate::agent_ui::pane(app, ui);
    });
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn the_agent_cannot_touch_files_or_the_window() {
        for c in ["file.save", "file.open", "app.quit", "ui.dialog", "macro.run", "edit.undo", "python.run"] {
            assert!(blocked(c), "{c}");
        }
        for c in ["home.bold", "cell.set", "insert.chart", "home.autofitColumnWidth"] {
            assert!(!blocked(c), "{c}");
        }
    }

    #[test]
    fn the_agent_sees_its_tools_and_one_workbook() {
        let specs = specs();
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names.len(), TOOLS.len(), "{names:?}");
        for s in &specs {
            let props = s.schema.get("properties");
            assert!(props.and_then(|p| p.get("window").or(p.get("doc"))).is_none(), "{} still offers a window", s.name);
        }
    }
}
