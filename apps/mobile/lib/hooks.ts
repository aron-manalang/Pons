import { errorText, type PonsEvent } from "@pons/client";
import { useFocusEffect } from "expo-router";
import { useCallback, useEffect, useRef, useState } from "react";
import { pollGate } from "./pollGate";
import { useSession } from "./session";

export interface Polled<T> {
  data: T | null;
  error: string | null;
  loading: boolean;
  reload: () => Promise<void>;
}

/**
 * Load on focus, then every `intervalMs` while the screen is focused (slower
 * while the live stream is up), and right away when an event `matches`.
 * Keeps the last good data when a reload fails.
 */
export function usePoll<T>(
  load: () => Promise<T>,
  deps: readonly unknown[],
  intervalMs = 0,
  matches?: (e: PonsEvent) => boolean,
): Polled<T> {
  const { client, subscribe, events } = useSession();
  const [data, setData] = useState<T | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const loadRef = useRef(load);
  loadRef.current = load;
  const matchRef = useRef(matches);
  matchRef.current = matches;
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const focused = useRef(false);

  const [poll] = useState(() => pollGate(async current => {
    try {
      const next = await loadRef.current();
      if (!current()) return;
      setData(next);
      setError(null);
    } catch (e) {
      if (current()) setError(errorText(e));
    } finally {
      if (current()) setLoading(false);
    }
  }));

  // A different host: start over.
  useEffect(() => {
    setData(null);
    setLoading(true);
  }, [client]);

  const live = events.state === "open";
  useFocusEffect(
    useCallback(() => {
      focused.current = true;
      void poll.reload();
      const every = intervalMs > 0 ? (live && matchRef.current ? intervalMs * 4 : intervalMs) : 0;
      const id = every > 0 ? setInterval(poll.tick, every) : null;
      return () => {
        focused.current = false;
        poll.invalidate();
        if (timer.current) clearTimeout(timer.current);
        if (id) clearInterval(id);
      };
      // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [poll, intervalMs, live, client, ...deps]),
  );

  useEffect(() => {
    const off = subscribe((e) => {
      if (!focused.current || !matchRef.current?.(e)) return;
      if (timer.current) clearTimeout(timer.current);
      timer.current = setTimeout(poll.event, 250);
    });
    return () => {
      off();
      if (timer.current) clearTimeout(timer.current);
    };
  }, [subscribe, poll]);

  return { data, error, loading, reload: poll.reload };
}

/** Events about one repo (writes, snapshots, chat, notifications). */
export const aboutRepo = (repo: string) => (e: PonsEvent) => "repo" in e && e.repo === repo;
/** Any write or notification (lists across repos). */
export const anyChange = (e: PonsEvent) => e.type !== "snapshot";

/** Run an action with a busy flag, a result message and an error. */
export function useAction() {
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const run = useCallback(async (name: string, fn: () => Promise<string | null | void>) => {
    setBusy(name);
    setError(null);
    try {
      const msg = await fn();
      if (typeof msg === "string") setNotice(msg);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(null);
    }
  }, []);
  return { busy, error, notice, run, setNotice, setError };
}
