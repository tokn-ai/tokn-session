import assert from "node:assert/strict";
import { existsSync, readFileSync, renameSync, writeFileSync } from "node:fs";

// This relay runs inside a disposable client container and forwards only to its local daemon.
const [gate, lane, missing_id, accepted_id] = process.argv.slice(2);
const uuid_v4 = /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/;
assert.match(gate, /^\/tmp\/swarm-(?:answer|intake)-[a-f0-9-]{36}$/);
assert(lane === "answer" || lane === "intake");
assert.match(missing_id, uuid_v4);
assert.match(accepted_id, uuid_v4);
assert.notEqual(missing_id, accepted_id);

const endpoint = "/tmp/native-home/.tokn/sessions/viewer/daemon-control.json";
const original = readFileSync(endpoint, "utf8");
const registration = JSON.parse(original);
assert.equal(registration.version, 2);
assert(Number.isInteger(registration.port) && registration.port > 0 && registration.port < 65536);
assert(/^[A-Za-z0-9_-]{43}$/.test(registration.token), "Invalid fixture daemon credential");

const actions = new Map([
  [missing_id, { name: "missing", request_id: missing_id, requests: 0, forwarded: 0, status: "waiting" }],
  [accepted_id, { name: "accepted", request_id: accepted_id, requests: 0, forwarded: 0, status: "waiting" }],
]);
const daemon = `http://127.0.0.1:${registration.port}`;
const response_path = lane === "answer" ? "/api/v1/respond_session_interaction" : "/api/v1/submit_session_input";

function replace(path: string, content: string) {
  const temporary = `${path}.${accepted_id}.tmp`;
  writeFileSync(temporary, content, { mode: 0o600, flag: "wx" });
  renameSync(temporary, path);
}

function hold(request: Request) {
  return new Promise<Response>((resolve) => {
    const finish = () => {
      clearTimeout(deadline);
      request.signal.removeEventListener("abort", finish);
      resolve(new Response(null, { status: 503 }));
    };
    const deadline = setTimeout(finish, 40_000);
    request.signal.addEventListener("abort", finish, { once: true });
  });
}

const relay = Bun.serve({
  hostname: "127.0.0.1", port: 0, idleTimeout: 45,
  async fetch(request) {
    const { pathname, search } = new URL(request.url);
    if (search || !/^\/(?:daemon\/ready\/[A-Za-z0-9_-]+|api\/v1\/[a-z_]+)$/.test(pathname) ||
        !["GET", "POST"].includes(request.method)) return new Response(null, { status: 404 });
    const body = request.method === "POST" ? await request.arrayBuffer() : undefined;
    const action = pathname === response_path && body
      ? actions.get(JSON.parse(Buffer.from(body).toString()).request?.request_id)
      : undefined;
    if (action) {
      action.requests++;
      if (action.requests > 1) {
        replace(`${gate}/${action.name}.json`, JSON.stringify(action));
        return new Response(null, { status: 409 });
      }
      if (action.name === "missing") {
        action.status = "withheld";
        replace(`${gate}/${action.name}.json`, JSON.stringify(action));
        return hold(request);
      }
      action.forwarded++;
    }
    const headers = new Headers(request.headers);
    headers.delete("host");
    headers.delete("connection");
    headers.delete("transfer-encoding");
    const upstream = await fetch(daemon + pathname, { method: request.method, headers, body, redirect: "error" });
    if (action) {
      const acknowledgement = upstream.ok ? await upstream.json() : undefined;
      action.status = acknowledgement?.request_id === action.request_id && acknowledgement?.status === "accepted"
        ? "accepted" : "unexpected";
      replace(`${gate}/${action.name}.json`, JSON.stringify(action));
      return hold(request);
    }
    const outgoing = new Headers(upstream.headers);
    outgoing.delete("connection");
    outgoing.delete("content-length");
    outgoing.delete("transfer-encoding");
    return new Response(upstream.body, { status: upstream.status, headers: outgoing });
  },
});

const redirected = JSON.stringify({ ...registration, port: relay.port });
let installed = false;
try {
  assert(readFileSync(endpoint, "utf8") === original, "Fixture daemon registration changed before installing the relay");
  replace(endpoint, redirected);
  installed = true;
  writeFileSync(`${gate}/ready`, "", { mode: 0o600, flag: "wx" });
  const deadline = Date.now() + 120_000;
  while (!existsSync(`${gate}/stop`) && Date.now() < deadline) await Bun.sleep(100);
} finally {
  if (installed && existsSync(endpoint) && readFileSync(endpoint, "utf8") === redirected) {
    replace(endpoint, original);
    writeFileSync(`${gate}/restored`, "", { mode: 0o600, flag: "wx" });
  }
  relay.stop(true);
}
