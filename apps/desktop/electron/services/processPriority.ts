import os from "node:os";

/**
 * Process priority guards for the streaming data path.
 *
 * Task Scheduler starts tasks without an explicit `<Priority>` in
 * BELOW_NORMAL_PRIORITY_CLASS, and Windows children inherit BELOW_NORMAL/IDLE
 * from their parent. A SilkWarp launched by the logon task therefore used to
 * run Moonlight (decode + render) and EasyTier (every stream packet) below
 * every normal-priority app on the machine.
 *
 * Node maps Windows priority classes to niceness-style numbers: lower numbers
 * mean higher priority (BELOW_NORMAL = 10, NORMAL = 0, ABOVE_NORMAL = -7).
 *
 * IMPORTANT: no `electron` import so unit tests can load the compiled module.
 */

export const PRIORITY_NORMAL = os.constants.priority.PRIORITY_NORMAL;
export const PRIORITY_ABOVE_NORMAL = os.constants.priority.PRIORITY_ABOVE_NORMAL;

/**
 * Raises `pid` to `target` when it currently runs below it. Never lowers a
 * priority and never throws (the process may already be gone).
 */
export function raiseProcessPriority(pid: number | undefined | null, target: number = PRIORITY_ABOVE_NORMAL): boolean {
  if (process.platform !== "win32" || typeof pid !== "number" || !Number.isInteger(pid) || pid <= 0) {
    return false;
  }
  try {
    if (os.getPriority(pid) <= target) return false;
    os.setPriority(pid, target);
    return true;
  } catch {
    return false;
  }
}

/** Lifts the current process back to NORMAL when a scheduler launched it lower. */
export function ensureSelfPriorityAtLeastNormal(): boolean {
  return raiseProcessPriority(process.pid, PRIORITY_NORMAL);
}
