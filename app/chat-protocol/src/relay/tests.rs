use super::*;
use nostr::Kind;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen_test::wasm_bindgen_test as test;

const NOW: Timestamp = Timestamp::from_secs(1_797_863_000);

fn event(text: &str) -> Event {
    EventBuilder::text_note(text)
        .custom_created_at(NOW)
        .sign_with_keys(&Keys::generate())
        .unwrap()
}

fn conversation() -> (Conversation, Connection) {
    let mut talk = Conversation::new("wss://relay.example", Keys::generate()).unwrap();
    let connection = talk.reset();
    (talk, connection)
}

fn listen(talk: &mut Conversation, id: &str) -> Value {
    let request = talk
        .request(id, vec![Filter::new().kind(Kind::TextNote)])
        .unwrap();
    let frame = request.frame();
    talk.subscribed(request).unwrap();
    frame
}

fn hear(talk: &mut Conversation, from: Connection, frame: Value) -> (Heard, Vec<Value>) {
    talk.receive(from, &frame.to_string(), NOW).unwrap()
}

const NOTHING: (Heard, Vec<Value>) = (Heard::Nothing, Vec::new());

/// Signs in and returns what the relay is sent once it agrees.
fn sign_in(talk: &mut Conversation, from: Connection, challenge: &str) -> Vec<Value> {
    let (heard, sent) = hear(talk, from, json!(["AUTH", challenge]));
    assert_eq!(heard, Heard::Nothing);
    assert_eq!(sent[0][0], "AUTH");
    assert!(talk.authentication_pending());
    let (heard, sent) = hear(talk, from, json!(["OK", sent[0][1]["id"], true, ""]));
    assert_eq!(heard, Heard::SignedIn);
    assert!(!talk.authentication_pending());
    sent
}

#[test]
fn nothing_from_an_old_connection_counts() {
    let (mut talk, old) = conversation();
    listen(&mut talk, "inbox");
    let note = event("hello");
    let (_, asked) = hear(&mut talk, old, json!(["AUTH", "first"]));
    let old_sign_in = asked[0][1]["id"].clone();

    let new = talk.reset();
    assert!(!talk.authentication_pending());
    for late in [
        json!(["EVENT", "inbox", note]),
        json!(["EOSE", "inbox"]),
        json!(["CLOSED", "inbox", "error: shutting down"]),
        json!(["OK", note.id.to_hex(), true, ""]),
        json!(["OK", old_sign_in, true, ""]),
        json!(["OK", old_sign_in, false, ""]),
        json!(["AUTH", "late"]),
    ] {
        assert_eq!(hear(&mut talk, old, late.clone()), NOTHING, "{late}");
    }
    // The old sign-in means nothing on the new connection either.
    let (heard, sent) = hear(&mut talk, new, json!(["OK", old_sign_in, true, ""]));
    assert!(matches!(heard, Heard::Answer { .. }));
    assert!(sent.is_empty());
    let (heard, _) = hear(&mut talk, new, json!(["EVENT", "inbox", note]));
    assert!(matches!(heard, Heard::Incoming(Incoming::Event { .. })));
}

#[test]
fn a_late_reply_to_an_ended_subscription_is_ignored() {
    let (mut talk, relay) = conversation();
    listen(&mut talk, "inbox");
    assert_eq!(talk.unsubscribe("inbox"), json!(["CLOSE", "inbox"]));
    for late in [
        json!(["EVENT", "inbox", event("late")]),
        json!(["EOSE", "inbox"]),
        json!(["CLOSED", "inbox", "auth-required: sign in"]),
    ] {
        assert_eq!(hear(&mut talk, relay, late.clone()), NOTHING, "{late}");
    }
}

#[test]
fn a_new_connection_repeats_each_live_subscription_once() {
    let (mut talk, _) = conversation();
    let [first, second] = ["a", "b"].map(|id| listen(&mut talk, id));
    listen(&mut talk, "ended");
    talk.unsubscribe("ended");
    // Checked but never sent: it does not come back by itself.
    talk.request("unsent", vec![Filter::new()]).unwrap();
    // Asking again under the same name replaces it.
    listen(&mut talk, "a");

    let relay = talk.reset();
    assert_eq!(talk.replay(), [first.clone(), second.clone()]);
    // A relay that wants a sign-in first refused those: once more each.
    assert_eq!(sign_in(&mut talk, relay, "one"), [first, second]);
    // The same question again is not a new sign-in.
    assert_eq!(hear(&mut talk, relay, json!(["AUTH", "one"])), NOTHING);
    talk.end();
    assert!(talk.replay().is_empty());
}

#[test]
fn a_subscription_refused_before_sign_in_is_retried_once_per_sign_in() {
    let (mut talk, relay) = conversation();
    let request = listen(&mut talk, "inbox");
    let refused = json!(["CLOSED", "inbox", "auth-required: sign in"]);
    let closed = (
        Heard::Incoming(Incoming::Closed("inbox".into())),
        Vec::new(),
    );
    assert_eq!(hear(&mut talk, relay, refused.clone()), closed);
    for challenge in ["one", "two"] {
        sign_in(&mut talk, relay, challenge);
        let again = (Heard::Nothing, vec![request.clone()]);
        assert_eq!(hear(&mut talk, relay, refused.clone()), again);
        assert_eq!(hear(&mut talk, relay, refused.clone()), closed);
    }
}

