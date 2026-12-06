import assert from "node:assert/strict";
import { appendFileSync } from "node:fs";

const [repository, ref, expected, commit] = process.argv.slice(2);
assert.equal(repository, "/fixture/workspaces/swarm-remote.git");
assert.equal(ref, "refs/heads/export-a");
assert.match(expected, /^[0-9a-f]{40}$/);
assert.match(commit, /^[0-9a-f]{40}$/);

function remoteHead() {
  const output = Bun.spawnSync(["/usr/bin/git", "--git-dir", repository, "rev-parse", "--verify", ref]);
  assert.equal(output.exitCode, 0);
  return output.stdout.toString().trim();
}
assert.equal(remoteHead(), expected);
const receive = Bun.spawn(["/usr/bin/git", "receive-pack", repository], {
  stdin: "inherit", stdout: "pipe", stderr: "inherit",
});
let buffered = Buffer.alloc(0);
let advertised = false;
for await (const bytes of receive.stdout) {
  if (advertised) continue;
  buffered = Buffer.concat([buffered, bytes]);
  while (buffered.length >= 4) {
    const prefix = buffered.subarray(0, 4).toString("ascii");
    assert.match(prefix, /^[0-9a-f]{4}$/);
    const length = Number.parseInt(prefix, 16);
    assert(length === 0 || length >= 4);
    const packetLength = length || 4;
    if (buffered.length < packetLength) break;
    if (!process.stdout.write(buffered.subarray(0, packetLength))) {
      await new Promise<void>(resolve => process.stdout.once("drain", resolve));
    }
    buffered = buffered.subarray(packetLength);
    if (length === 0) {
      advertised = true;
      break;
    }
  }
}
assert(advertised);
assert.equal(await receive.exited, 0);
assert.equal(remoteHead(), commit);
appendFileSync("/tmp/swarm-publish-transport.log", "receipt-lost " + expected + " " + commit + "\n");
// Only the completed ref update survives. Git never sees the receive status.
process.exitCode = 42;
