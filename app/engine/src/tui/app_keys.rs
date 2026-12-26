//! The App host's screen-key map (`src/tui/App.tsx` and the screens), R8b.
//!
//! `keypress::decode_input` hands the host Ink's `(input, key)` pair — one
//! call of a `useInput` handler. Each screen's Rust port takes a small key
//! CLASS enum instead (its `useInput` branches reduced to the fields it
//! reads), so this module is the one place that turns a decoded keypress into
//! that class, screen by screen, in the same order `useInput` tests its
//! rules.
//!
//! The router's global handler takes [`InputKey`] (`app.rs`), built the same
//! way. Pure: no terminal, no fs.

use super::app::InputKey;
use super::ask::AskKey;
use super::brain_test::BrainTestKey;
use super::choose::ChooseKey;
use super::configure::ConfigureKey;
use super::confirm::ConfirmKey;
use super::create_persona::CreatePersonaKey;
use super::dashboard::DashboardKey;
use super::doctor::DoctorKey;
use super::file_editor::FileEditorKey;
use super::keypress::DecodedInput;
use super::keys::KeysKey;
use super::mcp::McpKey;
use super::multi_choose::MultiChooseKey;
use super::new_persona::NewPersonaKey;
use super::search_list::SearchListKey;
use super::system::SystemKey;
use super::wizard::WizardKey;

/// The router's global `useInput` pair (`InputKey` in `app.rs`) from one
/// decoded keypress: `char` is Ink's `input`, plus the two `key` flags the
/// global handler reads (`key.ctrl` and `key.escape`).
pub fn global_input(decoded: &DecodedInput) -> InputKey<'_> {
    InputKey {
        ch: decoded.input.as_str(),
        ctrl: decoded.key.ctrl,
        escape: decoded.key.escape,
    }
}

/// A one-character input as a `char`, or `None` for an empty pause, a
/// multi-character paste, or a key that carried no character.
fn single_char(input: &str) -> Option<char> {
    let mut chars = input.chars();
    let first = chars.next()?;
    if chars.next().is_some() {
        None
    } else {
        Some(first)
    }
}

/// A single PRINTABLE character — what a screen's literal `char === "x"`
/// comparison can match. A named key that carries its control byte as input
/// (return passes `"\r"`) and a paste chunk are both `None`.
fn single_printable(input: &str) -> Option<char> {
    let ch = single_char(input)?;
    (ch >= ' ').then_some(ch)
}

/// `Dashboard.tsx`'s `useInput`: `esc` → Back; ↑/↓ move; `↵` → Chat; then the
/// literal `char` shortcuts (`c`, `n`, `S`, `d`, `x`) — the whole `char`
/// argument is compared, so a pasted chunk never matches.
pub fn dashboard(decoded: &DecodedInput) -> DashboardKey {
    let key = &decoded.key;
    if key.escape {
        return DashboardKey::Escape;
    }
    if key.up_arrow {
        return DashboardKey::UpArrow;
    }
    if key.down_arrow {
        return DashboardKey::DownArrow;
    }
    if key.return_ {
        return DashboardKey::Return;
    }
    if !decoded.input.is_empty() {
        return DashboardKey::Char(decoded.input.clone());
    }
    DashboardKey::Other
}

/// `PersonaDetail.tsx`'s `useInput`: `esc` or ← → Back; ↑/↓ walk `ROWS`;
/// `↵` presses the cursor row.
pub fn configure(decoded: &DecodedInput) -> ConfigureKey {
    let key = &decoded.key;
    if key.escape {
        return ConfigureKey::Escape;
    }
    if key.left_arrow {
        return ConfigureKey::LeftArrow;
    }
    if key.up_arrow {
        return ConfigureKey::UpArrow;
    }
    if key.down_arrow {
        return ConfigureKey::DownArrow;
    }
    if key.return_ {
        return ConfigureKey::Return;
    }
    ConfigureKey::Other
}

