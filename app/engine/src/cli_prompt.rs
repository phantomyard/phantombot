//! The line prompter the non-TUI subcommand wizards ask through
//! (`@clack/prompts` in `src/cli/*.ts`, R7).
//!
//! The TypeScript wizards ask with `@clack/prompts` on a terminal: an arrow-key
//! picker, a boxed note, a masked text prompt. The Rust engine has no clack
//! equivalent and its TUI owns the alternate screen, so the native CLI asks
//! the SAME questions as plain lines: same titles, same option labels and
//! hints, same `initial` default (an empty submit accepts it), same
//! description lines. What differs is only presentation — a numbered list
//! instead of an arrow-key picker, a plain `>` prompt instead of a box — and
//! that is recorded as a divergence on the command that uses it.
//!
//! Cancel semantics match clack's Ctrl+C: a closed stdin (`EOF` on any
//! question) aborts the wizard with `None`, which the flows read as "nothing
//! to write".
//!
//! `masked` values (API keys and tokens) are never echoed back in a prompt
//! line or offered as a printed default. On a terminal they are also hidden
//! while they are typed ([`read_masked`]), as clack's `p.password` does.

use std::io::{BufRead, IsTerminal, Write};

/// One option of a picker (`SelectOption` from `@clack/prompts`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptOption {
    pub value: String,
    pub label: String,
    pub hint: Option<String>,
}

/// `q.choose` / `p.select`: a titled list with an optional default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoosePrompt {
    pub title: String,
    pub description: Option<String>,
    pub initial: Option<String>,
    pub options: Vec<PromptOption>,
}

/// `q.value` / `p.text`: one typed answer, optionally masked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValuePrompt {
    pub title: String,
    pub hint: Option<String>,
    pub masked: bool,
    pub initial: Option<String>,
    pub allow_empty: bool,
}

/// `q.confirm` / `p.confirm`: yes/no with an optional default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmPrompt {
    pub title: String,
    pub detail: Option<String>,
    pub initial: Option<bool>,
}

/// What a wizard can ask. Every method returns `None` when the user backed
/// out (a closed stdin here, Ctrl+C in clack): the flow then writes nothing.
pub trait Prompter {
    /// `p.intro` — the wizard's opening line.
    fn intro(&mut self, title: &str);
    /// `p.outro` — the closing summary.
    fn outro(&mut self, message: &str);
    /// `p.note` — a boxed aside; printed as a titled line here.
    fn note(&mut self, title: &str, body: &str);
    /// `p.select` — the value of the chosen option.
    fn choose(&mut self, input: &ChoosePrompt) -> Option<String>;
    /// `p.text` — the typed value (or the accepted default).
    fn value(&mut self, input: &ValuePrompt) -> Option<String>;
    /// `p.confirm` — yes or no.
    fn confirm(&mut self, input: &ConfirmPrompt) -> Option<bool>;
}

/// A `Prompter` over a line reader and a writer: the CLI's stand-in for clack.
pub struct LinePrompter<R: BufRead, W: Write> {
    input: R,
    out: W,
    /// `input` is a terminal, so a masked answer has to be hidden.
    terminal: bool,
}

impl<W: Write> LinePrompter<std::io::StdinLock<'static>, W> {
    /// The prompter a command asks the user through.
    pub fn stdin(out: W) -> Self {
        let stdin = std::io::stdin();
        LinePrompter {
            terminal: stdin.is_terminal(),
            input: stdin.lock(),
            out,
        }
    }
}

impl<R: BufRead, W: Write> LinePrompter<R, W> {
    /// Over any reader that is not a terminal.
    pub fn new(input: R, out: W) -> LinePrompter<R, W> {
        LinePrompter {
            input,
            out,
            terminal: false,
        }
    }

    /// One line without its terminator. `None` = closed stdin (cancel).
    fn read_line(&mut self) -> Option<String> {
        let mut buf = String::new();
        match self.input.read_line(&mut buf) {
            Ok(0) => None,
            Ok(_) => Some(buf.trim_end_matches(['\n', '\r']).to_string()),
            Err(_) => None,
        }
    }

    /// Print a prompt line and read the answer.
    fn ask(&mut self, prompt: &str) -> Option<String> {
        let _ = write!(self.out, "{prompt}");
        let _ = self.out.flush();
        self.read_line()
    }

