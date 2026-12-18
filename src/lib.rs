//! Inspection Lens for OpenIDEA: render the Problems view's diagnostics
//! inline, after the text of the line they belong to.
//!
//! `host::problems` is the source (LSP, linters, spelling and plugin
//! diagnostics alike); `host::set_actionable_decorations` draws one annotation
//! per line with a severity style, a Markdown hover card (with Reveal buttons),
//! the message text after the line, and an optional severity-tinted line
//! background. `Project::read_file` supplies UTF-16 line ends (unsaved editor
//! content wins).
//!
//! Only the files open in the invoking window (plus the files this plugin
//! still has decorations for) are rendered. Settings, line ends, diagnostics
//! and rendered decorations are cached per file, so a refresh that changes
//! nothing in an open file costs no file reads, no allocations and no host
//! decoration updates. Settings are re-read only when the host says they
//! changed (or on the Refresh command).

use openidea_plugin::{
    ActionableDecoration, CardAction, DecorationColors, Diagnostic, Error, Event, Invocation, Plugin, Position,
    Project, Range, Severity, host, register_plugin,
};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

const SET: &str = "inspection-lens";
const PATHS_KEY: &str = "decorated-paths";
/// Space between the code and the first message, as in Inspection Lens.
const PREFIX: &str = "  ";
/// The host accepts at most four action buttons per hover card.
const MAX_CARD_ACTIONS: usize = 4;
/// The host's limits for a card action's fields.
const MAX_LABEL_BYTES: usize = 64;
const MAX_TOOLTIP_BYTES: usize = 256;
const MAX_ARGUMENT_BYTES: usize = 4096;

/// PyCharm's three hover modes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum HoverMode {
    Disabled,
    #[default]
    Full,
    Message,
}

/// The categories of the Shown Severities settings; each diagnostic is in one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Category {
    Agent,
    Errors,
    Warnings,
    DebuggerSuggestions,
    Information,
    WeakWarnings,
    ServerProblems,
    SyntaxErrors,
    Typos,
    StyleSuggestions,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Shown {
    agent: bool,
    errors: bool,
    warnings: bool,
    debugger_suggestions: bool,
    information: bool,
    weak_warnings: bool,
    server_problems: bool,
    syntax_errors: bool,
    typos: bool,
    style_suggestions: bool,
    other: bool,
}

impl Default for Shown {
    fn default() -> Self {
        Self {
            agent: true,
            errors: true,
            warnings: true,
            debugger_suggestions: true,
            information: true,
            weak_warnings: true,
            server_problems: true,
            syntax_errors: true,
            typos: true,
            style_suggestions: true,
            other: true,
        }
    }
}

impl Shown {
    fn get(&self, category: Category) -> bool {
        match category {
            Category::Agent => self.agent,
            Category::Errors => self.errors,
            Category::Warnings => self.warnings,
            Category::DebuggerSuggestions => self.debugger_suggestions,
            Category::Information => self.information,
            Category::WeakWarnings => self.weak_warnings,
            Category::ServerProblems => self.server_problems,
            Category::SyntaxErrors => self.syntax_errors,
            Category::Typos => self.typos,
            Category::StyleSuggestions => self.style_suggestions,
            Category::Other => self.other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Config {
    use_editor_font: bool,
    highlight_lines: bool,
    max_description_length: usize,
    hover_mode: HoverMode,
    shown: Shown,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            use_editor_font: true,
            highlight_lines: true,
            max_description_length: 120,
            hover_mode: HoverMode::default(),
            shown: Shown::default(),
        }
    }
}

fn bool_setting(key: &str, default: bool) -> bool {
    host::setting_bool(key).unwrap_or(default)
}

fn usize_setting(key: &str, default: usize) -> usize {
    host::setting_number(key).and_then(|n| (0.0..=10_000.0).contains(&n).then_some(n as usize)).unwrap_or(default)
}

impl Config {
    fn read() -> Self {
        let d = Self::default();
        Self {
            use_editor_font: bool_setting("useEditorFont", d.use_editor_font),
            highlight_lines: bool_setting("highlightLines", d.highlight_lines),
            max_description_length: usize_setting("maxDescriptionLength", d.max_description_length),
            hover_mode: match host::setting_string("hoverMode").as_deref() {
                Some("Disabled") => HoverMode::Disabled,
                Some("Left click jumps to highlight, middle click shows intentions") => HoverMode::Message,
                _ => HoverMode::Full,
            },
            shown: Shown {
                agent: bool_setting("showAgent", d.shown.agent),
                errors: bool_setting("showErrors", d.shown.errors),
                warnings: bool_setting("showWarnings", d.shown.warnings),
                debugger_suggestions: bool_setting("showDebuggerSuggestions", d.shown.debugger_suggestions),
                information: bool_setting("showInformation", d.shown.information),
                weak_warnings: bool_setting("showWeakWarnings", d.shown.weak_warnings),
                server_problems: bool_setting("showServerProblems", d.shown.server_problems),
                syntax_errors: bool_setting("showSyntaxErrors", d.shown.syntax_errors),
                typos: bool_setting("showTypos", d.shown.typos),
                style_suggestions: bool_setting("showStyleSuggestions", d.shown.style_suggestions),
                other: bool_setting("showOther", d.shown.other),
            },
        }
    }
}

/// Case-insensitive ASCII substring test without allocating a lowercased copy.
/// Non-ASCII needles (the Chinese keywords) are matched as-is.
fn contains_ci(haystack: &str, needle: &str) -> bool {
    if needle.is_ascii() {
        let needle = needle.as_bytes();
        if needle.is_empty() {
            return true;
        }
        haystack.as_bytes().windows(needle.len()).any(|window| window.eq_ignore_ascii_case(needle))
    } else {
        haystack.contains(needle)
    }
}

fn matches_any(d: &Diagnostic, needles: &[&str]) -> bool {
    let fields = [Some(d.message.as_str()), d.source.as_deref(), d.code.as_deref()];
    needles
        .iter()
        .any(|needle| fields.iter().flatten().any(|field| contains_ci(field, needle)))
}

/// Spelling / grammar problems are reported by several producers with no
/// shared severity, so recognise them by their message, tool or rule id.
fn is_typo(d: &Diagnostic) -> bool {
    matches_any(d, &["typo", "spell", "grammar", "拼写"])
}

/// One category per diagnostic. Keywords refine the vague severities (Info, Hint,
/// warnings flagged unnecessary/deprecated); they never demote an Error — a server
/// crash message that happens to contain "lint" or "style" stays an error.
fn classify(d: &Diagnostic) -> Category {
    if d.unnecessary || d.deprecated {
        return Category::WeakWarnings;
    }
    if d.severity == Severity::Error {
        if matches_any(d, &["syntax", "parse error", "unexpected token", "expected expression"]) {
            return Category::SyntaxErrors;
        }
        if matches_any(d, &["language server", "lsp", "server crashed", "server error"]) {
            return Category::ServerProblems;
        }
        return Category::Errors;
    }
    if matches_any(d, &["agent", "ai suggestion", "智能体"]) {
        return Category::Agent;
    }
    if is_typo(d) {
        return Category::Typos;
    }
    if matches_any(d, &["debugger", "breakpoint"]) {
        return Category::DebuggerSuggestions;
    }
    if matches_any(d, &["style", "convention", "naming", "formatting", "lint"]) {
        return Category::StyleSuggestions;
    }
    match d.severity {
        Severity::Warning => Category::Warnings,
        Severity::Info => Category::Information,
        Severity::Hint | Severity::Error => Category::Other,
    }
}

fn visible(cfg: &Config, d: &Diagnostic) -> bool {
    cfg.shown.get(classify(d))
}

fn rank(d: &Diagnostic) -> u8 {
    match d.severity {
        Severity::Error => 0,
        Severity::Warning => 1,
        Severity::Info => 2,
        Severity::Hint => 3,
    }
}

/// The decoration style, named after the Color Scheme attribute whose colour it uses
/// (Error, Warning, Weak warning, Typo, Information): editing the scheme recolours the
/// annotation together with the code it describes.
fn severity_style(category: Category) -> &'static str {
    match category {
        Category::Errors | Category::SyntaxErrors | Category::ServerProblems => "error",
        Category::Warnings => "warning",
        Category::WeakWarnings => "weak",
        Category::Typos => "typo",
        Category::Information
        | Category::StyleSuggestions
        | Category::DebuggerSuggestions
        | Category::Agent => "info",
        Category::Other => "muted",
    }
}