/// `Doctor.tsx`'s `useInput`: `esc`/← → Back; `a` → Rerun; ↓/↑ scroll the
/// report. The `char === "a"` test sits between the back keys and the arrows,
/// exactly as in the TS handler.
pub fn doctor(decoded: &DecodedInput) -> DoctorKey {
    let key = &decoded.key;
    if key.escape {
        return DoctorKey::Escape;
    }
    if key.left_arrow {
        return DoctorKey::LeftArrow;
    }
    if decoded.input == "a" {
        return DoctorKey::Char(decoded.input.clone());
    }
    if key.down_arrow {
        return DoctorKey::DownArrow;
    }
    if key.up_arrow {
        return DoctorKey::UpArrow;
    }
    if !decoded.input.is_empty() {
        return DoctorKey::Char(decoded.input.clone());
    }
    DoctorKey::Other
}

/// `Keys.tsx`'s `useInput`: `esc`/← → Back; ↑/↓ walk the rows; `↵` → Set;
/// `x` → Unset.
pub fn keys(decoded: &DecodedInput) -> KeysKey {
    let key = &decoded.key;
    if key.escape {
        return KeysKey::Escape;
    }
    if key.left_arrow {
        return KeysKey::LeftArrow;
    }
    if key.up_arrow {
        return KeysKey::UpArrow;
    }
    if key.down_arrow {
        return KeysKey::DownArrow;
    }
    if key.return_ {
        return KeysKey::Return;
    }
    if !decoded.input.is_empty() {
        return KeysKey::Char(decoded.input.clone());
    }
    KeysKey::Other
}

/// `Mcp.tsx`'s `useInput`: `esc`/← → Back; ↑/↓ move; then the single-char
/// shortcuts `t` (test), `a` (test all) and `d` (delete). The TS compares the
/// whole `char` string, so a paste chunk is never a shortcut: anything that is
/// not exactly one character is [`McpKey::Other`].
pub fn mcp(decoded: &DecodedInput) -> McpKey {
    let key = &decoded.key;
    if key.escape {
        return McpKey::Escape;
    }
    if key.left_arrow {
        return McpKey::LeftArrow;
    }
    if key.up_arrow {
        return McpKey::UpArrow;
    }
    if key.down_arrow {
        return McpKey::DownArrow;
    }
    match single_printable(&decoded.input) {
        Some(ch) => McpKey::Char(ch),
        None => McpKey::Other,
    }
}

/// `NewPersona.tsx`'s `useInput`: `esc` → Back; ↑/↓ move; `↵` → the cursor
/// route.
pub fn new_persona(decoded: &DecodedInput) -> NewPersonaKey {
    let key = &decoded.key;
    if key.escape {
        return NewPersonaKey::Escape;
    }
    if key.up_arrow {
        return NewPersonaKey::UpArrow;
    }
    if key.down_arrow {
        return NewPersonaKey::DownArrow;
    }
    if key.return_ {
        return NewPersonaKey::Return;
    }
    NewPersonaKey::Other
}

/// `FileEditor.tsx`'s `useInput`, in the order it checks: `esc`; `ctrl+s`;
/// the eight cursor moves (`editorApplyKeys`: ← → ↑ ↓ Home End PgUp PgDn);
/// `↵`; backspace; delete; tab; and finally any plain input chunk (no ctrl,
/// no meta) as typed text.
pub fn file_editor(decoded: &DecodedInput) -> FileEditorKey {
    let key = &decoded.key;
    if key.escape {
        return FileEditorKey::Escape;
    }
    if key.ctrl && decoded.input == "s" {
        return FileEditorKey::CtrlS;
    }
    // `editorApplyKeys(key)` in `editorBuffer.ts`: that order, first match.
    if key.left_arrow {
        return FileEditorKey::LeftArrow;
    }
    if key.right_arrow {
        return FileEditorKey::RightArrow;
    }
    if key.up_arrow {
        return FileEditorKey::UpArrow;
    }
    if key.down_arrow {
        return FileEditorKey::DownArrow;
    }
    if key.home {
        return FileEditorKey::Home;
    }
    if key.end {
        return FileEditorKey::End;
    }
    if key.page_up {
        return FileEditorKey::PageUp;
    }
    if key.page_down {
        return FileEditorKey::PageDown;
    }
    if key.return_ {
        return FileEditorKey::Return;
    }
    if key.backspace {
        return FileEditorKey::Backspace;
    }
    if key.delete {
        return FileEditorKey::Delete;
    }
    if key.tab {
        return FileEditorKey::Tab;
    }
    if !decoded.input.is_empty() && !key.ctrl && !key.meta {
        return FileEditorKey::Char(decoded.input.clone());
    }
    FileEditorKey::Other
}

