//! `phantombot __native`: one turn of the `native` harness, as a process of
//! its own.
//!
//! The harness watches it, kills it and reads it as it does any other brain:
//! events on stdout, one JSON object a line, in the shape pi's `--mode json`
//! had. A turn that gives no answer says why on stderr and ends with 1, never
//! with a `turn_end`, so that the next brain in the chain takes over.
//!
//! The key comes by environment: a command line can be read by every user of
//! the machine.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rig_core::message::UserContent;
use serde_json::Value;

use super::agent::{self, Failure};
use super::context::{self, Context};
use super::files::{self, Dirs};
use super::http::Client;
use super::provider::{connect, route, Brain};
use super::tools::{CallOutput, Tools};
use crate::config::pi_custom_provider::NO_KEY_PLACEHOLDER;
use crate::config::pi_routing::ENV_PI_API_KEY;
use crate::sandbox::session::ENV_SECURITY_SESSION;
use crate::turn::harness::AbortSignal;
use crate::turn::native_agent_dir::ENV_PI_AGENT_DIR;

pub const NATIVE_SUBCOMMAND: &str = "__native";

/// A model asked about an image is given up on after this much silence. Under
/// the turn's own idle limit (300 s), so that the turn survives it.
const LOOK_IDLE: Duration = Duration::from_secs(240);
const POLL: Duration = Duration::from_millis(50);

/// What the harness asks of one turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Request {
    pub provider: String,
    pub model: String,
    /// The operator's own endpoint.
    pub base_url: Option<String>,
    /// Set when the model cannot see images itself.
    pub image_model: Option<String>,
    pub no_tools: bool,
    pub system_file: PathBuf,
    pub prompt_file: PathBuf,
}

impl Request {
    pub fn to_args(&self) -> Vec<String> {
        let mut args = vec![NATIVE_SUBCOMMAND.to_string()];
        let mut push = |flag: &str, value: &str| {
            args.extend([flag.to_string(), value.to_string()]);
        };
        push("--provider", &self.provider);
        push("--model", &self.model);
        if let Some(url) = &self.base_url {
            push("--base-url", url);
        }
        if let Some(model) = &self.image_model {
            push("--image-model", model);
        }
        push("--system", &self.system_file.to_string_lossy());
        push("--prompt", &self.prompt_file.to_string_lossy());
        if self.no_tools {
            args.push("--no-tools".into());
        }
        args
    }

    fn parse(args: &[String]) -> Result<Self, String> {
        let mut request = Self::default();
        let mut args = args.iter();
        while let Some(flag) = args.next() {
            if flag == "--no-tools" {
                request.no_tools = true;
                continue;
            }
            let value = args
                .next()
                .ok_or_else(|| format!("{flag} needs a value"))?
                .clone();
            match flag.as_str() {
                "--provider" => request.provider = value,
                "--model" => request.model = value,
                "--base-url" => request.base_url = Some(value),
                "--image-model" => request.image_model = Some(value),
                "--system" => request.system_file = value.into(),
                "--prompt" => request.prompt_file = value.into(),
                _ => return Err(format!("unknown option {flag}")),
            }
        }
        if request.provider.is_empty() || request.model.is_empty() {
            return Err("a provider and a model are required".into());
        }
        Ok(request)
    }
}

pub fn native_main(args: &[String]) -> i32 {
    let abort = AbortSignal::new();
    watch_signals(&abort);
    let out = Mutex::new(std::io::stdout());
    let gone = abort.clone();
    let emit = move |event: Value| {
        let mut out = out.lock().unwrap_or_else(|e| e.into_inner());
        // Nobody is listening any more.
        if writeln!(out, "{event}").and_then(|()| out.flush()).is_err() {
            gone.abort();
        }
    };
    let env: BTreeMap<String, String> = crate::turn::env::process_env().into_iter().collect();
    let turn = Request::parse(args).and_then(|request| {
        let cwd = std::env::current_dir().map_err(|e| format!("working directory: {e}"))?;
        run(&request, env, &cwd, &emit, &abort)
    });
    match turn {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("{why}");
            1
        }
    }
}

