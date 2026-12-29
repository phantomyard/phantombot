use super::*;
use crate::channels::openui::{ActionValue, CardAction, CardActionKind};
use serde_json::json;
use store::State;

const T0: Ms = 1_797_782_700_000;
const SESSION: &str = "phantomchat:group:abc";

struct Fix {
    dir: tempfile::TempDir,
    env: BTreeMap<String, String>,
}

/// A persona in one session and one group.
fn fix() -> Fix {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("turns")).unwrap();
    {
        let _guard = group_state::lock_group_state();
        let mut state = GroupStateStore::new(dir.path());
        state.set_kind(SESSION, GroupKind::Session);
        state.set_kind("phantomchat:group:team", GroupKind::Group);
    }
    Fix {
        dir,
        env: BTreeMap::new(),
    }
}

impl Fix {
    /// Act from inside a turn, started by the principal himself or not.
    fn turn(&mut self, conversation: &str, by_principal: bool) -> crate::registry::TurnHandle {
        let turn = crate::registry::register_turn(
            "omar",
            conversation,
            "channel",
            by_principal,
            Some(&self.dir.path().join("turns")),
            None,
        );
        self.env = BTreeMap::from([
            ("PHANTOMBOT_CONVERSATION".into(), conversation.into()),
            ("PHANTOMBOT_TURN_ID".into(), turn.id.clone()),
            ("PHANTOMBOT_TRUSTED".into(), "1".into()),
        ]);
        turn
    }

    fn act(&self, args: Value) -> Result<String, String> {
        let place = Place {
            db: self.dir.path().join("memory.sqlite"),
            persona_dir: self.dir.path().to_path_buf(),
            persona: "omar".into(),
            env: &self.env,
            registry_dir: self.dir.path().join("turns"),
            now: T0,
        };
        act(&place, &args)
    }

    fn store(&self) -> JobStore {
        JobStore::open(&self.dir.path().join("memory.sqlite")).unwrap()
    }

    fn press(&self, action: &str, principal: bool) -> Option<String> {
        let action = CardAction {
            kind: CardActionKind::Button,
            action: action.into(),
            label: None,
            card: None,
            values: None::<Vec<(String, ActionValue)>>,
        };
        let db = self.dir.path().join("memory.sqlite");
        press(&db, "omar", SESSION, &action, principal, "m1")
    }
}

fn start(go: Option<&str>) -> Value {
    json!({"action": "start", "goal": "Sort receipts", "done_when": "all filed", "go": go})
}

#[test]
fn jobs_start_in_sessions_only() {
    let mut f = fix();
    for elsewhere in ["phantomchat:group:team", "phantomchat:abcd", "telegram:1"] {
        let _turn = f.turn(elsewhere, true);
        let refused = f.act(start(Some("go"))).unwrap_err();
        assert!(refused.contains("PhantomChat session"), "{refused}");
    }
    let _turn = f.turn(SESSION, true);
    assert!(f.act(start(Some("go"))).unwrap().contains("job 1 started"));
    let again = f.act(start(Some("go"))).unwrap_err();
    assert!(again.contains("already working"), "{again}");
}

#[test]
fn only_the_principals_own_turn_can_speak_for_him() {
    let mut f = fix();
    // Woken by a teammate: it can propose, not claim his go.
    let _turn = f.turn(SESSION, false);
    assert!(f.act(start(Some("he said yes"))).is_err());
    let proposed = f.act(start(None)).unwrap();
    assert!(proposed.contains("Button(\"Start\", \"job:"), "{proposed}");
    let id = proposed.split("\"job:").nth(1).unwrap();
    let action = format!("job:{}", id.split('"').next().unwrap());
    // Somebody else's press decides nothing, his does.
    let told = f.press(&action, false).unwrap();
    assert!(told.contains("decided nothing"), "{told}");
    let job = || f.store().get(1).unwrap().unwrap();
    assert_eq!(job().state, State::Proposed);
    assert!(f.press(&action, true).unwrap().contains("recorded"));
    assert_eq!(job().state, State::Working);
    assert_eq!(f.press("ship-it", true), None);

    f.act(json!({"action": "ask", "question": "Send?", "options": ["Yes", "No"]}))
        .unwrap();
    let answer = json!({"action": "answer", "decision": 2, "text": "Yes"});
    let grant = json!({"action": "grant", "text": "merge it yourself"});
    f.act(json!({"action": "pause"})).unwrap();
    for his in [answer.clone(), grant.clone(), json!({"action": "resume"})] {
        assert!(f.act(his).unwrap_err().contains("only your principal"));
    }
    let _turn = f.turn(SESSION, true);
    for his in [answer, grant, json!({"action": "resume"})] {
        f.act(his).unwrap();
    }
}

