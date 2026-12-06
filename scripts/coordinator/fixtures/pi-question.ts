import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

export default function fixture(pi: ExtensionAPI) {
  pi.on("input", async (input, context) => {
    if (input.text !== "SWARM_PI_ASK_DIALOG") return { action: "continue" };
    const answer = await context.ui.input("SWARM_PI_PRIVATE_DIALOG_TITLE", "Private synthetic answer");
    if (answer !== "SWARM_PI_PRIVATE_DIALOG_ANSWER") throw new Error("Unexpected Pi fixture answer");
    return { action: "transform", text: input.text + " " + answer };
  });
}