    /// [`Self::ask`] for a secret: a terminal shows a mask, never the value.
    fn ask_masked(&mut self, prompt: &str) -> Option<String> {
        if !self.terminal {
            return self.ask(prompt);
        }
        // Git Bash on Windows is a terminal without a console mode.
        let Ok(_raw) = crate::tui::terminal_port::enter_raw_mode() else {
            let _ = writeln!(self.out, "│  this terminal shows what you type");
            return self.ask(prompt);
        };
        let _ = write!(self.out, "{prompt}");
        let _ = self.out.flush();
        read_masked(&mut self.input, &mut self.out)
    }
}

/// clack's `S_PASSWORD_MASK`.
const MASK: &str = "▪";

/// One answer typed on a terminal in raw mode, shown as one mask per
/// character. Enter submits, backspace and Ctrl+U edit. Ctrl+C, Esc and a
/// closed input cancel (`None`). A longer escape sequence, such as an arrow
/// key, is ignored.
pub(crate) fn read_masked(input: &mut impl BufRead, out: &mut impl Write) -> Option<String> {
    let mut typed: Vec<u8> = Vec::new();
    let answer = loop {
        // One read is what the terminal had ready, and it sends a key's escape
        // sequence in one piece: an Esc at the end of a read is the Esc key.
        let chunk = match input.fill_buf() {
            Ok(chunk) => chunk.to_vec(),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break None,
        };
        if chunk.is_empty() {
            break None;
        }
        let (used, done) = take_keys(&chunk, &mut typed, out);
        input.consume(used);
        let _ = out.flush();
        match done {
            Some(Key::Submit) => break Some(String::from_utf8_lossy(&typed).into_owned()),
            Some(Key::Cancel) => break None,
            None => {}
        }
    };
    let _ = writeln!(out);
    let _ = out.flush();
    answer
}

enum Key {
    Submit,
    Cancel,
}

/// Apply the keys in `chunk` to `typed`. Returns the bytes used, and the key
/// that ended the question if one did; what follows it stays for the next.
fn take_keys(chunk: &[u8], typed: &mut Vec<u8>, out: &mut impl Write) -> (usize, Option<Key>) {
    let mut at = 0;
    while at < chunk.len() {
        let byte = chunk[at];
        at += 1;
        match byte {
            b'\r' | b'\n' => return (at, Some(Key::Submit)),
            0x03 => return (at, Some(Key::Cancel)),
            // Ctrl+D on an empty line closes the input, as in line mode.
            0x04 if typed.is_empty() => return (at, Some(Key::Cancel)),
            0x1b if at == chunk.len() => return (at, Some(Key::Cancel)),
            0x1b => at += escape_tail(&chunk[at..]),
            0x08 | 0x7f => {
                if pop_char(typed) {
                    let _ = write!(out, "\u{8} \u{8}");
                }
            }
            0x15 => {
                while pop_char(typed) {
                    let _ = write!(out, "\u{8} \u{8}");
                }
            }
            0x00..=0x1f => {}
            _ => {
                typed.push(byte);
                // One mask per character: not for UTF-8 continuation bytes.
                if byte & 0xc0 != 0x80 {
                    let _ = write!(out, "{MASK}");
                }
            }
        }
    }
    (at, None)
}

/// How many bytes after an Esc belong to its sequence.
fn escape_tail(rest: &[u8]) -> usize {
    match rest.first() {
        // CSI: parameters, then one final byte.
        Some(b'[') => rest[1..]
            .iter()
            .position(|b| (0x40..=0x7e).contains(b))
            .map_or(rest.len(), |end| end + 2),
        Some(b'O') => rest.len().min(2),
        _ => 1,
    }
}

/// Drop the last character. `false` when there is none.
fn pop_char(typed: &mut Vec<u8>) -> bool {
    while let Some(byte) = typed.pop() {
        if byte & 0xc0 != 0x80 {
            return true;
        }
    }
    false
}

impl<R: BufRead, W: Write> Prompter for LinePrompter<R, W> {
    fn intro(&mut self, title: &str) {
        let _ = writeln!(self.out, "◇  {title}");
        let _ = self.out.flush();
    }

    fn outro(&mut self, message: &str) {
        let _ = writeln!(self.out, "└  {message}");
        let _ = self.out.flush();
    }

    fn note(&mut self, title: &str, body: &str) {
        for line in Some(title)
            .filter(|t| !t.is_empty())
            .into_iter()
            .chain(body.lines())
        {
            let _ = writeln!(self.out, "│  {line}");
        }
        let _ = self.out.flush();
    }

