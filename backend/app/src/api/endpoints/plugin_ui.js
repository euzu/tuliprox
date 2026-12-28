/* tuliprox plugin frame UI kit: web UI classes, styled by _sdk/ui.css. */
(function () {
  'use strict';

  if (window.tuliproxUi) {
    return;
  }

  var ICONS = {"Search":"M15.5 14h-.79l-.28-.27C15.41 12.59 16 11.11 16 9.5 16 5.91 13.09 3 9.5 3S3 5.91 3 9.5 5.91 16 9.5 16c1.61 0 3.09-.59 4.23-1.57l.27.28v.79l5 4.99L20.49 19l-4.99-5zm-6 0C7.01 14 5 11.99 5 9.5S7.01 5 9.5 5 14 7.01 14 9.5 11.99 14 9.5 14z","Refresh":"M17.65 6.35C16.2 4.9 14.21 4 12 4c-4.42 0-7.99 3.58-7.99 8s3.57 8 7.99 8c3.73 0 6.84-2.55 7.73-6h-2.08c-.82 2.33-3.04 4-5.65 4-3.31 0-6-2.69-6-6s2.69-6 6-6c1.66 0 3.14.69 4.22 1.78L13 11h7V4l-2.35 2.35z","Delete":"M 4.1422511,6.2868364 H 2.7137817 a 0.7142347,0.7142347 0 0 1 0,-1.4284691 H 8.4276589 V 2.7142341 A 0.7142347,0.7142347 0 0 1 9.1418939,2 h 5.7138771 a 0.7142347,0.7142347 0 0 1 0.714235,0.7142341 v 2.1441332 h 5.713877 a 0.7142347,0.7142347 0 1 1 0,1.4284691 H 19.855414 V 21.285765 A 0.7142347,0.7142347 0 0 1 19.141179,22 H 4.8564857 A 0.7142347,0.7142347 0 0 1 4.1422511,21.285765 Z M 14.141537,4.8583673 v -1.42847 H 9.8561289 v 1.42847 z M 5.5707207,20.571531 H 18.426945 V 6.2868364 H 5.5707207 Z M 9.8561289,17.714592 A 0.7142347,0.7142347 0 0 1 9.1418939,17.000357 V 9.8580104 a 0.7142347,0.7142347 0 0 1 1.4284691,0 v 7.1423466 a 0.7142347,0.7142347 0 0 1 -0.7142341,0.714235 z m 4.2854081,0 A 0.7142347,0.7142347 0 0 1 13.427302,17.000357 V 9.8580104 a 0.7142347,0.7142347 0 0 1 1.428469,0 v 7.1423466 a 0.7142347,0.7142347 0 0 1 -0.714234,0.714235 z","Edit":"M3 17.25V21h3.75L17.81 9.94l-3.75-3.75zM20.71 7.04c.39-.39.39-1.02 0-1.41l-2.34-2.34a.996.996 0 0 0-1.41 0l-1.83 1.83 3.75 3.75z","Add":"M13 7h-2v4H7v2h4v4h2v-4h4v-2h-4V7zm-1-5C6.48 2 2 6.48 2 12s4.48 10 10 10 10-4.48 10-10S17.52 2 12 2zm0 18c-4.41 0-8-3.59-8-8s3.59-8 8-8 8 3.59 8 8-3.59 8-8 8z","Settings":"M19.14 12.94c.04-.3.06-.61.06-.94 0-.32-.02-.64-.07-.94l2.03-1.58c.18-.14.23-.41.12-.61l-1.92-3.32c-.12-.22-.37-.29-.59-.22l-2.39.96c-.5-.38-1.03-.7-1.62-.94l-.36-2.54c-.04-.24-.24-.41-.48-.41h-3.84c-.24 0-.43.17-.47.41l-.36 2.54c-.59.24-1.13.57-1.62.94l-2.39-.96c-.22-.08-.47 0-.59.22L2.74 8.87c-.12.21-.08.47.12.61l2.03 1.58c-.05.3-.09.63-.09.94s.02.64.07.94l-2.03 1.58c-.18.14-.23.41-.12.61l1.92 3.32c.12.22.37.29.59.22l2.39-.96c.5.38 1.03.7 1.62.94l.36 2.54c.05.24.24.41.48.41h3.84c.24 0 .44-.17.47-.41l.36-2.54c.59-.24 1.13-.56 1.62-.94l2.39.96c.22.08.47 0 .59-.22l1.92-3.32c.12-.22.07-.47-.12-.61zM12 15.6c-1.98 0-3.6-1.62-3.6-3.6s1.62-3.6 3.6-3.6 3.6 1.62 3.6 3.6-1.62 3.6-3.6 3.6","Warn":"M12 5.99 19.53 19H4.47zM12 2 1 21h22zm1 14h-2v2h2zm0-6h-2v4h2z","Help":"M11 18h2v-2h-2zm1-16C6.48 2 2 6.48 2 12s4.48 10 10 10 10-4.48 10-10S17.52 2 12 2m0 18c-4.41 0-8-3.59-8-8s3.59-8 8-8 8 3.59 8 8-3.59 8-8 8m0-14c-2.21 0-4 1.79-4 4h2c0-1.1.9-2 2-2s2 .9 2 2c0 2-3 1.75-3 5h2c0-2.25 3-2.5 3-5 0-2.21-1.79-4-4-4","PlayArrow":"M 2,3.5077234 C 2,2.3622575 3.3299194,1.6369741 4.4176398,2.1882965 L 21.15403,10.681605 a 1.6315805,1.5054313 0 0 1 0,2.638854 L 4.4176398,21.813768 A 1.6315805,1.5054313 0 0 1 2,20.494341 Z","Pause":"M6 19h4V5H6v14zm8-14v14h4V5h-4z","Clipboard":"M19 2h-4.18C14.4.84 13.3 0 12 0S9.6.84 9.18 2H5c-1.1 0-2 .9-2 2v16c0 1.1.9 2 2 2h14c1.1 0 2-.9 2-2V4c0-1.1-.9-2-2-2m-7 0c.55 0 1 .45 1 1s-.45 1-1 1-1-.45-1-1 .45-1 1-1m7 18H5V4h2v3h10V4h2z","Download":"M5 20h14v-2H5v2zM19 9h-4V3H9v6H5l7 7 7-7z","Save":"M17 3H5c-1.11 0-2 .9-2 2v14c0 1.1.89 2 2 2h14c1.1 0 2-.9 2-2V7zm2 16H5V5h11.17L19 7.83zm-7-7c-1.66 0-3 1.34-3 3s1.34 3 3 3 3-1.34 3-3-1.34-3-3-3M6 6h9v4H6z","Copy":"M16 1H4c-1.1 0-2 .9-2 2v14h2V3h12V1zm3 4H8c-1.1 0-2 .9-2 2v14c0 1.1.9 2 2 2h11c1.1 0 2-.9 2-2V7c0-1.1-.9-2-2-2zm0 16H8V7h11v14z","Star":"M12 17.27L18.18 21l-1.64-7.03L22 9.24l-7.19-.61L12 2 9.19 8.63 2 9.24l5.46 4.73L5.82 21z","Calendar":"M19 4h-1V2h-2v2H8V2H6v2H5c-1.11 0-1.99.9-1.99 2L3 20c0 1.1.89 2 2 2h14c1.1 0 2-.9 2-2V6c0-1.1-.9-2-2-2m0 16H5V10h14zM9 14H7v-2h2zm4 0h-2v-2h2zm4 0h-2v-2h2zm-8 4H7v-2h2zm4 0h-2v-2h2zm4 0h-2v-2h2z","Clock":"M11.99 2C6.47 2 2 6.48 2 12s4.47 10 9.99 10C17.52 22 22 17.52 22 12S17.52 2 11.99 2M12 20c-4.42 0-8-3.58-8-8s3.58-8 8-8 8 3.58 8 8-3.58 8-8 8m.5-13H11v6l5.25 3.15.75-1.23-4.5-2.67z","User":"M12 12c2.21 0 4-1.79 4-4s-1.79-4-4-4-4 1.79-4 4 1.79 4 4 4zm0 2c-2.67 0-8 1.34-8 4v2h16v-2c0-2.66-5.33-4-8-4z","Link":"M19 19H5V5h7V3H5c-1.11 0-2 .9-2 2v14c0 1.1.89 2 2 2h14c1.1 0 2-.9 2-2v-7h-2zM14 3v2h3.59l-9.83 9.83 1.41 1.41L19 6.41V10h2V3z","Popup":"M12 8c1.1 0 2-.9 2-2s-.9-2-2-2-2 .9-2 2 .9 2 2 2m0 2c-1.1 0-2 .9-2 2s.9 2 2 2 2-.9 2-2-.9-2-2-2m0 6c-1.1 0-2 .9-2 2s.9 2 2 2 2-.9 2-2-.9-2-2-2","ChevronDown":"M16.59 8.59 12 13.17 7.41 8.59 6 10l6 6 6-6z","ArrowDown":"m7 10 5 5 5-5z","CheckMark":"M9 16.17 4.83 12l-1.42 1.41L9 19 21 7l-1.41-1.41z","Error":"M12 2C6.48 2 2 6.48 2 12s4.48 10 10 10 10-4.48 10-10S17.52 2 12 2zm1 15h-2v-2h2v2zm0-4h-2V7h2v6z"};

  var ICON_ALIASES = { Menu: 'Popup', QuestionMark: 'Help', Trash: 'Delete', Remove: 'Delete' };

  var sequence = 0;
  function nextId(prefix) { sequence += 1; return prefix + '-' + sequence; }

  function iconDef(name) {
    if (typeof name !== 'string' || name === '') return null;
    var def = Object.prototype.hasOwnProperty.call(ICONS, name) ? ICONS[name] : ICONS[ICON_ALIASES[name]];
    if (def === undefined || def === null) return null;
    return typeof def === 'string' ? { viewBox: '0 0 24 24', path: def } : { viewBox: def[0], path: def[1] };
  }

  function drawIcon(svg, name) {
    clear(svg);
    var def = iconDef(name);
    svg.setAttribute('viewBox', def ? def.viewBox : '0 0 24 24');
    if (def) {
      var path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
      path.setAttribute('d', def.path);
      svg.appendChild(path);
    }
  }

  function svgIcon(name) {
    var svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
    [['class', 'svg-icon icon-' + name], ['fill', 'inherit'], ['focusable', 'false'], ['aria-hidden', 'true'], ['data-testid', name]].forEach((pair) => svg.setAttribute(pair[0], pair[1]));
    drawIcon(svg, name);
    return svg;
  }

  function el(tag, cls, text) {
    var node = document.createElement(tag);
    if (cls) node.className = cls;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function clear(node) { while (node.firstChild) node.removeChild(node.firstChild); }

  function syncBool(element, name, value) {
    if (value) element.setAttribute(name, ''); else element.removeAttribute(name);
  }

  function copyAttr(host, target, name) {
    if (host.hasAttribute(name)) target.setAttribute(name, host.getAttribute(name));
    else target.removeAttribute(name);
  }

  function strProp(name) {
    return {
      configurable: true,
      get: function () { return this.getAttribute(name) || ''; },
      set: function (v) { this.setAttribute(name, v == null ? '' : String(v)); }
    };
  }
  function boolProp(name, after) {
    return {
      configurable: true,
      get: function () { return this.hasAttribute(name); },
      set: function (v) { syncBool(this, name, Boolean(v)); if (after) after.call(this); }
    };
  }
  // A click on a disabled button reaches its host element, and click() on the host too.
  function blockDisabledClicks(host) {
    host.addEventListener('click', (event) => {
      if (host.hasAttribute('disabled')) { event.preventDefault(); event.stopImmediatePropagation(); }
    }, true);
  }
  // focus() on the element goes to the control inside.
  function focusTarget(ctor, name) {
    ctor.prototype.focus = function (options) { if (this[name]) this[name].focus(options); };
  }
  function props(ctor, defs) { Object.defineProperties(ctor.prototype, defs); }

  function registerIcon(name, def) {
    if (typeof name !== 'string' || name === '' || !def || typeof def.path !== 'string' || def.path === '') return;
    var viewBox = typeof def.viewBox === 'string' && def.viewBox !== '' ? def.viewBox : '0 0 24 24';
    ICONS[name] = viewBox === '0 0 24 24' ? def.path : [viewBox, def.path];
    // Elements that are on the page already show the icon too.
    document.querySelectorAll('svg.svg-icon').forEach((svg) => {
      if (svg.getAttribute('data-testid') === name) drawIcon(svg, name);
    });
  }


  class TpButton extends HTMLElement {
    static get observedAttributes() { return ['label', 'icon', 'variant', 'disabled', 'aria-label', 'name']; }
    constructor() { super(); this._button = null; this._text = ''; this._observer = null; blockDisabledClicks(this); }
    attributeChangedCallback() { if (this._button) this._sync(); }
    connectedCallback() {
      if (!this._button) {
        this._button = el('button');
        this._takeText();
      }
      // The parser or a script can add the text after the element.
      this._observer = new MutationObserver(() => this._takeText());
      this._observer.observe(this, { childList: true, characterData: true, subtree: true });
    }
    disconnectedCallback() { if (this._observer) { this._observer.disconnect(); this._observer = null; } }
    _takeText() {
      var text = '';
      var found = false;
      Array.prototype.slice.call(this.childNodes).forEach((node) => {
        if (node === this._button) return;
        found = true;
        text += node.textContent || '';
        this.removeChild(node);
      });
      if (this._button.parentNode !== this) this.appendChild(this._button);
      else if (!found) return;
      if (text.trim()) this._text = text.trim();
      this._sync();
    }
    _sync() {
      var b = this._button;
      var variant = this.variant;
      b.className = 'tp__text-button' + (variant === 'primary' || variant === 'secondary' ? ' ' + variant : '') + (this.disabled ? ' disabled' : '');
      // The sandbox of the frame blocks form submits.
      b.type = 'button';
      b.disabled = this.disabled;
      copyAttr(this, b, 'name');
      copyAttr(this, b, 'aria-label');
      clear(b);
      if (this.icon) b.appendChild(svgIcon(this.icon));
      b.appendChild(el('span', '', this.label));
    }
  }
  props(TpButton, {
    label: { configurable: true, get: function () { return this.hasAttribute('label') ? this.getAttribute('label') : this._text; }, set: function (v) { this.setAttribute('label', v == null ? '' : String(v)); } },
    icon: strProp('icon'), variant: strProp('variant'), disabled: boolProp('disabled')
  });

  class TpIconButton extends HTMLElement {
    static get observedAttributes() { return ['icon', 'label', 'aria-label', 'disabled', 'variant', 'name']; }
    constructor() { super(); this._button = null; blockDisabledClicks(this); }
    attributeChangedCallback() { if (this._button) this._sync(); }
    connectedCallback() {
      if (this._button) return;
      this._button = el('button');
      this._button.type = 'button';
      clear(this);
      this.appendChild(this._button);
      this._sync();
    }
    _sync() {
      var b = this._button;
      var rm = this.icon === 'Delete' || this.icon === 'Trash' || this.icon === 'Remove';
      b.className = 'tp__icon-button' + (rm ? ' tp__icon-button__remove' : '') + (this.variant === 'primary' || this.variant === 'secondary' ? ' ' + this.variant : '');
      b.disabled = this.disabled;
      if (this.label) b.setAttribute('aria-label', this.label); else b.removeAttribute('aria-label');
      copyAttr(this, b, 'name');
      clear(b);
      if (this.icon) b.appendChild(svgIcon(this.icon));
    }
  }
  props(TpIconButton, {
    label: { configurable: true, get: function () { return this.getAttribute('label') || this.getAttribute('aria-label') || this.icon; }, set: function (v) { this.setAttribute('label', v == null ? '' : String(v)); } },
    icon: strProp('icon'), variant: strProp('variant'), disabled: boolProp('disabled')
  });

  class TpCheckbox extends HTMLElement {
    static get observedAttributes() { return ['label', 'checked', 'disabled', 'aria-label', 'name']; }
    constructor() { super(); this._input = null; this._labelEl = null; this._textEl = null; this._checked = null; }
    get checked() { return this._input ? this._input.checked : this._checked === null ? this.hasAttribute('checked') : this._checked; }
    set checked(v) {
      this._checked = Boolean(v);
      if (this._input) { this._input.checked = Boolean(v); this._syncClass(); }
    }
    attributeChangedCallback(name, oldValue, newValue) {
      if (name === 'checked') {
        if (this._input) this._input.defaultChecked = newValue !== null;
        this.checked = newValue !== null;
        return;
      }
      if (!this._input) return;
      if (name === 'disabled') this._input.disabled = newValue !== null;
      else if (name === 'label') { this._textEl.textContent = this.label; this._textEl.hidden = !this.label; }
      else if (name === 'name' || name === 'aria-label') copyAttr(this, this._input, name);
    }
    connectedCallback() {
      if (this._input) return;
      var label = el('label', 'tp__checkbox');
      var input = el('input', 'tp__checkbox__input');
      input.type = 'checkbox';
      input.defaultChecked = this.hasAttribute('checked');
      input.checked = this.checked;
      input.disabled = this.hasAttribute('disabled');
      copyAttr(this, input, 'name');
      copyAttr(this, input, 'aria-label');
      input.addEventListener('change', () => this._syncClass());
      var box = el('span', 'tp__checkbox__box');
      box.setAttribute('aria-hidden', 'true');
      this._textEl = el('span', '', this.label);
      this._textEl.hidden = !this.label;
      label.appendChild(input);
      label.appendChild(box);
      label.appendChild(this._textEl);
      clear(this);
      this.appendChild(label);
      this._input = input;
      this._labelEl = label;
      this._syncClass();
    }
    _syncClass() {
      if (this._labelEl) this._labelEl.className = 'tp__checkbox' + (this._input.checked ? ' tp__checkbox--checked' : '');
    }
  }
  props(TpCheckbox, { label: strProp('label'), disabled: boolProp('disabled', function () { if (this._input) this._input.disabled = this.hasAttribute('disabled'); }) });

  // A form reset sets the inner checkbox after the event, without a change event.
  document.addEventListener('reset', (event) => {
    setTimeout(() => {
      // Not form.elements: a field with that name would hide it.
      document.querySelectorAll('tp-checkbox').forEach((host) => {
        if (host._input && host._input.form === event.target) host._syncClass();
      });
    }, 0);
  }, true);

  function syncField(host, root, labelEl, errorEl, control, base) {
    var required = host.hasAttribute('required');
    var hasError = host.hasAttribute('error');
    root.className = base + (required ? ' tp__input--required' : '') + (hasError ? ' tp__input--error' : '');
    var label = host.getAttribute('label') || '';
    labelEl.textContent = label;
    labelEl.hidden = !label;
    if (required) control.setAttribute('aria-required', 'true'); else control.removeAttribute('aria-required');
    if (hasError) {
      errorEl.textContent = host.getAttribute('error');
      errorEl.hidden = false;
      control.setAttribute('aria-invalid', 'true');
      control.setAttribute('aria-describedby', errorEl.id);
    } else {
      errorEl.textContent = '';
      errorEl.hidden = true;
      control.removeAttribute('aria-invalid');
      control.removeAttribute('aria-describedby');
    }
    return label;
  }

  class TpInput extends HTMLElement {
    static get observedAttributes() { return ['label', 'type', 'placeholder', 'error', 'required', 'disabled', 'icon', 'value', 'name', 'aria-label', 'min', 'max', 'step', 'maxlength', 'readonly']; }
    constructor() {
      super();
      this._root = null; this._wrapper = null; this._input = null;
      this._labelEl = null; this._errorEl = null; this._iconEl = null;
      this._value = ''; this._inputId = nextId('tp-input');
    }
    get value() { return this._input ? this._input.value : this._value; }
    set value(v) {
      this._value = v == null ? '' : String(v);
      if (this._input) this._input.value = this._value;
    }
    attributeChangedCallback(name, oldValue, newValue) {
      if (name === 'value') {
        if (this._input) this._input.defaultValue = newValue === null ? '' : newValue;
        this.value = newValue;
      } else if (this._input) this._sync();
    }
    connectedCallback() {
      if (this._input) return;
      this._root = el('div', 'tp__input');
      this._labelEl = el('label', '', '');
      this._labelEl.htmlFor = this._inputId;
      this._labelEl.hidden = true;
      this._wrapper = el('div', 'tp__input-wrapper');
      var input = el('input');
      input.id = this._inputId;
      input.autocomplete = 'off';
      this._wrapper.appendChild(input);
      this._errorEl = el('span', 'tp__input-error', '');
      this._errorEl.id = this._inputId + '-error';
      this._errorEl.setAttribute('role', 'alert');
      this._errorEl.hidden = true;
      this._root.appendChild(this._labelEl);
      this._root.appendChild(this._wrapper);
      this._root.appendChild(this._errorEl);
      clear(this);
      this.appendChild(this._root);
      this._input = input;
      this._sync();
      input.defaultValue = this.getAttribute('value') || '';
      input.value = this._value;
    }
    _sync() {
      var label = syncField(this, this._root, this._labelEl, this._errorEl, this._input, 'tp__input');
      var required = this.hasAttribute('required');
      var input = this._input;
      var type = this.getAttribute('type') || 'text';
      if (input.type !== type) input.type = type;
      input.placeholder = this.getAttribute('placeholder') || '';
      ['name', 'min', 'max', 'step', 'maxlength', 'readonly'].forEach((name) => copyAttr(this, input, name));
      if (this._iconEl) { this._iconEl.remove(); this._iconEl = null; }
      if (this.icon) this._iconEl = this._wrapper.insertBefore(svgIcon(this.icon), input);
      input.disabled = this.hasAttribute('disabled');
      input.required = required;
      var ariaLabel = label ? '' : this.getAttribute('aria-label') || '';
      if (ariaLabel) input.setAttribute('aria-label', ariaLabel); else input.removeAttribute('aria-label');
    }
  }
  props(TpInput, {
    label: strProp('label'), icon: strProp('icon'),
    disabled: boolProp('disabled', function () { if (this._input) this._input.disabled = this.hasAttribute('disabled'); }),
    required: boolProp('required', function () { if (this._input) this._input.required = this.hasAttribute('required'); })
  });

  function hasOption(nodes) {
    for (var i = 0; i < nodes.length; i += 1) if (nodes[i].nodeType === 1 && nodes[i].nodeName === 'OPTION') return true;
    return false;
  }

  class TpSelect extends HTMLElement {
    static formAssociated = true;
    static get observedAttributes() { return ['label', 'value', 'error', 'required', 'disabled', 'icon', 'searchable', 'aria-label', 'name']; }
    constructor() {
      super();
      this._root = null; this._wrapper = null; this._combo = null; this._selectedEl = null;
      this._labelEl = null; this._errorEl = null; this._popup = null; this._list = null; this._search = null;
      this._optionsProp = null; this._value = null; this._open = false; this._built = false; this._touched = false;
      this._selectId = nextId('tp-select');
      this._listboxId = this._selectId + '-listbox';
      this._observer = null; this._internals = null;
      try { if (typeof this.attachInternals === 'function') this._internals = this.attachInternals(); } catch (ignored) { this._internals = null; }
      this._docClick = (event) => {
        if (!this._open) return;
        var target = event.target;
        if (target && (this._popup.contains(target) || this._wrapper.contains(target))) return;
        this._close(false);
      };
      this._winResize = () => { if (this._open) this._close(false); };
      // The list has a fixed place, so it follows the field when the page scrolls.
      this._winScroll = (event) => { if (this._open && !this._popup.contains(event.target)) this._place(); };
    }
    // Returns '' when no option matches, also with an empty list; _value keeps the choice until matching options arrive.
    get value() {
      if (this._value === null) return '';
      var options = this._optionsNow();
      return options.some((option) => option.value === this._value) ? this._value : '';
    }
    set value(v) {
      this._value = v == null ? '' : String(v);
      this._touched = true;
      if (this._built) { this._syncVal(); if (this._open) this._renderList(this._search.value); }
    }
    get options() { return this._optionsNow(); }
    set options(list) {
      this._optionsProp = Array.isArray(list) ? list.slice() : null;
      if (!this._touched) this._value = this._initValue(this._optionsNow());
      if (this._built) { this._syncVal(); if (this._open) this._renderList(''); }
    }
    attributeChangedCallback(name, oldValue, newValue) {
      if (name === 'value') {
        this._value = newValue === null ? '' : newValue;
        if (this._built) this._syncVal();
        return;
      }
      if (this._built) this._sync();
    }
    connectedCallback() {
      if (!this._built) this._build();
      this._observer = new MutationObserver((mutations) => {
        var touched = mutations.some((mutation) => hasOption(mutation.addedNodes) || hasOption(mutation.removedNodes)
          || this._isOption(mutation.type === 'characterData' ? mutation.target.parentNode : mutation.target));
        if (touched && !this._optionsProp) {
          if (!this._touched) this._value = this._initValue(this._domOpts());
          this._syncVal();
          if (this._open) this._renderList(this._search.value);
        }
      });
      this._observer.observe(this, { childList: true, subtree: true, characterData: true, attributes: true, attributeFilter: ['disabled', 'label', 'value'] });
    }
    _isOption(node) { return Boolean(node) && node.nodeName === 'OPTION' && node.parentNode === this; }
    disconnectedCallback() {
      if (this._open) this._close(false);
      if (this._observer) { this._observer.disconnect(); this._observer = null; }
    }
    formResetCallback() {
      this._touched = false;
      this._value = this._initValue(this._optionsNow());
      if (this._built) this._syncVal();
    }
    _normOpts(list) {
      var out = [];
      (list || []).forEach((entry) => {
        if (entry === null || entry === undefined) return;
        if (typeof entry === 'string' || typeof entry === 'number') out.push({ value: String(entry), label: String(entry), disabled: false });
        else if (typeof entry === 'object') {
          var label = entry.label == null ? String(entry.value) : String(entry.label);
          out.push({ value: entry.value == null ? label : String(entry.value), label: label, disabled: Boolean(entry.disabled) });
        }
      });
      return out;
    }
    _domOpts() {
      var out = [];
      for (var i = 0; i < this.children.length; i += 1) {
        var child = this.children[i];
        if (child.nodeName !== 'OPTION') continue;
        var text = (child.textContent || '').trim();
        out.push({ value: child.hasAttribute('value') ? child.getAttribute('value') : text, label: child.label || text, disabled: Boolean(child.disabled) });
      }
      return out;
    }
    _optionsNow() { return this._optionsProp ? this._normOpts(this._optionsProp) : this._domOpts(); }
    _initValue(options) {
      if (this.hasAttribute('value')) return this.getAttribute('value');
      if (!this._optionsProp) {
        for (var i = 0; i < this.children.length; i += 1) {
          var child = this.children[i];
          if (child.nodeName === 'OPTION' && child.hasAttribute('selected')) return child.hasAttribute('value') ? child.getAttribute('value') : (child.textContent || '').trim();
        }
      }
      return options.length ? options[0].value : '';
    }
    _build() {
      this._root = el('div', 'tp__select');
      this._labelEl = el('label', '', '');
      this._labelEl.id = this._selectId + '-label';
      this._labelEl.hidden = true;
      this._wrapper = el('div', 'tp__select-wrapper');
      this._selectedEl = el('div', 'tp__select__selected');
      this._selectedEl.id = this._selectId + '-selected';
      this._combo = el('button', 'tp__icon-button');
      this._combo.type = 'button';
      this._combo.id = this._selectId + '-button';
      this._combo.setAttribute('role', 'combobox');
      this._combo.setAttribute('aria-haspopup', 'listbox');
      this._combo.setAttribute('aria-expanded', 'false');
      this._combo.setAttribute('aria-controls', this._listboxId);
      this._combo.addEventListener('click', () => {
        if (this.hasAttribute('disabled')) return;
        if (this._open) this._close(true); else this._openPopup(false);
      });
      this._combo.addEventListener('keydown', (event) => this._comboKeydown(event));
      this._wrapper.appendChild(this._selectedEl);
      this._wrapper.appendChild(this._combo);
      this._wrapper.addEventListener('click', (event) => {
        if (this.hasAttribute('disabled') || this._combo.contains(event.target)) return;
        this._combo.click();
      });
      this._popup = el('div', 'tp__popup-menu tp__popup-menu--select tp__popup-menu--match-anchor hidden');
      // The top layer: no parent clips or moves the list there, not even a dialog.
      this._popup.setAttribute('popover', 'manual');
      var header = el('div', 'tp__popup-menu__header');
      this._search = el('input');
      this._search.type = 'search';
      this._search.addEventListener('input', (event) => { event.stopPropagation(); this._renderList(this._search.value); this._place(); });
      this._search.addEventListener('change', (event) => event.stopPropagation());
      header.appendChild(this._search);
      header.hidden = true;
      this._searchHead = header;
      this._list = el('ul', '');
      this._list.id = this._listboxId;
      this._list.setAttribute('role', 'listbox');
      this._popup.appendChild(header);
      this._popup.appendChild(this._list);
      this._popup.addEventListener('keydown', (event) => this._popupKeys(event));
      this._errorEl = el('span', 'tp__input-error', '');
      this._errorEl.id = this._selectId + '-error';
      this._errorEl.setAttribute('role', 'alert');
      this._errorEl.hidden = true;
      this._root.appendChild(this._labelEl);
      this._root.appendChild(this._wrapper);
      this._root.appendChild(this._popup);
      this._root.appendChild(this._errorEl);
      var existing = [];
      for (var i = 0; i < this.childNodes.length; i += 1) existing.push(this.childNodes[i]);
      clear(this);
      existing.forEach((node) => this.appendChild(node));
      this.appendChild(this._root);
      this._built = true;
      // The browser puts the focus on the element when its value is missing.
      if (!this.hasAttribute('tabindex')) this.setAttribute('tabindex', '-1');
      this.addEventListener('focus', () => this._combo.focus());
      if (this._value === null) this._value = this._initValue(this._optionsNow());
      this._sync();
      this._syncVal();
    }
    _sync() {
      var label = syncField(this, this._root, this._labelEl, this._errorEl, this._combo, 'tp__select');
      this._combo.disabled = this.hasAttribute('disabled');
      if (this._combo.disabled) this._close(false);
      clear(this._combo);
      this._combo.appendChild(svgIcon(this.getAttribute('icon') || 'Popup'));
      // The name is the label and the shown value; without a label the button names itself.
      this._combo.setAttribute('aria-labelledby', (label ? this._labelEl.id : this._combo.id) + ' ' + this._selectedEl.id);
      if (label) {
        this._combo.removeAttribute('aria-label');
        this._list.setAttribute('aria-label', label);
      } else {
        var ariaLabel = this.getAttribute('aria-label') || this.getAttribute('name') || '';
        [this._combo, this._list].forEach((node) => {
          if (ariaLabel) node.setAttribute('aria-label', ariaLabel); else node.removeAttribute('aria-label');
        });
      }
      this._syncValidity();
      var searchable = this.hasAttribute('searchable');
      this._searchHead.hidden = !searchable;
      if (searchable) this._search.setAttribute('aria-label', 'Search');
    }
    _syncVal() {
      var found = this._optionsNow().find((option) => option.value === this._value) || null;
      clear(this._selectedEl);
      this._selectedEl.appendChild(el('span', '', found ? found.label : ''));
      if (this._internals) this._internals.setFormValue(found ? this._value : null);
      this._syncValidity();
    }
    _syncValidity() {
      if (!this._internals) return;
      var probe = document.createElement('select');
      probe.required = this.hasAttribute('required') && !this.value;
      // The browser has the message in the language of the user.
      if (probe.required) this._internals.setValidity({ valueMissing: true }, probe.validationMessage || 'required', this._combo);
      else this._internals.setValidity({});
    }
    _renderList(filterText) {
      clear(this._list);
      var needle = filterText ? String(filterText).toLowerCase() : '';
      this._optionsNow()
        .filter((option) => !needle || option.label.toLowerCase().indexOf(needle) >= 0)
        .forEach((option) => {
          var selected = option.value === this._value;
          var button = el('button', 'tp__dropdown-icon-button__option tp__menu-item ' + (selected ? 'checked' : 'unchecked') + (option.disabled ? ' disabled' : ''));
          button.type = 'button';
          button.setAttribute('role', 'option');
          button.setAttribute('aria-selected', selected ? 'true' : 'false');
          if (selected) button.appendChild(svgIcon('CheckMark'));
          else button.appendChild(el('span', 'placeholder'));
          button.appendChild(el('span', 'tp__dropdown-icon-button__option-item', option.label));
          if (option.disabled) { button.disabled = true; button.setAttribute('aria-disabled', 'true'); }
          button.addEventListener('click', () => { if (!option.disabled) this._pick(option.value); });
          var item = el('li', '');
          item.setAttribute('role', 'none');
          item.appendChild(button);
          this._list.appendChild(item);
        });
    }
    _place() {
      var rect = this._wrapper.getBoundingClientRect();
      var width = Math.max(0, Math.min(rect.width, window.innerWidth - 16));
      this._popup.style.setProperty('--popup-anchor-width', width + 'px');
      this._popup.style.setProperty('--popup-left', Math.max(8, Math.min(rect.left, window.innerWidth - width - 8)) + 'px');
      var height = this._popup.offsetHeight || 0;
      var below = window.innerHeight - rect.bottom - 10;
      var above = rect.top - 10;
      var top = height <= below || below >= above
        ? Math.min(rect.bottom + 2, Math.max(8, window.innerHeight - height - 8))
        : Math.max(8, rect.top - 2 - height);
      this._popup.style.setProperty('--popup-top', top + 'px');
    }
    _openPopup(focusList) {
      if (this.hasAttribute('disabled') || this._open) return;
      this._renderList(this._search.value);
      this._popup.classList.remove('hidden');
      if (this._popup.showPopover) this._popup.showPopover();
      this._open = true;
      this._combo.setAttribute('aria-expanded', 'true');
      this._place();
      document.addEventListener('click', this._docClick, true);
      window.addEventListener('resize', this._winResize);
      window.addEventListener('scroll', this._winScroll, true);
      if (this.hasAttribute('searchable')) this._search.focus();
      else if (focusList) {
        var buttons = this._buttons();
        var at = this._selIndex(buttons);
        this._focusAt(at < 0 ? 0 : at);
      }
    }
    _close(refocus) {
      if (!this._open) return;
      this._open = false;
      if (this._popup.hidePopover && this._popup.isConnected) this._popup.hidePopover();
      this._popup.classList.add('hidden');
      this._search.value = '';
      this._combo.setAttribute('aria-expanded', 'false');
      document.removeEventListener('click', this._docClick, true);
      window.removeEventListener('resize', this._winResize);
      window.removeEventListener('scroll', this._winScroll, true);
      if (refocus) this._combo.focus();
    }
    _pick(value) {
      if (value !== this._value) {
        this._value = value;
        this._touched = true;
        this._syncVal();
        this.dispatchEvent(new Event('input', { bubbles: true }));
        this.dispatchEvent(new Event('change', { bubbles: true }));
      }
      this._close(true);
    }
    _buttons() { return Array.prototype.slice.call(this._list.querySelectorAll('button[role="option"]:not([disabled])')); }
    _selIndex(buttons) {
      for (var i = 0; i < buttons.length; i += 1) if (buttons[i].getAttribute('aria-selected') === 'true') return i;
      return -1;
    }
    _focusAt(index) {
      var buttons = this._buttons();
      if (!buttons.length) return;
      buttons[Math.max(0, Math.min(index, buttons.length - 1))].focus();
    }
    _comboKeydown(event) {
      if (this.hasAttribute('disabled')) return;
      if (this._closeKey(event)) return;
      if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp') return;
      event.preventDefault();
      var down = event.key === 'ArrowDown';
      if (!this._open) this._openPopup(true);
      if (this._popup.contains(document.activeElement)) return;
      var buttons = this._buttons();
      if (!buttons.length) return;
      var at = this._selIndex(buttons);
      if (at < 0) at = down ? 0 : buttons.length - 1;
      else at = down ? Math.min(at + 1, buttons.length - 1) : Math.max(at - 1, 0);
      buttons[at].focus();
    }
    // Escape closes only the list, not a dialog around it.
    _closeKey(event) {
      if (!this._open || (event.key !== 'Escape' && event.key !== 'Tab')) return false;
      if (event.key === 'Escape') { event.preventDefault(); event.stopPropagation(); }
      // Tab goes on from the field.
      this._close(true);
      return true;
    }
    _popupKeys(event) {
      if (this._closeKey(event)) return;
      var buttons = this._buttons();
      if (!buttons.length) return;
      var current = buttons.indexOf(document.activeElement);
      if (event.key === 'ArrowDown') { event.preventDefault(); this._focusAt(current < 0 ? 0 : current + 1); }
      else if (event.key === 'ArrowUp') { event.preventDefault(); this._focusAt(current < 0 ? buttons.length - 1 : current - 1); }
      // In the search field they move the caret.
      else if (event.target === this._search) return;
      else if (event.key === 'Home') { event.preventDefault(); this._focusAt(0); }
      else if (event.key === 'End') { event.preventDefault(); this._focusAt(buttons.length - 1); }
    }
  }
  props(TpSelect, {
    label: strProp('label'),
    disabled: boolProp('disabled', function () { if (this._built) this._sync(); }),
    required: boolProp('required', function () { if (this._built) this._sync(); })
  });

  class TpTable extends HTMLElement {
    constructor() { super(); this._container = null; this._observer = null; }
    connectedCallback() {
      if (!this._container) {
        var shell = el('div', 'tp__table');
        this._container = el('div', 'tp__table__container');
        shell.appendChild(this._container);
        var existing = [];
        for (var i = 0; i < this.childNodes.length; i += 1) existing.push(this.childNodes[i]);
        clear(this);
        existing.forEach((node) => {
          if (node.nodeType === 1 && node.nodeName === 'TABLE') { this._wrap(node); this._container.appendChild(node); }
          else this.appendChild(node);
        });
        this.appendChild(shell);
      }
      this._observer = new MutationObserver((mutations) => {
        mutations.forEach((mutation) => {
          mutation.addedNodes.forEach((node) => {
            if (node.nodeType === 1 && node.nodeName === 'TABLE' && node.parentNode === this) { this._wrap(node); this._container.appendChild(node); }
          });
        });
      });
      this._observer.observe(this, { childList: true });
    }
    disconnectedCallback() { if (this._observer) { this._observer.disconnect(); this._observer = null; } }
    _wrap(table) { table.classList.add('tp__table__table'); }
  }

  class TpCard extends HTMLElement {
    connectedCallback() { this.classList.add('tp__card'); }
  }

  class TpTabs extends HTMLElement {
    static get observedAttributes() { return ['selected', 'side']; }
    constructor() { super(); this._header = null; this._body = null; this._tabs = []; this._selected = null; this._observer = null; this._busy = false; this._wanted = null; }
    get selected() { return this._selected === null ? '' : this._selected; }
    set selected(v) { this._activate(v == null ? '' : String(v), false, false); }
    attributeChangedCallback(name, oldValue, newValue) {
      if (name === 'side' && this._header) this._syncSide();
      else if (name === 'selected' && this._header && newValue !== null) this._activate(newValue, false, false);
    }
    connectedCallback() {
      if (!this._header) {
        this.classList.add('tp__tab-set');
        this._header = el('div', 'tp__tab-set__header');
        this._header.setAttribute('role', 'tablist');
        this._header.addEventListener('keydown', (event) => this._onKeydown(event));
        this._body = el('div', 'tp__tab-set__body');
        var existing = [];
        for (var i = 0; i < this.childNodes.length; i += 1) existing.push(this.childNodes[i]);
        clear(this);
        this.appendChild(this._header);
        this.appendChild(this._body);
        if (this._wanted === null) this._wanted = this.getAttribute('selected');
        existing.forEach((node) => { if (this._isPanel(node)) this._register(node); else this.appendChild(node); });
        this._syncSide();
        this._syncTabs();
      }
      this._observer = new MutationObserver((mutations) => {
        if (this._busy) return;
        mutations.forEach((mutation) => {
          var known = mutation.type === 'attributes' && this._findPanel(mutation.target);
          if (known) this._syncLabel(known);
          mutation.addedNodes.forEach((node) => { if (mutation.target === this && this._isPanel(node) && !this._findPanel(node)) this._register(node); });
        });
        this._syncTabs();
      });
      this._observer.observe(this, { childList: true });
      // Only the attributes of the panels, not the changes inside them.
      this._tabs.forEach((tab) => { this._syncLabel(tab); this._watch(tab.panel); });
    }
    disconnectedCallback() { if (this._observer) { this._observer.disconnect(); this._observer = null; } }
    _watch(panel) { if (this._observer) this._observer.observe(panel, { attributes: true, attributeFilter: ['data-label', 'data-icon'] }); }
    _syncLabel(tab) {
      clear(tab.button);
      var icon = tab.panel.getAttribute('data-icon');
      if (icon) tab.button.appendChild(svgIcon(icon));
      tab.button.appendChild(el('span', '', tab.panel.getAttribute('data-label') || tab.id));
    }
    _syncSide() { this.classList.toggle('tp__tab-set--side', this.hasAttribute('side')); }
    _isPanel(node) { return node.nodeType === 1 && (node.hasAttribute('data-label') || node.getAttribute('role') === 'tabpanel') && node !== this._header && node !== this._body; }
    _find(id) { return this._tabs.find((tab) => tab.id === id) || null; }
    _findPanel(node) { return this._tabs.find((tab) => tab.panel === node) || null; }
    _register(panel) {
      this._busy = true;
      var panelId = panel.id || nextId('tp-tab-panel');
      panel.id = panelId;
      var tabId = panelId + '-tab';
      if (!panel.hasAttribute('role')) panel.setAttribute('role', 'tabpanel');
      panel.setAttribute('aria-labelledby', tabId);
      panel.classList.add('tp__tab-set__panel');
      var id = panel.getAttribute('data-tab') || panelId;
      var button = el('button', 'tp__tab-set__tab');
      button.type = 'button';
      button.id = tabId;
      button.setAttribute('role', 'tab');
      button.setAttribute('aria-controls', panelId);
      button.addEventListener('click', () => this._activate(id, true, true));
      this._header.appendChild(button);
      this._body.appendChild(panel);
      var tab = { id: id, button: button, panel: panel };
      this._tabs.push(tab);
      this._syncLabel(tab);
      this._watch(panel);
      this._busy = false;
      if (this._selected === null || id === this._wanted) this._selected = id;
      if (id === this._wanted) this._wanted = null;
    }
    _activate(id, focus, dispatch) {
      var tab = this._find(id);
      // The panel can come later.
      this._wanted = tab ? null : id;
      if (!tab) return;
      var changed = id !== this._selected;
      this._selected = id;
      this._syncTabs();
      if (focus) tab.button.focus();
      if (changed && dispatch) this.dispatchEvent(new CustomEvent('tabchange', { bubbles: true, detail: { id: id } }));
    }
    _syncTabs() {
      if (!this._header) return;
      this._tabs.forEach((tab) => {
        var active = tab.id === this._selected;
        tab.button.className = 'tp__tab-set__tab' + (active ? ' tp__tab-set__tab--active' : '');
        tab.button.setAttribute('aria-selected', active ? 'true' : 'false');
        tab.button.tabIndex = active ? 0 : -1;
        tab.panel.hidden = !active;
      });
    }
    _onKeydown(event) {
      if (['ArrowLeft', 'ArrowRight', 'ArrowDown', 'ArrowUp', 'Home', 'End'].indexOf(event.key) < 0 || !this._tabs.length) return;
      var current = 0;
      for (var i = 0; i < this._tabs.length; i += 1) if (this._tabs[i].id === this._selected) current = i;
      var rtl = window.getComputedStyle(this).direction === 'rtl';
      var next = current;
      if (event.key === 'Home') next = 0;
      else if (event.key === 'End') next = this._tabs.length - 1;
      else if (event.key === 'ArrowRight') next = current + (rtl ? -1 : 1);
      else if (event.key === 'ArrowLeft') next = current + (rtl ? 1 : -1);
      else if (event.key === 'ArrowDown') next = current + 1;
      else if (event.key === 'ArrowUp') next = current - 1;
      next = ((next % this._tabs.length) + this._tabs.length) % this._tabs.length;
      event.preventDefault();
      this._activate(this._tabs[next].id, true, true);
    }
  }

  class TpDialog extends HTMLElement {
    static get observedAttributes() { return ['label', 'open']; }
    constructor() { super(); this._dialog = null; this._observer = null; this._returnFocus = null; this._scriptCloses = 0; }
    get open() { return this._dialog ? this._dialog.open : this.hasAttribute('open'); }
    set open(v) { if (v) this.showModal(); else this.close(); }
    attributeChangedCallback(name, oldValue, newValue) {
      if (!this._dialog) return;
      if (name === 'label') { if (this.label) this._dialog.setAttribute('aria-label', this.label); else this._dialog.removeAttribute('aria-label'); }
      else if (name === 'open') {
        if (newValue !== null && !this._dialog.open) this.showModal();
        else if (newValue === null && this._dialog.open) this.close();
      }
    }
    showModal() {
      if (!this._dialog) { this.setAttribute('open', ''); return; }
      if (this._dialog.open) return;
      if (!this._dialog.contains(document.activeElement)) this._returnFocus = document.activeElement;
      try { this._dialog.showModal(); } catch (ignored) { return; }
      this.setAttribute('open', '');
    }
    close() {
      if (!this._dialog || !this._dialog.open) { this.removeAttribute('open'); return; }
      this._scriptCloses += 1;
      this._dialog.close();
      this.removeAttribute('open');
    }
    connectedCallback() {
      if (!this._dialog) {
        this._dialog = document.createElement('dialog');
        this._dialog.className = 'tp__custom-dialog tp__dialog';
        this._dialog.addEventListener('close', () => {
          var byScript = this._scriptCloses > 0;
          if (byScript) this._scriptCloses -= 1;
          // The event comes late: the dialog can be open again.
          if (this._dialog.open) return;
          this.removeAttribute('open');
          if (!byScript) this.dispatchEvent(new Event('close', { bubbles: true }));
          var back = this._returnFocus;
          this._returnFocus = null;
          // Another field can have the focus by now.
          var active = document.activeElement;
          if (active && active !== document.body && !this._dialog.contains(active)) return;
          if (back && back !== document.body && typeof back.focus === 'function' && back.isConnected) back.focus();
        });
        var existing = [];
        for (var i = 0; i < this.childNodes.length; i += 1) existing.push(this.childNodes[i]);
        clear(this);
        existing.forEach((node) => this._dialog.appendChild(node));
        this.appendChild(this._dialog);
        if (this.label) this._dialog.setAttribute('aria-label', this.label); else this._dialog.removeAttribute('aria-label');
        if (this.hasAttribute('open')) this.showModal();
      }
      this._observer = new MutationObserver((mutations) => {
        mutations.forEach((mutation) => {
          mutation.addedNodes.forEach((node) => {
            if (mutation.target === this && node !== this._dialog && node.parentNode === this) this._dialog.appendChild(node);
          });
        });
      });
      this._observer.observe(this, { childList: true });
    }
    disconnectedCallback() {
      if (this._observer) { this._observer.disconnect(); this._observer = null; }
      if (this._dialog && this._dialog.open) { this._scriptCloses += 1; this._dialog.close(); }
    }
  }
  props(TpDialog, { label: strProp('label') });

  focusTarget(TpButton, '_button');
  focusTarget(TpIconButton, '_button');
  focusTarget(TpCheckbox, '_input');
  focusTarget(TpInput, '_input');
  focusTarget(TpSelect, '_combo');

  function define(name, ctor) { if (!customElements.get(name)) customElements.define(name, ctor); }
  define('tp-button', TpButton);
  define('tp-icon-button', TpIconButton);
  define('tp-checkbox', TpCheckbox);
  define('tp-input', TpInput);
  define('tp-select', TpSelect);
  define('tp-table', TpTable);
  define('tp-card', TpCard);
  define('tp-tabs', TpTabs);
  define('tp-dialog', TpDialog);

  Object.defineProperty(window, 'tuliproxUi', { value: Object.freeze({ registerIcon: registerIcon }), enumerable: true });
})();