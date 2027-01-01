//! The keys of Bluebeam Revu for the commands PdfCraft has too, used on Windows. A command that is not listed keeps
//! PdfCraft's own shortcut; one listed without a key gives it up, because Revu uses it for something else.

use craft::keymap::Platform;
use craft::menu::Chord;
use craft::ui::runtime::commands::{AppCatalog, Binding, CommandDef, sets};
use pdfcraft_engine::commands::Shortcut;

/// Command ids and their chords. The first is the one menus show.
const KEYS: &[(&str, &[&str])] = &[
    // Selection.
    ("view.select_tool", &["V", "Shift+T"]),
    ("view.hand_tool", &["Shift+V"]),
    ("view.marquee_zoom", &["Z", "Shift+Z"]),
    ("edit.snapshot", &["G"]),
    // Markup.
    ("comment.arrow", &["A"]),
    ("comment.callout", &["Q"]),
    ("comment.cloud", &["C"]),
    ("comment.circle", &["E"]),
    ("comment.eraser", &["Shift+E"]),
    ("comment.attach", &["F"]),
    ("comment.highlight", &["H"]),
    ("comment.line", &["L"]),
    ("comment.note", &["N"]),
    ("comment.ink", &["P"]),
    ("comment.polygon", &["Shift+P"]),
    ("comment.polyline", &["Shift+N"]),
    ("comment.square", &["R"]),
    ("comment.stamp", &["S"]),
    ("comment.freetext", &["T"]),
    ("comment.underline", &["U"]),
    ("comment.squiggly", &["Shift+U"]),
    ("comment.strikeout", &["D"]),
    ("comment.flatten", &["Cmd+Shift+M"]),
    ("comment.match_properties", &["Cmd+Shift+C"]),
    ("comment.export", &["Cmd+F2"]),
    ("comment.import", &["Cmd+F3"]),
    ("sign.fill.text", &["W"]),
    ("edit.image", &["I"]),
    ("edit.link", &["Shift+H"]),
    // Measure.
    ("measure.distance", &["Alt+Shift+L", "M"]),
    ("measure.area", &["Alt+Shift+A"]),
    ("measure.perimeter", &["Alt+Shift+P", "Alt+Shift+Q"]),
    // Forms.
    ("form.add.signature", &["X"]),
    ("form.prepare", &["Cmd+Shift+F"]),
    // View.
    ("view.zoom.actual_size", &["Cmd+8"]),
    ("view.zoom.page_level", &["Cmd+9"]),
    ("view.zoom.fit_width", &["Cmd+0"]),
    ("view.zoom.in", &["Cmd++", "+"]),
    ("view.zoom.out", &["Cmd+-", "-"]),
    ("view.mode.single", &["Cmd+4"]),
    ("view.mode.continuous", &["Cmd+5"]),
    ("view.mode.side_by_side", &["Cmd+6"]),
    ("view.mode.continuous_side_by_side", &["Cmd+7"]),
    ("view.previous_view", &["Alt+Left"]),
    ("view.next_view", &["Alt+Right"]),
    ("view.split.vertical", &["Cmd+2"]),
    ("view.split.horizontal", &["Cmd+H"]),
    ("view.split.none", &["Cmd+Shift+2"]),
    ("view.split.turn", &["Cmd+I"]),
    ("view.split.switch", &["Cmd+1"]),
    ("view.read_mode", &[]),
    // Revu's presentation: the page alone on the screen.
    ("view.full_screen", &["Cmd+Enter"]),
    // File and edit.
    ("create.blank", &["Cmd+N"]),
    ("file.close", &["Cmd+W", "Cmd+F4"]),
    ("optimize.reduce", &["Cmd+Shift+P"]),
    ("protect.properties", &["Cmd+L"]),
    ("edit.redo", &["Cmd+Y", "Cmd+Shift+Z"]),
    ("app.preferences", &["Cmd+K", "Cmd+,"]),
    // Revu has no such command; Ctrl+K is its Preferences.
    ("view.palette", &["Cmd+Shift+K"]),
    ("edit.advanced_search", &["Alt+1"]),
    ("help.shortcuts", &["F1"]),
    // Document.
    ("redact.mark", &["Shift+R", "Shift+K"]),
    ("redact.apply", &["Shift+A"]),
    ("page.crop", &["Alt+Shift+O"]),
    ("page.delete", &["Cmd+Shift+D"]),
    ("page.extract", &["Cmd+Shift+X"]),
    ("page.insert_blank", &["Cmd+Shift+N"]),
    ("page.insert", &["Cmd+Shift+I"]),
    ("page.replace", &["Cmd+Shift+Y"]),
    ("page.rotate", &["Alt+Shift++"]),
    ("page.rotate_ccw", &["Alt+Shift+-"]),
    ("page.rotate_dialog", &["Cmd+Shift+R"]),
    ("ocr.recognize", &["Cmd+Shift+O"]),
    ("view.focus_page_input", &[]),
    // Panels.
    ("view.panel.bookmarks", &["Alt+B"]),
    ("view.panel.pages", &["Alt+T"]),
    ("view.panel.comments", &["Alt+L"]),
    ("view.panel.layers", &["Alt+Y"]),
    ("view.panel.fields", &["Alt+Q"]),
    ("view.panel.properties", &["Alt+P"]),
    ("view.panel.signatures", &["Alt+4"]),
    ("tools.js_console", &["Alt+J", "Cmd+J"]),
    ("view.tools_pane", &["Alt+X"]),
    ("view.side_panel", &["Shift+F4", "F4"]),
];