#[test]
fn an_untrusted_turn_can_only_look() {
    let mut f = fix();
    let _turn = f.turn(SESSION, true);
    f.act(start(Some("go"))).unwrap();
    f.env.remove("PHANTOMBOT_TRUSTED");
    for action in ACTIONS.iter().filter(|a| !matches!(**a, "show" | "list")) {
        let refused = f.act(json!({ "action": action })).unwrap_err();
        assert!(refused.starts_with("refused"), "{action}: {refused}");
    }
    assert!(f.act(json!({"action": "show"})).unwrap().contains("Sort"));
}

#[test]
fn a_run_finds_its_own_job_and_a_cancelled_task_pauses_it() {
    let mut f = fix();
    let _turn = f.turn(SESSION, true);
    f.act(start(Some("go"))).unwrap();
    let task = f.store().get(1).unwrap().unwrap().task_id.unwrap();
    let _run = f.turn(&format!("tick:{task}"), false);
    f.act(json!({"action": "note", "text": "read the inbox"}))
        .unwrap();
    f.act(json!({"action": "sleep", "in": "30m", "for": "Lena"}))
        .unwrap();
    assert!(f.act(json!({"action": "sleep", "in": "3d"})).is_err());
    let tasks = crate::tasks::store::open_write(&f.dir.path().join("memory.sqlite")).unwrap();
    tasks.cancel(task).unwrap();
    let shown = f.act(json!({"action": "show"})).unwrap();
    assert!(shown.contains("(paused)"), "{shown}");
    assert!(shown.contains("its schedule was cancelled"));
}

#[test]
fn a_secret_never_reaches_the_record() {
    let mut f = fix();
    let _turn = f.turn(SESSION, true);
    f.act(start(Some("go"))).unwrap();
    let key = format!("ghp_{}", "a1".repeat(18));
    f.act(json!({"action": "note", "text": format!("used {key}")}))
        .unwrap();
    assert!(!f.act(json!({"action": "show"})).unwrap().contains(&key));
}

#[test]
fn closing_a_step_without_its_id_adds_nothing() {
    let mut f = fix();
    let _turn = f.turn(SESSION, true);
    f.act(start(Some("go"))).unwrap();
    let args = json!({"action": "step", "title": "January", "result": "filed"});
    assert!(f.act(args).unwrap_err().contains("pass its id"));
    assert!(f.store().steps(1).unwrap().is_empty());
}

#[test]
fn the_goal_card_answered_in_words_starts_only_on_a_clear_choice() {
    let mut f = fix();
    let _turn = f.turn(SESSION, true);
    f.act(start(None)).unwrap();
    let state = || f.store().get(1).unwrap().unwrap().state;
    let answer = |text: &str| f.act(json!({"action": "answer", "decision": 1, "text": text}));
    let refused = answer("Yes, go ahead").unwrap_err();
    assert!(refused.contains("\"Start\" or \"Not now\""), "{refused}");
    assert_eq!(state(), State::Proposed);
    let shown = f.act(json!({"action": "show"})).unwrap();
    assert!(shown.contains("answers: Start | Not now"), "{shown}");
    answer(" start ").unwrap();
    assert_eq!(state(), State::Working);
    assert!(answer("Not now")
        .unwrap_err()
        .contains("already answered (Start)"));
    assert_eq!(state(), State::Working);
}

#[test]
fn not_now_in_words_drops_the_proposal() {
    let mut f = fix();
    let _turn = f.turn(SESSION, true);
    f.act(start(None)).unwrap();
    f.act(json!({"action": "answer", "decision": 1, "text": "Not now"}))
        .unwrap();
    assert_eq!(f.store().get(1).unwrap().unwrap().state, State::Stopped);
}