    fn choose(&mut self, input: &ChoosePrompt) -> Option<String> {
        let _ = writeln!(self.out, "◆  {}", input.title);
        if let Some(description) = input.description.as_deref() {
            if !description.is_empty() {
                for line in description.lines() {
                    let _ = writeln!(self.out, "│  {line}");
                }
            }
        }
        for (i, option) in input.options.iter().enumerate() {
            let mut line = format!("   {}) {}", i + 1, option.label);
            if let Some(hint) = option.hint.as_deref() {
                if !hint.is_empty() {
                    line.push_str(&format!(" ({hint})"));
                }
            }
            if input.initial.as_deref() == Some(option.value.as_str()) {
                line.push_str("  [default]");
            }
            let _ = writeln!(self.out, "{line}");
        }
        loop {
            let answer = self.ask("> ")?;
            let trimmed = answer.trim();
            if trimmed.is_empty() {
                // clack's `p.select` submits the highlighted option on Enter: an
                // empty line takes the documented `initial` default when there
                // is one, and only re-asks when there is nothing to accept. An
                // empty `initial` counts when it is a row's value ("(none)").
                if let Some(initial) = input.initial.as_deref() {
                    if !initial.is_empty() || input.options.iter().any(|o| o.value.is_empty()) {
                        return Some(initial.to_string());
                    }
                }
                let _ = writeln!(self.out, "   enter a number 1-{}", input.options.len());
                continue;
            }
            if let Ok(index) = trimmed.parse::<usize>() {
                if index >= 1 && index <= input.options.len() {
                    return Some(input.options[index - 1].value.clone());
                }
            }
            if let Some(hit) = input.options.iter().find(|o| {
                o.value.eq_ignore_ascii_case(trimmed) || o.label.eq_ignore_ascii_case(trimmed)
            }) {
                return Some(hit.value.clone());
            }
            let _ = writeln!(self.out, "   enter a number 1-{}", input.options.len());
        }
    }

    fn value(&mut self, input: &ValuePrompt) -> Option<String> {
        let _ = writeln!(self.out, "◆  {}", input.title);
        if let Some(hint) = input.hint.as_deref() {
            if !hint.is_empty() {
                let _ = writeln!(self.out, "│  {hint}");
            }
        }
        if !input.masked {
            if let Some(initial) = input.initial.as_deref() {
                if !initial.is_empty() {
                    let _ = writeln!(self.out, "│  default: {initial}");
                }
            }
        }
        loop {
            let answer = if input.masked {
                self.ask_masked("> ")?
            } else {
                self.ask("> ")?
            };
            if answer.is_empty() {
                if let Some(initial) = input.initial.clone() {
                    return Some(initial);
                }
                if input.allow_empty {
                    return Some(String::new());
                }
                let _ = writeln!(self.out, "   a value is required");
                continue;
            }
            return Some(answer);
        }
    }

