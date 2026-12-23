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
//! line or offered as a printed default. A terminal that echoes what is typed
//! is the tty's own business; this module prints neither.

use std::io::{BufRead, Write};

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
}

impl<R: BufRead, W: Write> LinePrompter<R, W> {
    pub fn new(input: R, out: W) -> LinePrompter<R, W> {
        LinePrompter { input, out }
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
            let answer = self.ask("> ")?;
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