fn style(cfg: &Config, category: Category) -> &'static str {
    if !cfg.use_editor_font { "muted" } else { severity_style(category) }
}

/// The line-background tint per severity, as #rrggbbaa (the low alpha keeps the
/// code readable in light and dark themes alike).
fn highlight_color(category: Category) -> &'static str {
    match severity_style(category) {
        "error" => "#d1242f14",
        "warning" => "#9a670014",
        "weak" => "#6e778114",
        "typo" => "#1a7f3714",
        "info" => "#0969da14",
        _ => "#6e778110",
    }
}

/// One line of the message: whitespace collapsed to single spaces, truncated at
/// the configured character count with an ellipsis. Allocation-free until the
/// output string is built.
fn message(cfg: &Config, d: &Diagnostic) -> String {
    let max = cfg.max_description_length;
    let mut out = String::with_capacity(d.message.len().min(max.max(1)).min(160));
    let mut count = 0usize;
    let mut first_word = true;
    let mut more = false;
    'outer: for word in d.message.split_whitespace() {
        if !first_word {
            if max > 0 && count >= max {
                more = true;
                break;
            }
            out.push(' ');
            count += 1;
        }
        first_word = false;
        for ch in word.chars() {
            if max > 0 && count >= max {
                more = true;
                break 'outer;
            }
            out.push(ch);
            count += 1;
        }
    }
    if max > 0 && more {
        let mut truncated: String = out.chars().take(max.saturating_sub(1)).collect();
        truncated.push('…');
        return truncated;
    }
    out
}

fn category_label(category: Category) -> &'static str {
    match category {
        Category::Agent => "Agent suggestion",
        Category::Errors => "Error",
        Category::Warnings => "Warning",
        Category::DebuggerSuggestions => "Debugger suggestion",
        Category::Information => "Information",
        Category::WeakWarnings => "Weak warning",
        Category::ServerProblems => "Server problem",
        Category::SyntaxErrors => "Syntax error",
        Category::Typos => "Typo",
        Category::StyleSuggestions => "Style suggestion",
        Category::Other => "Other",
    }
}

/// Escape text for inline Markdown: markup characters become literals and line
/// breaks collapse to spaces, so a diagnostic message can never inject markup.
fn md_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' | '\r' | '\t' => out.push(' '),
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '#' | '|' | '~' | '{' | '}' | '!' | '-' | '+' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Content for a Markdown code span: newlines collapse and backticks are
/// replaced so the span cannot be terminated early.
fn md_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '`' => out.push('\''),
            '\n' | '\r' | '\t' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().filter(|name| !name.is_empty()).unwrap_or(path)
}

/// Truncate to at most `max_bytes` UTF-8 bytes without control characters,
/// ending with an ellipsis when shortened. Fits the host's action limits.
fn fit_label(text: &str, max_bytes: usize) -> String {
    let clean: String = text.chars().filter(|ch| !ch.is_control()).collect();
    if clean.len() <= max_bytes {
        return clean;
    }
    let budget = max_bytes.saturating_sub(3);
    let mut out = String::new();
    for ch in clean.chars() {
        if out.len() + ch.len_utf8() > budget {
            break;
        }
        out.push(ch);
    }
    if out.len() + '…'.len_utf8() <= max_bytes {
        out.push('…');
    }
    out
}

/// The JSON argument the Reveal command expects for a path and range.
fn reveal_argument(path: &str, range: Range) -> Option<String> {
    serde_json::to_string(&serde_json::json!({
        "path": path,
        "start": [range.start.line, range.start.character],
        "end": [range.end.line, range.end.character],
    }))
    .ok()
}

