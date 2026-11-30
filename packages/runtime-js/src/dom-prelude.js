// Keel W3C DOM / Window Prelude (V8 Snapshot-friendly, zero-JSON direct native bindings)
// Expects `globalThis.__keel` native host object installed by `keel-js`.
(function initKeelDom(g) {
  'use strict';

  const host = g.__keel;
  const _nodesById = new Map();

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
      this.button = init.button || 0;
      this.buttons = init.buttons || 0;
      this.shiftKey = Boolean(init.shiftKey);
      this.ctrlKey = Boolean(init.ctrlKey);
      this.altKey = Boolean(init.altKey);
      this.metaKey = Boolean(init.metaKey);
      this.relatedTarget = init.relatedTarget || null;
    }
  }

  class PointerEvent extends MouseEvent {
    constructor(type, init = {}) {
      super(type, init);
      this.pointerId = init.pointerId ?? 1;
      this.pointerType = init.pointerType || 'mouse';
      this.isPrimary = init.isPrimary ?? true;
    }
  }

  class KeyboardEvent extends UIEvent {
    constructor(type, init = {}) {
      super(type, init);
      this.key = init.key || '';
      this.code = init.code || '';
      this.repeat = Boolean(init.repeat);
      this.shiftKey = Boolean(init.shiftKey);
      this.ctrlKey = Boolean(init.ctrlKey);
      this.altKey = Boolean(init.altKey);
      this.metaKey = Boolean(init.metaKey);
    }
  }

  class FocusEvent extends UIEvent {
    constructor(type, init = {}) {
      super(type, init);
      this.relatedTarget = init.relatedTarget || null;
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
      if (!this._listeners) this._listeners = Object.create(null);
      let list = this._listeners[type];
      if (!list) list = this._listeners[type] = [];
      for (let i = 0; i < list.length; i++) {
        if (list[i].listener === listener && list[i].capture === capture) return;
      }
      list.push({ listener, capture, once });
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
      if (!this._listeners) return;
      const list = this._listeners[event.type];
      if (!list || list.length === 0) return;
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
      // Inline `on<type>` handler on bubbling/target phase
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
        cur = cur.parentNode || (cur === g.document ? g : null);
      }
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

  // ---- CSSStyleDeclaration ----
  function toKebab(prop) {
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
      el._attrs.set('style', cssText);
      host.setAttribute(el._id, 'style', cssText);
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
      setProperty(name, value) {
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
    get value() { return this._el._attrs.get('class') || ''; }
    set value(v) { this._el.setAttribute('class', String(v)); }
    get length() { return this._tokens().length; }
    toString() { return this.value; }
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
      this.ownerDocument = null;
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
    contains(other) {
      let cur = other;
      while (cur) {
        if (cur === this) return true;
        cur = cur.parentNode;
      }
      return false;
    }
    appendChild(child) {
      return this.insertBefore(child, null);
    }
    insertBefore(child, refNode) {
      if (child.nodeType === 11) {
        // DocumentFragment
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
      return child;
    }
    removeChild(child) {
      const idx = this.childNodes.indexOf(child);
      if (idx < 0) return child;
      this.childNodes.splice(idx, 1);
      child.parentNode = null;
      if (this._id >= 0 && child._id >= 0) {
        host.removeChild(this._id, child._id);
      }
      return child;
    }
    replaceChild(newChild, oldChild) {
      this.insertBefore(newChild, oldChild);
      return this.removeChild(oldChild);
    }
    remove() {
      if (this.parentNode) this.parentNode.removeChild(this);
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
        this._data = s;
        if (this._id >= 0) host.setText(this._id, s);
        return;
      }
      for (const c of this.childNodes) c.parentNode = null;
      this.childNodes.length = 0;
      if (this._id >= 0) host.setText(this._id, s);
      if (s.length > 0) {
        // Keep JS tree mirror synced for text node reads
        const t = new Text(-1, s);
        t.parentNode = this;
        t.ownerDocument = this.ownerDocument;
        this.childNodes.push(t);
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
  Node.TEXT_NODE = 3;
  Node.COMMENT_NODE = 8;
  Node.DOCUMENT_NODE = 9;
  Node.DOCUMENT_FRAGMENT_NODE = 11;

  class Text extends Node {
    constructor(id, data) {
      super(id, 3, '#text');
      this._data = String(data ?? '');
    }
    get data() { return this._data; }
    set data(v) { this.textContent = v; }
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
  }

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
      this._value = '';
      this._checked = false;
    }
    get style() {
      if (!this._style) this._style = createStyleDeclaration(this);
      return this._style;
    }
    get classList() {
      if (!this._classList) this._classList = new DOMTokenList(this);
      return this._classList;
    }
    get id() { return this._attrs.get('id') || ''; }
    set id(v) { this.setAttribute('id', String(v)); }
    get className() { return this._attrs.get('class') || ''; }
    set className(v) { this.setAttribute('class', String(v)); }
    get value() { return this._value; }
    set value(v) {
      this._value = String(v ?? '');
      this.setAttribute('value', this._value);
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
    get type() { return this.getAttribute('type') || ''; }
    set type(v) { this.setAttribute('type', String(v)); }
    get tabIndex() {
      const v = this.getAttribute('tabindex');
      return v !== null ? Number(v) : -1;
    }
    set tabIndex(v) { this.setAttribute('tabindex', String(v)); }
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
    get firstElementChild() {
      return this.childNodes.find((n) => n.nodeType === 1) || null;
    }
    get lastElementChild() {
      for (let i = this.childNodes.length - 1; i >= 0; i--) {
        if (this.childNodes[i].nodeType === 1) return this.childNodes[i];
      }
      return null;
    }
    setAttribute(name, value) {
      const k = String(name).toLowerCase();
      const v = String(value);
      this._attrs.set(k, v);
      if (k === 'style' && this._style) this._style._syncFromAttr(v);
      if (k === 'value') this._value = v;
      if (this._id >= 0) host.setAttribute(this._id, k, v);
    }
    setAttributeNS(_ns, name, value) {
      this.setAttribute(name, value);
    }
    getAttribute(name) {
      const k = String(name).toLowerCase();
      return this._attrs.has(k) ? this._attrs.get(k) : null;
    }
    hasAttribute(name) {
      return this._attrs.has(String(name).toLowerCase());
    }
    removeAttribute(name) {
      const k = String(name).toLowerCase();
      this._attrs.delete(k);
      if (this._id >= 0) host.removeAttribute(this._id, k);
    }
    getBoundingClientRect() {
      const x = host.getRectX(this._id);
      const y = host.getRectY(this._id);
      const width = host.getRectW(this._id);
      const height = host.getRectH(this._id);
      return { x, y, width, height, top: y, left: x, right: x + width, bottom: y + height };
    }
    get offsetWidth() { return Math.round(host.getRectW(this._id)); }
    get offsetHeight() { return Math.round(host.getRectH(this._id)); }
    get clientWidth() { return Math.round(host.getRectW(this._id)); }
    get clientHeight() { return Math.round(host.getRectH(this._id)); }
    focus() {
      g.document.activeElement = this;
      host.setFocus(this._id);
      this.dispatchEvent(new FocusEvent('focus', { bubbles: false }));
      this.dispatchEvent(new FocusEvent('focusin', { bubbles: true }));
    }
    blur() {
      if (g.document.activeElement === this) g.document.activeElement = g.document.body;
      host.setFocus(-1);
      this.dispatchEvent(new FocusEvent('blur', { bubbles: false }));
      this.dispatchEvent(new FocusEvent('focusout', { bubbles: true }));
    }
    click() {
      this.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }));
    }
    matches(selector) {
      const s = String(selector).trim();
      if (s.startsWith('#')) return this.id === s.slice(1);
      if (s.startsWith('.')) return this.classList.contains(s.slice(1));
      return this.localName === s.toLowerCase();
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
  }

  class HTMLElement extends Element {}
  class HTMLDivElement extends HTMLElement {}
  class HTMLSpanElement extends HTMLElement {}
  class HTMLInputElement extends HTMLElement {}
  class HTMLTextAreaElement extends HTMLElement {}
  class HTMLSelectElement extends HTMLElement {}
  class HTMLOptionElement extends HTMLElement {}
  class HTMLButtonElement extends HTMLElement {}
  class HTMLFormElement extends HTMLElement {}
  class HTMLAnchorElement extends HTMLElement {}
  class HTMLImageElement extends HTMLElement {}
  class HTMLCanvasElement extends HTMLElement {}
  class HTMLStyleElement extends HTMLElement {}
  class HTMLIFrameElement extends HTMLElement {}
  class SVGElement extends Element {}
  class SVGSVGElement extends SVGElement {}
  class ShadowRoot extends DocumentFragment {}
  class Window extends EventTarget {}

  class Document extends Node {
    constructor(docId, htmlId, headId, bodyId) {
      super(docId, 9, '#document');
      this.compatMode = 'CSS1Compat';
      this.readyState = 'complete';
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
      this.defaultView = g;
    }
    createElement(tag) {
      const lower = String(tag).toLowerCase();
      const id = host.createElement(lower);
      const el =
        lower === 'input'
          ? new HTMLInputElement(id, lower)
          : lower === 'button'
          ? new HTMLButtonElement(id, lower)
          : lower === 'style'
          ? new HTMLStyleElement(id, lower)
          : new HTMLElement(id, lower);
      el.ownerDocument = this;
      return el;
    }
    createElementNS(_ns, tag) {
      return this.createElement(tag);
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
    getElementById(id) {
      const foundId = host.getElementById(String(id));
      if (foundId >= 0) return _nodesById.get(foundId) || null;
      return this.documentElement.querySelector('#' + id);
    }
    querySelector(sel) { return this.documentElement.querySelector(sel); }
    querySelectorAll(sel) { return this.documentElement.querySelectorAll(sel); }
    hasFocus() { return true; }
  }

  // ---- Timers, MessageChannel, Observers ----
  let _nextTimerId = 1;
  const _timers = new Map();
  let _nextRafId = 1;
  const _rafs = new Map();

  g.performance = { now: () => host.nowMs() };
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

  class ResizeObserver {
    constructor(cb) { this._cb = cb; }
    observe() {}
    unobserve() {}
    disconnect() {}
  }
  class MutationObserver {
    constructor(cb) { this._cb = cb; }
    observe() {}
    disconnect() {}
    takeRecords() { return []; }
  }
  class IntersectionObserver {
    constructor(cb) { this._cb = cb; }
    observe() {}
    unobserve() {}
    disconnect() {}
  }

  // ---- Window / Global wiring ----
  const doc = new Document(host.docId, host.htmlId, host.headId, host.bodyId);
  const winTarget = new EventTarget();

  g.window = g;
  g.self = g;
  g.document = doc;
  g.navigator = { userAgent: 'Keel/0.1 (Native Rust Web Engine)', language: 'ko-KR', platform: 'MacIntel' };
  g.location = { href: 'keel://localhost/', protocol: 'keel:', host: 'localhost', hostname: 'localhost', pathname: '/', search: '', hash: '' };
  g.innerWidth = host.viewportWidth;
  g.innerHeight = host.viewportHeight;
  g.devicePixelRatio = host.dpr;

  g.EventTarget = EventTarget;
  g.Event = Event;
  g.UIEvent = UIEvent;
  g.MouseEvent = MouseEvent;
  g.PointerEvent = PointerEvent;
  g.KeyboardEvent = KeyboardEvent;
  g.FocusEvent = FocusEvent;
  g.CustomEvent = CustomEvent;
  g.Node = Node;
  g.Text = Text;
  g.Comment = Comment;
  g.DocumentFragment = DocumentFragment;
  g.Element = Element;
  g.HTMLElement = HTMLElement;
  g.HTMLDivElement = HTMLDivElement;
  g.HTMLSpanElement = HTMLSpanElement;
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
  g.SVGElement = SVGElement;
  g.SVGSVGElement = SVGSVGElement;
  g.ShadowRoot = ShadowRoot;
  g.Window = Window;
  g.Document = Document;
  g.MessageChannel = MessageChannel;
  g.ResizeObserver = ResizeObserver;
  g.MutationObserver = MutationObserver;
  g.IntersectionObserver = IntersectionObserver;

  g.addEventListener = winTarget.addEventListener.bind(winTarget);
  g.removeEventListener = winTarget.removeEventListener.bind(winTarget);
  g.dispatchEvent = winTarget.dispatchEvent.bind(winTarget);
  g._invokeListeners = winTarget._invokeListeners.bind(winTarget);
  g.getComputedStyle = (el) => (el ? el.style : {});

  g.console = {
    log: (...args) => host.log(0, args.map(String).join(' ')),
    info: (...args) => host.log(0, args.map(String).join(' ')),
    warn: (...args) => host.log(1, args.map(String).join(' ')),
    error: (...args) => host.log(2, args.map(String).join(' ')),
  };

  // Host -> JS hooks
  g.__keelDispatchPointer = (type, targetId, x, y, button) => {
    const target = _nodesById.get(targetId) || doc.body;
    const ev = new MouseEvent(type, {
      bubbles: true,
      cancelable: true,
      clientX: x,
      clientY: y,
      button,
      isTrusted: true,
    });
    target.dispatchEvent(ev);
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
  };
})(globalThis);
