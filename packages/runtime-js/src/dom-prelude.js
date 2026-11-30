// Keel W3C DOM / Window Prelude (V8 Snapshot-friendly, zero-JSON direct native bindings)
// Expects `globalThis.__keel` native host object installed by `keel-js`.
(function initKeelDom(g) {
  'use strict';

  const host = g.__keel;
  const _nodesById = new Map();

  // ---- DOMRect / DOMRectReadOnly ----
  class DOMRectReadOnly {
    constructor(x = 0, y = 0, width = 0, height = 0) {
      this.x = Number(x) || 0;
      this.y = Number(y) || 0;
      this.width = Number(width) || 0;
      this.height = Number(height) || 0;
    }
    get top() { return this.height < 0 ? this.y + this.height : this.y; }
    get right() { return this.width < 0 ? this.x : this.x + this.width; }
    get bottom() { return this.height < 0 ? this.y : this.y + this.height; }
    get left() { return this.width < 0 ? this.x + this.width : this.x; }
    toJSON() {
      return {
        x: this.x,
        y: this.y,
        width: this.width,
        height: this.height,
        top: this.top,
        right: this.right,
        bottom: this.bottom,
        left: this.left,
      };
    }
    static fromRect(other = {}) {
      return new DOMRectReadOnly(other.x, other.y, other.width, other.height);
    }
  }

  class DOMRect extends DOMRectReadOnly {
    static fromRect(other = {}) {
      return new DOMRect(other.x, other.y, other.width, other.height);
    }
  }

  // ---- EventTarget & Events ----
  class Event {
    constructor(type, init = {}) {
      this.type = String(type);
      this.bubbles = Boolean(init.bubbles);
      this.cancelable = Boolean(init.cancelable);
      this.composed = Boolean(init.composed);
      this.target = null;
      this.currentTarget = null;
      this.eventPhase = 0;
      this.defaultPrevented = false;
      this.timeStamp = g.performance ? g.performance.now() : 0;
      this.isTrusted = Boolean(init.isTrusted);
      this._stopProp = false;
      this._stopImm = false;
      this._path = [];
    }
    preventDefault() {
      if (this.cancelable) this.defaultPrevented = true;
    }
    stopPropagation() {
      this._stopProp = true;
    }
    stopImmediatePropagation() {
      this._stopProp = true;
      this._stopImm = true;
    }
    composedPath() {
      return this._path.slice();
    }
    initEvent(type, bubbles = false, cancelable = false) {
      this.type = String(type);
      this.bubbles = Boolean(bubbles);
      this.cancelable = Boolean(cancelable);
    }
  }
  Event.NONE = 0;
  Event.CAPTURING_PHASE = 1;
  Event.AT_TARGET = 2;
  Event.BUBBLING_PHASE = 3;

  class UIEvent extends Event {
    constructor(type, init = {}) {
      super(type, init);
      this.detail = init.detail || 0;
      this.view = init.view || g;
    }
  }

  class MouseEvent extends UIEvent {
    constructor(type, init = {}) {
      super(type, init);
      this.clientX = init.clientX || 0;
      this.clientY = init.clientY || 0;
      this.pageX = init.pageX ?? this.clientX;
      this.pageY = init.pageY ?? this.clientY;
      this.screenX = init.screenX ?? this.clientX;
      this.screenY = init.screenY ?? this.clientY;
      this.offsetX = init.offsetX ?? 0;
      this.offsetY = init.offsetY ?? 0;
      this.button = init.button || 0;
      this.buttons = init.buttons ?? 0;
      this.shiftKey = Boolean(init.shiftKey);
      this.ctrlKey = Boolean(init.ctrlKey);
      this.altKey = Boolean(init.altKey);
      this.metaKey = Boolean(init.metaKey);
      this.relatedTarget = init.relatedTarget || null;
    }
    getModifierState(key) {
      if (key === 'Shift') return this.shiftKey;
      if (key === 'Control') return this.ctrlKey;
      if (key === 'Alt') return this.altKey;
      if (key === 'Meta') return this.metaKey;
      return false;
    }
  }

  class PointerEvent extends MouseEvent {
    constructor(type, init = {}) {
      super(type, init);
      this.pointerId = init.pointerId ?? 1;
      this.pointerType = init.pointerType || 'mouse';
      this.isPrimary = init.isPrimary ?? true;
      this.width = init.width ?? 1;
      this.height = init.height ?? 1;
      this.pressure = init.pressure ?? (type === 'pointerdown' ? 0.5 : 0);
    }
  }

  class KeyboardEvent extends UIEvent {
    constructor(type, init = {}) {
      super(type, init);
      this.key = init.key || '';
      this.code = init.code || '';
      this.keyCode = init.keyCode ?? keyToKeyCode(this.key);
      this.which = init.which ?? this.keyCode;
      this.repeat = Boolean(init.repeat);
      this.isComposing = Boolean(init.isComposing);
      this.location = init.location ?? 0;
      this.shiftKey = Boolean(init.shiftKey);
      this.ctrlKey = Boolean(init.ctrlKey);
      this.altKey = Boolean(init.altKey);
      this.metaKey = Boolean(init.metaKey);
    }
    getModifierState(key) {
      if (key === 'Shift') return this.shiftKey;
      if (key === 'Control') return this.ctrlKey;
      if (key === 'Alt') return this.altKey;
      if (key === 'Meta') return this.metaKey;
      return false;
    }
  }

  function keyToKeyCode(key) {
    switch (key) {
      case 'Backspace': return 8;
      case 'Tab': return 9;
      case 'Enter': return 13;
      case 'Shift': return 16;
      case 'Control': return 17;
      case 'Alt': return 18;
      case 'Escape': return 27;
      case ' ': return 32;
      case 'PageUp': return 33;
      case 'PageDown': return 34;
      case 'End': return 35;
      case 'Home': return 36;
      case 'ArrowLeft': return 37;
      case 'ArrowUp': return 38;
      case 'ArrowRight': return 39;
      case 'ArrowDown': return 40;
      case 'Delete': return 46;
      default:
        return key && key.length === 1 ? key.toUpperCase().charCodeAt(0) : 0;
    }
  }

  class FocusEvent extends UIEvent {
    constructor(type, init = {}) {
      super(type, init);
      this.relatedTarget = init.relatedTarget || null;
    }
  }

  class InputEvent extends UIEvent {
    constructor(type, init = {}) {
      super(type, init);
      this.data = init.data ?? null;
      this.inputType = init.inputType || 'insertText';
      this.isComposing = Boolean(init.isComposing);
    }
  }

  class CustomEvent extends Event {
    constructor(type, init = {}) {
      super(type, init);
      this.detail = init.detail ?? null;
    }
  }

  class EventTarget {
    constructor() {
      this._listeners = null;
    }
    addEventListener(type, listener, options) {
      if (!listener) return;
      const capture = typeof options === 'boolean' ? options : Boolean(options && options.capture);
      const once = typeof options === 'object' && options !== null && Boolean(options.once);
      const signal = typeof options === 'object' && options !== null ? options.signal : null;
      if (signal && signal.aborted) return;
      if (!this._listeners) this._listeners = Object.create(null);
      let list = this._listeners[type];
      if (!list) list = this._listeners[type] = [];
      for (let i = 0; i < list.length; i++) {
        if (list[i].listener === listener && list[i].capture === capture) return;
      }
      list.push({ listener, capture, once });
      if (signal && typeof signal.addEventListener === 'function') {
        signal.addEventListener('abort', () => this.removeEventListener(type, listener, capture), { once: true });
      }
    }
    removeEventListener(type, listener, options) {
      if (!this._listeners || !listener) return;
      const capture = typeof options === 'boolean' ? options : Boolean(options && options.capture);
      const list = this._listeners[type];
      if (!list) return;
      for (let i = 0; i < list.length; i++) {
        if (list[i].listener === listener && list[i].capture === capture) {
          list.splice(i, 1);
          return;
        }
      }
    }
    _invokeListeners(event, capturePhase) {
      if (!this._listeners) {
        if (!capturePhase && !event._stopImm) {
          const inline = this['on' + event.type];
          if (typeof inline === 'function') {
            event.currentTarget = this;
            inline.call(this, event);
          }
        }
        return;
      }
      const list = this._listeners[event.type];
      if (list && list.length > 0) {
        const snapshot = list.slice();
        for (let i = 0; i < snapshot.length; i++) {
          if (event._stopImm) break;
          const entry = snapshot[i];
          if (event.eventPhase === Event.CAPTURING_PHASE && !entry.capture) continue;
          if (event.eventPhase === Event.BUBBLING_PHASE && entry.capture) continue;
          if (entry.once) {
            this.removeEventListener(event.type, entry.listener, entry.capture);
          }
          event.currentTarget = this;
          if (typeof entry.listener === 'function') {
            entry.listener.call(this, event);
          } else if (typeof entry.listener.handleEvent === 'function') {
            entry.listener.handleEvent(event);
          }
        }
      }
      if (!capturePhase && !event._stopImm) {
        const inline = this['on' + event.type];
        if (typeof inline === 'function') {
          event.currentTarget = this;
          inline.call(this, event);
        }
      }
    }
    dispatchEvent(event) {
      event.target = this;
      const path = [];
      let cur = this;
      while (cur) {
        path.push(cur);
        if (cur === g.document) {
          path.push(g);
          break;
        }
        cur = cur.parentNode || null;
      }
      event._path = path;
      // Capture phase (window -> parent)
      event.eventPhase = Event.CAPTURING_PHASE;
      for (let i = path.length - 1; i >= 1; i--) {
        if (event._stopProp) break;
        path[i]._invokeListeners(event, true);
      }
      // Target phase
      if (!event._stopProp) {
        event.eventPhase = Event.AT_TARGET;
        path[0]._invokeListeners(event, false);
      }
      // Bubble phase (parent -> window)
      if (event.bubbles && !event._stopProp) {
        event.eventPhase = Event.BUBBLING_PHASE;
        for (let i = 1; i < path.length; i++) {
          if (event._stopProp) break;
          path[i]._invokeListeners(event, false);
        }
      }
      event.eventPhase = Event.NONE;
      event.currentTarget = null;
      return !event.defaultPrevented;
    }
  }

  // ---- AbortController / AbortSignal ----
  class AbortSignal extends EventTarget {
    constructor() {
      super();
      this.aborted = false;
      this.reason = undefined;
    }
  }
  class AbortController {
    constructor() {
      this.signal = new AbortSignal();
    }
    abort(reason) {
      if (this.signal.aborted) return;
      this.signal.aborted = true;
      this.signal.reason = reason ?? new Error('Aborted');
      this.signal.dispatchEvent(new Event('abort'));
    }
  }

  // ---- Observers Infrastructure ----
  const _mutationObservers = new Set();
  let _mutationFlushScheduled = false;

  function _notifyMutation(record) {
    if (_mutationObservers.size === 0) return;
    let queued = false;
    for (const obs of _mutationObservers) {
      for (const reg of obs._registrations) {
        const opts = reg.options;
        const isDirect = reg.target === record.target;
        if (!isDirect && (!opts.subtree || !reg.target.contains(record.target))) {
          continue;
        }
        if (record.type === 'childList' && !opts.childList) continue;
        if (record.type === 'attributes') {
          if (!opts.attributes) continue;
          if (opts.attributeFilter && !opts.attributeFilter.includes(record.attributeName)) continue;
        }
        if (record.type === 'characterData' && !opts.characterData) continue;

        obs._queue.push({
          type: record.type,
          target: record.target,
          addedNodes: record.addedNodes || [],
          removedNodes: record.removedNodes || [],
          previousSibling: record.previousSibling || null,
          nextSibling: record.nextSibling || null,
          attributeName: record.attributeName ?? null,
          attributeNamespace: null,
          oldValue:
            (record.type === 'attributes' && opts.attributeOldValue) ||
            (record.type === 'characterData' && opts.characterDataOldValue)
              ? record.oldValue ?? null
              : null,
        });
        queued = true;
        break;
      }
    }
    if (queued && !_mutationFlushScheduled) {
      _mutationFlushScheduled = true;
      g.queueMicrotask(_flushMutationObservers);
    }
  }

  function _flushMutationObservers() {
    _mutationFlushScheduled = false;
    for (const obs of Array.from(_mutationObservers)) {
      if (obs._queue.length > 0) {
        const records = obs._queue.splice(0, obs._queue.length);
        try {
          obs._cb(records, obs);
        } catch (err) {
          g.console.error('MutationObserver callback error:', err);
        }
      }
    }
  }

  class MutationObserver {
    constructor(cb) {
      if (typeof cb !== 'function') throw new TypeError('MutationObserver callback must be a function');
      this._cb = cb;
      this._registrations = [];
      this._queue = [];
    }
    observe(target, options = {}) {
      if (!target) throw new TypeError('MutationObserver.observe requires a target Node');
      const normalized = {
        childList: Boolean(options.childList),
        attributes: options.attributes !== undefined ? Boolean(options.attributes) : Boolean(options.attributeOldValue || options.attributeFilter),
        characterData: options.characterData !== undefined ? Boolean(options.characterData) : Boolean(options.characterDataOldValue),
        subtree: Boolean(options.subtree),
        attributeOldValue: Boolean(options.attributeOldValue),
        characterDataOldValue: Boolean(options.characterDataOldValue),
        attributeFilter: Array.isArray(options.attributeFilter) ? options.attributeFilter.slice() : null,
      };
      const existing = this._registrations.find((r) => r.target === target);
      if (existing) existing.options = normalized;
      else this._registrations.push({ target, options: normalized });
      _mutationObservers.add(this);
    }
    disconnect() {
      this._registrations.length = 0;
      this._queue.length = 0;
      _mutationObservers.delete(this);
    }
    takeRecords() {
      return this._queue.splice(0, this._queue.length);
    }
  }

  const _resizeObservers = new Set();
  let _resizeFlushScheduled = false;

  function _scheduleResizeFlush() {
    if (_resizeFlushScheduled || _resizeObservers.size === 0) return;
    _resizeFlushScheduled = true;
    g.queueMicrotask(_flushResizeObservers);
  }

  function _flushResizeObservers() {
    _resizeFlushScheduled = false;
    const dpr = g.devicePixelRatio || 1;
    for (const obs of Array.from(_resizeObservers)) {
      const entries = [];
      for (const [target, prev] of obs._targets.entries()) {
        if (!target || target._id < 0) continue;
        const rect = target.getBoundingClientRect();
        const w = rect.width;
        const h = rect.height;
        if (!prev || Math.abs(prev.w - w) > 0.01 || Math.abs(prev.h - h) > 0.01) {
          obs._targets.set(target, { w, h });
          entries.push({
            target,
            contentRect: new DOMRectReadOnly(0, 0, w, h),
            borderBoxSize: [{ inlineSize: w, blockSize: h }],
            contentBoxSize: [{ inlineSize: w, blockSize: h }],
            devicePixelContentBoxSize: [{ inlineSize: w * dpr, blockSize: h * dpr }],
          });
        }
      }
      if (entries.length > 0) {
        try {
          obs._cb(entries, obs);
        } catch (err) {
          g.console.error('ResizeObserver callback error:', err);
        }
      }
    }
  }

  class ResizeObserver {
    constructor(cb) {
      if (typeof cb !== 'function') throw new TypeError('ResizeObserver callback must be a function');
      this._cb = cb;
      this._targets = new Map();
    }
    observe(target) {
      if (!target) return;
      if (!this._targets.has(target)) {
        this._targets.set(target, null);
      }
      _resizeObservers.add(this);
      _scheduleResizeFlush();
    }
    unobserve(target) {
      this._targets.delete(target);
      if (this._targets.size === 0) _resizeObservers.delete(this);
    }
    disconnect() {
      this._targets.clear();
      _resizeObservers.delete(this);
    }
  }

  const _intersectionObservers = new Set();
  let _intersectionFlushScheduled = false;

  function _scheduleIntersectionFlush() {
    if (_intersectionFlushScheduled || _intersectionObservers.size === 0) return;
    _intersectionFlushScheduled = true;
    g.queueMicrotask(_flushIntersectionObservers);
  }

  function _computeIntersectionEntry(obs, target) {
    const tRect = target.getBoundingClientRect();
    const rRect = obs.root && typeof obs.root.getBoundingClientRect === 'function'
      ? obs.root.getBoundingClientRect()
      : new DOMRectReadOnly(0, 0, g.innerWidth, g.innerHeight);

    const x0 = Math.max(tRect.left, rRect.left);
    const y0 = Math.max(tRect.top, rRect.top);
    const x1 = Math.min(tRect.right, rRect.right);
    const y1 = Math.min(tRect.bottom, rRect.bottom);
    const iw = Math.max(0, x1 - x0);
    const ih = Math.max(0, y1 - y0);
    const iRect = new DOMRectReadOnly(iw > 0 ? x0 : 0, ih > 0 ? y0 : 0, iw, ih);

    const targetArea = tRect.width * tRect.height;
    const interArea = iw * ih;
    const isConnected = target.isConnected;
    const isIntersecting = isConnected && (targetArea > 0 ? interArea > 0 : (x1 >= x0 && y1 >= y0));
    const ratio = !isIntersecting ? 0 : (targetArea > 0 ? Math.min(1, interArea / targetArea) : 1);

    return {
      time: g.performance.now(),
      rootBounds: rRect,
      boundingClientRect: tRect,
      intersectionRect: iRect,
      isIntersecting,
      intersectionRatio: ratio,
      target,
    };
  }

  function _thresholdIndex(thresholds, ratio, isIntersecting) {
    if (!isIntersecting) return -1;
    let idx = 0;
    for (let i = 0; i < thresholds.length; i++) {
      if (ratio >= thresholds[i]) idx = i + 1;
    }
    return idx;
  }

  function _flushIntersectionObservers() {
    _intersectionFlushScheduled = false;
    for (const obs of Array.from(_intersectionObservers)) {
      const entries = [];
      for (const [target, prevIdx] of obs._targets.entries()) {
        if (!target || target._id < 0) continue;
        const entry = _computeIntersectionEntry(obs, target);
        const nextIdx = _thresholdIndex(obs.thresholds, entry.intersectionRatio, entry.isIntersecting);
        if (prevIdx === null || prevIdx !== nextIdx) {
          obs._targets.set(target, nextIdx);
          entries.push(entry);
        }
      }
      if (entries.length > 0) {
        try {
          obs._cb(entries, obs);
        } catch (err) {
          g.console.error('IntersectionObserver callback error:', err);
        }
      }
    }
  }

  class IntersectionObserver {
    constructor(cb, options = {}) {
      if (typeof cb !== 'function') throw new TypeError('IntersectionObserver callback must be a function');
      this._cb = cb;
      this.root = options.root || null;
      this.rootMargin = options.rootMargin || '0px 0px 0px 0px';
      const th = options.threshold !== undefined ? options.threshold : 0;
      this.thresholds = (Array.isArray(th) ? th : [th]).map(Number).sort((a, b) => a - b);
      this._targets = new Map();
      this._records = [];
    }
    observe(target) {
      if (!target) return;
      if (!this._targets.has(target)) {
        this._targets.set(target, null);
      }
      _intersectionObservers.add(this);
      _scheduleIntersectionFlush();
    }
    unobserve(target) {
      this._targets.delete(target);
      if (this._targets.size === 0) _intersectionObservers.delete(this);
    }
    disconnect() {
      this._targets.clear();
      this._records.length = 0;
      _intersectionObservers.delete(this);
    }
    takeRecords() {
      return this._records.splice(0, this._records.length);
    }
  }

  // ---- CSSStyleDeclaration (inline + computed) ----
  function toKebab(prop) {
    if (prop === 'cssFloat') return 'float';
    if (prop.startsWith('--')) return prop;
    return prop.replace(/[A-Z]/g, (m) => '-' + m.toLowerCase());
  }

  function createStyleDeclaration(el) {
    const map = new Map();
    const sync = () => {
      let cssText = '';
      for (const [k, v] of map.entries()) {
        cssText += k + ':' + v + ';';
      }
      const oldVal = el._attrs.has('style') ? el._attrs.get('style') : null;
      el._attrs.set('style', cssText);
      if (el._id >= 0) host.setAttribute(el._id, 'style', cssText);
      _notifyMutation({ type: 'attributes', target: el, attributeName: 'style', oldValue: oldVal });
    };
    const api = {
      get cssText() {
        return el._attrs.get('style') || '';
      },
      set cssText(val) {
        map.clear();
        const s = String(val || '');
        for (const part of s.split(';')) {
          const idx = part.indexOf(':');
          if (idx > 0) {
            const k = part.slice(0, idx).trim();
            const v = part.slice(idx + 1).trim();
            if (k && v) map.set(k, v);
          }
        }
        sync();
      },
      get length() { return map.size; },
      item(i) { return Array.from(map.keys())[i] || ''; },
      setProperty(name, value, _priority) {
        const k = toKebab(String(name));
        if (value === null || value === undefined || value === '') {
          map.delete(k);
        } else {
          map.set(k, String(value));
        }
        sync();
      },
      getPropertyValue(name) {
        return map.get(toKebab(String(name))) || '';
      },
      removeProperty(name) {
        const k = toKebab(String(name));
        const prev = map.get(k) || '';
        map.delete(k);
        sync();
        return prev;
      },
      _syncFromAttr(raw) {
        map.clear();
        for (const part of String(raw || '').split(';')) {
          const idx = part.indexOf(':');
          if (idx > 0) {
            const k = part.slice(0, idx).trim();
            const v = part.slice(idx + 1).trim();
            if (k && v) map.set(k, v);
          }
        }
      },
    };
    return new Proxy(api, {
      get(target, prop) {
        if (prop in target) return target[prop];
        if (typeof prop === 'symbol') return undefined;
        return map.get(toKebab(prop)) || '';
      },
      set(target, prop, value) {
        if (prop === 'cssText') {
          target.cssText = value;
          return true;
        }
        if (typeof prop === 'symbol') return true;
        target.setProperty(prop, value);
        return true;
      },
    });
  }

  function createComputedStyleProxy(el, pseudoElt) {
    const isPseudo = typeof pseudoElt === 'string' && pseudoElt.length > 0;
    const readProp = (prop) => {
      if (!el || el.nodeType !== 1) return '';
      const kebab = toKebab(String(prop));
      if (isPseudo) {
        return kebab === 'content' ? 'none' : '';
      }
      if (el._id >= 0) {
        const val = host.getComputedStyle(el._id, kebab);
        if (val !== '') return val;
      }
      if (el._style) {
        const inlineVal = el._style.getPropertyValue(kebab);
        if (inlineVal) return inlineVal;
      }
      if (kebab === 'animation-name' || kebab === 'transform' || kebab === 'filter' || kebab === 'perspective' || kebab === 'contain' || kebab === 'backdrop-filter') {
        return 'none';
      }
      if (kebab === 'direction') return 'ltr';
      if (kebab === 'visibility') return 'visible';
      if (kebab === 'z-index') return 'auto';
      return '';
    };
    const api = {
      getPropertyValue(name) {
        return readProp(name);
      },
      getPropertyPriority() {
        return '';
      },
      item() {
        return '';
      },
      length: 0,
    };
    return new Proxy(api, {
      get(target, prop) {
        if (prop in target) return target[prop];
        if (typeof prop === 'symbol') return undefined;
        return readProp(prop);
      },
    });
  }

  // ---- DOMTokenList (classList) ----
  class DOMTokenList {
    constructor(el) {
      this._el = el;
    }
    _tokens() {
      const cls = this._el._attrs.get('class') || '';
      return cls.trim() ? cls.trim().split(/\s+/) : [];
    }
    _write(tokens) {
      const val = tokens.join(' ');
      this._el.setAttribute('class', val);
    }
    add(...items) {
      const t = this._tokens();
      for (const item of items) {
        if (item && !t.includes(item)) t.push(item);
      }
      this._write(t);
    }
    remove(...items) {
      const t = this._tokens().filter((x) => !items.includes(x));
      this._write(t);
    }
    contains(item) {
      return this._tokens().includes(item);
    }
    toggle(item, force) {
      const has = this.contains(item);
      if (force === undefined) {
        if (has) { this.remove(item); return false; }
        this.add(item); return true;
      }
      if (force) { this.add(item); return true; }
      this.remove(item); return false;
    }
    replace(oldToken, newToken) {
      const t = this._tokens();
      const idx = t.indexOf(oldToken);
      if (idx === -1) return false;
      t[idx] = newToken;
      this._write(t);
      return true;
    }
    item(i) { return this._tokens()[i] ?? null; }
    forEach(cb, thisArg) { this._tokens().forEach(cb, thisArg); }
    [Symbol.iterator]() { return this._tokens()[Symbol.iterator](); }
    get value() { return this._el._attrs.get('class') || ''; }
    set value(v) { this._el.setAttribute('class', String(v)); }
    get length() { return this._tokens().length; }
    toString() { return this.value; }
  }

  // ---- Selector Matching for DOM Queries (matches/closest/querySelectorAll) ----
  function splitSelectorList(sel) {
    const parts = [];
    let depth = 0;
    let inQuote = '';
    let cur = '';
    for (let i = 0; i < sel.length; i++) {
      const ch = sel[i];
      if (inQuote) {
        cur += ch;
        if (ch === inQuote && sel[i - 1] !== '\\') inQuote = '';
      } else if (ch === '"' || ch === "'") {
        inQuote = ch;
        cur += ch;
      } else if (ch === '(' || ch === '[') {
        depth++;
        cur += ch;
      } else if (ch === ')' || ch === ']') {
        depth = Math.max(0, depth - 1);
        cur += ch;
      } else if (ch === ',' && depth === 0) {
        if (cur.trim()) parts.push(cur.trim());
        cur = '';
      } else {
        cur += ch;
      }
    }
    if (cur.trim()) parts.push(cur.trim());
    return parts;
  }

  function matchCompound(el, compound) {
    if (!el || el.nodeType !== 1) return false;
    let i = 0;
    const s = compound.trim();
    const len = s.length;
    if (s === '*') return true;

    while (i < len) {
      const ch = s[i];
      if (ch === '*') {
        i++;
      } else if (ch === '#') {
        i++;
        let start = i;
        while (i < len && !/[.#[:\s>+~]/.test(s[i])) i++;
        const id = s.slice(start, i);
        if (el.id !== id) return false;
      } else if (ch === '.') {
        i++;
        let start = i;
        while (i < len && !/[.#[:\s>+~]/.test(s[i])) i++;
        const cls = s.slice(start, i);
        if (!el.classList.contains(cls)) return false;
      } else if (ch === '[') {
        let end = i + 1;
        let q = '';
        while (end < len && (q || s[end] !== ']')) {
          if (q) { if (s[end] === q) q = ''; }
          else if (s[end] === '"' || s[end] === "'") q = s[end];
          end++;
        }
        const inside = s.slice(i + 1, end).trim();
        i = end + 1;
        const m = inside.match(/^([^\s=~|^$*]+)(?:\s*([~|^$*]?=)\s*(?:"([^"]*)"|'([^']*)'|([^\s\]]+))(?:\s+[iIsS])?)?$/);
        if (!m) return false;
        const attrName = m[1].toLowerCase();
        const op = m[2];
        const expected = m[3] ?? m[4] ?? m[5] ?? '';
        const actual = el.getAttribute(attrName);
        if (!op) {
          if (actual === null) return false;
        } else {
          if (actual === null) return false;
          if (op === '=' && actual !== expected) return false;
          if (op === '~=' && !actual.split(/\s+/).includes(expected)) return false;
          if (op === '|=' && actual !== expected && !actual.startsWith(expected + '-')) return false;
          if (op === '^=' && (!expected || !actual.startsWith(expected))) return false;
          if (op === '$=' && (!expected || !actual.endsWith(expected))) return false;
          if (op === '*=' && (!expected || !actual.includes(expected))) return false;
        }
      } else if (ch === ':') {
        if (s[i + 1] === ':') {
          // Pseudo-element never matches an element
          return false;
        }
        i++;
        let start = i;
        while (i < len && /[a-zA-Z0-9_-]/.test(s[i])) i++;
        const pseudo = s.slice(start, i).toLowerCase();
        let arg = null;
        if (s[i] === '(') {
          let depth = 1;
          let j = i + 1;
          while (j < len && depth > 0) {
            if (s[j] === '(') depth++;
            else if (s[j] === ')') depth--;
            j++;
          }
          arg = s.slice(i + 1, j - 1);
          i = j;
        }
        switch (pseudo) {
          case 'not':
            if (arg !== null && matchSelector(el, arg)) return false;
            break;
          case 'is':
          case 'where':
            if (arg !== null && !matchSelector(el, arg)) return false;
            break;
          case 'focus':
          case 'focus-visible':
            if (g.document.activeElement !== el) return false;
            break;
          case 'focus-within':
            if (!el.contains(g.document.activeElement)) return false;
            break;
          case 'disabled':
            if (!el.hasAttribute('disabled')) return false;
            break;
          case 'enabled':
            if (el.hasAttribute('disabled')) return false;
            break;
          case 'checked':
            if (!el.checked && !el.hasAttribute('checked')) return false;
            break;
          case 'first-child':
            if (!el.parentElement || el.parentElement.firstElementChild !== el) return false;
            break;
          case 'last-child':
            if (!el.parentElement || el.parentElement.lastElementChild !== el) return false;
            break;
          case 'empty':
            if (el.childNodes.length > 0) return false;
            break;
          case 'root':
            if (el !== g.document.documentElement) return false;
            break;
          case 'modal':
          case 'popover-open':
            return false;
          default:
            return false;
        }
      } else {
        let start = i;
        while (i < len && !/[.#[:\s>+~]/.test(s[i])) i++;
        const tag = s.slice(start, i).toLowerCase();
        if (tag && el.localName !== tag) return false;
      }
    }
    return true;
  }

  function tokenizeComplexSelector(sel) {
    const tokens = [];
    let i = 0;
    const s = sel.trim();
    const len = s.length;
    while (i < len) {
      let depth = 0;
      let q = '';
      let start = i;
      while (i < len) {
        const ch = s[i];
        if (q) { if (ch === q) q = ''; i++; }
        else if (ch === '"' || ch === "'") { q = ch; i++; }
        else if (ch === '(' || ch === '[') { depth++; i++; }
        else if (ch === ')' || ch === ']') { depth = Math.max(0, depth - 1); i++; }
        else if (depth === 0 && (ch === ' ' || ch === '\t' || ch === '\n' || ch === '>' || ch === '+' || ch === '~')) {
          break;
        } else {
          i++;
        }
      }
      if (i > start) tokens.push({ type: 'compound', value: s.slice(start, i) });
      let comb = '';
      while (i < len && /\s/.test(s[i])) { comb = ' '; i++; }
      if (i < len && (s[i] === '>' || s[i] === '+' || s[i] === '~')) {
        comb = s[i];
        i++;
        while (i < len && /\s/.test(s[i])) i++;
      }
      if (comb && i < len) tokens.push({ type: 'comb', value: comb });
    }
    return tokens;
  }

  function matchComplex(el, tokens, idx) {
    if (!matchCompound(el, tokens[idx].value)) return false;
    if (idx === 0) return true;
    const comb = tokens[idx - 1].value;
    const prevIdx = idx - 2;
    if (comb === '>') {
      return Boolean(el.parentElement && matchComplex(el.parentElement, tokens, prevIdx));
    }
    if (comb === ' ') {
      let p = el.parentElement;
      while (p) {
        if (matchComplex(p, tokens, prevIdx)) return true;
        p = p.parentElement;
      }
      return false;
    }
    if (comb === '+') {
      return Boolean(el.previousElementSibling && matchComplex(el.previousElementSibling, tokens, prevIdx));
    }
    if (comb === '~') {
      let s = el.previousElementSibling;
      while (s) {
        if (matchComplex(s, tokens, prevIdx)) return true;
        s = s.previousElementSibling;
      }
      return false;
    }
    return false;
  }

  function matchSelector(el, selector) {
    const list = splitSelectorList(String(selector));
    for (const part of list) {
      const tokens = tokenizeComplexSelector(part);
      if (tokens.length > 0 && matchComplex(el, tokens, tokens.length - 1)) {
        return true;
      }
    }
    return false;
  }

  // ---- NodeFilter & TreeWalker ----
  const NodeFilter = {
    SHOW_ALL: 0xFFFFFFFF,
    SHOW_ELEMENT: 0x1,
    SHOW_TEXT: 0x4,
    SHOW_COMMENT: 0x80,
    SHOW_DOCUMENT: 0x100,
    SHOW_DOCUMENT_FRAGMENT: 0x400,
    FILTER_ACCEPT: 1,
    FILTER_REJECT: 2,
    FILTER_SKIP: 3,
  };

  function nodeMatchesShow(node, whatToShow) {
    const bit = 1 << (node.nodeType - 1);
    return (whatToShow & bit) !== 0;
  }

  class TreeWalker {
    constructor(root, whatToShow = NodeFilter.SHOW_ALL, filter = null) {
      this.root = root;
      this.whatToShow = whatToShow >>> 0;
      this.filter = filter;
      this.currentNode = root;
    }
    _accept(node) {
      if (!nodeMatchesShow(node, this.whatToShow)) return NodeFilter.FILTER_SKIP;
      if (!this.filter) return NodeFilter.FILTER_ACCEPT;
      if (typeof this.filter === 'function') return this.filter(node);
      if (typeof this.filter.acceptNode === 'function') return this.filter.acceptNode(node);
      return NodeFilter.FILTER_ACCEPT;
    }
    parentNode() {
      let node = this.currentNode;
      while (node && node !== this.root) {
        node = node.parentNode;
        if (node && this._accept(node) === NodeFilter.FILTER_ACCEPT) {
          this.currentNode = node;
          return node;
        }
      }
      return null;
    }
    firstChild() {
      return this._traverseChildren(true);
    }
    lastChild() {
      return this._traverseChildren(false);
    }
    _traverseChildren(first) {
      let node = first ? this.currentNode.firstChild : this.currentNode.lastChild;
      while (node) {
        const res = this._accept(node);
        if (res === NodeFilter.FILTER_ACCEPT) {
          this.currentNode = node;
          return node;
        }
        if (res === NodeFilter.FILTER_SKIP) {
          const child = first ? node.firstChild : node.lastChild;
          if (child) {
            node = child;
            continue;
          }
        }
        while (node) {
          const sib = first ? node.nextSibling : node.previousSibling;
          if (sib) {
            node = sib;
            break;
          }
          const parent = node.parentNode;
          if (!parent || parent === this.root || parent === this.currentNode) return null;
          node = parent;
        }
      }
      return null;
    }
    nextSibling() {
      return this._traverseSiblings(true);
    }
    previousSibling() {
      return this._traverseSiblings(false);
    }
    _traverseSiblings(next) {
      let node = this.currentNode;
      if (node === this.root) return null;
      while (true) {
        let sib = next ? node.nextSibling : node.previousSibling;
        while (sib) {
          node = sib;
          const res = this._accept(node);
          if (res === NodeFilter.FILTER_ACCEPT) {
            this.currentNode = node;
            return node;
          }
          sib = next ? node.firstChild : node.lastChild;
          if (res === NodeFilter.FILTER_REJECT || !sib) {
            sib = next ? node.nextSibling : node.previousSibling;
          }
        }
        node = node.parentNode;
        if (!node || node === this.root) return null;
        if (this._accept(node) === NodeFilter.FILTER_ACCEPT) return null;
      }
    }
    nextNode() {
      let node = this.currentNode;
      let res = NodeFilter.FILTER_ACCEPT;
      while (true) {
        while (res !== NodeFilter.FILTER_REJECT && node.firstChild) {
          node = node.firstChild;
          res = this._accept(node);
          if (res === NodeFilter.FILTER_ACCEPT) {
            this.currentNode = node;
            return node;
          }
        }
        let temp = node;
        while (temp) {
          if (temp === this.root) return null;
          if (temp.nextSibling) {
            node = temp.nextSibling;
            break;
          }
          temp = temp.parentNode;
        }
        if (!temp) return null;
        res = this._accept(node);
        if (res === NodeFilter.FILTER_ACCEPT) {
          this.currentNode = node;
          return node;
        }
      }
    }
    previousNode() {
      let node = this.currentNode;
      while (node !== this.root) {
        let sib = node.previousSibling;
        while (sib) {
          node = sib;
          let res = this._accept(node);
          while (res !== NodeFilter.FILTER_REJECT && node.lastChild) {
            node = node.lastChild;
            res = this._accept(node);
          }
          if (res === NodeFilter.FILTER_ACCEPT) {
            this.currentNode = node;
            return node;
          }
          sib = node.previousSibling;
        }
        if (node === this.root || !node.parentNode) return null;
        node = node.parentNode;
        if (this._accept(node) === NodeFilter.FILTER_ACCEPT) {
          this.currentNode = node;
          return node;
        }
      }
      return null;
    }
  }

  // ---- Node hierarchy ----
  class Node extends EventTarget {
    constructor(id, nodeType, nodeName) {
      super();
      this._id = id;
      this.nodeType = nodeType;
      this.nodeName = nodeName;
      this.parentNode = null;
      this.childNodes = [];
      this.ownerDocument = nodeType === 9 ? null : (g.document || null);
      if (id >= 0) _nodesById.set(id, this);
    }
    get parentElement() {
      return this.parentNode && this.parentNode.nodeType === 1 ? this.parentNode : null;
    }
    get firstChild() {
      return this.childNodes.length ? this.childNodes[0] : null;
    }
    get lastChild() {
      return this.childNodes.length ? this.childNodes[this.childNodes.length - 1] : null;
    }
    get previousSibling() {
      if (!this.parentNode) return null;
      const siblings = this.parentNode.childNodes;
      const idx = siblings.indexOf(this);
      return idx > 0 ? siblings[idx - 1] : null;
    }
    get nextSibling() {
      if (!this.parentNode) return null;
      const siblings = this.parentNode.childNodes;
      const idx = siblings.indexOf(this);
      return idx >= 0 && idx + 1 < siblings.length ? siblings[idx + 1] : null;
    }
    get isConnected() {
      let cur = this;
      while (cur) {
        if (cur === g.document) return true;
        cur = cur.parentNode;
      }
      return false;
    }
    getRootNode() {
      let cur = this;
      while (cur.parentNode) cur = cur.parentNode;
      return cur;
    }
    hasChildNodes() {
      return this.childNodes.length > 0;
    }
    contains(other) {
      let cur = other;
      while (cur) {
        if (cur === this) return true;
        cur = cur.parentNode;
      }
      return false;
    }
    compareDocumentPosition(other) {
      if (!other || this === other) return 0;
      if (this._id >= 0 && other._id >= 0) {
        return host.compareDocumentPosition(this._id, other._id);
      }
      if (this.contains(other)) return Node.DOCUMENT_POSITION_CONTAINED_BY | Node.DOCUMENT_POSITION_FOLLOWING;
      if (other.contains(this)) return Node.DOCUMENT_POSITION_CONTAINS | Node.DOCUMENT_POSITION_PRECEDING;
      const chainA = [];
      const chainB = [];
      for (let c = this; c; c = c.parentNode) chainA.push(c);
      for (let c = other; c; c = c.parentNode) chainB.push(c);
      chainA.reverse();
      chainB.reverse();
      if (chainA[0] !== chainB[0]) {
        return Node.DOCUMENT_POSITION_DISCONNECTED | Node.DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC | Node.DOCUMENT_POSITION_FOLLOWING;
      }
      let i = 0;
      while (i < chainA.length && i < chainB.length && chainA[i] === chainB[i]) i++;
      const common = chainA[i - 1];
      const posA = common.childNodes.indexOf(chainA[i]);
      const posB = common.childNodes.indexOf(chainB[i]);
      return posA < posB ? Node.DOCUMENT_POSITION_FOLLOWING : Node.DOCUMENT_POSITION_PRECEDING;
    }
    appendChild(child) {
      return this.insertBefore(child, null);
    }
    insertBefore(child, refNode) {
      if (child.nodeType === 11) {
        const items = child.childNodes.slice();
        for (const item of items) {
          this.insertBefore(item, refNode);
        }
        return child;
      }
      if (child.parentNode) {
        child.parentNode.removeChild(child);
      }
      const idx = refNode ? this.childNodes.indexOf(refNode) : -1;
      const prevSib = idx >= 0 ? (idx > 0 ? this.childNodes[idx - 1] : null) : this.lastChild;
      const nextSib = idx >= 0 ? this.childNodes[idx] : null;
      if (idx >= 0) {
        this.childNodes.splice(idx, 0, child);
      } else {
        this.childNodes.push(child);
      }
      child.parentNode = this;
      if (this._id >= 0 && child._id >= 0) {
        const refId = idx >= 0 && refNode._id >= 0 ? refNode._id : -1;
        host.insertBefore(this._id, child._id, refId);
      }
      _notifyMutation({
        type: 'childList',
        target: this,
        addedNodes: [child],
        removedNodes: [],
        previousSibling: prevSib,
        nextSibling: nextSib,
      });
      return child;
    }
    removeChild(child) {
      const idx = this.childNodes.indexOf(child);
      if (idx < 0) return child;
      const prevSib = idx > 0 ? this.childNodes[idx - 1] : null;
      const nextSib = idx + 1 < this.childNodes.length ? this.childNodes[idx + 1] : null;
      this.childNodes.splice(idx, 1);
      child.parentNode = null;
      if (g.document && child.contains(g.document.activeElement)) {
        g.document.activeElement = g.document.body;
      }
      if (this._id >= 0 && child._id >= 0) {
        host.removeChild(this._id, child._id);
      }
      _notifyMutation({
        type: 'childList',
        target: this,
        addedNodes: [],
        removedNodes: [child],
        previousSibling: prevSib,
        nextSibling: nextSib,
      });
      return child;
    }
    replaceChild(newChild, oldChild) {
      this.insertBefore(newChild, oldChild);
      return this.removeChild(oldChild);
    }
    remove() {
      if (this.parentNode) this.parentNode.removeChild(this);
    }
    cloneNode(deep = false) {
      const doc = this.ownerDocument || g.document;
      if (this.nodeType === 3) return doc.createTextNode(this._data);
      if (this.nodeType === 8) return doc.createComment(this._data);
      if (this.nodeType === 11) {
        const f = doc.createDocumentFragment();
        if (deep) {
          for (const c of this.childNodes) f.appendChild(c.cloneNode(true));
        }
        return f;
      }
      if (this.nodeType === 1) {
        const clone = doc.createElement(this.localName);
        for (const [k, v] of this._attrs.entries()) clone.setAttribute(k, v);
        if (deep) {
          for (const c of this.childNodes) clone.appendChild(c.cloneNode(true));
        }
        return clone;
      }
      return this;
    }
    get textContent() {
      if (this.nodeType === 3 || this.nodeType === 8) return this._data;
      let out = '';
      for (const c of this.childNodes) {
        if (c.nodeType !== 8) out += c.textContent;
      }
      return out;
    }
    set textContent(val) {
      const s = val === null || val === undefined ? '' : String(val);
      if (this.nodeType === 3 || this.nodeType === 8) {
        const old = this._data;
        this._data = s;
        if (this._id >= 0) host.setText(this._id, s);
        _notifyMutation({ type: 'characterData', target: this, oldValue: old });
        return;
      }
      const removed = this.childNodes.slice();
      for (const c of removed) {
        c.parentNode = null;
        if (this._id >= 0 && c._id >= 0) {
          host.removeChild(this._id, c._id);
        }
      }
      this.childNodes.length = 0;
      const added = [];
      if (s.length > 0) {
        const doc = this.ownerDocument || g.document;
        const t = doc ? doc.createTextNode(s) : new Text(-1, s);
        t.parentNode = this;
        this.childNodes.push(t);
        if (this._id >= 0 && t._id >= 0) {
          host.insertBefore(this._id, t._id, -1);
        }
        added.push(t);
      }
      if (removed.length > 0 || added.length > 0) {
        _notifyMutation({ type: 'childList', target: this, addedNodes: added, removedNodes: removed });
      }
    }
    get nodeValue() {
      return this.nodeType === 3 || this.nodeType === 8 ? this._data : null;
    }
    set nodeValue(val) {
      if (this.nodeType === 3 || this.nodeType === 8) {
        this.textContent = val;
      }
    }
  }
  Node.ELEMENT_NODE = 1;
  Node.ATTRIBUTE_NODE = 2;
  Node.TEXT_NODE = 3;
  Node.COMMENT_NODE = 8;
  Node.DOCUMENT_NODE = 9;
  Node.DOCUMENT_FRAGMENT_NODE = 11;
  Node.DOCUMENT_POSITION_DISCONNECTED = 1;
  Node.DOCUMENT_POSITION_PRECEDING = 2;
  Node.DOCUMENT_POSITION_FOLLOWING = 4;
  Node.DOCUMENT_POSITION_CONTAINS = 8;
  Node.DOCUMENT_POSITION_CONTAINED_BY = 16;
  Node.DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC = 32;

  class Text extends Node {
    constructor(id, data) {
      super(id, 3, '#text');
      this._data = String(data ?? '');
    }
    get data() { return this._data; }
    set data(v) { this.textContent = v; }
    get length() { return this._data.length; }
  }

  class Comment extends Node {
    constructor(id, data) {
      super(id, 8, '#comment');
      this._data = String(data ?? '');
    }
    get data() { return this._data; }
    set data(v) { this._data = String(v ?? ''); }
  }

  class DocumentFragment extends Node {
    constructor() {
      super(-1, 11, '#document-fragment');
    }
    get children() { return this.childNodes.filter((n) => n.nodeType === 1); }
    get firstElementChild() { return this.childNodes.find((n) => n.nodeType === 1) || null; }
    get lastElementChild() {
      for (let i = this.childNodes.length - 1; i >= 0; i--) {
        if (this.childNodes[i].nodeType === 1) return this.childNodes[i];
      }
      return null;
    }
    querySelector(sel) {
      for (const c of this.childNodes) {
        if (c.nodeType === 1) {
          if (c.matches(sel)) return c;
          const found = c.querySelector(sel);
          if (found) return found;
        }
      }
      return null;
    }
    querySelectorAll(sel) {
      const out = [];
      const walk = (node) => {
        for (const c of node.childNodes) {
          if (c.nodeType === 1) {
            if (c.matches(sel)) out.push(c);
            walk(c);
          }
        }
      };
      walk(this);
      return out;
    }
  }

  function createDatasetProxy(el) {
    const toAttr = (prop) => 'data-' + String(prop).replace(/[A-Z]/g, (m) => '-' + m.toLowerCase());
    const toProp = (attr) => attr.slice(5).replace(/-([a-z])/g, (_, c) => c.toUpperCase());
    return new Proxy({}, {
      get(_t, prop) {
        if (typeof prop === 'symbol') return undefined;
        const v = el.getAttribute(toAttr(prop));
        return v === null ? undefined : v;
      },
      set(_t, prop, value) {
        if (typeof prop === 'symbol') return true;
        el.setAttribute(toAttr(prop), String(value));
        return true;
      },
      deleteProperty(_t, prop) {
        if (typeof prop === 'symbol') return true;
        el.removeAttribute(toAttr(prop));
        return true;
      },
      has(_t, prop) {
        if (typeof prop === 'symbol') return false;
        return el.hasAttribute(toAttr(prop));
      },
      ownKeys() {
        const keys = [];
        for (const k of el._attrs.keys()) {
          if (k.startsWith('data-')) keys.push(toProp(k));
        }
        return keys;
      },
      getOwnPropertyDescriptor(_t, prop) {
        const v = el.getAttribute(toAttr(prop));
        if (v === null) return undefined;
        return { configurable: true, enumerable: true, value: v, writable: true };
      },
    });
  }

  const NATIVELY_FOCUSABLE_TAGS = new Set(['button', 'input', 'select', 'textarea']);

  class Element extends Node {
    constructor(id, tag) {
      const lower = String(tag).toLowerCase();
      super(id, 1, lower.toUpperCase());
      this.localName = lower;
      this.tagName = lower.toUpperCase();
      this.namespaceURI = 'http://www.w3.org/1999/xhtml';
      this._attrs = new Map();
      this._style = null;
      this._classList = null;
      this._dataset = null;
      this._value = '';
      this._checked = false;
      this._scrollTop = 0;
      this._scrollLeft = 0;
      this._capturedPointers = null;
    }
    get style() {
      if (!this._style) this._style = createStyleDeclaration(this);
      return this._style;
    }
    get classList() {
      if (!this._classList) this._classList = new DOMTokenList(this);
      return this._classList;
    }
    get dataset() {
      if (!this._dataset) this._dataset = createDatasetProxy(this);
      return this._dataset;
    }
    get id() { return this._attrs.get('id') || ''; }
    set id(v) { this.setAttribute('id', String(v)); }
    get className() { return this._attrs.get('class') || ''; }
    set className(v) { this.setAttribute('class', String(v)); }
    get role() { return this.getAttribute('role') || ''; }
    set role(v) {
      if (v === null || v === undefined) this.removeAttribute('role');
      else this.setAttribute('role', String(v));
    }
    get title() { return this.getAttribute('title') || ''; }
    set title(v) { this.setAttribute('title', String(v)); }
    get name() { return this.getAttribute('name') || ''; }
    set name(v) { this.setAttribute('name', String(v)); }
    get placeholder() { return this.getAttribute('placeholder') || ''; }
    set placeholder(v) { this.setAttribute('placeholder', String(v)); }
    get href() { return this.getAttribute('href') || ''; }
    set href(v) { this.setAttribute('href', String(v)); }
    get htmlFor() { return this.getAttribute('for') || ''; }
    set htmlFor(v) { this.setAttribute('for', String(v)); }
    get dir() { return this.getAttribute('dir') || ''; }
    set dir(v) { this.setAttribute('dir', String(v)); }
    get hidden() { return this.hasAttribute('hidden'); }
    set hidden(v) {
      if (v) this.setAttribute('hidden', '');
      else this.removeAttribute('hidden');
    }
    get inert() { return this.hasAttribute('inert'); }
    set inert(v) {
      if (v) this.setAttribute('inert', '');
      else this.removeAttribute('inert');
    }
    get ariaHidden() { return this.getAttribute('aria-hidden'); }
    set ariaHidden(v) {
      if (v === null || v === undefined) this.removeAttribute('aria-hidden');
      else this.setAttribute('aria-hidden', String(v));
    }
    get ariaLabel() { return this.getAttribute('aria-label'); }
    set ariaLabel(v) {
      if (v === null || v === undefined) this.removeAttribute('aria-label');
      else this.setAttribute('aria-label', String(v));
    }
    get ariaExpanded() { return this.getAttribute('aria-expanded'); }
    set ariaExpanded(v) {
      if (v === null || v === undefined) this.removeAttribute('aria-expanded');
      else this.setAttribute('aria-expanded', String(v));
    }
    get ariaSelected() { return this.getAttribute('aria-selected'); }
    set ariaSelected(v) {
      if (v === null || v === undefined) this.removeAttribute('aria-selected');
      else this.setAttribute('aria-selected', String(v));
    }
    get ariaDisabled() { return this.getAttribute('aria-disabled'); }
    set ariaDisabled(v) {
      if (v === null || v === undefined) this.removeAttribute('aria-disabled');
      else this.setAttribute('aria-disabled', String(v));
    }
    get ariaChecked() { return this.getAttribute('aria-checked'); }
    set ariaChecked(v) {
      if (v === null || v === undefined) this.removeAttribute('aria-checked');
      else this.setAttribute('aria-checked', String(v));
    }
    get value() { return this._value; }
    set value(v) {
      this._value = v === null || v === undefined ? '' : String(v);
      if (this._id >= 0) host.setInputValue(this._id, this._value);
    }
    get checked() { return this._checked; }
    set checked(v) {
      this._checked = Boolean(v);
      if (this._checked) this.setAttribute('checked', '');
      else this.removeAttribute('checked');
    }
    get disabled() { return this.hasAttribute('disabled'); }
    set disabled(v) {
      if (v) this.setAttribute('disabled', '');
      else this.removeAttribute('disabled');
    }
    get readOnly() { return this.hasAttribute('readonly'); }
    set readOnly(v) {
      if (v) this.setAttribute('readonly', '');
      else this.removeAttribute('readonly');
    }
    get required() { return this.hasAttribute('required'); }
    set required(v) {
      if (v) this.setAttribute('required', '');
      else this.removeAttribute('required');
    }
    get type() {
      const t = this.getAttribute('type');
      if (t !== null) return t;
      if (this.localName === 'button') return 'submit';
      if (this.localName === 'input') return 'text';
      return '';
    }
    set type(v) { this.setAttribute('type', String(v)); }
    get tabIndex() {
      const v = this.getAttribute('tabindex');
      if (v !== null) {
        const n = parseInt(v, 10);
        if (!Number.isNaN(n)) return n;
      }
      if (NATIVELY_FOCUSABLE_TAGS.has(this.localName)) return 0;
      if (this.localName === 'a' && this.hasAttribute('href')) return 0;
      return -1;
    }
    set tabIndex(v) { this.setAttribute('tabindex', String(v)); }
    get form() { return this.closest('form'); }
    get innerHTML() { return this.textContent; }
    set innerHTML(v) {
      if (v === '' || v === null || v === undefined) {
        const copy = this.childNodes.slice();
        for (const c of copy) this.removeChild(c);
      } else {
        this.textContent = String(v);
      }
    }
    get children() {
      return this.childNodes.filter((n) => n.nodeType === 1);
    }
    get childElementCount() {
      return this.children.length;
    }
    get firstElementChild() {
      return this.childNodes.find((n) => n.nodeType === 1) || null;
    }
    get lastElementChild() {
      for (let i = this.childNodes.length - 1; i >= 0; i--) {
        if (this.childNodes[i].nodeType === 1) return this.childNodes[i];
      }
      return null;
    }
    get previousElementSibling() {
      let cur = this.previousSibling;
      while (cur) {
        if (cur.nodeType === 1) return cur;
        cur = cur.previousSibling;
      }
      return null;
    }
    get nextElementSibling() {
      let cur = this.nextSibling;
      while (cur) {
        if (cur.nodeType === 1) return cur;
        cur = cur.nextSibling;
      }
      return null;
    }
    append(...nodes) {
      for (const n of nodes) {
        this.appendChild(typeof n === 'string' ? (this.ownerDocument || g.document).createTextNode(n) : n);
      }
    }
    prepend(...nodes) {
      const first = this.firstChild;
      for (const n of nodes) {
        this.insertBefore(typeof n === 'string' ? (this.ownerDocument || g.document).createTextNode(n) : n, first);
      }
    }
    before(...nodes) {
      if (!this.parentNode) return;
      for (const n of nodes) {
        this.parentNode.insertBefore(typeof n === 'string' ? (this.ownerDocument || g.document).createTextNode(n) : n, this);
      }
    }
    after(...nodes) {
      if (!this.parentNode) return;
      const next = this.nextSibling;
      for (const n of nodes) {
        this.parentNode.insertBefore(typeof n === 'string' ? (this.ownerDocument || g.document).createTextNode(n) : n, next);
      }
    }
    replaceWith(...nodes) {
      this.before(...nodes);
      this.remove();
    }
    insertAdjacentElement(position, element) {
      if (!element) return null;
      const pos = String(position).toLowerCase();
      if (pos === 'beforebegin') {
        if (!this.parentNode) return null;
        return this.parentNode.insertBefore(element, this);
      }
      if (pos === 'afterbegin') {
        return this.insertBefore(element, this.firstChild);
      }
      if (pos === 'beforeend') {
        return this.appendChild(element);
      }
      if (pos === 'afterend') {
        if (!this.parentNode) return null;
        return this.parentNode.insertBefore(element, this.nextSibling);
      }
      return null;
    }
    insertAdjacentText(position, text) {
      const t = (this.ownerDocument || g.document).createTextNode(String(text));
      this.insertAdjacentElement(position, t);
    }
    insertAdjacentHTML(position, text) {
      this.insertAdjacentText(position, text);
    }
    setAttribute(name, value) {
      const k = String(name).toLowerCase();
      const v = String(value);
      const oldVal = this._attrs.has(k) ? this._attrs.get(k) : null;
      this._attrs.set(k, v);
      if (k === 'style' && this._style) this._style._syncFromAttr(v);
      if (k === 'value') this._value = v;
      if (k === 'checked') this._checked = true;
      if (this._id >= 0) host.setAttribute(this._id, k, v);
      _notifyMutation({ type: 'attributes', target: this, attributeName: k, oldValue: oldVal });
    }
    setAttributeNS(_ns, name, value) {
      this.setAttribute(name, value);
    }
    getAttribute(name) {
      const k = String(name).toLowerCase();
      return this._attrs.has(k) ? this._attrs.get(k) : null;
    }
    getAttributeNS(_ns, name) {
      return this.getAttribute(name);
    }
    hasAttribute(name) {
      return this._attrs.has(String(name).toLowerCase());
    }
    hasAttributes() {
      return this._attrs.size > 0;
    }
    getAttributeNames() {
      return Array.from(this._attrs.keys());
    }
    toggleAttribute(name, force) {
      const k = String(name).toLowerCase();
      const has = this._attrs.has(k);
      if (force === undefined) {
        if (has) { this.removeAttribute(k); return false; }
        this.setAttribute(k, ''); return true;
      }
      if (force) { if (!has) this.setAttribute(k, ''); return true; }
      this.removeAttribute(k); return false;
    }
    removeAttribute(name) {
      const k = String(name).toLowerCase();
      if (!this._attrs.has(k)) return;
      const oldVal = this._attrs.get(k);
      this._attrs.delete(k);
      if (k === 'style' && this._style) this._style._syncFromAttr('');
      if (k === 'checked') this._checked = false;
      if (this._id >= 0) host.removeAttribute(this._id, k);
      _notifyMutation({ type: 'attributes', target: this, attributeName: k, oldValue: oldVal });
    }
    removeAttributeNS(_ns, name) {
      this.removeAttribute(name);
    }
    getBoundingClientRect() {
      if (this._id < 0) return new DOMRect(0, 0, 0, 0);
      const x = host.getRectX(this._id);
      const y = host.getRectY(this._id);
      const width = host.getRectW(this._id);
      const height = host.getRectH(this._id);
      return new DOMRect(x, y, width, height);
    }
    getClientRects() {
      const r = this.getBoundingClientRect();
      return r.width > 0 || r.height > 0 ? [r] : [];
    }
    get offsetParent() {
      if (this === g.document.body || this === g.document.documentElement) return null;
      let cur = this.parentElement;
      while (cur) {
        if (cur === g.document.body) return cur;
        const pos = g.getComputedStyle(cur).position;
        if (pos && pos !== 'static') return cur;
        cur = cur.parentElement;
      }
      return g.document.body;
    }
    get offsetLeft() {
      const op = this.offsetParent;
      const r = this.getBoundingClientRect();
      if (!op) return Math.round(r.left);
      return Math.round(r.left - op.getBoundingClientRect().left);
    }
    get offsetTop() {
      const op = this.offsetParent;
      const r = this.getBoundingClientRect();
      if (!op) return Math.round(r.top);
      return Math.round(r.top - op.getBoundingClientRect().top);
    }
    get offsetWidth() { return Math.round(this._id >= 0 ? host.getRectW(this._id) : 0); }
    get offsetHeight() { return Math.round(this._id >= 0 ? host.getRectH(this._id) : 0); }
    get clientLeft() { return 0; }
    get clientTop() { return 0; }
    get clientWidth() { return Math.round(this._id >= 0 ? host.getRectW(this._id) : 0); }
    get clientHeight() { return Math.round(this._id >= 0 ? host.getRectH(this._id) : 0); }
    get scrollWidth() { return this.clientWidth; }
    get scrollHeight() {
      let maxBottom = this.getBoundingClientRect().bottom;
      for (const c of this.children) {
        const cb = c.getBoundingClientRect().bottom;
        if (cb > maxBottom) maxBottom = cb;
      }
      const ownTop = this.getBoundingClientRect().top;
      return Math.max(this.clientHeight, Math.round(maxBottom - ownTop));
    }
    get scrollTop() { return this._scrollTop; }
    set scrollTop(v) { this._scrollTop = Math.max(0, Number(v) || 0); }
    get scrollLeft() { return this._scrollLeft; }
    set scrollLeft(v) { this._scrollLeft = Math.max(0, Number(v) || 0); }
    scrollIntoView() {}
    scrollTo(x, y) {
      if (typeof x === 'object' && x !== null) {
        if (x.left !== undefined) this.scrollLeft = x.left;
        if (x.top !== undefined) this.scrollTop = x.top;
      } else {
        if (x !== undefined) this.scrollLeft = x;
        if (y !== undefined) this.scrollTop = y;
      }
    }
    scrollBy(x, y) {
      if (typeof x === 'object' && x !== null) {
        this.scrollLeft += Number(x.left) || 0;
        this.scrollTop += Number(x.top) || 0;
      } else {
        this.scrollLeft += Number(x) || 0;
        this.scrollTop += Number(y) || 0;
      }
    }
    setPointerCapture(pointerId) {
      if (!this._capturedPointers) this._capturedPointers = new Set();
      this._capturedPointers.add(pointerId);
    }
    releasePointerCapture(pointerId) {
      if (this._capturedPointers) this._capturedPointers.delete(pointerId);
    }
    hasPointerCapture(pointerId) {
      return Boolean(this._capturedPointers && this._capturedPointers.has(pointerId));
    }
    focus(_options) {
      if (this.disabled || !this.isConnected) return;
      const prev = g.document.activeElement;
      if (prev === this) return;
      g.document.activeElement = this;
      host.setFocus(this._id);
      if (prev && prev !== g.document.body && typeof prev.dispatchEvent === 'function') {
        prev.dispatchEvent(new FocusEvent('blur', { bubbles: false, relatedTarget: this }));
        prev.dispatchEvent(new FocusEvent('focusout', { bubbles: true, relatedTarget: this }));
      }
      this.dispatchEvent(new FocusEvent('focus', { bubbles: false, relatedTarget: prev }));
      this.dispatchEvent(new FocusEvent('focusin', { bubbles: true, relatedTarget: prev }));
    }
    blur() {
      if (g.document.activeElement !== this) return;
      g.document.activeElement = g.document.body;
      host.setFocus(-1);
      this.dispatchEvent(new FocusEvent('blur', { bubbles: false, relatedTarget: null }));
      this.dispatchEvent(new FocusEvent('focusout', { bubbles: true, relatedTarget: null }));
    }
    click() {
      if (this.disabled) return;
      const r = this.getBoundingClientRect();
      this.dispatchEvent(
        new MouseEvent('click', {
          bubbles: true,
          cancelable: true,
          clientX: r.left + r.width / 2,
          clientY: r.top + r.height / 2,
        })
      );
    }
    matches(selector) {
      return matchSelector(this, selector);
    }
    closest(selector) {
      let cur = this;
      while (cur && cur.nodeType === 1) {
        if (cur.matches(selector)) return cur;
        cur = cur.parentElement;
      }
      return null;
    }
    querySelector(selector) {
      for (const c of this.childNodes) {
        if (c.nodeType === 1) {
          if (c.matches(selector)) return c;
          const found = c.querySelector(selector);
          if (found) return found;
        }
      }
      return null;
    }
    querySelectorAll(selector) {
      const out = [];
      const walk = (node) => {
        for (const c of node.childNodes) {
          if (c.nodeType === 1) {
            if (c.matches(selector)) out.push(c);
            walk(c);
          }
        }
      };
      walk(this);
      return out;
    }
    getElementsByTagName(tag) {
      const lower = String(tag).toLowerCase();
      return this.querySelectorAll(lower === '*' ? '*' : lower);
    }
    getElementsByClassName(cls) {
      const names = String(cls).trim().split(/\s+/).filter(Boolean);
      if (names.length === 0) return [];
      return this.querySelectorAll(names.map((n) => '.' + n).join(''));
    }
  }

  class HTMLElement extends Element {}
  const GLOBAL_EVENT_HANDLERS = [
    'oninput', 'onchange', 'onclick', 'ondblclick', 'oncontextmenu',
    'onmousedown', 'onmouseup', 'onmousemove', 'onmouseenter', 'onmouseleave', 'onmouseover', 'onmouseout',
    'onpointerdown', 'onpointerup', 'onpointermove', 'onpointerenter', 'onpointerleave', 'onpointercancel',
    'onkeydown', 'onkeyup', 'onkeypress', 'onfocus', 'onblur', 'onfocusin', 'onfocusout',
    'onsubmit', 'onreset', 'onscroll', 'onwheel', 'onselect',
    'oncompositionstart', 'oncompositionupdate', 'oncompositionend',
    'onanimationstart', 'onanimationend', 'onanimationiteration', 'ontransitionend',
  ];
  for (const evProp of GLOBAL_EVENT_HANDLERS) {
    Element.prototype[evProp] = null;
  }
  class HTMLDivElement extends HTMLElement {}
  class HTMLSpanElement extends HTMLElement {}
  class HTMLLabelElement extends HTMLElement {}
  class HTMLButtonElement extends HTMLElement {}
  class HTMLFormElement extends HTMLElement {
    submit() {
      this.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
    }
    requestSubmit() { this.submit(); }
    reset() {
      this.dispatchEvent(new Event('reset', { bubbles: true, cancelable: false }));
    }
  }
  class HTMLAnchorElement extends HTMLElement {}
  class HTMLImageElement extends HTMLElement {}
  class HTMLCanvasElement extends HTMLElement {}
  class HTMLStyleElement extends HTMLElement {}
  class HTMLIFrameElement extends HTMLElement {}
  class HTMLDialogElement extends HTMLElement {}

  class HTMLInputElement extends HTMLElement {
    get value() { return this._value; }
    set value(v) {
      this._value = v === null || v === undefined ? '' : String(v);
      if (this._id >= 0) host.setInputValue(this._id, this._value);
    }
    get checked() { return this._checked; }
    set checked(v) {
      this._checked = Boolean(v);
      if (this._checked) this.setAttribute('checked', '');
      else this.removeAttribute('checked');
    }
    select() {}
    setSelectionRange() {}
  }

  class HTMLTextAreaElement extends HTMLElement {
    get value() { return this._value; }
    set value(v) {
      this._value = v === null || v === undefined ? '' : String(v);
      if (this._id >= 0) host.setInputValue(this._id, this._value);
    }
    select() {}
    setSelectionRange() {}
  }

  class HTMLOptionElement extends HTMLElement {
    get value() {
      const a = this.getAttribute('value');
      return a !== null ? a : this.textContent;
    }
    set value(v) { this.setAttribute('value', String(v)); }
    get selected() { return this.hasAttribute('selected'); }
    set selected(v) {
      if (v) this.setAttribute('selected', '');
      else this.removeAttribute('selected');
    }
  }

  class HTMLSelectElement extends HTMLElement {
    get value() { return this._value; }
    set value(v) {
      this._value = v === null || v === undefined ? '' : String(v);
      if (this._id >= 0) host.setInputValue(this._id, this._value);
    }
    get options() {
      return this.querySelectorAll('option');
    }
    get selectedIndex() {
      const opts = this.options;
      for (let i = 0; i < opts.length; i++) {
        if (opts[i].value === this._value) return i;
      }
      return opts.length > 0 ? 0 : -1;
    }
    set selectedIndex(idx) {
      const opts = this.options;
      if (idx >= 0 && idx < opts.length) this.value = opts[idx].value;
    }
  }

  class SVGElement extends Element {
    constructor(id, tag) {
      super(id, tag);
      this.namespaceURI = 'http://www.w3.org/2000/svg';
    }
  }
  class SVGSVGElement extends SVGElement {}
  class ShadowRoot extends DocumentFragment {}
  class Window extends EventTarget {}
  class NodeList extends Array {}
  class HTMLCollection extends Array {}
  class DOMException extends Error {
    constructor(message = '', name = 'Error') {
      super(message);
      this.name = name;
    }
  }

  const SELECTION_STUB = {
    rangeCount: 0,
    isCollapsed: true,
    anchorNode: null,
    focusNode: null,
    toString() { return ''; },
    removeAllRanges() {},
    addRange() {},
    collapse() {},
    getRangeAt() { return null; },
  };

  function instantiateElement(id, lower, isSvg) {
    if (isSvg) {
      return lower === 'svg' ? new SVGSVGElement(id, lower) : new SVGElement(id, lower);
    }
    switch (lower) {
      case 'div': return new HTMLDivElement(id, lower);
      case 'span': return new HTMLSpanElement(id, lower);
      case 'button': return new HTMLButtonElement(id, lower);
      case 'input': return new HTMLInputElement(id, lower);
      case 'textarea': return new HTMLTextAreaElement(id, lower);
      case 'select': return new HTMLSelectElement(id, lower);
      case 'option': return new HTMLOptionElement(id, lower);
      case 'form': return new HTMLFormElement(id, lower);
      case 'label': return new HTMLLabelElement(id, lower);
      case 'a': return new HTMLAnchorElement(id, lower);
      case 'img': return new HTMLImageElement(id, lower);
      case 'canvas': return new HTMLCanvasElement(id, lower);
      case 'style': return new HTMLStyleElement(id, lower);
      case 'iframe': return new HTMLIFrameElement(id, lower);
      case 'dialog': return new HTMLDialogElement(id, lower);
      case 'svg': return new SVGSVGElement(id, lower);
      default: return new HTMLElement(id, lower);
    }
  }

  class Document extends Node {
    constructor(docId, htmlId, headId, bodyId) {
      super(docId, 9, '#document');
      this.compatMode = 'CSS1Compat';
      this.readyState = 'complete';
      this.hidden = false;
      this.visibilityState = 'visible';
      this.styleSheets = [];
      this.documentElement = new HTMLElement(htmlId, 'html');
      this.head = new HTMLElement(headId, 'head');
      this.body = new HTMLElement(bodyId, 'body');
      this.documentElement.ownerDocument = this;
      this.head.ownerDocument = this;
      this.body.ownerDocument = this;
      this.documentElement.parentNode = this;
      this.head.parentNode = this.documentElement;
      this.body.parentNode = this.documentElement;
      this.childNodes.push(this.documentElement);
      this.documentElement.childNodes.push(this.head, this.body);
      this.activeElement = this.body;
      this.scrollingElement = this.documentElement;
      this.defaultView = g;
    }
    createElement(tag) {
      const lower = String(tag).toLowerCase();
      const id = host.createElement(lower);
      const el = instantiateElement(id, lower, false);
      el.ownerDocument = this;
      return el;
    }
    createElementNS(ns, tag) {
      const lower = String(tag).toLowerCase();
      const id = host.createElement(lower);
      const isSvg = ns === 'http://www.w3.org/2000/svg';
      const el = instantiateElement(id, lower, isSvg);
      el.ownerDocument = this;
      return el;
    }
    createTextNode(text) {
      const s = String(text ?? '');
      const id = host.createText(s);
      const t = new Text(id, s);
      t.ownerDocument = this;
      return t;
    }
    createComment(text) {
      const s = String(text ?? '');
      const id = host.createComment(s);
      const c = new Comment(id, s);
      c.ownerDocument = this;
      return c;
    }
    createDocumentFragment() {
      const f = new DocumentFragment();
      f.ownerDocument = this;
      return f;
    }
    createTreeWalker(root, whatToShow = NodeFilter.SHOW_ALL, filter = null) {
      return new TreeWalker(root, whatToShow, filter);
    }
    createEvent(type) {
      if (type === 'MouseEvents' || type === 'MouseEvent') return new MouseEvent('');
      if (type === 'CustomEvent') return new CustomEvent('');
      return new Event('');
    }
    getElementById(id) {
      const foundId = host.getElementById(String(id));
      if (foundId >= 0) return _nodesById.get(foundId) || null;
      return this.documentElement.querySelector('#' + id);
    }
    querySelector(sel) { return this.documentElement.querySelector(sel); }
    querySelectorAll(sel) { return this.documentElement.querySelectorAll(sel); }
    getElementsByTagName(tag) { return this.documentElement.getElementsByTagName(tag); }
    getElementsByClassName(cls) { return this.documentElement.getElementsByClassName(cls); }
    getSelection() { return SELECTION_STUB; }
    hasFocus() { return true; }
  }

  for (const evProp of GLOBAL_EVENT_HANDLERS) {
    Document.prototype[evProp] = null;
    if (!(evProp in g)) g[evProp] = null;
  }

  // ---- Timers, RAF, Microtasks, MessageChannel ----
  let _nextTimerId = 1;
  const _timers = new Map();
  let _nextRafId = 1;
  const _rafs = new Map();

  g.performance = {
    now: () => host.nowMs(),
    timeOrigin: Date.now(),
  };
  g.setTimeout = (fn, delay = 0, ...args) => {
    const id = _nextTimerId++;
    _timers.set(id, { fn, args, at: host.nowMs() + Math.max(0, Number(delay) || 0), interval: null });
    return id;
  };
  g.clearTimeout = (id) => { _timers.delete(id); };
  g.setInterval = (fn, delay = 0, ...args) => {
    const id = _nextTimerId++;
    const ms = Math.max(1, Number(delay) || 1);
    _timers.set(id, { fn, args, at: host.nowMs() + ms, interval: ms });
    return id;
  };
  g.clearInterval = (id) => { _timers.delete(id); };
  g.requestAnimationFrame = (fn) => {
    const id = _nextRafId++;
    _rafs.set(id, fn);
    return id;
  };
  g.cancelAnimationFrame = (id) => { _rafs.delete(id); };
  g.queueMicrotask = (fn) => { Promise.resolve().then(fn); };

  class MessagePort extends EventTarget {
    constructor() {
      super();
      this.onmessage = null;
      this._other = null;
    }
    postMessage(data) {
      const target = this._other;
      if (!target) return;
      g.setTimeout(() => {
        if (typeof target.onmessage === 'function') {
          target.onmessage({ data });
        }
      }, 0);
    }
    start() {}
    close() {}
  }

  class MessageChannel {
    constructor() {
      this.port1 = new MessagePort();
      this.port2 = new MessagePort();
      this.port1._other = this.port2;
      this.port2._other = this.port1;
    }
  }

  // ---- Window / Global wiring ----
  const doc = new Document(host.docId, host.htmlId, host.headId, host.bodyId);
  const winTarget = new EventTarget();

  g.window = g;
  g.self = g;
  g.top = g;
  g.parent = g;
  g.document = doc;
  g.navigator = {
    userAgent: 'Keel/0.1 (Macintosh; Intel Mac OS X 10_15_7) Native Rust Web Engine',
    language: 'ko-KR',
    languages: ['ko-KR', 'en-US'],
    platform: 'MacIntel',
    maxTouchPoints: 0,
  };
  g.location = { href: 'keel://localhost/', protocol: 'keel:', host: 'localhost', hostname: 'localhost', pathname: '/', search: '', hash: '' };
  g.innerWidth = host.viewportWidth;
  g.innerHeight = host.viewportHeight;
  g.outerWidth = host.viewportWidth;
  g.outerHeight = host.viewportHeight;
  g.devicePixelRatio = host.dpr;
  g.scrollX = 0;
  g.scrollY = 0;
  g.pageXOffset = 0;
  g.pageYOffset = 0;
  g.scrollTo = () => {};
  g.scrollBy = () => {};
  g.visualViewport = {
    get width() { return g.innerWidth; },
    get height() { return g.innerHeight; },
    offsetLeft: 0,
    offsetTop: 0,
    pageLeft: 0,
    pageTop: 0,
    scale: 1,
    addEventListener() {},
    removeEventListener() {},
  };
  g.matchMedia = (query) => ({
    matches: false,
    media: String(query),
    onchange: null,
    addListener() {},
    removeListener() {},
    addEventListener() {},
    removeEventListener() {},
    dispatchEvent() { return false; },
  });
  g.getSelection = () => SELECTION_STUB;
  g.CSS = {
    escape: (s) => String(s).replace(/([^\w-])/g, '\\$1'),
    supports: () => true,
  };

  g.DOMRect = DOMRect;
  g.DOMRectReadOnly = DOMRectReadOnly;
  g.EventTarget = EventTarget;
  g.Event = Event;
  g.UIEvent = UIEvent;
  g.MouseEvent = MouseEvent;
  g.PointerEvent = PointerEvent;
  g.KeyboardEvent = KeyboardEvent;
  g.FocusEvent = FocusEvent;
  g.InputEvent = InputEvent;
  g.CustomEvent = CustomEvent;
  g.AbortController = AbortController;
  g.AbortSignal = AbortSignal;
  g.NodeFilter = NodeFilter;
  g.TreeWalker = TreeWalker;
  g.Node = Node;
  g.Text = Text;
  g.Comment = Comment;
  g.DocumentFragment = DocumentFragment;
  g.Element = Element;
  g.HTMLElement = HTMLElement;
  g.HTMLDivElement = HTMLDivElement;
  g.HTMLSpanElement = HTMLSpanElement;
  g.HTMLLabelElement = HTMLLabelElement;
  g.HTMLInputElement = HTMLInputElement;
  g.HTMLTextAreaElement = HTMLTextAreaElement;
  g.HTMLSelectElement = HTMLSelectElement;
  g.HTMLOptionElement = HTMLOptionElement;
  g.HTMLButtonElement = HTMLButtonElement;
  g.HTMLFormElement = HTMLFormElement;
  g.HTMLAnchorElement = HTMLAnchorElement;
  g.HTMLImageElement = HTMLImageElement;
  g.HTMLCanvasElement = HTMLCanvasElement;
  g.HTMLStyleElement = HTMLStyleElement;
  g.HTMLIFrameElement = HTMLIFrameElement;
  g.HTMLDialogElement = HTMLDialogElement;
  g.SVGElement = SVGElement;
  g.SVGSVGElement = SVGSVGElement;
  g.ShadowRoot = ShadowRoot;
  g.Window = Window;
  g.Document = Document;
  g.NodeList = NodeList;
  g.HTMLCollection = HTMLCollection;
  g.DOMException = DOMException;
  g.MessageChannel = MessageChannel;
  g.ResizeObserver = ResizeObserver;
  g.MutationObserver = MutationObserver;
  g.IntersectionObserver = IntersectionObserver;

  g.addEventListener = winTarget.addEventListener.bind(winTarget);
  g.removeEventListener = winTarget.removeEventListener.bind(winTarget);
  g.dispatchEvent = winTarget.dispatchEvent.bind(winTarget);
  g._invokeListeners = winTarget._invokeListeners.bind(winTarget);
  g.getComputedStyle = (el, pseudoElt) => createComputedStyleProxy(el, pseudoElt);

  g.console = {
    log: (...args) => host.log(0, args.map(String).join(' ')),
    info: (...args) => host.log(0, args.map(String).join(' ')),
    warn: (...args) => host.log(1, args.map(String).join(' ')),
    error: (...args) => host.log(2, args.map(String).join(' ')),
  };

  // ---- Host -> JS hooks ----
  const POINTER_EVENT_TYPES = new Set([
    'pointerdown', 'pointerup', 'pointermove', 'pointerenter', 'pointerleave',
    'pointercancel', 'gotpointercapture', 'lostpointercapture',
  ]);

  function findFocusableAncestor(node) {
    let cur = node;
    while (cur && cur.nodeType === 1) {
      if (cur._id >= 0 && host.isFocusable(cur._id)) return cur;
      if (!cur.disabled && cur.tabIndex >= 0) return cur;
      cur = cur.parentElement;
    }
    return null;
  }

  g.__keelDispatchPointer = (type, targetId, x, y, button) => {
    const target = _nodesById.get(targetId) || doc.body;
    const isPtr = POINTER_EVENT_TYPES.has(type);
    const isDown = type === 'pointerdown' || type === 'mousedown';
    const Ctor = isPtr ? PointerEvent : MouseEvent;
    const ev = new Ctor(type, {
      bubbles: type !== 'pointerenter' && type !== 'pointerleave' && type !== 'mouseenter' && type !== 'mouseleave',
      cancelable: true,
      composed: true,
      clientX: x,
      clientY: y,
      button,
      buttons: isDown ? (button === 0 ? 1 : 1 << button) : 0,
      pointerId: 1,
      pointerType: 'mouse',
      isPrimary: true,
      detail: type === 'click' || isDown || type === 'mouseup' ? 1 : 0,
      isTrusted: true,
    });
    target.dispatchEvent(ev);
    if (type === 'mousedown' && !ev.defaultPrevented) {
      const focusable = findFocusableAncestor(target);
      if (focusable) {
        focusable.focus();
      } else if (doc.activeElement && doc.activeElement !== doc.body) {
        doc.activeElement.blur();
      }
    }
    return !ev.defaultPrevented;
  };

  g.__keelDispatchClickSequence = (targetId, x, y, button) => {
    const target = _nodesById.get(targetId) || doc.body;
    if (target.nodeType === 1 && target.disabled) return;

    const ptrDown = new PointerEvent('pointerdown', {
      bubbles: true,
      cancelable: true,
      composed: true,
      clientX: x,
      clientY: y,
      button,
      buttons: 1,
      pointerId: 1,
      pointerType: 'mouse',
      isPrimary: true,
      isTrusted: true,
    });
    target.dispatchEvent(ptrDown);

    const mouseDown = new MouseEvent('mousedown', {
      bubbles: true,
      cancelable: true,
      composed: true,
      clientX: x,
      clientY: y,
      button,
      buttons: 1,
      detail: 1,
      isTrusted: true,
    });
    target.dispatchEvent(mouseDown);

    if (!ptrDown.defaultPrevented && !mouseDown.defaultPrevented) {
      const focusable = findFocusableAncestor(target);
      if (focusable) {
        focusable.focus();
      } else if (doc.activeElement && doc.activeElement !== doc.body) {
        doc.activeElement.blur();
      }
    }

    const ptrUp = new PointerEvent('pointerup', {
      bubbles: true,
      cancelable: true,
      composed: true,
      clientX: x,
      clientY: y,
      button,
      buttons: 0,
      pointerId: 1,
      pointerType: 'mouse',
      isPrimary: true,
      isTrusted: true,
    });
    target.dispatchEvent(ptrUp);

    const mouseUp = new MouseEvent('mouseup', {
      bubbles: true,
      cancelable: true,
      composed: true,
      clientX: x,
      clientY: y,
      button,
      buttons: 0,
      detail: 1,
      isTrusted: true,
    });
    target.dispatchEvent(mouseUp);

    if (button === 0) {
      const clickEv = new MouseEvent('click', {
        bubbles: true,
        cancelable: true,
        composed: true,
        clientX: x,
        clientY: y,
        button: 0,
        buttons: 0,
        detail: 1,
        isTrusted: true,
      });
      target.dispatchEvent(clickEv);
    }
  };

  g.__keelDispatchKey = (type, key, code, shift, ctrl, alt, meta, repeat) => {
    const target = (doc.activeElement && doc.activeElement.isConnected) ? doc.activeElement : doc.body;
    const ev = new KeyboardEvent(type, {
      bubbles: true,
      cancelable: true,
      composed: true,
      key,
      code,
      shiftKey: shift,
      ctrlKey: ctrl,
      altKey: alt,
      metaKey: meta,
      repeat,
      isTrusted: true,
    });
    target.dispatchEvent(ev);

    if (type === 'keydown' && !ev.defaultPrevented) {
      if (key === 'Tab') {
        const nextId = host.nextTabTarget(Boolean(shift));
        if (nextId >= 0) {
          const nextEl = _nodesById.get(nextId);
          if (nextEl && typeof nextEl.focus === 'function') nextEl.focus();
        }
      } else if ((key === 'Enter' || key === ' ') && target.nodeType === 1 && (target.localName === 'button' || target.role === 'button')) {
        target.click();
      } else if (target.nodeType === 1 && (target.localName === 'input' || target.localName === 'textarea') && !target.disabled && !target.readOnly && !ctrl && !meta && !alt) {
        if (key === 'Backspace') {
          if (target.value.length > 0) {
            target.value = target.value.slice(0, -1);
            target.dispatchEvent(new InputEvent('input', { bubbles: true, data: null, inputType: 'deleteContentBackward' }));
          }
        } else if (key.length === 1) {
          target.value = target.value + key;
          target.dispatchEvent(new InputEvent('input', { bubbles: true, data: key, inputType: 'insertText' }));
        }
      }
    }
  };

  g.__keelNotifyLayout = () => {
    _flushResizeObservers();
    _flushIntersectionObservers();
  };

  g.__keelNotifyResize = (width, height, dpr) => {
    g.innerWidth = width;
    g.innerHeight = height;
    g.outerWidth = width;
    g.outerHeight = height;
    g.devicePixelRatio = dpr;
    g.dispatchEvent(new Event('resize'));
    _flushResizeObservers();
    _flushIntersectionObservers();
  };

  g.__keelTick = () => {
    const now = host.nowMs();
    for (const [id, t] of Array.from(_timers.entries())) {
      if (t.at <= now) {
        if (t.interval !== null) {
          t.at = now + t.interval;
        } else {
          _timers.delete(id);
        }
        t.fn(...t.args);
      }
    }
    if (_rafs.size > 0) {
      const batch = Array.from(_rafs.values());
      _rafs.clear();
      for (const fn of batch) fn(now);
    }
    _flushMutationObservers();
    _flushResizeObservers();
    _flushIntersectionObservers();
  };
})(globalThis);
