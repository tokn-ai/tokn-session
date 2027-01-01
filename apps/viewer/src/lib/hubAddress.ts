const SLUG = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

export function isHostId(value: unknown): value is string {
  return typeof value === "string" && UUID.test(value);
}

export function isMachineSlug(value: string): boolean {
  return typeof value === "string" && SLUG.test(value);
}

export function isMachineAddress(value: unknown): value is string {
  return typeof value === "string" && value.startsWith("private:") && isMachineSlug(value.slice("private:".length));
}
