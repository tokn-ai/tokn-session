import { describe, expect, test } from "bun:test";

import { parseArgs } from "../src/cli";

describe("CLI", () => {
  test("keeps implicit and explicit run forms", () => {
    expect(parseArgs([]).kind).toBe("run");
    expect(parseArgs(["run"]).kind).toBe("run");
  });

  test("parses login config override", () => {
    expect(parseArgs(["login", "--config", "/tmp/discord.yaml"])).toEqual({
      kind: "login",
      config: "/tmp/discord.yaml"
    });
  });

  test("parses daemon client options", () => {
    expect(parseArgs(["--client-bin", "/bin/client", "--session-bin", "/bin/session"])).toMatchObject({
      kind: "run", client_bin: "/bin/client", session_bin: "/bin/session"
    });
  });

  test("rejects run-only options for login", () => {
    expect(() => parseArgs(["login", "--client-bin"])).toThrow(
      "unknown login option"
    );
  });

  test("routes command help", () => {
    expect(parseArgs(["--help"])).toEqual({ kind: "help", command: "root" });
    expect(parseArgs(["run", "--help"])).toEqual({
      kind: "help",
      command: "run"
    });
    expect(parseArgs(["login", "--help"])).toEqual({
      kind: "help",
      command: "login"
    });
  });
});
