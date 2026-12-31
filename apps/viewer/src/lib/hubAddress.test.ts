import { expect, it } from "vitest";
import { isHostId, isMachineAddress, isMachineSlug } from "./hubAddress";

it("accepts canonical machine IDs and enrolled machine addresses only", () => {
  const id = "550e8400-e29b-41d4-a716-446655440000";
  expect(isHostId(id)).toBe(true);
  for (const invalid of [id.toUpperCase(), id + "@key", "user:host", null]) expect(isHostId(invalid)).toBe(false);
  for (const name of ["a", "7-a", "a".repeat(63)]) {
    expect(isMachineSlug(name)).toBe(true);
    expect(isMachineAddress(`private:${name}`)).toBe(true);
  }
  for (const value of ["private:", "private:-name", "private:name-", "user:host", "private:user:host", "private:UPPER", "private:" + "a".repeat(64)]) {
    expect(isMachineAddress(value)).toBe(false);
  }
});
