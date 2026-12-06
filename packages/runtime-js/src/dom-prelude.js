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
  let _activeNodeIterators = null; // Set<WeakRef<NodeIterator>> for live pre-removal tracking
  let _imeComposing = false;
  let _imeTarget = null;
  let _colorScheme = 'light';
  let _mediaQueries = null;    // Set<WeakRef<MediaQueryList>>
  let _mediaQueryPins = null;  // Set<MediaQueryList> for MQLs with active listeners
  let _windowProxies = null;   // Map<number, WindowProxy>
  let _blobUrls = null;        // Map<string, Blob>
  let _localStorageMap = null; // Map<string, string>
  let _sessionStorageMap = null; // Map<string, string>
  let _historyEntries = null;  // Array<{ url: string, state: any }>
  let _historyIndex = 0;
  let _locationParts = null;   // [href, origin, protocol, username, password, host, hostname, port, pathname, search, hash]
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
    let ownerDoc = doc;
    if (_wrappers) {
      let pid = host.getParent(id);
      while (pid >= 0) {
        if (doc && pid === doc._id) {
          ownerDoc = doc;
          break;
        }
        const pwr = _wrappers.get(pid);
        if (pwr) {
          const pnode = pwr.deref();
          if (pnode) {
            ownerDoc = pnode.nodeType === 9 ? pnode : (pnode.ownerDocument || doc);
            break;
          }
        }
        pid = host.getParent(pid);
      }
    }
    node.ownerDocument = ownerDoc;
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

  // ---- DOMMatrixReadOnly / DOMMatrix (2D & 3D CSS transform matrices) ----
  function _matIdentity() {
    return new Float64Array([1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1]);
  }

  function _matMultiply(a, b) {
    const out = new Float64Array(16);
    for (let col = 0; col < 4; col++) {
      const b0 = b[col * 4];
      const b1 = b[col * 4 + 1];
      const b2 = b[col * 4 + 2];
      const b3 = b[col * 4 + 3];
      out[col * 4] = a[0] * b0 + a[4] * b1 + a[8] * b2 + a[12] * b3;
      out[col * 4 + 1] = a[1] * b0 + a[5] * b1 + a[9] * b2 + a[13] * b3;
      out[col * 4 + 2] = a[2] * b0 + a[6] * b1 + a[10] * b2 + a[14] * b3;
      out[col * 4 + 3] = a[3] * b0 + a[7] * b1 + a[11] * b2 + a[15] * b3;
    }
    return out;
  }

  function _matCheck2D(m) {
    return m[2] === 0 && m[3] === 0 && m[6] === 0 && m[7] === 0 &&
      m[8] === 0 && m[9] === 0 && m[10] === 1 && m[11] === 0 &&
      m[14] === 0 && m[15] === 1;
  }

  function _parseAngleRad(token) {
    const s = String(token || '').trim().toLowerCase();
    const n = parseFloat(s);
    if (!Number.isFinite(n)) return 0;
    if (s.endsWith('rad')) return n;
    if (s.endsWith('grad')) return (n * Math.PI) / 200;
    if (s.endsWith('turn')) return n * Math.PI * 2;
    return (n * Math.PI) / 180;
  }

  function _parseLenPx(token) {
    const s = String(token || '').trim().toLowerCase();
    const n = parseFloat(s);
    if (!Number.isFinite(n)) return 0;
    if (s.endsWith('rem') || s.endsWith('em')) return n * 16;
    return n;
  }

  function _parseTransformString(str) {
    const trimmed = String(str ?? '').trim();
    if (!trimmed || trimmed === 'none') {
      return { m: _matIdentity(), is2D: true };
    }
    let m = _matIdentity();
    let is2D = true;
    const re = /([a-zA-Z0-9_-]+)\s*\(([^)]*)\)/g;
    let match;
    let matchedAny = false;
    while ((match = re.exec(trimmed)) !== null) {
      matchedAny = true;
      const fn = match[1].toLowerCase();
      const args = match[2].split(/[\s,]+/).map((s) => s.trim()).filter(Boolean);
      const t = _matIdentity();
      if (fn === 'matrix' && args.length === 6) {
        const vals = args.map(Number);
        t[0] = vals[0]; t[1] = vals[1];
        t[4] = vals[2]; t[5] = vals[3];
        t[12] = vals[4]; t[13] = vals[5];
      } else if (fn === 'matrix3d' && args.length === 16) {
        for (let i = 0; i < 16; i++) t[i] = Number(args[i]);
        is2D = false;
      } else if (fn === 'translate') {
        t[12] = _parseLenPx(args[0] || 0);
        t[13] = _parseLenPx(args[1] || 0);
      } else if (fn === 'translatex') {
        t[12] = _parseLenPx(args[0] || 0);
      } else if (fn === 'translatey') {
        t[13] = _parseLenPx(args[0] || 0);
      } else if (fn === 'translatez') {
        t[14] = _parseLenPx(args[0] || 0);
        is2D = false;
      } else if (fn === 'translate3d') {
        t[12] = _parseLenPx(args[0] || 0);
        t[13] = _parseLenPx(args[1] || 0);
        t[14] = _parseLenPx(args[2] || 0);
        is2D = false;
      } else if (fn === 'scale') {
        const sx = args.length > 0 ? Number(args[0]) : 1;
        const sy = args.length > 1 ? Number(args[1]) : sx;
        t[0] = sx; t[5] = sy;
      } else if (fn === 'scalex') {
        t[0] = Number(args[0] ?? 1);
      } else if (fn === 'scaley') {
        t[5] = Number(args[0] ?? 1);
      } else if (fn === 'scalez') {
        t[10] = Number(args[0] ?? 1);
        is2D = false;
      } else if (fn === 'scale3d') {
        t[0] = Number(args[0] ?? 1);
        t[5] = Number(args[1] ?? 1);
        t[10] = Number(args[2] ?? 1);
        is2D = false;
      } else if (fn === 'rotate' || fn === 'rotatez') {
        const rad = _parseAngleRad(args[0] || 0);
        const c = Math.cos(rad);
        const s = Math.sin(rad);
        t[0] = c; t[1] = s; t[4] = -s; t[5] = c;
        if (fn === 'rotatez') is2D = false;
      } else if (fn === 'rotatex') {
        const rad = _parseAngleRad(args[0] || 0);
        const c = Math.cos(rad);
        const s = Math.sin(rad);
        t[5] = c; t[6] = s; t[9] = -s; t[10] = c;
        is2D = false;
      } else if (fn === 'rotatey') {
        const rad = _parseAngleRad(args[0] || 0);
        const c = Math.cos(rad);
        const s = Math.sin(rad);
        t[0] = c; t[2] = -s; t[8] = s; t[10] = c;
        is2D = false;
      } else if (fn === 'skew') {
        const ax = _parseAngleRad(args[0] || 0);
        const ay = _parseAngleRad(args[1] || 0);
        t[4] = Math.tan(ax);
        t[1] = Math.tan(ay);
      } else if (fn === 'skewx') {
        t[4] = Math.tan(_parseAngleRad(args[0] || 0));
      } else if (fn === 'skewy') {
        t[1] = Math.tan(_parseAngleRad(args[0] || 0));
      } else if (fn === 'perspective') {
        const d = _parseLenPx(args[0] || 0);
        if (d > 0) t[11] = -1 / d;
        is2D = false;
      } else {
        throw new DOMException('Failed to parse transform string: ' + str, 'SyntaxError');
      }
      m = _matMultiply(m, t);
    }
    if (!matchedAny) {
      throw new DOMException('Failed to parse transform string: ' + str, 'SyntaxError');
    }
    return { m, is2D };
  }

  function _matInvert(m) {
    const inv = new Float64Array(16);
    inv[0] = m[5]*m[10]*m[15] - m[5]*m[11]*m[14] - m[9]*m[6]*m[15] + m[9]*m[7]*m[14] + m[13]*m[6]*m[11] - m[13]*m[7]*m[10];
    inv[4] = -m[4]*m[10]*m[15] + m[4]*m[11]*m[14] + m[8]*m[6]*m[15] - m[8]*m[7]*m[14] - m[12]*m[6]*m[11] + m[12]*m[7]*m[10];
    inv[8] = m[4]*m[9]*m[15] - m[4]*m[11]*m[13] - m[8]*m[5]*m[15] + m[8]*m[7]*m[13] + m[12]*m[5]*m[11] - m[12]*m[7]*m[9];
    inv[12] = -m[4]*m[9]*m[14] + m[4]*m[10]*m[13] + m[8]*m[5]*m[14] - m[8]*m[6]*m[13] - m[12]*m[5]*m[10] + m[12]*m[6]*m[9];
    inv[1] = -m[1]*m[10]*m[15] + m[1]*m[11]*m[14] + m[9]*m[2]*m[15] - m[9]*m[3]*m[14] - m[13]*m[2]*m[11] + m[13]*m[3]*m[10];
    inv[5] = m[0]*m[10]*m[15] - m[0]*m[11]*m[14] - m[8]*m[2]*m[15] + m[8]*m[3]*m[14] + m[12]*m[2]*m[11] - m[12]*m[3]*m[10];
    inv[9] = -m[0]*m[9]*m[15] + m[0]*m[11]*m[13] + m[8]*m[1]*m[15] - m[8]*m[3]*m[13] - m[12]*m[1]*m[11] + m[12]*m[3]*m[9];
    inv[13] = m[0]*m[9]*m[14] - m[0]*m[10]*m[13] - m[8]*m[1]*m[14] + m[8]*m[2]*m[13] + m[12]*m[1]*m[10] - m[12]*m[2]*m[9];
    inv[2] = m[1]*m[6]*m[15] - m[1]*m[7]*m[14] - m[5]*m[2]*m[15] + m[5]*m[3]*m[14] + m[13]*m[2]*m[7] - m[13]*m[3]*m[6];
    inv[6] = -m[0]*m[6]*m[15] + m[0]*m[7]*m[14] + m[4]*m[2]*m[15] - m[4]*m[3]*m[14] - m[12]*m[2]*m[7] + m[12]*m[3]*m[6];
    inv[10] = m[0]*m[5]*m[15] - m[0]*m[7]*m[13] - m[4]*m[1]*m[15] + m[4]*m[3]*m[13] + m[12]*m[1]*m[7] - m[12]*m[3]*m[5];
    inv[14] = -m[0]*m[5]*m[14] + m[0]*m[6]*m[13] + m[4]*m[1]*m[14] - m[4]*m[2]*m[13] - m[12]*m[1]*m[6] + m[12]*m[2]*m[5];
    inv[3] = -m[1]*m[6]*m[11] + m[1]*m[7]*m[10] + m[5]*m[2]*m[11] - m[5]*m[3]*m[10] - m[9]*m[2]*m[7] + m[9]*m[3]*m[6];
    inv[7] = m[0]*m[6]*m[11] - m[0]*m[7]*m[10] - m[4]*m[2]*m[11] + m[4]*m[3]*m[10] + m[8]*m[2]*m[7] - m[8]*m[3]*m[6];
    inv[11] = -m[0]*m[5]*m[11] + m[0]*m[7]*m[9] + m[4]*m[1]*m[11] - m[4]*m[3]*m[9] - m[8]*m[1]*m[7] + m[8]*m[3]*m[5];
    inv[15] = m[0]*m[5]*m[10] - m[0]*m[6]*m[9] - m[4]*m[1]*m[10] + m[4]*m[2]*m[9] + m[8]*m[1]*m[6] - m[8]*m[2]*m[5];
    const det = m[0]*inv[0] + m[1]*inv[4] + m[2]*inv[8] + m[3]*inv[12];
    if (!det || !Number.isFinite(det)) {
      inv.fill(NaN);
      return inv;
    }
    const r = 1 / det;
    for (let i = 0; i < 16; i++) inv[i] *= r;
    return inv;
  }

  class DOMMatrixReadOnly {
    constructor(init) {
      this._m = _matIdentity();
      this._is2D = true;
      if (init === undefined) return;
      if (typeof init === 'string') {
        const parsed = _parseTransformString(init);
        this._m = parsed.m;
        this._is2D = parsed.is2D;
      } else if (Array.isArray(init) || ArrayBuffer.isView(init)) {
        if (init.length === 6) {
          this._m[0] = Number(init[0]); this._m[1] = Number(init[1]);
          this._m[4] = Number(init[2]); this._m[5] = Number(init[3]);
          this._m[12] = Number(init[4]); this._m[13] = Number(init[5]);
          this._is2D = true;
        } else if (init.length === 16) {
          for (let i = 0; i < 16; i++) this._m[i] = Number(init[i]);
          this._is2D = false;
        } else {
          throw new TypeError('DOMMatrix array must have length 6 or 16');
        }
      } else if (init && typeof init === 'object') {
        if (init._m instanceof Float64Array) {
          this._m.set(init._m);
          this._is2D = Boolean(init._is2D);
        } else {
          this._m[0] = Number(init.m11 ?? init.a ?? 1);
          this._m[1] = Number(init.m12 ?? init.b ?? 0);
          this._m[2] = Number(init.m13 ?? 0);
          this._m[3] = Number(init.m14 ?? 0);
          this._m[4] = Number(init.m21 ?? init.c ?? 0);
          this._m[5] = Number(init.m22 ?? init.d ?? 1);
          this._m[6] = Number(init.m23 ?? 0);
          this._m[7] = Number(init.m24 ?? 0);
          this._m[8] = Number(init.m31 ?? 0);
          this._m[9] = Number(init.m32 ?? 0);
          this._m[10] = Number(init.m33 ?? 1);
          this._m[11] = Number(init.m34 ?? 0);
          this._m[12] = Number(init.m41 ?? init.e ?? 0);
          this._m[13] = Number(init.m42 ?? init.f ?? 0);
          this._m[14] = Number(init.m43 ?? 0);
          this._m[15] = Number(init.m44 ?? 1);
          this._is2D = init.is2D !== undefined ? Boolean(init.is2D) : _matCheck2D(this._m);
        }
      }
    }
    get a() { return this._m[0]; }
    get b() { return this._m[1]; }
    get c() { return this._m[4]; }
    get d() { return this._m[5]; }
    get e() { return this._m[12]; }
    get f() { return this._m[13]; }
    get m11() { return this._m[0]; }
    get m12() { return this._m[1]; }
    get m13() { return this._m[2]; }
    get m14() { return this._m[3]; }
    get m21() { return this._m[4]; }
    get m22() { return this._m[5]; }
    get m23() { return this._m[6]; }
    get m24() { return this._m[7]; }
    get m31() { return this._m[8]; }
    get m32() { return this._m[9]; }
    get m33() { return this._m[10]; }
    get m34() { return this._m[11]; }
    get m41() { return this._m[12]; }
    get m42() { return this._m[13]; }
    get m43() { return this._m[14]; }
    get m44() { return this._m[15]; }
    get is2D() { return this._is2D; }
    get isIdentity() {
      const m = this._m;
      return m[0] === 1 && m[1] === 0 && m[2] === 0 && m[3] === 0 &&
        m[4] === 0 && m[5] === 1 && m[6] === 0 && m[7] === 0 &&
        m[8] === 0 && m[9] === 0 && m[10] === 1 && m[11] === 0 &&
        m[12] === 0 && m[13] === 0 && m[14] === 0 && m[15] === 1;
    }
    translate(tx = 0, ty = 0, tz = 0) {
      return new DOMMatrix(this).translateSelf(tx, ty, tz);
    }
    scale(sx = 1, sy, sz = 1, ox = 0, oy = 0, oz = 0) {
      return new DOMMatrix(this).scaleSelf(sx, sy, sz, ox, oy, oz);
    }
    scale3d(scale = 1, ox = 0, oy = 0, oz = 0) {
      return new DOMMatrix(this).scale3dSelf(scale, ox, oy, oz);
    }
    rotate(rotX = 0, rotY, rotZ) {
      return new DOMMatrix(this).rotateSelf(rotX, rotY, rotZ);
    }
    rotateAxisAngle(x = 0, y = 0, z = 0, angle = 0) {
      return new DOMMatrix(this).rotateAxisAngleSelf(x, y, z, angle);
    }
    skewX(sx = 0) { return new DOMMatrix(this).skewXSelf(sx); }
    skewY(sy = 0) { return new DOMMatrix(this).skewYSelf(sy); }
    multiply(other) { return new DOMMatrix(this).multiplySelf(other); }
    flipX() {
      const out = new DOMMatrix(this);
      const t = _matIdentity();
      t[0] = -1;
      out._m = _matMultiply(out._m, t);
      return out;
    }
    flipY() {
      const out = new DOMMatrix(this);
      const t = _matIdentity();
      t[5] = -1;
      out._m = _matMultiply(out._m, t);
      return out;
    }
    inverse() { return new DOMMatrix(this).invertSelf(); }
    transformPoint(pt = {}) {
      const x = Number(pt.x ?? 0);
      const y = Number(pt.y ?? 0);
      const z = Number(pt.z ?? 0);
      const w = Number(pt.w ?? 1);
      const m = this._m;
      return {
        x: m[0] * x + m[4] * y + m[8] * z + m[12] * w,
        y: m[1] * x + m[5] * y + m[9] * z + m[13] * w,
        z: m[2] * x + m[6] * y + m[10] * z + m[14] * w,
        w: m[3] * x + m[7] * y + m[11] * z + m[15] * w,
      };
    }
    toFloat32Array() { return new Float32Array(this._m); }
    toFloat64Array() { return new Float64Array(this._m); }
    toString() {
      const m = this._m;
      if (this._is2D) {
        return `matrix(${m[0]}, ${m[1]}, ${m[4]}, ${m[5]}, ${m[12]}, ${m[13]})`;
      }
      return `matrix3d(${Array.from(m).join(', ')})`;
    }
    toJSON() {
      return {
        a: this.a, b: this.b, c: this.c, d: this.d, e: this.e, f: this.f,
        m11: this.m11, m12: this.m12, m13: this.m13, m14: this.m14,
        m21: this.m21, m22: this.m22, m23: this.m23, m24: this.m24,
        m31: this.m31, m32: this.m32, m33: this.m33, m34: this.m34,
        m41: this.m41, m42: this.m42, m43: this.m43, m44: this.m44,
        is2D: this.is2D, isIdentity: this.isIdentity,
      };
    }
    static fromMatrix(other) { return new DOMMatrixReadOnly(other); }
    static fromFloat32Array(arr) { return new DOMMatrixReadOnly(arr); }
    static fromFloat64Array(arr) { return new DOMMatrixReadOnly(arr); }
  }

  class DOMMatrix extends DOMMatrixReadOnly {
    get a() { return this._m[0]; }
    set a(v) { this._m[0] = Number(v); }
    get b() { return this._m[1]; }
    set b(v) { this._m[1] = Number(v); }
    get c() { return this._m[4]; }
    set c(v) { this._m[4] = Number(v); }
    get d() { return this._m[5]; }
    set d(v) { this._m[5] = Number(v); }
    get e() { return this._m[12]; }
    set e(v) { this._m[12] = Number(v); }
    get f() { return this._m[13]; }
    set f(v) { this._m[13] = Number(v); }
    get m11() { return this._m[0]; }
    set m11(v) { this._m[0] = Number(v); }
    get m12() { return this._m[1]; }
    set m12(v) { this._m[1] = Number(v); }
    get m13() { return this._m[2]; }
    set m13(v) { const n = Number(v); this._m[2] = n; if (n !== 0) this._is2D = false; }
    get m14() { return this._m[3]; }
    set m14(v) { const n = Number(v); this._m[3] = n; if (n !== 0) this._is2D = false; }
    get m21() { return this._m[4]; }
    set m21(v) { this._m[4] = Number(v); }
    get m22() { return this._m[5]; }
    set m22(v) { this._m[5] = Number(v); }
    get m23() { return this._m[6]; }
    set m23(v) { const n = Number(v); this._m[6] = n; if (n !== 0) this._is2D = false; }
    get m24() { return this._m[7]; }
    set m24(v) { const n = Number(v); this._m[7] = n; if (n !== 0) this._is2D = false; }
    get m31() { return this._m[8]; }
    set m31(v) { const n = Number(v); this._m[8] = n; if (n !== 0) this._is2D = false; }
    get m32() { return this._m[9]; }
    set m32(v) { const n = Number(v); this._m[9] = n; if (n !== 0) this._is2D = false; }
    get m33() { return this._m[10]; }
    set m33(v) { const n = Number(v); this._m[10] = n; if (n !== 1) this._is2D = false; }
    get m34() { return this._m[11]; }
    set m34(v) { const n = Number(v); this._m[11] = n; if (n !== 0) this._is2D = false; }
    get m41() { return this._m[12]; }
    set m41(v) { this._m[12] = Number(v); }
    get m42() { return this._m[13]; }
    set m42(v) { this._m[13] = Number(v); }
    get m43() { return this._m[14]; }
    set m43(v) { const n = Number(v); this._m[14] = n; if (n !== 0) this._is2D = false; }
    get m44() { return this._m[15]; }
    set m44(v) { const n = Number(v); this._m[15] = n; if (n !== 1) this._is2D = false; }
    multiplySelf(other) {
      const o = other instanceof DOMMatrixReadOnly ? other : new DOMMatrixReadOnly(other);
      this._m = _matMultiply(this._m, o._m);
      if (!o._is2D) this._is2D = false;
      return this;
    }
    preMultiplySelf(other) {
      const o = other instanceof DOMMatrixReadOnly ? other : new DOMMatrixReadOnly(other);
      this._m = _matMultiply(o._m, this._m);
      if (!o._is2D) this._is2D = false;
      return this;
    }
    translateSelf(tx = 0, ty = 0, tz = 0) {
      const t = _matIdentity();
      t[12] = Number(tx) || 0;
      t[13] = Number(ty) || 0;
      t[14] = Number(tz) || 0;
      this._m = _matMultiply(this._m, t);
      if (t[14] !== 0) this._is2D = false;
      return this;
    }
    scaleSelf(sx = 1, sy, sz = 1, ox = 0, oy = 0, oz = 0) {
      const x = Number(sx);
      const y = sy === undefined ? x : Number(sy);
      const z = Number(sz);
      if (ox || oy || oz) this.translateSelf(ox, oy, oz);
      const t = _matIdentity();
      t[0] = x; t[5] = y; t[10] = z;
      this._m = _matMultiply(this._m, t);
      if (z !== 1 || oz !== 0) this._is2D = false;
      if (ox || oy || oz) this.translateSelf(-ox, -oy, -oz);
      return this;
    }
    scale3dSelf(scale = 1, ox = 0, oy = 0, oz = 0) {
      return this.scaleSelf(scale, scale, scale, ox, oy, oz);
    }
    rotateSelf(rotX = 0, rotY, rotZ) {
      if (rotY === undefined && rotZ === undefined) {
        const rad = (Number(rotX) * Math.PI) / 180;
        const c = Math.cos(rad);
        const s = Math.sin(rad);
        const t = _matIdentity();
        t[0] = c; t[1] = s; t[4] = -s; t[5] = c;
        this._m = _matMultiply(this._m, t);
        return this;
      }
      if (rotZ) this.rotateSelf(rotZ);
      if (rotY) this.rotateAxisAngleSelf(0, 1, 0, rotY);
      if (rotX) this.rotateAxisAngleSelf(1, 0, 0, rotX);
      return this;
    }
    rotateAxisAngleSelf(x = 0, y = 0, z = 0, angle = 0) {
      const len = Math.hypot(x, y, z);
      if (len === 0) return this;
      const nx = x / len; const ny = y / len; const nz = z / len;
      const rad = (Number(angle) * Math.PI) / 180;
      const c = Math.cos(rad); const s = Math.sin(rad); const t1 = 1 - c;
      const t = _matIdentity();
      t[0] = nx*nx*t1 + c;    t[4] = nx*ny*t1 - nz*s; t[8] = nx*nz*t1 + ny*s;
      t[1] = ny*nx*t1 + nz*s; t[5] = ny*ny*t1 + c;    t[9] = ny*nz*t1 - nx*s;
      t[2] = nz*nx*t1 - ny*s; t[6] = nz*ny*t1 + nx*s; t[10] = nz*nz*t1 + c;
      this._m = _matMultiply(this._m, t);
      if (nx !== 0 || ny !== 0) this._is2D = false;
      return this;
    }
    skewXSelf(sx = 0) {
      const t = _matIdentity();
      t[4] = Math.tan((Number(sx) * Math.PI) / 180);
      this._m = _matMultiply(this._m, t);
      return this;
    }
    skewYSelf(sy = 0) {
      const t = _matIdentity();
      t[1] = Math.tan((Number(sy) * Math.PI) / 180);
      this._m = _matMultiply(this._m, t);
      return this;
    }
    invertSelf() {
      this._m = _matInvert(this._m);
      return this;
    }
    static fromMatrix(other) { return new DOMMatrix(other); }
    static fromFloat32Array(arr) { return new DOMMatrix(arr); }
    static fromFloat64Array(arr) { return new DOMMatrix(arr); }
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

  class WheelEvent extends MouseEvent {
    constructor(type, init = {}) {
      super(type, init);
      this.deltaX = Number(init.deltaX) || 0;
      this.deltaY = Number(init.deltaY) || 0;
      this.deltaZ = Number(init.deltaZ) || 0;
      this.deltaMode = Number(init.deltaMode) || 0;
    }
  }
  WheelEvent.DOM_DELTA_PIXEL = 0;
  WheelEvent.DOM_DELTA_LINE = 1;
  WheelEvent.DOM_DELTA_PAGE = 2;

  class HashChangeEvent extends Event {
    constructor(type, init = {}) {
      super(type, init);
      this.oldURL = init.oldURL !== undefined ? String(init.oldURL) : '';
      this.newURL = init.newURL !== undefined ? String(init.newURL) : '';
    }
  }

  class PopStateEvent extends Event {
    constructor(type, init = {}) {
      super(type, init);
      this.state = init.state !== undefined ? init.state : null;
    }
  }

  class SubmitEvent extends Event {
    constructor(type, init = {}) {
      super(type, init);
      this.submitter = init.submitter ?? null;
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

  // ---- TextEncoder & TextDecoder (UTF-8) ----
  function _utf8Encode(str) {
    const s = String(str ?? '');
    const out = [];
    for (let i = 0; i < s.length; i++) {
      let cp = s.charCodeAt(i);
      if (cp >= 0xD800 && cp <= 0xDBFF && i + 1 < s.length) {
        const low = s.charCodeAt(i + 1);
        if (low >= 0xDC00 && low <= 0xDFFF) {
          cp = 0x10000 + ((cp - 0xD800) << 10) + (low - 0xDC00);
          i++;
        } else {
          cp = 0xFFFD;
        }
      } else if (cp >= 0xD800 && cp <= 0xDFFF) {
        cp = 0xFFFD;
      }
      if (cp < 0x80) {
        out.push(cp);
      } else if (cp < 0x800) {
        out.push(0xC0 | (cp >> 6), 0x80 | (cp & 0x3F));
      } else if (cp < 0x10000) {
        out.push(0xE0 | (cp >> 12), 0x80 | ((cp >> 6) & 0x3F), 0x80 | (cp & 0x3F));
      } else {
        out.push(
          0xF0 | (cp >> 18),
          0x80 | ((cp >> 12) & 0x3F),
          0x80 | ((cp >> 6) & 0x3F),
          0x80 | (cp & 0x3F),
        );
      }
    }
    return new Uint8Array(out);
  }

  class TextEncoder {
    constructor() {
      this.encoding = 'utf-8';
    }
    encode(input = '') {
      return _utf8Encode(input);
    }
    encodeInto(source, destination) {
      if (!(destination instanceof Uint8Array)) {
        throw new TypeError('TextEncoder.encodeInto requires a Uint8Array destination');
      }
      const s = String(source ?? '');
      let read = 0;
      let written = 0;
      const cap = destination.length;
      for (let i = 0; i < s.length; i++) {
        let cp = s.charCodeAt(i);
        let step = 1;
        if (cp >= 0xD800 && cp <= 0xDBFF && i + 1 < s.length) {
          const low = s.charCodeAt(i + 1);
          if (low >= 0xDC00 && low <= 0xDFFF) {
            cp = 0x10000 + ((cp - 0xD800) << 10) + (low - 0xDC00);
            step = 2;
          } else {
            cp = 0xFFFD;
          }
        } else if (cp >= 0xD800 && cp <= 0xDFFF) {
          cp = 0xFFFD;
        }
        const need = cp < 0x80 ? 1 : (cp < 0x800 ? 2 : (cp < 0x10000 ? 3 : 4));
        if (written + need > cap) break;
        if (need === 1) {
          destination[written++] = cp;
        } else if (need === 2) {
          destination[written++] = 0xC0 | (cp >> 6);
          destination[written++] = 0x80 | (cp & 0x3F);
        } else if (need === 3) {
          destination[written++] = 0xE0 | (cp >> 12);
          destination[written++] = 0x80 | ((cp >> 6) & 0x3F);
          destination[written++] = 0x80 | (cp & 0x3F);
        } else {
          destination[written++] = 0xF0 | (cp >> 18);
          destination[written++] = 0x80 | ((cp >> 12) & 0x3F);
          destination[written++] = 0x80 | ((cp >> 6) & 0x3F);
          destination[written++] = 0x80 | (cp & 0x3F);
        }
        read += step;
        if (step === 2) i++;
      }
      return { read, written };
    }
  }

  class TextDecoder {
    constructor(label = 'utf-8', options = {}) {
      const norm = String(label ?? 'utf-8').trim().toLowerCase();
      if (norm === 'utf-8' || norm === 'utf8' || norm === 'unicode-1-1-utf-8') {
        this.encoding = 'utf-8';
      } else if (norm === 'ascii' || norm === 'latin1' || norm === 'iso-8859-1' || norm === 'windows-1252') {
        this.encoding = 'windows-1252';
      } else {
        throw new RangeError(`The encoding label provided ('${label}') is invalid.`);
      }
      this.fatal = Boolean(options && options.fatal);
      this.ignoreBOM = Boolean(options && options.ignoreBOM);
      this._pending = [];
      this._bomChecked = false;
    }
    decode(input, options = {}) {
      const stream = Boolean(options && options.stream);
      let bytes;
      if (input === undefined || input === null) {
        bytes = new Uint8Array(0);
      } else if (input instanceof Uint8Array) {
        bytes = input;
      } else if (ArrayBuffer.isView(input)) {
        bytes = new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
      } else if (input instanceof ArrayBuffer || (typeof SharedArrayBuffer !== 'undefined' && input instanceof SharedArrayBuffer)) {
        bytes = new Uint8Array(input);
      } else {
        throw new TypeError('TextDecoder.decode expects an ArrayBuffer or ArrayBufferView');
      }

      if (this.encoding === 'windows-1252') {
        let out = '';
        for (let i = 0; i < bytes.length; i++) out += String.fromCharCode(bytes[i]);
        return out;
      }

      let combined;
      if (this._pending.length > 0) {
        combined = new Uint8Array(this._pending.length + bytes.length);
        combined.set(this._pending, 0);
        combined.set(bytes, this._pending.length);
        this._pending.length = 0;
      } else {
        combined = bytes;
      }

      let i = 0;
      const len = combined.length;
      if (!this._bomChecked) {
        if (len >= 3 && combined[0] === 0xEF && combined[1] === 0xBB && combined[2] === 0xBF) {
          this._bomChecked = true;
          if (!this.ignoreBOM) i = 3;
        } else if (len >= 3 || !stream) {
          this._bomChecked = true;
        } else if (len > 0 && ((len === 1 && combined[0] === 0xEF) || (len === 2 && combined[0] === 0xEF && combined[1] === 0xBB))) {
          for (let k = 0; k < len; k++) this._pending.push(combined[k]);
          return '';
        } else if (len > 0) {
          this._bomChecked = true;
        }
      }

      let out = '';
      while (i < len) {
        const b0 = combined[i];
        if (b0 < 0x80) {
          out += String.fromCharCode(b0);
          i++;
          continue;
        }
        let needed = 0;
        let minCp = 0;
        let cp = 0;
        if (b0 >= 0xC2 && b0 <= 0xDF) {
          needed = 2; minCp = 0x80; cp = b0 & 0x1F;
        } else if (b0 >= 0xE0 && b0 <= 0xEF) {
          needed = 3; minCp = 0x800; cp = b0 & 0x0F;
        } else if (b0 >= 0xF0 && b0 <= 0xF4) {
          needed = 4; minCp = 0x10000; cp = b0 & 0x07;
        } else {
          if (this.fatal) {
            this._pending.length = 0;
            this._bomChecked = false;
            throw new TypeError('The encoded data was not valid for encoding utf-8');
          }
          out += '\uFFFD';
          i++;
          continue;
        }

        if (i + needed > len) {
          if (stream) {
            for (let k = i; k < len; k++) this._pending.push(combined[k]);
            break;
          }
          if (this.fatal) {
            this._pending.length = 0;
            this._bomChecked = false;
            throw new TypeError('The encoded data was not valid for encoding utf-8');
          }
          out += '\uFFFD';
          break;
        }

        let valid = true;
        let consumed = 1;
        for (let k = 1; k < needed; k++) {
          const bk = combined[i + k];
          if ((bk & 0xC0) !== 0x80) {
            valid = false;
            break;
          }
          cp = (cp << 6) | (bk & 0x3F);
          consumed++;
        }
        if (valid && (cp < minCp || cp > 0x10FFFF || (cp >= 0xD800 && cp <= 0xDFFF))) {
          valid = false;
        }
        if (!valid) {
          if (this.fatal) {
            this._pending.length = 0;
            this._bomChecked = false;
            throw new TypeError('The encoded data was not valid for encoding utf-8');
          }
          out += '\uFFFD';
          i += consumed;
          continue;
        }
        if (cp <= 0xFFFF) {
          out += String.fromCharCode(cp);
        } else {
          const u = cp - 0x10000;
          out += String.fromCharCode(0xD800 + (u >> 10), 0xDC00 + (u & 0x3FF));
        }
        i += needed;
      }

      if (!stream) {
        this._pending.length = 0;
        this._bomChecked = false;
      }
      return out;
    }
  }

  // ---- Blob & File ----
  function _concatBlobParts(parts) {
    const chunks = [];
    let total = 0;
    for (let i = 0; i < parts.length; i++) {
      const p = parts[i];
      let bytes;
      if (p instanceof Blob) {
        bytes = p._bytes;
      } else if (p instanceof Uint8Array) {
        bytes = p;
      } else if (ArrayBuffer.isView(p)) {
        bytes = new Uint8Array(p.buffer, p.byteOffset, p.byteLength);
      } else if (p instanceof ArrayBuffer || (typeof SharedArrayBuffer !== 'undefined' && p instanceof SharedArrayBuffer)) {
        bytes = new Uint8Array(p);
      } else {
        bytes = _utf8Encode(String(p));
      }
      chunks.push(bytes);
      total += bytes.byteLength;
    }
    const merged = new Uint8Array(total);
    let offset = 0;
    for (let i = 0; i < chunks.length; i++) {
      merged.set(chunks[i], offset);
      offset += chunks[i].byteLength;
    }
    return merged;
  }

  class Blob {
    constructor(parts = [], options = {}) {
      const arr = Array.isArray(parts) ? parts : (parts === undefined || parts === null ? [] : [parts]);
      this._bytes = _concatBlobParts(arr);
      const rawType = options && options.type !== undefined ? String(options.type) : '';
      this.type = /^[\x20-\x7E]*$/.test(rawType) ? rawType.toLowerCase() : '';
    }
    get size() {
      return this._bytes.byteLength;
    }
    slice(start = 0, end = this.size, contentType = '') {
      const len = this._bytes.byteLength;
      let relStart = Number(start) || 0;
      let relEnd = end === undefined ? len : (Number(end) || 0);
      if (relStart < 0) relStart = Math.max(len + relStart, 0);
      else relStart = Math.min(relStart, len);
      if (relEnd < 0) relEnd = Math.max(len + relEnd, 0);
      else relEnd = Math.min(relEnd, len);
      const sliced = relEnd > relStart ? this._bytes.slice(relStart, relEnd) : new Uint8Array(0);
      return new Blob([sliced], { type: contentType });
    }
    arrayBuffer() {
      return Promise.resolve(this._bytes.slice().buffer);
    }
    bytes() {
      return Promise.resolve(this._bytes.slice());
    }
    text() {
      return Promise.resolve(new TextDecoder().decode(this._bytes));
    }
  }

  class File extends Blob {
    constructor(partsOrPath, name, opts = {}) {
      if (typeof partsOrPath === 'string' && name === undefined) {
        const guessedName = _pathBasename(partsOrPath);
        super([], { type: opts.type || _guessMimeType(guessedName) });
        this.path = partsOrPath;
        this.name = guessedName;
        this._explicitSize = opts.size !== undefined ? Number(opts.size) : null;
        this.lastModified = opts.lastModified ?? Date.now();
      } else {
        const parts = Array.isArray(partsOrPath) ? partsOrPath : [partsOrPath];
        const fileName = String(name ?? '');
        super(parts, { type: opts.type !== undefined ? opts.type : _guessMimeType(fileName) });
        this.name = fileName;
        this.path = opts.path ? String(opts.path) : '';
        this._explicitSize = opts.size !== undefined ? Number(opts.size) : null;
        this.lastModified = opts.lastModified ?? Date.now();
      }
    }
    get size() {
      return this._explicitSize !== null ? this._explicitSize : this._bytes.byteLength;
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
      this.onabort = null;
    }
    throwIfAborted() {
      if (this.aborted) throw this.reason;
    }
    static abort(reason) {
      const s = new AbortSignal();
      s.aborted = true;
      s.reason = reason !== undefined ? reason : new DOMException('This operation was aborted', 'AbortError');
      return s;
    }
    static timeout(ms) {
      const ctrl = new AbortController();
      const delay = Math.max(0, Number(ms) || 0);
      g.setTimeout(() => {
        ctrl.abort(new DOMException('The operation timed out.', 'TimeoutError'));
      }, delay);
      return ctrl.signal;
    }
    static any(signals) {
      const ctrl = new AbortController();
      const list = Array.from(signals || []);
      for (let i = 0; i < list.length; i++) {
        const sig = list[i];
        if (sig && sig.aborted) {
          ctrl.abort(sig.reason);
          return ctrl.signal;
        }
      }
      for (let i = 0; i < list.length; i++) {
        const sig = list[i];
        if (sig && typeof sig.addEventListener === 'function') {
          sig.addEventListener('abort', () => ctrl.abort(sig.reason), { once: true });
        }
      }
      return ctrl.signal;
    }
  }
  class AbortController {
    constructor() {
      this.signal = new AbortSignal();
    }
    abort(reason) {
      if (this.signal.aborted) return;
      this.signal.aborted = true;
      this.signal.reason = reason !== undefined ? reason : new DOMException('The operation was aborted.', 'AbortError');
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
            if (!el._isModal || !el.hasAttribute('open')) return false;
            break;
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
    SHOW_ATTRIBUTE: 0x2,
    SHOW_TEXT: 0x4,
    SHOW_CDATA_SECTION: 0x8,
    SHOW_ENTITY_REFERENCE: 0x10,
    SHOW_ENTITY: 0x20,
    SHOW_PROCESSING_INSTRUCTION: 0x40,
    SHOW_COMMENT: 0x80,
    SHOW_DOCUMENT: 0x100,
    SHOW_DOCUMENT_TYPE: 0x200,
    SHOW_DOCUMENT_FRAGMENT: 0x400,
    SHOW_NOTATION: 0x800,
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

  // ---- NodeIterator (WHATWG live pre-removal tracking for DOMPurify / CKEditor) ----
  function _treeOrderPrev(node, root) {
    if (!node || node === root) return null;
    let sib = node.previousSibling;
    if (sib) {
      while (sib.lastChild) sib = sib.lastChild;
      return sib;
    }
    const p = node.parentNode;
    return p && (p === root || root.contains(p)) ? p : null;
  }

  function _treeOrderNextFollowingSubtree(node, root) {
    let cur = node;
    while (cur && cur !== root) {
      if (cur.nextSibling) return cur.nextSibling;
      cur = cur.parentNode;
    }
    return null;
  }

  function _treeOrderNext(node, root) {
    if (!node) return null;
    if (node.firstChild) return node.firstChild;
    return _treeOrderNextFollowingSubtree(node, root);
  }

  function _notifyNodeIteratorsBeforeRemove(removedNode) {
    if (!_activeNodeIterators || _activeNodeIterators.size === 0 || !removedNode) return;
    for (const wr of _activeNodeIterators) {
      const iter = wr.deref();
      if (!iter) {
        _activeNodeIterators.delete(wr);
        continue;
      }
      if (removedNode === iter.root) continue;
      if (!removedNode.contains(iter._referenceNode)) continue;
      if (iter._pointerBeforeReferenceNode) {
        const next = _treeOrderNextFollowingSubtree(removedNode, iter.root);
        if (next) {
          iter._referenceNode = next;
          continue;
        }
        iter._pointerBeforeReferenceNode = false;
      }
      const prev = _treeOrderPrev(removedNode, iter.root);
      iter._referenceNode = prev || iter.root;
    }
  }

  class NodeIterator {
    constructor(root, whatToShow = NodeFilter.SHOW_ALL, filter = null) {
      if (!root) throw new TypeError("Failed to execute 'createNodeIterator': root is required");
      this.root = root;
      this.whatToShow = whatToShow >>> 0;
      this.filter = filter;
      this._referenceNode = root;
      this._pointerBeforeReferenceNode = true;
      this._wr = null;
      if (_activeNodeIterators) {
        this._wr = new WeakRef(this);
        _activeNodeIterators.add(this._wr);
      }
    }
    get referenceNode() { return this._referenceNode; }
    get pointerBeforeReferenceNode() { return this._pointerBeforeReferenceNode; }
    _accept(node) {
      if (!nodeMatchesShow(node, this.whatToShow)) return NodeFilter.FILTER_SKIP;
      if (!this.filter) return NodeFilter.FILTER_ACCEPT;
      if (typeof this.filter === 'function') return this.filter(node);
      if (typeof this.filter.acceptNode === 'function') return this.filter.acceptNode(node);
      return NodeFilter.FILTER_ACCEPT;
    }
    nextNode() {
      let node = this._referenceNode;
      let before = this._pointerBeforeReferenceNode;
      while (true) {
        if (!before) {
          node = _treeOrderNext(node, this.root);
          if (!node) return null;
        } else {
          before = false;
        }
        const res = this._accept(node);
        if (res === NodeFilter.FILTER_ACCEPT) {
          this._referenceNode = node;
          this._pointerBeforeReferenceNode = false;
          return node;
        }
      }
    }
    previousNode() {
      let node = this._referenceNode;
      let before = this._pointerBeforeReferenceNode;
      while (true) {
        if (before) {
          node = _treeOrderPrev(node, this.root);
          if (!node) return null;
        } else {
          before = true;
        }
        const res = this._accept(node);
        if (res === NodeFilter.FILTER_ACCEPT) {
          this._referenceNode = node;
          this._pointerBeforeReferenceNode = true;
          return node;
        }
      }
    }
    detach() {
      if (this._wr && _activeNodeIterators) {
        _activeNodeIterators.delete(this._wr);
        this._wr = null;
      }
    }
  }

  // ---- Live NodeList helper (backed by Rust Arena Fast API `getChildCount`/`getChildAt`) ----
  function _isArrayIndexProp(prop) {
    if (typeof prop !== 'string' || prop.length === 0) return -1;
    const n = Number(prop);
    if (Number.isInteger(n) && n >= 0 && String(n) === prop) return n;
    return -1;
  }

  class NodeList {
    constructor() {}
    get length() { return 0; }
    item(_index) { return null; }
    forEach(cb, thisArg) {
      const len = this.length;
      for (let i = 0; i < len; i++) {
        cb.call(thisArg, this[i], i, this);
      }
    }
    *entries() {
      for (let i = 0; i < this.length; i++) yield [i, this[i]];
    }
    *values() {
      for (let i = 0; i < this.length; i++) yield this[i];
    }
    *keys() {
      for (let i = 0; i < this.length; i++) yield i;
    }
    [Symbol.iterator]() {
      return this.values();
    }
  }

  function createLiveChildNodes(owner) {
    const getLength = () => {
      if (owner._id < 0) return owner._childNodes ? owner._childNodes.length : 0;
      return g.__keel.getChildCount(owner._id);
    };
    const getItemAt = (idx) => {
      if (idx < 0) return undefined;
      if (owner._id < 0) {
        return owner._childNodes && idx < owner._childNodes.length ? owner._childNodes[idx] : undefined;
      }
      const cid = g.__keel.getChildAt(owner._id, idx);
      return cid >= 0 ? wrapNode(cid) : undefined;
    };
    const target = Object.create(NodeList.prototype);
    return new Proxy(target, {
      get(t, prop, receiver) {
        if (prop === 'length') return getLength();
        if (prop === 'item') {
          return (index) => {
            const idx = Number(index) >>> 0;
            const v = getItemAt(idx);
            return v === undefined ? null : v;
          };
        }
        if (prop === Symbol.toStringTag) return 'NodeList';
        const idx = _isArrayIndexProp(prop);
        if (idx >= 0) return getItemAt(idx);
        const val = Reflect.get(t, prop, receiver);
        return typeof val === 'function' ? val.bind(receiver) : val;
      },
      has(t, prop) {
        if (prop === 'length') return true;
        const idx = _isArrayIndexProp(prop);
        if (idx >= 0) return idx < getLength();
        return Reflect.has(t, prop);
      },
      ownKeys() {
        const len = getLength();
        const keys = new Array(len);
        for (let i = 0; i < len; i++) keys[i] = String(i);
        return keys;
      },
      getOwnPropertyDescriptor(t, prop) {
        const idx = _isArrayIndexProp(prop);
        if (idx >= 0) {
          const v = getItemAt(idx);
          if (v !== undefined) {
            return { value: v, writable: false, enumerable: true, configurable: true };
          }
          return undefined;
        }
        return Reflect.getOwnPropertyDescriptor(t, prop);
      },
    });
  }

  function _setOwnerDocumentRecursive(node, targetDoc) {
    if (!node) return;
    if (node.nodeType !== 9) node.ownerDocument = targetDoc;
    if (node._id < 0 && Array.isArray(node._childNodes)) {
      for (let i = 0; i < node._childNodes.length; i++) {
        _setOwnerDocumentRecursive(node._childNodes[i], targetDoc);
      }
    } else if (node._id >= 0 && _wrappers) {
      const host = g.__keel;
      const stack = [];
      let cid = host.getFirstChild(node._id);
      while (cid >= 0) {
        stack.push(cid);
        cid = host.getNextSibling(cid);
      }
      while (stack.length > 0) {
        const curId = stack.pop();
        const wr = _wrappers.get(curId);
        if (wr) {
          const w = wr.deref();
          if (w && w.nodeType !== 9) w.ownerDocument = targetDoc;
        }
        let sub = host.getFirstChild(curId);
        while (sub >= 0) {
          stack.push(sub);
          sub = host.getNextSibling(sub);
        }
      }
    }
  }

  function _replaceChildrenImpl(parent, nodes) {
    const ownerDoc = parent.nodeType === 9 ? parent : (parent.ownerDocument || doc);
    const frag = ownerDoc ? ownerDoc.createDocumentFragment() : new DocumentFragment();
    for (let i = 0; i < nodes.length; i++) {
      const n = nodes[i];
      if (n instanceof Node) {
        frag.appendChild(n);
      } else {
        const text = ownerDoc ? ownerDoc.createTextNode(String(n)) : new Text(-1, String(n));
        frag.appendChild(text);
      }
    }
    while (parent.firstChild) {
      parent.removeChild(parent.firstChild);
    }
    if (frag.firstChild) {
      parent.appendChild(frag);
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
      this._liveChildNodes = null;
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
      if (!this._liveChildNodes) {
        this._liveChildNodes = createLiveChildNodes(this);
      }
      return this._liveChildNodes;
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
      const posA = Array.prototype.indexOf.call(siblings, chainA[i]);
      const posB = Array.prototype.indexOf.call(siblings, chainB[i]);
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
        _notifyNodeIteratorsBeforeRemove(child);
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
      _notifyNodeIteratorsBeforeRemove(child);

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
  Node.DOCUMENT_TYPE_NODE = 10;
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
    get childElementCount() {
      let c = 0;
      for (let i = 0; i < this._childNodes.length; i++) {
        if (this._childNodes[i].nodeType === 1) c++;
      }
      return c;
    }
    get firstElementChild() { return this._childNodes.find((n) => n.nodeType === 1) || null; }
    get lastElementChild() {
      for (let i = this._childNodes.length - 1; i >= 0; i--) {
        if (this._childNodes[i].nodeType === 1) return this._childNodes[i];
      }
      return null;
    }
    append(...nodes) {
      const d = this.ownerDocument || doc;
      for (const n of nodes) {
        this.appendChild(n instanceof Node ? n : d.createTextNode(String(n)));
      }
    }
    prepend(...nodes) {
      const d = this.ownerDocument || doc;
      const first = this.firstChild;
      for (const n of nodes) {
        this.insertBefore(n instanceof Node ? n : d.createTextNode(String(n)), first);
      }
    }
    replaceChildren(...nodes) {
      _replaceChildrenImpl(this, nodes);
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

  // ---- Attr & NamedNodeMap (live Element.prototype.attributes) ----
  class Attr {
    constructor(name, value, ownerElement = null) {
      const k = String(name).toLowerCase();
      this.nodeType = 2;
      this.name = k;
      this.localName = k;
      this.nodeName = k;
      this.prefix = null;
      this.namespaceURI = null;
      this.specified = true;
      this.ownerElement = ownerElement;
      this._value = value === null || value === undefined ? '' : String(value);
    }
    get value() {
      if (this.ownerElement && this.ownerElement.hasAttribute(this.name)) {
        return this.ownerElement.getAttribute(this.name) ?? '';
      }
      return this._value;
    }
    set value(v) {
      this._value = String(v ?? '');
      if (this.ownerElement) {
        this.ownerElement.setAttribute(this.name, this._value);
      }
    }
    get nodeValue() { return this.value; }
    set nodeValue(v) { this.value = v; }
    get textContent() { return this.value; }
    set textContent(v) { this.value = v; }
  }

  class NamedNodeMap {
    constructor() {}
    get length() { return 0; }
    item(_index) { return null; }
    getNamedItem(_name) { return null; }
    getNamedItemNS(_ns, _localName) { return null; }
    setNamedItem(_attr) { return null; }
    setNamedItemNS(_attr) { return null; }
    removeNamedItem(_name) { return null; }
    removeNamedItemNS(_ns, _localName) { return null; }
    *[Symbol.iterator]() {}
  }

  function createNamedNodeMap(el) {
    const getNames = () => el.getAttributeNames();
    const makeAttr = (name) => {
      const k = String(name).toLowerCase();
      const v = el.getAttribute(k);
      if (v === null) return null;
      return new Attr(k, v, el);
    };
    const api = {
      item(index) {
        const idx = Number(index) >>> 0;
        const names = getNames();
        if (idx >= names.length) return null;
        return makeAttr(names[idx]);
      },
      getNamedItem(name) {
        return makeAttr(name);
      },
      getNamedItemNS(_ns, localName) {
        return makeAttr(localName);
      },
      setNamedItem(attr) {
        if (!attr || typeof attr !== 'object' || !attr.name) {
          throw new TypeError("Failed to execute 'setNamedItem' on 'NamedNodeMap': parameter 1 is not of type 'Attr'.");
        }
        const k = String(attr.name).toLowerCase();
        const prev = makeAttr(k);
        if (prev) prev.ownerElement = null;
        el.setAttribute(k, attr.value ?? '');
        if (attr instanceof Attr) attr.ownerElement = el;
        return prev;
      },
      setNamedItemNS(attr) {
        return api.setNamedItem(attr);
      },
      removeNamedItem(name) {
        const k = String(name).toLowerCase();
        const prev = makeAttr(k);
        if (!prev) {
          throw new DOMException(`Failed to execute 'removeNamedItem' on 'NamedNodeMap': No item with name '${name}' was found.`, 'NotFoundError');
        }
        prev.ownerElement = null;
        el.removeAttribute(k);
        return prev;
      },
      removeNamedItemNS(_ns, localName) {
        return api.removeNamedItem(localName);
      },
      *[Symbol.iterator]() {
        const names = getNames();
        for (let i = 0; i < names.length; i++) {
          const a = makeAttr(names[i]);
          if (a) yield a;
        }
      },
    };
    const target = Object.create(NamedNodeMap.prototype);
    return new Proxy(target, {
      get(t, prop, receiver) {
        if (prop === 'length') return getNames().length;
        if (prop === Symbol.toStringTag) return 'NamedNodeMap';
        if (prop === Symbol.iterator) return api[Symbol.iterator];
        if (typeof prop === 'string' && Object.prototype.hasOwnProperty.call(api, prop)) {
          return api[prop];
        }
        const idx = _isArrayIndexProp(prop);
        if (idx >= 0) {
          const names = getNames();
          return idx < names.length ? makeAttr(names[idx]) : undefined;
        }
        if (typeof prop === 'string' && !(prop in t)) {
          const named = makeAttr(prop);
          if (named) return named;
        }
        const val = Reflect.get(t, prop, receiver);
        return typeof val === 'function' ? val.bind(receiver) : val;
      },
      has(t, prop) {
        if (prop === 'length') return true;
        const idx = _isArrayIndexProp(prop);
        if (idx >= 0) return idx < getNames().length;
        if (typeof prop === 'string' && el.hasAttribute(prop)) return true;
        return Reflect.has(t, prop);
      },
      ownKeys() {
        const names = getNames();
        const keys = new Array(names.length);
        for (let i = 0; i < names.length; i++) keys[i] = String(i);
        return keys;
      },
      getOwnPropertyDescriptor(t, prop) {
        const idx = _isArrayIndexProp(prop);
        if (idx >= 0) {
          const names = getNames();
          if (idx < names.length) {
            return { value: makeAttr(names[idx]), writable: false, enumerable: true, configurable: true };
          }
          return undefined;
        }
        return Reflect.getOwnPropertyDescriptor(t, prop);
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
      this._attributes = null;
      this._scrollTop = 0;
      this._scrollLeft = 0;
      this._capturedPointers = null;
    }
    get attributes() {
      if (!this._attributes) this._attributes = createNamedNodeMap(this);
      return this._attributes;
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
    get form() { return _findAssociatedForm(this); }
    get innerHTML() {
      if (this._id < 0) return '';
      return g.__keelWeb.getInnerHtml(this._id);
    }
    set innerHTML(v) {
      const html = v === null || v === undefined ? '' : String(v);
      if (this._id < 0) {
        this.textContent = html;
        return;
      }
      const host = g.__keel;
      const observe = _mutationObservers.size > 0;
      const removed = observe ? Array.from(this.childNodes) : null;
      if (doc && doc.activeElement && doc.activeElement._id >= 0 && doc.activeElement !== this && host.contains(this._id, doc.activeElement._id)) {
        doc.activeElement = doc.body;
      }
      const isSvgCtx = this.namespaceURI === 'http://www.w3.org/2000/svg' && this.localName !== 'foreignobject';
      g.__keelWeb.setInnerHtml(this._id, html, isSvgCtx);
      _pruneDisconnectedPins();
      if (host.isConnected(this._id)) {
        _pinConnectedSubtree(this._id);
      }
      if (observe) {
        const added = Array.from(this.childNodes);
        if (removed.length > 0 || added.length > 0) {
          _notifyMutation({ type: 'childList', target: this, addedNodes: added, removedNodes: removed });
        }
      }
    }
    get outerHTML() {
      if (this._id < 0) return '';
      return g.__keelWeb.getOuterHtml(this._id);
    }
    set outerHTML(v) {
      const parent = this.parentNode;
      if (!parent) return;
      const html = v === null || v === undefined ? '' : String(v);
      const isSvgCtx = parent.namespaceURI === 'http://www.w3.org/2000/svg' && parent.localName !== 'foreignobject';
      const ids = g.__keelWeb.parseHtmlFragment(html, isSvgCtx);
      for (let i = 0; i < ids.length; i++) {
        const node = wrapNode(ids[i]);
        if (node) parent.insertBefore(node, this);
      }
      parent.removeChild(this);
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
    replaceChildren(...nodes) {
      _replaceChildrenImpl(this, nodes);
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
      const pos = String(position).toLowerCase();
      const html = String(text ?? '');
      const ctxEl = (pos === 'beforebegin' || pos === 'afterend') ? this.parentElement : this;
      const isSvgCtx = Boolean(ctxEl && ctxEl.namespaceURI === 'http://www.w3.org/2000/svg' && ctxEl.localName !== 'foreignobject');
      const ids = g.__keelWeb.parseHtmlFragment(html, isSvgCtx);
      const nodes = [];
      for (let i = 0; i < ids.length; i++) {
        const n = wrapNode(ids[i]);
        if (n) nodes.push(n);
      }
      if (pos === 'beforebegin') {
        const p = this.parentNode;
        if (!p) return;
        for (const n of nodes) p.insertBefore(n, this);
      } else if (pos === 'afterbegin') {
        const ref = this.firstChild;
        for (const n of nodes) this.insertBefore(n, ref);
      } else if (pos === 'beforeend') {
        for (const n of nodes) this.appendChild(n);
      } else if (pos === 'afterend') {
        const p = this.parentNode;
        if (!p) return;
        const ref = this.nextSibling;
        for (const n of nodes) p.insertBefore(n, ref);
      }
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
    getAttributeNode(name) {
      return this.attributes.getNamedItem(name);
    }
    setAttributeNode(attr) {
      return this.attributes.setNamedItem(attr);
    }
    removeAttributeNode(attr) {
      if (!attr || !attr.name) {
        throw new TypeError("Failed to execute 'removeAttributeNode' on 'Element': parameter 1 is not of type 'Attr'.");
      }
      return this.attributes.removeNamedItem(attr.name);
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
      _dispatchClickWithActivation(this, ev);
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
    'onmessage', 'onhashchange', 'onpopstate', 'onclose', 'onload', 'onerror', 'onresize',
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

  function _findAssociatedForm(el) {
    if (!el || el.nodeType !== 1) return null;
    const formAttr = el.getAttribute('form');
    if (formAttr && doc) {
      const byId = doc.getElementById(formAttr);
      if (byId && byId.localName === 'form') return byId;
    }
    return el.closest('form');
  }

  class HTMLDivElement extends HTMLElement {}
  class HTMLSpanElement extends HTMLElement {}
  class HTMLLabelElement extends HTMLElement {
    get control() {
      const f = this.getAttribute('for');
      if (f && doc) return doc.getElementById(f);
      return this.querySelector('input, button, select, textarea');
    }
  }
  class HTMLButtonElement extends HTMLElement {}
  class HTMLFormElement extends HTMLElement {
    get action() { return this.getAttribute('action') || ''; }
    set action(v) { this.setAttribute('action', String(v)); }
    get method() { return (this.getAttribute('method') || 'get').toLowerCase(); }
    set method(v) { this.setAttribute('method', String(v)); }
    get elements() {
      return this.querySelectorAll('input, button, select, textarea, fieldset');
    }
    submit() {
      this.dispatchEvent(new SubmitEvent('submit', { bubbles: true, cancelable: true, submitter: null }));
    }
    requestSubmit(submitter = null) {
      if (submitter !== null && submitter !== undefined) {
        if (submitter.nodeType !== 1 || _findAssociatedForm(submitter) !== this) {
          throw new DOMException('The specified element is not owned by this form element', 'NotFoundError');
        }
      }
      this.dispatchEvent(new SubmitEvent('submit', { bubbles: true, cancelable: true, submitter: submitter || null }));
    }
    reset() {
      this.dispatchEvent(new Event('reset', { bubbles: true, cancelable: true }));
    }
  }
  class HTMLAnchorElement extends HTMLElement {}
  // ---- Canvas 2D Web APIs (backed by Rust `tiny-skia` + `parley`/`swash` via `__keelCanvas`) ----
  function _normalizeRoundRectRadii(radii) {
    const parseOne = (r) => {
      if (typeof r === 'number') {
        if (!Number.isFinite(r) || r < 0) throw new RangeError('roundRect radius must be non-negative');
        return [r, r];
      }
      if (r && typeof r === 'object') {
        const x = Number(r.x ?? 0);
        const y = Number(r.y ?? 0);
        if (!Number.isFinite(x) || !Number.isFinite(y) || x < 0 || y < 0) {
          throw new RangeError('roundRect radius must be non-negative');
        }
        return [x, y];
      }
      return [0, 0];
    };
    if (radii === undefined || radii === null) return [0, 0, 0, 0, 0, 0, 0, 0];
    if (!Array.isArray(radii)) {
      const [rx, ry] = parseOne(radii);
      return [rx, ry, rx, ry, rx, ry, rx, ry];
    }
    const len = radii.length;
    if (len === 0) return [0, 0, 0, 0, 0, 0, 0, 0];
    if (len === 1) {
      const a = parseOne(radii[0]);
      return [a[0], a[1], a[0], a[1], a[0], a[1], a[0], a[1]];
    }
    if (len === 2) {
      const a = parseOne(radii[0]);
      const b = parseOne(radii[1]);
      return [a[0], a[1], b[0], b[1], a[0], a[1], b[0], b[1]];
    }
    if (len === 3) {
      const a = parseOne(radii[0]);
      const b = parseOne(radii[1]);
      const c = parseOne(radii[2]);
      return [a[0], a[1], b[0], b[1], c[0], c[1], b[0], b[1]];
    }
    const a = parseOne(radii[0]);
    const b = parseOne(radii[1]);
    const c = parseOne(radii[2]);
    const d = parseOne(radii[3]);
    return [a[0], a[1], b[0], b[1], c[0], c[1], d[0], d[1]];
  }

  class ImageData {
    constructor(a, b, c, d) {
      if (a instanceof Uint8ClampedArray) {
        const sw = Math.trunc(Number(b));
        if (!Number.isFinite(sw) || sw <= 0) {
          throw new DOMException('ImageData width must be a positive integer', 'IndexSizeError');
        }
        if (a.length === 0 || a.length % 4 !== 0 || (a.length / 4) % sw !== 0) {
          throw new DOMException('Invalid ImageData buffer length', 'IndexSizeError');
        }
        const computedH = (a.length / 4) / sw;
        const sh = c !== undefined && typeof c !== 'object' ? Math.trunc(Number(c)) : computedH;
        if (sh !== computedH) {
          throw new DOMException('ImageData height does not match buffer length', 'IndexSizeError');
        }
        this.data = a;
        this.width = sw;
        this.height = sh;
        const settings = typeof c === 'object' ? c : d;
        this.colorSpace = (settings && settings.colorSpace) || 'srgb';
      } else {
        const sw = Math.trunc(Number(a));
        const sh = Math.trunc(Number(b));
        if (!Number.isFinite(sw) || sw <= 0 || !Number.isFinite(sh) || sh <= 0) {
          throw new DOMException('ImageData dimensions must be positive integers', 'IndexSizeError');
        }
        this.width = sw;
        this.height = sh;
        this.data = new Uint8ClampedArray(sw * sh * 4);
        this.colorSpace = (c && c.colorSpace) || 'srgb';
      }
    }
  }

  class CanvasGradient {
    constructor(id) {
      this._id = id >>> 0;
    }
    addColorStop(offset, color) {
      const code = g.__keelCanvas.addColorStop(this._id, Number(offset), String(color));
      if (code === -1) {
        throw new DOMException('addColorStop offset must be between 0.0 and 1.0', 'IndexSizeError');
      }
      if (code === -2) {
        throw new DOMException(`addColorStop invalid CSS color: ${color}`, 'SyntaxError');
      }
    }
  }

  class CanvasPattern {
    setTransform() {}
  }

  class TextMetrics {
    constructor(raw) {
      this.width = raw[0] || 0;
      this.actualBoundingBoxLeft = raw[1] || 0;
      this.actualBoundingBoxRight = raw[2] || 0;
      this.actualBoundingBoxAscent = raw[3] || 0;
      this.actualBoundingBoxDescent = raw[4] || 0;
      this.fontBoundingBoxAscent = raw[5] || 0;
      this.fontBoundingBoxDescent = raw[6] || 0;
      this.alphabeticBaseline = 0;
      this.hangingBaseline = (raw[5] || 0) * 0.8;
      this.ideographicBaseline = -(raw[6] || 0);
      this.emHeightAscent = raw[5] || 0;
      this.emHeightDescent = raw[6] || 0;
    }
  }

  function _parseSvgPathIntoPath2D(path2d, d) {
    const tokens = String(d).match(/[a-zA-Z]|[-+]?(?:\d+\.?\d*|\.\d+)(?:[eE][-+]?\d+)?/g);
    if (!tokens) return;
    let i = 0;
    let cmd = '';
    let cx = 0;
    let cy = 0;
    let sx = 0;
    let sy = 0;
    const nextNum = () => (i < tokens.length ? parseFloat(tokens[i++]) : 0);
    while (i < tokens.length) {
      if (/^[a-zA-Z]$/.test(tokens[i])) {
        cmd = tokens[i++];
      }
      switch (cmd) {
        case 'M': {
          cx = nextNum(); cy = nextNum(); sx = cx; sy = cy;
          path2d.moveTo(cx, cy);
          cmd = 'L';
          break;
        }
        case 'm': {
          cx += nextNum(); cy += nextNum(); sx = cx; sy = cy;
          path2d.moveTo(cx, cy);
          cmd = 'l';
          break;
        }
        case 'L': cx = nextNum(); cy = nextNum(); path2d.lineTo(cx, cy); break;
        case 'l': cx += nextNum(); cy += nextNum(); path2d.lineTo(cx, cy); break;
        case 'H': cx = nextNum(); path2d.lineTo(cx, cy); break;
        case 'h': cx += nextNum(); path2d.lineTo(cx, cy); break;
        case 'V': cy = nextNum(); path2d.lineTo(cx, cy); break;
        case 'v': cy += nextNum(); path2d.lineTo(cx, cy); break;
        case 'Q': {
          const x1 = nextNum(), y1 = nextNum();
          cx = nextNum(); cy = nextNum();
          path2d.quadraticCurveTo(x1, y1, cx, cy);
          break;
        }
        case 'q': {
          const x1 = cx + nextNum(), y1 = cy + nextNum();
          cx += nextNum(); cy += nextNum();
          path2d.quadraticCurveTo(x1, y1, cx, cy);
          break;
        }
        case 'C': {
          const x1 = nextNum(), y1 = nextNum(), x2 = nextNum(), y2 = nextNum();
          cx = nextNum(); cy = nextNum();
          path2d.bezierCurveTo(x1, y1, x2, y2, cx, cy);
          break;
        }
        case 'c': {
          const x1 = cx + nextNum(), y1 = cy + nextNum(), x2 = cx + nextNum(), y2 = cy + nextNum();
          cx += nextNum(); cy += nextNum();
          path2d.bezierCurveTo(x1, y1, x2, y2, cx, cy);
          break;
        }
        case 'Z':
        case 'z':
          path2d.closePath();
          cx = sx; cy = sy;
          cmd = '';
          break;
        default:
          i++;
          break;
      }
    }
  }

  class Path2D {
    constructor(init) {
      if (init instanceof Path2D) {
        this._id = g.__keelCanvas.createPath2D(init._id);
      } else {
        this._id = g.__keelCanvas.createPath2D(0);
        if (typeof init === 'string' && init.trim()) {
          _parseSvgPathIntoPath2D(this, init);
        }
      }
    }
    closePath() { g.__keelCanvas.path2dOp(this._id, 0); }
    moveTo(x, y) { g.__keelCanvas.path2dOp(this._id, 1, Number(x), Number(y)); }
    lineTo(x, y) { g.__keelCanvas.path2dOp(this._id, 2, Number(x), Number(y)); }
    quadraticCurveTo(cpx, cpy, x, y) {
      g.__keelCanvas.path2dOp(this._id, 3, Number(cpx), Number(cpy), Number(x), Number(y));
    }
    bezierCurveTo(cp1x, cp1y, cp2x, cp2y, x, y) {
      g.__keelCanvas.path2dOp(
        this._id, 4, Number(cp1x), Number(cp1y), Number(cp2x), Number(cp2y), Number(x), Number(y)
      );
    }
    arc(x, y, r, startAngle, endAngle, counterclockwise = false) {
      const rad = Number(r);
      if (rad < 0) throw new DOMException('arc radius must be non-negative', 'IndexSizeError');
      g.__keelCanvas.path2dOp(
        this._id, 5, Number(x), Number(y), rad, Number(startAngle), Number(endAngle), !!counterclockwise
      );
    }
    arcTo(x1, y1, x2, y2, r) {
      const rad = Number(r);
      if (rad < 0) throw new DOMException('arcTo radius must be non-negative', 'IndexSizeError');
      g.__keelCanvas.path2dOp(this._id, 6, Number(x1), Number(y1), Number(x2), Number(y2), rad);
    }
    ellipse(x, y, rx, ry, rotation, startAngle, endAngle, counterclockwise = false) {
      const nrx = Number(rx);
      const nry = Number(ry);
      if (nrx < 0 || nry < 0) throw new DOMException('ellipse radii must be non-negative', 'IndexSizeError');
      g.__keelCanvas.path2dOp(
        this._id, 7, Number(x), Number(y), nrx, nry, Number(rotation),
        Number(startAngle), Number(endAngle), !!counterclockwise
      );
    }
    rect(x, y, w, h) {
      g.__keelCanvas.path2dOp(this._id, 8, Number(x), Number(y), Number(w), Number(h));
    }
    roundRect(x, y, w, h, radii = 0) {
      const r = _normalizeRoundRectRadii(radii);
      g.__keelCanvas.path2dOp(
        this._id, 9, Number(x), Number(y), Number(w), Number(h),
        r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7]
      );
    }
    addPath(path, transform) {
      if (!(path instanceof Path2D)) return;
      const a = transform ? Number(transform.a ?? transform.m11 ?? 1) : 1;
      const b = transform ? Number(transform.b ?? transform.m12 ?? 0) : 0;
      const c = transform ? Number(transform.c ?? transform.m21 ?? 0) : 0;
      const d = transform ? Number(transform.d ?? transform.m22 ?? 1) : 1;
      const e = transform ? Number(transform.e ?? transform.m41 ?? 0) : 0;
      const f = transform ? Number(transform.f ?? transform.m42 ?? 0) : 0;
      g.__keelCanvas.path2dOp(this._id, 10, path._id, a, b, c, d, e, f);
    }
  }

  function _defaultCanvas2dState() {
    return {
      fillStyle: '#000000',
      strokeStyle: '#000000',
      lineWidth: 1,
      lineCap: 'butt',
      lineJoin: 'miter',
      miterLimit: 10,
      lineDashOffset: 0,
      globalAlpha: 1,
      globalCompositeOperation: 'source-over',
      font: '10px sans-serif',
      textAlign: 'start',
      textBaseline: 'alphabetic',
      direction: 'ltr',
      shadowColor: 'rgba(0, 0, 0, 0)',
      shadowBlur: 0,
      shadowOffsetX: 0,
      shadowOffsetY: 0,
      imageSmoothingEnabled: true,
      imageSmoothingQuality: 'low',
    };
  }

  class CanvasRenderingContext2D {
    constructor(canvas) {
      this._canvas = canvas;
      this._id = canvas._id;
      this._state = _defaultCanvas2dState();
      this._stack = [];
    }
    get canvas() { return this._canvas; }
    getContextAttributes() {
      return { alpha: true, colorSpace: 'srgb', desynchronized: false, willReadFrequently: false };
    }
    _onCanvasResize(w, h) {
      this._state = _defaultCanvas2dState();
      this._stack = [];
      g.__keelCanvas.resize(this._id, w, h);
    }

    // ---- State stack ----
    save() {
      this._stack.push({ ...this._state });
      g.__keelCanvas.save(this._id);
    }
    restore() {
      if (this._stack.length > 0) {
        this._state = this._stack.pop();
        g.__keelCanvas.restore(this._id);
      }
    }
    reset() {
      this._state = _defaultCanvas2dState();
      this._stack = [];
      g.__keelCanvas.reset(this._id);
    }

    // ---- Transforms ----
    translate(x, y) { g.__keelCanvas.translate(this._id, Number(x), Number(y)); }
    rotate(angle) { g.__keelCanvas.rotate(this._id, Number(angle)); }
    scale(sx, sy) { g.__keelCanvas.scale(this._id, Number(sx), Number(sy)); }
    transform(a, b, c, d, e, f) {
      g.__keelCanvas.transform(this._id, Number(a), Number(b), Number(c), Number(d), Number(e), Number(f));
    }
    setTransform(a, b, c, d, e, f) {
      if (a && typeof a === 'object') {
        const ma = Number(a.a ?? a.m11 ?? 1);
        const mb = Number(a.b ?? a.m12 ?? 0);
        const mc = Number(a.c ?? a.m21 ?? 0);
        const md = Number(a.d ?? a.m22 ?? 1);
        const me = Number(a.e ?? a.m41 ?? 0);
        const mf = Number(a.f ?? a.m42 ?? 0);
        g.__keelCanvas.setTransform(this._id, ma, mb, mc, md, me, mf);
      } else if (arguments.length === 0) {
        g.__keelCanvas.resetTransform(this._id);
      } else {
        g.__keelCanvas.setTransform(this._id, Number(a), Number(b), Number(c), Number(d), Number(e), Number(f));
      }
    }
    resetTransform() { g.__keelCanvas.resetTransform(this._id); }
    getTransform() {
      const m = g.__keelCanvas.getTransform(this._id);
      return new DOMMatrix(m);
    }

    // ---- Style properties ----
    get fillStyle() { return this._state.fillStyle; }
    set fillStyle(v) {
      if (v instanceof CanvasGradient) {
        if (g.__keelCanvas.setState(this._id, 1, v._id)) this._state.fillStyle = v;
      } else if (typeof v === 'string' || (v !== null && v !== undefined)) {
        const norm = g.__keelCanvas.setState(this._id, 0, String(v));
        if (norm !== null) this._state.fillStyle = norm;
      }
    }
    get strokeStyle() { return this._state.strokeStyle; }
    set strokeStyle(v) {
      if (v instanceof CanvasGradient) {
        if (g.__keelCanvas.setState(this._id, 3, v._id)) this._state.strokeStyle = v;
      } else if (typeof v === 'string' || (v !== null && v !== undefined)) {
        const norm = g.__keelCanvas.setState(this._id, 2, String(v));
        if (norm !== null) this._state.strokeStyle = norm;
      }
    }
    get lineWidth() { return this._state.lineWidth; }
    set lineWidth(v) {
      const n = Number(v);
      if (g.__keelCanvas.setState(this._id, 4, n)) this._state.lineWidth = n;
    }
    get lineCap() { return this._state.lineCap; }
    set lineCap(v) {
      const s = String(v);
      if (g.__keelCanvas.setState(this._id, 5, s)) this._state.lineCap = s;
    }
    get lineJoin() { return this._state.lineJoin; }
    set lineJoin(v) {
      const s = String(v);
      if (g.__keelCanvas.setState(this._id, 6, s)) this._state.lineJoin = s;
    }
    get miterLimit() { return this._state.miterLimit; }
    set miterLimit(v) {
      const n = Number(v);
      if (g.__keelCanvas.setState(this._id, 7, n)) this._state.miterLimit = n;
    }
    get lineDashOffset() { return this._state.lineDashOffset; }
    set lineDashOffset(v) {
      const n = Number(v);
      if (g.__keelCanvas.setState(this._id, 8, n)) this._state.lineDashOffset = n;
    }
    setLineDash(segments) {
      if (!segments || typeof segments[Symbol.iterator] !== 'function') return;
      g.__keelCanvas.setLineDash(this._id, Array.from(segments, Number));
    }
    getLineDash() {
      return g.__keelCanvas.getLineDash(this._id);
    }
    get globalAlpha() { return this._state.globalAlpha; }
    set globalAlpha(v) {
      const n = Number(v);
      if (g.__keelCanvas.setState(this._id, 9, n)) this._state.globalAlpha = n;
    }
    get globalCompositeOperation() { return this._state.globalCompositeOperation; }
    set globalCompositeOperation(v) {
      const s = String(v);
      if (g.__keelCanvas.setState(this._id, 10, s)) this._state.globalCompositeOperation = s;
    }
    get font() { return this._state.font; }
    set font(v) {
      const s = String(v);
      if (g.__keelCanvas.setState(this._id, 11, s)) this._state.font = s;
    }
    get textAlign() { return this._state.textAlign; }
    set textAlign(v) {
      const s = String(v);
      if (g.__keelCanvas.setState(this._id, 12, s)) this._state.textAlign = s;
    }
    get textBaseline() { return this._state.textBaseline; }
    set textBaseline(v) {
      const s = String(v);
      if (g.__keelCanvas.setState(this._id, 13, s)) this._state.textBaseline = s;
    }
    get direction() { return this._state.direction; }
    set direction(v) {
      const s = String(v);
      if (s === 'ltr' || s === 'rtl' || s === 'inherit') this._state.direction = s;
    }
    get shadowColor() { return this._state.shadowColor; }
    set shadowColor(v) {
      const norm = g.__keelCanvas.setState(this._id, 14, String(v));
      if (norm !== null) this._state.shadowColor = norm;
    }
    get shadowBlur() { return this._state.shadowBlur; }
    set shadowBlur(v) {
      const n = Number(v);
      if (g.__keelCanvas.setState(this._id, 15, n)) this._state.shadowBlur = n;
    }
    get shadowOffsetX() { return this._state.shadowOffsetX; }
    set shadowOffsetX(v) {
      const n = Number(v);
      if (g.__keelCanvas.setState(this._id, 16, n)) this._state.shadowOffsetX = n;
    }
    get shadowOffsetY() { return this._state.shadowOffsetY; }
    set shadowOffsetY(v) {
      const n = Number(v);
      if (g.__keelCanvas.setState(this._id, 17, n)) this._state.shadowOffsetY = n;
    }
    get imageSmoothingEnabled() { return this._state.imageSmoothingEnabled; }
    set imageSmoothingEnabled(v) {
      const b = !!v;
      if (g.__keelCanvas.setState(this._id, 18, b)) this._state.imageSmoothingEnabled = b;
    }
    get imageSmoothingQuality() { return this._state.imageSmoothingQuality; }
    set imageSmoothingQuality(v) {
      const s = String(v);
      if (s === 'low' || s === 'medium' || s === 'high') this._state.imageSmoothingQuality = s;
    }

    // ---- Gradients & Patterns ----
    createLinearGradient(x0, y0, x1, y1) {
      const vals = [Number(x0), Number(y0), Number(x1), Number(y1)];
      if (!vals.every(Number.isFinite)) {
        throw new TypeError('createLinearGradient coordinates must be finite numbers');
      }
      return new CanvasGradient(g.__keelCanvas.createLinearGradient(vals[0], vals[1], vals[2], vals[3]));
    }
    createRadialGradient(x0, y0, r0, x1, y1, r1) {
      const vals = [Number(x0), Number(y0), Number(r0), Number(x1), Number(y1), Number(r1)];
      if (!vals.every(Number.isFinite)) {
        throw new TypeError('createRadialGradient arguments must be finite numbers');
      }
      if (vals[2] < 0 || vals[5] < 0) {
        throw new DOMException('createRadialGradient radii must be non-negative', 'IndexSizeError');
      }
      return new CanvasGradient(
        g.__keelCanvas.createRadialGradient(vals[0], vals[1], vals[2], vals[3], vals[4], vals[5])
      );
    }
    createPattern() {
      return new CanvasPattern();
    }

    // ---- Rectangles ----
    clearRect(x, y, w, h) { g.__keelCanvas.clearRect(this._id, Number(x), Number(y), Number(w), Number(h)); }
    fillRect(x, y, w, h) { g.__keelCanvas.fillRect(this._id, Number(x), Number(y), Number(w), Number(h)); }
    strokeRect(x, y, w, h) { g.__keelCanvas.strokeRect(this._id, Number(x), Number(y), Number(w), Number(h)); }

    // ---- Paths ----
    beginPath() { g.__keelCanvas.beginPath(this._id); }
    closePath() { g.__keelCanvas.closePath(this._id); }
    moveTo(x, y) { g.__keelCanvas.moveTo(this._id, Number(x), Number(y)); }
    lineTo(x, y) { g.__keelCanvas.lineTo(this._id, Number(x), Number(y)); }
    quadraticCurveTo(cpx, cpy, x, y) {
      g.__keelCanvas.quadraticCurveTo(this._id, Number(cpx), Number(cpy), Number(x), Number(y));
    }
    bezierCurveTo(cp1x, cp1y, cp2x, cp2y, x, y) {
      g.__keelCanvas.bezierCurveTo(
        this._id, Number(cp1x), Number(cp1y), Number(cp2x), Number(cp2y), Number(x), Number(y)
      );
    }
    arc(x, y, r, startAngle, endAngle, counterclockwise = false) {
      const rad = Number(r);
      if (rad < 0) throw new DOMException('arc radius must be non-negative', 'IndexSizeError');
      g.__keelCanvas.arc(
        this._id, Number(x), Number(y), rad, Number(startAngle), Number(endAngle), !!counterclockwise
      );
    }
    arcTo(x1, y1, x2, y2, r) {
      const rad = Number(r);
      if (rad < 0) throw new DOMException('arcTo radius must be non-negative', 'IndexSizeError');
      g.__keelCanvas.arcTo(this._id, Number(x1), Number(y1), Number(x2), Number(y2), rad);
    }
    ellipse(x, y, rx, ry, rotation, startAngle, endAngle, counterclockwise = false) {
      const nrx = Number(rx);
      const nry = Number(ry);
      if (nrx < 0 || nry < 0) throw new DOMException('ellipse radii must be non-negative', 'IndexSizeError');
      g.__keelCanvas.ellipse(
        this._id, Number(x), Number(y), nrx, nry, Number(rotation),
        Number(startAngle), Number(endAngle), !!counterclockwise
      );
    }
    rect(x, y, w, h) { g.__keelCanvas.rect(this._id, Number(x), Number(y), Number(w), Number(h)); }
    roundRect(x, y, w, h, radii = 0) {
      const r = _normalizeRoundRectRadii(radii);
      g.__keelCanvas.roundRect(
        this._id, Number(x), Number(y), Number(w), Number(h),
        r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7]
      );
    }
    fill(pathOrRule, maybeRule) {
      let pathId = 0;
      let rule = 'nonzero';
      if (pathOrRule instanceof Path2D) {
        pathId = pathOrRule._id;
        if (maybeRule !== undefined) rule = String(maybeRule);
      } else if (pathOrRule !== undefined) {
        rule = String(pathOrRule);
      }
      g.__keelCanvas.fill(this._id, rule === 'evenodd', pathId);
    }
    stroke(path) {
      const pathId = path instanceof Path2D ? path._id : 0;
      g.__keelCanvas.stroke(this._id, pathId);
    }
    clip(pathOrRule, maybeRule) {
      let pathId = 0;
      let rule = 'nonzero';
      if (pathOrRule instanceof Path2D) {
        pathId = pathOrRule._id;
        if (maybeRule !== undefined) rule = String(maybeRule);
      } else if (pathOrRule !== undefined) {
        rule = String(pathOrRule);
      }
      g.__keelCanvas.clip(this._id, rule === 'evenodd', pathId);
    }
    isPointInPath(a, b, c, d) {
      if (a instanceof Path2D) {
        const rule = d !== undefined ? String(d) : 'nonzero';
        return g.__keelCanvas.isPointInPath(this._id, Number(b), Number(c), rule === 'evenodd', a._id);
      }
      const rule = c !== undefined ? String(c) : 'nonzero';
      return g.__keelCanvas.isPointInPath(this._id, Number(a), Number(b), rule === 'evenodd', 0);
    }

    // ---- Text ----
    measureText(text) {
      const raw = g.__keelCanvas.measureText(this._id, String(text));
      return new TextMetrics(raw);
    }
    fillText(text, x, y, maxWidth) {
      if (maxWidth === undefined) {
        g.__keelCanvas.fillText(this._id, String(text), Number(x), Number(y));
      } else {
        g.__keelCanvas.fillText(this._id, String(text), Number(x), Number(y), Number(maxWidth));
      }
    }
    strokeText(text, x, y, maxWidth) {
      if (maxWidth === undefined) {
        g.__keelCanvas.strokeText(this._id, String(text), Number(x), Number(y));
      } else {
        g.__keelCanvas.strokeText(this._id, String(text), Number(x), Number(y), Number(maxWidth));
      }
    }

    // ---- Pixel manipulation ----
    createImageData(swOrData, sh) {
      if (swOrData instanceof ImageData) {
        return new ImageData(swOrData.width, swOrData.height);
      }
      return new ImageData(Math.abs(Math.trunc(Number(swOrData))), Math.abs(Math.trunc(Number(sh))));
    }
    getImageData(sx, sy, sw, sh) {
      let x = Math.trunc(Number(sx));
      let y = Math.trunc(Number(sy));
      let w = Math.trunc(Number(sw));
      let h = Math.trunc(Number(sh));
      if (w === 0 || h === 0) {
        throw new DOMException('getImageData width and height must be non-zero', 'IndexSizeError');
      }
      if (w < 0) { x += w; w = -w; }
      if (h < 0) { y += h; h = -h; }
      const imgData = new ImageData(w, h);
      g.__keelCanvas.getImageData(this._id, x, y, w, h, imgData.data);
      return imgData;
    }
    putImageData(imageData, dx, dy, dirtyX, dirtyY, dirtyWidth, dirtyHeight) {
      if (!(imageData instanceof ImageData)) {
        throw new TypeError('putImageData expects an ImageData instance');
      }
      const x = Math.trunc(Number(dx));
      const y = Math.trunc(Number(dy));
      const rx = dirtyX !== undefined ? Math.trunc(Number(dirtyX)) : 0;
      const ry = dirtyY !== undefined ? Math.trunc(Number(dirtyY)) : 0;
      const rw = dirtyWidth !== undefined ? Math.trunc(Number(dirtyWidth)) : imageData.width;
      const rh = dirtyHeight !== undefined ? Math.trunc(Number(dirtyHeight)) : imageData.height;
      g.__keelCanvas.putImageData(
        this._id, imageData.data, imageData.width, imageData.height, x, y, rx, ry, rw, rh
      );
    }

    // ---- drawImage (3 / 5 / 9-arg overloads for HTMLCanvasElement & HTMLImageElement) ----
    drawImage(source, ...args) {
      if (!source) return;
      let isCanvas = false;
      let srcW = 0;
      let srcH = 0;
      if (source instanceof HTMLCanvasElement) {
        isCanvas = true;
        srcW = source.width;
        srcH = source.height;
      } else if (source instanceof HTMLImageElement) {
        srcW = source.naturalWidth;
        srcH = source.naturalHeight;
      } else {
        return;
      }
      if (srcW <= 0 || srcH <= 0) return;

      let sx = 0, sy = 0, sw = srcW, sh = srcH;
      let dx = 0, dy = 0, dw = srcW, dh = srcH;
      if (args.length === 2) {
        dx = Number(args[0]);
        dy = Number(args[1]);
      } else if (args.length === 4) {
        dx = Number(args[0]);
        dy = Number(args[1]);
        dw = Number(args[2]);
        dh = Number(args[3]);
      } else if (args.length >= 8) {
        sx = Number(args[0]);
        sy = Number(args[1]);
        sw = Number(args[2]);
        sh = Number(args[3]);
        dx = Number(args[4]);
        dy = Number(args[5]);
        dw = Number(args[6]);
        dh = Number(args[7]);
      } else {
        throw new TypeError('drawImage requires 3, 5, or 9 arguments');
      }

      if (isCanvas) {
        g.__keelCanvas.drawImageCanvas(this._id, source._id, sx, sy, sw, sh, dx, dy, dw, dh);
      } else {
        g.__keelCanvas.drawImageSrc(this._id, source.src, sx, sy, sw, sh, dx, dy, dw, dh);
      }
    }
  }

  class HTMLImageElement extends HTMLElement {
    constructor(id, tag) {
      super(id, tag);
      this._naturalWidth = 0;
      this._naturalHeight = 0;
      this._complete = true;
      this._probedSrc = '';
      this._loadGen = 0;
      this._loadSucceeded = false;
    }
    _probeSrc(src, dispatchEvents) {
      const s = String(src ?? '');
      this._probedSrc = s;
      this._loadGen++;
      const gen = this._loadGen;
      if (!s.trim()) {
        this._naturalWidth = 0;
        this._naturalHeight = 0;
        this._complete = true;
        this._loadSucceeded = false;
        return;
      }
      const dims = g.__keelCanvas && this._id >= 0 ? g.__keelCanvas.probeImage(this._id, s) : null;
      if (dims && dims[0] > 0 && dims[1] > 0) {
        this._naturalWidth = dims[0];
        this._naturalHeight = dims[1];
        this._complete = true;
        this._loadSucceeded = true;
        if (dispatchEvents) {
          g.queueMicrotask(() => {
            if (this._loadGen === gen) {
              this.dispatchEvent(new Event('load'));
            }
          });
        }
      } else {
        this._naturalWidth = 0;
        this._naturalHeight = 0;
        this._complete = true;
        this._loadSucceeded = false;
        if (dispatchEvents) {
          g.queueMicrotask(() => {
            if (this._loadGen === gen) {
              this.dispatchEvent(new Event('error'));
            }
          });
        }
      }
    }
    _ensureProbed() {
      const attrSrc = this.getAttribute('src') || '';
      if (attrSrc !== this._probedSrc) {
        this._probeSrc(attrSrc, false);
      }
    }
    setAttribute(name, value) {
      super.setAttribute(name, value);
      if (String(name).toLowerCase() === 'src') {
        this._probeSrc(String(value ?? ''), true);
      }
    }
    removeAttribute(name) {
      super.removeAttribute(name);
      if (String(name).toLowerCase() === 'src') {
        this._naturalWidth = 0;
        this._naturalHeight = 0;
        this._complete = true;
        this._probedSrc = '';
        this._loadSucceeded = false;
        this._loadGen++;
      }
    }
    get src() { return this.getAttribute('src') || ''; }
    set src(v) { this.setAttribute('src', String(v ?? '')); }
    get currentSrc() {
      this._ensureProbed();
      return this._loadSucceeded ? this.src : '';
    }
    get alt() { return this.getAttribute('alt') || ''; }
    set alt(v) { this.setAttribute('alt', String(v ?? '')); }
    get crossOrigin() { return this.getAttribute('crossorigin'); }
    set crossOrigin(v) {
      if (v === null || v === undefined) this.removeAttribute('crossorigin');
      else this.setAttribute('crossorigin', String(v));
    }
    get decoding() { return this.getAttribute('decoding') || 'auto'; }
    set decoding(v) { this.setAttribute('decoding', String(v)); }
    get loading() { return this.getAttribute('loading') || 'eager'; }
    set loading(v) { this.setAttribute('loading', String(v)); }
    get width() {
      const a = this.getAttribute('width');
      if (a !== null) {
        const n = parseInt(a, 10);
        if (Number.isFinite(n) && n >= 0) return n;
      }
      const rw = this._id >= 0 ? Math.round(g.__keel.getRectW(this._id)) : 0;
      return rw > 0 ? rw : this.naturalWidth;
    }
    set width(v) {
      const n = Math.max(0, Math.trunc(Number(v) || 0));
      this.setAttribute('width', String(n));
    }
    get height() {
      const a = this.getAttribute('height');
      if (a !== null) {
        const n = parseInt(a, 10);
        if (Number.isFinite(n) && n >= 0) return n;
      }
      const rh = this._id >= 0 ? Math.round(g.__keel.getRectH(this._id)) : 0;
      return rh > 0 ? rh : this.naturalHeight;
    }
    set height(v) {
      const n = Math.max(0, Math.trunc(Number(v) || 0));
      this.setAttribute('height', String(n));
    }
    get naturalWidth() {
      this._ensureProbed();
      return this._naturalWidth;
    }
    get naturalHeight() {
      this._ensureProbed();
      return this._naturalHeight;
    }
    get complete() {
      this._ensureProbed();
      return this._complete;
    }
    decode() {
      this._ensureProbed();
      if (this._loadSucceeded || !this.src.trim()) {
        return Promise.resolve();
      }
      return Promise.reject(new DOMException('The source image cannot be decoded.', 'EncodingError'));
    }
  }
  function Image(width, height) {
    const img = doc ? doc.createElement('img') : new HTMLImageElement(g.__keel.createElement('img'), 'img');
    if (width !== undefined) img.width = width;
    if (height !== undefined) img.height = height;
    return img;
  }
  class HTMLCanvasElement extends HTMLElement {
    constructor(id, tag) {
      super(id, tag);
      this._ctx2d = null;
    }
    setAttribute(name, value) {
      super.setAttribute(name, value);
      const k = String(name).toLowerCase();
      if ((k === 'width' || k === 'height') && this._ctx2d) {
        this._ctx2d._onCanvasResize(this.width, this.height);
      }
    }
    get width() {
      const a = this.getAttribute('width');
      if (a !== null) {
        const n = parseInt(a, 10);
        if (Number.isFinite(n) && n >= 0) return n;
      }
      return 300;
    }
    set width(v) {
      const n = Math.max(0, Math.trunc(Number(v) || 0));
      this.setAttribute('width', String(n));
    }
    get height() {
      const a = this.getAttribute('height');
      if (a !== null) {
        const n = parseInt(a, 10);
        if (Number.isFinite(n) && n >= 0) return n;
      }
      return 150;
    }
    set height(v) {
      const n = Math.max(0, Math.trunc(Number(v) || 0));
      this.setAttribute('height', String(n));
    }
    getContext(contextType, options) {
      const t = String(contextType || '').toLowerCase();
      if (t === '2d') {
        if (!this._ctx2d) {
          g.__keelCanvas.ensureSurface(this._id, this.width, this.height);
          this._ctx2d = new CanvasRenderingContext2D(this);
        }
        return this._ctx2d;
      }
      if (t === 'webgpu') {
        return typeof g.__keelGetWebGpuContext === 'function'
          ? g.__keelGetWebGpuContext(this, options)
          : null;
      }
      return null;
    }
    toDataURL(type = 'image/png', quality) {
      const w = this.width;
      const h = this.height;
      if (w <= 0 || h <= 0) return 'data:,';
      g.__keelCanvas.ensureSurface(this._id, w, h);
      return g.__keelCanvas.toDataURL(this._id, String(type || 'image/png'), quality);
    }
  }
  // ---- CSSOM: CSSRule, CSSRuleList, CSSStyleSheet & HTMLStyleElement.sheet ----
  function _classifyCssRuleType(text) {
    const t = text.trimStart();
    if (!t.startsWith('@')) return 1; // STYLE_RULE
    const lower = t.toLowerCase();
    if (lower.startsWith('@charset')) return 2;
    if (lower.startsWith('@import')) return 3;
    if (lower.startsWith('@media')) return 4;
    if (lower.startsWith('@font-face')) return 5;
    if (lower.startsWith('@page')) return 6;
    if (lower.startsWith('@keyframes') || lower.startsWith('@-webkit-keyframes')) return 7;
    if (lower.startsWith('@supports')) return 12;
    return 0;
  }

  class CSSRule {
    constructor(cssText, parentStyleSheet = null) {
      const trimmed = String(cssText ?? '').trim();
      this.cssText = trimmed;
      this.type = _classifyCssRuleType(trimmed);
      this.parentStyleSheet = parentStyleSheet;
      this.parentRule = null;
      if (this.type === 1) {
        const brace = trimmed.indexOf('{');
        this.selectorText = brace >= 0 ? trimmed.slice(0, brace).trim() : '';
      }
    }
  }
  CSSRule.STYLE_RULE = 1;
  CSSRule.CHARSET_RULE = 2;
  CSSRule.IMPORT_RULE = 3;
  CSSRule.MEDIA_RULE = 4;
  CSSRule.FONT_FACE_RULE = 5;
  CSSRule.PAGE_RULE = 6;
  CSSRule.KEYFRAMES_RULE = 7;
  CSSRule.KEYFRAME_RULE = 8;
  CSSRule.NAMESPACE_RULE = 10;
  CSSRule.SUPPORTS_RULE = 12;

  class CSSRuleList extends Array {
    item(index) {
      const idx = Number(index) >>> 0;
      return idx < this.length ? this[idx] : null;
    }
  }

  function _parseCssRules(cssText, sheet) {
    const out = new CSSRuleList();
    const s = String(cssText ?? '');
    const len = s.length;
    let i = 0;
    let start = 0;
    let depth = 0;
    let inQuote = '';
    while (i < len) {
      const ch = s[i];
      if (inQuote) {
        if (ch === '\\') { i += 2; continue; }
        if (ch === inQuote) inQuote = '';
        i++;
        continue;
      }
      if (ch === '/' && s[i + 1] === '*') {
        const end = s.indexOf('*/', i + 2);
        i = end >= 0 ? end + 2 : len;
        continue;
      }
      if (ch === '"' || ch === "'") {
        inQuote = ch;
        i++;
        continue;
      }
      if (ch === '{') {
        depth++;
        i++;
        continue;
      }
      if (ch === '}') {
        if (depth > 0) depth--;
        i++;
        if (depth === 0) {
          const piece = s.slice(start, i).trim();
          if (piece) out.push(new CSSRule(piece, sheet));
          start = i;
        }
        continue;
      }
      if (ch === ';' && depth === 0) {
        i++;
        const piece = s.slice(start, i).trim();
        if (piece) out.push(new CSSRule(piece, sheet));
        start = i;
        continue;
      }
      i++;
    }
    const tail = s.slice(start).trim();
    if (tail && !/^\/\*[\s\S]*\*\/$/.test(tail)) {
      out.push(new CSSRule(tail, sheet));
    }
    return out;
  }

  class CSSStyleSheet {
    constructor(ownerNode = null) {
      this.ownerNode = ownerNode;
      this.type = 'text/css';
      this.href = null;
      this.title = null;
      this.disabled = false;
      this.media = { mediaText: '', length: 0, item: () => null };
      this.parentStyleSheet = null;
      this._rules = new CSSRuleList();
      this._lastSyncedCss = null;
      this._syncFromOwnerNode();
    }
    _syncFromOwnerNode() {
      if (!this.ownerNode) return;
      const cur = this.ownerNode.textContent;
      if (cur !== this._lastSyncedCss) {
        this._rules = _parseCssRules(cur, this);
        this._lastSyncedCss = cur;
      }
    }
    _writeFullCssToOwner() {
      if (!this.ownerNode) return;
      const css = this._rules.map((r) => r.cssText).join('\n');
      this.ownerNode.textContent = css;
      this._lastSyncedCss = this.ownerNode.textContent;
    }
    get cssRules() {
      this._syncFromOwnerNode();
      return this._rules;
    }
    get rules() {
      return this.cssRules;
    }
    insertRule(rule, index = 0) {
      this._syncFromOwnerNode();
      const idx = index === undefined ? 0 : Math.trunc(Number(index));
      if (!Number.isFinite(idx) || idx < 0 || idx > this._rules.length) {
        throw new DOMException(
          `Failed to execute 'insertRule' on 'CSSStyleSheet': The index provided (${index}) is larger than the maximum index (${this._rules.length}).`,
          'IndexSizeError',
        );
      }
      const text = String(rule ?? '').trim();
      const cssRule = new CSSRule(text, this);
      const isAppend = idx === this._rules.length;
      const wasEmpty = this._rules.length === 0;
      this._rules.splice(idx, 0, cssRule);
      if (this.ownerNode) {
        if (isAppend && !wasEmpty) {
          // O(1) append: push only the new rule to Stylo's pending_stylesheets while keeping textContent synced.
          const d = this.ownerNode.ownerDocument || doc;
          const tn = d ? d.createTextNode('\n' + text) : new Text(-1, '\n' + text);
          this.ownerNode.appendChild(tn);
          this._lastSyncedCss = this.ownerNode.textContent;
        } else {
          this._writeFullCssToOwner();
        }
      }
      return idx;
    }
    deleteRule(index) {
      this._syncFromOwnerNode();
      const idx = Math.trunc(Number(index));
      if (!Number.isFinite(idx) || idx < 0 || idx >= this._rules.length) {
        throw new DOMException(
          `Failed to execute 'deleteRule' on 'CSSStyleSheet': The index provided (${index}) is larger than the maximum index (${Math.max(0, this._rules.length - 1)}).`,
          'IndexSizeError',
        );
      }
      this._rules.splice(idx, 1);
      this._writeFullCssToOwner();
    }
    addRule(selector, style = '', index) {
      const idx = index === undefined ? this.cssRules.length : index;
      this.insertRule(`${selector} { ${style} }`, idx);
      return -1;
    }
    removeRule(index = 0) {
      this.deleteRule(index);
    }
    replaceSync(text) {
      const css = String(text ?? '');
      this._rules = _parseCssRules(css, this);
      if (this.ownerNode) {
        this.ownerNode.textContent = css;
        this._lastSyncedCss = this.ownerNode.textContent;
      } else {
        this._lastSyncedCss = css;
      }
    }
    replace(text) {
      this.replaceSync(text);
      return Promise.resolve(this);
    }
  }

  class HTMLStyleElement extends HTMLElement {
    constructor(id, tag) {
      super(id, tag);
      this._sheet = null;
    }
    get sheet() {
      if (!this._sheet) this._sheet = new CSSStyleSheet(this);
      return this._sheet;
    }
    get media() { return this.getAttribute('media') || ''; }
    set media(v) { this.setAttribute('media', String(v ?? '')); }
    get disabled() { return this._sheet ? this._sheet.disabled : false; }
    set disabled(v) { this.sheet.disabled = Boolean(v); }
  }

  class HTMLMediaElement extends HTMLElement {
    constructor(id, tag) {
      super(id, tag);
      this.readyState = 0;
      this.networkState = 0;
      this.paused = true;
      this.ended = false;
      this.muted = false;
      this.defaultMuted = false;
      this.volume = 1;
      this.currentTime = 0;
      this.duration = NaN;
      this.playbackRate = 1;
      this.defaultPlaybackRate = 1;
      const emptyRanges = { length: 0, start: () => 0, end: () => 0 };
      this.buffered = emptyRanges;
      this.played = emptyRanges;
      this.seekable = emptyRanges;
    }
    canPlayType(_type) {
      return '';
    }
    load() {}
    pause() { this.paused = true; }
    play() {
      return Promise.reject(new DOMException('Media playback is not supported.', 'NotSupportedError'));
    }
    get src() { return this.getAttribute('src') || ''; }
    set src(v) { this.setAttribute('src', String(v ?? '')); }
    get currentSrc() { return ''; }
    get autoplay() { return this.hasAttribute('autoplay'); }
    set autoplay(v) { if (v) this.setAttribute('autoplay', ''); else this.removeAttribute('autoplay'); }
    get loop() { return this.hasAttribute('loop'); }
    set loop(v) { if (v) this.setAttribute('loop', ''); else this.removeAttribute('loop'); }
    get controls() { return this.hasAttribute('controls'); }
    set controls(v) { if (v) this.setAttribute('controls', ''); else this.removeAttribute('controls'); }
    get preload() { return this.getAttribute('preload') || 'metadata'; }
    set preload(v) { this.setAttribute('preload', String(v ?? '')); }
    get crossOrigin() { return this.getAttribute('crossorigin'); }
    set crossOrigin(v) {
      if (v === null || v === undefined) this.removeAttribute('crossorigin');
      else this.setAttribute('crossorigin', String(v));
    }
  }
  HTMLMediaElement.NETWORK_EMPTY = 0;
  HTMLMediaElement.NETWORK_IDLE = 1;
  HTMLMediaElement.NETWORK_LOADING = 2;
  HTMLMediaElement.NETWORK_NO_SOURCE = 3;
  HTMLMediaElement.HAVE_NOTHING = 0;
  HTMLMediaElement.HAVE_METADATA = 1;
  HTMLMediaElement.HAVE_CURRENT_DATA = 2;
  HTMLMediaElement.HAVE_FUTURE_DATA = 3;
  HTMLMediaElement.HAVE_ENOUGH_DATA = 4;

  class HTMLVideoElement extends HTMLMediaElement {
    constructor(id, tag) {
      super(id, tag);
      this.videoWidth = 0;
      this.videoHeight = 0;
    }
    get width() {
      const a = this.getAttribute('width');
      const n = a !== null ? parseInt(a, 10) : 0;
      return Number.isFinite(n) && n >= 0 ? n : 0;
    }
    set width(v) { this.setAttribute('width', String(Math.max(0, Math.trunc(Number(v) || 0)))); }
    get height() {
      const a = this.getAttribute('height');
      const n = a !== null ? parseInt(a, 10) : 0;
      return Number.isFinite(n) && n >= 0 ? n : 0;
    }
    set height(v) { this.setAttribute('height', String(Math.max(0, Math.trunc(Number(v) || 0)))); }
    get poster() { return this.getAttribute('poster') || ''; }
    set poster(v) { this.setAttribute('poster', String(v ?? '')); }
  }

  class HTMLAudioElement extends HTMLMediaElement {}
  function Audio(src) {
    const el = doc ? doc.createElement('audio') : new HTMLAudioElement(g.__keel.createElement('audio'), 'audio');
    if (src !== undefined) el.src = String(src);
    return el;
  }
  class HTMLIFrameElement extends HTMLElement {}
  class HTMLDialogElement extends HTMLElement {
    constructor(id, tag) {
      super(id, tag);
      this._returnValue = '';
      this._isModal = false;
    }
    get open() { return this.hasAttribute('open'); }
    set open(v) {
      if (v) {
        this.setAttribute('open', '');
      } else {
        this._isModal = false;
        this.removeAttribute('open');
      }
    }
    get returnValue() { return this._returnValue; }
    set returnValue(v) { this._returnValue = String(v ?? ''); }
    show() {
      if (this.hasAttribute('open')) return;
      this._isModal = false;
      this.setAttribute('open', '');
    }
    showModal() {
      if (this.hasAttribute('open')) {
        if (!this._isModal) {
          throw new DOMException('The element already has an open attribute, and therefore cannot be opened modally.', 'InvalidStateError');
        }
        return;
      }
      this._isModal = true;
      this.setAttribute('open', '');
    }
    close(returnValue) {
      if (!this.hasAttribute('open')) return;
      if (returnValue !== undefined) {
        this._returnValue = String(returnValue);
      }
      this._isModal = false;
      this.removeAttribute('open');
      this.dispatchEvent(new Event('close', { bubbles: false, cancelable: false }));
    }
  }
  class HTMLTemplateElement extends HTMLElement {
    constructor(id, tag) {
      super(id, tag);
      this._content = null;
    }
    get content() {
      if (!this._content) {
        this._content = new DocumentFragment();
        this._content.ownerDocument = this.ownerDocument || doc;
      }
      return this._content;
    }
    get innerHTML() {
      const frag = this.content;
      let out = '';
      for (const c of frag._childNodes) {
        if (c._id >= 0) out += g.__keelWeb.getOuterHtml(c._id);
        else if (c.nodeType === 3) out += c.data;
      }
      return out;
    }
    set innerHTML(v) {
      const html = v === null || v === undefined ? '' : String(v);
      const frag = this.content;
      while (frag._childNodes.length > 0) {
        frag.removeChild(frag._childNodes[0]);
      }
      if (html) {
        const ids = g.__keelWeb.parseHtmlFragment(html, false);
        for (let i = 0; i < ids.length; i++) {
          const n = wrapNode(ids[i]);
          if (n) frag.appendChild(n);
        }
      }
    }
  }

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
      case 'video': return new HTMLVideoElement(id, lower);
      case 'audio': return new HTMLAudioElement(id, lower);
      case 'iframe': return new HTMLIFrameElement(id, lower);
      case 'dialog': return new HTMLDialogElement(id, lower);
      case 'template': return new HTMLTemplateElement(id, lower);
      case 'svg': return new SVGSVGElement(id, lower);
      default: return new HTMLElement(id, lower);
    }
  }

  // ---- Range & DOMParser ----
  class Range {
    constructor(ownerDoc) {
      const d = ownerDoc || doc;
      this.startContainer = d;
      this.startOffset = 0;
      this.endContainer = d;
      this.endOffset = 0;
    }
    get collapsed() {
      return this.startContainer === this.endContainer && this.startOffset === this.endOffset;
    }
    get commonAncestorContainer() {
      if (this.startContainer === this.endContainer) return this.startContainer;
      const ancestors = new Set();
      let cur = this.startContainer;
      while (cur) {
        ancestors.add(cur);
        cur = cur.parentNode;
      }
      cur = this.endContainer;
      while (cur) {
        if (ancestors.has(cur)) return cur;
        cur = cur.parentNode;
      }
      return doc;
    }
    setStart(node, offset) {
      this.startContainer = node;
      this.startOffset = Math.max(0, Number(offset) || 0);
    }
    setEnd(node, offset) {
      this.endContainer = node;
      this.endOffset = Math.max(0, Number(offset) || 0);
    }
    setStartBefore(node) {
      const p = node.parentNode;
      if (!p) return;
      const idx = Array.from(p.childNodes).indexOf(node);
      this.setStart(p, Math.max(0, idx));
    }
    setStartAfter(node) {
      const p = node.parentNode;
      if (!p) return;
      const idx = Array.from(p.childNodes).indexOf(node);
      this.setStart(p, Math.max(0, idx + 1));
    }
    setEndBefore(node) {
      const p = node.parentNode;
      if (!p) return;
      const idx = Array.from(p.childNodes).indexOf(node);
      this.setEnd(p, Math.max(0, idx));
    }
    setEndAfter(node) {
      const p = node.parentNode;
      if (!p) return;
      const idx = Array.from(p.childNodes).indexOf(node);
      this.setEnd(p, Math.max(0, idx + 1));
    }
    selectNode(node) {
      this.setStartBefore(node);
      this.setEndAfter(node);
    }
    selectNodeContents(node) {
      this.startContainer = node;
      this.startOffset = 0;
      this.endContainer = node;
      if (node.nodeType === 3 || node.nodeType === 8) {
        this.endOffset = node.data.length;
      } else {
        this.endOffset = node.childNodes.length;
      }
    }
    collapse(toStart = false) {
      if (toStart) {
        this.endContainer = this.startContainer;
        this.endOffset = this.startOffset;
      } else {
        this.startContainer = this.endContainer;
        this.startOffset = this.endOffset;
      }
    }
    cloneRange() {
      const r = new Range(doc);
      r.startContainer = this.startContainer;
      r.startOffset = this.startOffset;
      r.endContainer = this.endContainer;
      r.endOffset = this.endOffset;
      return r;
    }
    createContextualFragment(html) {
      const frag = doc ? doc.createDocumentFragment() : new DocumentFragment();
      const s = String(html ?? '');
      if (!s) return frag;
      const ctx = this.startContainer && this.startContainer.nodeType === 1
        ? this.startContainer
        : (this.startContainer && this.startContainer.parentElement ? this.startContainer.parentElement : null);
      const isSvg = Boolean(ctx && ctx.namespaceURI === 'http://www.w3.org/2000/svg' && ctx.localName !== 'foreignobject');
      const ids = g.__keelWeb.parseHtmlFragment(s, isSvg);
      for (let i = 0; i < ids.length; i++) {
        const n = wrapNode(ids[i]);
        if (n) frag.appendChild(n);
      }
      return frag;
    }
    insertNode(node) {
      if (!node || !this.startContainer) return;
      if (this.startContainer.nodeType === 3) {
        const p = this.startContainer.parentNode;
        if (p) p.insertBefore(node, this.startContainer.nextSibling);
      } else {
        const children = this.startContainer.childNodes;
        const ref = children[this.startOffset] || null;
        this.startContainer.insertBefore(node, ref);
      }
    }
    deleteContents() {
      if (this.collapsed) return;
      if (this.startContainer === this.endContainer) {
        if (this.startContainer.nodeType === 3) {
          const text = this.startContainer.data;
          this.startContainer.data = text.slice(0, this.startOffset) + text.slice(this.endOffset);
          this.endOffset = this.startOffset;
        } else {
          const children = Array.from(this.startContainer.childNodes);
          for (let i = this.startOffset; i < this.endOffset && i < children.length; i++) {
            this.startContainer.removeChild(children[i]);
          }
          this.endOffset = this.startOffset;
        }
      }
    }
    cloneContents() {
      const frag = doc ? doc.createDocumentFragment() : new DocumentFragment();
      if (this.collapsed) return frag;
      if (this.startContainer === this.endContainer) {
        if (this.startContainer.nodeType === 3) {
          frag.appendChild(doc.createTextNode(this.startContainer.data.slice(this.startOffset, this.endOffset)));
        } else {
          const children = this.startContainer.childNodes;
          for (let i = this.startOffset; i < this.endOffset && i < children.length; i++) {
            frag.appendChild(children[i].cloneNode(true));
          }
        }
      }
      return frag;
    }
    extractContents() {
      const frag = this.cloneContents();
      this.deleteContents();
      return frag;
    }
    getBoundingClientRect() {
      const c = this.startContainer;
      if (c && c.nodeType === 1 && typeof c.getBoundingClientRect === 'function') {
        return c.getBoundingClientRect();
      }
      if (c && c.parentElement && typeof c.parentElement.getBoundingClientRect === 'function') {
        return c.parentElement.getBoundingClientRect();
      }
      return new DOMRect(0, 0, 0, 0);
    }
    getClientRects() {
      const r = this.getBoundingClientRect();
      return r.width > 0 || r.height > 0 ? [r] : [];
    }
    toString() {
      if (this.collapsed) return '';
      if (this.startContainer === this.endContainer) {
        if (this.startContainer.nodeType === 3) {
          return this.startContainer.data.slice(this.startOffset, this.endOffset);
        }
        const children = this.startContainer.childNodes;
        let out = '';
        for (let i = this.startOffset; i < this.endOffset && i < children.length; i++) {
          out += children[i].textContent;
        }
        return out;
      }
      return this.commonAncestorContainer ? this.commonAncestorContainer.textContent : '';
    }
  }

  class DocumentType extends Node {
    constructor(name = 'html', publicId = '', systemId = '') {
      super(-1, 10, String(name));
      this.name = String(name);
      this.publicId = String(publicId ?? '');
      this.systemId = String(systemId ?? '');
    }
  }

  class DOMImplementation {
    constructor(ownerDoc = null) {
      this._ownerDoc = ownerDoc;
    }
    hasFeature() {
      return true;
    }
    createDocumentType(qualifiedName, publicId = '', systemId = '') {
      const dt = new DocumentType(qualifiedName, publicId, systemId);
      dt.ownerDocument = this._ownerDoc || doc;
      return dt;
    }
    createHTMLDocument(title) {
      const d = Document._createDetached(null, null, null, 'text/html', false);
      const htmlEl = d.createElement('html');
      const headEl = d.createElement('head');
      const bodyEl = d.createElement('body');
      htmlEl.appendChild(headEl);
      htmlEl.appendChild(bodyEl);
      if (title !== undefined) {
        const titleEl = d.createElement('title');
        titleEl.textContent = String(title);
        headEl.appendChild(titleEl);
      }
      d.doctype = new DocumentType('html', '', '');
      d.doctype.ownerDocument = d;
      d.documentElement = htmlEl;
      d.head = headEl;
      d.body = bodyEl;
      d.scrollingElement = htmlEl;
      htmlEl._fragParent = d;
      d._childNodes = [htmlEl];
      _setOwnerDocumentRecursive(htmlEl, d);
      return d;
    }
    createDocument(namespaceURI, qualifiedName, doctype = null) {
      const isSvg = namespaceURI === 'http://www.w3.org/2000/svg';
      const mime = isSvg ? 'image/svg+xml' : 'application/xml';
      const d = Document._createDetached(null, null, null, mime, true);
      if (doctype) {
        doctype.ownerDocument = d;
        d.doctype = doctype;
      }
      if (qualifiedName) {
        const root = namespaceURI
          ? d.createElementNS(namespaceURI, String(qualifiedName))
          : d.createElement(String(qualifiedName));
        d.documentElement = root;
        root._fragParent = d;
        d._childNodes = [root];
      }
      return d;
    }
  }

  class DOMParser {
    parseFromString(str, type = 'text/html') {
      const mime = String(type || 'text/html').trim().toLowerCase();
      const raw = String(str ?? '');
      const isSvgMime = mime === 'image/svg+xml';
      const isXmlMime = isSvgMime || mime === 'text/xml' || mime === 'application/xml' || mime === 'application/xhtml+xml';
      const ids = g.__keelWeb.parseHtmlFragment(raw, isSvgMime);
      const parsedNodes = [];
      for (let i = 0; i < ids.length; i++) {
        const n = wrapNode(ids[i]);
        if (n) parsedNodes.push(n);
      }

      let documentElement = null;
      let head = null;
      let body = null;

      if (isXmlMime) {
        documentElement = parsedNodes.find((n) => n.nodeType === 1) || doc.createElementNS(isSvgMime ? 'http://www.w3.org/2000/svg' : 'http://www.w3.org/1999/xhtml', isSvgMime ? 'svg' : 'root');
      } else {
        const existingHtml = parsedNodes.find((n) => n.nodeType === 1 && n.localName === 'html');
        if (existingHtml) {
          documentElement = existingHtml;
          head = existingHtml.querySelector('head');
          body = existingHtml.querySelector('body');
          if (!head) {
            head = doc.createElement('head');
            existingHtml.insertBefore(head, existingHtml.firstChild);
          }
          if (!body) {
            body = doc.createElement('body');
            existingHtml.appendChild(body);
          }
        } else {
          documentElement = doc.createElement('html');
          head = doc.createElement('head');
          body = doc.createElement('body');
          documentElement.appendChild(head);
          documentElement.appendChild(body);
          for (const n of parsedNodes) {
            if (n.nodeType === 1 && n.localName === 'head') {
              while (n.firstChild) head.appendChild(n.firstChild);
            } else if (n.nodeType === 1 && n.localName === 'body') {
              while (n.firstChild) body.appendChild(n.firstChild);
            } else if (n.nodeType === 1 && (n.localName === 'title' || n.localName === 'meta' || n.localName === 'link' || n.localName === 'base')) {
              head.appendChild(n);
            } else {
              body.appendChild(n);
            }
          }
        }
      }

      return Document._createDetached(documentElement, head, body, mime, isXmlMime);
    }
  }

  class Document extends Node {
    constructor(docId, htmlId, headId, bodyId) {
      super(docId, 9, '#document');
      this.compatMode = 'CSS1Compat';
      this.contentType = 'text/html';
      this.readyState = 'complete';
      this.hidden = false;
      this.visibilityState = 'visible';
      this.doctype = null;
      this._cookies = new Map();
      this._implementation = null;
      this._extraStyleSheets = [];
      if (docId >= 0) {
        this.documentElement = new HTMLElement(htmlId, 'html');
        this.head = new HTMLElement(headId, 'head');
        this.body = new HTMLElement(bodyId, 'body');
        this.documentElement.ownerDocument = this;
        this.head.ownerDocument = this;
        this.body.ownerDocument = this;
        this.activeElement = this.body;
        this.scrollingElement = this.documentElement;
        this.defaultView = g;
      } else {
        this._childNodes = [];
        this.documentElement = null;
        this.head = null;
        this.body = null;
        this.activeElement = null;
        this.scrollingElement = null;
        this.defaultView = null;
      }
    }
    static _createDetached(documentElement, head, body, contentType = 'text/html', isXml = false) {
      const d = isXml ? new XMLDocument(-1, -1, -1, -1) : new HTMLDocument(-1, -1, -1, -1);
      d.contentType = contentType;
      d.documentElement = documentElement;
      d.head = head;
      d.body = body;
      d.scrollingElement = documentElement;
      d.activeElement = body;
      if (documentElement) {
        documentElement._fragParent = d;
        d._childNodes = [documentElement];
        _setOwnerDocumentRecursive(documentElement, d);
      }
      return d;
    }
    get implementation() {
      if (!this._implementation) this._implementation = new DOMImplementation(this);
      return this._implementation;
    }
    get cookie() {
      if (!this._cookies || this._cookies.size === 0) return '';
      const parts = [];
      for (const [k, v] of this._cookies.entries()) {
        parts.push(k ? `${k}=${v}` : v);
      }
      return parts.join('; ');
    }
    set cookie(raw) {
      if (!this._cookies) this._cookies = new Map();
      const s = String(raw ?? '');
      const segments = s.split(';');
      const pair = segments[0] ?? '';
      const eq = pair.indexOf('=');
      const name = eq >= 0 ? pair.slice(0, eq).trim() : '';
      const value = eq >= 0 ? pair.slice(eq + 1).trim() : pair.trim();
      let expired = false;
      for (let i = 1; i < segments.length; i++) {
        const attr = segments[i].trim();
        if (!attr) continue;
        const aeq = attr.indexOf('=');
        if (aeq < 0) continue;
        const ak = attr.slice(0, aeq).trim().toLowerCase();
        const av = attr.slice(aeq + 1).trim();
        if (ak === 'max-age') {
          const secs = Number(av);
          if (Number.isFinite(secs) && secs <= 0) expired = true;
        } else if (ak === 'expires') {
          const ts = Date.parse(av);
          if (Number.isFinite(ts) && ts <= Date.now()) expired = true;
        }
      }
      if (expired) {
        this._cookies.delete(name);
      } else if (name || value) {
        this._cookies.set(name, value);
      }
    }
    get title() {
      const root = this.head || this.documentElement;
      const t = root ? root.querySelector('title') : null;
      return t ? t.textContent : '';
    }
    set title(v) {
      const text = String(v ?? '');
      const root = this.head || this.documentElement;
      if (!root) return;
      let t = root.querySelector('title');
      if (!t) {
        t = this.createElement('title');
        root.appendChild(t);
      }
      t.textContent = text;
    }
    get styleSheets() {
      const sheets = [];
      if (this.documentElement) {
        const styles = this.documentElement.querySelectorAll('style');
        for (let i = 0; i < styles.length; i++) {
          if (styles[i] && styles[i].sheet) sheets.push(styles[i].sheet);
        }
      }
      if (this._extraStyleSheets) {
        for (let i = 0; i < this._extraStyleSheets.length; i++) {
          sheets.push(this._extraStyleSheets[i]);
        }
      }
      sheets.item = (index) => {
        const idx = Number(index) >>> 0;
        return idx < sheets.length ? sheets[idx] : null;
      };
      return sheets;
    }
    get children() {
      if (this._id < 0) return this._childNodes.filter((n) => n.nodeType === 1);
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
    get firstElementChild() {
      if (this._id < 0) return this._childNodes.find((n) => n.nodeType === 1) || null;
      const host = g.__keel;
      let cid = host.getFirstChild(this._id);
      while (cid >= 0) {
        if (host.getNodeType(cid) === 1) return wrapNode(cid);
        cid = host.getNextSibling(cid);
      }
      return null;
    }
    get lastElementChild() {
      if (this._id < 0) {
        for (let i = this._childNodes.length - 1; i >= 0; i--) {
          if (this._childNodes[i].nodeType === 1) return this._childNodes[i];
        }
        return null;
      }
      const host = g.__keel;
      let cid = host.getLastChild(this._id);
      while (cid >= 0) {
        if (host.getNodeType(cid) === 1) return wrapNode(cid);
        cid = host.getPrevSibling(cid);
      }
      return null;
    }
    get childElementCount() {
      return this.children.length;
    }
    append(...nodes) {
      for (const n of nodes) {
        this.appendChild(n instanceof Node ? n : this.createTextNode(String(n)));
      }
    }
    prepend(...nodes) {
      const first = this.firstChild;
      for (const n of nodes) {
        this.insertBefore(n instanceof Node ? n : this.createTextNode(String(n)), first);
      }
    }
    replaceChildren(...nodes) {
      _replaceChildrenImpl(this, nodes);
      const nextRoot = this.firstElementChild;
      this.documentElement = nextRoot;
      this.scrollingElement = nextRoot;
      this.head = nextRoot ? nextRoot.querySelector('head') : null;
      this.body = nextRoot ? nextRoot.querySelector('body') : null;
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
    createAttribute(name) {
      return new Attr(String(name).toLowerCase(), '', null);
    }
    createDocumentFragment() {
      const f = new DocumentFragment();
      f.ownerDocument = this;
      return f;
    }
    createNodeIterator(root, whatToShow = NodeFilter.SHOW_ALL, filter = null) {
      return new NodeIterator(root, whatToShow, filter);
    }
    createTreeWalker(root, whatToShow = NodeFilter.SHOW_ALL, filter = null) {
      return new TreeWalker(root, whatToShow, filter);
    }
    createRange() {
      return new Range(this);
    }
    importNode(externalNode, deep = false) {
      if (!externalNode) return null;
      const cloned = externalNode.cloneNode(Boolean(deep));
      _setOwnerDocumentRecursive(cloned, this);
      return cloned;
    }
    adoptNode(externalNode) {
      if (!externalNode) return null;
      if (externalNode.parentNode) {
        externalNode.parentNode.removeChild(externalNode);
      }
      _setOwnerDocumentRecursive(externalNode, this);
      return externalNode;
    }
    get location() { return this.defaultView ? g.location : null; }
    set location(v) { if (this.defaultView) g.location.href = String(v); }
    get URL() { return this.defaultView ? g.location.href : 'about:blank'; }
    get documentURI() { return this.defaultView ? g.location.href : 'about:blank'; }
    get domain() { return this.defaultView ? g.location.hostname : ''; }
    createEvent(type) {
      if (type === 'MouseEvents' || type === 'MouseEvent') return new MouseEvent('');
      if (type === 'CustomEvent') return new CustomEvent('');
      return new Event('');
    }
    getElementById(id) {
      const target = String(id);
      if (this._id < 0) {
        if (!this.documentElement) return null;
        const walk = (el) => {
          if (el.getAttribute('id') === target) return el;
          let c = el.firstElementChild;
          while (c) {
            const found = walk(c);
            if (found) return found;
            c = c.nextElementSibling;
          }
          return null;
        };
        return walk(this.documentElement);
      }
      const foundId = g.__keel.getElementById(target);
      return foundId >= 0 ? wrapNode(foundId) : null;
    }
    querySelector(sel) {
      if (!this.documentElement) return null;
      if (this.documentElement.matches(sel)) return this.documentElement;
      return this.documentElement.querySelector(sel);
    }
    querySelectorAll(sel) {
      if (!this.documentElement) return [];
      const out = [];
      if (this.documentElement.matches(sel)) out.push(this.documentElement);
      const rest = this.documentElement.querySelectorAll(sel);
      for (let i = 0; i < rest.length; i++) out.push(rest[i]);
      return out;
    }
    getElementsByTagName(tag) {
      if (!this.documentElement) return [];
      const lower = String(tag).toLowerCase();
      return this.querySelectorAll(lower === '*' ? '*' : lower);
    }
    getElementsByClassName(cls) {
      if (!this.documentElement) return [];
      const names = String(cls).trim().split(/\s+/).filter(Boolean);
      if (names.length === 0) return [];
      return this.querySelectorAll(names.map((n) => '.' + n).join(''));
    }
    getSelection() { return SELECTION_STUB; }
    hasFocus() { return true; }
  }

  class HTMLDocument extends Document {}
  class XMLDocument extends Document {}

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
      this._onmessage = null;
      this._other = null;
      this._closed = false;
      this._started = false;
      this._queue = [];
    }
    get onmessage() {
      return this._onmessage;
    }
    set onmessage(fn) {
      this._onmessage = typeof fn === 'function' ? fn : null;
      if (this._onmessage) this.start();
    }
    postMessage(data) {
      if (this._closed) return;
      const target = this._other;
      if (!target || target._closed) return;
      g.setTimeout(() => {
        if (target._closed) return;
        const ev = new MessageEvent('message', {
          bubbles: false,
          cancelable: false,
          data,
          origin: '',
          ports: [],
        });
        if (target._started || target._hasActiveListeners() || typeof target._onmessage === 'function') {
          target.dispatchEvent(ev);
        } else {
          target._queue.push(ev);
        }
      }, 0);
    }
    start() {
      this._started = true;
      if (this._queue.length > 0) {
        const pending = this._queue.splice(0, this._queue.length);
        g.setTimeout(() => {
          for (let i = 0; i < pending.length; i++) {
            if (this._closed) break;
            this.dispatchEvent(pending[i]);
          }
        }, 0);
      }
    }
    close() {
      this._closed = true;
      this._queue.length = 0;
    }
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
  // ---- Base64 (atob / btoa) ----
  const _B64_CHARS = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
  const _B64_LOOKUP = new Int16Array(128).fill(-1);
  for (let i = 0; i < _B64_CHARS.length; i++) {
    _B64_LOOKUP[_B64_CHARS.charCodeAt(i)] = i;
  }

  function btoa(data) {
    const s = String(data);
    let out = '';
    const len = s.length;
    for (let i = 0; i < len; i += 3) {
      const c0 = s.charCodeAt(i);
      if (c0 > 0xFF) throw new DOMException('The string to be encoded contains characters outside of the Latin1 range.', 'InvalidCharacterError');
      const has1 = i + 1 < len;
      const has2 = i + 2 < len;
      const c1 = has1 ? s.charCodeAt(i + 1) : 0;
      const c2 = has2 ? s.charCodeAt(i + 2) : 0;
      if (c1 > 0xFF || c2 > 0xFF) {
        throw new DOMException('The string to be encoded contains characters outside of the Latin1 range.', 'InvalidCharacterError');
      }
      const n = (c0 << 16) | (c1 << 8) | c2;
      out += _B64_CHARS[(n >> 18) & 63];
      out += _B64_CHARS[(n >> 12) & 63];
      out += has1 ? _B64_CHARS[(n >> 6) & 63] : '=';
      out += has2 ? _B64_CHARS[n & 63] : '=';
    }
    return out;
  }

  function _atobBytes(input) {
    const cleaned = String(input).replace(/[\t\n\f\r ]+/g, '');
    let len = cleaned.length;
    if (len % 4 === 1) {
      throw new DOMException('The string to be decoded is not correctly encoded.', 'InvalidCharacterError');
    }
    let pad = 0;
    if (len >= 2 && cleaned[len - 1] === '=') {
      pad++;
      if (cleaned[len - 2] === '=') pad++;
      len -= pad;
    }
    const out = [];
    let acc = 0;
    let bits = 0;
    for (let i = 0; i < len; i++) {
      const code = cleaned.charCodeAt(i);
      const val = code < 128 ? _B64_LOOKUP[code] : -1;
      if (val < 0) {
        throw new DOMException('The string to be decoded is not correctly encoded.', 'InvalidCharacterError');
      }
      acc = (acc << 6) | val;
      bits += 6;
      if (bits >= 8) {
        bits -= 8;
        out.push((acc >> bits) & 0xFF);
      }
    }
    return new Uint8Array(out);
  }

  function atob(data) {
    const bytes = _atobBytes(data);
    let out = '';
    for (let i = 0; i < bytes.length; i++) {
      out += String.fromCharCode(bytes[i]);
    }
    return out;
  }

  // ---- Web Crypto (OS CSPRNG backed) ----
  function _isIntegerTypedArray(v) {
    return v instanceof Int8Array ||
      v instanceof Uint8Array ||
      v instanceof Uint8ClampedArray ||
      v instanceof Int16Array ||
      v instanceof Uint16Array ||
      v instanceof Int32Array ||
      v instanceof Uint32Array ||
      v instanceof BigInt64Array ||
      v instanceof BigUint64Array;
  }

  const cryptoObj = {
    randomUUID() {
      return g.__keelWeb.randomUUID();
    },
    getRandomValues(typedArray) {
      if (!_isIntegerTypedArray(typedArray)) {
        throw new DOMException(
          'Failed to execute \'getRandomValues\' on \'Crypto\': argument must be an integer TypedArray.',
          'TypeMismatchError',
        );
      }
      if (typedArray.byteLength > 65536) {
        throw new DOMException(
          'Failed to execute \'getRandomValues\' on \'Crypto\': byteLength exceeds 65536.',
          'QuotaExceededError',
        );
      }
      return g.__keelWeb.getRandomValues(typedArray);
    },
  };

  // ---- structuredClone ----
  function _structuredCloneInternal(val, seen) {
    if (val === null || val === undefined) return val;
    const t = typeof val;
    if (t === 'boolean' || t === 'number' || t === 'string' || t === 'bigint') return val;
    if (t === 'function' || t === 'symbol') {
      throw new DOMException('Value could not be cloned.', 'DataCloneError');
    }
    if (seen.has(val)) return seen.get(val);

    if (val instanceof Date) {
      const d = new Date(val.getTime());
      seen.set(val, d);
      return d;
    }
    if (val instanceof RegExp) {
      const r = new RegExp(val.source, val.flags);
      r.lastIndex = val.lastIndex;
      seen.set(val, r);
      return r;
    }
    if (typeof SharedArrayBuffer !== 'undefined' && val instanceof SharedArrayBuffer) {
      return val;
    }
    if (val instanceof ArrayBuffer) {
      const copy = val.slice(0);
      seen.set(val, copy);
      return copy;
    }
    if (ArrayBuffer.isView(val)) {
      const clonedBuf = _structuredCloneInternal(val.buffer, seen);
      if (val instanceof DataView) {
        const dv = new DataView(clonedBuf, val.byteOffset, val.byteLength);
        seen.set(val, dv);
        return dv;
      }
      const Ctor = val.constructor;
      const tv = new Ctor(clonedBuf, val.byteOffset, val.length);
      seen.set(val, tv);
      return tv;
    }
    if (val instanceof Map) {
      const m = new Map();
      seen.set(val, m);
      for (const [k, v] of val.entries()) {
        m.set(_structuredCloneInternal(k, seen), _structuredCloneInternal(v, seen));
      }
      return m;
    }
    if (val instanceof Set) {
      const s = new Set();
      seen.set(val, s);
      for (const item of val.values()) {
        s.add(_structuredCloneInternal(item, seen));
      }
      return s;
    }
    if (val instanceof File) {
      const f = new File([val._bytes.slice()], val.name, {
        type: val.type,
        lastModified: val.lastModified,
        path: val.path,
      });
      seen.set(val, f);
      return f;
    }
    if (val instanceof Blob) {
      const b = new Blob([val._bytes.slice()], { type: val.type });
      seen.set(val, b);
      return b;
    }
    if (val instanceof DOMRectReadOnly) {
      const r = val instanceof DOMRect
        ? new DOMRect(val.x, val.y, val.width, val.height)
        : new DOMRectReadOnly(val.x, val.y, val.width, val.height);
      seen.set(val, r);
      return r;
    }
    if (val instanceof DOMMatrixReadOnly) {
      const m = val instanceof DOMMatrix ? new DOMMatrix(val) : new DOMMatrixReadOnly(val);
      seen.set(val, m);
      return m;
    }
    if (val instanceof DOMException) {
      const err = new DOMException(val.message, val.name);
      if (val.stack) err.stack = val.stack;
      seen.set(val, err);
      return err;
    }
    if (val instanceof Error) {
      let err;
      if (val instanceof TypeError) err = new TypeError(val.message);
      else if (val instanceof RangeError) err = new RangeError(val.message);
      else if (val instanceof SyntaxError) err = new SyntaxError(val.message);
      else if (val instanceof ReferenceError) err = new ReferenceError(val.message);
      else if (val instanceof URIError) err = new URIError(val.message);
      else if (val instanceof EvalError) err = new EvalError(val.message);
      else err = new Error(val.message);
      err.name = val.name;
      if (val.stack) err.stack = val.stack;
      if ('cause' in val) err.cause = _structuredCloneInternal(val.cause, seen);
      seen.set(val, err);
      return err;
    }
    if (Array.isArray(val)) {
      const arr = new Array(val.length);
      seen.set(val, arr);
      for (let i = 0; i < val.length; i++) {
        if (i in val) arr[i] = _structuredCloneInternal(val[i], seen);
      }
      return arr;
    }
    if (val instanceof Number || val instanceof String || val instanceof Boolean) {
      const Ctor = val.constructor;
      const boxed = new Ctor(val.valueOf());
      seen.set(val, boxed);
      return boxed;
    }
    const proto = Object.getPrototypeOf(val);
    const out = proto === null ? Object.create(null) : {};
    seen.set(val, out);
    const keys = Object.keys(val);
    for (let i = 0; i < keys.length; i++) {
      const k = keys[i];
      out[k] = _structuredCloneInternal(val[k], seen);
    }
    return out;
  }

  function structuredClone(value) {
    return _structuredCloneInternal(value, new Map());
  }

  // ---- URLSearchParams & WHATWG URL (backed by Rust `url = "2"`) ----
  function _encodeFormComponent(str) {
    return encodeURIComponent(String(str)).replace(/[!'()~]|%20/g, (m) => {
      if (m === '%20') return '+';
      if (m === '!') return '%21';
      if (m === "'") return '%27';
      if (m === '(') return '%28';
      if (m === ')') return '%29';
      if (m === '~') return '%7E';
      return m;
    });
  }

  function _decodeFormComponent(str) {
    const plus = String(str).replace(/\+/g, ' ');
    try {
      return decodeURIComponent(plus);
    } catch (_err) {
      return plus;
    }
  }

  class URLSearchParams {
    constructor(init = '') {
      this._list = [];
      this._url = null;
      if (init === undefined || init === null || init === '') return;
      if (typeof init === 'string') {
        this._parseString(init);
      } else if (init instanceof URLSearchParams) {
        for (let i = 0; i < init._list.length; i++) {
          this._list.push([init._list[i][0], init._list[i][1]]);
        }
      } else if (Array.isArray(init) || (typeof init === 'object' && typeof init[Symbol.iterator] === 'function')) {
        for (const pair of init) {
          if (!pair || pair.length !== 2) {
            throw new TypeError('URLSearchParams sequence item must be a [name, value] pair');
          }
          this._list.push([String(pair[0]), String(pair[1])]);
        }
      } else if (typeof init === 'object') {
        const keys = Object.keys(init);
        for (let i = 0; i < keys.length; i++) {
          this._list.push([keys[i], String(init[keys[i]])]);
        }
      }
    }
    _parseString(raw) {
      this._list.length = 0;
      const s = raw.startsWith('?') ? raw.slice(1) : raw;
      if (!s) return;
      const parts = s.split('&');
      for (let i = 0; i < parts.length; i++) {
        const part = parts[i];
        if (!part) continue;
        const eq = part.indexOf('=');
        if (eq >= 0) {
          this._list.push([_decodeFormComponent(part.slice(0, eq)), _decodeFormComponent(part.slice(eq + 1))]);
        } else {
          this._list.push([_decodeFormComponent(part), '']);
        }
      }
    }
    _notifyUrl() {
      if (this._url) this._url._syncSearchFromParams();
    }
    get size() {
      return this._list.length;
    }
    append(name, value) {
      this._list.push([String(name), String(value)]);
      this._notifyUrl();
    }
    delete(name, value) {
      const k = String(name);
      const hasVal = value !== undefined;
      const v = hasVal ? String(value) : '';
      let changed = false;
      for (let i = this._list.length - 1; i >= 0; i--) {
        if (this._list[i][0] === k && (!hasVal || this._list[i][1] === v)) {
          this._list.splice(i, 1);
          changed = true;
        }
      }
      if (changed) this._notifyUrl();
    }
    get(name) {
      const k = String(name);
      for (let i = 0; i < this._list.length; i++) {
        if (this._list[i][0] === k) return this._list[i][1];
      }
      return null;
    }
    getAll(name) {
      const k = String(name);
      const out = [];
      for (let i = 0; i < this._list.length; i++) {
        if (this._list[i][0] === k) out.push(this._list[i][1]);
      }
      return out;
    }
    has(name, value) {
      const k = String(name);
      const hasVal = value !== undefined;
      const v = hasVal ? String(value) : '';
      for (let i = 0; i < this._list.length; i++) {
        if (this._list[i][0] === k && (!hasVal || this._list[i][1] === v)) return true;
      }
      return false;
    }
    set(name, value) {
      const k = String(name);
      const v = String(value);
      let found = false;
      for (let i = 0; i < this._list.length; i++) {
        if (this._list[i][0] === k) {
          if (!found) {
            this._list[i][1] = v;
            found = true;
          } else {
            this._list.splice(i, 1);
            i--;
          }
        }
      }
      if (!found) this._list.push([k, v]);
      this._notifyUrl();
    }
    sort() {
      this._list.sort((a, b) => (a[0] < b[0] ? -1 : (a[0] > b[0] ? 1 : 0)));
      this._notifyUrl();
    }
    toString() {
      if (this._list.length === 0) return '';
      const out = new Array(this._list.length);
      for (let i = 0; i < this._list.length; i++) {
        out[i] = _encodeFormComponent(this._list[i][0]) + '=' + _encodeFormComponent(this._list[i][1]);
      }
      return out.join('&');
    }
    entries() {
      return this._list.map((p) => [p[0], p[1]])[Symbol.iterator]();
    }
    keys() {
      return this._list.map((p) => p[0])[Symbol.iterator]();
    }
    values() {
      return this._list.map((p) => p[1])[Symbol.iterator]();
    }
    forEach(cb, thisArg) {
      for (let i = 0; i < this._list.length; i++) {
        cb.call(thisArg, this._list[i][1], this._list[i][0], this);
      }
    }
    [Symbol.iterator]() {
      return this.entries();
    }
  }

  function _composeUrlString(parts) {
    // parts = [href, origin, protocol, username, password, host, hostname, port, pathname, search, hash]
    const protocol = parts[2];
    const username = parts[3];
    const password = parts[4];
    const hostname = parts[6];
    const port = parts[7];
    const pathname = parts[8];
    const search = parts[9];
    const hash = parts[10];
    let out = protocol;
    if (hostname || protocol === 'http:' || protocol === 'https:' || protocol === 'ws:' || protocol === 'wss:' || protocol === 'ftp:' || protocol === 'file:') {
      out += '//';
      if (username || password) {
        out += encodeURIComponent(username);
        if (password) out += ':' + encodeURIComponent(password);
        out += '@';
      }
      out += hostname;
      if (port) out += ':' + port;
    }
    out += pathname;
    if (search) out += search.startsWith('?') ? search : '?' + search;
    if (hash) out += hash.startsWith('#') ? hash : '#' + hash;
    return out;
  }

  class URL {
    constructor(url, base) {
      const parsed = g.__keelWeb.parseUrl(
        String(url),
        base === undefined ? null : String(base),
      );
      if (!parsed) {
        throw new TypeError(`Failed to construct 'URL': Invalid URL '${url}'`);
      }
      this._parts = parsed;
      this._searchParams = new URLSearchParams(parsed[9]);
      this._searchParams._url = this;
    }
    _applyRaw(nextHref) {
      const parsed = g.__keelWeb.parseUrl(String(nextHref), null);
      if (!parsed) return false;
      this._parts = parsed;
      this._searchParams._parseString(parsed[9]);
      return true;
    }
    _syncSearchFromParams() {
      const serialized = this._searchParams.toString();
      const next = this._parts.slice();
      next[9] = serialized ? '?' + serialized : '';
      const parsed = g.__keelWeb.parseUrl(_composeUrlString(next), null);
      if (parsed) this._parts = parsed;
    }
    get href() { return this._parts[0]; }
    set href(v) {
      if (!this._applyRaw(String(v))) {
        throw new TypeError(`Failed to set 'href' on 'URL': Invalid URL '${v}'`);
      }
    }
    get origin() { return this._parts[1]; }
    get protocol() { return this._parts[2]; }
    set protocol(v) {
      let p = String(v).trim();
      const idx = p.indexOf(':');
      if (idx >= 0) p = p.slice(0, idx);
      if (!p) return;
      const next = this._parts.slice();
      next[2] = p + ':';
      this._applyRaw(_composeUrlString(next));
    }
    get username() { return this._parts[3]; }
    set username(v) {
      const next = this._parts.slice();
      next[3] = String(v ?? '');
      this._applyRaw(_composeUrlString(next));
    }
    get password() { return this._parts[4]; }
    set password(v) {
      const next = this._parts.slice();
      next[4] = String(v ?? '');
      this._applyRaw(_composeUrlString(next));
    }
    get host() { return this._parts[5]; }
    set host(v) {
      const s = String(v ?? '');
      const colon = s.lastIndexOf(':');
      const next = this._parts.slice();
      if (colon > 0 && !s.endsWith(']')) {
        next[6] = s.slice(0, colon);
        next[7] = s.slice(colon + 1);
      } else {
        next[6] = s;
        next[7] = '';
      }
      this._applyRaw(_composeUrlString(next));
    }
    get hostname() { return this._parts[6]; }
    set hostname(v) {
      const next = this._parts.slice();
      next[6] = String(v ?? '');
      this._applyRaw(_composeUrlString(next));
    }
    get port() { return this._parts[7]; }
    set port(v) {
      const next = this._parts.slice();
      next[7] = String(v ?? '').replace(/[^0-9]/g, '');
      this._applyRaw(_composeUrlString(next));
    }
    get pathname() { return this._parts[8]; }
    set pathname(v) {
      const next = this._parts.slice();
      let p = String(v ?? '');
      if (p && !p.startsWith('/')) p = '/' + p;
      next[8] = p || '/';
      this._applyRaw(_composeUrlString(next));
    }
    get search() { return this._parts[9]; }
    set search(v) {
      const s = String(v ?? '');
      const next = this._parts.slice();
      next[9] = s ? (s.startsWith('?') ? s : '?' + s) : '';
      this._applyRaw(_composeUrlString(next));
    }
    get searchParams() { return this._searchParams; }
    get hash() { return this._parts[10]; }
    set hash(v) {
      const s = String(v ?? '');
      const next = this._parts.slice();
      next[10] = s ? (s.startsWith('#') ? s : '#' + s) : '';
      this._applyRaw(_composeUrlString(next));
    }
    toString() { return this._parts[0]; }
    toJSON() { return this._parts[0]; }
    static canParse(url, base) {
      return g.__keelWeb.canParseUrl(
        String(url),
        base === undefined ? null : String(base),
      );
    }
    static parse(url, base) {
      try {
        return new URL(url, base);
      } catch (_err) {
        return null;
      }
    }
    static createObjectURL(obj) {
      if (!(obj instanceof Blob)) {
        throw new TypeError('URL.createObjectURL expects a Blob or File');
      }
      if (!_blobUrls) _blobUrls = new Map();
      const origin = g.location ? g.location.origin : 'http://localhost';
      const url = 'blob:' + origin + '/' + cryptoObj.randomUUID();
      _blobUrls.set(url, obj);
      return url;
    }
    static revokeObjectURL(url) {
      if (_blobUrls) _blobUrls.delete(String(url));
    }
  }

  // ---- Storage (localStorage / sessionStorage) ----
  const _STORAGE_PROPS = new Set(['length', 'key', 'getItem', 'setItem', 'removeItem', 'clear']);

  class Storage {
    constructor(getMap) {
      this._getMap = getMap;
    }
    get length() {
      return this._getMap().size;
    }
    key(index) {
      const idx = Number(index);
      if (!Number.isFinite(idx) || idx < 0) return null;
      let i = 0;
      for (const k of this._getMap().keys()) {
        if (i === Math.trunc(idx)) return k;
        i++;
      }
      return null;
    }
    getItem(key) {
      const m = this._getMap();
      const k = String(key);
      return m.has(k) ? m.get(k) : null;
    }
    setItem(key, value) {
      this._getMap().set(String(key), String(value));
    }
    removeItem(key) {
      this._getMap().delete(String(key));
    }
    clear() {
      this._getMap().clear();
    }
  }

  function _createStorageProxy(getMap) {
    const inst = new Storage(getMap);
    return new Proxy(inst, {
      get(target, prop, receiver) {
        if (typeof prop === 'symbol') return Reflect.get(target, prop, receiver);
        if (_STORAGE_PROPS.has(prop) || prop in Storage.prototype) {
          const val = target[prop];
          return typeof val === 'function' ? val.bind(target) : val;
        }
        const m = getMap();
        return m.has(prop) ? m.get(prop) : undefined;
      },
      set(target, prop, value) {
        if (typeof prop === 'symbol') return true;
        if (_STORAGE_PROPS.has(prop)) return false;
        getMap().set(String(prop), String(value));
        return true;
      },
      deleteProperty(target, prop) {
        if (typeof prop === 'symbol') return true;
        getMap().delete(String(prop));
        return true;
      },
      has(target, prop) {
        if (typeof prop === 'symbol') return false;
        return _STORAGE_PROPS.has(prop) || prop in Storage.prototype || getMap().has(String(prop));
      },
      ownKeys() {
        return Array.from(getMap().keys());
      },
      getOwnPropertyDescriptor(_target, prop) {
        if (typeof prop === 'symbol') return undefined;
        const m = getMap();
        if (!m.has(String(prop))) return undefined;
        return { configurable: true, enumerable: true, writable: true, value: m.get(String(prop)) };
      },
    });
  }

  const localStorageProxy = _createStorageProxy(() => {
    if (!_localStorageMap) _localStorageMap = new Map();
    return _localStorageMap;
  });
  const sessionStorageProxy = _createStorageProxy(() => {
    if (!_sessionStorageMap) _sessionStorageMap = new Map();
    return _sessionStorageMap;
  });

  // ---- Reactive window.location & window.history ----
  const DEFAULT_LOCATION_PARTS = [
    'http://localhost/', 'http://localhost', 'http:', '', '', 'localhost', 'localhost', '', '/', '', '',
  ];

  function _getLocParts() {
    if (!_locationParts) _locationParts = DEFAULT_LOCATION_PARTS.slice();
    return _locationParts;
  }

  function _ensureHistory() {
    if (!_historyEntries) {
      _historyEntries = [{ url: _getLocParts()[0], state: null }];
      _historyIndex = 0;
    }
  }

  function _navigateLocation(nextUrlStr, replaceMode) {
    const oldParts = _getLocParts();
    const oldHref = oldParts[0];
    const parsed = g.__keelWeb.parseUrl(String(nextUrlStr), oldHref);
    if (!parsed) {
      throw new DOMException(`Failed to navigate to invalid URL '${nextUrlStr}'`, 'SyntaxError');
    }
    const newHref = parsed[0];
    _locationParts = parsed;
    _ensureHistory();
    if (replaceMode) {
      _historyEntries[_historyIndex] = { url: newHref, state: _historyEntries[_historyIndex].state };
    } else if (newHref !== oldHref) {
      _historyEntries = _historyEntries.slice(0, _historyIndex + 1);
      _historyEntries.push({ url: newHref, state: null });
      _historyIndex = _historyEntries.length - 1;
    }
    if (oldHref !== newHref && oldParts[10] !== parsed[10]) {
      const sameDoc = oldParts[1] === parsed[1] && oldParts[8] === parsed[8] && oldParts[9] === parsed[9];
      if (sameDoc) {
        g.dispatchEvent(new HashChangeEvent('hashchange', {
          bubbles: false,
          cancelable: false,
          oldURL: oldHref,
          newURL: newHref,
        }));
      }
    }
  }

  const locationObj = {
    get href() { return _getLocParts()[0]; },
    set href(v) { _navigateLocation(String(v), false); },
    get origin() { return _getLocParts()[1]; },
    get protocol() { return _getLocParts()[2]; },
    set protocol(v) {
      let p = String(v).trim();
      const idx = p.indexOf(':');
      if (idx >= 0) p = p.slice(0, idx);
      if (!p) return;
      const next = _getLocParts().slice();
      next[2] = p + ':';
      _navigateLocation(_composeUrlString(next), false);
    },
    get host() { return _getLocParts()[5]; },
    set host(v) {
      const s = String(v ?? '');
      const colon = s.lastIndexOf(':');
      const next = _getLocParts().slice();
      if (colon > 0 && !s.endsWith(']')) {
        next[6] = s.slice(0, colon);
        next[7] = s.slice(colon + 1);
      } else {
        next[6] = s;
        next[7] = '';
      }
      _navigateLocation(_composeUrlString(next), false);
    },
    get hostname() { return _getLocParts()[6]; },
    set hostname(v) {
      const next = _getLocParts().slice();
      next[6] = String(v ?? '');
      _navigateLocation(_composeUrlString(next), false);
    },
    get port() { return _getLocParts()[7]; },
    set port(v) {
      const next = _getLocParts().slice();
      next[7] = String(v ?? '').replace(/[^0-9]/g, '');
      _navigateLocation(_composeUrlString(next), false);
    },
    get pathname() { return _getLocParts()[8]; },
    set pathname(v) {
      const next = _getLocParts().slice();
      let p = String(v ?? '');
      if (p && !p.startsWith('/')) p = '/' + p;
      next[8] = p || '/';
      _navigateLocation(_composeUrlString(next), false);
    },
    get search() { return _getLocParts()[9]; },
    set search(v) {
      const s = String(v ?? '');
      const next = _getLocParts().slice();
      next[9] = s ? (s.startsWith('?') ? s : '?' + s) : '';
      _navigateLocation(_composeUrlString(next), false);
    },
    get hash() { return _getLocParts()[10]; },
    set hash(v) {
      const s = String(v ?? '');
      const next = _getLocParts().slice();
      next[10] = s ? (s.startsWith('#') ? s : '#' + s) : '';
      _navigateLocation(_composeUrlString(next), false);
    },
    assign(url) { _navigateLocation(String(url), false); },
    replace(url) { _navigateLocation(String(url), true); },
    reload() {},
    toString() { return _getLocParts()[0]; },
  };

  class History {
    constructor() {
      this.scrollRestoration = 'auto';
    }
    get length() {
      _ensureHistory();
      return _historyEntries.length;
    }
    get state() {
      _ensureHistory();
      return _historyEntries[_historyIndex] ? _historyEntries[_historyIndex].state : null;
    }
    pushState(state, _unused, url) {
      _ensureHistory();
      const curHref = _getLocParts()[0];
      let nextParts = _getLocParts();
      if (url !== undefined && url !== null && url !== '') {
        const parsed = g.__keelWeb.parseUrl(String(url), curHref);
        if (!parsed) {
          throw new DOMException(`Failed to execute 'pushState' on 'History': Invalid URL '${url}'`, 'SecurityError');
        }
        nextParts = parsed;
      }
      const clonedState = state === undefined ? null : structuredClone(state);
      _historyEntries = _historyEntries.slice(0, _historyIndex + 1);
      _historyEntries.push({ url: nextParts[0], state: clonedState });
      _historyIndex = _historyEntries.length - 1;
      _locationParts = nextParts;
    }
    replaceState(state, _unused, url) {
      _ensureHistory();
      const curHref = _getLocParts()[0];
      let nextParts = _getLocParts();
      if (url !== undefined && url !== null && url !== '') {
        const parsed = g.__keelWeb.parseUrl(String(url), curHref);
        if (!parsed) {
          throw new DOMException(`Failed to execute 'replaceState' on 'History': Invalid URL '${url}'`, 'SecurityError');
        }
        nextParts = parsed;
      }
      const clonedState = state === undefined ? null : structuredClone(state);
      _historyEntries[_historyIndex] = { url: nextParts[0], state: clonedState };
      _locationParts = nextParts;
    }
    go(delta = 0) {
      _ensureHistory();
      const step = Math.trunc(Number(delta) || 0);
      if (step === 0) return;
      const targetIdx = _historyIndex + step;
      if (targetIdx < 0 || targetIdx >= _historyEntries.length) return;
      const oldParts = _getLocParts();
      const oldHref = oldParts[0];
      _historyIndex = targetIdx;
      const entry = _historyEntries[_historyIndex];
      const parsed = g.__keelWeb.parseUrl(entry.url, null);
      if (parsed) _locationParts = parsed;
      g.dispatchEvent(new PopStateEvent('popstate', {
        bubbles: false,
        cancelable: false,
        state: entry.state,
      }));
      if (parsed && oldHref !== parsed[0] && oldParts[10] !== parsed[10]) {
        const sameDoc = oldParts[1] === parsed[1] && oldParts[8] === parsed[8] && oldParts[9] === parsed[9];
        if (sameDoc) {
          g.dispatchEvent(new HashChangeEvent('hashchange', {
            bubbles: false,
            cancelable: false,
            oldURL: oldHref,
            newURL: parsed[0],
          }));
        }
      }
    }
    back() { this.go(-1); }
    forward() { this.go(1); }
  }
  const historyObj = new History();

  // ---- Headers, FormData, Request, Response, fetch ----
  class Headers {
    constructor(init) {
      this._map = new Map();
      if (!init) return;
      if (init instanceof Headers) {
        for (const [k, vals] of init._map.entries()) {
          this._map.set(k, vals.slice());
        }
      } else if (Array.isArray(init) || (typeof init === 'object' && typeof init[Symbol.iterator] === 'function')) {
        for (const pair of init) {
          if (!pair || pair.length !== 2) {
            throw new TypeError('Headers sequence item must be a [name, value] pair');
          }
          this.append(pair[0], pair[1]);
        }
      } else if (typeof init === 'object') {
        const keys = Object.keys(init);
        for (let i = 0; i < keys.length; i++) {
          this.append(keys[i], init[keys[i]]);
        }
      }
    }
    _norm(name) {
      const k = String(name).toLowerCase();
      if (!k) throw new TypeError('Invalid header name');
      return k;
    }
    append(name, value) {
      const k = this._norm(name);
      const v = String(value).trim();
      const list = this._map.get(k);
      if (list) list.push(v);
      else this._map.set(k, [v]);
    }
    delete(name) {
      this._map.delete(this._norm(name));
    }
    get(name) {
      const list = this._map.get(this._norm(name));
      return list && list.length > 0 ? list.join(', ') : null;
    }
    getSetCookie() {
      const list = this._map.get('set-cookie');
      return list ? list.slice() : [];
    }
    has(name) {
      return this._map.has(this._norm(name));
    }
    set(name, value) {
      this._map.set(this._norm(name), [String(value).trim()]);
    }
    _pairs() {
      const out = [];
      const keys = Array.from(this._map.keys()).sort();
      for (let i = 0; i < keys.length; i++) {
        const k = keys[i];
        const vals = this._map.get(k);
        if (k === 'set-cookie') {
          for (let j = 0; j < vals.length; j++) out.push([k, vals[j]]);
        } else {
          out.push([k, vals.join(', ')]);
        }
      }
      return out;
    }
    entries() { return this._pairs()[Symbol.iterator](); }
    keys() { return this._pairs().map((p) => p[0])[Symbol.iterator](); }
    values() { return this._pairs().map((p) => p[1])[Symbol.iterator](); }
    forEach(cb, thisArg) {
      const pairs = this._pairs();
      for (let i = 0; i < pairs.length; i++) {
        cb.call(thisArg, pairs[i][1], pairs[i][0], this);
      }
    }
    [Symbol.iterator]() { return this.entries(); }
  }

  class FormData {
    constructor() {
      this._entries = [];
    }
    append(name, value, filename) {
      const k = String(name);
      if (value instanceof Blob) {
        const file = value instanceof File && filename === undefined
          ? value
          : new File([value._bytes], filename !== undefined ? String(filename) : 'blob', { type: value.type });
        this._entries.push([k, file]);
      } else {
        this._entries.push([k, String(value)]);
      }
    }
    delete(name) {
      const k = String(name);
      this._entries = this._entries.filter((e) => e[0] !== k);
    }
    get(name) {
      const k = String(name);
      for (let i = 0; i < this._entries.length; i++) {
        if (this._entries[i][0] === k) return this._entries[i][1];
      }
      return null;
    }
    getAll(name) {
      const k = String(name);
      const out = [];
      for (let i = 0; i < this._entries.length; i++) {
        if (this._entries[i][0] === k) out.push(this._entries[i][1]);
      }
      return out;
    }
    has(name) {
      const k = String(name);
      for (let i = 0; i < this._entries.length; i++) {
        if (this._entries[i][0] === k) return true;
      }
      return false;
    }
    set(name, value, filename) {
      const k = String(name);
      const v = value instanceof Blob
        ? (value instanceof File && filename === undefined
          ? value
          : new File([value._bytes], filename !== undefined ? String(filename) : 'blob', { type: value.type }))
        : String(value);
      let replaced = false;
      for (let i = 0; i < this._entries.length; i++) {
        if (this._entries[i][0] === k) {
          if (!replaced) {
            this._entries[i][1] = v;
            replaced = true;
          } else {
            this._entries.splice(i, 1);
            i--;
          }
        }
      }
      if (!replaced) this._entries.push([k, v]);
    }
    entries() { return this._entries.map((e) => [e[0], e[1]])[Symbol.iterator](); }
    keys() { return this._entries.map((e) => e[0])[Symbol.iterator](); }
    values() { return this._entries.map((e) => e[1])[Symbol.iterator](); }
    forEach(cb, thisArg) {
      for (let i = 0; i < this._entries.length; i++) {
        cb.call(thisArg, this._entries[i][1], this._entries[i][0], this);
      }
    }
    [Symbol.iterator]() { return this.entries(); }
  }

  function _normalizeBodyBytes(body, headers) {
    if (body === undefined || body === null) return null;
    if (body instanceof Uint8Array) return body.slice();
    if (ArrayBuffer.isView(body)) {
      return new Uint8Array(body.buffer, body.byteOffset, body.byteLength).slice();
    }
    if (body instanceof ArrayBuffer || (typeof SharedArrayBuffer !== 'undefined' && body instanceof SharedArrayBuffer)) {
      return new Uint8Array(body).slice();
    }
    if (body instanceof Blob) {
      if (headers && body.type && !headers.has('content-type')) {
        headers.set('content-type', body.type);
      }
      return body._bytes.slice();
    }
    if (body instanceof URLSearchParams) {
      if (headers && !headers.has('content-type')) {
        headers.set('content-type', 'application/x-www-form-urlencoded;charset=UTF-8');
      }
      return _utf8Encode(body.toString());
    }
    if (body instanceof FormData) {
      const boundary = '----KeelFormBoundary' + cryptoObj.randomUUID().replace(/-/g, '');
      const parts = [];
      for (const [k, v] of body.entries()) {
        if (v instanceof Blob) {
          const fname = v instanceof File ? v.name : 'blob';
          parts.push(`--${boundary}\r\nContent-Disposition: form-data; name="${k}"; filename="${fname}"\r\nContent-Type: ${v.type || 'application/octet-stream'}\r\n\r\n`);
          parts.push(v._bytes);
          parts.push('\r\n');
        } else {
          parts.push(`--${boundary}\r\nContent-Disposition: form-data; name="${k}"\r\n\r\n${v}\r\n`);
        }
      }
      parts.push(`--${boundary}--\r\n`);
      if (headers && !headers.has('content-type')) {
        headers.set('content-type', `multipart/form-data; boundary=${boundary}`);
      }
      return _concatBlobParts(parts);
    }
    if (headers && !headers.has('content-type')) {
      headers.set('content-type', 'text/plain;charset=UTF-8');
    }
    return _utf8Encode(String(body));
  }

  class Request {
    constructor(input, init = {}) {
      if (input instanceof Request) {
        this.url = input.url;
        this.method = (init.method ? String(init.method) : input.method).toUpperCase();
        this.headers = new Headers(init.headers !== undefined ? init.headers : input.headers);
        this.signal = init.signal !== undefined ? init.signal : input.signal;
        this.mode = init.mode || input.mode;
        this.credentials = init.credentials || input.credentials;
        this.cache = init.cache || input.cache;
        this.redirect = init.redirect || input.redirect;
        this.referrer = init.referrer || input.referrer;
        this._bodyBytes = init.body !== undefined
          ? _normalizeBodyBytes(init.body, this.headers)
          : (input._bodyBytes ? input._bodyBytes.slice() : null);
      } else {
        const rawUrl = String(input);
        const resolved = g.__keelWeb.parseUrl(rawUrl, locationObj.href);
        if (!resolved) {
          throw new TypeError(`Failed to construct 'Request': Invalid URL '${rawUrl}'`);
        }
        this.url = resolved[0];
        this.method = (init.method ? String(init.method) : 'GET').toUpperCase();
        this.headers = new Headers(init.headers);
        this.signal = init.signal || null;
        this.mode = init.mode || 'cors';
        this.credentials = init.credentials || 'same-origin';
        this.cache = init.cache || 'default';
        this.redirect = init.redirect || 'follow';
        this.referrer = init.referrer || 'about:client';
        this._bodyBytes = _normalizeBodyBytes(init.body, this.headers);
      }
      this.bodyUsed = false;
    }
    get body() {
      return this._bodyBytes;
    }
    _consumeBody() {
      if (this.bodyUsed) {
        return Promise.reject(new TypeError('Body has already been consumed'));
      }
      this.bodyUsed = true;
      return Promise.resolve(this._bodyBytes ? this._bodyBytes.slice() : new Uint8Array(0));
    }
    arrayBuffer() { return this._consumeBody().then((u8) => u8.buffer); }
    bytes() { return this._consumeBody(); }
    text() { return this._consumeBody().then((u8) => new TextDecoder().decode(u8)); }
    json() { return this.text().then((s) => JSON.parse(s)); }
    blob() {
      const ct = this.headers.get('content-type') || '';
      return this._consumeBody().then((u8) => new Blob([u8], { type: ct }));
    }
    clone() {
      if (this.bodyUsed) throw new TypeError('Cannot clone a Request whose body has already been used');
      return new Request(this);
    }
  }

  class Response {
    constructor(body = null, init = {}) {
      this.status = init.status !== undefined ? Number(init.status) : 200;
      this.statusText = init.statusText !== undefined ? String(init.statusText) : (this.status === 200 ? 'OK' : '');
      this.headers = new Headers(init.headers);
      this.url = init.url !== undefined ? String(init.url) : '';
      this.redirected = Boolean(init.redirected);
      this.type = init.type || 'default';
      this._bodyBytes = _normalizeBodyBytes(body, this.headers);
      this.bodyUsed = false;
    }
    get ok() {
      return this.status >= 200 && this.status < 300;
    }
    get body() {
      return this._bodyBytes;
    }
    _consumeBody() {
      if (this.bodyUsed) {
        return Promise.reject(new TypeError('Body has already been consumed'));
      }
      this.bodyUsed = true;
      return Promise.resolve(this._bodyBytes ? this._bodyBytes.slice() : new Uint8Array(0));
    }
    arrayBuffer() { return this._consumeBody().then((u8) => u8.buffer); }
    bytes() { return this._consumeBody(); }
    text() { return this._consumeBody().then((u8) => new TextDecoder().decode(u8)); }
    json() { return this.text().then((s) => JSON.parse(s)); }
    blob() {
      const ct = this.headers.get('content-type') || '';
      return this._consumeBody().then((u8) => new Blob([u8], { type: ct }));
    }
    clone() {
      if (this.bodyUsed) throw new TypeError('Cannot clone a Response whose body has already been used');
      return new Response(this._bodyBytes ? this._bodyBytes.slice() : null, {
        status: this.status,
        statusText: this.statusText,
        headers: this.headers,
        url: this.url,
        redirected: this.redirected,
        type: this.type,
      });
    }
    static json(data, init = {}) {
      const headers = new Headers(init.headers);
      if (!headers.has('content-type')) headers.set('content-type', 'application/json');
      return new Response(JSON.stringify(data), { ...init, headers });
    }
    static error() {
      return new Response(null, { status: 0, statusText: '', type: 'error' });
    }
    static redirect(url, status = 302) {
      const resolved = g.__keelWeb.parseUrl(String(url), locationObj.href);
      if (!resolved) throw new TypeError(`Invalid redirect URL '${url}'`);
      return new Response(null, { status, headers: { location: resolved[0] } });
    }
  }

  function _parseDataUri(uri) {
    const rest = uri.slice(5);
    const comma = rest.indexOf(',');
    if (comma < 0) throw new TypeError(`Invalid data: URI '${uri}'`);
    const meta = rest.slice(0, comma);
    const payload = rest.slice(comma + 1);
    const parts = meta ? meta.split(';') : [];
    const isBase64 = parts.length > 0 && parts[parts.length - 1].trim().toLowerCase() === 'base64';
    if (isBase64) parts.pop();
    const mime = parts.length > 0 && parts[0].trim() ? parts.join(';') : 'text/plain;charset=US-ASCII';
    const bytes = isBase64 ? _atobBytes(payload) : _utf8Encode(decodeURIComponent(payload));
    return { mime, bytes };
  }

  function fetch(input, init) {
    let req;
    try {
      req = input instanceof Request && init === undefined ? input : new Request(input, init);
    } catch (err) {
      return Promise.reject(err);
    }

    const signal = req.signal;
    if (signal && signal.aborted) {
      return Promise.reject(signal.reason !== undefined ? signal.reason : new DOMException('The operation was aborted.', 'AbortError'));
    }

    if (req.url.startsWith('data:')) {
      try {
        const { mime, bytes } = _parseDataUri(req.url);
        return Promise.resolve(new Response(bytes, {
          status: 200,
          statusText: 'OK',
          headers: { 'content-type': mime },
          url: req.url,
        }));
      } catch (err) {
        return Promise.reject(new TypeError(err.message));
      }
    }

    if (req.url.startsWith('blob:')) {
      const blob = _blobUrls ? _blobUrls.get(req.url) : null;
      if (!blob) {
        return Promise.reject(new TypeError(`Failed to fetch blob URL '${req.url}'`));
      }
      return Promise.resolve(new Response(blob._bytes.slice(), {
        status: 200,
        statusText: 'OK',
        headers: blob.type ? { 'content-type': blob.type } : {},
        url: req.url,
      }));
    }

    return new Promise((resolve, reject) => {
      let settled = false;
      let onAbort = null;
      if (signal && typeof signal.addEventListener === 'function') {
        onAbort = () => {
          if (settled) return;
          settled = true;
          reject(signal.reason !== undefined ? signal.reason : new DOMException('The operation was aborted.', 'AbortError'));
        };
        signal.addEventListener('abort', onAbort, { once: true });
      }

      try {
        const headerPairs = Array.from(req.headers.entries());
        const jobId = g.__keelWeb.fetch(req.url, req.method, headerPairs, req._bodyBytes);
        _wrapEscapePromise(jobId).then(
          (res) => {
            if (settled) return;
            settled = true;
            if (signal && onAbort) signal.removeEventListener('abort', onAbort);
            const bodyCopy = res.body ? new Uint8Array(res.body).slice() : new Uint8Array(0);
            resolve(new Response(bodyCopy, {
              status: res.status,
              statusText: res.statusText,
              headers: res.headers,
              url: res.url,
              redirected: res.redirected,
            }));
          },
          (err) => {
            if (settled) return;
            settled = true;
            if (signal && onAbort) signal.removeEventListener('abort', onAbort);
            reject(new TypeError(err && err.message ? err.message : String(err)));
          },
        );
      } catch (err) {
        if (!settled) {
          settled = true;
          if (signal && onAbort) signal.removeEventListener('abort', onAbort);
          reject(new TypeError(err && err.message ? err.message : String(err)));
        }
      }
    });
  }

  g.__keelColorScheme = _colorScheme;
  g.location = locationObj;
  g.history = historyObj;
  g.localStorage = localStorageProxy;
  g.sessionStorage = sessionStorageProxy;
  g.crypto = cryptoObj;
  g.atob = atob;
  g.btoa = btoa;
  g.structuredClone = structuredClone;
  g.fetch = fetch;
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
    supports: (...args) => {
      if (args.length === 0) return false;
      if (args.length === 1) return g.__keelWeb.cssSupports(String(args[0]));
      return g.__keelWeb.cssSupports(String(args[0]), String(args[1]));
    },
  };

  g.Blob = Blob;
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
  g.DOMMatrix = DOMMatrix;
  g.DOMMatrixReadOnly = DOMMatrixReadOnly;
  g.EventTarget = EventTarget;
  g.Event = Event;
  g.UIEvent = UIEvent;
  g.MouseEvent = MouseEvent;
  g.PointerEvent = PointerEvent;
  g.WheelEvent = WheelEvent;
  g.HashChangeEvent = HashChangeEvent;
  g.PopStateEvent = PopStateEvent;
  g.SubmitEvent = SubmitEvent;
  g.KeyboardEvent = KeyboardEvent;
  g.FocusEvent = FocusEvent;
  g.InputEvent = InputEvent;
  g.CompositionEvent = CompositionEvent;
  g.CustomEvent = CustomEvent;
  g.AbortController = AbortController;
  g.AbortSignal = AbortSignal;
  g.NodeFilter = NodeFilter;
  g.TreeWalker = TreeWalker;
  g.NodeIterator = NodeIterator;
  g.Range = Range;
  g.DOMParser = DOMParser;
  g.DOMImplementation = DOMImplementation;
  g.DocumentType = DocumentType;
  g.TextEncoder = TextEncoder;
  g.TextDecoder = TextDecoder;
  g.URL = URL;
  g.URLSearchParams = URLSearchParams;
  g.Storage = Storage;
  g.History = History;
  g.Headers = Headers;
  g.FormData = FormData;
  g.Request = Request;
  g.Response = Response;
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
  g.Image = Image;
  g.HTMLCanvasElement = HTMLCanvasElement;
  g.CanvasRenderingContext2D = CanvasRenderingContext2D;
  g.Path2D = Path2D;
  g.ImageData = ImageData;
  g.CanvasGradient = CanvasGradient;
  g.CanvasPattern = CanvasPattern;
  g.TextMetrics = TextMetrics;
  g.HTMLStyleElement = HTMLStyleElement;
  g.CSSStyleSheet = CSSStyleSheet;
  g.CSSRule = CSSRule;
  g.CSSRuleList = CSSRuleList;
  g.HTMLMediaElement = HTMLMediaElement;
  g.HTMLVideoElement = HTMLVideoElement;
  g.HTMLAudioElement = HTMLAudioElement;
  g.Audio = Audio;
  g.HTMLIFrameElement = HTMLIFrameElement;
  g.HTMLDialogElement = HTMLDialogElement;
  g.HTMLTemplateElement = HTMLTemplateElement;
  g.SVGElement = SVGElement;
  g.SVGSVGElement = SVGSVGElement;
  g.ShadowRoot = ShadowRoot;
  g.Window = Window;
  g.Document = Document;
  g.HTMLDocument = HTMLDocument;
  g.XMLDocument = XMLDocument;
  g.Attr = Attr;
  g.NamedNodeMap = NamedNodeMap;
  g.NodeList = NodeList;
  g.HTMLCollection = HTMLCollection;
  g.DOMException = DOMException;
  g.MessageChannel = MessageChannel;
  g.MessagePort = MessagePort;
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
    _activeNodeIterators = new Set();
    _imeComposing = false;
    _imeTarget = null;
    _colorScheme = 'light';
    g.__keelColorScheme = 'light';
    _mediaQueries = new Set();
    _mediaQueryPins = new Set();
    _windowProxies = new Map();
    _blobUrls = new Map();
    _localStorageMap = new Map();
    _sessionStorageMap = new Map();
    _locationParts = DEFAULT_LOCATION_PARTS.slice();
    _historyEntries = [{ url: _locationParts[0], state: null }];
    _historyIndex = 0;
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

    doc = new HTMLDocument(docId, htmlId, headId, bodyId);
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

  function _setNativeCheckedAttr(el, checked) {
    if (!el || el._id < 0) return;
    if (checked) g.__keel.setAttribute(el._id, 'checked', '');
    else g.__keel.removeAttribute(el._id, 'checked');
  }

  function _findRadioGroup(radio) {
    const name = radio.getAttribute('name');
    if (!name) return [radio];
    const form = _findAssociatedForm(radio);
    const root = form || (doc ? doc.documentElement : null);
    if (!root) return [radio];
    const all = root.querySelectorAll('input[type="radio"]');
    const group = [];
    for (let i = 0; i < all.length; i++) {
      const r = all[i];
      if (r.getAttribute('name') === name && _findAssociatedForm(r) === form) {
        group.push(r);
      }
    }
    return group;
  }

  function _findSubmitControl(target) {
    let cur = target;
    while (cur && cur.nodeType === 1) {
      if (cur.localName === 'button') {
        const rawType = cur.getAttribute('type');
        const t = (rawType === null || rawType === '') ? 'submit' : rawType.toLowerCase();
        if (t === 'submit' || t === 'reset') return { el: cur, kind: t };
        return null;
      }
      if (cur.localName === 'input') {
        const t = cur.type;
        if (t === 'submit' || t === 'image') return { el: cur, kind: 'submit' };
        if (t === 'reset') return { el: cur, kind: 'reset' };
        return null;
      }
      cur = cur.parentElement;
    }
    return null;
  }

  function _dispatchClickWithActivation(target, clickEv) {
    if (!target || target.nodeType !== 1) {
      if (target && typeof target.dispatchEvent === 'function') target.dispatchEvent(clickEv);
      return;
    }
    if (target.disabled) return;

    // Pre-click activation behavior for checkbox & radio (HTML spec + React _valueTracker compatible).
    // Mutating the native checked attribute BEFORE dispatching `click` lets React's Click/ChangeEventPlugin
    // observe the new `target.checked` value against its `_valueTracker` and fire `onChange`!
    const isCheckbox = target.localName === 'input' && target.type === 'checkbox';
    const isRadio = target.localName === 'input' && target.type === 'radio';

    let prevChecked = false;
    let prevCheckedRadios = null;
    if (isCheckbox) {
      prevChecked = target.hasAttribute('checked');
      _setNativeCheckedAttr(target, !prevChecked);
    } else if (isRadio) {
      prevChecked = target.hasAttribute('checked');
      if (!prevChecked) {
        const group = _findRadioGroup(target);
        prevCheckedRadios = [];
        for (let i = 0; i < group.length; i++) {
          if (group[i] !== target && group[i].hasAttribute('checked')) {
            prevCheckedRadios.push(group[i]);
            _setNativeCheckedAttr(group[i], false);
          }
        }
        _setNativeCheckedAttr(target, true);
      }
    }

    target.dispatchEvent(clickEv);

    if (clickEv.defaultPrevented) {
      if (isCheckbox) {
        _setNativeCheckedAttr(target, prevChecked);
      } else if (isRadio && !prevChecked) {
        _setNativeCheckedAttr(target, false);
        if (prevCheckedRadios) {
          for (let i = 0; i < prevCheckedRadios.length; i++) {
            _setNativeCheckedAttr(prevCheckedRadios[i], true);
          }
        }
      }
      return;
    }

    if (isCheckbox) {
      target.dispatchEvent(new Event('input', { bubbles: true, cancelable: false, composed: true, isTrusted: true }));
      target.dispatchEvent(new Event('change', { bubbles: true, cancelable: false, isTrusted: true }));
      return;
    }

    if (isRadio) {
      if (!prevChecked) {
        target.dispatchEvent(new Event('input', { bubbles: true, cancelable: false, composed: true, isTrusted: true }));
        target.dispatchEvent(new Event('change', { bubbles: true, cancelable: false, isTrusted: true }));
      }
      return;
    }

    _runClickDefaultAction(target, clickEv);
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
      return;
    }

    // Implicit <form> submission / reset for <button> & <input type="submit"|"image"|"reset">
    const ctrl = _findSubmitControl(target);
    if (ctrl && !ctrl.el.disabled) {
      const form = _findAssociatedForm(ctrl.el);
      if (form) {
        if (ctrl.kind === 'submit') {
          form.requestSubmit(ctrl.el);
        } else if (ctrl.kind === 'reset') {
          form.reset();
        }
      }
      return;
    }

    // <label> activation forwarding to its labeled control
    const label = target.closest('label');
    if (label && label !== target.closest('input, button, select, textarea')) {
      const labeled = label.control;
      if (labeled && labeled !== target && !labeled.disabled && typeof labeled.click === 'function') {
        labeled.click();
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
    if (type === 'click') {
      _dispatchClickWithActivation(target, ev);
      return !ev.defaultPrevented;
    }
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
      _dispatchClickWithActivation(target, clickEv);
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
      } else if (key === ' ' && target.nodeType === 1 && target.localName === 'input' && (target.type === 'checkbox' || target.type === 'radio')) {
        target.click();
      } else if (key === 'Enter' && target.nodeType === 1 && target.localName === 'input' && !ctrl && !meta && !alt) {
        const form = _findAssociatedForm(target);
        if (form) {
          const candidates = form.querySelectorAll('button, input');
          let defaultSubmitter = null;
          for (let i = 0; i < candidates.length; i++) {
            const c = candidates[i];
            if (c.disabled) continue;
            if (c.localName === 'button') {
              const rawType = c.getAttribute('type');
              const t = (rawType === null || rawType === '') ? 'submit' : rawType.toLowerCase();
              if (t === 'submit') { defaultSubmitter = c; break; }
            } else if (c.localName === 'input' && (c.type === 'submit' || c.type === 'image')) {
              defaultSubmitter = c; break;
            }
          }
          form.requestSubmit(defaultSubmitter);
        }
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

  // ---- WebGPU (navigator.gpu -> wgpu 30 Direct Bridge) ----
  const GPUBufferUsage = Object.freeze({
    MAP_READ: 0x0001,
    MAP_WRITE: 0x0002,
    COPY_SRC: 0x0004,
    COPY_DST: 0x0008,
    INDEX: 0x0010,
    VERTEX: 0x0020,
    UNIFORM: 0x0040,
    STORAGE: 0x0080,
    INDIRECT: 0x0100,
    QUERY_RESOLVE: 0x0200,
  });

  const GPUTextureUsage = Object.freeze({
    COPY_SRC: 0x01,
    COPY_DST: 0x02,
    TEXTURE_BINDING: 0x04,
    STORAGE_BINDING: 0x08,
    RENDER_ATTACHMENT: 0x10,
  });

  const GPUShaderStage = Object.freeze({
    VERTEX: 0x1,
    FRAGMENT: 0x2,
    COMPUTE: 0x4,
  });

  const GPUMapMode = Object.freeze({
    READ: 0x0001,
    WRITE: 0x0002,
  });

  const GPUColorWrite = Object.freeze({
    RED: 0x1,
    GREEN: 0x2,
    BLUE: 0x4,
    ALPHA: 0x8,
    ALL: 0xf,
  });

  class GPUError {
    constructor(message) {
      this.message = String(message ?? '');
    }
  }
  class GPUValidationError extends GPUError {}
  class GPUOutOfMemoryError extends GPUError {}
  class GPUInternalError extends GPUError {}

  class GPUAdapterInfo {
    constructor(raw) {
      this.vendor = raw?.vendor ?? '';
      this.architecture = raw?.architecture ?? '';
      this.device = raw?.device ?? '';
      this.description = raw?.description ?? '';
    }
  }

  class GPUBuffer {
    constructor(id, desc) {
      this._id = id;
      this._kind = 'buffer';
      this.label = desc?.label ?? '';
      this.size = Number(desc?.size ?? 0);
      this.usage = Number(desc?.usage ?? 0);
      this.mapState = desc?.mappedAtCreation ? 'mapped' : 'unmapped';
    }
    getMappedRange(offset = 0, size) {
      return g.__keelGpu.bufferGetMappedRange(this._id, offset, size);
    }
    mapAsync(mode, offset = 0, size) {
      this.mapState = 'pending';
      try {
        g.__keelGpu.bufferMapAsync(this._id, mode, offset, size);
        this.mapState = 'mapped';
        return Promise.resolve();
      } catch (err) {
        this.mapState = 'unmapped';
        return Promise.reject(err);
      }
    }
    unmap() {
      g.__keelGpu.bufferUnmap(this._id);
      this.mapState = 'unmapped';
    }
    destroy() {
      this.mapState = 'unmapped';
      g.__keelGpu.bufferDestroy(this._id);
    }
  }

  class GPUTextureView {
    constructor(id, label = '') {
      this._id = id;
      this._kind = 'textureView';
      this.label = label;
    }
  }

  class GPUTexture {
    constructor(id, desc) {
      this._id = id;
      this._kind = 'texture';
      this.label = desc?.label ?? '';
      const sz = desc?.size;
      if (Array.isArray(sz)) {
        this.width = Number(sz[0] ?? 1);
        this.height = Number(sz[1] ?? 1);
        this.depthOrArrayLayers = Number(sz[2] ?? 1);
      } else if (sz && typeof sz === 'object') {
        this.width = Number(sz.width ?? 1);
        this.height = Number(sz.height ?? 1);
        this.depthOrArrayLayers = Number(sz.depthOrArrayLayers ?? 1);
      } else {
        this.width = Number(desc?.width ?? 1);
        this.height = Number(desc?.height ?? 1);
        this.depthOrArrayLayers = Number(desc?.depthOrArrayLayers ?? 1);
      }
      this.mipLevelCount = Number(desc?.mipLevelCount ?? 1);
      this.sampleCount = Number(desc?.sampleCount ?? 1);
      this.dimension = desc?.dimension ?? '2d';
      this.format = desc?.format ?? 'rgba8unorm';
      this.usage = Number(desc?.usage ?? 0);
    }
    createView(desc) {
      const viewId = g.__keelGpu.textureCreateView(this._id, desc);
      return new GPUTextureView(viewId, desc?.label ?? '');
    }
    destroy() {
      g.__keelGpu.textureDestroy(this._id);
    }
  }

  class GPUSampler {
    constructor(id, label = '') {
      this._id = id;
      this._kind = 'sampler';
      this.label = label;
    }
  }

  class GPUShaderModule {
    constructor(id, label = '') {
      this._id = id;
      this._kind = 'shaderModule';
      this.label = label;
    }
    getCompilationInfo() {
      return Promise.resolve({ messages: [] });
    }
  }

  class GPUBindGroupLayout {
    constructor(id, label = '') {
      this._id = id;
      this._kind = 'bindGroupLayout';
      this.label = label;
    }
  }

  class GPUBindGroup {
    constructor(id, label = '') {
      this._id = id;
      this._kind = 'bindGroup';
      this.label = label;
    }
  }

  class GPUPipelineLayout {
    constructor(id, label = '') {
      this._id = id;
      this._kind = 'pipelineLayout';
      this.label = label;
    }
  }

  class GPURenderPipeline {
    constructor(id, label = '') {
      this._id = id;
      this._kind = 'renderPipeline';
      this.label = label;
    }
    getBindGroupLayout(index) {
      const bglId = g.__keelGpu.renderPipelineGetBindGroupLayout(this._id, index);
      return new GPUBindGroupLayout(bglId);
    }
  }

  class GPUComputePipeline {
    constructor(id, label = '') {
      this._id = id;
      this._kind = 'computePipeline';
      this.label = label;
    }
    getBindGroupLayout(index) {
      const bglId = g.__keelGpu.computePipelineGetBindGroupLayout(this._id, index);
      return new GPUBindGroupLayout(bglId);
    }
  }

  class GPUQuerySet {
    constructor(id, desc) {
      this._id = id;
      this._kind = 'querySet';
      this.label = desc?.label ?? '';
      this.type = desc?.type ?? 'occlusion';
      this.count = Number(desc?.count ?? 1);
    }
    destroy() {
      g.__keelGpu.querySetDestroy(this._id);
    }
  }

  class GPURenderBundle {
    constructor(id, label = '') {
      this._id = id;
      this._kind = 'renderBundle';
      this.label = label;
    }
  }

  class GPURenderBundleEncoder {
    constructor(id, label = '') {
      this._id = id;
      this._kind = 'renderBundleEncoder';
      this.label = label;
    }
    setPipeline(pipeline) {
      g.__keelGpu.renderBundleEncoderCmd(this._id, 'setPipeline', pipeline);
    }
    setBindGroup(index, bindGroup, dynamicOffsets, dynamicOffsetsDataStart, dynamicOffsetsDataLength) {
      g.__keelGpu.renderBundleEncoderCmd(
        this._id,
        'setBindGroup',
        index,
        bindGroup,
        dynamicOffsets,
        dynamicOffsetsDataStart,
        dynamicOffsetsDataLength,
      );
    }
    setVertexBuffer(slot, buffer, offset = 0, size) {
      g.__keelGpu.renderBundleEncoderCmd(this._id, 'setVertexBuffer', slot, buffer, offset, size);
    }
    setIndexBuffer(buffer, indexFormat, offset = 0, size) {
      g.__keelGpu.renderBundleEncoderCmd(this._id, 'setIndexBuffer', buffer, indexFormat, offset, size);
    }
    draw(vertexCount, instanceCount = 1, firstVertex = 0, firstInstance = 0) {
      g.__keelGpu.renderBundleEncoderCmd(this._id, 'draw', vertexCount, instanceCount, firstVertex, firstInstance);
    }
    drawIndexed(indexCount, instanceCount = 1, firstIndex = 0, baseVertex = 0, firstInstance = 0) {
      g.__keelGpu.renderBundleEncoderCmd(
        this._id,
        'drawIndexed',
        indexCount,
        instanceCount,
        firstIndex,
        baseVertex,
        firstInstance,
      );
    }
    drawIndirect(indirectBuffer, indirectOffset = 0) {
      g.__keelGpu.renderBundleEncoderCmd(this._id, 'drawIndirect', indirectBuffer, indirectOffset);
    }
    drawIndexedIndirect(indirectBuffer, indirectOffset = 0) {
      g.__keelGpu.renderBundleEncoderCmd(this._id, 'drawIndexedIndirect', indirectBuffer, indirectOffset);
    }
    pushDebugGroup() {}
    popDebugGroup() {}
    insertDebugMarker() {}
    finish(desc) {
      const id = g.__keelGpu.renderBundleEncoderFinish(this._id, desc);
      return new GPURenderBundle(id, desc?.label ?? '');
    }
  }

  class GPUCommandBuffer {
    constructor(id, label = '') {
      this._id = id;
      this._kind = 'commandBuffer';
      this.label = label;
    }
  }

  class GPURenderPassEncoder {
    constructor(id, label = '') {
      this._id = id;
      this._kind = 'renderPassEncoder';
      this.label = label;
    }
    setPipeline(pipeline) {
      g.__keelGpu.renderPassCmd(this._id, 'setPipeline', pipeline);
    }
    setBindGroup(index, bindGroup, dynamicOffsets, dynamicOffsetsDataStart, dynamicOffsetsDataLength) {
      g.__keelGpu.renderPassCmd(
        this._id,
        'setBindGroup',
        index,
        bindGroup,
        dynamicOffsets,
        dynamicOffsetsDataStart,
        dynamicOffsetsDataLength,
      );
    }
    setVertexBuffer(slot, buffer, offset = 0, size) {
      g.__keelGpu.renderPassCmd(this._id, 'setVertexBuffer', slot, buffer, offset, size);
    }
    setIndexBuffer(buffer, indexFormat, offset = 0, size) {
      g.__keelGpu.renderPassCmd(this._id, 'setIndexBuffer', buffer, indexFormat, offset, size);
    }
    setViewport(x, y, width, height, minDepth = 0, maxDepth = 1) {
      g.__keelGpu.renderPassCmd(this._id, 'setViewport', x, y, width, height, minDepth, maxDepth);
    }
    setScissorRect(x, y, width, height) {
      g.__keelGpu.renderPassCmd(this._id, 'setScissorRect', x, y, width, height);
    }
    setBlendConstant(color) {
      g.__keelGpu.renderPassCmd(this._id, 'setBlendConstant', color);
    }
    setStencilReference(reference) {
      g.__keelGpu.renderPassCmd(this._id, 'setStencilReference', reference);
    }
    draw(vertexCount, instanceCount = 1, firstVertex = 0, firstInstance = 0) {
      g.__keelGpu.renderPassCmd(this._id, 'draw', vertexCount, instanceCount, firstVertex, firstInstance);
    }
    drawIndexed(indexCount, instanceCount = 1, firstIndex = 0, baseVertex = 0, firstInstance = 0) {
      g.__keelGpu.renderPassCmd(
        this._id,
        'drawIndexed',
        indexCount,
        instanceCount,
        firstIndex,
        baseVertex,
        firstInstance,
      );
    }
    drawIndirect(indirectBuffer, indirectOffset = 0) {
      g.__keelGpu.renderPassCmd(this._id, 'drawIndirect', indirectBuffer, indirectOffset);
    }
    drawIndexedIndirect(indirectBuffer, indirectOffset = 0) {
      g.__keelGpu.renderPassCmd(this._id, 'drawIndexedIndirect', indirectBuffer, indirectOffset);
    }
    executeBundles(bundles) {
      g.__keelGpu.renderPassCmd(this._id, 'executeBundles', bundles);
    }
    beginOcclusionQuery(queryIndex) {
      g.__keelGpu.renderPassCmd(this._id, 'beginOcclusionQuery', queryIndex);
    }
    endOcclusionQuery() {
      g.__keelGpu.renderPassCmd(this._id, 'endOcclusionQuery');
    }
    pushDebugGroup() {}
    popDebugGroup() {}
    insertDebugMarker() {}
    end() {
      g.__keelGpu.renderPassCmd(this._id, 'end');
    }
  }

  class GPUComputePassEncoder {
    constructor(id, label = '') {
      this._id = id;
      this._kind = 'computePassEncoder';
      this.label = label;
    }
    setPipeline(pipeline) {
      g.__keelGpu.computePassCmd(this._id, 'setPipeline', pipeline);
    }
    setBindGroup(index, bindGroup, dynamicOffsets, dynamicOffsetsDataStart, dynamicOffsetsDataLength) {
      g.__keelGpu.computePassCmd(
        this._id,
        'setBindGroup',
        index,
        bindGroup,
        dynamicOffsets,
        dynamicOffsetsDataStart,
        dynamicOffsetsDataLength,
      );
    }
    dispatchWorkgroups(x, y = 1, z = 1) {
      g.__keelGpu.computePassCmd(this._id, 'dispatchWorkgroups', x, y, z);
    }
    dispatchWorkgroupsIndirect(indirectBuffer, indirectOffset = 0) {
      g.__keelGpu.computePassCmd(this._id, 'dispatchWorkgroupsIndirect', indirectBuffer, indirectOffset);
    }
    pushDebugGroup() {}
    popDebugGroup() {}
    insertDebugMarker() {}
    end() {
      g.__keelGpu.computePassCmd(this._id, 'end');
    }
  }

  class GPUCommandEncoder {
    constructor(id, label = '') {
      this._id = id;
      this._kind = 'commandEncoder';
      this.label = label;
    }
    beginRenderPass(desc) {
      const passId = g.__keelGpu.commandEncoderBeginRenderPass(this._id, desc);
      return new GPURenderPassEncoder(passId, desc?.label ?? '');
    }
    beginComputePass(desc) {
      const passId = g.__keelGpu.commandEncoderBeginComputePass(this._id, desc);
      return new GPUComputePassEncoder(passId, desc?.label ?? '');
    }
    copyBufferToBuffer(source, sourceOffset, destination, destinationOffset, size) {
      g.__keelGpu.commandEncoderCopyBufferToBuffer(
        this._id,
        source,
        sourceOffset,
        destination,
        destinationOffset,
        size,
      );
    }
    copyBufferToTexture(source, destination, copySize) {
      g.__keelGpu.commandEncoderCopyBufferToTexture(this._id, source, destination, copySize);
    }
    copyTextureToBuffer(source, destination, copySize) {
      g.__keelGpu.commandEncoderCopyTextureToBuffer(this._id, source, destination, copySize);
    }
    copyTextureToTexture(source, destination, copySize) {
      g.__keelGpu.commandEncoderCopyTextureToTexture(this._id, source, destination, copySize);
    }
    clearBuffer(buffer, offset = 0, size) {
      g.__keelGpu.commandEncoderClearBuffer(this._id, buffer, offset, size);
    }
    resolveQuerySet(querySet, firstQuery, queryCount, destination, destinationOffset) {
      g.__keelGpu.commandEncoderResolveQuerySet(
        this._id,
        querySet,
        firstQuery,
        queryCount,
        destination,
        destinationOffset,
      );
    }
    pushDebugGroup() {}
    popDebugGroup() {}
    insertDebugMarker() {}
    finish(desc) {
      const cbId = g.__keelGpu.commandEncoderFinish(this._id);
      return new GPUCommandBuffer(cbId, desc?.label ?? '');
    }
  }

  class GPUQueue {
    constructor() {
      this.label = '';
    }
    writeBuffer(buffer, bufferOffset, data, dataOffset, size) {
      g.__keelGpu.queueWriteBuffer(buffer, bufferOffset, data, dataOffset, size);
    }
    writeTexture(destination, data, dataLayout, size) {
      g.__keelGpu.queueWriteTexture(destination, data, dataLayout, size);
    }
    copyExternalImageToTexture(source, destination, copySize) {
      const src = source?.source;
      if (!src || !destination) return;
      const origin = source?.origin;
      const ox = Array.isArray(origin)
        ? Math.max(0, Math.trunc(Number(origin[0]) || 0))
        : Math.max(0, Math.trunc(Number(origin?.x) || 0));
      const oy = Array.isArray(origin)
        ? Math.max(0, Math.trunc(Number(origin[1]) || 0))
        : Math.max(0, Math.trunc(Number(origin?.y) || 0));
      const flipY = Boolean(source?.flipY);
      const premul = Boolean(destination?.premultipliedAlpha);

      const isCanvas = src instanceof HTMLCanvasElement || (src.nodeType === 1 && src.localName === 'canvas');
      const isImage = src instanceof HTMLImageElement || (src.nodeType === 1 && src.localName === 'img');
      const srcW = isImage
        ? (src.naturalWidth || src.width || 0)
        : (src.width || 0);
      const srcH = isImage
        ? (src.naturalHeight || src.height || 0)
        : (src.height || 0);

      let w;
      let h;
      if (Array.isArray(copySize)) {
        w = copySize[0] !== undefined ? Math.trunc(Number(copySize[0]) || 0) : srcW;
        h = copySize[1] !== undefined
          ? Math.trunc(Number(copySize[1]) || 0)
          : (copySize.length === 1 ? 1 : srcH);
      } else if (copySize && typeof copySize === 'object') {
        w = copySize.width !== undefined ? Math.trunc(Number(copySize.width) || 0) : srcW;
        h = copySize.height !== undefined ? Math.trunc(Number(copySize.height) || 0) : (copySize.width !== undefined ? 1 : srcH);
      } else {
        w = srcW;
        h = srcH;
      }
      if (w <= 0 || h <= 0) return;

      if (isCanvas && src._id >= 0) {
        g.__keelGpu.queueCopyExternalImageToTexture(0, src._id, srcW, srcH, ox, oy, flipY, premul, destination, w, h);
        return;
      }
      if (isImage) {
        const imgSrc = src.src || (typeof src.getAttribute === 'function' ? src.getAttribute('src') : '') || '';
        if (!imgSrc) return;
        if (imgSrc.startsWith('blob:') && _blobUrls && _blobUrls.has(imgSrc)) {
          const blob = _blobUrls.get(imgSrc);
          if (blob && blob._bytes) {
            g.__keelGpu.queueCopyExternalImageToTexture(2, blob._bytes, srcW, srcH, ox, oy, flipY, premul, destination, w, h);
            return;
          }
        }
        g.__keelGpu.queueCopyExternalImageToTexture(1, imgSrc, srcW, srcH, ox, oy, flipY, premul, destination, w, h);
        return;
      }
      if (src.data && (ArrayBuffer.isView(src.data) || src.data instanceof ArrayBuffer)) {
        g.__keelGpu.queueCopyExternalImageToTexture(3, src.data, srcW || w, srcH || h, ox, oy, flipY, premul, destination, w, h);
      }
    }
    submit(commandBuffers) {
      g.__keelGpu.queueSubmit(commandBuffers || []);
    }
    onSubmittedWorkDone() {
      g.__keelGpu.queueOnSubmittedWorkDone();
      return Promise.resolve();
    }
  }

  class GPUDevice extends EventTarget {
    constructor(raw) {
      super();
      this.label = '';
      this.features = new Set(raw?.features || []);
      this.limits = raw?.limits || {};
      this.queue = new GPUQueue();
      this.onuncapturederror = null;
      this._lostResolve = null;
      this.lost = new Promise((resolve) => {
        this._lostResolve = resolve;
      });
    }
    destroy() {
      g.__keelGpu.deviceDestroy();
      if (this._lostResolve) {
        const r = this._lostResolve;
        this._lostResolve = null;
        r({ reason: 'destroyed', message: 'Device destroyed' });
      }
    }
    pushErrorScope(filter) {
      g.__keelGpu.devicePushErrorScope(String(filter ?? 'validation'));
    }
    popErrorScope() {
      const err = g.__keelGpu.devicePopErrorScope();
      if (!err) return Promise.resolve(null);
      if (err.type === 'out-of-memory') return Promise.resolve(new GPUOutOfMemoryError(err.message));
      if (err.type === 'internal') return Promise.resolve(new GPUInternalError(err.message));
      return Promise.resolve(new GPUValidationError(err.message));
    }
    createBuffer(desc) {
      const id = g.__keelGpu.createBuffer(desc);
      return new GPUBuffer(id, desc);
    }
    createTexture(desc) {
      const id = g.__keelGpu.createTexture(desc);
      return new GPUTexture(id, desc);
    }
    createSampler(desc) {
      const id = g.__keelGpu.createSampler(desc);
      return new GPUSampler(id, desc?.label ?? '');
    }
    createShaderModule(desc) {
      const id = g.__keelGpu.createShaderModule(desc);
      return new GPUShaderModule(id, desc?.label ?? '');
    }
    createBindGroupLayout(desc) {
      const id = g.__keelGpu.createBindGroupLayout(desc);
      return new GPUBindGroupLayout(id, desc?.label ?? '');
    }
    createBindGroup(desc) {
      const id = g.__keelGpu.createBindGroup(desc);
      return new GPUBindGroup(id, desc?.label ?? '');
    }
    createPipelineLayout(desc) {
      const id = g.__keelGpu.createPipelineLayout(desc);
      return new GPUPipelineLayout(id, desc?.label ?? '');
    }
    createRenderPipeline(desc) {
      const id = g.__keelGpu.createRenderPipeline(desc);
      return new GPURenderPipeline(id, desc?.label ?? '');
    }
    createRenderPipelineAsync(desc) {
      try {
        return Promise.resolve(this.createRenderPipeline(desc));
      } catch (err) {
        return Promise.reject(err);
      }
    }
    createComputePipeline(desc) {
      const id = g.__keelGpu.createComputePipeline(desc);
      return new GPUComputePipeline(id, desc?.label ?? '');
    }
    createComputePipelineAsync(desc) {
      try {
        return Promise.resolve(this.createComputePipeline(desc));
      } catch (err) {
        return Promise.reject(err);
      }
    }
    createCommandEncoder(desc) {
      const id = g.__keelGpu.createCommandEncoder(desc);
      return new GPUCommandEncoder(id, desc?.label ?? '');
    }
    createRenderBundleEncoder(desc) {
      const id = g.__keelGpu.createRenderBundleEncoder(desc);
      return new GPURenderBundleEncoder(id, desc?.label ?? '');
    }
    createQuerySet(desc) {
      const id = g.__keelGpu.createQuerySet(desc);
      return new GPUQuerySet(id, desc);
    }
    importExternalTexture() {
      throw new Error('GPUDevice.importExternalTexture is not supported');
    }
  }

  class GPUAdapter {
    constructor(raw) {
      this.features = new Set(raw?.features || []);
      this.limits = raw?.limits || {};
      this.info = new GPUAdapterInfo(raw?.info);
      this.isFallbackAdapter = Boolean(raw?.isFallbackAdapter);
    }
    requestAdapterInfo() {
      return Promise.resolve(this.info);
    }
    requestDevice(desc) {
      try {
        const raw = g.__keelGpu.requestDevice(desc);
        return Promise.resolve(new GPUDevice(raw));
      } catch (err) {
        return Promise.reject(err);
      }
    }
  }

  class GPUCanvasContext {
    constructor(canvas) {
      this.canvas = canvas;
      this._config = null;
    }
    configure(config) {
      this._config = Object.assign(
        {
          format: g.__keelGpu.getPreferredCanvasFormat(),
          usage: GPUTextureUsage.RENDER_ATTACHMENT,
          alphaMode: 'opaque',
        },
        config || {},
      );
      const w = Math.max(1, Number(this.canvas.width) || 300);
      const h = Math.max(1, Number(this.canvas.height) || 150);
      g.__keelGpu.canvasConfigure(this.canvas._id, w, h, this._config);
    }
    unconfigure() {
      this._config = null;
      g.__keelGpu.canvasUnconfigure(this.canvas._id);
    }
    getConfiguration() {
      return this._config ? Object.assign({}, this._config) : null;
    }
    getCurrentTexture() {
      const w = Math.max(1, Number(this.canvas.width) || 300);
      const h = Math.max(1, Number(this.canvas.height) || 150);
      const info = g.__keelGpu.canvasGetCurrentTexture(this.canvas._id, w, h);
      return new GPUTexture(info.textureId, {
        width: info.width,
        height: info.height,
        depthOrArrayLayers: 1,
        mipLevelCount: 1,
        sampleCount: 1,
        dimension: '2d',
        format: info.format,
        usage: info.usage,
      });
    }
  }

  class GPU {
    constructor() {
      this.wgslLanguageFeatures = new Set();
    }
    getPreferredCanvasFormat() {
      return g.__keelGpu.getPreferredCanvasFormat();
    }
    requestAdapter(options) {
      try {
        const raw = g.__keelGpu.requestAdapter(options);
        if (!raw) return Promise.resolve(null);
        return Promise.resolve(new GPUAdapter(raw));
      } catch (err) {
        return Promise.reject(err);
      }
    }
  }

  const _webgpuCanvasContexts = new WeakMap();
  g.__keelGetWebGpuContext = (canvas) => {
    let ctx = _webgpuCanvasContexts.get(canvas);
    if (!ctx) {
      ctx = new GPUCanvasContext(canvas);
      _webgpuCanvasContexts.set(canvas, ctx);
    }
    return ctx;
  };

  g.GPUBufferUsage = GPUBufferUsage;
  g.GPUTextureUsage = GPUTextureUsage;
  g.GPUShaderStage = GPUShaderStage;
  g.GPUMapMode = GPUMapMode;
  g.GPUColorWrite = GPUColorWrite;
  g.GPUError = GPUError;
  g.GPUValidationError = GPUValidationError;
  g.GPUOutOfMemoryError = GPUOutOfMemoryError;
  g.GPUInternalError = GPUInternalError;
  g.GPU = GPU;
  g.GPUAdapter = GPUAdapter;
  g.GPUAdapterInfo = GPUAdapterInfo;
  g.GPUDevice = GPUDevice;
  g.GPUQueue = GPUQueue;
  g.GPUBuffer = GPUBuffer;
  g.GPUTexture = GPUTexture;
  g.GPUTextureView = GPUTextureView;
  g.GPUSampler = GPUSampler;
  g.GPUShaderModule = GPUShaderModule;
  g.GPUBindGroupLayout = GPUBindGroupLayout;
  g.GPUBindGroup = GPUBindGroup;
  g.GPUPipelineLayout = GPUPipelineLayout;
  g.GPURenderPipeline = GPURenderPipeline;
  g.GPUComputePipeline = GPUComputePipeline;
  g.GPUQuerySet = GPUQuerySet;
  g.GPURenderBundle = GPURenderBundle;
  g.GPURenderBundleEncoder = GPURenderBundleEncoder;
  g.GPUCommandEncoder = GPUCommandEncoder;
  g.GPURenderPassEncoder = GPURenderPassEncoder;
  g.GPUComputePassEncoder = GPUComputePassEncoder;
  g.GPUCommandBuffer = GPUCommandBuffer;
  g.GPUCanvasContext = GPUCanvasContext;

  if (g.navigator && typeof g.navigator === 'object') {
    g.navigator.gpu = new GPU();
  }
})(globalThis);
