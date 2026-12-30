import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { configureReader, getReaderStatus, listenForReaderStatus, listenForTransportReconnect } from "../lib/tauri";
import type { ReaderStatus } from "../lib/types";
import { ReaderConnection } from "./ReaderConnection";

vi.mock("../lib/tauri", () => ({
  configureReader: vi.fn(), getReaderStatus: vi.fn(), listenForReaderStatus: vi.fn(),
  listenForTransportReconnect: vi.fn(),
}));
const disconnected: ReaderStatus = { settings: { include_native: false }, phase: "starting", error: null };
beforeEach(() => {
  vi.mocked(getReaderStatus).mockReset();
  vi.mocked(getReaderStatus).mockResolvedValue(disconnected);
  vi.mocked(listenForReaderStatus).mockReset();
  vi.mocked(listenForReaderStatus).mockResolvedValue(vi.fn());
  vi.mocked(listenForTransportReconnect).mockReset();
  vi.mocked(listenForTransportReconnect).mockResolvedValue(vi.fn());
  vi.mocked(configureReader).mockReset();
});
afterEach(cleanup);

async function openConnection() {
  fireEvent.click(screen.getByRole("button", { name: /connection settings/i }));
  await waitFor(() => expect(screen.getByLabelText("Include native records")).toBeEnabled());
}

it("identifies this machine and returns to the shared Machines picker from its panel", async () => {
  const open_machines = vi.fn();
  render(<ReaderConnection on_open_machines={open_machines} />);
  await screen.findByRole("button", { name: "This machine. Connecting. Connection settings" });
  await openConnection();
  expect(screen.getByRole("dialog")).toHaveTextContent("This machine");
  fireEvent.click(screen.getByRole("button", { name: "Machines" }));
  expect(open_machines).toHaveBeenCalledOnce();
  expect(configureReader).not.toHaveBeenCalled();
});

it("shows the saved native inspection setting and lets the user turn it off", async () => {
  vi.mocked(getReaderStatus).mockResolvedValue({ ...disconnected, settings: { include_native: true } });
  vi.mocked(configureReader).mockResolvedValue(disconnected);
  render(<ReaderConnection />);
  await openConnection();
  const native = screen.getByLabelText("Include native records");
  expect(native).toBeChecked();
  fireEvent.click(native);
  fireEvent.click(screen.getByText("Apply"));
  await waitFor(() => expect(configureReader).toHaveBeenCalledWith({ include_native: false }));
});

it("keeps a newer live status when an older configuration reply arrives", async () => {
  let emit: ((status: ReaderStatus) => void) | undefined;
  vi.mocked(listenForReaderStatus).mockImplementation((handler) => { emit = handler; return Promise.resolve(vi.fn()); });
  let resolve!: (status: ReaderStatus) => void;
  vi.mocked(configureReader).mockReturnValue(new Promise((done) => { resolve = done; }));
  render(<ReaderConnection />);
  await openConnection();
  fireEvent.click(screen.getByText("Apply"));
  act(() => emit?.({ ...disconnected, phase: "live" }));
  await act(async () => resolve({ ...disconnected, phase: "starting" }));
  expect(screen.getByRole("button", { name: "Live updates. Connection settings" })).toBeInTheDocument();
});

it("refreshes a settled reader status after the event stream reconnects", async () => {
  let reconnect: (() => void) | undefined;
  vi.mocked(listenForTransportReconnect).mockImplementation((handler) => {
    reconnect = handler;
    return Promise.resolve(vi.fn());
  });
  vi.mocked(getReaderStatus)
    .mockResolvedValueOnce(disconnected)
    .mockResolvedValueOnce({ ...disconnected, phase: "live" });
  render(<ReaderConnection />);
  await screen.findByRole("button", { name: "Connecting. Connection settings" });
  act(() => reconnect?.());
  await screen.findByRole("button", { name: "Live updates. Connection settings" });
  expect(getReaderStatus).toHaveBeenCalledTimes(2);
});

it("clears an initial status load error after reconnecting", async () => {
  let reconnect: (() => void) | undefined;
  vi.mocked(listenForTransportReconnect).mockImplementation((handler) => {
    reconnect = handler;
    return Promise.resolve(vi.fn());
  });
  vi.mocked(getReaderStatus)
    .mockRejectedValueOnce(new Error("offline"))
    .mockResolvedValueOnce({ ...disconnected, phase: "live" });
  render(<ReaderConnection />);
  await screen.findByRole("button", { name: "Connection unavailable. Connection settings" });
  act(() => reconnect?.());
  await screen.findByRole("button", { name: "Live updates. Connection settings" });
  await openConnection();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
});

