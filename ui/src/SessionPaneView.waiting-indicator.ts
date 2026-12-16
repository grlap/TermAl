// Owns the small waiting-indicator helpers split from SessionPaneView.
// Does not own pane rendering, scrolling, or footer wiring.
// Split from ui/src/SessionPaneView.tsx.

import type { Message } from "./types";

export function hasAgentOutputAfterLatestUserPrompt(messages: readonly Message[]) {
  let sawLatestUserPrompt = false;
  let sawAgentOutputAfterLatestUserPrompt = false;

  for (const message of messages) {
    if (message.author === "you") {
      sawLatestUserPrompt = true;
      sawAgentOutputAfterLatestUserPrompt = false;
      continue;
    }

    if (sawLatestUserPrompt && message.author === "assistant") {
      sawAgentOutputAfterLatestUserPrompt = true;
    }
  }

  return sawAgentOutputAfterLatestUserPrompt;
}