fn run(
    request: &Request,
    env: BTreeMap<String, String>,
    cwd: &Path,
    emit: agent::Emit<'_>,
    abort: &AbortSignal,
) -> Result<(), String> {
    let read = |path: &Path| {
        std::fs::read_to_string(path).map_err(|e| format!("could not read {}: {e}", path.display()))
    };
    let (system, prompt) = (read(&request.system_file)?, read(&request.prompt_file)?);
    let brain = brain(request, &request.model, &env)?;
    let sandboxed = env.contains_key(ENV_SECURITY_SESSION);
    let agent_dir = env.get(ENV_PI_AGENT_DIR).map(PathBuf::from);
    let home = env
        .get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from);
    // A sandboxed turn sees nothing of the machine but its own scratch.
    let system = if sandboxed {
        system
    } else {
        context::extend(
            &system,
            &Context {
                model: &request.model,
                provider: &request.provider,
                cwd,
                agent_dir: agent_dir.as_deref(),
                home: home.as_deref(),
                can_read: !request.no_tools,
            },
        )
    };
    let mut tools = if request.no_tools {
        Tools::none(abort.clone())
    } else {
        let mut tools = Tools::from_env(env.clone(), cwd, abort.clone());
        if crate::pbot_pi_extension::pbot_tools_enabled_process() {
            tools = tools.with_catalog(crate::pbot_catalog::host_catalog(&env, None));
        }
        if let Some(model) = &request.image_model {
            let seer = self::brain(request, model, &env)?;
            let (cwd, abort) = (cwd.to_path_buf(), abort.clone());
            tools = tools.with_look_at_image(Box::new(move |path, question| {
                let dirs = Dirs {
                    cwd: &cwd,
                    home: home.as_deref(),
                };
                look_at_image(&seer, dirs, path, question, &abort, LOOK_IDLE)
            }));
        }
        tools
    };
    let prompt = vec![UserContent::text(prompt)];
    let done = agent::new(&brain, &system, &mut tools, emit, abort).run(prompt);
    tools.close();
    match done {
        Ok(_) => Ok(()),
        Err(Failure::Aborted) => Err("aborted".into()),
        Err(Failure::Model(why)) => Err(why),
    }
}

fn brain(request: &Request, model: &str, env: &BTreeMap<String, String>) -> Result<Brain, String> {
    let route = route(&request.provider, model, request.base_url.as_deref(), env)?;
    let key = env
        .get(ENV_PI_API_KEY)
        .map(|k| k.trim())
        .filter(|k| !k.is_empty())
        .unwrap_or(NO_KEY_PLACEHOLDER);
    Ok(connect(
        &request.provider,
        model,
        key,
        &route,
        Client::new()?,
    ))
}

