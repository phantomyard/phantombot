//! The mount-stable input subscription (`src/tui/useStableInput.ts`).
//!
//! Ink's `useInput` re-subscribes its listener whenever the handler closure
//! changes — which is every render, since screens define their handler
//! inline. A keystroke arriving between the unsubscribe and the resubscribe
//! (the cleanup/reattach window of one React commit) is silently dropped: the
//! user's Enter lands in a render tick and vanishes.
//!
//! The TS fix is one closure, created once per mount, that forwards to the
//! latest handler through a ref written on every render — Ink then
//! subscribes exactly once per mount.
//!
//! The Rust TUI has no Ink subscription to churn: the driver reads a key and
//! calls the handler the last render installed. This module is the same
//! contract spelled out, so the runtime wiring cannot reintroduce the bug:
//! one subscription per mount ([`StableInput::mount`]), overwritten in place
//! on every render ([`StableInput::render`]), and a key arriving between two
//! renders reaches the handler the LAST render installed — never lost, never
//! a handler from before a screen swap. `isActive` gates delivery without
//! buffering: a key that arrives while inactive is dropped, as Ink's inactive
//! subscription never sees it.

use super::keypress::EventType;

/// Ink's `Key` shape, as a screen's `useStableInput` handler receives it.
///
/// The last five fields are the kitty keyboard protocol extras Ink 6 adds
/// (`key.super`, `key.hyper`, `key.capsLock`, `key.numLock`, `key.eventType`):
/// false/`None` for every legacy sequence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InkKey {
    pub up_arrow: bool,
    pub down_arrow: bool,
    pub left_arrow: bool,
    pub right_arrow: bool,
    pub page_down: bool,
    pub page_up: bool,
    pub home: bool,
    pub end: bool,
    /// `key.return` — Enter. Trailing underscore because `return` is a Rust
    /// keyword.
    pub return_: bool,
    pub escape: bool,
    pub ctrl: bool,
    pub shift: bool,
    pub tab: bool,
    pub backspace: bool,
    pub delete: bool,
    pub meta: bool,
    pub super_: bool,
    pub hyper: bool,
    pub caps_lock: bool,
    pub num_lock: bool,
    pub event_type: Option<EventType>,
}

/// `useInput(stable, options)`'s options. Absent options mean active — Ink's
/// default for `isActive`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StableInputOptions {
    pub is_active: bool,
}

impl Default for StableInputOptions {
    fn default() -> Self {
        Self { is_active: true }
    }
}

/// What one [`StableInput::dispatch`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// The handler the last render installed ran.
    Delivered,
    /// `isActive: false`: the subscription is not listening, so no handler
    /// ran and the key is NOT queued for later.
    Inactive,
    /// No render has installed a handler yet (mounted, before its first
    /// render) — there is nothing to hand the key to.
    NoHandler,
}

/// The handler subscription, created once per mount.
#[derive(Debug, Clone)]
pub struct StableInput<H> {
    handler: Option<H>,
    is_active: bool,
    renders: u32,
}

impl<H> Default for StableInput<H> {
    fn default() -> Self {
        Self::mount()
    }
}

impl<H> StableInput<H> {
    /// Create the subscription for a mount: active, no handler until the
    /// first [`render`](Self::render).
    pub fn mount() -> Self {
        Self {
            handler: None,
            is_active: true,
            renders: 0,
        }
    }

    /// The render call: install this render's handler (and options). The slot
    /// is replaced in place — the subscription does not churn, so no key
    /// falls into a cleanup/reattach window. `None` options mean active
    /// (Ink's default).
    pub fn render(&mut self, handler: H, options: Option<StableInputOptions>) {
        self.handler = Some(handler);
        self.is_active = options.map(|o| o.is_active).unwrap_or(true);
        self.renders += 1;
    }

    /// Whether the subscription is listening (`isActive`).
    pub fn is_active(&self) -> bool {
        self.is_active
    }

    /// Whether a render has installed a handler.
    pub fn has_handler(&self) -> bool {
        self.handler.is_some()
    }

    /// How many renders have installed their handler. The slot is overwritten
    /// in place; the count only proves one subscription, not one per render.
    pub fn renders(&self) -> u32 {
        self.renders
    }
}

