// api.js glue that is not window.phantomchatDesktop: the in-app permission
// pre-flight around getUserMedia / getDisplayMedia, and the Linux paste
// fallback that re-dispatches a paste with the clipboard's files.
import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";

const API_JS = readFileSync(
  process.env.API_JS_PATH ?? join(import.meta.dir, "api.js"),
  "utf8",
);

type Call = { cmd: string; args: Record<string, unknown> };

class FakeNode {
  isConnected = true;
  dispatched: any[] = [];
  dispatchEvent(e: any) {
    this.dispatched.push(e);
    return true;
  }
}

class FakeDataTransfer {
  files: File[] = [];
  items = {
    add: (f: File) => {
      this.files.push(f);
    },
  };
}

class FakeClipboardEvent {
  type: string;
  clipboardData: unknown;
  constructor(type: string, init: { clipboardData: unknown }) {
    this.type = type;
    this.clipboardData = init.clipboardData;
  }
}

function boot(opts: {
  preflight?: string;
  offered?: { id: string; name: string; type: string; size: number }[];
  platform?: string;
} = {}) {
  const calls: Call[] = [];
  const windowListeners: Record<string, (e: any) => void> = {};
  const internals = {
    invoke(cmd: string, args: Record<string, unknown>) {
      calls.push({ cmd, args });
      if (cmd === "desktop_permission_preflight") {
        return Promise.resolve(opts.preflight ?? "allow");
      }
      if (cmd === "desktop_clipboard_files") return Promise.resolve(opts.offered ?? []);
      if (cmd === "desktop_clipboard_read") {
        return Promise.resolve(new TextEncoder().encode(`bytes:${args.id}`).buffer);
      }
      return Promise.resolve(null);
    },
    transformCallback() {
      return 1;
    },
  };
  const window: Record<string, unknown> = {
    __TAURI_INTERNALS__: internals,
    Notification: function () {},
    addEventListener(type: string, fn: (e: any) => void) {
      windowListeners[type] = fn;
    },
  };
  window.top = window;
  const realCalls: unknown[] = [];
  const mediaDevices: Record<string, unknown> = {
    getUserMedia(c: unknown) {
      realCalls.push(["getUserMedia", c]);
      return Promise.resolve("stream");
    },
    getDisplayMedia(c: unknown) {
      realCalls.push(["getDisplayMedia", c]);
      return Promise.resolve("screen");
    },
  };
  const navigator = { platform: opts.platform ?? "Linux x86_64", userAgent: "", mediaDevices };
  const document = new FakeNode() as any;
  document.visibilityState = "hidden";
  new Function(
    "window",
    "document",
    "setInterval",
    "requestAnimationFrame",
    "performance",
    "navigator",
    "Node",
    "DataTransfer",
    "ClipboardEvent",
    API_JS,
  )(
    window,
    document,
    () => 0,
    () => 0,
    { now: () => 0 },
    navigator,
    FakeNode,
    FakeDataTransfer,
    FakeClipboardEvent,
  );
  const of = (cmd: string) => calls.filter((c) => c.cmd === cmd);
  return { mediaDevices, realCalls, of, paste: windowListeners.paste, document };
}

const settle = async () => {
  for (let i = 0; i < 10; i++) await new Promise((r) => setTimeout(r, 0));
};

function pasteEvent(types: string[], data: Record<string, string> = {}, target = new FakeNode()) {
  let prevented = false;
  let stopped = false;
  const e = {
    isTrusted: true,
    target,
    clipboardData: {
      types,
      items: [] as { kind: string }[],
      files: [] as unknown[],
      getData: (t: string) => data[t] ?? "",
    },
    preventDefault: () => {
      prevented = true;
    },
    stopImmediatePropagation: () => {
      stopped = true;
    },
  };
  return {
    e,
    target,
    get prevented() {
      return prevented;
    },
    get stopped() {
      return stopped;
    },
  };
}

describe("in-app permission pre-flight", () => {
  test("Allow: the shell is asked with the capture kind, then the real call runs", async () => {
    const { mediaDevices, realCalls, of } = boot({ preflight: "allow" });
    const gum = mediaDevices.getUserMedia as (c: unknown) => Promise<unknown>;
    await expect(gum.call(mediaDevices, { audio: true })).resolves.toBe("stream");
    expect(of("desktop_permission_preflight")[0].args).toEqual({ kind: "audio" });
    expect(realCalls).toEqual([["getUserMedia", { audio: true }]]);
  });

  test("Deny: NotAllowedError, and the webview is never asked", async () => {
    const { mediaDevices, realCalls } = boot({ preflight: "deny" });
    const gum = mediaDevices.getUserMedia as (c: unknown) => Promise<unknown>;
    const err = await gum.call(mediaDevices, { audio: true, video: true }).catch((e) => e);
    expect(err.name).toBe("NotAllowedError");
    expect(realCalls).toEqual([]);
  });

  test("kinds: camera, camera+mic, screen", async () => {
    const { mediaDevices, of } = boot();
    const gum = mediaDevices.getUserMedia as (c: unknown) => Promise<unknown>;
    const gdm = mediaDevices.getDisplayMedia as (c: unknown) => Promise<unknown>;
    await gum.call(mediaDevices, { video: true });
    await gum.call(mediaDevices, { video: {}, audio: {} });
    await gdm.call(mediaDevices, {});
    expect(of("desktop_permission_preflight").map((c) => c.args.kind)).toEqual([
      "video",
      "audio-video",
      "screen",
    ]);
  });
});