fn parse_reveal(argument: &str) -> Option<(String, Range)> {
    let value: serde_json::Value = serde_json::from_str(argument).ok()?;
    let path = value.get("path")?.as_str()?.to_owned();
    let start = value.get("start")?.as_array()?;
    let end = value.get("end")?.as_array()?;
    if start.len() != 2 || end.len() != 2 {
        return None;
    }
    let number = |value: &serde_json::Value| value.as_u64().and_then(|n| u32::try_from(n).ok());
    let range = Range::new(
        Position::new(number(&start[0])?, number(&start[1])?),
        Position::new(number(&end[0])?, number(&end[1])?),
    );
    Some((path, range))
}

struct Entry<'a> {
    diagnostic: &'a Diagnostic,
    category: Category,
    rank: u8,
}

fn card_actions(path: &str, group: &[Entry<'_>]) -> Vec<CardAction> {
    let mut actions = Vec::with_capacity(group.len().min(MAX_CARD_ACTIONS));
    let first = &group[0];
    if let Some(argument) = reveal_argument(path, first.diagnostic.range)
        .filter(|argument| argument.len() <= MAX_ARGUMENT_BYTES)
    {
        actions.push(CardAction {
            icon: None,
            label: "Reveal".into(),
            tooltip: Some("Open this problem in the editor".into()),
            command: "reveal".into(),
            argument: Some(argument),
        });
    }
    for entry in group {
        for related in &entry.diagnostic.related {
            if actions.len() >= MAX_CARD_ACTIONS {
                return actions;
            }
            let location = &related.location;
            let Some(argument) = reveal_argument(&location.path, location.range)
                .filter(|argument| argument.len() <= MAX_ARGUMENT_BYTES)
            else {
                continue;
            };
            if actions.iter().any(|action| action.argument.as_deref() == Some(argument.as_str())) {
                continue;
            }
            let mut label = fit_label(
                &format!("Open {}:{}", file_name(&location.path), location.range.start.line + 1),
                MAX_LABEL_BYTES,
            );
            if label.is_empty() {
                label = "Related".into();
            }
            let tooltip = fit_label(related.message.trim(), MAX_TOOLTIP_BYTES);
            actions.push(CardAction {
                icon: None,
                label,
                tooltip: (!tooltip.is_empty()).then_some(tooltip),
                command: "reveal".into(),
                argument: Some(argument),
            });
        }
    }
    actions
}

/// The rich Markdown hover card: per problem, its category, tool and rule id,
/// the message, and every related location.
fn full_markdown(group: &[Entry<'_>]) -> String {
    let mut out = String::new();
    for (index, entry) in group.iter().enumerate() {
        if index > 0 {
            out.push_str("\n\n---\n\n");
        }
        let d = entry.diagnostic;
        let _ = write!(out, "**{}**", category_label(entry.category));
        if let Some(source) = d.source.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let _ = write!(out, " · `{}`", md_code(source));
        }
        if let Some(code) = d.code.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let _ = write!(out, " · `{}`", md_code(code));
        }
        out.push_str("\n\n");
        out.push_str(&md_escape(d.message.trim()));
        for related in &d.related {
            let _ = write!(
                out,
                "\n\n↳ `{}:{}:{}` — {}",
                md_code(&related.location.path),
                related.location.range.start.line + 1,
                related.location.range.start.character + 1,
                md_escape(related.message.trim())
            );
        }
    }
    out
}

fn utf16_len(line: &str) -> u32 {
    if line.is_ascii() { line.len() as u32 } else { line.encode_utf16().count() as u32 }
}

/// The UTF-16 length of every line of a document, indexed by line number.
fn line_ends_of(text: &str) -> Vec<u32> {
    text.lines().map(utf16_len).collect()
}

fn document_line_ends(path: &str) -> Vec<u32> {
    let Some(project): Option<Project> = host::project_of(path) else { return Vec::new() };
    // `read_file` already prefers unsaved editor content, and is available
    // without a focused editor (unlike the versioned document API).
    project.read_file(path).map(|text| line_ends_of(&text)).unwrap_or_default()
}

/// Pure rendering: the settings, a file's diagnostics and its cached line ends
/// in, decorations out. Each problem line gets a background tint (when enabled)
/// followed by the annotation at the line's UTF-16 end.
fn decorations_for(
    cfg: &Config,
    path: &str,
    diagnostics: &[Diagnostic],
    line_ends: &[u32],
) -> Vec<ActionableDecoration> {
    let mut by_line: BTreeMap<u32, Vec<Entry<'_>>> = BTreeMap::new();
    for d in diagnostics {
        let category = classify(d);
        if !cfg.shown.get(category) {
            continue;
        }
        by_line.entry(d.range.start.line).or_default().push(Entry { diagnostic: d, category, rank: rank(d) });
    }
    let mut out = Vec::with_capacity(by_line.len() * 2);
    for (line, mut group) in by_line {
        group.sort_by_key(|entry| (entry.rank, entry.diagnostic.range.start.character));
        let first = &group[0];
        let hidden = group.len() - 1;
        let mut after = String::with_capacity(PREFIX.len() + 48);
        after.push_str(PREFIX);
        after.push_str(&message(cfg, first.diagnostic));
        if hidden > 0 {
            let _ = write!(after, " · +{hidden} more");
        }
        let (hover, markdown_hover, actions) = match cfg.hover_mode {
            HoverMode::Disabled => (None, None, Vec::new()),
            HoverMode::Message => {
                let mut text = String::new();
                for (index, entry) in group.iter().enumerate() {
                    if index > 0 {
                        text.push('\n');
                    }
                    text.push_str(entry.diagnostic.message.trim());
                }
                (Some(text), None, Vec::new())
            }
            HoverMode::Full => (None, Some(full_markdown(&group)), card_actions(path, &group)),
        };
        let end = line_ends
            .get(line as usize)
            .copied()
            .unwrap_or_else(|| first.diagnostic.range.end.character.max(first.diagnostic.range.start.character));
        if cfg.highlight_lines {
            if let Some(&end) = line_ends.get(line as usize) {
                if end > 0 {
                    out.push(ActionableDecoration {
                        range: Range::new(Position::new(line, 0), Position::new(line, end)),
                        style: String::new(),
                        hover: None,
                        after: None,
                        markdown_hover: None,
                        colors: Some(DecorationColors {
                            foreground: None,
                            background: Some(highlight_color(first.category).into()),
                        }),
                        actions: Vec::new(),
                    });
                }
            }
        }
        out.push(ActionableDecoration {
            range: Range::new(Position::new(line, end), Position::new(line, end)),
            style: style(cfg, first.category).into(),
            hover,
            after: Some(after),
            markdown_hover,
            colors: None,
            actions,
        });
    }
    out
}