/// The Wizard's steps (`Wizard.tsx`: Choose on start and tone, Ask on
/// name/identity/owner, MultiChoose on skills), reduced to the key class the
/// step screens share: `ctrl+q` (the no-back quit), `esc`, `↵`, backspace,
/// delete, ↑/↓, space, and a plain chunk as text.
pub fn wizard(decoded: &DecodedInput) -> WizardKey {
    let key = &decoded.key;
    if key.ctrl && decoded.input == "q" {
        return WizardKey::CtrlQ;
    }
    if key.escape {
        return WizardKey::Escape;
    }
    if key.return_ {
        return WizardKey::Return;
    }
    if key.backspace {
        return WizardKey::Backspace;
    }
    if key.delete {
        return WizardKey::Delete;
    }
    if key.up_arrow {
        return WizardKey::UpArrow;
    }
    if key.down_arrow {
        return WizardKey::DownArrow;
    }
    if decoded.input == " " {
        return WizardKey::Space;
    }
    if !decoded.input.is_empty() && !key.ctrl && !key.meta {
        return WizardKey::Char(decoded.input.clone());
    }
    WizardKey::Other
}

/// `Confirm.tsx`'s `useInput`: `esc` answers no; ↑/← pick Yes, ↓/→ pick No;
/// delete pops a typed name; `↵` answers the cursor row; a single printable
/// character is the typed name — or, with no name gate, `y`/`n`.
///
/// The TS guards the typed-name branch with `!key.ctrl && !key.meta`; that
/// guard is kept here for every character (the no-gate `y`/`n` shortcut does
/// not re-check modifiers, but a modified `y` is not a confirmation anyone
/// meant to give).
pub fn confirm(decoded: &DecodedInput) -> ConfirmKey {
    let key = &decoded.key;
    if key.escape {
        return ConfirmKey::Escape;
    }
    if key.up_arrow {
        return ConfirmKey::UpArrow;
    }
    if key.left_arrow {
        return ConfirmKey::LeftArrow;
    }
    if key.down_arrow {
        return ConfirmKey::DownArrow;
    }
    if key.right_arrow {
        return ConfirmKey::RightArrow;
    }
    if key.delete || decoded.input == "\u{8}" || decoded.input == "\u{7f}" {
        return ConfirmKey::Delete;
    }
    if key.return_ {
        return ConfirmKey::Return;
    }
    if !key.ctrl && !key.meta {
        if let Some(ch) = single_printable(&decoded.input) {
            return ConfirmKey::Char(ch);
        }
    }
    ConfirmKey::Other
}

/// `Ask.tsx`'s `useStableInput`: `ctrl+q` (only the no-back steps act on it);
/// `esc` cancels; `↵` submits; backspace/delete pop a character; a plain
/// chunk (no ctrl, no meta) is typed into the box.
pub fn ask(decoded: &DecodedInput) -> AskKey {
    let key = &decoded.key;
    if key.ctrl && decoded.input == "q" {
        return AskKey::CtrlQ;
    }
    if key.escape {
        return AskKey::Escape;
    }
    if key.return_ {
        return AskKey::Return;
    }
    if key.backspace {
        return AskKey::Backspace;
    }
    if key.delete {
        return AskKey::Delete;
    }
    if !decoded.input.is_empty() && !key.ctrl && !key.meta {
        return AskKey::Char(decoded.input.clone());
    }
    AskKey::Other
}

/// `Choose.tsx`'s `useStableInput`: `ctrl+q`; `esc`; ↑/↓; `↵`.
pub fn choose(decoded: &DecodedInput) -> ChooseKey {
    let key = &decoded.key;
    if key.ctrl && decoded.input == "q" {
        return ChooseKey::CtrlQ;
    }
    if key.escape {
        return ChooseKey::Escape;
    }
    if key.up_arrow {
        return ChooseKey::UpArrow;
    }
    if key.down_arrow {
        return ChooseKey::DownArrow;
    }
    if key.return_ {
        return ChooseKey::Return;
    }
    ChooseKey::Other
}

