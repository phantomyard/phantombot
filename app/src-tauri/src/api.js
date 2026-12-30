// window.phantomchatDesktop for the PhantomChat PWA, on Tauri.
//
// The same narrow API the Electron preload exposed (phantomchat repo,
// electron/preload.ts), so the PWA served from chat.phantomyard.ai runs
// unchanged. Every method maps onto one shell command; the shell re-checks
// the caller and validates every argument. Injected into the app's own top
// frame only, before the page's scripts run.
(function () {
  'use strict';
  if (window.top !== window || window.phantomchatDesktop) return;
  var internals = window.__TAURI_INTERNALS__;
  if (!internals || typeof internals.invoke !== 'function') return;

  function invoke(cmd, args) {
    return internals.invoke(cmd, args || {});
  }

  // Subscribe to a shell event; returns an unsubscribe function. Only the
  // payload reaches the listener, never the raw event object.
  function listen(event, listener) {
    var handler = internals.transformCallback(function (e) {
      listener(e.payload);
    });
    var id = invoke('plugin:event|listen', {event: event, target: {kind: 'Any'}, handler: handler});
    return function () {
      id.then(function (eventId) {
        return invoke('plugin:event|unlisten', {event: event, eventId: eventId});
      }).catch(function () {});
    };
  }

  function desktop(method) {
    return function () {
      return invoke('desktop_call', {method: method, args: Array.prototype.slice.call(arguments)});
    };
  }

  var api = {
    getVersion: function () { return invoke('desktop_get_version'); },
    getPlatform: function () { return invoke('desktop_get_platform'); },
    openExternal: function (url) { return invoke('desktop_open_external', {url: url}); },
    getUpdateState: function () { return invoke('update_get_state'); },
    setUpdateChannel: function (channel) { return invoke('update_set_channel', {channel: channel}); },
    checkForUpdates: function () { return invoke('update_check_now'); },
    installUpdate: function () { return invoke('update_install_now'); },
    remindLaterUpdate: function () { return invoke('update_remind_later'); },
    dismissUpdateNotification: function () { return invoke('update_dismiss'); },
    onUpdateState: function (listener) { return listen('desktop:update-state', listener); },
    getPermissionSettings: function () { return invoke('permissions_get'); },
    setPermissionSetting: function (permission, setting) {
      return invoke('permissions_set', {permission: permission, setting: setting});
    },
    resetPermissionSettings: function () { return invoke('permissions_reset'); },
    getPresence: function () { return invoke('presence_get'); },
    setPresence: function (patch) { return invoke('presence_set', {patch: patch}); },
    // Moving in from the Electron app (engine desktop/switch.rs).
    moveIn: {
      get: function () { return invoke('switch_get'); },
      read: function (offset) { return invoke('switch_read', {offset: offset}); },
      finish: function (id, npub) { return invoke('switch_finish', {id: id, npub: npub}); },
      decline: function () { return invoke('switch_decline'); }
    },
    voiceModels: {
      call: function (method, params) {
        return invoke('desktop_call', {method: 'desktop.voiceModels', args: [method, params]});
      }
    },
    phantombot: {
      call: function (method, params) { return invoke('phantombot_call', {method: method, params: params}); },
      onEvent: function (listener) { return listen('desktop:phantombot-event', listener); }
    },
    localPersonas: {
      list: desktop('desktop.localPersonas.list'),
      allow: desktop('desktop.localPersonas.allow')
    },
    phantomSettings: {
      get: desktop('desktop.phantomSettings.get'),
      check: desktop('desktop.phantomSettings.check'),
      save: desktop('desktop.phantomSettings.save')
    },
    decisionModel: {
      get: desktop('desktop.decisionModel.get'),
      check: desktop('desktop.decisionModel.check'),
      save: desktop('desktop.decisionModel.save')
    },
    embeddings: {
      get: desktop('desktop.embeddings.get'),
      providers: desktop('desktop.embeddings.providers'),
      check: desktop('desktop.embeddings.check'),
      save: desktop('desktop.embeddings.save')
    },
    localTools: {
      setOwner: desktop('desktop.localTools.setOwner'),
      enabled: desktop('desktop.localTools.enabled'),
      set: desktop('desktop.localTools.set'),
      message: desktop('desktop.localTools.message')
    }
  };

  Object.defineProperty(window, 'phantomchatDesktop', {
    value: Object.freeze(api),
    writable: false,
    configurable: false,
    enumerable: false
  });

  // macOS WKWebView has no Web Notifications API. Give the page one backed by
  // native notifications through the shell, which applies the same
  // 'notifications' permission policy as everywhere else. The lifecycle the
  // PWA relies on (uiNotificationsManager) is kept: every notification has an
  // id the shell posts under; close() removes it from Notification Center; a
  // native click fires 'click' and a native dismissal fires 'close'; a new
  // notification with the same tag silently replaces the older one.
  if (typeof window.Notification === 'undefined') {
    var permission = 'default';
    var live = Object.create(null);
    var seq = 0;
    var prefix = 'pyai-' + Date.now().toString(36) + '-';

    var fire = function (n, type) {
      var event = {
        type: type,
        target: n,
        currentTarget: n,
        defaultPrevented: false,
        preventDefault: function () { this.defaultPrevented = true; }
      };
      var handler = n['on' + type];
      if (typeof handler === 'function') {
        try { handler.call(n, event); } catch (e) { setTimeout(function () { throw e; }); }
      }
      var listeners = (n._listeners[type] || []).slice();
      for (var i = 0; i < listeners.length; i++) {
        try { listeners[i].call(n, event); } catch (e) { setTimeout(function () { throw e; }); }
      }
      return !event.defaultPrevented;
    };

    var Shim = function (title, options) {
      if (!(this instanceof Shim)) throw new TypeError("Failed to construct 'Notification'");
      options = options || {};
      var self = this;
      this.title = String(title);
      this.body = options.body ? String(options.body) : '';
      this.tag = options.tag ? String(options.tag) : '';
      this.icon = options.icon ? String(options.icon) : '';
      this.silent = !!options.silent;
      this.data = options.data === undefined ? null : options.data;
      this.onclick = null;
      this.onclose = null;
      this.onshow = null;
      this.onerror = null;
      Object.defineProperty(this, '_listeners', {value: Object.create(null)});
      Object.defineProperty(this, '_id', {value: prefix + (++seq)});
      // Same tag = replacement: the old one leaves without a close event.
      if (this.tag) {
        for (var id in live) {
          if (live[id].tag === this.tag) {
            delete live[id];
            invoke('desktop_notify_close', {id: id}).catch(function () {});
          }
        }
      }
      live[this._id] = this;
      invoke('desktop_notify', {id: this._id, title: this.title, body: this.body, silent: this.silent})
        .then(function (shown) {
          // Closed or replaced while the OS was still deciding: the shell
          // retracts it natively, and the page hears nothing more about it.
          if (live[self._id] !== self) return;
          if (shown) {
            fire(self, 'show');
          } else {
            delete live[self._id];
            fire(self, 'error');
          }
        }, function () {
          if (live[self._id] === self) {
            delete live[self._id];
            fire(self, 'error');
          }
        });
    };
    Shim.prototype.close = function () {
      if (live[this._id] !== this) return;
      delete live[this._id];
      invoke('desktop_notify_close', {id: this._id}).catch(function () {});
      fire(this, 'close');
    };
    Shim.prototype.addEventListener = function (type, listener) {
      if (typeof listener !== 'function') return;
      var list = this._listeners[type] || (this._listeners[type] = []);
      if (list.indexOf(listener) === -1) list.push(listener);
    };
    Shim.prototype.removeEventListener = function (type, listener) {
      var list = this._listeners[type];
      if (!list) return;
      var at = list.indexOf(listener);
      if (at !== -1) list.splice(at, 1);
    };
    Shim.prototype.dispatchEvent = function (event) {
      return fire(this, event && event.type);
    };
    Object.defineProperty(Shim, 'permission', {get: function () { return permission; }});
    Object.defineProperty(Shim, 'maxActions', {value: 0});
    Shim.requestPermission = function (callback) {
      return invoke('desktop_notify_permission').then(function (result) {
        permission = result;
        if (typeof callback === 'function') callback(result);
        return result;
      });
    };
    // The shell reports what the user did with a native notification.
    listen('desktop:notification', function (payload) {
      var n = payload && live[payload.id];
      if (!n) return;
      if (payload.kind === 'click') {
        fire(n, 'click');
      } else if (payload.kind === 'close') {
        delete live[payload.id];
        fire(n, 'close');
      }
    });
    invoke('desktop_notify_permission', {ask: false}).then(function (result) { permission = result; }).catch(function () {});
    window.Notification = Shim;
  }

  // ─── In-app prompts ─────────────────────────────────────────────────────
  // Allow / Always allow / Deny drawn with PhantomChat's own popup classes
  // (popup, popup-peer, popup-buttons ...), so it looks like every other
  // confirmation in the app. The shell asks with 'desktop:prompt' and waits
  // for the answer (src/prompt.rs). One prompt at a time; Escape or a click
  // on the backdrop is Deny.
  var promptQueue = [];
  var promptOpen = false;

  function showNextPrompt() {
    if (promptOpen || !promptQueue.length) return;
    if (!document.body) {
      document.addEventListener('DOMContentLoaded', showNextPrompt, {once: true});
      return;
    }
    promptOpen = true;
    var request = promptQueue.shift();
    var done = false;

    var el = function (tag, className, text) {
      var node = document.createElement(tag);
      if (className) node.className = className;
      if (text !== undefined) node.textContent = text;
      return node;
    };
    var overlay = el('div', 'popup popup-peer popup-confirmation pyai-prompt');
    overlay.style.zIndex = '10000';
    overlay.setAttribute('role', 'dialog');
    overlay.setAttribute('aria-modal', 'true');
    var box = el('div', 'popup-container z-depth-1');
    var header = el('div', 'popup-header');
    var title = el('div', 'popup-title', String(request.app || 'Phantomyard Desktop'));
    header.appendChild(title);
    var description = el('p', 'popup-description');
    if (request.question) {
      description.appendChild(document.createTextNode(String(request.question)));
    } else {
      description.appendChild(document.createTextNode(String(request.app || 'Phantomyard Desktop') + ' wants to ' + String(request.what || 'do this') + '.'));
      description.appendChild(el('br'));
      description.appendChild(el('br'));
      description.appendChild(document.createTextNode('You can change this later in Settings → Privacy & Security → Permissions.'));
    }
    var buttons = el('div', 'popup-buttons');
    var finish = function (choice) {
      if (done) return;
      done = true;
      document.removeEventListener('keydown', onKey, true);
      invoke('desktop_prompt_answer', {id: request.id, choice: choice}).catch(function () {});
      overlay.classList.remove('active');
      overlay.classList.add('hiding');
      setTimeout(function () {
        overlay.remove();
        promptOpen = false;
        showNextPrompt();
      }, 200);
    };
    var button = function (label, choice, danger) {
      var b = el('button', 'popup-button btn' + (danger ? ' danger' : ' primary'));
      b.type = 'button';
      b.appendChild(el('span', 'i18n', label));
      b.addEventListener('click', function (e) {
        e.preventDefault();
        e.stopPropagation();
        finish(choice);
      });
      return b;
    };
    var allow = button(String(request.yes || 'Allow'), 'allow');
    buttons.appendChild(allow);
    if (!request.question) buttons.appendChild(button('Always allow', 'always'));
    buttons.appendChild(button(String(request.no || 'Deny'), 'deny', !request.question));
    box.appendChild(header);
    box.appendChild(description);
    box.appendChild(buttons);
    overlay.appendChild(box);
    overlay.addEventListener('mousedown', function (e) {
      if (e.target === overlay) finish('deny');
    });
    var onKey = function (e) {
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        finish('deny');
      }
    };
    document.addEventListener('keydown', onKey, true);
    document.body.appendChild(overlay);
    // Next frame, so the popup's own fade-in transition runs.
    requestAnimationFrame(function () {
      overlay.classList.add('active');
      allow.focus();
    });
  }

  listen('desktop:prompt', function (request) {
    if (!request || typeof request.id !== 'string') return;
    promptQueue.push(request);
    showNextPrompt();
  });

  // The webview's own permission callback cannot wait for the page, so
  // capture asks in the app first; Deny rejects here, exactly as the
  // browser would.
  var nav = typeof navigator === 'undefined' ? null : navigator;
  var media = nav && nav.mediaDevices;
  var wrapCapture = function (name, kindOf) {
    if (!media || typeof media[name] !== 'function') return;
    var original = media[name];
    var wrapped = function (constraints) {
      var self = this;
      var args = arguments;
      return invoke('desktop_permission_preflight', {kind: kindOf(constraints)}).then(function (answer) {
        if (answer !== 'allow') {
          throw new DOMException('Permission denied', 'NotAllowedError');
        }
        return original.apply(self, args);
      });
    };
    try {
      Object.defineProperty(media, name, {value: wrapped, writable: true, configurable: true});
    } catch (e) {}
  };
  wrapCapture('getUserMedia', function (c) {
    var audio = !!(c && c.audio);
    var video = !!(c && c.video);
    return audio && video ? 'audio-video' : video ? 'video' : 'audio';
  });
  wrapCapture('getDisplayMedia', function () { return 'screen'; });

  // ─── Paste files and screenshots (Linux) ────────────────────────────────
  // WebKitGTK's paste event carries no files: not a screenshot, not files
  // copied in the file manager. When a paste looks like one of those, the
  // shell reads the clipboard natively (src/clipboard.rs) and the paste is
  // re-dispatched at the same target with real Files, which the PWA's paste
  // handler attaches as it does in Electron. Text pastes are untouched.
  var SYNTHETIC = '__pyaiPaste';

  function pasteStamp() {
    var d = new Date();
    var two = function (n) { return (n < 10 ? '0' : '') + n; };
    return d.getFullYear() + '-' + two(d.getMonth() + 1) + '-' + two(d.getDate()) +
      ' at ' + two(d.getHours()) + '.' + two(d.getMinutes()) + '.' + two(d.getSeconds());
  }

  function hasFileItems(data) {
    if (!data) return false;
    if (data.files && data.files.length) return true;
    var items = data.items || [];
    for (var i = 0; i < items.length; i++) {
      if (items[i].kind === 'file') return true;
    }
    return false;
  }

  function clipboardTypes(data) {
    var types = (data && data.types) || [];
    var out = [];
    for (var i = 0; i < types.length; i++) out.push(String(types[i]).toLowerCase());
    return out;
  }

  function lines(text) {
    return String(text || '').split(/\r?\n/).map(function (l) { return l.trim(); })
      .filter(function (l) { return l && l.charAt(0) !== '#'; });
  }

  function readData(data, type) {
    try { return data.getData(type) || ''; } catch (e) { return ''; }
  }

  // Every line is a file:// URL or an absolute path: what a file manager puts
  // on the clipboard, never what a copied web link looks like.
  function allLocal(list) {
    return list.length > 0 && list.every(function (l) { return /^file:\/\//i.test(l) || l.charAt(0) === '/'; });
  }

  // Files copied in a file manager offer text/uri-list. WebKitGTK often
  // advertises that type but hides its payload (getData returns ""), so an
  // empty payload cannot rule files out: the shell is asked, and it offers
  // only real local files (clipboard.rs local_files), never web URLs.
  //   'files'   - readable uri-list (or plain text) of local files only
  //   'unknown' - uri-list payload hidden and no plain text says otherwise
  //   null      - no files here (a web link, or no uri-list at all)
  function copiedFiles(data, types) {
    if (types.indexOf('x-special/gnome-copied-files') !== -1) return 'files';
    if (types.indexOf('text/uri-list') === -1) return null;
    var uris = lines(readData(data, 'text/uri-list'));
    if (uris.length) return uris.every(function (l) { return /^file:\/\//i.test(l); }) ? 'files' : null;
    var plain = lines(readData(data, 'text/plain'));
    if (!plain.length) return 'unknown';
    return allLocal(plain) ? 'files' : null;
  }

  function onPaste(e) {
    if (e[SYNTHETIC] || !e.isTrusted) return;
    var data = e.clipboardData;
    if (hasFileItems(data)) return;
    var types = clipboardTypes(data);
    var files = copiedFiles(data, types);
    var image = types.some(function (t) { return t.indexOf('image/') === 0; });
    // Plain text / rich text / web links: nothing to attach.
    if (!files && !image && types.length) return;
    // Copied files would otherwise paste their paths as text. A hidden
    // payload with no plain text has nothing to insert, so it is left as is.
    if (files === 'files') {
      e.preventDefault();
      e.stopImmediatePropagation();
    }
    var target = e.target instanceof Node && e.target.isConnected ? e.target : document;
    invoke('desktop_clipboard_files', {stamp: pasteStamp()}).then(function (offered) {
      if (!offered || !offered.length) return;
      return Promise.all(offered.map(function (entry) {
        return invoke('desktop_clipboard_read', {id: entry.id}).then(function (bytes) {
          return new File([bytes], entry.name, {type: entry.type, lastModified: Date.now()});
        }, function () { return null; });
      })).then(function (list) {
        var transfer = new DataTransfer();
        list.forEach(function (file) { if (file) transfer.items.add(file); });
        if (!transfer.files.length) return;
        var event = new ClipboardEvent('paste', {clipboardData: transfer, bubbles: true, cancelable: true, composed: true});
        Object.defineProperty(event, SYNTHETIC, {value: true});
        // Older WebKit ignores clipboardData in the constructor.
        if (event.clipboardData !== transfer) {
          try { Object.defineProperty(event, 'clipboardData', {value: transfer}); } catch (err) {}
        }
        (target.isConnected === false ? document : target).dispatchEvent(event);
      });
    }).catch(function () {});
  }

  if (nav && (/Linux/.test(nav.platform || '') || /Linux/.test(nav.userAgent || ''))) {
    // Capture on window: runs before the PWA's own document listeners.
    window.addEventListener('paste', onPaste, true);
  }

  // Liveness heartbeat for the diagnostics log: if this thread hangs the
  // beats stop and the shell logs the gap. One rAF probe per beat tells a
  // wedged paint path from a hung script.
  var frameProbeSince = null;
  setInterval(function () {
    var visible = document.visibilityState === 'visible';
    var now = performance.now();
    invoke('diag_heartbeat', {
      visible: visible,
      frameWaitMs: frameProbeSince === null ? 0 : Math.round(now - frameProbeSince)
    }).catch(function () {});
    if (visible && frameProbeSince === null) {
      frameProbeSince = now;
      requestAnimationFrame(function () { frameProbeSince = null; });
    }
  }, 5000);
})();
