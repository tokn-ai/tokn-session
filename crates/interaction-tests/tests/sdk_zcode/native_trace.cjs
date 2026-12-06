// Preloaded only in the pinned ZCode process for the SDK fixture.
const { appendFileSync } = require("node:fs");
const { StringDecoder } = require("node:string_decoder");

const trace = process.env.TOKN_SDK_ZCODE_NATIVE_TRACE;
const traceInputs = process.env.TOKN_SDK_ZCODE_TRACE_INPUTS === "1";

function record(kind, data) {
  appendFileSync(trace, `${kind} ${JSON.stringify(data)}\n`);
}

function frames(observe) {
  const decoder = new StringDecoder("utf8");
  let pending = "";
  return (chunk) => {
    pending += typeof chunk === "string" ? chunk : decoder.write(chunk);
    let newline = pending.indexOf("\n");
    while (newline !== -1) {
      const line = pending.slice(0, newline);
      if (line.trim()) observe(JSON.parse(line));
      pending = pending.slice(newline + 1);
      newline = pending.indexOf("\n");
    }
  };
}

if (process.argv[2] === "--version") {
  appendFileSync(trace, "version\n");
} else if (process.argv[2] === "app-server") {
  appendFileSync(trace, "launch\n");
  const request = frames((frame) => {
    if (typeof frame.method === "string") {
      appendFileSync(trace, `request ${frame.method}\n`);
    }
    if (!traceInputs) return;
    if (frame.method === "session/create") {
      record("create", {
        session: frame.params.sessionId,
        tool_denylist: frame.params.toolDenylist,
      });
    }
    if (frame.method === "v4/command" && frame.params.type === "sendText") {
      const { sessionId, commandId, clientId, payload } = frame.params;
      record("send_text", {
        rpc_id: frame.id,
        session: sessionId,
        command: commandId,
        client: clientId,
        prompt: payload.text,
        requested_delivery: payload.requestedDelivery,
        hidden: payload.toolDisallowlist ?? [],
      });
    }
  });
  const input = process.stdin;
  const emit = input.emit;
  // Observe frames without adding a listener that would start stdin before
  // the native app-server has installed its own parser.
  input.emit = function (event, ...args) {
    if (event === "data") request(args[0]);
    return emit.call(this, event, ...args);
  };
  if (traceInputs) {
    const reply = frames((frame) => {
      const ack = frame.result;
      if (ack?.result?.type === "inputAccepted") {
        record("input_accepted", {
          rpc_id: frame.id,
          command: ack.commandId,
          status: ack.status,
          input: ack.result.inputId,
          delivery: ack.result.delivery,
        });
      }
    });
    const output = process.stdout;
    const write = output.write;
    output.write = function (chunk, ...args) {
      reply(chunk);
      return write.call(this, chunk, ...args);
    };
  }
}