/// `MultiChoose.tsx`'s `useStableInput`: `esc`; ↑/↓; `↵`; space toggles the
/// row under the cursor (`char === " "` in the TS).
pub fn multi_choose(decoded: &DecodedInput) -> MultiChooseKey {
    let key = &decoded.key;
    if key.escape {
        return MultiChooseKey::Escape;
    }
    if key.up_arrow {
        return MultiChooseKey::UpArrow;
    }
    if key.down_arrow {
        return MultiChooseKey::DownArrow;
    }
    if key.return_ {
        return MultiChooseKey::Return;
    }
    if decoded.input == " " {
        return MultiChooseKey::Space;
    }
    MultiChooseKey::Other
}

/// `SearchList.tsx`'s `useInput`: `esc`; ↑/↓; backspace/delete; `↵`; then a
/// plain chunk (no ctrl, no meta — a letter or a pasted model id) is search
/// text. Newlines in the chunk are normalised by `apply_key`.
pub fn search_list(decoded: &DecodedInput) -> SearchListKey {
    let key = &decoded.key;
    if key.escape {
        return SearchListKey::Escape;
    }
    if key.up_arrow {
        return SearchListKey::UpArrow;
    }
    if key.down_arrow {
        return SearchListKey::DownArrow;
    }
    if key.backspace {
        return SearchListKey::Backspace;
    }
    if key.delete {
        return SearchListKey::Delete;
    }
    if key.return_ {
        return SearchListKey::Return;
    }
    if !decoded.input.is_empty() && !key.ctrl && !key.meta {
        return SearchListKey::Char(decoded.input.clone());
    }
    SearchListKey::Other
}

/// `BrainTest.tsx`'s `useInput`: `esc`; ↑/← pick option 0; ↓/→ pick option 1;
/// `↵` answers the cursor option; `y`/`Y` and `n`/`N` answer outright. Those
/// are one-character comparisons in the TS, so a paste chunk is no answer.
pub fn brain_test(decoded: &DecodedInput) -> BrainTestKey {
    let key = &decoded.key;
    if key.escape {
        return BrainTestKey::Escape;
    }
    if key.up_arrow {
        return BrainTestKey::UpArrow;
    }
    if key.left_arrow {
        return BrainTestKey::LeftArrow;
    }
    if key.down_arrow {
        return BrainTestKey::DownArrow;
    }
    if key.right_arrow {
        return BrainTestKey::RightArrow;
    }
    if key.return_ {
        return BrainTestKey::Return;
    }
    match single_printable(&decoded.input) {
        Some(ch) => BrainTestKey::Char(ch),
        None => BrainTestKey::Other,
    }
}

/// `CreatePersona.tsx`'s `useStableInput`: the same key class the wizard's
/// steps share (`wizard()`): `ctrl+q`, `esc`, `↵`, backspace, delete, ↑/↓,
/// space, and a plain chunk as text.
pub fn create_persona(decoded: &DecodedInput) -> CreatePersonaKey {
    let key = &decoded.key;
    if key.ctrl && decoded.input == "q" {
        return CreatePersonaKey::CtrlQ;
    }
    if key.escape {
        return CreatePersonaKey::Escape;
    }
    if key.return_ {
        return CreatePersonaKey::Return;
    }
    if key.backspace {
        return CreatePersonaKey::Backspace;
    }
    if key.delete {
        return CreatePersonaKey::Delete;
    }
    if key.up_arrow {
        return CreatePersonaKey::UpArrow;
    }
    if key.down_arrow {
        return CreatePersonaKey::DownArrow;
    }
    if decoded.input == " " {
        return CreatePersonaKey::Space;
    }
    if !decoded.input.is_empty() && !key.ctrl && !key.meta {
        return CreatePersonaKey::Char(decoded.input.clone());
    }
    CreatePersonaKey::Other
}

