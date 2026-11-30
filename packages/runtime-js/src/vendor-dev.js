// Vendor bundle for Keel native dev mode: shared module instances that survive
// hot updates of the app bundle. The app bundle resolves them via `globalThis.require`.
//
// IMPORTANT: `./refresh-setup.js` MUST be imported first so `react-refresh/runtime`
// injects `__REACT_DEVTOOLS_GLOBAL_HOOK__` BEFORE `react` and `react-dom` load.
import './refresh-setup.js';
import { guard } from './render-guard.js';

const React = require('react');
const ReactJsxRuntime = require('react/jsx-runtime');
const ReactJsxDevRuntime = require('react/jsx-dev-runtime');
const ReactDom = require('react-dom');
const RawReactDomClient = require('react-dom/client');

let activeRoot = null;
let activeRootContainer = null;

function createRoot(container, options) {
  if (globalThis.__keel_hot && activeRoot) {
    // App entrypoints commonly create and append a fresh `<div id="root">` at
    // top level on re-evaluation. Detach that empty duplicate container and
    // return a no-op root handle so `performReactRefresh()` updates existing
    // Fibers in place while preserving hook state.
    if (
      container &&
      container !== activeRootContainer &&
      (!container.childNodes || container.childNodes.length === 0) &&
      container.parentNode &&
      typeof container.parentNode.removeChild === 'function'
    ) {
      container.parentNode.removeChild(container);
    }
    return {
      render() {},
      unmount() {},
    };
  }

  const root = RawReactDomClient.createRoot(container, options);
  activeRoot = root;
  activeRootContainer = container;

  return {
    render(children) {
      return root.render(children);
    },
    unmount() {
      if (activeRoot === root) {
        activeRoot = null;
        activeRootContainer = null;
      }
      return root.unmount();
    },
  };
}

const WrappedReactDomClient = {
  ...RawReactDomClient,
  createRoot,
};

const modules = {
  react: React,
  'react/jsx-runtime': ReactJsxRuntime,
  'react/jsx-dev-runtime': ReactJsxDevRuntime,
  'react-dom': ReactDom,
  'react-dom/client': WrappedReactDomClient,
};

globalThis.require = (name) => {
  if (Object.prototype.hasOwnProperty.call(modules, name)) {
    return modules[name];
  }
  throw new Error(`module "${name}" is not available in the Keel dev vendor bundle`);
};

globalThis.__keel_hot = false;
globalThis.__keel_render_error = null;
globalThis.__keel_guard = guard;

/** Called by `keel-shell` after re-evaluating `bundle.js` in a live dev session. */
globalThis.__keel_refresh_apply = () => {
  globalThis.__keel_render_error = null;
  let result;
  try {
    result = globalThis.__keel_refresh.performReactRefresh();
  } catch (err) {
    const error = err instanceof Error ? err : new Error(String(err));
    const text = error.stack ? `${error.message}\n${error.stack}` : error.message;
    return JSON.stringify({ error: text, updated: 0, stale: 0 });
  }
  const renderErr = globalThis.__keel_render_error;
  globalThis.__keel_render_error = null;
  const updated = result ? result.updatedFamilies.size : 0;
  const stale = result ? result.staleFamilies.size : 0;
  if (renderErr) {
    const text = renderErr.stack ? `${renderErr.message}\n${renderErr.stack}` : String(renderErr.message || renderErr);
    return JSON.stringify({ error: text, updated, stale });
  }
  return result ? JSON.stringify({ updated, stale }) : 'null';
};
