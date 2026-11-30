// Keel Compile-Time AOT Fast Path Runtime (V8 Snapshot-Safe)
// Provides fine-grained signals, zero-wrapper template mounting, and React Dual-Path `AotIsland`.
(function initKeelAotRuntime(g) {
  'use strict';

  const OP = Object.freeze({
    OPEN_EL: 1,
    CLOSE_EL: 2,
    TEXT: 3,
    COMMENT: 4,
  });

  const INVALID_ID = 0xffffffff;

  let _currentEffect = null;
  let _batchDepth = 0;
  const _pendingEffects = new Set();

  function _cleanupDeps(effect) {
    const deps = effect.deps;
    if (deps.length > 0) {
      for (let i = 0; i < deps.length; i++) {
        deps[i].delete(effect);
      }
      deps.length = 0;
    }
    if (effect.cleanup) {
      const fn = effect.cleanup;
      effect.cleanup = null;
      fn();
    }
  }

  function _runEffect(effect) {
    if (effect.disposed) return;
    _cleanupDeps(effect);
    const prev = _currentEffect;
    _currentEffect = effect;
    try {
      const ret = effect.fn();
      if (typeof ret === 'function') {
        effect.cleanup = ret;
      }
    } finally {
      _currentEffect = prev;
    }
  }

  function _flushPending() {
    while (_pendingEffects.size > 0) {
      const batchList = Array.from(_pendingEffects);
      _pendingEffects.clear();
      for (let i = 0; i < batchList.length; i++) {
        _runEffect(batchList[i]);
      }
    }
  }

  function createSignal(initialValue) {
    let value = initialValue;
    const subs = new Set();

    function get() {
      if (_currentEffect !== null && !subs.has(_currentEffect)) {
        subs.add(_currentEffect);
        _currentEffect.deps.push(subs);
      }
      return value;
    }

    function set(next) {
      const resolved = typeof next === 'function' ? next(value) : next;
      if (Object.is(resolved, value)) return resolved;
      value = resolved;
      if (subs.size === 0) return resolved;
      if (_batchDepth > 0) {
        for (const eff of subs) {
          _pendingEffects.add(eff);
        }
      } else {
        const snapshot = Array.from(subs);
        for (let i = 0; i < snapshot.length; i++) {
          _runEffect(snapshot[i]);
        }
      }
      return resolved;
    }

    return [get, set];
  }

  function createEffect(fn) {
    const effect = {
      fn,
      deps: [],
      cleanup: null,
      disposed: false,
    };
    _runEffect(effect);
    return function dispose() {
      if (effect.disposed) return;
      effect.disposed = true;
      _pendingEffects.delete(effect);
      _cleanupDeps(effect);
    };
  }

  function batch(fn) {
    _batchDepth++;
    try {
      return fn();
    } finally {
      _batchDepth--;
      if (_batchDepth === 0) {
        _flushPending();
      }
    }
  }

  function slotElement(instanceId, slotIdx) {
    const nid = g.__keelAot.slotNodeId(instanceId, slotIdx);
    if (nid === INVALID_ID || nid === undefined) return null;
    return typeof g.__keelWrapNode === 'function' ? g.__keelWrapNode(nid) : null;
  }

  function mountAot(parentEl, templateId, bindFn) {
    const aot = g.__keelAot;
    const parentId = typeof parentEl === 'number'
      ? parentEl
      : (parentEl && typeof parentEl._id === 'number' ? parentEl._id : -1);
    if (parentId < 0) {
      throw new TypeError('mountAot: invalid parent element or NodeId');
    }

    const instanceId = aot.instantiate(templateId, parentId);
    const cleanups = [];
    let disposed = false;

    const ctx = {
      instanceId,
      patchText(slotIdx, value) {
        return aot.patchText(instanceId, slotIdx, value == null ? '' : String(value));
      },
      patchAttr(slotIdx, name, value) {
        return aot.patchAttr(instanceId, slotIdx, name, value == null ? '' : String(value));
      },
      patchClass(slotIdx, className) {
        return aot.patchClass(instanceId, slotIdx, className == null ? '' : String(className));
      },
      patchStyleId(slotIdx, styleId) {
        return aot.patchStyleId(instanceId, slotIdx, styleId);
      },
      slotNodeId(slotIdx) {
        return aot.slotNodeId(instanceId, slotIdx);
      },
      slotElement(slotIdx) {
        return slotElement(instanceId, slotIdx);
      },
      on(slotIdx, eventType, handler, options) {
        if (typeof handler !== 'function') return;
        const el = slotElement(instanceId, slotIdx);
        if (!el) return;
        el.addEventListener(eventType, handler, options);
        cleanups.push(() => el.removeEventListener(eventType, handler, options));
      },
      effect(fn) {
        const stop = createEffect(fn);
        cleanups.push(stop);
        return stop;
      },
      onCleanup(fn) {
        if (typeof fn === 'function') cleanups.push(fn);
      },
    };

    if (typeof bindFn === 'function') {
      const extraCleanup = bindFn(ctx);
      if (typeof extraCleanup === 'function') {
        cleanups.push(extraCleanup);
      }
    }

    return function unmount() {
      if (disposed) return;
      disposed = true;
      for (let i = cleanups.length - 1; i >= 0; i--) {
        try {
          cleanups[i]();
        } catch (_err) {
          // Best-effort cleanup on unmount.
        }
      }
      cleanups.length = 0;
      aot.dispose(instanceId);
    };
  }

  /**
   * Factory returning a React 18 Dual-Path `<AotIsland />` wrapper bound to the caller's `React`.
   * Mounts an AOT Fast Path subtree directly inside a React/Radix DOM node on the same Arena DOM.
   */
  function createAotIsland(ReactLib) {
    return function AotIsland(props) {
      const tag = props.tag || 'div';
      const mountFn = props.mount;
      const hostRef = ReactLib.useRef(null);
      const mountRef = ReactLib.useRef(mountFn);
      mountRef.current = mountFn;

      ReactLib.useEffect(() => {
        const el = hostRef.current;
        if (!el || typeof mountRef.current !== 'function') return undefined;
        const unmount = mountRef.current(el);
        return () => {
          if (typeof unmount === 'function') unmount();
        };
      }, []);

      const domProps = { ref: hostRef };
      if (props.id !== undefined) domProps.id = props.id;
      if (props.className !== undefined) domProps.className = props.className;
      if (props.style !== undefined) domProps.style = props.style;
      return ReactLib.createElement(tag, domProps);
    };
  }

  function AotIsland(props) {
    const ReactLib = (props && props.react) || g.React;
    if (!ReactLib || typeof ReactLib.createElement !== 'function') {
      throw new Error(
        'keelAot.AotIsland requires React: import { AotIsland } from "keel/aot" or pass react={React}',
      );
    }
    if (!ReactLib.__keelAotIsland) {
      ReactLib.__keelAotIsland = createAotIsland(ReactLib);
    }
    return ReactLib.__keelAotIsland(props);
  }

  g.keelAot = {
    OP,
    createSignal,
    createEffect,
    batch,
    mountAot,
    slotElement,
    createAotIsland,
    AotIsland,
    registerTemplate(ops) {
      return g.__keelAot.registerTemplate(ops);
    },
    precompileStyle(tag, className) {
      return g.__keelAot.precompileStyle(tag, className);
    },
    patchText(inst, slot, text) {
      return g.__keelAot.patchText(inst, slot, text == null ? '' : String(text));
    },
    patchAttr(inst, slot, name, value) {
      return g.__keelAot.patchAttr(inst, slot, name, value == null ? '' : String(value));
    },
    patchClass(inst, slot, className) {
      return g.__keelAot.patchClass(inst, slot, className == null ? '' : String(className));
    },
    patchStyleId(inst, slot, styleId) {
      return g.__keelAot.patchStyleId(inst, slot, styleId);
    },
    slotNodeId(inst, slot) {
      return g.__keelAot.slotNodeId(inst, slot);
    },
    dispose(inst) {
      g.__keelAot.dispose(inst);
    },
  };
})(globalThis);
