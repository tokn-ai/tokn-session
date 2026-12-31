import { useEffect, useId, useRef, useState } from "react";
import type { SshPrompt } from "../lib/machineViewer";
import "./NativeMachines.css";

export function SshLoginPrompt({ prompt, on_answered, on_cancel }: {
  prompt: SshPrompt;
  on_answered: () => void;
  on_cancel: () => void;
}) {
  const id = useId();
  const reply = useRef<HTMLInputElement>(null);
  const sending = useRef(false);
  const [status, setStatus] = useState<"waiting" | "sending" | "failed">("waiting");
  const submitted = status === "sending";

  useEffect(() => {
    const input = reply.current;
    return () => { if (input) input.value = ""; };
  }, []);
  useEffect(() => {
    if (status === "failed") reply.current?.focus();
  }, [status]);

  async function send(answer: string) {
    if (sending.current) return;
    sending.current = true;
    if (reply.current) reply.current.value = "";
    setStatus("sending");
    try {
      await prompt.answer(answer);
      on_answered();
    } catch {
      sending.current = false;
      setStatus("failed");
    }
  }

  return <form className="ssh-login-prompt" aria-label="SSH sign-in"
    aria-describedby={prompt.kind === "input" ? undefined : `${id}-message`} onSubmit={(event) => {
    event.preventDefault();
    if (prompt.kind !== "confirm") void send(reply.current?.value ?? "");
  }}>
    {prompt.kind === "input" ? <>
      <label id={`${id}-message`} htmlFor={id}>{prompt.text || "SSH response"}</label>
      <input autoFocus ref={reply} id={id} type="password" autoComplete="off" disabled={submitted}
        spellCheck={false} autoCapitalize="none" />
    </> : <p id={`${id}-message`}>{prompt.text}</p>}
    <div className="ssh-login-prompt__actions">
      {prompt.kind === "confirm" ? <>
        <button type="button" autoFocus disabled={submitted} onClick={() => { void send("no"); }}>Decline</button>
        <button type="button" className="hub-connect-primary" disabled={submitted} onClick={() => { void send("yes"); }}>Approve</button>
      </> : <button type="submit" className="hub-connect-primary" autoFocus={prompt.kind === "notice"} disabled={submitted}>Continue</button>}
      <button type="button" onClick={on_cancel}>Cancel</button>
    </div>
    {status === "failed" && <p className="hub-error" role="alert">Could not send the SSH response. Try again or cancel.</p>}
  </form>;
}
