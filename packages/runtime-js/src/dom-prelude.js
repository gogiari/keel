// Keel W3C DOM / Window Prelude (Two-phase V8 Snapshot + Lazy WeakRef Wrapper + Fast API)
// Phase 1 (snapshot-time): defines all DOM/Event/Observer classes and `globalThis.__keelBootDocument`
//   without invoking any native `globalThis.__keel.*` host calls.
// Phase 2 (boot-time): `V8Runtime` calls `__keelBootDocument(docId, htmlId, headId, bodyId, w, h, dpr)`
//   to bind the live Rust Arena DOM roots with zero JS re-parse/re-compile.
(function initKeelDom(g) {
  'use strict';

  // Per-isolate live state, initialized in `__keelBootDocument` (never serialized into snapshot).
  let _wrappers = null;        // Map<NodeId, WeakRef<Node>>
  let _wrapperRegistry = null; // FinalizationRegistry<{ id, ref }>
  let _listenerPins = null;    // Set<Node> for connected nodes with active listeners
  let _imeComposing = false;
  let _imeTarget = null;
  let _colorScheme = 'light';
  let _mediaQueries = null;    // Set<WeakRef<MediaQueryList>>
  let _mediaQueryPins = null;  // Set<MediaQueryList> for MQLs with active listeners
  let _windowProxies = null;   // Map<number, WindowProxy>
  let doc = null;

  function _registerWrapper(id, node) {
    if (id < 0 || !_wrappers) return node;
    const wr = new WeakRef(node);
    _wrappers.set(id, wr);
    if (_wrapperRegistry) {
      _wrapperRegistry.register(node, { id, ref: wr }, wr);
    }
    return node;
  }

  function wrapNode(id) {
    if (id < 0) return null;
    if (doc && id === doc._id) return doc;
    if (_wrappers) {
      const existing = _wrappers.get(id);
      if (existing) {
        const live = existing.deref();
        if (live) return live;
      }
    }
    const host = g.__keel;
    const nt = host.getNodeType(id);
    let node = null;
    if (nt === 1) {
      const tag = host.getTagName(id) || 'div';
      const isSvg = host.isSvg(id);
      node = instantiateElement(id, tag, isSvg);
    } else if (nt === 3) {
      node = new Text(id, null);
    } else if (nt === 8) {
      node = new Comment(id, null);
    } else if (nt === 9) {
      return doc;
    } else {
      return null;
    }
    node.ownerDocument = doc;
    host.markWrapped(id);
    return node;
  }
  g.__keelWrapNode = wrapNode;

  function _updateListenerPin(node) {
    if (!_listenerPins || !node || node._id < 0 || node === doc) return;
    if (node._hasActiveListeners() && node.isConnected) {
      _listenerPins.add(node);
    } else {
      _listenerPins.delete(node);
    }
  }

  function _pinConnectedSubtree(rootId) {
    if (!_wrappers || !_listenerPins || rootId < 0) return;
    const host = g.__keel;
    const stack = [rootId];
    while (stack.length > 0) {
      const id = stack.pop();
      const wr = _wrappers.get(id);
      if (wr) {
        const node = wr.deref();
        if (node && node._hasActiveListeners()) {
          _listenerPins.add(node);
        }
      }
      let c = host.getFirstChild(id);
      while (c >= 0) {
        stack.push(c);
        c = host.getNextSibling(c);
      }
    }
  }

  function _pruneDisconnectedPins() {
    if (!_listenerPins || _listenerPins.size === 0) return;
    const host = g.__keel;
    for (const node of _listenerPins) {
      if (node._id >= 0 && !host.isConnected(node._id)) {
        _listenerPins.delete(node);
      }
    }
  }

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

  class CompositionEvent extends UIEvent {
    constructor(type, init = {}) {
      super(type, init);
      this.data = init.data !== undefined && init.data !== null ? String(init.data) : '';
    }
  }

  class CustomEvent extends Event {
    constructor(type, init = {}) {
      super(type, init);
      this.detail = init.detail ?? null;
    }
  }

  function _pathBasename(p) {
    const s = String(p ?? '');
    const idx = Math.max(s.lastIndexOf('/'), s.lastIndexOf('\\'));
    return idx >= 0 ? s.slice(idx + 1) : s;
  }

  function _guessMimeType(name) {
    const dot = name.lastIndexOf('.');
    const ext = dot >= 0 ? name.slice(dot + 1).toLowerCase() : '';
    switch (ext) {
      case 'txt': return 'text/plain';
      case 'html': case 'htm': return 'text/html';
      case 'css': return 'text/css';
      case 'js': case 'mjs': return 'text/javascript';
      case 'json': return 'application/json';
      case 'png': return 'image/png';
      case 'jpg': case 'jpeg': return 'image/jpeg';
      case 'gif': return 'image/gif';
      case 'webp': return 'image/webp';
      case 'svg': return 'image/svg+xml';
      case 'pdf': return 'application/pdf';
      case 'md': return 'text/markdown';
      case 'csv': return 'text/csv';
      default: return 'application/octet-stream';
    }
  }

  class File {
    constructor(partsOrPath, name, opts = {}) {
      if (typeof partsOrPath === 'string' && name === undefined) {
        this.path = partsOrPath;
        this.name = _pathBasename(partsOrPath);
        this.size = Number(opts.size) || 0;
        this.type = opts.type || _guessMimeType(this.name);
        this.lastModified = opts.lastModified ?? Date.now();
      } else {
        const parts = Array.isArray(partsOrPath) ? partsOrPath : [partsOrPath];
        let size = 0;
        for (let i = 0; i < parts.length; i++) {
          const p = parts[i];
          if (typeof p === 'string') size += p.length;
          else if (p && typeof p.byteLength === 'number') size += p.byteLength;
        }
        this.name = String(name ?? '');
        this.path = opts.path ? String(opts.path) : '';
        this.size = opts.size !== undefined ? Number(opts.size) : size;
        this.type = opts.type || _guessMimeType(this.name);
        this.lastModified = opts.lastModified ?? Date.now();
      }
    }
  }

  class FileList extends Array {
    item(index) {
      return index >= 0 && index < this.length ? this[index] : null;
    }
  }

  function _normalizeMimeFormat(format) {
    const f = String(format ?? '').trim().toLowerCase();
    if (f === 'text') return 'text/plain';
    if (f === 'url') return 'text/uri-list';
    return f;
  }

  class DataTransfer {
    constructor() {
      this._data = new Map();
      this._written = false;
      this._hasFiles = false;
      this.files = new FileList();
      this.dropEffect = 'none';
      this.effectAllowed = 'all';
    }
    get types() {
      const out = Array.from(this._data.keys());
      if ((this.files.length > 0 || this._hasFiles) && !out.includes('Files')) {
        out.push('Files');
      }
      return out;
    }
    get items() {
      const list = [];
      for (const [type, val] of this._data.entries()) {
        list.push({
          kind: 'string',
          type,
          getAsString(cb) { if (typeof cb === 'function') cb(val); },
          getAsFile() { return null; },
        });
      }
      for (let i = 0; i < this.files.length; i++) {
        const file = this.files[i];
        list.push({
          kind: 'file',
          type: file.type,
          getAsString() {},
          getAsFile() { return file; },
        });
      }
      return list;
    }
    getData(format) {
      return this._data.get(_normalizeMimeFormat(format)) ?? '';
    }
    setData(format, data) {
      this._data.set(_normalizeMimeFormat(format), String(data ?? ''));
      this._written = true;
    }
    clearData(format) {
      if (format === undefined) this._data.clear();
      else this._data.delete(_normalizeMimeFormat(format));
    }
  }

  class ClipboardEvent extends Event {
    constructor(type, init = {}) {
      super(type, init);
      this.clipboardData = init.clipboardData || new DataTransfer();
    }
  }

  class DragEvent extends MouseEvent {
    constructor(type, init = {}) {
      super(type, init);
      this.dataTransfer = init.dataTransfer || new DataTransfer();
    }
  }

  class MediaQueryListEvent extends Event {
    constructor(type, init = {}) {
      super(type, init);
      this.matches = Boolean(init.matches);
      this.media = String(init.media ?? '');
    }
  }

  class MessageEvent extends Event {
    constructor(type, init = {}) {
      super(type, init);
      this.data = init.data ?? null;
      this.origin = init.origin !== undefined ? String(init.origin) : 'keel://localhost';
      this.lastEventId = init.lastEventId !== undefined ? String(init.lastEventId) : '';
      this.source = init.source ?? null;
      this.ports = Array.isArray(init.ports) ? init.ports.slice() : [];
    }
  }

  class EventTarget {
    constructor() {
      this._listeners = null;
      this._inlineHandlers = null;
    }
    _hasActiveListeners() {
      if (this._listeners) {
        for (const k in this._listeners) {
          if (this._listeners[k].length > 0) return true;
        }
      }
      if (this._inlineHandlers) {
        for (const k in this._inlineHandlers) {
          if (typeof this._inlineHandlers[k] === 'function') return true;
        }
      }
      return false;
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
      if (this._id !== undefined) _updateListenerPin(this);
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
          if (list.length === 0) delete this._listeners[type];
          if (this._id !== undefined) _updateListenerPin(this);
          return;
        }
      }
    }
    _invokeListeners(event, capturePhase) {
      const publicTarget = this._hostObj || this;
      if (!this._listeners) {
        if (!capturePhase && !event._stopImm) {
          const inline = publicTarget['on' + event.type];
          if (typeof inline === 'function') {
            event.currentTarget = publicTarget;
            inline.call(publicTarget, event);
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
          event.currentTarget = publicTarget;
          if (typeof entry.listener === 'function') {
            entry.listener.call(publicTarget, event);
          } else if (typeof entry.listener.handleEvent === 'function') {
            entry.listener.handleEvent(event);
          }
        }
      }
      if (!capturePhase && !event._stopImm) {
        const inline = publicTarget['on' + event.type];
        if (typeof inline === 'function') {
          event.currentTarget = publicTarget;
          inline.call(publicTarget, event);
        }
      }
    }
    dispatchEvent(event) {
      event.target = this._hostObj || this;
      const path = [];
      let cur = this;
      while (cur) {
        path.push(cur);
        if (cur === doc) {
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
    const parseRaw = (raw) => {
      map.clear();
      for (const part of String(raw || '').split(';')) {
        const idx = part.indexOf(':');
        if (idx > 0) {
          const k = part.slice(0, idx).trim();
          const v = part.slice(idx + 1).trim();
          if (k && v) map.set(k, v);
        }
      }
    };
    const initialStyle = el.getAttribute('style');
    if (initialStyle) parseRaw(initialStyle);

    const sync = () => {
      let cssText = '';
      for (const [k, v] of map.entries()) {
        cssText += k + ':' + v + ';';
      }
      const oldVal = _mutationObservers.size > 0 ? el.getAttribute('style') : null;
      if (el._id >= 0) g.__keel.setAttribute(el._id, 'style', cssText);
      _notifyMutation({ type: 'attributes', target: el, attributeName: 'style', oldValue: oldVal });
    };
    const api = {
      get cssText() {
        return el.getAttribute('style') || '';
      },
      set cssText(val) {
        parseRaw(val);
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
        parseRaw(raw);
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
        const val = g.__keel.getComputedStyle(el._id, kebab);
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
      const cls = this._el.getAttribute('class') || '';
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
    get value() { return this._el.getAttribute('class') || ''; }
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
            if (doc && doc.activeElement !== el) return false;
            break;
          case 'focus-within':
            if (!doc || !el.contains(doc.activeElement)) return false;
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
            if (el.hasChildNodes()) return false;
            break;
          case 'root':
            if (!doc || el !== doc.documentElement) return false;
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

  // ---- Thin Lazy Node hierarchy (backed by Rust Arena DOM via Fast API) ----
  class Node extends EventTarget {
    constructor(id, nodeType, nodeName) {
      super();
      this._id = id;
      this.nodeType = nodeType;
      this.nodeName = nodeName;
      this._fragParent = null;
      this.ownerDocument = nodeType === 9 ? null : doc;
      if (id >= 0) _registerWrapper(id, this);
    }
    get parentNode() {
      if (this._fragParent) return this._fragParent;
      if (this._id < 0) return null;
      const pid = g.__keel.getParent(this._id);
      return pid >= 0 ? wrapNode(pid) : null;
    }
    get parentElement() {
      const p = this.parentNode;
      return p && p.nodeType === 1 ? p : null;
    }
    get childNodes() {
      if (this._id < 0) return this._childNodes;
      const out = new NodeList();
      const host = g.__keel;
      let cid = host.getFirstChild(this._id);
      while (cid >= 0) {
        const w = wrapNode(cid);
        if (w) out.push(w);
        cid = host.getNextSibling(cid);
      }
      return out;
    }
    get firstChild() {
      if (this._id < 0) return this._childNodes.length ? this._childNodes[0] : null;
      const cid = g.__keel.getFirstChild(this._id);
      return cid >= 0 ? wrapNode(cid) : null;
    }
    get lastChild() {
      if (this._id < 0) return this._childNodes.length ? this._childNodes[this._childNodes.length - 1] : null;
      const cid = g.__keel.getLastChild(this._id);
      return cid >= 0 ? wrapNode(cid) : null;
    }
    get previousSibling() {
      if (this._fragParent) {
        const siblings = this._fragParent._childNodes;
        const idx = siblings.indexOf(this);
        return idx > 0 ? siblings[idx - 1] : null;
      }
      if (this._id < 0) return null;
      const sid = g.__keel.getPrevSibling(this._id);
      return sid >= 0 ? wrapNode(sid) : null;
    }
    get nextSibling() {
      if (this._fragParent) {
        const siblings = this._fragParent._childNodes;
        const idx = siblings.indexOf(this);
        return idx >= 0 && idx + 1 < siblings.length ? siblings[idx + 1] : null;
      }
      if (this._id < 0) return null;
      const sid = g.__keel.getNextSibling(this._id);
      return sid >= 0 ? wrapNode(sid) : null;
    }
    get isConnected() {
      if (this._id < 0) return false;
      return g.__keel.isConnected(this._id);
    }
    getRootNode() {
      let cur = this;
      while (cur.parentNode) cur = cur.parentNode;
      return cur;
    }
    hasChildNodes() {
      if (this._id < 0) return this._childNodes.length > 0;
      return g.__keel.getChildCount(this._id) > 0;
    }
    contains(other) {
      if (!other) return false;
      if (other === this) return true;
      if (this._id >= 0 && other._id >= 0) {
        return g.__keel.contains(this._id, other._id);
      }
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
        return g.__keel.compareDocumentPosition(this._id, other._id);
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
      const siblings = common.childNodes;
      const posA = siblings.indexOf(chainA[i]);
      const posB = siblings.indexOf(chainB[i]);
      return posA < posB ? Node.DOCUMENT_POSITION_FOLLOWING : Node.DOCUMENT_POSITION_PRECEDING;
    }
    appendChild(child) {
      return this.insertBefore(child, null);
    }
    insertBefore(child, refNode) {
      if (!child) return child;
      if (child.nodeType === 11) {
        const items = child._childNodes.slice();
        child._childNodes.length = 0;
        for (const item of items) {
          item._fragParent = null;
          this.insertBefore(item, refNode);
        }
        return child;
      }
      if (child === refNode) return child;

      // Local DocumentFragment container (`_id < 0`)
      if (this._id < 0) {
        if (child._fragParent) {
          child._fragParent.removeChild(child);
        } else if (child._id >= 0) {
          const oldPid = g.__keel.getParent(child._id);
          if (oldPid >= 0) {
            const oldParent = wrapNode(oldPid);
            if (oldParent) oldParent.removeChild(child);
          }
        }
        const idx = refNode ? this._childNodes.indexOf(refNode) : -1;
        const prevSib = idx >= 0 ? (idx > 0 ? this._childNodes[idx - 1] : null) : this.lastChild;
        const nextSib = idx >= 0 ? this._childNodes[idx] : null;
        if (idx >= 0) this._childNodes.splice(idx, 0, child);
        else this._childNodes.push(child);
        child._fragParent = this;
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

      // Live Arena DOM node (`_id >= 0`)
      const host = g.__keel;
      if (child._fragParent) {
        child._fragParent.removeChild(child);
      } else if (child._id >= 0) {
        const oldPid = host.getParent(child._id);
        if (oldPid >= 0) {
          const oldParent = wrapNode(oldPid);
          if (oldParent) oldParent.removeChild(child);
        }
      }

      const observe = _mutationObservers.size > 0;
      let prevSib = null;
      let nextSib = null;
      if (observe) {
        if (refNode && refNode._id >= 0 && host.getParent(refNode._id) === this._id) {
          prevSib = refNode.previousSibling;
          nextSib = refNode;
        } else {
          prevSib = this.lastChild;
          nextSib = null;
        }
      }

      const refId = refNode && refNode._id >= 0 ? refNode._id : -1;
      host.insertBefore(this._id, child._id, refId);
      if (host.isConnected(this._id)) {
        _pinConnectedSubtree(child._id);
      }
      if (observe) {
        _notifyMutation({
          type: 'childList',
          target: this,
          addedNodes: [child],
          removedNodes: [],
          previousSibling: prevSib,
          nextSibling: nextSib,
        });
      }
      return child;
    }
    removeChild(child) {
      if (!child) return child;
      if (this._id < 0) {
        const idx = this._childNodes.indexOf(child);
        if (idx < 0) return child;
        const prevSib = idx > 0 ? this._childNodes[idx - 1] : null;
        const nextSib = idx + 1 < this._childNodes.length ? this._childNodes[idx + 1] : null;
        this._childNodes.splice(idx, 1);
        child._fragParent = null;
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

      const host = g.__keel;
      if (child._id < 0 || host.getParent(child._id) !== this._id) return child;

      const observe = _mutationObservers.size > 0;
      const prevSib = observe ? child.previousSibling : null;
      const nextSib = observe ? child.nextSibling : null;

      if (doc && doc.activeElement && doc.activeElement._id >= 0 && host.contains(child._id, doc.activeElement._id)) {
        doc.activeElement = doc.body;
      }
      host.removeChild(this._id, child._id);
      _pruneDisconnectedPins();

      if (observe) {
        _notifyMutation({
          type: 'childList',
          target: this,
          addedNodes: [],
          removedNodes: [child],
          previousSibling: prevSib,
          nextSibling: nextSib,
        });
      }
      return child;
    }
    replaceChild(newChild, oldChild) {
      this.insertBefore(newChild, oldChild);
      return this.removeChild(oldChild);
    }
    remove() {
      const p = this.parentNode;
      if (p) p.removeChild(this);
    }
    cloneNode(deep = false) {
      const d = this.ownerDocument || doc;
      if (this.nodeType === 3) return d.createTextNode(this.data);
      if (this.nodeType === 8) return d.createComment(this.data);
      if (this.nodeType === 11) {
        const f = d.createDocumentFragment();
        if (deep) {
          for (const c of this._childNodes) f.appendChild(c.cloneNode(true));
        }
        return f;
      }
      if (this.nodeType === 1) {
        const isSvg = this.namespaceURI === 'http://www.w3.org/2000/svg';
        const clone = isSvg
          ? d.createElementNS('http://www.w3.org/2000/svg', this.localName)
          : d.createElement(this.localName);
        for (const k of this.getAttributeNames()) {
          const v = this.getAttribute(k);
          if (v !== null) clone.setAttribute(k, v);
        }
        if (deep) {
          let c = this.firstChild;
          while (c) {
            clone.appendChild(c.cloneNode(true));
            c = c.nextSibling;
          }
        }
        return clone;
      }
      return this;
    }
    get textContent() {
      if (this._id >= 0) return g.__keel.getText(this._id);
      if (this.nodeType === 3 || this.nodeType === 8) return this._data || '';
      let out = '';
      for (const c of this._childNodes) {
        if (c.nodeType !== 8) out += c.textContent;
      }
      return out;
    }
    set textContent(val) {
      const s = val === null || val === undefined ? '' : String(val);
      const host = g.__keel;
      if (this.nodeType === 3 || this.nodeType === 8) {
        const observe = _mutationObservers.size > 0;
        const old = observe ? this.data : null;
        if (this._id >= 0) host.setText(this._id, s);
        else this._data = s;
        if (observe) _notifyMutation({ type: 'characterData', target: this, oldValue: old });
        return;
      }
      if (this._id < 0) {
        const removed = this._childNodes.slice();
        for (const c of removed) c._fragParent = null;
        this._childNodes.length = 0;
        const added = [];
        if (s.length > 0) {
          const d = this.ownerDocument || doc;
          const t = d ? d.createTextNode(s) : new Text(-1, s);
          t._fragParent = this;
          this._childNodes.push(t);
          added.push(t);
        }
        if (removed.length > 0 || added.length > 0) {
          _notifyMutation({ type: 'childList', target: this, addedNodes: added, removedNodes: removed });
        }
        return;
      }

      const observe = _mutationObservers.size > 0;
      const removed = observe ? Array.from(this.childNodes) : null;
      if (doc && doc.activeElement && doc.activeElement._id >= 0 && doc.activeElement !== this && host.contains(this._id, doc.activeElement._id)) {
        doc.activeElement = doc.body;
      }
      host.setText(this._id, s);
      _pruneDisconnectedPins();
      if (observe) {
        const added = s.length > 0 && this.firstChild ? [this.firstChild] : [];
        if (removed.length > 0 || added.length > 0) {
          _notifyMutation({ type: 'childList', target: this, addedNodes: added, removedNodes: removed });
        }
      }
    }
    get nodeValue() {
      return this.nodeType === 3 || this.nodeType === 8 ? this.data : null;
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
      if (id < 0) this._data = String(data ?? '');
    }
    get data() {
      return this._id >= 0 ? g.__keel.getText(this._id) : (this._data || '');
    }
    set data(v) { this.textContent = v; }
    get length() { return this.data.length; }
  }

  class Comment extends Node {
    constructor(id, data) {
      super(id, 8, '#comment');
      if (id < 0) this._data = String(data ?? '');
    }
    get data() {
      return this._id >= 0 ? g.__keel.getText(this._id) : (this._data || '');
    }
    set data(v) { this.textContent = v; }
  }

  class DocumentFragment extends Node {
    constructor() {
      super(-1, 11, '#document-fragment');
      this._childNodes = [];
    }
    get children() { return this._childNodes.filter((n) => n.nodeType === 1); }
    get firstElementChild() { return this._childNodes.find((n) => n.nodeType === 1) || null; }
    get lastElementChild() {
      for (let i = this._childNodes.length - 1; i >= 0; i--) {
        if (this._childNodes[i].nodeType === 1) return this._childNodes[i];
      }
      return null;
    }
    querySelector(sel) {
      for (const c of this._childNodes) {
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
        for (const c of node._childNodes) {
          if (c.nodeType === 1) {
            if (c.matches(sel)) out.push(c);
            const sub = c.querySelectorAll(sel);
            for (const item of sub) out.push(item);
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
        for (const k of el.getAttributeNames()) {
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
      this._style = null;
      this._classList = null;
      this._dataset = null;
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
    get id() { return this.getAttribute('id') || ''; }
    set id(v) { this.setAttribute('id', String(v)); }
    get className() { return this.getAttribute('class') || ''; }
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
    get value() {
      return this._id >= 0 ? g.__keel.getInputValue(this._id) : '';
    }
    set value(v) {
      const s = v === null || v === undefined ? '' : String(v);
      if (this._id >= 0) g.__keel.setInputValue(this._id, s);
    }
    get checked() { return this.hasAttribute('checked'); }
    set checked(v) {
      if (v) this.setAttribute('checked', '');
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
        this.textContent = '';
      } else {
        this.textContent = String(v);
      }
    }
    get children() {
      const out = new HTMLCollection();
      const host = g.__keel;
      let cid = host.getFirstChild(this._id);
      while (cid >= 0) {
        if (host.getNodeType(cid) === 1) {
          const w = wrapNode(cid);
          if (w) out.push(w);
        }
        cid = host.getNextSibling(cid);
      }
      return out;
    }
    get childElementCount() {
      const host = g.__keel;
      let count = 0;
      let cid = host.getFirstChild(this._id);
      while (cid >= 0) {
        if (host.getNodeType(cid) === 1) count++;
        cid = host.getNextSibling(cid);
      }
      return count;
    }
    get firstElementChild() {
      const host = g.__keel;
      let cid = host.getFirstChild(this._id);
      while (cid >= 0) {
        if (host.getNodeType(cid) === 1) return wrapNode(cid);
        cid = host.getNextSibling(cid);
      }
      return null;
    }
    get lastElementChild() {
      const host = g.__keel;
      let cid = host.getLastChild(this._id);
      while (cid >= 0) {
        if (host.getNodeType(cid) === 1) return wrapNode(cid);
        cid = host.getPrevSibling(cid);
      }
      return null;
    }
    get previousElementSibling() {
      if (this._fragParent) {
        let cur = this.previousSibling;
        while (cur) {
          if (cur.nodeType === 1) return cur;
          cur = cur.previousSibling;
        }
        return null;
      }
      const host = g.__keel;
      let sid = host.getPrevSibling(this._id);
      while (sid >= 0) {
        if (host.getNodeType(sid) === 1) return wrapNode(sid);
        sid = host.getPrevSibling(sid);
      }
      return null;
    }
    get nextElementSibling() {
      if (this._fragParent) {
        let cur = this.nextSibling;
        while (cur) {
          if (cur.nodeType === 1) return cur;
          cur = cur.nextSibling;
        }
        return null;
      }
      const host = g.__keel;
      let sid = host.getNextSibling(this._id);
      while (sid >= 0) {
        if (host.getNodeType(sid) === 1) return wrapNode(sid);
        sid = host.getNextSibling(sid);
      }
      return null;
    }
    append(...nodes) {
      for (const n of nodes) {
        this.appendChild(typeof n === 'string' ? (this.ownerDocument || doc).createTextNode(n) : n);
      }
    }
    prepend(...nodes) {
      const first = this.firstChild;
      for (const n of nodes) {
        this.insertBefore(typeof n === 'string' ? (this.ownerDocument || doc).createTextNode(n) : n, first);
      }
    }
    before(...nodes) {
      const p = this.parentNode;
      if (!p) return;
      for (const n of nodes) {
        p.insertBefore(typeof n === 'string' ? (this.ownerDocument || doc).createTextNode(n) : n, this);
      }
    }
    after(...nodes) {
      const p = this.parentNode;
      if (!p) return;
      const next = this.nextSibling;
      for (const n of nodes) {
        p.insertBefore(typeof n === 'string' ? (this.ownerDocument || doc).createTextNode(n) : n, next);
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
        const p = this.parentNode;
        if (!p) return null;
        return p.insertBefore(element, this);
      }
      if (pos === 'afterbegin') {
        return this.insertBefore(element, this.firstChild);
      }
      if (pos === 'beforeend') {
        return this.appendChild(element);
      }
      if (pos === 'afterend') {
        const p = this.parentNode;
        if (!p) return null;
        return p.insertBefore(element, this.nextSibling);
      }
      return null;
    }
    insertAdjacentText(position, text) {
      const t = (this.ownerDocument || doc).createTextNode(String(text));
      this.insertAdjacentElement(position, t);
    }
    insertAdjacentHTML(position, text) {
      this.insertAdjacentText(position, text);
    }
    setAttribute(name, value) {
      const k = String(name).toLowerCase();
      const v = String(value);
      const observe = _mutationObservers.size > 0;
      const oldVal = observe ? this.getAttribute(k) : null;
      if (k === 'style' && this._style) this._style._syncFromAttr(v);
      if (this._id >= 0) g.__keel.setAttribute(this._id, k, v);
      if (observe) {
        _notifyMutation({ type: 'attributes', target: this, attributeName: k, oldValue: oldVal });
      }
    }
    setAttributeNS(_ns, name, value) {
      this.setAttribute(name, value);
    }
    getAttribute(name) {
      if (this._id < 0) return null;
      return g.__keel.getAttribute(this._id, String(name).toLowerCase());
    }
    getAttributeNS(_ns, name) {
      return this.getAttribute(name);
    }
    hasAttribute(name) {
      if (this._id < 0) return false;
      return g.__keel.hasAttribute(this._id, String(name).toLowerCase());
    }
    hasAttributes() {
      if (this._id < 0) return false;
      return g.__keel.hasAttributes(this._id);
    }
    getAttributeNames() {
      if (this._id < 0) return [];
      return g.__keel.getAttributeNames(this._id);
    }
    toggleAttribute(name, force) {
      const k = String(name).toLowerCase();
      const has = this.hasAttribute(k);
      if (force === undefined) {
        if (has) { this.removeAttribute(k); return false; }
        this.setAttribute(k, ''); return true;
      }
      if (force) { if (!has) this.setAttribute(k, ''); return true; }
      this.removeAttribute(k); return false;
    }
    removeAttribute(name) {
      const k = String(name).toLowerCase();
      if (!this.hasAttribute(k)) return;
      const observe = _mutationObservers.size > 0;
      const oldVal = observe ? this.getAttribute(k) : null;
      if (k === 'style' && this._style) this._style._syncFromAttr('');
      if (this._id >= 0) g.__keel.removeAttribute(this._id, k);
      if (observe) {
        _notifyMutation({ type: 'attributes', target: this, attributeName: k, oldValue: oldVal });
      }
    }
    removeAttributeNS(_ns, name) {
      this.removeAttribute(name);
    }
    getBoundingClientRect() {
      if (this._id < 0) return new DOMRect(0, 0, 0, 0);
      const host = g.__keel;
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
      if (!doc || this === doc.body || this === doc.documentElement) return null;
      let cur = this.parentElement;
      while (cur) {
        if (cur === doc.body) return cur;
        const pos = g.getComputedStyle(cur).position;
        if (pos && pos !== 'static') return cur;
        cur = cur.parentElement;
      }
      return doc.body;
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
    get offsetWidth() { return Math.round(this._id >= 0 ? g.__keel.getRectW(this._id) : 0); }
    get offsetHeight() { return Math.round(this._id >= 0 ? g.__keel.getRectH(this._id) : 0); }
    get clientLeft() { return 0; }
    get clientTop() { return 0; }
    get clientWidth() { return Math.round(this._id >= 0 ? g.__keel.getClientWidth(this._id) : 0); }
    get clientHeight() { return Math.round(this._id >= 0 ? g.__keel.getClientHeight(this._id) : 0); }
    get scrollWidth() { return Math.round(this._id >= 0 ? g.__keel.getScrollWidth(this._id) : 0); }
    get scrollHeight() { return Math.round(this._id >= 0 ? g.__keel.getScrollHeight(this._id) : 0); }
    get scrollTop() { return this._id >= 0 ? g.__keel.getScrollTop(this._id) : this._scrollTop; }
    set scrollTop(v) {
      const top = Number(v);
      const nextTop = Number.isFinite(top) ? top : 0;
      if (this._id < 0) {
        this._scrollTop = Math.max(0, nextTop);
        return;
      }
      const left = g.__keel.getScrollLeft(this._id);
      if (g.__keel.setScrollOffset(this._id, left, nextTop)) {
        const bubbles = Boolean(doc && (this === doc.documentElement || this === doc.body));
        this.dispatchEvent(new Event('scroll', { bubbles, cancelable: false }));
      }
    }
    get scrollLeft() { return this._id >= 0 ? g.__keel.getScrollLeft(this._id) : this._scrollLeft; }
    set scrollLeft(v) {
      const left = Number(v);
      const nextLeft = Number.isFinite(left) ? left : 0;
      if (this._id < 0) {
        this._scrollLeft = Math.max(0, nextLeft);
        return;
      }
      const top = g.__keel.getScrollTop(this._id);
      if (g.__keel.setScrollOffset(this._id, nextLeft, top)) {
        const bubbles = Boolean(doc && (this === doc.documentElement || this === doc.body));
        this.dispatchEvent(new Event('scroll', { bubbles, cancelable: false }));
      }
    }
    scrollIntoView() {}
    scrollTo(x, y) {
      let nextLeft = this.scrollLeft;
      let nextTop = this.scrollTop;
      if (typeof x === 'object' && x !== null) {
        if (x.left !== undefined) nextLeft = Number(x.left) || 0;
        if (x.top !== undefined) nextTop = Number(x.top) || 0;
      } else {
        if (x !== undefined) nextLeft = Number(x) || 0;
        if (y !== undefined) nextTop = Number(y) || 0;
      }
      if (this._id < 0) {
        this._scrollLeft = Math.max(0, nextLeft);
        this._scrollTop = Math.max(0, nextTop);
        return;
      }
      if (g.__keel.setScrollOffset(this._id, nextLeft, nextTop)) {
        const bubbles = Boolean(doc && (this === doc.documentElement || this === doc.body));
        this.dispatchEvent(new Event('scroll', { bubbles, cancelable: false }));
      }
    }
    scrollBy(x, y) {
      let dx = 0;
      let dy = 0;
      if (typeof x === 'object' && x !== null) {
        dx = Number(x.left) || 0;
        dy = Number(x.top) || 0;
      } else {
        dx = Number(x) || 0;
        dy = Number(y) || 0;
      }
      this.scrollTo(this.scrollLeft + dx, this.scrollTop + dy);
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
      if (this.disabled || !this.isConnected || !doc) return;
      const prev = doc.activeElement;
      if (prev === this) return;
      if (_imeComposing && _imeTarget && _imeTarget !== this) {
        const oldIme = _imeTarget;
        _imeComposing = false;
        _imeTarget = null;
        oldIme.dispatchEvent(new CompositionEvent('compositionend', { bubbles: true, cancelable: false, composed: true, data: '', isTrusted: true }));
      }
      doc.activeElement = this;
      g.__keel.setFocus(this._id);
      if (prev && prev !== doc.body && typeof prev.dispatchEvent === 'function') {
        prev.dispatchEvent(new FocusEvent('blur', { bubbles: false, relatedTarget: this }));
        prev.dispatchEvent(new FocusEvent('focusout', { bubbles: true, relatedTarget: this }));
      }
      this.dispatchEvent(new FocusEvent('focus', { bubbles: false, relatedTarget: prev }));
      this.dispatchEvent(new FocusEvent('focusin', { bubbles: true, relatedTarget: prev }));
    }
    blur() {
      if (!doc || doc.activeElement !== this) return;
      if (_imeComposing && _imeTarget === this) {
        _imeComposing = false;
        _imeTarget = null;
        this.dispatchEvent(new CompositionEvent('compositionend', { bubbles: true, cancelable: false, composed: true, data: '', isTrusted: true }));
      }
      doc.activeElement = doc.body;
      g.__keel.setFocus(-1);
      this.dispatchEvent(new FocusEvent('blur', { bubbles: false, relatedTarget: null }));
      this.dispatchEvent(new FocusEvent('focusout', { bubbles: true, relatedTarget: null }));
    }
    click() {
      if (this.disabled) return;
      const r = this.getBoundingClientRect();
      const ev = new MouseEvent('click', {
        bubbles: true,
        cancelable: true,
        clientX: r.left + r.width / 2,
        clientY: r.top + r.height / 2,
      });
      this.dispatchEvent(ev);
      _runClickDefaultAction(this, ev);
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
      const host = g.__keel;
      const stack = [];
      let cid = host.getLastChild(this._id);
      while (cid >= 0) {
        if (host.getNodeType(cid) === 1) stack.push(cid);
        cid = host.getPrevSibling(cid);
      }
      while (stack.length > 0) {
        const id = stack.pop();
        const el = wrapNode(id);
        if (el && el.matches(selector)) return el;
        let child = host.getLastChild(id);
        while (child >= 0) {
          if (host.getNodeType(child) === 1) stack.push(child);
          child = host.getPrevSibling(child);
        }
      }
      return null;
    }
    querySelectorAll(selector) {
      const out = [];
      const host = g.__keel;
      const stack = [];
      let cid = host.getLastChild(this._id);
      while (cid >= 0) {
        if (host.getNodeType(cid) === 1) stack.push(cid);
        cid = host.getPrevSibling(cid);
      }
      while (stack.length > 0) {
        const id = stack.pop();
        const el = wrapNode(id);
        if (el && el.matches(selector)) out.push(el);
        let child = host.getLastChild(id);
        while (child >= 0) {
          if (host.getNodeType(child) === 1) stack.push(child);
          child = host.getPrevSibling(child);
        }
      }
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
    'oncopy', 'oncut', 'onpaste',
    'ondrag', 'ondragstart', 'ondragend', 'ondragenter', 'ondragover', 'ondragleave', 'ondrop',
    'onmessage',
    'oncompositionstart', 'oncompositionupdate', 'oncompositionend',
    'onanimationstart', 'onanimationend', 'onanimationiteration', 'ontransitionend',
  ];
  for (const evProp of GLOBAL_EVENT_HANDLERS) {
    Object.defineProperty(Element.prototype, evProp, {
      configurable: true,
      enumerable: true,
      get() {
        return this._inlineHandlers ? (this._inlineHandlers[evProp] ?? null) : null;
      },
      set(fn) {
        if (!this._inlineHandlers) this._inlineHandlers = Object.create(null);
        this._inlineHandlers[evProp] = typeof fn === 'function' ? fn : null;
        if (this._id !== undefined) _updateListenerPin(this);
      },
    });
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

  function _getSelectionStart(el) {
    const len = el.value.length;
    if (el._selStart === undefined || el._selStart === null) return len;
    return Math.max(0, Math.min(len, el._selStart));
  }

  function _getSelectionEnd(el) {
    const len = el.value.length;
    if (el._selEnd === undefined || el._selEnd === null) return len;
    const s = _getSelectionStart(el);
    return Math.max(s, Math.min(len, el._selEnd));
  }

  function _setSelectionRange(el, start, end, direction) {
    const len = el.value.length;
    const rawS = Number(start);
    const s = Math.max(0, Math.min(len, Number.isFinite(rawS) ? Math.trunc(rawS) : 0));
    const rawE = end === undefined || end === null ? s : Number(end);
    const e = Math.max(s, Math.min(len, Number.isFinite(rawE) ? Math.trunc(rawE) : s));
    el._selStart = s;
    el._selEnd = e;
    el._selDir = (direction === 'forward' || direction === 'backward') ? direction : 'none';
  }

  class HTMLInputElement extends HTMLElement {
    get value() {
      return this._id >= 0 ? g.__keel.getInputValue(this._id) : '';
    }
    set value(v) {
      const s = v === null || v === undefined ? '' : String(v);
      if (this.type === 'file' && s === '') {
        this._files = new FileList();
      }
      if (this._id >= 0) g.__keel.setInputValue(this._id, s);
      this._selStart = null;
      this._selEnd = null;
      this._selDir = 'none';
    }
    get type() {
      return (this.getAttribute('type') || 'text').toLowerCase();
    }
    set type(v) {
      this.setAttribute('type', String(v));
    }
    get multiple() {
      return this.hasAttribute('multiple');
    }
    set multiple(v) {
      if (v) this.setAttribute('multiple', '');
      else this.removeAttribute('multiple');
    }
    get accept() {
      return this.getAttribute('accept') || '';
    }
    set accept(v) {
      this.setAttribute('accept', String(v));
    }
    get files() {
      if (!this._files) this._files = new FileList();
      return this._files;
    }
    get checked() { return this.hasAttribute('checked'); }
    set checked(v) {
      if (v) this.setAttribute('checked', '');
      else this.removeAttribute('checked');
    }
    get selectionStart() { return _getSelectionStart(this); }
    set selectionStart(v) {
      const len = this.value.length;
      const s = Math.max(0, Math.min(len, Number(v) || 0));
      const curE = _getSelectionEnd(this);
      this._selStart = s;
      this._selEnd = Math.max(s, curE);
    }
    get selectionEnd() { return _getSelectionEnd(this); }
    set selectionEnd(v) {
      const len = this.value.length;
      const e = Math.max(0, Math.min(len, Number(v) || 0));
      const curS = _getSelectionStart(this);
      this._selEnd = e;
      this._selStart = Math.min(curS, e);
    }
    get selectionDirection() { return this._selDir || 'none'; }
    set selectionDirection(dir) {
      this._selDir = (dir === 'forward' || dir === 'backward') ? dir : 'none';
    }
    select() {
      _setSelectionRange(this, 0, this.value.length, 'none');
      this.dispatchEvent(new Event('select', { bubbles: true, cancelable: false }));
    }
    setSelectionRange(start, end, direction = 'none') {
      _setSelectionRange(this, start, end, direction);
    }
  }

  class HTMLTextAreaElement extends HTMLElement {
    get value() {
      return this._id >= 0 ? g.__keel.getInputValue(this._id) : '';
    }
    set value(v) {
      const s = v === null || v === undefined ? '' : String(v);
      if (this._id >= 0) g.__keel.setInputValue(this._id, s);
      this._selStart = null;
      this._selEnd = null;
      this._selDir = 'none';
    }
    get selectionStart() { return _getSelectionStart(this); }
    set selectionStart(v) {
      const len = this.value.length;
      const s = Math.max(0, Math.min(len, Number(v) || 0));
      const curE = _getSelectionEnd(this);
      this._selStart = s;
      this._selEnd = Math.max(s, curE);
    }
    get selectionEnd() { return _getSelectionEnd(this); }
    set selectionEnd(v) {
      const len = this.value.length;
      const e = Math.max(0, Math.min(len, Number(v) || 0));
      const curS = _getSelectionStart(this);
      this._selEnd = e;
      this._selStart = Math.min(curS, e);
    }
    get selectionDirection() { return this._selDir || 'none'; }
    set selectionDirection(dir) {
      this._selDir = (dir === 'forward' || dir === 'backward') ? dir : 'none';
    }
    select() {
      _setSelectionRange(this, 0, this.value.length, 'none');
      this.dispatchEvent(new Event('select', { bubbles: true, cancelable: false }));
    }
    setSelectionRange(start, end, direction = 'none') {
      _setSelectionRange(this, start, end, direction);
    }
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
    get value() {
      return this._id >= 0 ? g.__keel.getInputValue(this._id) : '';
    }
    set value(v) {
      const s = v === null || v === undefined ? '' : String(v);
      if (this._id >= 0) g.__keel.setInputValue(this._id, s);
    }
    get options() {
      return this.querySelectorAll('option');
    }
    get selectedIndex() {
      const cur = this.value;
      const opts = this.options;
      for (let i = 0; i < opts.length; i++) {
        if (opts[i].value === cur) return i;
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
      this.activeElement = this.body;
      this.scrollingElement = this.documentElement;
      this.defaultView = g;
    }
    createElement(tag) {
      const lower = String(tag).toLowerCase();
      const id = g.__keel.createElement(lower);
      const el = instantiateElement(id, lower, false);
      el.ownerDocument = this;
      return el;
    }
    createElementNS(ns, tag) {
      const lower = String(tag).toLowerCase();
      const isSvg = ns === 'http://www.w3.org/2000/svg';
      const id = g.__keel.createElementNS(lower, isSvg);
      const el = instantiateElement(id, lower, isSvg);
      el.ownerDocument = this;
      return el;
    }
    createTextNode(text) {
      const s = String(text ?? '');
      const id = g.__keel.createText(s);
      const t = new Text(id, s);
      t.ownerDocument = this;
      return t;
    }
    createComment(text) {
      const s = String(text ?? '');
      const id = g.__keel.createComment(s);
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
      const foundId = g.__keel.getElementById(String(id));
      return foundId >= 0 ? wrapNode(foundId) : null;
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
    now: () => g.__keel.nowMs(),
    timeOrigin: 0,
  };
  g.setTimeout = (fn, delay = 0, ...args) => {
    const id = _nextTimerId++;
    _timers.set(id, { fn, args, at: g.__keel.nowMs() + Math.max(0, Number(delay) || 0), interval: null });
    return id;
  };
  g.clearTimeout = (id) => { _timers.delete(id); };
  g.setInterval = (fn, delay = 0, ...args) => {
    const id = _nextTimerId++;
    const ms = Math.max(1, Number(delay) || 1);
    _timers.set(id, { fn, args, at: g.__keel.nowMs() + ms, interval: ms });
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

  // ---- Snapshot-safe Window / Global wiring ----
  const winTarget = new EventTarget();
  winTarget._hostObj = g;

  g.window = g;
  g.self = g;
  g.top = g;
  g.parent = g;
  // Lightweight prototype placeholder before `__keelBootDocument` so vendor snapshots
  // (e.g. React's `canUseDOM` check) succeed without touching Rust `HostSlot`.
  g.document = Object.create(Document.prototype);
  // ---- MediaQueryList & matchMedia ----
  function _parseCssPx(raw) {
    const m = /^([+-]?(?:\d+\.?\d*|\.\d+))\s*(px|rem|em)?$/i.exec(String(raw || '').trim());
    if (!m) return NaN;
    const val = parseFloat(m[1]);
    const unit = (m[2] || 'px').toLowerCase();
    if (unit === 'rem' || unit === 'em') return val * 16;
    return val;
  }

  function _evalMediaClause(clause) {
    const c = clause.trim().toLowerCase();
    if (!c) return true;
    if (c === 'all' || c === 'screen') return true;
    if (c === 'print' || c === 'speech') return false;
    if (!c.startsWith('(') || !c.endsWith(')')) return false;
    const inner = c.slice(1, -1).trim();
    const colon = inner.indexOf(':');
    if (colon < 0) {
      if (inner === 'color' || inner === 'hover' || inner === 'pointer') return true;
      return false;
    }
    const feature = inner.slice(0, colon).trim();
    const value = inner.slice(colon + 1).trim();
    switch (feature) {
      case 'prefers-color-scheme':
        return value === _colorScheme;
      case 'min-width': {
        const px = _parseCssPx(value);
        return Number.isFinite(px) && g.innerWidth >= px;
      }
      case 'max-width': {
        const px = _parseCssPx(value);
        return Number.isFinite(px) && g.innerWidth <= px;
      }
      case 'width': {
        const px = _parseCssPx(value);
        return Number.isFinite(px) && Math.abs(g.innerWidth - px) < 0.5;
      }
      case 'min-height': {
        const px = _parseCssPx(value);
        return Number.isFinite(px) && g.innerHeight >= px;
      }
      case 'max-height': {
        const px = _parseCssPx(value);
        return Number.isFinite(px) && g.innerHeight <= px;
      }
      case 'height': {
        const px = _parseCssPx(value);
        return Number.isFinite(px) && Math.abs(g.innerHeight - px) < 0.5;
      }
      case 'orientation':
        return value === 'landscape' ? g.innerWidth >= g.innerHeight : (value === 'portrait' ? g.innerHeight > g.innerWidth : false);
      case 'hover':
        return value === 'hover';
      case 'pointer':
        return value === 'fine';
      case 'prefers-reduced-motion':
        return value === 'no-preference';
      default:
        return false;
    }
  }

  function _evalMediaQuery(query) {
    const raw = String(query ?? '').trim();
    if (!raw) return true;
    const branches = raw.split(',');
    for (let b = 0; b < branches.length; b++) {
      let branch = branches[b].trim();
      if (!branch) continue;
      let negate = false;
      if (/^not\s+/i.test(branch)) {
        negate = true;
        branch = branch.replace(/^not\s+/i, '').trim();
      } else if (/^only\s+/i.test(branch)) {
        branch = branch.replace(/^only\s+/i, '').trim();
      }
      const clauses = branch.split(/\s+and\s+/i);
      let ok = true;
      for (let i = 0; i < clauses.length; i++) {
        if (!_evalMediaClause(clauses[i])) {
          ok = false;
          break;
        }
      }
      if (negate) ok = !ok;
      if (ok) return true;
    }
    return false;
  }

  function _updateMediaQueryPin(mql) {
    if (!_mediaQueryPins) return;
    if (mql._hasActiveListeners() || typeof mql._onchange === 'function') {
      _mediaQueryPins.add(mql);
    } else {
      _mediaQueryPins.delete(mql);
    }
  }

  class MediaQueryList extends EventTarget {
    constructor(query) {
      super();
      this.media = String(query ?? '');
      this._matches = _evalMediaQuery(this.media);
      this._onchange = null;
      if (_mediaQueries) {
        _mediaQueries.add(new WeakRef(this));
      }
    }
    get matches() {
      return _evalMediaQuery(this.media);
    }
    get onchange() {
      return this._onchange;
    }
    set onchange(fn) {
      this._onchange = typeof fn === 'function' ? fn : null;
      _updateMediaQueryPin(this);
    }
    addEventListener(type, listener, options) {
      super.addEventListener(type, listener, options);
      _updateMediaQueryPin(this);
    }
    removeEventListener(type, listener, options) {
      super.removeEventListener(type, listener, options);
      _updateMediaQueryPin(this);
    }
    addListener(fn) {
      if (typeof fn === 'function') this.addEventListener('change', fn);
    }
    removeListener(fn) {
      if (typeof fn === 'function') this.removeEventListener('change', fn);
    }
  }

  function _updateMediaQueries() {
    if (!_mediaQueries || _mediaQueries.size === 0) return;
    for (const ref of Array.from(_mediaQueries)) {
      const mql = ref.deref();
      if (!mql) {
        _mediaQueries.delete(ref);
        continue;
      }
      const next = _evalMediaQuery(mql.media);
      if (next !== mql._matches) {
        mql._matches = next;
        mql.dispatchEvent(new MediaQueryListEvent('change', { matches: next, media: mql.media, isTrusted: true }));
      }
    }
  }

  // ---- Multi-Window Proxy & Native Bridge Helpers ----
  class WindowProxy {
    constructor(windowId, name) {
      this.windowId = windowId;
      this.name = name || '';
      this.closed = false;
    }
    close() {
      if (this.closed) return;
      this.closed = true;
      g.__keel.closeWindow(this.windowId);
    }
    focus() {
      if (this.closed) return;
      g.__keel.focusWindow(this.windowId);
    }
    postMessage(message, _targetOrigin) {
      if (this.closed) return;
      const payload = typeof message === 'string' ? message : JSON.stringify(message);
      g.__keel.postWindowMessage(this.windowId, payload);
    }
  }

  function _openNativeWindow(opts) {
    const url = String(opts.url ?? '');
    const name = String(opts.name ?? '');
    const title = String(opts.title ?? (name || url || ''));
    const width = Number.isFinite(Number(opts.width)) && Number(opts.width) > 0 ? Number(opts.width) : 800;
    const height = Number.isFinite(Number(opts.height)) && Number(opts.height) > 0 ? Number(opts.height) : 600;
    const hasX = opts.x !== undefined && opts.x !== null && Number.isFinite(Number(opts.x));
    const hasY = opts.y !== undefined && opts.y !== null && Number.isFinite(Number(opts.y));
    const hasPos = hasX || hasY;
    const x = hasX ? Number(opts.x) : 0;
    const y = hasY ? Number(opts.y) : 0;
    const decorations = opts.decorations !== undefined ? Boolean(opts.decorations) : true;
    const isPopover = Boolean(opts.isPopover);
    const id = g.__keel.openWindow(url, name, title, width, height, hasPos, x, y, decorations, isPopover);
    if (id < 0) return null;
    const proxy = new WindowProxy(id, name);
    if (_windowProxies) _windowProxies.set(id, proxy);
    return proxy;
  }

  function _parseWindowFeatures(features) {
    const out = { width: 800, height: 600, x: null, y: null, decorations: true, isPopover: false, title: undefined };
    const raw = String(features ?? '').trim();
    if (!raw) return out;
    const parts = raw.split(',');
    for (let i = 0; i < parts.length; i++) {
      const part = parts[i].trim();
      if (!part) continue;
      const eq = part.indexOf('=');
      const key = (eq >= 0 ? part.slice(0, eq) : part).trim().toLowerCase();
      const val = eq >= 0 ? part.slice(eq + 1).trim() : 'yes';
      const lowerVal = val.toLowerCase();
      const truthy = lowerVal === 'yes' || lowerVal === '1' || lowerVal === 'true';
      if (key === 'width' || key === 'innerwidth') {
        const n = parseFloat(val);
        if (Number.isFinite(n) && n > 0) out.width = n;
      } else if (key === 'height' || key === 'innerheight') {
        const n = parseFloat(val);
        if (Number.isFinite(n) && n > 0) out.height = n;
      } else if (key === 'left' || key === 'screenx') {
        const n = parseFloat(val);
        if (Number.isFinite(n)) out.x = n;
      } else if (key === 'top' || key === 'screeny') {
        const n = parseFloat(val);
        if (Number.isFinite(n)) out.y = n;
      } else if (key === 'popup' || key === 'popover') {
        out.isPopover = truthy;
      } else if (key === 'decorations' || key === 'titlebar') {
        out.decorations = truthy;
      } else if (key === 'title') {
        out.title = val;
      }
    }
    return out;
  }

  g.navigator = {
    userAgent: 'Keel/0.1 (Macintosh; Intel Mac OS X 10_15_7) Native Rust Web Engine',
    language: 'ko-KR',
    languages: ['ko-KR', 'en-US'],
    platform: 'MacIntel',
    maxTouchPoints: 0,
    clipboard: {
      readText() {
        return Promise.resolve(g.__keel.clipboardReadText());
      },
      writeText(text) {
        const ok = g.__keel.clipboardWriteText(String(text ?? ''));
        return ok
          ? Promise.resolve()
          : Promise.reject(new DOMException('Clipboard write failed', 'NotAllowedError'));
      },
    },
  };
  g.__keelColorScheme = _colorScheme;
  g.location = { href: 'keel://localhost/', protocol: 'keel:', host: 'localhost', hostname: 'localhost', pathname: '/', search: '', hash: '' };
  g.innerWidth = 1024;
  g.innerHeight = 768;
  g.outerWidth = 1024;
  g.outerHeight = 768;
  g.devicePixelRatio = 1;
  Object.defineProperties(g, {
    scrollX: { configurable: true, enumerable: true, get: () => (doc && doc.scrollingElement ? doc.scrollingElement.scrollLeft : 0) },
    scrollY: { configurable: true, enumerable: true, get: () => (doc && doc.scrollingElement ? doc.scrollingElement.scrollTop : 0) },
    pageXOffset: { configurable: true, enumerable: true, get: () => (doc && doc.scrollingElement ? doc.scrollingElement.scrollLeft : 0) },
    pageYOffset: { configurable: true, enumerable: true, get: () => (doc && doc.scrollingElement ? doc.scrollingElement.scrollTop : 0) },
  });
  g.scrollTo = (x, y) => { if (doc && doc.scrollingElement) doc.scrollingElement.scrollTo(x, y); };
  g.scrollBy = (x, y) => { if (doc && doc.scrollingElement) doc.scrollingElement.scrollBy(x, y); };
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
  g.matchMedia = (query) => new MediaQueryList(query);
  g.open = (url = '', target = '', features = '') => {
    const parsed = _parseWindowFeatures(features);
    return _openNativeWindow({
      url: String(url ?? ''),
      name: String(target ?? ''),
      title: parsed.title !== undefined ? parsed.title : String(target || url || ''),
      width: parsed.width,
      height: parsed.height,
      x: parsed.x,
      y: parsed.y,
      decorations: parsed.decorations,
      isPopover: parsed.isPopover,
    });
  };
  g.__keelNative = {
    openFileDialog(opts = {}) {
      const multiple = Boolean(opts.multiple);
      const directory = Boolean(opts.directory);
      const title = opts.title ? String(opts.title) : '';
      const accept = opts.accept ? String(opts.accept) : '';
      const filters = Array.isArray(opts.filters) ? opts.filters : undefined;
      return Promise.resolve(g.__keel.openFileDialog(multiple, directory, title, accept, filters));
    },
    saveFileDialog(opts = {}) {
      const title = opts.title ? String(opts.title) : '';
      const defaultName = opts.defaultName ? String(opts.defaultName) : '';
      const filters = Array.isArray(opts.filters) ? opts.filters : (opts.accept ? String(opts.accept) : undefined);
      return Promise.resolve(g.__keel.saveFileDialog(title, defaultName, filters));
    },
    setMenu(items) {
      const ok = g.__keel.setNativeMenu(Array.isArray(items) ? items : []);
      return ok
        ? Promise.resolve()
        : Promise.reject(new DOMException('Failed to update native menu', 'OperationError'));
    },
    openWindow(opts = {}) {
      return _openNativeWindow(opts || {});
    },
  };
  g.getSelection = () => SELECTION_STUB;
  g.CSS = {
    escape: (s) => String(s).replace(/([^\w-])/g, '\\$1'),
    supports: () => true,
  };

  g.File = File;
  g.FileList = FileList;
  g.DataTransfer = DataTransfer;
  g.ClipboardEvent = ClipboardEvent;
  g.DragEvent = DragEvent;
  g.MediaQueryList = MediaQueryList;
  g.MediaQueryListEvent = MediaQueryListEvent;
  g.MessageEvent = MessageEvent;
  g.WindowProxy = WindowProxy;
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
  g.CompositionEvent = CompositionEvent;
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
    log: (...args) => g.__keel.log(0, args.map(String).join(' ')),
    info: (...args) => g.__keel.log(0, args.map(String).join(' ')),
    warn: (...args) => g.__keel.log(1, args.map(String).join(' ')),
    error: (...args) => g.__keel.log(2, args.map(String).join(' ')),
  };

  // ---- Phase 2: Boot-time Document & GC Registry Initialization ----
  g.__keelBootDocument = (docId, htmlId, headId, bodyId, width, height, dpr) => {
    _wrappers = new Map();
    _listenerPins = new Set();
    _imeComposing = false;
    _imeTarget = null;
    _colorScheme = 'light';
    g.__keelColorScheme = 'light';
    _mediaQueries = new Set();
    _mediaQueryPins = new Set();
    _windowProxies = new Map();
    _wrapperRegistry = new FinalizationRegistry((held) => {
      if (_wrappers && _wrappers.get(held.id) === held.ref) {
        _wrappers.delete(held.id);
        g.__keel.onWrapperGc(held.id);
      }
    });
    _timers.clear();
    _rafs.clear();
    _mutationObservers.clear();
    _resizeObservers.clear();
    _intersectionObservers.clear();
    _mutationFlushScheduled = false;
    _resizeFlushScheduled = false;
    _intersectionFlushScheduled = false;

    g.innerWidth = width;
    g.innerHeight = height;
    g.outerWidth = width;
    g.outerHeight = height;
    g.devicePixelRatio = dpr;
    g.performance.timeOrigin = Date.now();

    doc = new Document(docId, htmlId, headId, bodyId);
    g.document = doc;

    const host = g.__keel;
    host.markWrapped(docId);
    host.markWrapped(htmlId);
    host.markWrapped(headId);
    host.markWrapped(bodyId);
  };

  // ---- Host -> JS hooks ----
  const POINTER_EVENT_TYPES = new Set([
    'pointerdown', 'pointerup', 'pointermove', 'pointerenter', 'pointerleave',
    'pointercancel', 'gotpointercapture', 'lostpointercapture',
  ]);

  const NON_TEXT_INPUT_TYPES = new Set([
    'checkbox', 'radio', 'file', 'button', 'submit', 'reset', 'image', 'range', 'color', 'hidden',
  ]);

  function _isTextEditable(el) {
    if (!el || el.nodeType !== 1) return false;
    if (el.localName === 'textarea') return true;
    if (el.localName === 'input') {
      return !NON_TEXT_INPUT_TYPES.has((el.getAttribute('type') || 'text').toLowerCase());
    }
    return false;
  }

  function _runClickDefaultAction(target, clickEv) {
    if (!clickEv || clickEv.defaultPrevented || !target || target.nodeType !== 1 || target.disabled) return;
    if (target.localName === 'input' && target.type === 'file') {
      const paths = g.__keel.openFileDialog(target.multiple, false, '', target.accept || '');
      if (Array.isArray(paths) && paths.length > 0) {
        const fl = new FileList();
        for (let i = 0; i < paths.length; i++) {
          fl.push(new File(paths[i]));
        }
        target._files = fl;
        if (target._id >= 0) {
          g.__keel.setInputValue(target._id, 'C:\\fakepath\\' + fl[0].name);
        }
        target.dispatchEvent(new Event('input', { bubbles: true, cancelable: false, composed: true, isTrusted: true }));
        target.dispatchEvent(new Event('change', { bubbles: true, cancelable: false, isTrusted: true }));
      }
    }
  }

  function _performClipboardAction(action, explicitTarget) {
    const target = explicitTarget
      || ((doc && doc.activeElement && doc.activeElement.isConnected) ? doc.activeElement : (doc ? doc.body : null));
    if (!target) return;

    if (action === 'selectAll') {
      if (_isTextEditable(target)) {
        target.select();
      }
      return;
    }

    if (action === 'copy') {
      const dt = new DataTransfer();
      const ev = new ClipboardEvent('copy', {
        bubbles: true,
        cancelable: true,
        composed: true,
        clipboardData: dt,
        isTrusted: true,
      });
      target.dispatchEvent(ev);
      if (ev.defaultPrevented) {
        if (dt._written) {
          g.__keel.clipboardWriteText(dt.getData('text/plain'));
        }
        return;
      }
      if (_isTextEditable(target)) {
        const val = target.value;
        const s = target.selectionStart;
        const e = target.selectionEnd;
        if (e > s) {
          g.__keel.clipboardWriteText(val.slice(s, e));
        }
      }
      return;
    }

    if (action === 'cut') {
      const dt = new DataTransfer();
      const ev = new ClipboardEvent('cut', {
        bubbles: true,
        cancelable: true,
        composed: true,
        clipboardData: dt,
        isTrusted: true,
      });
      target.dispatchEvent(ev);
      if (ev.defaultPrevented) {
        if (dt._written) {
          g.__keel.clipboardWriteText(dt.getData('text/plain'));
        }
        return;
      }
      if (_isTextEditable(target) && !target.disabled && !target.readOnly) {
        const val = target.value;
        const s = target.selectionStart;
        const e = target.selectionEnd;
        if (e > s) {
          const selected = val.slice(s, e);
          g.__keel.clipboardWriteText(selected);
          const next = val.slice(0, s) + val.slice(e);
          if (target._id >= 0) g.__keel.setInputValue(target._id, next);
          target._selStart = s;
          target._selEnd = s;
          target._selDir = 'none';
          target.dispatchEvent(new InputEvent('input', {
            bubbles: true,
            cancelable: false,
            composed: true,
            data: null,
            inputType: 'deleteByCut',
            isTrusted: true,
          }));
        }
      }
      return;
    }

    if (action === 'paste') {
      const clipText = g.__keel.clipboardReadText();
      const dt = new DataTransfer();
      dt.setData('text/plain', clipText);
      dt._written = false;
      const ev = new ClipboardEvent('paste', {
        bubbles: true,
        cancelable: true,
        composed: true,
        clipboardData: dt,
        isTrusted: true,
      });
      target.dispatchEvent(ev);
      if (!ev.defaultPrevented && _isTextEditable(target) && !target.disabled && !target.readOnly) {
        const val = target.value;
        const s = target.selectionStart;
        const e = target.selectionEnd;
        const next = val.slice(0, s) + clipText + val.slice(e);
        const caret = s + clipText.length;
        if (target._id >= 0) g.__keel.setInputValue(target._id, next);
        target._selStart = caret;
        target._selEnd = caret;
        target._selDir = 'none';
        target.dispatchEvent(new InputEvent('input', {
          bubbles: true,
          cancelable: false,
          composed: true,
          data: clipText,
          inputType: 'insertFromPaste',
          isTrusted: true,
        }));
      }
    }
  }

  function findFocusableAncestor(node) {
    let cur = node;
    while (cur && cur.nodeType === 1) {
      if (cur._id >= 0 && g.__keel.isFocusable(cur._id)) return cur;
      if (!cur.disabled && cur.tabIndex >= 0) return cur;
      cur = cur.parentElement;
    }
    return null;
  }

  g.__keelDispatchPointer = (type, targetId, x, y, button) => {
    const target = wrapNode(targetId) || doc.body;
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
    } else if (type === 'click') {
      _runClickDefaultAction(target, ev);
    }
    return !ev.defaultPrevented;
  };

  g.__keelDispatchClickSequence = (targetId, x, y, button) => {
    const target = wrapNode(targetId) || doc.body;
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
      _runClickDefaultAction(target, clickEv);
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
      if ((meta || ctrl) && !alt) {
        const lowerKey = key.length === 1 ? key.toLowerCase() : '';
        if (lowerKey === 'a') {
          _performClipboardAction('selectAll', target);
          return;
        }
        if (lowerKey === 'c') {
          _performClipboardAction('copy', target);
          return;
        }
        if (lowerKey === 'x') {
          _performClipboardAction('cut', target);
          return;
        }
        if (lowerKey === 'v') {
          _performClipboardAction('paste', target);
          return;
        }
      }
      if (key === 'Tab') {
        const nextId = g.__keel.nextTabTarget(Boolean(shift));
        if (nextId >= 0) {
          const nextEl = wrapNode(nextId);
          if (nextEl && typeof nextEl.focus === 'function') nextEl.focus();
        }
      } else if ((key === 'Enter' || key === ' ') && target.nodeType === 1 && (target.localName === 'button' || target.role === 'button')) {
        target.click();
      } else if (_isTextEditable(target) && !target.disabled && !target.readOnly && !ctrl && !meta && !alt) {
        const val = target.value;
        const s = target.selectionStart;
        const e = target.selectionEnd;
        if (key === 'Backspace') {
          if (e > s) {
            const next = val.slice(0, s) + val.slice(e);
            if (target._id >= 0) g.__keel.setInputValue(target._id, next);
            target._selStart = s;
            target._selEnd = s;
            target._selDir = 'none';
            target.dispatchEvent(new InputEvent('input', { bubbles: true, data: null, inputType: 'deleteContentBackward' }));
          } else if (s > 0) {
            const next = val.slice(0, s - 1) + val.slice(s);
            if (target._id >= 0) g.__keel.setInputValue(target._id, next);
            target._selStart = s - 1;
            target._selEnd = s - 1;
            target._selDir = 'none';
            target.dispatchEvent(new InputEvent('input', { bubbles: true, data: null, inputType: 'deleteContentBackward' }));
          }
        } else if (key === 'Delete') {
          if (e > s) {
            const next = val.slice(0, s) + val.slice(e);
            if (target._id >= 0) g.__keel.setInputValue(target._id, next);
            target._selStart = s;
            target._selEnd = s;
            target._selDir = 'none';
            target.dispatchEvent(new InputEvent('input', { bubbles: true, data: null, inputType: 'deleteContentForward' }));
          } else if (s < val.length) {
            const next = val.slice(0, s) + val.slice(s + 1);
            if (target._id >= 0) g.__keel.setInputValue(target._id, next);
            target._selStart = s;
            target._selEnd = s;
            target._selDir = 'none';
            target.dispatchEvent(new InputEvent('input', { bubbles: true, data: null, inputType: 'deleteContentForward' }));
          }
        } else if (key.length === 1) {
          const next = val.slice(0, s) + key + val.slice(e);
          const caret = s + key.length;
          if (target._id >= 0) g.__keel.setInputValue(target._id, next);
          target._selStart = caret;
          target._selEnd = caret;
          target._selDir = 'none';
          target.dispatchEvent(new InputEvent('input', { bubbles: true, data: key, inputType: 'insertText' }));
        }
      }
    }
  };

  g.__keelDispatchClipboardShortcut = (action) => {
    _performClipboardAction(String(action ?? ''), null);
  };

  g.__keelSetColorScheme = (dark) => {
    _colorScheme = dark ? 'dark' : 'light';
    g.__keelColorScheme = _colorScheme;
    _updateMediaQueries();
  };

  g.__keelDispatchFileDrag = (type, targetId, paths, x, y) => {
    const target = wrapNode(targetId) || (doc ? doc.body : null);
    if (!target) return;
    const dt = new DataTransfer();
    dt._hasFiles = true;
    if (Array.isArray(paths)) {
      for (let i = 0; i < paths.length; i++) {
        dt.files.push(new File(paths[i]));
      }
    }
    dt.dropEffect = type === 'drop' ? 'copy' : 'none';
    dt.effectAllowed = 'copy';
    const ev = new DragEvent(String(type), {
      bubbles: true,
      cancelable: type !== 'dragleave',
      composed: true,
      clientX: x,
      clientY: y,
      dataTransfer: dt,
      isTrusted: true,
    });
    target.dispatchEvent(ev);
  };

  g.__keelDispatchMenuAction = (actionId) => {
    const id = String(actionId ?? '');
    const ev = new CustomEvent('keel:menu', {
      bubbles: false,
      cancelable: true,
      detail: { id },
      isTrusted: true,
    });
    g.dispatchEvent(ev);
    if (!ev.defaultPrevented) {
      if (id === 'edit.copy') _performClipboardAction('copy', null);
      else if (id === 'edit.cut') _performClipboardAction('cut', null);
      else if (id === 'edit.paste') _performClipboardAction('paste', null);
      else if (id === 'edit.selectAll') _performClipboardAction('selectAll', null);
    }
  };

  g.__keelDispatchWindowMessage = (sourceWindowId, payload) => {
    const source = _windowProxies ? (_windowProxies.get(sourceWindowId) || null) : null;
    const ev = new MessageEvent('message', {
      bubbles: false,
      cancelable: false,
      data: payload,
      origin: 'keel://localhost',
      source,
      isTrusted: true,
    });
    ev.sourceWindowId = sourceWindowId;
    g.dispatchEvent(ev);
  };

  g.__keelNotifyWindowClosed = (windowId) => {
    if (!_windowProxies) return;
    const proxy = _windowProxies.get(windowId);
    if (proxy) {
      proxy.closed = true;
    }
  };

  g.__keelDispatchImePreedit = (text, _cursorStart, _cursorEnd) => {
    const target = (doc && doc.activeElement && doc.activeElement.isConnected)
      ? doc.activeElement
      : (doc ? doc.body : null);
    if (!target) return;
    const s = String(text ?? '');
    // `winit` emits `Ime::Preedit("", None)` immediately before `Ime::Commit(s)`.
    // Visual preedit is already cleared in Rust DOM; avoid prematurely firing `compositionend`.
    if (s.length === 0) return;

    if (!_imeComposing || _imeTarget !== target) {
      if (_imeComposing && _imeTarget && _imeTarget !== target) {
        _imeTarget.dispatchEvent(new CompositionEvent('compositionend', {
          bubbles: true,
          cancelable: false,
          composed: true,
          data: '',
          isTrusted: true,
        }));
      }
      _imeComposing = true;
      _imeTarget = target;
      target.dispatchEvent(new CompositionEvent('compositionstart', {
        bubbles: true,
        cancelable: true,
        composed: true,
        data: '',
        isTrusted: true,
      }));
    }

    target.dispatchEvent(new CompositionEvent('compositionupdate', {
      bubbles: true,
      cancelable: false,
      composed: true,
      data: s,
      isTrusted: true,
    }));
    target.dispatchEvent(new InputEvent('input', {
      bubbles: true,
      cancelable: false,
      composed: true,
      data: s,
      inputType: 'insertCompositionText',
      isComposing: true,
      isTrusted: true,
    }));
  };

  g.__keelDispatchImeCommit = (text) => {
    const target = (_imeTarget && _imeTarget.isConnected)
      ? _imeTarget
      : ((doc && doc.activeElement && doc.activeElement.isConnected)
        ? doc.activeElement
        : (doc ? doc.body : null));
    const wasComposing = _imeComposing;
    _imeComposing = false;
    _imeTarget = null;
    if (!target) return;
    target._selStart = null;
    target._selEnd = null;
    target._selDir = 'none';
    const s = String(text ?? '');
    if (wasComposing) {
      target.dispatchEvent(new CompositionEvent('compositionend', {
        bubbles: true,
        cancelable: false,
        composed: true,
        data: s,
        isTrusted: true,
      }));
    }
    target.dispatchEvent(new InputEvent('input', {
      bubbles: true,
      cancelable: false,
      composed: true,
      data: s,
      inputType: 'insertText',
      isComposing: false,
      isTrusted: true,
    }));
  };

  g.__keelDispatchImeCancel = () => {
    const target = (_imeTarget && _imeTarget.isConnected)
      ? _imeTarget
      : (doc ? doc.activeElement : null);
    const wasComposing = _imeComposing;
    _imeComposing = false;
    _imeTarget = null;
    if (wasComposing && target) {
      target.dispatchEvent(new CompositionEvent('compositionend', {
        bubbles: true,
        cancelable: false,
        composed: true,
        data: '',
        isTrusted: true,
      }));
    }
  };

  g.__keelDispatchScroll = (targetId, _scrollLeft, _scrollTop) => {
    const target = wrapNode(targetId) || (doc ? doc.scrollingElement : null);
    if (!target) return;
    const bubbles = Boolean(doc && (target === doc.documentElement || target === doc.body));
    target.dispatchEvent(new Event('scroll', { bubbles, cancelable: false, isTrusted: true }));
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
    _updateMediaQueries();
    g.dispatchEvent(new Event('resize'));
    _flushResizeObservers();
    _flushIntersectionObservers();
  };

  g.__keelTick = () => {
    const now = g.__keel.nowMs();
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

  // ---- Rust-Native Escape Hatch (Zero-Copy SharedArrayBuffer + OS Worker Pool) ----
  const _escapePending = new Map();

  function _unwrapEscapeBuf(buf) {
    if (buf instanceof SharedArrayBuffer || buf instanceof ArrayBuffer) {
      return [buf, 0, buf.byteLength];
    }
    if (ArrayBuffer.isView(buf)) {
      return [buf.buffer, buf.byteOffset, buf.byteLength];
    }
    throw new TypeError('keelNative expects a SharedArrayBuffer, ArrayBuffer, or TypedArray/DataView');
  }

  function _wrapEscapePromise(jobId) {
    return new Promise((resolve, reject) => {
      _escapePending.set(jobId, { resolve, reject });
    });
  }

  g.__keelEscapeResolve = (jobId, ok, value) => {
    const entry = _escapePending.get(jobId);
    if (!entry) return;
    _escapePending.delete(jobId);
    if (ok) entry.resolve(value);
    else entry.reject(new Error(String(value)));
  };

  g.keelNative = {
    allocShared(byteLength) {
      return g.__keelEscape.allocShared(byteLength);
    },
    sha256Sync(buf) {
      const [raw, off, len] = _unwrapEscapeBuf(buf);
      return g.__keelEscape.sha256Sync(raw, off, len);
    },
    sha256(buf) {
      try {
        const [raw, off, len] = _unwrapEscapeBuf(buf);
        return _wrapEscapePromise(g.__keelEscape.sha256(raw, off, len));
      } catch (err) {
        return Promise.reject(err);
      }
    },
    deflate(buf, level = 6) {
      try {
        const [raw, off, len] = _unwrapEscapeBuf(buf);
        return _wrapEscapePromise(g.__keelEscape.deflate(raw, off, len, level));
      } catch (err) {
        return Promise.reject(err);
      }
    },
    inflate(buf) {
      try {
        const [raw, off, len] = _unwrapEscapeBuf(buf);
        return _wrapEscapePromise(g.__keelEscape.inflate(raw, off, len));
      } catch (err) {
        return Promise.reject(err);
      }
    },
    readFileShared(path) {
      try {
        return _wrapEscapePromise(g.__keelEscape.readFileShared(String(path)));
      } catch (err) {
        return Promise.reject(err);
      }
    },
    writeFileShared(path, buf) {
      try {
        const [raw, off, len] = _unwrapEscapeBuf(buf);
        return _wrapEscapePromise(g.__keelEscape.writeFileShared(String(path), raw, off, len));
      } catch (err) {
        return Promise.reject(err);
      }
    },
    transformInPlace(buf, op, param = 0) {
      try {
        const [raw, off, len] = _unwrapEscapeBuf(buf);
        return _wrapEscapePromise(
          g.__keelEscape.transformInPlace(raw, off, len, String(op ?? ''), Number(param ?? 0)),
        );
      } catch (err) {
        return Promise.reject(err);
      }
    },
    poolStats() {
      return g.__keelEscape.poolStats();
    },
  };
})(globalThis);
