/**
 * Answers the mass-deletion question on the banner once per question (DBSYNC-127).
 *
 * One click on "Confirm & resume" opened the confirmation twice. The dashboard is refreshed right after
 * the answer, before a waiting delete has taken it and cleared the pause, and nothing refreshed it again
 * until the window regained focus: the banner stayed up with its button enabled. The log showed two
 * separate dialogs 18 s apart, while the user saw one click, so both a second click on a stale banner
 * and a click delivered twice are covered here: a question is asked only while it is still held and
 * unanswered, never twice at once, and the button stays busy until the answer is seen to be taken. An
 * answer nobody is waiting for yet shows as given on the banner (`massDeleteAnswered`).
 */
export interface HeldDeletionsSteps {
  /** Reads the pause afresh: whether the question is still on screen and unanswered; null when the read
   * failed. An unknown state before the question still asks (the host checks the question is on
   * screen), and ends the wait after the answer. */
  stillHeld(): Promise<boolean | null>;
  /** Asks the user; false when they cancel. */
  ask(): Promise<boolean>;
  /** Sends the answer to the host. */
  answer(): Promise<void>;
  sleep(ms: number): Promise<void>;
}

/** The parts of the dashboard that say which banner question is still open. */
export interface HeldDeletionsState {
  massDeletePaused: boolean;
  massDeleteRestorable: boolean;
  massDeleteAnswered: boolean;
}

/** "Confirm & resume" asks only while no answer is recorded: a recorded one hides the button. */
export const confirmStillHeld = (d: HeldDeletionsState) => d.massDeletePaused && !d.massDeleteAnswered;

/** "Restore files" stays open after an answer is recorded, so it can replace a confirmation the host has
 * not taken yet (the last click wins). */
export const restoreStillHeld = (d: HeldDeletionsState) => d.massDeletePaused && d.massDeleteRestorable;

export type HeldDeletionsResult = "answered" | "declined" | "busy" | "gone";

/** How long to watch for the answer to be taken after it is sent: a waiting delete takes it within
 * 200 ms; with nobody waiting the dashboard shows it as given instead. */
export const RELEASE_POLLS = 15;
export const RELEASE_POLL_MS = 200;

/** One answerer per banner: a call made while another is under way does nothing. */
export function createHeldDeletionsAnswerer(): (steps: HeldDeletionsSteps) => Promise<HeldDeletionsResult> {
  let busy = false;
  return async (steps) => {
    if (busy) return "busy";
    busy = true;
    try {
      if ((await steps.stillHeld()) === false) return "gone";
      if (!(await steps.ask())) return "declined";
      await steps.answer();
      for (let i = 0; i < RELEASE_POLLS && (await steps.stillHeld()) === true; i++) {
        await steps.sleep(RELEASE_POLL_MS);
      }
      return "answered";
    } finally {
      busy = false;
    }
  };
}