/// `System.tsx`'s `useInput`: `esc`, `tab`, the log-scroll keys (↑ ↓ PgUp
/// PgDn Home End), backspace / delete, `↵`, and finally a printable chunk
/// carrying Ink's `ctrl`/`meta` flags (the screen ignores them for text
/// entry, but the toggle keys `o` / `l` compare the whole chunk either way).
pub fn system(decoded: &DecodedInput) -> SystemKey {
    let key = &decoded.key;
    if key.escape {
        return SystemKey::Escape;
    }
    if key.tab {
        return SystemKey::Tab;
    }
    if key.up_arrow {
        return SystemKey::UpArrow;
    }
    if key.down_arrow {
        return SystemKey::DownArrow;
    }
    if key.page_up {
        return SystemKey::PageUp;
    }
    if key.page_down {
        return SystemKey::PageDown;
    }
    if key.home {
        return SystemKey::Home;
    }
    if key.end {
        return SystemKey::End;
    }
    if key.backspace {
        return SystemKey::Backspace;
    }
    if key.delete {
        return SystemKey::Delete;
    }
    if key.return_ {
        return SystemKey::Return;
    }
    if !decoded.input.is_empty() {
        return SystemKey::Char {
            ch: decoded.input.clone(),
            ctrl: key.ctrl,
            meta: key.meta,
        };
    }
    SystemKey::Other
}

#[cfg(test)]
mod tests {
    use super::super::keypress::decode_input;
    use super::*;

    /// One decoded keypress from its raw stdin bytes (`decode_input` is the
    /// useInput half of the Ink decoder).
    fn d(data: &str) -> DecodedInput {
        decode_input(data, false).expect("not swallowed")
    }

    #[test]
    fn global_input_mirrors_ink_char_and_key_flags() {
        let q = d("\u{11}"); // ctrl+q
        let global = global_input(&q);
        assert_eq!(global.ch, "q");
        assert!(global.ctrl);
        assert!(!global.escape);

        let esc = d("\u{1b}");
        assert!(global_input(&esc).escape);
        assert_eq!(global_input(&esc).ch, "");

        let c = d("\u{3}");
        assert_eq!(global_input(&c).ch, "c");
        assert!(global_input(&c).ctrl);
    }

    #[test]
    fn dashboard_arrows_escape_return_and_literal_char() {
        assert_eq!(dashboard(&d("\u{1b}")), DashboardKey::Escape);
        assert_eq!(dashboard(&d("\u{1b}[A")), DashboardKey::UpArrow);
        assert_eq!(dashboard(&d("\u{1b}[B")), DashboardKey::DownArrow);
        assert_eq!(dashboard(&d("\r")), DashboardKey::Return);
        for (raw, ch) in [("c", "c"), ("n", "n"), ("S", "S"), ("d", "d"), ("x", "x")] {
            assert_eq!(dashboard(&d(raw)), DashboardKey::Char(ch.to_string()));
        }
        // A pasted chunk is handed over whole (no shortcut matches two letters).
        assert_eq!(dashboard(&d("cx")), DashboardKey::Char("cx".to_string()));
        // Left arrow is a field the Dashboard handler never reads.
        assert_eq!(dashboard(&d("\u{1b}[D")), DashboardKey::Other);
    }

    #[test]
    fn configure_maps_back_keys_arrows_and_return() {
        assert_eq!(configure(&d("\u{1b}")), ConfigureKey::Escape);
        assert_eq!(configure(&d("\u{1b}[D")), ConfigureKey::LeftArrow);
        assert_eq!(configure(&d("\u{1b}[A")), ConfigureKey::UpArrow);
        assert_eq!(configure(&d("\u{1b}[B")), ConfigureKey::DownArrow);
        assert_eq!(configure(&d("\r")), ConfigureKey::Return);
        // PersonaDetail ignores characters entirely.
        assert_eq!(configure(&d("c")), ConfigureKey::Other);
    }

    #[test]
    fn doctor_checks_a_before_the_arrows() {
        assert_eq!(doctor(&d("\u{1b}")), DoctorKey::Escape);
        assert_eq!(doctor(&d("\u{1b}[D")), DoctorKey::LeftArrow);
        assert_eq!(doctor(&d("a")), DoctorKey::Char("a".to_string()));
        assert_eq!(doctor(&d("\u{1b}[B")), DoctorKey::DownArrow);
        assert_eq!(doctor(&d("\u{1b}[A")), DoctorKey::UpArrow);
        assert_eq!(doctor(&d("z")), DoctorKey::Char("z".to_string()));
    }

