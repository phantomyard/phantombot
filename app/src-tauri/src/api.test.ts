// The macOS Notification shim in api.js, driven the way PhantomChat's
// uiNotificationsManager drives it: ids reach the shell, close() removes the
// native alert, native click/dismissal reach onclick/onclose, a same-tag
// notification replaces the older one.
import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";

const API_JS = readFileSync(
  process.env.API_JS_PATH ?? join(import.meta.dir, "api.js"),
  "utf8",
);

type Call = { cmd: string; args: Record<string, unknown> };

function boot(notifyResult: boolean | Error | "defer" = true) {
  const calls: Call[] = [];
  // "defer": each desktop_notify waits until the test answers it, like the
  // macOS authorisation callback arriving late.
  const pendingNotify: ((shown: boolean) => void)[] = [];
  const listeners: Record<string, (e: { payload: unknown }) => void> = {};
  const callbacks: Record<number, (e: { payload: unknown }) => void> = {};
  let nextCallback = 1;
  const internals = {
    invoke(cmd: string, args: Record<string, unknown>) {
      calls.push({ cmd, args });
      if (cmd === "plugin:event|listen") {
        listeners[args.event as string] = callbacks[args.handler as number];
        return Promise.resolve(1);
      }
      if (cmd === "desktop_notify_permission") return Promise.resolve("granted");
      if (cmd === "desktop_notify") {
        if (notifyResult === "defer") {
          return new Promise<boolean>((r) => pendingNotify.push(r));
        }
        return notifyResult instanceof Error
          ? Promise.reject(notifyResult)
          : Promise.resolve(notifyResult);
      }
      return Promise.resolve(null);
    },
    transformCallback(fn: (e: { payload: unknown }) => void) {
      const id = nextCallback++;
      callbacks[id] = fn;
      return id;
    },
  };
  const window: Record<string, unknown> = { __TAURI_INTERNALS__: internals };
  window.top = window;
  new Function(
    "window",
    "document",
    "setInterval",
    "requestAnimationFrame",
    "performance",
    "navigator",
    API_JS,
  )(window, { visibilityState: "hidden" }, () => 0, () => 0, { now: () => 0 }, undefined);
  const Notification = window.Notification as any;
  const native = (id: string, kind: "click" | "close") =>
    listeners["desktop:notification"]?.({ payload: { id, kind } });
  const of = (cmd: string) => calls.filter((c) => c.cmd === cmd);
  return { Notification, native, of, pendingNotify };
}

const settle = () => new Promise((r) => setTimeout(r, 0));

