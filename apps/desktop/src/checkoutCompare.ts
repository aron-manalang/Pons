import { machineRepo } from "./machineRoute.ts";

export interface CheckoutReport {
  selector: string;
  paths: string[];
  unavailable: number;
}

type Read = (selector: string) => Promise<unknown>;

function checked(value: unknown, selector?: string): CheckoutReport {
  const r = value as CheckoutReport;
  if (typeof r?.selector !== "string" ||
      !/^v1\.(?:name\.[0-9a-f]{64}|github(?:\.[0-9a-f]{64}){3})$/.test(r.selector) ||
      (selector !== undefined && r.selector !== selector) ||
      !Number.isSafeInteger(r.unavailable) || r.unavailable < 0 ||
      !Array.isArray(r.paths) || r.paths.length > 32 ||
      !r.paths.every(p => typeof p === "string" && /^(?:\/|[a-z]:[\\/]|\\\\)/i.test(p) && !/[\x00-\x1f]/.test(p)) ||
      new Set(r.paths).size !== r.paths.length) {
    throw new Error("Could not verify the checkout list. Compare again.");
  }
  return r;
}

export async function compareCheckouts(
  project: string, local: (message: string) => Promise<unknown>, peer: Read, active: () => boolean,
) {
  const here = checked(await local("Work on " + project.trim()));
  if (!active()) return;
  // Only the versioned project fingerprint goes to the selected computer.
  try {
    const there = checked(await peer(here.selector), here.selector);
    if (active()) return { here, there };
  } catch {
    if (active()) return { here, there: null };
  }
}

export async function activityRoute(
  machine: string | null, report: CheckoutReport, path: string, read: Read, current: () => boolean,
) {
  if (machine === "" || !report.paths.includes(path) || !current()) return;
  const fresh = checked(await read(report.selector), report.selector);
  if (!current()) return;
  if (!fresh.paths.includes(path)) throw new Error("This checkout changed. Compare again.");
  return machine === null ? path : machineRepo(machine, path);
}