    #[test]
    fn keys_maps_x_and_return() {
        assert_eq!(keys(&d("\u{1b}")), KeysKey::Escape);
        assert_eq!(keys(&d("\u{1b}[D")), KeysKey::LeftArrow);
        assert_eq!(keys(&d("\u{1b}[A")), KeysKey::UpArrow);
        assert_eq!(keys(&d("\u{1b}[B")), KeysKey::DownArrow);
        assert_eq!(keys(&d("\r")), KeysKey::Return);
        assert_eq!(keys(&d("x")), KeysKey::Char("x".to_string()));
    }

    #[test]
    fn mcp_single_char_shortcuts_only() {
        assert_eq!(mcp(&d("\u{1b}")), McpKey::Escape);
        assert_eq!(mcp(&d("\u{1b}[D")), McpKey::LeftArrow);
        assert_eq!(mcp(&d("\u{1b}[A")), McpKey::UpArrow);
        assert_eq!(mcp(&d("\u{1b}[B")), McpKey::DownArrow);
        assert_eq!(mcp(&d("t")), McpKey::Char('t'));
        assert_eq!(mcp(&d("a")), McpKey::Char('a'));
        assert_eq!(mcp(&d("d")), McpKey::Char('d'));
        // A pasted chunk matches no shortcut: the TS compares the whole char.
        assert_eq!(mcp(&d("td")), McpKey::Other);
        assert_eq!(mcp(&d("\r")), McpKey::Other);
    }

    #[test]
    fn new_persona_maps_menu_keys() {
        assert_eq!(new_persona(&d("\u{1b}")), NewPersonaKey::Escape);
        assert_eq!(new_persona(&d("\u{1b}[A")), NewPersonaKey::UpArrow);
        assert_eq!(new_persona(&d("\u{1b}[B")), NewPersonaKey::DownArrow);
        assert_eq!(new_persona(&d("\r")), NewPersonaKey::Return);
        assert_eq!(new_persona(&d("n")), NewPersonaKey::Other);
    }

    #[test]
    fn file_editor_keys_follow_the_ts_order() {
        assert_eq!(file_editor(&d("\u{1b}")), FileEditorKey::Escape);
        assert_eq!(file_editor(&d("\u{13}")), FileEditorKey::CtrlS);
        assert_eq!(file_editor(&d("\u{1b}[D")), FileEditorKey::LeftArrow);
        assert_eq!(file_editor(&d("\u{1b}[C")), FileEditorKey::RightArrow);
        assert_eq!(file_editor(&d("\u{1b}[A")), FileEditorKey::UpArrow);
        assert_eq!(file_editor(&d("\u{1b}[B")), FileEditorKey::DownArrow);
        assert_eq!(file_editor(&d("\u{1b}[H")), FileEditorKey::Home);
        assert_eq!(file_editor(&d("\u{1b}[F")), FileEditorKey::End);
        assert_eq!(file_editor(&d("\u{1b}[5~")), FileEditorKey::PageUp);
        assert_eq!(file_editor(&d("\u{1b}[6~")), FileEditorKey::PageDown);
        assert_eq!(file_editor(&d("\r")), FileEditorKey::Return);
        assert_eq!(file_editor(&d("\u{8}")), FileEditorKey::Backspace);
        assert_eq!(file_editor(&d("\u{7f}")), FileEditorKey::Delete);
        assert_eq!(file_editor(&d("\t")), FileEditorKey::Tab);
        assert_eq!(file_editor(&d("ab")), FileEditorKey::Char("ab".to_string()));
    }

    #[test]
    fn file_editor_ignores_modified_characters() {
        // ctrl+a is not typed text (`!key.ctrl` in the TS).
        assert_eq!(file_editor(&d("\u{1}")), FileEditorKey::Other);
        // meta+a is not typed text either.
        assert_eq!(file_editor(&d("\u{1b}a")), FileEditorKey::Other);
    }

