import { describe, expect, test } from "bun:test";

import { parseArgs } from "../src/cli";

describe("pet CLI", () => {
  test("parses routing and daemon client options", () => {
    expect(parseArgs([
      "--config",
      "/tmp/pet.yaml",
      "--client-bin", "/bin/client",
      "--session-bin", "/bin/session",
      "--queue-capacity",
      "32"
    ])).toEqual({
      kind: "run",
      options: {
        config: "/tmp/pet.yaml",
        client_bin: "/bin/client",
        session_bin: "/bin/session",
        queue_capacity: 32
      }
    });
  });

  test("rejects invalid queue capacity", () => {
    expect(() => parseArgs(["--queue-capacity", "0"])).toThrow(
      "positive integer"
    );
  });
});
