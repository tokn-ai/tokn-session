import { invokeHost, listenHost } from "./platform";
import type { ConnectionState, UnlistenFn, ViewerClient } from "./transport";
import type { TransportState } from "./types";

type EventHandler = (event: { payload: unknown }) => void;
type NativeConnection = "hub_client" | "machine_viewer";
type ConnectionEvent = { connection_id: string; event: string; payload: unknown };
type StateEvent = { connection_id: string; state: ConnectionState | "closed" };
type TransportEvent = { connection_id: string; transport: TransportState };

/** A machine-specific command and event channel whose native host owns the connection. */
export class NativeViewerClient implements ViewerClient {
  private closed = false;
  private closing = false;
  private listeners = new Map<string, Set<EventHandler>>();
  private close_handlers = new Set<() => void>();
  private stops: UnlistenFn[] = [];
  private started?: Promise<void>;
  private state?: ConnectionState;
  private on_state: (state: ConnectionState) => void = () => {};
  private on_transport: (transport: TransportState) => void = () => {};

  constructor(
    readonly endpoint: string,
    readonly subscription_prefix: string,
    private readonly native: NativeConnection,
    private transport?: TransportState,
  ) {}

  async invoke<T>(name: string, payload: unknown = {}): Promise<T> {
    if (this.closed) throw new Error("Machine disconnected");
    const result = await invokeHost<T>(`${this.native}_request`, {
      connection_id: this.subscription_prefix, command: name, payload,
    });
    if (this.closed) throw new Error("Machine disconnected");
    return result;
  }

  setStateListener(handler: (state: ConnectionState) => void): void {
    this.on_state = handler;
    if (this.state) handler(this.state);
  }

  setTransportListener(handler: (transport: TransportState) => void): void {
    this.on_transport = handler;
    if (this.transport) handler(this.transport);
  }

  private async subscribe<T extends { connection_id: string }>(name: string, handle: (payload: T) => void) {
    const stop = await listenHost<T>(name, ({ payload }) => {
      if (!this.closed && payload.connection_id === this.subscription_prefix) handle(payload);
    });
    if (this.closed) {
      stop();
      throw new Error("Machine disconnected");
    }
    this.stops.push(stop);
  }

  private async start(): Promise<void> {
    const event_prefix = this.native.replace("_", "-");
    try {
      await this.subscribe<ConnectionEvent>(`${event_prefix}-event`, ({ event, payload }) => {
        for (const handler of this.listeners.get(event) ?? []) handler({ payload });
      });
      await this.subscribe<StateEvent>(`${event_prefix}-state`, ({ state }) => {
        if (state === "closed") {
          this.close();
          return;
        }
        this.state = state;
        this.on_state(state);
      });
      if (this.native === "hub_client") {
        await this.subscribe<TransportEvent>("hub-client-transport", ({ transport }) => {
          this.transport = transport;
          this.on_transport(transport);
        });
      }
      await invokeHost(`${this.native}_listen`, {
        connection_id: this.subscription_prefix,
        ...(this.native === "machine_viewer" ? { subscription_prefix: this.subscription_prefix } : {}),
      });
      if (this.closed) throw new Error("Machine disconnected");
    } catch (error) {
      this.close();
      throw error;
    }
  }

  ready(): Promise<void> {
    if (this.closed) return Promise.reject(new Error("Machine disconnected"));
    return this.started ??= this.start();
  }

  async listen<T>(name: string, handler: (event: { payload: T }) => void): Promise<UnlistenFn> {
    if (this.closed) throw new Error("Machine disconnected");
    const handlers = this.listeners.get(name) ?? new Set<EventHandler>();
    const observer = handler as EventHandler;
    handlers.add(observer);
    this.listeners.set(name, handlers);
    try { await this.ready(); }
    catch (error) { handlers.delete(observer); throw error; }
    return () => { handlers.delete(observer); };
  }

  onClose(handler: () => void): UnlistenFn {
    if (this.closed) return () => {};
    this.close_handlers.add(handler);
    return () => { this.close_handlers.delete(handler); };
  }

  async release(name: string, payload?: Record<string, unknown>): Promise<void> {
    if (!this.closed) await this.invoke(name, payload);
  }

  close(): void {
    if (this.closed || this.closing) return;
    this.closing = true;
    try {
      for (const handler of this.close_handlers) handler();
    } finally {
      this.closed = true;
      this.close_handlers.clear();
      this.listeners.clear();
      this.stops.splice(0).forEach((stop) => stop());
      void invokeHost(`${this.native}_close`, { connection_id: this.subscription_prefix }).catch(() => {});
    }
  }
}