    fn confirm(&mut self, input: &ConfirmPrompt) -> Option<bool> {
        let _ = writeln!(self.out, "◆  {}", input.title);
        if let Some(detail) = input.detail.as_deref() {
            if !detail.is_empty() {
                for line in detail.lines() {
                    let _ = writeln!(self.out, "│  {line}");
                }
            }
        }
        let suffix = match input.initial {
            Some(true) => "(Y/n)",
            _ => "(y/N)",
        };
        loop {
            let answer = self.ask(&format!("{suffix} "))?;
            let trimmed = answer.trim().to_ascii_lowercase();
            if trimmed.is_empty() {
                return Some(input.initial.unwrap_or(false));
            }
            match trimmed.as_str() {
                "y" | "yes" | "true" => return Some(true),
                "n" | "no" | "false" => return Some(false),
                _ => {
                    let _ = writeln!(self.out, "   answer y or n");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choose_prompt() -> ChoosePrompt {
        ChoosePrompt {
            title: "Which provider?".into(),
            description: Some("Pick the one you have a key for.".into()),
            initial: Some("typesafe".into()),
            options: vec![
                PromptOption {
                    value: "openrouter".into(),
                    label: "OpenRouter".into(),
                    hint: Some("reuses an existing key".into()),
                },
                PromptOption {
                    value: "typesafe".into(),
                    label: "TypeSafe".into(),
                    hint: None,
                },
            ],
        }
    }

    #[test]
    fn a_number_picks_that_row() {
        let mut p = LinePrompter::new(std::io::Cursor::new(b"1\n".to_vec()), Vec::new());
        assert_eq!(p.choose(&choose_prompt()).as_deref(), Some("openrouter"));
        let mut p2 = LinePrompter::new(std::io::Cursor::new(b"2\n".to_vec()), Vec::new());
        assert_eq!(p2.choose(&choose_prompt()).as_deref(), Some("typesafe"));
    }

    #[test]
    fn an_empty_line_takes_the_initial_picker_default() {
        let mut out = Vec::new();
        {
            let mut p = LinePrompter::new(std::io::Cursor::new(b"\n".to_vec()), &mut out);
            assert_eq!(p.choose(&choose_prompt()).as_deref(), Some("typesafe"));
        }
        assert!(!String::from_utf8(out)
            .unwrap()
            .contains("enter a number 1-2"));
    }

    #[test]
    fn an_empty_line_re_asks_a_picker_with_no_default() {
        let mut prompt = choose_prompt();
        prompt.initial = None;
        let mut out = Vec::new();
        {
            let mut p = LinePrompter::new(std::io::Cursor::new(b"\n2\n".to_vec()), &mut out);
            assert_eq!(p.choose(&prompt).as_deref(), Some("typesafe"));
        }
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("enter a number 1-2"));
    }

    #[test]
    fn an_empty_line_takes_a_default_row_whose_value_is_empty() {
        let mut prompt = choose_prompt();
        prompt.initial = Some(String::new());
        prompt.options[0].value = String::new();
        let mut p = LinePrompter::new(std::io::Cursor::new(b"\n".to_vec()), Vec::new());
        assert_eq!(p.choose(&prompt).as_deref(), Some(""));
    }

    #[test]
    fn a_value_or_label_also_answers_and_an_unknown_one_re_asks() {
        let mut p = LinePrompter::new(
            std::io::Cursor::new(b"9\nBogus\nopenrouter\n".to_vec()),
            Vec::new(),
        );
        assert_eq!(p.choose(&choose_prompt()).as_deref(), Some("openrouter"));
        let mut p2 = LinePrompter::new(std::io::Cursor::new(b"TypeSafe\n".to_vec()), Vec::new());
        assert_eq!(p2.choose(&choose_prompt()).as_deref(), Some("typesafe"));
    }

    #[test]
    fn a_closed_stdin_cancels_every_question() {
        let mut p = LinePrompter::new(std::io::Cursor::new(Vec::new()), Vec::new());
        assert_eq!(p.choose(&choose_prompt()), None);
        assert_eq!(
            p.value(&ValuePrompt {
                title: "API key".into(),
                hint: None,
                masked: true,
                initial: None,
                allow_empty: false,
            }),
            None
        );
        assert_eq!(
            p.confirm(&ConfirmPrompt {
                title: "Restart now?".into(),
                detail: None,
                initial: Some(true),
            }),
            None
        );
    }

    #[test]
    fn a_masked_value_never_prints_its_default_and_an_empty_submit_takes_it() {
        let mut out = Vec::new();
        let mut p = LinePrompter::new(std::io::Cursor::new(b"\n".to_vec()), &mut out);
        let answer = p.value(&ValuePrompt {
            title: "OpenRouter key".into(),
            hint: Some("stored in the vault".into()),
            masked: true,
            initial: Some("sk-secret".into()),
            allow_empty: false,
        });
        assert_eq!(answer.as_deref(), Some("sk-secret"));
        let printed = String::from_utf8(out).unwrap();
        assert!(!printed.contains("sk-secret"), "{printed}");
        assert!(printed.contains("stored in the vault"));
    }

    /// What a masked question returns for these reads, and what it printed.
    fn typed(reads: &[&[u8]]) -> (Option<String>, String) {
        struct Reads<'a>(Vec<&'a [u8]>);
        impl std::io::Read for Reads<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.0.is_empty() {
                    return Ok(0);
                }
                let read = self.0.remove(0);
                buf[..read.len()].copy_from_slice(read);
                Ok(read.len())
            }
        }
        let mut out = Vec::new();
        let answer = read_masked(
            &mut std::io::BufReader::new(Reads(reads.to_vec())),
            &mut out,
        );
        (answer, String::from_utf8(out).unwrap())
    }

