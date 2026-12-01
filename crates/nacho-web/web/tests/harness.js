/**
 * @param {any} snapshot
 */
export function fakeTransport(snapshot) {
  /** @type {any[]} */
  const actions = [];
  /** @type {{ onEvent?: () => void, onStatus?: (s: any) => void }} */
  const hooks = {};
  let fetches = 0;
  return {
    actions,
    hooks,
    get fetches() {
      return fetches;
    },
    fetchSnapshot: async () => {
      fetches += 1;
      return structuredClone(snapshot);
    },
    dispatchAction: async (req) => {
      actions.push(req);
      return { ok: true };
    },
    subscribe: (onEvent, onStatus) => {
      hooks.onEvent = onEvent;
      hooks.onStatus = onStatus;
      onStatus({ phase: "connected" });
      return () => {};
    },
    assetUrl: (path) => `/web/${path}`,
    authState: () => /** @type {const} */ ("ready"),
    renderAuthView: () => {},
    signOut: async () => {},
  };
}

export const tick = () => new Promise((resolve) => setTimeout(resolve, 0));