describe("macOS Notification shim", () => {
  test("posts under a shim id and fires show once the OS accepts it", async () => {
    const { Notification, of } = boot();
    const n = new Notification("Kai", { body: "hello", tag: "peer1", silent: true });
    let shown = 0;
    n.onshow = () => shown++;
    await settle();
    const [post] = of("desktop_notify");
    expect(post.args).toMatchObject({ title: "Kai", body: "hello", silent: true });
    expect(String(post.args.id)).toMatch(/^pyai-[a-z0-9]+-\d+$/);
    expect(shown).toBe(1);
    expect(n.tag).toBe("peer1");
  });

  test("a native click reaches onclick, and the PWA's close() removes the alert", async () => {
    const { Notification, native, of } = boot();
    const n = new Notification("Kai", { body: "hi" });
    const id = of("desktop_notify")[0].args.id as string;
    const seen: string[] = [];
    n.onclick = () => {
      seen.push("click");
      n.close(); // uiNotificationsManager does exactly this
    };
    n.onclose = () => seen.push("close");
    native(id, "click");
    expect(seen).toEqual(["click", "close"]);
    expect(of("desktop_notify_close").map((c) => c.args.id)).toEqual([id]);
  });

  test("addEventListener('click') also fires", () => {
    const { Notification, native, of } = boot();
    const n = new Notification("x");
    let clicks = 0;
    n.addEventListener("click", () => clicks++);
    native(of("desktop_notify")[0].args.id as string, "click");
    expect(clicks).toBe(1);
  });

  test("a native dismissal fires onclose once; a later close() is a no-op", () => {
    const { Notification, native, of } = boot();
    const n = new Notification("x");
    const id = of("desktop_notify")[0].args.id as string;
    let closes = 0;
    n.onclose = () => closes++;
    native(id, "close");
    n.close();
    native(id, "click");
    expect(closes).toBe(1);
    expect(of("desktop_notify_close")).toHaveLength(0);
  });

  test("close() (8 s hide, chat read) removes the native alert and fires onclose once", () => {
    const { Notification, of } = boot();
    const n = new Notification("x");
    let closes = 0;
    n.onclose = () => closes++;
    n.close();
    n.close();
    expect(closes).toBe(1);
    expect(of("desktop_notify_close").map((c) => c.args.id)).toEqual([
      of("desktop_notify")[0].args.id,
    ]);
  });

  test("a same-tag notification replaces the older one without a close event", () => {
    const { Notification, native, of } = boot();
    const old = new Notification("1", { tag: "peer" });
    let oldEvents = 0;
    old.onclose = () => oldEvents++;
    old.onclick = () => oldEvents++;
    const fresh = new Notification("2", { tag: "peer" });
    const [oldId, freshId] = of("desktop_notify").map((c) => c.args.id as string);
    expect(of("desktop_notify_close").map((c) => c.args.id)).toEqual([oldId]);
    native(oldId, "click");
    expect(oldEvents).toBe(0);
    let clicks = 0;
    fresh.onclick = () => clicks++;
    native(freshId, "click");
    expect(clicks).toBe(1);
  });

  test("a refused or failed post fires onerror and drops the notification", async () => {
    for (const result of [false, new Error("boom")]) {
      const { Notification, native, of } = boot(result);
      const n = new Notification("x");
      let errors = 0;
      let clicks = 0;
      n.onerror = () => errors++;
      n.onclick = () => clicks++;
      await settle();
      native(of("desktop_notify")[0].args.id as string, "click");
      expect(errors).toBe(1);
      expect(clicks).toBe(0);
    }
  });

  test("events for unknown ids are ignored", () => {
    const { Notification, native } = boot();
    const n = new Notification("x");
    let fired = 0;
    n.onclick = () => fired++;
    n.onclose = () => fired++;
    native("pyai-zz-999", "click");
    native("pyai-zz-999", "close");
    expect(fired).toBe(0);
  });

  test("close() while the OS is still deciding: no late show", async () => {
    const { Notification, of, pendingNotify } = boot("defer");
    const n = new Notification("Kai", { body: "hi" });
    const seen: string[] = [];
    n.onshow = () => seen.push("show");
    n.onclose = () => seen.push("close");
    n.onerror = () => seen.push("error");
    n.close();
    await settle();
    // The shell is told to retract it, then the late native "accepted" lands.
    expect(of("desktop_notify_close").map((c) => c.args.id)).toEqual([of("desktop_notify")[0].args.id]);
    pendingNotify[0](true);
    await settle();
    expect(seen).toEqual(["close"]);
  });

  test("same-tag replacement while the older one is pending: the older never shows", async () => {
    const { Notification, of, pendingNotify } = boot("defer");
    const seen: string[] = [];
    const a = new Notification("Kai", { body: "1", tag: "peer1" });
    a.onshow = () => seen.push("a:show");
    a.onclose = () => seen.push("a:close");
    a.onerror = () => seen.push("a:error");
    const b = new Notification("Kai", { body: "2", tag: "peer1" });
    b.onshow = () => seen.push("b:show");
    await settle();
    const [idA] = of("desktop_notify").map((c) => c.args.id);
    expect(of("desktop_notify_close").map((c) => c.args.id)).toEqual([idA]);
    pendingNotify[0](true);
    pendingNotify[1](true);
    await settle();
    expect(seen).toEqual(["b:show"]);
  });

  test("a late refusal after close() fires no error either", async () => {
    const { Notification, pendingNotify } = boot("defer");
    const n = new Notification("Kai", { body: "hi" });
    const seen: string[] = [];
    n.onclose = () => seen.push("close");
    n.onerror = () => seen.push("error");
    n.close();
    pendingNotify[0](false);
    await settle();
    expect(seen).toEqual(["close"]);
  });
});
