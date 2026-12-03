// Shared helpers of the Matchday frames. The frame CSP is `script-src 'self'`, so there are no
// inline scripts, and `connect-src 'none'`: data only arrives through `tuliprox.rpc`.
// Everything from the API is written with textContent, never innerHTML.
(function () {
  'use strict';

  var tuliprox = window.tuliprox;

  function el(tag, attrs, children) {
    var node = document.createElement(tag);
    Object.keys(attrs || {}).forEach(function (name) {
      var value = attrs[name];
      if (value === null || value === undefined || value === false) return;
      if (name === 'text') node.textContent = String(value);
      else if (name === 'class') node.className = String(value);
      else if (name === 'value') node.value = String(value);
      else node.setAttribute(name, String(value));
    });
    (children || []).forEach(function (child) {
      if (child) node.appendChild(child);
    });
    return node;
  }

  function clear(node) {
    while (node.firstChild) node.removeChild(node.firstChild);
  }

  function text(value) {
    return document.createTextNode(value === null || value === undefined ? '' : String(value));
  }

  // Unix seconds in the frame's locale. The time zone is the browser's unless the rpc answer
  // named the plugin's time zone; an unknown zone falls back to UTC and then to an ISO label.
  function formatTime(unix, timeZone) {
    if (typeof unix !== 'number' || !isFinite(unix)) return '';
    var date = new Date(unix * 1000);
    var options = { dateStyle: 'medium', timeStyle: 'short' };
    if (timeZone) options.timeZone = timeZone;
    try {
      return date.toLocaleString(tuliprox.locale, options);
    } catch (ignored) {
      try {
        return date.toLocaleString(tuliprox.locale, { dateStyle: 'medium', timeStyle: 'short', timeZone: 'UTC' }) + ' UTC';
      } catch (again) {
        return date.toISOString().replace('T', ' ').slice(0, 16) + ' UTC';
      }
    }
  }

  function describeError(error) {
    if (error && typeof error === 'object' && 'error' in error) return String(error.error);
    return String(error);
  }

  window.matchdayCommon = {
    el: el,
    clear: clear,
    text: text,
    formatTime: formatTime,
    describeError: describeError
  };
})();