    #[test]
    fn wizard_maps_the_shared_step_keys() {
        assert_eq!(wizard(&d("\u{11}")), WizardKey::CtrlQ);
        assert_eq!(wizard(&d("\u{1b}")), WizardKey::Escape);
        assert_eq!(wizard(&d("\r")), WizardKey::Return);
        assert_eq!(wizard(&d("\u{8}")), WizardKey::Backspace);
        assert_eq!(wizard(&d("\u{7f}")), WizardKey::Delete);
        assert_eq!(wizard(&d("\u{1b}[A")), WizardKey::UpArrow);
        assert_eq!(wizard(&d("\u{1b}[B")), WizardKey::DownArrow);
        assert_eq!(wizard(&d(" ")), WizardKey::Space);
        assert_eq!(wizard(&d("name")), WizardKey::Char("name".to_string()));
    }

    #[test]
    fn create_persona_maps_the_shared_step_keys() {
        assert_eq!(create_persona(&d("\u{11}")), CreatePersonaKey::CtrlQ);
        assert_eq!(create_persona(&d("\u{1b}")), CreatePersonaKey::Escape);
        assert_eq!(create_persona(&d("\r")), CreatePersonaKey::Return);
        assert_eq!(create_persona(&d("\u{8}")), CreatePersonaKey::Backspace);
        assert_eq!(create_persona(&d("\u{7f}")), CreatePersonaKey::Delete);
        assert_eq!(create_persona(&d("\u{1b}[A")), CreatePersonaKey::UpArrow);
        assert_eq!(create_persona(&d("\u{1b}[B")), CreatePersonaKey::DownArrow);
        assert_eq!(create_persona(&d(" ")), CreatePersonaKey::Space);
        assert_eq!(
            create_persona(&d("identity")),
            CreatePersonaKey::Char("identity".to_string())
        );
        // ctrl+letter is a modifier, never typed text.
        assert_eq!(create_persona(&d("\u{1}")), CreatePersonaKey::Other);
    }

    #[test]
    fn system_maps_the_log_keys_and_keeps_ctrl_and_meta_on_characters() {
        assert_eq!(system(&d("\u{1b}")), SystemKey::Escape);
        assert_eq!(system(&d("\t")), SystemKey::Tab);
        assert_eq!(system(&d("\u{1b}[A")), SystemKey::UpArrow);
        assert_eq!(system(&d("\u{1b}[B")), SystemKey::DownArrow);
        assert_eq!(system(&d("\u{1b}[5~")), SystemKey::PageUp);
        assert_eq!(system(&d("\u{1b}[6~")), SystemKey::PageDown);
        assert_eq!(system(&d("\u{1b}[H")), SystemKey::Home);
        assert_eq!(system(&d("\u{1b}[F")), SystemKey::End);
        assert_eq!(system(&d("\u{8}")), SystemKey::Backspace);
        assert_eq!(system(&d("\u{7f}")), SystemKey::Delete);
        assert_eq!(system(&d("\r")), SystemKey::Return);
        assert_eq!(
            system(&d("v")),
            SystemKey::Char {
                ch: "v".to_string(),
                ctrl: false,
                meta: false
            }
        );
        // ctrl+l reaches the screen with the flag set (the screen decides).
        assert_eq!(
            system(&d("\u{c}")),
            SystemKey::Char {
                ch: "l".to_string(),
                ctrl: true,
                meta: false
            }
        );
        // A paste chunk stays whole.
        assert_eq!(
            system(&d("logs")),
            SystemKey::Char {
                ch: "logs".to_string(),
                ctrl: false,
                meta: false
            }
        );
        assert_eq!(system(&d("\u{1b}[15~")), SystemKey::Other);
    }

