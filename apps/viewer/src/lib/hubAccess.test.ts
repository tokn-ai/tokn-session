import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { openHubAccess } from "./hubAccess";
import { NativeHubClient, nativeHubPrivate, nativeHubStatus } from "./hubNativeClient";

vi.mock("./hubNativeClient", () => ({
  nativeHubStatus: vi.fn(), nativeHubPrivate: vi.fn(), NativeHubClient: { connect: vi.fn() },
}));
const url = "https://hub.example";
const pin = { host_id: "550e8400-e29b-41d4-a716-446655440000", host_public_key: "H".repeat(43) };
const machine = { ...pin, name: "Studio", machine_address: "private:studio" };
const roster = { device_id: "550e8400-e29b-41d4-a716-446655440001", device_name: "Viewer", machines: [machine] };
const signal = () => new AbortController().signal;

const saved = { hosts: [pin], selected_host_id: pin.host_id, device_public_key: "D".repeat(43), hub_url: url };

beforeEach(() => {
  vi.stubGlobal("__TAURI_INTERNALS__", {});
  vi.mocked(nativeHubPrivate).mockResolvedValue({ roster });
  vi.mocked(nativeHubStatus).mockResolvedValue(saved);
});
afterEach(() => { vi.unstubAllGlobals(); vi.resetAllMocks(); });

it("only exposes machines from the current directory with matching native pins", async () => {
  const service = await openHubAccess(url);
  expect((await service.status()).hosts).toEqual([]);
  await expect(service.connect(machine, signal())).rejects.toThrow("unavailable");
  await service.privateAccess(signal());
  expect((await service.status()).hosts).toEqual([machine]);
  vi.mocked(nativeHubStatus).mockResolvedValue({ ...saved, hosts: [{ ...pin, host_public_key: "K".repeat(43) }] });
  await expect(service.status()).rejects.toThrow("encryption key");
  await expect(service.connect(machine, signal())).rejects.toThrow("encryption key");
  expect(NativeHubClient.connect).not.toHaveBeenCalled();
});

it("rejects a response missing the current directory field", async () => {
  const service = await openHubAccess(url);
  vi.mocked(nativeHubPrivate).mockResolvedValueOnce({} as Awaited<ReturnType<typeof nativeHubPrivate>>);
  await expect(service.privateAccess(signal())).rejects.toThrow("invalid private directory");
  expect((await service.status()).hosts).toEqual([]);
});

it("does not restore a revoked directory from a stale refresh", async () => {
  const service = await openHubAccess(url);
  let resolve!: (access: { roster: typeof roster }) => void;
  vi.mocked(nativeHubPrivate).mockReturnValueOnce(new Promise((done) => { resolve = done; })).mockResolvedValueOnce({ roster: null });
  const refresh = service.privateAccess(signal());
  await service.privateAccess(signal(), { forget: true });
  resolve({ roster });
  await expect(refresh).rejects.toThrow("directory changed");
  expect((await service.status()).hosts).toEqual([]);
});

it("closes a pending native connection if the device is revoked while opening", async () => {
  const service = await openHubAccess(url);
  await service.privateAccess(signal());
  const close = vi.fn();
  vi.mocked(NativeHubClient.connect).mockImplementation(async () => {
    vi.mocked(nativeHubPrivate).mockResolvedValue({ roster: null });
    await service.privateAccess(signal());
    return { close } as unknown as NativeHubClient;
  });
  await expect(service.connect(machine, signal())).rejects.toThrow("unavailable");
  expect(close).toHaveBeenCalledOnce();
});
