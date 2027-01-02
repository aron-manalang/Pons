// A periodic tick must never invalidate a slower read. Events need one
// follow-up read, while an explicit refresh (e.g. after answering a card)
// must immediately supersede anything started before the action.
export function pollGate(read: (current: () => boolean) => Promise<void>) {
  let active: object | undefined;
  let pending = false;

  async function reload(): Promise<void> {
    const token = {};
    active = token;
    pending = false;
    try {
      await read(() => active === token);
    } finally {
      if (active === token) {
        active = undefined;
        if (pending) void reload();
      }
    }
  }

  return {
    reload,
    tick() { if (!active) void reload(); },
    event() {
      if (active) pending = true;
      else void reload();
    },
    invalidate() {
      active = undefined;
      pending = false;
    },
  };
}
