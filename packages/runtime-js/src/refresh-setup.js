// Must run before react/react-dom initialize so React Refresh hooks into the renderer.
import RefreshRuntime from 'react-refresh/runtime';

RefreshRuntime.injectIntoGlobalHook(globalThis);
globalThis.__keel_refresh = RefreshRuntime;

if (typeof globalThis.$RefreshReg$ !== 'function') {
  globalThis.$RefreshReg$ = () => {};
}
if (typeof globalThis.$RefreshSig$ !== 'function') {
  globalThis.$RefreshSig$ = () => (type) => type;
}