    #[test]
    fn ask_choose_and_multi_choose_maps() {
        assert_eq!(ask(&d("\u{11}")), AskKey::CtrlQ);
        assert_eq!(ask(&d("\u{1b}")), AskKey::Escape);
        assert_eq!(ask(&d("\r")), AskKey::Return);
        assert_eq!(ask(&d("\u{8}")), AskKey::Backspace);
        assert_eq!(ask(&d("\u{7f}")), AskKey::Delete);
        assert_eq!(ask(&d("hi there")), AskKey::Char("hi there".to_string()));
        // ctrl+letter is a modifier, never typed text.
        assert_eq!(ask(&d("\u{1}")), AskKey::Other);

        assert_eq!(choose(&d("\u{11}")), ChooseKey::CtrlQ);
        assert_eq!(choose(&d("\u{1b}")), ChooseKey::Escape);
        assert_eq!(choose(&d("\u{1b}[A")), ChooseKey::UpArrow);
        assert_eq!(choose(&d("\u{1b}[B")), ChooseKey::DownArrow);
        assert_eq!(choose(&d("\r")), ChooseKey::Return);
        assert_eq!(choose(&d("x")), ChooseKey::Other);

        assert_eq!(multi_choose(&d("\u{1b}")), MultiChooseKey::Escape);
        assert_eq!(multi_choose(&d("\u{1b}[A")), MultiChooseKey::UpArrow);
        assert_eq!(multi_choose(&d("\u{1b}[B")), MultiChooseKey::DownArrow);
        assert_eq!(multi_choose(&d("\r")), MultiChooseKey::Return);
        assert_eq!(multi_choose(&d(" ")), MultiChooseKey::Space);
        assert_eq!(multi_choose(&d("a")), MultiChooseKey::Other);
    }

    #[test]
    fn confirm_maps_the_two_choices_and_the_typed_name() {
        assert_eq!(confirm(&d("\u{1b}")), ConfirmKey::Escape);
        assert_eq!(confirm(&d("\u{1b}[A")), ConfirmKey::UpArrow);
        assert_eq!(confirm(&d("\u{1b}[D")), ConfirmKey::LeftArrow);
        assert_eq!(confirm(&d("\u{1b}[B")), ConfirmKey::DownArrow);
        assert_eq!(confirm(&d("\u{1b}[C")), ConfirmKey::RightArrow);
        assert_eq!(confirm(&d("\u{7f}")), ConfirmKey::Delete);
        assert_eq!(confirm(&d("\r")), ConfirmKey::Return);
        assert_eq!(confirm(&d("y")), ConfirmKey::Char('y'));
        assert_eq!(confirm(&d("n")), ConfirmKey::Char('n'));
        // A paste chunk is not one typed character.
        assert_eq!(confirm(&d("yes")), ConfirmKey::Other);
        // Modified characters are not typed into the name.
        assert_eq!(confirm(&d("\u{1}")), ConfirmKey::Other);
    }

    #[test]
    fn search_list_maps_the_query_box_keys() {
        assert_eq!(search_list(&d("\u{1b}")), SearchListKey::Escape);
        assert_eq!(search_list(&d("\u{1b}[A")), SearchListKey::UpArrow);
        assert_eq!(search_list(&d("\u{1b}[B")), SearchListKey::DownArrow);
        assert_eq!(search_list(&d("\u{8}")), SearchListKey::Backspace);
        assert_eq!(search_list(&d("\u{7f}")), SearchListKey::Delete);
        assert_eq!(search_list(&d("\r")), SearchListKey::Return);
        assert_eq!(
            search_list(&d("claude-sonnet")),
            SearchListKey::Char("claude-sonnet".to_string())
        );
        assert_eq!(search_list(&d("\u{1}")), SearchListKey::Other);
    }

    #[test]
    fn brain_test_maps_y_n_arrows_and_return() {
        assert_eq!(brain_test(&d("\u{1b}")), BrainTestKey::Escape);
        assert_eq!(brain_test(&d("\u{1b}[A")), BrainTestKey::UpArrow);
        assert_eq!(brain_test(&d("\u{1b}[D")), BrainTestKey::LeftArrow);
        assert_eq!(brain_test(&d("\u{1b}[B")), BrainTestKey::DownArrow);
        assert_eq!(brain_test(&d("\u{1b}[C")), BrainTestKey::RightArrow);
        assert_eq!(brain_test(&d("\r")), BrainTestKey::Return);
        assert_eq!(brain_test(&d("y")), BrainTestKey::Char('y'));
        assert_eq!(brain_test(&d("N")), BrainTestKey::Char('N'));
        // `char === "y"` is a one-character comparison: a paste is no answer.
        assert_eq!(brain_test(&d("yes")), BrainTestKey::Other);
    }
}