describe("Linux paste fallback", () => {
  test("a text paste is left alone and the shell is not asked", async () => {
    const { paste, of } = boot();
    const p = pasteEvent(["text/plain", "text/html"], { "text/plain": "hi" });
    paste(p.e);
    await settle();
    expect(of("desktop_clipboard_files")).toEqual([]);
    expect(p.prevented).toBe(false);
  });

  test("a screenshot paste (no types) is re-dispatched at the target with the image", async () => {
    const { paste, of } = boot({
      offered: [{ id: "a1", name: "Screenshot x.png", type: "image/png", size: 8 }],
    });
    const p = pasteEvent([]);
    paste(p.e);
    await settle();
    expect(p.prevented).toBe(false);
    expect(of("desktop_clipboard_files")).toHaveLength(1);
    expect(of("desktop_clipboard_read")[0].args).toEqual({ id: "a1" });
    expect(p.target.dispatched).toHaveLength(1);
    const ev = p.target.dispatched[0];
    expect(ev.type).toBe("paste");
    const [file] = ev.clipboardData.files as File[];
    expect(file.name).toBe("Screenshot x.png");
    expect(file.type).toBe("image/png");
    expect(await file.text()).toBe("bytes:a1");
  });

  test("copied files: the path text is suppressed and every file is attached", async () => {
    const { paste } = boot({
      offered: [
        { id: "f1", name: "a.pdf", type: "application/pdf", size: 1 },
        { id: "f2", name: "b.txt", type: "text/plain", size: 1 },
      ],
    });
    const p = pasteEvent(["text/uri-list", "text/plain"], {
      "text/uri-list": "file:///home/a/a.pdf\r\nfile:///home/a/b.txt\r\n",
      "text/plain": "/home/a/a.pdf",
    });
    paste(p.e);
    expect(p.prevented).toBe(true);
    expect(p.stopped).toBe(true);
    await settle();
    expect(p.target.dispatched[0].clipboardData.files.map((f: File) => f.name)).toEqual([
      "a.pdf",
      "b.txt",
    ]);
  });

  test("a web link uri-list is a text paste, not files", async () => {
    const { paste, of } = boot();
    const p = pasteEvent(["text/uri-list", "text/plain"], {
      "text/uri-list": "https://example.com/",
    });
    paste(p.e);
    await settle();
    expect(p.prevented).toBe(false);
    expect(of("desktop_clipboard_files")).toEqual([]);
  });

  test("WebKit hides the uri-list payload: the shell is still asked and the file is attached", async () => {
    // Real WebKitGTK behaviour (xclip -t text/uri-list): the type is
    // advertised but getData returns "".
    const { paste, of } = boot({
      offered: [{ id: "f1", name: "notes.txt", type: "text/plain", size: 1 }],
    });
    const p = pasteEvent(["text/uri-list"]);
    paste(p.e);
    await settle();
    expect(of("desktop_clipboard_files").length).toBe(1);
    expect(p.target.dispatched[0].clipboardData.files.map((f: File) => f.name)).toEqual([
      "notes.txt",
    ]);
  });

  test("hidden uri-list with path text: the paths are suppressed and the files attached", async () => {
    const { paste, of } = boot({
      offered: [{ id: "f1", name: "a.pdf", type: "application/pdf", size: 1 }],
    });
    const p = pasteEvent(["text/uri-list", "text/plain"], { "text/plain": "/home/a/a.pdf" });
    paste(p.e);
    expect(p.prevented).toBe(true);
    await settle();
    expect(of("desktop_clipboard_files").length).toBe(1);
  });

  test("hidden uri-list with a web link as text stays a text paste", async () => {
    const { paste, of } = boot();
    const p = pasteEvent(["text/uri-list", "text/plain"], { "text/plain": "https://example.com/" });
    paste(p.e);
    await settle();
    expect(p.prevented).toBe(false);
    expect(of("desktop_clipboard_files")).toEqual([]);
  });

  test("a GNOME file-manager copy is treated as files", async () => {
    const { paste, of } = boot({ offered: [] });
    const p = pasteEvent(["x-special/gnome-copied-files", "text/plain"], { "text/plain": "copy" });
    paste(p.e);
    expect(p.prevented).toBe(true);
    await settle();
    expect(of("desktop_clipboard_files").length).toBe(1);
  });

  test("a paste that already carries files (or our own re-dispatch) is not touched", async () => {
    const { paste, of } = boot();
    const p = pasteEvent([]);
    p.e.clipboardData.items.push({ kind: "file" });
    paste(p.e);
    paste({ ...pasteEvent([]).e, __pyaiPaste: true });
    paste({ ...pasteEvent([]).e, isTrusted: false });
    await settle();
    expect(of("desktop_clipboard_files")).toEqual([]);
  });

  test("nothing on offer: nothing is dispatched", async () => {
    const { paste } = boot({ offered: [] });
    const p = pasteEvent(["image/png"]);
    paste(p.e);
    await settle();
    expect(p.target.dispatched).toEqual([]);
  });

  test("not installed off Linux (WKWebView / WebView2 deliver files themselves)", () => {
    expect(boot({ platform: "MacIntel" }).paste).toBeUndefined();
    expect(boot({ platform: "Win32" }).paste).toBeUndefined();
  });
});