impl<H: FnMut(&str, &InkKey)> StableInput<H> {
    /// Deliver one key chunk to the handler the last render installed.
    pub fn dispatch(&mut self, input: &str, key: &InkKey) -> Delivery {
        if !self.is_active {
            return Delivery::Inactive;
        }
        match &mut self.handler {
            Some(handler) => {
                handler(input, key);
                Delivery::Delivered
            }
            None => Delivery::NoHandler,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    type Log = Rc<RefCell<Vec<String>>>;
    type BoxHandler = Box<dyn FnMut(&str, &InkKey)>;

    fn ret() -> InkKey {
        InkKey {
            return_: true,
            ..Default::default()
        }
    }

    fn recorder(tag: &'static str) -> (Log, impl FnMut(&str, &InkKey) + Clone + 'static) {
        let log: Log = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&log);
        let handler = move |input: &str, key: &InkKey| {
            let mut entry = format!("{tag}:{input}");
            if key.return_ {
                entry.push_str(":return");
            }
            sink.borrow_mut().push(entry);
        };
        (log, handler)
    }

    #[test]
    fn a_key_before_the_first_render_has_no_handler() {
        let mut input: StableInput<BoxHandler> = StableInput::mount();
        assert_eq!(input.dispatch("\r", &ret()), Delivery::NoHandler);
        assert_eq!(input.renders(), 0);
        assert!(!input.has_handler());
    }

    #[test]
    fn a_key_after_the_first_render_reaches_that_handler() {
        let mut input = StableInput::mount();
        let (log, handler) = recorder("first");
        input.render(handler, None);
        assert_eq!(input.dispatch("\r", &ret()), Delivery::Delivered);
        assert_eq!(*log.borrow(), vec!["first:\r:return".to_string()]);
    }

    #[test]
    fn a_key_between_two_renders_reaches_the_last_installed_handler() {
        let mut input = StableInput::mount();
        let (old_log, old) = recorder("old");
        input.render(old, None);
        let (new_log, new) = recorder("new");
        input.render(new, None);
        // The keystroke lands in the window after the parent re-rendered the
        // new screen but before any event loop turn: it must not vanish, and
        // it must not go to the screen the app already left.
        assert_eq!(
            input.dispatch("a", &Default::default()),
            Delivery::Delivered
        );
        assert!(old_log.borrow().is_empty());
        assert_eq!(*new_log.borrow(), vec!["new:a".to_string()]);
        assert_eq!(input.renders(), 2);
    }

    #[test]
    fn re_rendering_the_same_handler_stays_deliverable() {
        let mut input = StableInput::mount();
        let (log, handler) = recorder("same");
        input.render(handler.clone(), None);
        input.render(handler.clone(), None);
        input.render(handler, None);
        assert_eq!(input.renders(), 3);
        assert_eq!(
            input.dispatch("x", &Default::default()),
            Delivery::Delivered
        );
        assert_eq!(
            input.dispatch("y", &Default::default()),
            Delivery::Delivered
        );
        assert_eq!(
            *log.borrow(),
            vec!["same:x".to_string(), "same:y".to_string()]
        );
    }

    #[test]
    fn omitted_options_are_active_by_default() {
        let mut input = StableInput::mount();
        let (log, handler) = recorder("h");
        input.render(handler, None);
        assert!(input.is_active());
        assert_eq!(
            input.dispatch("q", &Default::default()),
            Delivery::Delivered
        );
        assert_eq!(log.borrow().len(), 1);
    }

    #[test]
    fn inactive_options_drop_the_key_without_buffering() {
        let mut input = StableInput::mount();
        let (log, handler) = recorder("h");
        input.render(handler, Some(StableInputOptions { is_active: false }));
        assert!(!input.is_active());
        assert_eq!(input.dispatch("a", &Default::default()), Delivery::Inactive);
        assert_eq!(input.dispatch("\r", &ret()), Delivery::Inactive);
        assert!(log.borrow().is_empty());

        // Re-activating does not replay what arrived while inactive: exactly
        // the keys dispatched from now on reach the handler.
        let (log2, handler2) = recorder("h2");
        input.render(handler2, Some(StableInputOptions { is_active: true }));
        assert_eq!(
            input.dispatch("b", &Default::default()),
            Delivery::Delivered
        );
        assert_eq!(*log2.borrow(), vec!["h2:b".to_string()]);
    }

    #[test]
    fn options_toggle_between_renders() {
        let mut input = StableInput::mount();
        let (log, handler) = recorder("h");
        input.render(handler.clone(), Some(StableInputOptions::default()));
        assert_eq!(
            input.dispatch("1", &Default::default()),
            Delivery::Delivered
        );
        input.render(
            handler.clone(),
            Some(StableInputOptions { is_active: false }),
        );
        assert_eq!(input.dispatch("2", &Default::default()), Delivery::Inactive);
        input.render(handler, None);
        assert_eq!(
            input.dispatch("3", &Default::default()),
            Delivery::Delivered
        );
        assert_eq!(*log.borrow(), vec!["h:1".to_string(), "h:3".to_string()]);
    }

    #[test]
    fn a_chunk_is_handed_over_verbatim() {
        let mut input = StableInput::mount();
        let (log, handler) = recorder("h");
        input.render(handler, None);
        // A paste or a batched chunk is one string, newline and all.
        assert_eq!(input.dispatch("alice\rbob", &ret()), Delivery::Delivered);
        assert_eq!(*log.borrow(), vec!["h:alice\rbob:return".to_string()]);
    }

    #[test]
    fn every_ink_key_flag_survives_dispatch() {
        let mut input = StableInput::mount();
        let seen = Rc::new(RefCell::new(None));
        let sink = Rc::clone(&seen);
        input.render(
            move |_input: &str, key: &InkKey| {
                *sink.borrow_mut() = Some(*key);
            },
            None,
        );
        let key = InkKey {
            up_arrow: true,
            down_arrow: true,
            left_arrow: true,
            right_arrow: true,
            page_down: true,
            page_up: true,
            home: true,
            end: true,
            return_: true,
            escape: true,
            ctrl: true,
            shift: true,
            tab: true,
            backspace: true,
            delete: true,
            meta: true,
            super_: true,
            hyper: true,
            caps_lock: true,
            num_lock: true,
            event_type: Some(EventType::Repeat),
        };
        assert_eq!(input.dispatch("x", &key), Delivery::Delivered);
        assert_eq!(*seen.borrow(), Some(key));
    }
}
