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

  // macOS WKWebView has no Web Notifications API. Give the page one that
  // shows a native notification through the shell, which applies the same
  // 'notifications' permission policy as everywhere else.
  if (typeof window.Notification === 'undefined') {
    var permission = 'default';
    var Shim = function (title, options) {
      this.title = String(title);
      this.body = options && options.body ? String(options.body) : '';
      this.onclick = null;
      this.onclose = null;
      invoke('desktop_notify', {title: this.title, body: this.body}).catch(function () {});
    };
    Shim.prototype.close = function () {};
    Shim.prototype.addEventListener = function () {};
    Shim.prototype.removeEventListener = function () {};
    Object.defineProperty(Shim, 'permission', {get: function () { return permission; }});
    Shim.requestPermission = function (callback) {
      return invoke('desktop_notify_permission').then(function (result) {
        permission = result;
        if (typeof callback === 'function') callback(result);
        return result;
      });
    };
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
