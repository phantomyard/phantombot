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
