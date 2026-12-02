import { createUuid } from "./id";
import { NativeViewerClient } from "./nativeViewerClient";
import { invokeHost, isDesktopHost, listenHost, type HostUnlisten } from "./platform";

type PromptEvent = {
  connection_id: string;
  prompt_id: string;
  text: string;
  kind: "input" | "confirm" | "notice";
};

export type SshPrompt = Omit<PromptEvent, "connection_id"> & {
  answer: (answer: string) => Promise<void>;
};

export function validSshAlias(alias: string): boolean {
  return alias.length <= 255 && /^(?:[A-Za-z0-9_][A-Za-z0-9_.-]*@)?[A-Za-z0-9_][A-Za-z0-9_.-]*(?![\s\S])/.test(alias);
}

export async function supportsSshViewer(): Promise<boolean> {
  return isDesktopHost() && await invokeHost<boolean>("ssh_viewer_supported") === true;
}

export async function openSshViewer(alias: string, signal: AbortSignal, on_prompt: (prompt: SshPrompt) => void): Promise<NativeViewerClient> {
  if (!isDesktopHost()) throw new Error("SSH connections are available in Tokn Desktop.");
  if (!validSshAlias(alias)) throw new Error("Enter an SSH alias or user@host.");
  if (signal.aborted) throw new Error("Connection canceled.");

  const connection_id = createUuid();
  const client = new NativeViewerClient(`ssh:${alias}`, connection_id, "ssh_viewer");
  const seen_prompts = new Set<string>();
  let accepting_prompts = true;
  let pending_prompt_id: string | undefined;
  let stop_prompts: HostUnlisten | undefined;
  const clearPrompts = () => {
    accepting_prompts = false;
    pending_prompt_id = undefined;
    stop_prompts?.();
    stop_prompts = undefined;
  };
  const cancel = () => { clearPrompts(); client.close(); };
  signal.addEventListener("abort", cancel, { once: true });
  try {
    stop_prompts = await listenHost<PromptEvent>("ssh-viewer-prompt", ({ payload }) => {
      const { connection_id: recipient, prompt_id, kind, text } = payload;
      if (!accepting_prompts || recipient !== connection_id || seen_prompts.has(prompt_id)) return;
      seen_prompts.add(prompt_id);
      pending_prompt_id = prompt_id;
      on_prompt({ prompt_id, kind, text, answer: async (answer) => {
        if (signal.aborted || pending_prompt_id !== prompt_id) throw new Error("This SSH prompt has closed.");
        await invokeHost("ssh_viewer_answer", { connection_id, prompt_id, answer });
        if (pending_prompt_id === prompt_id) pending_prompt_id = undefined;
      } });
    }, "current_window");
    if (signal.aborted) throw new Error("Connection canceled.");
    await invokeHost("ssh_viewer_open", { alias, connection_id });
    if (signal.aborted) {
      // An open that raced the first close can only publish this same ID.
      void invokeHost("ssh_viewer_close", { connection_id }).catch(() => {});
      throw new Error("Connection canceled.");
    }
    clearPrompts();
    await client.ready();
    return client;
  } catch (error) {
    client.close();
    throw error;
  } finally {
    clearPrompts();
    signal.removeEventListener("abort", cancel);
  }
}