/// The chords of `id` here, or `None` when it keeps its own.
pub(crate) fn chords(id: &str) -> Option<Vec<Chord>> {
    let (_, keys) = KEYS.iter().find(|(listed, _)| *listed == id)?;
    Some(keys.iter().filter_map(|key| Chord::parse(key).ok()).collect())
}

/// The bindings the commands of the framework's own sets keep beside these keys: what a set gives a command listed
/// here is ours, and another command gives up the keys listed (the blend modes' Alt+Shift+A, say, which would take
/// Measure area's though PdfCraft shows no blend modes).
fn framework_keys() -> Vec<(CommandDef, Vec<Binding>)> {
    let ours: Vec<Chord> = KEYS.iter().filter_map(|(id, _)| chords(id)).flatten().map(|chord| chord.effective(Platform::Windows)).collect();
    let defs = sets().into_iter().filter_map(|set| (set.defs)().ok()).flatten().filter(|def| def.scope.is_app());
    defs.filter_map(|def| {
        let keys: Vec<Binding> = match chords(&def.command.id) {
            Some(chords) => chords.into_iter().map(Binding::new).collect(),
            None => def.defaults.iter().filter(|b| !ours.contains(&b.trigger.chord.effective(Platform::Windows))).cloned().collect(),
        };
        (keys != def.defaults).then_some((def, keys))
    })
    .collect()
}

/// `catalog` with the framework's commands off these keys.
pub(crate) fn clear(catalog: AppCatalog) -> AppCatalog {
    framework_keys().into_iter().fold(catalog, |catalog, (def, keys)| catalog.replace_defaults(def.command.id, keys))
}

/// The chord a menu shows for `id`, whose own is `own`.
pub(crate) fn shown(id: &str, own: Option<Shortcut>, windows: bool) -> Option<Chord> {
    match chords(id).filter(|_| windows) {
        Some(chords) => chords.into_iter().next(),
        None => own.and_then(crate::menus::chord),
    }
}

/// `chord` in the interface language, as [`super::shortcut_text`] writes the registry's.
pub(crate) fn text(chord: Chord) -> String {
    let mut parts = Vec::new();
    for (held, name) in [(chord.mods.cmd || chord.mods.ctrl, "Ctrl"), (chord.mods.alt, "Alt"), (chord.mods.shift, "Shift")] {
        if held {
            parts.push(crate::i18n::key_name(name).to_string());
        }
    }
    // The key alone, by the name menus write it with off macOS.
    parts.push(crate::i18n::key_name(&Chord::plain(chord.key).display(Platform::Windows)).to_string());
    parts.join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every key is read, belongs to a command there is, and runs one command only.
    #[test]
    fn each_key_runs_one_command() {
        let catalog = crate::commands::catalog::catalog(false, true).unwrap();
        for (id, keys) in KEYS {
            assert_eq!(chords(id).unwrap().len(), keys.len(), "{id}: {keys:?}");
            assert!(catalog.defs().iter().any(|def| def.command.id == *id), "{id} is a command");
        }
        let mut seen = std::collections::HashMap::new();
        for def in catalog.defs() {
            for binding in &def.defaults {
                let key = format!("{:?}", binding.trigger);
                if let Some(other) = seen.insert(key.clone(), def.command.id.clone()) {
                    panic!("{key} runs {other} and {}", def.command.id);
                }
            }
        }
    }

    /// No command of the framework's sets is left on one of these keys.
    #[test]
    fn the_framework_leaves_the_keys() {
        let cleared = framework_keys();
        assert!(cleared.iter().any(|(def, _)| def.command.id == "blendMode.linear_burn"), "Alt+Shift+A was one of its keys");
        let ours: Vec<Chord> = KEYS.iter().filter_map(|(id, _)| chords(id)).flatten().map(|chord| chord.effective(Platform::Windows)).collect();
        for (def, keys) in cleared.iter().filter(|(def, _)| chords(&def.command.id).is_none()) {
            assert!(keys.iter().all(|b| !ours.contains(&b.trigger.chord.effective(Platform::Windows))), "{}: {keys:?}", def.command.id);
        }
        eprintln!("moved off: {:?}", cleared.iter().map(|(def, _)| def.command.id.as_str()).collect::<Vec<_>>());
    }

    /// The other platforms keep PdfCraft's own keys.
    #[test]
    fn only_windows_has_them() {
        let own = Some(Shortcut::cmd("K"));
        assert_eq!(text(shown("view.palette", own, true).unwrap()), "Ctrl+Shift+K");
        assert_eq!(text(shown("view.palette", own, false).unwrap()), "Ctrl+K");
        assert_eq!(shown("view.read_mode", own, true), None);
    }
}
