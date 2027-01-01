import { expect, it } from "vitest";
import { HubDeviceStore, canonicalHubUrl, type DeviceStorage, type HubDeviceRecord } from "./hubDeviceStore";
import type { CryptoApi, DeviceIdentity } from "./hubCrypto";
class MemoryStorage implements DeviceStorage {
  records = new Map<string, HubDeviceRecord>();
  async update(key: string, change: (record: HubDeviceRecord | undefined) => HubDeviceRecord) {
    const record = change(this.records.get(key)); this.records.set(key, record); return record;
  }
}
let identities = 0;
const makeIdentity = (secret: string): DeviceIdentity => ({ public_key: () => secret, free: () => {} });
const crypto = { DeviceIdentity: { generate: () => makeIdentity(String.fromCharCode(65 + identities++).repeat(43)) } } as unknown as CryptoApi;
const first_host = { host_id: "550e8400-e29b-41d4-a716-446655440000", host_public_key: "H".repeat(43) };
const second_host = { host_id: "550e8400-e29b-41d4-a716-446655440001", host_public_key: "I".repeat(43) };

it("keeps pins with a fresh identity per tab and partitions host pins and selected machines", async () => {
  const storage = new MemoryStorage();
  const first = await HubDeviceStore.open("https://hub.example", crypto, storage);
  await first.pinDirectory([first_host, second_host]); await first.selectHost(second_host.host_id);
  const reopened = await HubDeviceStore.open("https://hub.example/", crypto, storage);
  expect(reopened.identity.public_key()).not.toBe(first.identity.public_key());
  expect(reopened.hosts).toEqual([first_host, second_host]);
  expect(reopened.selected_host_id).toBe(second_host.host_id);
  const separate = await HubDeviceStore.open("https://other.example", crypto, storage);
  expect(separate.identity.public_key()).not.toBe(first.identity.public_key());
  expect(separate.hosts).toEqual([]);
  expect(storage.records.get(first.hub_url)).toEqual({
    version: 2, hub_url: first.hub_url, hosts: [first_host, second_host], selected_host_id: second_host.host_id,
  });
});
it("rejects legacy device secrets without changing stored data", async () => {
  const storage = new MemoryStorage();
  const url = "https://hub.example";
  const old = { version: 1, device_secret: "old", hub_url: url, hosts: [], selected_host_id: null };
  storage.records.set(url, old as unknown as HubDeviceRecord);
  await expect(HubDeviceStore.open(url, crypto, storage)).rejects.toThrow("Invalid saved machine pins");
  expect(storage.records.get(url)).toBe(old);
});
it("preserves another tab's selected machine while updating the directory", async () => {
  const storage = new MemoryStorage();
  const first = await HubDeviceStore.open("https://hub.example", crypto, storage);
  const second = await HubDeviceStore.open(first.hub_url, crypto, storage);
  await first.pinDirectory([first_host]);
  await first.selectHost(first_host.host_id);
  await second.pinDirectory([second_host]);
  await first.refresh();
  expect(first.hosts).toEqual([first_host, second_host]);
  expect(second.selected_host_id).toBe(first_host.host_id);
  first.hosts[0].host_public_key = second_host.host_public_key;
  expect(first.hosts[0]).toEqual(first_host);
});

it("requires an HTTPS origin outside loopback", () => {
  expect(canonicalHubUrl("https://HUB.EXAMPLE:443/")).toBe("https://hub.example");
  expect(canonicalHubUrl("http://[::1]:1234")).toBe("http://[::1]:1234");
  for (const url of ["http://hub.example", "https://user@hub.example", "https://hub.example/path", "https://hub.example#secret"]) {
    expect(() => canonicalHubUrl(url)).toThrow();
  }
});

it("pins a private directory atomically and retains keys across omitted entries and failed updates", async () => {
  const storage = new MemoryStorage();
  const store = await HubDeviceStore.open("https://hub.example", crypto, storage);
  await store.pinDirectory([{ ...first_host, machine_address: "private:studio", name: "Studio" }]);
  await store.pinDirectory([]);
  await expect(store.pinDirectory([second_host, { ...first_host, host_public_key: "J".repeat(43) }])).rejects.toThrow("encryption key changed");
  const reopened = await HubDeviceStore.open("https://hub.example", crypto, storage);
  expect(reopened.hosts).toEqual([first_host]);
});