    #[test]
    fn a_masked_answer_shows_one_mask_per_character_and_never_the_value() {
        let (answer, printed) = typed(&[b"s", b"k-", "é".as_bytes(), b"\r"]);
        assert_eq!(answer.as_deref(), Some("sk-é"));
        assert_eq!(printed, "▪▪▪▪\n");
        // Enter alone is an empty answer: the caller takes its default.
        assert_eq!(typed(&[b"\r"]).0.as_deref(), Some(""));
    }

    #[test]
    fn a_masked_answer_can_be_edited() {
        assert_eq!(
            typed(&["aé".as_bytes(), b"\x7f", b"b\r"]).0.as_deref(),
            Some("ab")
        );
        assert_eq!(
            typed(&[b"\x7f\x08wrong\x15right\r"]).0.as_deref(),
            Some("right")
        );
        // Arrow, Delete, F1 and Alt+x type nothing.
        assert_eq!(
            typed(&[b"a", b"\x1b[D", b"\x1b[3~", b"\x1bOP", b"\x1bx", b"b\r"])
                .0
                .as_deref(),
            Some("ab")
        );
    }

    #[test]
    fn ctrl_c_esc_and_a_closed_terminal_cancel_a_masked_answer() {
        assert_eq!(typed(&[b"abc\x03"]).0, None);
        assert_eq!(typed(&[b"abc", b"\x1b"]).0, None);
        assert_eq!(typed(&[b"\x04"]).0, None);
        assert_eq!(typed(&[b"abc"]).0, None);
    }

    #[test]
    fn a_masked_answer_leaves_what_follows_it_for_the_next_question() {
        let mut input = std::io::Cursor::new(b"key\rnext\r".to_vec());
        assert_eq!(
            read_masked(&mut input, &mut Vec::new()).as_deref(),
            Some("key")
        );
        assert_eq!(
            read_masked(&mut input, &mut Vec::new()).as_deref(),
            Some("next")
        );
    }

    #[test]
    fn an_unmasked_value_shows_its_default_and_an_optional_empty_answer_is_empty() {
        let mut out = Vec::new();
        let mut p = LinePrompter::new(std::io::Cursor::new(b"\n\n".to_vec()), &mut out);
        assert_eq!(
            p.value(&ValuePrompt {
                title: "Model".into(),
                hint: None,
                masked: false,
                initial: Some("typesafe/jev-1.13".into()),
                allow_empty: false,
            })
            .as_deref(),
            Some("typesafe/jev-1.13")
        );
        assert_eq!(
            p.value(&ValuePrompt {
                title: "Query prefix".into(),
                hint: None,
                masked: false,
                initial: None,
                allow_empty: true,
            })
            .as_deref(),
            Some("")
        );
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("default: typesafe/jev-1.13"));
    }

    #[test]
    fn an_unset_default_is_a_quiet_no_and_a_set_one_is_the_empty_submit() {
        let mut p = LinePrompter::new(std::io::Cursor::new(b"\n\n".to_vec()), Vec::new());
        assert_eq!(
            p.confirm(&ConfirmPrompt {
                title: "Restart the daemon?".into(),
                detail: Some("the persona reloads its config".into()),
                initial: None,
            }),
            Some(false)
        );
        assert_eq!(
            p.confirm(&ConfirmPrompt {
                title: "Restart the daemon?".into(),
                detail: None,
                initial: Some(true),
            }),
            Some(true)
        );
    }

    #[test]
    fn confirm_accepts_y_and_n_and_re_asks_on_anything_else() {
        let mut p = LinePrompter::new(
            std::io::Cursor::new(b"maybe\nyes\nNO\n".to_vec()),
            Vec::new(),
        );
        let prompt = ConfirmPrompt {
            title: "Continue?".into(),
            detail: None,
            initial: None,
        };
        assert_eq!(p.confirm(&prompt), Some(true));
        assert_eq!(p.confirm(&prompt), Some(false));
    }

    #[test]
    fn intro_outro_and_note_write_their_lines() {
        let mut out = Vec::new();
        {
            let mut p = LinePrompter::new(std::io::Cursor::new(Vec::new()), &mut out);
            p.intro("Configure the decision model");
            p.note("Note", "the key lands in the vault\nsaved to /p");
            p.outro("decision model saved");
        }
        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("Configure the decision model"));
        assert!(printed.contains("│  Note\n│  the key lands in the vault\n│  saved to /p\n"));
        assert!(printed.contains("decision model saved"));
    }
}
