import assert from "node:assert/strict";
import { existsSync, readFileSync, renameSync, writeFileSync } from "node:fs";

// The fixture SSH server permits this loopback port only to the disposable reviewer.
const [gate, project, member, request_id, job, epoch_arg, base_sha, head_sha] = process.argv.slice(2);
const uuid = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
for (const id of [project, member, request_id]) assert.match(id, uuid);
const epoch = Number(epoch_arg);
if (job) {
  assert.equal(gate, `/tmp/swarm-workspace-feedback-${request_id}`);
  assert.match(job, uuid);
  assert(Number.isSafeInteger(epoch) && epoch > 0);
  assert.match(base_sha, /^[a-f0-9]{40}$/);
  assert.match(head_sha, /^[a-f0-9]{40}$/);
} else {
  assert.equal(gate, `/tmp/swarm-project-dispatch-${request_id}`);
}
const task = "dispatch-recovery";
const identity = JSON.parse(readFileSync(`/tmp/swarm-service/projects/${project}/host-identity.json`, "utf8"));
const pem = (kind: string, data: number[]) =>
  `-----BEGIN ${kind}-----\n${Buffer.from(data).toString("base64").match(/.{1,64}/g)?.join("\n")}\n-----END ${kind}-----\n`;
const cert = pem("CERTIFICATE", identity.certificate_der);
const key = pem("PRIVATE KEY", identity.private_key_der);
const transition = { request_id, requests: 0, forwarded: 0, state: "waiting" };

function saveAudit() {
  writeFileSync(`${gate}/audit.tmp`, JSON.stringify(transition), { mode: 0o600 });
  renameSync(`${gate}/audit.tmp`, `${gate}/audit.json`);
}

function hideResponse(request: Request) {
  return new Promise<Response>((resolve) => {
    const finish = () => {
      clearTimeout(deadline);
      request.signal.removeEventListener("abort", finish);
      resolve(new Response(null, { status: 503 }));
    };
    const deadline = setTimeout(finish, 15_000);
    if (request.signal.aborted) finish();
    else request.signal.addEventListener("abort", finish, { once: true });
  });
}

const upstream = "https://127.0.0.1:7668";
const command = "/v2/command";
const auth_prefix = `Bearer ${project.replaceAll("-", "")}.${member.replaceAll("-", "")}.`;

function fixtureReviewer(headers: Headers) {
  const auth = headers.get("authorization") ?? "";
  return auth.startsWith(auth_prefix) && /^[a-f0-9]{64}$/.test(auth.slice(auth_prefix.length));
}

const relay = Bun.serve({
  hostname: "127.0.0.1", port: 7669, tls: { cert, key }, maxRequestBodySize: 1024 * 1024,
  async fetch(request) {
    const { pathname, search } = new URL(request.url);
    if (search || !/^\/v2\/(?:command|watch(?:\/timeline)?|capabilities|features\/[a-z-]+)$/.test(pathname) ||
        !["GET", "POST"].includes(request.method)) return new Response(null, { status: 404 });

    const body = request.method === "POST" ? await request.arrayBuffer() : undefined;
    const input = body && pathname === command ? JSON.parse(Buffer.from(body).toString()) : undefined;
    const headers = new Headers(request.headers);
    for (const field of ["host", "connection", "content-length", "transfer-encoding"]) headers.delete(field);
    const send = (path: string, method: string, payload?: ArrayBuffer | string) =>
      fetch(upstream + path, { method, headers, body: payload, tls: { ca: cert }, redirect: "error" });

    if (job && input?.command === "queue_feedback" && input.input?.id === request_id) {
      if (!fixtureReviewer(headers)) return new Response(null, { status: 403 });
      assert(input.job === job && input.input.epoch === epoch && input.input.base_sha === base_sha &&
        input.input.head_sha === head_sha && input.input.route_to_worker === true, "Unexpected fixture feedback pin");
      transition.requests++;
      if (transition.requests !== 1) {
        saveAudit();
        return new Response(null, { status: 409 });
      }
      transition.forwarded++;
      const reply = await send(pathname, request.method, body);
      const result = reply.ok ? await reply.json() : undefined;
      const feedback = result?.data;
      const committed = result?.type === "feedback" && feedback?.id === request_id && feedback.author === member &&
        feedback.epoch === epoch && feedback.base_sha === base_sha && feedback.head_sha === head_sha &&
        feedback.route_to_worker === true && feedback.delivery?.status === "pending";
      transition.state = committed ? "acknowledgement_lost" : "unexpected";
      saveAudit();
      // The workspace must read the saved receipt after this failed response.
      return new Response(null, { status: committed ? 503 : 502 });
    }

    if (!job && input?.command === "admit_job" && input.id === request_id && input.task === task) {
      if (!fixtureReviewer(headers)) return new Response(null, { status: 403 });
      // Ask the real project to authenticate the same synthetic caller before holding its write.
      const authenticated = await send(command, "POST", JSON.stringify({ command: "snapshot" }));
      if (!authenticated.ok) return new Response(null, { status: 403 });
      const snapshot = (await authenticated.json()).data;
      assert(snapshot.project_id === project && snapshot.board_revision === input.expected_revision &&
        snapshot.members.some((entry: { id: string; name: string }) => entry.id === member && entry.name === "reviewer") &&
        snapshot.tasks.some((entry: { id: string; assignee: string }) => entry.id === task && entry.assignee === "reviewer") &&
        input.provider === "grok", "Unexpected fixture dispatch admission");
      transition.requests++;
      if (transition.requests === 1) {
        transition.state = "withheld";
        saveAudit();
        return hideResponse(request);
      }
      if (transition.requests === 2) {
        transition.forwarded++;
        const reply = await send(pathname, request.method, body);
        const result = reply.ok ? await reply.json() : undefined;
        transition.state = result?.type === "job" && result.data?.job?.id === request_id &&
          result.data.job.owner === member && result.data.job.task === task ? "committed" : "unexpected";
        saveAudit();
        return hideResponse(request);
      }
      saveAudit();
      return new Response(null, { status: 409 });
    }

    const reply = await send(pathname, request.method, body);
    const outgoing = new Headers(reply.headers);
    for (const field of ["connection", "content-length", "transfer-encoding"]) outgoing.delete(field);
    return new Response(reply.body, { status: reply.status, headers: outgoing });
  },
});

try {
  writeFileSync(`${gate}/ready`, "", { mode: 0o600, flag: "wx" });
  const deadline = Date.now() + 180_000;
  while (!existsSync(`${gate}/stop`) && Date.now() < deadline) await Bun.sleep(100);
} finally {
  relay.stop(true);
  writeFileSync(`${gate}/stopped`, "", { mode: 0o600, flag: "wx" });
}
