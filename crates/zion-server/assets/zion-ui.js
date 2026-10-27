/* Zion UI kit — the DOM builders every panel shares.
 *
 * Rules this module exists to enforce, once, so no panel can get them wrong:
 *
 *   1. Text is set with `textContent`. There is no `innerHTML` in this file and
 *      none is allowed in a panel: model output, provider names, file names and
 *      session titles are all untrusted.
 *   2. A panel always renders one of five states: loading, ready, empty, error,
 *      or unavailable. `panel()` gives every panel that shape so a blank box is
 *      never the result of a forgotten branch.
 *   3. Colour is semantic, never decorative. A red row means the thing failed or
 *      is not available; it is not used for emphasis.
 */
(function () {
  'use strict';

  function el(tag, cls, text) {
    var node = document.createElement(tag);
    if (cls) node.className = cls;
    if (text != null) node.textContent = String(text);
    return node;
  }

  function frag() { return document.createDocumentFragment(); }

  /** Clear a node without innerHTML. */
  function clear(node) {
    while (node && node.firstChild) node.removeChild(node.firstChild);
    return node;
  }

  function append(parent) {
    for (var i = 1; i < arguments.length; i++) {
      var child = arguments[i];
      if (child == null) continue;
      if (Array.isArray(child)) {
        for (var j = 0; j < child.length; j++) {
          if (child[j] != null) parent.appendChild(child[j]);
        }
      } else if (typeof child === 'string') {
        parent.appendChild(document.createTextNode(child));
      } else {
        parent.appendChild(child);
      }
    }
    return parent;
  }

  /* ------------------------------------------------------------------ *
   * formatting
   * ------------------------------------------------------------------ */

  var MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun',
                'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];

  /** Unix seconds → `HH:MM` local. Empty string when there is no value. */
  function clock(seconds) {
    if (!seconds) return '';
    var d = new Date(seconds * 1000);
    if (isNaN(d.getTime())) return '';
    return pad(d.getHours()) + ':' + pad(d.getMinutes());
  }

  /** Unix seconds → `12 Oct 14:33`. */
  function stamp(seconds) {
    if (!seconds) return '—';
    var d = new Date(seconds * 1000);
    if (isNaN(d.getTime())) return '—';
    return d.getDate() + ' ' + MONTHS[d.getMonth()] + ' ' + clock(seconds);
  }

  /** Unix seconds → relative age. `never` when absent. */
  function ago(seconds) {
    if (!seconds) return 'never';
    var delta = Math.max(0, Math.floor(Date.now() / 1000) - seconds);
    if (delta < 10) return 'just now';
    if (delta < 60) return delta + 's ago';
    if (delta < 3600) return Math.floor(delta / 60) + 'm ago';
    if (delta < 86400) return Math.floor(delta / 3600) + 'h ago';
    return Math.floor(delta / 86400) + 'd ago';
  }

  /** A countdown, for an approval's remaining life. */
  function countdown(seconds) {
    var value = Math.max(0, Math.floor(seconds || 0));
    if (value >= 60) {
      var minutes = Math.floor(value / 60);
      var rest = value % 60;
      return minutes + 'm ' + pad(rest) + 's';
    }
    return value + 's';
  }

  function pad(value) { return value < 10 ? '0' + value : String(value); }

  /** Bytes → `1.2 kB`. */
  function bytes(value) {
    if (value == null) return '—';
    var n = Number(value);
    if (!isFinite(n)) return '—';
    if (n < 1024) return n + ' B';
    if (n < 1024 * 1024) return (n / 1024).toFixed(1) + ' kB';
    if (n < 1024 * 1024 * 1024) return (n / (1024 * 1024)).toFixed(1) + ' MB';
    return (n / (1024 * 1024 * 1024)).toFixed(1) + ' GB';
  }

  function duration(ms) {
    if (ms == null) return '—';
    var n = Number(ms);
    if (!isFinite(n)) return '—';
    if (n < 1000) return Math.round(n) + ' ms';
    return (n / 1000).toFixed(n < 10000 ? 2 : 1) + ' s';
  }

  function tokens(value) {
    if (value == null) return '—';
    var n = Number(value);
    if (!isFinite(n)) return '—';
    if (n < 1000) return String(n);
    return (n / 1000).toFixed(n < 10000 ? 2 : 1) + 'k';
  }

  /** `null`/`undefined` → an explicit gap, never a zero. */
  function orGap(value, reason) {
    if (value == null) return reason ? '— (' + reason + ')' : '—';
    return String(value);
  }

  /* ------------------------------------------------------------------ *
   * panel states
   * ------------------------------------------------------------------ */

  function loading(host, what) {
    clear(host);
    host.className = 'pane-body';
    var box = el('div', 'state loading');
    box.appendChild(el('span', 'spinner'));
    box.appendChild(el('span', null, (what || 'Reading') + '…'));
    host.appendChild(box);
    return box;
  }

  function empty(host, what, hint) {
    clear(host);
    host.className = 'pane-body';
    var box = el('div', 'state empty');
    box.appendChild(el('div', 'state-title', what));
    if (hint) box.appendChild(el('div', 'state-hint', hint));
    host.appendChild(box);
    return box;
  }

  /**
   * A visible failure. `failure` is the result object from ZionApi, so the code
   * and the policy reason survive all the way to the screen.
   */
  function error(host, what, failure, onRetry) {
    clear(host);
    host.className = 'pane-body';
    var box = el('div', 'state error');
    box.appendChild(el('div', 'state-title', what));
    var detail = failure && failure.message ? failure.message : String(failure);
    box.appendChild(el('div', 'state-detail', detail));
    if (failure && failure.code) {
      box.appendChild(el('div', 'state-code', failure.code));
    }
    if (failure && failure.reason) {
      box.appendChild(el('div', 'state-reason', failure.reason));
    }
    if (onRetry) {
      var retry = el('button', 'btn small', 'Retry');
      retry.type = 'button';
      retry.addEventListener('click', onRetry);
      box.appendChild(retry);
    }
    host.appendChild(box);
    return box;
  }

  /** A feature that does not exist on this build. Distinct from a failure. */
  function unavailable(host, what, reason) {
    clear(host);
    host.className = 'pane-body';
    var box = el('div', 'state unavailable');
    box.appendChild(el('div', 'state-title', what));
    box.appendChild(el('div', 'state-detail', reason));
    host.appendChild(box);
    return box;
  }

  /* ------------------------------------------------------------------ *
   * rows and fields
   * ------------------------------------------------------------------ */

  /**
   * A label/value row.
   *
   * `options.state` is `ok`, `warn`, `bad`, or omitted. `options.title` is used
   * for the full value when it is clipped.
   */
  function row(label, value, options) {
    var opts = options || {};
    var node = el('div', 'row' + (opts.state ? ' ' + opts.state : ''));
    node.appendChild(el('span', 'row-label', label));
    var val = el('span', 'row-value');
    if (value == null) {
      val.textContent = '—';
      val.classList.add('gap');
    } else if (value instanceof Node) {
      val.appendChild(value);
    } else {
      val.textContent = String(value);
    }
    if (opts.title) val.title = opts.title;
    if (opts.mono !== false) val.classList.add('mono');
    node.appendChild(val);
    return node;
  }

  /** A row whose value is a control. */
  function controlRow(label, hint, control) {
    var node = el('div', 'row control');
    var text = el('div', 'row-text');
    text.appendChild(el('div', 'row-label', label));
    if (hint) text.appendChild(el('div', 'row-hint', hint));
    node.appendChild(text);
    var slot = el('div', 'row-control');
    if (control instanceof Node) slot.appendChild(control);
    else if (control != null) slot.textContent = String(control);
    node.appendChild(slot);
    return node;
  }

  function button(label, onClick, options) {
    var opts = options || {};
    var node = el('button', 'btn' + (opts.variant ? ' ' + opts.variant : ''), label);
    node.type = 'button';
    if (opts.title) node.title = opts.title;
    if (opts.disabled) node.disabled = true;
    if (onClick) node.addEventListener('click', onClick);
    return node;
  }

  function field(label, input, hint) {
    var wrap = el('label', 'field');
    wrap.appendChild(el('span', 'field-label', label));
    wrap.appendChild(input);
    if (hint) wrap.appendChild(el('span', 'field-hint', hint));
    return wrap;
  }

  function input(options) {
    var opts = options || {};
    var node = el('input', 'input');
    node.type = opts.type || 'text';
    if (opts.value != null) node.value = String(opts.value);
    if (opts.placeholder) node.placeholder = opts.placeholder;
    if (opts.maxLength) node.maxLength = opts.maxLength;
    if (opts.name) node.name = opts.name;
    if (opts.ariaLabel) node.setAttribute('aria-label', opts.ariaLabel);
    if (opts.readOnly) node.readOnly = true;
    if (opts.disabled) node.disabled = true;
    return node;
  }

  function select(options, values, selected) {
    var node = el('select', 'input');
    for (var i = 0; i < values.length; i++) {
      var value = values[i];
      var opt = el('option', null, value.label != null ? value.label : value);
      opt.value = value.value != null ? value.value : value;
      if (opt.value === selected) opt.selected = true;
      node.appendChild(opt);
    }
    if (options && options.ariaLabel) node.setAttribute('aria-label', options.ariaLabel);
    return node;
  }

  function section(title, hint) {
    var node = el('section', 'group');
    var head = el('header', 'group-head');
    head.appendChild(el('h3', 'group-title', title));
    if (hint) head.appendChild(el('p', 'group-hint', hint));
    node.appendChild(head);
    return node;
  }

  function badge(text, state) {
    return el('span', 'badge' + (state ? ' ' + state : ''), text);
  }

  function pill(text, state) {
    return el('span', 'pill' + (state ? ' ' + state : ''), text);
  }

  function code(text) {
    return el('code', 'inline-code', text);
  }

  function pre(text) {
    return el('pre', 'block-code', text);
  }

  /** A coloured dot for a tag, with the tag name available on hover. */
  function tagDot(tag) {
    var dot = el('span', 'tag-dot color-' + (tag.color || 'gray'));
    dot.title = tag.name || '';
    dot.setAttribute('aria-label', tag.name || 'tag');
    dot.setAttribute('role', 'img');
    return dot;
  }

  /* ------------------------------------------------------------------ *
   * keyboard and focus helpers
   * ------------------------------------------------------------------ */

  /** Roving tabindex over a list of tab buttons. */
  function tabKeys(container, selector) {
    container.addEventListener('keydown', function (event) {
      var tabs = Array.prototype.slice.call(container.querySelectorAll(selector));
      if (!tabs.length) return;
      var index = tabs.indexOf(document.activeElement);
      if (index < 0) return;
      var next = index;
      if (event.key === 'ArrowRight' || event.key === 'ArrowDown') {
        next = (index + 1) % tabs.length;
      } else if (event.key === 'ArrowLeft' || event.key === 'ArrowUp') {
        next = (index - 1 + tabs.length) % tabs.length;
      } else if (event.key === 'Home') {
        next = 0;
      } else if (event.key === 'End') {
        next = tabs.length - 1;
      } else {
        return;
      }
      event.preventDefault();
      tabs[next].focus();
      tabs[next].click();
    });
  }

  window.ZionUi = {
    el: el,
    frag: frag,
    clear: clear,
    append: append,
    clock: clock,
    stamp: stamp,
    ago: ago,
    countdown: countdown,
    bytes: bytes,
    duration: duration,
    tokens: tokens,
    orGap: orGap,
    loading: loading,
    empty: empty,
    error: error,
    unavailable: unavailable,
    row: row,
    controlRow: controlRow,
    button: button,
    field: field,
    input: input,
    select: select,
    section: section,
    badge: badge,
    pill: pill,
    code: code,
    pre: pre,
    tagDot: tagDot,
    tabKeys: tabKeys
  };
})();