/// Ask the model that can see. A failure is an answer the asking model can act
/// on; it never ends the turn.
fn look_at_image(
    brain: &Brain,
    dirs: Dirs<'_>,
    path: &str,
    question: &str,
    abort: &AbortSignal,
    idle: Duration,
) -> CallOutput {
    let failed = |reason: &str, why: &str| {
        CallOutput::error(format!("look_at_image failed ({reason}): {why}"))
    };
    let image = match files::read(dirs, path, None, None) {
        Ok(read) => match read.image {
            Some(image) => image,
            None => return failed("error", "the file is not an image that can be read"),
        },
        Err(why) => return failed("error", &why),
    };
    let prompt = [
        "You are a vision specialist answering a single, specific question about an image.",
        &format!("Image: {path}"),
        &format!("Question: {question}"),
        "",
        "Look at the image and answer the question directly and concisely.",
        "If the image does not contain enough information to answer, say so plainly.",
        "Do not pad the answer with a full description unless the question asks for one.",
    ]
    .join("\n");
    let prompt = vec![
        UserContent::text(prompt),
        UserContent::Image(agent::image(&image.data, image.mime)),
    ];

    let own = AbortSignal::new();
    let heard = Mutex::new(Instant::now());
    let done = AtomicBool::new(false);
    let timed_out = AtomicBool::new(false);
    let answer = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                let silent = heard.lock().unwrap_or_else(|e| e.into_inner()).elapsed();
                timed_out.store(silent >= idle, Ordering::SeqCst);
                if silent >= idle || abort.is_aborted() {
                    own.abort();
                    return;
                }
                std::thread::sleep(POLL);
            }
        });
        let emit = |_: Value| *heard.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        let answer = agent::new(
            brain,
            "Answer questions about images.",
            &mut Tools::none(own.clone()),
            &emit,
            &own,
        )
        .run(prompt);
        done.store(true, Ordering::SeqCst);
        answer
    });
    match answer {
        Ok(done) => {
            let text = match done.text.trim() {
                "" => "(no answer)",
                text => text,
            };
            let mut usage = vec![format!(
                "{} turn{}",
                done.turns,
                if done.turns == 1 { "" } else { "s" }
            )];
            if done.input_tokens > 0 {
                usage.push(format!("↑{}", done.input_tokens));
            }
            if done.output_tokens > 0 {
                usage.push(format!("↓{}", done.output_tokens));
            }
            if done.cost > 0.0 {
                usage.push(format!("${:.4}", done.cost));
            }
            usage.push(brain.name.clone());
            CallOutput {
                text: format!("{text}\n\n[image model: {}]", usage.join(" ")),
                ..CallOutput::default()
            }
        }
        Err(Failure::Aborted) if timed_out.load(Ordering::SeqCst) => CallOutput::error(format!(
            "look_at_image failed (timeout): no output for {} seconds\n\nThis is a TOOL failure \
             you can recover from: ask again with a more specific question, or report back what \
             you tried and where it stalled.",
            idle.as_secs()
        )),
        Err(Failure::Aborted) => failed("aborted", "the turn was stopped"),
        Err(Failure::Model(why)) => failed("error", &why),
    }
}

/// The harness stops a turn with SIGTERM. The tools' processes run in sessions
/// of their own, so they have to be stopped from here.
#[cfg(unix)]
fn watch_signals(abort: &AbortSignal) {
    static STOP: AtomicBool = AtomicBool::new(false);
    extern "C" fn stop(_: libc::c_int) {
        STOP.store(true, Ordering::SeqCst);
    }
    let handler = stop as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGHUP, handler);
    }
    let abort = abort.clone();
    std::thread::spawn(move || {
        while !STOP.load(Ordering::SeqCst) {
            std::thread::sleep(POLL);
        }
        abort.abort();
    });
}

/// Windows ends the whole job at once.
#[cfg(not(unix))]
fn watch_signals(_: &AbortSignal) {}

#[cfg(test)]
mod tests {
    use super::super::agent::tests::{chat, provider, Seen};
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    type Turn = (Result<(), String>, Vec<Value>, Arc<Mutex<Vec<Seen>>>);

    /// Runs one turn against `replies`, with its files in `dir`.
    fn turn(dir: &Path, replies: Vec<(u16, String)>, edit: impl Fn(&mut Request)) -> Turn {
        let (url, seen) = provider(replies);
        let mut request = Request {
            provider: "openai-compatible".into(),
            model: "main-model".into(),
            base_url: Some(url),
            system_file: dir.join("system.md"),
            prompt_file: dir.join("prompt.md"),
            ..Request::default()
        };
        edit(&mut request);
        std::fs::write(&request.system_file, "Be brief.").unwrap();
        std::fs::write(&request.prompt_file, "Hello there").unwrap();
        let env = BTreeMap::from([
            (ENV_PI_API_KEY.to_string(), "sk-relayed".to_string()),
            ("HOME".to_string(), dir.display().to_string()),
            ("USERPROFILE".to_string(), dir.display().to_string()),
        ]);
        let events = Mutex::new(vec![]);
        let emit = |event| events.lock().unwrap().push(event);
        // Through the command line, as the harness sends it.
        let request = Request::parse(&request.to_args()[1..]).unwrap();
        let result = run(&request, env, dir, &emit, &AbortSignal::new());
        (result, events.into_inner().unwrap(), seen)
    }