/// Adds a diagnostic unless an earlier one in the same file has the same range
/// and message (two producers reporting one problem), without cloning either.
fn push_unique(items: &mut Vec<Diagnostic>, index: &mut HashMap<Range, Vec<usize>>, diagnostic: Diagnostic) {
    let slots = index.entry(diagnostic.range).or_default();
    if slots.iter().any(|&slot| items[slot].message == diagnostic.message) {
        return;
    }
    slots.push(items.len());
    items.push(diagnostic);
}

fn load_paths() -> Vec<String> {
    host::storage::get(PATHS_KEY).ok().flatten().and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default()
}

fn save_paths(paths: &[String]) {
    if let Ok(json) = serde_json::to_string(paths) {
        let _ = host::storage::set(PATHS_KEY, &json);
    }
}

fn push_decorations(path: &str, items: &[ActionableDecoration]) -> bool {
    host::set_actionable_decorations(path, SET, items).is_ok()
}

/// What this plugin knows about one file: its last diagnostics, the UTF-16 line
/// ends of its text, and the decoration list the host currently holds for it.
#[derive(Default)]
struct FileState {
    diagnostics: Vec<Diagnostic>,
    decorations: Vec<ActionableDecoration>,
    line_ends: Option<Vec<u32>>,
    /// False until the host holds exactly `decorations` for this file.
    synced: bool,
}

pub struct InspectionLens {
    loaded: bool,
    config: Option<Config>,
    hidden: bool,
    files: BTreeMap<String, FileState>,
    /// The path list last written to storage.
    saved: Vec<String>,
}

impl Default for InspectionLens {
    fn default() -> Self {
        Self { loaded: false, config: None, hidden: false, files: BTreeMap::new(), saved: Vec::new() }
    }
}

impl InspectionLens {
    /// Restores the persisted path list once per instance (an instance is
    /// recreated after idle reclaim, so nothing else survives in memory).
    fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let paths = load_paths();
        for path in &paths {
            self.files.entry(path.clone()).or_default();
        }
        self.saved = paths;
    }

    fn ensure_config(&mut self) -> Config {
        if let Some(config) = &self.config {
            return config.clone();
        }
        let config = Config::read();
        self.config = Some(config.clone());
        config
    }

    /// Re-reads all settings. When the result differs from the cached config,
    /// every tracked file is marked unsynced so the next pass re-renders it
    /// from its cached diagnostics without asking the host for them again.
    fn reload_config(&mut self) -> Config {
        let previous = self.config.clone();
        let config = Config::read();
        if previous.as_ref() != Some(&config) {
            self.config = Some(config.clone());
            for state in self.files.values_mut() {
                state.synced = false;
            }
        }
        config
    }

    /// Writes the tracked path list to storage only when it actually changed.
    fn persist(&mut self) {
        let paths: Vec<String> = self.files.keys().cloned().collect();
        if paths != self.saved {
            save_paths(&paths);
            self.saved = paths;
        }
    }

    /// Renders one tracked file from its cached diagnostics and line ends, and
    /// updates the host only when the decoration list differs from what the
    /// host already holds. Clears a file whose diagnostics are gone.
    fn resync_cached(&mut self, cfg: &Config, path: &str) {
        let Some(state) = self.files.get(path) else { return };
        if state.line_ends.is_none() && state.diagnostics.iter().any(|d| visible(cfg, d)) {
            let ends = document_line_ends(path);
            if let Some(state) = self.files.get_mut(path) {
                state.line_ends = Some(ends);
            }
        }
        let Some(state) = self.files.get(path) else { return };
        let items = if state.diagnostics.is_empty() {
            Vec::new()
        } else {
            decorations_for(cfg, path, &state.diagnostics, state.line_ends.as_deref().unwrap_or(&[]))
        };
        let changed = !state.synced || state.decorations != items;
        let mut synced_ok = state.synced;
        if changed && push_decorations(path, &items) {
            synced_ok = true;
            if let Some(state) = self.files.get_mut(path) {
                state.decorations = items;
                state.synced = true;
            }
        }
        if synced_ok {
            let empty = self.files.get(path).is_some_and(|state| state.diagnostics.is_empty() && state.decorations.is_empty());
            if empty {
                self.files.remove(path);
            }
        }
    }

    /// Applies a fresh diagnostics list for one file. A clean file whose
    /// diagnostics did not change is skipped entirely: no file read, no
    /// rendering, no host call.
    fn apply_file(&mut self, cfg: &Config, path: &str, diagnostics: Vec<Diagnostic>, dirty: bool) {
        if diagnostics.is_empty() && !self.files.contains_key(path) {
            return;
        }
        let (skip, read_needed) = {
            let state = self.files.entry(path.to_owned()).or_default();
            let changed = state.diagnostics != diagnostics;
            let skip = !dirty && state.synced && !changed;
            let visible_any = diagnostics.iter().any(|d| visible(cfg, d));
            let read = !diagnostics.is_empty() && visible_any && (dirty || changed || state.line_ends.is_none());
            (skip, read)
        };
        if skip {
            return;
        }
        let ends = if read_needed { Some(document_line_ends(path)) } else { None };
        if let Some(state) = self.files.get_mut(path) {
            if let Some(ends) = ends {
                state.line_ends = Some(ends);
            }
            if diagnostics.is_empty() {
                state.line_ends = None;
            }
            state.diagnostics = diagnostics;
        }
        self.resync_cached(cfg, path);
    }

    /// Re-reads the whole Problems snapshot and the invoking window's open
    /// editors, then updates only the files that are open or still tracked.
    fn full_refresh(&mut self, reload_config: bool) {
        self.ensure_loaded();
        if self.hidden {
            return;
        }
        let cfg = if reload_config { self.reload_config() } else { self.ensure_config() };
        // `open_editors` and `problems` need an invoking window. A window-less
        // activation keeps the last snapshot instead of wiping it.
        let Ok(editors) = host::open_editors() else { return };
        let Ok(files) = host::problems(None) else { return };

        let mut targets: BTreeMap<String, bool> = BTreeMap::new();
        for editor in editors {
            targets.insert(editor.path, editor.dirty);
        }
        for path in self.files.keys() {
            targets.entry(path.clone()).or_insert(false);
        }

        let mut gathered: HashMap<String, (Vec<Diagnostic>, HashMap<Range, Vec<usize>>)> = HashMap::new();
        for file in files {
            if !targets.contains_key(&file.path) {
                continue;
            }
            let entry = gathered.entry(file.path).or_default();
            for diagnostic in file.diagnostics {
                push_unique(&mut entry.0, &mut entry.1, diagnostic);
            }
        }

        for (path, dirty) in targets {
            let diagnostics = gathered.remove(&path).map(|(items, _)| items).unwrap_or_default();
            self.apply_file(&cfg, &path, diagnostics, dirty);
        }
        self.persist();
    }

    /// A file was opened in an editor: read its diagnostics and its current
    /// text (unsaved content wins), and render just that file.
    fn refresh_opened(&mut self, path: &str) {
        self.ensure_loaded();
        if self.hidden {
            return;
        }
        let cfg = self.ensure_config();
        let Ok(files) = host::problems(Some(path)) else { return };
        let mut items = Vec::new();
        let mut index = HashMap::new();
        for file in files {
            if file.path != path {
                continue;
            }
            for diagnostic in file.diagnostics {
                push_unique(&mut items, &mut index, diagnostic);
            }
        }
        self.apply_file(&cfg, path, items, true);
        self.persist();
    }

    /// A file's editor closed: if no other editor in this window shows it,
    /// withdraw its decorations and forget it.
    fn refresh_closed(&mut self, path: &str) {
        self.ensure_loaded();
        if self.hidden {
            return;
        }
        let Ok(editors) = host::open_editors() else { return };
        if editors.iter().any(|editor| editor.path == path) {
            return;
        }
        if self.files.contains_key(path) && push_decorations(path, &[]) {
            self.files.remove(path);
        }
        self.persist();
    }

    /// Settings changed while a window is available: re-render tracked files
    /// from cache instead of re-reading the Problems snapshot.
    fn refresh_settings(&mut self) {
        self.ensure_loaded();
        if self.hidden {
            return;
        }
        if self.config.is_none() {
            let _ = self.reload_config();
            self.full_refresh(false);
            return;
        }
        let cfg = self.reload_config();
        let paths: Vec<String> = self.files.keys().cloned().collect();
        for path in paths {
            self.resync_cached(&cfg, &path);
        }
        self.persist();
    }

    /// Hides every annotation (and skips all work until shown again), or shows
    /// them again by refreshing from the current snapshot.
    fn toggle(&mut self) {
        self.ensure_loaded();
        if self.hidden {
            self.hidden = false;
            self.full_refresh(true);
        } else {
            self.hidden = true;
            let _ = host::clear_decorations(SET);
            self.files.clear();
            self.persist();
        }
    }

    fn reveal(&self, argument: Option<&str>) -> Result<(), Error> {
        let Some(argument) = argument else { return Ok(()) };
        let Some((path, range)) = parse_reveal(argument) else { return Ok(()) };
        host::open_editor(&path, Some(range))
    }
}

