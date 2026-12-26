// api.js glue that is not window.phantomchatDesktop: the in-app permission
// pre-flight around getUserMedia / getDisplayMedia, and the Linux paste
// fallback that re-dispatches a paste with the clipboard's files.
//
// Run under node by `cargo test` (tests/api_js.rs); see api_notification.mjs
// for why the harness is JavaScript.
//
//   node api_glue.mjs <path to api.js>
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";

const API_JS = readFileSync(process.argv[2], "utf8");

class FakeNode {
  isConnected = true;
  dispatched = [];
  dispatchEvent(e) {
    this.dispatched.push(e);
    return true;
  }
}

class FakeDataTransfer {
  files = [];
  items = {
    add: (f) => {
      this.files.push(f);
    },
  };
}

class FakeClipboardEvent {
  constructor(type, init) {
    this.type = type;
    this.clipboardData = init.clipboardData;
  }
}

function boot(opts = {}) {
  const calls = [];
  const windowListeners = {};
  const internals = {
    invoke(cmd, args) {
      calls.push({cmd, args});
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
  const window = {
    __TAURI_INTERNALS__: internals,
    Notification: function () {},
    addEventListener(type, fn) {
      windowListeners[type] = fn;
    },
  };
  window.top = window;
  const realCalls = [];
  const mediaDevices = {
    getUserMedia(c) {
      realCalls.push(["getUserMedia", c]);
      return Promise.resolve("stream");
    },
    getDisplayMedia(c) {
      realCalls.push(["getDisplayMedia", c]);
      return Promise.resolve("screen");
    },
  };
  const navigator = {platform: opts.platform ?? "Linux x86_64", userAgent: "", mediaDevices};
  const document = new FakeNode();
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
    {now: () => 0},
    navigator,
    FakeNode,
    FakeDataTransfer,
    FakeClipboardEvent,
  );
  const of = (cmd) => calls.filter((c) => c.cmd === cmd);
  return {mediaDevices, realCalls, of, paste: windowListeners.paste, document};
}

const settle = async () => {
  for (let i = 0; i < 10; i++) await new Promise((r) => setTimeout(r, 0));
};

function pasteEvent(types, data = {}, target = new FakeNode()) {
  let prevented = false;
  let stopped = false;
  const e = {
    isTrusted: true,
    target,
    clipboardData: {
      types,
      items: [],
      files: [],
      getData: (t) => data[t] ?? "",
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

const tests = [];
const test = (name, fn) => tests.push({name, fn});

test("Allow: the shell is asked with the capture kind, then the real call runs", async () => {
  const {mediaDevices, realCalls, of} = boot({preflight: "allow"});
  const gum = mediaDevices.getUserMedia;
  const out = await gum.call(mediaDevices, {audio: true});
  assert.equal(out, "stream");
  assert.deepEqual(of("desktop_permission_preflight")[0].args, {kind: "audio"});
  assert.deepEqual(realCalls, [["getUserMedia", {audio: true}]]);
});

test("Deny: NotAllowedError, and the webview is never asked", async () => {
  const {mediaDevices, realCalls} = boot({preflight: "deny"});
  const gum = mediaDevices.getUserMedia;
  const err = await gum.call(mediaDevices, {audio: true, video: true}).catch((e) => e);
  assert.equal(err.name, "NotAllowedError");
  assert.deepEqual(realCalls, []);
});

test("kinds: camera, camera+mic, screen", async () => {
  const {mediaDevices, of} = boot();
  const gum = mediaDevices.getUserMedia;
  const gdm = mediaDevices.getDisplayMedia;
  await gum.call(mediaDevices, {video: true});
  await gum.call(mediaDevices, {video: {}, audio: {}});
  await gdm.call(mediaDevices, {});
  assert.deepEqual(
    of("desktop_permission_preflight").map((c) => c.args.kind),
    ["video", "audio-video", "screen"],
  );
});

test("a text paste is left alone and the shell is not asked", async () => {
  const {paste, of} = boot();
  const p = pasteEvent(["text/plain", "text/html"], {"text/plain": "hi"});
  paste(p.e);
  await settle();
  assert.deepEqual(of("desktop_clipboard_files"), []);
  assert.equal(p.prevented, false);
});

test("a screenshot paste (no types) is re-dispatched at the target with the image", async () => {
  const {paste, of} = boot({
    offered: [{id: "a1", name: "Screenshot x.png", type: "image/png", size: 8}],
  });
  const p = pasteEvent([]);
  paste(p.e);
  await settle();
  assert.equal(p.prevented, false);
  assert.equal(of("desktop_clipboard_files").length, 1);
  assert.deepEqual(of("desktop_clipboard_read")[0].args, {id: "a1"});
  assert.equal(p.target.dispatched.length, 1);
  const ev = p.target.dispatched[0];
  assert.equal(ev.type, "paste");
  const [file] = ev.clipboardData.files;
  assert.equal(file.name, "Screenshot x.png");
  assert.equal(file.type, "image/png");
  assert.equal(await file.text(), "bytes:a1");
});

test("copied files: the path text is suppressed and every file is attached", async () => {
  const {paste} = boot({
    offered: [
      {id: "f1", name: "a.pdf", type: "application/pdf", size: 1},
      {id: "f2", name: "b.txt", type: "text/plain", size: 1},
    ],
  });
  const p = pasteEvent(["text/uri-list", "text/plain"], {
    "text/uri-list": "file:///home/a/a.pdf\r\nfile:///home/a/b.txt\r\n",
    "text/plain": "/home/a/a.pdf",
  });
  paste(p.e);
  assert.equal(p.prevented, true);
  assert.equal(p.stopped, true);
  await settle();
  assert.deepEqual(
    p.target.dispatched[0].clipboardData.files.map((f) => f.name),
    ["a.pdf", "b.txt"],
  );
});

test("a web link uri-list is a text paste, not files", async () => {
  const {paste, of} = boot();
  const p = pasteEvent(["text/uri-list", "text/plain"], {
    "text/uri-list": "https://example.com/",
  });
  paste(p.e);
  await settle();
  assert.equal(p.prevented, false);
  assert.deepEqual(of("desktop_clipboard_files"), []);
});

test("WebKit hides the uri-list payload: the shell is still asked and the file is attached", async () => {
  // Real WebKitGTK behaviour (xclip -t text/uri-list): the type is
  // advertised but getData returns "".
  const {paste, of} = boot({
    offered: [{id: "f1", name: "notes.txt", type: "text/plain", size: 1}],
  });
  const p = pasteEvent(["text/uri-list"]);
  paste(p.e);
  await settle();
  assert.equal(of("desktop_clipboard_files").length, 1);
  assert.deepEqual(
    p.target.dispatched[0].clipboardData.files.map((f) => f.name),
    ["notes.txt"],
  );
});

test("hidden uri-list with path text: the paths are suppressed and the files attached", async () => {
  const {paste, of} = boot({
    offered: [{id: "f1", name: "a.pdf", type: "application/pdf", size: 1}],
  });
  const p = pasteEvent(["text/uri-list", "text/plain"], {"text/plain": "/home/a/a.pdf"});
  paste(p.e);
  assert.equal(p.prevented, true);
  await settle();
  assert.equal(of("desktop_clipboard_files").length, 1);
});

test("hidden uri-list with a web link as text stays a text paste", async () => {
  const {paste, of} = boot();
  const p = pasteEvent(["text/uri-list", "text/plain"], {"text/plain": "https://example.com/"});
  paste(p.e);
  await settle();
  assert.equal(p.prevented, false);
  assert.deepEqual(of("desktop_clipboard_files"), []);
});

test("a GNOME file-manager copy is treated as files", async () => {
  const {paste, of} = boot({offered: []});
  const p = pasteEvent(["x-special/gnome-copied-files", "text/plain"], {"text/plain": "copy"});
  paste(p.e);
  assert.equal(p.prevented, true);
  await settle();
  assert.equal(of("desktop_clipboard_files").length, 1);
});

test("a paste that already carries files (or our own re-dispatch) is not touched", async () => {
  const {paste, of} = boot();
  const p = pasteEvent([]);
  p.e.clipboardData.items.push({kind: "file"});
  paste(p.e);
  paste({...pasteEvent([]).e, __pyaiPaste: true});
  paste({...pasteEvent([]).e, isTrusted: false});
  await settle();
  assert.deepEqual(of("desktop_clipboard_files"), []);
});

test("nothing on offer: nothing is dispatched", async () => {
  const {paste} = boot({offered: []});
  const p = pasteEvent(["image/png"]);
  paste(p.e);
  await settle();
  assert.deepEqual(p.target.dispatched, []);
});

test("not installed off Linux (WKWebView / WebView2 deliver files themselves)", async () => {
  assert.equal(boot({platform: "MacIntel"}).paste, undefined);
  assert.equal(boot({platform: "Win32"}).paste, undefined);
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
