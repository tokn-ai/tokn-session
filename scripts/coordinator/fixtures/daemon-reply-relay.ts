import assert from "node:assert/strict";
import { existsSync, readFileSync, renameSync, writeFileSync } from "node:fs";

// This relay runs inside a disposable client container and forwards only to its local daemon.
const [gate, lane, first_id, accepted_id, dispatch_marker] = process.argv.slice(2);
const uuid_v4 = /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/;
assert(lane === "answer" || lane === "intake" || lane === "recovery" || lane === "stop" || lane === "dispatch" ||
  lane === "peer-route" || lane === "coordinator-start");
assert(gate.startsWith(`/tmp/swarm-${lane}-`));
assert.match(gate.slice(`/tmp/swarm-${lane}-`.length), uuid_v4);
assert.match(first_id, uuid_v4);
const dispatch_record = /^\/tmp\/swarm-service\/project-workers\/[a-f0-9-]{36}\/[a-f0-9-]{36}\/(dispatch-recovery|workspace-dispatch)\/1\.json$/.exec(accepted_id);
if (lane === "dispatch") {
  assert(dispatch_record);
  assert.match(dispatch_marker ?? first_id, uuid_v4);
} else if (lane === "peer-route") {
  assert.match(accepted_id, /^\/tmp\/swarm-service\/coordinators\/[a-f0-9-]{36}\/[a-f0-9-]{36}\/peer-import-[a-f0-9-]{36}\.json$/);
  assert(accepted_id.endsWith(`/peer-import-${first_id}.json`));
} else if (lane === "recovery") {
  assert.equal(accepted_id, undefined);
} else if (lane === "coordinator-start") {
  assert(accepted_id === "grok" || accepted_id === "opencode");
  assert.equal(dispatch_marker, accepted_id === "grok" ? "DOCKER_REVIEWER_LOCAL_INITIAL" : "OPENCODE_SWARM_REVIEWER_PRIVATE_INITIAL");
} else {
  assert.match(accepted_id, uuid_v4);
  assert.notEqual(first_id, accepted_id);
}

const endpoint = "/tmp/native-home/.tokn/sessions/viewer/daemon-control.json";
const original = readFileSync(endpoint, "utf8");
const registration = JSON.parse(original);
assert.equal(registration.version, 2);
assert(Number.isInteger(registration.port) && registration.port > 0 && registration.port < 65536);
assert(/^[A-Za-z0-9_-]{43}$/.test(registration.token), "Invalid fixture daemon credential");

function newAction(name: string, request_id: string) {
  return { name, request_id, requests: 0, forwarded: 0, status: "waiting" };
}

const actions = new Map(lane === "dispatch" || lane === "peer-route" ? [] : lane === "recovery"
  ? [[first_id, newAction("recovery", first_id)]]
  : lane === "coordinator-start" ? [[first_id, newAction("accepted", first_id)]]
  : [[first_id, newAction("missing", first_id)], [accepted_id, newAction("accepted", accepted_id)]]);
const daemon = `http://127.0.0.1:${registration.port}`;
const response_paths = {
  answer: "/api/v1/respond_session_interaction",
  intake: "/api/v1/submit_session_input",
  recovery: "/api/v1/submit_session_input",
  stop: "/api/v1/cancel_session_turn",
  dispatch: "/api/v1/create_project_session",
  "coordinator-start": "/api/v1/create_project_session",
  "peer-route": "/api/v1/submit_session_input",
};
const response_path = response_paths[lane];
const dispatchLookup = "/api/v1/get_managed_session";
const dispatch = { request_id: first_id, native_request_id: null as string | null, status: "waiting",
  requests: 0, forwarded: 0, lookups: 0 };

