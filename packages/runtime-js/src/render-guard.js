// Dev-only render fence. A component that throws after a successful render
// returns its previous element instead of letting React unmount the root.
// The shell inspects `__keel_render_error` and rolls back to the last good bundle.
// Production bundles do not call this.

const lastRender = new Map();

export function guard(id, render) {
  try {
    const view = render();
    lastRender.set(id, view);
    return view;
  } catch (err) {
    if (lastRender.has(id)) {
      globalThis.__keel_render_error = err instanceof Error ? err : new Error(String(err));
      return lastRender.get(id);
    }
    throw err;
  }
}

/** Test helper. The running app never calls this. */
export function resetGuard() {
  lastRender.clear();
  globalThis.__keel_render_error = null;
}
