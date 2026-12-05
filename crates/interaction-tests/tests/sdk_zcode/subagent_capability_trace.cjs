// Preloaded only in the pinned ZCode process for the SDK fixture.
const { appendFileSync } = require("node:fs");
const { StringDecoder } = require("node:string_decoder");

const trace = process.env.TOKN_SDK_ZCODE_CAPABILITY_TRACE;
if (process.argv[2] === "--version") {
  appendFileSync(trace, "version\n");
} else if (process.argv[2] === "app-server") {
  appendFileSync(trace, "launch\n");
  const input = process.stdin;
  const emit = input.emit;
  const decoder = new StringDecoder("utf8");
  let pending = "";
  // Observe frames without adding a listener that would start stdin before
  // the native app-server has installed its own parser.
  input.emit = function (event, ...args) {
    if (event === "data") {
      const [chunk] = args;
      pending += typeof chunk === "string" ? chunk : decoder.write(chunk);
      let newline = pending.indexOf("\n");
      while (newline !== -1) {
        const frame = JSON.parse(pending.slice(0, newline));
        if (typeof frame.method === "string") {
          appendFileSync(trace, `request ${frame.method}\n`);
        }
        pending = pending.slice(newline + 1);
        newline = pending.indexOf("\n");
      }
    }
    return emit.call(this, event, ...args);
  };
}
