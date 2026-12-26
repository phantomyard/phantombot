// The macOS Notification shim in api.js, driven the way PhantomChat's
// uiNotificationsManager drives it: ids reach the shell, close() removes the
// native alert, native click/dismissal reach onclick/onclose, a same-tag
// notification replaces the older one.
//
// api.js is plain JavaScript that ships inside the app's webview — there is
// no Rust type to call it through, so this harness runs the real file under
// node and `cargo test` (tests/api_js.rs) asserts its exit status.
//
//   node api_notification.mjs <path to api.js>
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";

const API_JS = readFileSync(process.argv[2], "utf8");

function boot(notifyResult = true) {
  const calls = [];
  // "defer": each desktop_notify waits until the test answers it, like the
  // macOS authorisation callback arriving late.
  const pendingNotify = [];
  const listeners = {};
  const callbacks = {};
  let nextCallback = 1;
  const internals = {
    invoke(cmd, args) {
      calls.push({cmd, args});
      if (cmd === "plugin:event|listen") {
        listeners[args.event] = callbacks[args.handler];
        return Promise.resolve(1);
      }
      if (cmd === "desktop_notify_permission") return Promise.resolve("granted");
      if (cmd === "desktop_notify") {
        if (notifyResult === "defer") {
          return new Promise((r) => pendingNotify.push(r));
        }
        return notifyResult instanceof Error
          ? Promise.reject(notifyResult)
          : Promise.resolve(notifyResult);
      }
      return Promise.resolve(null);
    },
    transformCallback(fn) {
      const id = nextCallback++;
      callbacks[id] = fn;
      return id;
    },
  };
  const window = {__TAURI_INTERNALS__: internals};
  window.top = window;
  new Function(
    "window",
    "document",
    "setInterval",
    "requestAnimationFrame",
    "performance",
    "navigator",
    API_JS,
  )(window, {visibilityState: "hidden"}, () => 0, () => 0, {now: () => 0}, undefined);
  const Notification = window.Notification;
  const native = (id, kind) => listeners["desktop:notification"]?.({payload: {id, kind}});
  const of = (cmd) => calls.filter((c) => c.cmd === cmd);
  return {Notification, native, of, pendingNotify};
}

const settle = () => new Promise((r) => setTimeout(r, 0));

const tests = [];
const test = (name, fn) => tests.push({name, fn});

test("posts under a shim id and fires show once the OS accepts it", async () => {
  const {Notification, of} = boot();
  const n = new Notification("Kai", {body: "hello", tag: "peer1", silent: true});
  let shown = 0;
  n.onshow = () => shown++;
  await settle();
  const [post] = of("desktop_notify");
  assert.equal(post.args.title, "Kai");
  assert.equal(post.args.body, "hello");
  assert.equal(post.args.silent, true);
  assert.match(String(post.args.id), /^pyai-[a-z0-9]+-\d+$/);
  assert.equal(shown, 1);
  assert.equal(n.tag, "peer1");
});

test("a native click reaches onclick, and the PWA's close() removes the alert", async () => {
  const {Notification, native, of} = boot();
  const n = new Notification("Kai", {body: "hi"});
  const id = of("desktop_notify")[0].args.id;
  const seen = [];
  n.onclick = () => {
    seen.push("click");
    n.close(); // uiNotificationsManager does exactly this
  };
  n.onclose = () => seen.push("close");
  native(id, "click");
  assert.deepEqual(seen, ["click", "close"]);
  assert.deepEqual(of("desktop_notify_close").map((c) => c.args.id), [id]);
});

test("addEventListener('click') also fires", async () => {
  const {Notification, native, of} = boot();
  const n = new Notification("x");
  let clicks = 0;
  n.addEventListener("click", () => clicks++);
  native(of("desktop_notify")[0].args.id, "click");
  assert.equal(clicks, 1);
});

test("a native dismissal fires onclose once; a later close() is a no-op", async () => {
  const {Notification, native, of} = boot();
  const n = new Notification("x");
  const id = of("desktop_notify")[0].args.id;
  let closes = 0;
  n.onclose = () => closes++;
  native(id, "close");
  n.close();
  native(id, "click");
  assert.equal(closes, 1);
  assert.equal(of("desktop_notify_close").length, 0);
});

