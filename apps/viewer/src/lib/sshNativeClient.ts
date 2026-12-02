import { createUuid } from "./id";
import { NativeViewerClient } from "./nativeViewerClient";
import { invokeHost, isDesktopHost } from "./platform";

export function validSshAlias(alias: string): boolean {
  return alias.length <= 255 && /^(?:[A-Za-z0-9_][A-Za-z0-9_.-]*@)?[A-Za-z0-9_][A-Za-z0-9_.-]*(?![\s\S])/.test(alias);
}

export async function supportsSshViewer(): Promise<boolean> {
  return isDesktopHost() && await invokeHost<boolean>("ssh_viewer_supported") === true;
}

export async function openSshViewer(alias: string, signal: AbortSignal): Promise<NativeViewerClient> {
  if (!isDesktopHost()) throw new Error("SSH connections are available in Tokn Desktop.");
  if (!validSshAlias(alias)) throw new Error("Enter an SSH alias or user@host.");
  if (signal.aborted) throw new Error("Connection canceled.");

  const connection_id = createUuid();
  const client = new NativeViewerClient(`ssh:${alias}`, connection_id, "ssh_viewer");
  const cancel = () => client.close();
  signal.addEventListener("abort", cancel, { once: true });
  try {
    await invokeHost("ssh_viewer_open", { alias, connection_id });
    if (signal.aborted) {
      // An open that raced the first close can only publish this same ID.
      void invokeHost("ssh_viewer_close", { connection_id }).catch(() => {});
      throw new Error("Connection canceled.");
    }
    await client.ready();
    return client;
  } catch (error) {
    client.close();
    throw error;
  } finally {
    signal.removeEventListener("abort", cancel);
  }
}
