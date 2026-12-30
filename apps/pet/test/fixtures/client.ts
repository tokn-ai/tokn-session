import { createInterface } from "node:readline";

// Stand in for the private SDK process. One activity remains in flight
// while the controller can still send a message and read its receipt.
const write = (value: object) => process.stdout.write(JSON.stringify(value) + "\n");
const interactive = process.argv.includes("--input");
const session_key = "opaque:/one";
write({ type: "ready" });
write({
  type: "activity", session_key,
  session: { provider: "codex", session_id: "one", parent_session_id: null },
  event: { type: "session_state", is_running: true, requires_input: false }
});
let submitted = false;
for await (const line of createInterface({ input: process.stdin })) {
  const command = JSON.parse(line);
  if (command.type === "send" && interactive && command.session_key === session_key && !submitted) {
    submitted = true;
    if (command.text === "crash") {
      process.stderr.write("test connection lost\n");
      process.exit(1);
    }
    write({ type: "receipt", request_id: command.request_id, status: "accepted", message: command.text });
  } else if (command.type === "ack" && submitted === interactive) {
    write({ type: "disconnected" });
  } else {
    throw new Error("bad command order");
  }
}