enum PathAction {
    Opened(String),
    Closed(String),
}

impl Plugin for InspectionLens {
    fn run_command(&mut self, id: &str, _ctx: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
        match id {
            "refresh" => {
                self.full_refresh(true);
                Ok(None)
            }
            "toggle" => {
                self.toggle();
                Ok(None)
            }
            "reveal" => {
                self.reveal(arg)?;
                Ok(None)
            }
            _ => Err(Error::NotFound(format!("command {id}"))),
        }
    }

    fn handle_events(&mut self, events: &[Event], _ctx: &Invocation) {
        if events.is_empty() || self.hidden {
            return;
        }
        let mut settings = false;
        let mut problems = false;
        let mut path_actions: Vec<PathAction> = Vec::new();
        for event in events {
            match event {
                Event::FileOpened(path) => path_actions.push(PathAction::Opened(path.clone())),
                Event::Other { kind, data } => match kind.as_str() {
                    "problems-changed" => problems = true,
                    "settings-changed" => settings = true,
                    "file-closed" => {
                        if let Ok(path) = serde_json::from_str::<String>(data) {
                            path_actions.push(PathAction::Closed(path));
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        if problems {
            if settings {
                let _ = self.reload_config();
            }
            self.full_refresh(false);
        } else if settings {
            self.refresh_settings();
        }
        for action in path_actions {
            match action {
                PathAction::Opened(path) => self.refresh_opened(&path),
                PathAction::Closed(path) => self.refresh_closed(&path),
            }
        }
    }
}

register_plugin!(InspectionLens);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;
    use openidea_plugin::{Location, RelatedInformation};

    const PATH: &str = "/project/a.rs";

    fn diag(line: u32, sev: Severity, msg: &str) -> Diagnostic {
        Diagnostic::new(Range::new(Position::new(line, 0), Position::new(line, 3)), sev, msg)
    }

    fn annotations(items: &[ActionableDecoration]) -> Vec<&ActionableDecoration> {
        items.iter().filter(|item| item.after.is_some()).collect()
    }

    fn highlights(items: &[ActionableDecoration]) -> Vec<&ActionableDecoration> {
        items.iter().filter(|item| item.after.is_none() && item.colors.is_some()).collect()
    }

    fn render(cfg: &Config, diagnostics: &[Diagnostic], text: &str) -> Vec<ActionableDecoration> {
        let ends = line_ends_of(text);
        decorations_for(cfg, PATH, diagnostics, &ends)
    }

    fn host_items(host: &MockHost, path: &str) -> Vec<ActionableDecoration> {
        host.actionable_decorations().get(&(SET.into(), path.into())).cloned().unwrap_or_default()
    }

    fn related(path: &str, line: u32, character: u32, message: &str) -> RelatedInformation {
        RelatedInformation {
            location: Location {
                path: path.into(),
                range: Range::new(Position::new(line, character), Position::new(line, character + 1)),
            },
            message: message.into(),
        }
    }

    #[test]
    fn renders_at_utf16_line_end_with_the_severity_style() {
        let items = render(&Config::default(), &[diag(1, Severity::Error, "boom")], "abc\n😀x\n");
        assert_eq!(items.len(), 2);
        let annotation = annotations(&items)[0];
        assert_eq!(annotation.range, Range::new(Position::new(1, 3), Position::new(1, 3)));
        assert_eq!(annotation.style, "error");
        assert_eq!(annotation.after.as_deref(), Some("  boom"));
        assert_eq!(annotation.hover, None);
        assert!(annotation.markdown_hover.as_deref().unwrap().contains("boom"));
        let highlight = highlights(&items)[0];
        assert_eq!(highlight.range, Range::new(Position::new(1, 0), Position::new(1, 3)));
    }

    #[test]
    fn groups_by_line_orders_by_severity_and_collapses_extras() {
        let diags = vec![
            diag(0, Severity::Info, "third"),
            diag(0, Severity::Error, "first"),
            diag(0, Severity::Warning, "second"),
            diag(1, Severity::Hint, "other line"),
        ];
        let items = render(&Config::default(), &diags, "abcd\nx\n");
        assert_eq!(items.len(), 4);
        let ann = annotations(&items);
        assert_eq!(ann.len(), 2);
        assert_eq!(ann[0].after.as_deref(), Some("  first · +2 more"));
        assert_eq!(ann[1].style, "muted");
    }

    #[test]
    fn editor_font_switch_and_hover_modes() {
        let mut d = diag(0, Severity::Error, "a rather long message").code("E42");
        d.source = Some("rust-analyzer".into());

        let items = render(&Config::default(), std::slice::from_ref(&d), "abcdef\n");
        let annotation = annotations(&items)[0];
        assert_eq!(annotation.style, "error");
        assert_eq!(annotation.after.as_deref(), Some("  a rather long message"));
        assert_eq!(annotation.hover, None);
        let markdown = annotation.markdown_hover.as_deref().unwrap();
        assert!(markdown.starts_with("**Error** · `rust-analyzer` · `E42`\n\na rather long message"), "{markdown}");
        assert_eq!(annotation.actions.len(), 1);
        assert_eq!(annotation.actions[0].label, "Reveal");
        assert_eq!(annotation.actions[0].command, "reveal");

        let cfg = Config { use_editor_font: false, ..Default::default() };
        assert_eq!(annotations(&render(&cfg, std::slice::from_ref(&d), "abcdef\n"))[0].style, "muted");

        let cfg = Config { hover_mode: HoverMode::Message, ..Default::default() };
        let items = render(&cfg, std::slice::from_ref(&d), "abcdef\n");
        let annotation = annotations(&items)[0];
        assert_eq!(annotation.hover.as_deref(), Some("a rather long message"));
        assert_eq!(annotation.markdown_hover, None);
        assert!(annotation.actions.is_empty());

        let cfg = Config { hover_mode: HoverMode::Disabled, ..Default::default() };
        let items = render(&cfg, std::slice::from_ref(&d), "abcdef\n");
        let annotation = annotations(&items)[0];
        assert_eq!(annotation.hover, None);
        assert_eq!(annotation.markdown_hover, None);
        assert!(annotation.actions.is_empty());
    }

    #[test]
    fn highlight_line_decoration_covers_the_line_with_the_severity_tint() {
        let items = render(&Config::default(), &[diag(0, Severity::Error, "boom")], "abcdef\n");
        let highlight = highlights(&items)[0];
        assert_eq!(highlight.range, Range::new(Position::new(0, 0), Position::new(0, 6)));
        assert_eq!(highlight.style, "");
        let colors = highlight.colors.as_ref().unwrap();
        assert_eq!(colors.foreground, None);
        assert_eq!(colors.background.as_deref(), Some("#d1242f14"));
        assert_eq!(highlight.after, None);
        assert!(highlight.actions.is_empty());

        let cfg = Config { highlight_lines: false, ..Default::default() };
        let items = render(&cfg, &[diag(0, Severity::Error, "boom")], "abcdef\n");
        assert!(highlights(&items).is_empty());
        assert_eq!(annotations(&items).len(), 1);
    }

    #[test]
    fn full_hover_is_a_markdown_card_with_reveal_actions() {
        let mut d = diag(0, Severity::Error, "bad *thing*").code("E42");
        d.source = Some("rust-analyzer".into());
        d.related = vec![
            related("/project/b.rs", 2, 4, "declared here"),
            related("/project/c.rs", 7, 0, "also here"),
        ];
        let items = render(&Config::default(), &[d], "abcdef\n");
        let annotation = annotations(&items)[0];
        let markdown = annotation.markdown_hover.as_deref().unwrap();
        assert!(markdown.contains("**Error**"), "{markdown}");
        assert!(markdown.contains("`rust-analyzer`"), "{markdown}");
        assert!(markdown.contains("`E42`"), "{markdown}");
        assert!(markdown.contains("bad \\*thing\\*"), "{markdown}");
        assert!(markdown.contains("↳ `/project/b.rs:3:5` — declared here"), "{markdown}");
        assert!(markdown.contains("↳ `/project/c.rs:8:1` — also here"), "{markdown}");

        assert_eq!(annotation.actions.len(), 3);
        assert_eq!(annotation.actions[0].label, "Reveal");
        let (path, range) = parse_reveal(annotation.actions[0].argument.as_deref().unwrap()).unwrap();
        assert_eq!(path, PATH);
        assert_eq!(range, diag(0, Severity::Error, "").range);
        assert_eq!(annotation.actions[1].label, "Open b.rs:3");
        let (path, range) = parse_reveal(annotation.actions[1].argument.as_deref().unwrap()).unwrap();
        assert_eq!(path, "/project/b.rs");
        assert_eq!(range.start, Position::new(2, 4));
        assert_eq!(annotation.actions[2].label, "Open c.rs:8");
    }

    #[test]
    fn card_actions_are_capped_and_fit_the_host_limits() {
        let mut d = diag(0, Severity::Error, "many related places");
        for index in 0..8 {
            d.related.push(related(&format!("/project/very/{}file.rs", "x".repeat(20)), index, 0, "related"));
        }
        let mut group_diags = vec![d];
        let mut long = diag(1, Severity::Error, "long message");
        long.related = vec![related(&format!("/project/{}", "n".repeat(300)), 0, 0, &"m".repeat(500))];
        group_diags.push(long);
        let items = render(&Config::default(), &group_diags, "abc\ndef\n");
        for item in annotations(&items) {
            assert!(item.actions.len() <= MAX_CARD_ACTIONS);
            for action in &item.actions {
                assert!(!action.label.is_empty() && action.label.len() <= MAX_LABEL_BYTES);
                assert!(!action.label.chars().any(char::is_control));
                assert!(action.tooltip.as_ref().is_none_or(|t| t.len() <= MAX_TOOLTIP_BYTES));
                assert!(action.argument.as_ref().unwrap().len() <= MAX_ARGUMENT_BYTES);
            }
        }
    }

    #[test]
    fn every_category_switches_independently() {
        let mut typo = diag(0, Severity::Info, "拼写错误: 在单词 'remot' 中").code("typo");
        let mut weak = diag(1, Severity::Warning, "unused import");
        weak.unnecessary = true;
        let syntax = diag(2, Severity::Error, "invalid syntax");
        let style = diag(3, Severity::Warning, "naming convention");
        let server = diag(4, Severity::Error, "language server crashed");
        let hint = diag(5, Severity::Hint, "just a hint");
        let agent = diag(6, Severity::Info, "agent suggestion");
        let debugger = diag(7, Severity::Info, "breakpoint on a debugger pause");
        let diags = [
            typo.clone(),
            weak.clone(),
            syntax.clone(),
            style.clone(),
            server.clone(),
            hint.clone(),
            agent.clone(),
            debugger.clone(),
        ];

        assert_eq!(classify(&agent), Category::Agent);
        assert_eq!(classify(&debugger), Category::DebuggerSuggestions);
        assert_eq!(classify(&typo), Category::Typos);
        assert_eq!(classify(&weak), Category::WeakWarnings);
        assert_eq!(classify(&syntax), Category::SyntaxErrors);
        assert_eq!(classify(&style), Category::StyleSuggestions);
        assert_eq!(classify(&server), Category::ServerProblems);
        assert_eq!(classify(&hint), Category::Other);

        let items = decorations_for(&Config::default(), PATH, &diags, &[]);
        assert_eq!(annotations(&items).len(), 8);

        let cfg = Config {
            shown: Shown { typos: false, syntax_errors: false, other: false, ..Shown::default() },
            ..Default::default()
        };
        let items = decorations_for(&cfg, PATH, &diags, &[]);
        let ann = annotations(&items);
        assert_eq!(ann.len(), 5);
        for item in &ann {
            let after = item.after.as_deref().unwrap();
            assert!(!after.contains("拼写") && !after.contains("syntax") && !after.contains("hint"), "{after}");
        }

        typo.message = "an unrelated note".into();
        typo.code = None;
        assert!(!is_typo(&typo));
    }

    #[test]
    fn max_description_length_truncates_the_message() {
        let cfg = Config { max_description_length: 4, ..Default::default() };
        let items = render(&cfg, &[diag(0, Severity::Error, "a rather long message")], "abcdef\n");
        assert_eq!(annotations(&items)[0].after.as_deref(), Some("  a r…"));
    }

    #[test]
    fn message_collapses_whitespace_and_truncates_at_the_character_boundary() {
        let unlimited = Config { max_description_length: 0, ..Default::default() };
        assert_eq!(message(&unlimited, &diag(0, Severity::Error, "  a \n\t b  ")), "a b");

        let cfg = Config { max_description_length: 3, ..Default::default() };
        assert_eq!(message(&cfg, &diag(0, Severity::Error, "abcdef")), "ab…");
        assert_eq!(message(&cfg, &diag(0, Severity::Error, "abc")), "abc");
        assert_eq!(message(&cfg, &diag(0, Severity::Error, "ab")), "ab");
        assert_eq!(message(&cfg, &diag(0, Severity::Error, "abc def")), "ab…");

        let cfg = Config { max_description_length: 1, ..Default::default() };
        assert_eq!(message(&cfg, &diag(0, Severity::Error, "abc")), "…");

        let cfg = Config { max_description_length: 4, ..Default::default() };
        assert_eq!(message(&cfg, &diag(0, Severity::Error, "a b c")), "a b…");
    }

    #[test]
    fn duplicate_diagnostics_are_merged_without_changing_messages() {
        let mut items = Vec::new();
        let mut index = HashMap::new();
        push_unique(&mut items, &mut index, diag(0, Severity::Error, "dup"));
        push_unique(&mut items, &mut index, diag(0, Severity::Error, "dup"));
        push_unique(&mut items, &mut index, diag(0, Severity::Error, "other"));
        push_unique(&mut items, &mut index, diag(1, Severity::Error, "dup"));
        assert_eq!(items.len(), 3);
    }

    #[test]
    fn refresh_publishes_decorations_and_clears_stale_ones() {
        let host = MockHost::install();
        host.open_editor(PATH, "rust", "abc\n", &[]);
        openidea_plugin::host::publish_diagnostics(PATH, &[diag(0, Severity::Warning, "watch out")]).unwrap();
        let mut p = InspectionLens::default();
        p.run_command("refresh", &host.invocation(), None).unwrap();
        let items = host_items(&host, PATH);
        assert_eq!(annotations(&items)[0].after.as_deref(), Some("  watch out"));
        assert_eq!(annotations(&items)[0].style, "warning");
        assert_eq!(highlights(&items).len(), 1);
        assert_eq!(highlights(&items)[0].range, Range::new(Position::new(0, 0), Position::new(0, 3)));

        openidea_plugin::host::publish_diagnostics(PATH, &[]).unwrap();
        p.run_command("refresh", &host.invocation(), None).unwrap();
        assert!(host_items(&host, PATH).is_empty());
    }

    #[test]
    fn file_events_decorate_and_clear_only_their_file() {
        let host = MockHost::install();
        host.open_editor(PATH, "rust", "abc\n", &[]);
        openidea_plugin::host::publish_diagnostics(PATH, &[diag(0, Severity::Error, "boom")]).unwrap();
        let mut p = InspectionLens::default();
        let ctx = host.invocation();
        p.handle_events(&[Event::FileOpened(PATH.into())], &ctx);
        assert!(!host_items(&host, PATH).is_empty());

        // The editor now shows another file: closing PATH withdraws its set.
        let other = "/project/b.rs";
        host.add_file(other, "x\n");
        host.open_editor(other, "rust", "x\n", &[]);
        let close = Event::Other { kind: "file-closed".into(), data: serde_json::to_string(PATH).unwrap() };
        p.handle_events(&[close], &ctx);
        assert!(host_items(&host, PATH).is_empty());
    }

    #[test]
    fn dirty_editor_refreshes_line_ends_without_new_diagnostics() {
        let host = MockHost::install();
        host.open_editor(PATH, "rust", "abc", &[]);
        openidea_plugin::host::publish_diagnostics(PATH, &[diag(0, Severity::Error, "boom")]).unwrap();
        let mut p = InspectionLens::default();
        p.run_command("refresh", &host.invocation(), None).unwrap();
        assert_eq!(annotations(&host_items(&host, PATH))[0].range.start.character, 3);

        host.type_in_editor("def");
        let changed = Event::Other { kind: "problems-changed".into(), data: "{}".into() };
        p.handle_events(&[changed], &host.invocation());
        assert_eq!(annotations(&host_items(&host, PATH))[0].range.start.character, 6);
        assert_eq!(
            highlights(&host_items(&host, PATH))[0].range,
            Range::new(Position::new(0, 0), Position::new(0, 6))
        );
    }

    #[test]
    fn reveal_command_opens_the_editor_at_the_range() {
        let host = MockHost::install();
        host.add_file(PATH, "abc\n");
        let range = Range::new(Position::new(0, 1), Position::new(0, 2));
        let argument = reveal_argument(PATH, range).unwrap();
        let mut p = InspectionLens::default();
        p.run_command("reveal", &host.invocation(), Some(&argument)).unwrap();
        let selections = host.invocation().editor().unwrap().selections().unwrap();
        assert_eq!(selections, vec![range]);
    }

    #[test]
    fn toggle_command_hides_and_restores_annotations() {
        let host = MockHost::install();
        host.open_editor(PATH, "rust", "abc\n", &[]);
        openidea_plugin::host::publish_diagnostics(PATH, &[diag(0, Severity::Warning, "watch out")]).unwrap();
        let mut p = InspectionLens::default();
        p.run_command("refresh", &host.invocation(), None).unwrap();
        assert!(!host_items(&host, PATH).is_empty());

        p.run_command("toggle", &host.invocation(), None).unwrap();
        assert!(host_items(&host, PATH).is_empty());
        // Events while hidden do not bring annotations back.
        let problems = Event::Other { kind: "problems-changed".into(), data: "{}".into() };
        p.handle_events(&[problems], &host.invocation());
        assert!(host_items(&host, PATH).is_empty());

        p.run_command("toggle", &host.invocation(), None).unwrap();
        assert!(!host_items(&host, PATH).is_empty());
    }

    #[test]
    fn settings_are_read_live() {
        let host = MockHost::install();
        host.open_editor(PATH, "rust", "abc\n", &[]);
        openidea_plugin::host::publish_diagnostics(PATH, &[diag(0, Severity::Error, "boom")]).unwrap();
        let mut p = InspectionLens::default();
        p.run_command("refresh", &host.invocation(), None).unwrap();
        assert_eq!(annotations(&host_items(&host, PATH))[0].style, "error");

        host.set_setting("useEditorFont", "false");
        host.set_setting("hoverMode", "\"Disabled\"");
        p.run_command("refresh", &host.invocation(), None).unwrap();
        let items = host_items(&host, PATH);
        let annotation = annotations(&items)[0];
        assert_eq!(annotation.style, "muted");
        assert_eq!(annotation.hover, None);
        assert_eq!(annotation.markdown_hover, None);
        assert!(annotation.actions.is_empty());
        assert_eq!(highlights(&items).len(), 1);
    }

    #[test]
    fn settings_changed_event_rerenders_from_cache() {
        let host = MockHost::install();
        host.open_editor(PATH, "rust", "abc\n", &[]);
        openidea_plugin::host::publish_diagnostics(PATH, &[diag(0, Severity::Error, "boom")]).unwrap();
        let mut p = InspectionLens::default();
        p.run_command("refresh", &host.invocation(), None).unwrap();
        assert_eq!(annotations(&host_items(&host, PATH))[0].style, "error");

        host.set_setting("useEditorFont", "false");
        let event = Event::Other { kind: "settings-changed".into(), data: "[\"useEditorFont\"]".into() };
        p.handle_events(&[event], &host.invocation());
        assert_eq!(annotations(&host_items(&host, PATH))[0].style, "muted");

        host.set_setting("highlightLines", "false");
        let event = Event::Other { kind: "settings-changed".into(), data: "[\"highlightLines\"]".into() };
        p.handle_events(&[event], &host.invocation());
        assert!(highlights(&host_items(&host, PATH)).is_empty());

        // An unrelated settings-changed batch leaves the published set alone.
        let event = Event::Other { kind: "settings-changed".into(), data: "[]".into() };
        p.handle_events(&[event], &host.invocation());
        assert!(highlights(&host_items(&host, PATH)).is_empty());
        assert_eq!(annotations(&host_items(&host, PATH))[0].style, "muted");
    }

    #[test]
    fn a_windowless_activation_keeps_the_last_snapshot() {
        let host = MockHost::install();
        host.open_editor(PATH, "rust", "ab\n", &[]);
        openidea_plugin::host::publish_diagnostics(PATH, &[diag(0, Severity::Info, "note")]).unwrap();
        let mut p = InspectionLens::default();
        p.run_command("refresh", &host.invocation(), None).unwrap();
        assert!(!host_items(&host, PATH).is_empty());
        // No window: `problems` is unavailable, so nothing is withdrawn.
        host.set_project_root(None);
        p.run_command("refresh", &host.invocation(), None).unwrap();
        assert!(!host_items(&host, PATH).is_empty());
    }
}