test("close() (8 s hide, chat read) removes the native alert and fires onclose once", async () => {
  const {Notification, of} = boot();
  const n = new Notification("x");
  let closes = 0;
  n.onclose = () => closes++;
  n.close();
  n.close();
  assert.equal(closes, 1);
  assert.deepEqual(
    of("desktop_notify_close").map((c) => c.args.id),
    [of("desktop_notify")[0].args.id],
  );
});

test("a same-tag notification replaces the older one without a close event", async () => {
  const {Notification, native, of} = boot();
  const old = new Notification("1", {tag: "peer"});
  let oldEvents = 0;
  old.onclose = () => oldEvents++;
  old.onclick = () => oldEvents++;
  const fresh = new Notification("2", {tag: "peer"});
  const [oldId, freshId] = of("desktop_notify").map((c) => c.args.id);
  assert.deepEqual(of("desktop_notify_close").map((c) => c.args.id), [oldId]);
  native(oldId, "click");
  assert.equal(oldEvents, 0);
  let clicks = 0;
  fresh.onclick = () => clicks++;
  native(freshId, "click");
  assert.equal(clicks, 1);
});

test("a refused or failed post fires onerror and drops the notification", async () => {
  for (const result of [false, new Error("boom")]) {
    const {Notification, native, of} = boot(result);
    const n = new Notification("x");
    let errors = 0;
    let clicks = 0;
    n.onerror = () => errors++;
    n.onclick = () => clicks++;
    await settle();
    native(of("desktop_notify")[0].args.id, "click");
    assert.equal(errors, 1);
    assert.equal(clicks, 0);
  }
});

test("events for unknown ids are ignored", async () => {
  const {Notification, native} = boot();
  const n = new Notification("x");
  let fired = 0;
  n.onclick = () => fired++;
  n.onclose = () => fired++;
  native("pyai-zz-999", "click");
  native("pyai-zz-999", "close");
  assert.equal(fired, 0);
});

test("close() while the OS is still deciding: no late show", async () => {
  const {Notification, of, pendingNotify} = boot("defer");
  const n = new Notification("Kai", {body: "hi"});
  const seen = [];
  n.onshow = () => seen.push("show");
  n.onclose = () => seen.push("close");
  n.onerror = () => seen.push("error");
  n.close();
  await settle();
  // The shell is told to retract it, then the late native "accepted" lands.
  assert.deepEqual(
    of("desktop_notify_close").map((c) => c.args.id),
    [of("desktop_notify")[0].args.id],
  );
  pendingNotify[0](true);
  await settle();
  assert.deepEqual(seen, ["close"]);
});

test("same-tag replacement while the older one is pending: the older never shows", async () => {
  const {Notification, of, pendingNotify} = boot("defer");
  const seen = [];
  const a = new Notification("Kai", {body: "1", tag: "peer1"});
  a.onshow = () => seen.push("a:show");
  a.onclose = () => seen.push("a:close");
  a.onerror = () => seen.push("a:error");
  const b = new Notification("Kai", {body: "2", tag: "peer1"});
  b.onshow = () => seen.push("b:show");
  await settle();
  const [idA] = of("desktop_notify").map((c) => c.args.id);
  assert.deepEqual(of("desktop_notify_close").map((c) => c.args.id), [idA]);
  pendingNotify[0](true);
  pendingNotify[1](true);
  await settle();
  assert.deepEqual(seen, ["b:show"]);
});

test("a late refusal after close() fires no error either", async () => {
  const {Notification, pendingNotify} = boot("defer");
  const n = new Notification("Kai", {body: "hi"});
  const seen = [];
  n.onclose = () => seen.push("close");
  n.onerror = () => seen.push("error");
  n.close();
  pendingNotify[0](false);
  await settle();
  assert.deepEqual(seen, ["close"]);
});

let failed = 0;
for (const {name, fn} of tests) {
  try {
    await fn();
    console.log(`ok - ${name}`);
  } catch (e) {
    failed++;
    console.error(`not ok - ${name}\n${e?.stack ?? e}`);
  }
}
if (failed) {
  console.error(`${failed}/${tests.length} failed`);
  process.exit(1);
}
console.log(`${tests.length} passed`);