    #[test]
    fn a_turn_sends_the_files_the_key_and_the_context() {
        let dir = tempfile::tempdir().unwrap();
        let reply = chat(json!({"role": "assistant", "content": "Hi"}), "stop");
        let (result, events, seen) = turn(dir.path(), vec![reply], |_| {});
        assert_eq!(result, Ok(()));
        assert_eq!(events.last().unwrap()["type"], "turn_end");
        let seen = seen.lock().unwrap();
        assert!(seen[0]
            .head
            .to_lowercase()
            .contains("authorization: bearer sk-relayed"));
        let body = seen[0].body.to_string();
        for part in [
            "Be brief.",
            "Hello there",
            "powered by the model main-model",
        ] {
            assert!(body.contains(part), "{part}: {body}");
        }
        assert!(!body.contains("look_at_image"));
    }

    #[test]
    fn a_failed_turn_says_why_and_never_ends_as_a_finished_one() {
        let dir = tempfile::tempdir().unwrap();
        let refusal = json!({"error": {"message": "invalid api key"}}).to_string();
        let (result, events, _) = turn(dir.path(), vec![(401, refusal)], |r| r.no_tools = true);
        assert!(result.unwrap_err().contains("invalid api key"));
        assert!(!events.iter().any(|e| e["type"] == "turn_end"));
    }

    #[test]
    fn the_image_model_answers_for_one_that_cannot_see() {
        let dir = tempfile::tempdir().unwrap();
        image::DynamicImage::new_rgb8(4, 4)
            .save(dir.path().join("a.png"))
            .unwrap();
        let ask = json!({"role": "assistant", "tool_calls": [{
            "index": 0, "id": "c1", "type": "function",
            "function": {"name": "look_at_image", "arguments": r#"{"path":"a.png","question":"Colour?"}"#},
        }]});
        let said = |text: &str| chat(json!({"role": "assistant", "content": text}), "stop");
        let replies = vec![
            chat(ask, "tool_calls"),
            said("Black."),
            said("It is black."),
        ];
        let (result, _, seen) = turn(dir.path(), replies, |r| {
            r.image_model = Some("eye-model".into())
        });
        assert_eq!(result, Ok(()));
        let seen = seen.lock().unwrap();
        assert_eq!(seen[1].body["model"], "eye-model");
        let question = seen[1].body.to_string();
        assert!(question.contains("Question: Colour?") && question.contains("data:image/png"));
        let back = seen[2].body.to_string();
        assert!(
            back.contains("Black.\\n\\n[image model: 1 turn ↑10 ↓5"),
            "{back}"
        );
    }

    #[test]
    fn a_silent_image_model_is_given_up_on() {
        let dir = tempfile::tempdir().unwrap();
        image::DynamicImage::new_rgb8(4, 4)
            .save(dir.path().join("a.png"))
            .unwrap();
        // Accepts connections and never answers.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let request = Request {
            provider: "openai-compatible".into(),
            base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            ..Request::default()
        };
        let brain = brain(&request, "eye-model", &BTreeMap::new()).unwrap();
        let dirs = Dirs {
            cwd: dir.path(),
            home: None,
        };
        let abort = AbortSignal::new();
        let idle = Duration::from_millis(300);
        let out = look_at_image(&brain, dirs, "a.png", "Colour?", &abort, idle);
        assert!(
            out.is_error && out.text.contains("(timeout)"),
            "{}",
            out.text
        );
        let out = look_at_image(&brain, dirs, "none.png", "Colour?", &abort, idle);
        assert!(out.is_error && out.text.contains("ENOENT"), "{}", out.text);
    }

    #[test]
    fn a_bad_command_line_is_refused() {
        assert!(Request::parse(&["--model".into()]).is_err());
        assert!(Request::parse(&["--what".into(), "x".into()]).is_err());
        assert!(Request::parse(&[]).is_err());
    }
}