it("ignores an old status load failure after a successful reconnect", async () => {
  let reconnect: (() => void) | undefined;
  let rejectInitial!: (error: Error) => void;
  vi.mocked(listenForTransportReconnect).mockImplementation((handler) => {
    reconnect = handler;
    return Promise.resolve(vi.fn());
  });
  vi.mocked(getReaderStatus)
    .mockReturnValueOnce(new Promise((_resolve, reject) => { rejectInitial = reject; }))
    .mockResolvedValueOnce({ ...disconnected, phase: "live" });
  render(<ReaderConnection />);
  await waitFor(() => expect(getReaderStatus).toHaveBeenCalledTimes(1));
  act(() => reconnect?.());
  await screen.findByRole("button", { name: "Live updates. Connection settings" });
  await act(async () => rejectInitial(new Error("old connection closed")));
  expect(screen.getByRole("button", { name: "Live updates. Connection settings" })).toBeInTheDocument();
});

it("keeps a newer streamed status over a reconnect snapshot", async () => {
  let reconnect: (() => void) | undefined;
  let emit: ((status: ReaderStatus) => void) | undefined;
  let resolve!: (status: ReaderStatus) => void;
  vi.mocked(listenForTransportReconnect).mockImplementation((handler) => {
    reconnect = handler;
    return Promise.resolve(vi.fn());
  });
  vi.mocked(listenForReaderStatus).mockImplementation((handler) => {
    emit = handler;
    return Promise.resolve(vi.fn());
  });
  vi.mocked(getReaderStatus)
    .mockResolvedValueOnce(disconnected)
    .mockReturnValueOnce(new Promise((done) => { resolve = done; }));
  render(<ReaderConnection />);
  await screen.findByRole("button", { name: "Connecting. Connection settings" });
  act(() => reconnect?.());
  await waitFor(() => expect(getReaderStatus).toHaveBeenCalledTimes(2));
  act(() => emit?.({ ...disconnected, phase: "live" }));
  await act(async () => resolve(disconnected));
  expect(screen.getByRole("button", { name: "Live updates. Connection settings" })).toBeInTheDocument();
});

it("shows validation errors without claiming it connected", async () => {
  vi.mocked(configureReader).mockRejectedValue("Cannot save the settings file");
  render(<ReaderConnection />);
  await openConnection();
  fireEvent.click(screen.getByText("Apply"));
  await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent("settings file"));
  expect(screen.getByRole("button", { name: "Settings need attention. Connection settings" })).toBeInTheDocument();
});

it("keeps a settings validation error when reconnect refreshes status", async () => {
  let reconnect: (() => void) | undefined;
  vi.mocked(listenForTransportReconnect).mockImplementation((handler) => {
    reconnect = handler;
    return Promise.resolve(vi.fn());
  });
  vi.mocked(getReaderStatus)
    .mockResolvedValueOnce(disconnected)
    .mockResolvedValueOnce({ ...disconnected, phase: "live" });
  vi.mocked(configureReader).mockRejectedValue("Cannot save the settings file");
  render(<ReaderConnection />);
  await openConnection();
  fireEvent.click(screen.getByText("Apply"));
  await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent("settings file"));
  act(() => reconnect?.());
  await waitFor(() => expect(getReaderStatus).toHaveBeenCalledTimes(2));
  expect(screen.getByRole("button", { name: "Settings need attention. Connection settings" })).toBeInTheDocument();
  expect(screen.getByRole("alert")).toHaveTextContent("settings file");
});

it("opts into native records without configuring a separate source", async () => {
  vi.mocked(configureReader).mockResolvedValue({ ...disconnected, settings: { include_native: true } });
  render(<ReaderConnection />);
  await openConnection();
  expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
  expect(screen.queryByRole("combobox")).not.toBeInTheDocument();
  fireEvent.click(screen.getByLabelText("Include native records"));
  fireEvent.click(screen.getByText("Apply"));
  await waitFor(() => expect(configureReader).toHaveBeenCalledWith({ include_native: true }));
});

it("offers a retry after a failed reader startup", async () => {
  const failed: ReaderStatus = { ...disconnected, phase: "failed", error: "Reader startup timed out" };
  vi.mocked(getReaderStatus).mockResolvedValue(failed);
  vi.mocked(configureReader).mockResolvedValue({ ...failed, phase: "starting", error: null });
  render(<ReaderConnection />);
  await openConnection();
  fireEvent.click(await screen.findByText("Retry"));
  await waitFor(() => expect(configureReader).toHaveBeenCalledWith(failed.settings));
  await screen.findByRole("button", { name: "Connecting. Connection settings" });
});

it("opens a floating dialog on demand and dismisses without losing status", async () => {
  render(<ReaderConnection />);
  expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  expect(screen.queryByLabelText("Include native records")).not.toBeInTheDocument();
  await openConnection();
  expect(screen.getByRole("dialog", { name: "Connection" })).toHaveFocus();
  fireEvent.keyDown(document, { key: "Escape" });
  expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  expect(screen.getByRole("button", { name: /connection settings/i })).toHaveFocus();
  await openConnection();
  fireEvent.pointerDown(document.body);
  expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
});