function replace(path: string, content: string) {
  const temporary = `${path}.${first_id}.tmp`;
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

async function waitForRelease(request: Request): Promise<boolean> {
  const deadline = Date.now() + 90_000;
  while (Date.now() < deadline && !request.signal.aborted && !existsSync(`${gate}/stop`)) {
    if (existsSync(`${gate}/release`)) return true;
    await Bun.sleep(50);
  }
  return false;
}

const relay = Bun.serve({
  hostname: "127.0.0.1", port: 0, idleTimeout: lane === "recovery" ? 100 : 45,
  async fetch(request) {
    const { pathname, search } = new URL(request.url);
    if (search || !/^\/(?:daemon\/ready\/[A-Za-z0-9_-]+|api\/v1\/[a-z_]+)$/.test(pathname) ||
        !["GET", "POST"].includes(request.method)) return new Response(null, { status: 404 });
    const body = request.method === "POST" ? await request.arrayBuffer() : undefined;
    const input = body && (pathname === response_path || (lane === "dispatch" && pathname === dispatchLookup))
      ? JSON.parse(Buffer.from(body).toString()).request : undefined;
    if (lane === "coordinator-start" && pathname === response_path && input?.request_id !== first_id) {
      const original = actions.get(first_id)!;
      original.requests++;
      original.status = "unexpected";
      replace(`${gate}/${original.name}.json`, JSON.stringify(original));
      return new Response(null, { status: 409 });
    }
    let gated = actions.get(input?.request_id);
    if (lane === "peer-route" && input && existsSync(accepted_id) &&
        request.headers.get("authorization") === `Bearer ${registration.token}`) {
      const claim = JSON.parse(readFileSync(accepted_id, "utf8"));
      if (claim.peer_request === first_id && input.request_id === claim.action_id) {
        assert.match(claim.coordinator, uuid_v4);
        assert.match(claim.action_id, uuid_v4);
        assert((gated || claim.status === "claimed") && input.delivery === "queue" &&
          (gated || (claim.input?.routed === true && claim.input.delivery_mode === "queue" &&
            input.text === claim.input.prompt)),
          "Unexpected fixture routed input");
        const reply = await fetch(daemon + "/api/v1/get_managed_session", {
          method: "POST", redirect: "error", headers: { "Content-Type": "application/json",
            Authorization: `Bearer ${registration.token}` },
          body: JSON.stringify({ request: { request_id: claim.coordinator } }),
        });
        const bound = reply.ok ? await reply.json() : null;
        assert(bound?.request_id === claim.coordinator && bound.provider === "opencode" &&
          bound.session_key && input.session_key === bound.session_key,
          "Routed fixture input missed its verified OpenCode coordinator");
        gated = actions.get(input.request_id) ?? newAction("accepted", input.request_id);
        actions.set(input.request_id, gated);
      }
    }
    const action = gated;
    let dispatch_create = false;
    if (lane === "dispatch" && input && existsSync(accepted_id) &&
        request.headers.get("authorization") === `Bearer ${registration.token}`) {
      const record = JSON.parse(readFileSync(accepted_id, "utf8"));
      if (record.task_id === dispatch_record?.[1] && record.managed?.request_id === first_id &&
          record.managed.provider === "grok" && input.request_id === record.managed.daemon_request_id) {
        assert.match(input.request_id, uuid_v4);
        dispatch.native_request_id = input.request_id;
        if (pathname === dispatchLookup) {
          dispatch.lookups++;
        } else {
          assert(input.provider === "grok" && typeof input.prompt === "string" &&
            input.prompt.includes(`DOCKER_DISPATCH_RECOVERY ${dispatch_marker ?? first_id}`) && input.coordinator_tools === undefined,
            "Unexpected fixture native creation request");
          dispatch.requests++;
          dispatch_create = true;
        }
        replace(`${gate}/dispatch.json`, JSON.stringify(dispatch));
        if (dispatch_create && dispatch.requests !== 1) return new Response(null, { status: 409 });
      }
    }
    if (action) {
      if (lane === "coordinator-start") {
        assert(request.headers.get("authorization") === `Bearer ${registration.token}` &&
          input.provider === (accepted_id === "opencode" ? "open_code" : accepted_id) &&
          typeof input.prompt === "string" && input.prompt.includes(dispatch_marker) &&
          Number.isInteger(input.coordinator_tools?.port), "Unexpected coordinator creation request");
      }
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
      if (action.name === "recovery") {
        action.status = "paused";
        replace(`${gate}/recovery.json`, JSON.stringify(action));
        if (!await waitForRelease(request)) {
          action.status = "timed_out";
          replace(`${gate}/recovery.json`, JSON.stringify(action));
          return new Response(null, { status: 503 });
        }
      }
      action.forwarded++;
    }
    const headers = new Headers(request.headers);
    headers.delete("host");
    headers.delete("connection");
    headers.delete("transfer-encoding");
    const upstream = await fetch(daemon + pathname, { method: request.method, headers, body, redirect: "error" });
    if (dispatch_create) {
      const acknowledgement = upstream.ok ? (await upstream.json()).Ok : undefined;
      dispatch.forwarded++;
      dispatch.status = acknowledgement?.request_id === dispatch.native_request_id && acknowledgement?.provider === "grok" &&
        acknowledgement.project_id === input.project_id ? "accepted" : "unexpected";
      replace(`${gate}/dispatch.json`, JSON.stringify(dispatch));
      return hold(request);
    }
    if (action && lane === "coordinator-start") {
      const acknowledgement = upstream.ok ? (await upstream.json()).Ok : undefined;
      action.status = acknowledgement?.request_id === action.request_id && acknowledgement?.provider === accepted_id &&
        acknowledgement.project_id === input.project_id ? "accepted" : "unexpected";
      replace(`${gate}/${action.name}.json`, JSON.stringify(action));
      return hold(request);
    }
    if (action?.name === "recovery") {
      const acknowledgement = upstream.ok ? await upstream.clone().json() : undefined;
      action.status = acknowledgement?.request_id === action.request_id && acknowledgement?.status === "not_sent"
        ? "not_sent" : "unexpected";
      replace(`${gate}/recovery.json`, JSON.stringify(action));
    } else if (action) {
      const acknowledgement = upstream.ok ? await upstream.json() : undefined;
      action.status = acknowledgement?.request_id === action.request_id &&
        (acknowledgement.status === "accepted" || (lane === "peer-route" && acknowledgement.status === "pending"))
        ? acknowledgement.status : "unexpected";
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
  if (lane === "dispatch") replace(`${gate}/dispatch.json`, JSON.stringify(dispatch));
  writeFileSync(`${gate}/ready`, "", { mode: 0o600, flag: "wx" });
  const deadline = Date.now() + (lane === "recovery" ? 180_000 : 120_000);
  while (!existsSync(`${gate}/stop`) && Date.now() < deadline) await Bun.sleep(100);
} finally {
  if (installed && existsSync(endpoint) && readFileSync(endpoint, "utf8") === redirected) {
    replace(endpoint, original);
    writeFileSync(`${gate}/restored`, "", { mode: 0o600, flag: "wx" });
  }
  relay.stop(true);
}