#[test]
fn a_refused_sign_in_ends_the_connection() {
    let (mut talk, relay) = conversation();
    let (_, sent) = hear(&mut talk, relay, json!(["AUTH", "one"]));
    let sign_in: Event = serde_json::from_value(sent[0][1].clone()).unwrap();
    sign_in.verify().unwrap();
    assert_eq!(sign_in.created_at, NOW);
    let no = json!(["OK", sign_in.id.to_hex(), false, "restricted:"]).to_string();
    assert_eq!(talk.receive(relay, &no, NOW), Err(Error::AuthRejected));
}

#[test]
fn a_publication_is_sent_again_only_after_a_sign_in() {
    let (mut talk, relay) = conversation();
    let note = event("out");
    let id = note.id.to_hex();
    let refused = json!(["OK", id, false, "auth-required: sign in"]);
    let step = |talk: &mut Conversation, publication: &mut Publication, frame: Value| {
        let (heard, _) = hear(talk, relay, frame);
        publication.heard(&heard, talk)
    };

    let mut early = talk.publish(&note).unwrap();
    assert_eq!(early.frame(), &json!(["EVENT", note]));
    let other = json!(["OK", event("other").id.to_hex(), true, ""]);
    assert_eq!(step(&mut talk, &mut early, other), Progress::Waiting);
    // Refused first, signed in later: sent again at that moment.
    assert_eq!(
        step(&mut talk, &mut early, refused.clone()),
        Progress::Waiting
    );
    let (_, asked) = hear(&mut talk, relay, json!(["AUTH", "one"]));
    let agreed = json!(["OK", asked[0][1]["id"], true, ""]);
    assert_eq!(step(&mut talk, &mut early, agreed), Progress::SendAgain);
    // Only once.
    assert_eq!(
        step(&mut talk, &mut early, refused.clone()),
        Progress::Rejected
    );

    // Already signed in when the refusal arrives: sent again at once.
    let mut late = talk.publish(&note).unwrap();
    assert_eq!(step(&mut talk, &mut late, refused), Progress::SendAgain);
    let taken = json!(["OK", id, true, ""]);
    assert_eq!(step(&mut talk, &mut late, taken), Progress::Accepted);

    let mut blocked = talk.publish(&note).unwrap();
    let no = json!(["OK", id, false, "blocked:"]);
    assert_eq!(step(&mut talk, &mut blocked, no), Progress::Rejected);
}

#[test]
fn only_signed_events_that_were_asked_for_come_through() {
    let (mut talk, relay) = conversation();
    listen(&mut talk, "inbox");
    let mut changed = serde_json::to_value(event("hello")).unwrap();
    changed["content"] = json!("changed");
    let other_kind = EventBuilder::new(Kind::Metadata, "{}")
        .custom_created_at(NOW)
        .sign_with_keys(&Keys::generate())
        .unwrap();
    for frame in [
        json!(["EVENT", "inbox", changed]),
        json!(["EVENT", "inbox", other_kind]),
        json!(["EVENT", "unknown", event("hello")]),
        json!(["EVENT", "inbox"]),
        json!(["NOTICE", "hello"]),
        json!({"not": "a frame"}),
    ] {
        assert_eq!(hear(&mut talk, relay, frame.clone()), NOTHING, "{frame}");
    }
    assert_eq!(talk.receive(relay, "not JSON", NOW), Ok(NOTHING));
}

#[test]
fn a_subscription_has_limits() {
    let (mut talk, _) = conversation();
    let filters = |count| vec![Filter::new(); count];
    for (id, count) in [("", 1), (&*"x".repeat(65), 1), ("a", 0), ("a", 33)] {
        let refused = talk.request(id, filters(count)).err();
        assert_eq!(refused, Some(Error::InvalidRequest));
    }
    for index in 0..MAX_SUBSCRIPTIONS {
        listen(&mut talk, &index.to_string());
    }
    assert!(talk.request("one more", filters(1)).is_err());
    assert!(talk.request("0", filters(1)).is_ok());
}

#[test]
fn subscriptions_checked_together_cannot_pass_the_limit() {
    let (mut talk, relay) = conversation();
    for index in 1..MAX_SUBSCRIPTIONS {
        listen(&mut talk, &index.to_string());
    }
    // One place left, and all of these are checked before any is recorded.
    let ask = |id, kind| talk.request(id, vec![Filter::new().kind(kind)]).unwrap();
    let last = ask("last", Kind::TextNote);
    let too_many = ask("too many", Kind::TextNote);
    let replacement = ask("1", Kind::Reaction);
    let replaced = replacement.frame();
    assert_eq!(talk.subscribed(last), Ok(()));
    assert_eq!(talk.subscribed(too_many), Err(Error::InvalidRequest));
    // At the limit an existing one can still be replaced.
    assert_eq!(talk.subscribed(replacement), Ok(()));

    let live = talk.replay();
    assert_eq!(live.len(), MAX_SUBSCRIPTIONS);
    assert!(live.contains(&replaced));
    assert!(live.iter().any(|frame| frame[1] == "last"));
    assert!(live.iter().all(|frame| frame[1] != "too many"));
    let late = json!(["EVENT", "too many", event("hello")]);
    assert_eq!(hear(&mut talk, relay, late), NOTHING);

    // A replacement whose original has ended meanwhile needs a place of its own.
    let stale = talk.request("1", vec![Filter::new()]).unwrap();
    talk.unsubscribe("1");
    listen(&mut talk, "newcomer");
    assert_eq!(talk.subscribed(stale), Err(Error::InvalidRequest));
    // The refused one can be closed at the relay, and that frees nothing here.
    assert_eq!(talk.unsubscribe("too many"), json!(["CLOSE", "too many"]));
    assert_eq!(talk.replay().len(), MAX_SUBSCRIPTIONS);
}
