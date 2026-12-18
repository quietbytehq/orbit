import type { SignInStep } from "$lib/api/types";

/** After this long on the waiting screen, the wizard offers help and "copy details". */
export const SLOW_SIGN_IN_MS = 2 * 60 * 1000;

/** Whether the browser has come back and rclone is finishing the setup. */
export function isFinishing(step: SignInStep | null): boolean {
  return step !== null && step.step !== "waitingForBrowser";
}
