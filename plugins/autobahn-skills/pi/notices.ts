// autobahn notices for pi: tells a lead when a job it dispatched failed,
// timed out, was canceled, is overdue, or lost its supervisor. It runs
// `autobahn-client notices --session <pi session id>`, which prints each
// notice once per session and nothing when there is nothing new
// (docs/agents.md, "Notices of failed jobs").
//
// - before_agent_start: adds the notices to the run as a message.
// - agent_before_settle: appends them and continues the run once.
// - every 60 s while the session is idle: sends them as a follow-up that
//   starts a turn, so an idle session hears about a failure without a prompt.
//
// Set AUTOBAHN_CLIENT to the binary's path if `autobahn-client` is not on
// PATH. A dispatched worker (AUTOBAHN_WORKER set) gets no notices.

import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const CUSTOM_TYPE = "autobahn-notices";
const POLL_MS = 60_000;

export default function (pi: ExtensionAPI) {
  const client = process.env.AUTOBAHN_CLIENT || "autobahn-client";
  let sessionId = "default";
  let timer: ReturnType<typeof setInterval> | undefined;
  let polling = false;
  // Notices the timer took (and so marked seen) after a run had started;
  // the next before_agent_start or agent_before_settle delivers them.
  let held = "";

  async function take(): Promise<string> {
    if (process.env.AUTOBAHN_WORKER) return "";
    let text = "";
    try {
      const r = await pi.exec(client, ["notices", "--session", sessionId], { timeout: 10_000 });
      text = r.code === 0 ? r.stdout.trim() : "";
    } catch {
      text = "";
    }
    const out = [held, text].filter((t) => t).join("\n");
    held = "";
    return out;
  }

  function stop() {
    if (timer) clearInterval(timer);
    timer = undefined;
  }

  pi.on("session_start", async (_event, ctx) => {
    sessionId = ctx.sessionManager.getSessionId() || "default";
    // Held text belongs to the previous session's marker; it is dropped.
    held = "";
    stop();
    timer = setInterval(async () => {
      // Poll only when idle. While a run is going, agent_before_settle
      // reports the notices; taking them here would mark them seen and
      // queue a follow-up that an abort (Escape) drops.
      if (polling || !ctx.isIdle() || ctx.hasPendingMessages()) return;
      polling = true;
      try {
        const text = await take();
        if (text && !ctx.isIdle()) {
          // A run started while `notices` ran; a follow-up queued now would
          // be dropped by an abort.
          held = text;
        } else if (text) {
          pi.sendMessage(
            { customType: CUSTOM_TYPE, content: text, display: true },
            { deliverAs: "followUp", triggerTurn: true },
          );
        }
      } finally {
        polling = false;
      }
    }, POLL_MS);
  });

  pi.on("session_shutdown", async () => {
    stop();
  });

  pi.on("before_agent_start", async () => {
    const text = await take();
    if (!text) return;
    return { message: { customType: CUSTOM_TYPE, content: text, display: true } };
  });

  // The seen-marker means a second settle in the same run finds nothing, so
  // this continues at most once per new notice.
  pi.on("agent_before_settle", async (event) => {
    const text = await take();
    if (!text) return;
    return {
      entries: [
        ...event.entries,
        { type: "custom_message", customType: CUSTOM_TYPE, content: text, display: true },
      ],
      continue: true,
    };
  });
}
