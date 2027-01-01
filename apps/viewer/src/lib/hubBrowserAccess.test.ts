import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { openHubAccess } from "./hubAccess";
import { HubDeviceStore, type DeviceStorage, type HubDeviceRecord } from "./hubDeviceStore";
import { EncryptedHubClient } from "./hubEncryptedClient";
import { loadHubCrypto, type CryptoApi } from "./hubCrypto";
import { validateRoster } from "./hubPrivate";

vi.mock("./hubCrypto", () => ({ loadHubCrypto: vi.fn() }));
vi.mock("./hubEncryptedClient", () => ({ EncryptedHubClient: { connect: vi.fn() } }));
const pin = { host_id: "550e8400-e29b-41d4-a716-446655440000", host_public_key: "H".repeat(43) };
const machine = { ...pin, name: "Studio", machine_address: "private:studio" };
const roster = { device_id: "550e8400-e29b-41d4-a716-446655440001", device_name: "Viewer", machines: [machine] };
const signal = () => new AbortController().signal;

const url = window.location.origin;
const free = vi.fn();
const key = "B".repeat(43);
const crypto = { DeviceIdentity: { generate: () => ({ public_key: () => key, free }) } } as unknown as CryptoApi;
let record: HubDeviceRecord | undefined;
const storage: DeviceStorage = { update: async (url, change) => { record = change(record?.hub_url === url ? record : undefined); return record; } };

beforeEach(() => {
  record = undefined;
  vi.mocked(loadHubCrypto).mockResolvedValue(crypto);
  const open = HubDeviceStore.open;
  vi.spyOn(HubDeviceStore, "open").mockImplementation((hub_url, api) => open(hub_url, api, storage));
});
afterEach(() => { vi.restoreAllMocks(); vi.resetAllMocks(); });

it("approves one browser with its tab key and saves pins without a device credential", async () => {
  const fetch = vi.spyOn(globalThis, "fetch")
    .mockResolvedValueOnce(new Response(null, { status: 401 }))
    .mockResolvedValueOnce(Response.json(roster))
    .mockResolvedValueOnce(new Response(null, { status: 204 }));
  const service = await openHubAccess(url);
  const action = { code: "viewer-code", name: "Browser" };
  expect(await service.privateAccess(signal())).toEqual({ roster: null });
  await expect(service.connect(machine, signal())).rejects.toThrow("unavailable");
  expect(await service.privateAccess(signal(), action)).toEqual({ roster });
  expect(fetch).toHaveBeenNthCalledWith(2, url + "/hub/v1/private/browser", expect.objectContaining({
    mode: "same-origin", credentials: "same-origin", redirect: "error", method: "POST",
  }));
  expect(JSON.parse(fetch.mock.calls[1][1]!.body as string)).toEqual({ public_key: key, ...action });
  vi.mocked(EncryptedHubClient.connect).mockResolvedValue({ close: vi.fn() } as unknown as EncryptedHubClient);
  await service.connect(machine, signal());
  expect(record).toEqual({ version: 2, hub_url: url, hosts: [pin], selected_host_id: pin.host_id });
  await service.privateAccess(signal(), { forget: true });
  expect((await service.status()).hosts).toEqual([]);
  await expect(service.connect(machine, signal())).rejects.toThrow("unavailable");
  expect(EncryptedHubClient.connect).toHaveBeenCalledOnce();
  service.dispose(); service.dispose();
  expect(free).toHaveBeenCalledOnce();
  await expect(service.privateAccess(signal())).rejects.toThrow("disconnected");
});

it("rejects cross-origin requests and canceled work before sending a code", async () => {
  const fetch = vi.spyOn(globalThis, "fetch");
  const other = await openHubAccess("https://other.example");
  const action = { code: "viewer-code", name: "Browser" };
  await expect(other.privateAccess(signal(), action)).rejects.toThrow("own browser tab");
  const local = await openHubAccess(url);
  const controller = new AbortController();
  controller.abort();
  await expect(local.privateAccess(controller.signal, action)).rejects.toThrow("disconnected");
  expect(fetch).not.toHaveBeenCalled();
});

it("rejects invalid directory entries and ambiguous selections", () => {
  expect(() => validateRoster({ ...roster, machines: [machine, machine] })).toThrow("invalid");
  expect(() => validateRoster({ ...roster, machines: [{ ...machine, machine_address: "user:studio" }] })).toThrow("machine address");
  expect(() => validateRoster({ ...roster, device_id: "legacy" })).toThrow("invalid");
  expect(() => validateRoster({ ...roster, device_name: "bad\nname" })).toThrow("invalid");
});
